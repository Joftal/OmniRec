//! 虎牙同场续录的 TS 边界重叠检测（docs/266 §4–§6）。
//!
//! 每次重建进程后，只比较「旧保留内容最近 15 秒的尾部」和「新分片最前 15 秒的头部」：
//! 对音视频两条轨道分别取压缩包 SHA-256、关键帧标志和 DTS，先确认编码参数一致，再找
//! 唯一、连续且时间关系合理的匹配。判定只读文件，不生成或改动任何媒体。
//!
//! 结论口径：
//! - [`Decision::Partial`]：两轨的旧尾都是新头的前缀（可跨旧分片），且新分片出现了旧尾
//!   之外的真实新包。旧分片 `old_part` 只保留 `keep_video` / `keep_audio` 个包，其后到
//!   `new_part` 之前的旧分片全部丢弃，新分片完整保留（保留它的关键帧）。
//! - [`Decision::Duplicate`]：新进程已结束、新头窗口完整，两轨整段都唯一包含在旧保留
//!   内容里。调用方应跳过整个新分片，不回剪旧段。
//! - [`Decision::Fresh`]：已有足够证据确认新头与旧尾无重叠（既不能拼成旧尾后缀，也不被
//!   旧段包含）。
//! - [`Decision::Pending`]：新进程仍在写，当前前缀仍可能继续重放到旧尾或整段包含在旧段，
//!   需要等更多字节或进程结束再判。
//! - [`Decision::Unknown`]：参数/工具/时间戳/唯一性证据不足或冲突，一律保留原样。
//!
//! 字段口径（供合并与时间轴使用）：
//! - `keep_video` / `keep_audio`：`old_part` 从头算起应保留的包数。切点在该片首包时为 0。
//! - `video_offset_us`：新时间轴对齐到旧 `old_part` 时间轴的偏移，等于「首个匹配位置上
//!   两侧都有 DTS 的视频包对：旧 DTS 减新 DTS」。HEVC 开头无 DTS 的包不拿 PTS 代替；
//!   HEVC 经 MKV→TS 重封装时前两个匹配视频包可能因重排修正偏离后续稳定偏移（≤100ms），
//!   只有双轨内容都匹配且后续至少两个有效 DTS 包对稳定（≤10ms）时才允许，锚点仍严格取
//!   第一个有效包对差值，不用后续中位数或稳定值。若切点所在旧片内没有有效包对，判为证据不足。
//! - `audio_shift_us`：在 `video_offset_us` 之外，新段音频相对旧音频的额外修正量，
//!   即 `(旧匹配音频锚点 DTS - 新音频锚点 DTS) - video_offset_us`，使接缝处音画差与旧片一致。
//! - `overlap_ms`：新分片开头重复前缀的媒体时长（毫秒，按新视频 DTS 计算），供进度/时间轴
//!   扣掉重放部分。
//!
//! 资源边界：每轨最多 16k 包、单次 ffprobe 输出 8 MiB、最多 40k 行；同时最多 2 个
//! ffprobe 子进程；整次检查 7 秒截止（外层调用方通常另有 8 秒超时）。旧片只按字节从文件
//! 尾部切片流式喂给 ffprobe，不把长片读入内存，也不等待整场录像；只有确认 `Partial`
//! 后才对切点所在旧片做一次 `-count_packets` 二次扫描（流式、不保存包）取精确包序号。
//!
//! 已知局限（均按证据不足处理，不裁剪）：
//! - 重复超过 15 秒窗口、或切点在窗口前更早的旧分片时无法确认完整重叠。
//! - 静止画面、静音等周期性内容会让匹配位置/后缀长度不唯一，保守返回 `Unknown`。
//! - 两轨切点落在不同旧分片，或新头不是以关键帧开始时，不裁剪。
//! - 连续很短的旧分片最多跨 8 个分片组成 15 秒窗口，更多分片时窗口不完整会返回 `Unknown`。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, SeekFrom};
use tokio::sync::Semaphore;

/// 新片首部、旧片尾部各取 15 秒。
const WINDOW_US: i64 = 15_000_000;
/// 新片用 `-read_intervals %+30` 多读一段再按 DTS 裁到 15 秒，抵消 TS 起始时间戳偏移。
const NEW_READ_INTERVAL_SECS: u32 = 30;
/// 旧尾同时最多跨 8 个物理分片。
const MAX_OLD_PARTS: usize = 8;
/// 每轨原始窗口包数上限（约 30 秒 120fps + 音频）。
const MAX_RAW_PACKETS_PER_TRACK: usize = 16_000;
/// 旧尾窗口截断时多留 0.1 秒，避免最后一帧落在边界外；整窗最多约 15.1 秒。
const TAIL_SLACK_US: i64 = 100_000;
/// 旧尾按字节倍增加载：首次 8 MiB，上限 64 MiB（流式，不驻留内存）。
const INITIAL_TAIL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TAIL_BYTES: u64 = 64 * 1024 * 1024;
const TS_PACKET_BYTES: u64 = 188;

const MAX_PROBE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROBE_LINES: usize = 40_000;
const MAX_LINE_BYTES: usize = 16 * 1024;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(7);
const META_TIMEOUT: Duration = Duration::from_secs(3);
const PACKET_TIMEOUT: Duration = Duration::from_secs(5);
const COUNT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_CONCURRENCY: usize = 2;

/// 同一旧片内，匹配包对 `旧DTS - 新DTS` 的允许波动。
const DTS_OFFSET_TOLERANCE_US: i64 = 10_000;
/// HEVC 重封装样本中，前两个匹配视频包相对后续稳定偏移的最大允许偏差。
const HEVC_LEADING_DTS_DEVIATION_US: i64 = 100_000;
/// 允许 HEVC 前两包偏差时，后续至少需要的稳定有效 DTS 包对数。
const HEVC_STABLE_TAIL_PAIRS: usize = 2;
/// 同一轨相邻包 DTS 间隔上限；超过视为时间跳变。
const MAX_DTS_GAP_US: i64 = 3_000_000;
/// 两轨锚点偏移差（接缝音画修正量）上限；超过视为音画关系异常。
const MAX_AUDIO_SHIFT_US: i64 = 500_000;
/// 判定匹配成立所需的最少匹配包数（两轨合计），避免单个哈希巧合。
const MIN_MATCH_PACKETS: usize = 4;

static PROBE_SLOTS: Semaphore = Semaphore::const_new(PROBE_CONCURRENCY);

/// 续录切点（字段含义见模块注释）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Cut {
    pub old_part: u32,
    pub keep_video: u64,
    pub keep_audio: u64,
    pub new_part: u32,
    pub audio_shift_us: i64,
    pub overlap_ms: i64,
    pub video_offset_us: i64,
}

/// 一次边界比对的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Partial(Cut),
    Duplicate,
    Fresh,
    Pending,
    Unknown,
}

/// 实际 Unknown 的脱敏原因短码（271 §3.3）：只含稳定分类，不含路径或工具输出。
pub(crate) mod reasons {
    pub(crate) const TOOL_FAILED: &str = "tool_failed";
    pub(crate) const MISSING_TRACK: &str = "missing_track";
    pub(crate) const NO_COMPARABLE_RANGE: &str = "no_comparable_range";
    pub(crate) const CODEC_MISMATCH: &str = "codec_mismatch";
    pub(crate) const OFFSET_OR_AMBIGUOUS: &str = "offset_or_ambiguous";
    pub(crate) const TOTAL_TIMEOUT: &str = "total_timeout";
}

/// 一次边界检查的详细结果：保留原 `Decision`，附带 Unknown 原因与耗时。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InspectReport {
    pub(crate) decision: Decision,
    pub(crate) unknown_reason: Option<&'static str>,
    /// 等待 ffprobe 并发槽的累计耗时（毫秒）。
    pub(crate) queue_ms: i64,
    /// 本次边界检查总耗时（毫秒，含排队与全部探测）。
    pub(crate) total_ms: i64,
}

impl InspectReport {
    fn unknown(reason: &'static str, queue_ms: i64, total_ms: i64) -> Self {
        Self {
            decision: Decision::Unknown,
            unknown_reason: Some(reason),
            queue_ms,
            total_ms,
        }
    }
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis().min(i64::MAX as u128) as i64
}

/// 检查成品占位路径 `path` 对应的分片：`old_parts` 为按时间升序的保留旧片号，
/// `new_part` 为本次重建的新片号，`closed` 表示新进程已结束（文件不再增长）。
#[cfg(test)]
pub(crate) async fn inspect(
    path: &Path,
    old_parts: &[u32],
    new_part: u32,
    closed: bool,
) -> Decision {
    inspect_detailed(path, old_parts, new_part, closed)
        .await
        .decision
}

/// 与 [`inspect`] 同一判定逻辑，额外返回实际 Unknown 的脱敏原因与排队/总耗时。
pub(crate) async fn inspect_detailed(
    path: &Path,
    old_parts: &[u32],
    new_part: u32,
    closed: bool,
) -> InspectReport {
    let started = Instant::now();
    let metrics = ProbeMetrics::default();
    let Some(probe) = crate::ffmpeg::probe_binary_async().await else {
        return InspectReport::unknown(reasons::TOOL_FAILED, 0, elapsed_ms(started));
    };
    let (decision, unknown_reason) =
        inspect_with_probe(path, old_parts, new_part, closed, &probe, &metrics).await;
    InspectReport {
        decision,
        unknown_reason,
        queue_ms: metrics.queue_ms(),
        total_ms: elapsed_ms(started),
    }
}

