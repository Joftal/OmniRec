//! 本地后处理（D5）：转 mp4 / 弹幕转 ASS / 多段合并。
//!
//! 全部在本地 ffmpeg 上跑，不上传任何数据；产物默认落在源文件旁边，
//! 命名沿用录制文件名，方便在访达里直接对照。

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use omnirec_ipc::{DanmakuProfile, PostProgress, PostResult};
use tauri::{AppHandle, Emitter};
#[cfg(test)]
use tokio::process::Command;

use crate::error::AppError;
use crate::ffmpeg;

/// 后处理进度事件：前端据此在按钮上显示百分比。
pub const EVENT_POST_PROGRESS: &str = "post://progress";

/// ASS 的纵向设计高度。横向 PlayRes 会按输出宽高比计算，保证 x/y 等比。
const PLAY_RES_Y: i64 = 720;
/// Canvas 的滚动生命周期；ASS 用同一时长，避免不同字宽导致速度漂移。
const DURATION_MS: f64 = 7900.0;
/// Canvas 滚动区域的上边距（CSS px）。
const LANE_TOP_PX: f64 = 4.0;
/// 顶部/底部固定弹幕停留 4.5 秒，与 Canvas 的 FIXED_DURATION 一致。
const FIXED_HOLD_MS: i64 = 4500;
const SC_MAX_LINES: usize = 3;
/// 行首禁止出现的标点；换行时让它悬挂在上一行末尾。
const SC_CLOSING_PUNCT: &[char] = &[
    '，', '。', '、', '；', '：', '！', '？', '）', '》', '」', '』', '】', '…', '％', '‰',
];
/// 行尾禁止出现的标点。
const SC_OPENING_PUNCT: &[char] = &['（', '《', '「', '『', '【'];
/// Canvas SC 卡片的 1× 几何（CSS px）。ASS 按输出尺寸换算成 PlayRes 单位。
const SC_CARD_W_PX: f64 = 300.0;
const SC_TOP_H_PX: f64 = 36.0;
const SC_BOTTOM_MIN_H_PX: f64 = 34.0;
const SC_LINE_H_PX: f64 = 19.0;
const SC_BODY_FONT_PX: f64 = 13.0;
const SC_HEADER_FONT_PX: f64 = 14.0;
const SC_PAD_X_PX: f64 = 12.0;
const SC_PAD_Y_PX: f64 = 10.0;
const SC_RADIUS_PX: f64 = 4.0;
const SC_GAP_PX: f64 = 8.0;
const SC_MARGIN_PX: f64 = 16.0;
const SC_BOTTOM_PX: f64 = 84.0;
const SC_MIN_MARGIN_PX: f64 = 10.0;
/// ASS 字幕没有 Canvas 那样的无限堆叠能力，最多排 3 个长卡槽位；
/// 短卡仍会在各自槽位内按实际高度贴底。
const SC_SLOTS: usize = 3;
/// blivechat classic 价格档：顶栏深色、正文浅色；浅色档配黑字，深色档配白字。
struct ScTier {
    header_bg: u32,
    content_bg: u32,
    header_fg: u32,
    content_fg: u32,
    /// 滚动模式下的正文亮色，保证叠在视频上可读。
    scroll_fg: u32,
}

fn sc_tier(price: u64) -> ScTier {
    let (header_bg, content_bg, header_fg, content_fg, scroll_fg) = if price == 0 {
        (0x99ECFF, 0x99ECFF, 0x000000, 0x000000, 0xB3F4FF)
    } else if price < 14 {
        (0x1565C0, 0x1E88E5, 0xFFFFFF, 0xFFFFFF, 0x64B5F6)
    } else if price < 35 {
        (0x00B8D4, 0x00E5FF, 0x000000, 0x000000, 0x18FFFF)
    } else if price < 70 {
        (0x00BFA5, 0x1DE9B6, 0x000000, 0x000000, 0x64FFDA)
    } else if price < 140 {
        (0xFFB300, 0xFFCA28, 0x212121, 0x212121, 0xFFD54F)
    } else if price < 350 {
        (0xE65100, 0xF57C00, 0xFFFFFF, 0xFFFFFF, 0xFFB74D)
    } else if price < 700 {
        (0xC2185B, 0xE91E63, 0xFFFFFF, 0xFFFFFF, 0xF06292)
    } else {
        (0xD00000, 0xE62117, 0xFFFFFF, 0xFFFFFF, 0xEF5350)
    };
    ScTier {
        header_bg,
        content_bg,
        header_fg,
        content_fg,
        scroll_fg,
    }
}

/// 录像旁挂的弹幕外观快照：`foo.jsonl` → `foo.danmaku.profile.json`。
pub(crate) fn danmaku_profile_path(jsonl: &Path) -> PathBuf {
    jsonl.with_extension("danmaku.profile.json")
}

/// 录制开始时写一份外观快照；ASS/后续烧录都读它，保证同一场录像可复现。
pub(crate) fn write_profile_sidecar(jsonl: &Path, profile: &DanmakuProfile) -> std::io::Result<()> {
    let profile = profile.sanitized();
    let raw = serde_json::to_vec_pretty(&profile)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    std::fs::write(danmaku_profile_path(jsonl), raw)
}

/// 读取快照；旧录像没有快照时回到内置默认值（开发期数据不兼容也安全）。
pub(crate) fn read_profile_sidecar(jsonl: &Path) -> DanmakuProfile {
    std::fs::read(danmaku_profile_path(jsonl))
        .ok()
        .and_then(|raw| serde_json::from_slice::<DanmakuProfile>(&raw).ok())
        .unwrap_or_default()
        .sanitized()
}

pub(crate) fn copy_profile_sidecar(source: &Path, out: &Path) -> std::io::Result<()> {
    let from = danmaku_profile_path(source);
    let to = danmaku_profile_path(out);
    // 分段收尾时 source 可能是 `foo.split-src`，out 是 `foo.jsonl`：
    // 两者的旁挂路径都会解析成同一个 `foo.danmaku.profile.json`。
    // 不判断同路径会让 macOS/Linux 的 fs::copy 以 O_TRUNC 打开源，
    // 直接把录制开始时写好的 Profile 截断为 0 字节。
    if from == to {
        return Ok(());
    }
    let input = match std::fs::File::open(&from) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    match std::fs::symlink_metadata(&to) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(()),
        Ok(meta) if meta.is_file() => {
            let mut input = input;
            let mut staged = tempfile::Builder::new()
                .prefix(".omnirec-copy-")
                .tempfile_in(to.parent().unwrap_or(Path::new(".")))?;
            std::io::copy(&mut input, staged.as_file_mut())?;
            staged.as_file().sync_all()?;
            staged.persist(to).map_err(|e| e.error)?;
            Ok(())
        }
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("弹幕外观目标不是普通文件：{}", to.display()),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            crate::post::publish_copy(input, &to)
        }
        Err(err) => Err(err),
    }
}

/// ffmpeg 的 out_time 是微秒；进度封顶 99，100 由「任务成功返回」表达。
fn percent_for(micros: i64, total_ms: i64) -> i64 {
    (micros / 1000 * 100 / total_ms.max(1)).clamp(0, 99)
}

fn describe_failure(label: &str, stderr: &str) -> String {
    let tail: String = stderr
        .lines()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");
    if tail.is_empty() {
        format!("{label} 失败（ffmpeg 无输出）")
    } else {
        format!("{label} 失败：{tail}")
    }
}

fn size_of(path: &Path) -> i64 {
    std::fs::metadata(path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0)
}

struct MergeCancelEntry {
    token: u64,
    tx: tokio::sync::watch::Sender<bool>,
}

fn merge_cancels() -> &'static Mutex<HashMap<String, MergeCancelEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, MergeCancelEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 合并取消登记守卫：任务结束/提前返回时自动移除登记，避免残留失效条目。
pub(crate) struct MergeCancelGuard {
    id: String,
    token: u64,
}

impl Drop for MergeCancelGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = merge_cancels().lock() {
            if guard
                .get(&self.id)
                .is_some_and(|entry| entry.token == self.token)
            {
                guard.remove(&self.id);
            }
        }
    }
}

/// 为一次合并登记取消通道；返回 RAII 守卫与接收端。
pub(crate) fn register_merge_cancel(
    id: &str,
) -> (MergeCancelGuard, tokio::sync::watch::Receiver<bool>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut guard = merge_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(previous) = guard.insert(id.to_string(), MergeCancelEntry { token, tx }) {
        let _ = previous.tx.send(true);
    }
    (
        MergeCancelGuard {
            id: id.to_string(),
            token,
        },
        rx,
    )
}

/// 取消匹配的合并任务，返回命中的登记数（重复调用幂等）。
pub(crate) fn cancel_merge(id: &str) -> usize {
    let guard = merge_cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(entry) = guard.get(id) else {
        return 0;
    };
    let _ = entry.tx.send(true);
    1
}

fn cancel_requested(cancel: &Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    cancel.as_ref().is_some_and(|rx| *rx.borrow())
}

async fn wait_merge_cancel(cancel: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    if let Some(rx) = cancel.as_mut() {
        let _ = rx.wait_for(|stopped| *stopped).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// 合并输入按扩展名归一化后的容器标识（大小写不敏感）。
pub(crate) fn container_key(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
        .unwrap_or_default()
}

/// 输入列表是否混用了不同封装容器（例如 `.mp4` + `.flv`）。
pub(crate) fn containers_are_mixed(paths: &[PathBuf]) -> bool {
    let mut first: Option<String> = None;
    for path in paths {
        let key = container_key(path);
        match &first {
            None => first = Some(key),
            Some(existing) if *existing != key => return true,
            _ => {}
        }
    }
    false
}

/// 只借用当前任务。读取进度的 future 与子进程一起结束，不能在取消/重试后继续上报。
#[derive(Clone, Copy)]
pub struct Progress<'a> {
    pub job: &'a crate::jobs::JobGuard,
    pub app: Option<&'a AppHandle>,
    pub session: &'a str,
    pub clip_ms: &'a [i64],
    pub total_ms: i64,
    pub offset_ms: i64,
    pub stage: &'static str,
    pub part: Option<(usize, usize)>,
}

impl Progress<'_> {
    pub(crate) fn report(&self, percent: i64) {
        let message = self.part.map(|(index, count)| format!("{index} / {count}"));
        self.job.progress(percent, self.stage, message.as_deref());
        if let Some(app) = self.app {
            let _ = app.emit(
                EVENT_POST_PROGRESS,
                PostProgress {
                    task: self.job.id().into(),
                    session_id: self.session.into(),
                    percent,
                    stage: self.stage.into(),
                    state: "running".into(),
                    message,
                },
            );
        }
    }
}

async fn report_progress(
    stdout: Option<tokio::process::ChildStdout>,
    progress: Option<&Progress<'_>>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (Some(stdout), Some(p)) = (stdout, progress) else {
        return;
    };
    let mut lines = BufReader::new(stdout).lines();
    let mut last = 0;
    while let Ok(Some(line)) = lines.next_line().await {
        let Some(micros) = line
            .strip_prefix("out_time_us=")
            .and_then(|v| v.parse::<i64>().ok())
        else {
            continue;
        };
        let percent = percent_for(
            micros.saturating_add(p.offset_ms.saturating_mul(1000)),
            p.total_ms,
        );
        if percent > last {
            last = percent;
            p.report(percent);
        }
    }
}

