//! 录像有效媒体时间轴：累计有效媒体区间、记录真实缺口、持久化
//! `<stem>.timeline.json` 并把原始弹幕 JSONL 幂等校正到有效媒体时间。
//!
//! 时间口径：
//! - `media_*` 是成品有效媒体时间（ms），各段首尾相接，不含断流和等待；
//! - `wall_*` 是 Unix 墙钟毫秒，相邻两段之间没有媒体的墙钟区间即缺口；
//! - 弹幕的 `t` 是相对 `writer_start_ms` 的毫秒偏移（与 `RecordWriter` 一致）。

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

use super::overlap::Cut;

const TIMELINE_VERSION: u32 = 1;
/// 弹幕校正算法版本，写入校正记录用于识别重复恢复。
pub const CALIBRATION_VERSION: u32 = 1;
const TIMELINE_EXT: &str = "timeline.json";
const RAW_BACKUP_EXT: &str = "timeline-raw.jsonl";
const TEMP_PREFIX: &str = ".omnirec-tl-";

// ---------------------------------------------------------------------------
// FFmpeg -progress 管道
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ProgressSnapshot {
    /// 当前进程已确认的有效媒体时长（ms）；未收到正进度前为 0。
    pub(super) elapsed_ms: i64,
    /// `elapsed_ms` 上一次真正前进时的 Unix 墙钟毫秒；供时间轴计算，停滞时冻结。
    pub(super) last_ms: i64,
    /// 首次有效正进度时的 Unix 墙钟毫秒；仅用于等待截止判定。
    pub(super) first_ms: i64,
    /// 首次有效正进度时同步采样的单调时钟；与 `first_ms` 同时写入，不靠墙钟差推算。
    pub(super) first_mono: Option<Instant>,
}

/// FFmpeg 进度真正推进时同步保存的墙钟与单调时钟采样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProgressSample {
    pub(crate) elapsed_ms: i64,
    pub(crate) wall_ms: i64,
    pub(crate) mono: Instant,
}

/// 仅给虎牙同文件重建进程保存的首次进度序列上限（约覆盖 30 秒 @ 0.5 秒周期，
/// 远大于 15 秒重叠窗口）；其他平台/普通进程不分配也不保存。
const MAX_BOUNDARY_SAMPLES: usize = 64;

#[derive(Debug, Default)]
struct ProgressState {
    snapshot: ProgressSnapshot,
    /// `Some` 表示这是一个需要边界判定的虎牙重建进程，只记录有界的首次推进采样。
    boundary_samples: Option<Vec<ProgressSample>>,
}

/// 持续读取 `-progress pipe:1` 的轻量句柄，可跨任务克隆共享。
#[derive(Clone, Debug, Default)]
pub struct Progress {
    inner: Arc<Mutex<ProgressState>>,
}

impl Progress {
    fn lock(&self) -> MutexGuard<'_, ProgressState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 当前进程有效媒体时长（ms）；尚未写入有效媒体返回 0。
    pub fn elapsed_ms(&self) -> i64 {
        self.lock().snapshot.elapsed_ms
    }

    /// 最后有效进度（媒体时长真正前进）的 Unix 墙钟毫秒；尚无则返回 0。
    #[cfg(test)]
    pub fn last_ms(&self) -> i64 {
        self.lock().snapshot.last_ms
    }

    /// 原子读取当前有效进度、首次写入双时钟与最后进度墙钟。
    pub(super) fn snapshot(&self) -> ProgressSnapshot {
        self.lock().snapshot
    }

    /// 首次有效进度采样（墙钟与单调时钟均为推进当刻保存）；无有效进度返回 None。
    pub(crate) fn first_progress(&self) -> Option<ProgressSample> {
        let state = self.lock();
        if let Some(sample) = state
            .boundary_samples
            .as_ref()
            .and_then(|samples| samples.first())
        {
            return Some(*sample);
        }
        let snapshot = state.snapshot;
        if snapshot.first_ms <= 0 {
            return None;
        }
        snapshot.first_mono.map(|mono| ProgressSample {
            elapsed_ms: snapshot.elapsed_ms,
            wall_ms: snapshot.first_ms,
            mono,
        })
    }

    /// 首次越过重叠区的进度采样：只查推进当刻保存的序列，不按轮询时刻回推。
    pub(crate) fn first_sample_past(&self, overlap_ms: i64) -> Option<ProgressSample> {
        let overlap_ms = overlap_ms.max(0);
        self.lock()
            .boundary_samples
            .as_ref()?
            .iter()
            .find(|sample| sample.elapsed_ms > overlap_ms)
            .copied()
    }

    #[cfg(test)]
    pub(super) fn from_samples(samples: Vec<ProgressSample>) -> Self {
        let first = samples.first().copied();
        let last = samples.last().copied();
        Self {
            inner: Arc::new(Mutex::new(ProgressState {
                snapshot: ProgressSnapshot {
                    elapsed_ms: last.map_or(0, |sample| sample.elapsed_ms),
                    last_ms: last.map_or(0, |sample| sample.wall_ms),
                    first_ms: first.map_or(0, |sample| sample.wall_ms),
                    first_mono: first.map(|sample| sample.mono),
                },
                boundary_samples: Some(samples),
            })),
        }
    }

    #[cfg(test)]
    fn fixed(elapsed_ms: i64, last_ms: i64) -> Self {
        Self::fixed_at(
            elapsed_ms,
            (last_ms > 0).then(Instant::now),
            last_ms,
            last_ms,
        )
    }

    #[cfg(test)]
    pub(super) fn fixed_at(
        elapsed_ms: i64,
        first_mono: Option<Instant>,
        first_ms: i64,
        last_ms: i64,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ProgressState {
                snapshot: ProgressSnapshot {
                    elapsed_ms,
                    last_ms,
                    first_ms,
                    first_mono,
                },
                boundary_samples: None,
            })),
        }
    }
}

/// 接管子进程 stdout 读取 `-progress pipe:1`，后台持续排空直到 EOF。
///
/// 调用方须在 tokio 运行时内调用，并让命令把进度输出到 stdout。
pub(super) fn progress(child: &mut tokio::process::Child) -> Progress {
    progress_with_history(child, false)
}

/// 仅虎牙重建进程使用：额外保存有界首次进度双时钟采样，其他进程不增加分配。
pub(super) fn progress_with_history(
    child: &mut tokio::process::Child,
    track_boundary: bool,
) -> Progress {
    let Some(stdout) = child.stdout.take() else {
        return Progress::default();
    };
    spawn_progress_reader_with(stdout, track_boundary).0
}

#[cfg(test)]
fn spawn_progress_reader<R>(reader: R) -> (Progress, tokio::task::JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    spawn_progress_reader_with(reader, false)
}

fn spawn_progress_reader_with<R>(
    reader: R,
    track_boundary: bool,
) -> (Progress, tokio::task::JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut initial = ProgressState::default();
    if track_boundary {
        initial.boundary_samples = Some(Vec::with_capacity(MAX_BOUNDARY_SAMPLES));
    }
    let progress = Progress {
        inner: Arc::new(Mutex::new(initial)),
    };
    let sink = progress.clone();
    let handle = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        let mut block = ProgressBlock::default();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => {
                    commit_progress_block(&mut sink.lock(), &mut block, now_ms());
                    break;
                }
                Ok(_) => {
                    apply_progress_line(&mut sink.lock(), &mut block, &line, now_ms());
                }
            }
        }
    });
    (progress, handle)
}

#[derive(Debug, Default)]
struct ProgressBlock {
    /// 当前进度块内最新的正媒体时长（ms）；`N/A`、负值不覆盖已有候选。
    pending_ms: Option<i64>,
}

/// 解析一行 ffmpeg 进度；以 `progress=` 行作为数据块结束并提交。
fn apply_progress_line(
    state: &mut ProgressState,
    block: &mut ProgressBlock,
    line: &str,
    now_ms: i64,
) {
    let line = line.trim();
    if let Some(raw) = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))
    {
        // ffmpeg 的 out_time_ms 与 out_time_us 实际都以微秒计。
        if let Ok(micros) = raw.trim().parse::<i64>() {
            if micros > 0 {
                block.pending_ms = Some(micros / 1000);
            }
        }
        return;
    }
    if let Some(raw) = line.strip_prefix("out_time=") {
        if let Some(micros) = parse_clock_micros(raw) {
            if micros > 0 {
                block.pending_ms = Some(micros / 1000);
            }
        }
        return;
    }
    if line.starts_with("progress=") {
        commit_progress_block(state, block, now_ms);
    }
}

fn commit_progress_block(state: &mut ProgressState, block: &mut ProgressBlock, now_ms: i64) {
    let Some(media_ms) = block.pending_ms.take() else {
        return;
    };
    // 同一进程内只前进不后退；重复或回退值不推进，首次双时钟与最后墙钟均冻结。
    if media_ms <= state.snapshot.elapsed_ms || now_ms <= 0 {
        return;
    }
    // 同一时刻采样墙钟与单调时钟，作为事件发生时口径保存，绝不按墙钟差推算单调时刻。
    let mono = Instant::now();
    let ProgressState {
        snapshot,
        boundary_samples,
    } = state;
    if snapshot.first_ms == 0 {
        snapshot.first_ms = now_ms;
        snapshot.first_mono = Some(mono);
    }
    snapshot.elapsed_ms = media_ms;
    snapshot.last_ms = now_ms;
    if let Some(samples) = boundary_samples.as_mut() {
        if samples.len() < MAX_BOUNDARY_SAMPLES {
            samples.push(ProgressSample {
                elapsed_ms: media_ms,
                wall_ms: now_ms,
                mono,
            });
        }
    }
}

/// `HH:MM:SS.ffffff` → 微秒；负值或格式不完整返回 None。
fn parse_clock_micros(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.starts_with('-') {
        return None;
    }
    let mut parts = raw.split(':');
    let hours: i64 = parts.next()?.trim().parse().ok()?;
    let minutes: i64 = parts.next()?.trim().parse().ok()?;
    let seconds = parts.next()?;
    if parts.next().is_some() || hours < 0 || minutes < 0 {
        return None;
    }
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let whole: i64 = whole.trim().parse().ok()?;
    if whole < 0 {
        return None;
    }
    let mut micros = 0i64;
    for (index, digit) in fraction
        .bytes()
        .filter(u8::is_ascii_digit)
        .take(6)
        .enumerate()
    {
        micros += i64::from(digit - b'0') * 10i64.pow(5 - index as u32);
    }
    ((hours * 60 + minutes) * 60 + whole)
        .checked_mul(1_000_000)?
        .checked_add(micros)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 时间轴数据
// ---------------------------------------------------------------------------

/// 一段连续有效媒体：媒体时间 `[media_start_ms, media_end_ms]` 与墙钟
/// `[wall_start_ms, wall_end_ms]` 一一对应，首尾相接。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub media_start_ms: i64,
    pub media_end_ms: i64,
    pub wall_start_ms: i64,
    pub wall_end_ms: i64,
    /// 本段 ffmpeg 进程的起始分片号。
    pub first_part: u32,
    /// 本段已记录的末尾分片号（默认等于 `first_part`，可用 `note_part` 推进）。
    pub last_part: u32,
    /// 是否由真实缺口后的恢复写入开启。
    pub recovered: bool,
}