// ---------------------------------------------------------------------------
// 纯算法：包、KMP 匹配与判定
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Packet {
    hash: [u8; 32],
    dts_us: Option<i64>,
    duration_us: Option<i64>,
    key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowPacket {
    packet: Packet,
    /// 在 `OldWindow::parts` 里的下标；一个窗口最多 8 个旧片，u8 足够。
    part_pos: u8,
}

#[derive(Clone, Debug)]
struct OldWindow {
    /// 窗口包含的旧片号（旧→新）。
    parts: Vec<u32>,
    video: Vec<WindowPacket>,
    audio: Vec<WindowPacket>,
    /// 窗口是否覆盖了全部保留旧内容（从 `old_parts[0]` 开头到旧尾，未被 15 秒或分片数截断）。
    full: bool,
    /// 旧、新参数已校验一致，且视频编码为 HEVC。
    hevc: bool,
}

#[derive(Clone, Debug)]
struct NewTracks {
    video: Vec<Packet>,
    audio: Vec<Packet>,
    /// 新片媒体超过 15 秒窗口（尾部还有包被裁掉），不能据此确认整段被包含。
    truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PartialPlan {
    old_part: u32,
    dropped_video: u64,
    dropped_audio: u64,
    audio_shift_us: i64,
    overlap_ms: i64,
    video_offset_us: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Analysis {
    Partial(PartialPlan),
    Duplicate,
    Fresh,
    Pending,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartialError {
    /// 匹配包数或有效 DTS 锚点还不够；新进程仍在写时可以等后续包。
    Retry,
    /// 证据冲突、不唯一、越界或时间/音画关系异常。
    Fatal,
}

trait HasPacket {
    fn packet(&self) -> &Packet;
}

impl HasPacket for Packet {
    fn packet(&self) -> &Packet {
        self
    }
}

impl HasPacket for WindowPacket {
    fn packet(&self) -> &Packet {
        &self.packet
    }
}

fn same_content<T: HasPacket, U: HasPacket>(a: &T, b: &U) -> bool {
    a.packet().hash == b.packet().hash
}

fn prefix_function<T: HasPacket>(seq: &[T]) -> Vec<usize> {
    let mut pi = vec![0usize; seq.len()];
    for i in 1..seq.len() {
        let mut j = pi[i - 1];
        while j > 0 && !same_content(&seq[i], &seq[j]) {
            j = pi[j - 1];
        }
        if same_content(&seq[i], &seq[j]) {
            j += 1;
        }
        pi[i] = j;
    }
    pi
}

/// 旧序列后缀与新序列前缀相等的所有正长度（降序）：最长者最先，其余是它的 border。
/// 多于一个长度说明匹配内容有周期性（静止画面、静音等），保守判定为位置不唯一。
fn suffix_overlap_lengths<T: HasPacket, U: HasPacket>(old: &[T], new: &[U]) -> Vec<usize> {
    if old.is_empty() || new.is_empty() {
        return Vec::new();
    }
    let pi = prefix_function(new);
    let n = new.len();
    let m = old.len();
    let mut q = 0usize;
    for (i, pkt) in old.iter().enumerate() {
        while q > 0 && !same_content(pkt, &new[q]) {
            q = pi[q - 1];
        }
        if same_content(pkt, &new[q]) {
            q += 1;
        }
        if q == n && i + 1 < m {
            q = pi[q - 1];
        }
    }
    let mut out = Vec::new();
    let mut len = q;
    while len > 0 {
        out.push(len);
        len = pi[len - 1];
    }
    out
}

/// `pattern` 在 `old` 中所有连续出现位置（允许重叠，升序）。
fn occurrences<T: HasPacket, U: HasPacket>(old: &[T], pattern: &[U]) -> Vec<usize> {
    let n = pattern.len();
    if n == 0 || n > old.len() {
        return Vec::new();
    }
    let pi = prefix_function(pattern);
    let mut out = Vec::new();
    let mut q = 0usize;
    for (i, pkt) in old.iter().enumerate() {
        while q > 0 && !same_content(pkt, &pattern[q]) {
            q = pi[q - 1];
        }
        if same_content(pkt, &pattern[q]) {
            q += 1;
        }
        if q == n {
            out.push(i + 1 - n);
            q = pi[q - 1];
        }
    }
    out
}

/// 校验一个旧分片内匹配包对的 `旧DTS - 新DTS`，返回锚点（该组第一个有效差值）。
/// 任一侧缺 DTS 的包跳过，不拿 PTS 顶替；一个有效包对都没有时返回 None。
fn group_anchor(diffs: &[(usize, i64)], allow_hevc_leading: bool) -> Option<i64> {
    let &(_, first) = diffs.first()?;
    let tolerance = DTS_OFFSET_TOLERANCE_US as u64;
    if diffs
        .iter()
        .all(|&(_, diff)| diff.abs_diff(first) <= tolerance)
    {
        return Some(first);
    }
    if !allow_hevc_leading {
        return None;
    }
    // 后续（匹配位置 >= 2）必须至少有两个有效包对，且彼此稳定在普通容差内。
    let mut stable: Option<i64> = None;
    let mut tail_pairs = 0usize;
    for &(index, diff) in diffs {
        if index < 2 {
            continue;
        }
        match stable {
            Some(anchor) => {
                if diff.abs_diff(anchor) > tolerance {
                    return None;
                }
            }
            None => stable = Some(diff),
        }
        tail_pairs += 1;
    }
    let stable = stable?;
    if tail_pairs < HEVC_STABLE_TAIL_PAIRS {
        return None;
    }
    // 仅匹配位置 0、1 可偏离稳定偏移；缺失 DTS 的位置不因此获得后续位置的豁免。
    for &(index, diff) in diffs {
        if index < 2 && diff.abs_diff(stable) > HEVC_LEADING_DTS_DEVIATION_US as u64 {
            return None;
        }
    }
    // 锚点始终是首个双方都有效的 DTS 差，不能改用稳定值或中位数。
    Some(first)
}

/// 匹配包对的 `旧DTS - 新DTS` 按旧分片分组后的锚点。
/// 同一旧分片内（时间戳连续）偏移必须稳定；跨旧分片时旧时间戳会重置，所以分组比较。
/// `allow_hevc_leading` 仅用于 HEVC 视频轨：前两个匹配位置在满足后续稳定时允许偏差，
/// 但返回的锚点仍是该组第一个有效差值。
fn offsets_by_part(
    old: &[WindowPacket],
    new: &[Packet],
    allow_hevc_leading: bool,
) -> Option<Vec<(u8, i64)>> {
    if old.len() != new.len() {
        return None;
    }
    let mut groups: Vec<(u8, i64)> = Vec::new();
    let mut index = 0usize;
    while index < old.len() {
        let part_pos = old[index].part_pos;
        let mut diffs: Vec<(usize, i64)> = Vec::new();
        while index < old.len() && old[index].part_pos == part_pos {
            if let (Some(old_dts), Some(new_dts)) = (old[index].packet.dts_us, new[index].dts_us) {
                diffs.push((index, old_dts.checked_sub(new_dts)?));
            }
            index += 1;
        }
        if diffs.is_empty() {
            continue;
        }
        let anchor = group_anchor(&diffs, allow_hevc_leading)?;
        groups.push((part_pos, anchor));
    }
    (!groups.is_empty()).then_some(groups)
}

fn first_and_last_dts<T: HasPacket>(packets: &[T]) -> (Option<i64>, Option<i64>) {
    let first = packets.iter().find_map(|p| p.packet().dts_us);
    let last = packets.iter().rev().find_map(|p| p.packet().dts_us);
    (first, last)
}

fn frame_step(matched: &[Packet], next: Option<&Packet>) -> Option<i64> {
    let mut prev: Option<i64> = None;
    let mut last_pair: Option<i64> = None;
    for pkt in matched.iter().chain(next) {
        if let Some(dts) = pkt.dts_us {
            if let Some(prev) = prev {
                let step = dts - prev;
                if step > 0 && step <= 500_000 {
                    last_pair = Some(step);
                }
            }
            prev = Some(dts);
        }
    }
    last_pair
}

/// 新片匹配视频前缀的起始 DTS；HEVC 开头无 DTS 的包用后续帧间隔回推，绝不使用 PTS。
fn video_start_us(matched: &[Packet], next: Option<&Packet>) -> Option<i64> {
    let first_idx = matched.iter().position(|p| p.dts_us.is_some())?;
    let first_dts = matched[first_idx].dts_us?;
    if first_idx == 0 {
        return Some(first_dts);
    }
    let next_dts = matched
        .get(first_idx + 1)
        .and_then(|p| p.dts_us)
        .or_else(|| next.and_then(|p| p.dts_us))?;
    let step = next_dts - first_dts;
    if step > 0 && step <= 500_000 && first_idx <= 4 {
        first_dts.checked_sub(step.checked_mul(first_idx as i64)?)
    } else {
        Some(first_dts)
    }
}

/// 新分片开头重复前缀的媒体时长（微秒），优先用「首个新内容视频包 DTS - 匹配前缀起点」。
fn overlap_duration_us(new_video: &[Packet], lv: usize, old_matched: &[WindowPacket]) -> i64 {
    if lv == 0 || lv > new_video.len() {
        return 0;
    }
    let matched = &new_video[..lv];
    let next = new_video.get(lv);
    let start = video_start_us(matched, next);
    let end = if let Some(dts) = next.and_then(|p| p.dts_us) {
        Some(dts)
    } else {
        matched.last().and_then(|p| {
            let dts = p.dts_us?;
            let dur = p
                .duration_us
                .filter(|d| *d > 0)
                .or_else(|| frame_step(matched, None))
                .unwrap_or(0);
            Some(dts + dur)
        })
    };
    if let (Some(start), Some(end)) = (start, end) {
        if end > start {
            return end - start;
        }
    }
    // 新侧拿不到可用 DTS 时，退而用同一旧片内匹配视频的跨度。
    let first_pos = old_matched.first().map(|p| p.part_pos);
    if first_pos.is_some() && old_matched.iter().all(|p| Some(p.part_pos) == first_pos) {
        let (Some(first), Some(last)) = first_and_last_dts(old_matched) else {
            return 0;
        };
        let last_dur = old_matched
            .last()
            .and_then(|p| p.packet.duration_us)
            .filter(|d| *d > 0)
            .unwrap_or(0);
        return (last + last_dur - first).max(0);
    }
    0
}

fn validate_partial(
    old: &OldWindow,
    new: &NewTracks,
    lv: usize,
    la: usize,
    sv: &[usize],
    sa: &[usize],
) -> Result<PartialPlan, PartialError> {
    let ov = &old.video;
    let oa = &old.audio;
    let nv = &new.video;
    let na = &new.audio;
    if lv == 0 || la == 0 || lv > ov.len() || la > oa.len() || lv > nv.len() || la > na.len() {
        return Err(PartialError::Fatal);
    }
    let kv = ov.len() - lv;
    let ka = oa.len() - la;
    // 后缀候选和旧窗口内出现位置都必须唯一。
    if sv.len() != 1 || sa.len() != 1 {
        return Err(PartialError::Fatal);
    }
    if !ov[kv].packet.key {
        return Err(PartialError::Fatal);
    }
    if occurrences(ov, &nv[..lv]) != [kv] {
        return Err(PartialError::Fatal);
    }
    if occurrences(oa, &na[..la]) != [ka] {
        return Err(PartialError::Fatal);
    }
    // 旧窗口在头部被截断时，不能让匹配吞掉整个窗口（真实重叠可能延伸到窗口之前）。
    if !old.full && (kv == 0 || ka == 0) {
        return Err(PartialError::Fatal);
    }
    let cut_pos_v = ov[kv].part_pos;
    let cut_pos_a = oa[ka].part_pos;
    // 单一切点模型无法表达两轨切在不同旧片，保守拒绝。
    if cut_pos_v != cut_pos_a {
        return Err(PartialError::Fatal);
    }
    let cut_pos = cut_pos_v;

    let Some(gv) = offsets_by_part(&ov[kv..], &nv[..lv], old.hevc) else {
        return Err(PartialError::Retry);
    };
    let Some(ga) = offsets_by_part(&oa[ka..], &na[..la], false) else {
        return Err(PartialError::Retry);
    };
    let Some((_, video_offset_us)) = gv.iter().find(|(pos, _)| *pos == cut_pos).copied() else {
        return Err(PartialError::Retry);
    };
    let Some((_, audio_offset_us)) = ga.iter().find(|(pos, _)| *pos == cut_pos).copied() else {
        return Err(PartialError::Retry);
    };
    let audio_shift_us = audio_offset_us
        .checked_sub(video_offset_us)
        .ok_or(PartialError::Fatal)?;
    if audio_shift_us.abs() > MAX_AUDIO_SHIFT_US {
        return Err(PartialError::Fatal);
    }
    if lv + la < MIN_MATCH_PACKETS {
        return Err(PartialError::Retry);
    }

    let dropped_video = ov[kv..].iter().filter(|p| p.part_pos == cut_pos).count() as u64;
    let dropped_audio = oa[ka..].iter().filter(|p| p.part_pos == cut_pos).count() as u64;
    let old_part = *old.parts.get(cut_pos as usize).ok_or(PartialError::Fatal)?;
    let overlap_ms = ((overlap_duration_us(nv, lv, &ov[kv..]) + 500) / 1000).max(0);
    Ok(PartialPlan {
        old_part,
        dropped_video,
        dropped_audio,
        audio_shift_us,
        overlap_ms,
        video_offset_us,
    })
}

fn validate_duplicate(old: &OldWindow, new: &NewTracks, pv: usize, pa: usize) -> bool {
    let nv = &new.video;
    let na = &new.audio;
    if pv + nv.len() > old.video.len() || pa + na.len() > old.audio.len() {
        return false;
    }
    // 旧窗口头部被截断且匹配从窗口第一包开始时，窗口外可能还有同内容，位置不唯一。
    if !old.full && (pv == 0 || pa == 0) {
        return false;
    }
    if !old.video[pv].packet.key {
        return false;
    }
    if nv.len() + na.len() < MIN_MATCH_PACKETS {
        return false;
    }
    let Some(gv) = offsets_by_part(&old.video[pv..pv + nv.len()], nv, old.hevc) else {
        return false;
    };
    let Some(ga) = offsets_by_part(&old.audio[pa..pa + na.len()], na, false) else {
        return false;
    };
    let (Some((_, v0)), Some((_, a0))) = (gv.first(), ga.first()) else {
        return false;
    };
    a0.abs_diff(*v0) <= MAX_AUDIO_SHIFT_US as u64
}

#[cfg(test)]
fn classify(old: &OldWindow, new: &NewTracks, closed: bool) -> Analysis {
    classify_with_reason(old, new, closed).0
}

fn old_contains_track(old: &[WindowPacket], new: &[Packet], old_full: bool) -> bool {
    if new.is_empty() {
        return false;
    }
    let positions = occurrences(old, new);
    if positions.is_empty() {
        return false;
    }
    // 旧窗口头部被截断时，只能从窗口首包对齐的位置可能还有窗口外同内容，
    // 闭合规则会永久拒绝该位置，不能据此改成无限等待。
    old_full || positions.iter().any(|&pos| pos > 0)
}

/// 新片仍在写入且未被 15 秒窗口截断时，ffprobe 可能把文件末尾尚未写完的最后一个包
/// 也输出并计入哈希。去掉任一轨或两轨最后 1 个包后，若两轨都可能完整落在旧窗口内，
/// 当前前缀就不能作为确定结论（Unknown/Fresh 或仅凭半包判 Partial），需要等更多字节
/// 或进程关闭后再按完整规则复核。去尾后为空的轨道不计为完整包含证据。
fn tail_packet_may_be_incomplete_contained(old: &OldWindow, new: &NewTracks) -> bool {
    if new.truncated || new.video.is_empty() || new.audio.is_empty() {
        return false;
    }
    let nv = &new.video;
    let na = &new.audio;
    let video_full = nv.as_slice();
    let audio_full = na.as_slice();
    let video_trimmed = (nv.len() > 1).then(|| &nv[..nv.len() - 1]);
    let audio_trimmed = (na.len() > 1).then(|| &na[..na.len() - 1]);
    let mut candidates: [Option<(&[Packet], &[Packet])>; 3] = [None; 3];
    if let Some(video) = video_trimmed {
        candidates[0] = Some((video, audio_full));
    }
    if let Some(audio) = audio_trimmed {
        candidates[1] = Some((video_full, audio));
    }
    if let (Some(video), Some(audio)) = (video_trimmed, audio_trimmed) {
        candidates[2] = Some((video, audio));
    }
    candidates.into_iter().flatten().any(|(video, audio)| {
        old_contains_track(&old.video, video, old.full)
            && old_contains_track(&old.audio, audio, old.full)
    })
}

fn classify_with_reason(
    old: &OldWindow,
    new: &NewTracks,
    closed: bool,
) -> (Analysis, Option<&'static str>) {
    if old.video.is_empty() || old.audio.is_empty() {
        return (Analysis::Unknown, Some(reasons::MISSING_TRACK));
    }
    if new.video.is_empty() || new.audio.is_empty() {
        return if closed {
            (Analysis::Unknown, Some(reasons::MISSING_TRACK))
        } else {
            (Analysis::Pending, None)
        };
    }
    // 新段必须从可独立解码的关键帧开始，否则不能把重放前缀留在新段。
    if !new.video[0].key {
        return (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS));
    }
    let result = classify_nonempty_tracks(old, new, closed);
    if !closed
        && matches!(
            &result.0,
            Analysis::Unknown | Analysis::Fresh | Analysis::Partial(_)
        )
        && tail_packet_may_be_incomplete_contained(old, new)
    {
        return (Analysis::Pending, None);
    }
    result
}

fn classify_nonempty_tracks(
    old: &OldWindow,
    new: &NewTracks,
    closed: bool,
) -> (Analysis, Option<&'static str>) {
    let ov = &old.video;
    let oa = &old.audio;
    let nv = &new.video;
    let na = &new.audio;

    let sv = suffix_overlap_lengths(ov, nv);
    let sa = suffix_overlap_lengths(oa, na);
    let lv = sv.first().copied().unwrap_or(0);
    let la = sa.first().copied().unwrap_or(0);
    let partial_v = lv > 0;
    let partial_a = la > 0;
    let new_content_v = partial_v && lv < nv.len();
    let new_content_a = partial_a && la < na.len();

    // 整段新轨在旧窗口中的连续出现位置：用于 Duplicate / 生长中的包含候选。
    let occ_v = occurrences(ov, nv);
    let occ_a = occurrences(oa, na);
    let evidence_v = partial_v || !occ_v.is_empty();
    let evidence_a = partial_a || !occ_a.is_empty();

    if closed {
        if partial_v && partial_a && (new_content_v || new_content_a) {
            return match validate_partial(old, new, lv, la, &sv, &sa) {
                Ok(plan) => (Analysis::Partial(plan), None),
                Err(_) => (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS)),
            };
        }
        if new_content_v || new_content_a {
            // 只有一条轨重放到旧尾，另一条轨不匹配：音画冲突，不能裁剪。
            return (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS));
        }
        if new.truncated {
            // 窗口外还有新包：只有两轨都完全无匹配证据时才能确认是全新内容。
            return if !evidence_v && !evidence_a {
                (Analysis::Fresh, None)
            } else {
                (Analysis::Unknown, Some(reasons::NO_COMPARABLE_RANGE))
            };
        }
        let cv = (occ_v.len() == 1).then(|| occ_v[0]);
        let ca = (occ_a.len() == 1).then(|| occ_a[0]);
        if let (Some(pv), Some(pa)) = (cv, ca) {
            return if validate_duplicate(old, new, pv, pa) {
                (Analysis::Duplicate, None)
            } else {
                (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS))
            };
        }
        if evidence_v || evidence_a {
            return (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS));
        }
        return (Analysis::Fresh, None);
    }

    // 新进程仍在写：已成立的重放 + 新内容可以立即判 Partial（切点不会随新包增加而改变）。
    if partial_v && partial_a && (new_content_v || new_content_a) {
        return match validate_partial(old, new, lv, la, &sv, &sa) {
            Ok(plan) => (Analysis::Partial(plan), None),
            Err(PartialError::Retry) if !new.truncated => (Analysis::Pending, None),
            Err(_) => (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS)),
        };
    }
    if new_content_v || new_content_a {
        // 一条轨已重放到旧尾并出现新内容，另一条轨仍在旧内容内部重放时可再等。
        let other_in_progress = if new_content_v {
            !occ_a.is_empty()
        } else {
            !occ_v.is_empty()
        };
        return if other_in_progress && !new.truncated {
            (Analysis::Pending, None)
        } else {
            (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS))
        };
    }
    if evidence_v && evidence_a {
        // 两轨当前都完整落在旧内容/旧尾里，尚无新内容：继续等。
        return if new.truncated {
            (Analysis::Unknown, Some(reasons::NO_COMPARABLE_RANGE))
        } else {
            (Analysis::Pending, None)
        };
    }
    if evidence_v || evidence_a {
        // 只有一轨还能与旧内容对齐，另一轨已无法继续匹配：冲突。
        return (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS));
    }
    // 两轨当前前缀都不能在任何位置继续匹配旧内容，后续追加也不会改变前缀：确认为新内容。
    (Analysis::Fresh, None)
}