/// 持续监测实际写入卷。纯解码校验不产生媒体文件，不需要磁盘监测。
async fn watch_merge_space(output: Option<&Path>) -> AppError {
    use crate::cross_clip::space;
    let Some(dir) = output.and_then(Path::parent) else {
        return std::future::pending().await;
    };
    loop {
        if let Err(err) = space::check(fs4::available_space(dir).ok(), space::RESERVE) {
            return err;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn flv_packet_mismatch(line: &str) -> bool {
    let Some((address, fields)) = line
        .trim()
        .strip_prefix("[flv @ ")
        .and_then(|s| s.split_once("] Packet mismatch "))
    else {
        return false;
    };
    let address = address.strip_prefix("0x").unwrap_or(address);
    let mut values = fields.split_whitespace();
    !address.is_empty()
        && address.bytes().all(|b| b.is_ascii_hexdigit())
        && (0..3).all(|_| values.next().is_some_and(|v| v.parse::<i64>().is_ok()))
        && values.next().is_none()
}

async fn run_merge_ffmpeg_until(
    binary: &str,
    args: Vec<OsString>,
    output: Option<&Path>,
    progress: Option<&Progress<'_>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<bool, AppError> {
    if *shutdown.borrow() {
        return Err(AppError::User("应用正在退出，合并已取消".into()));
    }
    if cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::User("合并已取消".into()));
    }
    let mut command = crate::process::background_async(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let progress = progress.filter(|p| p.total_ms > 0);
    if progress.is_some() {
        command
            .args(["-progress", "pipe:1", "-stats_period", "0.2", "-nostats"])
            .stdout(Stdio::piped());
    }
    let mut child = command.spawn()?;
    crate::process::track_child(&child);
    use tokio::io::AsyncReadExt;
    let mut stream = child.stderr.take().expect("stderr configured as piped");
    let stderr_task = tokio::spawn(async move {
        let mut stderr = Vec::new();
        stream.read_to_end(&mut stderr).await?;
        Ok::<_, std::io::Error>(stderr)
    });
    let stdout = child.stdout.take();
    let status = match tokio::select! {
        _ = shutdown.wait_for(|stopped| *stopped) => Err(AppError::User("应用正在退出，合并已取消".into())),
        _ = wait_merge_cancel(&mut cancel) => Err(AppError::User("合并已取消".into())),
        err = watch_merge_space(output) => Err(err),
        status = async { tokio::join!(child.wait(),report_progress(stdout,progress)).0 } => status.map_err(AppError::from),
    } {
        Ok(status) => status,
        Err(err) => {
            // Release the output handle before MergeArtifacts removes the file on Windows.
            let _ = child.kill().await;
            return Err(err);
        }
    };
    let stderr = stderr_task
        .await
        .map_err(|e| AppError::Internal(e.to_string()))??;
    let diagnostics = String::from_utf8_lossy(&stderr);
    if !status.success() || !diagnostics.lines().all(flv_packet_mismatch) {
        return Err(AppError::Ffmpeg(describe_failure("合并", &diagnostics)));
    }
    Ok(!diagnostics.is_empty())
}

// Only on a recoverable FLV diagnostic, independently read past incorrect previous-tag
// sizes and compare packet totals for each copied A/V track. Ambiguous layouts fail closed.
type PacketCounts = std::collections::BTreeMap<String, (String, u64)>;

async fn packet_counts(probe: &str, path: &Path, source: bool) -> Result<PacketCounts, AppError> {
    #[derive(serde::Deserialize)]
    struct Streams {
        streams: Vec<Stream>,
    }
    #[derive(serde::Deserialize)]
    struct Stream {
        codec_type: String,
        codec_name: Option<String>,
        nb_read_packets: Option<String>,
    }
    let invalid = || AppError::Ffmpeg(format!("无法验证音视频包数：{}", path.display()));
    let mut command = crate::process::background_async(probe);
    command.args(["-v", "error"]);
    if source {
        command.args(["-flv_ignore_prevtag", "1"]);
    }
    let output = crate::process::media_probe(
        command
            .args([
                "-count_packets",
                "-show_entries",
                "stream=codec_type,codec_name,nb_read_packets",
                "-of",
                "json",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        Duration::from_secs(120),
    )
    .await
    .map_err(|_| invalid())?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(invalid());
    }
    let parsed: Streams = serde_json::from_slice(&output.stdout).map_err(|_| invalid())?;
    let mut counts = PacketCounts::new();
    for stream in parsed.streams {
        if !matches!(stream.codec_type.as_str(), "audio" | "video") {
            continue;
        }
        let count = stream
            .nb_read_packets
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(&invalid)?;
        let codec = stream.codec_name.ok_or_else(&invalid)?;
        if counts.insert(stream.codec_type, (codec, count)).is_some() {
            return Err(invalid());
        }
    }
    if counts.is_empty() {
        return Err(invalid());
    }
    Ok(counts)
}

pub(crate) async fn verify_merge_packets(sources: &[PathBuf], out: &Path) -> Result<(), AppError> {
    let probe = ffmpeg::probe_binary_async()
        .await
        .ok_or_else(|| AppError::Ffmpeg("需要 ffprobe 核对合并成品".into()))?;
    let mut remaining = packet_counts(&probe, out, false).await?;
    let mismatch = || AppError::Ffmpeg("合并成品与输入的音视频包不一致".into());
    for source in sources {
        let counts = packet_counts(&probe, source, true).await?;
        if counts.len() != remaining.len() {
            return Err(mismatch());
        }
        for (kind, (codec, count)) in counts {
            let (expected_codec, left) = remaining.get_mut(&kind).ok_or_else(&mismatch)?;
            if *expected_codec != codec {
                return Err(mismatch());
            }
            *left = left.checked_sub(count).ok_or_else(&mismatch)?;
        }
    }
    if remaining.values().any(|(_, left)| *left != 0) {
        return Err(mismatch());
    }
    Ok(())
}

/// Pick a name for the video and its sidecars. The final rename is exclusive too.
pub(crate) fn available_merge_output(dir: &Path, stamp: &str) -> Result<PathBuf, AppError> {
    for index in 0..1000u32 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("-{index}")
        };
        let candidate = dir.join(format!("合并-{stamp}{suffix}.mp4"));
        if crate::filename::recording_stem_in_use(&candidate)? {
            continue;
        }
        let mut occupied = false;
        for ext in ["mp4", "jsonl", "ass", "danmaku.profile.json", "concat.txt"] {
            match candidate.with_extension(ext).symlink_metadata() {
                Ok(_) => {
                    occupied = true;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(AppError::from_io(err, &candidate)),
            }
        }
        if !occupied {
            return Ok(candidate);
        }
    }
    Err(AppError::User("同一秒合并次数过多，请稍后重试".into()))
}

#[cfg(test)]
fn reserve_merge_output(first: &Path, stamp: &str) -> Result<PathBuf, AppError> {
    let _names = crate::filename::lock_recording_names();
    let out = available_merge_output(first.parent().unwrap(), stamp)?;
    std::fs::File::create_new(&out)?;
    Ok(out)
}

/// 合并失败时清掉本次占位的成品和清单，别把 0 字节 MP4 留在录制目录。
struct MergeArtifacts {
    out: PathBuf,
    list: PathBuf,
    keep: bool,
}

impl Drop for MergeArtifacts {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = std::fs::remove_file(&self.out);
        let _ = std::fs::remove_file(&self.list);
    }
}

fn ensure_file(src: &Path) -> Result<(), AppError> {
    if !src.is_file() {
        return Err(AppError::Path(format!("源文件不存在：{}", src.display())));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeDurationExpectation {
    pub total_ms: u64,
    pub min_clip_ms: Option<u64>,
}

/// 真实直播流拼接常见卡顿时间戳跳变与音视频轨尾差，容差只用来拦截“真正漏片/提前截断”，
/// 不应因为几秒正常漂移卡死用户：
/// - 宽松漂移预算：每段 300ms 或总时长的 2%，封顶 60 秒、下限 250ms；
/// - 最短段约束：不超过最短单段的 60%，但保留 `max(总时长 1% 封顶 60 秒, 250ms)` 下限，
///   避免多段长直播里混入 1 条极短片段就把整场几小时合并卡死。
fn merge_duration_tolerance_ms(clip_count: usize, expected: MergeDurationExpectation) -> u64 {
    let generous = (clip_count as u64)
        .saturating_mul(300)
        .max(expected.total_ms / 50)
        .clamp(250, 60_000);
    let ratio_floor = (expected.total_ms / 100).clamp(250, 60_000);
    match expected.min_clip_ms {
        Some(shortest) => generous.min((shortest * 6 / 10).max(ratio_floor)),
        None => generous,
    }
}

fn merge_duration_is_short(
    actual_ms: u64,
    clip_count: usize,
    expected: MergeDurationExpectation,
) -> bool {
    let tolerance = merge_duration_tolerance_ms(clip_count, expected);
    actual_ms.saturating_add(tolerance) < expected.total_ms
}

// 多段录制合并成一个 mp4：用 concat 解复用器直接拷流，不做二次编码。
#[cfg(test)]
async fn merge(
    sources: &[PathBuf],
    expected: Option<MergeDurationExpectation>,
    progress: Option<&Progress<'_>>,
) -> Result<PostResult, AppError> {
    let first = sources
        .first()
        .ok_or_else(|| AppError::User("至少需要两段录像才能合并".into()))?;
    let out = reserve_merge_output(first, &crate::clock::format_now_local("%Y%m%d-%H%M%S"))?;
    merge_into(out, sources, expected, progress).await
}

#[cfg(test)]
pub(crate) async fn merge_into(
    out: PathBuf,
    sources: &[PathBuf],
    expected: Option<MergeDurationExpectation>,
    progress: Option<&Progress<'_>>,
) -> Result<PostResult, AppError> {
    merge_into_with_cancel(out, sources, expected, progress, None).await
}

pub(crate) async fn merge_into_with_cancel(
    out: PathBuf,
    sources: &[PathBuf],
    expected: Option<MergeDurationExpectation>,
    progress: Option<&Progress<'_>>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<PostResult, AppError> {
    let binary = ffmpeg::binary();
    merge_into_until_cancellable(
        &binary,
        out,
        sources,
        expected,
        progress,
        crate::process::subscribe_shutdown(),
        cancel,
    )
    .await
}

#[cfg(all(test, unix))]
async fn merge_into_until(
    binary: &str,
    out: PathBuf,
    sources: &[PathBuf],
    expected: Option<MergeDurationExpectation>,
    progress: Option<&Progress<'_>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<PostResult, AppError> {
    merge_into_until_cancellable(binary, out, sources, expected, progress, shutdown, None).await
}

struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn merge_into_until_cancellable(
    binary: &str,
    out: PathBuf,
    sources: &[PathBuf],
    expected: Option<MergeDurationExpectation>,
    progress: Option<&Progress<'_>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<PostResult, AppError> {
    let list_path = out.with_extension("concat.txt");
    let mut list_file = std::fs::File::create_new(&list_path).map_err(|err| {
        let _ = std::fs::remove_file(&out);
        AppError::from_io(err, &list_path)
    })?;
    let mut artifacts = MergeArtifacts {
        out: out.clone(),
        list: list_path.clone(),
        keep: false,
    };
    if *shutdown.borrow() {
        return Err(AppError::User("应用正在退出，合并已取消".into()));
    }
    if cancel_requested(&cancel) {
        return Err(AppError::User("合并已取消".into()));
    }
    if sources.len() < 2 {
        return Err(AppError::User("至少需要两段录像才能合并".into()));
    }
    for src in sources {
        ensure_file(src)?;
        if expected.is_none() {
            crate::post::validate_media(src).await.map_err(|err| {
                AppError::User(format!(
                    "录像无法读取，已停止合并：{}（{err}）",
                    src.display()
                ))
            })?;
        }
    }
    let mut temp_files = TempFiles(Vec::new());
    // 混合封装完整读写两次。两次各占一个总时长，预转换按分段时长累进。
    let mixed = containers_are_mixed(sources);
    let concat = progress.map(|p| {
        if mixed {
            Progress {
                total_ms: p.total_ms.saturating_mul(2),
                offset_ms: p.total_ms,
                ..*p
            }
        } else {
            *p
        }
    });
    let effective_sources: Vec<PathBuf> = if mixed {
        // 混合封装（如 mp4 + flv）不能直接喂给 concat demuxer，否则异构分段
        // 会被静默丢弃。先在本次合并工作目录内无损 remux 成统一 MPEG-TS，
        // 再由 concat 一次性拼接；中间文件由 TempFiles 在成功/失败/取消时清理。
        let dir = out.parent().unwrap_or_else(|| Path::new("."));
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut converted = Vec::with_capacity(sources.len());
        let mut offset_ms = 0;
        for (index, src) in sources.iter().enumerate() {
            if cancel_requested(&cancel) {
                return Err(AppError::User("合并已取消".into()));
            }
            let target = dir.join(format!(".omnirec-merge-input-{index}-{}.ts", &nonce[..8]));
            temp_files.0.push(target.clone());
            let args: Vec<OsString> = vec![
                "-hide_banner".into(),
                "-nostdin".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                src.as_os_str().to_os_string(),
                "-map".into(),
                "0:v?".into(),
                "-map".into(),
                "0:a?".into(),
                "-c".into(),
                "copy".into(),
                "-f".into(),
                "mpegts".into(),
                target.as_os_str().to_os_string(),
            ];
            let current = concat.map(|p| Progress {
                offset_ms,
                stage: "preparing",
                part: Some((index + 1, sources.len())),
                ..p
            });
            if let Some(p) = current {
                p.report(percent_for(offset_ms * 1000, p.total_ms));
                offset_ms += p.clip_ms[index];
            }
            run_merge_ffmpeg_until(
                binary,
                args,
                Some(&target),
                current.as_ref(),
                shutdown.clone(),
                cancel.clone(),
            )
            .await?;
            if cancel_requested(&cancel) {
                return Err(AppError::User("合并已取消".into()));
            }
            converted.push(target);
        }
        converted
    } else {
        sources.to_vec()
    };
    if cancel_requested(&cancel) {
        return Err(AppError::User("合并已取消".into()));
    }
    let mut list = String::new();
    for src in &effective_sources {
        // concat 清单按清单所在目录解析相对路径；源可能是旧版本留下的相对
        // 路径，直接写进去会把目录拼两次。统一转成绝对路径再写。
        let absolute = std::path::absolute(src).unwrap_or_else(|_| src.clone());
        let escaped = absolute.to_string_lossy().replace('\'', "'\\''");
        list.push_str(&format!("file '{escaped}'\n"));
    }
    std::io::Write::write_all(&mut list_file, list.as_bytes())?;
    drop(list_file);

    // Keep recoverable FLV previous-tag diagnostics for the independent packet check.
    // Other error-level diagnostics can mean an unreadable input even when ffmpeg exits 0.
    let mut args: Vec<OsString> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.as_os_str().to_os_string(),
        "-c".into(),
        "copy".into(),
    ];
    if matches!(
        out.extension().and_then(|e| e.to_str()),
        Some("mp4" | "mov" | "m4v")
    ) {
        args.extend([OsString::from("-movflags"), OsString::from("+faststart")]);
    }
    args.push(out.as_os_str().to_os_string());
    let started = std::time::Instant::now();
    if let Some(p) = concat {
        p.report(percent_for(p.offset_ms * 1000, p.total_ms));
    }
    if run_merge_ffmpeg_until(
        binary,
        args,
        Some(&out),
        concat.as_ref(),
        shutdown,
        cancel.clone(),
    )
    .await?
    {
        verify_merge_packets(sources, &out).await?;
    }
    if cancel_requested(&cancel) {
        return Err(AppError::User("合并已取消".into()));
    }
    let size = size_of(&out);
    if size == 0 {
        return Err(AppError::Ffmpeg("合并输出为空".into()));
    }
    let mut message = format!("共 {} 段", sources.len());
    let (duration_ms, video_size) = match crate::post::probe_burn_source(&out).await {
        Ok(info) => (
            (info.duration_ms > 0).then_some(info.duration_ms),
            info.display_size(),
        ),
        Err(_) => (None, None),
    };
    if cancel_requested(&cancel) {
        return Err(AppError::User("合并已取消".into()));
    }
    let mut shortfall_ms = None;
    if let Some(expected) = expected {
        let actual_ms =
            duration_ms.ok_or_else(|| AppError::Ffmpeg("无法验证合并产物时长".into()))?;
        if merge_duration_is_short(actual_ms, sources.len(), expected) {
            let tolerance = merge_duration_tolerance_ms(sources.len(), expected);
            return Err(AppError::Ffmpeg(format!(
                "合并产物时长不足：预期 {} 毫秒，实际 {} 毫秒（允许误差 {} 毫秒）",
                expected.total_ms, actual_ms, tolerance
            )));
        }
        let gap = expected.total_ms.saturating_sub(actual_ms);
        if gap >= 3_000 {
            shortfall_ms = Some(gap);
            let shortfall_sec = gap as f64 / 1000.0;
            tracing::warn!(
                target: "omnirec_lib::postprocess",
                task = "merge",
                out = %out.display(),
                sources = sources.len(),
                expected_ms = expected.total_ms,
                actual_ms,
                shortfall_ms = gap,
                "合并完成但成品略短于预期时长（多见于直播卡顿跳时间戳或音视频轨尾差）"
            );
            message = format!(
                "共 {} 段（比预期略短 {} 秒，建议核对后再清理原片）",
                sources.len(),
                shortfall_sec
            );
        }
    }
    let _ = std::fs::remove_file(&list_path);
    artifacts.keep = true;
    tracing::info!(
        target: "omnirec_lib::postprocess",
        task = "merge",
        sources = sources.len(),
        out = %out.display(),
        bytes = size,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "多段合并完成"
    );
    Ok(PostResult {
        overlap_message: None,
        kind: "merge".into(),
        path: out.to_string_lossy().to_string(),
        size,
        duration_ms,
        video_width: video_size.map(|(w, _)| w),
        video_height: video_size.map(|(_, h)| h),
        mixed_dimensions: None,
        shortfall_ms,
        warning: None,
        message: Some(message),
    })
}

/// 合并录像时按顺序拼接各段弹幕；t 按前一段的时长整体后移。
///
/// 某段没有弹幕文件时仍然推进时间轴，保证后续弹幕不会错位。
#[cfg(test)]
pub struct DanmakuSource {
    pub jsonl: Option<PathBuf>,
    pub duration_ms: i64,
}

pub(crate) struct MergedChat {
    pub path: Option<PathBuf>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

#[cfg(test)]
pub(crate) fn merge_danmaku(
    sources: &[DanmakuSource],
    out_video: &Path,
) -> std::io::Result<MergedChat> {
    use std::io::{BufRead, BufReader, Write};
    let out = out_video.with_extension("jsonl");
    let dir = out.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".omnirec-merge-chat-")
        .tempfile_in(dir)?;
    let mut writer = std::io::BufWriter::new(temp.as_file_mut());
    let mut offset = 0i64;
    let mut count = 0u64;
    let mut warnings = Vec::new();
    for source in sources {
        let start = offset;
        offset = offset.saturating_add(source.duration_ms.max(0));
        let Some(track) = &source.jsonl else { continue };
        let mut bad_line = false;
        if !track.is_absolute() {
            warnings.push(format!("{} (relative path)", track.display()));
            continue;
        }
        let file = match std::fs::File::open(track) {
            Ok(file) => file,
            Err(err) => {
                warnings.push(format!("{} ({err})", track.display()));
                continue;
            }
        };
        let mut reader = BufReader::new(file);
        let mut raw = Vec::new();
        let mut line_no = 0u64;
        let mut first_bad_utf8 = None;
        let mut bad_utf8_count = 0u64;
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => {
                    warnings.push(format!("{} ({err})", track.display()));
                    break;
                }
            }
            line_no += 1;
            let line = match std::str::from_utf8(&raw) {
                Ok(line) => line.trim(),
                Err(_) => {
                    // 单行坏字节只跳过这一行，不能中止该文件剩余有效弹幕。
                    if first_bad_utf8.is_none() {
                        first_bad_utf8 = Some(line_no);
                    }
                    bad_utf8_count += 1;
                    continue;
                }
            };
            if line.is_empty() {
                continue;
            }
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
                bad_line = true;
                continue;
            };
            let Some(t) = value.get("t").and_then(serde_json::Value::as_i64) else {
                bad_line = true;
                continue;
            };
            value["t"] = serde_json::json!(t.saturating_add(start));
            writeln!(writer, "{value}")?;
            count += 1;
        }
        if let Some(line_no) = first_bad_utf8 {
            let label =
                crate::i18n::text("跳过非法 UTF-8 弹幕行", "skipped invalid UTF-8 chat line");
            if bad_utf8_count > 1 {
                warnings.push(format!(
                    "{}:{line_no} ({label} ×{bad_utf8_count})",
                    track.display()
                ));
            } else {
                warnings.push(format!("{}:{line_no} ({label})", track.display()));
            }
        }
        if bad_line {
            warnings.push(format!(
                "{} ({})",
                track.display(),
                crate::i18n::text("无效的弹幕行", "invalid chat record")
            ));
        }
    }
    writer.flush()?;
    drop(writer);
    if count == 0 {
        return Ok(MergedChat {
            path: None,
            notes: Vec::new(),
            warnings,
        });
    }
    temp.as_file().sync_all()?;
    crate::fsutil::persist_named_noclobber(temp, &out).map_err(|err| err.error)?;
    if let Some(source) = sources
        .iter()
        .filter_map(|s| s.jsonl.as_deref())
        .find(|p| danmaku_profile_path(p).is_file())
    {
        if let Err(err) = copy_profile_sidecar(source, &out) {
            warnings.push(format!(
                "{} ({err})",
                danmaku_profile_path(source).display()
            ));
        }
    }
    Ok(MergedChat {
        path: Some(out),
        notes: Vec::new(),
        warnings,
    })
}