/// 一段墙钟缺口：从最后有效媒体时刻到恢复写入时刻（或尚未恢复）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub from_wall_ms: i64,
    pub to_wall_ms: Option<i64>,
    pub resume_part: Option<u32>,
    pub resume_media_ms: Option<i64>,
}

/// 弹幕校正记录：记录原始输入、输出版本与条数，供重复恢复识别。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calibration {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub input_sha256: String,
    #[serde(default)]
    pub input_bytes: u64,
    #[serde(default)]
    pub output_sha256: String,
    #[serde(default)]
    pub output_bytes: u64,
    #[serde(default)]
    pub mapping_sha256: String,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub dropped: u64,
    #[serde(default)]
    pub calibrated_at_ms: i64,
}

impl Calibration {
    /// 除校正时刻外结果一致，重复恢复时不改写已有记录。
    pub fn same_result(&self, other: &Self) -> bool {
        self.version == other.version
            && self.input_sha256 == other.input_sha256
            && self.input_bytes == other.input_bytes
            && self.output_sha256 == other.output_sha256
            && self.output_bytes == other.output_bytes
            && self.mapping_sha256 == other.mapping_sha256
            && self.count == other.count
            && self.dropped == other.dropped
    }
}

/// 校正状态槽：`calibrate(&self)` 后同步更新内存状态，`Timeline` 克隆仍是独立副本。
#[derive(Debug, Default)]
struct CalibrationSlot(Mutex<Option<Calibration>>);

impl CalibrationSlot {
    fn get(&self) -> Option<Calibration> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set(&self, value: Option<Calibration>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }
}

impl Clone for CalibrationSlot {
    fn clone(&self) -> Self {
        Self(Mutex::new(self.get()))
    }
}

impl Serialize for CalibrationSlot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CalibrationSlot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(Mutex::new(Option::<Calibration>::deserialize(
            deserializer,
        )?)))
    }
}

/// 单场录像的有效媒体时间轴；`Default` 即空时间轴。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Timeline {
    version: u32,
    #[serde(default)]
    session_id: String,
    writer_start_ms: i64,
    runs: Vec<Run>,
    gaps: Vec<Gap>,
    /// 同场进程重建处已确认的重叠裁剪决定；旧时间轴没有该字段。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cuts: Vec<Cut>,
    /// 已确认整段为旧内容、合并时应跳过的分片号。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    duplicate_parts: Vec<u32>,
    /// 未裁剪原片的墙钟映射备份；裁剪失败退回原片时恢复成主时间轴。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raw_runs: Vec<Run>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raw_gaps: Vec<Gap>,
    #[serde(default)]
    calibration: CalibrationSlot,
    /// 当前最后一段是否仍在接收有效写入；落盘时不序列化。
    #[serde(skip)]
    open: bool,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            version: TIMELINE_VERSION,
            session_id: String::new(),
            writer_start_ms: 0,
            runs: Vec::new(),
            gaps: Vec::new(),
            cuts: Vec::new(),
            duplicate_parts: Vec::new(),
            raw_runs: Vec::new(),
            raw_gaps: Vec::new(),
            calibration: CalibrationSlot::default(),
            open: false,
        }
    }
}