// ---------------------------------------------------------------------------
// 有界 ffprobe 读取
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeError {
    Spawn,
    Timeout,
    Limit,
    Cancelled,
    Output,
    Status,
    MissingTrack,
    NoRange,
    CodecMismatch,
    OffsetOrAmbiguous,
}

impl ProbeError {
    /// 新片仍在写入时，输出解析/非零退出可能是半成品导致的暂时现象。
    fn transient_while_growing(self) -> bool {
        matches!(self, ProbeError::Output | ProbeError::Status)
    }
}

fn probe_reason(err: ProbeError, deadline: tokio::time::Instant) -> &'static str {
    match err {
        ProbeError::Timeout if tokio::time::Instant::now() >= deadline => reasons::TOTAL_TIMEOUT,
        ProbeError::MissingTrack => reasons::MISSING_TRACK,
        ProbeError::NoRange => reasons::NO_COMPARABLE_RANGE,
        ProbeError::CodecMismatch => reasons::CODEC_MISMATCH,
        ProbeError::OffsetOrAmbiguous => reasons::OFFSET_OR_AMBIGUOUS,
        ProbeError::Timeout
        | ProbeError::Spawn
        | ProbeError::Limit
        | ProbeError::Cancelled
        | ProbeError::Output
        | ProbeError::Status => reasons::TOOL_FAILED,
    }
}

fn meta_reason(err: ProbeError, deadline: tokio::time::Instant) -> &'static str {
    match err {
        ProbeError::Output => reasons::MISSING_TRACK,
        other => probe_reason(other, deadline),
    }
}

#[derive(Default)]
struct ProbeMetrics {
    queue_us: AtomicU64,
}

impl ProbeMetrics {
    fn add_queue(&self, wait: Duration) {
        let us = wait.as_micros().min(u64::MAX as u128) as u64;
        self.queue_us.fetch_add(us, Ordering::Relaxed);
    }

    fn queue_ms(&self) -> i64 {
        (self.queue_us.load(Ordering::Relaxed) / 1_000).min(i64::MAX as u64) as i64
    }
}

struct ProbeInvocation<'a> {
    probe: &'a str,
    args: Vec<OsString>,
    /// 需要从文件指定字节区间流式喂给子进程 stdin（旧片尾部切片）。
    stdin_range: Option<(PathBuf, u64, u64)>,
    deadline: tokio::time::Instant,
    max_bytes: usize,
    max_lines: usize,
    metrics: &'a ProbeMetrics,
}

async fn run_probe_lines(
    inv: ProbeInvocation<'_>,
    mut on_line: impl FnMut(&str) -> Result<(), ProbeError>,
) -> Result<(), ProbeError> {
    if crate::process::probes_stopped() || crate::process::shutting_down() {
        return Err(ProbeError::Cancelled);
    }
    let queue_started = Instant::now();
    let acquired = tokio::time::timeout_at(inv.deadline, PROBE_SLOTS.acquire()).await;
    inv.metrics.add_queue(queue_started.elapsed());
    let _permit = acquired
        .map_err(|_| ProbeError::Timeout)?
        .map_err(|_| ProbeError::Cancelled)?;

    let mut command = crate::process::background_async(inv.probe);
    command
        .args(&inv.args)
        .stdin(if inv.stdin_range.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| ProbeError::Spawn)?;
    crate::process::track_child(&child);
    let stdout = child.stdout.take().ok_or(ProbeError::Spawn)?;

    let writer = if let Some((path, start, end)) = inv.stdin_range {
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.start_kill();
            return Err(ProbeError::Spawn);
        };
        Some(tokio::spawn(async move {
            let Ok(mut file) = tokio::fs::File::open(&path).await else {
                return;
            };
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return;
            }
            let mut limited = file.take(end.saturating_sub(start));
            let _ = tokio::io::copy(&mut limited, &mut stdin).await;
            let _ = stdin.shutdown().await;
        }))
    } else {
        None
    };

    let deadline = inv.deadline;
    let max_bytes = inv.max_bytes;
    let max_lines = inv.max_lines;
    let work = async {
        let mut reader = BufReader::with_capacity(16 * 1024, stdout);
        let mut bytes = 0usize;
        let mut lines = 0usize;
        let mut buf = Vec::with_capacity(256);
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .await
                .map_err(|_| ProbeError::Status)?;
            if n == 0 {
                break;
            }
            bytes = bytes.saturating_add(n);
            lines += 1;
            if bytes > max_bytes || lines > max_lines || n > MAX_LINE_BYTES {
                return Err(ProbeError::Limit);
            }
            let text = String::from_utf8_lossy(&buf);
            let text = text.trim_end_matches(['\r', '\n']);
            if !text.is_empty() {
                on_line(text)?;
            }
        }
        let status = child.wait().await.map_err(|_| ProbeError::Status)?;
        if status.success() {
            Ok(())
        } else {
            Err(ProbeError::Status)
        }
    };
    let result = match tokio::time::timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(ProbeError::Timeout),
    };
    if result.is_err() {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    if let Some(handle) = writer {
        handle.abort();
        let _ = handle.await;
    }
    result
}

fn command_deadline(deadline: tokio::time::Instant, limit: Duration) -> tokio::time::Instant {
    deadline.min(tokio::time::Instant::now() + limit)
}

fn os(value: &str) -> OsString {
    OsString::from(value)
}

async fn run_collect(
    probe: &str,
    args: Vec<OsString>,
    deadline: tokio::time::Instant,
    max_bytes: usize,
    max_lines: usize,
    metrics: &ProbeMetrics,
) -> Result<Vec<u8>, ProbeError> {
    let mut out = Vec::new();
    run_probe_lines(
        ProbeInvocation {
            probe,
            args,
            stdin_range: None,
            deadline,
            max_bytes,
            max_lines,
            metrics,
        },
        |line| {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
            Ok(())
        },
    )
    .await?;
    Ok(out)
}