/// 按时间区间从整场 JSONL 切出单个片段，并把 t 归零到片段起点。
///
/// 分割录制只维护一条 RecordWriter；收尾时用它给每个片段生成独立 JSONL，
/// 这样每段 ASS 的时间轴都与自己的视频对齐，媒体库也能逐段显示弹幕数量。
/// 区间是 [start_ms, end_ms)，end 为 None 表示到文件末尾。
pub fn slice_danmaku(
    jsonl: &Path,
    out: &Path,
    start_ms: i64,
    end_ms: Option<i64>,
) -> std::io::Result<u64> {
    use std::io::{BufRead, BufReader, Write as _};

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::Builder::new();
    staged.prefix(".omnirec-copy-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = match std::fs::metadata(out) {
            Ok(meta) => meta.permissions(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::Permissions::from_mode(0o666)
            }
            Err(e) => return Err(e),
        };
        // Apply the same umask as opening a regular JSONL file for the first time.
        staged.permissions(permissions);
    }
    let mut temp = staged.tempfile_in(parent)?;
    let mut writer = std::io::BufWriter::new(temp.as_file_mut());
    let mut count = 0u64;
    for line in BufReader::new(std::fs::File::open(jsonl)?).split(b'\n') {
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&line?) else {
            continue;
        };
        let Some(at) = value.get("t").and_then(serde_json::Value::as_i64) else {
            continue;
        };
        if at < start_ms || end_ms.is_some_and(|end| at >= end) {
            continue;
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("t".into(), serde_json::Value::from((at - start_ms).max(0)));
        }
        writeln!(writer, "{value}")?;
        count += 1;
    }
    writer.flush()?;
    drop(writer);
    if count == 0 {
        match std::fs::remove_file(out) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
    } else {
        temp.as_file().sync_all()?;
        temp.persist(out).map_err(|e| e.error)?;
        // 分割片段各自带一份外观快照，媒体库里逐段导出 ASS 时不会丢配置。
        copy_profile_sidecar(jsonl, out)?;
    }
    Ok(count)
}

/// 弹幕 JSONL → ASS 字幕：聊天从右向左滚动，礼物/上舰固定在图上方居中。
///
/// 直播里的礼物与上舰本来就是「悬停公告」，跟着聊天一起滚会看不清，
/// 所以给它们单独的 `\an8\pos` 定位和 5 秒停留时间。
/// ASS 只能声明一个字体。macOS 用苹方；Windows 必须换成雅黑，否则 libass
/// 找不到 PingFang SC 会退到无中文字形的字体。Linux 用发行版常见的 Noto。
fn danmaku_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "PingFang SC"
    } else if cfg!(target_os = "windows") {
        "Microsoft YaHei"
    } else {
        "Noto Sans CJK SC"
    }
}

/// Count readable chat records even when a previous export already exists.
pub fn recovered_chat_count(jsonl: &Path) -> std::io::Result<i64> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(jsonl)?);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(count);
        }
        if serde_json::from_slice::<serde_json::Value>(&line)
            .ok()
            .is_some_and(|v| v["c"].as_str().is_some_and(|c| !c.trim().is_empty()))
        {
            count += 1;
        }
    }
}

/// 录制里的一行，已归一化成 ASS 渲染需要的形式。
struct AssLine {
    at: i64,
    text: String,
    user: String,
    colour: u32,
    position: String,
    sc: Option<omnirec_ipc::SuperChatInfo>,
}

/// ASS 颜色不把 0x000000 当默认白色，SC 卡片里的纯黑文字要原样保留。
fn ass_css_colour(rgb: u32) -> String {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    format!("&H00{b:02X}{g:02X}{r:02X}&")
}

fn ass_round_rect(w: i64, h: i64, r: i64) -> String {
    let r = r.min(w / 2).min(h / 2).max(0);
    format!(
        "m {r} 0 l {} 0 b {w} 0 {w} {r} {w} {r} l {w} {} b {w} {h} {} {h} {} {h} l {r} {h} b 0 {h} 0 {} 0 {} l 0 {r} b 0 0 {r} 0 {r} 0",
        w - r,
        h - r,
        w - r,
        w - r,
        h - r,
        h - r,
    )
}

/// 只有上方两角是圆角的矩形，用于 SC 顶栏：下缘必须平直，不能露出底卡颜色。
fn ass_round_rect_top(w: i64, h: i64, r: i64) -> String {
    let r = r.min(w / 2).min(h / 2).max(0);
    format!(
        "m {r} 0 l {} 0 b {w} 0 {w} {r} {w} {r} l {w} {h} l 0 {h} l 0 {r} b 0 0 {r} 0 {r} 0",
        w - r
    )
}

fn wrap_sc_text(text: &str, size: f64, max_width: f64) -> Vec<String> {
    let max_chars_width = |line: &str| -> f64 {
        line.chars()
            .map(|ch| {
                if (ch as u32) < 0x2E80 {
                    size * 0.55
                } else {
                    size
                }
            })
            .sum()
    };
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            continue;
        }
        let next = format!("{current}{ch}");
        if !current.is_empty() && max_chars_width(&next) > max_width {
            // 行首禁则：最多悬挂 2 个标点；连续 12 个“！”不能无限撑出卡片。
            if SC_CLOSING_PUNCT.contains(&ch) {
                let trailing = current
                    .chars()
                    .rev()
                    .take_while(|one| SC_CLOSING_PUNCT.contains(one))
                    .count();
                if trailing < 2 {
                    current.push(ch);
                    continue;
                }
            }
            // 行尾禁则：左括号/左引号不能留在行末。
            if let Some(last) = current.chars().last() {
                if SC_OPENING_PUNCT.contains(&last) && current.chars().count() > 1 {
                    current.pop();
                    lines.push(std::mem::take(&mut current));
                    if lines.len() == SC_MAX_LINES {
                        break;
                    }
                    current.push(last);
                    current.push(ch);
                    continue;
                }
            }
            lines.push(std::mem::take(&mut current));
            if lines.len() == SC_MAX_LINES {
                break;
            }
        }
        current.push(ch);
    }
    if lines.len() < SC_MAX_LINES && !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    // 超过两行时在最后一行补省略号，避免 STR 文本溢出卡片。
    let consumed: usize = lines.iter().map(|l| l.chars().count()).sum();
    if consumed < text.chars().filter(|c| *c != '\n' && *c != '\r').count() {
        if let Some(last) = lines.last_mut() {
            let with_ellipsis = format!("{last}…");
            *last = fit_ass_text(&with_ellipsis, size, max_width);
        }
    }
    lines
}

/// 按估算宽度截断用户名，超宽时补省略号；B 站卡片用户名上限 125 CSS px。
fn fit_ass_text(text: &str, size: f64, max_width: f64) -> String {
    let width = |line: &str| -> f64 {
        line.chars()
            .map(|ch| {
                if (ch as u32) < 0x2E80 {
                    size * 0.55
                } else {
                    size
                }
            })
            .sum()
    };
    if width(text) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let next = format!("{out}{ch}");
        if width(&next) + size > max_width {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// 目标 ASS 画布。宽高是最终视频的**显示像素**，调用方需先应用 SAR 和 rotation。
#[derive(Clone, Copy, Debug)]
pub(crate) struct AssCanvas {
    pub width: u32,
    pub height: u32,
}

impl Default for AssCanvas {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
        }
    }
}

impl AssCanvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
        }
    }

    /// 保持 720 的纵向设计高度，横向按真实宽高比展开。
    /// 这样 libass 的 x/y 缩放一致，滚动弹幕不会在 4:3/竖屏上提前消失。
    fn play_res_x(self) -> i64 {
        ((PLAY_RES_Y as f64 * self.width as f64 / self.height as f64).round() as i64).max(1)
    }

    /// 1 PlayRes 单位对应多少输出像素。
    fn px_per_unit(self) -> f64 {
        self.height as f64 / PLAY_RES_Y as f64
    }

    fn unit(self) -> f64 {
        1.0 / self.px_per_unit()
    }
}

/// 与前端 `bilibiliFontSize()` 完全一致；ASS 字号必须按最终输出高度换算。
fn bilibili_font_size(height: f64, font_scale: f64, scale_with_screen: bool) -> f64 {
    if !scale_with_screen {
        return (25.0 * font_scale).max(12.0);
    }
    let h = height.max(0.0);
    let size = if h <= 314.0 {
        16.0
    } else if h <= 499.0 {
        font_scale * (0.0385 * h + 3.29)
    } else if h <= 608.0 {
        font_scale * (0.041 * h)
    } else if h <= 700.0 {
        font_scale * (0.022 * h + 12.0)
    } else if h <= 816.0 {
        27.0 * font_scale
    } else if h <= 980.0 {
        font_scale * (0.0365 * h - 2.5)
    } else if h <= 1300.0 {
        font_scale * (0.022 * h + 18.5)
    } else {
        40.0 * font_scale
    };
    size.max(12.0)
}

/// ASS 卡片几何：与 Canvas `scLayout()` 同源，按最终输出宽高换算。
#[derive(Clone, Copy)]
struct ScLayout {
    card_w: i64,
    top_h: i64,
    line_h: i64,
    bottom_min_h: i64,
    pad_x: i64,
    pad_y: i64,
    header_fs: i64,
    body_fs: i64,
    radius: i64,
    slot_step: i64,
    slots: usize,
    margin: i64,
    bottom: i64,
}

impl ScLayout {
    fn new(canvas: AssCanvas, font_scale: f64, scale_with_screen: bool) -> Self {
        // 与 DanmakuCanvas.scLayout() 一致：以 825px 宽为 1×，封顶 1.55×；
        // 关闭「随屏幕缩放」时固定 1×。所有 px 再换算成 ASS 单位。
        let base = if scale_with_screen {
            (canvas.width as f64 / 825.0).clamp(0.78, 1.55)
        } else {
            1.0
        };
        let scale = (base * font_scale).clamp(0.6, 2.5);
        let unit = canvas.unit();
        let px = |value: f64| (value * scale * unit).round().max(1.0) as i64;
        let margin_px = (SC_MARGIN_PX * scale).max(SC_MIN_MARGIN_PX);
        let margin = (margin_px * unit).round().max(1.0) as i64;
        // 窄窗口时 Canvas 会把卡片夹到画面内；ASS 也必须做同样的保护。
        let max_card_px = (canvas.width as f64 - 2.0 * margin_px).max(80.0);
        let card_px = (SC_CARD_W_PX * scale).min(max_card_px);
        let card_w = (card_px * unit).round().max(1.0) as i64;
        let top_h = px(SC_TOP_H_PX);
        let line_h = px(SC_LINE_H_PX);
        let bottom_min_h = px(SC_BOTTOM_MIN_H_PX);
        let pad_x = px(SC_PAD_X_PX);
        let pad_y = px(SC_PAD_Y_PX);
        let header_fs = px(SC_HEADER_FONT_PX);
        let body_fs = px(SC_BODY_FONT_PX);
        let radius = px(SC_RADIUS_PX);
        let gap = px(SC_GAP_PX);
        let max_card_h = top_h + (2 * pad_y + SC_MAX_LINES as i64 * line_h).max(bottom_min_h);
        let slot_step = max_card_h + gap;
        let bottom_px = if canvas.height < 420 {
            SC_BOTTOM_PX * 0.72
        } else {
            SC_BOTTOM_PX
        }
        .max(44.0);
        let bottom = (bottom_px * unit).round().max(1.0) as i64;
        let slots = (((PLAY_RES_Y - bottom) / slot_step).max(1) as usize).min(SC_SLOTS);
        Self {
            card_w,
            top_h,
            line_h,
            bottom_min_h,
            pad_x,
            pad_y,
            header_fs,
            body_fs,
            radius,
            slot_step,
            slots,
            margin,
            bottom,
        }
    }

    fn card_height(self, lines: usize) -> i64 {
        let body_h = (2 * self.pad_y + lines as i64 * self.line_h).max(self.bottom_min_h);
        self.top_h + body_h
    }
}

struct ScPaint<'a> {
    x: i64,
    layout: ScLayout,
    alpha: &'a str,
    /// 用户名比正文淡 22%，但必须在全局不透明度之上再乘，不能写死。
    name_alpha: &'a str,
    bold: bool,
}