impl Timeline {
    /// 可选会话标识；随边界落盘写入旁挂。
    pub fn set_session(&mut self, session_id: &str) {
        self.session_id = session_id.to_string();
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn is_calibrated(&self) -> bool {
        self.calibration.get().is_some()
    }

    /// 记录本次进程当前写到的分片号（仅在内存，边界/封口时落盘）。
    pub fn note_part(&mut self, part: u32) {
        if let Some(run) = self.runs.last_mut() {
            if part >= run.first_part {
                run.last_part = run.last_part.max(part);
            }
        }
    }

    /// 累计已录有效媒体时长（ms）：最后一段的媒体终点，进程重建不重置。
    pub fn duration_ms(&self) -> i64 {
        self.runs.last().map_or(0, |run| run.media_end_ms.max(0))
    }

    pub fn has_gap(&self) -> bool {
        !self.gaps.is_empty()
    }

    /// 本场存在已确认的重叠或纯重复裁剪决定。
    pub fn has_splicing(&self) -> bool {
        !self.cuts.is_empty() || !self.duplicate_parts.is_empty()
    }

    pub fn cuts(&self) -> &[Cut] {
        &self.cuts
    }

    pub fn duplicate_parts(&self) -> &[u32] {
        &self.duplicate_parts
    }

    /// 有效媒体与墙钟不是简单连续一一对应：有真实缺口、裁剪决定或墙钟空档。
    /// 只有重叠而没有真实缺口时也必须走有效时间轴规划。
    pub fn has_mapping(&self) -> bool {
        self.has_gap()
            || self.has_splicing()
            || self
                .runs
                .windows(2)
                .any(|pair| pair[1].wall_start_ms > pair[0].wall_end_ms)
    }

    fn needs_sidecar(&self) -> bool {
        self.has_gap() || self.has_splicing()
    }

    /// 在有效写入后调用：传入本次进程起点分片号、writer 起点和媒体进度，可重复。
    ///
    /// 只在内存累计；仅在首次缺口之后的恢复边界、进程重建边界或裁剪决定时更新旁挂。
    pub fn update(
        &mut self,
        path: &Path,
        writer_start_ms: i64,
        first_part: u32,
        progress: &Progress,
    ) {
        let snapshot = progress.snapshot();
        let local_ms = snapshot.elapsed_ms;
        let wall_ms = snapshot.last_ms;
        if local_ms <= 0 || wall_ms <= 0 {
            return;
        }
        if self.writer_start_ms <= 0 && writer_start_ms > 0 {
            self.writer_start_ms = writer_start_ms;
        }
        let mut started = false;
        let changed = advance_runs(
            &mut self.runs,
            &mut self.gaps,
            &mut self.open,
            first_part,
            local_ms,
            wall_ms,
            false,
            &mut started,
        );
        if changed {
            self.calibration.set(None);
        }
        if !self.raw_runs.is_empty() {
            let mut raw_open = list_open(&self.raw_runs, &self.raw_gaps);
            let raw_changed = advance_runs(
                &mut self.raw_runs,
                &mut self.raw_gaps,
                &mut raw_open,
                first_part,
                local_ms,
                wall_ms,
                false,
                &mut started,
            );
            if raw_changed {
                self.calibration.set(None);
            }
        }
        if started {
            // update 无 Result；写盘失败会在 finish/下一次边界重试，内存状态仍完整。
            let _ = self.persist(path);
        }
    }

    /// 重叠重建后的有效进度：只把超出重叠区的部分计入有效媒体，墙钟从首次
    /// 真正新增写入位置继续；同时保留同一份未裁剪映射供失败回退原片。
    pub fn update_spliced(
        &mut self,
        path: &Path,
        writer_start_ms: i64,
        first_part: u32,
        progress: &Progress,
        cut: &Cut,
    ) {
        let snapshot = progress.snapshot();
        let local_ms = snapshot.elapsed_ms;
        let wall_ms = snapshot.last_ms;
        if self.writer_start_ms <= 0 && writer_start_ms > 0 {
            self.writer_start_ms = writer_start_ms;
        }
        self.ensure_raw();
        if local_ms <= 0 || wall_ms <= 0 {
            return;
        }
        let overlap_ms = cut.overlap_ms.max(0);
        let effective_ms = local_ms.saturating_sub(overlap_ms);
        if effective_ms <= 0 {
            return;
        }
        let cut_added = if self.cuts.contains(cut) {
            false
        } else {
            self.cuts.push(cut.clone());
            self.sort_decisions();
            true
        };
        let mut started = false;
        let changed = advance_runs(
            &mut self.runs,
            &mut self.gaps,
            &mut self.open,
            first_part,
            effective_ms,
            wall_ms,
            true,
            &mut started,
        );
        if changed {
            self.calibration.set(None);
        }
        {
            let mut raw_open = list_open(&self.raw_runs, &self.raw_gaps);
            let mut raw_started = false;
            let raw_changed = advance_runs(
                &mut self.raw_runs,
                &mut self.raw_gaps,
                &mut raw_open,
                first_part,
                local_ms,
                wall_ms,
                false,
                &mut raw_started,
            );
            started = started || raw_started;

            if raw_changed {
                self.calibration.set(None);
            }
        }
        if cut_added || started {
            let _ = self.persist(path);
        }
    }

    /// 登记整段纯重复的尝试：分片号加入跳过清单并立即落盘；原始回退时间轴
    /// 按真实进度继续累计，保证回退原片时时间轴与全部原件一致。
    pub fn note_duplicates(
        &mut self,
        path: &Path,
        writer_start_ms: i64,
        first_part: u32,
        progress: &Progress,
        parts: &[u32],
    ) {
        if parts.is_empty() {
            return;
        }
        if self.writer_start_ms <= 0 && writer_start_ms > 0 {
            self.writer_start_ms = writer_start_ms;
        }
        self.ensure_raw();
        let mut changed = false;
        for part in parts {
            if !self.duplicate_parts.contains(part) {
                self.duplicate_parts.push(*part);
                changed = true;
            }
        }
        if self.duplicate_parts.len() > 1 {
            self.duplicate_parts.sort_unstable();
            self.duplicate_parts.dedup();
        }
        let snapshot = progress.snapshot();
        if snapshot.elapsed_ms > 0 && snapshot.last_ms > 0 {
            let mut raw_open = list_open(&self.raw_runs, &self.raw_gaps);
            let mut started = false;
            let raw_changed = advance_runs(
                &mut self.raw_runs,
                &mut self.raw_gaps,
                &mut raw_open,
                first_part,
                snapshot.elapsed_ms,
                snapshot.last_ms,
                false,
                &mut started,
            );
            if !self.open && raw_open && raw_changed {
                close_open_gap(&self.raw_runs, &mut self.raw_gaps);
            }
            if raw_changed {
                self.calibration.set(None);
            }
        }
        if changed || self.needs_sidecar() {
            let _ = self.persist(path);
        }
    }

    /// 收齐运行时记录与已持久化的裁剪决定，供收尾交给 Prepared 与原片校验。
    pub fn sync_decisions(&mut self, path: &Path, cuts: &[Cut], parts: &[u32]) {
        let mut changed = false;
        for cut in cuts {
            if !self.cuts.contains(cut) {
                self.ensure_raw();
                self.cuts.push(cut.clone());
                changed = true;
            }
        }
        for part in parts {
            if !self.duplicate_parts.contains(part) {
                self.ensure_raw();
                self.duplicate_parts.push(*part);
                changed = true;
            }
        }
        if changed {
            self.sort_decisions();
            let _ = self.persist(path);
        }
    }

    fn sort_decisions(&mut self) {
        self.cuts.sort_by_key(|cut| (cut.new_part, cut.old_part));
        self.cuts.dedup();
        self.duplicate_parts.sort_unstable();
        self.duplicate_parts.dedup();
    }

    fn ensure_raw(&mut self) {
        if self.raw_runs.is_empty() && !self.runs.is_empty() {
            self.raw_runs = self.runs.clone();
            self.raw_gaps = self.gaps.clone();
        }
    }

    /// 有效内容后中断时调用：记录真实缺口并原子写入 `<stem>.timeline.json`。
    /// 无有效内容或已处于待恢复状态时幂等返回。
    pub fn gap(&mut self, path: &Path) {
        if !self.open {
            return;
        }
        let Some(run) = self.runs.last() else {
            return;
        };
        if run.media_end_ms <= run.media_start_ms {
            return;
        }
        self.gaps.push(Gap {
            from_wall_ms: run.wall_end_ms,
            to_wall_ms: None,
            resume_part: None,
            resume_media_ms: None,
        });
        self.open = false;
        if !self.raw_runs.is_empty() {
            let raw_open = list_open(&self.raw_runs, &self.raw_gaps);
            if raw_open {
                close_open_gap(&self.raw_runs, &mut self.raw_gaps);
            }
        }
        self.calibration.set(None);
        let _ = self.persist(path);
    }

    /// 封口：有缺口或裁剪决定时持久化最后区间与决定；普通无缺口会话不创建旁挂。
    pub fn finish(&mut self, path: &Path) -> io::Result<()> {
        if !self.needs_sidecar() {
            return Ok(());
        }
        self.persist(path)
    }

    fn persist(&self, path: &Path) -> io::Result<()> {
        if !self.needs_sidecar() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        atomic_write(&timeline_path(path), &bytes)
    }

    /// 读取 `<stem>.timeline.json`；不存在返回 None，损坏或版本不符返回
    /// `InvalidData` 且绝不改写原文件。
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let file = timeline_path(path);
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut timeline: Timeline = serde_json::from_slice(&bytes).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("时间轴记录损坏（{}）：{err}", file.display()),
            )
        })?;
        timeline.validate().map_err(|reason| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("时间轴记录无效（{}）：{reason}", file.display()),
            )
        })?;
        timeline.open = timeline
            .gaps
            .last()
            .is_none_or(|gap| gap.to_wall_ms.is_some());
        Ok(Some(timeline))
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.version != TIMELINE_VERSION {
            return Err("版本不受支持");
        }
        if self.writer_start_ms < 0 {
            return Err("弹幕写入起点非法");
        }
        if self.runs.is_empty() || (self.gaps.is_empty() && !self.has_splicing()) {
            return Err("缺少有效区间或缺口");
        }
        validate_runs(&self.runs, &self.gaps)?;
        if !self.cuts.is_empty() {
            let mut prev_new = None;
            for cut in &self.cuts {
                if cut.new_part <= cut.old_part || cut.overlap_ms < 0 {
                    return Err("裁剪决定片号或重叠长度非法");
                }
                if prev_new.is_some_and(|prev| cut.new_part <= prev) {
                    return Err("裁剪决定顺序或重复非法");
                }
                prev_new = Some(cut.new_part);
                if !self.runs.iter().any(|run| run.first_part == cut.new_part) {
                    return Err("裁剪决定缺少对应有效区间");
                }
            }
        }
        let mut prev_duplicate = None;
        for part in &self.duplicate_parts {
            if prev_duplicate.is_some_and(|prev| *part <= prev) {
                return Err("纯重复分片顺序或重复非法");
            }
            prev_duplicate = Some(*part);
            if self
                .runs
                .iter()
                .any(|run| *part >= run.first_part && *part <= run.last_part)
                || self
                    .cuts
                    .iter()
                    .any(|cut| *part == cut.old_part || *part == cut.new_part)
            {
                return Err("纯重复分片与保留区间冲突");
            }
        }
        if !self.raw_runs.is_empty() {
            validate_runs(&self.raw_runs, &self.raw_gaps)?;
        }
        Ok(())
    }

    /// 裁剪失败时恢复未裁剪原片的时间轴并同步落盘；无法还原时返回 Ok(false)。
    pub fn restore_raw_and_save(&mut self, path: &Path) -> io::Result<bool> {
        let raw = if !self.raw_runs.is_empty() {
            Some((self.raw_runs.clone(), self.raw_gaps.clone()))
        } else if !self.duplicate_parts.is_empty() {
            // 纯重复原片没有留下原始进度时不能假装还原成功。
            None
        } else if !self.cuts.is_empty() {
            self.rebuild_raw_from_cuts()
        } else {
            None
        };
        let Some((runs, gaps)) = raw else {
            return Ok(false);
        };
        self.runs = runs;
        self.gaps = gaps;
        self.cuts.clear();
        self.duplicate_parts.clear();
        self.raw_runs.clear();
        self.raw_gaps.clear();
        self.calibration.set(None);
        self.open = self.gaps.last().is_none_or(|gap| gap.to_wall_ms.is_some());
        if validate_runs(&self.runs, &self.gaps).is_err() {
            return Ok(false);
        }
        if self.has_gap() {
            self.persist(path)?;
        } else {
            let file = timeline_path(path);
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }

    fn rebuild_raw_from_cuts(&self) -> Option<(Vec<Run>, Vec<Gap>)> {
        if self.runs.is_empty() || !self.duplicate_parts.is_empty() {
            return None;
        }
        let mut runs = Vec::with_capacity(self.runs.len());
        let mut gaps = Vec::new();
        let mut media = 0i64;
        let mut prev_wall_end: Option<i64> = None;
        for run in &self.runs {
            let overlap = self
                .cuts
                .iter()
                .find(|cut| cut.new_part == run.first_part)
                .map_or(0, |cut| cut.overlap_ms.max(0));
            let len = (run.media_end_ms - run.media_start_ms)
                .max(0)
                .saturating_add(overlap);
            if len <= 0 {
                continue;
            }
            let wall_end = run.wall_end_ms;
            let wall_start = match prev_wall_end {
                Some(prev) => wall_end.saturating_sub(len).max(prev),
                None => wall_end.saturating_sub(len),
            };
            let media_start = media;
            media = media.saturating_add(len);
            let mut recovered = false;
            if let Some(prev) = prev_wall_end {
                if run.recovered || wall_start > prev {
                    gaps.push(Gap {
                        from_wall_ms: prev,
                        to_wall_ms: Some(wall_start),
                        resume_part: Some(run.first_part),
                        resume_media_ms: Some(media_start),
                    });
                    recovered = true;
                }
            }
            runs.push(Run {
                media_start_ms: media_start,
                media_end_ms: media,
                wall_start_ms: wall_start,
                wall_end_ms: wall_end.max(wall_start),
                first_part: run.first_part,
                last_part: run.last_part,
                recovered,
            });
            prev_wall_end = Some(wall_end);
        }
        if self.gaps.last().is_some_and(|gap| gap.to_wall_ms.is_none()) {
            if let Some(last) = runs.last() {
                gaps.push(Gap {
                    from_wall_ms: last.wall_end_ms,
                    to_wall_ms: None,
                    resume_part: None,
                    resume_media_ms: None,
                });
            }
        }
        if validate_runs(&runs, &gaps).is_err() {
            return None;
        }
        Some((runs, gaps))
    }

    pub(crate) fn mapping_sha256(&self) -> String {
        let mapping = serde_json::json!({
            "version": self.version,
            "session_id": self.session_id,
            "writer_start_ms": self.writer_start_ms,
            "runs": self.runs,
            "gaps": self.gaps,
            "cuts": self.cuts,
            "duplicate_parts": self.duplicate_parts,
        });
        sha256_hex(
            serde_json::to_string(&mapping)
                .unwrap_or_default()
                .as_bytes(),
        )
    }

    /// 墙钟 Unix 毫秒 → 有效媒体毫秒；落在缺口、起播前或末尾之后返回 None。
    pub fn media_at(&self, unix_ms: i64) -> Option<i64> {
        for run in &self.runs {
            if unix_ms < run.wall_start_ms || unix_ms > run.wall_end_ms {
                continue;
            }
            if unix_ms == run.wall_end_ms {
                return Some(run.media_end_ms);
            }
            let span = run.media_end_ms - run.media_start_ms;
            let offset = (unix_ms - run.wall_start_ms).clamp(0, span);
            return Some(run.media_start_ms + offset);
        }
        None
    }

    /// 有效媒体毫秒 → 墙钟 Unix 毫秒；段边界取前一段末尾；不在有效区间返回 None。
    pub fn wall_at(&self, media_ms: i64) -> Option<i64> {
        for run in &self.runs {
            if media_ms < run.media_start_ms || media_ms > run.media_end_ms {
                continue;
            }
            let media_span = run.media_end_ms - run.media_start_ms;
            let offset = (media_ms - run.media_start_ms).clamp(0, media_span);
            let wall = run.wall_start_ms.saturating_add(offset);
            return Some(wall.clamp(run.wall_start_ms, run.wall_end_ms));
        }
        None
    }

    /// 把原始 JSONL（`t` 相对 `writer_start_ms`）幂等校正到有效媒体时间并返回新条数。
    ///
    /// 原件先原子备份到 `<stem>.timeline-raw.jsonl`，重复恢复始终从原件重算，
    /// 不会二次平移；损坏的时间轴旁挂不会被覆盖。无缺口时不触碰原始文件。
    pub fn calibrate(&self, track: &Path) -> io::Result<u64> {
        if !self.has_mapping() {
            return count_rows(track);
        }
        if self.writer_start_ms <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "时间轴缺少弹幕写入起点",
            ));
        }
        let backup = raw_backup_path(track);
        let timeline_file = track.with_extension(TIMELINE_EXT);
        let saved_raw = match std::fs::read(&backup) {
            Ok(bytes) if bytes.is_empty() => {
                // 0 字节备份不是可信原件，清掉后按未备份处理，绝不能用它覆盖现有弹幕。
                let _ = std::fs::remove_file(&backup);
                None
            }
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        if let Some(raw) = saved_raw {
            // 原件备份是唯一原始输入：每次都从它重算，已校正则跳过写盘。
            let done = self.calibrate_bytes(&raw);
            let current = match std::fs::read(track) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(err),
            };
            if current.as_deref() != Some(done.bytes.as_slice())
                && !(done.bytes.is_empty() && current.is_none())
            {
                atomic_write(track, &done.bytes)?;
            }
            let record = self.calibration_record(&raw, &done);
            write_calibration_receipt(&timeline_file, &record)?;
            self.calibration.set(Some(record));
            return Ok(done.kept);
        }
        let raw = match std::fs::read(track) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        if raw.is_empty() {
            return Ok(0);
        }
        let current_hash = sha256_hex(&raw);
        // 备份已清理但校正记录仍在：当前 JSONL 已是校正结果，不再平移。
        if let Some(record) =
            self.matching_calibration(&current_hash, raw.len() as u64, &timeline_file)
        {
            self.calibration.set(Some(record.clone()));
            return Ok(record.count);
        }
        let done = self.calibrate_bytes(&raw);
        ensure_raw_backup(&backup, &raw)?;
        if done.bytes != raw {
            atomic_write(track, &done.bytes)?;
        }
        let record = self.calibration_record(&raw, &done);
        write_calibration_receipt(&timeline_file, &record)?;
        self.calibration.set(Some(record));
        Ok(done.kept)
    }

    fn matching_calibration(
        &self,
        current_sha256: &str,
        current_bytes: u64,
        timeline_file: &Path,
    ) -> Option<Calibration> {
        let matches = |record: &Calibration| {
            record.version == CALIBRATION_VERSION
                && record.output_sha256 == current_sha256
                && record.output_bytes == current_bytes
        };
        if let Some(record) = self.calibration.get().filter(|record| matches(record)) {
            return Some(record);
        }
        // 同一实例在磁盘记录写入前重复恢复时，也以盘上校正记录为准。
        let bytes = std::fs::read(timeline_file).ok()?;
        let disk: Timeline = serde_json::from_slice(&bytes).ok()?;
        if disk.version != TIMELINE_VERSION || disk.validate().is_err() {
            return None;
        }
        disk.calibration.get().filter(|record| matches(record))
    }

    fn calibrate_bytes(&self, raw: &[u8]) -> Calibrated {
        let mut bytes = Vec::with_capacity(raw.len());
        let mut kept = 0u64;
        let mut dropped = 0u64;
        for line in raw.split(|byte| *byte == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            // 截断半行、非对象或缺少整数 t 的记录直接剔除并计数。
            let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(line) else {
                dropped += 1;
                continue;
            };
            let Some(at) = value.get("t").and_then(serde_json::Value::as_i64) else {
                dropped += 1;
                continue;
            };
            let Some(object) = value.as_object_mut() else {
                dropped += 1;
                continue;
            };
            let Some(media_ms) = self.media_at(self.writer_start_ms.saturating_add(at)) else {
                dropped += 1;
                continue;
            };
            object.insert("t".to_string(), serde_json::Value::from(media_ms));
            bytes.extend_from_slice(value.to_string().as_bytes());
            bytes.push(b'\n');
            kept += 1;
        }
        Calibrated {
            bytes,
            kept,
            dropped,
        }
    }

    fn calibration_record(&self, raw: &[u8], done: &Calibrated) -> Calibration {
        let mapping = serde_json::json!({
            "version": self.version,
            "writer_start_ms": self.writer_start_ms,
            "runs": self.runs,
            "gaps": self.gaps,
            "cuts": self.cuts,
            "duplicate_parts": self.duplicate_parts,
        });
        let mapping_sha256 = sha256_hex(
            serde_json::to_string(&mapping)
                .unwrap_or_default()
                .as_bytes(),
        );
        Calibration {
            version: CALIBRATION_VERSION,
            input_sha256: sha256_hex(raw),
            input_bytes: raw.len() as u64,
            output_sha256: sha256_hex(&done.bytes),
            output_bytes: done.bytes.len() as u64,
            mapping_sha256,
            count: done.kept,
            dropped: done.dropped,
            calibrated_at_ms: now_ms(),
        }
    }

    /// 登记成功后清理旁挂和临时备份：先原件备份、最后时间轴，保留校正后的 JSONL。
    pub fn cleanup(path: &Path, track: Option<&Path>) {
        let default_track = path.with_extension("jsonl");
        let mut tracks = vec![default_track];
        if let Some(track) = track {
            if !tracks.iter().any(|known| known == track) {
                tracks.push(track.to_path_buf());
            }
        }
        for track in &tracks {
            let _ = std::fs::remove_file(raw_backup_path(track));
        }
        let _ = std::fs::remove_file(timeline_path(path));
    }
}