// ---------------------------- 元数据 ----------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct VideoParams {
    codec: String,
    profile: String,
    width: u64,
    height: u64,
    pix_fmt: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AudioParams {
    codec: String,
    profile: String,
    sample_rate: u64,
    channels: u64,
    channel_layout: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodecParams {
    video: VideoParams,
    audio: AudioParams,
}

#[derive(Clone, Debug)]
struct Meta {
    video_idx: u32,
    audio_idx: u32,
    params: CodecParams,
}

fn json_str(value: &serde_json::Value, key: &str) -> String {
    match value.get(key) {
        Some(serde_json::Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn json_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    match value.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

fn parse_meta_json(bytes: &[u8]) -> Option<Meta> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let streams = value.get("streams")?.as_array()?;
    let mut video = None;
    let mut audio = None;
    for stream in streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if codec_type == "video" && video.is_none() {
            let index = json_u64(stream, "index")? as u32;
            let codec = json_str(stream, "codec_name");
            let pix_fmt = json_str(stream, "pix_fmt");
            let width = json_u64(stream, "width")?;
            let height = json_u64(stream, "height")?;
            if codec.is_empty() || pix_fmt.is_empty() || width == 0 || height == 0 {
                return None;
            }
            video = Some((
                index,
                VideoParams {
                    codec,
                    profile: json_str(stream, "profile"),
                    width,
                    height,
                    pix_fmt,
                },
            ));
        } else if codec_type == "audio" && audio.is_none() {
            let index = json_u64(stream, "index")? as u32;
            let codec = json_str(stream, "codec_name");
            let sample_rate = json_u64(stream, "sample_rate")?;
            let channels = json_u64(stream, "channels")?;
            if codec.is_empty() || sample_rate == 0 || channels == 0 {
                return None;
            }
            audio = Some((
                index,
                AudioParams {
                    codec,
                    profile: json_str(stream, "profile"),
                    sample_rate,
                    channels,
                    channel_layout: json_str(stream, "channel_layout"),
                },
            ));
        }
    }
    let (video_idx, video_params) = video?;
    let (audio_idx, audio_params) = audio?;
    Some(Meta {
        video_idx,
        audio_idx,
        params: CodecParams {
            video: video_params,
            audio: audio_params,
        },
    })
}

async fn probe_meta(
    probe: &str,
    file: &Path,
    deadline: tokio::time::Instant,
    metrics: &ProbeMetrics,
) -> Result<Meta, ProbeError> {
    let args = vec![
        os("-v"),
        os("error"),
        os("-hide_banner"),
        os("-f"),
        os("mpegts"),
        os("-show_entries"),
        os("stream=index,codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels,channel_layout"),
        os("-of"),
        os("json"),
        file.as_os_str().to_os_string(),
    ];
    let bytes = run_collect(
        probe,
        args,
        command_deadline(deadline, META_TIMEOUT),
        512 * 1024,
        4096,
        metrics,
    )
    .await?;
    parse_meta_json(&bytes).ok_or(ProbeError::Output)
}

// ---------------------------- 包输出 ----------------------------

fn parse_seconds_us(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let (negative, digits) = match raw.as_bytes()[0] {
        b'-' => (true, &raw[1..]),
        b'+' => (false, &raw[1..]),
        _ => (false, raw),
    };
    let (whole, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut micros: i64 = 0;
    let mut scale: i64 = 100_000;
    let mut round_up = false;
    for (i, b) in frac.bytes().enumerate() {
        let digit = (b - b'0') as i64;
        if i < 6 {
            micros += digit * scale;
            scale /= 10;
        } else if i == 6 {
            round_up = digit >= 5;
        }
    }
    if round_up {
        micros += 1;
    }
    let total = whole.checked_mul(1_000_000)?.checked_add(micros)?;
    Some(if negative { -total } else { total })
}

fn decode_hex32(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = raw.as_bytes();
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// 解析一行 `-of compact=p=0` 包输出：`stream_index=..|dts_time=..|duration_time=..|flags=..|data_hash=SHA256:..`。
fn parse_packet_line(line: &str) -> Result<(u32, Packet), ProbeError> {
    let mut stream_index = None;
    let mut dts_raw: Option<&str> = None;
    let mut duration_raw: Option<&str> = None;
    let mut flags: Option<&str> = None;
    let mut data_hash: Option<&str> = None;
    for part in line.split('|') {
        let Some((key, value)) = part.split_once('=') else {
            return Err(ProbeError::Output);
        };
        match key.trim() {
            "stream_index" => {
                stream_index = Some(
                    value
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| ProbeError::Output)?,
                );
            }
            "dts_time" => dts_raw = Some(value),
            "duration_time" => duration_raw = Some(value),
            "flags" => flags = Some(value),
            "data_hash" => data_hash = Some(value),
            _ => {}
        }
    }
    let stream_index = stream_index.ok_or(ProbeError::Output)?;
    let flags = flags.ok_or(ProbeError::Output)?;
    let hash_raw = data_hash.ok_or(ProbeError::Output)?;
    let hex = hash_raw
        .rsplit_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(hash_raw)
        .trim();
    let hash = decode_hex32(hex).ok_or(ProbeError::Output)?;
    let dts_us = dts_raw.and_then(parse_seconds_us);
    let duration_us = duration_raw.and_then(parse_seconds_us);
    Ok((
        stream_index,
        Packet {
            hash,
            dts_us,
            duration_us,
            key: flags.contains('K'),
        },
    ))
}

fn packet_args(file: Option<&Path>) -> Vec<OsString> {
    let mut args = vec![
        os("-v"),
        os("error"),
        os("-hide_banner"),
        os("-f"),
        os("mpegts"),
    ];
    if file.is_some() {
        args.push(os("-read_intervals"));
        args.push(os(&format!("%+{NEW_READ_INTERVAL_SECS}")));
    }
    args.extend(
        [
            "-show_entries",
            "packet=stream_index,dts_time,duration_time,flags,data_hash",
            "-show_data_hash",
            "sha256",
            "-of",
            "compact=p=0",
        ]
        .into_iter()
        .map(os),
    );
    match file {
        Some(file) => args.push(file.as_os_str().to_os_string()),
        None => args.push(os("pipe:0")),
    }
    args
}

#[derive(Default)]
struct RawTracks {
    video: Vec<Packet>,
    audio: Vec<Packet>,
}

impl RawTracks {
    fn first_dts_us(&self) -> Option<i64> {
        [
            self.video.iter().find_map(|p| p.dts_us),
            self.audio.iter().find_map(|p| p.dts_us),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// 旧片尾端参考时间：两轨最后一个带 DTS 的包加其 duration（若有）。
    fn end_ref_us(&self) -> Option<i64> {
        let tail = |packets: &[Packet]| -> Option<i64> {
            let last = packets.iter().rev().find(|p| p.dts_us.is_some())?;
            let dur = last.duration_us.filter(|d| *d > 0).unwrap_or(0);
            last.dts_us?.checked_add(dur)
        };
        [tail(&self.video), tail(&self.audio)]
            .into_iter()
            .flatten()
            .max()
    }
}

async fn probe_packets(
    probe: &str,
    file: Option<&Path>,
    stdin_range: Option<(PathBuf, u64, u64)>,
    meta: &Meta,
    deadline: tokio::time::Instant,
    metrics: &ProbeMetrics,
) -> Result<RawTracks, ProbeError> {
    let mut tracks = RawTracks::default();
    let result = run_probe_lines(
        ProbeInvocation {
            probe,
            args: packet_args(file),
            stdin_range,
            deadline: command_deadline(deadline, PACKET_TIMEOUT),
            max_bytes: MAX_PROBE_BYTES,
            max_lines: MAX_PROBE_LINES,
            metrics,
        },
        |line| {
            // 兼容可能出现的 packet 前缀，例如 `packet=stream_index=..`。
            let line = line.strip_prefix("packet=").unwrap_or(line);
            let (stream_index, packet) = parse_packet_line(line)?;
            let target = if stream_index == meta.video_idx {
                Some(&mut tracks.video)
            } else if stream_index == meta.audio_idx {
                Some(&mut tracks.audio)
            } else {
                None
            };
            if let Some(target) = target {
                if target.len() >= MAX_RAW_PACKETS_PER_TRACK {
                    return Err(ProbeError::Limit);
                }
                target.push(packet);
            }
            Ok(())
        },
    )
    .await;
    result?;
    Ok(tracks)
}

fn next_tail_budget(budget: u64, remaining_us: i64, coverage_us: i64) -> u64 {
    let doubled = budget.saturating_mul(2).min(MAX_TAIL_BYTES);
    if coverage_us <= 0 {
        return doubled;
    }
    let need = (budget as u128).saturating_mul(remaining_us.max(1) as u128) / (coverage_us as u128);
    let padded = (need as u64)
        .saturating_add((need as u64) / 4)
        .saturating_add(1024 * 1024);
    padded.max(doubled).min(MAX_TAIL_BYTES)
}

/// 从旧片尾部按字节预算流式读取，预算不够覆盖 `remaining_us` 时按实测码率增大后重读。
/// 返回原始两轨包与切片在文件中的起始字节偏移（0 表示从片头读起）。
async fn probe_old_part_slice(
    probe: &str,
    file: &Path,
    meta: &Meta,
    remaining_us: i64,
    deadline: tokio::time::Instant,
    metrics: &ProbeMetrics,
) -> Result<(RawTracks, u64), ProbeError> {
    let len = tokio::fs::metadata(file)
        .await
        .map_err(|_| ProbeError::NoRange)?
        .len();
    if len < TS_PACKET_BYTES {
        return Err(ProbeError::NoRange);
    }
    let usable = len - (len % TS_PACKET_BYTES);
    let mut budget = INITIAL_TAIL_BYTES.min(usable);
    loop {
        let start = (usable.saturating_sub(budget) / TS_PACKET_BYTES) * TS_PACKET_BYTES;
        let raw = probe_packets(
            probe,
            None,
            Some((file.to_path_buf(), start, usable)),
            meta,
            deadline,
            metrics,
        )
        .await?;
        let has_both = !raw.video.is_empty() && !raw.audio.is_empty();
        let coverage = match (raw.first_dts_us(), raw.end_ref_us()) {
            (Some(first), Some(end)) => (end - first).max(0),
            _ => -1,
        };
        let enough = has_both && coverage.saturating_add(TAIL_SLACK_US) >= remaining_us;
        if enough {
            return Ok((raw, start));
        }
        if start == 0 {
            // 已经从前向后读完整片：不是预算问题，按真实片长接受。
            return if has_both {
                Ok((raw, 0))
            } else if raw.video.is_empty() && raw.audio.is_empty() {
                Err(ProbeError::NoRange)
            } else {
                Err(ProbeError::MissingTrack)
            };
        }
        if budget >= MAX_TAIL_BYTES || budget >= usable {
            return Err(ProbeError::Limit);
        }
        let next = next_tail_budget(budget, remaining_us, coverage).min(usable);
        if next <= budget {
            return Err(ProbeError::Limit);
        }
        budget = next;
    }
}

fn validate_monotonic(packets: &[Packet], allow_missing_leading: bool) -> bool {
    let mut prev: Option<i64> = None;
    for pkt in packets {
        match pkt.dts_us {
            Some(dts) => {
                if let Some(prev) = prev {
                    if dts <= prev || dts - prev > MAX_DTS_GAP_US {
                        return false;
                    }
                }
                prev = Some(dts);
            }
            None => {
                if !allow_missing_leading || prev.is_some() {
                    return false;
                }
            }
        }
    }
    true
}

/// 把原始旧片尾部裁到最近 `remaining_us` 微秒（另加 0.1 秒边界余量）。
/// 返回 (视频包, 音频包, 是否截掉了片头或字节切片未从片头开始, 本片覆盖的窗口时长)。
fn trim_old_tail(
    raw: RawTracks,
    slice_start: u64,
    remaining_us: i64,
) -> (Vec<Packet>, Vec<Packet>, bool, i64) {
    let Some(end_ref) = raw.end_ref_us() else {
        return (Vec::new(), Vec::new(), true, 0);
    };
    let cutoff = end_ref.saturating_sub(remaining_us.saturating_add(TAIL_SLACK_US));
    let trim_track = |packets: Vec<Packet>| -> (Vec<Packet>, bool) {
        let Some(first_valid) = packets.iter().find_map(|p| p.dts_us) else {
            return (Vec::new(), true);
        };
        if cutoff <= first_valid {
            return (packets, false);
        }
        let keep_from = packets
            .iter()
            .position(|p| p.dts_us.is_some_and(|dts| dts >= cutoff));
        match keep_from {
            Some(index) => (packets[index..].to_vec(), true),
            None => (Vec::new(), true),
        }
    };
    let (video, tv) = trim_track(raw.video);
    let (audio, ta) = trim_track(raw.audio);
    let trimmed = tv || ta || slice_start > 0;
    let coverage_us = if trimmed {
        remaining_us.max(0)
    } else {
        let first = [
            video.iter().find_map(|p| p.dts_us),
            audio.iter().find_map(|p| p.dts_us),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(end_ref);
        (end_ref - first).max(0)
    };
    (video, audio, trimmed, coverage_us)
}

/// 新片头部按最早有效 DTS 起算裁到 15 秒；有包被裁掉说明新片媒体长度超过窗口。
fn trim_new_head(raw: RawTracks) -> NewTracks {
    let Some(start_ref) = raw.first_dts_us() else {
        return NewTracks {
            video: Vec::new(),
            audio: Vec::new(),
            truncated: false,
        };
    };
    let cutoff = start_ref.saturating_add(WINDOW_US);
    let trim = |packets: Vec<Packet>| -> (Vec<Packet>, bool) {
        let mut dropped = false;
        let kept: Vec<Packet> = packets
            .into_iter()
            .filter(|p| match p.dts_us {
                Some(dts) if dts > cutoff => {
                    dropped = true;
                    false
                }
                _ => true,
            })
            .collect();
        (kept, dropped)
    };
    let (video, dv) = trim(raw.video);
    let (audio, da) = trim(raw.audio);
    NewTracks {
        video,
        audio,
        truncated: dv || da,
    }
}

// ---------------------------- 缺省流计数 ----------------------------

fn parse_counts_json(bytes: &[u8]) -> Option<(u64, u64)> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let streams = value.get("streams")?.as_array()?;
    let mut video = None;
    let mut audio = None;
    for stream in streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if codec_type == "video" && video.is_none() {
            video = json_u64(stream, "nb_read_packets");
        } else if codec_type == "audio" && audio.is_none() {
            audio = json_u64(stream, "nb_read_packets");
        }
    }
    Some((video?, audio?))
}

async fn probe_counts(
    probe: &str,
    file: &Path,
    deadline: tokio::time::Instant,
    metrics: &ProbeMetrics,
) -> Result<(u64, u64), ProbeError> {
    let args = vec![
        os("-v"),
        os("error"),
        os("-hide_banner"),
        os("-f"),
        os("mpegts"),
        os("-count_packets"),
        os("-show_entries"),
        os("stream=index,codec_type,nb_read_packets"),
        os("-of"),
        os("json"),
        file.as_os_str().to_os_string(),
    ];
    let bytes = run_collect(
        probe,
        args,
        command_deadline(deadline, COUNT_TIMEOUT),
        512 * 1024,
        4096,
        metrics,
    )
    .await?;
    parse_counts_json(&bytes).ok_or(ProbeError::Output)
}

// ---------------------------------------------------------------------------
// inspect 主流程
// ---------------------------------------------------------------------------

fn part_path(path: &Path, index: u32) -> PathBuf {
    PathBuf::from(crate::segment::part_name(path, index))
}

/// 读取旧保留内容尾部 15 秒窗口。失败（工具/参数/时间戳/资源不足）统一返回 Err。
async fn build_old_window(
    probe: &str,
    path: &Path,
    old_parts: &[u32],
    meta: &Meta,
    deadline: tokio::time::Instant,
    metrics: &ProbeMetrics,
) -> Result<OldWindow, ProbeError> {
    let mut collected_rev = Vec::new();
    let mut remaining_us = WINDOW_US;
    let mut full = true;
    let mut idx = old_parts.len();
    while idx > 0 && remaining_us > 0 {
        if collected_rev.len() >= MAX_OLD_PARTS {
            full = false;
            break;
        }
        idx -= 1;
        let part_num = old_parts[idx];
        let file = part_path(path, part_num);
        let part_meta = match probe_meta(probe, &file, deadline, metrics).await {
            Ok(meta) => meta,
            Err(ProbeError::Output) => return Err(ProbeError::MissingTrack),
            Err(err) => return Err(err),
        };
        if part_meta.params != meta.params {
            return Err(ProbeError::CodecMismatch);
        }
        let (raw, slice_start) =
            probe_old_part_slice(probe, &file, &part_meta, remaining_us, deadline, metrics).await?;
        let (video, audio, trimmed, coverage_us) = trim_old_tail(raw, slice_start, remaining_us);
        if video.is_empty() || audio.is_empty() {
            return if video.is_empty() && audio.is_empty() {
                Err(ProbeError::NoRange)
            } else {
                Err(ProbeError::MissingTrack)
            };
        }
        if !validate_monotonic(&video, true) || !validate_monotonic(&audio, false) {
            return Err(ProbeError::OffsetOrAmbiguous);
        }
        collected_rev.push((part_num, video, audio));
        if trimmed {
            full = false;
            remaining_us = 0;
        } else if remaining_us > coverage_us {
            remaining_us -= coverage_us.max(0);
            // 若 idx == 0，说明全部旧片都已完整纳入窗口，full 保持 true。
        } else {
            remaining_us = 0;
            if idx > 0 {
                full = false;
            }
        }
    }
    if remaining_us > 0 && idx > 0 {
        full = false;
    }
    if collected_rev.is_empty() {
        return Err(ProbeError::NoRange);
    }
    collected_rev.reverse();
    let parts: Vec<u32> = collected_rev.iter().map(|(part, ..)| *part).collect();
    let mut video = Vec::new();
    let mut audio = Vec::new();
    for (pos, (_, v, a)) in collected_rev.into_iter().enumerate() {
        let part_pos = pos as u8;
        video.extend(
            v.into_iter()
                .map(|packet| WindowPacket { packet, part_pos }),
        );
        audio.extend(
            a.into_iter()
                .map(|packet| WindowPacket { packet, part_pos }),
        );
    }
    if video.is_empty() || audio.is_empty() {
        return if video.is_empty() && audio.is_empty() {
            Err(ProbeError::NoRange)
        } else {
            Err(ProbeError::MissingTrack)
        };
    }
    Ok(OldWindow {
        parts,
        video,
        audio,
        full,
        hevc: meta.params.video.codec == "hevc",
    })
}

/// 当前路径下是否已有编号大于 `new_part` 的分片；目录读取失败返回 None（按不可确认处理）。
fn has_later_part(path: &Path, new_part: u32) -> Option<bool> {
    let parts = crate::segment::try_collect_parts(path).ok()?;
    Some(
        parts
            .iter()
            .filter_map(|part| crate::segment::part_index(part))
            .any(|index| index > new_part),
    )
}

fn decided(decision: Decision) -> (Decision, Option<&'static str>) {
    (decision, None)
}

fn unknown(reason: &'static str) -> (Decision, Option<&'static str>) {
    (Decision::Unknown, Some(reason))
}

async fn inspect_with_probe(
    path: &Path,
    old_parts: &[u32],
    new_part: u32,
    closed: bool,
    probe: &str,
    metrics: &ProbeMetrics,
) -> (Decision, Option<&'static str>) {
    if old_parts.is_empty()
        || old_parts.contains(&new_part)
        || !old_parts.windows(2).all(|pair| pair[0] < pair[1])
    {
        return unknown(reasons::NO_COMPARABLE_RANGE);
    }
    let deadline = tokio::time::Instant::now() + TOTAL_TIMEOUT;
    let new_file = part_path(path, new_part);

    match tokio::fs::metadata(&new_file).await {
        Ok(meta) if meta.len() > 0 => {}
        Ok(_) => {
            return if closed {
                unknown(reasons::NO_COMPARABLE_RANGE)
            } else {
                decided(Decision::Pending)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return if closed {
                unknown(reasons::NO_COMPARABLE_RANGE)
            } else {
                decided(Decision::Pending)
            };
        }
        Err(_) => return unknown(reasons::NO_COMPARABLE_RANGE),
    }

    let new_meta = match probe_meta(probe, &new_file, deadline, metrics).await {
        Ok(meta) => meta,
        Err(err) if !closed && err.transient_while_growing() => return decided(Decision::Pending),
        Err(err) => return unknown(meta_reason(err, deadline)),
    };
    let raw_new = match probe_packets(probe, Some(&new_file), None, &new_meta, deadline, metrics)
        .await
    {
        Ok(raw) => raw,
        Err(err) if !closed && err.transient_while_growing() => return decided(Decision::Pending),
        Err(err) => return unknown(probe_reason(err, deadline)),
    };
    let new_tracks = trim_new_head(raw_new);
    if new_tracks.video.is_empty() || new_tracks.audio.is_empty() {
        return if closed {
            unknown(reasons::MISSING_TRACK)
        } else {
            decided(Decision::Pending)
        };
    }
    if !validate_monotonic(&new_tracks.video, true) || !validate_monotonic(&new_tracks.audio, false)
    {
        return unknown(reasons::OFFSET_OR_AMBIGUOUS);
    }

    let old = match build_old_window(probe, path, old_parts, &new_meta, deadline, metrics).await {
        Ok(old) => old,
        Err(err) => return unknown(probe_reason(err, deadline)),
    };

    let (analysis, unknown_reason) = classify_with_reason(&old, &new_tracks, closed);
    match analysis {
        Analysis::Partial(plan) => {
            let old_file = part_path(path, plan.old_part);
            let (total_video, total_audio) =
                match probe_counts(probe, &old_file, deadline, metrics).await {
                    Ok(counts) => counts,
                    Err(err) => return unknown(probe_reason(err, deadline)),
                };
            if plan.dropped_video > total_video || plan.dropped_audio > total_audio {
                return unknown(reasons::OFFSET_OR_AMBIGUOUS);
            }
            let keep_video = total_video - plan.dropped_video;
            let keep_audio = total_audio - plan.dropped_audio;
            // 合并端把 keep 任一为 0 的旧片整片跳过：只有两轨都保留 0 个包（切点在片首）
            // 才等价；只有一轨为 0 时单一切点模型无法安全表达，交给调用方保留原样。
            if (keep_video == 0) != (keep_audio == 0) {
                return unknown(reasons::OFFSET_OR_AMBIGUOUS);
            }
            (
                Decision::Partial(Cut {
                    old_part: plan.old_part,
                    keep_video,
                    keep_audio,
                    new_part,
                    audio_shift_us: plan.audio_shift_us,
                    overlap_ms: plan.overlap_ms,
                    video_offset_us: plan.video_offset_us,
                }),
                None,
            )
        }
        Analysis::Duplicate => {
            // 新进程若已轮转到后继普通分片，调用方会按范围跳过整个区间；
            // 只确认了当前分片重复，不能据此吞掉未检查的后继分片。
            match has_later_part(path, new_part) {
                Some(false) => decided(Decision::Duplicate),
                _ => unknown(reasons::NO_COMPARABLE_RANGE),
            }
        }
        Analysis::Fresh => decided(Decision::Fresh),
        Analysis::Pending => decided(Decision::Pending),
        Analysis::Unknown => unknown(unknown_reason.unwrap_or(reasons::OFFSET_OR_AMBIGUOUS)),
    }
}

#[cfg(test)]
mod hevc_tests {
    use super::*;

    fn packet(id: u8, dts_us: Option<i64>, key: bool) -> Packet {
        Packet {
            hash: [id; 32],
            dts_us,
            duration_us: Some(40_000),
            key,
        }
    }

    /// 按给定 `旧DTS - 新DTS` 构造同一旧分片内内容逐包匹配的两轨片段。
    fn pairs(diffs: &[i64]) -> (Vec<WindowPacket>, Vec<Packet>) {
        let mut old = Vec::with_capacity(diffs.len());
        let mut new = Vec::with_capacity(diffs.len());
        for (i, &diff) in diffs.iter().enumerate() {
            let old_dts = 1_000_000 + i as i64 * 50_000;
            let new_dts = old_dts - diff;
            old.push(WindowPacket {
                packet: packet(i as u8, Some(old_dts), i == 0),
                part_pos: 0,
            });
            new.push(packet(i as u8, Some(new_dts), i == 0));
        }
        (old, new)
    }

    fn ids(start: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| start + i as u8).collect()
    }

    fn window_track(track_ids: &[u8], dts: &[i64]) -> Vec<WindowPacket> {
        track_ids
            .iter()
            .zip(dts)
            .enumerate()
            .map(|(i, (&id, &dts))| WindowPacket {
                packet: packet(id, Some(dts), i == 0),
                part_pos: 0,
            })
            .collect()
    }

    #[test]
    fn hevc_leading_two_packets_use_first_diff_as_anchor() {
        for delta in [49_000_i64, 93_000, 43_000] {
            let stable = 120_000;
            let (old, new) = pairs(&[
                stable + delta,
                stable - delta / 2,
                stable,
                stable,
                stable + 4_000,
            ]);
            let got = offsets_by_part(&old, &new, true).expect("HEVC 前两包应允许偏差");
            assert_eq!(got, vec![(0, stable + delta)], "锚点必须是首个有效差值");
            assert_eq!(
                offsets_by_part(&old, &new, false),
                None,
                "非 HEVC/非视频轨仍按原容差拒绝"
            );
        }
    }

    #[test]
    fn closed_recheck_confirms_huya_hevc_short_adjacent_overlap() {
        // 虎牙 H265 同档换线：新片开头约 1.3 秒声画与旧尾紧挨重复，随后才是新内容。
        const V_STEP: i64 = 40_000;
        const A_STEP: i64 = 23_000;
        const T0: i64 = 1_000_000;
        let old_v_len = 72usize;
        let old_a_len = 90usize;
        let lv = 32usize;
        let la = 56usize;
        let extra = 8usize;
        let old_v: Vec<WindowPacket> = (0..old_v_len)
            .map(|i| WindowPacket {
                packet: packet(
                    (i + 1) as u8,
                    Some(T0 + i as i64 * V_STEP),
                    i + 1 >= old_v_len - lv,
                ),
                part_pos: 0,
            })
            .collect();
        let old_a: Vec<WindowPacket> = (0..old_a_len)
            .map(|i| WindowPacket {
                packet: packet((i + 1) as u8, Some(T0 + i as i64 * A_STEP), false),
                part_pos: 0,
            })
            .collect();
        let old = OldWindow {
            parts: vec![3],
            video: old_v.clone(),
            audio: old_a.clone(),
            full: true,
            hevc: true,
        };
        // H265 重封装的前两个匹配视频包允许偏移抖动，后续包必须稳定。
        let stable_v = 120_000i64;
        let diffs: Vec<i64> = (0..lv)
            .map(|i| match i {
                0 => stable_v + 49_000,
                1 => stable_v - 24_500,
                _ => stable_v,
            })
            .collect();
        let v_cut = old_v_len - lv;
        let a_cut = old_a_len - la;
        let mut new_v: Vec<Packet> = (0..lv)
            .map(|i| {
                let old_pkt = old_v[v_cut + i].packet;
                packet(
                    (v_cut + i + 1) as u8,
                    Some(old_pkt.dts_us.unwrap() - diffs[i]),
                    i == 0,
                )
            })
            .collect();
        let new_v_extra_start = new_v[lv - 1].dts_us.unwrap() + V_STEP;
        for i in 0..extra {
            new_v.push(packet(
                (200 + i) as u8,
                Some(new_v_extra_start + i as i64 * V_STEP),
                false,
            ));
        }
        let stable_a = 80_000i64;
        let mut new_a: Vec<Packet> = (0..la)
            .map(|i| {
                packet(
                    (a_cut + i + 1) as u8,
                    Some(old_a[a_cut + i].packet.dts_us.unwrap() - stable_a),
                    false,
                )
            })
            .collect();
        let new_a_extra_start = new_a[la - 1].dts_us.unwrap() + A_STEP;
        for i in 0..extra {
            new_a.push(packet(
                (210 + i) as u8,
                Some(new_a_extra_start + i as i64 * A_STEP),
                false,
            ));
        }
        let new = NewTracks {
            video: new_v,
            audio: new_a,
            truncated: false,
        };
        let (analysis, reason) = classify_with_reason(&old, &new, true);
        let Analysis::Partial(plan) = analysis else {
            panic!("封口完整后应确认 H265 短重叠: {reason:?}");
        };
        assert_eq!(reason, None);
        assert_eq!(plan.old_part, 3);
        assert_eq!(plan.dropped_video, lv as u64);
        assert_eq!(plan.dropped_audio, la as u64);
        assert_eq!(plan.overlap_ms, 1_329);
        assert_eq!(plan.video_offset_us, stable_v + 49_000);
        assert_eq!(
            plan.audio_shift_us,
            stable_a - (stable_v + 49_000),
            "音频修正仍以首对有效 DTS 锚点相减"
        );
    }

    #[test]
    fn hevc_leading_deviation_needs_stable_tail_and_100ms_cap() {
        let stable = 200_000;
        let at_cap = pairs(&[stable + 100_000, stable - 100_000, stable, stable, stable]);
        assert_eq!(
            offsets_by_part(&at_cap.0, &at_cap.1, true),
            Some(vec![(0, stable + 100_000)])
        );

        let first_too_far = pairs(&[stable + 100_001, stable, stable, stable, stable]);
        assert_eq!(
            offsets_by_part(&first_too_far.0, &first_too_far.1, true),
            None
        );

        let second_too_far = pairs(&[stable, stable - 100_001, stable, stable, stable]);
        assert_eq!(
            offsets_by_part(&second_too_far.0, &second_too_far.1, true),
            None
        );

        // 只有一个后续包对不算「后续多包稳定」。
        let one_tail = pairs(&[stable + 49_000, stable + 43_000, stable]);
        assert_eq!(offsets_by_part(&one_tail.0, &one_tail.1, true), None);

        // 第三个匹配包（index >= 2）不稳定，不属于前两包豁免。
        let third_unstable = pairs(&[
            stable + 49_000,
            stable + 43_000,
            stable,
            stable + 20_000,
            stable,
        ]);
        assert_eq!(
            offsets_by_part(&third_unstable.0, &third_unstable.1, true),
            None
        );

        // 后续包本身抖动超过普通容差。
        let tail_unstable = pairs(&[
            stable + 49_000,
            stable + 43_000,
            stable,
            stable + 15_000,
            stable,
        ]);
        assert_eq!(
            offsets_by_part(&tail_unstable.0, &tail_unstable.1, true),
            None
        );
    }

    #[test]
    fn missing_dts_is_skipped_and_never_treated_as_pts() {
        let line = format!(
            "stream_index=1|pts_time=1.500000|duration_time=0.040000|flags=K__|data_hash=SHA256:{}",
            "ab".repeat(32)
        );
        let (index, pkt) = parse_packet_line(&line).expect("解析包行");
        assert_eq!(index, 1);
        assert_eq!(pkt.dts_us, None, "没有 dts_time 时不能拿 pts_time 代替");
        assert_eq!(pkt.duration_us, Some(40_000));
        assert!(pkt.key);

        let stable = 100_000;
        let (mut old, mut new) = pairs(&[stable, stable, stable, stable]);
        old[0].packet.dts_us = None;
        new[0].dts_us = None;
        assert_eq!(
            offsets_by_part(&old, &new, true),
            Some(vec![(0, stable)]),
            "缺 DTS 的包跳过，仍使用后续首对有效差值"
        );

        // 前两个匹配位置缺 DTS 时，第三个位置不能获得“前两包”豁免。
        let (mut old, mut new) = pairs(&[stable, stable, stable + 40_000, stable, stable, stable]);
        old[0].packet.dts_us = None;
        new[0].dts_us = None;
        old[1].packet.dts_us = None;
        new[1].dts_us = None;
        assert_eq!(offsets_by_part(&old, &new, true), None);

        for (o, n) in old.iter_mut().zip(new.iter_mut()) {
            o.packet.dts_us = None;
            n.dts_us = None;
        }
        assert_eq!(offsets_by_part(&old, &new, true), None);
    }

    #[test]
    fn classify_partial_hevc_leading_offset_uses_first_diff() {
        let old_video_dts: Vec<i64> = (0..8).map(|i| 1_000_000 + i * 50_000).collect();
        let old_audio_dts: Vec<i64> = (0..8).map(|i| 2_000_000 + i * 23_000).collect();
        let video_diffs = [
            169_000, 163_000, 120_000, 120_000, 120_000, 120_000, 120_000, 120_000,
        ];
        let old = OldWindow {
            parts: vec![3],
            video: window_track(&ids(0, 8), &old_video_dts),
            audio: window_track(&ids(50, 8), &old_audio_dts),
            full: true,
            hevc: true,
        };
        let new_of = |audio_outlier: bool| {
            let mut video: Vec<Packet> = (0..8)
                .map(|i| packet(i as u8, Some(old_video_dts[i] - video_diffs[i]), i == 0))
                .collect();
            video.push(packet(
                200,
                Some(old_video_dts[7] - video_diffs[7] + 40_000),
                false,
            ));
            let mut audio: Vec<Packet> = (0..8)
                .map(|i| {
                    let audio_diff = if audio_outlier && i == 1 {
                        120_000
                    } else {
                        100_000
                    };
                    packet((50 + i) as u8, Some(old_audio_dts[i] - audio_diff), i == 0)
                })
                .collect();
            audio.push(packet(
                201,
                Some(old_audio_dts[7] - 100_000 + 23_000),
                false,
            ));
            NewTracks {
                video,
                audio,
                truncated: false,
            }
        };

        let Analysis::Partial(plan) = classify(&old, &new_of(false), true) else {
            panic!("双轨匹配且后续稳定时应判 Partial");
        };
        assert_eq!(plan.old_part, 3);
        assert_eq!(plan.dropped_video, 8);
        assert_eq!(plan.dropped_audio, 8);
        assert_eq!(
            plan.video_offset_us, 169_000,
            "必须使用首个有效视频差值，不能用后续稳定值/中位数"
        );
        assert_eq!(
            plan.audio_shift_us, -69_000,
            "音频修正仍以首个有效音频差值减首个有效视频差值"
        );

        let non_hevc = OldWindow {
            hevc: false,
            ..old.clone()
        };
        assert_eq!(classify(&non_hevc, &new_of(false), true), Analysis::Unknown);
        assert_eq!(
            classify(&old, &new_of(true), true),
            Analysis::Unknown,
            "HEVC 豁免只放宽视频前两包；音频偏移不稳定仍须拒绝"
        );
    }

    #[test]
    fn truncated_old_window_does_not_clear_whole_new_part() {
        let old = OldWindow {
            parts: vec![0],
            video: window_track(&ids(0, 4), &[1_000_000, 1_050_000, 1_100_000, 1_150_000]),
            audio: window_track(&ids(50, 4), &[2_000_000, 2_023_000, 2_046_000, 2_069_000]),
            full: false,
            hevc: true,
        };
        let duplicate_new = NewTracks {
            video: old.video.iter().map(|packet| packet.packet).collect(),
            audio: old.audio.iter().map(|packet| packet.packet).collect(),
            truncated: false,
        };
        assert_eq!(
            classify(&old, &duplicate_new, true),
            Analysis::Unknown,
            "旧窗口头部被截断且整段从窗口首包开始匹配，不能据此跳过整段"
        );
        let mut full = old.clone();
        full.full = true;
        assert_eq!(classify(&full, &duplicate_new, true), Analysis::Duplicate);

        let mut partial_new = duplicate_new;
        partial_new.video.push(packet(200, Some(1_200_000), false));
        partial_new.audio.push(packet(201, Some(2_100_000), false));
        assert_eq!(
            classify(&old, &partial_new, true),
            Analysis::Unknown,
            "旧窗口截断且切点在窗口首包，不能据此裁剪"
        );
    }

    #[test]
    fn later_normal_part_blocks_duplicate_clear() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("live.flv");
        std::fs::write(part_path(&source, 3), b"duplicate").expect("写当前分片");
        assert_eq!(has_later_part(&source, 3), Some(false));
        std::fs::write(part_path(&source, 4), b"new-content").expect("写后继分片");
        assert_eq!(
            has_later_part(&source, 3),
            Some(true),
            "已有后继普通分片时不能按 Duplicate 吞掉整个分片区间"
        );
        assert_eq!(has_later_part(&source, 4), Some(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(id: u64, dts_us: Option<i64>, dur_us: Option<i64>, key: bool) -> Packet {
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&id.to_le_bytes());
        hash[8..16].copy_from_slice(&(!id).to_le_bytes());
        hash[16] = 0x5a;
        Packet {
            hash,
            dts_us,
            duration_us: dur_us,
            key,
        }
    }

    fn video(ids: &[u64], start_us: i64, step_us: i64) -> Vec<Packet> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| {
                pkt(
                    *id,
                    Some(start_us + i as i64 * step_us),
                    Some(step_us),
                    i == 0,
                )
            })
            .collect()
    }

    fn audio(ids: &[u64], start_us: i64, step_us: i64) -> Vec<Packet> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| {
                pkt(
                    *id,
                    Some(start_us + i as i64 * step_us),
                    Some(step_us),
                    false,
                )
            })
            .collect()
    }

    fn range(start: u64, count: u64) -> Vec<u64> {
        (start..start + count).collect()
    }

    /// 每个元素是一个旧片的 (片号, 视频包, 音频包)，按旧→新排列。
    fn old_window(parts: &[(u32, Vec<Packet>, Vec<Packet>)], full: bool) -> OldWindow {
        let mut out = OldWindow {
            parts: parts.iter().map(|(part, ..)| *part).collect(),
            video: Vec::new(),
            audio: Vec::new(),
            full,
            hevc: false,
        };
        for (pos, (_, v, a)) in parts.iter().enumerate() {
            out.video
                .extend(v.iter().copied().map(|packet| WindowPacket {
                    packet,
                    part_pos: pos as u8,
                }));
            out.audio
                .extend(a.iter().copied().map(|packet| WindowPacket {
                    packet,
                    part_pos: pos as u8,
                }));
        }
        out
    }

    fn new_tracks(video: Vec<Packet>, audio: Vec<Packet>, truncated: bool) -> NewTracks {
        NewTracks {
            video,
            audio,
            truncated,
        }
    }

    fn mark_keys(packets: &mut [Packet], indices: &[usize]) {
        for &index in indices {
            packets[index].key = true;
        }
    }

    const T0: i64 = 1_400_000;
    const VSTEP: i64 = 40_000;
    const ASTEP: i64 = 23_000;

    fn basic_partial_fixture() -> (OldWindow, NewTracks, PartialPlan) {
        let mut old_v = video(&range(1, 10), T0, VSTEP);
        mark_keys(&mut old_v, &[0, 5]);
        let old_a = audio(&range(101, 10), T0, ASTEP);
        let old = old_window(&[(0, old_v, old_a)], true);

        let new_v = video(&[6, 7, 8, 9, 10, 11, 12, 13], T0, VSTEP);
        let new_a = audio(&[105, 106, 107, 108, 109, 110, 111, 112], T0, ASTEP);
        let new = new_tracks(new_v, new_a, false);
        let plan = PartialPlan {
            old_part: 0,
            dropped_video: 5,
            dropped_audio: 6,
            audio_shift_us: -108_000,
            overlap_ms: 200,
            video_offset_us: 200_000,
        };
        (old, new, plan)
    }

    #[test]
    fn partial_tail_match_with_new_content_computes_cut_fields() {
        let (old, new, expected) = basic_partial_fixture();
        assert_eq!(
            classify(&old, &new, false),
            Analysis::Partial(expected.clone())
        );
        assert_eq!(classify(&old, &new, true), Analysis::Partial(expected));
    }

    #[test]
    fn partial_without_new_content_is_pending_until_closed_then_duplicate() {
        let (mut old, _, _) = basic_partial_fixture();
        // 把新片裁到只剩与旧尾完全相同的前缀。
        let mut old_v = old.video.iter().map(|p| p.packet).collect::<Vec<_>>();
        old.parts = vec![0];
        let _ = &mut old_v;
        // 重新构造：旧 1..=10，新恰好是旧后缀 6..=10 与 105..=110。
        let mut ov = video(&range(1, 10), T0, VSTEP);
        mark_keys(&mut ov, &[0, 5]);
        let oa = audio(&range(101, 10), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], true);
        let mut nv = video(&range(6, 5), T0, VSTEP);
        nv[0].key = true;
        let na = audio(&range(105, 6), T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
        assert_eq!(classify(&old, &new, true), Analysis::Duplicate);
        // 同一份内容在旧段内部（未到旧尾）也属于整段包含。
        let old2 = old_window(
            &[(
                0,
                {
                    let mut v = video(&range(1, 10), T0, VSTEP);
                    mark_keys(&mut v, &[0, 2]);
                    v
                },
                audio(&range(101, 10), T0, ASTEP),
            )],
            true,
        );
        let mut nv2 = video(&[3, 4, 5, 6], T0, VSTEP);
        nv2[0].key = true;
        let na2 = audio(&[103, 104, 105, 106], T0, ASTEP);
        let new2 = new_tracks(nv2, na2, false);
        assert_eq!(classify(&old2, &new2, false), Analysis::Pending);
        assert_eq!(classify(&old2, &new2, true), Analysis::Duplicate);
    }

    #[test]
    fn partial_cut_in_earlier_part_counts_only_that_part_as_dropped() {
        // 旧片 3、4、5；重叠从片 4 中段开始，跨到片 5 末尾。新片 6 带真正新内容。
        let mut p3v = video(&range(1, 4), T0, VSTEP);
        mark_keys(&mut p3v, &[0]);
        let p3a = audio(&range(101, 4), T0, ASTEP);
        let mut p4v = video(&range(11, 8), T0, VSTEP);
        mark_keys(&mut p4v, &[0, 2]);
        let p4a = audio(&range(111, 8), T0, ASTEP);
        let mut p5v = video(&range(21, 4), T0, VSTEP);
        mark_keys(&mut p5v, &[0]);
        let p5a = audio(&range(121, 4), T0, ASTEP);
        let old = old_window(&[(3, p3v, p3a), (4, p4v, p4a), (5, p5v, p5a)], true);

        let mut nv = video(
            &[13, 14, 15, 16, 17, 18, 21, 22, 23, 24, 31, 32],
            T0,
            40_000,
        );
        nv[0].key = true;
        let na = audio(
            &[115, 116, 117, 118, 121, 122, 123, 124, 131, 132],
            T0,
            ASTEP,
        );
        let new = new_tracks(nv, na, false);
        let Analysis::Partial(plan) = classify(&old, &new, false) else {
            panic!("expected partial");
        };
        assert_eq!(plan.old_part, 4);
        // 片 4 视频 8 包：保留 11、12 两包；片 5 整片丢弃但不算进片 4 的 dropped。
        assert_eq!(plan.dropped_video, 6);
        // 片 4 音频 8 包：保留 111..114 四包。
        assert_eq!(plan.dropped_audio, 4);
        // 旧片 4 内匹配锚点：视频旧 13 的 DTS 1_480_000 - 新首 1_400_000。
        assert_eq!(plan.video_offset_us, 80_000);
        // 音频旧 115 的 DTS 1_492_000 - 新首 1_400_000 = 92_000；相对修正 92_000 - 80_000。
        assert_eq!(plan.audio_shift_us, 12_000);
        // 重叠视频 6 + 4 包 × 40ms，新内容视频在索引 10。
        assert_eq!(plan.overlap_ms, 400);
    }

    #[test]
    fn partial_cross_part_timing_allows_per_part_dts_reset() {
        // 旧片 0、1；重叠从片 0 尾部开始并覆盖整个片 1。旧片 1 的 DTS 重置后仍按片分组校验。
        let mut p0v = video(&range(1, 6), T0, VSTEP);
        mark_keys(&mut p0v, &[0, 4]);
        let p0a = audio(&range(101, 6), T0, ASTEP);
        let mut p1v = video(&range(11, 5), T0, VSTEP);
        mark_keys(&mut p1v, &[0]);
        let p1a = audio(&range(111, 5), T0, ASTEP);
        let old = old_window(&[(0, p0v, p0a), (1, p1v, p1a)], true);

        // 新片：旧片 0 的 5、6 + 旧片 1 的 11..15 + 新内容 21；音频同理。
        let mut nv = video(&[5, 6, 11, 12, 13, 14, 15, 21], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[105, 106, 111, 112, 113, 114, 115, 121], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        let Analysis::Partial(plan) = classify(&old, &new, true) else {
            panic!("expected partial");
        };
        assert_eq!(plan.old_part, 0);
        assert_eq!(plan.dropped_video, 2); // 片 0 的 5、6
        assert_eq!(plan.dropped_audio, 2); // 片 0 的 105、106
        assert_eq!(plan.video_offset_us, 4 * VSTEP);
        assert_eq!(plan.audio_shift_us, 4 * ASTEP - 4 * VSTEP);
        // 新片匹配视频前缀 7 包，新内容从索引 7 开始。
        assert_eq!(plan.overlap_ms, 280);
    }

    #[test]
    fn hevc_leading_packets_without_dts_use_first_matched_dts_pair() {
        // 旧视频 1..=8 全有 DTS；新视频前两包（5、6）无 DTS，从第三包开始有 DTS。
        let mut ov = video(&range(1, 8), T0, VSTEP);
        mark_keys(&mut ov, &[0, 4]);
        let oa = audio(&range(101, 6), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], true);

        let mut nv = Vec::new();
        // 新 5..=10，共 6 个视频包；前两个是 HEVC 开头无 DTS 的包。
        for (i, id) in [5u64, 6, 7, 8, 9, 10].into_iter().enumerate() {
            let dts = if i < 2 {
                None
            } else {
                Some(T0 + (i as i64 - 2) * VSTEP)
            };
            nv.push(pkt(id, dts, Some(VSTEP), i == 0));
        }
        let na = audio(&[103, 104, 105, 106, 107], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        let Analysis::Partial(plan) = classify(&old, &new, true) else {
            panic!("expected partial");
        };
        // 旧匹配位置：视频 5..8 => 旧下标 4..7，音频 103..106 => 旧下标 2..5。
        assert_eq!(plan.dropped_video, 4);
        assert_eq!(plan.dropped_audio, 4);
        // 首对两侧都有 DTS 的匹配包是第 3 个（新索引 2，旧下标 6）：
        // 旧 1_400_000 + 6*40_000=1_640_000 减新 1_400_000。
        assert_eq!(plan.video_offset_us, 240_000);
        // 音频锚点：旧下标 2 = 1_446_000 - 新首 1_400_000 = 46_000。
        assert_eq!(plan.audio_shift_us, 46_000 - 240_000);
        // 首包无 DTS：按后续帧间隔回推起点 1_320_000，新内容在索引 4（1_480_000）。
        assert_eq!(plan.overlap_ms, 160);
    }

    #[test]
    fn hevc_overlap_without_any_matched_dts_pair_is_not_trimmed() {
        let mut ov = video(&range(1, 6), T0, VSTEP);
        mark_keys(&mut ov, &[0, 3]);
        let oa = audio(&range(101, 6), T0, ASTEP);
        let mut old = old_window(&[(0, ov, oa)], true);
        old.hevc = true;
        let mut nv = Vec::new();
        for (i, id) in [4u64, 5, 6, 7].into_iter().enumerate() {
            let dts = if i < 3 {
                None
            } else {
                Some(T0 + (i as i64 - 3) * VSTEP)
            };
            nv.push(pkt(id, dts, Some(VSTEP), i == 0));
        }
        let na = audio(&[104, 105, 106, 107], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
        // 仍在写时缺 DTS 锚点属于可重试的证据不足。
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
    }

    #[test]
    fn partial_window_truncated_at_old_head_is_unknown_but_full_window_allows_zero_keep() {
        let ov = video(&range(1, 6), T0, VSTEP);
        let oa = audio(&range(101, 6), T0, ASTEP);
        // 旧窗口头被截断，新片完整重放整个窗口并带新内容：不能确认重叠是否延伸到窗口外。
        let old_truncated = old_window(&[(5, ov.clone(), oa.clone())], false);
        let mut nv = video(&[1, 2, 3, 4, 5, 6, 7], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[101, 102, 103, 104, 105, 106, 107], T0, ASTEP);
        let new = new_tracks(nv.clone(), na.clone(), false);
        assert_eq!(classify(&old_truncated, &new, true), Analysis::Unknown);
        assert_eq!(classify(&old_truncated, &new, false), Analysis::Unknown);

        // 旧窗口就是全部旧内容时允许切点在首包（保留 0 个包，由调用方整片跳过）。
        let old_full = old_window(&[(5, ov, oa)], true);
        let Analysis::Partial(plan) = classify(&old_full, &new, true) else {
            panic!("expected partial");
        };
        assert_eq!(plan.old_part, 5);
        assert_eq!(plan.dropped_video, 6);
        assert_eq!(plan.dropped_audio, 6);
        assert_eq!(plan.video_offset_us, 0);
    }

    #[test]
    fn pending_when_audio_still_replaying_inside_old_while_video_has_new_content() {
        let (old, _, _) = basic_partial_fixture();
        // 新视频：旧后缀 6..10 后接新内容 11；音频只到旧 105..108（仍在旧内容内部，未到旧尾）。
        let mut nv = video(&[6, 7, 8, 9, 10, 11], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[105, 106, 107, 108], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
        // 闭合后音频仍未对齐旧尾，属于音画冲突。
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
        // 新片已超过头部窗口且音频仍未到旧尾：窗口不足。
        let new_truncated = new_tracks(new.video.clone(), new.audio.clone(), true);
        assert_eq!(classify(&old, &new_truncated, false), Analysis::Unknown);
    }

    #[test]
    fn pending_when_video_reaches_old_tail_without_new_content_and_audio_in_progress() {
        let (old, _, _) = basic_partial_fixture();
        let mut nv = video(&[6, 7, 8, 9, 10], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[105, 106, 107, 108], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
        // 闭合后两轨均完整地包含在旧片内，即使音频没有到达旧尾，也须去重。
        assert_eq!(classify(&old, &new, true), Analysis::Duplicate);
    }

    #[test]
    fn fresh_needs_no_alignment_and_is_stable_while_growing() {
        let (old, _, _) = basic_partial_fixture();
        let nv = video(&[500, 501, 502], T0, VSTEP);
        let na = audio(&[900, 901, 902], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, false), Analysis::Fresh);
        assert_eq!(classify(&old, &new, true), Analysis::Fresh);
        // 长于 15 秒窗口但前 15 秒两轨都无任何旧内容对齐：仍是 Fresh。
        let truncated = new_tracks(new.video.clone(), new.audio.clone(), true);
        assert_eq!(classify(&old, &truncated, true), Analysis::Fresh);
    }

    #[test]
    fn fresh_video_with_audio_only_coincidence_is_conservatively_unknown() {
        let (old, _, _) = basic_partial_fixture();
        let nv = video(&[500, 501, 502], T0, VSTEP);
        // 静音等巧合：新音频恰好等于旧音频的一段。
        let na = audio(&[109, 110], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
        assert_eq!(classify(&old, &new, false), Analysis::Unknown);
    }

    #[test]
    fn duplicate_requires_closed_complete_window_and_unique_positions() {
        let mut ov = video(&range(1, 10), T0, VSTEP);
        mark_keys(&mut ov, &[0, 3, 5]);
        let oa = audio(&range(101, 10), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], true);
        let mut nv = video(&range(4, 4), T0, VSTEP);
        nv[0].key = true;
        let na = audio(&range(104, 4), T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
        assert_eq!(classify(&old, &new, true), Analysis::Duplicate);
        let truncated = new_tracks(new.video.clone(), new.audio.clone(), true);
        assert_eq!(classify(&old, &truncated, true), Analysis::Unknown);
        let truncated_growing = new_tracks(new.video.clone(), new.audio.clone(), true);
        assert_eq!(classify(&old, &truncated_growing, false), Analysis::Unknown);
    }

    #[test]
    fn duplicate_spanning_two_old_parts_and_short_subsecond_overlap() {
        // 旧片 0、1；新片 <1 秒，整段对应旧片 0 尾部 + 旧片 1 头部。只有 2+2 包也需识别。
        let mut p0v = video(&[1, 2, 3, 4], T0, VSTEP);
        mark_keys(&mut p0v, &[0, 3]);
        let p0a = audio(&[101, 102, 103, 104], T0, ASTEP);
        let mut p1v = video(&[11, 12, 13, 14], T0, VSTEP);
        mark_keys(&mut p1v, &[0]);
        let p1a = audio(&[111, 112, 113, 114], T0, ASTEP);
        let old = old_window(&[(0, p0v, p0a), (1, p1v, p1a)], true);

        let mut nv = video(&[4, 11], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[104, 111], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, true), Analysis::Duplicate);
        // 整段包含但只有 2 个包：不足最少证据，保守 Unknown。
        let mut tiny_v = video(&[4], T0, VSTEP);
        tiny_v[0].key = true;
        let tiny_a = audio(&[104], T0, ASTEP);
        let tiny = new_tracks(tiny_v, tiny_a, false);
        assert_eq!(classify(&old, &tiny, true), Analysis::Unknown);
    }

    #[test]
    fn duplicate_at_truncated_old_window_head_is_rejected() {
        let mut ov = video(&range(1, 6), T0, VSTEP);
        mark_keys(&mut ov, &[0]);
        let oa = audio(&range(101, 6), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], false);
        let mut nv = video(&range(1, 4), T0, VSTEP);
        nv[0].key = true;
        let na = audio(&range(101, 4), T0, ASTEP);
        let new = new_tracks(nv, na, false);
        // 匹配从窗口首包开始，窗口外可能还有同内容，位置不唯一。
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
    }

    #[test]
    fn repeated_or_static_content_is_rejected_as_ambiguous() {
        // 周期序列：旧 = 1,2,1,2,1,2，新 = 1,2,1,2,1,2,9,10；最长后缀匹配有多个 border。
        let mut ov = video(&[1, 2, 1, 2, 1, 2], T0, VSTEP);
        mark_keys(&mut ov, &[0, 2, 4]);
        let oa = audio(&range(101, 6), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], true);
        let mut nv = video(&[1, 2, 1, 2, 1, 2, 9, 10], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[101, 102, 103, 104, 105, 106, 107, 108], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        // 保留完整的新增包：去掉最后一个不稳定尾包后仍有真实新内容，不能只靠半包判定。
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
        assert_eq!(classify(&old, &new, false), Analysis::Unknown);

        // 旧段里同一模式出现两次：整段包含位置不唯一。
        let mut ov = video(&[1, 2, 3, 1, 2, 3, 4], T0, VSTEP);
        mark_keys(&mut ov, &[0, 3]);
        let oa = audio(&range(101, 7), T0, ASTEP);
        let old = old_window(&[(0, ov, oa)], true);
        let mut nv = video(&[1, 2, 3], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[101, 102, 103], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        // 3+3 包 >= 4，但视频出现两次 => 不唯一。
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
        assert_eq!(classify(&old, &new, false), Analysis::Pending);
    }

    #[test]
    fn non_keyframe_new_head_or_non_keyframe_old_cut_is_unknown() {
        let (old, mut new, _) = basic_partial_fixture();
        new.video[0].key = false;
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);

        let (mut old, new, _) = basic_partial_fixture();
        old.video[5].packet.key = false;
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
    }

    #[test]
    fn timing_drift_or_excessive_audio_shift_is_unknown() {
        let (old, mut new, _) = basic_partial_fixture();
        // 新视频第 4 个匹配包相对旧片漂移 50ms（超出 10ms 容差）。
        new.video[4].dts_us = Some(new.video[4].dts_us.unwrap() + 50_000);
        // 后续包仍按原步长，只改一个包导致同片偏移波动。
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);

        let (old, mut new, _) = basic_partial_fixture();
        // 音频整体平移 1 秒：两轨相对音画偏移超出 0.5 秒上限。
        for pkt in &mut new.audio {
            pkt.dts_us = pkt.dts_us.map(|dts| dts + 1_000_000);
        }
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
    }

    #[test]
    fn cut_points_in_different_old_parts_are_rejected() {
        // 旧片 0：视频 1..=4、音频 101..=104；旧片 1：视频 11..=14、音频 111..=114。
        // 新视频只重放旧片 1 而新音频重放旧片 0 尾及旧片 1。
        let mut p0v = video(&range(1, 4), T0, VSTEP);
        mark_keys(&mut p0v, &[0]);
        let p0a = audio(&range(101, 4), T0, ASTEP);
        let mut p1v = video(&range(11, 4), T0, VSTEP);
        mark_keys(&mut p1v, &[0]);
        let p1a = audio(&range(111, 4), T0, ASTEP);
        let old = old_window(&[(0, p0v, p0a), (1, p1v, p1a)], true);
        let mut nv = video(&[11, 12, 13, 14, 99], T0, VSTEP);
        nv[0].key = true;
        let na = audio(&[103, 104, 111, 112, 113, 114, 98], T0, ASTEP);
        let new = new_tracks(nv, na, false);
        assert_eq!(classify(&old, &new, true), Analysis::Unknown);
    }

    #[test]
    fn kmp_suffix_and_occurrence_helpers() {
        let seq = |ids: &[u64]| {
            ids.iter()
                .map(|id| pkt(*id, None, None, false))
                .collect::<Vec<_>>()
        };
        // 旧尾 4,5,6 与新头 4,5,6,7 匹配长度 3；再测周期性 border。
        let old = seq(&[1, 2, 4, 5, 6]);
        let new = seq(&[4, 5, 6, 7]);
        assert_eq!(suffix_overlap_lengths(&old, &new), vec![3]);
        let periodic_old = seq(&[1, 2, 1, 2, 1, 2]);
        let periodic_new = seq(&[1, 2, 1, 2, 9]);
        assert_eq!(
            suffix_overlap_lengths(&periodic_old, &periodic_new),
            vec![4, 2]
        );
        assert!(suffix_overlap_lengths(&old, &seq(&[9, 9])).is_empty());

        // 允许重叠的出现位置。
        let all = seq(&[7, 7, 7, 7, 8]);
        let pat = seq(&[7, 7]);
        assert_eq!(occurrences(&all, &pat), vec![0, 1, 2]);
        assert!(occurrences(&seq(&[7, 8]), &seq(&[7, 7])).is_empty());
        assert!(occurrences(&seq(&[]), &pat).is_empty());
        assert!(occurrences(&all, &seq(&[])).is_empty());
    }

    #[test]
    fn seconds_parser_handles_signs_rounding_and_na() {
        assert_eq!(parse_seconds_us("1.400000"), Some(1_400_000));
        assert_eq!(parse_seconds_us("0"), Some(0));
        assert_eq!(parse_seconds_us("-.5"), Some(-500_000));
        assert_eq!(parse_seconds_us("-0.023000"), Some(-23_000));
        assert_eq!(parse_seconds_us("12.3456789"), Some(12_345_679));
        assert_eq!(parse_seconds_us("12.3456784"), Some(12_345_678));
        assert_eq!(parse_seconds_us(" 0.000001 "), Some(1));
        assert_eq!(parse_seconds_us("N/A"), None);
        assert_eq!(parse_seconds_us(""), None);
        assert_eq!(parse_seconds_us("1.2.3"), None);
        assert_eq!(parse_seconds_us("abc"), None);
    }

    #[test]
    fn compact_packet_line_parses_hash_flags_and_missing_dts() {
        let hash = "ab".repeat(32);
        let line = format!(
            "stream_index=0|dts_time=1.400000|duration_time=0.040000|flags=K__|data_hash=SHA256:{hash}"
        );
        let (index, p) = parse_packet_line(&line).unwrap();
        assert_eq!(index, 0);
        assert_eq!(p.hash, [0xab; 32]);
        assert_eq!(p.dts_us, Some(1_400_000));
        assert_eq!(p.duration_us, Some(40_000));
        assert!(p.key);

        // HEVC 开头包可能没有 dts_time 或输出 N/A。
        let line = format!("stream_index=1|dts_time=N/A|flags=___|data_hash=sha256:{hash}");
        let (index, p) = parse_packet_line(&line).unwrap();
        assert_eq!(index, 1);
        assert_eq!(p.dts_us, None);
        assert_eq!(p.duration_us, None);
        assert!(!p.key);

        let line = format!("stream_index=0|flags=K__|data_hash=SHA256:{hash}");
        assert_eq!(parse_packet_line(&line).unwrap().1.dts_us, None);

        assert_eq!(
            parse_packet_line("stream_index=0|flags=K__|data_hash=SHA256:zz"),
            Err(ProbeError::Output)
        );
        assert_eq!(
            parse_packet_line("flags=K__|data_hash=SHA256:abcd"),
            Err(ProbeError::Output)
        );
    }

    #[test]
    fn metadata_json_requires_both_tracks_and_compares_codec_params() {
        let json = br#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","profile":"High","width":1920,"height":1080,"pix_fmt":"yuv420p"},
            {"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","sample_rate":"48000","channels":2,"channel_layout":"stereo"}
        ]}"#;
        let meta = parse_meta_json(json).unwrap();
        assert_eq!(meta.video_idx, 0);
        assert_eq!(meta.audio_idx, 1);
        assert_eq!(meta.params.video.codec, "h264");
        assert_eq!(meta.params.video.profile, "high");
        assert_eq!(meta.params.audio.sample_rate, 48_000);
        assert_eq!(meta.params.audio.channels, 2);

        let changed = br#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"hevc","profile":"Main","width":1920,"height":1080,"pix_fmt":"yuv420p"},
            {"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","sample_rate":"48000","channels":2,"channel_layout":"stereo"}
        ]}"#;
        assert_ne!(parse_meta_json(changed).unwrap().params, meta.params);

        // 缺音频轨或关键字段缺失返回 None。
        let video_only = br#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p"}]}"#;
        assert!(parse_meta_json(video_only).is_none());
        let no_pix_fmt = br#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
            {"index":1,"codec_type":"audio","codec_name":"aac","sample_rate":"48000","channels":2}
        ]}"#;
        assert!(parse_meta_json(no_pix_fmt).is_none());
        assert!(parse_meta_json(b"not json").is_none());
    }

    #[test]
    fn counts_json_reads_first_video_and_audio_packet_counts() {
        let json = br#"{"streams":[
            {"index":0,"codec_type":"video","nb_read_packets":"120"},
            {"index":1,"codec_type":"audio","nb_read_packets":150},
            {"index":2,"codec_type":"data","nb_read_packets":"9"}
        ]}"#;
        assert_eq!(parse_counts_json(json), Some((120, 150)));
        let missing = br#"{"streams":[{"index":0,"codec_type":"video","nb_read_packets":"N/A"},{"index":1,"codec_type":"audio","nb_read_packets":"1"}]}"#;
        assert_eq!(parse_counts_json(missing), None);
    }

    #[test]
    fn trim_new_head_cuts_at_fifteen_seconds_and_marks_truncated() {
        // 新片 20 秒（虽然实际只应读到 15 秒窗口），裁到 15 秒并标记 truncated。
        let raw = RawTracks {
            video: (0..=500)
                .map(|i| pkt(i as u64 + 1, Some(T0 + i * 40_000), Some(40_000), i == 0))
                .collect(),
            audio: (0..=1000)
                .map(|i| {
                    pkt(
                        10_000 + i as u64,
                        Some(T0 + i * 20_000),
                        Some(20_000),
                        false,
                    )
                })
                .collect(),
        };
        let trimmed = trim_new_head(raw);
        assert!(trimmed.truncated);
        assert_eq!(
            trimmed.video.last().unwrap().dts_us,
            Some(T0 + 375 * 40_000)
        );
        assert_eq!(trimmed.video.len(), 376);
        assert_eq!(
            trimmed.audio.last().unwrap().dts_us,
            Some(T0 + 750 * 20_000)
        );
        assert_eq!(trimmed.audio.len(), 751);

        // 短片不足 15 秒：完整保留且不标记 truncated。
        let raw = RawTracks {
            video: video(&range(1, 10), T0, VSTEP),
            audio: audio(&range(101, 10), T0, ASTEP),
        };
        let trimmed = trim_new_head(raw);
        assert!(!trimmed.truncated);
        assert_eq!(trimmed.video.len(), 10);
        assert_eq!(trimmed.audio.len(), 10);
    }

    #[test]
    fn trim_old_tail_keeps_recent_window_and_reports_head_trim() {
        // 旧片 30 秒，请求最近 15 秒：应裁掉前 15 秒并标记 trimmed。
        let raw = RawTracks {
            video: (0..=749)
                .map(|i| pkt(i as u64 + 1, Some(T0 + i * 40_000), Some(40_000), i == 0))
                .collect(),
            audio: (0..=1500)
                .map(|i| {
                    pkt(
                        10_000 + i as u64,
                        Some(T0 + i * 20_000),
                        Some(20_000),
                        false,
                    )
                })
                .collect(),
        };
        let end_ref = T0 + 1500 * 20_000 + 20_000;
        let (v, a, trimmed, coverage) = trim_old_tail(raw, 0, WINDOW_US);
        assert!(trimmed);
        assert_eq!(coverage, WINDOW_US);
        let cutoff = end_ref - WINDOW_US - TAIL_SLACK_US;
        assert!(v.first().unwrap().dts_us.unwrap() >= cutoff);
        assert!(a.first().unwrap().dts_us.unwrap() >= cutoff);
        assert_eq!(v.last().unwrap().dts_us, Some(T0 + 749 * 40_000));
        assert_eq!(a.last().unwrap().dts_us, Some(T0 + 1500 * 20_000));

        // 旧片 3 秒，从片头读起：完整保留，不标记 trimmed，coverage 约为 3 秒。
        let raw = RawTracks {
            video: video(&range(1, 75), T0, 40_000),
            audio: audio(&range(101, 130), T0, 23_000),
        };
        let (v, a, trimmed, coverage) = trim_old_tail(raw, 0, WINDOW_US);
        assert!(!trimmed);
        assert_eq!(v.len(), 75);
        assert_eq!(a.len(), 130);
        assert!((2_900_000..=3_100_000).contains(&coverage));

        // 字节切片从文件中间开始但覆盖足够：即使未裁包也视为片头未覆盖。
        let raw = RawTracks {
            video: video(&range(1, 10), T0, VSTEP),
            audio: audio(&range(101, 10), T0, ASTEP),
        };
        let (_, _, trimmed, coverage) = trim_old_tail(raw, 188, WINDOW_US);
        assert!(trimmed);
        assert_eq!(coverage, WINDOW_US);
    }

    #[test]
    fn monotonic_dts_validation_allows_only_leading_missing_video_dts() {
        let ok = vec![
            pkt(1, None, None, true),
            pkt(2, None, None, false),
            pkt(3, Some(100), Some(40), false),
            pkt(4, Some(140), Some(40), false),
        ];
        assert!(validate_monotonic(&ok, true));
        assert!(!validate_monotonic(&ok, false));
        let late_missing = vec![pkt(1, Some(100), None, false), pkt(2, None, None, false)];
        assert!(!validate_monotonic(&late_missing, true));
        let backwards = vec![
            pkt(1, Some(100), None, false),
            pkt(2, Some(100), None, false),
        ];
        assert!(!validate_monotonic(&backwards, true));
        let gap = vec![
            pkt(1, Some(0), None, false),
            pkt(2, Some(MAX_DTS_GAP_US + 1), None, false),
        ];
        assert!(!validate_monotonic(&gap, true));
    }

    /// 271 §2.2 的 B 站/斗鱼接缝包数回归夹具：旧片末尾是第一份重放内容，新片开头
    /// 直接相邻重放同一段（压缩包相同），随后接真正的新内容。
    struct ReplayFixture {
        old: OldWindow,
        partial_new: NewTracks,
        duplicate_new: NewTracks,
    }

    fn replay_fixture(
        old_part: u32,
        (old_prefix_video, old_prefix_audio): (usize, usize),
        (replay_video, replay_audio): (usize, usize),
        (old_video_start_us, new_video_start_us): (i64, i64),
        (old_audio_start_us, new_audio_start_us): (i64, i64),
    ) -> ReplayFixture {
        const V_STEP_US: i64 = 16_667;
        const A_STEP_US: i64 = 21_333;
        const NEW_PACKETS: usize = 6;
        let mut old_v = Vec::with_capacity(old_prefix_video + replay_video);
        for i in 0..old_prefix_video {
            let dts = old_video_start_us - (old_prefix_video - i) as i64 * V_STEP_US;
            old_v.push(pkt((i + 1) as u64, Some(dts), Some(V_STEP_US), i == 0));
        }
        for i in 0..replay_video {
            let dts = old_video_start_us + i as i64 * V_STEP_US;
            old_v.push(pkt(1_000 + i as u64, Some(dts), Some(V_STEP_US), i == 0));
        }
        let mut old_a = Vec::with_capacity(old_prefix_audio + replay_audio);
        for i in 0..old_prefix_audio {
            let dts = old_audio_start_us - (old_prefix_audio - i) as i64 * A_STEP_US;
            old_a.push(pkt(50_000 + i as u64, Some(dts), Some(A_STEP_US), false));
        }
        for i in 0..replay_audio {
            let dts = old_audio_start_us + i as i64 * A_STEP_US;
            old_a.push(pkt(20_000 + i as u64, Some(dts), Some(A_STEP_US), false));
        }

        let mut new_v = Vec::with_capacity(replay_video + NEW_PACKETS);
        for i in 0..replay_video {
            let dts = new_video_start_us + i as i64 * V_STEP_US;
            new_v.push(pkt(1_000 + i as u64, Some(dts), Some(V_STEP_US), i == 0));
        }
        for i in 0..NEW_PACKETS {
            let dts = new_video_start_us + (replay_video + i) as i64 * V_STEP_US;
            new_v.push(pkt(90_000 + i as u64, Some(dts), Some(V_STEP_US), false));
        }
        let mut new_a = Vec::with_capacity(replay_audio + NEW_PACKETS);
        for i in 0..replay_audio {
            let dts = new_audio_start_us + i as i64 * A_STEP_US;
            new_a.push(pkt(20_000 + i as u64, Some(dts), Some(A_STEP_US), false));
        }
        for i in 0..NEW_PACKETS {
            let dts = new_audio_start_us + (replay_audio + i) as i64 * A_STEP_US;
            new_a.push(pkt(95_000 + i as u64, Some(dts), Some(A_STEP_US), false));
        }
        let duplicate_new = new_tracks(
            new_v[..replay_video].to_vec(),
            new_a[..replay_audio].to_vec(),
            false,
        );
        let partial_new = new_tracks(new_v, new_a, false);
        ReplayFixture {
            old: old_window(&[(old_part, old_v, old_a)], true),
            partial_new,
            duplicate_new,
        }
    }

    #[test]
    fn bilibili_269_adjacent_replay_uses_packet_counts_and_dual_track_offsets() {
        // 271 §2.2：重复视频包 200、音频包 157；两次视频起点 DTS 237000/240450ms，
        // 音频起点差 3449~3450ms，不能直接用 3450ms 起点间隔裁剪。
        let fixture = replay_fixture(
            7,
            (24, 24),
            (200, 157),
            (237_000_000, 240_450_000),
            (237_000_000, 240_449_000),
        );
        let grew = classify(&fixture.old, &fixture.partial_new, false);
        let closed = classify(&fixture.old, &fixture.partial_new, true);
        assert_eq!(grew, closed, "已确认重叠后有新增时，闭合与增长判定一致");
        let Analysis::Partial(plan) = closed else {
            panic!("B 站相邻重放 + 新内容应判 Partial");
        };
        assert_eq!(plan.old_part, 7);
        assert_eq!(
            (plan.dropped_video, plan.dropped_audio),
            (200, 157),
            "必须按各轨实际重复包数裁剪，不能只看视频或只看起点间隔"
        );
        assert_eq!(plan.video_offset_us, -3_450_000);
        assert_eq!(
            plan.audio_shift_us, 1_000,
            "视频/音频分别锚定后，音频 3449ms 与视频 3450ms 的 1ms 差应保留为音画修正"
        );
        assert_eq!(plan.overlap_ms, 3_333);
        assert_ne!(
            plan.overlap_ms, 3_450,
            "重叠时长由匹配包边界和新视频 DTS 算出，不是两次起点的 3450ms 间隔"
        );

        // 相邻重放整段就是旧内容时，未退出只能等待；退出确认后按整段重复跳过。
        assert_eq!(
            classify(&fixture.old, &fixture.duplicate_new, false),
            Analysis::Pending
        );
        assert_eq!(
            classify(&fixture.old, &fixture.duplicate_new, true),
            Analysis::Duplicate
        );
    }

    #[test]
    fn douyu_269_adjacent_replay_uses_packet_counts_and_dual_track_offsets() {
        // 271 §2.2：重复视频包 345、音频包 270；视频两次起点 DTS 233334/239143ms，
        // 音频 233342/239151ms，两轨包时间差均 5809ms。
        let fixture = replay_fixture(
            11,
            (30, 30),
            (345, 270),
            (233_334_000, 239_143_000),
            (233_342_000, 239_151_000),
        );
        let Analysis::Partial(plan) = classify(&fixture.old, &fixture.partial_new, true) else {
            panic!("斗鱼相邻重放 + 新内容应判 Partial");
        };
        assert_eq!(plan.old_part, 11);
        assert_eq!(
            (plan.dropped_video, plan.dropped_audio),
            (345, 270),
            "斗鱼两轨重复包边界不同，必须分别裁剪"
        );
        assert_eq!(plan.video_offset_us, -5_809_000);
        assert_eq!(plan.audio_shift_us, 0);
        assert_eq!(plan.overlap_ms, 5_750);
        assert_ne!(
            plan.overlap_ms, 5_809,
            "不能直接按 5809ms 起点差裁剪；重叠长度来自匹配包时长"
        );
        assert_eq!(
            classify(&fixture.old, &fixture.duplicate_new, false),
            Analysis::Pending
        );
        assert_eq!(
            classify(&fixture.old, &fixture.duplicate_new, true),
            Analysis::Duplicate
        );
    }

    #[test]
    fn no_overlap_and_single_track_replay_never_trim() {
        let fixture = replay_fixture(
            7,
            (24, 24),
            (200, 157),
            (237_000_000, 240_450_000),
            (237_000_000, 240_449_000),
        );
        // 与 B 站样本相同的 DTS 起点关系，但压缩包内容完全不同：无重叠负例应判 Fresh。
        let fresh_v = video(&range(80_000, 12), 240_450_000, 16_667);
        let fresh_a = audio(&range(85_000, 12), 240_449_000, 21_333);
        let unrelated = new_tracks(fresh_v, fresh_a, false);
        assert_eq!(classify(&fixture.old, &unrelated, false), Analysis::Fresh);
        assert_eq!(classify(&fixture.old, &unrelated, true), Analysis::Fresh);

        // 只有音频轨恰好重放旧尾且出现新内容，视频轨全新：证据不足，保守 Unknown 不裁剪。
        let mut video_fresh = video(&range(80_000, 12), 240_450_000, 16_667);
        video_fresh[0].key = true;
        let mut audio_replay = fixture.duplicate_new.audio.clone();
        audio_replay.extend(audio(&range(95_000, 4), 243_000_000, 21_333));
        let single_track = new_tracks(video_fresh, audio_replay, false);
        assert_eq!(
            classify(&fixture.old, &single_track, false),
            Analysis::Unknown
        );
        assert_eq!(
            classify(&fixture.old, &single_track, true),
            Analysis::Unknown
        );
    }

    #[test]
    fn unknown_reasons_and_timing_metrics_are_specific_and_sanitized() {
        let future = tokio::time::Instant::now() + Duration::from_secs(7);
        let past = tokio::time::Instant::now() - Duration::from_millis(1);
        for err in [
            ProbeError::Spawn,
            ProbeError::Limit,
            ProbeError::Cancelled,
            ProbeError::Output,
            ProbeError::Status,
        ] {
            assert_eq!(probe_reason(err, future), reasons::TOOL_FAILED);
        }
        assert_eq!(
            probe_reason(ProbeError::Timeout, future),
            reasons::TOOL_FAILED
        );
        assert_eq!(
            probe_reason(ProbeError::Timeout, past),
            reasons::TOTAL_TIMEOUT
        );
        assert_eq!(
            probe_reason(ProbeError::MissingTrack, future),
            reasons::MISSING_TRACK
        );
        assert_eq!(
            probe_reason(ProbeError::NoRange, future),
            reasons::NO_COMPARABLE_RANGE
        );
        assert_eq!(
            probe_reason(ProbeError::CodecMismatch, future),
            reasons::CODEC_MISMATCH
        );
        assert_eq!(
            probe_reason(ProbeError::OffsetOrAmbiguous, future),
            reasons::OFFSET_OR_AMBIGUOUS
        );
        assert_eq!(
            meta_reason(ProbeError::Output, future),
            reasons::MISSING_TRACK
        );

        let metrics = ProbeMetrics::default();
        metrics.add_queue(Duration::from_millis(12));
        metrics.add_queue(Duration::from_micros(1_500));
        assert_eq!(metrics.queue_ms(), 13);
        let report = InspectReport::unknown(reasons::TOOL_FAILED, 5, 42);
        assert_eq!(report.decision, Decision::Unknown);
        assert_eq!(report.unknown_reason, Some("tool_failed"));
        assert_eq!((report.queue_ms, report.total_ms), (5, 42));
    }

    #[tokio::test]
    async fn inspect_reports_specific_unknown_reasons_without_changing_decisions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let metrics = ProbeMetrics::default();

        // 无旧片/新片缺失属于缺少可比较范围；增长中仍为 Pending，不报 Unknown。
        let (decision, reason) =
            inspect_with_probe(&source, &[], 1, true, "unused", &metrics).await;
        assert_eq!(
            (decision, reason),
            (Decision::Unknown, Some(reasons::NO_COMPARABLE_RANGE))
        );
        let (decision, reason) =
            inspect_with_probe(&source, &[0], 1, false, "unused", &metrics).await;
        assert_eq!((decision, reason), (Decision::Pending, None));
        let (decision, reason) =
            inspect_with_probe(&source, &[0], 1, true, "unused", &metrics).await;
        assert_eq!(
            (decision, reason),
            (Decision::Unknown, Some(reasons::NO_COMPARABLE_RANGE))
        );

        // 真实工具启动失败归为 tool_failed，而不是笼统 Unknown。
        std::fs::write(part_path(&source, 1), vec![0u8; TS_PACKET_BYTES as usize]).unwrap();
        let (decision, reason) = inspect_with_probe(
            &source,
            &[0],
            1,
            true,
            "/nonexistent/omnirec-ffprobe",
            &metrics,
        )
        .await;
        assert_eq!(decision, Decision::Unknown);
        assert_eq!(reason, Some(reasons::TOOL_FAILED));

        // 纯算法判定原因：缺轨、偏移/匹配冲突，不改原有 Analysis 结论。
        let empty_old = old_window(&[(0, Vec::new(), Vec::new())], true);
        let empty_new = new_tracks(Vec::new(), Vec::new(), false);
        assert_eq!(
            classify_with_reason(&empty_old, &empty_new, true),
            (Analysis::Unknown, Some(reasons::MISSING_TRACK))
        );

        let (old, mut new, _) = basic_partial_fixture();
        new.audio.clear();
        assert_eq!(
            classify_with_reason(&old, &new, true),
            (Analysis::Unknown, Some(reasons::MISSING_TRACK))
        );
        assert_eq!(
            classify_with_reason(&old, &new, false),
            (Analysis::Pending, None)
        );

        let (old, mut bad_timing, _) = basic_partial_fixture();
        for (i, packet) in bad_timing.video.iter_mut().enumerate() {
            if i == 4 {
                packet.dts_us = packet.dts_us.map(|dts| dts + 50_000);
            }
        }
        assert_eq!(
            classify_with_reason(&old, &bad_timing, true),
            (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS))
        );
    }

    #[test]
    fn growing_incomplete_ts_tail_waits_and_closed_keeps_original_rules() {
        // 复现抖音 HLS 续录：旧尾完整重复视频 240 包、音频 188 包；新片写到一半时
        // 视频 229 包（前 228 匹配、最后 1 包是半包），音频 176 包全部匹配。
        let fixture = replay_fixture(
            7,
            (24, 24),
            (240, 188),
            (237_000_000, 240_450_000),
            (237_000_000, 240_449_000),
        );
        let tail_video = &fixture.duplicate_new.video;
        let tail_audio = &fixture.duplicate_new.audio;

        let video_half = new_tracks(
            tail_video[..228]
                .iter()
                .copied()
                .chain([pkt(
                    99_999,
                    Some(240_450_000 + 228 * 16_667),
                    Some(16_667),
                    false,
                )])
                .collect(),
            tail_audio[..176].to_vec(),
            false,
        );
        let audio_half = new_tracks(
            tail_video[..228].to_vec(),
            tail_audio[..187]
                .iter()
                .copied()
                .chain([pkt(
                    99_998,
                    Some(240_449_000 + 187 * 21_333),
                    Some(21_333),
                    false,
                )])
                .collect(),
            false,
        );
        let both_half = new_tracks(video_half.video.clone(), audio_half.audio.clone(), false);

        // 任一轨或两轨半包：去掉尾包后两轨都仍可能完整包含在旧窗口，写入中必须等待。
        for stage in [&video_half, &audio_half, &both_half] {
            assert_eq!(
                classify_with_reason(&fixture.old, stage, false),
                (Analysis::Pending, None),
                "生长中的不稳定尾包不能提前确定为 Unknown/Fresh/Partial"
            );
        }
        // 窗口已截断时不再把最后一个包当作文件尾半包。
        let truncated = NewTracks {
            video: video_half.video.clone(),
            audio: video_half.audio.clone(),
            truncated: true,
        };
        assert_eq!(
            classify(&fixture.old, &truncated, false),
            Analysis::Unknown,
            "检测窗口截断后沿用原判定"
        );
        // 旧窗口头部被截断但匹配位置不在窗口首包时，仍属于生长中的尾包不确定。
        let mut old_window_head_trimmed = fixture.old.clone();
        old_window_head_trimmed.full = false;
        assert_eq!(
            classify_with_reason(&old_window_head_trimmed, &video_half, false),
            (Analysis::Pending, None)
        );

        // 关闭后完整按原规则：只有单轨有旧内容证据仍是 Unknown，两轨都没证据是 Fresh。
        assert_eq!(
            classify_with_reason(&fixture.old, &video_half, true),
            (Analysis::Unknown, Some(reasons::OFFSET_OR_AMBIGUOUS))
        );
        assert_eq!(classify(&fixture.old, &audio_half, true), Analysis::Unknown);
        assert_eq!(classify(&fixture.old, &both_half, true), Analysis::Fresh);

        // 两轨完整并出现真实新增后，现有算法直接正确判 Partial，不受修复影响。
        let grew = classify(&fixture.old, &fixture.partial_new, false);
        let closed = classify(&fixture.old, &fixture.partial_new, true);
        assert_eq!(grew, closed);
        let Analysis::Partial(plan) = closed else {
            panic!("完整重复 + 新增应判 Partial");
        };
        assert_eq!(plan.old_part, 7);
        assert_eq!((plan.dropped_video, plan.dropped_audio), (240, 188));
    }

    #[test]
    fn growing_partial_from_unstable_new_tail_waits_instead_of_trimming() {
        // 新片前缀正好是旧尾后缀，最后一个包若被 ffprobe 当新增会误判 Partial。
        let mut old_v = video(&range(1, 10), T0, VSTEP);
        mark_keys(&mut old_v, &[0, 4]);
        let old_a = audio(&range(101, 10), T0, ASTEP);
        let old = old_window(&[(0, old_v, old_a)], true);

        let mut nv = video(&range(5, 6), T0, VSTEP);
        nv.push(pkt(99, Some(T0 + 6 * VSTEP), Some(VSTEP), false));
        let na = audio(&range(105, 6), T0, ASTEP);
        let new = new_tracks(nv, na, false);

        assert_eq!(
            classify(&old, &new, false),
            Analysis::Pending,
            "尾包未确认前不能把半包当成唯一新增直接裁剪"
        );
        let Analysis::Partial(plan) = classify(&old, &new, true) else {
            panic!("关闭后仍按原规则处理完整数据");
        };
        assert_eq!(
            (plan.dropped_video, plan.dropped_audio),
            (6, 6),
            "关闭后不按缺少尾包的结果裁剪"
        );
    }

    #[test]
    fn growing_single_track_conflict_and_no_overlap_do_not_wait() {
        let (old, _, _) = basic_partial_fixture();
        // 视频仍在旧窗口里，音频是完整无关的新内容：单轨冲突不能无限 Pending。
        let video_in_old = video(&range(6, 4), T0, VSTEP);
        let fresh_audio = audio(&range(500, 4), T0, ASTEP);
        let single_conflict = new_tracks(video_in_old, fresh_audio, false);
        assert_eq!(classify(&old, &single_conflict, false), Analysis::Unknown);

        let fresh_video = video(&range(500, 4), T0, VSTEP);
        let audio_in_old = audio(&range(105, 4), T0, ASTEP);
        let other_conflict = new_tracks(fresh_video, audio_in_old, false);
        assert_eq!(classify(&old, &other_conflict, false), Analysis::Unknown);

        // 两轨都是无重叠新内容：去掉尾包后也不在旧窗口内，仍应立即判 Fresh。
        let fresh = new_tracks(
            video(&range(500, 3), T0, VSTEP),
            audio(&range(700, 3), T0, ASTEP),
            false,
        );
        assert_eq!(classify(&old, &fresh, false), Analysis::Fresh);
    }
}