fn render_sc_card(
    at: i64,
    end: i64,
    y: i64,
    line: &AssLine,
    card: &omnirec_ipc::SuperChatInfo,
    paint: &ScPaint<'_>,
) -> String {
    let ScPaint {
        x,
        layout,
        alpha,
        name_alpha,
        bold,
    } = *paint;
    let text = if card.message.trim().is_empty() {
        line.text.as_str()
    } else {
        card.message.trim()
    };
    let card_w = layout.card_w;
    let top_h = layout.top_h;
    let line_h = layout.line_h;
    let pad_x = layout.pad_x;
    let pad_y = layout.pad_y;
    let header_fs = layout.header_fs;
    let body_fs = layout.body_fs;
    let radius = layout.radius;
    let lines = wrap_sc_text(text, body_fs as f64, card_w as f64 - 2.0 * pad_x as f64);
    let card_h = layout.card_height(lines.len());
    let tier = sc_tier(card.price);
    let user = if line.user.trim().is_empty() {
        "观众"
    } else {
        line.user.trim()
    };
    let bold_tag = if bold { "\\b1" } else { "\\b0" };
    let amount = format!("¥{}", card.price);
    let amount_width = estimate_width(&amount, header_fs as f64) as i64;
    let max_name_width = (card_w - 2 * pad_x - amount_width - 4 * header_fs).max(header_fs);
    let name = fit_ass_text(user, header_fs as f64, max_name_width as f64);
    let mut out = String::new();
    // 底层整卡：正文底色；顶栏随后覆盖上半部分。
    out.push_str(&format!(
        "Dialogue: 2,{},{},SuperChat,,0,0,0,,{{\\an7\\pos({x},{y})\\p1\\c{}{alpha}\\bord0\\shad0}}{}\n",
        ass_time(at),
        ass_time(end),
        ass_css_colour(tier.content_bg),
        ass_round_rect(card_w, card_h, radius)
    ));
    // 顶栏：只保留上方两角圆角，底边平直。
    out.push_str(&format!(
        "Dialogue: 2,{},{},SuperChat,,0,0,0,,{{\\an7\\pos({x},{y})\\p1\\c{}{alpha}\\bord0\\shad0}}{}\n",
        ass_time(at),
        ass_time(end),
        ass_css_colour(tier.header_bg),
        ass_round_rect_top(card_w, top_h, radius)
    ));
    // 顶栏左侧用户名、右侧金额；头像已按需求移除。
    out.push_str(&format!(
        "Dialogue: 3,{},{},SuperChat,,0,0,0,,{{\\an4\\pos({},{})\\fs{header_fs}{name_alpha}\\c{}{bold_tag}\\bord0\\shad0}}{}\n",
        ass_time(at),
        ass_time(end),
        x + pad_x,
        y + top_h / 2,
        ass_css_colour(tier.header_fg),
        escape_text(&name)
    ));
    out.push_str(&format!(
        "Dialogue: 3,{},{},SuperChat,,0,0,0,,{{\\an6\\pos({},{})\\fs{header_fs}{alpha}\\c{}\\b1\\bord0\\shad0}}{}\n",
        ass_time(at),
        ass_time(end),
        x + card_w - pad_x,
        y + top_h / 2,
        ass_css_colour(tier.header_fg),
        amount
    ));
    // 正文：最多 3 行；top 对齐 Canvas 的 padY 起点。
    let body_top = y + top_h + pad_y;
    for (index, line_text) in lines.iter().enumerate() {
        out.push_str(&format!(
            "Dialogue: 3,{},{},SuperChat,,0,0,0,,{{\\an7\\pos({},{})\\fs{body_fs}{alpha}\\c{}{bold_tag}\\bord0\\shad0}}{}\n",
            ass_time(at),
            ass_time(end),
            x + pad_x,
            body_top + index as i64 * line_h,
            ass_css_colour(tier.content_fg),
            escape_text(line_text)
        ));
    }
    out
}

#[cfg(test)]
pub fn danmaku_to_ass(jsonl: &Path) -> Result<PostResult, AppError> {
    danmaku_to_ass_for_canvas(jsonl, AssCanvas::default())
}

/// 手动导出时按录像实际显示尺寸生成，4:3/竖屏不会再套用 16:9 画布。
pub(crate) fn danmaku_to_ass_for_canvas(
    jsonl: &Path,
    canvas: AssCanvas,
) -> Result<PostResult, AppError> {
    write_danmaku_ass(jsonl, AssName::NextAvailable, canvas)
}

pub(crate) fn write_danmaku_ass_if_missing_for_canvas(
    jsonl: &Path,
    canvas: AssCanvas,
) -> Result<PostResult, AppError> {
    write_danmaku_ass(jsonl, AssName::OriginalOnly, canvas)
}

/// 烧录用临时 ASS：不经过「同名 .ass 不覆盖」的发布逻辑，直接写调用方给的临时路径。
pub(crate) fn write_danmaku_ass_for_burn(
    jsonl: &Path,
    out: &Path,
    canvas: AssCanvas,
) -> Result<(), AppError> {
    let text = render_danmaku_ass(jsonl, canvas)?;
    std::fs::write(out, text)?;
    Ok(())
}

fn ass_font_family(family: &str) -> &'static str {
    match family {
        "serif" => {
            if cfg!(target_os = "macos") {
                "Songti SC"
            } else if cfg!(target_os = "windows") {
                "SimSun"
            } else {
                "Noto Serif CJK SC"
            }
        }
        "kai" => {
            if cfg!(target_os = "macos") {
                "Kaiti SC"
            } else if cfg!(target_os = "windows") {
                "KaiTi"
            } else {
                "Noto Sans CJK SC"
            }
        }
        _ => danmaku_font(),
    }
}

fn render_danmaku_ass(jsonl: &Path, canvas: AssCanvas) -> Result<String, AppError> {
    use std::io::{BufRead, BufReader};

    ensure_file(jsonl)?;
    let profile = read_profile_sidecar(jsonl);
    // 仍需按时间排序，但读取逐行进行，避免 raw String 与解析结果双份占内存。
    let reader = BufReader::new(std::fs::File::open(jsonl)?);
    // position 是弹幕位置（scroll/top/bottom），来自录制 JSONL 的 `p` 字段。
    // 礼物/舰长与实时 Canvas 保持一致，按普通滚动文字导出；SC 由 profile 决定卡片/滚动。
    let mut lines: Vec<AssLine> = Vec::new();
    for line in reader.split(b'\n') {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line?) else {
            continue;
        };
        let text = value["c"].as_str().unwrap_or("").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let at = value["t"].as_i64().unwrap_or(0);
        let colour = value["col"].as_u64().unwrap_or(0) as u32;
        let kind = value["k"].as_str().unwrap_or("chat");
        let user = value["u"].as_str().unwrap_or("").trim().to_string();
        let sc = value
            .get("sc")
            .and_then(|raw| serde_json::from_value::<omnirec_ipc::SuperChatInfo>(raw.clone()).ok());
        // 礼物/上舰在实时浮层里是「发送者：内容」，字幕也保持一致；
        // 聊天保持纯文本，避免每条滚动弹幕都顶一个名字。SC 由卡片自己排版。
        let text = if kind != "chat" && sc.is_none() {
            if user.is_empty() {
                text
            } else {
                format!("{user}：{text}")
            }
        } else {
            text
        };
        let position = value["p"].as_str().unwrap_or("scroll").to_string();
        lines.push(AssLine {
            at,
            text,
            user,
            colour,
            position,
            sc,
        });
    }
    if lines.is_empty() {
        return Err(AppError::User("这场没有弹幕".into()));
    }
    lines.sort_by_key(|line| line.at);

    let font_scale = profile.font_scale.clamp(0.75, 1.6);
    let unit = canvas.unit();
    let play_res_x = canvas.play_res_x();
    // ASS 字号/行高必须按最终输出高度换算，才能和 Canvas 的窗口公式对齐。
    // 直接写死 27.8 只会在 720p 附近正确，1080p 以上或竖屏会明显偏大。
    let font_px = bilibili_font_size(canvas.height as f64, font_scale, profile.scale_with_screen);
    let font_size = font_px * unit;
    let lane_height = ((font_px * 1.125 + 1.0) * unit).round().max(1.0) as i64;
    let lane_top = (LANE_TOP_PX * unit).round().max(0.0) as i64;
    let lane_count = (((PLAY_RES_Y - lane_top) as f64 * profile.area) / lane_height as f64)
        .floor()
        .max(1.0) as usize;
    let speed_factor = profile.speed.clamp(0.5, 2.0);
    // Canvas 固定 7.9 秒滚完整屏；ASS 用同一时长，避免“宽文本越快”的偏差。
    let scroll_duration = (DURATION_MS / speed_factor).round().max(1.0) as i64;
    let alpha = ((1.0 - profile.opacity.clamp(0.3, 1.0)) * 255.0).round() as u8;
    let alpha_tag = format!("\\alpha&H{alpha:02X}&");
    // 普通文字只改主色 alpha，让 Style 里的 Shadow（\\4a）保留自己的透明度；
    // 直接写 \\alpha 会把阴影也一起变成不透明实黑。
    let text_alpha_tag = format!("\\1a&H{alpha:02X}&");
    // 卡片用户名在 Canvas 是 globalAlpha * 0.78；ASS 必须乘同一个系数，
    // 不能像旧实现那样写死 \alpha&H40&，否则低不透明度时用户名会突然变亮。
    let name_alpha = ((1.0 - profile.opacity.clamp(0.3, 1.0) * 0.78) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let name_alpha_tag = format!("\\alpha&H{name_alpha:02X}&");
    let font_name = ass_font_family(&profile.font_family);
    let bold = if profile.bold { 1 } else { 0 };
    let (outline_px, shadow_px) = match profile.outline.as_str() {
        "outline" => (2.5, 0.0),
        "shadow45" => (0.0, 1.5),
        _ => (2.0, 1.0),
    };
    // ScaledBorderAndShadow=yes 会按 canvas.height / PLAY_RES_Y 放大描边与阴影；
    // 这里按 unit 换算成 PlayRes 单位，避免 1440p/4K 描边膨胀成黑块。
    let outline = outline_px * unit;
    let shadow = shadow_px * unit;
    let sc_layout = ScLayout::new(canvas, font_scale, profile.scale_with_screen);

    let mut ass = String::new();
    ass.push_str("[Script Info]\n");
    ass.push_str("ScriptType: v4.00+\n");
    ass.push_str(&format!("PlayResX: {play_res_x}\n"));
    ass.push_str(&format!("PlayResY: {PLAY_RES_Y}\n"));
    ass.push_str("WrapStyle: 2\n");
    ass.push_str("ScaledBorderAndShadow: yes\n\n");
    ass.push_str("[V4+ Styles]\n");
    ass.push_str("Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n");
    ass.push_str(&format!(
        "Style: Danmaku,{font_name},{font_size:.1},&H{alpha:02X}FFFFFF,&H{alpha:02X}FFFFFF,&H{alpha:02X}000000,&H64000000,{bold},0,0,0,100,100,0,0,1,{outline:.1},{shadow:.1},7,0,0,0,1\n"
    ));
    ass.push_str(&format!(
        "Style: SuperChat,{font_name},18,&H{alpha:02X}FFFFFF,&H{alpha:02X}FFFFFF,&H{alpha:02X}000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n"
    ));
    ass.push_str("[Events]\n");
    ass.push_str(
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );

    let mut scroll_lanes: Vec<Option<ScrollLane>> = vec![None; lane_count];
    // 顶部/底部固定弹幕各占半屏，和 Canvas / B 站的 area=50 一致；
    // 不能乘 profile.area，显示区域只限制滚动弹幕。
    let fixed_lane_count = (((PLAY_RES_Y - 2 * lane_top) as f64 * 0.5) / lane_height as f64)
        .floor()
        .max(1.0) as usize;
    let mut top_free = vec![0i64; fixed_lane_count];
    let mut bottom_free = vec![0i64; fixed_lane_count];
    let mut sc_free = vec![0i64; sc_layout.slots];
    // SC 卡片延迟渲染：槽位被复用时要能回写上一张卡的结束时间，
    // 否则旧卡仍画满 10 秒，Layer 2/3 会与下一张卡直接叠字。
    let mut sc_cards: Vec<(usize, i64, i64, i64, AssLine)> = Vec::new();
    for line in lines {
        let at = line.at;
        let mut body = escape_text(&line.text);
        let mut colour = ass_colour(line.colour);
        let mut width = estimate_width(&line.text, font_size);
        if let Some(card) = &line.sc {
            if profile.sc_mode == "scroll" {
                // ASS 不能画 Canvas 的金额徽标；用价格档亮色 + [¥N] 前缀近似。
                let tier = sc_tier(card.price);
                let user = if line.user.trim().is_empty() {
                    "观众"
                } else {
                    line.user.trim()
                };
                let body_text = if card.message.trim().is_empty() {
                    line.text.as_str()
                } else {
                    card.message.trim()
                };
                let text = format!("[¥{}] {}：{}", card.price, user, body_text);
                width = estimate_width(&text, font_size);
                body = escape_text(&text);
                colour = ass_css_colour(tier.scroll_fg);
            } else {
                let slot = sc_free
                    .iter()
                    .position(|until| *until <= at)
                    .unwrap_or_else(|| {
                        sc_free
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, until)| **until)
                            .map(|(index, _)| index)
                            .unwrap_or(0)
                    });
                // 与 Canvas 一致：SC 卡片固定 10 秒生命周期。
                let hold = 10_000;
                // 复用槽位时把上一张卡截断到新卡开始，避免旧内容继续叠 8+ 秒。
                if let Some(previous) = sc_cards.iter_mut().rev().find(|card| card.0 == slot) {
                    previous.2 = previous.2.min(at);
                }
                let slot_bottom = PLAY_RES_Y - sc_layout.bottom - slot as i64 * sc_layout.slot_step;
                let card_text = if card.message.trim().is_empty() {
                    line.text.as_str()
                } else {
                    card.message.trim()
                };
                let lines = wrap_sc_text(
                    card_text,
                    sc_layout.body_fs as f64,
                    sc_layout.card_w as f64 - 2.0 * sc_layout.pad_x as f64,
                );
                let y = (slot_bottom - sc_layout.card_height(lines.len())).max(0);
                sc_free[slot] = at + hold;
                sc_cards.push((slot, at, at + hold, y, line));
                continue;
            }
        }
        if line.position == "top" || line.position == "bottom" {
            let bottom = line.position == "bottom";
            let lanes = if bottom {
                &mut bottom_free
            } else {
                &mut top_free
            };
            // B 站固定弹幕没有排队语义：半屏轨道全满时直接丢弃，不能复用
            // 仍在显示期的轨道，否则 ASS/烧录会把两条固定弹幕叠在同一行。
            let Some(lane) = lanes.iter().position(|until| *until <= at) else {
                continue;
            };
            let y = if bottom {
                PLAY_RES_Y - lane_top - (lane as i64 + 1) * lane_height
            } else {
                lane_top + lane as i64 * lane_height
            };
            lanes[lane] = at + FIXED_HOLD_MS;
            ass.push_str(&format!(
                "Dialogue: 0,{},{},Danmaku,,0,0,0,,{{\\an8\\pos({},{y}){text_alpha_tag}\\c{colour}}}{body}\n",
                ass_time(at),
                ass_time(at + FIXED_HOLD_MS),
                play_res_x / 2
            ));
            continue;
        }
        // ASS 不能延迟事件；固定时长下长弹幕比短弹幕快，复用轨道必须同时
        // 满足「尾离右缘 + 24 CSS px」且「前条离场前不会被后条追尾」。
        // overlap=false 时轨道满只能跳过；overlap=true 时所有轨道都不可用再兜底叠放。
        let lane = if let Some(lane) = scroll_lanes.iter().position(|last| {
            scroll_lane_accepts(*last, at, width as i64, play_res_x, scroll_duration)
        }) {
            lane
        } else if profile.overlap {
            pick_scroll_lane(&scroll_lanes)
        } else {
            continue;
        };
        let y = lane_top + lane as i64 * lane_height;
        let lane_gap = (24.0 * unit).round().max(1.0);
        // 上一条的尾巴完全离开右边界后再留 24 CSS px 间隙，才能复用轨道。
        let lane_ms = ((width as f64 + lane_gap) / (play_res_x + width as i64) as f64
            * scroll_duration as f64)
            .round() as i64;
        scroll_lanes[lane] = Some(ScrollLane {
            at,
            free_at: at + lane_ms.max(1),
        });
        ass.push_str(&format!(
            "Dialogue: 0,{},{},Danmaku,,0,0,0,,{{\\move({play_res_x},{y},-{width},{y}){text_alpha_tag}\\c{colour}}}{body}\n",
            ass_time(at),
            ass_time(at + scroll_duration)
        ));
    }
    sc_cards.sort_by_key(|card| card.1);
    for (_, at, end, y, line) in sc_cards {
        let Some(card) = line.sc.as_ref() else {
            continue;
        };
        let x = if profile.sc_side == "right" {
            play_res_x - sc_layout.margin - sc_layout.card_w
        } else {
            sc_layout.margin
        }
        .clamp(0, (play_res_x - sc_layout.card_w).max(0));
        ass.push_str(&render_sc_card(
            at,
            end,
            y,
            &line,
            card,
            &ScPaint {
                x,
                layout: sc_layout,
                alpha: &alpha_tag,
                name_alpha: &name_alpha_tag,
                bold: profile.bold,
            },
        ));
    }

    Ok(ass)
}