/// 运行列表是否仍在接收当前进程的进度（末尾没有未闭合缺口）。
fn list_open(runs: &[Run], gaps: &[Gap]) -> bool {
    !runs.is_empty() && gaps.last().is_none_or(|gap| gap.to_wall_ms.is_some())
}

fn close_open_gap(runs: &[Run], gaps: &mut Vec<Gap>) {
    let Some(run) = runs.last() else {
        return;
    };
    if run.media_end_ms <= run.media_start_ms || !list_open(runs, gaps) {
        return;
    }
    gaps.push(Gap {
        from_wall_ms: run.wall_end_ms,
        to_wall_ms: None,
        resume_part: None,
        resume_media_ms: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_run(
    runs: &mut Vec<Run>,
    gaps: &mut [Gap],
    open: &mut bool,
    first_part: u32,
    local_ms: i64,
    wall_ms: i64,
    recovered: bool,
    spliced: bool,
) {
    let local_ms = local_ms.max(1);
    let media_start = runs.last().map_or(0, |run| run.media_end_ms);
    let prev_wall_end = runs.last().map(|run| run.wall_end_ms);
    let implied_start = wall_ms.saturating_sub(local_ms);
    let wall_start = if recovered {
        let start = prev_wall_end.map_or(implied_start, |prev| implied_start.max(prev));
        if let Some(gap) = gaps.last_mut().filter(|gap| gap.to_wall_ms.is_none()) {
            gap.to_wall_ms = Some(start);
            gap.resume_part = Some(first_part);
            gap.resume_media_ms = Some(media_start);
        }
        start
    } else if spliced {
        prev_wall_end.map_or(implied_start, |prev| implied_start.max(prev))
    } else if let Some(prev) = prev_wall_end {
        prev
    } else {
        implied_start
    };
    runs.push(Run {
        media_start_ms: media_start,
        media_end_ms: media_start.saturating_add(local_ms),
        wall_start_ms: wall_start,
        wall_end_ms: wall_ms.max(wall_start),
        first_part,
        last_part: first_part,
        recovered,
    });
    *open = true;
}

/// 推进一段有效区间；返回有效媒体是否发生变化，`started` 标记是否开启了新区间。
#[allow(clippy::too_many_arguments)]
fn advance_runs(
    runs: &mut Vec<Run>,
    gaps: &mut [Gap],
    open: &mut bool,
    first_part: u32,
    local_ms: i64,
    wall_ms: i64,
    spliced: bool,
    started: &mut bool,
) -> bool {
    if local_ms <= 0 || wall_ms <= 0 {
        return false;
    }
    if *open {
        if let Some(run) = runs.last_mut() {
            let span = run.media_end_ms.saturating_sub(run.media_start_ms);
            if run.first_part == first_part && local_ms >= span {
                if local_ms > span {
                    run.media_end_ms = run.media_start_ms.saturating_add(local_ms);
                    run.wall_end_ms = wall_ms.max(run.wall_end_ms);
                    return true;
                }
                return false;
            }
        }
        // 未调用 gap() 的兼容进程重建：累计时长接着走，不算缺口。
        push_run(
            runs, gaps, open, first_part, local_ms, wall_ms, false, spliced,
        );
        *started = true;
        return true;
    }
    if runs.is_empty() {
        push_run(
            runs, gaps, open, first_part, local_ms, wall_ms, false, spliced,
        );
        *started = true;
        return true;
    }
    // gap() 后的首次有效写入：开启恢复区间，结束上一段缺口。
    let has_open_gap = gaps.last().is_some_and(|gap| gap.to_wall_ms.is_none());
    push_run(
        runs,
        gaps,
        open,
        first_part,
        local_ms,
        wall_ms,
        has_open_gap,
        spliced,
    );
    *started = true;
    true
}

fn validate_runs(runs: &[Run], gaps: &[Gap]) -> Result<(), &'static str> {
    if runs.is_empty() {
        return Err("缺少有效区间");
    }
    if runs[0].recovered {
        return Err("首个有效区间不能是恢复区间");
    }
    let mut media_end = 0i64;
    let mut prev_wall_end: Option<i64> = None;
    for run in runs {
        if run.media_start_ms != media_end {
            return Err("有效媒体区间不连续");
        }
        if run.media_end_ms <= run.media_start_ms {
            return Err("有效媒体区间长度非正");
        }
        if run.wall_end_ms < run.wall_start_ms {
            return Err("有效媒体墙钟区间倒置");
        }
        if prev_wall_end.is_some_and(|prev| run.wall_start_ms < prev) {
            return Err("有效媒体墙钟区间重叠");
        }
        media_end = run.media_end_ms;
        prev_wall_end = Some(run.wall_end_ms);
    }
    let mut gap_index = 0usize;
    for (index, run) in runs.iter().enumerate().skip(1) {
        if !run.recovered {
            continue;
        }
        let Some(gap) = gaps.get(gap_index) else {
            return Err("恢复区间缺少对应缺口");
        };
        let Some(to_wall_ms) = gap.to_wall_ms else {
            return Err("缺口未闭合却已恢复写入");
        };
        let prev = &runs[index - 1];
        if to_wall_ms < gap.from_wall_ms {
            return Err("缺口区间倒置");
        }
        if gap.from_wall_ms != prev.wall_end_ms || to_wall_ms != run.wall_start_ms {
            return Err("缺口边界与有效区间不一致");
        }
        if gap.resume_media_ms != Some(run.media_start_ms)
            || gap.resume_part != Some(run.first_part)
        {
            return Err("缺口恢复位置与有效区间不一致");
        }
        gap_index += 1;
    }
    if gap_index == gaps.len() {
        return Ok(());
    }
    if gap_index + 1 != gaps.len() {
        return Err("缺口数量与恢复区间不匹配");
    }
    let gap = &gaps[gap_index];
    if gap.to_wall_ms.is_some() || gap.resume_part.is_some() || gap.resume_media_ms.is_some() {
        return Err("末尾缺口状态不一致");
    }
    if runs
        .last()
        .is_none_or(|run| run.wall_end_ms != gap.from_wall_ms)
    {
        return Err("未闭合缺口边界与有效区间不一致");
    }
    Ok(())
}

struct Calibrated {
    bytes: Vec<u8>,
    kept: u64,
    dropped: u64,
}

// ---------------------------------------------------------------------------
// 路径、原子写入与备份
// ---------------------------------------------------------------------------

/// 时间轴旁挂路径：`<stem>.timeline.json`（`path` 为媒体主路径）。
pub fn timeline_path(path: &Path) -> PathBuf {
    path.with_extension(TIMELINE_EXT)
}

/// 原始弹幕备份路径：`<stem>.timeline-raw.jsonl`（`track` 为 JSONL 路径）。
pub fn raw_backup_path(track: &Path) -> PathBuf {
    track.with_extension(RAW_BACKUP_EXT)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn new_temp(parent: &Path, existing: Option<&Path>) -> io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(TEMP_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = match existing {
            Some(path) => match std::fs::metadata(path) {
                Ok(meta) => meta.permissions(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    std::fs::Permissions::from_mode(0o666)
                }
                Err(err) => return Err(err),
            },
            None => std::fs::Permissions::from_mode(0o666),
        };
        builder.permissions(permissions);
    }
    #[cfg(not(unix))]
    let _ = existing;
    builder.tempfile_in(parent)
}

/// 同目录临时文件写入、fsync 后原子改名，替换中途失败不暴露半个文件。
fn atomic_write(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_dir(dest);
    let mut temp = new_temp(parent, Some(dest))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(dest).map_err(|err| err.error)?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// 首次校正前保全原件；已存在备份绝不覆盖，重复恢复沿用先到的原件。
fn ensure_raw_backup(backup: &Path, raw: &[u8]) -> io::Result<()> {
    if backup.try_exists()? {
        return Ok(());
    }
    let parent = parent_dir(backup);
    let mut temp = new_temp(parent, None)?;
    temp.write_all(raw)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(backup) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) if err.error.kind() == io::ErrorKind::Unsupported => {
            // exFAT/SMB 等不支持无覆盖改名时，仅在目标仍不存在时退化为普通原子改名。
            if backup.try_exists()? {
                return Ok(());
            }
            err.file.persist(backup).map(|_| ()).map_err(|e| e.error)
        }
        Err(err) => Err(err.error),
    }
}

/// 把校正记录写回已存在且未损坏的时间轴；缺失或损坏时原样保留，不凭空创建。
fn write_calibration_receipt(timeline_file: &Path, record: &Calibration) -> io::Result<()> {
    let bytes = match std::fs::read(timeline_file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let Ok(disk) = serde_json::from_slice::<Timeline>(&bytes) else {
        return Ok(());
    };
    if disk.version != TIMELINE_VERSION || disk.validate().is_err() {
        return Ok(());
    }
    if disk
        .calibration
        .get()
        .is_some_and(|existing| existing.same_result(record))
    {
        return Ok(());
    }
    disk.calibration.set(Some(record.clone()));
    let encoded = serde_json::to_vec_pretty(&disk).map_err(io::Error::other)?;
    atomic_write(timeline_file, &encoded)
}

fn count_rows(track: &Path) -> io::Result<u64> {
    let raw = match std::fs::read(track) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut count = 0u64;
    for line in raw.split(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line.trim_ascii()) else {
            continue;
        };
        if value.get("t").and_then(serde_json::Value::as_i64).is_some() {
            count += 1;
        }
    }
    Ok(count)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const W0: i64 = 1_700_000_000_000;

    struct Fixture {
        _dir: tempfile::TempDir,
        media: PathBuf,
        track: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let media = dir.path().join("哔哩哔哩-主播-标题.mp4");
            let track = media.with_extension("jsonl");
            Self {
                _dir: dir,
                media,
                track,
            }
        }

        fn timeline(&self) -> PathBuf {
            timeline_path(&self.media)
        }

        fn backup(&self) -> PathBuf {
            raw_backup_path(&self.track)
        }

        fn dir(&self) -> &Path {
            self._dir.path()
        }
    }

    fn progress_at(elapsed_ms: i64, wall_ms: i64) -> Progress {
        Progress::fixed(elapsed_ms, wall_ms)
    }

    fn track_times(track: &Path) -> Vec<i64> {
        fs::read_to_string(track)
            .expect("read track")
            .lines()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).expect("json row");
                value["t"].as_i64().expect("t")
            })
            .collect()
    }

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(TEMP_PREFIX))
            .collect()
    }

    /// 真实节奏：录 120s → 断流等待 90s（20:02:00～20:03:30）→ 恢复再录 60s。
    fn build_gap_timeline(media: &Path) -> Timeline {
        let mut timeline = Timeline::default();
        timeline.set_session("session-262");
        timeline.update(media, W0, 0, &progress_at(1_000, W0 + 1_000));
        timeline.update(media, W0, 0, &progress_at(60_000, W0 + 60_000));
        timeline.update(media, W0, 0, &progress_at(120_000, W0 + 120_000));
        timeline.gap(media);
        timeline.update(media, W0, 1, &progress_at(500, W0 + 210_500));
        timeline.update(media, W0, 1, &progress_at(30_000, W0 + 240_000));
        timeline.update(media, W0, 1, &progress_at(60_000, W0 + 270_000));
        timeline
    }

    fn recorded_with_gap(media: &Path) -> Timeline {
        let mut timeline = build_gap_timeline(media);
        timeline.finish(media).expect("finish");
        timeline
    }

    /// 原始 JSONL 与 `RecordWriter` 同格式：`t` 相对 writer_start_ms（W0）。
    fn raw_track() -> String {
        let mut raw = String::new();
        for line in [
            r#"{"t":0,"k":"chat","c":"开始了","col":16777215}"#,
            r#"{"t":45000,"k":"chat","c":"前半段","col":16777215,"u":"观众甲"}"#,
            r#"{"t":119500,"k":"gift","c":"礼物","col":16777215}"#,
            r#"{"t":130000,"k":"chat","c":"卡了吗","col":16777215}"#,
            r#"{"t":179999,"k":"chat","c":"仍在缺口","col":16777215}"#,
            r#"{"t":220000,"k":"chat","c":"回来了","col":16777215,"p":"top","u":"观众乙"}"#,
            r#"{"t":269000,"k":"chat","c":"恢复段末尾","col":16777215}"#,
            r#"{"t":275000,"k":"chat","c":"停滞尾部","col":16777215}"#,
        ] {
            raw.push_str(line);
            raw.push('\n');
        }
        // 末尾半行：进程被杀时 BufWriter 可能只落下一部分。
        raw.push_str(r#"{"t":276000,"k":"chat","c":"截断的末尾"#);
        raw
    }

    #[test]
    fn gap_120s_90s_60s_maps_danmaku_to_130s() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.set_session("session-262");
        timeline.update(&f.media, W0, 0, &progress_at(1_000, W0 + 1_000));
        assert!(!f.timeline().exists(), "无缺口不得创建旁挂");
        timeline.update(&f.media, W0, 0, &progress_at(60_000, W0 + 60_000));
        timeline.update(&f.media, W0, 0, &progress_at(120_000, W0 + 120_000));
        assert_eq!(timeline.duration_ms(), 120_000);
        assert!(!timeline.has_gap());
        assert!(!f.timeline().exists());

        // 20:02:00 最后有效进度，20:03:30 恢复写入。
        timeline.gap(&f.media);
        assert!(timeline.has_gap());
        assert!(f.timeline().exists(), "首次真实缺口立即原子落盘");
        assert!(temp_leftovers(f.dir()).is_empty());
        let after_gap = fs::read(f.timeline()).unwrap();
        timeline.gap(&f.media);
        assert_eq!(timeline.gaps.len(), 1, "重复 gap 幂等");
        assert_eq!(fs::read(f.timeline()).unwrap(), after_gap);
        assert_eq!(timeline.duration_ms(), 120_000, "等待期间冻结");
        assert_eq!(timeline.media_at(W0 + 150_000), None, "等待不计入媒体");

        // 新进程本地进度从 0 开始，但累计时长不重置：120_000 + 500。
        timeline.update(&f.media, W0, 1, &progress_at(500, W0 + 210_500));
        assert_eq!(timeline.duration_ms(), 120_500);
        timeline.note_part(1);
        timeline.update(&f.media, W0, 1, &progress_at(30_000, W0 + 240_000));
        assert_eq!(timeline.duration_ms(), 150_000);
        timeline.update(&f.media, W0, 1, &progress_at(60_000, W0 + 270_000));
        assert_eq!(timeline.duration_ms(), 180_000, "成品时长 = 120 + 60");
        assert!(!f.timeline().exists() || fs::read(f.timeline()).unwrap() != after_gap);

        // 20:03:40（恢复后第 10 秒）在成品第 130 秒。
        assert_eq!(timeline.media_at(W0 + 60_000), Some(60_000));
        assert_eq!(timeline.media_at(W0 + 120_000), Some(120_000));
        assert_eq!(timeline.media_at(W0 + 120_001), None);
        assert_eq!(timeline.media_at(W0 + 209_999), None);
        assert_eq!(timeline.media_at(W0 + 220_000), Some(130_000));
        assert_eq!(timeline.media_at(W0 + 270_000), Some(180_000));
        assert_eq!(timeline.media_at(W0 + 270_001), None);
        assert_eq!(timeline.wall_at(0), Some(W0));
        assert_eq!(
            timeline.wall_at(120_000),
            Some(W0 + 120_000),
            "边界归前段末尾"
        );
        assert_eq!(timeline.wall_at(130_000), Some(W0 + 220_000));
        assert_eq!(timeline.wall_at(180_000), Some(W0 + 270_000));
        assert_eq!(timeline.wall_at(180_001), None);

        timeline.finish(&f.media).unwrap();
        assert!(temp_leftovers(f.dir()).is_empty());
        let loaded = Timeline::load(&f.media).unwrap().expect("load");
        assert_eq!(loaded.duration_ms(), 180_000);
        assert_eq!(loaded.media_at(W0 + 220_000), Some(130_000));
        assert_eq!(loaded.wall_at(130_000), Some(W0 + 220_000));
        assert_eq!(loaded.session_id, "session-262");
        assert_eq!(loaded.writer_start_ms, W0);
        let gap = &loaded.gaps[0];
        assert_eq!(gap.from_wall_ms, W0 + 120_000);
        assert_eq!(gap.to_wall_ms, Some(W0 + 210_000));
        assert_eq!(gap.resume_part, Some(1));
        assert_eq!(gap.resume_media_ms, Some(120_000));
        assert_eq!(loaded.runs()[0].first_part, 0);
        assert_eq!(loaded.runs()[1].first_part, 1);
        assert_eq!(loaded.runs()[1].media_start_ms, 120_000);
        assert!(loaded.runs()[1].recovered);
        assert!(!loaded.is_calibrated());
        let disk: serde_json::Value =
            serde_json::from_slice(&fs::read(f.timeline()).unwrap()).unwrap();
        assert_eq!(disk["version"], TIMELINE_VERSION);
    }

    #[test]
    fn calibrate_raw_jsonl_drops_gap_and_tail_and_records_receipt() {
        let f = Fixture::new();
        let _ = recorded_with_gap(&f.media);
        let raw = raw_track();
        fs::write(&f.track, &raw).unwrap();
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        // 0→0, 45000→45000, 119500→119500, 220000(恢复第10秒)→130000, 269000→179000
        // 缺口内 130000/179999、末尾 275000、截断半行被剔除。
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        assert!(loaded.is_calibrated(), "校正后内存状态同步");
        assert_eq!(loaded.calibration.get().map(|record| record.count), Some(5));
        let rows: Vec<serde_json::Value> = fs::read_to_string(&f.track)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows.iter()
                .map(|row| row["t"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 45_000, 119_500, 130_000, 179_000]
        );
        assert_eq!(rows[3]["c"], "回来了");
        assert_eq!(rows[3]["t"], 130_000, "恢复后第 10 秒字幕落在成品第 130 秒");
        assert_eq!(rows[3]["u"], "观众乙");
        assert_eq!(rows[3]["p"], "top");
        assert_eq!(rows[1]["u"], "观众甲");
        assert_eq!(rows[2]["k"], "gift");

        let backup = f.backup();
        assert_eq!(
            fs::read(&backup).unwrap(),
            raw.as_bytes(),
            "原始 JSONL 完整保留"
        );
        let disk = Timeline::load(&f.media).unwrap().unwrap();
        let cal = disk.calibration.get().expect("calibration record");
        assert!(disk.is_calibrated());
        assert_eq!(cal.version, CALIBRATION_VERSION);
        assert_eq!(cal.count, 5);
        assert_eq!(cal.dropped, 4);
        assert_eq!(cal.input_bytes, raw.len() as u64);
        assert_eq!(cal.input_sha256, sha256_hex(raw.as_bytes()));
        let calibrated = fs::read(&f.track).unwrap();
        assert_eq!(cal.output_bytes, calibrated.len() as u64);
        assert_eq!(cal.output_sha256, sha256_hex(&calibrated));
        assert_eq!(cal.mapping_sha256.len(), 64);
        assert!(cal.calibrated_at_ms > 0);
        assert!(temp_leftovers(f.dir()).is_empty());
    }

    #[test]
    fn repeated_recovery_is_idempotent_and_never_double_shifts() {
        let f = Fixture::new();
        let _ = recorded_with_gap(&f.media);
        let raw = raw_track();
        fs::write(&f.track, &raw).unwrap();
        let backup = f.backup();
        let expected = [0i64, 45_000, 119_500, 130_000, 179_000];

        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        let first_track = fs::read(&f.track).unwrap();
        let first_backup = fs::read(&backup).unwrap();
        let first_timeline = fs::read(f.timeline()).unwrap();
        assert_eq!(track_times(&f.track), expected);
        assert_eq!(first_backup, raw.as_bytes());

        // 重复恢复：JSONL、备份、时间轴（含校正时刻）字节都不变。
        for _ in 0..2 {
            let loaded = Timeline::load(&f.media).unwrap().unwrap();
            assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
            assert_eq!(fs::read(&f.track).unwrap(), first_track);
            assert_eq!(fs::read(&backup).unwrap(), first_backup);
            assert_eq!(fs::read(f.timeline()).unwrap(), first_timeline);
            assert_eq!(track_times(&f.track), expected, "不能二次平移");
        }

        // 模拟已保全备份、但替换 JSONL 前崩溃：JSONL 仍是原件，从备份重算。
        fs::write(&f.track, &raw).unwrap();
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        assert_eq!(fs::read(&f.track).unwrap(), first_track);
        assert_eq!(track_times(&f.track), expected);
        assert_eq!(fs::read(&backup).unwrap(), raw.as_bytes());
        assert_eq!(fs::read(f.timeline()).unwrap(), first_timeline);

        // 备份已清理、校正记录仍在：按输出摘要识别，不再平移也不重造备份。
        fs::remove_file(&backup).unwrap();
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        assert_eq!(fs::read(&f.track).unwrap(), first_track);
        assert!(!backup.exists());
        assert_eq!(fs::read(f.timeline()).unwrap(), first_timeline);

        // 登记成功后清理旁挂和备份，保留校正后的 JSONL。
        Timeline::cleanup(&f.media, Some(&f.track));
        assert!(!f.timeline().exists());
        assert!(!backup.exists());
        assert_eq!(fs::read(&f.track).unwrap(), first_track);
        assert!(Timeline::load(&f.media).unwrap().is_none());
        assert!(temp_leftovers(f.dir()).is_empty());

        // 清理后仍拿着已加载的时间轴重复校正，也不二次平移。
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        assert_eq!(fs::read(&f.track).unwrap(), first_track);
        assert_eq!(track_times(&f.track), expected);
    }

    #[test]
    fn empty_raw_backup_cannot_wipe_track() {
        let f = Fixture::new();
        let _ = recorded_with_gap(&f.media);
        fs::write(&f.track, raw_track()).unwrap();
        fs::write(f.backup(), b"").unwrap();
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 5);
        assert_eq!(
            track_times(&f.track),
            vec![0, 45_000, 119_500, 130_000, 179_000]
        );
        assert_eq!(fs::read(f.backup()).unwrap(), raw_track().as_bytes());
    }

    #[test]
    fn corrupt_timeline_is_preserved_and_reported() {
        let f = Fixture::new();
        let _ = recorded_with_gap(&f.media);
        let valid = fs::read(f.timeline()).unwrap();
        let raw = raw_track();
        fs::write(&f.track, &raw).unwrap();
        let backup = f.backup();

        // 1) 截断的非法 JSON：报损坏且原样保留，原始弹幕不动。
        let garbage = br#"{"version":1,"runs":[{"media_start_ms":0"#.to_vec();
        fs::write(f.timeline(), &garbage).unwrap();
        let err = Timeline::load(&f.media).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read(f.timeline()).unwrap(),
            garbage,
            "破损旁挂必须原样保留"
        );
        assert_eq!(fs::read(&f.track).unwrap(), raw.as_bytes());
        assert!(!backup.exists());

        // 2) 版本不支持：不猜测、不改写。
        let mut future: serde_json::Value = serde_json::from_slice(&valid).unwrap();
        future["version"] = serde_json::json!(TIMELINE_VERSION + 1);
        let future = serde_json::to_vec_pretty(&future).unwrap();
        fs::write(f.timeline(), &future).unwrap();
        let err = Timeline::load(&f.media).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(f.timeline()).unwrap(), future);

        // 3) 结构损坏（有效区间不连续）：同样拒绝且原样保留。
        let mut broken: serde_json::Value = serde_json::from_slice(&valid).unwrap();
        broken["runs"][1]["media_start_ms"] = serde_json::json!(999_000);
        let broken = serde_json::to_vec_pretty(&broken).unwrap();
        fs::write(f.timeline(), &broken).unwrap();
        let err = Timeline::load(&f.media).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(f.timeline()).unwrap(), broken);

        // 4) 内存里的有效时间轴校正时，不得覆盖磁盘上的破损旁挂。
        let timeline = build_gap_timeline(&f.media);
        fs::write(f.timeline(), &garbage).unwrap();
        assert_eq!(timeline.calibrate(&f.track).unwrap(), 5);
        assert_eq!(fs::read(f.timeline()).unwrap(), garbage);
        assert_eq!(fs::read(&backup).unwrap(), raw.as_bytes());
        assert_eq!(
            track_times(&f.track),
            vec![0, 45_000, 119_500, 130_000, 179_000]
        );
        assert_eq!(
            Timeline::load(&f.media).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn zero_gap_recording_never_creates_sidecar() {
        let f = Fixture::new();
        let raw = "{\"t\":1000,\"k\":\"chat\",\"c\":\"a\",\"col\":1}\n{\"t\":5000,\"k\":\"chat\",\"c\":\"b\",\"col\":1}\n";
        fs::write(&f.track, raw).unwrap();
        let mut timeline = Timeline::default();
        timeline.update(&f.media, W0, 0, &Progress::default());
        assert_eq!(timeline.duration_ms(), 0, "没有有效进度不累计");
        timeline.gap(&f.media);
        assert!(!timeline.has_gap(), "有效内容前的中断不算缺口");
        assert!(!f.timeline().exists());

        timeline.update(&f.media, W0, 0, &progress_at(1_000, W0 + 1_000));
        timeline.update(&f.media, W0, 0, &progress_at(60_000, W0 + 60_000));
        timeline.finish(&f.media).unwrap();
        assert!(!timeline.has_gap());
        assert!(!f.timeline().exists(), "无缺口只在内存，封口也不建旁挂");
        assert!(!f.backup().exists());
        assert!(Timeline::load(&f.media).unwrap().is_none());
        assert_eq!(timeline.duration_ms(), 60_000);
        assert_eq!(timeline.media_at(W0 + 30_000), Some(30_000));
        assert_eq!(timeline.wall_at(30_000), Some(W0 + 30_000));
        assert_eq!(timeline.media_at(W0 - 1), None);
        assert_eq!(timeline.media_at(W0 + 60_001), None);
        assert_eq!(timeline.wall_at(60_001), None);

        // 无缺口时 calibrate 不触碰原始文件、不建备份。
        assert_eq!(timeline.calibrate(&f.track).unwrap(), 2);
        assert_eq!(fs::read_to_string(&f.track).unwrap(), raw);
        assert!(!f.backup().exists());
        assert!(!f.timeline().exists());

        // 只有零进度、缺口在有效内容前：仍然不写盘。
        let mut bare = Timeline::default();
        bare.update(&f.media, W0, 0, &progress_at(0, W0 + 1_000));
        bare.gap(&f.media);
        bare.finish(&f.media).unwrap();
        assert!(!f.timeline().exists());
        assert_eq!(bare.duration_ms(), 0);
    }

    #[test]
    fn partial_tail_and_unfinished_runs_keep_last_valid_interval() {
        // A. 恢复段只录到 30 秒就封口：finish 持久化最后区间，不补成 60 秒。
        let f = Fixture::new();
        let mut partial = Timeline::default();
        partial.update(&f.media, W0, 0, &progress_at(120_000, W0 + 120_000));
        partial.gap(&f.media);
        partial.update(&f.media, W0, 1, &progress_at(500, W0 + 210_500));
        partial.update(&f.media, W0, 1, &progress_at(30_000, W0 + 240_000));
        partial.finish(&f.media).unwrap();
        assert_eq!(partial.duration_ms(), 150_000);
        let finished = fs::read(f.timeline()).unwrap();
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.duration_ms(), 150_000);
        assert_eq!(loaded.gaps[0].to_wall_ms, Some(W0 + 210_000));
        assert_eq!(loaded.media_at(W0 + 235_000), Some(145_000));
        assert_eq!(loaded.media_at(W0 + 245_000), None);
        // 封口可重复，字节不变。
        let mut again = loaded.clone();
        again.finish(&f.media).unwrap();
        assert_eq!(fs::read(f.timeline()).unwrap(), finished);

        let raw = [
            r#"{"t":100000,"k":"chat","c":"前段","col":1}"#,
            r#"{"t":150000,"k":"chat","c":"缺口","col":1}"#,
            r#"{"t":235000,"k":"chat","c":"恢复第25秒","col":1}"#,
            r#"{"t":250000,"k":"chat","c":"封口之后","col":1}"#,
            r#"{"t":260000,"k":"chat","c":"半行"#,
        ]
        .join("\n");
        fs::write(&f.track, &raw).unwrap();
        assert_eq!(loaded.calibrate(&f.track).unwrap(), 2);
        assert_eq!(track_times(&f.track), vec![100_000, 145_000]);
        assert!(!fs::read_to_string(&f.track).unwrap().contains("半行"));
        assert_eq!(fs::read(f.backup()).unwrap(), raw.as_bytes());

        // B. 停在缺口里就封口：时长只到最后有效媒体，末尾缺口保持未闭合。
        let f2 = Fixture::new();
        let mut open_gap = Timeline::default();
        open_gap.update(&f2.media, W0, 0, &progress_at(120_000, W0 + 120_000));
        open_gap.gap(&f2.media);
        open_gap.finish(&f2.media).unwrap();
        let loaded = Timeline::load(&f2.media).unwrap().unwrap();
        assert_eq!(loaded.duration_ms(), 120_000);
        assert_eq!(loaded.gaps.len(), 1);
        assert_eq!(loaded.gaps[0].to_wall_ms, None);
        assert_eq!(loaded.gaps[0].resume_part, None);
        assert_eq!(loaded.gaps[0].resume_media_ms, None);
        assert_eq!(loaded.media_at(W0 + 180_000), None);
        fs::write(
            &f2.track,
            "{\"t\":60000,\"k\":\"chat\",\"c\":\"a\",\"col\":1}\n{\"t\":150000,\"k\":\"chat\",\"c\":\"b\",\"col\":1}\n{\"t\":160000,\"k\":\"chat\",\"c\":\"c\"",
        )
        .unwrap();
        assert_eq!(loaded.calibrate(&f2.track).unwrap(), 1);
        assert_eq!(track_times(&f2.track), vec![60_000]);

        // 加载后仍可恢复该缺口：继续累计而不是从头开始。
        let mut resumed = loaded;
        resumed.update(&f2.media, W0, 1, &progress_at(1_000, W0 + 201_000));
        assert_eq!(resumed.duration_ms(), 121_000);
        assert_eq!(resumed.gaps[0].to_wall_ms, Some(W0 + 200_000));
        assert_eq!(resumed.gaps[0].resume_part, Some(1));
        assert_eq!(resumed.gaps[0].resume_media_ms, Some(120_000));
        resumed.finish(&f2.media).unwrap();
        let reloaded = Timeline::load(&f2.media).unwrap().unwrap();
        assert_eq!(reloaded.duration_ms(), 121_000);
        assert_eq!(reloaded.gaps[0].to_wall_ms, Some(W0 + 200_000));
    }

    #[test]
    fn process_rebuild_keeps_cumulative_duration_and_tolerates_progress_jitter() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.update(&f.media, W0, 0, &progress_at(1_000, W0 + 1_000));
        // 旧进程最后有效进度 119.8s，进度上报时墙钟已到 120.0s（滞后约 200ms）。
        timeline.update(&f.media, W0, 0, &progress_at(119_800, W0 + 120_000));
        assert_eq!(timeline.duration_ms(), 119_800);
        timeline.gap(&f.media);
        assert_eq!(
            timeline.gaps[0].from_wall_ms,
            W0 + 120_000,
            "缺口从最后有效进度起算"
        );
        // 新进程本地进度从 0 开始，首块 300ms 在 210.5s 到达 → 恢复写入约在 210.2s。
        timeline.update(&f.media, W0, 1, &progress_at(300, W0 + 210_500));
        assert_eq!(timeline.duration_ms(), 120_100, "累计时长不因新进程重置");
        assert_eq!(timeline.gaps[0].to_wall_ms, Some(W0 + 210_200));
        timeline.update(&f.media, W0, 1, &progress_at(60_000, W0 + 270_000));
        assert_eq!(timeline.duration_ms(), 179_800, "等待不计入成品时长");
        // 恢复后第 10 秒字幕：媒体约 130s，新旧进度误差在数百毫秒内。
        let mapped = timeline.media_at(W0 + 220_200).expect("恢复段内");
        assert_eq!(mapped, 129_800);
        assert!((mapped - 130_000).abs() <= 500);
        assert_eq!(timeline.wall_at(mapped), Some(W0 + 220_200));
    }

    #[test]
    fn recovery_with_same_first_part_still_starts_new_run() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.update(&f.media, W0, 0, &progress_at(120_000, W0 + 120_000));
        timeline.gap(&f.media);
        // 新进程碰巧还从分片 0 开始，也必须按恢复段从累计时长接着走。
        timeline.update(&f.media, W0, 0, &progress_at(20_000, W0 + 230_000));
        assert_eq!(timeline.duration_ms(), 140_000);
        assert_eq!(timeline.runs().len(), 2);
        assert!(timeline.runs()[1].recovered);
        assert_eq!(timeline.gaps[0].to_wall_ms, Some(W0 + 210_000));
        assert_eq!(timeline.gaps[0].resume_part, Some(0));
        assert_eq!(timeline.gaps[0].resume_media_ms, Some(120_000));
        assert_eq!(timeline.media_at(W0 + 220_000), Some(130_000));
    }

    #[test]
    fn unmarked_process_rebuild_continues_cumulative_without_sidecar() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.update(&f.media, W0, 0, &progress_at(1_000, W0 + 1_000));
        timeline.update(&f.media, W0, 0, &progress_at(60_000, W0 + 60_000));
        // 重复进度不推进，墙钟终点冻结。
        timeline.update(&f.media, W0, 0, &progress_at(60_000, W0 + 65_000));
        assert_eq!(timeline.duration_ms(), 60_000);
        assert_eq!(timeline.media_at(W0 + 62_000), None);
        // 未调用 gap() 的兼容重建（升级切进程）：无缺口，累计接着走。
        timeline.update(&f.media, W0, 1, &progress_at(1_000, W0 + 61_000));
        assert!(!timeline.has_gap());
        assert!(!f.timeline().exists(), "未记录真实缺口时不写旁挂");
        assert_eq!(timeline.duration_ms(), 61_000);
        assert_eq!(timeline.runs().len(), 2);
        assert!(!timeline.runs()[1].recovered);
        assert_eq!(timeline.media_at(W0 + 61_000), Some(61_000));
        assert_eq!(timeline.wall_at(61_000), Some(W0 + 61_000));
        timeline.finish(&f.media).unwrap();
        assert!(!f.timeline().exists());
    }

    #[test]
    fn boundary_times_map_to_adjacent_runs() {
        let f = Fixture::new();
        let _ = recorded_with_gap(&f.media);
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.media_at(W0), Some(0));
        assert_eq!(loaded.media_at(W0 - 1), None);
        assert_eq!(loaded.media_at(W0 + 119_999), Some(119_999));
        assert_eq!(loaded.media_at(W0 + 120_000), Some(120_000));
        assert_eq!(loaded.media_at(W0 + 120_001), None);
        assert_eq!(loaded.media_at(W0 + 209_999), None);
        assert_eq!(loaded.media_at(W0 + 210_000), Some(120_000));
        assert_eq!(loaded.media_at(W0 + 210_001), Some(120_001));
        assert_eq!(loaded.media_at(W0 + 270_000), Some(180_000));
        assert_eq!(loaded.media_at(W0 + 270_001), None);
        assert_eq!(loaded.wall_at(0), Some(W0));
        assert_eq!(loaded.wall_at(119_999), Some(W0 + 119_999));
        assert_eq!(loaded.wall_at(120_000), Some(W0 + 120_000));
        assert_eq!(loaded.wall_at(120_001), Some(W0 + 210_001));
        assert_eq!(loaded.wall_at(179_999), Some(W0 + 269_999));
        assert_eq!(loaded.wall_at(180_000), Some(W0 + 270_000));
        assert_eq!(loaded.wall_at(180_001), None);
        assert_eq!(loaded.wall_at(-1), None);
    }

    #[test]
    fn calibrate_without_writer_start_or_track_is_safe() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.update(&f.media, 0, 0, &progress_at(10_000, W0 + 10_000));
        timeline.gap(&f.media);
        timeline.finish(&f.media).unwrap();
        let raw = "{\"t\":1000,\"k\":\"chat\",\"c\":\"a\",\"col\":1}\n";
        fs::write(&f.track, raw).unwrap();
        let err = timeline.calibrate(&f.track).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&f.track).unwrap(), raw);
        assert!(!f.backup().exists());

        // 缺失 JSONL 返回 0，不凭空创建任何文件。
        let f2 = Fixture::new();
        let _ = recorded_with_gap(&f2.media);
        let loaded = Timeline::load(&f2.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f2.track).unwrap(), 0);
        assert!(!f2.track.exists());
        assert!(!f2.backup().exists());
        assert!(Timeline::load(&f2.media)
            .unwrap()
            .unwrap()
            .calibration
            .get()
            .is_none());

        // 空 JSONL 同样不动盘。
        let f3 = Fixture::new();
        let _ = recorded_with_gap(&f3.media);
        fs::write(&f3.track, b"").unwrap();
        let loaded = Timeline::load(&f3.media).unwrap().unwrap();
        assert_eq!(loaded.calibrate(&f3.track).unwrap(), 0);
        assert!(!f3.backup().exists());
        assert!(!Timeline::load(&f3.media).unwrap().unwrap().is_calibrated());

        // 缺失旁挂 load 返回 None，缺失 JSONL 的无缺口 calibrate 返回 0。
        let missing = Fixture::new();
        assert!(Timeline::load(&missing.media).unwrap().is_none());
        assert_eq!(Timeline::default().calibrate(&missing.track).unwrap(), 0);
    }

    #[test]
    fn progress_ignores_headers_negative_and_stays_zero_until_media() {
        let mut state = ProgressState::default();
        let mut block = ProgressBlock::default();
        for (line, now) in [
            ("out_time_us=N/A", 10),
            ("out_time_ms=N/A", 10),
            ("out_time=N/A", 10),
            ("progress=continue", 10),
            ("out_time_us=-577014", 20),
            ("progress=continue", 20),
            ("out_time_us=0", 30),
            ("progress=continue", 30),
            ("out_time_us=999", 40),
            ("progress=continue", 40),
            ("frame=0", 50),
            ("", 50),
        ] {
            apply_progress_line(&mut state, &mut block, line, now);
        }
        assert_eq!(
            (
                state.snapshot.elapsed_ms,
                state.snapshot.last_ms,
                state.snapshot.first_ms
            ),
            (0, 0, 0)
        );
        assert!(state.snapshot.first_mono.is_none());
        assert!(state.boundary_samples.is_none());
        let progress = Progress::default();
        assert_eq!((progress.elapsed_ms(), progress.last_ms()), (0, 0));
        assert!(progress.snapshot().first_mono.is_none());
        assert!(progress.first_progress().is_none());
    }

    #[test]
    fn progress_parses_units_commits_blocks_and_freezes() {
        let mut state = ProgressState::default();
        let mut block = ProgressBlock::default();
        // 未遇到 progress= 行前不提交半截数据块。
        apply_progress_line(&mut state, &mut block, "out_time_us=500000", 100);
        assert_eq!((state.snapshot.elapsed_ms, state.snapshot.last_ms), (0, 0));
        assert!(state.snapshot.first_mono.is_none());
        apply_progress_line(&mut state, &mut block, "progress=continue", 100);
        assert_eq!(
            (state.snapshot.elapsed_ms, state.snapshot.last_ms),
            (500, 100)
        );
        assert_eq!(state.snapshot.first_ms, 100);
        let first_mono = state
            .snapshot
            .first_mono
            .expect("首次有效进度应采样单调时间");
        // out_time_ms 实际也是微秒；N/A 不覆盖已有候选。
        apply_progress_line(&mut state, &mut block, "out_time_us=N/A", 200);
        apply_progress_line(&mut state, &mut block, "out_time_ms=2500000", 200);
        apply_progress_line(&mut state, &mut block, "out_time=00:00:02.500000", 200);
        apply_progress_line(&mut state, &mut block, "progress=continue", 200);
        assert_eq!(
            (state.snapshot.elapsed_ms, state.snapshot.last_ms),
            (2_500, 200)
        );
        assert_eq!(
            (state.snapshot.first_ms, state.snapshot.first_mono),
            (100, Some(first_mono))
        );
        // out_time 时钟格式。
        apply_progress_line(&mut state, &mut block, "out_time=01:02:03.456789", 300);
        apply_progress_line(&mut state, &mut block, "progress=continue", 300);
        assert_eq!(
            (state.snapshot.elapsed_ms, state.snapshot.last_ms),
            (3_723_456, 300)
        );
        assert_eq!(
            (state.snapshot.first_ms, state.snapshot.first_mono),
            (100, Some(first_mono))
        );
        // 重复值、回退值不推进，首次双时钟与最后墙钟都冻结。
        apply_progress_line(&mut state, &mut block, "out_time_us=3723456", 400);
        apply_progress_line(&mut state, &mut block, "progress=continue", 400);
        apply_progress_line(&mut state, &mut block, "out_time_us=3000000", 500);
        apply_progress_line(&mut state, &mut block, "progress=continue", 500);
        assert_eq!(
            (state.snapshot.elapsed_ms, state.snapshot.last_ms),
            (3_723_456, 300)
        );
        assert_eq!(
            (state.snapshot.first_ms, state.snapshot.first_mono),
            (100, Some(first_mono))
        );
        // 退出前没有 progress= 行的最后一块，在 EOF 冲刷。
        apply_progress_line(&mut state, &mut block, "out_time_us=4000000000", 600);
        commit_progress_block(&mut state, &mut block, 600);
        assert_eq!(
            (state.snapshot.elapsed_ms, state.snapshot.last_ms),
            (4_000_000, 600)
        );
        assert_eq!(
            (state.snapshot.first_ms, state.snapshot.first_mono),
            (100, Some(first_mono))
        );
    }

    #[test]
    fn boundary_progress_samples_keep_both_clocks_and_are_bounded() {
        let mut state = ProgressState {
            boundary_samples: Some(Vec::with_capacity(MAX_BOUNDARY_SAMPLES)),
            ..ProgressState::default()
        };
        let mut block = ProgressBlock::default();
        for step in 1..=80_i64 {
            let before = Instant::now();
            apply_progress_line(
                &mut state,
                &mut block,
                &format!("out_time_us={}", step * 100_000),
                1_000 + step * 500,
            );
            apply_progress_line(
                &mut state,
                &mut block,
                "progress=continue",
                1_000 + step * 500,
            );
            let sample = state.boundary_samples.as_ref().unwrap().last().unwrap();
            if step <= MAX_BOUNDARY_SAMPLES as i64 {
                assert_eq!(sample.elapsed_ms, step * 100);
                assert_eq!(sample.wall_ms, 1_000 + step * 500);
                assert!(sample.mono >= before);
            }
        }
        let samples = state.boundary_samples.as_ref().unwrap();
        assert_eq!(samples.len(), MAX_BOUNDARY_SAMPLES);
        // 按重叠毫秒定位首次越过采样；两个时钟都来自推进当刻，不靠墙钟差推算。
        let overlap = 3_150;
        let crossing = samples.iter().find(|s| s.elapsed_ms > overlap).unwrap();
        assert_eq!(crossing.elapsed_ms, 3_200);
        assert_eq!(crossing.wall_ms, 1_000 + 32 * 500);
        // 非追踪状态不保存边界序列；重复/回退值不产生额外采样。
        let mut plain = ProgressState::default();
        let mut block = ProgressBlock::default();
        apply_progress_line(&mut plain, &mut block, "out_time_us=1000000", 50);
        apply_progress_line(&mut plain, &mut block, "progress=continue", 50);
        assert!(plain.boundary_samples.is_none());
        apply_progress_line(&mut plain, &mut block, "out_time_us=1000000", 60);
        apply_progress_line(&mut plain, &mut block, "progress=continue", 60);
        assert_eq!(plain.snapshot.last_ms, 50);
    }

    #[test]
    fn progress_sample_queries_use_event_time_and_first_crossing() {
        let base = Instant::now();
        let samples = vec![
            ProgressSample {
                elapsed_ms: 1_000,
                wall_ms: 10_000,
                mono: base + std::time::Duration::from_millis(100),
            },
            ProgressSample {
                elapsed_ms: 3_500,
                wall_ms: 11_000,
                mono: base + std::time::Duration::from_millis(900),
            },
            ProgressSample {
                elapsed_ms: 5_000,
                wall_ms: 12_000,
                mono: base + std::time::Duration::from_millis(1_700),
            },
        ];
        let progress = Progress::from_samples(samples.clone());
        assert_eq!(progress.first_progress(), Some(samples[0]));
        assert_eq!(progress.first_sample_past(1_000), Some(samples[1]));
        assert_eq!(progress.first_sample_past(3_499), Some(samples[1]));
        assert!(progress.first_sample_past(5_000).is_none());
        assert_eq!(progress.snapshot().elapsed_ms, 5_000);
        assert_eq!(progress.snapshot().first_ms, 10_000);
    }

    #[tokio::test]
    async fn progress_reader_updates_until_eof() {
        const SCRIPTED: &str = concat!(
            "out_time_us=N/A\nprogress=continue\n",
            "out_time_us=1250000\nout_time_ms=1250000\nout_time=00:00:01.250000\nprogress=continue\n",
            "out_time_us=1250000\nprogress=continue\n",
            "out_time_us=2500000\nout_time_ms=2500000\nout_time=00:00:02.500000\nprogress=end\n",
        );
        let before_wall = now_ms();
        let before_mono = Instant::now();
        let (progress, reader) = spawn_progress_reader(SCRIPTED.as_bytes());
        reader.await.unwrap();
        let after_mono = Instant::now();
        let after_wall = now_ms();
        assert_eq!(progress.elapsed_ms(), 2_500);
        assert!(progress.last_ms() >= before_wall && progress.last_ms() <= after_wall);
        let snapshot = progress.snapshot();
        assert!(snapshot.first_ms >= before_wall && snapshot.first_ms <= after_wall);
        assert!(snapshot
            .first_mono
            .is_some_and(|mono| mono >= before_mono && mono <= after_mono));
        assert_eq!(progress.clone().elapsed_ms(), 2_500);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn progress_takes_over_child_stdout() {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(concat!(
                "printf 'out_time_us=N/A\\nprogress=continue\\n",
                "out_time_us=700000\\nprogress=continue\\n",
                "out_time_us=1500000\\nprogress=end\\n'"
            ))
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let progress = progress(&mut child);
        assert!(child.wait().await.expect("wait").success());
        for _ in 0..200 {
            if progress.elapsed_ms() == 1_500 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(progress.elapsed_ms(), 1_500);
        assert!(progress.last_ms() > 0);
        assert!(progress.snapshot().first_mono.is_some());
    }

    fn splice_cut(old_part: u32, new_part: u32, overlap_ms: i64) -> Cut {
        Cut {
            old_part,
            keep_video: 10,
            keep_audio: 10,
            new_part,
            audio_shift_us: 0,
            overlap_ms,
            video_offset_us: 0,
        }
    }

    #[test]
    fn overlap_only_without_gap_keeps_original_wall_mapping_and_restores_raw() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.set_session("s1");
        timeline.update(&f.media, W0, 0, &progress_at(100_000, W0 + 100_000));
        let cut = splice_cut(0, 1, 4_000);
        // 立即重连（没有等待缺口）：新进程原始进度 10s，其中前 4s 是旧内容。
        timeline.update_spliced(&f.media, W0, 1, &progress_at(10_000, W0 + 110_000), &cut);
        assert_eq!(timeline.duration_ms(), 106_000);
        assert!(!timeline.has_gap(), "只有重叠不算真实等待缺口");
        assert!(timeline.has_splicing());
        assert!(timeline.has_mapping());
        assert_eq!(timeline.media_at(W0 + 98_000), Some(98_000));
        // 重叠回放的 4s 不再产生新的媒体时间，等待/回放墙钟区间没有媒体。
        assert_eq!(timeline.media_at(W0 + 102_000), None);
        assert_eq!(timeline.media_at(W0 + 105_000), Some(101_000));
        assert_eq!(timeline.wall_at(102_000), Some(W0 + 106_000));
        timeline.note_part(1);
        timeline.finish(&f.media).unwrap();
        assert!(f.timeline().is_file(), "只有重叠也必须持久化裁剪时间轴");
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.cuts(), std::slice::from_ref(&cut));
        assert_eq!(loaded.duration_ms(), 106_000);
        assert_eq!(loaded.media_at(W0 + 105_000), Some(101_000));

        // 回退原片：恢复未裁剪时间轴，重叠内容恢复计入 4s，墙钟仍按真实写入。
        let mut restored = loaded;
        assert!(restored.restore_raw_and_save(&f.media).unwrap());
        assert_eq!(restored.duration_ms(), 110_000);
        assert!(!restored.has_splicing());
        assert!(!restored.has_gap());
        assert!(!f.timeline().exists(), "无缺口的原片时间轴不保留旁挂");
        assert_eq!(restored.media_at(W0 + 105_000), Some(105_000));
        assert_eq!(restored.media_at(W0 + 110_000), Some(110_000));
    }

    #[test]
    fn overlap_with_wait_gap_and_duplicate_attempts_restore_raw_timeline() {
        let f = Fixture::new();
        let mut timeline = Timeline::default();
        timeline.set_session("s1");
        timeline.update(&f.media, W0, 0, &progress_at(100_000, W0 + 100_000));
        timeline.gap(&f.media);
        let cut = splice_cut(0, 1, 4_000);
        // 旧进程 100s 结束，等待到 103s 重启；新进程原始 10s（4s 重复 + 6s 新增）。
        timeline.update_spliced(&f.media, W0, 1, &progress_at(10_000, W0 + 113_000), &cut);
        assert_eq!(timeline.duration_ms(), 106_000);
        assert!(timeline.has_gap());
        assert_eq!(timeline.gaps[0].to_wall_ms, Some(W0 + 107_000));
        assert_eq!(timeline.media_at(W0 + 106_000), None);
        assert_eq!(timeline.media_at(W0 + 109_000), Some(102_000));
        timeline.note_part(1);

        // 第二次重建整段都是旧内容：有效时间轴冻结，重复片号落盘。
        timeline.gap(&f.media);
        timeline.note_duplicates(&f.media, W0, 2, &progress_at(5_000, W0 + 126_000), &[2]);
        assert_eq!(timeline.duration_ms(), 106_000);
        assert_eq!(timeline.duplicate_parts(), [2u32].as_slice());
        let loaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(loaded.duplicate_parts(), [2u32].as_slice());
        assert_eq!(loaded.duration_ms(), 106_000);

        // 回退原片：旧 100s + 新进程原始 10s（4s 重叠 + 6s 新增）+ 纯重复尝试 5s = 115s。
        let mut restored = loaded;
        assert!(restored.restore_raw_and_save(&f.media).unwrap());
        assert_eq!(restored.duration_ms(), 115_000);
        assert!(!restored.has_splicing());
        assert!(restored.has_gap());
        let reloaded = Timeline::load(&f.media).unwrap().unwrap();
        assert_eq!(reloaded.duration_ms(), 115_000);
        assert!(reloaded.cuts().is_empty());
        assert!(reloaded.duplicate_parts().is_empty());
    }
}