// New exports carry an ASS comment so routine startup can distinguish them from
// files written by the old direct-copy fallback without scanning their contents.
const ASS_INFO: &[u8] = b"[Script Info]\n";
const LEGACY_HEADER: &[u8] = b"[Script Info]\nScriptType: v4.00+\n";
const ATOMIC_EXPORT_COMMENT: &[u8] = b"; OmniRec subtitle export\n";

#[derive(PartialEq)]
enum AssName {
    OriginalOnly,
    NextAvailable,
}

// 仅在写出字幕的步骤标明写权限；读取 JSONL 和同名文件检查仍保留原错误。
fn ass_output_error(error: std::io::Error) -> AppError {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        let reason = crate::i18n::translate("没有写入权限");
        return AppError::Io(std::io::Error::new(
            error.kind(),
            format!("{reason}: {error}"),
        ));
    }
    error.into()
}

fn write_danmaku_ass(
    jsonl: &Path,
    naming: AssName,
    canvas: AssCanvas,
) -> Result<PostResult, AppError> {
    use std::io::Write;
    let mut out = jsonl.with_extension("ass");
    if naming == AssName::OriginalOnly && out.try_exists()? {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
    }
    let ass = render_danmaku_ass(jsonl, canvas)?;
    let mut file = tempfile::Builder::new()
        .prefix(".omnirec-ass-")
        .tempfile_in(jsonl.parent().unwrap_or(Path::new(".")))
        .map_err(ass_output_error)?;
    file.write_all(ASS_INFO).map_err(ass_output_error)?;
    file.write_all(ATOMIC_EXPORT_COMMENT)
        .map_err(ass_output_error)?;
    file.write_all(&ass.as_bytes()[ASS_INFO.len()..])
        .map_err(ass_output_error)?;
    file.as_file().sync_all().map_err(ass_output_error)?;
    // Publish atomically. Two simultaneous manual exports must never take the same name.
    let mut copy_number = 0u64;
    let reservation = crate::filename::lock_recording_names();
    loop {
        if copy_number > 1000 {
            return Err(AppError::User("同名 ASS 导出文件过多，请清理后重试".into()));
        }
        if copy_number > 0 {
            out = jsonl.with_extension(format!("export-{copy_number}.ass"));
            // 同一 stem 的任意旁挂（例如历史 export-1.flv）都算占用；
            // 用户可能把导出的 ASS 和另一段录像放在同一目录。
            if crate::filename::recording_stem_in_use(&out)? {
                copy_number += 1;
                continue;
            }
        }
        match crate::fsutil::persist_named_noclobber(file, &out) {
            Ok(_) => break,
            Err(e)
                if naming == AssName::NextAvailable
                    && e.error.kind() == std::io::ErrorKind::AlreadyExists
                    && !out.is_dir() =>
            {
                file = e.file;
                copy_number += 1;
            }
            Err(e) => return Err(ass_output_error(e.error)),
        }
    }
    drop(reservation);
    // NamedTempFile 在 Unix 默认 0600；字幕是用户要打开/拖进播放器的普通文件。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644));
    }
    tracing::info!(
        target: "omnirec_lib::postprocess",
        task = "ass",
        src = %jsonl.display(),
        out = %out.display(),
        bytes = size_of(&out),
        "弹幕字幕导出完成"
    );
    Ok(PostResult {
        overlap_message: None,
        kind: "ass".into(),
        path: out.to_string_lossy().to_string(),
        size: size_of(&out),
        duration_ms: None,
        video_width: None,
        video_height: None,
        mixed_dimensions: None,
        shortfall_ms: None,
        warning: None,
        message: None,
    })
}

/// Missing or interrupted legacy export. A user-authored ASS must remain intact.
/// Compare suspected truncations against the actual JSONL, including partial UTF-8.
pub(crate) fn ass_needs_recovery(track: &Path, count: i64) -> Result<bool, AppError> {
    incomplete_ass_at(track, &track.with_extension("ass"), count)
}

fn incomplete_ass_at(track: &Path, path: &Path, count: i64) -> Result<bool, AppError> {
    use std::io::{BufRead, BufReader, Read, Seek};
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err.into()),
    };
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    (&mut reader)
        .take(LEGACY_HEADER.len() as u64)
        .read_to_end(&mut bytes)?;
    if !LEGACY_HEADER.starts_with(&bytes) {
        return Ok(false);
    }
    if bytes.is_empty() {
        return Ok(true);
    }
    // Old complete exports need only a line count, without loading either track into memory.
    let mut dialogues = 0;
    loop {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        if bytes.starts_with(b"Dialogue: ") && bytes.ends_with(b"\n") {
            dialogues += 1;
            if dialogues >= count && count > 0 {
                return Ok(false);
            }
        }
    }
    let canvas = crate::post::probe_track_display_size(track)
        .map(|(width, height)| AssCanvas::new(width, height))
        .unwrap_or_default();
    let expected = render_danmaku_ass(track, canvas)?;
    if reader.get_ref().metadata()?.len() >= expected.len() as u64 {
        return Ok(false);
    }
    reader.rewind()?;
    reader.read_to_end(&mut bytes)?;
    let matches_expected = expected.as_bytes().starts_with(&bytes)
        || (bytes.starts_with(LEGACY_HEADER) && bytes.contains(&b'\n') && !bytes.ends_with(b"\n"));
    if !matches_expected {
        return Ok(false);
    }
    // An edited subtitle can legitimately end after any complete event. Older
    // exports have no ownership marker: preserve that ambiguous case in place.
    let last = bytes
        .strip_suffix(b"\n")
        .unwrap_or(&bytes)
        .rsplit(|b| *b == b'\n')
        .next()
        .unwrap_or_default();
    let complete_event = last.starts_with(b"Dialogue: ")
        && last.splitn(10, |b| *b == b',').nth(9).is_some_and(|text| {
            text.iter()
                .position(|b| *b == b'}')
                .is_some_and(|end| end + 1 < text.len())
                && std::str::from_utf8(text).is_ok()
        });
    Ok(!complete_event)
}

pub(crate) fn recover_danmaku_ass(track: &Path, count: i64) -> Result<(), AppError> {
    let path = track.with_extension("ass");
    if path.try_exists()? {
        if !incomplete_ass_at(track, &path, count)? {
            return Ok(());
        }
        // Pre-fix exports carried no ownership receipt. Preserve the original
        // bytes even if an edited subtitle happens to be a prefix of our export.
        let backup = tempfile::Builder::new()
            .prefix(".omnirec-ass-backup-")
            .tempdir_in(path.parent().unwrap_or(Path::new(".")))?;
        let saved = backup.path().join("original.ass");
        if !std::fs::symlink_metadata(&path)?.is_file() {
            return Err(AppError::Path(format!(
                "字幕路径不是普通文件：{}",
                path.display()
            )));
        }
        std::fs::rename(&path, &saved)?;
        let backup_dir = backup.keep();
        // A concurrent writer may have installed a different file before rename.
        // Restore it exclusively, and keep the backup if the name is taken again.
        if !incomplete_ass_at(track, &saved, count)? {
            crate::post::copy_no_clobber(&saved, &path)?;
            let _ = std::fs::remove_dir(backup_dir);
            return Ok(());
        }
        tracing::warn!(path = %saved.display(), "旧版不完整字幕已留存");
    }
    let canvas = crate::post::probe_track_display_size(track)
        .map(|(width, height)| AssCanvas::new(width, height))
        .unwrap_or_default();
    match write_danmaku_ass_if_missing_for_canvas(track, canvas) {
        Ok(_) => Ok(()),
        Err(AppError::Io(err))
            if err.kind() == std::io::ErrorKind::AlreadyExists
                && !ass_needs_recovery(track, count)? =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[derive(Clone, Copy)]
struct ScrollLane {
    at: i64,
    free_at: i64,
}

/// 检查新滚动弹幕能否安全复用该轨道（与前端 Canvas 的追尾判定同源）：
/// 1. 前一条的尾巴已离开右边界并留出 `lane_gap` 间隙；
/// 2. 固定滚动时长下长弹幕速度更快，前一条完全离开左边界（`last.at + scroll_duration`）
///    时，新弹幕的左边缘仍须 `>= 0`，否则会在画面中途追尾相撞。
fn scroll_lane_accepts(
    last: Option<ScrollLane>,
    at: i64,
    new_width: i64,
    play_res_x: i64,
    scroll_duration: i64,
) -> bool {
    let Some(last) = last else {
        return true;
    };
    if at < last.free_at {
        return false;
    }
    let remaining = last.at + scroll_duration - at;
    if remaining <= 0 {
        return true;
    }
    let new_speed = (play_res_x + new_width) as f64 / scroll_duration as f64;
    let new_left_at_old_exit = play_res_x as f64 - remaining as f64 * new_speed;
    new_left_at_old_exit >= 0.0
}

fn pick_scroll_lane(lanes: &[Option<ScrollLane>]) -> usize {
    lanes
        .iter()
        .enumerate()
        .min_by_key(|(_, lane)| lane.map_or(i64::MIN, |item| item.free_at))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

#[cfg(test)]
fn pick_lane(free: &[i64], at: i64) -> usize {
    if let Some(index) = free.iter().position(|until| *until <= at) {
        return index;
    }
    free.iter()
        .enumerate()
        .min_by_key(|(_, until)| **until)
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// 粗略估宽：中日韩字符按字宽算，ASCII 折半；下限随当前字号缩放，
/// 避免 4K 下 `unit = 1/3` 时硬编码 40 PlayRes 单位把短文本估宽 3 倍。
fn estimate_width(text: &str, font_size: f64) -> u32 {
    let mut width = 0.0f64;
    for ch in text.chars() {
        width += if (ch as u32) < 0x2e80 {
            font_size * 0.55
        } else {
            font_size
        };
    }
    width.max((font_size * 1.2).max(1.0)).round() as u32
}

fn ass_time(ms: i64) -> String {
    let ms = ms.max(0);
    let hours = ms / 3_600_000;
    let minutes = (ms % 3_600_000) / 60_000;
    let seconds = (ms % 60_000) / 1000;
    let centis = (ms % 1000) / 10;
    format!("{hours}:{minutes:02}:{seconds:02}.{centis:02}")
}

/// ASS 用 BGR 顺序；0 表示默认白色（B 站把白色存成 0xFFFFFF，也有用 0 的）。
fn ass_colour(value: u32) -> String {
    let rgb = if value == 0 {
        0xFFFFFF
    } else {
        value & 0xFFFFFF
    };
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    format!("&H00{b:02X}{g:02X}{r:02X}&")
}

fn escape_text(text: &str) -> String {
    text.replace('\\', "＼")
        .replace('{', "｛")
        .replace('}', "｝")
        .replace(['\n', '\r', '\0'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ass_output_marks_only_write_permission_errors() {
        use std::io::{Error, ErrorKind};
        let denied = ass_output_error(Error::new(ErrorKind::PermissionDenied, "拒绝访问。"));
        assert_eq!(denied.code(), "io");
        let message = denied.localized_message();
        assert!(message.contains(&crate::i18n::translate("没有写入权限")));
        assert!(message.contains("拒绝访问。"));
        for kind in [
            ErrorKind::AlreadyExists,
            ErrorKind::StorageFull,
            ErrorKind::NotFound,
        ] {
            let err = ass_output_error(Error::new(kind, "original"));
            assert!(
                matches!(err, AppError::Io(e) if e.kind() == kind && e.to_string() == "original")
            );
        }
    }

    /// P1-01 / R-05：让“FFmpeg”永久挂起，再向局部退出通道发送停止信号。
    /// 不修改全局 SHUTDOWN 或 ffmpeg 路径配置，可与其他测试并行运行。
    #[cfg(unix)]
    #[tokio::test]
    async fn p1_01_shutdown_cancels_a_hanging_merge() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("omnirec-p1-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.mp4");
        let second = dir.join("b.mp4");
        let out = dir.join("out.mp4");
        std::fs::write(&first, b"a").unwrap();
        std::fs::write(&second, b"b").unwrap();
        let marker = dir.join("started.pid");
        let fake = dir.join("ffmpeg");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo fake; exit 0; fi\necho $$ > '{}'\nsleep 300\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn({
            let out = out.clone();
            let fake_bin = fake.display().to_string();
            async move {
                merge_into_until(
                    &fake_bin,
                    out,
                    &[first, second],
                    Some(MergeDurationExpectation {
                        total_ms: 3_600_000,
                        min_clip_ms: Some(1_000),
                    }),
                    None,
                    shutdown_rx,
                )
                .await
            }
        });
        // shell 重定向先创建文件，稍后才写入 PID。等整行写完再发退出信号。
        let mut started_pid = None;
        for _ in 0..100 {
            started_pid = std::fs::read_to_string(&marker)
                .ok()
                .filter(|line| line.ends_with('\n'));
            if started_pid.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let pid: i32 = started_pid
            .expect("假 ffmpeg 未写入完整 PID")
            .trim()
            .parse()
            .unwrap();

        let started = std::time::Instant::now();
        shutdown_tx.send_replace(true);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("退出信号后合并仍不返回")
            .expect("合并任务 panic");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "退出后合并返回耗时 {elapsed:?}，超过 2 秒"
        );
        let message = result.expect_err("挂起的合并不应成功").to_string();
        assert!(
            message.contains("退出") || message.contains("取消"),
            "{message}"
        );
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "假 ffmpeg 进程 {pid} 没有被杀掉");
        assert!(
            !crate::process::shutting_down(),
            "测试不应污染全局 SHUTDOWN 状态"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn merge_reservation_preserves_existing_sidecars() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        for ext in ["concat.txt", "jsonl", "ass"] {
            let previous = dir.join("合并-test.mp4").with_extension(ext);
            std::fs::write(&previous, b"sentinel").unwrap();
            let out = reserve_merge_output(&dir.join("clip.mp4"), "test").unwrap();
            assert_eq!(out, dir.join("合并-test-1.mp4"));
            let list = out.with_extension("concat.txt");
            std::fs::File::create_new(&list).unwrap();
            drop(MergeArtifacts {
                out,
                list,
                keep: false,
            });
            assert_eq!(std::fs::read(&previous).unwrap(), b"sentinel");
            std::fs::remove_file(previous).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn failed_merge_cleanup_removes_output_and_list() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-merge-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("merge.mp4");
        let list = dir.join("merge.concat.txt");
        std::fs::write(&out, b"").unwrap();
        std::fs::write(
            &list,
            b"file 'a.ts'
",
        )
        .unwrap();
        {
            let _guard = MergeArtifacts {
                out: out.clone(),
                list: list.clone(),
                keep: false,
            };
        }
        assert!(!out.exists(), "失败合并不能留下 0 字节成品");
        assert!(!list.exists(), "失败合并不能留下清单");

        std::fs::write(&out, b"ok").unwrap();
        {
            let mut guard = MergeArtifacts {
                out: out.clone(),
                list: list.clone(),
                keep: false,
            };
            guard.keep = true;
        }
        assert!(out.exists(), "成功的成品必须保留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn burn_ass_uses_profile_snapshot_and_sc_card() {
        let dir = std::env::temp_dir().join(format!("omnirec-burn-ass-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("live.jsonl");
        std::fs::write(
            &jsonl,
            concat!(
                "{\"t\":500,\"c\":\"普通弹幕\",\"u\":\"观众\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n",
                "{\"t\":1200,\"c\":\"SC 正文\",\"u\":\"老板\",\"col\":16777215,\"k\":\"super_chat\",\"p\":\"scroll\",\"sc\":{\"price\":100,\"message\":\"SC 正文\",\"background_image\":\"\",\"background_color\":\"#2A9D8F\",\"background_color_start\":\"#2A9D8F\",\"background_color_end\":\"#2A9D8F\",\"background_bottom_color\":\"#21867A\",\"background_price_color\":\"#2A9D8F\",\"background_icon\":\"\",\"message_font_color\":\"#FFFFFF\",\"face\":\"\",\"face_frame\":\"\",\"name_color\":\"#FFFFFF\"}}\n"
            ),
        )
        .unwrap();
        write_profile_sidecar(
            &jsonl,
            &DanmakuProfile {
                opacity: 0.8,
                bold: false,
                outline: "outline".into(),
                sc_mode: "card".into(),
                sc_side: "right".into(),
                ..DanmakuProfile::default()
            },
        )
        .unwrap();
        let out = dir.join("burn.ass");
        write_danmaku_ass_for_burn(&jsonl, &out, AssCanvas::default()).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.starts_with("[Script Info]\n"));
        assert!(text.contains("PlayResX: 1280"));
        // 0.8 不透明度 → 背景 alpha 0x33；用户名再乘 0.78 → 0x60。
        assert!(text.contains("\\alpha&H33&"));
        assert!(text.contains("\\alpha&H60&"), "用户名必须跟随全局不透明度");
        assert!(!text.contains("\\alpha&H40&"), "不能写死用户名透明度");
        assert!(text.contains("SuperChat"));
        // scSide=right：1280 - 25 - 465（Canvas 1.55× 卡片 + 16px 边距）。
        assert!(text.contains("\\pos(790,"));
        assert!(text.contains("\\b0"));
        assert!(!text.contains("OmniRec subtitle export"));
        assert_eq!(text.matches("Dialogue: 2,").count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ass_time_pads_centiseconds() {
        assert_eq!(ass_time(0), "0:00:00.00");
        assert_eq!(ass_time(3_723_456), "1:02:03.45");
    }

    #[test]
    fn percent_clamps_between_zero_and_ninety_nine() {
        assert_eq!(percent_for(0, 60_000), 0);
        assert_eq!(percent_for(30_000_000, 60_000), 50);
        assert_eq!(percent_for(90_000_000, 60_000), 99);
        assert_eq!(percent_for(-1_000, 60_000), 0);
    }

    #[test]
    fn ass_colour_swaps_to_bgr() {
        assert_eq!(ass_colour(0), "&H00FFFFFF&");
        assert_eq!(ass_colour(0xFF0000), "&H000000FF&");
    }

    #[test]
    fn slices_jsonl_and_rebases_time() {
        let dir = std::env::temp_dir().join(format!("omnirec-slice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("full.jsonl");
        std::fs::write(
            &src,
            concat!(
                "{\"t\":0,\"k\":\"chat\",\"c\":\"a\"}\n",
                "{\"t\":1500,\"k\":\"chat\",\"c\":\"b\"}\n",
                "{\"t\":3000,\"k\":\"gift\",\"c\":\"c\"}\n"
            ),
        )
        .unwrap();
        let out = dir.join("clip1.jsonl");
        let count = slice_danmaku(&src, &out, 1000, Some(2500)).unwrap();
        assert_eq!(count, 1);
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("\"t\":500"));
        assert!(text.contains("\"c\":\"b\""));
        assert_eq!(slice_danmaku(&src, &out, 9000, None).unwrap(), 0);
        assert!(!out.exists(), "空片段不留 0 字节 JSONL");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merges_danmaku_with_cumulative_offsets() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.jsonl");
        let third = dir.join("c.jsonl");
        std::fs::write(&first, "{\"t\":100,\"k\":\"chat\",\"c\":\"a\"}\n").unwrap();
        std::fs::write(&third, "{\"t\":50,\"k\":\"chat\",\"c\":\"c\"}\n").unwrap();
        write_profile_sidecar(
            &first,
            &DanmakuProfile {
                sc_side: "right".into(),
                ..DanmakuProfile::default()
            },
        )
        .unwrap();
        let sources = vec![
            DanmakuSource {
                jsonl: Some(first),
                duration_ms: 1_000,
            },
            DanmakuSource {
                jsonl: None,
                duration_ms: 1_000,
            },
            DanmakuSource {
                jsonl: Some(third),
                duration_ms: 2_000,
            },
        ];
        let out = dir.join("merged.mp4");
        let jsonl = merge_danmaku(&sources, &out).unwrap().path.unwrap();
        let text = std::fs::read_to_string(&jsonl).unwrap();
        assert!(text.contains("\"t\":100"));
        assert!(text.contains("\"t\":2050"));
        assert_eq!(read_profile_sidecar(&jsonl).sc_side, "right");
        let empty = dir.join("empty.mp4");
        assert!(merge_danmaku(&[], &empty).unwrap().path.is_none());
        assert!(!empty.with_extension("jsonl").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merges_danmaku_after_invalid_utf8_line_without_dropping_rest() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("mixed.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice("{\"t\":10,\"k\":\"chat\",\"c\":\"before\"}\n".as_bytes());
        bytes.extend_from_slice(b"{\"t\":20,\"k\":\"chat\",\"c\":\"bad\xff\xfe\"}\n");
        bytes.extend_from_slice("{\"t\":30,\"k\":\"chat\",\"c\":\"after\"}\n".as_bytes());
        std::fs::write(&track, bytes).unwrap();
        let sources = vec![DanmakuSource {
            jsonl: Some(track.clone()),
            duration_ms: 1_000,
        }];
        let out = dir.join("merged.mp4");
        let merged = merge_danmaku(&sources, &out).unwrap();
        let jsonl = merged.path.expect("应生成合并弹幕");
        let text = std::fs::read_to_string(&jsonl).unwrap();
        assert!(text.contains("before"), "坏行之前的有效行丢失：{text}");
        assert!(text.contains("after"), "坏行之后的有效行丢失：{text}");
        assert!(!text.contains("bad"), "非法 UTF-8 行不应写入：{text}");
        assert_eq!(text.lines().count(), 2);
        assert!(
            merged
                .warnings
                .iter()
                .any(|warning| warning.contains(&track.display().to_string())
                    && warning.contains(":2")
                    && warning.contains("UTF-8")),
            "应记录带文件名与行号的坏行 warning：{:?}",
            merged.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lane_prefers_free_row_then_earliest() {
        let mut free = vec![0, 5_000, 0];
        assert_eq!(pick_lane(&free, 100), 0);
        free[0] = 9_000;
        free[2] = 9_000;
        assert_eq!(pick_lane(&free, 100), 1);
    }

    async fn make_clip(path: &Path, seconds: u32) {
        let mut command = Command::new(ffmpeg::binary());
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=15",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                &seconds.to_string(),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-f",
                "flv",
            ])
            .arg(path);
        let status = command.status().await.unwrap();
        assert!(status.success(), "生成测试片失败");
    }

    /// 真跑 ffmpeg 的端到端冒烟：合并要产出可读文件。
    /// 依赖本机 ffmpeg，默认跳过；手动跑时加 --ignored。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn ffmpeg_pipeline_on_synthetic_clips() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.flv");
        let second = dir.join("b.flv");
        make_clip(&first, 3).await;
        make_clip(&second, 3).await;

        // Reserve the unnumbered names across the next minute so both FFmpeg
        // runs collide with a pre-existing manifest even across a second boundary.
        let now = crate::clock::now_secs();
        let mut sentinels = Vec::new();
        for second in now..now + 60 {
            let stamp = crate::clock::format_local_opt(second, "%Y%m%d-%H%M%S").unwrap();
            let list = dir.join(format!("合并-{stamp}.concat.txt"));
            std::fs::write(&list, b"previous manifest").unwrap();
            sentinels.push(list);
        }
        let merged = merge(&[first.clone(), second.clone()], None, None)
            .await
            .unwrap();
        let source_total = size_of(&first) + size_of(&second);
        assert_eq!(merged.kind, "merge");
        assert!(
            merged.size as f64 > source_total as f64 * 0.6,
            "合并结果偏小：{} vs {}",
            merged.size,
            source_total
        );
        assert!(Path::new(&merged.path).is_file());

        assert!(Path::new(&merged.path)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .ends_with("-1"));
        let bad = dir.join("broken.flv");
        std::fs::write(&bad, b"invalid media").unwrap();
        assert!(merge(&[first.clone(), bad, second.clone()], None, None)
            .await
            .is_err());
        // A playable output still fails validation if it falls short of the input timeline.
        assert!(merge(
            &[first, second],
            Some(MergeDurationExpectation {
                total_ms: 10_000,
                min_clip_ms: Some(3_000),
            }),
            None,
        )
        .await
        .is_err());
        assert_eq!(
            std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "mp4"))
                .count(),
            1
        );
        for list in sentinels {
            assert_eq!(std::fs::read(list).unwrap(), b"previous manifest");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn merge_outputs_never_share_a_name_in_the_same_second() {
        let dir = std::env::temp_dir().join(format!("omnirec-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.flv");
        let one = reserve_merge_output(&first, "20261125-010203").unwrap();
        let two = reserve_merge_output(&first, "20261125-010203").unwrap();
        assert_ne!(one, two);
        assert_eq!(one.parent(), Some(dir.as_path()));
        assert_eq!(two.parent(), Some(dir.as_path()));
        assert!(one.is_file() && two.is_file(), "占位文件必须原子创建");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg 和 ffprobe"]
    async fn merge_packet_check_rejects_missing_clip_or_audio() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.flv");
        let status = crate::process::background_async(ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=80x60:r=5",
                "-f",
                "lavfi",
                "-i",
                "sine",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-bf",
                "0",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let sources = vec![source.clone(), source.clone()];
        let merged = merge(&sources, None, None).await.unwrap();
        let out = Path::new(&merged.path);
        verify_merge_packets(&sources, out).await.unwrap();
        assert!(verify_merge_packets(&sources, &source).await.is_err());
        let silent = dir.path().join("silent.mp4");
        let status = crate::process::background_async(ffmpeg::binary())
            .args(["-v", "error", "-i"])
            .arg(out)
            .args(["-an", "-c", "copy"])
            .arg(&silent)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(verify_merge_packets(&sources, &silent).await.is_err());
    }

    #[test]
    fn only_flv_previous_tag_size_diagnostics_are_recoverable() {
        for address in ["0xabc", "00001B92D7A0"] {
            assert!(flv_packet_mismatch(&format!(
                "[flv @ {address}] Packet mismatch 17 16 1794"
            )));
        }
        for text in [
            "",
            "[concat @ 123] Impossible to open",
            "[flv @ abc] Packet mismatch",
            "[flv @ abc] Packet mismatch 17 16 1794: read error",
        ] {
            assert!(!flv_packet_mismatch(text));
        }
    }

    #[test]
    fn merge_duration_tolerance_scales_without_hiding_dropped_clips() {
        // 2 段 1 秒录像：允许 600 ms 漂移，漏掉 1 段（少 1000 ms）仍会拦住。
        let two_clips = MergeDurationExpectation {
            total_ms: 2_000,
            min_clip_ms: Some(1_000),
        };
        assert_eq!(merge_duration_tolerance_ms(2, two_clips), 600);
        assert!(!merge_duration_is_short(1_800, 2, two_clips));
        assert!(merge_duration_is_short(1_000, 2, two_clips));

        // 2 段各 10 分钟直播：允许 24 秒卡顿/音视频尾差，漏掉 1 段（少 10 分钟）拦住。
        let two_long = MergeDurationExpectation {
            total_ms: 1_200_000,
            min_clip_ms: Some(600_000),
        };
        assert_eq!(merge_duration_tolerance_ms(2, two_long), 24_000);
        assert!(!merge_duration_is_short(1_195_000, 2, two_long));
        assert!(merge_duration_is_short(600_000, 2, two_long));

        // 30 段 10 分钟真实直播（5 小时）：容差封顶 60 秒；卡顿/音视频差 30 秒放行，漏掉 1 段（600 秒）拦住。
        let thirty_clips = MergeDurationExpectation {
            total_ms: 18_000_000,
            min_clip_ms: Some(600_000),
        };
        assert_eq!(merge_duration_tolerance_ms(30, thirty_clips), 60_000);
        assert!(!merge_duration_is_short(17_970_000, 30, thirty_clips));
        assert!(merge_duration_is_short(17_400_000, 30, thirty_clips));

        // 30 段 10 分钟 + 1 条 1 秒极短尾片：1% 下限保护整场不被 1 秒短片卡死，漏掉任意 10 分钟片段仍拦住。
        let mixed_long_and_tiny = MergeDurationExpectation {
            total_ms: 18_001_000,
            min_clip_ms: Some(1_000),
        };
        assert_eq!(merge_duration_tolerance_ms(31, mixed_long_and_tiny), 60_000);
        assert!(!merge_duration_is_short(
            17_993_000,
            31,
            mixed_long_and_tiny
        ));
        assert!(merge_duration_is_short(17_401_000, 31, mixed_long_and_tiny));

        // 61 段 1 秒短录像：容差受最短段 60% 与总时长 1% 共同约束（610 ms），漏掉 1 秒片段仍会拦住。
        let short_many = MergeDurationExpectation {
            total_ms: 61_000,
            min_clip_ms: Some(1_000),
        };
        assert_eq!(merge_duration_tolerance_ms(61, short_many), 610);
        assert!(!merge_duration_is_short(60_500, 61, short_many));
        assert!(merge_duration_is_short(60_000, 61, short_many));
    }

    #[test]
    fn concurrent_manual_exports_keep_the_edited_subtitle_and_return_distinct_files() {
        let dir = tempfile::tempdir().unwrap();
        let track = dir.path().join("show.clip01.jsonl");
        let original = track.with_extension("ass");
        std::fs::write(&track, r#"{"t":1000,"k":"chat","c":"hello"}"#).unwrap();
        std::fs::write(&original, b"my subtitles").unwrap();
        std::fs::write(track.with_extension("export-1.flv"), b"another recording").unwrap();
        let exports = std::thread::scope(|scope| {
            let first = scope.spawn(|| danmaku_to_ass(&track).unwrap().path);
            let second = scope.spawn(|| danmaku_to_ass(&track).unwrap().path);
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_ne!(exports[0], exports[1]);
        for path in exports {
            assert!(std::fs::read_to_string(path).unwrap().contains("hello"));
        }
        assert!(!track.with_extension("export-1.ass").exists());
        assert!(track.with_extension("export-2.ass").is_file());
        assert!(track.with_extension("export-3.ass").is_file());
        assert_eq!(std::fs::read(original).unwrap(), b"my subtitles");
    }

    #[test]
    fn writes_ass_for_sample_danmaku() {
        let dir = std::env::temp_dir().join(format!("omnirec-ass-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("demo.jsonl");
        std::fs::write(
            &file,
            r#"{"t":1200,"k":"chat","u":"小明","c":"哈哈哈","col":16711680}
{"t":9000,"k":"chat","u":"小红","c":"{\\move(0,0)} 注入","col":0}
{"t":2000,"k":"gift","u":"小刚","c":"赠送 辣条 ×3","col":16776960}
{"t":3000,"k":"super_chat","u":"小蓝","c":"[30 元] 加油","col":123456}
{"t":4000,"k":"guard","u":"小绿","c":"开通了 舰长 × 1","col":123456}
{"t":5000,"k":"chat","u":"小黄","c":"顶部固定","col":0,"p":"top"}
{"t":5200,"k":"chat","u":"小紫","c":"底部固定","col":0,"p":"bottom"}
"#,
        )
        .unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        assert!(text.contains("Dialogue: 0,0:00:01.20"));
        assert!(
            text.contains(&format!("Style: Danmaku,{},", danmaku_font())),
            "ASS 必须声明当前平台可用的中文字体"
        );
        assert!(text.contains("&H000000FF&"));
        assert!(text.contains("｛"));
        assert!(!text.contains("{\\move(0,0)}"));
        // 礼物/舰长与实时 Canvas 一致：普通滚动，不再按顶部公告固定。
        let gift_line = text
            .lines()
            .find(|line| line.contains("小刚：赠送 辣条 ×3"))
            .expect("礼物行");
        assert!(gift_line.contains("\\move("), "礼物必须滚动：{gift_line}");
        assert!(
            !gift_line.contains("\\an8"),
            "礼物不能再走顶部公告：{gift_line}"
        );
        let guard_line = text
            .lines()
            .find(|line| line.contains("小绿：开通了 舰长 × 1"))
            .expect("舰长行");
        assert!(guard_line.contains("\\move("), "舰长必须滚动：{guard_line}");
        assert!(
            !guard_line.contains("\\an8"),
            "舰长不能再走顶部公告：{guard_line}"
        );
        // 聊天固定弹幕：顶部 y=4、底部 y=685（720-4-31），同样居中并停留 4.5 秒。
        assert!(
            text.contains("\\an8\\pos(640,4)"),
            "顶部固定弹幕必须定位到顶部"
        );
        assert!(
            text.contains("\\an8\\pos(640,685)"),
            "底部固定弹幕必须定位到底部"
        );
        assert!(text.contains("[30 元] 加油"), "SC 不能丢");
        assert!(text.contains("开通了 舰长 × 1"), "舰长不能丢");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn fixed_positions(text: &str) -> Vec<i64> {
        text.lines()
            .filter_map(|line| line.split("\\an8\\pos(640,").nth(1))
            .filter_map(|rest| rest.split(')').next())
            .filter_map(|y| y.parse().ok())
            .collect()
    }

    #[test]
    fn ass_fixed_danmaku_keep_a_lane_for_the_full_hold() {
        let dir = std::env::temp_dir().join(format!("omnirec-fixed-lane-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("fixed.jsonl");
        std::fs::write(
            &jsonl,
            concat!(
                "{\"t\":1000,\"c\":\"TOP-A\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n",
                "{\"t\":1800,\"c\":\"TOP-B\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n",
                "{\"t\":2000,\"c\":\"TOP-C\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n"
            ),
        )
        .unwrap();
        let out = dir.join("fixed.ass");
        write_profile_sidecar(
            &jsonl,
            &DanmakuProfile {
                area: 0.25,
                ..DanmakuProfile::default()
            },
        )
        .unwrap();
        write_danmaku_ass_for_burn(&jsonl, &out, AssCanvas::default()).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        let positions = fixed_positions(&text);
        // 三条固定弹幕必须各自占一条轨道；area=25% 只限制滚动区，不能把固定弹幕压成一行。
        assert_eq!(positions.len(), 3, "固定弹幕数量不能丢：{text}");
        assert_eq!(positions, vec![4, 35, 66], "固定弹幕轨道：{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ass_fixed_danmaku_drop_when_half_screen_is_full() {
        let dir = std::env::temp_dir().join(format!("omnirec-fixed-full-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("full.jsonl");
        let mut lines = String::new();
        for index in 0..13 {
            lines.push_str(&format!(
                "{{\"t\":{},\"c\":\"TOP-{index}\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}}\n",
                100 + index * 100
            ));
        }
        std::fs::write(&jsonl, lines).unwrap();
        let out = dir.join("full.ass");
        write_profile_sidecar(&jsonl, &DanmakuProfile::default()).unwrap();
        write_danmaku_ass_for_burn(&jsonl, &out, AssCanvas::default()).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        let positions = fixed_positions(&text);
        // 720p 半屏 11 条轨道；第 12、13 条在 4.5 秒显示期内无空位，直接丢弃。
        assert_eq!(positions.len(), 11, "固定弹幕满轨后应丢弃：{text}");
        let unique: std::collections::HashSet<_> = positions.iter().collect();
        assert_eq!(
            unique.len(),
            11,
            "每条固定弹幕应使用不同轨道：{positions:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sc_wrap_avoids_leading_punctuation() {
        // 宽度刚好把逗号推到行首，折行时必须让标点悬挂在上一行。
        let lines = wrap_sc_text(
            "从常规赛一路看到现在，今天这场真的值回票价，继续加油！",
            19.0,
            400.0,
        );
        assert!(lines.len() >= 2);
        for line in &lines {
            let first = line.chars().next().unwrap_or(' ');
            assert!(
                !SC_CLOSING_PUNCT.contains(&first),
                "行首不能出现标点：{line}"
            );
            let last = line.chars().last().unwrap_or(' ');
            assert!(
                !SC_OPENING_PUNCT.contains(&last),
                "行尾不能出现左括号/左引号：{line}"
            );
        }
    }

    #[test]
    fn slice_copies_profile_sidecar() {
        let dir = std::env::temp_dir().join(format!("omnirec-sc-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.jsonl");
        std::fs::write(&src, "{\"t\":100,\"k\":\"chat\",\"c\":\"x\",\"col\":0}\n").unwrap();
        let profile = DanmakuProfile {
            font_scale: 1.4,
            opacity: 0.7,
            sc_side: "right".into(),
            ..DanmakuProfile::default()
        };
        write_profile_sidecar(&src, &profile).unwrap();
        let out = dir.join("out.jsonl");
        slice_danmaku(&src, &out, 0, None).unwrap();
        let copied = read_profile_sidecar(&out);
        assert_eq!(copied.font_scale, 1.4);
        assert_eq!(copied.opacity, 0.7);
        assert_eq!(copied.sc_side, "right");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ass_reads_profile_sidecar_for_style_and_sc_side() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-sc-ass-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("danmaku.jsonl");
        std::fs::write(
            &file,
            r##"{"t":1000,"k":"super_chat","u":"小蓝","c":"[30 元] 加油","col":0,"sc":{"price":30,"message":"加油"}}"##,
        )
        .unwrap();
        let profile = DanmakuProfile {
            opacity: 0.8,
            font_scale: 1.2,
            speed: 2.0,
            area: 0.5,
            scale_with_screen: true,
            font_family: "serif".into(),
            bold: false,
            outline: "outline".into(),
            sc_mode: "card".into(),
            sc_side: "right".into(),
            ..DanmakuProfile::default()
        };
        write_profile_sidecar(&file, &profile).unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        // opacity 0.8 -> ASS alpha 0x33
        assert!(text.contains("&H33FFFFFF"));
        // font family / outline / bold
        assert!(text.contains(ass_font_family("serif")));
        assert!(text.contains(",1,2.5,0.0,7,"));
        // 字号 1.2×，SC 卡片右侧：Canvas 1.55×1.2 卡片 558，边距 30。
        assert!(text.contains(r"\fs26"));
        assert!(text.contains(r"\pos(692,"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ass_scale_with_screen_false_uses_300px_card() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-sc-ass-fixed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("danmaku.jsonl");
        std::fs::write(
            &file,
            r##"{"t":1000,"k":"super_chat","u":"小蓝","c":"[30 元] 加油","col":0,"sc":{"price":30,"message":"加油"}}"##,
        )
        .unwrap();
        let profile = DanmakuProfile {
            scale_with_screen: false,
            sc_side: "right".into(),
            ..DanmakuProfile::default()
        };
        write_profile_sidecar(&file, &profile).unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        // 关闭随屏幕缩放：卡片按 300px 基准，右侧 x = 1280 - 16 - 300 = 964。
        assert!(text.contains(r"\pos(964,"));
        assert!(text.contains(",25.0,"), "固定字号基准应为 25px");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ass_scroll_mode_renders_sc_as_scroll_text() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-sc-ass-scroll-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("danmaku.jsonl");
        std::fs::write(
            &file,
            r##"{"t":1000,"k":"super_chat","u":"小蓝","c":"[30 元] 加油","col":0,"sc":{"price":30,"message":"加油"}}"##,
        )
        .unwrap();
        let profile = DanmakuProfile {
            sc_mode: "scroll".into(),
            ..DanmakuProfile::default()
        };
        write_profile_sidecar(&file, &profile).unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        assert!(text.contains(r"\move("));
        assert!(text.contains("[¥30] 小蓝：加油"));
        assert!(text.contains("&H00FFFF18&"), "30 元档滚动亮色");
        assert!(!text.contains(r"\p1"), "滚动模式不应再画卡片");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sc_tier_matches_classic_price_bands() {
        assert_eq!(sc_tier(0).header_bg, 0x99ECFF);
        assert_eq!(sc_tier(30).header_bg, 0x00B8D4);
        assert_eq!(sc_tier(50).header_bg, 0x00BFA5);
        assert_eq!(sc_tier(100).header_bg, 0xFFB300);
        assert_eq!(sc_tier(500).header_bg, 0xC2185B);
        assert_eq!(sc_tier(1000).header_bg, 0xD00000);
    }

    #[test]
    fn writes_super_chat_card_with_classic_tier_colours() {
        let dir = std::env::temp_dir().join(format!("omnirec-sc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sc.jsonl");
        std::fs::write(
            &file,
            r##"{"t":1000,"k":"super_chat","u":"小蓝","c":"[30 元] 这波操作可以","col":0,"sc":{"price":30,"message":"这波操作可以","backgroundColor":"#2EA7E0","backgroundColorStart":"#FF0000","backgroundColorEnd":"#00FF00","backgroundBottomColor":"#1D7FBD","backgroundPriceColor":"#FFFFFF","messageFontColor":"#FFFFFF","nameColor":"#FFFFFF"}}"##,
        )
        .unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        assert!(text.contains("Style: SuperChat,"), "必须声明 SC 样式");
        assert!(text.contains(r"\p1"), "卡片背景必须用矢量绘制");
        assert!(text.contains("这波操作可以"));
        assert!(text.contains("小蓝"));
        assert!(text.contains("¥30"));
        // 30 元落在 blivechat classic 的青色档：顶栏 #00B8D4、正文 #00E5FF。
        assert!(text.contains("&H00D4B800&"), "顶栏应使用 classic 青色档");
        assert!(text.contains("&H00FFE500&"), "正文应使用 classic 青色档");
        assert!(!text.contains("&H00BD7F1D&"), "不能继续使用平台底色");
        assert!(!text.contains("&H00E0A72E&"), "不能继续使用平台顶栏色");
        // 头像已按需求移除：旧版 47px 头像圆形路径不应再出现。
        assert!(
            !text.contains("m 0 23 b 0 10 10 0 23 0"),
            "SC 卡片不再绘制头像"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn three_long_super_chat_slots_do_not_overlap() {
        let dir = std::env::temp_dir().join(format!("omnirec-sc-slots-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sc.jsonl");
        let long = "这是一条三行长留言，用来验证多个醒目留言同时出现时卡片不会互相覆盖。中文标点、英文单词和数字 12345 混排时，卡片高度必须按实际行数计算。";
        let mut lines = Vec::new();
        for (index, price) in [30u64, 50, 100].into_iter().enumerate() {
            lines.push(serde_json::json!({
                "t": index as i64 * 100,
                "k": "super_chat",
                "u": format!("观众{index}"),
                "c": format!("[{price} 元] {long}"),
                "col": 0,
                "sc": {
                    "price": price,
                    "message": long,
                    "backgroundColor": "#2EA7E0",
                    "backgroundBottomColor": "#1565C0",
                    "backgroundPriceColor": "#FFFFFF",
                    "messageFontColor": "#FFFFFF",
                    "nameColor": "#FFFFFF",
                }
            }));
        }
        std::fs::write(
            &file,
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let result = danmaku_to_ass(&file).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        // 三行卡片高 175（56 顶栏 + 119 正文），槽位步长 187（175 + 12 间距）。
        // 自底向上依次为 461、274、87；三张卡不能重叠。
        let mut ys: Vec<i64> = text
            .match_indices("\\pos(25,")
            .filter_map(|(index, marker)| {
                text[index + marker.len()..]
                    .split(')')
                    .next()?
                    .split(',')
                    .next()?
                    .parse()
                    .ok()
            })
            .collect();
        ys.sort_unstable();
        ys.dedup();
        assert_eq!(ys, vec![87, 274, 461], "三张 SC 槽位不能重叠：{text}");
        assert_eq!(ys[1] - ys[0], 187, "槽位步长：{ys:?}");
        assert_eq!(ys[2] - ys[1], 187, "槽位步长：{ys:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn slice_danmaku_same_profile_path_keeps_sidecar() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-slice-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("clip.split-src");
        let out = dir.join("clip.jsonl");
        std::fs::write(
            &source,
            "{\"t\":1000,\"k\":\"chat\",\"c\":\"保留外观\",\"col\":16777215}\n",
        )
        .unwrap();
        let profile = DanmakuProfile {
            opacity: 0.66,
            ..DanmakuProfile::default()
        };
        write_profile_sidecar(&source, &profile).unwrap();
        let before = std::fs::metadata(danmaku_profile_path(&source))
            .unwrap()
            .len();
        assert!(before > 0);

        let count = slice_danmaku(&source, &out, 0, None).unwrap();
        assert_eq!(count, 1);
        // source 与 out 的 profile 路径相同；旧实现会在这里把文件 copy 到自身清零。
        let after = std::fs::metadata(danmaku_profile_path(&out)).unwrap();
        assert_eq!(after.len(), before, "同路径切片不能截断 Profile");
        let parsed = read_profile_sidecar(&out);
        assert!((parsed.opacity - 0.66).abs() < f64::EPSILON);
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn ass_export_for_portrait_uses_aspect_playres() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-portrait-ass-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("portrait.jsonl");
        std::fs::write(
            &file,
            "{\"t\":0,\"c\":\"竖屏弹幕\",\"u\":\"观众\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n",
        )
        .unwrap();
        let result = danmaku_to_ass_for_canvas(&file, AssCanvas::new(1080, 1920)).unwrap();
        let text = std::fs::read_to_string(&result.path).unwrap();
        assert!(text.contains("PlayResX: 405"));
        assert!(text.contains("PlayResY: 720"));
        // 1920 高时 Canvas 字号上限 40px，换算成 720 单位是 15。
        assert!(text.contains(&format!("Style: Danmaku,{},15.0,", danmaku_font())));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ass_lane_gap_matches_canvas_matrix() {
        let dir = std::env::temp_dir().join(format!("omnirec-lane-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases = [
            (1280u32, 720u32, 31),
            (1920, 1080, 32),
            (2560, 1440, 23),
            (3840, 2160, 15),
            (852, 480, 38),
            (1440, 1080, 32),
            (1080, 1920, 17),
            (1920, 816, 28),
        ];
        for (w, h, expected_gap) in cases {
            let jsonl = dir.join(format!("{w}x{h}.jsonl"));
            std::fs::write(
                &jsonl,
                concat!(
                    "{\"t\":0,\"c\":\"TOP-A\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n",
                    "{\"t\":100,\"c\":\"TOP-B\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n"
                ),
            )
            .unwrap();
            let ass = dir.join(format!("{w}x{h}.ass"));
            write_danmaku_ass_for_burn(&jsonl, &ass, AssCanvas::new(w, h)).unwrap();
            let text = std::fs::read_to_string(&ass).unwrap();
            let mut ys: Vec<i64> = text
                .match_indices("\\an8\\pos(")
                .filter_map(|(index, marker)| {
                    let rest = &text[index + marker.len()..];
                    rest.split(')').next()?.split(',').nth(1)?.parse().ok()
                })
                .collect();
            ys.sort_unstable();
            ys.dedup();
            assert_eq!(ys.len(), 2, "{w}x{h}: {text}");
            assert_eq!(ys[1] - ys[0], expected_gap, "{w}x{h}: {ys:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ass_geometry_matrix_matches_canvas() {
        let dir = std::env::temp_dir().join(format!("omnirec-geo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // (canvas_w, canvas_h, PlayResX, Danmaku font, fixed top y, SC x, SC card width)
        let cases = [
            (1280u32, 720u32, 1280, "27.0", 4, 25, 465),
            (1920, 1080, 1280, "28.2", 3, 17, 310),
            (2560, 1440, 1280, "20.0", 2, 12, 233),
            (3840, 2160, 1280, "13.3", 1, 8, 155),
            (852, 480, 1278, "32.7", 6, 25, 465),
            (1440, 1080, 960, "28.2", 3, 17, 310),
            (1080, 1920, 405, "15.0", 2, 8, 147),
            (1920, 816, 1694, "23.8", 4, 22, 410),
        ];
        for (w, h, play_x, font, top_y, sc_x, sc_w) in cases {
            let jsonl = dir.join(format!("{w}x{h}.jsonl"));
            std::fs::write(
                &jsonl,
                concat!(
                    "{\"t\":500,\"c\":\"普通弹幕\",\"u\":\"观众\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n",
                    "{\"t\":600,\"c\":\"顶部固定\",\"u\":\"观众\",\"col\":16777215,\"k\":\"chat\",\"p\":\"top\"}\n",
                    "{\"t\":700,\"c\":\"SC 正文\",\"u\":\"老板\",\"col\":16777215,\"k\":\"super_chat\",\"p\":\"scroll\",\"sc\":{\"price\":100,\"message\":\"SC 正文\",\"background_image\":\"\",\"background_color\":\"#2A9D8F\",\"background_color_start\":\"#2A9D8F\",\"background_color_end\":\"#2A9D8F\",\"background_bottom_color\":\"#21867A\",\"background_price_color\":\"#2A9D8F\",\"background_icon\":\"\",\"message_font_color\":\"#FFFFFF\",\"face\":\"\",\"face_frame\":\"\",\"name_color\":\"#FFFFFF\"}}\n"
                ),
            )
            .unwrap();
            let ass = dir.join(format!("{w}x{h}.ass"));
            write_danmaku_ass_for_burn(&jsonl, &ass, AssCanvas::new(w, h)).unwrap();
            let text = std::fs::read_to_string(&ass).unwrap();
            assert!(
                text.contains(&format!("PlayResX: {play_x}\n")),
                "{w}x{h} PlayResX"
            );
            assert!(
                text.contains(&format!("Style: Danmaku,{},{font},", danmaku_font())),
                "{w}x{h} font: {text}"
            );
            assert!(
                text.contains(&format!("\\an8\\pos({},{top_y})", play_x / 2)),
                "{w}x{h} fixed y: {text}"
            );
            let sc = text
                .lines()
                .find(|line| line.starts_with("Dialogue: 2,"))
                .unwrap();
            assert!(sc.contains(&format!("\\pos({sc_x},")), "{w}x{h} SC x: {sc}");
            assert!(
                sc.contains(&format!(" l {sc_w} ")),
                "{w}x{h} SC width {sc_w}: {sc}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn packet_counts_captures_stdout_and_rejects_stderr_via_media_probe() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ok_probe = dir.path().join("ffprobe-ok");
        std::fs::write(
            &ok_probe,
            "#!/bin/sh\nprintf '%s' '{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"nb_read_packets\":\"1025\"},{\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"nb_read_packets\":\"2048\"}]}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&ok_probe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let counts = packet_counts(
            ok_probe.to_str().unwrap(),
            &dir.path().join("clip.flv"),
            true,
        )
        .await
        .expect("media_probe 必须捕获 ffprobe 的 stdout JSON");
        assert_eq!(counts.get("video"), Some(&("h264".to_string(), 1025)));
        assert_eq!(counts.get("audio"), Some(&("aac".to_string(), 2048)));

        let err_probe = dir.path().join("ffprobe-err");
        std::fs::write(
            &err_probe,
            "#!/bin/sh\nprintf '%s' '{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"nb_read_packets\":\"10\"}]}'\necho 'corrupt packet' >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&err_probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            packet_counts(
                err_probe.to_str().unwrap(),
                &dir.path().join("clip.flv"),
                false,
            )
            .await
            .is_err(),
            "非空 stderr 必须被捕获并拒绝"
        );
    }

    #[test]
    fn ass_scroll_prevents_fast_long_danmaku_from_catching_short_danmaku() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("catchup.jsonl");
        std::fs::write(
            &jsonl,
            concat!(
                "{\"t\":0,\"c\":\"哈哈\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n",
                "{\"t\":500,\"c\":\"这是一条很长的滚动弹幕用来验证固定时长追尾重叠问题\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n"
            ),
        )
        .unwrap();
        let profile = DanmakuProfile {
            overlap: false,
            ..Default::default()
        };
        write_profile_sidecar(&jsonl, &profile).unwrap();
        let ass = dir.path().join("catchup.ass");
        write_danmaku_ass_for_burn(&jsonl, &ass, AssCanvas::new(1280, 720)).unwrap();
        let text = std::fs::read_to_string(&ass).unwrap();
        let ys: Vec<i64> = text
            .lines()
            .filter(|line| line.starts_with("Dialogue: 0,"))
            .filter_map(|line| {
                let start = line.find("\\move(")? + 6;
                line[start..].split(',').nth(1)?.parse().ok()
            })
            .collect();
        assert_eq!(
            ys,
            vec![4, 35],
            "长弹幕会追尾短弹幕，必须排入下一轨道：{text}"
        );
    }

    #[test]
    fn ass_outline_and_shadow_scale_with_canvas_unit_for_4k() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("4k.jsonl");
        std::fs::write(
            &jsonl,
            "{\"t\":0,\"c\":\"4K描边\",\"col\":16777215,\"k\":\"chat\",\"p\":\"scroll\"}\n",
        )
        .unwrap();
        let profile = DanmakuProfile {
            outline: "outline".into(),
            ..Default::default()
        };
        write_profile_sidecar(&jsonl, &profile).unwrap();
        let ass_4k = dir.path().join("4k.ass");
        write_danmaku_ass_for_burn(&jsonl, &ass_4k, AssCanvas::new(3840, 2160)).unwrap();
        let text_4k = std::fs::read_to_string(&ass_4k).unwrap();
        // 4K 下 unit = 720/2160 = 1/3：outline 2.5 * 1/3 = 0.8，libass 放大 3x 后回落约 2.4px。
        assert!(
            text_4k.contains(",1,0.8,0.0,7,"),
            "4K 描边必须按 unit 缩小避免膨胀：{text_4k}"
        );
        let ass_1080 = dir.path().join("1080.ass");
        write_danmaku_ass_for_burn(&jsonl, &ass_1080, AssCanvas::new(1920, 1080)).unwrap();
        let text_1080 = std::fs::read_to_string(&ass_1080).unwrap();
        assert!(
            text_1080.contains(",1,1.7,0.0,7,"),
            "1080p 描边按 unit 换算：{text_1080}"
        );
    }

    #[test]
    fn sc_layout_handles_4k_portrait_and_tiny_canvas_without_negative_or_overlap() {
        // 4K 竖屏 + 关缩放 + 小字号：slot_step 必须 >= card_height(3) + gap
        let portrait_4k = ScLayout::new(AssCanvas::new(2160, 3840), 0.85, false);
        assert!(
            portrait_4k.slot_step >= portrait_4k.card_height(SC_MAX_LINES),
            "4K 竖屏 3 行 SC 卡片步长不能小于卡片高度"
        );

        // 极小画面 + 1.6x 字号：SC 卡片 x/y 不能为负数
        let dir = tempfile::tempdir().unwrap();
        let jsonl = dir.path().join("tiny.jsonl");
        std::fs::write(
            &jsonl,
            r##"{"t":100,"k":"super_chat","u":"观众","c":"[100 元] 这是一条三行测试留言用来验证小画布下不会出现负坐标","col":0,"sc":{"price":100,"message":"这是一条三行测试留言用来验证小画布下不会出现负坐标","backgroundColor":"#2EA7E0","backgroundColorStart":"#2EA7E0","backgroundColorEnd":"#2EA7E0","backgroundBottomColor":"#1D7FBD","backgroundPriceColor":"#FFFFFF","messageFontColor":"#FFFFFF","nameColor":"#FFFFFF"}}"##,
        )
        .unwrap();
        let profile = DanmakuProfile {
            font_scale: 1.6,
            sc_side: "right".into(),
            ..Default::default()
        };
        write_profile_sidecar(&jsonl, &profile).unwrap();
        let ass = dir.path().join("tiny.ass");
        write_danmaku_ass_for_burn(&jsonl, &ass, AssCanvas::new(320, 180)).unwrap();
        let text = std::fs::read_to_string(&ass).unwrap();
        assert!(
            !text.contains("\\pos(-") && !text.contains(",-"),
            "极小画布 SC 坐标不能为负：{text}"
        );
    }
    #[test]
    fn mixed_container_inputs_are_detected_case_insensitively() {
        let uniform = vec![PathBuf::from("a.mp4"), PathBuf::from("b.MP4")];
        assert!(!containers_are_mixed(&uniform));
        let mixed = vec![PathBuf::from("a.mp4"), PathBuf::from("b.flv")];
        assert!(containers_are_mixed(&mixed));
        assert_eq!(container_key(Path::new("clip.FLV")), "flv");
        assert_eq!(container_key(Path::new("clip")), "");
    }

    #[tokio::test]
    async fn merge_cancel_registry_wakes_receiver_and_guard_cleans_up() {
        let (guard, mut rx) = register_merge_cancel("merge:unit-wake");
        assert!(!*rx.borrow());
        assert_eq!(cancel_merge("merge:unit-wake"), 1);
        tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|stopped| *stopped))
            .await
            .expect("取消信号未唤醒接收端")
            .unwrap();
        assert_eq!(cancel_merge("merge:missing"), 0);
        drop(guard);
        assert_eq!(
            cancel_merge("merge:unit-wake"),
            0,
            "守卫释放后登记必须清理，避免残留失效取消项"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn canceling_preconversion_kills_ffmpeg_and_cleans_intermediates() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("omnirec-mixed-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.mp4");
        let second = dir.join("b.flv");
        let out = dir.join("out.mp4");
        std::fs::write(&first, b"a").unwrap();
        std::fs::write(&second, b"b").unwrap();
        let marker = dir.join("started.pid");
        let fake = dir.join("ffmpeg");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo fake; exit 0; fi\necho $$ > '{}'\nsleep 300\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (guard, cancel_rx) = register_merge_cancel("merge:preconvert-cancel");
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn({
            let out = out.clone();
            let fake_bin = fake.display().to_string();
            async move {
                merge_into_until_cancellable(
                    &fake_bin,
                    out,
                    &[first, second],
                    Some(MergeDurationExpectation {
                        total_ms: 4_000,
                        min_clip_ms: Some(2_000),
                    }),
                    None,
                    shutdown_rx,
                    Some(cancel_rx),
                )
                .await
            }
        });
        for _ in 0..100 {
            if marker.is_file() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(marker.is_file(), "假 ffmpeg 没有在预转换阶段启动");
        let pid: i32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(cancel_merge("merge:preconvert-cancel"), 1);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("取消信号后预转换仍不返回")
            .expect("合并任务 panic");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let message = result.expect_err("取消的合并不应成功").to_string();
        assert!(message.contains("取消"), "{message}");
        assert!(unsafe { libc::kill(pid, 0) } != 0, "子进程必须被杀掉");
        drop(guard);
        drop(shutdown_tx);
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .ends_with(".ts")
                || entry.file_name().to_string_lossy().contains(".post-")),
            "取消后必须清理预转换中间文件"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg 和 ffprobe"]
    async fn merge_mixed_mp4_and_flv_preserves_duration_and_packets() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("first.mp4");
        let flv = dir.path().join("second.flv");
        for (path, color) in [(&mp4, "red"), (&flv, "blue")] {
            let status = crate::process::background_async(ffmpeg::binary())
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color={color}:s=80x60:r=5"),
                    "-f",
                    "lavfi",
                    "-i",
                    "sine",
                    "-t",
                    "2",
                    "-c:v",
                    "libx264",
                    "-bf",
                    "0",
                    "-c:a",
                    "aac",
                ])
                .arg(path)
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }
        let sources = vec![mp4, flv];
        let jobs = crate::jobs::Jobs::new();
        let db = std::sync::Arc::new(crate::db::Db::open(Path::new(":memory:")).unwrap());
        jobs.attach_db(db.clone());
        let job = jobs.begin_for("merge", "mixed", None, Some("merge:mixed".into()), None);
        let progress = Progress {
            job: &job,
            app: None,
            session: "merge:mixed",
            clip_ms: &[2_000, 2_000],
            total_ms: 4_000,
            offset_ms: 0,
            stage: "merging",
            part: None,
        };
        let merged = merge(
            &sources,
            Some(MergeDurationExpectation {
                total_ms: 4_000,
                min_clip_ms: Some(2_000),
            }),
            Some(&progress),
        )
        .await
        .unwrap();
        job.finish_merge_success("mixed-output", None);
        let events = db
            .task_event_page(&["session:mixed-output".into()], None, 20)
            .unwrap()
            .events;
        assert!(events
            .iter()
            .any(|e| e.stage == "preparing" && (1..50).contains(&e.percent)));
        assert!(events
            .iter()
            .any(|e| e.stage == "merging" && (50..100).contains(&e.percent)));
        assert!(events.windows(2).all(|p| p[0].percent <= p[1].percent));
        let out = Path::new(&merged.path);
        let duration = crate::post::media_duration_ms(out).await.unwrap();
        assert!(duration >= 3_900, "混合封装合并丢段：duration={duration}");
        verify_merge_packets(&sources, out).await.unwrap();
        assert!(
            !std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".ts")),
            "合并结束必须清理预转换中间文件"
        );
    }
}

pub(crate) mod render_clips;
