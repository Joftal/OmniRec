//! 录制引擎：一个房间一个 ffmpeg 进程，分段 mpegts 直录，收尾合成源封装母带，
//! 再按设置做派生后处理（source / convert / custom）。
//!
//! 为什么分段（M7.1）：进程被强杀 / 断电时，单文件 FLV 的索引与尾部会丢，
//! 整场录像可能直接不可播；segment muxer 每 5 分钟落一个独立 ts，
//! 崩溃最多丢最后一片，下次启动还能把已有分片合成 mp4。
//!
//! 状态机：idle → recording → (stopped | stream_ended | failed)。
//! 进程退出由 1 秒轮询发现（tokio::process 的 wait 不能与 stop 并存取同一子进程）。
//! 意外断流（不是用户停、也不是平台下播）会先在同一个会话里续录最多 3 次，
//! 分片接着编号，避免一次抖动就把整场切成两条历史；彻底失败才收尾。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

use omnirec_ipc::{AppNotice, QualitySegment, RecordSession, RecordingInfo, RoomRecord, RoomView};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::process::Child;

use crate::broker::StreamBroker;
use crate::danmaku::{DanmakuHub, RecordWriter};
use crate::db::{trusted_quality_qn, Db};
use crate::disk;
use crate::error::AppError;
use crate::ffmpeg;
use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
use crate::process::wait_exit;
use crate::segment;

mod acquisition;
mod boundary;
mod early_retry;
mod handoff;
mod live_alignment;
mod restoration;
mod selection;
#[cfg(test)]
use acquisition::acquire_media_once;
use acquisition::acquire_media_once_with_clock;
pub(crate) use acquisition::menu_candidate;
pub(crate) use acquisition::menu_unavailable_reason;
use acquisition::{acquire_media_once_for_scene, acquire_scene_media_once};
mod chat_clock;
mod chat_gaps;
mod chat_tracks;
mod continuity_report;
mod huya_retry;
mod media_probe;
static MERGES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

mod internal_finalize;
#[cfg(test)]
mod internal_media_tests;
pub(crate) mod internal_scan;
pub(crate) mod overlap;
mod scene_start;
mod title_cleanup;
mod title_review;
pub(crate) use scene_start::{scene_keywords_active, title_allows_missing, SceneConfirmOutcome};
mod source_compat;
pub(crate) mod source_delivery;
mod source_stage;
mod splicing;
mod timeline;

/// 进程存活不足这个时长就退出，视为「秒退」，需要换线路重试。
const EARLY_EXIT: Duration = Duration::from_secs(12);
/// 连续失败后的冷却时间，避免对着同一个坏房间疯狂重试。
const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
/// 断流自动续录的最大次数：网络抖动通常一次就够，连续 3 次说明源头真断了。
const MAX_RESTARTS: u32 = 3;
/// 一个会话里因「长时间没有新数据」重启 ffmpeg 的上限。
const MAX_STALL_RESTARTS: u32 = 2;
/// 录制文件连续这么久一个字节都没涨，判定直播源假死（S4）。
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// 下播需要连续两次成功检查都报离线（S1）。中间只要有一次在播就重新计数，
/// 不再限制两次之间的间隔：检测间隔设到 3 分钟以上时，时间窗会让计数永远
/// 攒不够，平台报了离线也停不了录（B5）。
/// 自然结束后的自动开录静默期（S2）；出现新场次会提前解除。
const ENDED_BLOCK: Duration = Duration::from_secs(600);
/// 干净 EOF 后最多复核几次「平台是否仍显示在播」（R1）。
const MAX_EOF_RETRIES: u32 = 2;
/// 连续失败多少次后进入长冷却（R6/R7）。
const FAILED_STREAK_LIMIT: u32 = 3;
/// 连续失败后的长冷却时长：源真的不可用时，别再每分钟开一条失败会话。
const FAILED_STREAK_COOLDOWN: Duration = Duration::from_secs(300);
/// 连续多少次「开录动作本身失败」后进入冷却（G5）。
const START_FAILURE_LIMIT: u32 = 3;
/// 开录连续失败后的冷却时长：鉴权过期、取流地址解析失败这类问题，
/// 每个检测周期重试只会持续打平台、刷日志，冷却后再说。
const START_FAILURE_COOLDOWN: Duration = Duration::from_secs(300);
/// 平台状态查不到时间隔这么久再问一次，避免把限流当成下播（A4）。
const PLATFORM_RECHECK_DELAY: Duration = Duration::from_secs(20);
/// 已写入有效媒体后遇到代理阻断的固定等待窗口（261 §7.1）。
const WAIT_WINDOW: Duration = Duration::from_secs(300);
/// 「等待网络」期间两次重连尝试的最小间隔；配置/重检版本变化可提前唤醒。
const WAIT_RETRY_DELAY: Duration = Duration::from_secs(5);
/// 第一次确认离线后隔这么久再取一次独立证据，避免把单次离线误判成下播。
const WAIT_OFFLINE_RECHECK: Duration = Duration::from_secs(1);
/// 试启动轮询首帧的间隔。
const TRIAL_POLL: Duration = Duration::from_millis(150);
/// 没有进度记录但分片已超过文件头规模时，视作可能可恢复的媒体。
const RECOVERABLE_TRIAL_BYTES: u64 = 4096;
pub const EVENT_ROOMS_CHANGED: &str = "rooms://changed";
/// 单房间增量事件：payload 是完整的 `RoomView`，前端只替换这一行。
/// 集合级变化（添加/导入/移除）仍用 `EVENT_ROOMS_CHANGED` 触发整表重拉。
pub const EVENT_ROOM_CHANGED: &str = "room://changed";
/// 启动后的崩溃恢复合并完成（I2：合并在后台跑，媒体库要重新取列表）。
pub const EVENT_MEDIA_CHANGED: &str = "media://changed";
/// 录制状态播报事件：前端收到后弹系统通知（文案走 i18n）。
pub const EVENT_APP_NOTICE: &str = "app://notice";

pub(crate) fn notify_recovery_changes(mut emit: impl FnMut(&'static str)) {
    emit(EVENT_MEDIA_CHANGED);
    emit(EVENT_ROOMS_CHANGED);
}

/// 短交接登记数据库忙碌时的有限重试间隔（毫秒）；总等待有界，不拖住后台收尾。
const CAPTURE_CLOSE_RETRY_DELAYS_MS: &[u64] = &[20, 50, 100, 200];

/// 视频分割策略：录制时只切分片，收尾时再按这些边界合成多个片段文件。
#[derive(Debug, Clone)]
struct SplitPolicy {
    soop: bool,
    on_title: bool,
    max_duration: Option<Duration>,
    max_size: Option<u64>,
    /// ffmpeg 分片长度：分割边界只能落在分片边界上。
    segment_secs: u32,
}

impl SplitPolicy {
    fn from_settings(settings: &omnirec_ipc::Settings, platform: &str) -> Self {
        // 命令层已校验过范围；这里对旧库/直接改库留下的极小非 0 值再做一次
        // 防御性下限夹紧（0 仍表示关闭切分），单房覆盖也统一走这里。
        let max_duration = (settings.split_max_duration_sec > 0).then(|| {
            Duration::from_secs(u64::from(
                settings
                    .split_max_duration_sec
                    .max(crate::settings::MIN_SPLIT_DURATION_SEC),
            ))
        });
        let max_size = (settings.split_max_size_mb > 0).then(|| {
            u64::from(
                settings
                    .split_max_size_mb
                    .max(crate::settings::MIN_SPLIT_SIZE_MB),
            ) * 1024
                * 1024
        });
        // 分片越短边界越准，但 60 秒以下会让分片数量暴涨；300 秒是历史默认。
        // 只按时长分割时尽量让分片长度整除目标，避免 400 秒切成 300+100 之外的
        // 600 秒超限；同时开标题/大小分割时用 15..=60 秒的细粒度，保证标题和
        // 大小边界足够贴近，且时长上限不会被 60 秒粒度顶到 120 秒才切。
        let duration_segment = max_duration.map(segment_for_duration);
        let segment_secs = if settings.split_on_title || max_size.is_some() {
            max_duration.map_or(60, |limit| segment_for_duration_between(limit, 15, 60))
        } else {
            duration_segment.unwrap_or(segment::SEGMENT_SECONDS)
        };
        let soop = platform == "soop";
        // 体积切分只能落在完整 GOP 边界。小上限使用短片，较大上限减少文件数。
        let segment_secs = if let (true, Some(bytes)) = (soop, max_size) {
            let step = (bytes / (16 * 1024 * 1024)).clamp(4, 60) as u32;
            max_duration.map_or(step, |limit| segment_for_duration_between(limit, 2, step))
        } else {
            segment_secs.max(15)
        };
        Self {
            soop,
            on_title: settings.split_on_title,
            max_duration,
            max_size,
            segment_secs,
        }
    }

    fn size_boundary(&self, bytes: u64, next: u64) -> bool {
        self.max_size.is_some_and(|limit| {
            bytes >= limit || (self.soop && next > limit.saturating_sub(bytes))
        })
    }
}

/// 选流偏好：画质 > 编码 > 格式，都匹配不上时仍返回一个可用候选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamPrefs {
    pub(crate) qn: u32,
    pub(crate) codec: Option<Codec>,
    pub(crate) format: Option<StreamFormat>,
}

impl StreamPrefs {
    fn save_preferences(self, recording: &mut RecordingInfo) {
        recording.saved_codec = Some(self.codec.map_or("auto", |v| v.as_str()).to_owned());
        recording.saved_source_format = Some(self.format.map_or("auto", |v| v.as_str()).to_owned());
    }

    pub(crate) fn from_settings(settings: &omnirec_ipc::Settings, qn: u32) -> Self {
        let codec = match settings.record_codec.as_str() {
            "h264" => Some(Codec::H264),
            "h265" => Some(Codec::H265),
            _ => None,
        };
        let format = match settings.record_source_format.as_str() {
            "flv" => Some(StreamFormat::Flv),
            "hls" => Some(StreamFormat::Hls),
            "ts" => Some(StreamFormat::HttpTs),
            _ => None,
        };
        Self { qn, codec, format }
    }
}

/// 续录的选流偏好：钉住首段实际拿到的编码与源流格式，画质仍按用户档位。
#[cfg(test)]
fn respawn_prefs(
    qn: u32,
    prefs: StreamPrefs,
    codec: Option<Codec>,
    format: StreamFormat,
) -> StreamPrefs {
    StreamPrefs {
        qn,
        codec: codec.or(prefs.codec),
        format: Some(format),
    }
}

/// 当前流的档位/编码/封装：自动换线时优先沿用同一组合的其他合规候选（266 §5.1）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamProfile {
    qn: u32,
    codec: Option<Codec>,
    format: StreamFormat,
}

impl StreamProfile {
    fn from_active(active: &Active) -> Self {
        Self {
            qn: active.qn,
            codec: active.codec,
            format: active.format,
        }
    }

    fn matches(&self, candidate: &StreamCandidate) -> bool {
        self.matches_parts(candidate_qn(candidate), candidate.codec, candidate.format)
    }

    fn matches_parts(&self, qn: u32, codec: Option<Codec>, format: StreamFormat) -> bool {
        (self.qn == 0 || qn == self.qn)
            && self.codec.is_none_or(|want| codec == Some(want))
            && format == self.format
    }
}

/// 实际出口快照的进程内指纹：直接标记、代理端点与路由版本；只用于判断是否换出口，
/// 不写入日志或诊断，避免泄露代理地址。
fn route_egress_key(route: &crate::proxy::Route) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    route.platform.hash(&mut hasher);
    route.direct.hash(&mut hasher);
    route.endpoint.hash(&mut hasher);
    route.revision.hash(&mut hasher);
    hasher.finish()
}

/// 普通线路失败按已尝试进程记账的快照：会话、进程序号、出口对应的实际线路标识、
/// 实际档位、编码、源格式与本次采用的手选状态；在回收进程前保存，退出后提交一次。
#[derive(Clone, Debug)]
struct LineExitAttempt {
    session_id: String,
    process_seq: u32,
    line_id: String,
    qn: u32,
    codec: Option<Codec>,
    format: StreamFormat,
    manual: bool,
}

fn process_line_id(platform: &str, line: &str, cdn: Option<&str>) -> String {
    if matches!(platform, "huya" | "douyu") {
        if let Some(cdn) = cdn {
            return format!("cdn:{cdn}");
        }
    }
    line.to_owned()
}

fn line_exit_attempt(active: &Active) -> Option<LineExitAttempt> {
    if !crate::platform::is_registered(&active.platform) {
        return None;
    }
    let id = process_line_id(
        &active.platform,
        active.process_line(),
        active.process_cdn.as_deref(),
    );
    let qn = active
        .pending_respawn
        .as_ref()
        .map_or(active.qn, |p| p.actual_qn);
    // 试连未写出有效媒体时，界面仍展示上一段。失败要按本次尝试采用的设置归类，
    // 尤其要区分已改成自动线路和没有待提交的设置。
    let preferred = active
        .pending_settings
        .as_ref()
        .map_or(active.line.as_ref(), |(_, line, _)| line.as_ref());
    let manual = preferred.is_some_and(|s| s == &id || s == active.process_line());
    Some(LineExitAttempt {
        session_id: active.recording.session_id.clone(),
        process_seq: active.process_seq,
        line_id: id,
        qn,
        codec: active.codec,
        format: active.format,
        manual,
    })
}

/// 续录取流时的线路记忆快照：选中计划后再按该计划的实际出口过滤旧判断。
#[derive(Clone)]
struct LineSelection {
    lines: huya_retry::LineHealth,
    profile: StreamProfile,
    now_ms: i64,
}

impl LineSelection {
    fn snapshot(active: &Active, now_ms: i64) -> Self {
        Self {
            lines: active.retry.lines().clone(),
            profile: StreamProfile {
                qn: active
                    .pending_respawn
                    .as_ref()
                    .map_or(active.qn, |change| change.actual_qn),
                ..StreamProfile::from_active(active)
            },
            now_ms,
        }
    }
}

/// 只按时长分割时，选一个 60..=300 秒的分片长度，使总时长尽量贴近上限。
fn segment_for_duration(limit: Duration) -> u32 {
    let secs = limit.as_secs().max(1);
    if secs <= 300 {
        return secs.clamp(60, 300) as u32;
    }
    let mut best = (300u32, u64::MAX);
    for candidate in 60..=300u32 {
        let step = u64::from(candidate);
        let over = secs.div_ceil(step) * step - secs;
        if over < best.1 || (over == best.1 && candidate > best.0) {
            best = (candidate, over);
        }
    }
    best.0
}

/// 标题/大小分割同时开启时，分片还要尽量对齐时长上限。和
/// `segment_for_duration` 的区别是允许 15 秒的小分片：90 秒上限用 45 秒分片
/// 正好切在 90 秒，而 60 秒分片会把第一次边界推到 120 秒。
fn segment_for_duration_between(limit: Duration, min: u32, max: u32) -> u32 {
    let secs = limit.as_secs().max(1);
    let min = min.max(1);
    let max = max.max(min);
    if secs <= u64::from(min) {
        return min;
    }
    let mut best = (max, u64::MAX);
    for candidate in min..=max {
        let step = u64::from(candidate);
        let over = secs.div_ceil(step) * step - secs;
        if over < best.1 || (over == best.1 && candidate > best.0) {
            best = (candidate, over);
        }
    }
    best.0
}

/// 兼容续录/升级已拉起新进程，但要等本次进程真正写出有效新增后才提交画质/线路。
struct PendingRespawnChange {
    actual_qn: u32,
    candidate_name: String,
    group_name: String,
    notice_kind: &'static str,
}

/// 有效新增确认后的待落库/通知结果；在释放 inner 锁后统一提交。
#[derive(Debug)]
struct RespawnCommit {
    session_id: String,
    actual_qn: u32,
    previous_qn: u32,
    previous_quality: String,
    quality: String,
    line: String,
    quality_changed: bool,
    clear_video_size: bool,
    history: Vec<QualitySegment>,
    host_name: String,
    notify_live: bool,
    notice_kind: &'static str,
}

struct RespawnSpawn<'a> {
    cdn: Option<&'a str>,
    path: &'a Path,
    url: &'a str,
    headers: &'a [(String, String)],
    start_number: u32,
    segment_secs: u32,
    candidate_name: &'a str,
    group_name: &'a str,
    actual_qn: u32,
    count_restart: bool,
    count_upgrade: bool,
    notice_kind: &'static str,
    restarts: u32,
    requested_qn: u32,
    /// 受控下载输入；测试在拉起进程前就中止时可缺省。
    media_input: Option<&'a crate::proxy::media::MediaInput>,
    /// 是否对本次同文件续录启用边界/首次新增判定。
    check_boundary: bool,
    /// 续录前保留的旧分片号（升序，已过滤纯重复/跳过段）。
    old_parts: &'a [u32],
    /// 本次媒体计划使用的实际出口指纹，用于线路降权的出口隔离。
    egress_key: u64,
}

/// 续录次数记账：普通重启、画质升级、等待后的恢复试启动互不混用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RespawnBudget {
    Restart,
    Upgrade,
    Resume,
}

#[derive(Clone, Copy)]
struct RespawnSpec {
    skip_delay: bool,
    budget: RespawnBudget,
    notice_kind: &'static str,
    fresh: bool,
    allow_reroute: bool,
    /// 普通意外断流（非正常 EOF 复核、卡死、空试片、等待、升级或换场）才有资格
    /// 使用首次提前重试；仍须在 respawn_inner 中逐项复核。
    early_retry: bool,
}

impl RespawnSpec {
    fn restart(fresh: bool, allow_reroute: bool) -> Self {
        Self {
            skip_delay: false,
            budget: RespawnBudget::Restart,
            notice_kind: "quality_fallback",
            fresh,
            allow_reroute,
            early_retry: false,
        }
    }

    /// 普通意外断流确认同场后使用；保留原重建计数与退避，只允许满足条件的
    /// 首次重建在 1 秒抢先尝试。
    fn restart_ordinary(fresh: bool, allow_reroute: bool) -> Self {
        Self {
            early_retry: true,
            ..Self::restart(fresh, allow_reroute)
        }
    }

    fn resume(allow_reroute: bool) -> Self {
        Self {
            skip_delay: true,
            budget: RespawnBudget::Resume,
            notice_kind: "quality_fallback",
            fresh: true,
            allow_reroute,
            early_retry: false,
        }
    }
}

/// 续录等待：等待试连/主动升级用 skip_delay 直接跳过；四平台普通重建按已接管的
/// 连续次数 active.restarts（0/1/2）选择 3/6/12 秒，复用统一退避表。
fn respawn_backoff(spec: &RespawnSpec, restarts: u32) -> Option<Duration> {
    if spec.skip_delay {
        return None;
    }
    let delay_ms = huya_retry::restart_delay_ms(restarts.saturating_add(1));
    Some(Duration::from_millis(delay_ms.max(0) as u64))
}

enum RespawnOutcome {
    Resumed,
    NeedsSegment(Box<AcquiredMedia>, bool),
    Blocked { kind: WaitKind, code: &'static str },
    Cancelled,
    Failed,
}

enum ReplaceOutcome {
    Installed,
    Cancelled,
    Failed,
}

enum RespawnHandled {
    Resumed,
    Trial,
    Waiting,
    Cancelled,
    Failed,
}

enum WatchStep {
    Continue,
    StopWatcher,
    Finalize {
        status: std::process::ExitStatus,
        reason: Option<String>,
        confirmed: bool,
    },
    Handover {
        session_id: String,
    },
}

impl WatchStep {
    fn timeout(kind: WaitKind) -> Self {
        Self::Finalize {
            status: std::process::ExitStatus::default(),
            reason: Some(kind.timeout_reason().into()),
            confirmed: false,
        }
    }

    fn ended(confirmed: bool) -> Self {
        Self::Finalize {
            status: std::process::ExitStatus::default(),
            reason: Some("stream_ended".into()),
            confirmed,
        }
    }
}

/// 不兼容续录的新文件试启动：旧 Active 保持不动，确认新媒体写入后才交接。
struct SegmentTrial {
    credential_generation: u64,
    quality_ranks: Vec<omnirec_ipc::QualityInfo>,
    path: PathBuf,
    session_id: String,
    danmaku: Option<Arc<RecordWriter>>,
    chat_create_failed: bool,
    danmaku_path: PathBuf,
    child: Child,
    progress: timeline::Progress,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    media: crate::proxy::media::MediaInput,
    started_mono: Instant,
    started_at: i64,
    candidate: StreamCandidate,
    line: String,
    actual_qn: u32,
    quality_history: Vec<QualitySegment>,
    host_name: String,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    target_qn: u32,
    plan_qn: u32,
    target_quality: String,
    prefs: StreamPrefs,
    split: SplitPolicy,
    post: crate::post::PostConfig,
    auto_ass: bool,
    notify_live: bool,
    notify_error: bool,
    title: String,
    title_changes: Vec<i64>,
    writer_start_ms: i64,
    platform: String,
    preferred_line: Option<String>,
    egress_key: u64,
    /// 295 主动画质交接的未提交候选；自然续录试启动为 false。
    quality_trial: bool,
    // try_wait 回收子进程后 Child::id() 为空，撤回时仍需核对初始 PID。
    writer_pid: Option<u32>,
}

/// 从试录字段组装 Active 时的增长/稳定观察基线。
struct SegmentActiveOptions {
    media_baseline_bytes: u64,
    promotion_baseline_ms: i64,
}

impl SegmentTrial {
    fn timeline_for(&self, last_part: u32) -> timeline::Timeline {
        let mut timeline = timeline::Timeline::default();
        timeline.set_session(&self.session_id);
        timeline.update(&self.path, self.writer_start_ms, 0, &self.progress);
        timeline.note_part(last_part);
        timeline
    }

    /// 自然续录换段与主动画质接管共用的 Active 初始化，避免复制字段后漏掉新字段。
    fn into_active(
        self,
        room_id: &str,
        timeline: timeline::Timeline,
        options: SegmentActiveOptions,
    ) -> Active {
        let SegmentTrial {
            credential_generation: _,
            quality_ranks,
            path,
            session_id,
            danmaku,
            chat_create_failed,
            danmaku_path: _,
            child,
            progress,
            stderr_tail,
            media,
            started_mono,
            started_at,
            candidate,
            line,
            actual_qn,
            quality_history,
            host_name,
            live_started_at,
            live_started_source,
            target_qn,
            plan_qn,
            target_quality,
            prefs,
            split,
            post,
            auto_ass,
            notify_live,
            notify_error,
            title,
            title_changes,
            writer_start_ms,
            platform,
            preferred_line,
            egress_key,
            quality_trial: _,
            writer_pid: _,
        } = self;
        let media_duration_ms = Some(timeline.duration_ms());
        let recording = RecordingInfo {
            saved_codec: None,
            saved_source_format: None,
            saved_line: preferred_line.clone(),
            restore_stage: None,
            restore_reason: None,
            restore_attempts: 0,
            task_elapsed_base_ms: 0,
            task_id: None,
            quality_state: None,
            room_id: room_id.to_string(),
            session_id: session_id.clone(),
            file_path: path.display().to_string(),
            started_at,
            quality: candidate.name.clone(),
            line: line.clone(),
            codec: candidate_codec_string(candidate.codec),
            source_format: Some(candidate.format.as_str().to_string()),
            video_width: None,
            video_height: None,
            target_qn,
            target_quality,
            phase: "recording".into(),
            waiting_reason: None,
            waiting_since_ms: None,
            deadline_ms: None,
            media_duration_ms,
        };
        let mut active = ActiveAssemble {
            quality_ranks,
            cdn: candidate.attrs.get("cdn").cloned(),
            recording,
            child,
            stop_reason: None,
            started: started_mono,
            host_name,
            danmaku,
            chat_create_failed,
            live_started_at,
            live_started_source,
            qn: actual_qn,
            target_qn,
            plan_qn,
            quality_history,
            line: preferred_line,
            prefs,
            codec: candidate.codec,
            format: candidate.format,
            split,
            title,
            title_changes,
            stderr_tail,
            post,
            auto_ass,
            notify_live,
            notify_error,
            platform,
            timeline,
            progress,
            first_part: 0,
            media_input: Some(media),
            writer_start_ms,
            media_baseline_bytes: options.media_baseline_bytes,
            process_media: true,
            confirmed_media: true,
            gap_open: false,
            wait: None,
            egress_key,
            backup_summary: None,
        }
        .into_active();
        active.promotion_baseline_ms = options.promotion_baseline_ms;
        active
    }

    /// 试启动真正拉起后登记一次普通续录尝试；等待试连与升级不计入。
    /// 此时旧任务仍是唯一 Active，计数先记在旧任务上，交接时再显式继承。
    fn note_launch(active: &mut Active, count_restart: bool) {
        if count_restart {
            active.restarts = active.restarts.saturating_add(1);
        }
    }

    /// 交接新段时从旧任务复制最新次数与仍有效的选线记忆：包括试启动后旧任务刚递增的
    /// 正常 EOF 复核次数，且这里只继承、不再次增加普通续录次数；旧任务后续收尾不回写新段。
    /// 线路组合/档位记录只在网络出口一致时带入，稳定状态始终由新连接重新计算。
    fn inherit_retry_counts(target: &mut Active, old: &Active) {
        target.restarts = old.restarts;
        target.eof_retries = old.eof_retries;
        target.retry.inherit_segment_handoff(&old.retry);
    }
}

type StderrTail = Arc<Mutex<VecDeque<String>>>;
type SpawnedRecording = (Child, timeline::Progress, StderrTail);
type SpawnedAttempt = (PathBuf, Child, timeline::Progress, StderrTail);

/// 首次开录的最终提交。调用前已完成 FFmpeg 探测，凭据复查和实际拉起之间不再等待探测。
pub(crate) fn launch_recording(
    binary: &Path,
    platform: &str,
    generation: u64,
    path: &Path,
    input: &crate::proxy::media::MediaInput,
    segment_secs: u32,
    check: impl FnOnce() -> Result<(), AppError>,
) -> Result<Option<SpawnedAttempt>, AppError> {
    let _credentials = crate::account::credential_write_guard();
    if generation != crate::credential::generation(platform) {
        return Ok(None);
    }
    check()?;
    let reserved =
        crate::filename::reserve_unique_path(path).map_err(|err| AppError::from_io(err, path))?;
    let command = recording_command(
        binary,
        &reserved,
        &input.url,
        &input.headers,
        Some(input),
        0,
        segment_secs,
    );
    match spawn_recording_child(command, false) {
        Ok((child, progress, tail)) => Ok(Some((reserved, child, progress, tail))),
        Err(err) => {
            let _ = std::fs::remove_file(&reserved);
            Err(if err.kind() == std::io::ErrorKind::NotFound {
                AppError::FfmpegMissing
            } else {
                AppError::Ffmpeg(format!("启动 ffmpeg 失败：{err}"))
            })
        }
    }
}

/// 启动录制/试录子进程并接管 -progress 管道。
fn spawn_recording_child(
    mut command: tokio::process::Command,
    track_boundary_progress: bool,
) -> std::io::Result<SpawnedRecording> {
    let mut child = command.spawn()?;
    crate::process::track_child(&child);
    let progress = if track_boundary_progress {
        timeline::progress_with_history(&mut child, true)
    } else {
        timeline::progress(&mut child)
    };
    let stderr_tail = drain_stderr(&mut child);
    Ok((child, progress, stderr_tail))
}

/// 代理阻断的两类等待：网络双路不可用，或配置/目标受限需要用户修复。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitKind {
    Network,
    Repair,
}

impl WaitKind {
    fn timeout_reason(self) -> &'static str {
        match self {
            Self::Network => "network_wait_timeout",
            Self::Repair => "proxy_repair_timeout",
        }
    }

    fn phase(self) -> &'static str {
        match self {
            Self::Network => "waiting_network",
            Self::Repair => "waiting_repair",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodeClass {
    Network,
    Repair,
    Transient,
    Ordinary,
}

/// 把代理错误码归类：只有 proxy_unavailable 与配置/受限才允许开启 5 分钟等待。
fn proxy_code_class(code: &str) -> CodeClass {
    match code {
        "proxy_config" | "proxy_restricted" => CodeClass::Repair,
        "proxy_unavailable" => CodeClass::Network,
        "proxy_retry" | "proxy_stale" => CodeClass::Transient,
        _ => CodeClass::Ordinary,
    }
}

/// 把结构化错误码转换为等待类型：只有 proxy_unavailable 与配置/受限需要等待窗口。
fn wait_kind_for_code(code: &str) -> Option<WaitKind> {
    match proxy_code_class(code) {
        CodeClass::Network => Some(WaitKind::Network),
        CodeClass::Repair => Some(WaitKind::Repair),
        _ => None,
    }
}

fn proxy_block_message(code: &str) -> &'static str {
    match code {
        "proxy_unavailable" => crate::i18n::text(
            "代理和直连均不可用，暂时无法开始录制",
            "The proxy and direct connection are both unavailable, so recording cannot start.",
        ),
        "proxy_config" | "proxy_restricted" => crate::i18n::text(
            "代理配置需要修复，暂时无法开始录制",
            "The proxy needs to be fixed before recording can start.",
        ),
        "proxy_retry" | "proxy_stale" => crate::i18n::text(
            "代理线路正在变化，请稍后重试录制",
            "The proxy route is changing. Try recording again shortly.",
        ),
        _ => crate::i18n::text(
            "代理暂时不可用，无法开始录制",
            "The proxy is unavailable, so recording cannot start.",
        ),
    }
}

fn static_proxy_code(code: &str) -> &'static str {
    match code {
        "proxy_config" => "proxy_config",
        "proxy_restricted" => "proxy_restricted",
        "proxy_unavailable" => "proxy_unavailable",
        "proxy_retry" => "proxy_retry",
        "proxy_stale" => "proxy_stale",
        "media_incompatible" => "media_incompatible",
        "media_upstream" => "media_upstream",
        "media_busy" => "media_busy",
        "media_network" => "media_network",
        "media_transfer_timeout" => "media_transfer_timeout",
        _ => "proxy_unknown",
    }
}

/// 计入休眠且不被系统时间回拨延长的等待时钟：取单调时钟与墙钟增量中较大者。
fn effective_now_ms(anchor_mono: Instant, anchor_wall_ms: i64, mono: Instant, wall_ms: i64) -> i64 {
    let mono_delta = mono
        .saturating_duration_since(anchor_mono)
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let wall_delta = wall_ms.saturating_sub(anchor_wall_ms).max(0);
    anchor_wall_ms.saturating_add(mono_delta.max(wall_delta))
}

/// 已写入有效媒体后的固定等待窗口；互转原因共用同一个截止时刻。
#[derive(Clone, Debug)]
struct WaitWindow {
    kind: WaitKind,
    code: String,
    since_ms: i64,
    deadline_ms: i64,
    anchor_mono: Instant,
    anchor_wall_ms: i64,
    /// 下一次允许自动重连的单调时刻（等待修复时不自动触发）。
    next_attempt: Instant,
    /// 最近一次尝试看到的 Room/Stream/Media 路由版本；任一变化都能唤醒修复等待。
    revision: ProxyRevision,
    /// 共享证据里是否已有待复核的离线（只决定补查节奏，不参与计数/去重）。
    offline_pending: bool,
    /// 修复等待被唤醒后遇到普通错误时，允许按退避在截止前重试房态/取流。
    retry_now: bool,
    /// 待核实新场信号是否已在本次等待内触发过一次即时复核（避免受阻后每拍重试）。
    scene_pending_seen: bool,
}

impl WaitWindow {
    fn open(
        kind: WaitKind,
        code: &str,
        mono: Instant,
        wall_ms: i64,
        revision: ProxyRevision,
    ) -> Self {
        let window = WAIT_WINDOW.as_millis() as i64;
        Self {
            kind,
            code: code.to_string(),
            since_ms: wall_ms,
            deadline_ms: wall_ms.saturating_add(window),
            anchor_mono: mono,
            anchor_wall_ms: wall_ms,
            next_attempt: mono + WAIT_RETRY_DELAY,
            revision,
            offline_pending: false,
            retry_now: false,
            scene_pending_seen: false,
        }
    }

    fn reset_offline(&mut self) {
        self.offline_pending = false;
    }

    fn now_ms(&self, mono: Instant, wall_ms: i64) -> i64 {
        effective_now_ms(self.anchor_mono, self.anchor_wall_ms, mono, wall_ms)
    }

    fn expired(&self, mono: Instant, wall_ms: i64) -> bool {
        self.now_ms(mono, wall_ms) >= self.deadline_ms
    }

    fn remaining(&self, mono: Instant, wall_ms: i64) -> Duration {
        let left = self.deadline_ms.saturating_sub(self.now_ms(mono, wall_ms));
        Duration::from_millis(left.max(0) as u64)
    }

    /// 有效进度实际写入时刻是否仍在窗口内：与到期检查共用同一套双时钟口径，
    /// 墙钟回拨不能把截止后的写入算回窗口内，墙钟休眠推进仍会计入耗时。
    fn write_before_deadline(&self, mono: Instant, wall_ms: i64) -> bool {
        wall_ms > 0 && self.now_ms(mono, wall_ms) < self.deadline_ms
    }

    fn transition(&mut self, kind: WaitKind, code: &str) {
        self.kind = kind;
        self.code = code.to_string();
    }
}

/// 代理路由版本：Room/Stream/Media 任一用途的版本变化都要能唤醒等待中的录制。
type ProxyRevision = (u64, u64, u64);

fn proxy_revision_tuple(platform: &str) -> ProxyRevision {
    let manager = crate::proxy::manager();
    (
        manager.wait_revision(platform, crate::proxy::Purpose::Room),
        manager.wait_revision(platform, crate::proxy::Purpose::Stream),
        manager.wait_revision(platform, crate::proxy::Purpose::Media),
    )
}

/// 双路等待通知成员资格：仅 Network 且进入等待且全局与房间都允许异常通知。
fn waiting_notice_enabled(
    kind: Option<WaitKind>,
    entered: bool,
    room_notify: bool,
    global_notify: bool,
) -> bool {
    entered && kind == Some(WaitKind::Network) && room_notify && global_notify
}

/// 修复等待自动重试判定：配置/重检版本变化、离线证据补查，或唤醒后普通错误的退避重试。
fn wait_retry_allowed(
    kind: WaitKind,
    rev_changed: bool,
    due: bool,
    offline_pending: bool,
    retry_now: bool,
) -> bool {
    match kind {
        WaitKind::Network => rev_changed || due,
        WaitKind::Repair => rev_changed || (offline_pending && due) || (retry_now && due),
    }
}

#[derive(Default)]
struct MediaObservation {
    /// 与写入许可、边界和时间轴完全相同的采样，防止稳定判定再次读取进度管道。
    progress_ms: i64,
    /// 当前进程首次确认写出有效音视频。
    confirmed_now: bool,
    /// 有效写入解除了某个等待窗口（调用方负责发解除通知）。
    wait_cleared: bool,
    /// 本次观测到截止前的有效写入：应撤销旧离线证据。
    wrote: bool,
    /// 本次有效写入提交了一次待确认的续录画质/线路变化（锁外落库与通知）。
    respawn_commit: Option<RespawnCommit>,
    /// 本次有效写入更新了实际编码/源格式（需要广播录制快照）。
    media_changed: bool,
    /// 仅编码/格式变化（无 RespawnCommit）时清空库中旧分辨率。
    clear_db_video_size: bool,
    /// 确认有效媒体后需要异步探测当前进程首段分片的实际显示宽高。
    probe_media: Option<media_probe::LiveProbeTarget>,
    /// 本次有效写入提交了一次兼容续录/恢复候选（首次正式媒体接入）。
    formal_media: bool,
    /// 本次有效写入确认了上次意外中断的实际接回。
    report_recovery: Option<crate::db::recording_report::RecordingRecovery>,
}

pub(crate) fn recording_trial_expired(
    elapsed: Duration,
    media: &crate::proxy::media::MediaInput,
    deadline: tokio::time::Instant,
) -> bool {
    // 排队期间没有机会下载/探测。只补偿实际重叠等待（最多 8 秒），
    // 保留每次 8 秒的有效试录时间，且绝不越过整轮候选截止时间。
    tokio::time::Instant::now() >= deadline
        || elapsed.saturating_sub(media.recording_queue_delay()) >= Duration::from_secs(8)
}

/// 有效媒体 = FFmpeg 报告非零媒体进度 且 本次进程启动后分片确实增长。
/// 只有截止前写入的有效媒体才解除等待；重复调用用于刷新时间轴区间。
fn media_write_valid(progress_ms: i64, bytes: u64, baseline_bytes: u64) -> bool {
    progress_ms > 0 && bytes > baseline_bytes
}

/// 边界降级为 `unverified` 后的封口复核总预算，保证收尾最多多等一个有界时长。
const BOUNDARY_RECHECK_BUDGET: Duration = Duration::from_secs(8);
/// 单场最多复核的实时未确定接缝数，防止异常会话收尾无界尝试。
const MAX_BOUNDARY_RECHECKS: usize = 4;

/// 实时边界未确定的续录接缝元数据；封口完整后据此只读复核原始分片。
#[derive(Clone, Debug, PartialEq, Eq)]
struct BoundarySeam {
    new_part: u32,
    old_parts: Vec<u32>,
    reason: Option<&'static str>,
}

/// 封口复核结果：确认无重叠/确认重叠并安全应用；或未确认需保留原片提示。
#[derive(Clone, Debug, PartialEq, Eq)]
enum SeamRecheckOutcome {
    Fresh,
    Cut(overlap::Cut),
    Unconfirmed(&'static str),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BoundaryRecheckReport {
    resolved: usize,
    unresolved: usize,
    cuts_applied: usize,
}

impl BoundaryRecheckReport {
    fn suspected(&self) -> bool {
        self.unresolved > 0
    }
}

/// 当前进程是否已被边界闭合结论或分片跳过登记确认为整段只有旧内容。
/// 该结论与平台无关：四平台同文件续录共用边界 Tracker，重试策略仍按各平台规则处理。
fn active_duplicate_only(active: &Active) -> bool {
    active
        .boundary
        .as_ref()
        .is_some_and(|tracker| tracker.is_duplicate_only())
        || active.duplicate_parts.contains(&active.first_part)
}

/// 等待过期时是否允许再等边界比对：必须有在途/待比对字节，且整体不超过真实截止后的总宽限。
fn boundary_defer_allowed(active: &Active, now_mono: Instant, now_wall_ms: i64) -> bool {
    let Some(wait) = active.wait.as_ref() else {
        return false;
    };
    let Some(tracker) = active.boundary.as_ref() else {
        return false;
    };
    if !tracker.can_defer_deadline() {
        return false;
    }
    let grace_ms = boundary::MAX_DEADLINE_DEFER
        .as_millis()
        .min(i64::MAX as u128) as i64;
    effective_now_ms(wait.anchor_mono, wait.anchor_wall_ms, now_mono, now_wall_ms)
        < wait.deadline_ms.saturating_add(grace_ms)
}

/// 等待窗口内的有效写入必须发生在截止之前：按本进程首次有效正进度写入时
/// 原子保存的单调时钟与墙钟，经 WaitWindow 统一换算后判断；后续进度推进不改变
/// 截止判定，第 299 秒首次写入、第 301 秒再推进并观察到仍算续录。
fn media_write_before_deadline(
    progress: timeline::ProgressSnapshot,
    bytes: u64,
    baseline_bytes: u64,
    wait: Option<&WaitWindow>,
) -> bool {
    media_write_valid(progress.elapsed_ms, bytes, baseline_bytes)
        && wait.is_none_or(|wait| {
            progress
                .first_mono
                .is_some_and(|mono| wait.write_before_deadline(mono, progress.first_ms))
        })
}

/// 单次目录扫描同时得到已落盘字节数与最大分片号，避免在持锁期间重复遍历目录。
#[derive(Clone, Copy, Debug, Default)]
struct PartScan {
    bytes: u64,
    last_part: Option<u32>,
}

impl PartScan {
    fn part_or(self, fallback: u32) -> u32 {
        self.last_part.map_or(fallback, |index| index.max(fallback))
    }
}

fn try_scan_parts(path: &Path) -> std::io::Result<PartScan> {
    let mut scan = PartScan::default();
    for part in segment::try_collect_parts(path)? {
        scan.bytes = scan.bytes.saturating_add(std::fs::metadata(&part)?.len());
        if let Some(index) = segment::part_index(&part) {
            scan.last_part = Some(scan.last_part.map_or(index, |current| current.max(index)));
        }
    }
    Ok(scan)
}

fn scan_parts(path: &Path) -> PartScan {
    try_scan_parts(path).unwrap_or_default()
}

/// 分片增长三态：未知（读目录/元数据/统计任务失败）绝不能当成停止增长。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileGrowth {
    Growing,
    Stopped,
    Unknown,
}

/// 首次确认有效新增后，把 install_respawn_child 暂存的画质/线路变更落到内存状态；
/// 只在锁内改内存，返回的提交结果由调用方在锁外写库和发通知。
fn commit_pending_respawn(active: &mut Active) -> Option<RespawnCommit> {
    if let Some((prefs, preferred, ranks)) = active.pending_settings.take() {
        active.prefs = prefs;
        active.line = preferred.clone();
        active.recording.saved_line = preferred;
        prefs.save_preferences(&mut active.recording);
        active.target_qn = prefs.qn;
        active.plan_qn = prefs.qn;
        active.quality_ranks = ranks;
        active.recording.target_qn = prefs.qn;
        active.recording.target_quality = target_quality_label(&active.quality_ranks, prefs.qn, "");
    }
    // 只有确认写出有效媒体后才提交本次实际编码与源流格式，不能从设置反推。
    if let Some((codec, format)) = active.pending_media.take() {
        active.recording.codec = candidate_codec_string(codec);
        active.recording.source_format = Some(format.as_str().to_string());
    }
    let Some(pending) = active.pending_respawn.take() else {
        restoration::on_media(active, Instant::now());
        return None;
    };
    let previous_qn = active.qn;
    let previous_quality = active.recording.quality.clone();
    let quality_changed = actual_quality_changed(
        previous_qn,
        &previous_quality,
        pending.actual_qn,
        &pending.candidate_name,
    );
    let line_changed = active.recording.line != pending.group_name;
    // 同名续录首次取得真实编号时，只更新后续比较的依据，保留原始历史。
    if quality_changed || learns_quality_qn(previous_qn, pending.actual_qn) {
        active.qn = pending.actual_qn;
    }
    if !quality_changed && !line_changed {
        restoration::on_media(active, Instant::now());
        return None;
    }
    if quality_changed {
        active.recording.quality = pending.candidate_name.clone();
        active.quality_history.push(QualitySegment {
            at: crate::db::now_ts(),
            qn: pending.actual_qn,
            quality: pending.candidate_name.clone(),
            line: pending.group_name.clone(),
        });
    }
    active.recording.line = pending.group_name.clone();
    restoration::on_media(active, Instant::now());
    Some(RespawnCommit {
        session_id: active.recording.session_id.clone(),
        actual_qn: pending.actual_qn,
        previous_qn,
        previous_quality,
        quality: if quality_changed {
            pending.candidate_name
        } else {
            active.recording.quality.clone()
        },
        line: pending.group_name,
        quality_changed,
        clear_video_size: false,
        history: active.quality_history.clone(),
        host_name: active.host_name.clone(),
        notify_live: active.notify_live,
        notice_kind: match active.recording.quality_state.as_deref() {
            Some("higher") => "quality_above",
            Some("lower") => "quality_fallback",
            _ if pending.actual_qn == active.target_qn && previous_qn != active.target_qn => {
                "quality_upgraded"
            }
            _ => pending.notice_kind,
        },
    })
}

/// 有效媒体 = FFmpeg 报告非零媒体进度 且 本次进程启动后分片确实增长。
/// 有等待窗口时按进度实际写入时刻（而非本次轮询时刻）是否早于截止决定是否解除等待；
/// 超时后的首次写入不计入。
fn observe_active_media(
    active: &mut Active,
    path: &Path,
    bytes: u64,
    last_part: u32,
) -> MediaObservation {
    let progress = active.progress.snapshot();
    let mut obs = MediaObservation {
        progress_ms: progress.elapsed_ms,
        ..Default::default()
    };
    let baseline = active.media_baseline_bytes;
    let mut accepted: Option<boundary::Acceptance> = None;
    let mut skipped_parts = Vec::new();
    let allowed = match active.boundary.as_mut() {
        Some(tracker) => {
            // 只做内存采样与启动有界后台任务，不做文件 I/O、不阻塞状态锁。
            tracker.observe(
                progress,
                bytes,
                baseline,
                last_part,
                false,
                Instant::now(),
                crate::clock::now_ms(),
            );
            skipped_parts = tracker.take_skipped_parts(last_part);
            let acceptance = tracker.acceptance(progress.elapsed_ms);
            let allowed = match acceptance.as_ref() {
                Some(candidate) => {
                    media_write_valid(progress.elapsed_ms, bytes, baseline)
                        && active.wait.as_ref().is_none_or(|wait| {
                            boundary::sample_before_deadline(
                                candidate.sample,
                                wait.anchor_mono,
                                wait.anchor_wall_ms,
                                wait.deadline_ms,
                            )
                        })
                }
                None => false,
            };
            if allowed {
                accepted = acceptance;
            }
            allowed
        }
        None => media_write_before_deadline(progress, bytes, baseline, active.wait.as_ref()),
    };
    // 纯重复且已退出：登记待跳过分片号；不计入有效写入/时间轴/撤销离线。
    // 原始回退时间轴同步累计这段尝试，回退原片时才能与全部原件一致。
    // 只有整段在等待截止前写完的已确认重复片才可登记。过期试连照常隔离。
    if !skipped_parts.is_empty()
        && (active.waiting_trial.is_none()
            || active.wait.as_ref().is_some_and(|wait| {
                progress
                    .last_mono
                    .is_some_and(|mono| wait.write_before_deadline(mono, progress.last_ms))
            }))
    {
        active.waiting_trial = None;
        for part in &skipped_parts {
            if !active.duplicate_parts.contains(part) {
                active.duplicate_parts.push(*part);
            }
        }
        active.duplicate_parts.sort_unstable();
        active.duplicate_parts.dedup();
        active.timeline.note_duplicates(
            path,
            active.writer_start_ms,
            active.first_part,
            &active.progress,
            &skipped_parts,
        );
    }
    if allowed {
        active.waiting_trial = None;
        obs.wrote = true;
        let new_cut = if accepted.is_some() {
            active
                .boundary
                .as_mut()
                .and_then(|tracker| tracker.take_cut())
        } else {
            None
        };
        if let Some(cut) = new_cut {
            if !active.cuts.contains(&cut) {
                active.cuts.push(cut);
            }
        }
        let current_cut = accepted
            .as_ref()
            .and_then(|acceptance| acceptance.cut.clone());
        if let Some(cut) = current_cut.as_ref() {
            // 重叠部分沿用旧段墙钟位置：只把超出重叠区的有效新增计入时间轴，
            // 同时保留未裁剪映射供 Prepared 失败时回退原片。
            active.timeline.update_spliced(
                path,
                active.writer_start_ms,
                active.first_part,
                &active.progress,
                cut,
            );
        } else {
            active.timeline.update(
                path,
                active.writer_start_ms,
                active.first_part,
                &active.progress,
            );
        }
        active.timeline.note_part(last_part.max(active.first_part));
        active.recording.media_duration_ms = Some(active.timeline.duration_ms());
        active.gap_open = false;
        if !active.process_media {
            active.process_media = true;
            obs.confirmed_now = true;
        }
        let before_quality = active.recording.quality.clone();
        let before_line = active.recording.line.clone();
        let before_codec = active.recording.codec.clone();
        let before_format = active.recording.source_format.clone();
        let awaiting_respawn = active.pending_respawn.is_some()
            || active.pending_settings.is_some()
            || active.pending_media.is_some();
        if awaiting_respawn {
            obs.respawn_commit = commit_pending_respawn(active);
            if let Some(summary) = active
                .backup_summary
                .as_ref()
                .filter(|s| s.process_seq == active.process_seq)
            {
                restoration::catch_up_credential(active, summary.credential_generation);
            }
            obs.formal_media = true;
        }
        obs.report_recovery = continuity_report::take_media_recovery(active);
        let stream_changed = active.recording.codec != before_codec
            || active.recording.source_format != before_format
            || active.recording.quality != before_quality
            || active.recording.line != before_line;
        obs.media_changed = active.recording.codec != before_codec
            || active.recording.source_format != before_format;
        if stream_changed {
            active.media_probe_gen = active.media_probe_gen.saturating_add(1);
            let cleared = media_probe::clear_live_video_size(&mut active.recording);
            if let Some(commit) = obs.respawn_commit.as_mut() {
                commit.clear_video_size = true;
            } else {
                obs.clear_db_video_size = true;
            }
            if cleared {
                obs.media_changed = true;
            }
        }
        if stream_changed || obs.confirmed_now {
            obs.probe_media = Some(active.live_probe_target());
        }
        if active.wait.take().is_some() {
            obs.wait_cleared = true;
        }
        if active.wait.is_none() && active.recording.phase != "recording" {
            active.set_recording_phase();
        }
    }
    if active.danmaku.is_some() && active.waiting_trial.is_none() && active.process_media {
        active.timeline.sample_chat_clock(
            active.first_part,
            crate::clock::media_ms(),
            progress.elapsed_ms,
        );
    }
    obs
}

/// 四平台共用的稳定写入增长观测：`progress_ms` 取本次观测对应的同一份 FFmpeg 进度快照，
/// 存在边界判定时按 `effective_new_ms` 扣除重叠重放前缀。本次落盘字节与有效媒体进度
/// 必须同时严格超过本进程上一次计入增长的观测值（起始分别为启动字节基线与零）；
/// 固定旧进度、只增字节、纯重复或查重未决都不累计。
fn note_stability_growth(active: &mut Active, progress_ms: i64, bytes: u64, now_ms: i64) -> bool {
    let effective_ms = match active.boundary.as_ref() {
        Some(tracker) => tracker.effective_new_ms(progress_ms),
        None => progress_ms.max(0),
    };
    let effective_ms = effective_ms
        .saturating_sub(active.promotion_baseline_ms)
        .max(0);
    let last_bytes = active.stable_bytes.max(active.media_baseline_bytes);
    if effective_ms <= active.stable_progress_ms || bytes <= last_bytes {
        return false;
    }
    active.stable_progress_ms = effective_ms;
    active.stable_bytes = bytes;
    if !active
        .retry
        .note_new_growth_with_progress(now_ms, effective_ms)
    {
        return false;
    }
    tracing::info!(platform=%active.platform, seq=active.process_seq, restarts=active.restarts,
        eof_retries=active.eof_retries, effective_ms, "连续 60 秒有效新增，重置续录与正常退出复核次数");
    active.restarts = 0;
    active.eof_retries = 0;
    true
}

/// 记录一次四平台进程尝试的脱敏诊断（271 §6.1）：关联媒体层 diagnostic_id，
/// 只保存平台、重建/出口类别、退出/时长/有效新增、边界判定与脱敏降级原因，
/// 不含 URL、房号、标题、Cookie 或代理地址。
fn record_active_diagnostic(
    active: &mut Active,
    status: Option<&std::process::ExitStatus>,
    stop_reason: Option<&str>,
) {
    if active.diagnostic_recorded || !crate::platform::is_registered(&active.platform) {
        return;
    }
    let progress = active.progress.snapshot();
    let (boundary_phase, effective_new_ms, degrade_reason, boundary_ms, boundary_queue_ms) =
        match active.boundary.as_ref() {
            Some(tracker) => (
                tracker.phase_code(),
                if active.process_media {
                    tracker.effective_new_ms(progress.elapsed_ms)
                } else {
                    0
                },
                tracker.degrade_reason(),
                tracker.last_inspect_ms(),
                tracker.last_inspect_queue_ms(),
            ),
            None => (
                "none",
                if active.process_media {
                    progress.elapsed_ms.max(0)
                } else {
                    0
                },
                None,
                None,
                None,
            ),
        };
    let runtime = active.started.elapsed();
    let runtime_ms = runtime.as_millis().min(i64::MAX as u128) as i64;
    let outcome = if let Some(reason) = stop_reason {
        match reason {
            "network_wait_timeout" | "proxy_repair_timeout" => "wait_timeout",
            "disk_lost" | "disk_full" | "stalled" | "stopped" | "quality_upgrade" => reason,
            other => other,
        }
    } else if let Some(status) = status {
        if !status.success() {
            "nonzero_exit"
        } else if boundary_phase == "duplicate_only" {
            "duplicate_only"
        } else if runtime < EARLY_EXIT {
            "early_exit"
        } else {
            "clean_eof"
        }
    } else {
        "unknown"
    };
    let rebuild = match active.process_budget {
        None => "initial",
        Some(RespawnBudget::Restart) => "restart",
        Some(RespawnBudget::Upgrade) => "upgrade",
        Some(RespawnBudget::Resume) => "resume",
    };
    let (transport, egress) = active
        .media_input
        .as_ref()
        .map_or(("none", "none"), |input| input.diagnostic_route());
    let media_seq = active
        .media_input
        .as_ref()
        .and_then(|input| input.diagnostic_id());
    let block_code = active
        .media_input
        .as_ref()
        .and_then(|input| input.failure())
        .map(static_proxy_code);
    let diagnostic = boundary::ProcessDiagnostic::from_fields(boundary::DiagnosticFields {
        seq: active.process_seq.max(1),
        media_seq,
        platform: active.platform.as_str(),
        rebuild,
        egress,
        cdn_label: active.process_line(),
        codec: active.codec.map_or("unknown", |codec| codec.as_str()),
        format: active.format.as_str(),
        start_part: active.first_part,
        exit_code: status.and_then(|status| status.code()),
        exit_ok: status.is_some_and(|status| status.success()),
        runtime_ms,
        effective_new_ms,
        boundary: boundary_phase,
        boundary_ms,
        boundary_queue_ms,
        degrade_reason,
        outcome,
        terminal_reason: stop_reason,
        restarts: active.restarts,
        eof_retries: active.eof_retries,
        block_code,
    });
    let (growths, span_ms) = active.retry.growth_stats();
    tracing::info!(
        growths,span_ms,
        platform = %diagnostic.platform,
        seq = diagnostic.seq,
        qn = active.pending_respawn.as_ref().map_or(active.qn, |pending| pending.actual_qn),
        codec = %diagnostic.codec,
        format = %diagnostic.format,
        rebuild = %diagnostic.rebuild,
        egress = %diagnostic.egress,
        restarts = diagnostic.restarts,
        eof_retries = diagnostic.eof_retries,
        block_code = diagnostic.block_code.as_deref().unwrap_or("-"),
        transport,
        media_seq = diagnostic.media_seq.unwrap_or(0),
        cdn = %diagnostic.cdn,
        boundary = %diagnostic.boundary,
        boundary_ms = diagnostic.boundary_ms.unwrap_or(-1),
        boundary_queue_ms = diagnostic.boundary_queue_ms.unwrap_or(-1),
        degrade_reason = diagnostic.degrade_reason.as_deref().unwrap_or("-"),
        outcome = %diagnostic.outcome,
        exit_code = diagnostic.exit_code.unwrap_or(-1),
        runtime_ms = diagnostic.runtime_ms,
        effective_new_ms = diagnostic.effective_new_ms,
        "录制进程诊断"
    );
    #[cfg(test)]
    active.process_diagnostics.push(diagnostic);
    active.diagnostic_recorded = true;
}

/// 平台房间状态与开场时间判定（§7.2）：缺可靠时间时同房仍在播按缺标识规则续录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SceneVerdict {
    Same,
    Offline,
    NewScene,
}

fn normalize_unix_seconds(value: i64) -> i64 {
    if value >= 100_000_000_000 || value <= -100_000_000_000 {
        value / 1000
    } else {
        value
    }
}

fn usable_start_seconds(value: i64) -> Option<i64> {
    if value <= 0 {
        return None;
    }
    let seconds = normalize_unix_seconds(value);
    (seconds > 0).then_some(seconds)
}

/// 只在来源明确可比时据开播时间判新场：抖音仅双方都是可靠 start_time 才比较，
/// create_time 与来源不明的历史记录按缺失处理；零/负时间对任何平台都视为不可用。
fn scene_verdict(
    platform: &str,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    info: &crate::platform::RoomInfo,
) -> SceneVerdict {
    match crate::scene::verdict(platform, live_started_at, live_started_source, info) {
        crate::scene::SceneVerdict::Same | crate::scene::SceneVerdict::Stale => SceneVerdict::Same,
        crate::scene::SceneVerdict::Offline => SceneVerdict::Offline,
        crate::scene::SceneVerdict::NewScene => SceneVerdict::NewScene,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SceneCheck {
    Same,
    Offline(crate::monitor::evidence::Verdict),
    NewScene,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfflineSettlement {
    Confirmed,
    Growing,
    Deferred,
    Superseded,
}

/// 离线复核完整结论：新场必须单独保留，不能被布尔复核吞掉。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfflineRecheck {
    Confirmed,
    NewScene,
    Same,
    Unconfirmed,
}

fn offline_recheck_finalize(
    outcome: OfflineRecheck,
    status: std::process::ExitStatus,
    stop_reason: Option<String>,
) -> WatchStep {
    match outcome {
        OfflineRecheck::Confirmed => WatchStep::Finalize {
            status,
            reason: resolve_offline_stop_reason(stop_reason, true),
            confirmed: true,
        },
        OfflineRecheck::NewScene => WatchStep::Finalize {
            status,
            reason: resolve_offline_stop_reason(stop_reason, true),
            confirmed: true,
        },
        OfflineRecheck::Same | OfflineRecheck::Unconfirmed => WatchStep::Finalize {
            status,
            reason: resolve_offline_stop_reason(stop_reason, false),
            confirmed: false,
        },
    }
}

/// 一次成功取流并准备好的媒体输入：MediaInput 必须活到进程退出以维持受控下载租约。
struct AcquiredMedia {
    prefs: StreamPrefs,
    preferred_line: Option<String>,
    candidates: crate::broker::MediaCandidateRun,
    routed: crate::broker::RoutedPlan,
    candidate: StreamCandidate,
    group_name: String,
    media: crate::proxy::media::MediaInput,
}

enum AcquireOutcome {
    Ready(Box<AcquiredMedia>),
    Blocked {
        kind: WaitKind,
        code: &'static str,
        message: String,
    },
    Transient {
        code: &'static str,
        message: String,
    },
    /// 平台在播响应明确没有播放地址且无拒绝：仅新场首次逻辑开录可据此短补试一次。
    StreamNotReady {
        message: String,
    },
    Failed(AppError),
}

/// 以实际返回方案为准。恢复已在 broker 内重放成功时，不重复发起整轮开录取流。
pub(crate) fn launch_generation(
    started: u64,
    routed: Option<&crate::broker::RoutedPlan>,
    current: u64,
) -> Option<u64> {
    let generation = routed.map_or(started, |plan| plan.credential_generation());
    (generation == current).then_some(generation)
}

fn blocked_outcome(blocked: &crate::proxy::Blocked) -> AcquireOutcome {
    let code = static_proxy_code(&blocked.code);
    match proxy_code_class(&blocked.code) {
        CodeClass::Network => AcquireOutcome::Blocked {
            kind: WaitKind::Network,
            code,
            message: blocked.to_string(),
        },
        CodeClass::Repair => AcquireOutcome::Blocked {
            kind: WaitKind::Repair,
            code,
            message: blocked.to_string(),
        },
        CodeClass::Transient => AcquireOutcome::Transient {
            code,
            message: blocked.to_string(),
        },
        CodeClass::Ordinary => AcquireOutcome::Failed(AppError::Platform {
            code,
            message: blocked.to_string(),
        }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryLimit {
    Consecutive,
    Eof,
    Rolling,
}

impl RetryLimit {
    fn saved_message(self, auto_in_ms: Option<i64>) -> String {
        match self {
            Self::Consecutive => "连续续录次数已用尽，已保存录到的内容。".into(),
            Self::Eof => "多次复核仍无法确认下播，已保存录到的内容。".into(),
            Self::Rolling => {
                let saved = "直播连接频繁中断，已保存录到的内容。";
                match auto_in_ms.filter(|ms| *ms > 0) {
                    Some(ms) => format!(
                        "{saved}约 {} 分钟后可再次尝试自动录制。",
                        (ms + 59_999) / 60_000
                    ),
                    None => saved.into(),
                }
            }
        }
    }
}

struct Active {
    delivery: source_delivery::Links,
    continuity: continuity_report::ContinuityState,
    restore: restoration::Restoration,
    /// 主动接管前已缓存的进度，不能计入接管后的稳定观察。
    promotion_baseline_ms: i64,
    quality_ranks: Vec<omnirec_ipc::QualityInfo>,
    pending_settings: Option<(StreamPrefs, Option<String>, Vec<omnirec_ipc::QualityInfo>)>,
    /// 斗鱼线路按取流返回的 CDN 标识跟踪，显示名不参与降权。
    process_cdn: Option<String>,
    /// 仅描述本次中断。最终以手停、磁盘、收尾等实际结果为准。
    retry_limit: Option<RetryLimit>,
    recording: RecordingInfo,
    /// 等待或重连窗口允许没有运行中的进程。
    child: Option<Child>,
    #[cfg(windows)]
    stop: WindowsRecordingStop,
    /// Unix 没有 Windows 的 `q\n` 控制台通道；发出 SIGINT 后给 FFmpeg
    /// 4 秒写完尾帧，超时由 poll_exit 强杀，不能无限等 60 秒看门狗。
    #[cfg(not(windows))]
    stop_deadline: Option<Instant>,
    /// 用户主动停止 / 平台下播时写入，用于收尾判定
    stop_reason: Option<String>,
    started: Instant,
    /// 通知里要显示的主播名，收尾时从内存取，避免再查一次库
    host_name: String,
    /// 本场录制的弹幕写入器（与视频同名 .jsonl）
    danmaku: Option<Arc<RecordWriter>>,
    chat_create_failed: bool,
    /// 已续录的次数，达到 MAX_RESTARTS 后不再重开
    restarts: u32,
    /// 本场直播的开播时间（平台口径）：用来区分「同一场」与「新一场」
    live_started_at: Option<i64>,
    /// 开播时间来源（仅抖音可靠 start_time 标记可用于同场判定；历史未知为 None）。
    live_started_source: Option<&'static str>,
    /// 已落盘字节数与最后一次增长的时刻，用来发现「连着但不给数据」
    last_bytes: u64,
    /// 停录交叉验证专用增长基线：与 watcher 的 last_bytes 分离，避免并发采样互相吃掉新字节。
    flow_bytes: u64,
    last_growth: Instant,
    /// 假死重启次数；只要文件重新增长就清零
    stalls: u32,
    /// 「平台仍显示在播」的干净 EOF 复核次数（R1）
    eof_retries: u32,
    /// 当前实际画质档位；续录拿到不同档位时随之更新
    qn: u32,
    /// 本场目标档位：默认原画；Cookie 恢复后升级也以它为准
    target_qn: u32,
    /// 续录/升级请求锚点：始终等于 target_qn
    plan_qn: u32,
    /// 画质升级正在进行：watcher 必须跳过主动停进程的退出事件
    upgrading: bool,
    /// 本场成功升级的次数（不计入 restarts 上限）
    upgrades: u32,
    /// 本场各时段的实际画质；只在档位变化时追加
    quality_history: Vec<QualitySegment>,
    line: Option<String>,
    /// 本场开录时的编码/源流格式偏好：续录必须与首段保持一致，
    /// 否则同一场录像会混入不同编码/封装的分片。
    prefs: StreamPrefs,
    /// 首段实际拿到的编码与源流格式：续录优先选同一种，避免同一场
    /// 的分片从 H.264 切成 H.265 后 mp4 合并/播放异常。
    codec: Option<Codec>,
    format: StreamFormat,
    /// 本场开录时的分割策略与标题快照；标题变化只在收尾时切片段。
    split: SplitPolicy,
    title: String,
    title_changes: Vec<i64>,
    title_checked: Instant,
    title_review: Option<title_review::Review>,
    /// ffmpeg 最近几十行 stderr：默认只进 debug，异常收尾时把尾部打进 WARN。
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// 开录时快照的后处理配置：中途改设置只影响新会话。
    post: crate::post::PostConfig,
    /// 开录时快照：正常收尾后是否自动导出同名 ASS。
    auto_ass: bool,
    /// 单房间通知覆盖，开录时解析成最终布尔值。
    notify_live: bool,
    notify_error: bool,
    /// 本场有效媒体时间轴与 FFmpeg 进度句柄（封口时消费）。
    timeline: timeline::Timeline,
    progress: timeline::Progress,
    /// 本场首个 ffmpeg 进程的起始分片号（续录时随进程更新）。
    first_part: u32,
    /// 旧进程退出释放租约后仍需保留，避免重连把不同账号的媒体追加到同一文件。
    soop_identity: Option<u64>,
    soop_broadcast: Option<String>,
    /// 受控下载租约：必须保留到对应进程退出，退出后立即释放。
    media_input: Option<crate::proxy::media::MediaInput>,
    /// 房间平台，用于等待通知与代理版本查询。
    platform: String,
    /// 弹幕写入起点（Unix 毫秒），供 timeline 对齐弹幕时间。
    writer_start_ms: i64,
    /// 当前进程启动前已落盘字节数：判断本次进程有没有真实增长。
    media_baseline_bytes: u64,
    /// 当前进程已确认写出有效音视频。
    process_media: bool,
    /// 当前进程稳定判定上次计入的有效媒体进度（毫秒，重叠前缀已扣除）。
    stable_progress_ms: i64,
    /// 当前进程稳定判定上次计入的落盘字节数（从本次启动字节基线起）。
    stable_bytes: u64,
    /// 本场会话曾经确认写出有效音视频（只有此时才允许进入 5 分钟等待）。
    confirmed_media: bool,
    /// 最近一次有效写入之后已经记录过中断缺口。
    gap_open: bool,
    /// 已写入媒体后因代理阻断进入的等待窗口。
    wait: Option<WaitWindow>,
    /// 虎牙同场进程重建的边界判定状态（仅已有媒体后的同文件续录存在）。
    boundary: Option<boundary::Tracker>,
    /// 当前边界 tracker 对应的新片与旧尾快照，供实时未确定后的封口复核。
    boundary_seam: Option<BoundarySeam>,
    /// 已被后续重建替换、但仍待分片封口后复核的实时未确定接缝。
    pending_boundary_rechecks: Vec<BoundarySeam>,
    #[cfg(test)]
    boundary_recheck_override: VecDeque<(u32, Result<overlap::Decision, &'static str>)>,
    /// 仅在等待期间试启动时设置，截止前有效写入或确认整段重复后解除。
    waiting_trial: Option<u32>,
    /// 兼容续录/升级待提交的新画质与线路：首次有效新增后提交一次。
    pending_respawn: Option<PendingRespawnChange>,
    /// 新进程安装后尚未确认写入的候选编码/格式；确认有效媒体后更新实际值。
    pending_media: Option<(Option<Codec>, StreamFormat)>,
    /// 已按失败组合记账的（会话 ID，进程序号），同一进程退出只记一次。
    line_exit_noted: Option<(String, u32)>,
    /// 本场已确认的重叠裁剪决定，用于时间轴及合并清单。
    cuts: Vec<overlap::Cut>,
    /// 本场已确认纯重复、合并时应跳过的分片号。
    duplicate_parts: Vec<u32>,
    #[cfg(test)]
    process_diagnostics: Vec<boundary::ProcessDiagnostic>,
    /// 本场进程尝试序号，从 1 开始。
    process_seq: u32,
    /// 实际分辨率探测代数：切流或重连安装新进程时递增，屏蔽旧进程的晚到探测结果。
    media_probe_gen: u64,
    /// 在启动时锁定重建类别，等待解除和后续升级不能改写本进程的来源。
    process_budget: Option<RespawnBudget>,
    /// 当前子进程是否已记录退出诊断，避免重复收尾重复记账。
    diagnostic_recorded: bool,
    /// 虎牙会话内的重试/选线短期状态（其他平台不参与，始终保持默认）。
    retry: huya_retry::SessionRetry,
    /// 最近一次正式接管时保存的仅内存备线资格摘要（不含真实地址或凭据）。
    backup_summary: Option<early_retry::BackupSummary>,
}

/// 新建会话/试启动成功时组装 Active 的参数集合，避免多处重复字段初始化。
struct ActiveAssemble {
    quality_ranks: Vec<omnirec_ipc::QualityInfo>,
    cdn: Option<String>,
    recording: RecordingInfo,
    child: Child,
    stop_reason: Option<String>,
    started: Instant,
    host_name: String,
    danmaku: Option<Arc<RecordWriter>>,
    chat_create_failed: bool,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    qn: u32,
    target_qn: u32,
    plan_qn: u32,
    quality_history: Vec<QualitySegment>,
    line: Option<String>,
    prefs: StreamPrefs,
    codec: Option<Codec>,
    format: StreamFormat,
    split: SplitPolicy,
    title: String,
    title_changes: Vec<i64>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    post: crate::post::PostConfig,
    auto_ass: bool,
    notify_live: bool,
    notify_error: bool,
    platform: String,
    timeline: timeline::Timeline,
    progress: timeline::Progress,
    first_part: u32,
    media_input: Option<crate::proxy::media::MediaInput>,
    writer_start_ms: i64,
    media_baseline_bytes: u64,
    process_media: bool,
    confirmed_media: bool,
    gap_open: bool,
    wait: Option<WaitWindow>,
    egress_key: u64,
    backup_summary: Option<early_retry::BackupSummary>,
}

impl Active {
    fn live_probe_target(&self) -> media_probe::LiveProbeTarget {
        media_probe::LiveProbeTarget {
            room_id: self.recording.room_id.clone(),
            session_id: self.recording.session_id.clone(),
            process_seq: self.process_seq,
            probe_gen: self.media_probe_gen,
            file_path: PathBuf::from(&self.recording.file_path),
            first_part: self.first_part,
        }
    }
}

impl ActiveAssemble {
    fn into_active(mut self) -> Active {
        self.prefs.save_preferences(&mut self.recording);
        let now = Instant::now();
        let mut timeline = self.timeline;
        timeline.set_session(&self.recording.session_id);
        let continuity =
            continuity_report::ContinuityState::for_session(&self.recording.session_id);
        let mut active = Active {
            delivery: Default::default(),
            continuity,
            restore: Default::default(),
            promotion_baseline_ms: 0,
            quality_ranks: self.quality_ranks,
            pending_settings: None,
            recording: self.recording,
            child: Some(self.child),
            #[cfg(windows)]
            stop: WindowsRecordingStop::default(),
            #[cfg(not(windows))]
            stop_deadline: None,
            stop_reason: self.stop_reason,
            started: self.started,
            host_name: self.host_name,
            danmaku: self.danmaku,
            chat_create_failed: self.chat_create_failed,
            process_cdn: self.cdn,
            retry_limit: None,
            restarts: 0,
            live_started_at: self.live_started_at,
            live_started_source: self.live_started_source,
            last_bytes: self.media_baseline_bytes,
            flow_bytes: self.media_baseline_bytes,
            last_growth: now,
            stalls: 0,
            eof_retries: 0,
            qn: self.qn,
            target_qn: self.target_qn,
            plan_qn: self.plan_qn,
            upgrading: false,
            upgrades: 0,
            quality_history: self.quality_history,
            line: self.line,
            prefs: self.prefs,
            codec: self.codec,
            format: self.format,
            split: self.split,
            title: self.title,
            title_changes: self.title_changes,
            title_checked: now,
            title_review: None,
            stderr_tail: self.stderr_tail,
            post: self.post,
            auto_ass: self.auto_ass,
            notify_live: self.notify_live,
            notify_error: self.notify_error,
            timeline,
            progress: self.progress,
            first_part: self.first_part,
            soop_identity: self.media_input.as_ref().and_then(|m| m.soop_identity()),
            soop_broadcast: self
                .media_input
                .as_ref()
                .and_then(|m| m.soop_broadcast())
                .map(str::to_owned),
            media_input: self.media_input,
            platform: self.platform,
            writer_start_ms: self.writer_start_ms,
            media_baseline_bytes: self.media_baseline_bytes,
            process_media: self.process_media,
            stable_progress_ms: 0,
            stable_bytes: self.media_baseline_bytes,
            confirmed_media: self.confirmed_media,
            gap_open: self.gap_open,
            wait: self.wait,
            boundary: None,
            boundary_seam: None,
            pending_boundary_rechecks: Vec::new(),
            #[cfg(test)]
            boundary_recheck_override: VecDeque::new(),
            waiting_trial: None,
            pending_respawn: None,
            pending_media: None,
            line_exit_noted: None,
            cuts: Vec::new(),
            duplicate_parts: Vec::new(),
            #[cfg(test)]
            process_diagnostics: Vec::new(),
            process_seq: 1,
            media_probe_gen: 0,
            process_budget: None,
            diagnostic_recorded: false,
            retry: huya_retry::SessionRetry::new(self.egress_key),
            backup_summary: self.backup_summary,
        };
        if active.process_media {
            restoration::on_media(&mut active, now);
        }
        active
    }
}

// CREATE_NO_WINDOW children cannot receive a console Ctrl+C. FFmpeg accepts q on
// its own private stdin and closes the current MPEG-TS packet/segment before exit.
#[cfg(windows)]
#[derive(Default)]
struct WindowsRecordingStop {
    deadline: Option<Instant>,
}

#[cfg(windows)]
impl WindowsRecordingStop {
    fn request(&mut self, child: &mut Child) -> Instant {
        if let Some(deadline) = self.deadline {
            return deadline;
        }
        let deadline = Instant::now() + RECORD_STOP_TIMEOUT;
        self.deadline = Some(deadline);
        if let Some(mut input) = child.stdin.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                if let Err(err) = input.write_all(b"q\n").await {
                    tracing::debug!(%err, "发送录制 FFmpeg 停止请求失败");
                }
            });
        }
        deadline
    }

    fn poll(&mut self, child: &mut Child) -> Option<std::process::ExitStatus> {
        let status = child.try_wait().ok().flatten();
        if status.is_none() && self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.deadline = None;
            tracing::warn!("录制 FFmpeg 未及时响应停止请求，强制结束");
            let _ = child.start_kill();
        }
        status
    }
}

/// 优雅停录窗口：Unix 为 SIGINT 后写完尾帧的时间，Windows 为 stdin `q` 的响应窗口；
/// 超时后强制结束并回收子进程，交接确认与删房收尾共用同一上限。
const RECORD_STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// SIGINT 后先给 FFmpeg 正常收尾的时间；仍阻塞时提前关闭这一路受控 HLS 连接，
/// 让剩余窗口用于写完完整尾包，不改变原有 4 秒强杀超时。
#[cfg(not(windows))]
const RECORD_STOP_HLS_CLOSE_AFTER: Duration = Duration::from_secs(1);

/// SIGINT 宽限已过而子进程仍阻塞时，提前关闭当前受控 HLS 会话以促成正常收尾。
#[cfg(not(windows))]
fn close_controlled_hls_before_stop(
    media_input: Option<&crate::proxy::media::MediaInput>,
    deadline: Instant,
    now: Instant,
) {
    if deadline.saturating_duration_since(now)
        > RECORD_STOP_TIMEOUT.saturating_sub(RECORD_STOP_HLS_CLOSE_AFTER)
    {
        return;
    }
    let Some(input) = media_input else {
        return;
    };
    if input.close_controlled_hls_for_stop() {
        tracing::info!("录制 FFmpeg 停止请求后仍阻塞，提前关闭这一路受控 HLS 连接");
    }
}

/// 续录子进程安装成功后刷新增长观察基线：以当前已落盘分片为起点重新计时。
fn apply_respawn_growth_baseline(active: &mut Active, baseline_bytes: u64, now: Instant) {
    active.last_bytes = baseline_bytes;
    active.flow_bytes = baseline_bytes;
    active.last_growth = now;
}

impl Active {
    fn requires_soop_segment(&self, next: Option<u64>) -> bool {
        self.soop_identity != next
    }

    fn soop_identity_expired(&self) -> bool {
        self.soop_identity
            .is_some_and(|id| id != crate::soop_auth::identity())
    }

    /// 当前进程尝试的线路可能还未写出有效媒体。诊断和失败降权必须归给该次尝试，
    /// 界面与历史则继续展示上一段确认过的线路。
    fn process_line(&self) -> &str {
        self.pending_respawn
            .as_ref()
            .map_or(self.recording.line.as_str(), |pending| {
                pending.group_name.as_str()
            })
    }

    /// 旧进程已经结束，未接管的空试片没有自己的 Active。只更新选线记忆，
    /// 不提交画质、线路、进程号，也不再次消耗重建次数。
    fn note_empty_segment(
        &mut self,
        candidate: &StreamCandidate,
        line: &str,
        preferred: Option<&str>,
        egress: u64,
        now_ms: i64,
    ) {
        if self.stop_reason.is_some()
            || self.wait.is_some()
            || self.upgrading
            || self.child.is_some()
        {
            return;
        }
        let id = process_line_id(
            &self.platform,
            line,
            candidate.attrs.get("cdn").map(String::as_str),
        );
        let manual = preferred.is_some_and(|value| value == line || value == id);
        self.retry.begin_connection(egress);
        self.retry.note_selection_exit(
            &id,
            candidate_qn(candidate),
            candidate.codec,
            candidate.format,
            manual,
            now_ms,
        );
    }

    /// 提交一次普通线路失败记录：同一进程只记一次，且排除用户/等待/升级/受限/代理异常。
    fn record_line_exit_attempt(&mut self, attempt: &LineExitAttempt, now_ms: i64) -> bool {
        if !crate::platform::is_registered(&self.platform) {
            return false;
        }
        if self.recording.session_id != attempt.session_id
            || self.process_seq != attempt.process_seq
        {
            return false;
        }
        if self.line_exit_noted.as_ref().is_some_and(|(session, seq)| {
            session == &attempt.session_id && *seq == attempt.process_seq
        }) {
            return false;
        }
        if self.soop_identity_expired()
            || self.stop_reason.is_some()
            || self.wait.is_some()
            || self.upgrading
        {
            return false;
        }
        // 平台明确拒绝（HTTP 401/403/412/429）属于源站/路由限制，不是线路质量差。
        // 与 note_recording_denial 保持同一判定口径：受控下载只看真实上游，直连看 FFmpeg 明确错误行。
        let rejected = match self.media_input.as_ref() {
            Some(input) if input.diagnostic_route().0 == "controlled" => {
                input.huya_rejection().is_some()
            }
            _ => self.stderr_tail.lock().ok().is_some_and(|lines| {
                lines
                    .iter()
                    .rev()
                    .any(|line| direct_http_rejection(line).is_some())
            }),
        };
        if rejected {
            return false;
        }
        // 代理阻断/临时代理换线走各自流程，不能记成线路不稳。
        if let Some(code) = self.media_input.as_ref().and_then(|input| input.failure()) {
            if code == "media_busy"
                || wait_kind_for_code(code).is_some()
                || proxy_code_class(code) == CodeClass::Transient
            {
                return false;
            }
        }
        self.retry.note_selection_exit(
            &attempt.line_id,
            attempt.qn,
            attempt.codec,
            attempt.format,
            attempt.manual,
            now_ms,
        );
        self.line_exit_noted = Some((attempt.session_id.clone(), attempt.process_seq));
        true
    }

    fn request_stop(&mut self) {
        #[cfg(windows)]
        {
            if let Some(child) = self.child.as_mut() {
                self.stop.request(child);
            }
        }
        #[cfg(not(windows))]
        {
            if self.stop_deadline.is_none() {
                if let Some(child) = self.child.as_mut() {
                    self.stop_deadline = Some(Instant::now() + RECORD_STOP_TIMEOUT);
                    crate::process::send_graceful(child);
                }
            }
        }
    }

    /// 轮询当前子进程；等待阶段没有子进程时返回 None（调用方先看 has_child）。
    fn poll_child(&mut self) -> Option<std::process::ExitStatus> {
        let child = self.child.as_mut()?;
        #[cfg(windows)]
        {
            self.stop.poll(child)
        }
        #[cfg(not(windows))]
        {
            let now = Instant::now();
            let status = child.try_wait().ok().flatten();
            if status.is_none() {
                if let Some(deadline) = self.stop_deadline {
                    if now >= deadline {
                        self.stop_deadline = None;
                        tracing::warn!("录制 FFmpeg 未及时响应停止请求，强制结束");
                        let _ = child.start_kill();
                    } else {
                        close_controlled_hls_before_stop(self.media_input.as_ref(), deadline, now);
                    }
                }
            }
            status
        }
    }

    fn set_recording_phase(&mut self) {
        self.recording.phase = "recording".to_string();
        self.recording.waiting_reason = None;
        self.recording.waiting_since_ms = None;
        self.recording.deadline_ms = None;
    }

    fn set_waiting_phase(&mut self) {
        let Some(wait) = self.wait.as_ref() else {
            return;
        };
        self.recording.phase = wait.kind.phase().to_string();
        self.recording.waiting_reason = Some(wait.code.clone());
        self.recording.waiting_since_ms = Some(wait.since_ms);
        self.recording.deadline_ms = Some(wait.deadline_ms);
    }

    fn set_reconnecting_phase(&mut self) {
        self.recording.phase = "reconnecting".to_string();
    }
}

fn push_boundary_seam(seams: &mut Vec<BoundarySeam>, seam: BoundarySeam) {
    if !seams
        .iter()
        .any(|existing| existing.new_part == seam.new_part)
    {
        seams.push(seam);
    }
}

fn current_unverified_seam(active: &Active) -> Option<BoundarySeam> {
    let tracker = active.boundary.as_ref()?;
    let seam = active.boundary_seam.as_ref()?;
    let phase = tracker.phase_code();
    if !matches!(phase, "pending" | "duplicate_seen" | "unverified") {
        return None;
    }
    let mut entry = seam.clone();
    entry.reason = match phase {
        "unverified" => tracker.degrade_reason().or(Some("unknown")),
        "pending" => Some("pending"),
        "duplicate_seen" => Some("duplicate_seen"),
        _ => None,
    };
    Some(entry)
}

/// 新进程接管前保存上一进程尚未确定的接缝，避免被新的 Tracker 覆盖后丢失。
fn archive_unverified_boundary(active: &mut Active) {
    let Some(seam) = current_unverified_seam(active) else {
        return;
    };
    push_boundary_seam(&mut active.pending_boundary_rechecks, seam);
}

fn pending_boundary_seams(active: &Active) -> Vec<BoundarySeam> {
    let mut seams = active.pending_boundary_rechecks.clone();
    if let Some(seam) = current_unverified_seam(active) {
        push_boundary_seam(&mut seams, seam);
    }
    seams.sort_by_key(|seam| seam.new_part);
    seams.dedup_by_key(|seam| seam.new_part);
    seams
}

/// 将封口复核结论只读落到内存：Partial 必须先通过接缝绑定与既有时间轴一致性校验。
fn apply_boundary_recheck_decision(
    active: &mut Active,
    seam: &BoundarySeam,
    decision: overlap::Decision,
) -> SeamRecheckOutcome {
    match decision {
        overlap::Decision::Fresh => SeamRecheckOutcome::Fresh,
        overlap::Decision::Partial(cut) => {
            if cut.new_part != seam.new_part
                || !seam.old_parts.contains(&cut.old_part)
                || cut.old_part >= cut.new_part
                || cut.overlap_ms < 0
            {
                return SeamRecheckOutcome::Unconfirmed("cut_mismatch");
            }
            if active.duplicate_parts.contains(&cut.new_part)
                || active.duplicate_parts.contains(&cut.old_part)
            {
                return SeamRecheckOutcome::Unconfirmed("decision_conflict");
            }
            if let Some(existing) = active
                .cuts
                .iter()
                .find(|existing| existing.new_part == cut.new_part)
            {
                if existing != &cut {
                    return SeamRecheckOutcome::Unconfirmed("decision_conflict");
                }
            }
            match active.timeline.apply_late_cut(&cut) {
                Ok(()) => {
                    if !active.cuts.contains(&cut) {
                        active.cuts.push(cut.clone());
                        active
                            .cuts
                            .sort_by_key(|item| (item.new_part, item.old_part));
                    }
                    active.recording.media_duration_ms = Some(active.timeline.duration_ms());
                    SeamRecheckOutcome::Cut(cut)
                }
                Err(reason) => SeamRecheckOutcome::Unconfirmed(reason),
            }
        }
        overlap::Decision::Duplicate => SeamRecheckOutcome::Unconfirmed("duplicate_preserved"),
        overlap::Decision::Pending => SeamRecheckOutcome::Unconfirmed("pending"),
        overlap::Decision::Unknown => SeamRecheckOutcome::Unconfirmed("unknown"),
    }
}

/// 对实时未确定的续录接缝在分片封口完整后有界复核：只用已落盘原始分片重新判定，
/// 确认重叠才应用既有安全裁剪；失败/超时/结果冲突保留原片并提示可能重复。
#[cfg(test)]
async fn recheck_unverified_boundaries(
    active: &mut Active,
    source: &Path,
) -> BoundaryRecheckReport {
    recheck_unverified_boundaries_classified(active, source)
        .await
        .0
}

async fn recheck_unverified_boundaries_classified(
    active: &mut Active,
    source: &Path,
) -> (BoundaryRecheckReport, crate::db::RetainedCounts) {
    let seams = pending_boundary_seams(active);
    if seams.is_empty() {
        return (
            BoundaryRecheckReport::default(),
            crate::db::RetainedCounts::default(),
        );
    }
    let deadline = tokio::time::Instant::now() + BOUNDARY_RECHECK_BUDGET;
    let mut report = BoundaryRecheckReport::default();
    let mut retained = crate::db::RetainedCounts::default();
    for (index, seam) in seams.iter().enumerate() {
        if index >= MAX_BOUNDARY_RECHECKS {
            report.unresolved += 1;
            retained.add_overlap(1);
            tracing::warn!(
                new_part = seam.new_part,
                reason = "recheck_limit",
                "封口后续录接缝超过复核上限，保留原片并提示可能重复"
            );
            continue;
        }
        #[cfg(test)]
        let injected = {
            let position = active
                .boundary_recheck_override
                .iter()
                .position(|(part, _)| *part == seam.new_part);
            position.map(|position| {
                active
                    .boundary_recheck_override
                    .remove(position)
                    .expect("测试复核注入位置有效")
                    .1
            })
        };
        #[cfg(not(test))]
        let injected: Option<Result<overlap::Decision, &'static str>> = None;
        let outcome = if let Some(result) = injected {
            match result {
                Ok(decision) => apply_boundary_recheck_decision(active, seam, decision),
                Err(reason) => SeamRecheckOutcome::Unconfirmed(reason),
            }
        } else if seam.old_parts.is_empty() {
            SeamRecheckOutcome::Unconfirmed("no_comparable_range")
        } else if tokio::time::Instant::now() >= deadline {
            SeamRecheckOutcome::Unconfirmed("recheck_deadline")
        } else {
            match tokio::time::timeout_at(
                deadline,
                overlap::inspect_detailed(source, &seam.old_parts, seam.new_part, true),
            )
            .await
            {
                Ok(inspected) => {
                    if matches!(inspected.decision, overlap::Decision::Unknown) {
                        SeamRecheckOutcome::Unconfirmed(
                            inspected.unknown_reason.unwrap_or("unknown"),
                        )
                    } else {
                        apply_boundary_recheck_decision(active, seam, inspected.decision)
                    }
                }
                Err(_) => SeamRecheckOutcome::Unconfirmed("recheck_timeout"),
            }
        };
        match outcome {
            SeamRecheckOutcome::Fresh => {
                report.resolved += 1;
                tracing::info!(new_part = seam.new_part, "封口复核确认续录接缝无重叠");
            }
            SeamRecheckOutcome::Cut(cut) => {
                report.resolved += 1;
                report.cuts_applied += 1;
                tracing::info!(
                    new_part = seam.new_part,
                    overlap_ms = cut.overlap_ms,
                    "封口复核确认续录重叠并应用安全裁剪"
                );
            }
            SeamRecheckOutcome::Unconfirmed(reason) => {
                report.unresolved += 1;
                match internal_finalize::classify_boundary_unconfirmed(reason) {
                    internal_finalize::BoundaryRetainedKind::Overlap => retained.add_overlap(1),
                    internal_finalize::BoundaryRetainedKind::Cut => retained.add_cut(1),
                    internal_finalize::BoundaryRetainedKind::Unclassified => {
                        retained.add_unclassified(1)
                    }
                }
                tracing::warn!(
                    new_part = seam.new_part,
                    reason,
                    realtime_reason = seam.reason.unwrap_or("unknown"),
                    "封口复核未能确认续录接缝，保留原片并提示可能重复"
                );
            }
        }
    }
    if report.resolved > 0 || report.unresolved > 0 {
        tracing::info!(
            resolved = report.resolved,
            unresolved = report.unresolved,
            cuts_applied = report.cuts_applied,
            "封口续录接缝复核完成"
        );
    }
    (report, retained)
}

/// 录制命名策略：模板 + 两个开关，设置页保存后立即对新录制生效。
#[derive(Debug, Clone)]
pub struct Naming {
    pub template: String,
    pub strip_emoji: bool,
    pub group_dirs: bool,
}

impl Default for Naming {
    fn default() -> Self {
        Self {
            template: crate::filename::DEFAULT_TEMPLATE.into(),
            strip_emoji: false,
            group_dirs: true,
        }
    }
}

/// 上一场自然结束：(结束时刻, 结束时的场次代次, 是否平台确认离线)。
type EndedRecord = (Instant, u64, bool);

#[derive(Default)]
struct RoomStartGate {
    serial: AsyncMutex<()>,
    commit: Arc<AsyncMutex<()>>,
    removed_generation: AtomicU64,
}

/// 采集结束时已经结算好的通知；只在交接成功登记 capture_closed_at 后发出一次。
#[derive(Debug, Clone)]
struct CaptureNotice {
    kind: &'static str,
    detail: Option<String>,
}

/// 一次短交接冻结的旧场资料：后续后台收尾只读它，不再碰房间新状态。
struct CaptureHandoff {
    active: Active,
    stop_reason: Option<String>,
    closed_at: i64,
    final_status: &'static str,
    reason: &'static str,
    error: Option<String>,
    disk_status: crate::disk::DiskStatus,
    owns_capture: bool,
    notice: Option<CaptureNotice>,
}

struct BackgroundFinalizeInfo {
    room_id: String,
}

enum PendingCaptureState {
    /// 旧进程尚未确认退出：保留 Active 与可信现场，后续复核补交，不能放行开录。
    ExitUnconfirmed {
        active: Box<Active>,
        status: std::process::ExitStatus,
        stop_reason: Option<String>,
        confirmed_end: bool,
        owns_capture: bool,
        last_error: String,
        attempts: u32,
    },
    /// 进程已确认退出且弹幕已摘除，但 capture_closed_at 登记暂时失败。
    Database {
        handoff: Box<CaptureHandoff>,
        evidence_path: PathBuf,
        last_error: String,
        attempts: u32,
    },
}

struct PendingCaptureClose {
    state: PendingCaptureState,
}

enum HandoffFailure {
    ExitUnconfirmed {
        active: Box<Active>,
        message: String,
    },
    DbPending {
        pending: Box<PendingCaptureClose>,
        message: String,
    },
}

impl PendingCaptureClose {
    fn exit_unconfirmed(
        active: Active,
        status: std::process::ExitStatus,
        stop_reason: Option<String>,
        confirmed_end: bool,
        owns_capture: bool,
        last_error: String,
    ) -> Self {
        Self {
            state: PendingCaptureState::ExitUnconfirmed {
                active: Box::new(active),
                status,
                stop_reason,
                confirmed_end,
                owns_capture,
                last_error,
                attempts: 1,
            },
        }
    }

    fn session_id(&self) -> &str {
        match &self.state {
            PendingCaptureState::ExitUnconfirmed { active, .. } => &active.recording.session_id,
            PendingCaptureState::Database { handoff, .. } => &handoff.active.recording.session_id,
        }
    }

    fn room_id(&self) -> &str {
        match &self.state {
            PendingCaptureState::ExitUnconfirmed { active, .. } => &active.recording.room_id,
            PendingCaptureState::Database { handoff, .. } => &handoff.active.recording.room_id,
        }
    }

    fn owns_capture(&self) -> bool {
        match &self.state {
            PendingCaptureState::ExitUnconfirmed { owns_capture, .. } => *owns_capture,
            PendingCaptureState::Database { handoff, .. } => handoff.owns_capture,
        }
    }

    fn message(&self) -> String {
        match &self.state {
            PendingCaptureState::ExitUnconfirmed { last_error, .. } => {
                format!("上一场录制进程尚未确认退出，已保留现场等待复核：{last_error}")
            }
            PendingCaptureState::Database { last_error, .. } => handoff_pending_message(last_error),
        }
    }
}

/// 生命周期/退出保护看到的按 session 收尾任务（含尚未生成任务中心 jobs 的等待窗口）。
#[derive(Debug, Clone)]
pub(crate) struct FinalizeSessionInfo {
    pub session_id: String,
    pub room_id: String,
    pub pending: bool,
}

/// 后台收尾结束（含提前返回/取消）时按会话移除登记。
struct BackgroundFinalizeGuard<'a> {
    app: &'a AppHandle,
    recorder: &'a Recorder,
    session_id: String,
}

impl Drop for BackgroundFinalizeGuard<'_> {
    fn drop(&mut self) {
        let removed = self
            .recorder
            .background_finalizes
            .lock()
            .expect("后台收尾表被污染")
            .remove(&self.session_id);
        if let Some(info) = removed {
            self.recorder.broadcast_room(self.app, &info.room_id);
        }
    }
}

fn handoff_pending_message(error: &str) -> String {
    format!("上一场交接登记尚未完成，已保留现场等待重试：{error}")
}

/// 只有 active 仍属于目标会话时才允许摘除；旧回调不能误摘同房新会话。
fn take_active_for_session(
    inner: &mut HashMap<String, Active>,
    room_id: &str,
    session_id: &str,
) -> Option<Active> {
    if inner
        .get(room_id)
        .is_some_and(|active| active.recording.session_id == session_id)
    {
        inner.remove(room_id)
    } else {
        None
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct CaptureCloseEvidence {
    version: u8,
    room_id: String,
    session_id: String,
    closed_at: i64,
    file_path: String,
}

fn capture_close_evidence_path(source: &Path) -> PathBuf {
    source.with_extension("capture-close.json")
}

fn write_capture_close_evidence(path: &Path, handoff: &CaptureHandoff) -> Result<(), String> {
    let body = serde_json::to_string_pretty(&CaptureCloseEvidence {
        version: 1,
        room_id: handoff.active.recording.room_id.clone(),
        session_id: handoff.active.recording.session_id.clone(),
        closed_at: handoff.closed_at,
        file_path: handoff.active.recording.file_path.clone(),
    })
    .map_err(|err| err.to_string())?;
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|err| err.to_string())?;
    tmp.write_all(body.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|err| err.to_string())?;
    tmp.persist(path)
        .map(|_| ())
        .map_err(|err| format!("{}: {}", path.display(), err.error))
}

fn remove_capture_close_evidence(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// 仅重试短暂的数据库错误；其他错误立即返回交给上层留证据。
async fn retry_capture_db_operation<T>(
    label: &str,
    delays_ms: &[u64],
    mut op: impl FnMut() -> Result<T, AppError>,
) -> Result<T, AppError> {
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(err) if matches!(&err, AppError::Db(_)) && attempt < delays_ms.len() => {
                let delay = delays_ms[attempt];
                attempt += 1;
                tracing::warn!(
                    label,
                    attempt,
                    delay_ms = delay,
                    error = %err,
                    "交接登记遇到数据库繁忙，短暂重试"
                );
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 核实并清理录制 PID 标记：已确认退出的子进程 PID 可直接清理；其他 PID 必须
/// 证实不是本场仍在写的 FFmpeg 且已终止。标记损坏或进程不明时保留现场。
async fn verify_capture_pid_marker(
    source_path: &Path,
    known_exited_pid: Option<u32>,
) -> Result<(), String> {
    let marker = pid_file(source_path);
    let path = source_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let raw = match std::fs::read_to_string(&marker) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(format!("无法读取录制进程标记：{err}")),
        };
        let pid = raw
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| "录制进程标记无效，无法确认旧进程已退出".to_string())?;
        if Some(pid) != known_exited_pid && !crate::orphan::stop_if_owned(pid, &path) {
            return Err(format!("录制进程 {pid} 尚未确认退出"));
        }
        remove_pid_file(&path);
        Ok(())
    })
    .await
    .map_err(|err| format!("确认录制进程退出任务失败：{err}"))?
}

/// 一次开录尝试（`starting` 在途期间）已登记/创建过的试录会话。
/// 任务中心据此把同一尝试生成的试录行去重，不影响其他场次/房间。
#[derive(Default)]
struct StartAttempt {
    session_ids: Vec<String>,
}

/// 开录在途尝试与已清理未确认试录会话的登记表。
#[derive(Default)]
struct StartingState {
    attempts: HashMap<String, StartAttempt>,
    /// 已清理但未确认的试录会话：数据库快照可能先于删除读到残留行，有限保留用于隐藏。
    discarded_sessions: VecDeque<String>,
}

impl StartingState {
    const DISCARDED_LIMIT: usize = 128;

    fn insert_room(&mut self, room_id: &str) {
        self.attempts
            .insert(room_id.to_string(), StartAttempt::default());
    }

    fn remove_room(&mut self, room_id: &str) {
        self.attempts.remove(room_id);
    }

    fn claim_session(&mut self, room_id: &str, session_id: &str) {
        let Some(attempt) = self.attempts.get_mut(room_id) else {
            return;
        };
        if !attempt.session_ids.iter().any(|id| id == session_id) {
            attempt.session_ids.push(session_id.to_string());
        }
    }

    fn session_is_claimed(&self, session_id: &str) -> bool {
        self.attempts
            .values()
            .any(|attempt| attempt.session_ids.iter().any(|id| id == session_id))
    }

    fn discard_session(&mut self, session_id: &str) {
        if self.discarded_sessions.iter().any(|id| id == session_id) {
            return;
        }
        self.discarded_sessions.push_back(session_id.to_string());
        while self.discarded_sessions.len() > Self::DISCARDED_LIMIT {
            self.discarded_sessions.pop_front();
        }
    }
}

/// 任务中心一次读取的录制侧快照：开录在途尝试（含会话关联）、已清理试录会话与 active。
#[derive(Clone, Debug, Default)]
pub(crate) struct StartAttemptSnapshot {
    pub room_id: String,
    pub session_ids: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TaskCenterRecordingSnapshot {
    pub recordings: Vec<RecordingInfo>,
    pub starting: Vec<StartAttemptSnapshot>,
    pub discarded_start_sessions: HashSet<String>,
}

pub struct Recorder {
    promotion_history: Mutex<restoration::PromotionHistory>,
    restore_slot: Arc<tokio::sync::Semaphore>,
    restore_queue: Mutex<restoration::RestoreQueue>,
    db: Arc<Db>,
    /// 媒体库根目录：设置页可以改，开录时现取，避免改完要重启。
    media_root: std::sync::RwLock<PathBuf>,
    /// 文件名模板与清洗开关，同样开录时现取。
    naming: std::sync::RwLock<Naming>,
    inner: Mutex<HashMap<String, Active>>,
    title_results: Mutex<HashMap<String, title_review::ResultState>>,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
    /// 最近一次失败原因，展示在监控页行内
    errors: Mutex<HashMap<String, String>>,
    /// 最近一次「检测失败」的文案：同一句失败只告警/推事件一次，
    /// 平台一直挂着坏房间时不该每拍都刷前端（F1）。
    /// 与 errors 分开记：开录失败（例如磁盘不足）也写 errors，
    /// 成功检测不能顺手把它清掉，否则那条告警会重新变成每拍一条（C7）。
    detect_errors: Mutex<HashMap<String, String>>,
    /// 每房间一把开录锁：监控循环、添加房间、手动开录可能同时触发 start，
    /// 只有先拿到锁的那次能真正拉起 ffmpeg，其余走到里面会发现已有进程直接返回。
    start_locks: Mutex<HashMap<String, Arc<RoomStartGate>>>,
    /// 手停绑定当前已确认的场次，首场代次 0 同样有效。
    suppressed: Mutex<HashMap<String, u64>>,
    /// 平台确认离线后才停录的房间（A8）：这类收尾是「确认下播」，
    /// 不该再挡 10 分钟自动开录。
    offline_stops: Mutex<HashSet<String>>,
    /// 上一场自然结束：房间 →（结束时刻, 结束时的场次代次, 是否平台确认离线）。
    /// 平台下播状态滞后时先别再开一条秒退的会话（S2）。
    /// 用单调时钟：改系统时间不该让静默窗口提前结束或永不结束（R4）。
    ended: Mutex<HashMap<String, EndedRecord>>,
    /// 这一场是不是真的看到过「平台离线」。用来区分「下播后又报在播」是同一场
    /// 的延迟还是新一场（H7）：斗鱼不提供开播时间，只能靠这个信号。
    offline_seen: Mutex<HashSet<String>>,
    /// 连续「非正常收尾」的次数与最后一次时刻（R6/R7）。
    /// 源不可用时监控每轮都会重开，这里攒够 3 次就进长冷却。
    hard_failures: Mutex<HashMap<String, (u32, Instant)>>,
    /// 连续「开录请求本身失败」的次数与最后一次时刻（G5）。
    /// 和 hard_failures 分开：那条是「录到一半断了」，这条是「根本没录起来」。
    start_failures: Mutex<HashMap<String, (u32, Instant)>>,
    /// 每房间升级单飞锁：同一房间的凭据变更与续录可能同时触发探测。
    upgrade_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// 正在开录的房间：停录请求要能看见「ffmpeg 已经在起、但还没进 active」的这段窗口（C5）。
    /// 同时记录本次尝试关联的试录会话，供任务中心按尝试去重。
    starting: Mutex<StartingState>,
    /// 每房自动开录取消代次：关闭自动录制、换场或离线冻结只递增代次，
    /// 让尚未接管的自动开录失效，重新开启也不会让旧请求复活。
    start_epochs: Mutex<HashMap<String, u64>>,
    /// 开录在途时收到的停录请求：房间 → 原因。等 start 把会话挂进 active 再消费。
    pending_stop: Mutex<HashMap<String, String>>,
    /// 正在短交接的房间：从摘除 active 到登记 capture_closed_at 并释放开录许可为止。
    finalizing: Mutex<HashSet<String>>,
    /// 已安全交接、后台按 session 跟踪的收尾任务（退出保护与防休眠覆盖合并/转码/等待锁）。
    background_finalizes: Mutex<HashMap<String, BackgroundFinalizeInfo>>,
    /// 交接登记暂时失败（数据库繁忙或旧进程未确认退出）的现场，按 session 保留证据待复核。
    pending_capture_closes: Mutex<HashMap<String, PendingCaptureClose>>,
    /// 295 主动试录待接管交接消息：按房间由原 watcher 在循环头串行处理。
    quality_handoffs: Mutex<HashMap<String, handoff::PendingQualityHandoff>>,
    /// 候选就绪/撤回时唤醒各房 watcher 重新检查循环头。
    quality_handoff_tx: tokio::sync::watch::Sender<u64>,
    /// 应用正在退出：此后拒绝任何新开录，避免退出窗口里再起一条会话（C1）。
    shutting_down: AtomicBool,
    /// 广播退出信号：唤醒卡在平台复查/续录等待里的 watcher。
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    /// 已挂载的 watcher（room_id, session_id）集合，避免回滚时重复拉 watcher。
    watchers: Mutex<HashSet<(String, String)>>,
    /// 正在做画质升级的房间：即使 v2 期间 Active 暂时被摘除，watcher 也不提前退出。
    upgrading_rooms: Mutex<HashSet<String>>,
    /// The shutdown snapshot must include any ffmpeg currently spawning and being registered.
    child_launches: tokio::sync::RwLock<()>,
    watcher_work: Arc<tokio::sync::RwLock<()>>,
    /// 弹幕扇出中心：录制与观看共用一条房间连接。测试里可以不挂。
    danmaku: Option<Arc<DanmakuHub>>,
    /// 缩略图生成器：录制一收尾就排队生成九宫格封面，媒体库打开时直接有图。
    thumbs: std::sync::RwLock<Option<Arc<crate::thumbs::Thumbs>>>,
    /// 单调时钟锚点：虎牙稳定写入、滚动重建与线路短期降权共用，避免墙钟回拨。
    clock_anchor: Instant,
    /// Recorder 级虎牙普通重建滚动记录：按房间与同场开播时间跨 Active 共享上限。
    rolling_restarts: Mutex<huya_retry::RollingRestarts>,
    /// 首次普通断流提前重试的分项内存计数：已有资格、重取后仍符合、实际提前、
    /// 接回、拒绝与新分段，不落盘。
    early_retry_metrics: early_retry::Metrics,
    /// 第 3 批换场待开录调度：每房至多一项请求，记录场次代次、标题补查与 5 秒补试状态。
    scene_starts: scene_start::SceneStarts,
    /// 串行化实时分辨率探测结果与切流重置的数据库写入，防止晚到的探测覆盖切流后的清空。
    video_size_sync: Mutex<()>,
    #[cfg(test)]
    title_fetch_override: Mutex<Option<TitleResponses>>,
    #[cfg(test)]
    title_fetch_calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
type TitleResponses =
    VecDeque<Result<Arc<crate::platform::RoomInfo>, crate::platform::PlatformError>>;

/// 自动开录绑定的房间代次与已确认场次；异步取流/补标题返回后据此避免旧场误开。
struct AutoStartGuard {
    room_epoch: u64,
    scene_generation: u64,
}

impl Recorder {
    pub fn new(db: Arc<Db>, media_root: PathBuf, danmaku: Option<Arc<DanmakuHub>>) -> Self {
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        Self {
            db,
            media_root: std::sync::RwLock::new(media_root),
            naming: std::sync::RwLock::new(Naming::default()),
            inner: Mutex::new(HashMap::new()),
            title_results: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            errors: Mutex::new(HashMap::new()),
            detect_errors: Mutex::new(HashMap::new()),
            start_locks: Mutex::new(HashMap::new()),
            starting: Mutex::new(StartingState::default()),
            start_epochs: Mutex::new(HashMap::new()),
            pending_stop: Mutex::new(HashMap::new()),
            finalizing: Mutex::new(HashSet::new()),
            background_finalizes: Mutex::new(HashMap::new()),
            pending_capture_closes: Mutex::new(HashMap::new()),
            quality_handoffs: Mutex::new(HashMap::new()),
            quality_handoff_tx: tokio::sync::watch::channel(0u64).0,
            shutting_down: AtomicBool::new(false),
            shutdown_tx,
            watchers: Mutex::new(HashSet::new()),
            upgrading_rooms: Mutex::new(HashSet::new()),
            child_launches: tokio::sync::RwLock::new(()),
            watcher_work: Arc::default(),
            suppressed: Mutex::new(HashMap::new()),
            offline_stops: Mutex::new(HashSet::new()),
            ended: Mutex::new(HashMap::new()),
            offline_seen: Mutex::new(HashSet::new()),
            hard_failures: Mutex::new(HashMap::new()),
            start_failures: Mutex::new(HashMap::new()),
            promotion_history: Mutex::default(),
            restore_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            restore_queue: Mutex::default(),
            upgrade_locks: Mutex::new(HashMap::new()),
            danmaku,
            thumbs: std::sync::RwLock::new(None),
            clock_anchor: Instant::now(),
            rolling_restarts: Mutex::new(huya_retry::RollingRestarts::default()),
            early_retry_metrics: early_retry::Metrics::default(),
            scene_starts: scene_start::SceneStarts::default(),
            video_size_sync: Mutex::new(()),
            #[cfg(test)]
            title_fetch_override: Mutex::new(None),
            #[cfg(test)]
            title_fetch_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 会话内的单调毫秒时钟：不受系统墙钟回拨影响。
    fn mono_now_ms(&self) -> i64 {
        self.clock_anchor
            .elapsed()
            .as_millis()
            .min(i64::MAX as u128) as i64
    }

    /// 由 AppState 在启动时挂上缩略图生成器（录制模块不能反向依赖 state）。
    pub fn attach_thumbs(&self, thumbs: Arc<crate::thumbs::Thumbs>) {
        *self.thumbs.write().expect("缩略图状态被污染") = Some(thumbs);
    }

    /// 录制结束后立即生成封面：不等用户打开媒体库。
    fn queue_thumb(&self, app: &AppHandle, session_id: &str) {
        let Some(thumbs) = self.thumbs.read().expect("缩略图状态被污染").clone() else {
            return;
        };
        // 时长与最终路径都以库里的为准：收尾时可能已经从分片合成成 mp4。
        let Ok(Some(session)) = self.db.get_session(session_id) else {
            return;
        };
        let Some(path) = session.file_path.filter(|one| !one.is_empty()) else {
            return;
        };
        thumbs.ensure_tracked(app.clone(), vec![(session.id, path, session.duration_ms)]);
    }

    pub fn media_root(&self) -> PathBuf {
        self.media_root.read().expect("媒体目录被污染").clone()
    }

    /// 设置页改目录后立即对新录制生效；正在录制的进程仍写旧路径。
    pub fn set_media_root(&self, root: PathBuf) {
        *self.media_root.write().expect("媒体目录被污染") = root;
    }

    pub fn naming(&self) -> Naming {
        self.naming.read().expect("命名策略被污染").clone()
    }

    /// 设置页保存后调用；正在录制的文件不受影响。
    pub fn set_naming(&self, template: String, strip_emoji: bool, group_dirs: bool) {
        *self.naming.write().expect("命名策略被污染") = Naming {
            template,
            strip_emoji,
            group_dirs,
        };
    }

    /// 当前正在录制的路数。
    pub fn active_count(&self) -> usize {
        self.inner.lock().expect("录制状态被污染").len()
    }

    /// 当前正在录制的会话 ID 列表；任务中心分页只需要这一列，避免克隆完整快照两遍。
    pub(crate) fn active_session_ids(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .values()
            .map(|active| active.recording.session_id.clone())
            .collect()
    }

    /// 正在开录、但还没挂进 active 的会话数。退出流程用它判断是否还有开录在途。
    pub(crate) fn starting_count(&self) -> usize {
        self.starting.lock().expect("开录标记被污染").attempts.len()
    }

    /// 退出流程开始：此后监控不再检测、start 一律拒绝（C1）。
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.clear_all_scene_starts();
        self.shutdown_tx.send_replace(true);
    }

    /// 等到退出信号；返回 true 表示应用正在退出。
    async fn shutdown_requested(&self) {
        let mut rx = self.shutdown_tx.subscribe();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }

    /// 可被退出信号打断的等待。返回 true 表示被退出打断，false 表示睡满。
    async fn sleep_or_shutdown(&self, duration: Duration) -> bool {
        if self.is_shutting_down() {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(duration) => self.is_shutting_down(),
            _ = self.shutdown_requested() => true,
        }
    }

    /// 普通重建的可打断等待：退出、停录、移除、会话更换都立即结束，
    /// 避免迟到的重建拉起旧会话；四平台共用。
    async fn sleep_respawn_delay(
        &self,
        room_id: &str,
        session_id: &str,
        duration: Duration,
    ) -> bool {
        if duration.is_zero() {
            return false;
        }
        let deadline = Instant::now() + duration;
        loop {
            if self.is_shutting_down()
                || self.room_removed(room_id)
                || self.stop_reason(room_id).is_some()
            {
                return true;
            }
            let same_session = self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|active| {
                    active.recording.session_id == session_id && active.stop_reason.is_none()
                });
            if !same_session {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let step = (deadline - now).min(Duration::from_millis(100));
            tokio::select! {
                _ = tokio::time::sleep(step) => {}
                _ = self.shutdown_requested() => return true,
            }
        }
    }

    pub(crate) fn begin_shutdown_if_idle(&self, commit: impl FnOnce() -> bool) -> bool {
        // An upgrade may own a session outside the active map while it finalizes.
        let Ok(_work) = self.watcher_work.try_write() else {
            return false;
        };
        let starting = self.starting.lock().expect("开录标记被污染");
        let background_busy = !self
            .background_finalizes
            .lock()
            .expect("后台收尾表被污染")
            .is_empty()
            || !self
                .pending_capture_closes
                .lock()
                .expect("待复核交接表被污染")
                .is_empty();
        if !starting.attempts.is_empty()
            || self.active_count() != 0
            || background_busy
            || !self.scene_work_rooms().is_empty()
            || !self.finalizing.lock().expect("收尾标记被污染").is_empty()
            || !commit()
        {
            return false;
        }
        self.begin_shutdown();
        true
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    // 已摘除的旧段可以和下一场并行收尾，优先展示当前开录进度。
    fn recording_transition(&self, room_id: &str) -> Option<&'static str> {
        if self
            .starting
            .lock()
            .expect("开录标记被污染")
            .attempts
            .contains_key(room_id)
        {
            return Some("starting");
        }
        (self.is_finalizing(room_id)
            || self
                .background_finalizes
                .lock()
                .unwrap()
                .values()
                .any(|info| info.room_id == room_id))
        .then_some("finalizing")
    }

    /// 这一路是否正在收尾（分片合成 / 写历史还没走完，C4）。
    pub fn is_finalizing(&self, room_id: &str) -> bool {
        self.finalizing
            .lock()
            .expect("收尾标记被污染")
            .contains(room_id)
    }

    /// 正在收尾的房间列表：退出拦截必须覆盖这一阶段，避免收尾等待锁期间静默退出。
    pub(crate) fn finalizing_rooms(&self) -> Vec<String> {
        let mut rooms: Vec<String> = self
            .finalizing
            .lock()
            .expect("收尾标记被污染")
            .iter()
            .cloned()
            .collect();
        rooms.sort();
        rooms
    }

    /// 是否有 watcher / 画质升档 / 收尾仍在持有 watcher_work 锁。
    pub(crate) fn has_watcher_work(&self) -> bool {
        self.watcher_work.try_write().is_err()
    }

    /// 仅抖音关注房需要衔接成功的在播批查与尚未到期的单房网络退避。
    pub(crate) fn douyin_probe_deadline(
        broker: &StreamBroker,
        room: &RoomRecord,
    ) -> Option<Instant> {
        if room.platform != "douyin" || !room.batch_follow {
            return None;
        }
        broker.room_network_deadline(&crate::monitor::room_ref(room))
    }

    /// 等待不占用开录锁。取消、手停、下播或关停后不能用旧在播结果开录。
    pub(crate) async fn wait_for_probe_start(&self, room_id: &str, until: Instant) -> bool {
        let epoch = self.start_epoch(room_id);
        tokio::time::sleep_until(until.into()).await;
        !self.is_shutting_down()
            && !self.is_start_cancelled(room_id, epoch)
            && !self.auto_suppressed(room_id)
            && !self.is_recording(room_id)
            && !self.is_finalizing(room_id)
            && self.db.monitor_room(room_id).is_ok_and(|room| {
                room.is_some_and(|r| {
                    r.is_live && r.auto_record && !r.monitor_paused && r.removed_at.is_none()
                })
            })
    }

    /// 自动开录当前取消代次；自动请求在发起时记录，代次变化后旧请求永久失效。
    fn start_epoch(&self, room_id: &str) -> u64 {
        self.start_epochs
            .lock()
            .expect("开录取消代次被污染")
            .get(room_id)
            .copied()
            .unwrap_or(0)
    }

    fn is_start_cancelled(&self, room_id: &str, epoch: u64) -> bool {
        self.start_epoch(room_id) != epoch
    }

    /// 只有自动开录请求携带取消代次；手动开录（None）不读取自动取消。
    fn auto_start_cancelled(&self, room_id: &str, auto_epoch: Option<u64>) -> bool {
        auto_epoch.is_some_and(|epoch| self.is_start_cancelled(room_id, epoch))
    }

    /// 自动录制在开录在途时被关闭：取消尚未接管的自动开录与待启动。
    pub fn cancel_start(&self, room_id: &str) {
        {
            let mut epochs = self.start_epochs.lock().expect("开录取消代次被污染");
            let next = epochs.get(room_id).copied().unwrap_or(0).wrapping_add(1);
            epochs.insert(room_id.to_string(), next);
        }
        if self
            .starting
            .lock()
            .expect("开录标记被污染")
            .attempts
            .contains_key(room_id)
        {
            tracing::info!(room_id, "取消尚未接管的自动开录");
        }
        self.cancel_scene_start_for_start_cancel(room_id);
    }

    /// 关闭房间自动录制：撤销待启动与尚未接管的自动开录；
    /// 已开始的录像和正在开录中的手动任务不受影响。
    pub fn cancel_auto_start(&self, room_id: &str) {
        self.cancel_start(room_id);
        // 撤销本次无标题自动开录的后续核对，避免关停后迅速重开仍清理当前录像。
        self.cancel_title_review(room_id);
        self.scene_starts.invalidate_request(room_id);
    }

    /// 登记「这一路正在开录」：stop 靠它判断停录请求是在 start 之前还是之中到达（C5）。
    fn begin_start<'a>(&'a self, room_id: &str) -> StartGuard<'a> {
        self.starting
            .lock()
            .expect("开录标记被污染")
            .insert_room(room_id);
        StartGuard {
            notify: None,
            recorder: self,
            room_id: room_id.to_string(),
            inserted: false,
        }
    }

    fn clear_start_markers(&self, room_id: &str) -> Option<String> {
        let mut starting = self.starting.lock().expect("开录标记被污染");
        starting.remove_room(room_id);
        let pending = self
            .pending_stop
            .lock()
            .expect("停录标记被污染")
            .remove(room_id);
        drop(starting);
        pending
    }

    pub fn active(&self, room_id: &str) -> Option<RecordingInfo> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| active.recording.clone())
    }

    /// 组装某个房间当前的完整视图；前端收到增量事件后直接替换这一行。
    pub fn room_view(&self, room_id: &str) -> Option<RoomView> {
        let room = self.db.get_room(room_id).ok().flatten()?;
        Some(self.view_for_room(room))
    }

    /// 只广播一个房间的最新视图，避免监控页因为一次在线人数变化而整表重拉。
    pub fn broadcast_room(&self, app: &AppHandle, room_id: &str) {
        if let Some(view) = self.room_view(room_id) {
            if let Err(err) = app.emit(EVENT_ROOM_CHANGED, view) {
                tracing::debug!(room_id, %err, "广播单房间变化失败");
            }
        }
    }

    #[allow(dead_code)]
    pub fn active_all(&self) -> Vec<RecordingInfo> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .values()
            .map(|active| active.recording.clone())
            .collect()
    }

    fn live_probe_target(
        &self,
        room_id: &str,
        session_id: &str,
    ) -> Option<media_probe::LiveProbeTarget> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .filter(|active| active.recording.session_id == session_id)
            .map(Active::live_probe_target)
    }

    pub fn last_error(&self, room_id: &str) -> Option<String> {
        self.errors
            .lock()
            .expect("错误状态被污染")
            .get(room_id)
            .cloned()
    }

    pub fn set_error(&self, room_id: &str, message: impl Into<String>) {
        self.errors
            .lock()
            .expect("错误状态被污染")
            .insert(room_id.to_string(), message.into());
    }

    pub fn clear_error(&self, room_id: &str) {
        self.errors.lock().expect("错误状态被污染").remove(room_id);
    }

    /// 记下这一路最近一次检测失败的文案，返回「与上次不同」。
    ///
    /// 调用方只在返回 true 时告警并推前端事件：同一句失败连着一小时
    /// 也只产生一条日志、一次全量刷新（F1）。
    pub fn note_detect_error(&self, room_id: &str, message: &str) -> bool {
        let mut map = self.detect_errors.lock().expect("检测错误状态被污染");
        if map.get(room_id).map(String::as_str) == Some(message) {
            return false;
        }
        map.insert(room_id.to_string(), message.to_string());
        self.set_error(room_id, message);
        true
    }

    /// 检测恢复正常：清掉检测错误，返回是否真的清掉了（决定要不要推一次事件）。
    pub fn clear_detect_error(&self, room_id: &str) -> bool {
        let mut detected = self.detect_errors.lock().expect("检测错误状态被污染");
        let Some(old) = detected.remove(room_id) else {
            return false;
        };
        let mut errors = self.errors.lock().expect("错误状态被污染");
        if errors.get(room_id) == Some(&old) {
            errors.remove(room_id);
        }
        true
    }

    /// 房间是不是已经被删除（软删也算）。
    ///
    /// 录制侧要自己看一眼：删除房间时如果停录请求恰好丢了，watcher 会一直续录
    /// 一场用户已经不关心的直播，最后还给这条已删房间弹「直播已结束」（F2）。
    pub fn room_removed(&self, room_id: &str) -> bool {
        self.db.room_removed(room_id).unwrap_or(false)
    }

    /// 手动停录后是否仍处于「不要再自动开录」状态。
    ///
    /// 抑制按已确认场次代次绑定，包括首场代次 0；展示用开播时间的回填、补全、
    /// 秒/毫秒切换、回退或抖音来源切换都不代表换场，不单独解除抑制。
    /// 只有确认换场（代次推进）或显式 `resume_auto` 才放行。
    pub fn auto_suppressed(&self, room_id: &str) -> bool {
        let stopped = self
            .suppressed
            .lock()
            .expect("停录标记被污染")
            .get(room_id)
            .copied();
        stopped.is_some_and(|generation| {
            generation == crate::monitor::evidence::scene_generation(room_id)
        })
    }

    /// 在首轮调度前将同一直播编号的手停绑定到本进程场次。新编号仍走正常换场确认。
    pub(crate) fn restore_soop_manual_stops(&self) -> Result<(), AppError> {
        let rooms = self.db.soop_manual_stops()?;
        let mut stopped = self.suppressed.lock().expect("停录标记被污染");
        for id in rooms {
            let generation = crate::monitor::evidence::scene_generation(&id);
            stopped.insert(id, generation);
        }
        Ok(())
    }

    fn record_manual_stop(&self, room_id: &str) {
        let generation = crate::monitor::evidence::scene_generation(room_id);
        let mut stopped = self.suppressed.lock().expect("停录标记被污染");
        stopped.insert(room_id.to_string(), generation);
        if let Err(err) = self.db.save_soop_manual_stop(room_id) {
            tracing::warn!(%err, "手停状态未能持久化，当前进程仍按手停处理");
        }
        drop(stopped);
        // 用户亲自停的：之前若刚被标记成「确认下播」，以用户操作为准。
        self.offline_stops
            .lock()
            .expect("离线停录标记被污染")
            .remove(room_id);
    }

    /// 自动开录路径复查用户手动停录标记（F-63.2）。
    ///
    /// 返回 `AppError::User`，不计入连续开录失败，也不清除 `suppressed`。
    fn reject_suppressed_auto_start(&self, room_id: &str, recheck: bool) -> Result<(), AppError> {
        if recheck && self.auto_suppressed(room_id) {
            tracing::info!(room_id, "拒绝自动开录：本场已手动停止录制");
            return Err(AppError::User("本场已手动停止录制".into()));
        }
        Ok(())
    }

    /// 上一场刚自然结束、平台却还显示在播：先别自动开录（S2）。
    ///
    /// 解除条件（任一）：成功看到一次离线（resume_auto）、确认换场（场次代次推进）、
    /// 或者过了 ENDED_BLOCK_SECS 的兜底窗口。展示用开播时间的变化不作为换场依据。
    pub fn auto_blocked(&self, room_id: &str, live_started: Option<i64>) -> bool {
        let scene_generation = crate::monitor::evidence::scene_generation(room_id);
        let mut map = self.ended.lock().expect("结束标记被污染");
        let Some((at, ended_generation, confirmed)) = map.get(room_id).copied() else {
            return false;
        };
        if at.elapsed() > ENDED_BLOCK {
            map.remove(room_id);
            return false;
        }
        if ended_generation != scene_generation {
            map.remove(room_id);
            return false;
        }
        // 上一场是「平台确认离线」才收的尾，现在平台又说在播：
        // 十有八九是那两次离线都是误报，别真的把这一场晾满 10 分钟（A8）。
        // 真下播时重开只会换来一次秒退，失败计数会把它挡住。
        if confirmed && live_started.is_some() {
            tracing::info!(room_id, "确认下播后平台又报在播，解除自动开录静默");
            map.remove(room_id);
            return false;
        }
        true
    }

    /// 平台确认离线后才停的录：标记这一场是「确认下播」而不是误停（A8）。
    pub fn note_offline_stop(&self, room_id: &str) {
        self.offline_stops
            .lock()
            .expect("离线停录标记被污染")
            .insert(room_id.to_string());
    }

    /// 记下「这一场自然结束了」，用于挡住平台状态滞后引起的二次开录。
    pub fn mark_ended(&self, room_id: &str) {
        // 只有监控侧确认过离线才消费这个标记；误停/手动停不该留下「确认下播」。
        let confirmed = self
            .offline_stops
            .lock()
            .expect("离线停录标记被污染")
            .remove(room_id);
        let scene_generation = crate::monitor::evidence::scene_generation(room_id);
        self.ended.lock().expect("结束标记被污染").insert(
            room_id.to_string(),
            (Instant::now(), scene_generation, confirmed),
        );
    }

    fn clear_manual_stop(&self, room_id: &str) -> bool {
        let mut stopped = self.suppressed.lock().expect("停录标记被污染");
        if stopped.remove(room_id).is_none() {
            return false;
        }
        if let Err(err) = self.db.clear_soop_manual_stop(room_id) {
            tracing::warn!(%err, "未能清除已保存的手停状态");
        }
        true
    }

    /// 确认下播、换场或主动恢复录制后，清掉停录抑制与结束标记。
    pub fn resume_auto(&self, room_id: &str) {
        self.clear_manual_stop(room_id);
        self.ended.lock().expect("结束标记被污染").remove(room_id);
    }

    /// 确认离线后留个记号：下一次再看到在播，就该按新一场处理（H7）。
    pub fn note_offline_seen(&self, room_id: &str) {
        self.offline_seen
            .lock()
            .expect("离线标记被污染")
            .insert(room_id.to_string());
    }

    /// 离线之后又报在播：清掉上一场的结束静默与手动停录抑制。
    ///
    /// 只有「先看到离线、再看到在播」才算新一场，避免平台单次误报在播
    /// 就把刚结束的 10 分钟静默解掉（那是给下播延迟留的缓冲）。
    pub fn new_session_after_offline(&self, room_id: &str) -> bool {
        let seen = self
            .offline_seen
            .lock()
            .expect("离线标记被污染")
            .remove(room_id);
        if !seen {
            return false;
        }
        let had_ended = self
            .ended
            .lock()
            .expect("结束标记被污染")
            .remove(room_id)
            .is_some();
        let had_suppressed = self.clear_manual_stop(room_id);
        // 只有真的解掉过什么才值得打日志：正常每场开播都会走到这里一次。
        had_ended || had_suppressed
    }

    /// 共享证据令牌提交成功后才落一次确认副作用；旧令牌/已结束场次返回 false。
    pub(crate) fn commit_offline_end(&self, room_id: &str, token: u64) -> bool {
        if !crate::monitor::evidence::commit_offline(room_id, token) {
            return false;
        }
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .note_offline_confirmed(room_id, self.mono_now_ms());
        restoration::scene_ended(self, room_id);
        self.note_offline_seen(room_id);
        self.resume_auto(room_id);
        true
    }

    pub(crate) fn capturing_media(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|a| a.child.is_some() && !a.gap_open && a.stop_reason.is_none())
    }

    pub fn is_recording(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .contains_key(room_id)
    }

    /// 画质升级正在主动停旧进程：watcher 此时不能把退出当成断流。
    pub fn is_upgrading(&self, room_id: &str) -> bool {
        self.upgrading_rooms
            .lock()
            .expect("升级标记被污染")
            .contains(room_id)
            || self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|active| active.upgrading)
    }

    /// 这一路是不是已经在收尾了（stop_reason 已置、ffmpeg 还没退出）。
    /// 监控侧据此避免每秒重复发一遍停止请求（B6）。
    pub fn stopping(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|active| active.stop_reason.is_some())
    }

    /// 已经发出去的停录原因（disk_lost / disk_full / stopped / app_exit）。
    /// 假死看门狗用它判断「这一路是不是早就在收了」，别把 abort 改判成 stalled（H4）。
    pub fn stop_reason(&self, room_id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .and_then(|active| active.stop_reason.clone())
    }

    /// 正在开录、还没挂进 active 的房间（H6）。退出流程要看到它们，
    /// 否则「开录中」点退出会被当成没有任务而直接杀掉。
    pub fn starting_rooms(&self) -> Vec<String> {
        self.starting
            .lock()
            .expect("开录标记被污染")
            .attempts
            .keys()
            .cloned()
            .collect()
    }

    /// 登记本次开录尝试即将写入数据库的试录会话；必须先于建行，避免快照看到未关联行。
    fn note_start_session_created(&self, room_id: &str, session_id: &str) {
        self.starting
            .lock()
            .expect("开录标记被污染")
            .claim_session(room_id, session_id);
    }

    /// 记录已清理、未确认的试录会话：即使数据库快照先读到残留行也不再展示。
    fn note_start_session_discarded(&self, session_id: &str) {
        let mut state = self.starting.lock().expect("开录标记被污染");
        if state.session_is_claimed(session_id) {
            state.discard_session(session_id);
        }
    }

    /// 任务中心专用快照：先取开录尝试/已清理试录会话，再取 active。
    /// 调用方须先读取数据库分页，保证建行/清理与快照分步交错时仍能按会话去重。
    pub(crate) fn task_center_recording_state(&self) -> TaskCenterRecordingSnapshot {
        self.task_center_recording_state_checked(|| {})
    }

    /// 一致快照实现：持有 `starting` 锁期间读取 active，沿用既有的
    /// `starting -> inner` 锁顺序（`begin_shutdown_if_idle` 亦如此）。
    /// 已核对不存在持 `inner` 再获取 `starting` 的路径；锁内只做内存克隆，不执行 DB/IO。
    fn task_center_recording_state_checked<F: FnOnce()>(
        &self,
        before_active: F,
    ) -> TaskCenterRecordingSnapshot {
        let state = self.starting.lock().expect("开录标记被污染");
        let starting = state
            .attempts
            .iter()
            .map(|(room_id, attempt)| StartAttemptSnapshot {
                room_id: room_id.clone(),
                session_ids: attempt.session_ids.clone(),
            })
            .collect();
        let discarded_start_sessions = state.discarded_sessions.iter().cloned().collect();
        before_active();
        let recordings = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .values()
            .map(|active| active.recording.clone())
            .collect();
        drop(state);
        TaskCenterRecordingSnapshot {
            recordings,
            starting,
            discarded_start_sessions,
        }
    }

    /// 每一路正在录制的落盘目录，磁盘红线按它逐路检查（R5）。
    ///
    /// 只看「当前媒体目录」不够：用户中途换过目录后，正在录的那一路还写在旧卷上，
    /// 旧卷写满时按新目录判断会漏掉，最后只能等 ffmpeg 报错。
    pub fn active_targets(&self) -> Vec<(String, String, String, PathBuf)> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .values()
            .map(|active| {
                (
                    active.recording.room_id.clone(),
                    active.recording.session_id.clone(),
                    active.host_name.clone(),
                    PathBuf::from(&active.recording.file_path),
                )
            })
            .collect()
    }

    /// 只在锁内拷贝路径快照，目录遍历/磁盘 I/O 必须在锁外执行（F-32）。
    fn active_file_path(&self, room_id: &str) -> Option<PathBuf> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| PathBuf::from(&active.recording.file_path))
    }

    fn update_flowing(&self, room_id: &str, scanned: Option<u64>) -> FileGrowth {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return FileGrowth::Stopped;
        };
        let Some(bytes) = scanned else {
            return FileGrowth::Unknown;
        };
        // 等待/重连窗口没有运行进程，不能仅凭停止前的增长基线当作仍在写入。
        if active.child.is_none() {
            return FileGrowth::Stopped;
        }
        if bytes <= active.flow_bytes {
            if bytes < active.flow_bytes {
                active.flow_bytes = bytes;
                if bytes < active.last_bytes {
                    active.last_bytes = bytes;
                }
            }
            return FileGrowth::Stopped;
        }
        let snapshot = active.progress.snapshot();
        let growth = match active.boundary.as_ref() {
            Some(tracker) => {
                if !tracker.is_resolved() {
                    // 边界尚未知（含只看到旧内容但未闭合）：不当作有效增长，暂缓下播。
                    FileGrowth::Unknown
                } else if tracker.is_duplicate_only() {
                    // 已确认整段纯重复：旧内容不能撤销下播证据，允许结算下播。
                    FileGrowth::Stopped
                } else if let Some(acceptance) = tracker.acceptance(snapshot.elapsed_ms) {
                    let before_deadline = active.wait.as_ref().is_none_or(|wait| {
                        boundary::sample_before_deadline(
                            acceptance.sample,
                            wait.anchor_mono,
                            wait.anchor_wall_ms,
                            wait.deadline_ms,
                        )
                    });
                    if before_deadline {
                        FileGrowth::Growing
                    } else {
                        // 截止后的迟到媒体不撤销下播证据，也不计入有效增长。
                        FileGrowth::Unknown
                    }
                } else {
                    // Partial 尚未越过重叠区或无有效进度：无法证明是新内容，暂缓。
                    FileGrowth::Unknown
                }
            }
            None => {
                if let Some(wait) = active.wait.as_ref() {
                    if media_write_before_deadline(
                        snapshot,
                        bytes,
                        active.media_baseline_bytes,
                        Some(wait),
                    ) {
                        FileGrowth::Growing
                    } else {
                        // 等待窗口内的头部/迟到写入不擦除离线证据。
                        FileGrowth::Unknown
                    }
                } else {
                    FileGrowth::Growing
                }
            }
        };
        match growth {
            FileGrowth::Growing => {
                active.flow_bytes = bytes;
                if bytes > active.last_bytes {
                    active.last_bytes = bytes;
                }
                active.last_growth = Instant::now();
            }
            FileGrowth::Stopped => {
                // 已确认旧内容：推进已观测基线，不刷新有效增长时间/不撤销离线证据。
                active.flow_bytes = bytes;
                if bytes > active.last_bytes {
                    active.last_bytes = bytes;
                }
            }
            FileGrowth::Unknown => {}
        }
        growth
    }

    /// 异步增长探针（停录前交叉验证 R2/A26）：目录/元数据/统计任务失败返回 Unknown，
    /// 仅本次确有不小于一字节的新增才算 Growing，不能把未知当成停止增长。
    pub(crate) async fn flowing_async(&self, room_id: &str) -> FileGrowth {
        let Some(path) = self.active_file_path(room_id) else {
            return FileGrowth::Stopped;
        };
        let scanned = tokio::task::spawn_blocking(move || segment::try_parts_total(&path)).await;
        let bytes = match scanned {
            Ok(Ok(bytes)) => Some(bytes),
            _ => None,
        };
        let growth = self.update_flowing(room_id, bytes);
        if growth == FileGrowth::Growing {
            // 仍有真实新增：旧离线证据立即作废（保留手停抑制，交给下一轮两次新离线）。
            crate::monitor::evidence::revoke_offline(room_id);
        }
        growth
    }

    /// 连续失败攒够次数后是否处于长冷却（R6/R7）。
    pub fn in_failure_cooldown(&self, room_id: &str) -> bool {
        let mut map = self.hard_failures.lock().expect("失败计数被污染");
        let Some((streak, at)) = map.get(room_id).copied() else {
            return false;
        };
        if at.elapsed() > FAILED_STREAK_COOLDOWN {
            map.remove(room_id);
            return false;
        }
        streak >= FAILED_STREAK_LIMIT
    }

    /// 记一次非正常收尾，返回连续次数（用于决定要不要发通知）。
    fn note_hard_failure(&self, room_id: &str) -> u32 {
        let mut map = self.hard_failures.lock().expect("失败计数被污染");
        let entry = map
            .entry(room_id.to_string())
            .or_insert((0, Instant::now()));
        if entry.1.elapsed() > FAILED_STREAK_COOLDOWN {
            entry.0 = 0;
        }
        entry.0 += 1;
        entry.1 = Instant::now();
        entry.0
    }

    fn clear_hard_failure(&self, room_id: &str) {
        self.hard_failures
            .lock()
            .expect("失败计数被污染")
            .remove(room_id);
    }

    /// 结算收尾对房间状态的影响：只有确认下播才写静默；失败与未确认中断累计冷却，
    /// 等待超时既不累计也不清掉已有计数。
    fn settle_room_final_state(
        &self,
        room_id: &str,
        final_status: &str,
        reason: &str,
        confirmed_end: bool,
        wait_timeout_stop: bool,
    ) -> u32 {
        if matches!(reason, title_review::EXCLUDED | "title_cancelled") {
            return 0;
        }
        // 新场已接管或已登记待启动：旧会话迟到的成功/失败结算只归旧任务，
        // 不得覆盖新场的冷却、结束静默或失败计数。
        if self
            .inner
            .lock()
            .expect("录制状态被污染")
            .contains_key(room_id)
            || self
                .starting
                .lock()
                .expect("开录标记被污染")
                .attempts
                .contains_key(room_id)
            || self.scene_start_tracked(room_id)
        {
            return 0;
        }
        if final_status == "finished" && reason == "stream_ended" && confirmed_end {
            self.mark_ended(room_id);
        }
        let unconfirmed = unconfirmed_end(final_status, reason, confirmed_end);
        let failed_streak = if final_status == "failed" {
            let streak = self.note_hard_failure(room_id);
            if streak == FAILED_STREAK_LIMIT {
                tracing::warn!(room_id, "连续录制失败，暂停自动重试 5 分钟");
            }
            streak
        } else if unconfirmed {
            let streak = self.note_hard_failure(room_id);
            if streak == FAILED_STREAK_LIMIT {
                tracing::warn!(room_id, "连续未确认收尾，暂停自动重试 5 分钟");
            }
            streak
        } else {
            0
        };
        if final_status == "finished" {
            // 未确认收尾刚刚记了一次失败，别在这里又清掉，否则永远攒不到阈值。
            // 等待超时正常落盘同样排除：不新增普通失败，也不清掉已有失败计数与冷却。
            if failed_streak == 0
                && !(wait_timeout_stop && final_status == "finished" && reason != "error")
            {
                self.clear_failure(room_id);
                self.clear_hard_failure(room_id);
            }
        }
        failed_streak
    }

    fn eof_retries(&self, room_id: &str) -> u32 {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| active.eof_retries)
            .unwrap_or(u32::MAX)
    }

    fn bump_eof_retry(&self, room_id: &str) {
        if let Some(active) = self.inner.lock().expect("录制状态被污染").get_mut(room_id) {
            active.eof_retries += 1;
        }
    }

    /// 同文件接管与同场另存共用的最后一道检查。调用方已取得房间提交锁，
    /// 在此处按会话复核并扣次，随即释放状态锁，再调用 FFmpeg。
    fn reserve_respawn(
        &self,
        room_id: &str,
        session_id: &str,
        count_restart: bool,
    ) -> Result<(), ReplaceOutcome> {
        if self.is_shutting_down() || self.room_removed(room_id) {
            return Err(ReplaceOutcome::Cancelled);
        }
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id).filter(|active| {
            active.recording.session_id == session_id && active.stop_reason.is_none()
        }) else {
            return Err(ReplaceOutcome::Cancelled);
        };
        if !count_restart {
            return Ok(());
        }
        if active.restarts >= MAX_RESTARTS {
            active.retry_limit = Some(RetryLimit::Consecutive);
            return Err(ReplaceOutcome::Failed);
        }
        let scene = huya_retry::RollingRestarts::reliable_scene_start(
            &active.platform,
            active.live_started_at,
            active.live_started_source,
        );
        if !self.try_record_restart(room_id, scene, self.mono_now_ms()) {
            if self.auto_start_rolling_remaining_ms(room_id).is_some() {
                active.retry_limit = Some(RetryLimit::Rolling);
            }
            return Err(ReplaceOutcome::Failed);
        }
        Ok(())
    }

    fn can_restart(&self, room_id: &str, now_ms: i64) -> bool {
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .can_restart(room_id, now_ms)
    }

    /// 普通重建在拉起/安装新进程前占用一次滚动名额；返回 false 表示达到 10 分钟上限。
    fn try_record_restart(&self, room_id: &str, live_started_at: Option<i64>, now_ms: i64) -> bool {
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .try_record_restart(room_id, live_started_at, now_ms)
    }

    #[cfg(test)]
    fn record_restart(&self, room_id: &str, live_started_at: Option<i64>, now_ms: i64) {
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .record_restart(room_id, live_started_at, now_ms);
    }

    #[cfg(test)]
    fn rolling_restart_count(&self, room_id: &str, now_ms: i64) -> usize {
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .rolling_restarts(room_id, now_ms)
    }

    /// 自动开录入口复查：满额时返回最早一条到期前的剩余毫秒，否则 None。
    /// 预查只清理过期记录，不改变场次归属。
    pub(crate) fn auto_start_rolling_remaining_ms(&self, room_id: &str) -> Option<i64> {
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .remaining_ms(room_id, self.mono_now_ms())
    }

    /// 正式确认有效在播场次：可靠时间变化或确认下播后再次在播时清空旧场记录。
    pub(crate) fn confirm_rolling_scene(
        &self,
        room_id: &str,
        platform: &str,
        live_started_at: Option<i64>,
        live_started_source: Option<&str>,
    ) -> bool {
        let cleared = self
            .rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .confirm_scene(
                room_id,
                platform,
                live_started_at,
                live_started_source,
                self.mono_now_ms(),
            );
        if cleared {
            restoration::scene_ended(self, room_id);
            tracing::info!(platform, "确认进入新场次，清除上一场滚动重建记录");
        }
        cleared
    }

    /// 自动开录的滚动上限检查：只拦自动路径，不记失败也不影响手动开录。
    fn reject_rolling_limited_auto_start(
        &self,
        room_id: &str,
        recheck: bool,
    ) -> Result<(), AppError> {
        if !recheck {
            return Ok(());
        }
        if let Some(remaining_ms) = self.auto_start_rolling_remaining_ms(room_id) {
            tracing::debug!(remaining_ms, "滚动重建名额已满，跳过本轮自动开录");
            return Err(AppError::User(AUTO_START_ROLLING_LIMITED.into()));
        }
        Ok(())
    }

    /// 在回收/清理当前进程前保存本次尝试的完整选线身份。
    fn capture_line_exit_attempt(&self, room_id: &str) -> Option<LineExitAttempt> {
        let inner = self.inner.lock().expect("录制状态被污染");
        inner.get(room_id).and_then(line_exit_attempt)
    }

    /// 当前正式连接确认中断时记录单调时刻；待同场复核后再决定是否进入
    /// 本次主动接管的短时退档观察。
    fn note_stream_interruption(&self, room_id: &str, at: Instant) {
        let mut rows = self.inner.lock().expect("录制状态被污染");
        if let Some(active) = rows.get_mut(room_id) {
            restoration::note_interruption(active, at);
        }
    }

    /// 明确排除的中断原因不进入短时退档判断。
    fn clear_stream_interruption(&self, room_id: &str) {
        let mut rows = self.inner.lock().expect("录制状态被污染");
        if let Some(active) = rows.get_mut(room_id) {
            restoration::clear_interruption(active);
        }
    }

    fn cancel_quick_observation(&self, room_id: &str) {
        let mut rows = self.inner.lock().expect("录制状态被污染");
        if let Some(active) = rows.get_mut(room_id) {
            restoration::cancel_quick_observation(active);
        }
    }

    /// 同一场的升档观察独立于线路暂让。复用房态复核和续录接入的同场证据，
    /// 不为次数统计再查一次直播间，也不把平台的正常 EOF 当成已下播。
    /// 295 未录稳只在连接未录稳时结算；298 短时退档即使旧连接已录稳也要登记待定。
    fn settle_short_promotion(&self, room_id: &str) {
        let mut rows = self.inner.lock().expect("录制状态被污染");
        if let Some(active) = rows.get_mut(room_id) {
            if active.stop_reason.is_none() {
                if !active.retry.is_stable() {
                    restoration::promotion_failed(self, active);
                }
                restoration::quick_fallback_disconnect(active);
            }
        }
    }

    /// 普通断流只暂让实际尝试的画质、线路、编码和源格式组合。
    fn note_line_exit(&self, room_id: &str) {
        if let Some(attempt) = self.capture_line_exit_attempt(room_id) {
            self.note_line_exit_attempt(room_id, &attempt);
        }
    }

    fn note_line_exit_attempt(&self, room_id: &str, attempt: &LineExitAttempt) {
        let now_ms = self.mono_now_ms();
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return;
        };
        active.record_line_exit_attempt(attempt, now_ms);
    }

    /// 当前进程是否被边界判定确认为「整段只有旧内容」（四平台共用）。
    fn duplicate_only(&self, room_id: &str) -> bool {
        let inner = self.inner.lock().expect("录制状态被污染");
        inner.get(room_id).is_some_and(active_duplicate_only)
    }

    /// 用户停止/退出/移除是否已到达：优先于正常退出复核次数保护收尾。
    fn user_signal_pending(&self, room_id: &str) -> bool {
        self.is_shutting_down()
            || self.stop_reason(room_id).is_some()
            || self.room_removed(room_id)
            || self.active(room_id).is_none()
    }

    /// 当前这段 ffmpeg 已经活了多久；没在录时返回 None。
    fn elapsed(&self, room_id: &str) -> Option<Duration> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| active.started.elapsed())
    }

    /// 自动开录的当前房间场次护栏：异步补标题/取流期间发生换场或新场待核实，
    /// 不得把旧场录制继续拉起。
    fn check_auto_start_guard(
        &self,
        room_id: &str,
        guard: Option<&AutoStartGuard>,
    ) -> Result<(), AppError> {
        let Some(guard) = guard else {
            return Ok(());
        };
        if crate::monitor::room_epoch(room_id) != guard.room_epoch
            || crate::monitor::evidence::scene_generation(room_id) != guard.scene_generation
            || crate::monitor::evidence::has_pending_scene(room_id)
            || crate::monitor::evidence::has_pending_offline(room_id)
        {
            return Err(AppError::User("开录场次已变更".into()));
        }
        Ok(())
    }

    /// 开录。已有进程时直接返回现有快照（幂等）。
    pub async fn start(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room: &RoomRecord,
    ) -> Result<RecordingInfo, AppError> {
        self.start_inner(app, broker, room, None, None).await
    }

    /// 监控专用入口：拿锁后复查房间是否刚被移除或暂停（R3）。
    ///
    /// 监控用的是每轮开始时的房间快照；从快照到真正拉起 ffmpeg 之间，用户
    /// 可能在界面上移除房间或点「停止监控」。重新读一次库，避免给已经移除的
    /// 房间留下一个没有停止入口的「幽灵录制」。
    ///
    /// 自动开录只使用已确认本场的可信标题；关键词生效且缺标题时按房间场次
    /// 最多主动补查一次，仍未知等待后续监控。手动开录走 `start`，不受此限制。
    pub async fn start_checked(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room: &RoomRecord,
    ) -> Result<RecordingInfo, AppError> {
        // 连续开录失败后先冷一会儿：鉴权过期 / 取流接口异常时每拍重试只会打平台（G5）。
        if self.in_start_cooldown(&room.id) {
            return Err(AppError::User("连续开录失败，已暂停自动重试 5 分钟".into()));
        }
        let epoch = crate::monitor::room_epoch(&room.id);
        let scene_generation = crate::monitor::evidence::scene_generation(&room.id);
        let auto_epoch = self.start_epoch(&room.id);
        match self
            .resolve_auto_start_title(Some(app), broker, room, epoch, scene_generation)
            .await
        {
            scene_start::AutoTitleResolution::Ready(title) => {
                tracing::debug!(room_id = %room.id, has_title = title.is_some(), "已检查本场标题");
            }
            scene_start::AutoTitleResolution::Waiting => {
                return Err(AppError::StartDeferred("等待确认本场标题".into()));
            }
            scene_start::AutoTitleResolution::Aborted => {
                return Err(AppError::User("开录场次已变更".into()));
            }
        };
        if self.is_start_cancelled(&room.id, auto_epoch) {
            return Err(AppError::User("自动录制已关闭".into()));
        }
        let guard = AutoStartGuard {
            room_epoch: epoch,
            scene_generation,
        };
        let result = self
            .start_inner_with_epoch(app, broker, room, Some(&guard), None, Some(auto_epoch))
            .await;
        match &result {
            Ok(_) => self.clear_start_failure(&room.id),
            Err(err) if crate::platform::soop::access::is_restriction(err.code()) => {
                if !self.is_start_cancelled(&room.id, auto_epoch) {
                    self.notify_soop_access(app, room, err.code());
                }
            }
            Err(err) if start_failure_is_counted(err) => self.note_start_failure(&room.id),
            Err(_) => {}
        }
        result
    }

    // Both the normal scheduler and the new-broadcast worker must use the
    // same persistent notice claim. A manual attempt never sends this notice.
    pub(crate) fn notify_soop_access(
        &self,
        app: &AppHandle,
        room: &RoomRecord,
        code: &'static str,
    ) {
        // The account check owns the single expiry notice. Do not spend the
        // room's notice claim on it (a later subscription failure still matters).
        if room.platform != "soop"
            || (code == "soop_login" && crate::soop_auth::account_blocked())
            || !room.internal_room_id.as_deref().is_some_and(|no| {
                self.db
                    .claim_soop_access_notice(&room.id, no)
                    .unwrap_or(false)
            })
        {
            return;
        }
        let _ = app.emit(
            EVENT_APP_NOTICE,
            AppNotice {
                kind: "soop_access".into(),
                room_id: room.id.clone(),
                host_name: room.host_name.clone(),
                code: Some(code.into()),
                ..Default::default()
            },
        );
    }

    fn room_start_gate(&self, room_id: &str) -> Arc<RoomStartGate> {
        self.start_locks
            .lock()
            .expect("开录锁被污染")
            .entry(room_id.to_owned())
            .or_default()
            .clone()
    }

    /// 只串行同房的短提交。网络请求、分片扫描和播放器等待均在锁外完成。
    pub(crate) async fn room_commit(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.room_start_gate(id).commit.clone().lock_owned().await
    }

    pub(crate) async fn mark_room_removed(&self, room_id: &str) -> Result<usize, AppError> {
        let follow_removed = {
            let gate = self.room_start_gate(room_id);
            let _commit = gate.commit.lock().await;
            let follow_removed = self.db.delete_room(room_id)?;
            gate.removed_generation.fetch_add(1, Ordering::SeqCst);
            follow_removed
        };
        // 即使还有记录在收尾，也立刻丢弃该房滚动记录与待启动请求，避免重新加入时接续旧场。
        self.rolling_restarts
            .lock()
            .expect("滚动重建记录被污染")
            .clear_room(room_id);
        self.scene_starts.remove_room(room_id);
        self.purge_room_state(room_id);
        Ok(follow_removed)
    }

    /// 房间被移除后清理该房间在录制侧的全部内存状态（F-63.3）。
    ///
    /// 仍在录制 / 开录 / 收尾中的房间不能动；锁只在 map 独自持有
    /// （`Arc::strong_count == 1`）时移除，避免打断正在等待的互斥锁。
    pub fn purge_room_state(&self, room_id: &str) {
        let active = {
            self.inner
                .lock()
                .expect("录制状态被污染")
                .contains_key(room_id)
        };
        let starting = {
            self.starting
                .lock()
                .expect("开录标记被污染")
                .attempts
                .contains_key(room_id)
        };
        let finalizing = {
            self.finalizing
                .lock()
                .expect("收尾标记被污染")
                .contains(room_id)
        };
        let pending_finalize = self
            .pending_capture_closes
            .lock()
            .expect("待复核交接表被污染")
            .values()
            .any(|pending| pending.room_id() == room_id);
        if active || starting || finalizing || pending_finalize {
            return;
        }
        self.title_results.lock().unwrap().remove(room_id);
        self.failures
            .lock()
            .expect("失败状态被污染")
            .remove(room_id);
        self.errors.lock().expect("错误状态被污染").remove(room_id);
        self.detect_errors
            .lock()
            .expect("检测错误状态被污染")
            .remove(room_id);
        self.suppressed
            .lock()
            .expect("停录标记被污染")
            .remove(room_id);
        self.ended.lock().expect("结束标记被污染").remove(room_id);
        self.offline_stops
            .lock()
            .expect("离线停录标记被污染")
            .remove(room_id);
        self.offline_seen
            .lock()
            .expect("离线标记被污染")
            .remove(room_id);
        self.hard_failures
            .lock()
            .expect("硬失败状态被污染")
            .remove(room_id);
        self.start_failures
            .lock()
            .expect("开录失败状态被污染")
            .remove(room_id);
        self.start_epochs
            .lock()
            .expect("开录取消代次被污染")
            .remove(room_id);
        self.pending_stop
            .lock()
            .expect("停录标记被污染")
            .remove(room_id);
        self.upgrading_rooms
            .lock()
            .expect("升级标记被污染")
            .remove(room_id);
        {
            let mut rolling = self.rolling_restarts.lock().expect("滚动重建记录被污染");
            rolling.clear_room(room_id);
            rolling.prune_expired(self.mono_now_ms());
        }
        {
            let mut start_locks = self.start_locks.lock().expect("开录锁被污染");
            if start_locks
                .get(room_id)
                .is_some_and(|gate| Arc::strong_count(gate) == 1)
            {
                start_locks.remove(room_id);
            }
        }
        {
            let mut upgrade_locks = self.upgrade_locks.lock().expect("升级锁被污染");
            if upgrade_locks
                .get(room_id)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                upgrade_locks.remove(room_id);
            }
        }
        self.scene_starts.remove_room(room_id);
        tracing::debug!(room_id, "已清理房间录制内存状态");
    }

    #[cfg(test)]
    fn check_room_start(
        &self,
        room_id: &str,
        gate: &RoomStartGate,
        generation: u64,
        automatic: bool,
    ) -> Result<RoomRecord, AppError> {
        self.check_room_start_with_title(room_id, gate, generation, automatic, None)
    }

    fn check_room_start_with_title(
        &self,
        room_id: &str,
        gate: &RoomStartGate,
        generation: u64,
        automatic: bool,
        title_override: Option<&str>,
    ) -> Result<RoomRecord, AppError> {
        if gate.removed_generation.load(Ordering::SeqCst) != generation
            || self.db.room_removed(room_id)?
        {
            return Err(AppError::User("房间已移除".into()));
        }
        let mut fresh = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| AppError::User("房间不存在".into()))?;
        if automatic {
            if !monitor_start_allowed(false, fresh.monitor_paused) {
                return Err(AppError::User("房间已移除或监控已暂停".into()));
            }
            if !fresh.auto_record {
                return Err(AppError::User("自动录制已关闭".into()));
            }
            if crate::settings::load(&self.db).monitor_interval_sec == 0 {
                return Err(AppError::User("自动检测已关闭".into()));
            }
        }
        // 自动与手动都只认本场可信标题；库中旧标题只供展示，不能用于规则或路径。
        // 没有可信标题时保留空串，由文件名渲染器仅替换模板里的 {title}。
        fresh.title = match title_override {
            Some(title) => {
                let title = title.trim();
                if title.is_empty()
                    || matches!(
                        title,
                        "-" | "--" | "—" | "null" | "undefined" | "N/A" | "n/a"
                    )
                {
                    String::new()
                } else {
                    title.to_string()
                }
            }
            None => crate::monitor::evidence::committed_title(room_id).unwrap_or_default(),
        };
        if automatic {
            let title = fresh.title.as_str();
            if title.is_empty()
                && scene_start::scene_keywords_active(&fresh)
                && !scene_start::title_allows_missing(&fresh)
            {
                return Err(AppError::StartDeferred("等待确认本场标题".into()));
            }
            if !crate::monitor::auto_record_allowed(&fresh, title) {
                return Err(AppError::User("直播标题不符合自动录制规则".into()));
            }
        }
        Ok(fresh)
    }

    /// 以最新落库的 RoomRecord 为基础解析本场开录设置（含单房间覆盖）。
    fn effective_start_settings(
        &self,
        room: &RoomRecord,
    ) -> (
        omnirec_ipc::Settings,
        u32,
        StreamPrefs,
        SplitPolicy,
        crate::post::PostConfig,
    ) {
        // 开录时现取设置：画质/格式/编码偏好与分割策略只影响新会话，
        // 正在录的这一场不会因为用户中途改设置而换档（A3）。
        let mut settings = crate::settings::load(&self.db);
        // Apply the room capability before computing handoff fingerprints, post
        // processing options and recovery state. Leave global settings untouched.
        if room.platform == "soop" {
            settings.record_danmaku = false;
            settings.record_danmaku_auto_ass = false;
        }
        // 单房间分片覆盖：Some 时覆盖全局；0 表示关闭该项。
        if let Some(value) = room.split_max_duration_sec {
            settings.split_max_duration_sec = value.clamp(0, u32::MAX as i64) as u32;
        }
        if let Some(value) = room.split_max_size_mb {
            settings.split_max_size_mb = value.clamp(0, u32::MAX as i64) as u32;
        }
        let record_qn =
            crate::settings::effective_record_qn(settings.default_record_qn, room.record_qn);
        let prefs = StreamPrefs::from_settings(&settings, record_qn);
        let split = SplitPolicy::from_settings(&settings, &room.platform);
        let post = crate::post::PostConfig::from_settings(&settings);
        (settings, record_qn, prefs, split, post)
    }

    fn has_pending_stop(&self, room_id: &str) -> bool {
        self.pending_stop
            .lock()
            .expect("停录标记被污染")
            .contains_key(room_id)
    }

    fn auto_recording_disabled(&self, room_id: &str) -> bool {
        !self
            .db
            .get_room(room_id)
            .ok()
            .flatten()
            .is_some_and(|room| room.auto_record)
    }

    /// 弹幕落盘与视频同名，只换扩展名；后处理阶段按这个约定找旁挂文件。
    fn attach_danmaku_writer(
        &self,
        room: &RoomRecord,
        path: &Path,
        settings: &omnirec_ipc::Settings,
    ) -> (Option<Arc<RecordWriter>>, Option<String>, PathBuf, bool) {
        let danmaku_path = path.with_extension("jsonl");
        let danmaku = self
            .danmaku
            .as_ref()
            .filter(|_| settings.record_danmaku && crate::danmaku::supports(room))
            .and_then(|hub| {
                hub.attach_record(
                    room,
                    &danmaku_path,
                    crate::danmaku::RecordRules::new(
                        settings.record_danmaku_gift,
                        settings.record_danmaku_super_chat,
                        settings.record_danmaku_guard,
                    ),
                )
            });
        let chat_create_failed = settings.record_danmaku
            && self.danmaku.is_some()
            && danmaku.is_none()
            && crate::danmaku::supports(room);
        if chat_create_failed {
            tracing::warn!(path = %danmaku_path.display(), "弹幕文件创建失败，本场只录视频");
        }
        let danmaku_path_text = danmaku.as_ref().map(|_| danmaku_path.display().to_string());
        // 录制开始即快照全局外观：之后改设置/面板临时覆盖都不影响本场录像。
        if danmaku.is_some() {
            let profile = crate::settings::load_danmaku_profile(&self.db);
            if let Err(err) = crate::postprocess::write_profile_sidecar(&danmaku_path, &profile) {
                tracing::warn!(
                    path = %danmaku_path.display(),
                    %err,
                    "弹幕外观快照写入失败，ASS 将回退默认样式"
                );
            }
        }
        (danmaku, danmaku_path_text, danmaku_path, chat_create_failed)
    }

    fn detach_danmaku_writer(&self, room_id: &str, danmaku: Option<&Arc<RecordWriter>>) {
        if let (Some(hub), Some(writer)) = (self.danmaku.as_ref(), danmaku) {
            hub.detach_record(room_id, writer);
        }
    }

    /// 清理未确认媒体的试启动：先收进程，再摘弹幕、删占位与空记录。
    async fn cleanup_trial(
        &self,
        room_id: &str,
        session_id: Option<&str>,
        path: &Path,
        danmaku_path: &Path,
        danmaku: Option<&Arc<RecordWriter>>,
        child: &mut Child,
    ) {
        let _ = child.start_kill();
        let _ = wait_exit(child, Duration::from_secs(2)).await;
        remove_pid_file(path);
        if let (Some(hub), Some(trial)) = (&self.danmaku, danmaku) {
            hub.handoff(room_id, trial, None);
        }
        self.detach_danmaku_writer(room_id, danmaku);
        let _ = std::fs::remove_file(path);
        if danmaku.is_some() {
            let _ = std::fs::remove_file(danmaku_path);
            let _ = std::fs::remove_file(crate::postprocess::danmaku_profile_path(danmaku_path));
        }
        for part in segment::collect_parts(path) {
            let _ = std::fs::remove_file(part);
        }
        timeline::Timeline::cleanup(path, None);
        if let Some(id) = session_id {
            if let Err(err) = self.db.delete_session(id) {
                tracing::warn!(%err, session_id = id, "清理未确认试启动会话失败");
            }
            // 任务中心的数据库分页可能先于本清理读到该试录行：登记丢弃标记后在后续快照隐藏。
            self.note_start_session_discarded(id);
        }
    }

    async fn start_inner(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room: &RoomRecord,
        auto_guard: Option<&AutoStartGuard>,
        scene: Option<scene_start::SceneStartContext>,
    ) -> Result<RecordingInfo, AppError> {
        let auto_epoch = auto_guard.map(|_| self.start_epoch(&room.id));
        self.start_inner_with_epoch(app, broker, room, auto_guard, scene, auto_epoch)
            .await
    }

    async fn start_inner_with_epoch(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room: &RoomRecord,
        auto_guard: Option<&AutoStartGuard>,
        scene: Option<scene_start::SceneStartContext>,
        auto_epoch: Option<u64>,
    ) -> Result<RecordingInfo, AppError> {
        let recheck = auto_guard.is_some();
        let auto_epoch = if recheck {
            Some(auto_epoch.unwrap_or_else(|| self.start_epoch(&room.id)))
        } else {
            None
        };
        if self.auto_start_cancelled(&room.id, auto_epoch) {
            return Err(AppError::User("自动录制已关闭".into()));
        }
        // 旧任务交接登记失败留下的现场先复核补交；成功后才能继续判断是否能开录。
        self.retry_capture_for(app, Some(&room.id)).await;
        // 先拿房间级开录锁，再复查状态；否则并发调用会各自拉起一个 ffmpeg 写同一个文件。
        let gate = self.room_start_gate(&room.id);
        let generation = gate.removed_generation.load(Ordering::SeqCst);
        let _gate = gate.serial.lock().await;
        if self.auto_start_cancelled(&room.id, auto_epoch) {
            return Err(AppError::User("自动录制已关闭".into()));
        }
        self.check_auto_start_guard(&room.id, auto_guard)?;
        // 取锁后重读最新规则与本场标题。后续检查也重读，避免在途更新后继续用旧快照。
        let mut fresh_room =
            self.check_room_start_with_title(&room.id, &gate, generation, recheck, None)?;
        if let Some(context) = scene.as_ref() {
            if !self.scene_context_valid(&room.id, context) {
                return Err(AppError::User("开录场次已变更".into()));
            }
            fresh_room.started_at = context.scene_started_at;
        }
        let room = &fresh_room;
        self.reject_suppressed_auto_start(&room.id, recheck)?;

        if let Some(existing) = self.active(&room.id) {
            if scene.is_some() {
                // 新场待启动遇到旧会话仍在录制/接管中：保留待启动请求，等旧会话安全交接收尾。
                tracing::debug!(room_id = %room.id, session_id = %existing.session_id, "新场待开录等待旧会话退出");
                return Err(AppError::StartDeferred("上一场正在收尾".into()));
            }
            tracing::debug!(room_id = %room.id, session_id = %existing.session_id, "房间已在录制，复用现有会话");
            return Ok(existing);
        }
        // A queued scene or command may have been waiting on the same room's
        // start lock when the previous attempt discovered a restriction.
        if recheck
            && (crate::soop_auth::awaiting_view(room) || crate::soop_auth::access_denied(room))
        {
            return Err(AppError::StartDeferred("等待 SOOP 录制授权".into()));
        }
        // 应用已经在退出：退出流程会收掉所有会话，此刻再起一条只会立刻被
        // 第二次收尾杀成 0 字节记录（C1）。
        if self.is_shutting_down() {
            tracing::info!(room_id = %room.id, "拒绝开录：应用正在退出");
            return Err(AppError::User("应用正在退出".into()));
        }
        // 交接登记仍未补交成功：暂缓开录并给出具体原因，不能绕过进程/数据库保护。
        if let Some(message) = self.pending_capture_message(&room.id) {
            tracing::debug!(room_id = %room.id, "拒绝开录：上一场交接登记待复核");
            return Err(AppError::StartDeferred(message));
        }
        // 上一场短交接尚未完成：它仍在释放开录许可前的临界区，不能重开（C4）。
        if self.is_finalizing(&room.id) {
            tracing::debug!(room_id = %room.id, "拒绝开录：上一场仍在收尾");
            return Err(AppError::StartDeferred("上一场正在收尾".into()));
        }
        if self.db.room_has_unclosed_recording(&room.id, None)? {
            return Err(AppError::StartDeferred(
                "上一场录制尚未确认退出，请恢复录像目录后重新启动".into(),
            ));
        }
        if self.cooling_down(&room.id) {
            tracing::warn!(room_id = %room.id, "拒绝开录：该房间连续录制失败，仍在冷却");
            return Err(AppError::User("该房间连续录制失败，已暂停自动重试".into()));
        }
        // 连续失败冷却（R6/R7）只拦自动开录：用户手动点「录制」说明他知道源可能有问题，
        // 硬拦 5 分钟反而像功能坏了；这里只记一条日志，让 ffmpeg 去试。
        if self.in_failure_cooldown(&room.id) {
            if recheck {
                return Err(AppError::User("该房间连续录制失败，已暂停自动重试".into()));
            }
            tracing::info!(room = %room.host_name, "手动开录，忽略连续失败冷却");
        }
        let live_started_source = scene.as_ref().map_or_else(
            || crate::monitor::evidence::session_started_source(&room.id, room.started_at),
            |context| context.scene_started_source,
        );
        // 开录时读到的是数据库快照。只有经过房态证据校验的在播结果可以切换场次。
        self.reject_rolling_limited_auto_start(&room.id, recheck)?;

        // 从这里开始算「开录在途」：停录请求要能穿过解析线路、拉起 ffmpeg 这段窗口（C5）。
        let mut slot = self.begin_start(&room.id);
        slot.notify = Some(app.clone());
        self.broadcast_room(app, &room.id);
        if self.is_shutting_down() {
            return Err(AppError::User("应用正在退出".into()));
        }
        self.reject_suppressed_auto_start(&room.id, recheck)?;

        // 自动开录请求在进入在途前后都可能被关闭；代次在发起时记录，重新开启后
        // 旧请求仍然是过期代次，不能复活接管。
        if let Some(epoch) = auto_epoch {
            if self.is_start_cancelled(&room.id, epoch) || self.auto_recording_disabled(&room.id) {
                tracing::info!(room = %room.host_name, "开录在途时自动录制已关闭，取消本次开录");
                return Err(AppError::User("自动录制已关闭".into()));
            }
        }

        // 磁盘写满会让 ffmpeg 直接退出，还会把系统拖死，所以先拦一道。
        // can_start 是开录门槛，is_low 是录制红线：两个都得过，
        // 否则「已有录制被红线停掉、监控又立刻重新开录」会变成反复起停。
        let media_root = self.media_root();
        let disk_root = media_root.clone();
        let (can_start, low) = tokio::task::spawn_blocking(move || {
            (disk::can_start(&disk_root), disk::is_low(&disk_root))
        })
        .await
        .unwrap_or((false, true));
        if !can_start || low {
            let message_root = media_root.clone();
            let message =
                tokio::task::spawn_blocking(move || disk::start_blocked_message(&message_root))
                    .await
                    .unwrap_or_else(|_| "磁盘空间不足".to_string());
            tracing::warn!(
                room_id = %room.id,
                media_root = %media_root.display(),
                can_start,
                low,
                "拒绝开录：磁盘空间不足"
            );
            self.set_error(&room.id, message.clone());
            self.broadcast_room(app, &room.id);
            return Err(AppError::User(message));
        }

        let (settings, mut record_qn, mut prefs, split, post) = self.effective_start_settings(room);
        let mut preferred = room.record_line.clone();
        if let Some(context) = scene.as_ref() {
            if !self.scene_context_valid(&room.id, context) {
                return Err(AppError::User("开录场次已变更".into()));
            }
        }
        self.check_auto_start_guard(&room.id, auto_guard)?;
        let reference = crate::monitor::room_ref(room);
        let mut attempts = 0;
        let mut reroute_left = true;
        let mut fresh = false;
        // 仅在“同一份已成功取到的 routed 计划”下暂存候选预算供下一轮继续剩余候选；
        // 重新取流（fresh/换出口）时保持 None 并创建新 run。
        let mut resume_candidate: Option<(
            crate::broker::RoutedPlan,
            crate::broker::MediaCandidateRun,
        )> = None;

        let mut tried_media = false;
        'launch: loop {
            let continuing_plan = resume_candidate.is_some();
            if !continuing_plan {
                if attempts == 3 {
                    return Err(AppError::User(
                        crate::i18n::text(
                            "登录状态正在变更，请稍后重试录制",
                            "The sign-in state is changing. Try recording again shortly.",
                        )
                        .into(),
                    ));
                }
                attempts += 1;
            }
            let started_generation = crate::credential::generation(&room.platform);
            let outcome = if scene.is_some() {
                acquire_scene_media_once(
                    broker,
                    &room.id,
                    &reference,
                    preferred.as_deref(),
                    prefs,
                    true,
                    false,
                    resume_candidate.take(),
                    None,
                    room.started_at,
                )
                .await
            } else {
                acquire_media_once_for_scene(
                    broker,
                    &room.id,
                    &reference,
                    preferred.as_deref(),
                    prefs,
                    fresh,
                    resume_candidate.take(),
                    None,
                    room.started_at,
                )
                .await
            };
            let latest_room =
                self.check_room_start_with_title(&room.id, &gate, generation, recheck, None)?;
            if let Some(context) = scene.as_ref() {
                if !self.scene_context_valid(&room.id, context) {
                    return Err(AppError::User("开录场次已变更".into()));
                }
            }
            self.check_auto_start_guard(&room.id, auto_guard)?;
            if self.auto_start_cancelled(&room.id, auto_epoch) {
                return Err(AppError::User("自动录制已关闭".into()));
            }
            let routed = match &outcome {
                AcquireOutcome::Ready(media) => Some(&media.routed),
                AcquireOutcome::Failed(err)
                    if room.platform == "soop"
                        && err.code() == "soop_login"
                        && crate::soop_auth::account_blocked() =>
                {
                    return Err(crate::soop_auth::required());
                }
                _ => None,
            };
            let Some(credential_generation) = launch_generation(
                started_generation,
                routed,
                crate::credential::generation(&room.platform),
            ) else {
                continue 'launch;
            };
            let latest = self
                .db
                .get_room(&room.id)?
                .ok_or_else(|| AppError::User("房间不存在".into()))?;
            let (_, qn, current, _, _) = self.effective_start_settings(&latest);
            if prefs != current || preferred != latest.record_line {
                prefs = current;
                record_qn = qn;
                preferred = latest.record_line;
                match outcome {
                    AcquireOutcome::Ready(a) => {
                        resume_candidate = Some((a.routed, a.candidates));
                    }
                    AcquireOutcome::StreamNotReady { message } => {
                        return Err(AppError::Platform {
                            code: if tried_media {
                                "media_unavailable"
                            } else {
                                "stream_not_ready"
                            },
                            message,
                        });
                    }
                    _ => {}
                }
                fresh = true;
                continue 'launch;
            }
            let acquired = match outcome {
                AcquireOutcome::Ready(acquired) => *acquired,
                AcquireOutcome::Blocked { code, message, .. } => {
                    tracing::warn!(room_id = %room.id, room = %room.host_name, code, %message, "开录被代理阻断");
                    return Err(AppError::Platform {
                        code,
                        message: proxy_block_message(code).to_string(),
                    });
                }
                AcquireOutcome::Transient { code, message } => {
                    if reroute_left {
                        reroute_left = false;
                        fresh = true;
                        attempts = 0;
                        tracing::info!(room_id = %room.id, code, %message, "开录临时代理失败，重新取流安全换线一次");
                        continue 'launch;
                    }
                    tracing::warn!(room_id = %room.id, code, %message, "开录解析线路失败");
                    return Err(AppError::Platform {
                        code,
                        message: proxy_block_message(code).to_string(),
                    });
                }
                AcquireOutcome::StreamNotReady { message } => {
                    tracing::debug!(
                        room_id = %room.id,
                        room = %room.host_name,
                        %message,
                        "在播响应暂未生成播放地址"
                    );
                    return Err(AppError::Platform {
                        code: if tried_media {
                            "media_unavailable"
                        } else {
                            "stream_not_ready"
                        },
                        message,
                    });
                }
                AcquireOutcome::Failed(err) => {
                    tracing::warn!(room_id = %room.id, room = %room.host_name, error = %err, "开录解析线路失败");
                    return Err(err);
                }
            };
            tried_media = true;
            let candidate = acquired.candidate.clone();
            let line = acquired.group_name.clone();
            let actual_qn = candidate_qn(&candidate);
            let egress_key = route_egress_key(&acquired.routed.route);
            let started_at = crate::db::now_ts();
            let path = session_path(
                &media_root,
                &crate::filename::NameParts {
                    platform_id: &room.platform,
                    platform: platform_label(&room.platform),
                    host: &room.host_name,
                    title: &latest_room.title,
                    area: room.area_name.as_deref().unwrap_or(""),
                    room_key: &room.room_key,
                    qn: if actual_qn > 0 { actual_qn } else { record_qn },
                },
                started_at,
                crate::post::source_extension(candidate.format, candidate.codec),
                &self.naming(),
            );
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|err| AppError::from_io(err, parent))?;
            }
            let binary = ffmpeg::recording_binary().await;
            // 提交与启动互斥：只覆盖复查与拉起这段窗口，试启动等待期间不持有写锁。
            let spawned: SpawnedAttempt = {
                // 守卫必须在整个提交/拉起块内存活：阻止退出收尾持写锁与房间移除提交穿插。
                let _launch = self.child_launches.read().await;
                let _commit = gate.commit.lock().await;
                self.check_room_start_with_title(&room.id, &gate, generation, recheck, None)?;
                self.reject_suppressed_auto_start(&room.id, recheck)?;
                if let Some(context) = scene.as_ref() {
                    if !self.scene_context_valid(&room.id, context) {
                        return Err(AppError::User("开录场次已变更".into()));
                    }
                }
                self.check_auto_start_guard(&room.id, auto_guard)?;
                if self.auto_start_cancelled(&room.id, auto_epoch) {
                    return Err(AppError::User("自动录制已关闭".into()));
                }
                if self.is_shutting_down() {
                    return Err(AppError::User("应用正在退出".into()));
                }
                let result = launch_recording(
                    &binary,
                    &room.platform,
                    credential_generation,
                    &path,
                    &acquired.media,
                    split.segment_secs,
                    || {
                        // stop() 写入 suppressed 不经过 commit 锁：拉起 ffmpeg 前最后复查一次（F-63.2）。
                        self.reject_suppressed_auto_start(&room.id, recheck)?;
                        self.reject_rolling_limited_auto_start(&room.id, recheck)
                    },
                )
                .inspect_err(|err| tracing::warn!(room_id = %room.id, %err, "提交录制启动失败"))?;
                match result {
                    Some(spawned) => spawned,
                    None => continue 'launch,
                }
            };
            let (spawned_path, mut child, progress, stderr_tail): SpawnedAttempt = spawned;
            let path = spawned_path;
            if let Err(err) = write_pid_file(&path, child.id()) {
                let _ = child.start_kill();
                let _ = wait_exit(&mut child, Duration::from_secs(2)).await;
                remove_pid_file(&path);
                if path.metadata().is_ok_and(|m| m.len() == 0) {
                    let _ = tokio::fs::remove_file(&path).await;
                }
                return Err(AppError::from_io(err, pid_file(&path)));
            }
            let (danmaku, danmaku_path_text, danmaku_path, chat_create_failed) =
                self.attach_danmaku_writer(room, &path, &settings);
            let writer_start_ms = danmaku
                .as_ref()
                .map(|writer| writer.started_epoch_ms())
                .unwrap_or_else(|| started_at.saturating_mul(1000));
            let session_id = uuid::Uuid::new_v4().to_string();
            // 建行前先关联到本次开录尝试：任务中心据此隐藏未确认试录行、只展示一个占位。
            self.note_start_session_created(&room.id, &session_id);
            let quality_history = vec![QualitySegment {
                at: started_at,
                qn: actual_qn,
                quality: candidate.name.clone(),
                line: line.clone(),
            }];
            let created = self.db.create_recording_session(
                &RecordSession {
                    id: session_id.clone(),
                    room_id: room.id.clone(),
                    started_at,
                    ended_at: None,
                    status: "recording".into(),
                    media_kind: omnirec_ipc::MediaKind::Recording,
                    reason: None,
                    file_path: Some(path.display().to_string()),
                    file_size: 0,
                    duration_ms: 0,
                    quality: Some(candidate.name.clone()),
                    video_width: None,
                    video_height: None,
                    output_mixed_dimensions: None,
                    quality_history: quality_history.clone(),
                    line: Some(line.clone()),
                    error: None,
                    danmaku_path: danmaku_path_text.clone(),
                    danmaku_count: 0,
                    source_path: Some(path.display().to_string()),
                    post_mode: post.mode.clone(),
                    post_state: crate::post::STATE_RECORDING.to_string(),
                    source_deleted: false,
                    post_error: None,
                    burn_path: None,
                    burn_state: "none".into(),
                    burn_error: None,
                    group_id: None,
                    clip_index: 0,
                },
                settings.record_danmaku_auto_ass && crate::danmaku::supports(room),
            );
            if let Err(err) = created {
                tracing::error!(
                    room_id = %room.id,
                    room = %room.host_name,
                    session_id = %session_id,
                    file = %path.display(),
                    error = %err,
                    "创建录制会话失败，回收 ffmpeg 与占位文件"
                );
                self.cleanup_trial(
                    &room.id,
                    None,
                    &path,
                    &danmaku_path,
                    danmaku.as_ref(),
                    &mut child,
                )
                .await;
                return Err(AppError::Internal(err.to_string()));
            }

            // 试启动：必须有真实进度和分片增长才发布开录，不能只看文件头。
            let trial_started = Instant::now();
            let mut exit_status = None;
            let mut failure_code = None;
            let mut abort = None;
            let mut confirmed_now = false;
            let mut trial_early_exit = false;
            loop {
                if self.is_shutting_down() {
                    abort = Some("exit");
                    break;
                }
                if self.auto_start_cancelled(&room.id, auto_epoch)
                    || (recheck && self.auto_recording_disabled(&room.id))
                {
                    abort = Some("auto_off");
                    break;
                }
                if self.has_pending_stop(&room.id) {
                    abort = Some("stopped");
                    break;
                }
                if self.room_removed(&room.id) {
                    abort = Some("removed");
                    break;
                }
                if let Some(context) = scene.as_ref() {
                    if !self.scene_context_valid(&room.id, context) {
                        abort = Some("scene");
                        break;
                    }
                }
                if self.check_auto_start_guard(&room.id, auto_guard).is_err() {
                    abort = Some("scene");
                    break;
                }
                if let Ok(Some(status)) = child.try_wait() {
                    exit_status = Some(status);
                    failure_code = acquired.media.failure();
                    trial_early_exit = true;
                    // 首包缓存可能在两次轮询之间全部写完并正常 EOF。已有真实进度与分片时
                    // 仍交给同场 watcher 复核，不能直接当成开录失败而结束。
                    if status.success() && failure_code.is_none() {
                        let first = path.clone();
                        let bytes =
                            tokio::task::spawn_blocking(move || segment::parts_total(&first))
                                .await
                                .unwrap_or_default();
                        confirmed_now = media_write_valid(progress.elapsed_ms(), bytes, 0);
                    }
                    break;
                }
                let probe_path = path.clone();
                let bytes = tokio::task::spawn_blocking(move || segment::parts_total(&probe_path))
                    .await
                    .unwrap_or(0);
                if progress.elapsed_ms() > 0 && bytes > 0 {
                    confirmed_now = true;
                    break;
                }
                if recording_trial_expired(
                    trial_started.elapsed(),
                    &acquired.media,
                    acquired.candidates.deadline(),
                ) {
                    trial_early_exit = true;
                    let _ = child.start_kill();
                    exit_status = wait_exit(&mut child, Duration::from_secs(2)).await;
                    failure_code = acquired.media.failure();
                    break;
                }
                tokio::time::sleep(TRIAL_POLL).await;
            }
            // 正式接管前的最后一次异步等待只有分片扫描；扫描结束后立即同步复查
            // 规则、最新标题、取消状态与场次护栏，再决定取消或接管，避免扫描期间
            // 已生效的标题/设置被漏掉。
            let mut init_scan = PartScan::default();
            if abort.is_none() && confirmed_now {
                let scan_path = path.clone();
                init_scan = tokio::task::spawn_blocking(move || scan_parts(&scan_path))
                    .await
                    .unwrap_or_default();
            }
            let commit = gate.commit.lock().await;
            let mut title_abort: Option<AppError> = None;
            let mut final_title = room.title.clone();
            let mut final_room: Option<RoomRecord> = None;
            if abort.is_none() {
                if let Some(context) = scene.as_ref() {
                    if !self.scene_context_valid(&room.id, context) {
                        abort = Some("scene");
                    }
                }
            }
            if abort.is_none() && self.check_auto_start_guard(&room.id, auto_guard).is_err() {
                abort = Some("scene");
            }
            if abort.is_none() && self.auto_start_cancelled(&room.id, auto_epoch) {
                abort = Some("auto_off");
            }
            if abort.is_none() && recheck && self.auto_recording_disabled(&room.id) {
                abort = Some("auto_off");
            }
            if abort.is_none() && self.has_pending_stop(&room.id) {
                abort = Some("stopped");
            }
            if abort.is_none() && self.room_removed(&room.id) {
                abort = Some("removed");
            }
            if abort.is_none() && self.is_shutting_down() {
                abort = Some("exit");
            }
            // 换场调度可能已经因为最新标题被撤销，仍须识别为规则取消并保留可恢复试片。
            if abort.is_none()
                || (abort == Some("scene")
                    && recheck
                    && self.check_auto_start_guard(&room.id, auto_guard).is_ok())
            {
                match self.check_room_start_with_title(&room.id, &gate, generation, recheck, None) {
                    Ok(checked) => {
                        final_title = checked.title.clone();
                        final_room = Some(checked);
                    }
                    Err(err) => {
                        let reason = if recheck {
                            match &err {
                                AppError::StartDeferred(message)
                                    if message == "等待确认本场标题" =>
                                {
                                    "title_wait"
                                }
                                AppError::User(message)
                                    if message == "直播标题不符合自动录制规则" =>
                                {
                                    "title_rule"
                                }
                                AppError::User(message)
                                    if message == "自动录制已关闭"
                                        || message == "自动检测已关闭" =>
                                {
                                    "auto_off"
                                }
                                AppError::User(message)
                                    if message == "房间已移除" || message == "房间不存在" =>
                                {
                                    "removed"
                                }
                                _ => "scene",
                            }
                        } else if matches!(
                            &err,
                            AppError::User(message)
                                if message == "房间已移除" || message == "房间不存在"
                        ) {
                            "removed"
                        } else {
                            "scene"
                        };
                        abort = Some(reason);
                        if matches!(reason, "title_wait" | "title_rule") {
                            title_abort = Some(err);
                        }
                    }
                }
            }
            // room_set_auto_record 同样持有 gate.commit。上方最终检查到正式挂入
            // active 已由这把房间锁保护，清理试片和等待进程退出前先释放它。
            if let Some(reason) = abort {
                drop(commit);
                if matches!(reason, "title_rule" | "title_wait") {
                    let title_error = title_abort.unwrap_or_else(|| {
                        if reason == "title_wait" {
                            AppError::StartDeferred("等待确认本场标题".into())
                        } else {
                            AppError::User("直播标题不符合自动录制规则".into())
                        }
                    });
                    // 先停止本次试拉并确认退出；已有有效或可恢复媒体时不得清理现场。
                    if exit_status.is_none() {
                        let _ = child.start_kill();
                        exit_status = wait_exit(&mut child, Duration::from_secs(2)).await;
                    }
                    let probe_path = path.clone();
                    let scan =
                        tokio::task::spawn_blocking(move || segment::try_parts_total(&probe_path))
                            .await
                            .unwrap_or_else(|_| Err(std::io::Error::other("scan task failed")));
                    let (bytes, scan_known) = match scan {
                        Ok(bytes) => (bytes, true),
                        Err(_) => (0, false),
                    };
                    let keep_media = exit_status.is_none()
                        || !scan_known
                        || confirmed_now
                        || bytes > RECOVERABLE_TRIAL_BYTES
                        || media_write_valid(progress.elapsed_ms(), bytes, 0);
                    if keep_media {
                        // 保留本次媒体、时间轴与弹幕，按现有安全收尾流程处理；
                        // 不发布开录成功通知，也不计入开录失败。
                        if let (Some(hub), Some(writer)) = (&self.danmaku, &danmaku) {
                            hub.detach_capture(&room.id, writer);
                        }
                        let scan_path = path.clone();
                        let recovered_scan =
                            tokio::task::spawn_blocking(move || scan_parts(&scan_path))
                                .await
                                .unwrap_or_default();
                        let mut timeline = timeline::Timeline::default();
                        timeline.set_session(&session_id);
                        timeline.update(&path, writer_start_ms, 0, &progress);
                        timeline.note_part(recovered_scan.part_or(0));
                        let media_duration_ms = Some(timeline.duration_ms());
                        let target_quality = target_quality_label(
                            &acquired.routed.qualities,
                            record_qn,
                            &candidate.name,
                        );
                        let recording = RecordingInfo {
                            saved_codec: None,
                            saved_source_format: None,
                            saved_line: preferred.clone(),
                            restore_stage: None,
                            restore_reason: None,
                            restore_attempts: 0,
                            task_elapsed_base_ms: 0,
                            task_id: None,
                            quality_state: None,
                            room_id: room.id.clone(),
                            session_id: session_id.clone(),
                            file_path: path.display().to_string(),
                            started_at,
                            quality: candidate.name.clone(),
                            line: line.clone(),
                            codec: if confirmed_now {
                                candidate_codec_string(candidate.codec)
                            } else {
                                None
                            },
                            source_format: confirmed_now
                                .then(|| candidate.format.as_str().to_string()),
                            video_width: None,
                            video_height: None,
                            target_qn: record_qn,
                            target_quality,
                            phase: "recording".into(),
                            waiting_reason: None,
                            waiting_since_ms: None,
                            deadline_ms: None,
                            media_duration_ms,
                        };
                        let preserved_title = crate::monitor::evidence::committed_title(&room.id)
                            .unwrap_or_else(|| room.title.clone());
                        let entry = ActiveAssemble {
                            quality_ranks: acquired.routed.qualities.clone(),
                            cdn: candidate.attrs.get("cdn").cloned(),
                            recording,
                            child,
                            stop_reason: Some("title_cancelled".to_owned()),
                            started: trial_started,
                            host_name: room.host_name.clone(),
                            danmaku,
                            chat_create_failed,
                            live_started_at: room.started_at,
                            live_started_source,
                            qn: actual_qn,
                            target_qn: record_qn,
                            plan_qn: record_qn,
                            quality_history,
                            line: preferred.clone(),
                            prefs,
                            codec: candidate.codec,
                            format: candidate.format,
                            split,
                            title: preserved_title,
                            title_changes: Vec::new(),
                            stderr_tail,
                            post,
                            auto_ass: settings.record_danmaku_auto_ass
                                && crate::danmaku::supports(room),
                            notify_live: room.notify_live.unwrap_or(true),
                            notify_error: room.notify_error.unwrap_or(true),
                            platform: room.platform.clone(),
                            timeline,
                            progress,
                            first_part: 0,
                            media_input: Some(acquired.media.clone()),
                            writer_start_ms,
                            media_baseline_bytes: 0,
                            process_media: confirmed_now,
                            confirmed_media: confirmed_now,
                            gap_open: false,
                            wait: None,
                            egress_key,
                            backup_summary: None,
                        }
                        .into_active();
                        self.inner
                            .lock()
                            .expect("录制状态被污染")
                            .insert(room.id.clone(), entry);
                        let rec = Arc::clone(self);
                        let app_handle = app.clone();
                        let room_id = room.id.clone();
                        let session = session_id.clone();
                        let status = exit_status.unwrap_or_default();
                        tauri::async_runtime::spawn(async move {
                            let finished = rec
                                .finalize(
                                    &app_handle,
                                    &room_id,
                                    &session,
                                    status,
                                    Some("title_cancelled".to_owned()),
                                    false,
                                    false,
                                )
                                .await;
                            if !finished {
                                // 进程未确认退出时 active 已放回，交 watcher 继续核实并重试收尾。
                                rec.spawn_watcher(app_handle.clone(), room_id, session);
                            }
                        });
                        tracing::info!(
                            room_id = %room.id,
                            reason,
                            "标题不符合规则，已停止本次启动；已保留可恢复媒体交安全收尾"
                        );
                        return Err(title_error);
                    }
                    self.cleanup_trial(
                        &room.id,
                        Some(&session_id),
                        &path,
                        &danmaku_path,
                        danmaku.as_ref(),
                        &mut child,
                    )
                    .await;
                    tracing::info!(
                        room_id = %room.id,
                        reason,
                        "标题不符合规则，已停止本次启动；已清理无媒体试启动"
                    );
                    return Err(title_error);
                }
                self.cleanup_trial(
                    &room.id,
                    Some(&session_id),
                    &path,
                    &danmaku_path,
                    danmaku.as_ref(),
                    &mut child,
                )
                .await;
                let message = match reason {
                    "exit" => "应用正在退出",
                    "auto_off" => "自动录制已关闭",
                    "stopped" => "录制已停止",
                    "scene" => "开录场次已变更",
                    _ => "房间已移除",
                };
                tracing::info!(room_id = %room.id, reason, "试启动被取消，已回收无媒体会话");
                return Err(AppError::User(message.into()));
            }
            if !confirmed_now {
                drop(commit);
                let denied = note_recording_denial(broker, &room.id, &acquired.media, &stderr_tail);
                let code = failure_code.map(static_proxy_code);
                let transient =
                    code.is_some_and(|raw| proxy_code_class(raw) == CodeClass::Transient);
                let wait_kind = code.and_then(wait_kind_for_code);
                let probe_path = path.clone();
                let bytes = tokio::task::spawn_blocking(move || segment::parts_total(&probe_path))
                    .await
                    .unwrap_or(0);
                if (bytes > RECOVERABLE_TRIAL_BYTES
                    || media_write_valid(progress.elapsed_ms(), bytes, 0))
                    && !self.room_removed(&room.id)
                    && !self.is_shutting_down()
                {
                    // 已写出足量数据但未能确认有效进度：保留现场交正常收尾，避免误删可用媒体。
                    if exit_status.is_none() {
                        let _ = child.start_kill();
                        exit_status = wait_exit(&mut child, Duration::from_secs(2)).await;
                    }
                    let status = exit_status.unwrap_or_default();
                    let target_quality = target_quality_label(
                        &acquired.routed.qualities,
                        record_qn,
                        &candidate.name,
                    );
                    let recording = RecordingInfo {
                        saved_codec: None,
                        saved_source_format: None,
                        saved_line: preferred.clone(),
                        restore_stage: None,
                        restore_reason: None,
                        restore_attempts: 0,
                        task_elapsed_base_ms: 0,
                        task_id: None,
                        quality_state: None,
                        room_id: room.id.clone(),
                        session_id: session_id.clone(),
                        file_path: path.display().to_string(),
                        started_at,
                        quality: candidate.name.clone(),
                        line: line.clone(),
                        codec: None,
                        source_format: None,
                        video_width: None,
                        video_height: None,
                        target_qn: record_qn,
                        target_quality,
                        phase: "recording".into(),
                        waiting_reason: None,
                        waiting_since_ms: None,
                        deadline_ms: None,
                        media_duration_ms: None,
                    };
                    let entry = ActiveAssemble {
                        quality_ranks: acquired.routed.qualities.clone(),
                        cdn: candidate.attrs.get("cdn").cloned(),
                        recording,
                        child,
                        stop_reason: None,
                        started: trial_started,
                        host_name: room.host_name.clone(),
                        danmaku,
                        chat_create_failed,
                        live_started_at: room.started_at,
                        live_started_source,
                        qn: actual_qn,
                        target_qn: record_qn,
                        plan_qn: record_qn,
                        quality_history,
                        line: preferred.clone(),
                        prefs,
                        codec: candidate.codec,
                        format: candidate.format,
                        split,
                        title: room.title.clone(),
                        title_changes: Vec::new(),
                        stderr_tail,
                        post,
                        auto_ass: settings.record_danmaku_auto_ass
                            && crate::danmaku::supports(room),
                        notify_live: room.notify_live.unwrap_or(true),
                        notify_error: room.notify_error.unwrap_or(true),
                        platform: room.platform.clone(),
                        timeline: timeline::Timeline::default(),
                        progress,
                        first_part: 0,
                        media_input: Some(acquired.media.clone()),
                        writer_start_ms,
                        media_baseline_bytes: 0,
                        process_media: false,
                        confirmed_media: false,
                        gap_open: false,
                        wait: None,
                        egress_key,
                        backup_summary: None,
                    }
                    .into_active();
                    self.inner
                        .lock()
                        .expect("录制状态被污染")
                        .insert(room.id.clone(), entry);
                    let rec = Arc::clone(self);
                    let app_handle = app.clone();
                    let room_id = room.id.clone();
                    let session = session_id.clone();
                    tauri::async_runtime::spawn(async move {
                        let reason = denied.then(|| "media_rejected".to_string());
                        let finished = rec
                            .finalize(
                                &app_handle,
                                &room_id,
                                &session,
                                status,
                                reason,
                                false,
                                false,
                            )
                            .await;
                        if !finished {
                            // 进程未确认退出时 active 已放回，交 watcher 继续核实并重试收尾。
                            rec.spawn_watcher(app_handle.clone(), room_id, session);
                        }
                    });
                    return Err(AppError::Ffmpeg(
                        "录制启动未确认有效媒体，已转入恢复收尾".into(),
                    ));
                }
                // 没有可恢复的媒体才清理试启动。受控流提前退出且无媒体时可换候选，
                // 磁盘异常、明确配置错误不能按空流处理。
                let empty_exit = trial_early_exit
                    && code.is_none()
                    && bytes == 0
                    && self.session_disk_status(&path).await == crate::disk::DiskStatus::Ready;
                self.cleanup_trial(
                    &room.id,
                    Some(&session_id),
                    &path,
                    &danmaku_path,
                    danmaku.as_ref(),
                    &mut child,
                )
                .await;
                if denied {
                    return Err(AppError::Platform {
                        code: "media_upstream",
                        message: "媒体源暂时拒绝访问，请稍后重试".into(),
                    });
                }
                if code == Some("media_busy") {
                    return Err(AppError::Platform {
                        code: "media_busy",
                        message: crate::i18n::text(
                            "本机媒体中转繁忙",
                            "The local media relay is busy.",
                        )
                        .into(),
                    });
                }
                let candidate_code = code
                    .filter(|raw| crate::broker::is_candidate_start_failure(raw))
                    .or_else(|| empty_exit.then_some("media_start_failed"));
                if let Some(raw) = candidate_code {
                    if acquired.routed.current() {
                        let mut candidates = acquired.candidates;
                        candidates.record_start_failure(raw);
                        resume_candidate = Some((acquired.routed, candidates));
                        tracing::warn!(room_id = %room.id, code = raw, "录制试启动候选失败，尝试同路由剩余合规候选");
                        continue 'launch;
                    }
                }
                if reroute_left && (transient || candidate_code.is_some()) {
                    reroute_left = false;
                    fresh = true;
                    attempts = 0;
                    tracing::info!(room_id = %room.id, code = code.unwrap_or(""), "试启动期间路由已变化，重新取流安全换线一次");
                    continue 'launch;
                }
                if wait_kind.is_some() {
                    let code = code.unwrap_or("proxy_unknown");
                    tracing::warn!(room_id = %room.id, code, "试启动被代理阻断：尚无有效媒体，不启动等待窗口");
                    return Err(AppError::Platform {
                        code,
                        message: proxy_block_message(code).to_string(),
                    });
                }
                let err = if let Some(status) = exit_status {
                    AppError::Ffmpeg(format!("启动录制失败，FFmpeg 已退出：{status}"))
                } else {
                    AppError::Ffmpeg("等待有效音视频超时，已回收空会话".into())
                };
                tracing::warn!(room_id = %room.id, error = %err, code = code.unwrap_or(""), "试启动未确认有效媒体，已回收");
                return Err(err);
            }

            // 确认首个有效音视频写入：记时间轴、发布开录并挂 watcher。
            // 分片扫描已在最终复查前完成，复查与接管之间不再有异步等待。
            let mut timeline = timeline::Timeline::default();
            timeline.set_session(&session_id);
            timeline.update(&path, writer_start_ms, 0, &progress);
            timeline.note_part(init_scan.part_or(0));
            let media_duration_ms = Some(timeline.duration_ms());
            let target_quality =
                target_quality_label(&acquired.routed.qualities, record_qn, &candidate.name);
            let recording = RecordingInfo {
                saved_codec: None,
                saved_source_format: None,
                saved_line: preferred.clone(),
                restore_stage: None,
                restore_reason: None,
                restore_attempts: 0,
                task_elapsed_base_ms: 0,
                task_id: None,
                quality_state: None,
                room_id: room.id.clone(),
                session_id: session_id.clone(),
                file_path: path.display().to_string(),
                started_at,
                quality: candidate.name.clone(),
                line: line.clone(),
                codec: candidate_codec_string(candidate.codec),
                source_format: Some(candidate.format.as_str().to_string()),
                video_width: None,
                video_height: None,
                target_qn: record_qn,
                target_quality,
                phase: "recording".into(),
                waiting_reason: None,
                waiting_since_ms: None,
                deadline_ms: None,
                media_duration_ms,
            };
            let entry = ActiveAssemble {
                quality_ranks: acquired.routed.qualities.clone(),
                cdn: candidate.attrs.get("cdn").cloned(),
                recording: recording.clone(),
                child,
                stop_reason: None,
                started: trial_started,
                host_name: room.host_name.clone(),
                danmaku,
                chat_create_failed,
                live_started_at: room.started_at,
                live_started_source,
                qn: actual_qn,
                target_qn: record_qn,
                plan_qn: record_qn,
                quality_history,
                line: preferred.clone(),
                prefs,
                codec: candidate.codec,
                format: candidate.format,
                split,
                title: final_title,
                title_changes: Vec::new(),
                stderr_tail,
                post,
                auto_ass: settings.record_danmaku_auto_ass && crate::danmaku::supports(room),
                notify_live: room.notify_live.unwrap_or(true),
                notify_error: room.notify_error.unwrap_or(true),
                platform: room.platform.clone(),
                timeline,
                progress,
                first_part: 0,
                media_input: Some(acquired.media.clone()),
                writer_start_ms,
                media_baseline_bytes: 0,
                process_media: true,
                confirmed_media: true,
                gap_open: false,
                wait: None,
                egress_key,
                backup_summary: Some(early_retry::capture_acquisition(
                    &room.platform,
                    &acquired,
                    room.started_at,
                    live_started_source,
                    1,
                    self.mono_now_ms(),
                )),
            }
            .into_active();
            {
                let mut active = self.inner.lock().expect("录制状态被污染");
                let mut entry = entry;
                let review_room = final_room.as_ref().unwrap_or(room);
                entry.title_review =
                    title_review::Review::begin(review_room, &session_id, recheck, &entry.title);
                self.title_results.lock().unwrap().remove(&room.id);
                restoration::catch_up_credential(&mut entry, credential_generation);
                active.insert(room.id.clone(), entry);
            }
            if settings.auto_merge_quality
                && settings.split_max_duration_sec == 0
                && settings.split_max_size_mb == 0
            {
                if let Err(err) = self.db.auto_begin(&session_id) {
                    tracing::warn!(%err, "自动合并安排未保存，录制继续");
                }
            }
            let requested_stop = slot.finish();
            // 与按会话和按房间停录串行，避免成功接管后把刚收到的手停覆盖掉。
            if requested_stop.is_none() {
                let active = self.inner.lock().expect("录制状态被污染");
                if active.get(&room.id).is_some_and(|a| {
                    a.recording.session_id == session_id && a.stop_reason.is_none()
                }) {
                    self.resume_auto(&room.id);
                }
            }
            drop(commit);
            self.start_recording_report(Some(app), &session_id, &room.id);
            // 正式会话已挂入 active：撤销本场待启动请求与延迟补试；旧场/非本场开始
            // 不误清新场请求，手动开录成功则按既有规则撤销对应待启动。
            if let Some(context) = scene.as_ref() {
                self.resolve_scene_start_success_generation(&room.id, context.scene_generation);
            } else if !recheck {
                self.resolve_scene_start_success(&room.id);
            }
            app.state::<crate::state::AppState>().jobs.emit_session(
                &recording.session_id,
                "record",
                "recording",
                "running",
                0,
                Some(&recording.quality),
            );

            // 会话已正式接管：关闭自动录制只影响未来自动开录，不再停止本场；
            // 只处理开录在途时用户明确点下的停录请求（C5）。
            if let Some(reason) = requested_stop {
                tracing::info!(
                    room = %room.host_name,
                    reason = %reason,
                    "开录在途时收到停止请求，立即收尾"
                );
                {
                    let mut inner = self.inner.lock().expect("录制状态被污染");
                    if let Some(active) = inner.get_mut(&room.id) {
                        active.stop_reason = Some(reason);
                        active.request_stop();
                    }
                }
                self.broadcast_room(app, &room.id);
                self.spawn_watcher(app.clone(), room.id.clone(), recording.session_id.clone());
                return Ok(recording);
            }

            tracing::info!(
                room_id = %room.id,
                session_id = %recording.session_id,
                room = %room.host_name,
                file = %path.display(),
                quality = %candidate.name,
                requested_qn = record_qn,
                actual_qn,
                line = %line,
                split_on_title = settings.split_on_title,
                split_max_duration_sec = settings.split_max_duration_sec,
                split_max_size_mb = settings.split_max_size_mb,
                "开始录制"
            );
            self.clear_error(&room.id);
            self.broadcast_room(app, &room.id);
            if room.notify_live.unwrap_or(true) {
                emit_notice(app, "started", &room.id, &room.host_name, None);
            }
            if trusted_quality_qn(record_qn).is_some()
                && actual_qn != record_qn
                && trusted_quality_qn(actual_qn).is_some()
            {
                let order = crate::platform::compare_quality(
                    &room.platform,
                    &acquired.routed.qualities,
                    actual_qn,
                    record_qn,
                );
                if room.notify_live.unwrap_or(true) && order.is_some_and(|x| !x.is_eq()) {
                    emit_notice(
                        app,
                        if order.is_some_and(|x| x.is_gt()) {
                            "quality_above"
                        } else {
                            "quality_fallback"
                        },
                        &room.id,
                        &room.host_name,
                        Some(format!("{} → {}", recording.target_quality, candidate.name)),
                    );
                }
            }
            if codec_fallback(prefs.codec, candidate.codec) {
                tracing::warn!(
                    room_id = %room.id,
                    room = %room.host_name,
                    requested_codec = prefs.codec.map(Codec::as_str).unwrap_or("auto"),
                    actual_codec = candidate.codec.map(Codec::as_str).unwrap_or("unknown"),
                    "平台没有所选编码，已按可用编码开录"
                );
            }
            if format_fallback(prefs.format, candidate.format) {
                tracing::warn!(
                    room_id = %room.id,
                    room = %room.host_name,
                    requested_format = prefs.format.map(StreamFormat::as_str).unwrap_or("auto"),
                    actual_format = candidate.format.as_str(),
                    "平台没有所选源流格式，已按可用格式开录"
                );
            }
            if let Some(target) = self.live_probe_target(&room.id, &recording.session_id) {
                self.schedule_live_media_probe(app.clone(), target);
            }
            self.spawn_watcher(app.clone(), room.id.clone(), recording.session_id.clone());
            return Ok(recording);
        }
    }

    /// 异步的磁盘与下播探测只允许停止被检查的会话。核对与发信号在同一次加锁内完成，
    /// 不能像用户手停那样取消同房后来的开录请求。
    pub(crate) fn stop_observed_session(&self, room: &str, session: &str, reason: &str) -> bool {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room) else {
            return false;
        };
        if active.recording.session_id != session || active.stop_reason.is_some() {
            return false;
        }
        if reason == "stream_ended" {
            self.note_offline_stop(room);
        }
        active.stop_reason = Some(reason.to_owned());
        active.request_stop();
        true
    }

    /// 在已持有的 active 锁内应用停录状态并发出停录信号。
    ///
    /// 调用方必须已确认目标 active/session 仍在表中；返回是否真的产生了新的停录信号。
    fn apply_stop_locked(&self, room_id: &str, active: &mut Active, reason: &str) -> bool {
        // 幂等：监控每秒一拍都会走到这里，ffmpeg 退出前不该反复发信号。
        // 已有 reason 时只允许「用户停录」覆盖「磁盘红线」——用户的意思更优先。
        if !should_restop(active.stop_reason.as_deref(), reason) {
            return false;
        }
        if active.stop_reason.as_deref() == Some(title_review::EXCLUDED) {
            self.title_results.lock().unwrap().remove(room_id);
        }
        active.title_review = None;
        active.stop_reason = Some(reason.to_string());
        active.request_stop();
        true
    }

    /// 旧调用者按房间停录：保持原有语义（包含撤销待启动、手停抑制与停录在途启动）。
    fn stop_room_unconditional(&self, room_id: &str, reason: &str) -> bool {
        // 停录同时撤销本房待启动请求与 5 秒补试，避免旧请求在新场/等待期间重新拉起。
        self.cancel_scene_start(room_id);
        // 开录还在路上（解析线路 / 起 ffmpeg）时先记下这条请求：start 把会话
        // 挂进 active 后会立刻消费它，否则会被结尾的 resume_auto 抹掉（C5）。
        {
            let starting = self.starting.lock().expect("开录标记被污染");
            if starting.attempts.contains_key(room_id) {
                self.pending_stop
                    .lock()
                    .expect("停录标记被污染")
                    .insert(room_id.to_string(), reason.to_string());
            }
        }
        let mut inner = self.inner.lock().expect("录制状态被污染");
        if reason == "stopped" {
            self.record_manual_stop(room_id);
        }
        let Some(active) = inner.get_mut(room_id) else {
            return false;
        };
        self.apply_stop_locked(room_id, active, reason)
    }

    /// 停止录制。reason 会写进历史（stopped / stream_ended）。
    pub async fn stop(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        reason: &str,
    ) -> Result<(), AppError> {
        if self.stop_room_unconditional(room_id, reason) {
            tracing::info!(room_id, reason, "请求停止录制");
            self.broadcast_room(app, room_id);
        }
        Ok(())
    }

    /// 仅在 active 会话仍等于 expected_session_id 时执行手停。
    ///
    /// 会话已切换/已结束/空值时在触碰任何状态前返回错误，不能停到同房间新场，
    /// 也不改动停录抑制、标题复核或待启动请求。匹配后沿用原有手停副作用。
    fn stop_matched_session(
        &self,
        room_id: &str,
        expected_session_id: &str,
        reason: &str,
    ) -> Result<bool, AppError> {
        if expected_session_id.trim().is_empty() {
            return Err(AppError::User("停录会话不能为空".into()));
        }
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return Err(AppError::User("录制会话已结束".into()));
        };
        if active.recording.session_id != expected_session_id {
            return Err(AppError::User("录制会话已变更".into()));
        }
        // 已确认是目标会话：在同一把 active 锁下完成手停副作用与停录信号，
        // 避免释放锁后会话切换导致误停新场。starting/pending_stop 只用于尚未挂入
        // active 的开录，这里已有匹配 active，无需也不能逆序获取 starting 锁。
        self.cancel_scene_start(room_id);
        if reason == "stopped" {
            self.record_manual_stop(room_id);
        }
        Ok(self.apply_stop_locked(room_id, active, reason))
    }

    /// 带会话确认的手动停录：旧确认已失效时拒绝，不触碰同房间新场。
    pub async fn stop_expected_session(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        expected_session_id: &str,
        reason: &str,
    ) -> Result<(), AppError> {
        if self.stop_matched_session(room_id, expected_session_id, reason)? {
            tracing::info!(
                room_id,
                session_id = expected_session_id,
                reason,
                "请求停止录制"
            );
            self.broadcast_room(app, room_id);
        }
        Ok(())
    }

    async fn drain_watchers(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.begin_shutdown();
        self.watcher_work.write().await
    }

    /// 在等待 watcher 排空之前先给所有活跃 FFmpeg 发优雅停录信号：
    /// 其他房间的后处理/平台复查睡眠不能拖住这些会话的收尾。
    async fn signal_shutdown_stops(&self) {
        let launch = self.child_launches.write().await;
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            for active in inner.values_mut() {
                active.stop_reason = Some("app_exit".into());
                active.request_stop();
            }
        }
        drop(launch);
    }

    /// 退出应用前调用：尽力让 ffmpeg 收尾。
    ///
    /// 只发信号不够——运行时随窗口一起销毁后 watcher 就没了，会话会永远停在
    /// recording。所以这里等进程退出后自己收尾一次，保证历史里有正确的大小。
    pub async fn shutdown_all(self: &Arc<Self>, app: &AppHandle) {
        // 先立旗、立刻停所有活跃记录，再排空 watcher：退出时机会被 post::begin_shutdown
        // 与可打断睡眠唤醒，不再形成等待环形死锁。
        self.begin_shutdown();
        self.signal_shutdown_stops().await;
        let _watchers = self.drain_watchers().await;
        let targets: Vec<(String, String)> = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .iter()
            .map(|(room_id, active)| (room_id.clone(), active.recording.session_id.clone()))
            .collect();
        if targets.is_empty() {
            tracing::debug!("退出收尾：没有进行中的录制会话");
        } else {
            tracing::info!(count = targets.len(), "开始收尾全部录制会话");
        }
        let total = targets.len();
        for (id, session_id) in targets {
            // 等待/重连窗口没有子进程：直接按退出原因收尾，不伪造进程退出码。
            let has_child = self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(&id)
                .filter(|active| active.recording.session_id == session_id)
                .is_some_and(|active| active.child.is_some());
            if !has_child {
                let reason = self
                    .stop_reason(&id)
                    .or_else(|| Some("app_exit".to_string()));
                self.settle_tail_before_stop(Some(app), &id).await;
                if !self
                    .finalize(
                        app,
                        &id,
                        &session_id,
                        std::process::ExitStatus::default(),
                        reason,
                        true,
                        false,
                    )
                    .await
                {
                    tracing::warn!(room_id = %id, "退出收尾时旧进程尚未确认退出，保留活动记录与进程标记");
                }
                continue;
            }
            let mut status = None;
            for _ in 0..40 {
                if let Some(found) = self.poll_exit(&id) {
                    status = Some(found);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let status = match status {
                Some(status) => status,
                None => {
                    tracing::warn!(room_id = %id, "录制 ffmpeg 未在 2 秒内退出，强制结束");
                    {
                        let mut inner = self.inner.lock().expect("录制状态被污染");
                        if let Some(active) = inner
                            .get_mut(&id)
                            .filter(|active| active.recording.session_id == session_id)
                        {
                            if let Some(child) = active.child.as_mut() {
                                let _ = child.start_kill();
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    self.poll_exit(&id).unwrap_or_else(|| {
                        // 实在拿不到退出码，也要把会话收掉，避免脏数据。
                        (
                            std::process::ExitStatus::default(),
                            Some("app_exit".to_string()),
                        )
                    })
                }
            };
            self.settle_tail_before_stop(Some(app), &id).await;
            if !self
                .finalize(app, &id, &session_id, status.0, status.1, true, false)
                .await
            {
                tracing::warn!(room_id = %id, "退出收尾时旧进程尚未确认退出，保留活动记录与进程标记");
            }
        }
        // 复核待补交的交接证据，并按有界流程等待已有后台收尾；超时保留恢复依据。
        self.retry_pending_capture_closes(app).await;
        if !self.wait_background_finalizes(Duration::from_secs(6)).await {
            tracing::warn!("退出时仍有后台收尾未完成，已保留恢复依据等待下次启动复核");
        }
        if total > 0 {
            tracing::info!(count = total, "录制会话交接收尾完成");
        }
    }

    /// 轮询本场可信标题：首个有效标题只记住不切段；之后有效改名才记录变化时刻。
    /// 即使关闭标题分割也更新 Active.title，供展示和后续独立生成路径使用。
    fn track_title(&self, room_id: &str) {
        let due = {
            let inner = self.inner.lock().expect("录制状态被污染");
            match inner.get(room_id) {
                Some(active) => active.title_checked.elapsed() >= Duration::from_secs(5),
                None => false,
            }
        };
        if !due {
            return;
        }
        // 疑似/已确认的新场信号期间，旧录像不得拿新场标题触发分割；
        // 已确认同场后的真实标题变化仍按本场已核实标题正常处理。
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            return;
        }
        let latest_title = crate::monitor::evidence::committed_title(room_id);
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return;
        };
        active.title_checked = Instant::now();
        let Some(title) = latest_title else {
            return;
        };
        let previous = active.title.trim().to_string();
        if previous == title {
            return;
        }
        if previous.is_empty() {
            // 空标题开录后的首个有效标题只作为比较基准，不切出开场短片。
            tracing::info!(room_id, new = %title, "取得本场首个有效标题，不触发标题分割");
            active.title = title;
            return;
        }
        tracing::info!(
            room_id,
            old = %previous,
            new = %title,
            "直播标题变化，收尾时按此分割"
        );
        active.title = title;
        if active.split.on_title {
            active.title_changes.push(crate::db::now_ts());
        }
    }

    fn watcher_should_continue(&self, room_id: &str, session_id: &str) -> bool {
        match self.active(room_id) {
            Some(active) => active.session_id == session_id,
            // v2 升档会短暂把 Active 摘下来；升级标记期间保持 watcher 存活，
            // 失败回滚旧会话后继续由同一个 watcher 监控。
            None => !self.is_shutting_down() && self.is_upgrading(room_id),
        }
    }

    fn reserve_watcher(&self, room_id: &str, session_id: &str) -> bool {
        self.watchers
            .lock()
            .expect("watcher 表被污染")
            .insert((room_id.to_string(), session_id.to_string()))
    }

    fn release_watcher(&self, room_id: &str, session_id: &str) {
        self.watchers
            .lock()
            .expect("watcher 表被污染")
            .remove(&(room_id.to_string(), session_id.to_string()));
    }

    /// 只有「等待网络（双路不可用）」计入汇总通知；等待修复立即解除等待成员身份。
    fn waiting_notice_for(&self, active: &Active, entered: bool) {
        let kind = active.wait.as_ref().map(|wait| wait.kind);
        let enabled = waiting_notice_enabled(
            kind,
            entered,
            active.notify_error,
            crate::settings::load(&self.db).notify_error,
        );
        crate::proxy::notice::waiting(
            &active.platform,
            &active.recording.room_id,
            &active.recording.session_id,
            enabled,
        );
    }

    fn waiting_notice_by_room(&self, room_id: &str, entered: bool) -> bool {
        let info = {
            let inner = self.inner.lock().expect("录制状态被污染");
            inner.get(room_id).map(|active| {
                (
                    active.platform.clone(),
                    active.recording.session_id.clone(),
                    active.notify_error,
                    active.wait.as_ref().map(|wait| wait.kind),
                )
            })
        };
        let Some((platform, session_id, notify_error, kind)) = info else {
            return false;
        };
        let enabled = waiting_notice_enabled(
            kind,
            entered,
            notify_error,
            crate::settings::load(&self.db).notify_error,
        );
        crate::proxy::notice::waiting(&platform, room_id, &session_id, enabled);
        true
    }

    fn has_wait(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|active| active.wait.is_some())
    }

    fn wait_expired_kind(&self, room_id: &str) -> Option<WaitKind> {
        let inner = self.inner.lock().expect("录制状态被污染");
        let wait = inner.get(room_id)?.wait.as_ref()?;
        wait.expired(Instant::now(), crate::clock::now_ms())
            .then_some(wait.kind)
    }

    /// 打开等待窗口或把已有窗口切换到新的阻断原因；已有截止时间保持不变。
    fn ensure_wait(&self, room_id: &str, kind: WaitKind, code: &str) -> bool {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return false;
        };
        if !active.confirmed_media || active.stop_reason.is_some() {
            return false;
        }
        let mono = Instant::now();
        let revision = proxy_revision_tuple(&active.platform);
        match active.wait.as_mut() {
            Some(wait) => {
                wait.transition(kind, code);
                wait.reset_offline();
                wait.retry_now = false;
                wait.next_attempt = mono + WAIT_RETRY_DELAY;
                wait.revision = revision;
            }
            None => {
                active.wait = Some(WaitWindow::open(
                    kind,
                    code,
                    mono,
                    crate::clock::now_ms(),
                    revision,
                ));
            }
        }
        active.set_waiting_phase();
        true
    }

    /// 记录一次等待中的恢复尝试：刷新代理版本与下次自动尝试时刻，不触碰截止时间。
    fn note_wait_attempt(&self, room_id: &str) {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return;
        };
        let revision = proxy_revision_tuple(&active.platform);
        if let Some(wait) = active.wait.as_mut() {
            wait.revision = revision;
            wait.next_attempt = Instant::now() + WAIT_RETRY_DELAY;
            // 修复等待被唤醒后遇到普通错误（非代理阻断）按退避重试，避免永久卡住。
            wait.retry_now = true;
        }
    }

    fn wake_wait_now(&self, room_id: &str) {
        if let Some(active) = self.inner.lock().expect("录制状态被污染").get_mut(room_id) {
            if let Some(wait) = active.wait.as_mut() {
                wait.next_attempt = Instant::now();
                wait.retry_now = true;
            }
        }
    }

    fn process_media(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|active| active.process_media)
    }

    /// 有效新增确认后提交续录画质/线路：锁外写库、记日志并通知，整次变化只提交一次。
    fn apply_respawn_commit(
        &self,
        app: Option<&AppHandle>,
        room_id: &str,
        commit: Option<RespawnCommit>,
    ) {
        let Some(commit) = commit else {
            return;
        };
        if commit.quality_changed {
            tracing::warn!(
                room_id,
                previous_qn = commit.previous_qn,
                actual_qn = commit.actual_qn,
                previous_quality = %commit.previous_quality,
                quality = %commit.quality,
                "续录实际画质发生变化"
            );
        }
        let _sync = commit.clear_video_size.then(|| {
            self.video_size_sync
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        if let Err(err) = self.db.update_session_quality_with_video_reset(
            &commit.session_id,
            &commit.quality,
            &commit.line,
            &commit.history,
            commit.clear_video_size,
        ) {
            tracing::warn!(%err, room_id, "续录画质/线路写回数据库失败");
        }
        drop(_sync);
        if commit.quality_changed && commit.notify_live {
            if let Some(app) = app {
                emit_notice(
                    app,
                    commit.notice_kind,
                    room_id,
                    &commit.host_name,
                    Some(format!("{} → {}", commit.previous_quality, commit.quality)),
                );
            }
        }
        if let Some(app) = app {
            self.broadcast_room(app, room_id);
        }
    }

    /// 只同步等待窗口的补查标记与节奏；离线计数/去重/令牌全部由共享证据维护。
    fn note_wait_offline(
        &self,
        room_id: &str,
        pending: bool,
        delay: Duration,
        retry_now: bool,
    ) -> bool {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(wait) = inner
            .get_mut(room_id)
            .and_then(|active| active.wait.as_mut())
        else {
            return false;
        };
        wait.offline_pending = pending;
        wait.next_attempt = Instant::now() + delay;
        wait.retry_now = retry_now;
        true
    }

    /// 共享证据确认离线后再核对文件增长：增长丢弃本轮证据，未知暂缓，停止增长才提交且仅一次。
    async fn settle_offline(&self, room_id: &str, token: u64) -> OfflineSettlement {
        match self.flowing_async(room_id).await {
            FileGrowth::Growing => {
                crate::monitor::evidence::discard_offline(room_id, token);
                OfflineSettlement::Growing
            }
            FileGrowth::Unknown => OfflineSettlement::Deferred,
            FileGrowth::Stopped => {
                if self.commit_offline_end(room_id, token) {
                    self.note_offline_stop(room_id);
                    OfflineSettlement::Confirmed
                } else {
                    OfflineSettlement::Superseded
                }
            }
        }
    }

    fn schedule_wait_recheck(&self, room_id: &str, delay: Duration, retry_now: bool) {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(wait) = inner
            .get_mut(room_id)
            .and_then(|active| active.wait.as_mut())
        else {
            return;
        };
        wait.next_attempt = Instant::now() + delay;
        wait.retry_now = retry_now;
    }

    /// 子进程已经退出（或卡死被回收）：摘掉进程、释放 MediaInput 租约并清 PID 标记。
    fn detach_dead_child(&self, room_id: &str) {
        self.mark_gap(room_id);
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return;
        };
        remove_pid_file(Path::new(&active.recording.file_path));
        active.child = None;
        active.media_input = None;
        active.process_media = false;
        #[cfg(not(windows))]
        {
            active.stop_deadline = None;
        }
        #[cfg(windows)]
        {
            active.stop = WindowsRecordingStop::default();
        }
        if active.wait.is_some() {
            active.set_waiting_phase();
        } else {
            active.set_reconnecting_phase();
        }
    }

    /// 有效媒体后的实际中断记录缺口（幂等，直到下一次有效写入才复位）。
    fn mark_gap(&self, room_id: &str) {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return;
        };
        if active.confirmed_media && !active.gap_open {
            let path = PathBuf::from(&active.recording.file_path);
            active.timeline.gap(&path);
            active.gap_open = true;
        }
    }

    /// 用 room_info_fresh 复核当前同场/下播/换场；与监控/刷新共用证据并按房间身份、代次过滤。
    async fn query_scene(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
    ) -> Result<SceneCheck, crate::proxy::Blocked> {
        let (live_started_at, live_started_source, platform, active_title) = {
            let inner = self.inner.lock().expect("录制状态被污染");
            match inner.get(room_id) {
                Some(active) => (
                    active.live_started_at,
                    active.live_started_source,
                    active.platform.clone(),
                    active.title.clone(),
                ),
                None => return Ok(SceneCheck::Unknown),
            }
        };
        // 先用旧会话基准补齐证据，避免首次新观测被当成默认基准而漏判换场。
        crate::monitor::evidence::seed_scene(
            room_id,
            &platform,
            live_started_at,
            live_started_source,
            (!active_title.trim().is_empty()).then_some(active_title.as_str()),
        );
        let Ok(false) = self.db.room_removed(room_id) else {
            return Ok(SceneCheck::Unknown);
        };
        let room = match self.db.get_room(room_id) {
            Ok(Some(room)) if room.removed_at.is_none() => room,
            _ => return Ok(SceneCheck::Unknown),
        };
        let epoch = crate::monitor::room_epoch(room_id);
        let result = crate::proxy::notice::with_rooms(
            vec![room_id.to_string()],
            broker.room_info_fresh(&crate::monitor::room_ref(&room)),
        )
        .await;
        let _commit = self.room_commit(room_id).await;
        // 异步返回后核对房间身份代次与软删除；旧回包不能写共享证据或触发停录。
        if crate::monitor::room_epoch(room_id) != epoch
            || !matches!(self.db.room_removed(room_id), Ok(false))
        {
            return Ok(SceneCheck::Unknown);
        }
        use crate::monitor::evidence::Verdict;
        Ok(match result {
            Ok(info) => {
                if !crate::monitor::evidence::matches_room(&room, &info) {
                    tracing::debug!(room_id, "房态回包房间身份不符，忽略旧结果");
                    return Ok(SceneCheck::Unknown);
                }
                let before = crate::monitor::TitleVisibility::capture(self, &room);
                let verdict = crate::monitor::evidence::observe(&room, &info);
                if verdict == Verdict::Stale {
                    if info.is_live && self.scene_start_tracked(room_id) {
                        return Ok(SceneCheck::NewScene);
                    }
                    // 迟到回包不能作为仍在直播的证明，交给有限复核。
                    return Ok(SceneCheck::Unknown);
                }
                let scene = scene_verdict(&platform, live_started_at, live_started_source, &info);
                match (scene, verdict) {
                    (
                        SceneVerdict::Offline,
                        Verdict::OfflinePending
                        | Verdict::OfflineReady(_)
                        | Verdict::OfflineDuplicate,
                    ) => SceneCheck::Offline(verdict),
                    (_, Verdict::Live | Verdict::DuplicateLive) if info.is_live => {
                        if crate::scene::reliable_info_start(&platform, &info).is_none() {
                            crate::monitor::evidence::dismiss_unverified_signal(room_id);
                        }
                        let pending = crate::monitor::evidence::has_pending_scene(room_id);
                        let tracked = self.scene_start_tracked(room_id);
                        let new_scene =
                            matches!(scene, SceneVerdict::NewScene) || pending || tracked;
                        if new_scene {
                            // 复核结论先按身份/代次写库并读回，写库失败保留待核实证据。
                            let current = match crate::monitor::commit_refreshed_observation(
                                &room, &info, &self.db, epoch,
                            ) {
                                Ok(Some(current)) => current,
                                Ok(None) => return Ok(SceneCheck::Unknown),
                                Err(err) => {
                                    tracing::warn!(
                                        %err,
                                        room_id,
                                        "录制复核新场结果写库失败，保留待核实状态"
                                    );
                                    return Ok(SceneCheck::Unknown);
                                }
                            };
                            let _ = self.confirm_scene_from_query(broker, &current, &info);
                            before.notify_if_changed(app, self, &current, false);
                            SceneCheck::NewScene
                        } else {
                            // 同场复核不是一次定时监控，但可以提前取得本场首个可信标题。
                            match crate::monitor::commit_refreshed_observation(
                                &room, &info, &self.db, epoch,
                            ) {
                                Ok(Some(current)) => {
                                    if let Some(started) =
                                        crate::broker::room_observation_start(&info)
                                    {
                                        self.review_live_title(
                                            None, &current, &info, started, false,
                                        );
                                    }
                                    before.notify_if_changed(app, self, &current, false);
                                }
                                Ok(None) => return Ok(SceneCheck::Unknown),
                                Err(err) => {
                                    tracing::warn!(%err, room_id, "录制复核同场资料写库失败");
                                }
                            }
                            SceneCheck::Same
                        }
                    }
                    _ => SceneCheck::Unknown,
                }
            }
            Err(crate::platform::PlatformError::NotLive) => {
                let verdict = crate::monitor::evidence::observe_parts(&room.id, 0, false, None);
                match verdict {
                    Verdict::OfflinePending
                    | Verdict::OfflineReady(_)
                    | Verdict::OfflineDuplicate => SceneCheck::Offline(verdict),
                    _ => SceneCheck::Unknown,
                }
            }
            Err(crate::platform::PlatformError::Proxy(blocked)) => return Err(blocked),
            Err(err) => {
                tracing::warn!(%err, room_id, "查询平台状态失败");
                SceneCheck::Unknown
            }
        })
    }

    /// 旧场代理等待/复核次数用尽前，若有待核实的新场信号先主动复核一次，
    /// 不能因为旧场保护分支或超时直接吞掉已取得的新场结论。
    async fn pending_scene_before_timeout(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
    ) -> bool {
        if self.scene_start_tracked(room_id) {
            return true;
        }
        if !crate::monitor::evidence::has_pending_scene(room_id) {
            return false;
        }
        matches!(
            self.query_scene(app, broker, room_id).await,
            Ok(SceneCheck::NewScene)
        )
    }

    /// 只在旧进程已退出后调用。房态查询、续录取流与试录共用原来的等待截止时间。
    fn wait_after_disconnect(&self, room_id: &str, kind: WaitKind, code: &str) -> bool {
        if !self.ensure_wait(room_id, kind, code) {
            return false;
        }
        self.detach_dead_child(room_id);
        self.waiting_notice_by_room(room_id, true);
        true
    }

    /// 明确阻断必须先交给等待流程，不能当作“房态未知”或“未确认下播”收尾。
    /// None 表示本拍到此为止，下一拍由停录、到期或等待流程接管。
    fn resolve_scene_check(
        &self,
        room_id: &str,
        result: Result<SceneCheck, crate::proxy::Blocked>,
    ) -> Option<SceneCheck> {
        if self.user_signal_pending(room_id) || self.wait_expired_kind(room_id).is_some() {
            return None;
        }
        match result {
            Ok(scene) => Some(scene),
            Err(blocked) => {
                let code = static_proxy_code(&blocked.code);
                if let Some(kind) = wait_kind_for_code(code) {
                    if self.wait_after_disconnect(room_id, kind, code) {
                        return None;
                    }
                }
                Some(SceneCheck::Unknown)
            }
        }
    }

    async fn scene_check(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
    ) -> Option<SceneCheck> {
        if self.user_signal_pending(room_id) {
            return None;
        }
        let result = self.query_scene(app, broker, room_id).await;
        let scene = self.resolve_scene_check(room_id, result);
        if scene.is_none() && self.has_wait(room_id) {
            self.broadcast_room(app, room_id);
        }
        scene
    }

    /// 最多两次独立 fresh 复核，结合共享证据与文件增长无增长后才结算一次。
    /// 返回完整结论，不能把 NewScene 压成布尔 false 被后续收尾吞掉。
    async fn confirm_offline_twice(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
    ) -> Option<OfflineRecheck> {
        for attempt in 0..2 {
            if attempt > 0 && self.sleep_or_shutdown(WAIT_OFFLINE_RECHECK).await {
                return None;
            }
            match self.scene_check(app, broker, room_id).await? {
                SceneCheck::Offline(crate::monitor::evidence::Verdict::OfflineReady(token)) => {
                    return Some(match self.settle_offline(room_id, token).await {
                        OfflineSettlement::Confirmed => OfflineRecheck::Confirmed,
                        OfflineSettlement::Growing
                        | OfflineSettlement::Deferred
                        | OfflineSettlement::Superseded => {
                            if self.scene_start_tracked(room_id) {
                                OfflineRecheck::NewScene
                            } else {
                                OfflineRecheck::Unconfirmed
                            }
                        }
                    });
                }
                SceneCheck::Offline(
                    crate::monitor::evidence::Verdict::OfflinePending
                    | crate::monitor::evidence::Verdict::OfflineDuplicate,
                ) if attempt == 0 => {}
                SceneCheck::NewScene => return Some(OfflineRecheck::NewScene),
                SceneCheck::Same => return Some(OfflineRecheck::Same),
                _ => return Some(OfflineRecheck::Unconfirmed),
            }
        }
        Some(OfflineRecheck::Unconfirmed)
    }

    /// 退出边界结算：仅当本次重建的边界判定尚未结论时，在锁外扫描落盘字节并
    /// 触发闭合（closed=true）异步比对；返回 true 表示还需等后台结果，调用方
    /// 本拍先继续轮询，不阻塞停录/状态锁。
    async fn boundary_exit_pending(&self, room_id: &str) -> bool {
        let needs = {
            let inner = self.inner.lock().expect("录制状态被污染");
            inner
                .get(room_id)
                .and_then(|active| active.boundary.as_ref())
                .is_some_and(|tracker| !tracker.is_resolved())
        };
        if !needs {
            return false;
        }
        let Some(path) = self.active_file_path(room_id) else {
            return false;
        };
        let scan = tokio::task::spawn_blocking(move || try_scan_parts(&path))
            .await
            .ok()
            .and_then(Result::ok);
        let now = Instant::now();
        let wall_ms = crate::clock::now_ms();
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return false;
        };
        let progress = active.progress.snapshot();
        let baseline = active.media_baseline_bytes;
        let Some(tracker) = active.boundary.as_mut() else {
            return false;
        };
        if tracker.is_resolved() {
            return false;
        }
        match scan {
            Some(scan) => {
                let last_part = scan.part_or(active.first_part);
                tracker.observe(
                    progress, scan.bytes, baseline, last_part, true, now, wall_ms,
                );
            }
            None => {
                // 目录/元数据统计失败：保全退回现有判定，不把未知当重复。
                tracker.force_fallback();
            }
        }
        !tracker.is_resolved()
    }

    /// 等待截止时：后台边界比对仍可能证明「截止前已写入新内容」则暂缓收尾，
    /// 但总宽限有限，超过后必须按超时收尾。
    fn boundary_can_defer(&self, room_id: &str) -> bool {
        let inner = self.inner.lock().expect("录制状态被污染");
        inner.get(room_id).is_some_and(|active| {
            boundary_defer_allowed(active, Instant::now(), crate::clock::now_ms())
        })
    }

    /// 手动停止/房间移除/应用退出前收束在途边界并登记尾部：限时等待闭合比对、不重启、
    /// 不改停止原因，也不清除等待通知状态；已就绪结果照用，未就绪则保守退回旧判定。
    async fn settle_tail_before_stop(&self, app: Option<&AppHandle>, room_id: &str) {
        let should = {
            let inner = self.inner.lock().expect("录制状态被污染");
            inner.get(room_id).is_some_and(|active| {
                active.pending_respawn.is_some()
                    || active.waiting_trial.is_some()
                    || active.boundary.is_some()
                    || (active.platform == "huya" && active.progress.snapshot().elapsed_ms > 0)
            })
        };
        if !should {
            return;
        }
        let Some(path) = self.active_file_path(room_id) else {
            return;
        };
        // 已退出时让在途比对有一次闭合核验机会，避免手停恰逢纯重放而写回重复段。
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while self.boundary_exit_pending(room_id).await {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let scan_path = path.clone();
        let scan = tokio::task::spawn_blocking(move || try_scan_parts(&scan_path))
            .await
            .ok()
            .and_then(Result::ok);
        let now = Instant::now();
        let wall = crate::clock::now_ms();
        let commit = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return;
            };
            let saved_wait = active.wait.clone();
            match scan {
                Some(scan) => {
                    let progress = active.progress.snapshot();
                    let baseline = active.media_baseline_bytes;
                    let last_part = scan.part_or(active.first_part);
                    if let Some(tracker) = active.boundary.as_mut() {
                        tracker.settle_stop(progress, scan.bytes, baseline, last_part, now, wall);
                    }
                    let obs = observe_active_media(active, &path, scan.bytes, last_part);
                    active.wait = saved_wait;
                    if active.wait.is_some() {
                        active.set_waiting_phase();
                    }
                    (obs.respawn_commit, obs.report_recovery)
                }
                None => {
                    if let Some(tracker) = active.boundary.as_mut() {
                        tracker.force_fallback();
                    }
                    (None, None)
                }
            }
        };
        self.apply_respawn_commit(app, room_id, commit.0);
        self.persist_report_recovery(app, commit.1);
    }

    /// 进程退出/卡死后读取本次中转的结构化失败码，并记录最后一次有效进度与缺口。
    async fn observe_process_end_with_probe(
        self: &Arc<Self>,
        app: Option<&AppHandle>,
        room_id: &str,
        status: std::process::ExitStatus,
        terminal_reason: Option<&str>,
    ) -> (Option<&'static str>, bool) {
        let (code, wait_cleared, probe_media) = self
            .observe_process_end_inner(app, room_id, status, terminal_reason)
            .await;
        if let (Some(app), Some(target)) = (app, probe_media) {
            self.schedule_live_media_probe(app.clone(), target);
        }
        (code, wait_cleared)
    }

    #[cfg(test)]
    async fn observe_process_end(
        &self,
        app: Option<&AppHandle>,
        room_id: &str,
        status: std::process::ExitStatus,
        terminal_reason: Option<&str>,
    ) -> (Option<&'static str>, bool) {
        let (code, wait_cleared, _) = self
            .observe_process_end_inner(app, room_id, status, terminal_reason)
            .await;
        (code, wait_cleared)
    }

    async fn observe_process_end_inner(
        &self,
        app: Option<&AppHandle>,
        room_id: &str,
        status: std::process::ExitStatus,
        terminal_reason: Option<&str>,
    ) -> (
        Option<&'static str>,
        bool,
        Option<media_probe::LiveProbeTarget>,
    ) {
        let Some((path, seq)) = self.process_scan_target(room_id) else {
            return (None, false, None);
        };
        let scan_path = path.clone();
        let scan = tokio::task::spawn_blocking(move || scan_parts(&scan_path))
            .await
            .unwrap_or_default();
        let now_ms = self.mono_now_ms();
        let (code, wrote, obs) = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return (None, false, None);
            };
            // 同场接管会复用文件，另存会重置序号。两项都必须仍属于本次扫描。
            if active.process_seq != seq || Path::new(&active.recording.file_path) != path {
                return (None, false, None);
            }
            let path = path.as_path();
            let obs =
                observe_active_media(active, path, scan.bytes, scan.part_or(active.first_part));
            let wrote = obs.wrote && scan.bytes > active.flow_bytes;
            // 退出前最后一拍确有真实新增：先核对稳定增长，再让调用方检查各项次数。
            // 与正常轮询共用同一增长入口，重复进入退出观察时相同进度/字节不会重复计次。
            if obs.wrote && scan.bytes > active.last_bytes {
                active.last_bytes = scan.bytes;
            }
            if obs.formal_media {
                restoration::quick_formal_media(self, active, Instant::now());
            }
            if obs.wrote && note_stability_growth(active, obs.progress_ms, scan.bytes, now_ms) {
                restoration::promotion_stable(self, active);
            }
            if active.confirmed_media && !active.gap_open {
                active.timeline.gap(path);
                active.gap_open = true;
            }
            record_active_diagnostic(active, Some(&status), terminal_reason);
            let code = active
                .media_input
                .as_ref()
                .and_then(|input| input.failure())
                .map(static_proxy_code);
            (code, wrote, obs)
        };
        let has_commit = obs.respawn_commit.is_some();
        let media_changed = obs.media_changed;
        let clear_db_video_size = obs.clear_db_video_size;
        let probe_media = obs.probe_media;
        let wait_cleared = obs.wait_cleared;
        let report_recovery = obs.report_recovery;
        self.apply_respawn_commit(app, room_id, obs.respawn_commit);
        self.persist_report_recovery(app, report_recovery);
        if clear_db_video_size && !has_commit {
            if let Some(target) = probe_media.as_ref() {
                let _sync = self
                    .video_size_sync
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = self
                    .db
                    .update_recording_video_size(&target.session_id, None);
            }
        }
        if media_changed && !has_commit {
            if let Some(app) = app {
                self.broadcast_room(app, room_id);
            }
        }
        if wrote {
            crate::monitor::evidence::revoke_offline(room_id);
        }
        if wait_cleared {
            let _ = self.waiting_notice_by_room(room_id, false);
        }
        (code, wait_cleared, probe_media)
    }

    async fn apply_respawn(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        trial: &mut Option<SegmentTrial>,
        outcome: RespawnOutcome,
    ) -> RespawnHandled {
        match outcome {
            RespawnOutcome::Resumed => {
                self.broadcast_room(app, room_id);
                RespawnHandled::Resumed
            }
            RespawnOutcome::NeedsSegment(acquired, count_restart) => {
                // 旧进程已经退出：先摘掉，保持单一 Active 由本地试启动监督新段。
                self.detach_dead_child(room_id);
                match self
                    .begin_segment_trial(room_id, *acquired, count_restart)
                    .await
                {
                    Ok(started) => {
                        *trial = Some(started);
                        self.broadcast_room(app, room_id);
                        RespawnHandled::Trial
                    }
                    Err(err) => {
                        tracing::warn!(%err, room_id, "同场下一段试启动失败");
                        RespawnHandled::Failed
                    }
                }
            }
            RespawnOutcome::Blocked { kind, code } => {
                self.wait_after_disconnect(room_id, kind, code);
                self.broadcast_room(app, room_id);
                RespawnHandled::Waiting
            }
            RespawnOutcome::Cancelled => RespawnHandled::Cancelled,
            RespawnOutcome::Failed => RespawnHandled::Failed,
        }
    }

    /// 为不兼容的新流准备同场下一段：新文件、新会话 ID、沿用 group_id，确认媒体后才交接。
    async fn begin_segment_trial(
        self: &Arc<Self>,
        room_id: &str,
        acquired: AcquiredMedia,
        count_restart: bool,
    ) -> Result<SegmentTrial, AppError> {
        self.begin_segment_trial_mode(room_id, acquired, count_restart, None)
            .await
    }

    /// 295 主动画质接管：启动前独占预留空 source_path，不登记正式 record_session、
    /// 不消耗普通重建次数；同一套自然换段管道启动候选并附加独立 PID/弹幕写入器。
    async fn begin_quality_trial(
        self: &Arc<Self>,
        room_id: &str,
        acquired: AcquiredMedia,
        expected_old_session: &str,
    ) -> Result<SegmentTrial, AppError> {
        self.begin_segment_trial_mode(room_id, acquired, false, Some(expected_old_session))
            .await
    }

    async fn begin_segment_trial_mode(
        self: &Arc<Self>,
        room_id: &str,
        acquired: AcquiredMedia,
        count_restart: bool,
        quality_expected_old: Option<&str>,
    ) -> Result<SegmentTrial, AppError> {
        let quality_trial = quality_expected_old.is_some();
        let snapshot = {
            let inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get(room_id) else {
                return Err(AppError::User("会话已结束".into()));
            };
            if active.stop_reason.is_some() {
                return Err(AppError::User("已停止".into()));
            }
            (
                active.recording.session_id.clone(),
                active.host_name.clone(),
                active.live_started_at,
                active.live_started_source,
                active.split.clone(),
                active.post.clone(),
                active.auto_ass,
                active.notify_live,
                active.notify_error,
                active.title.clone(),
                active.title_changes.clone(),
                active.platform.clone(),
            )
        };
        let (
            old_session,
            host_name,
            live_started_at,
            live_started_source,
            split,
            post,
            auto_ass,
            notify_live,
            notify_error,
            title,
            title_changes,
            platform,
        ) = snapshot;
        if let Some(expected) = quality_expected_old {
            if old_session != expected {
                return Err(AppError::User("主动试录前会话已变更".into()));
            }
        }
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| AppError::User("房间不存在".into()))?;
        let settings = crate::settings::load(&self.db);
        let media_root = self.media_root();
        let candidate = acquired.candidate.clone();
        let line = acquired.group_name.clone();
        let actual_qn = candidate_qn(&candidate);
        let egress_key = route_egress_key(&acquired.routed.route);
        let prefs = acquired.prefs;
        let plan_qn = prefs.qn;
        let target_qn = plan_qn;
        let preferred_line = acquired.preferred_line.clone();
        let target_quality =
            target_quality_label(&acquired.routed.qualities, target_qn, &candidate.name);
        let requested_qn = plan_qn;
        let started_at = crate::db::now_ts();
        // 同场另存只使用本场可信标题或 Active 记录的已确认标题；缺失时交给渲染器
        // 生成「未命名直播」，不能从房间表旧值或已有文件名反推。
        let path_title = crate::monitor::evidence::committed_title(room_id)
            .filter(|latest| !latest.trim().is_empty())
            .unwrap_or_else(|| title.trim().to_string());
        let path = session_path(
            &media_root,
            &crate::filename::NameParts {
                platform_id: &room.platform,
                platform: platform_label(&room.platform),
                host: &host_name,
                title: &path_title,
                area: room.area_name.as_deref().unwrap_or(""),
                room_key: &room.room_key,
                qn: if actual_qn > 0 {
                    actual_qn
                } else {
                    requested_qn
                },
            },
            started_at,
            crate::post::source_extension(candidate.format, candidate.codec),
            &self.naming(),
        );
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| AppError::from_io(err, parent))?;
        }
        let binary = ffmpeg::recording_binary().await;
        let path = crate::filename::reserve_unique_path(&path)
            .map_err(|err| AppError::from_io(err, &path))?;
        let session_id = uuid::Uuid::new_v4().to_string();
        let gate = self.room_start_gate(room_id);
        let _serial = gate.serial.lock().await;
        let _launch = self.child_launches.read().await;
        let _commit = gate.commit.lock().await;
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            let _ = std::fs::remove_file(&path);
            return Err(AppError::User("开录场次已变更".into()));
        }
        if quality_trial {
            if !self.quality_launch_state_ok(room_id, &old_session)
                || self.db.quality_writer_pending()
            {
                let _ = std::fs::remove_file(&path);
                return Err(AppError::User("主动试录前会话已失效".into()));
            }
            if let Err(err) = self
                .db
                .reserve_quality_trial(&old_session, &session_id, &path)
            {
                let _ = std::fs::remove_file(&path);
                return Err(err);
            }
        } else if self
            .reserve_respawn(room_id, &old_session, count_restart)
            .is_err()
        {
            let _ = std::fs::remove_file(&path);
            return Err(AppError::User("续录已取消或达到重建上限".into()));
        }
        let command = recording_command(
            &binary,
            &path,
            &acquired.media.url,
            &acquired.media.headers,
            Some(&acquired.media),
            0,
            split.segment_secs,
        );
        let (mut child, progress, stderr_tail) =
            spawn_recording_child(command, false).map_err(|err| {
                let _ = std::fs::remove_file(&path);
                if quality_trial {
                    if let Err(cleanup_err) = self.db.finish_quality_trial(&session_id) {
                        tracing::warn!(
                            room_id,
                            session_id,
                            %cleanup_err,
                            "试录启动失败后清理预留登记失败"
                        );
                    }
                }
                if err.kind() == std::io::ErrorKind::NotFound {
                    AppError::FfmpegMissing
                } else {
                    AppError::Ffmpeg(format!("启动 ffmpeg 失败：{err}"))
                }
            })?;
        if let Err(err) = write_pid_file(&path, child.id()) {
            let mut cleanup_child = child;
            let danmaku_path = path.with_extension("jsonl");
            self.cleanup_trial(
                room_id,
                None,
                &path,
                &danmaku_path,
                None,
                &mut cleanup_child,
            )
            .await;
            if quality_trial {
                if let Err(cleanup_err) = self.db.finish_quality_trial(&session_id) {
                    tracing::warn!(
                        room_id,
                        session_id,
                        %cleanup_err,
                        "试录 PID 登记失败后清理预留登记失败"
                    );
                }
            }
            return Err(AppError::from_io(err, pid_file(&path)));
        }
        let (danmaku, danmaku_path_text, danmaku_path, chat_create_failed) =
            self.attach_danmaku_writer(&room, &path, &settings);
        let writer_start_ms = danmaku
            .as_ref()
            .map(|writer| writer.started_epoch_ms())
            .unwrap_or_else(|| started_at.saturating_mul(1000));
        let quality_history = vec![QualitySegment {
            at: started_at,
            qn: actual_qn,
            quality: candidate.name.clone(),
            line: line.clone(),
        }];
        if !quality_trial {
            let created = self.db.create_recording_segment(
                &RecordSession {
                    id: session_id.clone(),
                    room_id: room.id.clone(),
                    started_at,
                    ended_at: None,
                    status: "recording".into(),
                    media_kind: omnirec_ipc::MediaKind::Recording,
                    reason: None,
                    file_path: Some(path.display().to_string()),
                    file_size: 0,
                    duration_ms: 0,
                    quality: Some(candidate.name.clone()),
                    video_width: None,
                    video_height: None,
                    output_mixed_dimensions: None,
                    quality_history: quality_history.clone(),
                    line: Some(line.clone()),
                    error: None,
                    danmaku_path: danmaku_path_text,
                    danmaku_count: 0,
                    source_path: Some(path.display().to_string()),
                    post_mode: post.mode.clone(),
                    post_state: crate::post::STATE_RECORDING.to_string(),
                    source_deleted: false,
                    post_error: None,
                    burn_path: None,
                    burn_state: "none".into(),
                    burn_error: None,
                    group_id: None,
                    clip_index: 0,
                },
                auto_ass,
                Some(&old_session),
            );
            if let Err(err) = created {
                self.cleanup_trial(
                    room_id,
                    None,
                    &path,
                    &danmaku_path,
                    danmaku.as_ref(),
                    &mut child,
                )
                .await;
                return Err(AppError::Internal(err.to_string()));
            }
            if count_restart {
                let mut inner = self.inner.lock().expect("录制状态被污染");
                if let Some(active) = inner.get_mut(room_id) {
                    if active.recording.session_id == old_session && active.stop_reason.is_none() {
                        SegmentTrial::note_launch(active, count_restart);
                    }
                }
            }
        }
        if !quality_trial {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(active) = inner.get_mut(room_id) {
                if active.recording.session_id == old_session && active.stop_reason.is_none() {
                    restoration::bind_reconnect_session(active, &session_id);
                }
            }
        }
        Ok(SegmentTrial {
            credential_generation: acquired.routed.credential_generation(),
            writer_pid: child.id(),
            quality_ranks: acquired.routed.qualities.clone(),
            path,
            session_id,
            danmaku,
            chat_create_failed,
            danmaku_path,
            child,
            progress,
            stderr_tail,
            media: acquired.media.clone(),
            started_mono: Instant::now(),
            started_at,
            candidate,
            line,
            actual_qn,
            quality_history,
            host_name,
            live_started_at,
            live_started_source,
            target_qn,
            plan_qn,
            target_quality,
            prefs,
            split,
            post,
            auto_ass,
            notify_live,
            notify_error,
            title,
            title_changes,
            writer_start_ms,
            platform,
            preferred_line,
            egress_key,
            quality_trial,
        })
    }

    async fn discard_segment_trial(&self, room_id: &str, trial: SegmentTrial) {
        let SegmentTrial {
            path,
            session_id,
            danmaku,
            danmaku_path,
            mut child,
            media,
            ..
        } = trial;
        self.cleanup_trial(
            room_id,
            Some(&session_id),
            &path,
            &danmaku_path,
            danmaku.as_ref(),
            &mut child,
        )
        .await;
        drop(media);
    }

    /// 已确认换场时取消旧场接管：先确认试录进程退出，再把未提交试片隔离保留，绝不并入旧文件。
    async fn isolate_segment_trial_for_new_scene(&self, room_id: &str, trial: SegmentTrial) {
        let SegmentTrial {
            path,
            session_id,
            danmaku,
            danmaku_path,
            mut child,
            media,
            ..
        } = trial;
        let _ = child.start_kill();
        let _ = wait_exit(&mut child, Duration::from_secs(2)).await;
        if let Err(err) = splicing::isolate_trial(&path, 0).await {
            tracing::warn!(%err, room_id, "隔离未提交试片失败，仍回收试录会话且不接管旧文件");
        }
        self.cleanup_trial(
            room_id,
            Some(&session_id),
            &path,
            &danmaku_path,
            danmaku.as_ref(),
            &mut child,
        )
        .await;
        drop(media);
    }

    fn note_auto_handoff(
        &self,
        previous: &Active,
        next: &str,
        qn: u32,
        quality: &str,
        split_blocked: bool,
    ) {
        let changed = actual_quality_changed(previous.qn, &previous.recording.quality, qn, quality);
        let blocked = split_blocked || !previous.title_changes.is_empty();
        let old = &previous.recording.session_id;
        if let Err(err) = self.db.auto_handoff(old, next, changed, blocked) {
            tracing::warn!(%err, "本次交接缺少自动合并依据，保留原段");
            let _ = self.db.auto_block(old);
        }
    }

    /// 新段拿到真实有效媒体后才交接：替换 Active、旧段按同组前一段收尾、watcher 转挂新会话。
    async fn commit_segment_trial(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        old_session_id: &str,
        trial: SegmentTrial,
        last_part: u32,
    ) -> WatchStep {
        if self.scene_start_tracked(room_id) {
            // 提交前最后一刻已确认换场：隔离试片，绝不把新场写入旧文件/会话。
            self.isolate_segment_trial_for_new_scene(room_id, trial)
                .await;
            return WatchStep::Finalize {
                status: std::process::ExitStatus::default(),
                reason: Some("stream_ended".into()),
                confirmed: true,
            };
        }
        if trial
            .media
            .soop_identity()
            .is_some_and(|id| id != crate::soop_auth::identity())
        {
            self.discard_segment_trial(room_id, trial).await;
            return WatchStep::Continue;
        }
        let trial_generation = trial.credential_generation;
        let session_id = trial.session_id.clone();
        let actual_qn = trial.actual_qn;
        let target_qn = trial.target_qn;
        let notify_live = trial.notify_live;
        let candidate_name = trial.candidate.name.clone();
        let timeline = trial.timeline_for(last_part);
        let split_blocked = trial.split.max_duration.is_some() || trial.split.max_size.is_some();
        let mut entry = trial.into_active(
            room_id,
            timeline,
            SegmentActiveOptions {
                media_baseline_bytes: 0,
                promotion_baseline_ms: 0,
            },
        );
        let next_identity = entry.soop_identity;
        let new_snapshot = continuity_report::SourceSnapshot::from_active(&entry);
        let plain = self
            .db
            .get_room(room_id)
            .ok()
            .flatten()
            .is_some_and(|room| source_compat::eligible(&crate::settings::load(&self.db), &room));
        let old = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(previous) = inner.get(room_id) else {
                return WatchStep::StopWatcher;
            };
            if previous.recording.session_id != old_session_id {
                return WatchStep::StopWatcher;
            }
            if let (Some(hub), Some(trial)) = (&self.danmaku, &entry.danmaku) {
                let start = entry
                    .timeline
                    .runs()
                    .first()
                    .map_or(entry.writer_start_ms, |r| r.wall_start_ms);
                hub.handoff(room_id, trial, Some(start));
            }
            SegmentTrial::inherit_retry_counts(&mut entry, previous);
            entry.title_review = previous.title_review.clone();
            entry.recording.task_id = previous
                .recording
                .task_id
                .clone()
                .or_else(|| Some(previous.recording.session_id.clone()));
            entry.recording.task_elapsed_base_ms = previous
                .recording
                .task_elapsed_base_ms
                .saturating_add(previous.timeline.duration_ms().max(0));
            if let Some(reason) = previous.stop_reason.as_ref() {
                // 交接窗口内到达的停录也必须交给新写入器，不能丢掉刚刚命中的标题。
                entry.stop_reason = Some(reason.clone());
                entry.request_stop();
            }
            entry.continuity.group_id = if previous.continuity.group_id.trim().is_empty() {
                previous.recording.session_id.clone()
            } else {
                previous.continuity.group_id.clone()
            };
            entry.restore = previous.restore.clone();
            let now = Instant::now();
            restoration::on_media(&mut entry, now);
            restoration::quick_formal_media(self, &mut entry, now);
            restoration::catch_up_credential(&mut entry, trial_generation);
            let mut previous = inner.insert(room_id.to_string(), entry);
            if plain {
                if let (Some(old), Some(new)) = (previous.as_mut(), inner.get_mut(room_id)) {
                    source_delivery::link(old, new);
                }
            }
            previous
        };
        if let Some(previous) = old.as_ref() {
            if previous.requires_soop_segment(next_identity) {
                // 数据库沿用通用的不兼容分段标记，保持交接、恢复与片尾关联一致。
                if let Err(err) = self.db.task_event_once(&omnirec_ipc::TaskEvent {
                    id: 0,
                    task_id: format!("record:notice:{session_id}:soop_identity"),
                    run_id: Some(format!("session:{session_id}")),
                    kind: "record".into(),
                    stage: "recording".into(),
                    state: "running".into(),
                    percent: 0,
                    message: Some("SOOP 授权已变更，已在同场另起分片".into()),
                    at: crate::db::now_ts(),
                }) {
                    tracing::warn!(%err, "未能登记 SOOP 授权换段");
                }
            } else {
                emit_quality_switch_notice(
                    app,
                    room_id,
                    previous,
                    notify_live,
                    actual_qn,
                    target_qn,
                    &candidate_name,
                );
            }
        }
        app.state::<crate::state::AppState>().jobs.emit_session(
            &session_id,
            "record",
            "recording",
            "running",
            0,
            Some(&candidate_name),
        );
        if let Some(mut previous) = old {
            self.record_recording_handoff(Some(app), &previous, &session_id, &new_snapshot);
            // 只有新段真的接管才登记相邻关系。缺少证据最多影响回放去重，不影响录像。
            if self.db.mark_handover(old_session_id, &session_id).is_err() {
                previous.delivery.detach_next();
                tracing::warn!("续录交接关系未能登记，保留两段原始内容");
                let _ = self.db.auto_block(old_session_id);
            } else {
                self.note_auto_handoff(
                    &previous,
                    &session_id,
                    actual_qn,
                    &candidate_name,
                    split_blocked,
                );
            }
            if previous.wait.take().is_some() {
                self.waiting_notice_for(&previous, false);
            }
            self.spawn_old_segment_finalize(
                app,
                room_id,
                previous,
                std::process::ExitStatus::default(),
                Some("quality_upgrade".into()),
                true,
                None,
            );
        }
        tracing::info!(
            room_id,
            old_session = old_session_id,
            new_session = %session_id,
            "同场下一段已确认有效媒体，交接新会话"
        );
        self.broadcast_room(app, room_id);
        if let Some(target) = self.live_probe_target(room_id, &session_id) {
            self.schedule_live_media_probe(app.clone(), target);
        }
        WatchStep::Handover { session_id }
    }

    async fn segment_trial_failed(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        failure: Option<&'static str>,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        if self
            .pending_scene_before_timeout(app, broker, room_id)
            .await
        {
            return WatchStep::ended(true);
        }
        match failure.and_then(wait_kind_for_code) {
            Some(kind) => {
                let code = failure.unwrap_or("proxy_unknown");
                self.wait_after_disconnect(room_id, kind, code);
                self.broadcast_room(app, room_id);
                WatchStep::Continue
            }
            None => {
                let transient =
                    failure.is_some_and(|code| proxy_code_class(code) == CodeClass::Transient);
                if transient && *reroute_left {
                    *reroute_left = false;
                    self.wake_wait_now(room_id);
                    return WatchStep::Continue;
                }
                if self.has_wait(room_id) {
                    self.note_wait_attempt(room_id);
                    return WatchStep::Continue;
                }
                let Some(outcome) = self.confirm_offline_twice(app, broker, room_id).await else {
                    return WatchStep::Continue;
                };
                // 换档/换编码试片未产出时，旧段仍是唯一正式录像。试片拉起已扣过
                // 一次普通重建，不能走免计数的等待恢复，也不能再扣一次正常 EOF。
                if outcome == OfflineRecheck::Same {
                    tracing::info!(room_id, "同场试片无有效媒体，按剩余次数继续续录");
                    let retry = self
                        .respawn_inner(
                            app,
                            broker,
                            room_id,
                            RespawnSpec::restart(true, *reroute_left),
                        )
                        .await;
                    if !matches!(
                        self.apply_respawn(app, room_id, trial, retry).await,
                        RespawnHandled::Failed
                    ) {
                        return WatchStep::Continue;
                    }
                }
                offline_recheck_finalize(outcome, std::process::ExitStatus::default(), None)
            }
        }
    }

    async fn tick_segment_trial(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        old_session_id: &str,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        if trial.is_some() && self.scene_start_tracked(room_id) {
            if let Some(done) = trial.take() {
                self.isolate_segment_trial_for_new_scene(room_id, done)
                    .await;
            }
            return WatchStep::Finalize {
                status: std::process::ExitStatus::default(),
                reason: Some("stream_ended".into()),
                confirmed: true,
            };
        }
        let Some(running) = trial.as_mut() else {
            return WatchStep::Continue;
        };
        let wait = {
            let inner = self.inner.lock().expect("录制状态被污染");
            inner.get(room_id).and_then(|active| active.wait.clone())
        };
        let probe_path = running.path.clone();
        let scan = match tokio::task::spawn_blocking(move || try_scan_parts(&probe_path)).await {
            Ok(Ok(scan)) => scan,
            _ => return WatchStep::Continue,
        };
        // 先按真实有效进度写入时刻采样：截止前已写入的新段即使到点后才轮询到也照常交接；
        // 回拨墙钟不能把截止后的首次写入当成窗口内恢复。
        if media_write_before_deadline(running.progress.snapshot(), scan.bytes, 0, wait.as_ref()) {
            if crate::monitor::evidence::has_pending_scene(room_id) {
                match self.scene_check(app, broker, room_id).await {
                    Some(SceneCheck::NewScene) => {}
                    _ => return WatchStep::Continue,
                }
            }
            if self.scene_start_tracked(room_id) {
                // 试录提交前已确认进入新场：隔离未提交试片，结束旧场，绝不把新场写入旧文件。
                if let Some(done) = trial.take() {
                    self.isolate_segment_trial_for_new_scene(room_id, done)
                        .await;
                }
                return WatchStep::Finalize {
                    status: std::process::ExitStatus::default(),
                    reason: Some("stream_ended".into()),
                    confirmed: true,
                };
            }
            crate::monitor::evidence::revoke_offline(room_id);
            if let Some(done) = trial.take() {
                return self
                    .commit_segment_trial(app, room_id, old_session_id, done, scan.part_or(0))
                    .await;
            }
            return WatchStep::Continue;
        }
        let exit = running.child.try_wait().ok().flatten();
        if exit.is_none() && running.started_mono.elapsed() < STALL_TIMEOUT {
            return WatchStep::Continue;
        }
        let denied = exit.is_some()
            && note_recording_denial(broker, room_id, &running.media, &running.stderr_tail);
        let failure = running.media.failure().map(static_proxy_code);
        if let Some(done) = trial.take() {
            if crate::monitor::evidence::has_pending_scene(room_id)
                || self.scene_start_tracked(room_id)
            {
                self.isolate_segment_trial_for_new_scene(room_id, done)
                    .await;
            } else {
                if !denied
                    && failure.is_none()
                    && !done.quality_trial
                    && !self.user_signal_pending(room_id)
                {
                    let mut inner = self.inner.lock().expect("录制状态被污染");
                    if let Some(active) = inner
                        .get_mut(room_id)
                        .filter(|a| a.recording.session_id == old_session_id)
                    {
                        active.note_empty_segment(
                            &done.candidate,
                            &done.line,
                            done.preferred_line.as_deref(),
                            done.egress_key,
                            self.mono_now_ms(),
                        );
                    }
                }
                self.discard_segment_trial(room_id, done).await;
            }
        }
        // 受限目标不按线路故障重试。已有等待窗口沿用原截止时间。
        if denied && !self.has_wait(room_id) {
            return WatchStep::Finalize {
                status: exit.unwrap_or_default(),
                reason: self
                    .stop_reason(room_id)
                    .or_else(|| Some("media_rejected".into())),
                confirmed: false,
            };
        }
        self.segment_trial_failed(app, broker, room_id, failure, trial, reroute_left)
            .await
    }

    /// 没有等待窗口的无进程断流（如升级回退失败）：fresh 确认同场后按普通恢复尝试。
    async fn reconnect_without_window(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return WatchStep::StopWatcher;
            };
            active.set_reconnecting_phase();
        }
        self.broadcast_room(app, room_id);
        let Some(scene) = self.scene_check(app, broker, room_id).await else {
            return WatchStep::Continue;
        };
        match scene {
            SceneCheck::Offline(_) => {
                match self.confirm_offline_twice(app, broker, room_id).await {
                    Some(OfflineRecheck::Confirmed) => WatchStep::ended(true),
                    Some(OfflineRecheck::NewScene) => WatchStep::Finalize {
                        status: std::process::ExitStatus::default(),
                        reason: Some("stream_ended".into()),
                        confirmed: true,
                    },
                    _ => WatchStep::Continue,
                }
            }
            SceneCheck::NewScene => WatchStep::Finalize {
                status: std::process::ExitStatus::default(),
                reason: Some("stream_ended".into()),
                confirmed: true,
            },
            SceneCheck::Unknown => WatchStep::Continue,
            SceneCheck::Same => {
                if let Some(kind) = self.wait_expired_kind(room_id) {
                    return WatchStep::Finalize {
                        status: std::process::ExitStatus::default(),
                        reason: Some(kind.timeout_reason().into()),
                        confirmed: false,
                    };
                }
                self.note_recording_interruption(Some(app), room_id);
                let outcome = self
                    .respawn_inner(app, broker, room_id, RespawnSpec::resume(*reroute_left))
                    .await;
                match self.apply_respawn(app, room_id, trial, outcome).await {
                    RespawnHandled::Resumed
                    | RespawnHandled::Trial
                    | RespawnHandled::Waiting
                    | RespawnHandled::Cancelled => WatchStep::Continue,
                    RespawnHandled::Failed => {
                        let Some(outcome) = self.confirm_offline_twice(app, broker, room_id).await
                        else {
                            return WatchStep::Continue;
                        };
                        offline_recheck_finalize(outcome, std::process::ExitStatus::default(), None)
                    }
                }
            }
        }
    }

    /// 无运行进程且已有等待窗口：截止前按原因唤醒重连，截止后由 watch_tick 统一超时收尾。
    async fn tick_waiting(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        let scene_pending = crate::monitor::evidence::has_pending_scene(room_id)
            || self.scene_start_tracked(room_id);
        let (kind, revision, rev_changed, due, offline_pending, retry_now, remaining) = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return WatchStep::StopWatcher;
            };
            let revision = proxy_revision_tuple(&active.platform);
            let Some(wait) = active.wait.as_mut() else {
                return WatchStep::Continue;
            };
            let mono = Instant::now();
            if scene_pending {
                if !wait.scene_pending_seen {
                    // 旧场代理等待期间一旦出现待核实新场信号，立即放行一次独立复核，
                    // 不沿用旧场剩余倒计时；失败/受阻后仍按原等待退避而非每拍重试。
                    wait.scene_pending_seen = true;
                    wait.next_attempt = mono;
                    wait.retry_now = true;
                }
            } else {
                wait.scene_pending_seen = false;
            }
            let due = mono >= wait.next_attempt;
            (
                wait.kind,
                revision,
                revision != wait.revision,
                due,
                wait.offline_pending,
                wait.retry_now,
                wait.remaining(mono, crate::clock::now_ms()),
            )
        };
        if !wait_retry_allowed(kind, rev_changed, due, offline_pending, retry_now) {
            return WatchStep::Continue;
        }
        if remaining.is_zero() {
            return WatchStep::Continue;
        }
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(active) = inner.get_mut(room_id) {
                if let Some(wait) = active.wait.as_mut() {
                    wait.revision = revision;
                    wait.retry_now = false;
                }
            }
        }
        let Ok(Some(scene)) =
            tokio::time::timeout(remaining, self.scene_check(app, broker, room_id)).await
        else {
            return WatchStep::Continue;
        };
        match scene {
            SceneCheck::Unknown => {
                // 修复等待被配置/重检唤醒后若房态核实只是普通错误，按退避在截止前继续重试。
                if kind == WaitKind::Repair && !offline_pending {
                    self.schedule_wait_recheck(room_id, WAIT_RETRY_DELAY, true);
                } else {
                    let delay = if offline_pending {
                        WAIT_OFFLINE_RECHECK
                    } else {
                        WAIT_RETRY_DELAY
                    };
                    self.schedule_wait_recheck(room_id, delay, false);
                }
                WatchStep::Continue
            }
            SceneCheck::Offline(verdict) => {
                use crate::monitor::evidence::Verdict;
                match verdict {
                    Verdict::OfflineReady(token) => match self.settle_offline(room_id, token).await
                    {
                        OfflineSettlement::Confirmed => WatchStep::ended(true),
                        // 增长丢弃本轮证据后仍需重新攒两次离线；未知保留证据并暂缓。
                        OfflineSettlement::Growing => {
                            self.note_wait_offline(room_id, false, WAIT_RETRY_DELAY, true);
                            WatchStep::Continue
                        }
                        OfflineSettlement::Deferred => {
                            self.note_wait_offline(room_id, true, WAIT_OFFLINE_RECHECK, false);
                            WatchStep::Continue
                        }
                        OfflineSettlement::Superseded => {
                            let pending = crate::monitor::evidence::has_pending_offline(room_id);
                            self.note_wait_offline(room_id, pending, WAIT_OFFLINE_RECHECK, false);
                            WatchStep::Continue
                        }
                    },
                    Verdict::OfflinePending => {
                        self.note_wait_offline(room_id, true, WAIT_OFFLINE_RECHECK, false);
                        WatchStep::Continue
                    }
                    Verdict::OfflineDuplicate => {
                        let pending = crate::monitor::evidence::has_pending_offline(room_id);
                        let delay = if pending {
                            WAIT_OFFLINE_RECHECK
                        } else {
                            WAIT_RETRY_DELAY
                        };
                        self.note_wait_offline(room_id, pending, delay, false);
                        WatchStep::Continue
                    }
                    _ => WatchStep::Continue,
                }
            }
            SceneCheck::NewScene => WatchStep::Finalize {
                status: std::process::ExitStatus::default(),
                reason: Some("stream_ended".into()),
                confirmed: true,
            },
            SceneCheck::Same => {
                self.settle_short_promotion(room_id);
                self.note_wait_offline(room_id, false, WAIT_RETRY_DELAY, false);
                if kind == WaitKind::Repair && !rev_changed {
                    // 仅离线复核被唤醒且已回到在播：修复等待不自动取流。
                    return WatchStep::Continue;
                }
                let remaining = {
                    let inner = self.inner.lock().expect("录制状态被污染");
                    match inner.get(room_id).and_then(|active| active.wait.as_ref()) {
                        Some(wait) => wait.remaining(Instant::now(), crate::clock::now_ms()),
                        None => return WatchStep::Continue,
                    }
                };
                if remaining.is_zero() {
                    return WatchStep::Continue;
                }
                let outcome = match tokio::time::timeout(
                    remaining,
                    self.respawn_inner(app, broker, room_id, RespawnSpec::resume(true)),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        self.note_wait_attempt(room_id);
                        return WatchStep::Continue;
                    }
                };
                match self.apply_respawn(app, room_id, trial, outcome).await {
                    RespawnHandled::Resumed => {
                        // 子进程已装回 Active 并保留原等待窗口，等真实写入后解除。
                        *reroute_left = true;
                        WatchStep::Continue
                    }
                    RespawnHandled::Trial | RespawnHandled::Waiting | RespawnHandled::Cancelled => {
                        WatchStep::Continue
                    }
                    RespawnHandled::Failed => {
                        self.note_wait_attempt(room_id);
                        WatchStep::Continue
                    }
                }
            }
        }
    }

    async fn tick_with_child(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        let Some((status, stop_reason)) = self.poll_exit(room_id) else {
            let had_wait = self.has_wait(room_id);
            let stalled = self.stalled_with_probe(Some(app), room_id).await;
            if had_wait && !self.has_wait(room_id) {
                self.broadcast_room(app, room_id);
                *reroute_left = true;
            }
            if let Some(kind) = self.wait_expired_kind(room_id) {
                if self
                    .pending_scene_before_timeout(app, broker, room_id)
                    .await
                {
                    let _ = self.kill_and_wait(room_id).await;
                    return WatchStep::Finalize {
                        status: std::process::ExitStatus::default(),
                        reason: Some("stream_ended".into()),
                        confirmed: true,
                    };
                }
                if self.boundary_can_defer(room_id) {
                    // 截止时后台比对尚未完成：等结果按首次新增采样时间判定，
                    // 不把 299 秒已写入、301 秒才完成比对的新内容误判为超时。
                    return WatchStep::Continue;
                }
                tracing::warn!(
                    room_id,
                    reason = kind.timeout_reason(),
                    "等待窗口到期且未写入有效媒体，结束本场"
                );
                let _ = self.kill_and_wait(room_id).await;
                return WatchStep::Finalize {
                    status: std::process::ExitStatus::default(),
                    reason: Some(kind.timeout_reason().into()),
                    confirmed: false,
                };
            }
            if !stalled {
                if self.process_media(room_id) {
                    *reroute_left = true;
                }
                return WatchStep::Continue;
            }
            if let Some(reason) = self.stop_reason(room_id) {
                tracing::info!(room_id, reason = %reason, "已有停录请求，不再重启 ffmpeg，直接收尾");
                let killed = self.kill_and_wait(room_id).await;
                self.settle_tail_before_stop(Some(app), room_id).await;
                return WatchStep::Finalize {
                    status: killed.unwrap_or_default(),
                    reason: Some(reason),
                    confirmed: true,
                };
            }
            // 回收前保存本次尝试身份；之后退出确认、补进度和记账都归这一进程。
            self.note_stream_interruption(room_id, Instant::now());
            let attempt = self.capture_line_exit_attempt(room_id);
            tracing::warn!(
                room_id,
                tail = %self.stderr_tail(room_id),
                "录制长时间没有新数据，回收进程并重连"
            );
            let Some(status) = self.kill_and_wait(room_id).await else {
                tracing::warn!(room_id, "旧录制进程尚未确认退出，暂不启动新进程并保留现场");
                return WatchStep::Continue;
            };
            let (failure, wait_cleared) = self
                .observe_process_end_with_probe(Some(app), room_id, status, Some("stalled"))
                .await;
            if wait_cleared {
                self.broadcast_room(app, room_id);
            }
            self.mark_gap(room_id);
            // 回收期间到达的用户停录优先于线路记账与重建。
            if let Some(reason) = self.stop_reason(room_id) {
                self.settle_tail_before_stop(Some(app), room_id).await;
                return WatchStep::Finalize {
                    status,
                    reason: Some(reason),
                    confirmed: true,
                };
            }
            if self
                .pending_scene_before_timeout(app, broker, room_id)
                .await
            {
                return WatchStep::Finalize {
                    status,
                    reason: Some("stream_ended".into()),
                    confirmed: true,
                };
            }
            if self.has_wait(room_id) {
                // 重连试启动卡死：回到等待，保持原截止，不消耗普通假死预算。
                self.detach_dead_child(room_id);
                self.note_wait_attempt(room_id);
                self.broadcast_room(app, room_id);
                return WatchStep::Continue;
            }
            self.note_recording_interruption(Some(app), room_id);
            let denied = self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|active| {
                    active.media_input.as_ref().is_some_and(|input| {
                        note_recording_denial(broker, room_id, input, &active.stderr_tail)
                    })
                });
            if denied {
                self.clear_stream_interruption(room_id);
                return WatchStep::Finalize {
                    status,
                    reason: Some("media_rejected".into()),
                    confirmed: false,
                };
            }
            if let Some(kind) = failure.and_then(wait_kind_for_code) {
                self.clear_stream_interruption(room_id);
                tracing::warn!(
                    room_id,
                    code = failure.unwrap_or(""),
                    "卡死回收后确认代理阻断，进入等待窗口"
                );
                self.wait_after_disconnect(room_id, kind, failure.unwrap_or("proxy_unknown"));
                self.broadcast_room(app, room_id);
                return WatchStep::Continue;
            }
            if failure.is_some_and(|code| proxy_code_class(code) == CodeClass::Transient)
                && *reroute_left
            {
                *reroute_left = false;
                self.clear_stream_interruption(room_id);
                self.note_recording_interruption(Some(app), room_id);
                tracing::info!(
                    room_id,
                    code = failure.unwrap_or(""),
                    "卡死回收后遇到临时代理失败，重新取流安全换线一次"
                );
                let outcome = self
                    .respawn_inner(app, broker, room_id, RespawnSpec::resume(false))
                    .await;
                match self.apply_respawn(app, room_id, trial, outcome).await {
                    RespawnHandled::Failed => {
                        return WatchStep::Finalize {
                            status,
                            reason: Some("stalled".into()),
                            confirmed: false,
                        };
                    }
                    _ => return WatchStep::Continue,
                }
            }
            if let Some(path) = self.active_file_path(room_id) {
                match self.session_disk_status(&path).await {
                    crate::disk::DiskStatus::Missing => {
                        self.clear_stream_interruption(room_id);
                        self.mark_gap(room_id);
                        return WatchStep::Finalize {
                            status,
                            reason: Some("disk_lost".into()),
                            confirmed: false,
                        };
                    }
                    crate::disk::DiskStatus::Low => {
                        self.clear_stream_interruption(room_id);
                        self.mark_gap(room_id);
                        return WatchStep::Finalize {
                            status,
                            reason: Some("disk_full".into()),
                            confirmed: false,
                        };
                    }
                    crate::disk::DiskStatus::Ready => {}
                }
            }
            if !self.is_shutting_down() {
                if let Some(attempt) = attempt.as_ref() {
                    self.note_line_exit_attempt(room_id, attempt);
                }
            }
            let stalls = self.bump_stall(room_id).await;
            if self.is_shutting_down() {
                return WatchStep::Continue;
            }
            if stalls <= MAX_STALL_RESTARTS {
                let outcome = self
                    .respawn_inner(app, broker, room_id, RespawnSpec::restart(true, true))
                    .await;
                match self.apply_respawn(app, room_id, trial, outcome).await {
                    RespawnHandled::Failed => {}
                    _ => return WatchStep::Continue,
                }
            }
            return WatchStep::Finalize {
                status,
                reason: Some("stalled".into()),
                confirmed: false,
            };
        };

        // 外接盘掉盘时 ffmpeg 常比监控轮询更早因 I/O 错误退出。
        let dir_missing = stop_reason.is_none() && self.target_dir_missing(room_id).await;
        if stop_reason.is_none() && !ffmpeg_exited_with_disk_full(status.code()) && !dir_missing {
            self.note_stream_interruption(room_id, Instant::now());
        }
        if dir_missing {
            tracing::warn!(
                room_id,
                "ffmpeg 退出后检测到录制目录不可用，按 disk_lost 收尾"
            );
            self.clear_stream_interruption(room_id);
            self.note_recording_interruption(Some(app), room_id);
            self.mark_gap(room_id);
            let _ = self
                .pending_scene_before_timeout(app, broker, room_id)
                .await;
            return WatchStep::Finalize {
                status,
                reason: Some("disk_lost".into()),
                confirmed: false,
            };
        }
        // 虎牙续录边界尚未结论（含秒退）：异步发起/等待闭合比对，本拍先不结算退出；
        // 进程已不在，继续轮询不阻塞停录与状态锁。
        if self.boundary_exit_pending(room_id).await {
            return WatchStep::Continue;
        }
        let (failure, wait_cleared) = self
            .observe_process_end_with_probe(Some(app), room_id, status, stop_reason.as_deref())
            .await;
        if wait_cleared {
            self.broadcast_room(app, room_id);
        }
        let denied = stop_reason.is_none()
            && self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|a| {
                    a.media_input.as_ref().is_some_and(|input| {
                        note_recording_denial(broker, room_id, input, &a.stderr_tail)
                    })
                });
        if denied {
            self.clear_stream_interruption(room_id);
            self.note_recording_interruption(Some(app), room_id);
            // 保留旧会话被拒绝的真实原因。新场仍受平台退避约束。
            let _ = self
                .pending_scene_before_timeout(app, broker, room_id)
                .await;
            return WatchStep::Finalize {
                status,
                reason: Some("media_rejected".into()),
                confirmed: false,
            };
        }
        if let Some(kind) = failure.and_then(wait_kind_for_code) {
            if stop_reason.is_none() {
                self.clear_stream_interruption(room_id);
                tracing::warn!(
                    room_id,
                    code = failure.unwrap_or(""),
                    "有效媒体后录制被代理阻断，进入 5 分钟等待"
                );
                self.wait_after_disconnect(room_id, kind, failure.unwrap_or("proxy_unknown"));
                self.note_recording_interruption(Some(app), room_id);
                self.broadcast_room(app, room_id);
                return WatchStep::Continue;
            }
        }
        if stop_reason.is_none()
            && failure.is_some_and(|code| proxy_code_class(code) == CodeClass::Transient)
            && *reroute_left
        {
            *reroute_left = false;
            self.clear_stream_interruption(room_id);
            self.note_recording_interruption(Some(app), room_id);
            tracing::info!(
                room_id,
                code = failure.unwrap_or(""),
                "临时代理失败，重新取流安全换线一次"
            );
            let outcome = self
                .respawn_inner(app, broker, room_id, RespawnSpec::resume(false))
                .await;
            match self.apply_respawn(app, room_id, trial, outcome).await {
                RespawnHandled::Failed => {}
                _ => return WatchStep::Continue,
            }
        }
        if stop_reason.is_none() && self.has_wait(room_id) && !self.process_media(room_id) {
            // 等待窗口内的重连试启动未写出媒体就失败：回到等待，不消耗普通失败次数。
            self.detach_dead_child(room_id);
            self.note_wait_attempt(room_id);
            self.broadcast_room(app, room_id);
            return WatchStep::Continue;
        }
        // 意外断流先续录；退出码 0 但只活了不到 EARLY_EXIT 的同样算断流（播放地址过期）。
        let early = self
            .elapsed(room_id)
            .is_some_and(|elapsed| elapsed < EARLY_EXIT);
        let retries = self.eof_retries(room_id);
        let duplicate_only = self.duplicate_only(room_id);
        let (huya, media_success) = {
            let inner = self.inner.lock().expect("录制状态被污染");
            let platform = inner
                .get(room_id)
                .map_or("", |active| active.platform.as_str());
            (
                platform == "huya",
                media_exit_succeeded(platform, status.success(), failure),
            )
        };
        let normal_eof = is_normal_eof(media_success, early, duplicate_only);
        if stop_reason.is_none() && normal_eof && retries >= MAX_EOF_RETRIES {
            // 命中正常退出复核保护前，先照顾用户停止/退出/移除；网络/代理阻断已在更早分支处理。
            if self.user_signal_pending(room_id) {
                return WatchStep::Continue;
            }
            if self
                .pending_scene_before_timeout(app, broker, room_id)
                .await
            {
                return WatchStep::Finalize {
                    status,
                    reason: Some("stream_ended".into()),
                    confirmed: true,
                };
            }
            if let Some(active) = self.inner.lock().expect("录制状态被污染").get_mut(room_id)
            {
                active.retry_limit = Some(RetryLimit::Eof);
            }
            self.clear_stream_interruption(room_id);
            self.note_recording_interruption(Some(app), room_id);
            tracing::warn!(retries, "多次复核仍未确认下播，按未确认结束收尾");
            return WatchStep::Finalize {
                status,
                reason: stop_reason,
                confirmed: false,
            };
        }
        // 虎牙的意外 EOF、秒退、非零退出与纯重复都要先复核同场；其他平台保持原探测条件。
        let probe = if huya {
            stop_reason.is_none()
        } else {
            should_probe_platform(stop_reason.as_deref(), media_success, early, retries)
        };
        if probe {
            let Some(mut scene) = self.scene_check(app, broker, room_id).await else {
                return WatchStep::Continue;
            };
            if scene == SceneCheck::Unknown {
                if self.sleep_or_shutdown(PLATFORM_RECHECK_DELAY).await {
                    return WatchStep::Continue;
                }
                let Some(rechecked) = self.scene_check(app, broker, room_id).await else {
                    return WatchStep::Continue;
                };
                scene = rechecked;
            }
            match scene {
                SceneCheck::Same => {
                    tracing::info!(room_id, "平台仍显示在播，按断流续录");
                    self.settle_short_promotion(room_id);
                    self.note_line_exit(room_id);
                    self.note_recording_interruption(Some(app), room_id);
                    let spec = if normal_eof {
                        RespawnSpec::restart(true, true)
                    } else {
                        RespawnSpec::restart_ordinary(true, true)
                    };
                    let outcome = self.respawn_inner(app, broker, room_id, spec).await;
                    match self.apply_respawn(app, room_id, trial, outcome).await {
                        RespawnHandled::Resumed | RespawnHandled::Trial => {
                            // 仅正常 EOF（有真实新内容的非秒退、非纯重复）消耗 EOF 复核次数。
                            if normal_eof {
                                self.bump_eof_retry(room_id);
                            }
                            return WatchStep::Continue;
                        }
                        RespawnHandled::Waiting | RespawnHandled::Cancelled => {
                            return WatchStep::Continue;
                        }
                        RespawnHandled::Failed => {
                            tracing::warn!(room_id, "平台仍显示在播，但续录失败，按未确认结束收尾");
                            return WatchStep::Finalize {
                                status,
                                reason: stop_reason,
                                confirmed: false,
                            };
                        }
                    }
                }
                SceneCheck::NewScene => {
                    self.clear_stream_interruption(room_id);
                    return WatchStep::Finalize {
                        status,
                        reason: resolve_offline_stop_reason(stop_reason, true),
                        confirmed: true,
                    };
                }
                SceneCheck::Offline(verdict) => {
                    self.clear_stream_interruption(room_id);
                    use crate::monitor::evidence::Verdict;
                    let mut settlement = OfflineSettlement::Superseded;
                    if let Verdict::OfflineReady(token) = verdict {
                        settlement = self.settle_offline(room_id, token).await;
                    } else if matches!(verdict, Verdict::OfflinePending | Verdict::OfflineDuplicate)
                    {
                        if self.sleep_or_shutdown(WAIT_OFFLINE_RECHECK).await {
                            return WatchStep::Continue;
                        }
                        let Some(rechecked) = self.scene_check(app, broker, room_id).await else {
                            return WatchStep::Continue;
                        };
                        match rechecked {
                            SceneCheck::Offline(Verdict::OfflineReady(token)) => {
                                settlement = self.settle_offline(room_id, token).await;
                            }
                            SceneCheck::NewScene => {
                                return WatchStep::Finalize {
                                    status,
                                    reason: resolve_offline_stop_reason(stop_reason, true),
                                    confirmed: true,
                                };
                            }
                            _ => {}
                        }
                    }
                    if settlement == OfflineSettlement::Confirmed {
                        return WatchStep::Finalize {
                            status,
                            reason: resolve_offline_stop_reason(stop_reason, true),
                            confirmed: true,
                        };
                    }
                    if settlement == OfflineSettlement::Growing {
                        tracing::info!(room_id, "平台报离线但录像仍在增长，不确认下播，按断流续录");
                        self.note_line_exit(room_id);
                        self.note_recording_interruption(Some(app), room_id);
                        let spec = if normal_eof {
                            RespawnSpec::restart(true, true)
                        } else {
                            RespawnSpec::restart_ordinary(true, true)
                        };
                        let outcome = self.respawn_inner(app, broker, room_id, spec).await;
                        match self.apply_respawn(app, room_id, trial, outcome).await {
                            RespawnHandled::Resumed | RespawnHandled::Trial => {
                                if normal_eof {
                                    self.bump_eof_retry(room_id);
                                }
                                return WatchStep::Continue;
                            }
                            RespawnHandled::Waiting | RespawnHandled::Cancelled => {
                                return WatchStep::Continue;
                            }
                            RespawnHandled::Failed => {
                                tracing::warn!(room_id, "录像仍增长但续录失败，按未确认结束收尾");
                                return WatchStep::Finalize {
                                    status,
                                    reason: stop_reason,
                                    confirmed: false,
                                };
                            }
                        }
                    }
                    // 证据不足/增长未知：干净 EOF 有限复核仍不确认，非干净退出交给下方续录分支。
                    if normal_eof {
                        self.bump_eof_retry(room_id);
                        return WatchStep::Continue;
                    }
                }
                SceneCheck::Unknown => {
                    self.clear_stream_interruption(room_id);
                    self.note_recording_interruption(Some(app), room_id);
                    tracing::warn!(room_id, "平台状态未知，按未确认结束收尾");
                    return WatchStep::Finalize {
                        status,
                        reason: stop_reason,
                        confirmed: false,
                    };
                }
            }
        }
        if stop_reason.is_none() && !normal_eof {
            if self.is_shutting_down() {
                return WatchStep::Continue;
            }
            self.note_line_exit(room_id);
            self.note_recording_interruption(Some(app), room_id);
            let outcome = self
                .respawn_inner(
                    app,
                    broker,
                    room_id,
                    RespawnSpec::restart_ordinary(true, true),
                )
                .await;
            match self.apply_respawn(app, room_id, trial, outcome).await {
                RespawnHandled::Resumed
                | RespawnHandled::Trial
                | RespawnHandled::Waiting
                | RespawnHandled::Cancelled => return WatchStep::Continue,
                RespawnHandled::Failed => {
                    let Some(outcome) = self.confirm_offline_twice(app, broker, room_id).await
                    else {
                        return WatchStep::Continue;
                    };
                    tracing::warn!(room_id, ?outcome, "续录失败，按平台状态收尾");
                    return offline_recheck_finalize(outcome, status, stop_reason);
                }
            }
        }
        let confirmed = stop_reason.is_some();
        WatchStep::Finalize {
            status,
            reason: stop_reason,
            confirmed,
        }
    }

    async fn watch_tick(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        session_id: &str,
        trial: &mut Option<SegmentTrial>,
        reroute_left: &mut bool,
    ) -> WatchStep {
        if self.room_removed(room_id) {
            self.cancel_quick_observation(room_id);
            if let Some(done) = trial.take() {
                self.discard_segment_trial(room_id, done).await;
            }
            let status = if self.has_child(room_id) {
                self.graceful_stop_and_wait(room_id)
                    .await
                    .unwrap_or_default()
            } else {
                std::process::ExitStatus::default()
            };
            self.settle_tail_before_stop(Some(app), room_id).await;
            tracing::info!(room_id, "房间已删除，结束本次录制");
            return WatchStep::Finalize {
                status,
                reason: Some("stopped".into()),
                confirmed: false,
            };
        }
        if let Some(reason) = self.stop_reason(room_id) {
            self.cancel_quick_observation(room_id);
            if let Some(done) = trial.take() {
                self.discard_segment_trial(room_id, done).await;
            }
            let status = match self.poll_exit(room_id) {
                Some((status, _)) => status,
                // 仍在运行：沿用优雅停止窗口，退出后下一拍收尾；无进程等待直接收尾。
                None if self.has_child(room_id) => return WatchStep::Continue,
                None => std::process::ExitStatus::default(),
            };
            self.settle_tail_before_stop(Some(app), room_id).await;
            return WatchStep::Finalize {
                status,
                reason: Some(reason),
                confirmed: true,
            };
        }
        if self.has_child(room_id) {
            // 不等 HLS 缓冲耗尽或把本地撤权误判为源站 403。保留尾包，再按当前身份只取一次。
            let reauthorize = self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|a| a.recording.session_id == session_id && a.soop_identity_expired());
            if reauthorize {
                let Some(status) = self.graceful_stop_and_wait(room_id).await else {
                    return WatchStep::Continue;
                };
                self.observe_process_end_with_probe(Some(app), room_id, status, Some("soop_login"))
                    .await;
                self.detach_dead_child(room_id);
                if crate::soop_auth::verifying() {
                    let room = self.db.get_room(room_id).ok().flatten();
                    {
                        let mut inner = self.inner.lock().expect("录制状态被污染");
                        if let Some(active) = inner.get_mut(room_id) {
                            active.recording.waiting_reason = Some("soop_login".into());
                        }
                    }
                    self.broadcast_room(app, room_id);
                    let channel = room.as_ref().map(|r| r.room_key.as_str());
                    tokio::select! {
                        _ = crate::soop_auth::wait_for_session(channel) => {}
                        _ = self.sleep_respawn_delay(room_id, session_id, Duration::from_secs(120)) => {
                            if self.respawn_abort_reason(room_id, session_id).is_some() {
                                return WatchStep::Continue;
                            }
                            return WatchStep::Finalize {status, reason: Some("soop_access_changed".into()), confirmed:false};
                        }
                    }
                    if self.respawn_abort_reason(room_id, session_id).is_some() {
                        return WatchStep::Continue;
                    }
                    {
                        let mut inner = self.inner.lock().expect("录制状态被污染");
                        if let Some(active) = inner.get_mut(room_id) {
                            active.recording.waiting_reason = None;
                        }
                    }
                    self.broadcast_room(app, room_id);
                }
                if self.stop_reason(room_id).is_none() && !crate::soop_auth::account_blocked() {
                    let outcome = self
                        .respawn_inner(app, broker, room_id, RespawnSpec::resume(false))
                        .await;
                    if !matches!(
                        self.apply_respawn(app, room_id, trial, outcome).await,
                        RespawnHandled::Failed
                    ) {
                        return WatchStep::Continue;
                    }
                }
                return WatchStep::Finalize {
                    status,
                    reason: self
                        .stop_reason(room_id)
                        .or_else(|| Some("soop_access_changed".into())),
                    confirmed: false,
                };
            }
            return self
                .tick_with_child(app, broker, room_id, trial, reroute_left)
                .await;
        }
        if trial.is_some() {
            // 先让试启动采样截止前的真实进度；只有仍未恢复才由下面的到期检查收尾。
            let step = self
                .tick_segment_trial(app, broker, room_id, session_id, trial, reroute_left)
                .await;
            if !matches!(step, WatchStep::Continue) {
                return step;
            }
        }
        if let Some(kind) = self.wait_expired_kind(room_id) {
            if self
                .pending_scene_before_timeout(app, broker, room_id)
                .await
            {
                if let Some(done) = trial.take() {
                    self.isolate_segment_trial_for_new_scene(room_id, done)
                        .await;
                }
                if self.has_child(room_id) {
                    let _ = self.kill_and_wait(room_id).await;
                }
                return WatchStep::Finalize {
                    status: std::process::ExitStatus::default(),
                    reason: Some("stream_ended".into()),
                    confirmed: true,
                };
            }
            if let Some(done) = trial.take() {
                self.discard_segment_trial(room_id, done).await;
            }
            if self.has_child(room_id) {
                let _ = self.kill_and_wait(room_id).await;
            }
            tracing::warn!(
                room_id,
                reason = kind.timeout_reason(),
                "等待窗口过期，结束本场"
            );
            return WatchStep::timeout(kind);
        }
        // 同场另存还在试录时，旧 Active 已摘掉子进程。只有试录完成或已被回收
        // 才能再取流，否则下一轮会覆盖 trial，丢下仍显示「录制中」的会话。
        // 保持在等待截止判断之后，让试录不能延长网络/修复窗口。
        // 试片失败后的普通重建也可能直接恢复到原档，不能在同一拍再次取流。
        if trial.is_some() || self.has_child(room_id) {
            return WatchStep::Continue;
        }
        if self.has_wait(room_id) {
            return self
                .tick_waiting(app, broker, room_id, trial, reroute_left)
                .await;
        }
        if self.active(room_id).is_none() {
            return WatchStep::StopWatcher;
        }
        self.reconnect_without_window(app, broker, room_id, trial, reroute_left)
            .await
    }

    fn spawn_watcher(self: &Arc<Self>, app: AppHandle, room_id: String, session_id: String) {
        if !self.reserve_watcher(&room_id, &session_id) {
            tracing::debug!(room_id, session_id = %session_id, "watcher 已存在，跳过重复挂载");
            return;
        }
        let recorder = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut trial: Option<SegmentTrial> = None;
            let mut reroute_left = true;
            let mut current_session = session_id.clone();
            // 只记住本 watcher 当前会话上次发出的媒体时长；复用已有 ~1s 轮询，
            // 仅在真实媒体进度变化时发轻量事件，不读库、不广播整行 RoomView。
            let mut last_media_duration_ms = None;
            loop {
                let Some(rec) = recorder.upgrade() else {
                    break;
                };
                // 整个轮次（含睡眠与试启动清理）持有 watcher_work 读锁，
                // 退出排空时不会与仍在启动/清理的新段试启动竞态。
                let _work = rec.watcher_work.read().await;
                // 主动画质接管由原循环串行处理：旧 watcher 必须先交换会话再进入下一轮监控，
                // 避免迟到旧事件把新段停掉或覆盖新会话状态。
                match rec
                    .handle_pending_quality_handoff(&app, &room_id, &current_session)
                    .await
                {
                    handoff::PendingQualityHandled::None => {}
                    handoff::PendingQualityHandled::Stayed => continue,
                    handoff::PendingQualityHandled::Switched(next) => {
                        rec.replace_watcher_session(&room_id, &current_session, &next);
                        current_session = next;
                        last_media_duration_ms = None;
                        reroute_left = true;
                        continue;
                    }
                }
                let mut handoff_rx = rec.quality_handoff_tx.subscribe();
                if rec.has_pending_quality_handoff(&room_id) {
                    continue;
                }
                let sleep = rec
                    .inner
                    .lock()
                    .expect("录制状态被污染")
                    .get(&room_id)
                    .and_then(|active| active.wait.as_ref().map(|wait| (active, wait)))
                    .map(|(active, wait)| {
                        // 剩余时间决定睡眠上限，保证 299/300 秒边界不被轮询拖后。
                        let now_mono = Instant::now();
                        let now_wall_ms = crate::clock::now_ms();
                        let remaining = wait.remaining(now_mono, now_wall_ms);
                        if remaining.is_zero()
                            && boundary_defer_allowed(active, now_mono, now_wall_ms)
                        {
                            // 已到期但在有限宽限内：后台边界比对尚在进行/待比对，短间隔轮询等结果。
                            Duration::from_millis(50)
                        } else {
                            remaining.min(Duration::from_millis(1000))
                        }
                    })
                    .unwrap_or(Duration::from_millis(1000));
                let interrupted = tokio::select! {
                    interrupted = rec.sleep_or_shutdown(sleep) => interrupted,
                    changed = handoff_rx.changed() => {
                        changed.is_err() && rec.is_shutting_down()
                    }
                };
                if interrupted || rec.is_shutting_down() {
                    if let Some(done) = trial.take() {
                        rec.discard_segment_trial(&room_id, done).await;
                    }
                    break;
                }
                if rec.has_pending_quality_handoff(&room_id) {
                    continue;
                }
                if !rec.watcher_should_continue(&room_id, &current_session) {
                    break;
                }
                if rec.is_upgrading(&room_id) {
                    continue;
                }
                rec.track_title(&room_id);
                let broker = app.state::<crate::state::AppState>().broker.clone();
                if trial.is_none() {
                    rec.schedule_restore(&app, &broker, &room_id);
                }
                let step = rec
                    .watch_tick(
                        &app,
                        &broker,
                        &room_id,
                        &current_session,
                        &mut trial,
                        &mut reroute_left,
                    )
                    .await;
                let duration = rec
                    .inner
                    .lock()
                    .expect("录制状态被污染")
                    .get(&room_id)
                    .filter(|active| active.recording.session_id == current_session)
                    .and_then(|active| active.recording.media_duration_ms);
                if let Some(media_duration_ms) =
                    duration.filter(|_| duration != last_media_duration_ms)
                {
                    if let Err(err) = app.emit(
                        "recording://progress",
                        serde_json::json!({
                            "roomId": &room_id,
                            "sessionId": &current_session,
                            "mediaDurationMs": media_duration_ms,
                        }),
                    ) {
                        tracing::debug!(%room_id, %err, "广播录制媒体进度失败");
                    }
                }
                last_media_duration_ms = duration;
                match step {
                    WatchStep::Continue => {}
                    WatchStep::StopWatcher => break,
                    WatchStep::Finalize {
                        status,
                        reason,
                        confirmed,
                    } => {
                        if let Some(done) = trial.take() {
                            rec.discard_segment_trial(&room_id, done).await;
                        }
                        let finished = rec
                            .finalize(
                                &app,
                                &room_id,
                                &current_session,
                                status,
                                reason,
                                confirmed,
                                true,
                            )
                            .await;
                        if finished {
                            break;
                        }
                    }
                    WatchStep::Handover { session_id: next } => {
                        rec.release_watcher(&room_id, &current_session);
                        rec.spawn_watcher(app.clone(), room_id.clone(), next);
                        current_session = String::new();
                        break;
                    }
                }
            }
            if let Some(rec) = recorder.upgrade() {
                if !current_session.is_empty() {
                    rec.release_watcher(&room_id, &current_session);
                }
            }
        });
    }

    fn stderr_tail(&self, room_id: &str) -> String {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| tail_text(&active.stderr_tail))
            .unwrap_or_default()
    }

    /// 检查该路录制的目标父目录是否已离线/消失（外接盘拔出或网络卷断连）。
    async fn target_dir_missing(&self, room_id: &str) -> bool {
        let Some(parent) = self
            .active_file_path(room_id)
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
        else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            matches!(
                crate::disk::status(&parent),
                crate::disk::DiskStatus::Missing
            )
        })
        .await
        .unwrap_or(false)
    }

    fn process_scan_target(&self, room_id: &str) -> Option<(PathBuf, u32)> {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .map(|active| {
                (
                    PathBuf::from(&active.recording.file_path),
                    active.process_seq,
                )
            })
    }

    /// 文件是否已经 STALL_TIMEOUT 没有增长；活着且正常写入时顺便刷新基线。
    async fn stalled_with_probe(self: &Arc<Self>, app: Option<&AppHandle>, room_id: &str) -> bool {
        let (stalled, probe_media) = self.stalled_inner(app, room_id).await;
        if let (Some(app), Some(target)) = (app, probe_media) {
            self.schedule_live_media_probe(app.clone(), target);
        }
        stalled
    }

    #[cfg(test)]
    async fn stalled(&self, app: Option<&AppHandle>, room_id: &str) -> bool {
        self.stalled_inner(app, room_id).await.0
    }

    async fn stalled_inner(
        &self,
        app: Option<&AppHandle>,
        room_id: &str,
    ) -> (bool, Option<media_probe::LiveProbeTarget>) {
        let Some((path, seq)) = self.process_scan_target(room_id) else {
            return (false, None);
        };
        let scan_path = path.clone();
        let scan = match tokio::task::spawn_blocking(move || try_scan_parts(&scan_path)).await {
            Ok(Ok(scan)) => scan,
            _ => {
                // 读目录/元数据或统计任务失败是增长未知，本轮不能据此判定假死。
                tracing::warn!(room_id, "统计录制分片大小失败，本轮跳过假死判定");
                return (false, None);
            }
        };
        let bytes = scan.bytes;
        let now_ms = self.mono_now_ms();
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return (false, None);
        };
        if active.process_seq != seq || Path::new(&active.recording.file_path) != path {
            return (false, None);
        }
        // 查重仍在途时，物理字节增长先阻止把比对耗时误判成源站假死；
        // 只有有效新增才推进时间轴、预算与离线证据。
        let boundary_pending = active
            .boundary
            .as_ref()
            .is_some_and(|tracker| !tracker.is_resolved());
        let obs = observe_active_media(active, &path, bytes, scan.part_or(active.first_part));
        let has_commit = obs.respawn_commit.is_some();
        let respawn_commit = obs.respawn_commit;
        let report_recovery = obs.report_recovery;
        let wait_cleared = obs.wait_cleared;
        let media_changed = obs.media_changed;
        let clear_db_video_size = obs.clear_db_video_size;
        let probe_media = obs.probe_media;
        let duplicate_only = active_duplicate_only(active);
        let grew = bytes > active.last_bytes;
        let wrote = grew && obs.wrote;
        if grew {
            active.last_bytes = bytes;
            // 非虎牙无边界进程保持旧基线刷新规则；有边界判重的进程与虎牙一致，
            // 只让有效新增或未决查重期间的物理增长续命，已确认纯重复不算有效增长。
            let boundary_gate = active.platform == "huya" || active.boundary.is_some();
            if !duplicate_only && (!boundary_gate || obs.wrote || boundary_pending) {
                active.last_growth = Instant::now();
                if !boundary_gate || obs.wrote {
                    active.stalls = 0;
                }
            }
        }
        // 四平台共用同一稳定判定：只认有效新增、进度真实推进且跨时段累计满 60 秒；
        // 不依赖物理增长基线 last_bytes，避免查重未决期间推进的进度被后续轮询吞掉。
        if obs.formal_media {
            restoration::quick_formal_media(self, active, Instant::now());
        }
        if obs.wrote && note_stability_growth(active, obs.progress_ms, bytes, now_ms) {
            restoration::promotion_stable(self, active);
        }
        let stalled = !grew && active.last_growth.elapsed() >= STALL_TIMEOUT;
        drop(inner);
        self.apply_respawn_commit(app, room_id, respawn_commit);
        self.persist_report_recovery(app, report_recovery);
        if clear_db_video_size && !has_commit {
            if let Some(target) = probe_media.as_ref() {
                let _sync = self
                    .video_size_sync
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = self
                    .db
                    .update_recording_video_size(&target.session_id, None);
            }
        }
        if media_changed && !has_commit {
            if let Some(app) = app {
                self.broadcast_room(app, room_id);
            }
        }
        if wrote {
            // 只有真实新增的有效写入才撤销旧离线证据；假死/无新增不能洗掉离线证据。
            crate::monitor::evidence::revoke_offline(room_id);
        }
        if wait_cleared {
            let _ = self.waiting_notice_by_room(room_id, false);
        }
        (stalled, probe_media)
    }

    async fn bump_stall(&self, room_id: &str) -> u32 {
        let Some(path) = self.active_file_path(room_id) else {
            return u32::MAX;
        };
        let bytes = tokio::task::spawn_blocking(move || segment::parts_total(&path))
            .await
            .unwrap_or(0);
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return u32::MAX;
        };
        active.stalls += 1;
        active.last_growth = Instant::now();
        active.last_bytes = bytes;
        active.stalls
    }

    /// 删房兜底：Unix 先 SIGINT、Windows 先经 stdin 写入 `q`，共用 4 秒窗口让 FFmpeg
    /// 写完尾帧；仍不退出再强杀并有限等待回收。
    async fn graceful_stop_and_wait(&self, room_id: &str) -> Option<std::process::ExitStatus> {
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(active) = inner.get_mut(room_id) {
                active.request_stop();
            }
        }
        for _ in 0..45 {
            if let Some((status, _)) = self.poll_exit(room_id) {
                return Some(status);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.kill_and_wait(room_id).await
    }

    /// 杀掉卡住的 ffmpeg 并等它真的退出：否则续录会和旧进程抢同一批分片。
    async fn kill_and_wait(&self, room_id: &str) -> Option<std::process::ExitStatus> {
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let active = inner.get_mut(room_id)?;
            let child = active.child.as_mut()?;
            let _ = child.start_kill();
        }
        for _ in 0..60 {
            if let Some((status, _)) = self.poll_exit(room_id) {
                return Some(status);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    fn poll_exit(&self, room_id: &str) -> Option<(std::process::ExitStatus, Option<String>)> {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let active = inner.get_mut(room_id)?;
        let status = active.poll_child()?;
        Some((status, active.stop_reason.clone()))
    }

    fn has_child(&self, room_id: &str) -> bool {
        self.inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|active| active.child.is_some())
    }

    /// 下次重建前隔离上一次未确认的等待试连；成功后仅清除同会话下同一片标记。
    /// 隔离失败保留现场与标记，交由调用方放弃本次重建/收尾时继续保全。
    async fn isolate_waiting_trial(
        &self,
        room_id: &str,
        session_id: &str,
        path: &Path,
        first: u32,
    ) -> bool {
        if let Err(err) = splicing::isolate_trial(path, first).await {
            tracing::warn!(
                room_id,
                first,
                %err,
                "隔离上一次未确认的试录分片失败，保留现场并放弃本次重建"
            );
            return false;
        }
        if let Some(active) = self.inner.lock().expect("录制状态被污染").get_mut(room_id) {
            if active.recording.session_id == session_id && active.waiting_trial == Some(first) {
                active.waiting_trial = None;
            }
        }
        true
    }

    /// 旧场续录等待/退避/拿流/提交期间若已确认换场：停止旧会话并把结论交给统一调度。
    async fn cancel_respawn_for_new_scene(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
    ) -> bool {
        if !crate::monitor::evidence::has_pending_scene(room_id)
            && !self.scene_start_tracked(room_id)
        {
            return false;
        }
        if self.scene_start_tracked(room_id)
            || self.scene_check(app, broker, room_id).await == Some(SceneCheck::NewScene)
        {
            {
                let mut inner = self.inner.lock().expect("录制状态被污染");
                if let Some(active) = inner.get_mut(room_id) {
                    if active.stop_reason.is_none() {
                        active.stop_reason = Some("stream_ended".into());
                        active.request_stop();
                    }
                }
            }
            tracing::info!(
                room_id,
                "旧场续录期间确认换场，取消旧场接管并保留待新场开录请求"
            );
            return true;
        }
        false
    }

    /// 当前 Active 仍与资格摘要对应的同一次正式接管，且没有进入新的等待/待提交变化。
    fn early_respawn_selection_if_current(
        &self,
        room_id: &str,
        session_id: &str,
        snapshot: &early_retry::RespawnSnapshot,
    ) -> Option<LineSelection> {
        let inner = self.inner.lock().expect("录制状态被污染");
        let active = inner.get(room_id)?;
        if active.recording.session_id != session_id
            || active.stop_reason.is_some()
            || active.process_seq != snapshot.process_seq
            || active.restarts != snapshot.restarts
            || active.confirmed_media != snapshot.confirmed_media
            || active.pending_respawn.is_some()
            || active.pending_settings.is_some()
            || active.pending_media.is_some()
            || active.wait.is_some()
            || active.platform != snapshot.platform
            || active.qn != snapshot.qn
            || active.codec != snapshot.codec
            || active.format != snapshot.format
            || active.live_started_at != snapshot.live_started_at
            || active.live_started_source != snapshot.live_started_source
        {
            return None;
        }
        Some(LineSelection::snapshot(active, self.mono_now_ms()))
    }

    /// 在锁外按当前生效设置、线路记忆、出口/凭据与冷却复核提前重试资格。
    fn qualify_early_respawn(
        &self,
        broker: &StreamBroker,
        room_id: &str,
        reference: &crate::platform::RoomRef,
        room: &RoomRecord,
        snapshot: &early_retry::RespawnSnapshot,
        selection: &LineSelection,
    ) -> Result<early_retry::QualifiedBackup, early_retry::Refusal> {
        let (_, _, prefs, _, _) = self.effective_start_settings(room);
        let summary = &snapshot.summary;
        let route_ready = broker.early_refetch_ready(
            reference,
            room_id,
            &summary.route,
            summary.credential_generation,
            summary.egress_key,
            None,
        );
        let context = early_retry::QualifyContext {
            now_ms: self.mono_now_ms(),
            process_seq: snapshot.process_seq,
            restarts: snapshot.restarts,
            confirmed_media: snapshot.confirmed_media,
            ordinary_disconnect: true,
            pending_changes: snapshot.pending_changes || snapshot.wait,
            platform: &snapshot.platform,
            active_qn: snapshot.qn,
            active_codec: snapshot.codec,
            active_format: snapshot.format,
            live_started_at: snapshot.live_started_at,
            live_started_source: snapshot.live_started_source,
            current_prefs: prefs,
            current_preferred_line: room.record_line.as_deref(),
            credential_generation: crate::credential::generation(&snapshot.platform),
            route_ready,
            selection,
        };
        let qualified = early_retry::qualify(summary, &context)?;
        if !broker.early_refetch_ready(
            reference,
            room_id,
            &summary.route,
            summary.credential_generation,
            summary.egress_key,
            Some(&qualified.target),
        ) {
            return Err(early_retry::Refusal::RouteUnavailable);
        }
        Ok(qualified)
    }

    /// 首次提前重试被撤销或候选变更时，只等满原退避起点到 3 秒的剩余部分。
    async fn sleep_original_backoff_remaining(
        &self,
        room_id: &str,
        session_id: &str,
        timing: early_retry::BackoffTiming,
    ) -> bool {
        let remaining = timing.remaining_ms(self.mono_now_ms());
        if remaining <= 0 {
            return false;
        }
        self.sleep_respawn_delay(room_id, session_id, Duration::from_millis(remaining as u64))
            .await
    }

    #[cfg(test)]
    pub(crate) fn early_retry_metrics(&self) -> early_retry::MetricSnapshot {
        self.early_retry_metrics.snapshot()
    }

    /// 断流续录/恢复/升级共用的重启逻辑。
    ///
    /// 重新取流走 broker.media_plan（重连用 fresh）与 proxy::media::prepare；
    /// 兼容时在同一文件续写下一个分片号，不兼容时交还调用方做同场换文件分组。
    async fn respawn_inner(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        spec: RespawnSpec,
    ) -> RespawnOutcome {
        // 房间已经被删除就别再续录：用户已经不关心这场直播了（F2）。
        if self.room_removed(room_id) {
            tracing::info!(room_id, "房间已删除，不再续录");
            return RespawnOutcome::Cancelled;
        }
        if self
            .cancel_respawn_for_new_scene(app, broker, room_id)
            .await
        {
            return RespawnOutcome::Cancelled;
        }
        let backoff_started_ms = self.mono_now_ms();
        // 取快照后立刻放锁：下面要 await 解析线路，持有 std::sync::Mutex 会卡死整个录制表。
        let (
            session_id,
            path,
            restarts,
            codec,
            format,
            segment_secs,
            confirmed,
            platform,
            duplicate_parts,
            retained_from,
            delay,
            selection,
            early_snapshot,
        ) = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return RespawnOutcome::Cancelled;
            };
            if active.stop_reason.is_some() {
                return RespawnOutcome::Cancelled;
            }
            if spec.budget == RespawnBudget::Restart && active.restarts >= MAX_RESTARTS {
                active.retry_limit = Some(RetryLimit::Consecutive);
                tracing::warn!(restarts = active.restarts, "续录次数用尽");
                return RespawnOutcome::Failed;
            }
            let now_ms = self.mono_now_ms();
            if spec.budget == RespawnBudget::Restart && !self.can_restart(room_id, now_ms) {
                active.retry_limit = Some(RetryLimit::Rolling);
                tracing::warn!("同场 10 分钟内普通进程重建达到上限");
                return RespawnOutcome::Failed;
            }
            let delay = respawn_backoff(&spec, active.restarts);
            // 主动升级必须按目标档位重新探测，不套用当前档位的同档选线偏好；等待试连与普通重建沿用短期线路记忆。
            let selection = (spec.budget != RespawnBudget::Upgrade)
                .then(|| LineSelection::snapshot(active, now_ms));
            let early_snapshot = spec
                .early_retry
                .then(|| early_retry::RespawnSnapshot::capture(active))
                .flatten();
            (
                active.recording.session_id.clone(),
                PathBuf::from(&active.recording.file_path),
                active.restarts,
                active.codec,
                active.format,
                active.split.segment_secs,
                active.confirmed_media,
                active.platform.clone(),
                active.duplicate_parts.clone(),
                active
                    .cuts
                    .iter()
                    .map(|cut| cut.new_part)
                    .max()
                    .unwrap_or(0),
                delay,
                selection,
                early_snapshot,
            )
        };
        let room = match self.db.get_room(room_id) {
            Ok(Some(room)) => room,
            Ok(None) => return RespawnOutcome::Cancelled,
            Err(err) => {
                tracing::warn!(%err, room_id, "续录读取房间失败");
                return RespawnOutcome::Failed;
            }
        };
        let reference = crate::monitor::room_ref(&room);
        let timing = delay.map(|delay| early_retry::BackoffTiming::new(delay, backoff_started_ms));
        let mut early_active = false;
        if let (Some(_), Some(snapshot), Some(selection_snapshot)) =
            (timing, early_snapshot.as_ref(), selection.as_ref())
        {
            if snapshot.restarts == 0 && snapshot.confirmed_media {
                match self.qualify_early_respawn(
                    broker,
                    room_id,
                    &reference,
                    &room,
                    snapshot,
                    selection_snapshot,
                ) {
                    Ok(qualified) => {
                        self.early_retry_metrics.note_qualified();
                        tracing::info!(
                            room_id,
                            backup_line = %qualified.identity.line_id,
                            "首次普通断流具备提前重试资格"
                        );
                        early_active = true;
                    }
                    Err(reason) => {
                        self.early_retry_metrics.note_rejected();
                        tracing::debug!(
                            room_id,
                            reason = reason.code(),
                            "首次普通断流不满足提前重试资格"
                        );
                    }
                }
            }
        }
        // 给 CDN 一点时间回收上一条连接；等待/升级路径用 skip_delay 直接重连。
        // 四平台普通重建按已接管次数等待 3/6/12 秒，期间可被退出/停录/移除/换场打断。
        // 只有合格摘要存在时首次提前到 1 秒；后续 6/12 秒始终按原时间表。
        if let Some(delay) = delay {
            let wait_ms = if early_active {
                timing
                    .expect("提前重试必须有退避时间表")
                    .early_wait_ms(self.mono_now_ms())
            } else {
                delay.as_millis().min(i64::MAX as u128) as i64
            };
            tracing::info!(
                platform,
                restarts,
                delay_ms = delay.as_millis() as u64,
                wait_ms,
                early_retry = early_active,
                "普通重建前等待"
            );
            if wait_ms > 0
                && self
                    .sleep_respawn_delay(
                        room_id,
                        &session_id,
                        Duration::from_millis(wait_ms as u64),
                    )
                    .await
            {
                tracing::info!(room_id, "退出/停录/移除或会话变化，打断续录等待");
                return RespawnOutcome::Cancelled;
            }
            if self.respawn_abort_reason(room_id, &session_id).is_some() {
                return RespawnOutcome::Cancelled;
            }
        }
        if self
            .cancel_respawn_for_new_scene(app, broker, room_id)
            .await
        {
            return RespawnOutcome::Cancelled;
        }
        let mut reroute_left = spec.allow_reroute;
        let mut recheck_address = confirmed && spec.budget == RespawnBudget::Restart;
        let mut fresh = spec.fresh;
        let mut remaining = None;
        let mut early_ready = false;
        let acquired = loop {
            if self
                .cancel_respawn_for_new_scene(app, broker, room_id)
                .await
            {
                return RespawnOutcome::Cancelled;
            }
            let Ok(Some(current)) = self.db.get_room(room_id) else {
                return RespawnOutcome::Cancelled;
            };
            let (_, _, prefs, _, _) = self.effective_start_settings(&current);
            let line = current.record_line.clone();
            let mut early_expected: Option<early_retry::BackupIdentity> = None;
            if early_active {
                let Some(snapshot) = early_snapshot.as_ref() else {
                    return RespawnOutcome::Cancelled;
                };
                let Some(selection_now) =
                    self.early_respawn_selection_if_current(room_id, &session_id, snapshot)
                else {
                    if self.respawn_abort_reason(room_id, &session_id).is_some() {
                        return RespawnOutcome::Cancelled;
                    }
                    return RespawnOutcome::Cancelled;
                };
                match self.qualify_early_respawn(
                    broker,
                    room_id,
                    &reference,
                    &current,
                    snapshot,
                    &selection_now,
                ) {
                    Ok(qualified) => early_expected = Some(qualified.identity),
                    Err(reason) => {
                        if self.respawn_abort_reason(room_id, &session_id).is_some() {
                            return RespawnOutcome::Cancelled;
                        }
                        early_active = false;
                        self.early_retry_metrics.note_rejected();
                        tracing::info!(
                            room_id,
                            reason = reason.code(),
                            "提前重试资格在发起前失效，等待原退避剩余时间"
                        );
                        if let Some(timing) = timing {
                            if self
                                .sleep_original_backoff_remaining(room_id, &session_id, timing)
                                .await
                            {
                                return RespawnOutcome::Cancelled;
                            }
                        }
                        if self.respawn_abort_reason(room_id, &session_id).is_some() {
                            return RespawnOutcome::Cancelled;
                        }
                        if self
                            .cancel_respawn_for_new_scene(app, broker, room_id)
                            .await
                        {
                            return RespawnOutcome::Cancelled;
                        }
                        continue;
                    }
                }
            }
            let early_used = early_expected.is_some();
            let outcome: acquisition::RespawnAcquireOutcome = if let Some(expected) =
                early_expected.as_ref()
            {
                acquisition::acquire_media_early_once_with_clock(
                    broker,
                    room_id,
                    &reference,
                    line.as_deref(),
                    prefs,
                    remaining.take(),
                    selection.as_ref(),
                    expected,
                    Some(&**self),
                )
                .await
            } else {
                let acquire = acquire_media_once_with_clock(
                    broker,
                    room_id,
                    &reference,
                    line.as_deref(),
                    prefs,
                    fresh,
                    remaining.take(),
                    selection.as_ref(),
                    Some(&**self),
                );
                if platform == "soop" {
                    tokio::select! {
                        result = acquire => result.into(),
                        cancelled = self.sleep_respawn_delay(room_id, &session_id, Duration::from_secs(120)) => {
                            return if cancelled { RespawnOutcome::Cancelled } else { RespawnOutcome::Failed };
                        }
                    }
                } else {
                    acquire.await.into()
                }
            };
            match outcome {
                acquisition::RespawnAcquireOutcome::Ready(a) => {
                    let Ok(Some(latest)) = self.db.get_room(room_id) else {
                        return RespawnOutcome::Cancelled;
                    };
                    if latest.record_line != line
                        || self.effective_start_settings(&latest).2 != prefs
                    {
                        remaining = Some((a.routed, a.candidates));
                        fresh = true;
                        if early_used {
                            early_active = false;
                            self.early_retry_metrics.note_rejected();
                            tracing::info!(
                                room_id,
                                "提前重试期间配置变化，撤销提前资格并等待原退避剩余时间"
                            );
                            if let Some(timing) = timing {
                                if self
                                    .sleep_original_backoff_remaining(room_id, &session_id, timing)
                                    .await
                                {
                                    return RespawnOutcome::Cancelled;
                                }
                            }
                            if self.respawn_abort_reason(room_id, &session_id).is_some() {
                                return RespawnOutcome::Cancelled;
                            }
                            if let Some(err) = remaining.as_ref().and_then(|(routed, _)| {
                                broker.request_backoff(&reference, &routed.route)
                            }) {
                                self.early_retry_metrics.note_rejected();
                                tracing::warn!(
                                    %err,
                                    room_id,
                                    "提前重试延后期间遇到新的请求冷却，按原错误结束本次续录"
                                );
                                return RespawnOutcome::Failed;
                            }
                            if self
                                .cancel_respawn_for_new_scene(app, broker, room_id)
                                .await
                            {
                                return RespawnOutcome::Cancelled;
                            }
                        }
                        continue;
                    }
                    if early_used {
                        let recheck = match early_snapshot.as_ref().and_then(|snapshot| {
                            self.early_respawn_selection_if_current(room_id, &session_id, snapshot)
                                .map(|selection_now| (snapshot, selection_now))
                        }) {
                            Some((snapshot, selection_now)) => self.qualify_early_respawn(
                                broker,
                                room_id,
                                &reference,
                                &latest,
                                snapshot,
                                &selection_now,
                            ),
                            None => Err(early_retry::Refusal::StaleProcess),
                        };
                        match recheck {
                            Ok(_) => {
                                self.early_retry_metrics.note_reconfirmed();
                                early_ready = true;
                            }
                            Err(reason) => {
                                if self.respawn_abort_reason(room_id, &session_id).is_some() {
                                    return RespawnOutcome::Cancelled;
                                }
                                early_active = false;
                                self.early_retry_metrics.note_rejected();
                                tracing::info!(
                                    room_id,
                                    reason = reason.code(),
                                    "提前重试异步返回后资格失效，等待原退避剩余时间"
                                );
                                remaining = Some((a.routed, a.candidates));
                                fresh = true;
                                if let Some(timing) = timing {
                                    if self
                                        .sleep_original_backoff_remaining(
                                            room_id,
                                            &session_id,
                                            timing,
                                        )
                                        .await
                                    {
                                        return RespawnOutcome::Cancelled;
                                    }
                                }
                                if self.respawn_abort_reason(room_id, &session_id).is_some() {
                                    return RespawnOutcome::Cancelled;
                                }
                                if let Some(err) = remaining.as_ref().and_then(|(routed, _)| {
                                    broker.request_backoff(&reference, &routed.route)
                                }) {
                                    self.early_retry_metrics.note_rejected();
                                    tracing::warn!(
                                        %err,
                                        room_id,
                                        "提前重试延后期间遇到新的请求冷却，按原错误结束本次续录"
                                    );
                                    return RespawnOutcome::Failed;
                                }
                                if self
                                    .cancel_respawn_for_new_scene(app, broker, room_id)
                                    .await
                                {
                                    return RespawnOutcome::Cancelled;
                                }
                                continue;
                            }
                        }
                    }
                    break *a;
                }
                acquisition::RespawnAcquireOutcome::Deferred(resume) => {
                    let resume = *resume;
                    early_active = false;
                    early_ready = false;
                    if early_used {
                        self.early_retry_metrics.note_rejected();
                    }
                    tracing::info!(
                        room_id,
                        "提前重取后选线变化，等待原退避剩余时间并复用本轮计划与候选记录"
                    );
                    if let Some(timing) = timing {
                        if self
                            .sleep_original_backoff_remaining(room_id, &session_id, timing)
                            .await
                        {
                            return RespawnOutcome::Cancelled;
                        }
                    }
                    if self.respawn_abort_reason(room_id, &session_id).is_some() {
                        return RespawnOutcome::Cancelled;
                    }
                    if let Some(err) = broker.request_backoff(&reference, &resume.routed.route) {
                        self.early_retry_metrics.note_rejected();
                        tracing::warn!(
                            %err,
                            room_id,
                            "提前重取延后期间遇到新的请求冷却，按原错误结束本次续录"
                        );
                        return RespawnOutcome::Failed;
                    }
                    if self
                        .cancel_respawn_for_new_scene(app, broker, room_id)
                        .await
                    {
                        return RespawnOutcome::Cancelled;
                    }
                    remaining = Some((resume.routed, resume.candidates));
                    fresh = true;
                    continue;
                }
                acquisition::RespawnAcquireOutcome::Blocked {
                    kind,
                    code,
                    message,
                } => {
                    if early_used {
                        self.early_retry_metrics.note_rejected();
                    }
                    tracing::warn!(room_id, code, %message, "续录取流被代理阻断");
                    return if confirmed {
                        RespawnOutcome::Blocked { kind, code }
                    } else {
                        RespawnOutcome::Failed
                    };
                }
                acquisition::RespawnAcquireOutcome::Transient { code, message } => {
                    if reroute_left {
                        reroute_left = false;
                        fresh = true;
                        tracing::info!(room_id, code, "临时代理失败，重新取流安全换线一次");
                        continue;
                    }
                    if early_used {
                        self.early_retry_metrics.note_rejected();
                    }
                    tracing::warn!(room_id, code, %message, "续录取流失败");
                    return RespawnOutcome::Failed;
                }
                acquisition::RespawnAcquireOutcome::StreamNotReady { message } => {
                    if recheck_address {
                        recheck_address = false;
                        tracing::info!(room_id, "续录地址暂未就绪，5 秒后复核同场并补查一次");
                        if self
                            .sleep_respawn_delay(room_id, &session_id, Duration::from_secs(5))
                            .await
                        {
                            return RespawnOutcome::Cancelled;
                        }
                        match self.scene_check(app, broker, room_id).await {
                            Some(SceneCheck::Same) => {
                                remaining = None;
                                fresh = true;
                                continue;
                            }
                            Some(SceneCheck::NewScene) => {
                                self.cancel_respawn_for_new_scene(app, broker, room_id)
                                    .await;
                                return RespawnOutcome::Cancelled;
                            }
                            None => return RespawnOutcome::Cancelled,
                            _ => {}
                        }
                    }
                    if early_used {
                        self.early_retry_metrics.note_rejected();
                    }
                    tracing::warn!(room_id, %message, "续录时源站暂未生成播放地址");
                    return RespawnOutcome::Failed;
                }
                acquisition::RespawnAcquireOutcome::Failed(err) => {
                    if early_used {
                        self.early_retry_metrics.note_rejected();
                    }
                    tracing::warn!(%err, room_id, "续录解析线路失败");
                    return RespawnOutcome::Failed;
                }
            }
        };
        if self
            .cancel_respawn_for_new_scene(app, broker, room_id)
            .await
        {
            return RespawnOutcome::Cancelled;
        }
        // 秒退和卡死不一定经过 EOF 复核。复用已核实的同场取流，
        // 避免把短连接带到下一进程后再用其稳定增长清掉本次失败。
        if spec.budget != RespawnBudget::Upgrade
            && crate::monitor::evidence::live_judgment_usable(room_id)
        {
            self.settle_short_promotion(room_id);
        }
        if platform == "soop"
            && !self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|active| {
                    same_soop_broadcast_after_recovery(
                        active.soop_broadcast.as_deref(),
                        acquired.candidate.attrs.get("broadNo").map(String::as_str),
                        active.soop_identity_expired(),
                    )
                })
        {
            // The refreshed station has already moved on. Leave the new
            // broadcast to normal scene detection and the user's current rules.
            return RespawnOutcome::Failed;
        }
        let requested_qn = acquired.prefs.qn;
        let candidate = acquired.candidate.clone();
        let group_name = acquired.group_name.clone();
        let actual_qn = candidate_qn(&candidate);
        let egress_key = route_egress_key(&acquired.routed.route);
        if format_fallback(Some(format), candidate.format) {
            tracing::warn!(
                room_id,
                requested_format = format.as_str(),
                actual_format = candidate.format.as_str(),
                "续录找不到同源流格式线路，按可用格式重取"
            );
        }
        // 取流计划没有可验证的输出参数集。自然重连跨档时独立保存，避免把异分辨率流混入同一成片。
        let changed_profile = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|a| {
                a.requires_soop_segment(acquired.media.soop_identity())
                    || actual_quality_changed(
                        a.qn,
                        &a.recording.quality,
                        actual_qn,
                        &candidate.name,
                    )
                    || video_dimensions_changed(&a.recording, &candidate)
            });
        if changed_profile || !respawn_media_compatible(codec, format, &candidate, &path).await {
            if self
                .cancel_respawn_for_new_scene(app, broker, room_id)
                .await
            {
                return RespawnOutcome::Cancelled;
            }
            if early_ready {
                self.early_retry_metrics.note_new_segment();
            }
            tracing::info!(
                room_id,
                "恢复拿到的授权或媒体参数与前半段不兼容或无法确认，另开同场下一段文件"
            );
            return RespawnOutcome::NeedsSegment(
                Box::new(acquired),
                spec.budget == RespawnBudget::Restart,
            );
        }
        let pending_trial = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .and_then(|a| a.waiting_trial);
        if let Some(first) = pending_trial {
            if !self
                .isolate_waiting_trial(room_id, &session_id, &path, first)
                .await
            {
                return RespawnOutcome::Failed;
            }
        }
        // 不能按「当前剩余分片数」编号：收尾分割会删掉前段，编号回退会覆盖已录分片。
        let start_number = segment::next_part_index(&path);
        let url = acquired.media.url.clone();
        let headers = acquired.media.headers.clone();
        // 四平台同一会话已确认有效媒体、沿用同一兼容母带的普通重建/等待恢复都要查重；
        // 主动升级画质及其回档、首段与尚无媒体的试连不走边界裁剪。
        // 旧片清单在锁外用目录扫描得到（过滤之前已跳过的纯重复分片）。
        let check_boundary = confirmed && spec.budget != RespawnBudget::Upgrade;
        let old_parts = if check_boundary {
            let old_path = path.clone();
            match tokio::task::spawn_blocking(move || {
                boundary::retained_old_parts(
                    &old_path,
                    retained_from,
                    start_number,
                    &duplicate_parts,
                )
            })
            .await
            {
                Ok(parts) => parts,
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "扫描续录旧尾分片失败，本次边界查重降级为未确认"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if check_boundary && old_parts.is_empty() {
            tracing::warn!(
                platform = %platform,
                start_number,
                "续录缺少可比较的旧尾保留分片（清单缺失或扫描失败），本次边界查重降级为未确认"
            );
        }
        if self
            .cancel_respawn_for_new_scene(app, broker, room_id)
            .await
        {
            return RespawnOutcome::Cancelled;
        }
        let installed_early = match self
            .replace_respawn_child(
                room_id,
                &session_id,
                RespawnSpawn {
                    path: &path,
                    url: &url,
                    headers: &headers,
                    start_number,
                    segment_secs,
                    cdn: candidate.attrs.get("cdn").map(String::as_str),
                    candidate_name: &candidate.name,
                    group_name: &group_name,
                    actual_qn,
                    count_restart: spec.budget == RespawnBudget::Restart,
                    count_upgrade: spec.budget == RespawnBudget::Upgrade,
                    notice_kind: spec.notice_kind,
                    restarts,
                    requested_qn,
                    media_input: Some(&acquired.media),
                    check_boundary,
                    old_parts: &old_parts,
                    egress_key,
                },
            )
            .await
        {
            ReplaceOutcome::Installed => {
                let installed_at_ms = self.mono_now_ms();
                if let Some(a) = self
                    .inner
                    .lock()
                    .expect("录制状态被污染")
                    .get_mut(room_id)
                    .filter(|a| a.recording.session_id == session_id)
                {
                    // 已核对与前段兼容。前段编码仅能从落盘媒体确认时，也要记住本次实授编码。
                    a.codec = candidate.codec;
                    a.format = candidate.format;
                    a.continuity.early_process = (early_ready
                        && timing.is_some_and(|t| t.is_early(installed_at_ms)))
                    .then_some(a.process_seq);
                    a.pending_media = Some((candidate.codec, candidate.format));
                    a.pending_settings = Some((
                        acquired.prefs,
                        acquired.preferred_line.clone(),
                        acquired.routed.qualities.clone(),
                    ));
                    // 最近一次正式接管刷新备线资格摘要；旧摘要立即作废，不用旧连接候选。
                    a.backup_summary = Some(early_retry::capture_acquisition(
                        &platform,
                        &acquired,
                        a.live_started_at,
                        a.live_started_source,
                        a.process_seq,
                        installed_at_ms,
                    ));
                }
                early_ready && timing.is_some_and(|timing| timing.is_early(installed_at_ms))
            }
            ReplaceOutcome::Cancelled => return RespawnOutcome::Cancelled,
            ReplaceOutcome::Failed => return RespawnOutcome::Failed,
        };
        if installed_early {
            self.early_retry_metrics.note_early_launched();
        }
        let stats = self.early_retry_metrics.snapshot();
        tracing::debug!(
            room_id,
            notice_kind = spec.notice_kind,
            qualified = stats.qualified,
            reconfirmed = stats.reconfirmed,
            early_launched = stats.early_launched,
            resumed = stats.resumed,
            rejected = stats.rejected,
            new_segment = stats.new_segment,
            "续录进程已接管，等待有效媒体后提交状态"
        );
        self.broadcast_room(app, room_id);
        RespawnOutcome::Resumed
    }

    /// 续录前复查：会话仍在、未被停录/移除、应用未退出。
    fn respawn_abort_reason(&self, room_id: &str, session_id: &str) -> Option<&'static str> {
        let (same_session, stopped) = {
            let inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get(room_id) else {
                return Some("续录前会话已不存在，放弃续录");
            };
            (
                active.recording.session_id == session_id,
                active.stop_reason.is_some(),
            )
        };
        if !same_session {
            return Some("续录前会话已更换，放弃续录");
        }
        // 解析的 3 秒里用户点了停录：这时候再续上就是「停了又自己开」（A12）。
        if stopped {
            return Some("续录等待期间已被停录，放弃续录");
        }
        if self.is_shutting_down() {
            return Some("应用正在退出，放弃续录");
        }
        if self.room_removed(room_id) {
            return Some("房间已移除，放弃续录");
        }
        None
    }

    /// 把刚启动的新子进程接管进 Active，并刷新增长基线（F-31）。
    ///
    /// 画质/线路/会话历史/通知先记到 pending_respawn，等本次进程真正写出有效新增
    /// 后再由 commit_pending_respawn 提交；调用方必须持有 inner 锁，本函数只改内存状态，
    /// 不做任何文件系统 I/O。
    #[allow(clippy::too_many_arguments)]
    fn install_respawn_child(
        &self,
        active: &mut Active,
        child: Child,
        stderr_tail: Arc<Mutex<VecDeque<String>>>,
        progress: timeline::Progress,
        req: &RespawnSpawn<'_>,
        baseline_bytes: u64,
        now: Instant,
    ) {
        active.child = Some(child);
        #[cfg(windows)]
        {
            active.stop = WindowsRecordingStop::default();
        }
        #[cfg(not(windows))]
        {
            active.stop_deadline = None;
        }
        active.stderr_tail = stderr_tail;
        active.progress = progress;
        active.first_part = req.start_number;
        // 等待窗口内的重建四平台都要跟踪首片，超时/收尾时才不会漏隔离迟到试片。
        active.waiting_trial = active.wait.is_some().then_some(req.start_number);
        active.media_input = req.media_input.cloned();
        active.media_baseline_bytes = baseline_bytes;
        active.process_media = false;
        active.stable_progress_ms = 0;
        active.promotion_baseline_ms = 0;
        active.stable_bytes = baseline_bytes;
        let boundary_path = PathBuf::from(&active.recording.file_path);
        let boundary_room = active.recording.room_id.clone();
        let boundary_progress = active.progress.clone();
        archive_unverified_boundary(active);
        active.boundary_seam = req.check_boundary.then(|| BoundarySeam {
            new_part: req.start_number,
            old_parts: req.old_parts.to_vec(),
            reason: None,
        });
        active.boundary = req.check_boundary.then(|| {
            let mut tracker =
                boundary::Tracker::new(boundary_path, req.old_parts.to_vec(), req.start_number);
            tracker.attach_progress(boundary_progress);
            if req.old_parts.is_empty() {
                // 旧尾清单缺失/扫描失败：明确登记为未确认降级，不假装本次已确认无重复。
                tracing::warn!(
                    room_id = %boundary_room,
                    start_number = req.start_number,
                    "续录旧尾保留分片清单为空，本次边界查重未能执行，按未确认保留原样"
                );
                tracker.force_fallback();
            }
            tracker
        });
        active.diagnostic_recorded = false;
        active.process_seq = active.process_seq.saturating_add(1);
        active.media_probe_gen = active.media_probe_gen.saturating_add(1);
        active.process_budget = Some(if req.count_restart {
            RespawnBudget::Restart
        } else if req.count_upgrade {
            RespawnBudget::Upgrade
        } else {
            RespawnBudget::Resume
        });
        active.set_reconnecting_phase();
        // 所有重建（含等待试连、升级与其他重建）都重置本连接的稳定判定；出口变化时才清线路记忆。
        // 四平台都经过同一会话重试状态，不清空 restarts/eof_retries/连续失败/滚动记录；
        // 普通重建的滚动名额已在拉起/安装进程前按 Recorder 级记录扣减。
        active.process_cdn = req.cdn.map(str::to_owned);
        active.retry.begin_connection(req.egress_key);
        if req.count_restart {
            active.restarts = req.restarts + 1;
        } else if req.count_upgrade {
            active.upgrades = active.upgrades.saturating_add(1);
        }
        if req.count_upgrade {
            active.upgrading = false;
            self.upgrading_rooms
                .lock()
                .expect("升级标记被污染")
                .remove(&active.recording.room_id);
        }
        active.started = now;
        // 续录刚拉起的新 ffmpeg 还没写出首 GOP：刷新增长基线，避免刚重连
        // 就按旧的 last_growth 撞上 60 秒假死看门狗（F-31）。
        apply_respawn_growth_baseline(active, baseline_bytes, now);
        let quality_changed = actual_quality_changed(
            active.qn,
            &active.recording.quality,
            req.actual_qn,
            req.candidate_name,
        );
        let line_changed = active.recording.line != req.group_name;
        let learned_qn = learns_quality_qn(active.qn, req.actual_qn);
        active.pending_respawn = if quality_changed || line_changed || learned_qn {
            Some(PendingRespawnChange {
                actual_qn: req.actual_qn,
                candidate_name: req.candidate_name.to_string(),
                group_name: req.group_name.to_string(),
                notice_kind: req.notice_kind,
            })
        } else {
            // 同档同线路的普通重建或退回原档：清掉上一轮未提交的待确认变化。
            None
        };
        restoration::bind_reconnect_connection(active);
        tracing::info!(
            room_id = %active.recording.room_id,
            start_number = req.start_number,
            restarts = active.restarts,
            upgrades = active.upgrades,
            quality = %req.candidate_name,
            requested_qn = req.requested_qn,
            actual_qn = req.actual_qn,
            pending_change = active.pending_respawn.is_some(),
            "续录/升级后重新开始写流"
        );
    }

    /// 启动续录子进程、登记新 PID 并挂回 Active。
    ///
    /// 目录统计、PID 文件读写等同步 I/O 都放在 inner 锁外（必要时进 blocking
    /// 线程），锁内只做状态复查和内存字段接管；接管前再复查一次停录/移除状态，
    /// 若期间被停掉则终止新子进程并恢复旧 `.ffmpeg.pid`。
    async fn replace_respawn_child(
        self: &Arc<Self>,
        room_id: &str,
        session_id: &str,
        req: RespawnSpawn<'_>,
    ) -> ReplaceOutcome {
        let binary = ffmpeg::recording_binary().await;
        // 与 start_inner 保持同样的加锁顺序（serial → child_launches → commit），
        // 避免和退出收尾的 child_launches 写锁形成环形等待。
        let gate = self.room_start_gate(room_id);
        let _serial = gate.serial.lock().await;
        // 与首次开录共用 child_launches：退出收尾持写锁时不会再拉起新进程，
        // 也不会在 is_shutting_down 之后写出残留 .ffmpeg.pid。
        let _launch = self.child_launches.read().await;
        if self.is_shutting_down() {
            tracing::info!(room_id, "应用正在退出，放弃续录");
            return ReplaceOutcome::Cancelled;
        }
        // 与房间移除的提交互斥，避免在复查与拉起之间房间被删除后留下幽灵会话。
        let _commit = gate.commit.lock().await;
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            tracing::info!(room_id, "续录提交前发现待核实/已确认换场，放弃旧场接管");
            return ReplaceOutcome::Cancelled;
        }

        if let Some(reason) = self.respawn_abort_reason(room_id, session_id) {
            tracing::info!(room_id, "{reason}");
            return ReplaceOutcome::Cancelled;
        }
        let path = req.path.to_path_buf();
        let marker_path = pid_file(&path);
        let previous_marker = tokio::task::spawn_blocking(move || std::fs::read(marker_path).ok())
            .await
            .unwrap_or(None);
        let baseline_path = path.clone();
        let baseline_bytes =
            tokio::task::spawn_blocking(move || segment::parts_total(&baseline_path))
                .await
                .unwrap_or(0);

        // 取流失败、等待代理、退避时停录均不占用普通重建名额。真正发起进程前再原子检查。
        if let Err(outcome) = self.reserve_respawn(room_id, session_id, req.count_restart) {
            return outcome;
        }
        // 只要本次请求边界查重就开启有界进度采样（含旧尾清单缺失的降级场景），
        // 供首次新增/首次越过重叠区的截止前采样使用，不能按轮询时刻倒推。
        let track_boundary_progress = req.check_boundary;
        let command = recording_command(
            &binary,
            req.path,
            req.url,
            req.headers,
            req.media_input,
            req.start_number,
            req.segment_secs,
        );
        let (new_child, progress, stderr_tail) =
            match spawn_recording_child(command, track_boundary_progress) {
                Ok(spawned) => spawned,
                Err(err) => {
                    tracing::warn!(%err, room_id, "续录启动失败");
                    return ReplaceOutcome::Failed;
                }
            };
        let mut new_child = new_child;
        let child_pid = new_child.id();
        let pid_path = path.clone();
        let write_result =
            tokio::task::spawn_blocking(move || write_pid_file(&pid_path, child_pid))
                .await
                .unwrap_or_else(|err| Err(std::io::Error::other(err.to_string())));
        if let Err(err) = write_result {
            tracing::warn!(%err, room_id, "续录无法登记 PID，停止本次子进程");
            let _ = new_child.kill().await;
            let _ = new_child.wait().await;
            restore_respawn_pid_marker(path.clone(), previous_marker.clone()).await;
            return ReplaceOutcome::Failed;
        }
        let mut new_child_slot = Some(new_child);

        let mut cancelled = false;
        let installed = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let abort = match inner.get(room_id) {
                None => Some("续录前会话已不存在，放弃续录"),
                Some(active) if active.recording.session_id != session_id => {
                    Some("续录前会话已更换，放弃续录")
                }
                Some(active) if active.stop_reason.is_some() => {
                    Some("续录等待期间已被停录，放弃续录")
                }
                Some(_) if self.is_shutting_down() => Some("应用正在退出，放弃续录"),
                Some(_) => None,
            };
            if let Some(reason) = abort {
                tracing::info!(room_id, "{reason}");
                cancelled = true;
                false
            } else {
                let active = inner.get_mut(room_id).expect("已复查会话存在");
                let new_child = new_child_slot.take().expect("子进程尚未接管");
                self.install_respawn_child(
                    active,
                    new_child,
                    stderr_tail,
                    progress,
                    &req,
                    baseline_bytes,
                    Instant::now(),
                );
                true
            }
        };
        if !installed {
            if let Some(mut child) = new_child_slot {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            restore_respawn_pid_marker(path.clone(), previous_marker).await;
            return if cancelled {
                ReplaceOutcome::Cancelled
            } else {
                ReplaceOutcome::Failed
            };
        }
        ReplaceOutcome::Installed
    }

    #[cfg(test)]
    fn set_upgrading(&self, room_id: &str, value: bool) {
        if let Some(active) = self.inner.lock().expect("录制状态被污染").get_mut(room_id) {
            active.upgrading = value;
        }
        let mut rooms = self.upgrading_rooms.lock().expect("升级标记被污染");
        if value {
            rooms.insert(room_id.to_string());
        } else {
            rooms.remove(room_id);
        }
    }

    /// 正常收尾后要自动导出 ASS 的 JSONL 列表。
    ///
    /// 只有开关打开、状态为 finished、历史全部落库时才返回；分割录像逐片段返回，
    /// 单片段使用整场 JSONL。0 条弹幕的片段直接过滤掉。
    fn auto_ass_targets(
        enabled: bool,
        final_status: &str,
        history_ok: bool,
        clip_danmaku: &[Option<(String, i64)>],
        danmaku_path: Option<&str>,
        danmaku_count: i64,
    ) -> Vec<(PathBuf, i64)> {
        if !enabled || final_status != "finished" || !history_ok {
            return Vec::new();
        }
        let targets: Vec<(PathBuf, i64)> = if clip_danmaku.len() > 1 {
            clip_danmaku
                .iter()
                .filter_map(|entry| {
                    entry
                        .as_ref()
                        .map(|(path, count)| (PathBuf::from(path), *count))
                })
                .collect()
        } else {
            danmaku_path
                .map(|path| (PathBuf::from(path), danmaku_count))
                .into_iter()
                .collect()
        };
        targets
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    /// 正常收尾后按需自动导出 ASS。
    ///
    /// 使用 no-clobber 发布：同名 `.ass` 已存在时直接跳过，绝不覆盖用户手动编辑的字幕。
    /// 单条生成失败只记日志，不影响已经完成的录像。
    fn auto_export_ass_files(paths: Vec<(PathBuf, i64)>) {
        for (jsonl, count) in paths {
            if count <= 0 || !jsonl.is_file() {
                continue;
            }
            // 自动导出也按录像实际显示尺寸生成；探测失败退回 720p 基准。
            let canvas = crate::post::probe_track_display_size(&jsonl)
                .map(|(width, height)| crate::postprocess::AssCanvas::new(width, height))
                .unwrap_or_default();
            match crate::postprocess::write_danmaku_ass_if_missing_for_canvas(&jsonl, canvas) {
                Ok(result) => tracing::info!(
                    file = %result.path,
                    count,
                    bytes = result.size,
                    "录制收尾自动导出 ASS"
                ),
                Err(AppError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    tracing::debug!(file = %jsonl.display(), "ASS 已存在，跳过自动导出");
                }
                Err(err) => tracing::warn!(
                    file = %jsonl.display(),
                    %err,
                    "自动导出 ASS 失败，保留录像与 JSONL"
                ),
            }
        }
    }

    /// 正常收尾入口（watcher / 退出 / 试启动失败恢复）。只按会话身份提取 active：
    /// 旧回调若已不是当前会话必须直接返回，不能误摘新任务。
    #[allow(clippy::too_many_arguments)]
    async fn finalize(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        session_id: &str,
        status: std::process::ExitStatus,
        stop_reason: Option<String>,
        // 这次收尾是否已经有「平台确认离线」的凭据（A4/A11）：
        // 没有凭据时不弹结束通知、也不写 10 分钟静默，留给监控重新判断。
        confirmed_end: bool,
        wait_background: bool,
    ) -> bool {
        // 开录许可（房间串行锁 + finalizing 标记）覆盖整个短交接，直到登记完成才释放。
        let gate = self.room_start_gate(room_id);
        let _serial = gate.serial.lock().await;
        let active = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(removed) = take_active_for_session(&mut inner, room_id, session_id) else {
                tracing::debug!(room_id, session_id, "收尾回包已不是当前会话，忽略旧任务");
                return true;
            };
            self.finalizing
                .lock()
                .expect("收尾标记被污染")
                .insert(room_id.to_string());
            removed
        };
        self.broadcast_room(app, room_id);
        let stop_reason = if active.stop_reason.as_deref() == Some(title_review::EXCLUDED) {
            active.stop_reason.clone()
        } else {
            stop_reason
        };
        let post_job = Self::begin_finalize_job(app, &active);
        // 离开等待状态收尾时同步撤下等待通知成员。
        if active.wait.is_some() {
            self.waiting_notice_for(&active, false);
        }
        let call_stop = stop_reason.clone();
        match self
            .handoff_capture(
                room_id,
                active,
                status,
                call_stop,
                confirmed_end,
                true,
                None,
            )
            .await
        {
            Ok(handoff) => {
                if let Some(notice) = handoff.notice.as_ref() {
                    emit_capture_notice(app, room_id, &handoff.active.host_name, notice);
                }
                let handle = self.spawn_background_finalize(app, post_job, handoff);
                self.finalizing
                    .lock()
                    .expect("收尾标记被污染")
                    .remove(room_id);
                drop(_serial);
                self.broadcast_room(app, room_id);
                self.wake_scene_start(app, room_id);
                if wait_background {
                    let _ = handle.await;
                } else {
                    drop(handle);
                }
                true
            }
            Err(HandoffFailure::ExitUnconfirmed {
                mut active,
                message,
            }) => {
                {
                    let mut inner = self.inner.lock().expect("录制状态被污染");
                    if !inner.contains_key(room_id) {
                        if active.stop_reason.is_none() {
                            active.stop_reason = stop_reason;
                        }
                        inner.insert(room_id.to_string(), *active);
                    }
                }
                self.finalizing
                    .lock()
                    .expect("收尾标记被污染")
                    .remove(room_id);
                drop(_serial);
                self.broadcast_room(app, room_id);
                post_job.finish("failed", Some(&message));
                tracing::warn!(
                    room_id,
                    session_id,
                    %message,
                    "交接暂缓：旧录制进程尚未确认退出，保留活动记录与进程标记"
                );
                false
            }
            Err(HandoffFailure::DbPending { pending, message }) => {
                let key = pending.session_id().to_string();
                let owns_capture = pending.owns_capture();
                self.pending_capture_closes
                    .lock()
                    .expect("待复核交接表被污染")
                    .insert(key, *pending);
                self.finalizing
                    .lock()
                    .expect("收尾标记被污染")
                    .remove(room_id);
                drop(_serial);
                post_job.finish("failed", Some(&message));
                if owns_capture {
                    self.set_error(room_id, message.clone());
                }
                self.broadcast_room(app, room_id);
                tracing::warn!(
                    room_id,
                    session_id,
                    %message,
                    "短交接已停止采集并摘除弹幕，但登记失败，已留证据待复核"
                );
                true
            }
        }
    }

    /// 后台收尾任务在任务中心与退出保护里的统一登记；必须在释放开录许可之前完成。
    fn register_background_finalize(&self, session_id: &str, room_id: &str) {
        self.background_finalizes
            .lock()
            .expect("后台收尾表被污染")
            .insert(
                session_id.to_string(),
                BackgroundFinalizeInfo {
                    room_id: room_id.to_string(),
                },
            );
    }

    pub(crate) fn finalize_sessions(&self) -> Vec<FinalizeSessionInfo> {
        let mut sessions = Vec::new();
        for (session_id, info) in self
            .background_finalizes
            .lock()
            .expect("后台收尾表被污染")
            .iter()
        {
            sessions.push(FinalizeSessionInfo {
                session_id: session_id.clone(),
                room_id: info.room_id.clone(),
                pending: false,
            });
        }
        for (session_id, pending) in self
            .pending_capture_closes
            .lock()
            .expect("待复核交接表被污染")
            .iter()
        {
            sessions.push(FinalizeSessionInfo {
                session_id: session_id.clone(),
                room_id: pending.room_id().to_string(),
                pending: true,
            });
        }
        sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        sessions
    }

    fn pending_capture_message(&self, room_id: &str) -> Option<String> {
        self.pending_capture_closes
            .lock()
            .expect("待复核交接表被污染")
            .values()
            .find(|pending| pending.room_id() == room_id)
            .map(PendingCaptureClose::message)
    }

    fn begin_finalize_job(app: &AppHandle, active: &Active) -> crate::jobs::JobGuard {
        let jobs = app.state::<crate::state::AppState>().jobs.clone();
        let source_path = PathBuf::from(&active.recording.file_path);
        let post_label = source_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| active.recording.session_id.clone());
        // 收尾任务必须挂到 session 上：任务中心按 `session:<id>` 聚合 Run，
        // 否则 finalizing/merging/splitting/danmaku/commit 这些事件会落到
        // `task:job:N` 这一条孤立的 run 上，详情时间线看不到。
        jobs.begin_for(
            "finalize",
            post_label,
            Some(active.recording.quality.clone()),
            Some(active.recording.session_id.clone()),
            Some(active.recording.room_id.clone()),
        )
    }

    fn spawn_background_finalize(
        self: &Arc<Self>,
        app: &AppHandle,
        post_job: crate::jobs::JobGuard,
        handoff: CaptureHandoff,
    ) -> tokio::task::JoinHandle<()> {
        let session_id = handoff.active.recording.session_id.clone();
        let room_id = handoff.active.recording.room_id.clone();
        self.register_background_finalize(&session_id, &room_id);
        let rec = Arc::clone(self);
        let app = app.clone();
        tokio::spawn(async move {
            let _guard = BackgroundFinalizeGuard {
                app: &app,
                recorder: &rec,
                session_id,
            };
            let cleanup = handoff
                .active
                .title_review
                .as_ref()
                .filter(|_| handoff.reason == title_review::EXCLUDED)
                .cloned();
            rec.run_background_finalize(&app, post_job, handoff).await;
            if let Some(review) = cleanup {
                rec.finish_title_cleanup(&app, &room_id, &_guard.session_id, &review)
                    .await;
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_old_segment_finalize(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        active: Active,
        status: std::process::ExitStatus,
        stop_reason: Option<String>,
        confirmed_end: bool,
        quality_trial_new: Option<String>,
    ) {
        let session_id = active.recording.session_id.clone();
        let room = room_id.to_string();
        self.register_background_finalize(&session_id, &room);
        let post_job = Self::begin_finalize_job(app, &active);
        let rec = Arc::clone(self);
        let app = app.clone();
        tokio::spawn(async move {
            let _guard = BackgroundFinalizeGuard {
                app: &app,
                recorder: &rec,
                session_id: session_id.clone(),
            };
            let mut quality_trial_new = quality_trial_new;
            let call_stop = stop_reason.clone();
            match rec
                .handoff_capture(&room, active, status, call_stop, confirmed_end, false, None)
                .await
            {
                Ok(handoff) => {
                    // 旧写入进程已确认退出后才释放试录名额并清临时行；旧段后续转封装/
                    // 字幕不占用名额。登记失败时保留临时行由启动恢复继续核对。
                    if let Some(new_session) = quality_trial_new.take() {
                        if let Err(err) = rec.db.finish_quality_trial(&new_session) {
                            tracing::warn!(
                                room_id = %room,
                                session_id = %new_session,
                                %err,
                                "旧写入器退出后清理试录临时行失败"
                            );
                            quality_trial_new = Some(new_session);
                        }
                    }
                    rec.run_background_finalize(&app, post_job, handoff).await;
                    if let Some(new_session) = quality_trial_new.take() {
                        if let Err(err) = rec.db.finish_quality_trial(&new_session) {
                            tracing::warn!(
                                room_id = %room,
                                session_id = %new_session,
                                %err,
                                "旧段收尾完成后清理试录临时行仍失败"
                            );
                        }
                    }
                }
                Err(HandoffFailure::ExitUnconfirmed { active, message }) => {
                    post_job.finish("failed", Some(&message));
                    let pending = PendingCaptureClose::exit_unconfirmed(
                        *active,
                        status,
                        stop_reason,
                        confirmed_end,
                        false,
                        message.clone(),
                    );
                    rec.pending_capture_closes
                        .lock()
                        .expect("待复核交接表被污染")
                        .insert(session_id, pending);
                    tracing::warn!(room_id = %room, %message, "旧段进程尚未确认退出，保留现场待复核");
                }
                Err(HandoffFailure::DbPending { pending, message }) => {
                    post_job.finish("failed", Some(&message));
                    let key = pending.session_id().to_string();
                    rec.pending_capture_closes
                        .lock()
                        .expect("待复核交接表被污染")
                        .insert(key, *pending);
                    tracing::warn!(room_id = %room, %message, "旧段已停止采集但交接登记失败，已留存证据");
                }
            }
        });
    }

    fn complete_pending_capture(self: &Arc<Self>, app: &AppHandle, handoff: CaptureHandoff) {
        let room_id = handoff.active.recording.room_id.clone();
        if let Some(notice) = handoff.notice.as_ref() {
            emit_capture_notice(app, &room_id, &handoff.active.host_name, notice);
        }
        let post_job = Self::begin_finalize_job(app, &handoff.active);
        let _handle = self.spawn_background_finalize(app, post_job, handoff);
        self.wake_scene_start(app, &room_id);
        if self.active(&room_id).is_none()
            && self
                .last_error(&room_id)
                .is_some_and(|message| message.starts_with("上一场交接登记"))
        {
            self.clear_error(&room_id);
            self.broadcast_room(app, &room_id);
        }
    }

    /// 复核所有交接失败留下的现场：进程已退出的补交 capture_closed_at，
    /// 进程状态未知的重新确认退出；成功后才转入后台收尾。
    pub(crate) async fn retry_pending_capture_closes(self: &Arc<Self>, app: &AppHandle) {
        self.retry_capture_for(app, None).await;
    }

    async fn retry_capture_for(self: &Arc<Self>, app: &AppHandle, room: Option<&str>) {
        let keys: Vec<String> = self
            .pending_capture_closes
            .lock()
            .expect("待复核交接表被污染")
            .iter()
            .filter(|(_, pending)| room.is_none_or(|id| pending.room_id() == id))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let Some(entry) = self
                .pending_capture_closes
                .lock()
                .expect("待复核交接表被污染")
                .remove(&key)
            else {
                continue;
            };
            match entry.state {
                PendingCaptureState::ExitUnconfirmed {
                    active,
                    status,
                    stop_reason,
                    confirmed_end,
                    owns_capture,
                    last_error: _,
                    attempts,
                } => {
                    let room_id = active.recording.room_id.clone();
                    let call_stop = stop_reason.clone();
                    match self
                        .handoff_capture(
                            &room_id,
                            *active,
                            status,
                            call_stop,
                            confirmed_end,
                            owns_capture,
                            None,
                        )
                        .await
                    {
                        Ok(handoff) => self.complete_pending_capture(app, handoff),
                        Err(HandoffFailure::ExitUnconfirmed { active, message }) => {
                            tracing::warn!(
                                session_id = %key,
                                attempts = attempts + 1,
                                %message,
                                "复核仍未确认旧进程退出，继续保留现场"
                            );
                            self.pending_capture_closes
                                .lock()
                                .expect("待复核交接表被污染")
                                .insert(
                                    key,
                                    PendingCaptureClose {
                                        state: PendingCaptureState::ExitUnconfirmed {
                                            active,
                                            status,
                                            stop_reason,
                                            confirmed_end,
                                            owns_capture,
                                            last_error: message,
                                            attempts: attempts.saturating_add(1),
                                        },
                                    },
                                );
                        }
                        Err(HandoffFailure::DbPending { pending, message }) => {
                            tracing::warn!(
                                session_id = %key,
                                attempts = attempts + 1,
                                %message,
                                "旧进程已确认退出但登记仍失败，保留证据"
                            );
                            self.pending_capture_closes
                                .lock()
                                .expect("待复核交接表被污染")
                                .insert(key, *pending);
                        }
                    }
                }
                PendingCaptureState::Database {
                    handoff,
                    evidence_path,
                    last_error: _,
                    attempts,
                } => {
                    let mut handoff = *handoff;
                    let room_id = handoff.active.recording.room_id.clone();
                    let session_id = handoff.active.recording.session_id.clone();
                    match self
                        .register_capture_closed(&room_id, &session_id, handoff.closed_at)
                        .await
                    {
                        Ok(actual_closed_at) => {
                            handoff.closed_at = actual_closed_at;
                            remove_capture_close_evidence(&evidence_path);
                            self.complete_pending_capture(app, handoff);
                        }
                        Err(err) => {
                            let message = handoff_pending_message(&err.to_string());
                            if let Err(write_err) =
                                write_capture_close_evidence(&evidence_path, &handoff)
                            {
                                tracing::warn!(%write_err, path = %evidence_path.display(), "刷新交接证据失败");
                            }
                            tracing::warn!(
                                session_id = %key,
                                attempts = attempts.saturating_add(1),
                                error = %err,
                                "复核交接登记仍失败，保留证据"
                            );
                            self.pending_capture_closes
                                .lock()
                                .expect("待复核交接表被污染")
                                .insert(
                                    key,
                                    PendingCaptureClose {
                                        state: PendingCaptureState::Database {
                                            handoff: Box::new(handoff),
                                            evidence_path,
                                            last_error: message,
                                            attempts: attempts.saturating_add(1),
                                        },
                                    },
                                );
                        }
                    }
                }
            }
        }
    }

    async fn wait_background_finalizes(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self
                .background_finalizes
                .lock()
                .expect("后台收尾表被污染")
                .is_empty()
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn session_disk_status(&self, source_path: &Path) -> crate::disk::DiskStatus {
        let dir = source_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        tokio::task::spawn_blocking(move || crate::disk::status(&dir))
            .await
            .unwrap_or(crate::disk::DiskStatus::Missing)
    }

    /// 登记 capture_closed_at：已登记过则复用第一次冻结的结束时刻；数据库短暂繁忙
    /// 只在有界次数内重试，仍失败时由调用方保留证据等待下次复核。
    async fn register_capture_closed(
        &self,
        room_id: &str,
        session_id: &str,
        closed_at: i64,
    ) -> Result<i64, AppError> {
        let existing =
            retry_capture_db_operation("capture_closed_at", CAPTURE_CLOSE_RETRY_DELAYS_MS, || {
                self.db.capture_closed_at(session_id)
            })
            .await?;
        if let Some(existing) = existing.filter(|ts| *ts > 0) {
            return Ok(existing);
        }
        let marked = retry_capture_db_operation(
            "mark_capture_closed",
            CAPTURE_CLOSE_RETRY_DELAYS_MS,
            || self.db.mark_capture_closed(room_id, session_id, closed_at),
        )
        .await;
        match marked {
            Ok(()) => Ok(closed_at),
            Err(err) => {
                // 写入可能已提交但回包失败：读回同一结果即可判定成功，避免重复改写时间。
                let confirmed = retry_capture_db_operation("capture_closed_at", &[0, 0], || {
                    self.db.capture_closed_at(session_id)
                })
                .await;
                match confirmed {
                    Ok(Some(existing)) if existing > 0 => Ok(existing),
                    _ => Err(err),
                }
            }
        }
    }

    /// 确认旧写入进程真正退出。子进程必须等到可核验退出；没有子进程或已有退出
    /// 码时，残留 PID 标记仍要核实并清理，无法确认的未知进程一律拒绝放行。
    async fn confirm_capture_exit(&self, active: &mut Active) -> Result<(), String> {
        let source_path = PathBuf::from(&active.recording.file_path);
        if let Some(mut child) = active.child.take() {
            let child_id = child.id();
            let mut exited = match child.try_wait() {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(err) => {
                    active.child = Some(child);
                    return Err(format!("无法确认录制进程状态：{err}"));
                }
            };
            if !exited {
                // Windows 没有可用的控制台 Ctrl+C：沿用录制停止的非阻塞 stdin `q`，
                // 与 Unix 的 SIGINT 共用同一个优雅收尾窗口，超时后再强杀并回收。
                #[cfg(windows)]
                let deadline = active.stop.request(&mut child);
                #[cfg(not(windows))]
                let deadline = *active.stop_deadline.get_or_insert_with(|| {
                    crate::process::send_graceful(&mut child);
                    Instant::now() + RECORD_STOP_TIMEOUT
                });
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            exited = true;
                            break;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            active.child = Some(child);
                            return Err(format!("无法确认录制进程状态：{err}"));
                        }
                    }
                    #[cfg(not(windows))]
                    close_controlled_hls_before_stop(
                        active.media_input.as_ref(),
                        deadline,
                        Instant::now(),
                    );
                    if Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            if !exited {
                let _ = child.start_kill();
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            exited = true;
                            break;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            active.child = Some(child);
                            return Err(format!("无法确认录制进程状态：{err}"));
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            if !exited {
                active.child = Some(child);
                return Err("录制进程尚未确认退出".into());
            }
            if let Err(message) = verify_capture_pid_marker(&source_path, child_id).await {
                active.child = Some(child);
                return Err(message);
            }
            drop(child);
        } else {
            verify_capture_pid_marker(&source_path, None).await?;
        }
        active.child = None;
        active.media_input = None;
        #[cfg(not(windows))]
        {
            active.stop_deadline = None;
        }
        #[cfg(windows)]
        {
            active.stop = WindowsRecordingStop::default();
        }
        Ok(())
    }

    /// 短交接：只确认进程退出、按身份摘弹幕、冻结结束时刻与结算采集结果、
    /// 有限重试登记 capture_closed_at；不等待媒体锁、不扫描全片、不合并或转码。
    #[allow(clippy::too_many_arguments)]
    async fn handoff_capture(
        &self,
        room_id: &str,
        mut active: Active,
        status: std::process::ExitStatus,
        stop_reason: Option<String>,
        confirmed_end: bool,
        owns_capture: bool,
        existing_closed_at: Option<i64>,
    ) -> Result<CaptureHandoff, HandoffFailure> {
        if active.recording.room_id != room_id {
            return Err(HandoffFailure::ExitUnconfirmed {
                active: Box::new(active),
                message: "房间与会话身份不一致，暂缓交接".into(),
            });
        }
        if let Err(message) = self.confirm_capture_exit(&mut active).await {
            return Err(HandoffFailure::ExitUnconfirmed {
                active: Box::new(active),
                message,
            });
        }
        let session_id = active.recording.session_id.clone();
        let closed_at = existing_closed_at.unwrap_or_else(crate::db::now_ts);
        let source_path = PathBuf::from(&active.recording.file_path);
        let elapsed = active.started.elapsed();
        // 停录/退出/异常收尾前补记当前进程诊断（正常退出路径已记过则幂等跳过）。
        record_active_diagnostic(&mut active, Some(&status), stop_reason.as_deref());
        // 弹幕只按写入器身份在分发互斥边界摘除；flush/关闭/校验/归档留给后台旧任务。
        if let (Some(hub), Some(writer)) = (self.danmaku.as_ref(), active.danmaku.as_ref()) {
            hub.detach_capture(room_id, writer);
        }
        let disk_status = self.session_disk_status(&source_path).await;
        let abnormal_disk_reason = (!status.success())
            .then(|| classify_abnormal_exit_disk(status.code(), disk_status))
            .flatten();
        let stop_reason = resolve_disk_lost_stop_reason(
            stop_reason,
            !source_path.parent().is_some_and(Path::is_dir)
                || abnormal_disk_reason == Some("disk_lost"),
        );
        // 等待窗口到期的两种超时区别于正常下播：原因按截止时的阻断写入，不触发下播静默。
        let wait_timeout_stop = matches!(
            stop_reason.as_deref(),
            Some("network_wait_timeout" | "proxy_repair_timeout")
        );
        let (mut final_status, mut reason) = final_outcome_for_stop(
            stop_reason.as_deref(),
            status.success(),
            confirmed_end,
            abnormal_disk_reason,
        );
        if active.retry_limit.is_some()
            && active.confirmed_media
            && !confirmed_end
            && matches!(stop_reason.as_deref(), None | Some("stalled"))
            && abnormal_disk_reason.is_none()
        {
            (final_status, reason) = ("finished", "stream_interrupted");
        }
        let mut error = match (final_status, reason) {
            ("failed", "stalled") => Some("直播流长时间没有数据".into()),
            ("aborted", "disk_full") if stop_reason.as_deref() != Some("disk_full") => {
                tracing::warn!(room_id, ?status, "ffmpeg 因磁盘空间不足退出");
                Some("磁盘空间不足，录制已中断".into())
            }
            ("failed", "error") => {
                let message = if stop_reason.as_deref() == Some("media_rejected") {
                    MEDIA_REJECTED.into()
                } else {
                    format!("ffmpeg 异常退出：{status}")
                };
                // 秒退 + 有输出文件也几乎为空 → 记为失败并进入冷却
                if owns_capture && elapsed < EARLY_EXIT {
                    self.record_failure(room_id);
                }
                Some(message)
            }
            _ => None,
        };
        // 采集阶段完全没有写出任何媒体：按采集失败结算，不等到后台合并时才决定。
        if final_status == "finished" && empty_attempt_without_media(&source_path) {
            if let Some((empty_reason, empty_error)) = empty_recording_failure(0) {
                tracing::warn!(room_id, "录制没有产生任何数据，标记为失败");
                final_status = "failed";
                reason = empty_reason;
                error = empty_error;
            }
        }
        // 房间级采集结算在释放开录许可之前按会话执行一次；同场旧段只更新自身，不碰新段状态。
        let failed_streak = if owns_capture {
            self.settle_room_final_state(
                room_id,
                final_status,
                reason,
                confirmed_end,
                wait_timeout_stop,
            )
        } else {
            0
        };
        let notice = if owns_capture {
            capture_notice_for(
                &active,
                final_status,
                reason,
                confirmed_end,
                failed_streak,
                error.as_deref(),
            )
        } else {
            None
        };
        let report_group_id = active.continuity.group_id.clone();
        let mut handoff = CaptureHandoff {
            active,
            stop_reason,
            closed_at,
            final_status,
            reason,
            error,
            disk_status,
            owns_capture,
            notice,
        };
        match self
            .register_capture_closed(room_id, &session_id, closed_at)
            .await
        {
            Ok(actual_closed_at) => {
                if self.active(room_id).is_none() {
                    self.finish_recording_report_capture(&report_group_id, actual_closed_at);
                }
                handoff.closed_at = actual_closed_at;
                Ok(handoff)
            }
            Err(err) => {
                let evidence_path = capture_close_evidence_path(&source_path);
                if let Err(write_err) = write_capture_close_evidence(&evidence_path, &handoff) {
                    tracing::warn!(
                        %write_err,
                        path = %evidence_path.display(),
                        "交接登记失败且无法写入证据文件，保留内存现场"
                    );
                }
                let message = handoff_pending_message(&err.to_string());
                Err(HandoffFailure::DbPending {
                    pending: Box::new(PendingCaptureClose {
                        state: PendingCaptureState::Database {
                            handoff: Box::new(handoff),
                            evidence_path,
                            last_error: err.to_string(),
                            attempts: 1,
                        },
                    }),
                    message,
                })
            }
        }
    }

    /// 后台收尾一个已经完成短交接的旧会话：合并、分割、转码、弹幕、写库全部
    /// 按 session 身份进行，不持有房间开录许可，也不覆盖新场状态。
    async fn run_background_finalize(
        self: &Arc<Self>,
        app: &AppHandle,
        post_job: crate::jobs::JobGuard,
        handoff: CaptureHandoff,
    ) {
        let CaptureHandoff {
            mut active,
            stop_reason,
            closed_at,
            mut final_status,
            mut reason,
            mut error,
            disk_status,
            owns_capture,
            notice: _,
        } = handoff;
        let room_key = active.recording.room_id.clone();
        let room_id = room_key.as_str();
        let report_group_id = if active.continuity.group_id.trim().is_empty() {
            active.recording.session_id.clone()
        } else {
            active.continuity.group_id.clone()
        };
        let _ = app.emit("recording://report-changed", report_group_id.as_str());
        let source_path = PathBuf::from(&active.recording.file_path);
        // 有实际缺口时把最后有效区间补进时间轴旁挂；无缺口只留内存，不产生旁挂文件。
        if active.danmaku.is_some()
            && active.process_media
            && active.waiting_trial.is_none()
            && !active.gap_open
        {
            // 停止信号与最后一次轮询之间仍可能有有效进度。不能用已过期试连开启新区间。
            if let Some(cut) = active
                .timeline
                .cuts()
                .iter()
                .find(|c| c.new_part == active.first_part)
                .cloned()
            {
                active.timeline.update_spliced(
                    &source_path,
                    active.writer_start_ms,
                    active.first_part,
                    &active.progress,
                    &cut,
                );
            } else if active
                .timeline
                .runs()
                .last()
                .is_some_and(|r| r.first_part == active.first_part)
            {
                active.timeline.update(
                    &source_path,
                    active.writer_start_ms,
                    active.first_part,
                    &active.progress,
                );
            }
        }
        // 实时未确定的接缝在分片封口完整后有界复核，确认重叠才应用到时间轴，
        // 失败/超时保持原片并沿用任务中心现有提示说明可能重复。
        let (boundary_recheck, mut retained_joins) =
            recheck_unverified_boundaries_classified(&mut active, &source_path).await;
        let mut overlap_suspected = boundary_recheck.suspected();
        if let Err(err) = active.timeline.finish(&source_path) {
            tracing::warn!(
                %err,
                file = %source_path.display(),
                "封口时间轴旁挂失败，仍按内存时间轴收尾"
            );
        }
        // 误录仍要封口、校正弹幕和登记历史。跳过额外转码、自定义命令和封面，
        // 避免与即将进行的移入废纸篓互相占用，也不在这里触发按保留策略删除。
        let own_excluded = reason == title_review::EXCLUDED && active.title_review.is_some();
        let pending_post_cancel = if own_excluded {
            None
        } else {
            active
                .title_review
                .as_ref()
                .map(|review| review.cancel_token())
        };
        let post_cancelled = || {
            pending_post_cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
        };
        let recycle = own_excluded || post_cancelled();
        // 先持久化整场采集结束，实际合并要等每个旧段完成登记和后处理。
        let auto_blocked = recycle
            || !active.title_changes.is_empty()
            || active.split.max_duration.is_some()
            || active.split.max_size.is_some()
            || final_status != "finished";
        let root = &active.recording.session_id;
        let auto_update = if owns_capture {
            self.db.auto_end(
                root,
                auto_blocked || !matches!(reason, "stopped" | "stream_ended"),
            )
        } else if auto_blocked {
            self.db.auto_block(root)
        } else {
            Ok(())
        };
        if let Err(err) = auto_update {
            tracing::warn!(%err, "未能记录自动合并条件，原段照常保存");
        }
        let post_cfg = if recycle {
            crate::post::PostConfig::default()
        } else {
            active.post.clone()
        };
        // 多片段收尾会连续跑多个后处理任务；取消要覆盖整场，先登记会话级作用域。
        let _post_scope = crate::post::begin_session(&active.recording.session_id);
        // 收尾里的合并与后处理同样会写文件：登记成任务，退出时才会等它写完再走。
        let jobs = app.state::<crate::state::AppState>().jobs.clone();
        // 收尾不是后处理槽位里的任务：它负责合并分片、导出弹幕、写分片清单。
        // 单独一个阶段，任务中心才能把「录制结束但文件还没落定」画出来。
        jobs.emit_session(
            &active.recording.session_id,
            "record",
            "recording",
            "done",
            100,
            None,
        );
        post_job.progress(0, "finalizing", Some("合并分片并生成文件"));
        // 弹幕 writer 已在短交接中按身份摘除；旧任务在这里完成 flush/close 与统计，
        // 不等待媒体锁，也不影响新场写入器或观看连接。
        let writer_started_ms = active
            .danmaku
            .as_ref()
            .map(|writer| writer.started_epoch_ms());
        let (danmaku_path, danmaku_count) = match active.danmaku.as_ref() {
            Some(writer) => {
                let (path, count) = writer.finish();
                if count == 0 {
                    (None, 0)
                } else {
                    (Some(path.display().to_string()), count as i64)
                }
            }
            None => (None, 0),
        };
        // 后台收尾可能等媒体锁/后处理槽位，但只影响旧会话自身，不占用房间开录许可。
        let media = self
            .db
            .media_group_lock(&active.recording.session_id)
            .read_owned()
            .await;

        let has_archive = active.danmaku.is_some() || active.chat_create_failed;
        let mut archive_ready = true;
        if has_archive {
            let writer = active.danmaku.as_ref();
            let file = source_path.clone();
            let id = active.recording.session_id.clone();
            let tl = active.timeline.clone();
            let errors = writer.map_or(1, |w| w.write_errors());
            let interrupted = writer.map_or(0, |w| w.interrupted_ms());
            let excluded = writer.map(|w| w.excluded()).unwrap_or_default();
            let result = tokio::task::spawn_blocking(move || {
                chat_tracks::freeze(
                    &file,
                    &id,
                    &tl,
                    danmaku_count as u64,
                    errors,
                    interrupted,
                    excluded,
                )
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::warn!(?result, "弹幕原件封存失败，保留清单");
                archive_ready = false
            }
            if errors > 0 {
                error = Some(format!(
                    "弹幕写入或刷新失败 {errors} 次，已保留可读取的消息"
                ));
            }
        }
        // 仅被动续录来源变化可延后发布。此时采集已关闭、弹幕已冻结，尚未生成正式文件。
        if active.delivery.linked() {
            let safe = final_status == "finished"
                && archive_ready
                && !recycle
                && !post_cancelled()
                && error.is_none()
                && !overlap_suspected
                && matches!(reason, "quality_upgrade" | "stopped" | "stream_ended");
            if safe {
                match source_delivery::deliver(
                    &self.db,
                    app,
                    &mut active,
                    closed_at,
                    reason,
                    &post_job,
                )
                .await
                {
                    Ok(true) => {
                        drop(media);
                        post_job.finish("done", None);
                        self.broadcast_room_if_current(app, room_id, &active.recording.session_id);
                        if self
                            .db
                            .get_session(&active.recording.session_id)
                            .ok()
                            .flatten()
                            .is_none_or(|row| row.status != "finished")
                        {
                            return;
                        }
                        let thumbs = self.thumbs.read().expect("缩略图状态被污染").clone();
                        crate::retention::enforce_with_thumbnails(
                            &self.db,
                            thumbs.as_ref().map(|t| t.dir()),
                        );
                        crate::retention::enforce_tasks(&self.db);
                        crate::cross_clip::schedule(&self.db, Some(&active.recording.session_id));
                        crate::commands::auto_merge::schedule(
                            app,
                            Some(active.recording.session_id.clone()),
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::warn!(%err, "共同保存中断，保留现场等待恢复");
                        post_job.finish("failed", Some(&err.localized_message()));
                        return;
                    }
                    Ok(false) => {}
                }
            }
            active.delivery = Default::default();
        }
        // 未在截止前证明恢复的试启动原件单独保存，防止原片回退或重启恢复拼入迟到内容。
        let trial_error = if let Some(first) = active.waiting_trial {
            splicing::isolate_trial(&source_path, first).await.err()
        } else {
            None
        };
        // 同场进程重建的裁剪决定：先校验原件并构建 Prepared 临时保留片；
        // 任何校验/构建失败都在规划与合并前回退原片并恢复原始时间轴。
        if has_archive && active.timeline.has_splicing() {
            let cuts_before_protect = active.timeline.cuts().to_vec();
            let dups_before_protect = active.timeline.duplicate_parts().to_vec();
            match chat_tracks::protect(&source_path, &mut active.timeline).await {
                Ok(()) => {
                    let cancelled = internal_finalize::count_cancelled_splicing(
                        &cuts_before_protect,
                        active.timeline.cuts(),
                        &dups_before_protect,
                        active.timeline.duplicate_parts(),
                    );
                    if cancelled > 0 {
                        // 重叠区存在无法安全映射的独有弹幕：保留原片避免误删消息，并按弹幕保护分类记录。
                        retained_joins.add_chat(cancelled);
                        overlap_suspected = true;
                        tracing::warn!(
                            cancelled,
                            "重叠区因保留独有弹幕取消裁剪，保留原片并分类记录"
                        );
                    }
                    active.cuts = active.timeline.cuts().to_vec();
                    active.duplicate_parts = active.timeline.duplicate_parts().to_vec();
                }
                Err(e) => {
                    tracing::warn!(%e,"无法验证接缝弹幕位置，保留重放");
                    active.timeline.keep_chat_cuts(None);
                    active.cuts.clear();
                    if !cuts_before_protect.is_empty() {
                        retained_joins.add_unclassified(cuts_before_protect.len());
                    }
                    overlap_suspected = true;
                }
            }
            if let Err(e) = active.timeline.save_snapshot(&source_path) {
                tracing::warn!(%e,"更新弹幕交界决定失败");
                archive_ready = false
            }
        }
        let mut cut_all = active.cuts.clone();
        cut_all.extend_from_slice(active.timeline.cuts());
        let mut dup_all = active.duplicate_parts.clone();
        dup_all.extend_from_slice(active.timeline.duplicate_parts());
        let (splice_cuts, splice_dups) = splicing::normalize_decisions(&cut_all, &dup_all);
        // 先完成安全交接和弹幕归档，再限制并行的全片扫描、接缝处理与合并。
        // 采集不需要此许可，后处理使用 post 独立的并发限制。

        let merge_permit = MERGES.acquire().await.expect("合并队列不关闭");
        let mut splice_prepared;
        let splice_receipt;
        let mut pending_fallback_receipt: Option<splicing::ManifestSplicing> = None;
        let mut splicing_unsafe_detail: Option<String> = None;
        if !splice_cuts.is_empty() || !splice_dups.is_empty() {
            active
                .timeline
                .sync_decisions(&source_path, &splice_cuts, &splice_dups);
        }
        // 291：即使全程没有重连或弹幕，也要按录制代次逐片检查时间与局部重复。
        // 试录隔离失败或外接盘掉线时不扫描；误录回收场次不为将回收的录像增加耗时。
        let discovery = if !recycle
            && trial_error.is_none()
            && stop_reason.as_deref() != Some("disk_lost")
            && disk_status != crate::disk::DiskStatus::Missing
            && source_path.parent().is_some_and(Path::is_dir)
        {
            let parts = scan_part_metas(&source_path);
            if let Some((last, ..)) = parts.last() {
                active.timeline.note_part(*last);
            }
            if !parts.is_empty() && active.timeline.duration_ms() > 0 && archive_ready {
                active.timeline.pending_scan = Some(timeline::PendingScan {
                    parts,
                    chat: has_archive,
                });
                if let Err(err) = active.timeline.save_snapshot(&source_path) {
                    tracing::warn!(%err,"保存封口记录失败，重启后不能首次检查");
                }
            }
            internal_finalize::discover(
                &source_path,
                &active.timeline,
                &splice_cuts,
                &splice_dups,
                has_archive,
                archive_ready,
                |index, total| {
                    let percent = 1 + (index.min(total) as i64 * 3 / total.max(1) as i64);
                    post_job.progress(
                        percent.clamp(1, 4),
                        internal_finalize::CHECKING_STAGE_NAME,
                        Some(&internal_finalize::checking_message(index, total)),
                    );
                },
            )
            .await
        } else {
            internal_finalize::Discovery::default()
        };
        if let Some(pending) = active.timeline.pending_scan.take() {
            if pending.parts != scan_part_metas(&source_path)
                || crate::process::shutting_down()
                || crate::process::probes_stopped()
            {
                splicing_unsafe_detail = Some("检查中止或分片发生变化，已保留原件等待重试".into());
            } else if !active.timeline.has_splicing() && discovery.hits.is_empty() {
                if let Err(err) = active.timeline.save_snapshot(&source_path) {
                    tracing::warn!(%err,"未能移除检查记录");
                }
            }
        }
        let internal_protected = discovery.protected;
        let internal_protected_unverified = discovery.protected_unverified;
        let internal_scan_incomplete = discovery.scan_incomplete;
        let mut internal_hits = discovery.hits;
        if splicing_unsafe_detail.is_some() {
            internal_hits.clear();
        }
        let mut internal_unsafe = discovery.unsafe_count;
        let mut internal_fallback = false;
        let mut internal_tried = false;
        let mut isolation_budget = 16usize;
        let mut prepare_failed_last = false;
        let has_cuts = !splice_cuts.is_empty() || !splice_dups.is_empty();
        let mut plans: Vec<ClipPlan>;
        // 准备、分割与局部撤销：每轮至少撤销一项候选并重建计划；基座裁剪失败才回退原片。
        loop {
            if splicing_unsafe_detail.is_some() || internal_hits.is_empty() && !has_cuts {
                if internal_tried && prepare_failed_last {
                    internal_fallback = true;
                }
                active.timeline.set_internal_hits(Vec::new());
                splice_prepared = None;
                splice_receipt = None;
                plans =
                    clip_plans_async(&active, None, pending_fallback_receipt.is_some(), closed_at)
                        .await;
                break;
            }
            active.timeline.set_internal_hits(internal_hits.clone());
            if !internal_hits.is_empty() {
                internal_tried = true;
            }
            match splicing::prepare(&source_path, &splice_cuts, &splice_dups, &active.timeline)
                .await
            {
                Ok((built, metas, receipt)) => {
                    let candidate_plans =
                        clip_plans_async(&active, Some(metas.clone()), false, closed_at).await;
                    if !internal_hits.is_empty() && candidate_plans.len() > 1 {
                        let conflicts: Vec<usize> = candidate_plans
                            .iter()
                            .enumerate()
                            .filter(|(_, plan)| built.conflict_split(plan.start, plan.end))
                            .map(|(index, _)| index)
                            .collect();
                        if !conflicts.is_empty() {
                            let before = internal_hits.len();
                            internal_hits = internal_finalize::drop_hits_for_split_conflicts(
                                &internal_hits,
                                &candidate_plans,
                                &conflicts,
                            );
                            let removed = before.saturating_sub(internal_hits.len());
                            if removed > 0 {
                                internal_unsafe = internal_unsafe
                                    .saturating_add(removed.min(u32::MAX as usize) as u32);
                                prepare_failed_last = false;
                                tracing::warn!(
                                    removed,
                                    "最终分割会破坏独立播放，已撤销对应片内修复并重新规划"
                                );
                                continue;
                            }
                            if !internal_hits.is_empty() {
                                let remaining = internal_hits.len();
                                internal_hits.clear();
                                internal_unsafe = internal_unsafe
                                    .saturating_add(remaining.min(u32::MAX as usize) as u32);
                                prepare_failed_last = false;
                                tracing::warn!(
                                    remaining,
                                    "最终分割与片内修复冲突且无法对应到单处事件，撤销全部片内修复"
                                );
                                continue;
                            }
                        }
                    }
                    if !internal_hits.is_empty() {
                        if let Err(err) = active.timeline.save_snapshot(&source_path) {
                            tracing::warn!(%err, "片内修复时间轴落盘失败，撤销全部片内修复");
                            archive_ready = false;
                            let dropped = internal_hits.len().min(u32::MAX as usize) as u32;
                            internal_hits.clear();
                            active.timeline.set_internal_hits(Vec::new());
                            let _ = active.timeline.save_snapshot(&source_path);
                            internal_unsafe = internal_unsafe.saturating_add(dropped);
                            prepare_failed_last = false;
                            continue;
                        }
                    }
                    splice_prepared = Some(built);
                    splice_receipt = Some(receipt);
                    plans = candidate_plans;
                    break;
                }
                Err(err) => {
                    if crate::process::shutting_down() || crate::process::probes_stopped() {
                        splicing_unsafe_detail = Some("应用正在退出，已保留原件等待重试".into());
                        continue;
                    }
                    if !internal_hits.is_empty() {
                        internal_tried = true;
                        let initial = internal_hits.len();
                        internal_finalize::isolate_failed(
                            &source_path,
                            &splice_cuts,
                            &splice_dups,
                            &mut internal_hits,
                            &mut isolation_budget,
                        )
                        .await;
                        internal_unsafe =
                            internal_unsafe.saturating_add((initial - internal_hits.len()) as u32);
                        prepare_failed_last = true;
                        tracing::warn!(
                            %err,
                            remaining = internal_hits.len(),
                            "片内修复准备失败，撤销一处候选并重新规划"
                        );
                        continue;
                    }
                    if has_cuts {
                        tracing::warn!(
                            %err,
                            source = %source_path.display(),
                            "裁剪准备失败，核对原件后准备回退原片"
                        );
                        // 先只读核对裁剪决定、原件指纹与原片时间轴；清单落盘前不改写时间轴旁挂。
                        match fallback_receipt_from_timeline(
                            &source_path,
                            &active.recording.session_id,
                            &active.timeline,
                            &splice_cuts,
                            &splice_dups,
                        )
                        .await
                        {
                            Ok((receipt, mut raw_timeline)) => {
                                tracing::warn!(
                                    source = %source_path.display(),
                                    "裁剪准备失败且原件指纹一致，改用原片计划"
                                );
                                raw_timeline.set_internal_hits(Vec::new());
                                if internal_tried {
                                    internal_fallback = true;
                                }
                                pending_fallback_receipt = Some(receipt);
                                active.timeline = raw_timeline;
                            }
                            Err(fb_err) => {
                                splicing_unsafe_detail = Some(fb_err.clone());
                                tracing::error!(
                                    %fb_err,
                                    source = %source_path.display(),
                                    "无法核对原件指纹或还原原片时间轴，保留全部原件与清单，不执行合并清理"
                                );
                            }
                        }
                        splice_prepared = None;
                        splice_receipt = None;
                        plans = clip_plans_async(
                            &active,
                            None,
                            pending_fallback_receipt.is_some(),
                            closed_at,
                        )
                        .await;
                        break;
                    }
                    tracing::warn!(%err, "片内修复无法安全应用，保留原片");
                    active.timeline.set_internal_hits(Vec::new());
                    if internal_tried {
                        internal_fallback = true;
                    }
                    splice_prepared = None;
                    splice_receipt = None;
                    plans = clip_plans_async(&active, None, false, closed_at).await;
                    break;
                }
            }
        }
        if internal_tried
            && internal_hits.is_empty()
            && !has_cuts
            && splicing_unsafe_detail.is_none()
        {
            if let Err(err) = active.timeline.save_snapshot(&source_path) {
                splicing_unsafe_detail = Some(err.to_string());
            }
        }
        let applied_internal = splice_receipt
            .as_ref()
            .map_or(0, |receipt| receipt.internal.len());
        let internal_summary_data = internal_finalize::InternalRepairSummary {
            scan_incomplete: internal_scan_incomplete,
            protected: internal_protected,
            protected_unverified: internal_protected_unverified,
            unsafe_count: internal_unsafe,
            fallback: internal_fallback,
            locations: Vec::new(),
            outputs: Default::default(),
        };
        let mut internal_summary = internal_summary_data
            .is_reportable(applied_internal)
            .then_some(internal_summary_data);
        // 有实际缺口或重叠裁剪时，清单与时间轴共用同一份有效媒体窗口；
        // 普通无缺口会话保持旧清单格式。只有重叠没有缺口同样必须写回执。
        let gap_total_ms = active.timeline.duration_ms().max(0);
        let mut gap_windows = active
            .timeline
            .has_mapping()
            .then(|| plan_media_windows(&plans))
            .flatten()
            .filter(|_| gap_total_ms > 0);
        // 即使只有一段也写清单：收尾失败（磁盘满、合并/拼接失败）时
        // 它能保留「分片还在、成品未落定」的现场，启动后按清单重试。
        // 成功后清单会被删除，正常录制不会留下额外文件。
        // 外接盘掉盘（disk_lost）时保留 aborted/disk_lost 语义，不覆写为 failed/finalize_failed。
        let capture_error = error.clone();
        let fail_before_merge = |message: String| {
            let (status, fail_reason, post_state) = pre_merge_failure_outcome(final_status, reason);
            let keep_error = matches!(fail_reason, "disk_lost" | "app_exit");
            let session_err = if keep_error {
                None
            } else if matches!(final_status, "failed" | "aborted") {
                capture_error.as_deref().or(Some(message.as_str()))
            } else {
                Some(message.as_str())
            };
            let post_err = if post_state == "skipped" {
                None
            } else {
                session_err
            };
            tracing::warn!(
                session = %active.recording.session_id,
                status,
                reason = fail_reason,
                detail = %message,
                "收尾前置阶段中止"
            );
            if let Err(err) = self.db.finish_session_with_post_and_video(
                &active.recording.session_id,
                status,
                fail_reason,
                closed_at,
                &source_path.display().to_string(),
                0,
                Some(&source_path.display().to_string()),
                &post_cfg.mode,
                post_state,
                false,
                post_err,
                danmaku_path.as_deref(),
                danmaku_count,
                session_err,
                None,
                None,
                true,
            ) {
                tracing::warn!(%err, "登记收尾中止状态失败");
            } else {
                let _ = app.emit("recording://report-changed", report_group_id.as_str());
            }
            message
        };
        if let Some(err) = trial_error {
            let msg = fail_before_merge(format!("隔离未确认的试录分片失败，已保留原片：{err}"));
            drop(media);
            post_job.finish("failed", Some(&msg));
            self.broadcast_room(app, room_id);
            return;
        }
        if stop_reason.as_deref() == Some("disk_lost")
            && (!source_path.parent().is_some_and(Path::is_dir)
                || disk_status == crate::disk::DiskStatus::Missing)
        {
            let msg = fail_before_merge("录制目录已不可访问，跳过收尾清单写入".into());
            drop(media);
            post_job.finish("failed", Some(&msg));
            self.broadcast_room(app, room_id);
            return;
        }
        if splicing_unsafe_detail.is_some() {
            let reason = actionable_merge_reason(
                stop_reason.as_deref(),
                disk_status,
                splicing_unsafe_detail.as_deref(),
            );
            let intact = raw_segments_intact(&source_path).await;
            let _ = emit_finalize_notice(
                &self.db,
                &active.recording.session_id,
                Some(room_id),
                FinalizeNoticeKind::MergeFailed,
                intact,
                Some(&reason),
            );
            let msg = fail_before_merge(
                splicing_unsafe_detail
                    .clone()
                    .unwrap_or_else(|| "无法安全处理裁剪清单，已保留原件".into()),
            );
            drop(media);
            post_job.finish("failed", Some(&msg));
            self.broadcast_room(app, room_id);
            return;
        }
        let _finalize_lease = match reserve_finalize(&manifest_path(&source_path).to_string_lossy())
        {
            Ok(lease) => lease,
            Err(err) => {
                tracing::warn!(%err, "占用收尾清单失败");
                let msg = fail_before_merge(err.localized_message());
                drop(media);
                post_job.finish("failed", Some(&msg));
                self.broadcast_room(app, room_id);
                return;
            }
        };
        let mut manifest = if !plans.is_empty() {
            if plans.len() > 1 {
                tracing::info!(
                    session_id = %active.recording.session_id,
                    clips = plans.len(),
                    "开始按分片边界生成分割片段"
                );
            }
            let mut clips = Vec::new();
            for (index, plan) in plans.iter().enumerate() {
                let output = if index == 0 {
                    source_path.clone()
                } else {
                    match clip_output_path(&source_path, index) {
                        Ok(path) => path,
                        Err(err) => {
                            tracing::warn!(%err, "生成分割片段路径失败");
                            let msg = fail_before_merge(AppError::from(err).localized_message());
                            drop(media);
                            post_job.finish("failed", Some(&msg));
                            self.broadcast_room(app, room_id);
                            return;
                        }
                    }
                };
                let id = if index == 0 {
                    active.recording.session_id.clone()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                clips.push(ManifestClip {
                    id,
                    output: output.display().to_string(),
                    path: output.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: plan.start,
                    end: plan.end,
                    reason: plan.reason.clone(),
                    started_at: plan.started_at,
                    ended_at: plan.ended_at,
                });
            }
            let (version, timeline_receipt, danmaku_windows) = match gap_windows.as_ref() {
                Some(windows) => (
                    4u8,
                    Some(ManifestTimeline {
                        duration_ms: gap_total_ms,
                        clip_windows: windows.clone(),
                        danmaku_calibrated: false,
                        tracks_ready: false,
                        duration_measured: false,
                    }),
                    windows.clone(),
                ),
                None => (3u8, None, Vec::new()),
            };
            if let Some(summary) = internal_summary.as_mut() {
                if splice_cuts.is_empty() && splice_dups.is_empty() {
                    summary.locations =
                        internal_finalize::locations(&source_path, &clips, &discovery.positions)
                            .await;
                }
            }
            if let Some(previous) = pending_fallback_receipt.as_ref() {
                let fallback_unclassified = previous
                    .cuts
                    .len()
                    .saturating_add(previous.duplicate_parts.len());
                if fallback_unclassified > 0 {
                    retained_joins.add_unclassified(fallback_unclassified);
                }
            }
            let manifest_retained =
                (!retained_joins.is_empty()).then_some(retained_joins.normalized());
            let mut manifest = SplitManifest {
                writer_started_ms: danmaku_path.as_ref().and(writer_started_ms),
                danmaku_windows,
                version: if internal_summary.is_some() {
                    6
                } else if splice_receipt.is_some() && pending_fallback_receipt.is_none() {
                    5
                } else {
                    version
                },
                session_id: active.recording.session_id.clone(),
                room_id: active.recording.room_id.clone(),
                source: source_path.display().to_string(),
                status: final_status.to_string(),
                reason: reason.to_string(),
                error: error.clone(),
                quality: Some(active.recording.quality.clone()),
                quality_history: active.quality_history.clone(),
                line: Some(active.recording.line.clone()),
                post: post_cfg.clone(),
                clips,
                rendered: 0,
                completed: false,
                timeline: timeline_receipt,
                splicing: if pending_fallback_receipt.is_some() {
                    None
                } else {
                    splice_receipt.clone()
                },
                split_plan: Some(ManifestSplitPlan::snapshot(
                    &active.split,
                    &active.title_changes,
                    active.recording.started_at,
                )),
                suspected_overlap: overlap_suspected,
                retained: manifest_retained,
                fallback: pending_fallback_receipt
                    .as_ref()
                    .map(|previous| ManifestFallback {
                        version: fallback_version(),
                        state: FALLBACK_STATE_PENDING.to_string(),
                        previous_splicing: Some(previous.clone()),
                        raw_timeline_sha256: active.timeline.mapping_sha256(),
                        raw_has_sidecar: active.timeline.has_gap(),
                    }),
                internal_summary: internal_summary.clone(),
            };
            let file = manifest_path(&source_path);
            if let Err(err) = write_manifest(&file, &manifest) {
                tracing::warn!(error = %err, "写入分割清单失败");
                let intact = raw_segments_intact(&source_path).await;
                let _ = emit_finalize_notice(
                    &self.db,
                    &active.recording.session_id,
                    Some(room_id),
                    FinalizeNoticeKind::MergeFailed,
                    intact,
                    Some(REASON_MANIFEST_WRITE),
                );
                let msg = fail_before_merge(err);
                drop(media);
                post_job.finish("failed", Some(&msg));
                self.broadcast_room_if_current(app, room_id, &active.recording.session_id);
                return;
            } else if let Err(err) = self.db.set_split_manifest(
                &active.recording.session_id,
                Some(&file.display().to_string()),
            ) {
                tracing::warn!(%err, "登记分割清单失败");
                let intact = raw_segments_intact(&source_path).await;
                let _ = emit_finalize_notice(
                    &self.db,
                    &active.recording.session_id,
                    Some(room_id),
                    FinalizeNoticeKind::MergeFailed,
                    intact,
                    Some(REASON_MANIFEST_WRITE),
                );
                let msg = fail_before_merge(err.localized_message());
                drop(media);
                post_job.finish("failed", Some(&msg));
                self.broadcast_room_if_current(app, room_id, &active.recording.session_id);
                return;
            }
            if active.split.soop {
                if let Err(err) = review_soop_clock(&self.db, &manifest, &source_path).await {
                    let msg =
                        fail_before_merge(format!("SOOP 分片时间待核实，保留清单与原件：{err}"));
                    drop(media);
                    post_job.finish("failed", Some(&msg));
                    self.broadcast_room_if_current(app, room_id, &active.recording.session_id);
                    return;
                }
            }
            if pending_fallback_receipt.is_some() {
                let raw_timeline = active.timeline.clone();
                if let Err(err) = apply_fallback_timeline_and_manifest(
                    &source_path,
                    &file,
                    &mut manifest,
                    &raw_timeline,
                ) {
                    tracing::warn!(%err, "回退原片切换时间轴失败，保留原件与清单待恢复");
                    let intact = raw_segments_intact(&source_path).await;
                    let _ = emit_finalize_notice(
                        &self.db,
                        &active.recording.session_id,
                        Some(room_id),
                        FinalizeNoticeKind::MergeFailed,
                        intact,
                        Some(REASON_MANIFEST_WRITE),
                    );
                    let msg = fail_before_merge(format!(
                        "回退原片时写入时间轴或清单失败，已保留原件与清单：{err}"
                    ));
                    drop(media);
                    post_job.finish("failed", Some(&msg));
                    self.broadcast_room(app, room_id);
                    return;
                }
            }
            Some(manifest)
        } else {
            None
        };
        // 阶段一（封口）：只做分片合并/按边界切片段，不跑后处理。
        // 后处理可能转码几分钟，不能把同房间的新一场挡在 finalizing 外面。
        let mut prepared: Vec<PreparedClip> = Vec::new();
        post_job.progress(
            5,
            if plans.len() > 1 {
                "splitting"
            } else {
                "merging"
            },
            Some(if plans.len() > 1 {
                "合并分片并按边界切片段"
            } else {
                "合并分片"
            }),
        );
        let mut products_ok = true;
        let mut merge_index = 0usize;
        while merge_index < plans.len() {
            let index = merge_index;
            let plan = plans[index].clone();
            let output = PathBuf::from(&manifest.as_ref().expect("有清单").clips[index].output);
            let (source_clip, source_size) = finish_range_with_prepared(
                &source_path,
                &output,
                plan.start,
                plan.end,
                splice_prepared.as_ref(),
                manifest.as_mut(),
            )
            .await;
            if source_size <= 0
                && splice_prepared.is_some()
                && manifest.as_ref().is_some_and(|manifest| {
                    manifest.splicing.is_some()
                        && manifest.fallback.is_none()
                        && !manifest_has_saved_product(manifest)
                })
                && prepared.iter().all(|clip| clip.source_size <= 0)
            {
                // 还没有任何成品：先核对原件指纹与原片时间轴，再按 pending -> applied
                // 顺序落清单和时间轴；任一步失败都不进入合并或清理。
                tracing::warn!(
                    clip = index,
                    file = %output.display(),
                    "裁剪合并失败且尚无成品，核对原件后回退原片并恢复原片时间轴"
                );
                let now = manifest
                    .as_ref()
                    .and_then(|manifest| manifest.clips.last())
                    .map(|clip| clip.ended_at)
                    .unwrap_or(closed_at);
                let file = manifest_path(&source_path);
                let switched = async {
                    let next = prepare_raw_fallback_from_manifest(
                        manifest.as_ref().expect("有清单"),
                        &source_path,
                        &active.timeline,
                        now,
                    )
                    .await?;
                    commit_raw_fallback_switch(&file, &source_path, next).await
                }
                .await;
                let fallback = match switched {
                    Ok(fallback) => fallback,
                    Err(err) => {
                        // 落盘的可能是原清单，也可能是重排后的 pending 清单。
                        // 立即中止，禁止用旧片号更新它或把本轮空占位标成已完成。
                        let reason = actionable_merge_reason(
                            stop_reason.as_deref(),
                            disk_status,
                            Some(&err),
                        );
                        let _ = emit_finalize_notice(
                            &self.db,
                            &active.recording.session_id,
                            Some(room_id),
                            FinalizeNoticeKind::MergeFailed,
                            manifest_remaining_originals_intact(
                                &source_path,
                                manifest.as_ref().expect("有清单"),
                            )
                            .await,
                            Some(&reason),
                        );
                        let msg = fail_before_merge(format!("回退原片失败，保留原件与清单：{err}"));
                        drop(media);
                        post_job.finish("failed", Some(&msg));
                        self.broadcast_room(app, room_id);
                        return;
                    }
                };
                gap_windows = fallback
                    .manifest
                    .timeline
                    .as_ref()
                    .map(|state| state.clip_windows.clone());
                plans = fallback.plans;
                active.timeline = fallback.timeline;
                splice_prepared = None;
                manifest = Some(fallback.manifest);
                prepared.clear();
                post_job.progress(
                    5,
                    if plans.len() > 1 {
                        "splitting"
                    } else {
                        "merging"
                    },
                    Some("回退原片后合并分片"),
                );
                merge_index = 0;
                continue;
            }
            if source_size <= 0 {
                tracing::warn!(
                    room_id,
                    clip = index,
                    file = %source_clip.display(),
                    "源封装母带缺失，跳过该片段的后处理"
                );
                prepared.push(PreparedClip {
                    source_path: source_clip.clone(),
                    source_size: 0,
                    reason: plan.reason.clone(),
                    started_at: plan.started_at,
                    ended_at: plan.ended_at,
                });
                if let Some(manifest) = manifest.as_mut() {
                    manifest.clips[index].path = source_clip.display().to_string();
                    manifest.rendered = index + 1;
                    let file = manifest_path(&source_path);
                    if let Err(err) = write_manifest(&file, manifest) {
                        tracing::warn!(%err, file = %file.display(), "更新分割清单失败");
                    }
                }
                merge_index += 1;
                continue;
            }
            prepared.push(PreparedClip {
                source_path: source_clip.clone(),
                source_size,
                reason: plan.reason.clone(),
                started_at: plan.started_at,
                ended_at: plan.ended_at,
            });
            if let Some(manifest) = manifest.as_mut() {
                if let Err(err) = internal_finalize::note_product(manifest, &source_clip).await {
                    products_ok = false;
                    tracing::warn!(%err,"未能记录成片身份，保留原件");
                }
                manifest.clips[index].path = source_clip.display().to_string();
                manifest.rendered = index + 1;
                let file = manifest_path(&source_path);
                if let Err(err) = write_manifest(&file, manifest) {
                    tracing::warn!(%err, file = %file.display(), "更新分割清单失败");
                }
            }
            post_job.progress(
                5 + ((index + 1) as i64 * 25 / plans.len().max(1) as i64),
                if plans.len() > 1 {
                    "splitting"
                } else {
                    "merging"
                },
                Some(&format!("已完成 {}/{} 段", index + 1, plans.len())),
            );
            merge_index += 1;
        }

        // 0 字节不能算「录制完成」：在释放 finalizing 之前就定案，
        // 否则成功计数会先清掉失败冷却，库里却是一条空录像。
        let sealed_size = prepared.first().map_or(0, |clip| clip.source_size);
        let has_source_parts = segment::collect_parts(&source_path)
            .iter()
            .any(|part| part.metadata().is_ok_and(|meta| meta.len() > 0));
        if final_status == "finished" && sealed_size <= 0 {
            if has_source_parts {
                // 分片还在但没合成出可播放母带：按实际合并失败登记，保留现场等待恢复。
                final_status = "failed";
                reason = "finalize_failed";
                error = Some("分片合并失败，保留现场等待恢复".into());
            } else if let Some((empty_reason, empty_error)) = empty_recording_failure(sealed_size) {
                tracing::warn!(room_id, "录制没有产生任何数据，标记为失败");
                final_status = "failed";
                reason = empty_reason;
                error = empty_error;
            }
        }

        tracing::info!(
            room_id,
            session_id = %active.recording.session_id,
            clips = prepared.len(),
            "封口完成，旧会话转入后台后处理"
        );

        drop(merge_permit);
        // 阶段二（后处理）：源封装母带已经落定，转封装/自定义命令慢慢跑。
        let empty_recording = reason == "empty"
            && sealed_size <= 0
            && !segment::collect_parts(&source_path)
                .iter()
                .any(|part| part.metadata().is_ok_and(|meta| meta.len() > 0));
        let mut rendered: Vec<RenderedClip> = Vec::new();
        for (index, clip) in prepared.iter().enumerate() {
            if clip.source_size <= 0 {
                rendered.push(RenderedClip {
                    source_path: clip.source_path.clone(),
                    path: clip.source_path.clone(),
                    size: 0,
                    post_state: if empty_recording {
                        "skipped".to_string()
                    } else {
                        crate::post::STATE_FAILED.to_string()
                    },
                    post_error: if empty_recording {
                        None
                    } else {
                        Some("分片合并失败，保留现场等待恢复".into())
                    },
                    delete_source: None,
                    reason: clip.reason.clone(),
                    started_at: clip.started_at,
                    ended_at: clip.ended_at,
                });
                continue;
            }
            let task_id = format!("auto:{}:{index}", active.recording.session_id);
            let outcome = crate::post::run_with_pending_cancel(
                &task_id,
                &active.recording.session_id,
                &clip.source_path,
                &post_cfg,
                Some(app),
                pending_post_cancel.clone(),
            )
            .await;
            if active.split.soop {
                note_soop_size(
                    &self.db,
                    &active.recording.session_id,
                    index,
                    active.split.max_size,
                    clip.source_size,
                    outcome.size,
                );
            }
            let clip_state = outcome.state.clone();
            let clip_error = outcome.error.clone();
            if let Some(err) = outcome.error.as_deref() {
                tracing::warn!(
                    room_id,
                    clip = index,
                    source = %clip.source_path.display(),
                    state = %outcome.state,
                    error = %err,
                    "片段后处理失败，保留源封装母带"
                );
            }
            rendered.push(RenderedClip {
                source_path: outcome.source_path,
                path: outcome.path.clone(),
                size: outcome.size,
                post_state: outcome.state,
                post_error: outcome.error,
                delete_source: outcome.delete_source,
                reason: clip.reason.clone(),
                started_at: clip.started_at,
                ended_at: clip.ended_at,
            });
            if let Some(manifest) = manifest.as_mut() {
                if let Err(err) = internal_finalize::note_product(manifest, &outcome.path).await {
                    products_ok = false;
                    tracing::warn!(%err,"未能记录后处理成品身份，保留原件");
                }
                manifest.clips[index].final_path = Some(outcome.path.display().to_string());
                manifest.clips[index].post_state = Some(clip_state);
                manifest.clips[index].post_error = clip_error;
                let file = manifest_path(&source_path);
                if let Err(err) = write_manifest(&file, manifest) {
                    tracing::warn!(%err, file = %file.display(), "更新分割清单失败");
                }
            }
        }
        // 无论单段还是分段，收尾都按实际容器时长落库：
        // - 单段录制受直播 CDN 建连 GOP 缓冲与停录尾帧 flush 影响，实际媒体通常比墙钟长 2–5 秒（R-01）；
        // - 分片录制多段累计偏移更大，切弹幕也必须按容器真实时长推进。
        // 有缺口时落库时长改用有效媒体窗口：实测优先，缺工具时按有效区间估算并保留清单待确认。
        let mut actual_durations: Vec<Option<i64>> = Vec::with_capacity(rendered.len());
        let mut actual_video_sizes: Vec<Option<(u32, u32)>> = Vec::with_capacity(rendered.len());
        for clip in &rendered {
            let probe = if rendered.len() == 1 {
                if clip.path.is_file() && clip.size > 0 {
                    Some(&clip.path)
                } else if clip.source_path.is_file() {
                    Some(&clip.source_path)
                } else {
                    None
                }
            } else if clip.source_path.is_file() {
                Some(&clip.source_path)
            } else if clip.path.is_file() && clip.size > 0 {
                Some(&clip.path)
            } else {
                None
            };
            let size_probe = if rendered.len() > 1
                && post_cfg.mode == crate::settings::POST_MODE_CUSTOM
                && clip.path != clip.source_path
                && clip.path.is_file()
                && clip.size > 0
            {
                Some(&clip.path)
            } else {
                probe
            };
            let (measured, mut video_size) = match probe {
                Some(path) => crate::post::probe_media_duration_and_size(path).await,
                None => (None, None),
            };
            if size_probe != probe {
                video_size = match size_probe {
                    Some(path) => crate::post::probe_burn_source(path)
                        .await
                        .ok()
                        .and_then(|info| info.display_size()),
                    None => None,
                };
            }
            actual_durations.push(measured);
            actual_video_sizes.push(video_size);
        }
        let mut effective_durations: Vec<Option<i64>> = actual_durations.clone();
        let mut timing_estimated = false;
        let mut clip_windows = if rendered.len() > 1 {
            clip_windows(&actual_durations)
        } else {
            None
        };
        if let Some(windows) = gap_windows
            .as_ref()
            .filter(|windows| windows.len() == rendered.len())
        {
            // 断点录像的弹幕与字幕共用时间轴窗口；实测失败不得退回墙钟差。
            clip_windows = (rendered.len() > 1).then(|| windows.clone());
            for index in 0..rendered.len() {
                effective_durations[index] =
                    corrected_clip_duration(actual_durations[index], windows.get(index).copied());
                if actual_durations[index].is_none() {
                    timing_estimated = true;
                }
            }
        }
        let mut first = rendered.first().cloned().unwrap_or(RenderedClip {
            source_path: source_path.clone(),
            path: source_path.clone(),
            size: 0,
            post_state: if empty_recording {
                "skipped".to_string()
            } else {
                crate::post::STATE_FAILED.to_string()
            },
            post_error: if empty_recording {
                None
            } else {
                Some("没有生成任何片段".into())
            },
            delete_source: None,
            reason: None,
            started_at: active.recording.started_at,
            ended_at: closed_at,
        });
        let (stored_path, file_size) = (first.path.clone(), first.size);
        // 0 字节不能算「录制完成」：否则任务中心显示成功、媒体库留一个空文件，
        // 监控也会把这次当成正常结束。保留清单让启动恢复还能重试。
        if final_status == "finished" && file_size <= 0 {
            if has_source_parts {
                // 分片仍在但成品缺失：按实际收尾失败登记，绝不提前报「已保存」。
                final_status = "failed";
                reason = "finalize_failed";
                error = Some("成品文件缺失或为空，保留现场等待恢复".into());
            } else if let Some((empty_reason, empty_error)) = empty_recording_failure(file_size) {
                tracing::warn!(room_id, "录制没有产生任何数据，标记为失败");
                final_status = "failed";
                reason = empty_reason;
                error = empty_error;
            }
        }
        let is_empty_failure = reason == "empty"
            && file_size <= 0
            && !segment::collect_parts(&source_path)
                .iter()
                .any(|part| part.metadata().is_ok_and(|meta| meta.len() > 0));
        if is_empty_failure {
            first.post_state = "skipped".to_string();
            first.post_error = None;
            cleanup_empty_recording_files(&source_path).await;
            if let Some(mut stale) = manifest.take() {
                let file = manifest_path(&source_path);
                let _ = complete_split_manifest(&self.db, &file, &mut stale);
            }
        }
        // 片段历史是否全部落库；失败时不能删清单，否则恢复逻辑再没有重试依据。
        // videos_ok 只表示视频成品与行登记成功，弹幕/时长待重试不 downgrade 已保存的视频。
        let mut videos_ok = stored_path.is_file() && file_size > 0;
        let mut history_ok = videos_ok && products_ok;
        let mut tracks_ok = true;
        if !history_ok && !is_empty_failure {
            tracing::warn!(
                room_id,
                file = %stored_path.display(),
                size = file_size,
                "首片段成品缺失，保留分割清单以便恢复"
            );
        }
        if final_status == "failed" {
            let tail = tail_text(&active.stderr_tail);
            if !tail.is_empty() {
                tracing::warn!(
                    room_id,
                    session_id = %active.recording.session_id,
                    tail = %tail,
                    "ffmpeg 错误输出"
                );
            }
        }

        // 分割录制只有一条整场 JSONL。收尾时按片段区间切片并重设 t=0，
        // 否则第二段起 danmaku_path 为空、ASS 也只覆盖第一段。
        let mut clip_danmaku: Vec<Option<(String, i64)>> = vec![None; rendered.len()];
        let mut gap_calibrated = false;
        if has_archive {
            // 只有实际进入弹幕归档流程才上报该阶段，纯视频录制直接进入写库与封面收尾。
            post_job.progress(75, "danmaku", Some("切分并导出弹幕"));
            tracks_ok = false;
            if let Some(receipt) = manifest
                .as_mut()
                .filter(|_| archive_ready && !rendered.is_empty())
            {
                let copy = receipt.clone();
                let tl = active.timeline.clone();
                let durations = actual_durations.clone();
                match tokio::task::spawn_blocking(move || {
                    chat_tracks::build(&copy, Some(&tl), &durations)
                })
                .await
                {
                    Ok(Ok(tracks)) => {
                        clip_danmaku = tracks;
                        tracks_ok = true;
                        if let Some(t) = &mut receipt.timeline {
                            t.tracks_ready = true;
                            t.danmaku_calibrated = true
                        }
                    }
                    err => tracing::warn!(?err, "弹幕归档未完成，保留清单和原件"),
                }
            }
        } else if let Some(windows) = gap_windows
            .as_ref()
            .filter(|windows| windows.len() == rendered.len())
        {
            // 断点录像：先按有效时间校正原件（幂等）再按媒体窗口切分；
            // 校正或切片失败时保留原始轨与清单，视频照常登记，弹幕标待校准。
            if let Some(receipt) = manifest.as_mut() {
                receipt.danmaku_windows = windows.clone();
                let file = manifest_path(&source_path);
                match write_manifest(&file, receipt).and_then(|_| {
                    slice_gap_tracks(receipt, &file, Some(&active.timeline))
                        .map_err(|err| err.to_string())
                }) {
                    Ok(tracks) => {
                        clip_danmaku = tracks;
                        gap_calibrated = true;
                    }
                    Err(err) => {
                        tracks_ok = false;
                        tracing::warn!(%err, "断点弹幕校正/切片未完成，保留原始轨和清单等待重试");
                    }
                }
            } else {
                tracks_ok = false;
            }
        } else if rendered.len() > 1 {
            if let Some(receipt) = manifest.as_mut().filter(|r| r.writer_started_ms.is_some()) {
                receipt.danmaku_windows = clip_windows.clone().unwrap_or_default();
                let file = manifest_path(&source_path);
                match write_manifest(&file, receipt)
                    .and_then(|_| slice_recording_tracks(receipt).map_err(|err| err.to_string()))
                {
                    Ok(tracks) => clip_danmaku = tracks,
                    Err(err) => {
                        tracks_ok = false;
                        tracing::warn!(%err, "分段弹幕切片未完成，保留原轨和清单以便恢复");
                    }
                }
            }
        }
        history_ok = history_ok && tracks_ok && !timing_estimated;
        let (db_danmaku_path, db_danmaku_count) =
            if has_archive || rendered.len() > 1 || gap_windows.is_some() {
                clip_danmaku
                    .first()
                    .and_then(|entry| entry.as_ref())
                    .map_or_else(
                        || {
                            // 断点校正失败或未产生新轨：先保留原始弹幕与计数，待重试后更新。
                            if !has_archive && gap_windows.is_some() && !gap_calibrated {
                                (danmaku_path.clone(), danmaku_count)
                            } else {
                                (None, 0)
                            }
                        },
                        |(path, count)| (Some(path.clone()), *count),
                    )
            } else {
                (danmaku_path.clone(), danmaku_count)
            };

        // 只在进度确有跳变时复核音视频包。断流等待时间不能作为缺失时长。
        if history_ok && !active.timeline.progress_jumps().is_empty() {
            if let (Some(receipt), Some(windows)) =
                (manifest.clone(), self::clip_windows(&actual_durations))
            {
                let tl = active.timeline.clone();
                if let Ok(gaps) =
                    tokio::task::spawn_blocking(move || chat_gaps::find(&receipt, &tl, &windows))
                        .await
                {
                    if let Err(err) = self
                        .db
                        .save_recording_gaps(&active.recording.session_id, &gaps)
                    {
                        tracing::warn!(%err,"录像缺口记录失败");
                    } else {
                        let group = if active.continuity.group_id.trim().is_empty() {
                            active.recording.session_id.as_str()
                        } else {
                            active.continuity.group_id.as_str()
                        };
                        let _ = app.emit("recording://report-changed", group);
                    }
                }
            }
        }
        post_job.progress(90, "commit", Some("写入录像库"));
        // 有缺口：结束时刻保留实际墙钟、时长用实测或有效区间估算，绝不拿起点加片长倒推。
        let first_ended_at = if gap_windows.is_some() {
            first.ended_at
        } else {
            clip_windows
                .as_ref()
                .map(|windows| first.started_at + (windows[0].1 + 999) / 1000)
                .unwrap_or(first.ended_at)
        };
        let first_duration_ms = effective_durations.first().copied().flatten();
        let first_video_size = actual_video_sizes.first().copied().flatten();
        let replace_first_video_size = rendered.len() > 1
            || post_cfg.mode == crate::settings::POST_MODE_CUSTOM
            || file_size <= 0;
        match self.db.finish_session_with_post_and_video(
            &active.recording.session_id,
            final_status,
            reason,
            first_ended_at,
            &stored_path.display().to_string(),
            file_size,
            Some(&first.source_path.display().to_string()),
            &post_cfg.mode,
            &first.post_state,
            false,
            first.post_error.as_deref(),
            db_danmaku_path.as_deref(),
            db_danmaku_count,
            error.as_deref(),
            first_duration_ms,
            first_video_size,
            replace_first_video_size,
        ) {
            Ok(()) => {
                let mut first_quality_ok = true;
                if rendered.len() > 1 {
                    let first_clip_quality = resolve_clip_quality(
                        &active.quality_history,
                        first.started_at,
                        first.ended_at,
                        Some(&active.recording.quality),
                    );
                    if let Err(err) = self.db.set_session_quality_label(
                        &active.recording.session_id,
                        first_clip_quality.as_deref(),
                    ) {
                        first_quality_ok = false;
                        history_ok = false;
                        videos_ok = false;
                        tracing::warn!(%err, "更新首片段实际画质失败");
                    }
                }
                if first_quality_ok {
                    delete_source_after_commit(
                        &self.db,
                        &active.recording.session_id,
                        first.delete_source.as_deref(),
                    )
                    .await;
                }
            }
            Err(err) => {
                history_ok = false;
                videos_ok = false;
                tracing::warn!(%err, "写入录制历史失败");
            }
        }

        // 同一场直播的后续片段：继承既有分组（如 v2 画质升档），否则以首片段 id 为 group_id。
        if rendered.len() > 1 {
            let existing_head = self
                .db
                .get_session(&active.recording.session_id)
                .ok()
                .flatten();
            let group_id = existing_head
                .as_ref()
                .and_then(|row| row.group_id.clone())
                .unwrap_or_else(|| active.recording.session_id.clone());
            let base_clip_index = existing_head
                .as_ref()
                .filter(|row| row.group_id.is_some())
                .map_or(0, |row| row.clip_index);
            if existing_head
                .as_ref()
                .and_then(|row| row.group_id.as_ref())
                .is_none()
            {
                if let Err(err) = self.db.set_session_group(&group_id, &group_id, 0, None) {
                    history_ok = false;
                    videos_ok = false;
                    tracing::warn!(%err, "写入首片段分组失败");
                }
            }
            let manifest_ids: Vec<String> = manifest
                .as_ref()
                .map(|m| m.clips.iter().map(|c| c.id.clone()).collect())
                .unwrap_or_else(|| vec![active.recording.session_id.clone()]);
            if let Err(err) = self.db.shift_group_clip_indices_if_needed(
                &group_id,
                base_clip_index,
                (rendered.len() - 1) as i64,
                &manifest_ids,
            ) {
                history_ok = false;
                videos_ok = false;
                tracing::warn!(%err, "顺延分组后续片段号失败");
            }
            for (index, clip) in rendered.iter().enumerate().skip(1) {
                if !clip.path.is_file() || clip.size <= 0 {
                    history_ok = false;
                    videos_ok = false;
                    tracing::warn!(
                        room_id,
                        clip = index,
                        file = %clip.path.display(),
                        "片段成品缺失，跳过写库并保留清单"
                    );
                    continue;
                }
                // 用清单里的 id，崩溃后恢复不会写出两行同一片段。
                let clip_id = manifest
                    .as_ref()
                    .map(|manifest| manifest.clips[index].id.clone())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let clip_index = base_clip_index.saturating_add(index as i64);
                let (clip_danmaku_path, clip_danmaku_count) = clip_danmaku
                    .get(index)
                    .and_then(|entry| entry.as_ref())
                    .map_or((None, 0), |(path, count)| (Some(path.clone()), *count));
                let session = RecordSession {
                    id: clip_id.clone(),
                    room_id: active.recording.room_id.clone(),
                    started_at: clip.started_at,
                    ended_at: Some(clip.ended_at),
                    status: final_status.to_string(),
                    media_kind: omnirec_ipc::MediaKind::Recording,
                    reason: Some(reason.to_string()),
                    file_path: Some(clip.path.display().to_string()),
                    file_size: clip.size,
                    // 断点片段用实测或有效区间估算；旧的无缺口片段保留墙钟兜底。
                    duration_ms: effective_durations
                        .get(index)
                        .and_then(|value| *value)
                        .unwrap_or_else(|| (clip.ended_at - clip.started_at).max(0) * 1000),
                    quality: resolve_clip_quality(
                        &active.quality_history,
                        clip.started_at,
                        clip.ended_at,
                        Some(&active.recording.quality),
                    ),
                    video_width: actual_video_sizes
                        .get(index)
                        .copied()
                        .flatten()
                        .map(|(w, _)| w),
                    video_height: actual_video_sizes
                        .get(index)
                        .copied()
                        .flatten()
                        .map(|(_, h)| h),
                    output_mixed_dimensions: None,
                    quality_history: active.quality_history.clone(),
                    line: Some(active.recording.line.clone()),
                    error: error.clone(),
                    danmaku_path: clip_danmaku_path,
                    danmaku_count: clip_danmaku_count,
                    source_path: Some(clip.source_path.display().to_string()),
                    post_mode: post_cfg.mode.clone(),
                    post_state: clip.post_state.clone(),
                    source_deleted: false,
                    post_error: clip.post_error.clone(),
                    burn_path: None,
                    burn_state: "none".into(),
                    burn_error: None,
                    group_id: Some(group_id.clone()),
                    clip_index,
                };
                match self
                    .db
                    .create_clip(&session, &group_id, clip_index, clip.reason.as_deref())
                {
                    Ok(()) => {
                        if let Err(err) = self.db.bind_split_post_task(
                            &active.recording.session_id,
                            index,
                            &clip_id,
                        ) {
                            tracing::warn!(%err, clip = index, "登记片段后处理任务归属失败");
                        }
                        delete_source_after_commit(
                            &self.db,
                            &clip_id,
                            clip.delete_source.as_deref(),
                        )
                        .await;
                        if !recycle && !post_cancelled() && final_status == "finished" {
                            self.queue_thumb(app, &clip_id);
                        }
                    }
                    Err(err) => {
                        history_ok = false;
                        videos_ok = false;
                        tracing::warn!(
                            %err,
                            clip = index,
                            file = %clip.path.display(),
                            "写入片段历史失败"
                        );
                    }
                }
            }
        }

        // 后续片段登记失败时首行可能已写成 finished：整场未完整落库就回退状态并保留清单，
        // 等待超时等场景也不能被误报为「已保存」。
        if final_status == "finished" && !videos_ok && !is_empty_failure {
            final_status = "failed";
            reason = "finalize_failed";
            if error.is_none() {
                error = Some("部分片段未完成登记，已保留收尾清单等待恢复".into());
            }
            if let Err(err) = self.db.finish_session_with_post_and_video(
                &active.recording.session_id,
                final_status,
                reason,
                first_ended_at,
                &stored_path.display().to_string(),
                file_size,
                Some(&first.source_path.display().to_string()),
                &post_cfg.mode,
                &first.post_state,
                false,
                first.post_error.as_deref(),
                db_danmaku_path.as_deref(),
                db_danmaku_count,
                error.as_deref(),
                first_duration_ms,
                first_video_size,
                replace_first_video_size,
            ) {
                tracing::warn!(%err, "回退首片段收尾状态失败，保留收尾清单");
            }
        }

        // 弹幕存档（.jsonl）随录随写；ASS 默认按需生成。开启「录制完成后自动导出 ASS」
        // 时，只在本场正常收尾、视频与弹幕步骤都成功、且确有弹幕时后台补一份同名 ASS。
        // 断点录像使用校正后的弹幕路径与计数；待校准时暂缓 ASS 并保留清单重试。
        // no-clobber：已有 .ass（尤其是用户手动编辑的字幕）不会被覆盖。
        if active.auto_ass
            && !recycle
            && !post_cancelled()
            && final_status == "finished"
            && videos_ok
            && tracks_ok
        {
            let targets = Self::auto_ass_targets(
                active.auto_ass,
                final_status,
                videos_ok && tracks_ok,
                &clip_danmaku,
                db_danmaku_path.as_deref(),
                db_danmaku_count,
            );
            if !targets.is_empty() {
                // 放进 blocking 线程做解析/落盘，但等待它完成：退出守卫和紧随其后的
                // 保留策略都还在 finalize 作用域内，不能让 ASS 任务脱管去和删文件竞态。
                post_job.progress(97, "danmaku", Some("自动导出 ASS"));
                let _ =
                    tokio::task::spawn_blocking(move || Self::auto_export_ass_files(targets)).await;
            }
        }

        // 全部片段都实测成功才把时长标成已确认；估算值继续保留「待确认」标记。
        if !timing_estimated {
            if let Some(state) = manifest
                .as_mut()
                .and_then(|manifest| manifest.timeline.as_mut())
            {
                state.duration_measured = true;
            }
        }
        // 片段行都写完了才把清单标成完成：中途崩溃时恢复逻辑会按清单补齐。
        // 只要有一段落库失败/成品缺失/时长待确认/弹幕待校准就保留清单，下次启动还能重试，
        // 不能把「已经收尾」当成「历史已经写全」。
        if manifest.is_none() && history_ok && reason == "quality_upgrade" {
            let id = &active.recording.session_id;
            let _ = self.db.bind_tail(id, id);
        }
        if let Some(mut manifest) = manifest.take() {
            let file = manifest_path(&source_path);
            let fallback_used = manifest.fallback.is_some();
            let continuation_retained = manifest
                .retained
                .map(crate::db::RetainedCounts::normalized)
                .unwrap_or_default();
            let report_retained = internal_finalize::report_retained_counts(
                manifest.internal_summary.as_ref(),
                manifest.retained,
                manifest
                    .fallback
                    .as_ref()
                    .and_then(|fallback| fallback.previous_splicing.as_ref()),
            );
            let warn_possible_overlap =
                fallback_used || manifest.suspected_overlap || !continuation_retained.is_empty();
            let mut success_notice_sent = false;
            let mut success_notice_failed = false;
            let mut internal_notice_sent = false;
            if history_ok && !report_retained.is_empty() {
                if let Err(err) = self
                    .db
                    .record_session_retained(&active.recording.session_id, report_retained)
                {
                    history_ok = false;
                    success_notice_failed = true;
                    tracing::warn!(%err, "重复保留分类结果写入失败，保留清单待补发");
                }
            }
            let has_internal_result = manifest.internal_summary.is_some()
                || manifest
                    .splicing
                    .as_ref()
                    .is_some_and(|receipt| !receipt.internal.is_empty());
            if history_ok && has_internal_result {
                let internal_legacy_overlap = internal_finalize::legacy_overlap_warning(&manifest);
                match internal_finalize::emit_repair_summary(
                    &self.db,
                    &manifest,
                    internal_legacy_overlap,
                ) {
                    Ok(emitted) => {
                        internal_notice_sent = emitted;
                        if emitted {
                            success_notice_sent = true;
                        }
                    }
                    Err(err) => {
                        history_ok = false;
                        success_notice_failed = true;
                        tracing::warn!(%err, "片内修复结果事件写入失败，保留清单待补发");
                    }
                }
            }
            if history_ok && warn_possible_overlap && !internal_notice_sent {
                let notice_result =
                    match internal_finalize::retained_notice_message(continuation_retained) {
                        Some(message) => emit_finalize_notice_with_message(
                            &self.db,
                            &active.recording.session_id,
                            Some(room_id),
                            FinalizeNoticeKind::FallbackSuccess,
                            message,
                        ),
                        None => emit_finalize_notice(
                            &self.db,
                            &active.recording.session_id,
                            Some(room_id),
                            FinalizeNoticeKind::FallbackSuccess,
                            true,
                            None,
                        ),
                    };
                match notice_result {
                    Ok(()) => success_notice_sent = true,
                    Err(err) => {
                        history_ok = false;
                        success_notice_failed = true;
                        tracing::warn!(%err, "可能重复提示写入失败，保留清单待补发");
                    }
                }
            }
            let mut completed_cleanup = false;
            if history_ok && active.split.soop {
                for clip in &manifest.clips {
                    if let Err(err) = register_originals(&self.db, &source_path, clip).await {
                        tracing::warn!(%err,"SOOP 核对副本登记失败，保留原片与清单重试");
                        history_ok = false;
                        break;
                    }
                }
            }
            if history_ok {
                if manifest.splicing.is_some() {
                    // 裁剪会话：全部片段登记后才允许清理本场全部原始分片（含跳过的重复片）。
                    remove_all_parts(&source_path).await;
                } else {
                    for clip in &manifest.clips {
                        remove_range_parts(&source_path, clip.start, clip.end).await;
                    }
                }
                match complete_split_manifest(&self.db, &file, &mut manifest) {
                    Ok(()) => completed_cleanup = true,
                    Err(err) => {
                        history_ok = false;
                        tracing::warn!(%err, file = %file.display(), "收尾清单保留，待下次恢复");
                    }
                }
            }
            if !history_ok && !completed_cleanup {
                // 清单里保留已成功的 path/rendered 与真实状态，恢复时只补失败的步骤。
                // 回退原片的清单保留原录制结束状态与原因，重试成功后不把整场改写成失败。
                manifest.completed = false;
                if manifest.fallback.is_none() {
                    manifest.status = final_status.to_string();
                    manifest.reason = reason.to_string();
                    manifest.error = error.clone();
                }
                if let Err(err) = write_manifest(&file, &manifest) {
                    tracing::warn!(%err, file = %file.display(), "保留分割清单失败");
                }
                if !success_notice_sent && !success_notice_failed {
                    let saved_product = manifest_has_saved_product(&manifest);
                    let all_products = manifest_all_clips_have_product(&manifest);
                    if !saved_product || !all_products {
                        let kind = if saved_product {
                            FinalizeNoticeKind::Partial
                        } else {
                            FinalizeNoticeKind::MergeFailed
                        };
                        let originals_intact =
                            manifest_remaining_originals_intact(&source_path, &manifest).await;
                        let notice_detail = error.as_deref();
                        let reason = (kind == FinalizeNoticeKind::MergeFailed).then(|| {
                            actionable_merge_reason(
                                stop_reason.as_deref(),
                                disk_status,
                                notice_detail,
                            )
                        });
                        if let Err(err) = emit_finalize_notice(
                            &self.db,
                            &active.recording.session_id,
                            Some(room_id),
                            kind,
                            originals_intact,
                            reason.as_deref(),
                        ) {
                            tracing::warn!(%err, "收尾未完成提示写入失败，清单保留待补发");
                        }
                    }
                }
                tracing::warn!(
                    room_id,
                    session = %active.recording.session_id,
                    clips = manifest.clips.len(),
                    timing_estimated,
                    tracks_ok,
                    "片段历史未全部写入，保留分割清单等待恢复"
                );
            }
        }

        if let Some(limit) = active.retry_limit.filter(|_| {
            final_status == "finished"
                && reason == "stream_interrupted"
                && history_ok
                && videos_ok
                && !is_empty_failure
        }) {
            let remaining = if limit == RetryLimit::Rolling
                && self
                    .db
                    .get_room(room_id)
                    .ok()
                    .flatten()
                    .is_some_and(|room| room.auto_record && !room.monitor_paused)
            {
                self.auto_start_rolling_remaining_ms(room_id)
            } else {
                None
            };
            tracing::info!(?limit, ?remaining, "录制达到重试上限，已完成收尾");
            jobs.emit_session(
                &active.recording.session_id,
                "record",
                "interrupted",
                "interrupted",
                100,
                Some(&limit.saved_message(remaining)),
            );
        }

        // 缩略图只依赖可用成品；时长估算或弹幕待校准不阻塞封面，由清单重试补齐其余步骤。
        if !recycle && !post_cancelled() && final_status == "finished" && videos_ok {
            post_job.progress(98, "thumbnail", Some("生成封面缩略图"));
            self.queue_thumb(app, &active.recording.session_id);
        }
        // 保留中断与失败记录，只有成品存在且已完整登记才提示保存成功。
        let rejected_saved = stop_reason.as_deref() == Some("media_rejected")
            && final_status == "failed"
            && reason == "error"
            && history_ok
            && videos_ok
            && !is_empty_failure;
        if rejected_saved {
            let id = &active.recording.session_id;
            if let Err(err) = self.db.confirm_interrupted_recording_saved(
                id,
                MEDIA_REJECTED,
                MEDIA_REJECTED_SAVED,
            ) {
                tracing::warn!(%err, "录制中断的保存说明未能更新");
            }
            error = Some(MEDIA_REJECTED_SAVED.into());
            jobs.emit_session(
                id,
                "record",
                "interrupted",
                "interrupted",
                100,
                error.as_deref(),
            );
            // 中断的是采集，收尾和登记已完成，不能引导用户重试合并。
            post_job.finish("done", error.as_deref());
        } else if is_empty_failure {
            post_job.finish("failed", error.as_deref());
        } else if !history_ok {
            let message = if timing_estimated && tracks_ok && videos_ok {
                "录像时长尚未实测确认，已保留时间轴与清单供重试"
            } else {
                "录像尚未完整登记，已保留收尾清单供重试"
            };
            post_job.finish("failed", Some(message));
        } else if final_status == "failed" {
            post_job.finish("failed", error.as_deref());
        } else {
            post_job.finish("done", error.as_deref().or(Some("录制收尾完成")));
        }

        // 每次收尾跑一次保留策略：录制是媒体库唯一的增长来源。
        drop(media);
        if recycle || post_cancelled() {
            return;
        }
        if history_ok || final_status == "failed" {
            let _ = app.emit("recording://report-changed", report_group_id.as_str());
        }
        if history_ok {
            crate::cross_clip::schedule(&self.db, Some(&active.recording.session_id));
            crate::commands::auto_merge::schedule(app, Some(active.recording.session_id.clone()));
        }
        let thumbs = self.thumbs.read().expect("缩略图状态被污染").clone();
        crate::retention::enforce_with_thumbnails(
            &self.db,
            thumbs.as_ref().map(|thumbs| thumbs.dir()),
        );
        crate::retention::enforce_tasks(&self.db);

        tracing::info!(
            room_id,
            session_id = %active.recording.session_id,
            status = final_status,
            reason,
            file_size,
            duration_ms = ?first_duration_ms,
            timing_estimated,
            restarts = active.restarts,
            elapsed_ms = active.started.elapsed().as_millis() as u64,
            "录制结束"
        );
        // 旧任务完成只刷新仍属于它的房间视图；新场已开始时不覆盖新场的行状态。
        self.broadcast_room_if_current(app, room_id, &active.recording.session_id);
    }

    fn broadcast_room_if_current(&self, app: &AppHandle, room_id: &str, session_id: &str) {
        if self
            .active(room_id)
            .is_none_or(|current| current.session_id == session_id)
        {
            self.broadcast_room(app, room_id);
        }
    }

    fn record_failure(&self, room_id: &str) {
        let mut failures = self.failures.lock().expect("失败状态被污染");
        let entry = failures
            .entry(room_id.to_string())
            .or_insert((0, Instant::now()));
        entry.0 += 1;
        entry.1 = Instant::now();
    }

    fn clear_failure(&self, room_id: &str) {
        self.failures
            .lock()
            .expect("失败状态被污染")
            .remove(room_id);
    }

    fn cooling_down(&self, room_id: &str) -> bool {
        let failures = self.failures.lock().expect("失败状态被污染");
        match failures.get(room_id) {
            Some((attempts, at)) => *attempts >= 3 && at.elapsed() < FAILURE_COOLDOWN,
            None => false,
        }
    }

    /// 记一次开录失败；攒够阈值后由 `in_start_cooldown` 拦住后续自动重试（G5）。
    fn note_start_failure(&self, room_id: &str) {
        let mut map = self.start_failures.lock().expect("开录失败状态被污染");
        let entry = map
            .entry(room_id.to_string())
            .or_insert((0, Instant::now()));
        // 冷却期早过了就重新计数：上次那批失败已经是旧账。
        if entry.1.elapsed() >= START_FAILURE_COOLDOWN {
            entry.0 = 0;
        }
        entry.0 = entry.0.saturating_add(1);
        entry.1 = Instant::now();
        if entry.0 == START_FAILURE_LIMIT {
            tracing::warn!(room_id, "连续开录失败，暂停自动重试 5 分钟");
        }
    }

    fn clear_start_failure(&self, room_id: &str) {
        self.start_failures
            .lock()
            .expect("开录失败状态被污染")
            .remove(room_id);
    }

    /// 这个房间是否处于「连续开录失败」的冷却里。
    pub fn in_start_cooldown(&self, room_id: &str) -> bool {
        let map = self.start_failures.lock().expect("开录失败状态被污染");
        match map.get(room_id) {
            Some((attempts, at)) => {
                *attempts >= START_FAILURE_LIMIT && at.elapsed() < START_FAILURE_COOLDOWN
            }
            None => false,
        }
    }
}

/// 自动开录因滚动重建满额被暂缓时的拒绝文案：不算失败，也不写房间错误。
pub(crate) const AUTO_START_ROLLING_LIMITED: &str = "直播连接频繁中断，暂缓自动开录";

/// 正常的用户停录 / 关闭自动录制 / 滚动名额暂缓导致的拒绝：不是故障（F-63.2）。
pub(crate) fn auto_start_stopped(err: &AppError) -> bool {
    matches!(err, AppError::StartDeferred(message) if matches!(message.as_str(), "等待确认本场标题" | "等待 SOOP 录制授权"))
        || matches!(err, AppError::User(message)
        if message == "本场已手动停止录制"
            || message == "自动录制已关闭"
            || message == "自动检测已关闭"
            || message == "开录场次已变更"
            || message == "直播标题不符合自动录制规则"
            || message == AUTO_START_ROLLING_LIMITED)
}

/// 这次开录失败该不该计入连续失败（G5）。
///
/// 用户意图 / 房间已移除这类失败，重试也不会变好，每拍重试只是刷日志；
/// 鉴权、取流地址、文件写入这些才值得冷却之后再试。
fn start_failure_is_counted(err: &AppError) -> bool {
    match err {
        AppError::Db(_) | AppError::Internal(_) | AppError::StartDeferred(_) => false,
        AppError::Platform { code, .. }
            if *code == "platform_throttled"
                || crate::platform::soop::access::is_restriction(code) =>
        {
            false
        }
        AppError::User(message) => ![
            "房间已移除",
            "房间不存在",
            "应用正在退出",
            "上一场正在收尾",
            "上一场录制进程",
            "上一场录制尚未确认退出",
            "上一场交接登记",
            "直播标题不符合自动录制规则",
            "开录场次已变更",
            "等待确认本场标题",
            "该房间连续录制失败",
            "连续开录失败",
            "自动录制已关闭",
            "自动检测已关闭",
            "录制已停止",
            "本场已手动停止录制",
            AUTO_START_ROLLING_LIMITED,
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix)),
        _ => true,
    }
}

/// 一次开录的「在途」标记：无论成功、失败还是提前 return 都要摘掉（C5）。
struct StartGuard<'a> {
    notify: Option<AppHandle>,
    recorder: &'a Recorder,
    room_id: String,
    inserted: bool,
}

impl StartGuard<'_> {
    fn finish(mut self) -> Option<String> {
        self.inserted = true;
        self.recorder.clear_start_markers(&self.room_id)
    }
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if self.inserted {
            return;
        }
        // 开录失败：摘掉在途标记，没有对应会话的停录请求别留给下一次开录。
        let _ = self.recorder.clear_start_markers(&self.room_id);
        if let Some(app) = self.notify.as_ref() {
            self.recorder.broadcast_room(app, &self.room_id);
        }
    }
}

/// 退出后要不要先问平台（R1/A4/A11）。
///
/// 条件：没人叫停、活够了（秒退走另一条续录分支）。另外两种情况都值得问：
/// - 干净 EOF，且复核预算没用完（R1）；
/// - 非 0 退出，但进程活过了秒退门槛（A11：半关连接会让 ffmpeg 报错）。
fn should_probe_platform(
    stop_reason: Option<&str>,
    status_success: bool,
    early: bool,
    retries: u32,
) -> bool {
    stop_reason.is_none() && !early && (!status_success || retries < MAX_EOF_RETRIES)
}

/// SOOP 代理中断时 FFmpeg 写完收到的完整 TS 后仍可能返回 0。
/// 保留平台复核与普通断流续录，不消耗正常 EOF 次数。
fn media_exit_succeeded(platform: &str, success: bool, failure: Option<&str>) -> bool {
    success && (platform != "soop" || failure.is_none())
}

/// 秒退或只有重播内容的进程即使返回成功，也不消耗正常 EOF 的复核名额。
fn is_normal_eof(success: bool, early: bool, duplicate_only: bool) -> bool {
    success && !early && !duplicate_only
}

/// FFmpeg 的 AVERROR(ENOSPC) 在 Unix 被 8 位截断成 228（256 - 28），
/// 在 Windows 以 32 位 i32 原样返回 -28；两者都要归类为 disk_full。
fn ffmpeg_exited_with_disk_full(code: Option<i32>) -> bool {
    matches!(code, Some(228) | Some(-28))
}

/// FFmpeg 异常退出时按退出码和磁盘状态细分原因：
/// - ENOSPC（228）或 `DiskStatus::Low` 归类为 `disk_full`
/// - `DiskStatus::Missing`（掉盘/目录只读或不可访问）归类为 `disk_lost`，不能误判为空间不足
fn classify_abnormal_exit_disk(
    code: Option<i32>,
    disk_status: crate::disk::DiskStatus,
) -> Option<&'static str> {
    if ffmpeg_exited_with_disk_full(code) || disk_status == crate::disk::DiskStatus::Low {
        Some("disk_full")
    } else if disk_status == crate::disk::DiskStatus::Missing {
        Some("disk_lost")
    } else {
        None
    }
}

/// 已经有一个停录理由时，后来的请求还要不要真的生效（B6）。
///
/// 监控每拍都会对磁盘红线发一次 stop，ffmpeg 退出前不该每次都重发信号。
/// 唯一例外是用户手动停录：它可以把「磁盘红线」改成「用户停」，反之不行。
fn should_restop(existing: Option<&str>, reason: &str) -> bool {
    match existing {
        None => true,
        Some(existing) => existing != reason && reason == "stopped",
    }
}

const MEDIA_REJECTED: &str = "直播平台暂时拒绝访问，录制已中断。";
const MEDIA_REJECTED_SAVED: &str = "直播平台暂时拒绝访问，录制已中断。已保存录到的内容。";

/// 收尾状态与原因映射（清单、历史、任务中心共用同一结果）。
///
/// 只有 confirmed_end 才能得到 stream_ended；干净退出或显式 stream_ended
/// 缺少确认凭据时记为 stream_interrupted，保留 finished 与正常后处理。
/// 用户停止、退出、磁盘错误、等待超时与普通失败保持各自原因。
fn final_outcome_for_stop(
    stop_reason: Option<&str>,
    status_success: bool,
    confirmed_end: bool,
    abnormal_disk_reason: Option<&str>,
) -> (&'static str, &'static str) {
    match stop_reason {
        Some(title_review::EXCLUDED) => ("finished", title_review::EXCLUDED),
        Some("title_cancelled") => ("finished", "title_cancelled"),
        Some("stopped") => ("finished", "stopped"),
        Some("stream_ended") if confirmed_end => ("finished", "stream_ended"),
        Some("stream_ended") => ("finished", "stream_interrupted"),
        Some("app_exit") => ("aborted", "app_exit"),
        Some("disk_full") => ("aborted", "disk_full"),
        Some("disk_lost") => ("aborted", "disk_lost"),
        Some("stalled") => ("failed", "stalled"),
        Some("soop_access_changed") if abnormal_disk_reason.is_none() => {
            ("finished", "soop_access_changed")
        }
        Some("soop_access_changed") if abnormal_disk_reason == Some("disk_lost") => {
            ("aborted", "disk_lost")
        }
        Some("soop_access_changed") => ("aborted", "disk_full"),
        Some("quality_upgrade") => ("finished", "quality_upgrade"),
        Some("network_wait_timeout") => ("finished", "network_wait_timeout"),
        Some("proxy_repair_timeout") => ("finished", "proxy_repair_timeout"),
        Some("media_rejected") if abnormal_disk_reason.is_none() => ("failed", "error"),
        _ if status_success => {
            if confirmed_end {
                ("finished", "stream_ended")
            } else {
                ("finished", "stream_interrupted")
            }
        }
        _ if abnormal_disk_reason == Some("disk_full") => ("aborted", "disk_full"),
        _ => ("failed", "error"),
    }
}

/// 这算不算「平台在播、却只能以自然结束收尾」（B1）。
///
/// 只有拿到「平台确认离线」凭据的 stream_ended 才是真下播；stream_interrupted
/// 或没有凭据的 stream_ended 既不能发结束通知，也不能写静默，还要计入连续失败。
fn unconfirmed_end(final_status: &str, reason: &str, confirmed_end: bool) -> bool {
    final_status == "finished"
        && (reason == "stream_interrupted" || (reason == "stream_ended" && !confirmed_end))
}

fn same_soop_broadcast_after_recovery(
    previous: Option<&str>,
    next: Option<&str>,
    reauthorizing: bool,
) -> bool {
    match (previous, next) {
        (Some(old), Some(new)) if !old.is_empty() => old.eq_ignore_ascii_case(new),
        // If an authenticated recording had a confirmed broadcast number, an
        // unmarked replacement is never safe to append to the old file.
        (Some(old), None) if !old.is_empty() => false,
        // A missing previous marker is possible for a public stream. It still
        // needs the identity guard when the recovery path was authenticated.
        (None, None) => !reauthorizing,
        (None, Some(_)) => !reauthorizing,
        _ => false,
    }
}

/// 收尾通知类型：确认下播才发 ended；未确认中断与等待超时不弹通知。
fn final_notice_kind(
    final_status: &str,
    reason: &str,
    confirmed_end: bool,
    failed_streak: u32,
) -> Option<&'static str> {
    match (final_status, reason) {
        ("finished", "stream_ended") if confirmed_end => Some("ended"),
        ("finished", "soop_access_changed") => Some("soop_interrupted"),
        ("aborted", "disk_full") => Some("disk_full"),
        ("aborted", "disk_lost") => Some("disk_lost"),
        ("failed", _) if failed_streak == 1 || failed_streak == FAILED_STREAK_LIMIT => {
            Some("failed")
        }
        _ => None,
    }
}

/// 采集结束时的房间通知按旧会话结算一次；后台合并/转码失败不再走这里。
fn capture_notice_for(
    active: &Active,
    final_status: &str,
    reason: &str,
    confirmed_end: bool,
    failed_streak: u32,
    error: Option<&str>,
) -> Option<CaptureNotice> {
    match final_notice_kind(final_status, reason, confirmed_end, failed_streak)? {
        "ended" => active.notify_live.then_some(CaptureNotice {
            kind: "ended",
            detail: None,
        }),
        "disk_full" => active.notify_error.then_some(CaptureNotice {
            kind: "disk_full",
            detail: None,
        }),
        "disk_lost" => active.notify_error.then_some(CaptureNotice {
            kind: "disk_lost",
            detail: None,
        }),
        "soop_interrupted" if active.notify_error => Some(CaptureNotice {
            kind: "soop_interrupted",
            detail: None,
        }),
        "failed" if active.notify_error => Some(CaptureNotice {
            kind: "failed",
            detail: error.map(crate::i18n::translate),
        }),
        _ => None,
    }
}

fn emit_capture_notice(app: &AppHandle, room_id: &str, host_name: &str, notice: &CaptureNotice) {
    if notice.kind == "soop_interrupted" {
        // A shared failure can finish many recordings together. Coalesce only
        // actual interruptions, respecting each recording's error preference.
        static ROOMS: std::sync::LazyLock<Mutex<HashSet<String>>> =
            std::sync::LazyLock::new(Default::default);
        let first = {
            let mut pending = ROOMS.lock().unwrap_or_else(|e| e.into_inner());
            let first = pending.is_empty();
            pending.insert(room_id.to_owned());
            first
        };
        if first {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let rooms = std::mem::take(&mut *ROOMS.lock().unwrap_or_else(|e| e.into_inner()));
                let _ = app.emit(
                    EVENT_APP_NOTICE,
                    AppNotice {
                        kind: "soop_interrupted".into(),
                        host_name: "SOOP".into(),
                        waiting_count: Some(rooms.len() as u32),
                        ..Default::default()
                    },
                );
            });
        }
        return;
    }
    emit_notice(app, notice.kind, room_id, host_name, notice.detail.clone());
}

/// 崩溃遗留 ffmpeg 的 pid 文件：与视频同名，扩展名换成 .ffmpeg.pid。
fn pid_file(path: &Path) -> PathBuf {
    path.with_extension("ffmpeg.pid")
}

fn write_pid_file(path: &Path, pid: Option<u32>) -> std::io::Result<()> {
    use std::io::Write;
    let pid = pid.ok_or_else(|| std::io::Error::other("录制进程没有 PID"))?;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    write!(file, "{pid}")?;
    file.as_file().sync_all()?;
    file.persist(pid_file(path)).map_err(|e| e.error)?;
    Ok(())
}

fn remove_pid_file(path: &Path) {
    let _ = std::fs::remove_file(pid_file(path));
}

/// 续录回滚时恢复 `.ffmpeg.pid` 的异步入口。
///
/// `restore_pid_marker` 内部会自己拼接 `.ffmpeg.pid`，这里必须传原录像路径，
/// 不能传已经拼好的 marker 路径，否则会写出 `.ffmpeg.pid.ffmpeg.pid`。
async fn restore_respawn_pid_marker(path: PathBuf, marker: Option<Vec<u8>>) {
    let _ = tokio::task::spawn_blocking(move || {
        restore_pid_marker(&path, marker.as_deref());
    })
    .await;
}

/// 续录子进程登记失败时恢复旧 `.ffmpeg.pid`（或清掉新写入的文件），
/// 避免启动孤儿收割误判或残留已结束子进程的 PID。
fn restore_pid_marker(path: &Path, marker: Option<&[u8]>) {
    match marker {
        Some(bytes) => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if let Ok(mut staged) = tempfile::NamedTempFile::new_in(parent) {
                use std::io::Write;
                if staged.write_all(bytes).is_ok() && staged.as_file().sync_all().is_ok() {
                    let _ = staged.persist(pid_file(path));
                    return;
                }
            }
            let _ = std::fs::write(pid_file(path), bytes);
        }
        None => remove_pid_file(path),
    }
}

/// 启动时清理上次崩溃留下的 ffmpeg（A6）。
///
/// 崩溃重启后旧进程还活着：它继续往 .part 分片里写，而启动恢复流程正在
/// 把这些分片合成 mp4，结果是「合成到一半又被追加」，产物直接坏掉。
/// 必须先杀。pid 可能被系统复用，所以还要核对命令行里确实有这条录像的
/// 文件名，避免误杀用户自己的 ffmpeg。
pub fn reap_orphans(db: &Db) -> Result<HashSet<String>, AppError> {
    let mut deferred = HashSet::new();
    let mut receipts = Vec::new();
    for (id, file) in db.recording_sessions()? {
        let path = Path::new(&file);
        if !path.is_absolute() {
            deferred.extend(db.session_group_ids(&id)?);
            continue;
        }
        let marker = pid_file(path);
        let safe = match std::fs::read_to_string(&marker) {
            Ok(raw) => raw
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid > 0)
                .is_some_and(|pid| crate::orphan::stop_if_owned(pid, path)),
            Err(err) => {
                if err.kind() == std::io::ErrorKind::NotFound
                    && path.parent().is_some_and(Path::is_dir)
                {
                    crate::orphan::stop_unmarked(path)
                } else {
                    false
                }
            }
        };
        if safe {
            let _ = std::fs::remove_file(marker);
            let receipt = capture_close_evidence_path(path);
            if std::fs::symlink_metadata(&receipt).is_ok_and(|m| m.is_file() && m.len() < 64 * 1024)
            {
                receipts.push((id, file, receipt));
            }
        } else {
            tracing::warn!(session_id = %id, "录制进程尚未确认退出，延后整场恢复");
            deferred.extend(db.session_group_ids(&id)?);
        }
    }
    // 旁挂只补回冻结的结束时间。必须先独立核实进程退出，整组安全才能使用。
    for (id, file, path) in receipts {
        if deferred.contains(&id) {
            continue;
        }
        let Some(evidence) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<CaptureCloseEvidence>(&bytes).ok())
        else {
            continue;
        };
        let Some(session) = db.get_session(&id)? else {
            continue;
        };
        if evidence.version == 1
            && evidence.room_id == session.room_id
            && evidence.session_id == id
            && evidence.file_path == file
            && evidence.closed_at >= session.started_at
            && evidence.closed_at <= crate::db::now_ts()
        {
            db.mark_capture_closed(&session.room_id, &id, evidence.closed_at)?;
            remove_capture_close_evidence(&path);
        }
    }
    Ok(deferred)
}

/// 监控开录前的复查条件（R3）：房间还在、且没被暂停监控。
fn monitor_start_allowed(removed: bool, paused: bool) -> bool {
    !removed && !paused
}

#[cfg(test)]
pub(crate) fn build_command(
    path: &Path,
    url: &str,
    headers: &[(String, String)],
    media_input: Option<&crate::proxy::media::MediaInput>,
    start_number: u32,
    segment_secs: u32,
) -> tokio::process::Command {
    recording_command(
        Path::new(&ffmpeg::binary()),
        path,
        url,
        headers,
        media_input,
        start_number,
        segment_secs,
    )
}

/// 分段录制的命令行。
///
/// - segment muxer + mpegts：每 SEGMENT_SECONDS 秒落一片，进程被杀也只丢尾片
/// - segment_format_options flush_packets=1：每次封装后刷新输出，降低进程被强制结束时留下半包的风险
/// - reset_timestamps：每片时间戳从 0 开始，否则合并后音画会错位
/// - start_number：续录时接着编号，避免覆盖已有分片
fn recording_command(
    binary: &Path,
    path: &Path,
    url: &str,
    headers: &[(String, String)],
    media_input: Option<&crate::proxy::media::MediaInput>,
    start_number: u32,
    segment_secs: u32,
) -> tokio::process::Command {
    let mut command = crate::process::background_async(binary);
    // 媒体子进程不得继承外部代理环境变量；选中平台的受控下载参数由 MediaInput 提供。
    crate::proxy::media::clean_env(&mut command);
    #[cfg(windows)]
    command.arg("-stdin").stdin(std::process::Stdio::piped());
    #[cfg(not(windows))]
    command.arg("-nostdin").stdin(std::process::Stdio::null());
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning")
        .arg("-y")
        .arg("-progress")
        .arg("pipe:1");
    // 30 秒收不到任何数据就退出，交给续录逻辑重连。
    // 没有它时源「连着但不给数据」会把 ffmpeg 永久挂住（S4）。
    command.arg("-rw_timeout").arg("30000000");
    if let Some(input) = media_input {
        input.for_recording();
        // media::input_args 已带入受控输入自己的 headers，不能再重复追加 -headers。
        for arg in crate::proxy::media::input_args(input) {
            command.arg(arg);
        }
    } else if !headers.is_empty() {
        let mut raw = String::new();
        for (name, value) in headers {
            raw.push_str(name);
            raw.push_str(": ");
            raw.push_str(value);
            raw.push_str("\r\n");
        }
        command.arg("-headers").arg(raw);
    }
    let soop_hls = media_input.is_some_and(|input| input.is_soop_hls());
    // 截断 FLV 的尾部半包会被标记损坏；作为输入选项丢弃它，避免 `-c copy`
    // 把半包原样写进 TS 形成坏音频帧。不改变上游错误处理或解码错误检查。
    command
        .arg("-fflags")
        .arg("+discardcorrupt")
        .arg("-i")
        .arg(url)
        // segment cannot infer streams from our private extension. Either stream
        // is optional so audio-only and silent video broadcasts still record.
        .args(["-map", "0:V:0?", "-map", "0:a:0?"])
        .arg("-c")
        .arg("copy")
        .arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(segment_secs.to_string())
        .arg("-segment_format")
        .arg("mpegts")
        .arg("-segment_format_options")
        .arg(if soop_hls {
            "flush_packets=1:pes_payload_size=0"
        } else {
            "flush_packets=1"
        })
        // 保留同一进程内的原始片间时差，合并时无需用最长轨估算边界。
        .arg("-reset_timestamps")
        .arg(if soop_hls { "0" } else { "1" });
    if start_number > 0 {
        command
            .arg("-segment_start_number")
            .arg(start_number.to_string());
    }
    command
        .arg(segment::parts_pattern(path))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

/// 每路 ffmpeg 保留最近这么多行 stderr，异常收尾时一次性打进 WARN。
const STDERR_TAIL_LINES: usize = 40;

/// 把 ffmpeg 的 stderr 读空，同时留一圈尾部。
///
/// 不读会死锁：管道缓冲区（约 64KB）写满后 ffmpeg 就卡在写日志上，
/// 表现是「录到一半没声音也没退出」。逐行进 debug（默认过滤掉），
/// 但非 0 退出 / 假死时把尾部提成 WARN，否则用户只能看到一句「异常退出」。
fn drain_stderr(child: &mut Child) -> Arc<Mutex<VecDeque<String>>> {
    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let Some(stderr) = child.stderr.take() else {
        return tail;
    };
    let sink = tail.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let redacted = crate::logging::redact_url_secrets(line);
            tracing::debug!(target: "ffmpeg", line = %redacted, "录制 ffmpeg");
            if let Ok(mut tail) = sink.lock() {
                tail.push_back(stderr_excerpt(&redacted));
                while tail.len() > STDERR_TAIL_LINES {
                    tail.pop_front();
                }
            }
        }
    });
    tail
}

fn stderr_excerpt(line: &str) -> String {
    let mut chars = line.chars();
    let mut text: String = chars.by_ref().take(400).collect();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}

/// 仅识别 FFmpeg 明确的 HTTP 错误行。受控下载必须看真实上游，不能把本机 403 当成源站拒绝。
fn direct_http_rejection(line: &str) -> Option<u16> {
    let tail = line
        .split_once("HTTP error ")
        .or_else(|| line.split_once("Server returned "))?
        .1;
    let status = tail.split_whitespace().next()?.parse::<u16>().ok()?;
    matches!(status, 401 | 403 | 412 | 429).then_some(status)
}

fn note_recording_denial(
    broker: &StreamBroker,
    room_id: &str,
    input: &crate::proxy::media::MediaInput,
    stderr_tail: &StderrTail,
) -> bool {
    let denial = if input.diagnostic_route().0 == "controlled" {
        input.huya_rejection()
    } else {
        stderr_tail
            .lock()
            .ok()
            .and_then(|lines| lines.iter().rev().find_map(|l| direct_http_rejection(l)))
            .map(|s| (s, 30))
    };
    if let Some((status, delay)) = denial {
        broker.note_recording_rejection(room_id, status, delay);
        true
    } else {
        false
    }
}

fn tail_text(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let Ok(tail) = tail.lock() else {
        return String::new();
    };
    let joined =
        crate::logging::redact_url_secrets(&tail.iter().cloned().collect::<Vec<_>>().join("\n"));
    let chars: Vec<char> = joined.chars().collect();
    if chars.len() <= 8000 {
        joined
    } else {
        chars[chars.len() - 8000..].iter().collect()
    }
}

type ClipTracks = Vec<Option<(String, i64)>>;

/// Always start from the same complete bytes, even when a previous attempt
/// already replaced the first clip's JSONL or stopped halfway through slicing.
fn slice_recording_tracks(manifest: &SplitManifest) -> Result<ClipTracks, AppError> {
    let writer_start = manifest
        .writer_started_ms
        .ok_or_else(|| AppError::Internal("分段弹幕缺少起点".into()))?;
    let master = Path::new(&manifest.source).with_extension("jsonl");
    let original = master.with_extension("split-src");
    if !original.try_exists()? {
        crate::post::publish_copy(std::fs::File::open(&master)?, &original)?;
    }
    let start_ms = manifest.clips[0].started_at * 1000;
    let last_index = manifest.clips.len().saturating_sub(1);
    let mut tracks = Vec::with_capacity(manifest.clips.len());
    for (index, clip) in manifest.clips.iter().enumerate() {
        let (start, end) = manifest
            .danmaku_windows
            .get(index)
            .map(|(a, b)| (start_ms + *a, start_ms + *b))
            .unwrap_or((clip.started_at * 1000, clip.ended_at * 1000));
        // The recording reserved this stem, including its sidecars, before FFmpeg
        // started. A derived video's name may have changed during postprocessing.
        let track = Path::new(&clip.output).with_extension("jsonl");
        // 尾段取消硬上界：断流续录引入空窗后，容器累计时长会短于墙钟时间，
        // 设硬上界会把最后一段末尾的弹幕裁掉。
        let end_offset = (index < last_index).then(|| (end - writer_start).max(0));
        let count = crate::postprocess::slice_danmaku(
            &original,
            &track,
            (start - writer_start).max(0),
            end_offset,
        )?;
        tracks.push((count > 0).then(|| (track.to_string_lossy().into_owned(), count as i64)));
    }
    Ok(tracks)
}

/// 片段弹幕轨路径：与片段输出同目录同名换 `.jsonl`。
fn clip_track_path(clip: &ManifestClip) -> PathBuf {
    Path::new(&clip.output).with_extension("jsonl")
}

/// 首段弹幕轨落盘前的暂存名：覆盖母带前先把首段轨完整写好。
fn gap_clip0_stage_path(master: &Path) -> PathBuf {
    master.with_extension("clip0.tmp")
}

/// 统计弹幕轨里带整数 `t` 的记录数；与 `slice_danmaku` 的计数口径一致。
fn count_track_lines(path: &Path) -> std::io::Result<i64> {
    use std::io::BufRead;
    let mut count = 0i64;
    for line in std::io::BufReader::new(std::fs::File::open(path)?).split(b'\n') {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line?) else {
            continue;
        };
        if value.get("t").and_then(serde_json::Value::as_i64).is_some() {
            count += 1;
        }
    }
    Ok(count)
}

/// 断点录像的弹幕轨：先原子校正原件（幂等），再按有效媒体窗口切出各片段。
///
/// 时间轴模块自己保留原件备份；未切片的完整母带一直保留到后续片段轨写好并落下
/// `tracks_ready` 标记，之后才用暂存文件原子替换成首段轨，因此任何一步崩溃或
/// 失败都能原样重试，重复恢复也不会二次平移弹幕时间。
fn slice_gap_tracks(
    manifest: &mut SplitManifest,
    file: &Path,
    timeline: Option<&timeline::Timeline>,
) -> Result<ClipTracks, AppError> {
    let receipt = manifest
        .timeline
        .clone()
        .ok_or_else(|| AppError::Internal("缺少断点时间轴回执".into()))?;
    let mut windows = if manifest.danmaku_windows.len() == manifest.clips.len() {
        manifest.danmaku_windows.clone()
    } else if receipt.clip_windows.len() == manifest.clips.len() {
        receipt.clip_windows.clone()
    } else {
        return Err(AppError::Internal(
            "断点时间轴缺少片段窗口，弹幕待校准".into(),
        ));
    };
    let master = Path::new(&manifest.source).with_extension("jsonl");
    let stage = gap_clip0_stage_path(&master);
    let mut tracks: ClipTracks = vec![None; manifest.clips.len()];
    if receipt.tracks_ready {
        // 后续片段已切好；若首段暂存还在（崩溃在替换母带前），先完成原子替换。
        if stage.try_exists()? && master.try_exists()? {
            std::fs::rename(&stage, &master)?;
        }
        if master.try_exists()? && std::fs::metadata(&master).is_ok_and(|meta| meta.len() == 0) {
            let _ = std::fs::remove_file(&master);
        }
        for (index, clip) in manifest.clips.iter().enumerate() {
            let track = clip_track_path(clip);
            if !track.try_exists()? {
                continue;
            }
            let count = count_track_lines(&track)?;
            tracks[index] = (count > 0).then(|| (track.to_string_lossy().into_owned(), count));
        }
        return Ok(tracks);
    }
    if !master.try_exists()? {
        // 录制期间没有任何弹幕：无需校正，登记完成后由清理步骤回收时间轴旁挂。
        return Ok(tracks);
    }
    let loaded;
    let timeline = match timeline {
        Some(timeline) => timeline,
        None => {
            loaded = timeline::Timeline::load(Path::new(&manifest.source))
                .map_err(|err| AppError::Internal(format!("时间轴不可用，弹幕待校准：{err}")))?;
            loaded
                .as_ref()
                .filter(|timeline| timeline.has_mapping())
                .ok_or_else(|| AppError::Internal("缺少断点时间轴，弹幕待校准".into()))?
        }
    };
    // 旁挂曾损坏时清单里的窗口可能只是待确认占位（0）；时间轴可读后按真实有效时长补全单片窗口。
    if manifest.clips.len() == 1
        && windows.iter().all(|(start, end)| end <= start)
        && timeline.duration_ms() > 0
    {
        windows = vec![(0, timeline.duration_ms())];
        manifest.danmaku_windows = windows.clone();
        if let Some(state) = manifest.timeline.as_mut() {
            state.duration_ms = timeline.duration_ms();
            state.clip_windows = windows.clone();
        }
    }
    // 校正只作用于母带；重复调用会按原件备份与校正记录识别已校正的输入，不再平移。
    let calibrated_count = timeline
        .calibrate(&master)
        .map_err(|err| AppError::Internal(format!("弹幕时间校正失败，待校准：{err}")))?;
    if !receipt.danmaku_calibrated {
        if let Some(state) = manifest.timeline.as_mut() {
            state.danmaku_calibrated = true;
        }
        write_manifest(file, manifest).map_err(AppError::Internal)?;
    }
    if manifest.clips.len() == 1 {
        let track = clip_track_path(&manifest.clips[0]);
        if calibrated_count == 0 {
            // 校正后没有任何有效区间内的弹幕：不留 0 字节 JSONL，原件备份仍保留到清理。
            let _ = std::fs::remove_file(&track);
        }
        tracks[0] = (calibrated_count > 0).then(|| {
            (
                track.to_string_lossy().into_owned(),
                calibrated_count as i64,
            )
        });
        return Ok(tracks);
    }
    // 先切后续片段：此时母带仍是完整的有效时间轨，中途失败不会损坏可重试的输入。
    for index in (1..manifest.clips.len()).rev() {
        let (start, end) = windows[index];
        let track = clip_track_path(&manifest.clips[index]);
        let count =
            crate::postprocess::slice_danmaku(&master, &track, start.max(0), Some(end.max(start)))?;
        tracks[index] = (count > 0).then(|| (track.to_string_lossy().into_owned(), count as i64));
    }
    // 首段轨先写暂存文件（零条也留空占位，便于区分「未替换」与「替换后为空」）。
    let (start, end) = windows[0];
    let first_count =
        crate::postprocess::slice_danmaku(&master, &stage, start.max(0), Some(end.max(start)))?;
    if first_count == 0 && !stage.try_exists()? {
        std::fs::write(&stage, b"")?;
    }
    if let Some(state) = manifest.timeline.as_mut() {
        state.tracks_ready = true;
    }
    write_manifest(file, manifest).map_err(AppError::Internal)?;
    if stage.try_exists()? {
        std::fs::rename(&stage, &master)?;
    }
    if master.try_exists()? && std::fs::metadata(&master).is_ok_and(|meta| meta.len() == 0) {
        let _ = std::fs::remove_file(&master);
    }
    tracks[0] = (first_count > 0).then(|| {
        (
            Path::new(&manifest.clips[0].output)
                .with_extension("jsonl")
                .to_string_lossy()
                .into_owned(),
            first_count as i64,
        )
    });
    Ok(tracks)
}

fn complete_split_manifest(
    db: &Db,
    file: &Path,
    manifest: &mut SplitManifest,
) -> Result<(), AppError> {
    if !internal_finalize::manifest_version_supported(manifest)
        || !internal_finalize::manifest_internal_consistent(manifest)
    {
        return Err(AppError::User(
            "收尾清单版本不受支持，已保留原件与清单".into(),
        ));
    }
    let source = Path::new(&manifest.source);
    if !manifest.completed {
        if chat_tracks::exists(source) {
            for clip in &manifest.clips {
                let base = Path::new(&clip.output);
                if !base.with_extension("chat.map.json").is_file() {
                    return Err(AppError::User("弹幕时间依据待恢复".into()));
                }
                crate::chat_archive::register(db, &clip.id, base)?;
            }
        }
        manifest.completed = true;
        write_manifest(file, manifest).map_err(AppError::Internal)?;
    }
    // 收尾或崩溃恢复均用最终清单绑定旧会话的末段。后续文件片号可能已经顺延。
    if let Some(last) = manifest
        .clips
        .last()
        .filter(|_| manifest.reason == "quality_upgrade")
    {
        if db.bind_tail(&manifest.session_id, &last.id).is_err() {
            tracing::warn!("未能核对续录末段，跳过去重");
        }
    }
    cleanup_split_track(manifest)?;
    chat_tracks::cleanup(source, &manifest.session_id)?;
    db.set_split_manifest(&manifest.session_id, None)?;
    std::fs::remove_file(file)?;
    Ok(())
}

/// 已消费清单中的片段必须全部在组内，不能用部分成功的数据库行替代缺失片段。
async fn reconcile_recovered_finalize_manifest(
    db: &Db,
    manifest: &SplitManifest,
) -> Result<usize, AppError> {
    if manifest.clips.is_empty()
        || !settled_or_recoverable(&manifest.status, Some(&manifest.reason))
    {
        return Ok(0);
    }
    let mut ids = HashSet::new();
    for clip in &manifest.clips {
        // 重建或旧版清单可能没有后处理字段，但显式失败不能被数据库完成态掩盖。
        if !ids.insert(clip.id.as_str())
            || clip
                .post_state
                .as_deref()
                .is_some_and(|state| state != crate::post::STATE_DONE)
            || clip.post_error.is_some()
        {
            return Ok(0);
        }
    }
    converge_recovered_finalize_group(db, &manifest.session_id, ids).await
}

fn settled_or_recoverable(status: &str, reason: Option<&str>) -> bool {
    matches!(
        (status, reason),
        ("finished", _) | ("aborted", Some("app_exit")) | ("failed", Some("finalize_failed"))
    )
}

/// 清单已经消费的旧记录，以及刚完成最后一段后处理或补登记的场次。
pub(crate) async fn reconcile_recovered_finalize(
    db: &Db,
    session_id: &str,
) -> Result<usize, AppError> {
    converge_recovered_finalize_group(db, session_id, HashSet::new()).await
}

/// 清单消费、旧版存量与后处理重试共用一套证据。画质升档前后可以是不同清单，
/// 所以既要核验整组，也要保留已成功成员的原始结果。
async fn converge_recovered_finalize_group(
    db: &Db,
    session_id: &str,
    mut required: HashSet<&str>,
) -> Result<usize, AppError> {
    let Some(session) = db.get_session(session_id)? else {
        return Ok(0);
    };
    let group = session.group_id.as_deref().unwrap_or(session_id);
    let members = db.group_sessions(group)?;
    if !members.iter().any(|row| row.id == session_id)
        || !members
            .iter()
            .any(|row| row.status == "failed" && row.reason.as_deref() == Some("finalize_failed"))
    {
        return Ok(0);
    }
    for member in &members {
        if !settled_or_recoverable(&member.status, member.reason.as_deref())
            || member.post_state != crate::post::STATE_DONE
            || member.post_error.is_some()
            || member.file_size <= 0
        {
            return Ok(0);
        }
        required.remove(member.id.as_str());
        let Some(path) = member
            .file_path
            .as_deref()
            .filter(|p| Path::new(p).is_absolute())
        else {
            return Ok(0);
        };
        if !tokio::fs::metadata(path)
            .await
            .is_ok_and(|meta| meta.is_file() && meta.len() == member.file_size as u64)
        {
            return Ok(0);
        }
    }
    if !required.is_empty() {
        return Ok(0);
    }
    let updated = db.converge_recovered_finalize_sessions(&members)?;
    if updated > 0 {
        tracing::info!(session = %session_id, clips = updated, "已修正恢复成功的收尾失败场次状态");
        // 只对本次真正转为 finished 的片段使用开录快照。与正常收尾共用不覆盖发布，
        // 既不对失败/待校准片段提前导出，也不在下次启动补回用户主动删除的字幕。
        let mut targets = Vec::new();
        for member in members {
            if member.status != "failed" || member.danmaku_count <= 0 {
                continue;
            }
            let Some(track) = member
                .danmaku_path
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            else {
                continue;
            };
            match db.session_auto_ass(&member.id) {
                Ok(true) => targets.push((track, member.danmaku_count)),
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(%err, session = %member.id, "读取开录时的字幕导出设置失败")
                }
            }
        }
        if !targets.is_empty() {
            let _ =
                tokio::task::spawn_blocking(move || Recorder::auto_export_ass_files(targets)).await;
        }
    }
    Ok(updated)
}

fn cleanup_split_track(manifest: &SplitManifest) -> std::io::Result<()> {
    let master = Path::new(&manifest.source).with_extension("jsonl");
    let remove_if_present = |path: &Path| match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    if manifest.timeline.is_some() {
        // 登记成功后才回收时间轴旁挂、校正原件备份与首段暂存；失败时它们必须保留。
        timeline::Timeline::cleanup(Path::new(&manifest.source), Some(master.as_path()));
        remove_if_present(&gap_clip0_stage_path(&master))?;
        return remove_if_present(&master.with_extension("split-src"));
    }
    timeline::Timeline::cleanup(Path::new(&manifest.source), None);
    if manifest.writer_started_ms.is_none() || manifest.clips.len() < 2 {
        return Ok(());
    }
    if Path::new(&manifest.clips[0].output).with_extension("jsonl") != master {
        remove_if_present(&master)?;
    }
    if !master.try_exists()? {
        remove_if_present(&crate::postprocess::danmaku_profile_path(&master))?;
    }
    remove_if_present(&master.with_extension("split-src"))
}

async fn recover_split_tracks(
    db: &Db,
    receipt: &mut SplitManifest,
    file: &Path,
    auto_ass: bool,
    timeline: Option<&timeline::Timeline>,
) -> Result<(), AppError> {
    let paths: Vec<_> = receipt
        .clips
        .iter()
        .map(|clip| {
            clip.final_path
                .as_deref()
                .map(PathBuf::from)
                .ok_or_else(|| AppError::Internal("缺少已完成片段".into()))
        })
        .collect::<Result<_, _>>()?;
    let tracks =
        if chat_tracks::recover_input(Path::new(&receipt.source), &receipt.session_id, timeline)? {
            let mut durations = Vec::new();
            for path in &paths {
                durations.push(
                    crate::post::media_duration_ms(path)
                        .await
                        .map(|n| n as i64)
                        .filter(|&n| n > 0),
                );
            }
            let receipt = receipt.clone();
            let timeline = timeline.cloned();
            tokio::task::spawn_blocking(move || {
                chat_tracks::build(&receipt, timeline.as_ref(), &durations)
            })
            .await
            .map_err(|e| AppError::Internal(e.to_string()))??
        } else if receipt.timeline.is_some() {
            // 断点录像：弹幕已有独立的有效时间校正与切片生命周期。
            slice_gap_tracks(receipt, file, timeline)?
        } else if receipt.writer_started_ms.is_some() {
            if receipt.danmaku_windows.is_empty() {
                let mut durations = Vec::with_capacity(paths.len());
                for path in &paths {
                    durations.push(
                        crate::post::media_duration_ms(path)
                            .await
                            .map(|n| n as i64)
                            .filter(|n| *n > 0),
                    );
                }
                receipt.danmaku_windows = clip_windows(&durations).unwrap_or_default();
                write_manifest(file, receipt).map_err(AppError::Internal)?;
            }
            slice_recording_tracks(receipt)?
        } else {
            if receipt.version >= 3 {
                return Ok(());
            }
            // Earlier receipts can contain completed clip-local tracks not yet registered in the DB.
            let mut tracks = Vec::with_capacity(paths.len());
            for (clip, output) in receipt.clips.iter().zip(&paths) {
                let path = db
                    .get_session(&clip.id)?
                    .and_then(|s| s.danmaku_path)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| output.with_extension("jsonl"));
                let count = if path.try_exists()? {
                    crate::postprocess::recovered_chat_count(&path)?
                } else {
                    0
                };
                tracks.push((count > 0).then(|| (path.to_string_lossy().into_owned(), count)));
            }
            tracks
        };
    for (clip, track) in receipt.clips.iter().zip(&tracks) {
        let (path, count) = track
            .as_ref()
            .map_or((None, 0), |(p, n)| (Some(p.as_str()), *n));
        db.set_clip_track(&clip.id, path, count)?;
        if auto_ass && receipt.status == "finished" {
            if let Some(track) = path {
                crate::postprocess::recover_danmaku_ass(Path::new(track), count)?;
            }
        }
    }
    Ok(())
}

/// 分割收尾清单：写完一段就落一次盘，崩溃后据此续做，不会把首片段覆盖掉。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SplitManifest {
    /// Nonempty writer track start. Its complete bytes survive until the receipt is consumed.
    #[serde(default)]
    writer_started_ms: Option<i64>,
    #[serde(default)]
    danmaku_windows: Vec<(i64, i64)>,
    version: u8,
    session_id: String,
    room_id: String,
    source: String,
    status: String,
    reason: String,
    error: Option<String>,
    quality: Option<String>,
    /// 本场各时段的实际画质；旧清单没有该字段时为空
    #[serde(default)]
    quality_history: Vec<QualitySegment>,
    line: Option<String>,
    /// 开录时快照的后处理配置；v1 清单没有这个字段，反序列化时用 source 模式兜底。
    #[serde(default)]
    post: crate::post::PostConfig,
    clips: Vec<ManifestClip>,
    /// 已完成渲染的片段数（前 rendered 个的 path 已可播放）。
    rendered: usize,
    completed: bool,
    /// 仅实际出现断点时填写；无缺口的普通录制保持 None，清单格式与旧版一致。
    #[serde(default)]
    timeline: Option<ManifestTimeline>,
    /// 同场重建重叠/纯重复的裁剪回执；旧版本没有该字段，无裁剪录制保持 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    splicing: Option<splicing::ManifestSplicing>,
    /// 重建原片方案时用于重新计算分割边界；旧清单没有该字段时按已有片段范围恢复。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split_plan: Option<ManifestSplitPlan>,
    /// 实时未确定的续录接缝在封口复核后仍需提示可能重复；恢复成功后补发同一提示。
    #[serde(default, skip_serializing_if = "is_false")]
    suspected_overlap: bool,
    /// 304 续录/交接侧保留原因分类统计；旧清单没有该字段时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained: Option<crate::db::RetainedCounts>,
    /// 裁剪失败切回原片时间轴的可选回退标记；旧清单缺字段按普通录像读取。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback: Option<ManifestFallback>,
    /// 291 片内检查与修复汇总；旧清单没有该字段，v6 清单在涉及 291 时写入。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    internal_summary: Option<internal_finalize::InternalRepairSummary>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// 清单里持久化的分割策略快照，供回退原片时按原策略重算片段与弹幕窗口。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ManifestSplitPlan {
    #[serde(default)]
    soop: bool,
    #[serde(default)]
    on_title: bool,
    #[serde(default)]
    max_duration_ms: Option<u64>,
    #[serde(default)]
    max_size: Option<u64>,
    #[serde(default)]
    segment_secs: u32,
    #[serde(default)]
    title_changes: Vec<i64>,
    #[serde(default)]
    started_at: i64,
}

impl ManifestSplitPlan {
    fn snapshot(split: &SplitPolicy, title_changes: &[i64], started_at: i64) -> Self {
        Self {
            soop: split.soop,
            on_title: split.on_title,
            max_duration_ms: split
                .max_duration
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as u64),
            max_size: split.max_size,
            segment_secs: split.segment_secs,
            title_changes: title_changes.to_vec(),
            started_at,
        }
    }

    fn policy(&self) -> SplitPolicy {
        SplitPolicy {
            soop: self.soop,
            on_title: self.on_title,
            max_duration: self.max_duration_ms.map(Duration::from_millis),
            max_size: self.max_size,
            segment_secs: self.segment_secs.max(1),
        }
    }
}

/// 原片回退的持久状态：`pending` 表示清单已切到原片计划、时间轴尚待替换；
/// `applied` 表示时间轴已一致落盘。清单保留到登记完成后才整体清理。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ManifestFallback {
    #[serde(default = "fallback_version")]
    version: u32,
    #[serde(default)]
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_splicing: Option<splicing::ManifestSplicing>,
    #[serde(default)]
    raw_timeline_sha256: String,
    #[serde(default)]
    raw_has_sidecar: bool,
}

fn fallback_version() -> u32 {
    1
}

const FALLBACK_STATE_PENDING: &str = "pending";
const FALLBACK_STATE_APPLIED: &str = "applied";

/// 带缺口录像的时间轴回执：封口后随清单保留，恢复时据此校正弹幕与估算时长。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ManifestTimeline {
    /// 整场有效媒体总时长（毫秒），只累计实际写入的区间。
    #[serde(default)]
    duration_ms: i64,
    /// 每个片段在有效媒体时间轴上的窗口 `[start_ms, end_ms)`。
    #[serde(default)]
    clip_windows: Vec<(i64, i64)>,
    /// 弹幕原件已按有效时间校正一次；重复恢复不会二次平移。
    #[serde(default)]
    danmaku_calibrated: bool,
    /// 后续片段的弹幕轨已经切好；恢复时只需完成首段覆盖与登记。
    #[serde(default)]
    tracks_ready: bool,
    /// 时长来自 ffprobe 实测；false 表示按有效区间估算、等待重试确认。
    #[serde(default)]
    duration_measured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestClip {
    id: String,
    /// 计划输出路径；恢复时按它重跑合并。
    output: String,
    /// 源封装母带的实际路径（合并失败会降级成 .ts，与 output 不同）。
    path: String,
    /// 后处理产物的最终路径；后处理失败时与 path 相同。
    #[serde(default)]
    final_path: Option<String>,
    /// 后处理结果状态；旧清单没有该字段时按 done 处理。
    #[serde(default)]
    post_state: Option<String>,
    /// 后处理失败原因，恢复后写入数据库。
    #[serde(default)]
    post_error: Option<String>,
    start: u32,
    end: Option<u32>,
    reason: Option<String>,
    started_at: i64,
    ended_at: i64,
}

struct RawFallbackPlan {
    manifest: SplitManifest,
    timeline: timeline::Timeline,
    plans: Vec<ClipPlan>,
    stale_outputs: Vec<PathBuf>,
}

fn rebuild_fallback_clips(
    source: &Path,
    session_id: &str,
    old_clips: &[ManifestClip],
    plans: &[ClipPlan],
) -> Result<(Vec<ManifestClip>, Vec<PathBuf>), String> {
    let mut clips = Vec::with_capacity(plans.len());
    let mut stale_outputs = Vec::new();
    for (index, plan) in plans.iter().enumerate() {
        let (id, output) = if index == 0 {
            let id = old_clips
                .first()
                .map(|clip| clip.id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| session_id.to_string());
            (id, source.to_path_buf())
        } else {
            let reusable = old_clips.get(index).filter(|clip| {
                if clip.id.is_empty() || clip.output == source.display().to_string() {
                    return false;
                }
                match std::fs::symlink_metadata(&clip.output) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                    Ok(meta) => meta.is_file() && meta.len() == 0,
                    Err(_) => false,
                }
            });
            if let Some(previous) = reusable {
                (previous.id.clone(), PathBuf::from(&previous.output))
            } else {
                let path = clip_output_path(source, index).map_err(|err| err.to_string())?;
                (uuid::Uuid::new_v4().to_string(), path)
            }
        };
        clips.push(ManifestClip {
            id,
            output: output.display().to_string(),
            path: output.display().to_string(),
            final_path: None,
            post_state: None,
            post_error: None,
            start: plan.start,
            end: plan.end,
            reason: plan.reason.clone(),
            started_at: plan.started_at,
            ended_at: plan.ended_at,
        });
    }
    for stale in old_clips.iter().skip(plans.len()) {
        if stale.output == source.display().to_string() {
            continue;
        }
        let path = Path::new(&stale.output);
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
        {
            stale_outputs.push(path.to_path_buf());
        }
    }
    Ok((clips, stale_outputs))
}

fn build_raw_fallback_manifest(
    manifest: &SplitManifest,
    source: &Path,
    plans: &[ClipPlan],
    timeline: &timeline::Timeline,
    previous_splicing: splicing::ManifestSplicing,
    state: &str,
) -> Result<(SplitManifest, Vec<PathBuf>), String> {
    let (clips, stale_outputs) =
        rebuild_fallback_clips(source, &manifest.session_id, &manifest.clips, plans)?;
    let total = timeline.duration_ms().max(0);
    let windows = (timeline.has_mapping() && total > 0)
        .then(|| plan_media_windows(plans))
        .flatten()
        .filter(|_| total > 0);
    let (version, timeline_receipt, danmaku_windows) = match windows {
        Some(windows) => (
            4u8,
            Some(ManifestTimeline {
                duration_ms: total,
                clip_windows: windows.clone(),
                danmaku_calibrated: false,
                tracks_ready: false,
                duration_measured: false,
            }),
            windows,
        ),
        None => (3u8, None, Vec::new()),
    };
    let mut next = manifest.clone();
    next.version = if manifest.version >= 6 || manifest.internal_summary.is_some() {
        6
    } else {
        version
    };
    next.clips = clips;
    next.rendered = 0;
    next.completed = false;
    next.splicing = None;
    next.timeline = timeline_receipt;
    next.danmaku_windows = danmaku_windows;
    let fallback_unclassified = previous_splicing
        .cuts
        .len()
        .saturating_add(previous_splicing.duplicate_parts.len());
    // 仅在清单已显式携带 304 分类计数时追加未分类差额；
    // 旧清单保持 retained=None，由 legacy_overlap_warning/NOTICE_FALLBACK_SUCCESS 单独告警，避免重复或改变旧契约。
    if fallback_unclassified > 0 {
        if let Some(retained) = next.retained.as_mut() {
            let mut updated = retained.normalized();
            updated.add_unclassified(fallback_unclassified);
            *retained = updated;
        }
    }
    next.fallback = Some(ManifestFallback {
        version: fallback_version(),
        state: state.to_string(),
        previous_splicing: Some(previous_splicing),
        raw_timeline_sha256: timeline.mapping_sha256(),
        raw_has_sidecar: timeline.has_gap(),
    });
    Ok((next, stale_outputs))
}

fn apply_fallback_timeline_and_manifest(
    source: &Path,
    file: &Path,
    manifest: &mut SplitManifest,
    raw_timeline: &timeline::Timeline,
) -> Result<(), String> {
    raw_timeline
        .save_snapshot(source)
        .map_err(|err| format!("写入原片时间轴失败：{err}"))?;
    if let Some(fallback) = manifest.fallback.as_mut() {
        fallback.state = FALLBACK_STATE_APPLIED.to_string();
    }
    if let Err(err) = write_manifest(file, manifest) {
        if let Some(fallback) = manifest.fallback.as_mut() {
            fallback.state = FALLBACK_STATE_PENDING.to_string();
        }
        return Err(err);
    }
    Ok(())
}

fn timed_part_ends(metas: &[(u32, u64, i64)], timeline: &timeline::Timeline) -> Vec<i64> {
    let total = timeline.duration_ms().max(0);
    let mut part_ends = Vec::with_capacity(metas.len());
    let mut prev = 0i64;
    for (pos, meta) in metas.iter().enumerate() {
        let end = if pos + 1 == metas.len() {
            total
        } else {
            let next = metas[pos + 1].0;
            timeline
                .cuts()
                .iter()
                .find(|cut| cut.new_part == next)
                .and_then(|cut| {
                    timeline
                        .runs()
                        .iter()
                        .find(|run| run.first_part == next)
                        .map(|run| run.media_start_ms.saturating_sub(cut.overlap_ms))
                })
                .or_else(|| timeline_media_clamped(timeline, meta.2.saturating_mul(1000)))
                .unwrap_or(prev)
                .clamp(prev, total)
        };
        let end = end.max(prev);
        part_ends.push(end);
        prev = end;
    }
    part_ends
}

/// 旧清单没有保存分割策略快照时，按已有片段的分片边界在原片时间轴上重建计划。
fn legacy_raw_fallback_plans(
    source: &Path,
    manifest: &SplitManifest,
    timeline: &timeline::Timeline,
    now: i64,
) -> Vec<ClipPlan> {
    let metas = scan_part_metas(source);
    let started = manifest
        .clips
        .first()
        .map(|clip| clip.started_at)
        .unwrap_or(0);
    if metas.is_empty() || manifest.clips.len() <= 1 {
        let reason = manifest.clips.first().and_then(|clip| clip.reason.clone());
        let ended = manifest
            .clips
            .last()
            .map(|clip| clip.ended_at)
            .unwrap_or(now);
        let total = timeline.duration_ms().max(0);
        let media = (timeline.has_mapping() && total > 0).then_some((0, total));
        return vec![ClipPlan {
            start: metas.first().map_or(0, |meta| meta.0),
            end: None,
            reason,
            started_at: started,
            ended_at: ended,
            media,
        }];
    }
    let indexed_metas = timeline.has_mapping() && timeline.duration_ms() > 0;
    let part_ends = if indexed_metas {
        timed_part_ends(&metas, timeline)
    } else {
        Vec::new()
    };
    let total = timeline.duration_ms().max(0);
    let mut plans = Vec::with_capacity(manifest.clips.len());
    let mut prev_start = metas[0].0;
    for (index, old) in manifest.clips.iter().enumerate() {
        let start = if index == 0 {
            prev_start
        } else {
            old.start.max(prev_start)
        };
        let end = if index + 1 == manifest.clips.len() {
            None
        } else {
            Some(manifest.clips[index + 1].start.max(start.saturating_add(1)))
        };
        let media = if indexed_metas {
            let start_pos = metas
                .iter()
                .position(|meta| meta.0 >= start)
                .unwrap_or(metas.len());
            let end_pos = end
                .map(|end| {
                    metas
                        .iter()
                        .position(|meta| meta.0 >= end)
                        .unwrap_or(metas.len())
                })
                .unwrap_or(metas.len());
            let media_start = if start_pos == 0 {
                0
            } else {
                part_ends
                    .get(start_pos.saturating_sub(1))
                    .copied()
                    .unwrap_or(total)
            };
            let media_end = if end_pos >= metas.len() {
                total
            } else if end_pos == 0 {
                0
            } else {
                part_ends
                    .get(end_pos.saturating_sub(1))
                    .copied()
                    .unwrap_or(total)
            };
            Some((
                media_start.min(total),
                media_end.max(media_start).min(total),
            ))
        } else {
            None
        };
        let started_at = media
            .map(|(start_ms, _)| timeline_wall_secs(timeline, start_ms, old.started_at))
            .unwrap_or(old.started_at);
        let ended_at = media
            .map(|(_, end_ms)| timeline_wall_secs(timeline, end_ms, old.ended_at))
            .unwrap_or(old.ended_at);
        plans.push(ClipPlan {
            start,
            end,
            reason: old.reason.clone(),
            started_at,
            ended_at,
            media,
        });
        prev_start = start;
    }
    plans
}

fn fallback_raw_plans(
    source: &Path,
    manifest: &SplitManifest,
    timeline: &timeline::Timeline,
    now: i64,
) -> Vec<ClipPlan> {
    if let Some(plan) = manifest.split_plan.as_ref() {
        let started_at = if plan.started_at > 0 {
            plan.started_at
        } else {
            manifest
                .clips
                .first()
                .map(|clip| clip.started_at)
                .unwrap_or(0)
        };
        return clip_plans_for(
            source,
            started_at,
            &plan.policy(),
            &plan.title_changes,
            now,
            Some(timeline),
            None,
        );
    }
    legacy_raw_fallback_plans(source, manifest, timeline, now)
}

async fn prepare_raw_fallback_from_manifest(
    manifest: &SplitManifest,
    source: &Path,
    timeline: &timeline::Timeline,
    now: i64,
) -> Result<RawFallbackPlan, String> {
    let receipt = manifest
        .splicing
        .as_ref()
        .ok_or_else(|| "缺少裁剪回执，不能回退原片".to_string())?;
    splicing::verify_manifest(source, &manifest.session_id, timeline, receipt, true).await?;
    let mut raw_timeline = timeline
        .raw_restored()
        .ok_or_else(|| "无法还原原片时间轴".to_string())?;
    raw_timeline.set_internal_hits(Vec::new());
    let plans = fallback_raw_plans(source, manifest, &raw_timeline, now);
    let (mut next, stale_outputs) = build_raw_fallback_manifest(
        manifest,
        source,
        &plans,
        &raw_timeline,
        receipt.clone(),
        FALLBACK_STATE_PENDING,
    )?;
    internal_finalize::mark_internal_fallback(&mut next);
    Ok(RawFallbackPlan {
        manifest: next,
        timeline: raw_timeline,
        plans,
        stale_outputs,
    })
}

/// 正常收尾、恢复与重试共用原片计划提交过程：先写 pending 清单，再原子替换时间轴，
/// 最后把清单标成 applied；任一步失败都保留上一份可验证组合。
async fn commit_raw_fallback_switch(
    file: &Path,
    source: &Path,
    plan: RawFallbackPlan,
) -> Result<RawFallbackPlan, String> {
    let mut next = plan;
    write_manifest(file, &next.manifest)?;
    apply_fallback_timeline_and_manifest(source, file, &mut next.manifest, &next.timeline)?;
    for stale in &next.stale_outputs {
        if stale
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
        {
            let _ = std::fs::remove_file(stale);
        }
    }
    Ok(next)
}

async fn fallback_receipt_from_timeline(
    source: &Path,
    session_id: &str,
    timeline: &timeline::Timeline,
    expected_cuts: &[overlap::Cut],
    expected_duplicates: &[u32],
) -> Result<(splicing::ManifestSplicing, timeline::Timeline), String> {
    let receipt = splicing::receipt_from_timeline(source, session_id, timeline).await?;
    let (got_cuts, got_duplicates) =
        splicing::normalize_decisions(&receipt.cuts, &receipt.duplicate_parts);
    let (cuts, duplicates) = splicing::normalize_decisions(expected_cuts, expected_duplicates);
    if got_cuts != cuts || got_duplicates != duplicates {
        return Err("裁剪决定与时间轴记录不一致".to_string());
    }
    let mut raw_timeline = timeline
        .raw_restored()
        .ok_or_else(|| "无法还原原片时间轴".to_string())?;
    raw_timeline.set_internal_hits(Vec::new());
    Ok((receipt, raw_timeline))
}

fn manifest_clip_has_product(clip: &ManifestClip) -> bool {
    [
        &clip.final_path,
        &Some(clip.path.clone()),
        &Some(clip.output.clone()),
    ]
    .into_iter()
    .flatten()
    .any(|path| {
        Path::new(path)
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })
}

fn manifest_has_saved_product(manifest: &SplitManifest) -> bool {
    manifest.clips.iter().any(manifest_clip_has_product)
}

fn manifest_all_clips_have_product(manifest: &SplitManifest) -> bool {
    !manifest.clips.is_empty() && manifest.clips.iter().all(manifest_clip_has_product)
}

/// 判断未完成片段依赖的原始分片仍完整可查；已成功片段的分片可以已被清理或移走。
fn manifest_remaining_originals_intact_sync(source: &Path, manifest: &SplitManifest) -> bool {
    let receipt = manifest
        .fallback
        .as_ref()
        .and_then(|fallback| fallback.previous_splicing.as_ref())
        .or(manifest.splicing.as_ref());
    let parts = match segment::try_collect_parts(source) {
        Ok(parts) => parts,
        Err(_) => return false,
    };
    if parts.is_empty() {
        return false;
    }
    if !parts
        .iter()
        .all(|part| std::fs::metadata(part).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
    {
        return false;
    }
    let has_saved_product = manifest.clips.iter().any(manifest_clip_has_product);
    if let Some(receipt) = receipt {
        // 尚无成片时必须证明全部原件都在；已有部分成片时可允许已清理片段的分片缺席，
        // 但现存分片仍须与回执逐个一致。
        if splicing::verify_originals_sync(source, receipt, has_saved_product).is_err() {
            return false;
        }
    }
    let actual_parts: HashSet<u32> = parts
        .iter()
        .filter_map(|part| segment::part_index(part))
        .collect();
    let mut pending_clips = 0usize;
    for clip in &manifest.clips {
        if manifest_clip_has_product(clip) {
            continue;
        }
        pending_clips += 1;
        let has_parts = segment::collect_parts_range(source, clip.start, clip.end)
            .iter()
            .any(|part| part.metadata().is_ok_and(|m| m.is_file() && m.len() > 0));
        if !has_parts {
            return false;
        }
        if has_saved_product {
            if let Some(receipt) = receipt {
                for fingerprint in &receipt.originals {
                    let in_range = fingerprint.part >= clip.start
                        && clip.end.is_none_or(|end| fingerprint.part < end);
                    if in_range && !actual_parts.contains(&fingerprint.part) {
                        return false;
                    }
                }
            }
        }
    }
    pending_clips > 0
}

async fn manifest_remaining_originals_intact(source: &Path, manifest: &SplitManifest) -> bool {
    let source = source.to_owned();
    let manifest = manifest.clone();
    tokio::task::spawn_blocking(move || {
        manifest_remaining_originals_intact_sync(&source, &manifest)
    })
    .await
    .unwrap_or(false)
}

async fn raw_segments_intact(source: &Path) -> bool {
    let source = source.to_owned();
    tokio::task::spawn_blocking(move || match segment::try_collect_parts(&source) {
        Ok(parts) => {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    std::fs::metadata(part).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                })
        }
        Err(_) => false,
    })
    .await
    .unwrap_or(false)
}

const NOTICE_FALLBACK_SUCCESS: &str =
    "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。";
const NOTICE_PARTIAL_PRESERVED: &str = "部分录像已保存，剩余片段尚未合并。原始分片已保留。";
const NOTICE_PARTIAL_MISSING: &str = "部分录像已保存，剩余片段尚未合并。原始分片缺失或不可读。";
const NOTICE_MERGE_FAILED_PRESERVED: &str = "录像尚未合并，原始分片已保留。";
const NOTICE_MERGE_FAILED_MISSING: &str = "录像尚未合并，原始分片缺失或不可读。";

const REASON_DISK_FULL: &str = "磁盘空间不足，请清理磁盘后重试。";
const REASON_DIR_UNAVAILABLE: &str = "录制目录不可访问，请恢复存储设备后重试。";
const REASON_MANIFEST_WRITE: &str = "收尾清单或时间轴写入失败，请检查磁盘空间和目录权限后重试。";
const REASON_MERGE_FAILED: &str = "分片合并失败，请检查原始分片和磁盘空间后重试。";
const REASON_ORIGINALS_CHANGED: &str = "原始分片缺失、不可读或已改动，已保留现有文件。";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinalizeNoticeKind {
    FallbackSuccess,
    Partial,
    MergeFailed,
}

impl FinalizeNoticeKind {
    fn event_key(self) -> &'static str {
        match self {
            Self::FallbackSuccess => "fallback",
            Self::Partial => "partial",
            Self::MergeFailed => "merge_failed",
        }
    }

    fn stage(self) -> &'static str {
        match self {
            Self::FallbackSuccess => "fallback",
            Self::Partial => "partial",
            Self::MergeFailed => "incomplete",
        }
    }

    fn state(self) -> &'static str {
        match self {
            Self::FallbackSuccess => "done",
            Self::Partial => "partial",
            Self::MergeFailed => "failed",
        }
    }
}

fn finalize_notice_message(
    kind: FinalizeNoticeKind,
    originals_intact: bool,
    reason: Option<&str>,
) -> String {
    match kind {
        FinalizeNoticeKind::FallbackSuccess => NOTICE_FALLBACK_SUCCESS.to_string(),
        FinalizeNoticeKind::Partial => {
            if originals_intact {
                NOTICE_PARTIAL_PRESERVED.to_string()
            } else {
                NOTICE_PARTIAL_MISSING.to_string()
            }
        }
        FinalizeNoticeKind::MergeFailed => {
            let base = if originals_intact {
                NOTICE_MERGE_FAILED_PRESERVED
            } else {
                NOTICE_MERGE_FAILED_MISSING
            };
            match reason.filter(|reason| {
                !reason.is_empty() && (originals_intact || *reason != REASON_ORIGINALS_CHANGED)
            }) {
                Some(reason) => format!("{base}{reason}"),
                None => base.to_string(),
            }
        }
    }
}

fn actionable_merge_reason(
    stop_reason: Option<&str>,
    disk_status: crate::disk::DiskStatus,
    detail: Option<&str>,
) -> String {
    if stop_reason == Some("disk_full") || disk_status == crate::disk::DiskStatus::Low {
        return REASON_DISK_FULL.to_string();
    }
    if stop_reason == Some("disk_lost") || disk_status == crate::disk::DiskStatus::Missing {
        return REASON_DIR_UNAVAILABLE.to_string();
    }
    if detail.is_some_and(|text| text.contains("清单") || text.contains("时间轴")) {
        return REASON_MANIFEST_WRITE.to_string();
    }
    if detail.is_some_and(|text| text.contains("原始分片") || text.contains("指纹")) {
        return REASON_ORIGINALS_CHANGED.to_string();
    }
    REASON_MERGE_FAILED.to_string()
}

fn emit_finalize_notice(
    db: &Db,
    session_id: &str,
    room_id: Option<&str>,
    kind: FinalizeNoticeKind,
    originals_intact: bool,
    reason: Option<&str>,
) -> Result<(), String> {
    let message = finalize_notice_message(kind, originals_intact, reason);
    emit_finalize_notice_with_message(db, session_id, room_id, kind, message)
}

fn emit_finalize_notice_with_message(
    db: &Db,
    session_id: &str,
    room_id: Option<&str>,
    kind: FinalizeNoticeKind,
    message: String,
) -> Result<(), String> {
    let _ = room_id;
    let event = omnirec_ipc::TaskEvent {
        id: 0,
        task_id: format!("finalize:notice:{session_id}:{}", kind.event_key()),
        run_id: Some(format!("session:{session_id}")),
        kind: "finalize".to_string(),
        stage: kind.stage().to_string(),
        state: kind.state().to_string(),
        percent: if kind == FinalizeNoticeKind::FallbackSuccess {
            100
        } else {
            0
        },
        message: Some(message),
        at: crate::db::now_ts(),
    };
    db.task_event_once(&event)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn notice_reason_from_detail(detail: Option<&str>) -> String {
    if let Some(detail) = detail {
        if detail.contains("disk_full") || detail.contains("空间不足") {
            return REASON_DISK_FULL.to_string();
        }
        if detail.contains("disk_lost") || detail.contains("目录不可") {
            return REASON_DIR_UNAVAILABLE.to_string();
        }
        if detail.contains("时间轴") || detail.contains("清单") || detail.contains("写盘") {
            return REASON_MANIFEST_WRITE.to_string();
        }
        if detail.contains("原始分片")
            || detail.contains("原件")
            || detail.contains("指纹")
            || detail.contains("回退原片前置核对")
        {
            return REASON_ORIGINALS_CHANGED.to_string();
        }
    }
    REASON_MERGE_FAILED.to_string()
}

async fn emit_incomplete_manifest_notice(
    db: &Db,
    manifest: &SplitManifest,
    source: &Path,
    detail: Option<&str>,
) {
    let saved_product = manifest_has_saved_product(manifest);
    if saved_product && manifest_all_clips_have_product(manifest) {
        // 成片都已生成，只差后处理/弹幕/登记：沿用已有失败任务提示，不追加合并类提示。
        return;
    }
    let kind = if saved_product {
        FinalizeNoticeKind::Partial
    } else {
        FinalizeNoticeKind::MergeFailed
    };
    let originals_intact = manifest_remaining_originals_intact(source, manifest).await;
    let reason = match detail {
        Some(detail) if detail.contains("disk_full") || detail.contains("空间不足") => {
            Some(REASON_DISK_FULL.to_string())
        }
        Some(detail) if detail.contains("disk_lost") || detail.contains("目录不可") => {
            Some(REASON_DIR_UNAVAILABLE.to_string())
        }
        _ if manifest.reason == "disk_full" => Some(REASON_DISK_FULL.to_string()),
        _ if manifest.reason == "disk_lost" => Some(REASON_DIR_UNAVAILABLE.to_string()),
        _ if kind == FinalizeNoticeKind::MergeFailed => Some(notice_reason_from_detail(
            detail.or(manifest.error.as_deref()),
        )),
        _ => None,
    };
    if let Err(err) = emit_finalize_notice(
        db,
        &manifest.session_id,
        Some(&manifest.room_id),
        kind,
        originals_intact,
        reason.as_deref(),
    ) {
        tracing::warn!(%err, session = %manifest.session_id, "收尾提示写入失败，清单保留待补发");
    }
}

/// 一条待生成的片段：分片编号范围 + 切分原因 + 估算时间。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClipPlan {
    start: u32,
    end: Option<u32>,
    reason: Option<String>,
    started_at: i64,
    ended_at: i64,
    /// 有效媒体时间轴上的窗口 `[start_ms, end_ms)`；仅断点校时路径填写。
    media: Option<(i64, i64)>,
}

/// 封口阶段已经合并落盘的片段：源封装母带 + 元数据。
///
/// 后处理在 finalizing 释放之后才跑：合并/切片段已经完成，源文件不会再变，
/// 但转封装/自定义命令可能持续几分钟，不该继续挡住同房间的新一场录制。
#[derive(Debug, Clone)]
struct PreparedClip {
    source_path: PathBuf,
    source_size: i64,
    reason: Option<String>,
    started_at: i64,
    ended_at: i64,
}

/// 收尾后真正落盘的片段。
#[derive(Debug, Clone)]
struct RenderedClip {
    /// 源封装母带（后处理删除源之前必须保留）。
    source_path: PathBuf,
    /// 媒体库实际展示/播放的最终文件。
    path: PathBuf,
    size: i64,
    post_state: String,
    post_error: Option<String>,
    /// 数据库提交成功后才执行的源文件回收。
    delete_source: Option<PathBuf>,
    reason: Option<String>,
    started_at: i64,
    ended_at: i64,
}

fn part_epoch(part: &Path) -> i64 {
    std::fs::metadata(part)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(crate::db::now_ts)
}

/// 按已落分片规划片段。标题变化映射到分片结束时刻，时长/大小按分片累计；
/// 边界只落在分片之间，所以不会打断正在写入的 ffmpeg。
fn empty_attempt_without_media(source: &Path) -> bool {
    let empty_source = match std::fs::symlink_metadata(source) {
        Ok(meta) => meta.is_file() && meta.len() == 0,
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    };
    empty_source && segment::confirmed_no_parts(source)
}

/// 原始分片元数据扫描：片号、实际大小、分片 mtime（Unix 秒）。
fn scan_part_metas(source: &Path) -> Vec<(u32, u64, i64)> {
    segment::collect_parts(source)
        .iter()
        .filter_map(|part| {
            let index = segment::part_index(part)?;
            let meta = std::fs::metadata(part).ok()?;
            Some((index, meta.len(), part_epoch(part)))
        })
        .collect()
}

/// 收尾规划入口：有 Prepared 保留片元数据时直接使用，不再次扫描被裁剪的原片。
async fn clip_plans_async(
    active: &Active,
    metas_override: Option<Vec<(u32, u64, i64)>>,
    force_timeline: bool,
    closed_at: i64,
) -> Vec<ClipPlan> {
    let source = PathBuf::from(&active.recording.file_path);
    let started_at = active.recording.started_at;
    let split = active.split.clone();
    let title_changes = active.title_changes.clone();
    // 结束时刻固定为短交接冻结的 capture closed 时刻，排队/转码耗时不算进旧场时长和末段边界。
    let now = closed_at;
    let source_for_scan = source.clone();
    // 有真实缺口、重叠/纯重复裁剪或墙钟空档时，按有效媒体时间轴规划；
    // 只有重叠而没有真实缺口也必须走同一条路径，不能只看 has_gap()。
    // 回退原片后的时间轴即使没有缺口也保留真实分段进度，供重新计算分割边界。
    let effective_timeline = ((force_timeline || active.timeline.has_mapping())
        && active.timeline.duration_ms() > 0)
        .then(|| active.timeline.clone());
    let plans = tokio::task::spawn_blocking(move || {
        clip_plans_for(
            &source_for_scan,
            started_at,
            &split,
            &title_changes,
            now,
            effective_timeline.as_ref(),
            metas_override,
        )
    })
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err, source = %source.display(), "扫描录制分片失败，按单片段收尾");
        vec![ClipPlan {
            start: 0,
            end: None,
            reason: None,
            started_at: active.recording.started_at,
            ended_at: closed_at,
            media: None,
        }]
    });
    for plan in &plans {
        if let Some(reason) = plan.reason.as_deref() {
            tracing::info!(
                source = %source.display(),
                start = plan.start,
                end = plan.end.unwrap_or(0),
                reason,
                "收尾分割：在分片边界切出片段"
            );
        }
    }
    plans
}

/// 同步分片扫描纯逻辑，供 `clip_plans_async` 在 blocking 线程调用。
fn clip_plans_for(
    source: &Path,
    started_at: i64,
    split: &SplitPolicy,
    title_changes: &[i64],
    now: i64,
    timeline: Option<&timeline::Timeline>,
    metas_override: Option<Vec<(u32, u64, i64)>>,
) -> Vec<ClipPlan> {
    let metas: Vec<(u32, u64, i64)> = metas_override.unwrap_or_else(|| scan_part_metas(source));
    if metas.is_empty() {
        if empty_attempt_without_media(source) {
            return Vec::new();
        }
        return vec![ClipPlan {
            start: 0,
            end: None,
            reason: None,
            started_at,
            ended_at: now,
            media: None,
        }];
    }
    if let Some(timeline) = timeline.filter(|timeline| timeline.duration_ms() > 0) {
        return plan_clips_timed(&metas, started_at, split, title_changes, now, timeline);
    }
    plan_clips(&metas, started_at, split, title_changes, now)
}

/// 纯函数版本，方便覆盖标题 / 时长 / 体积三种边界。
fn plan_clips(
    metas: &[(u32, u64, i64)],
    started_at: i64,
    split: &SplitPolicy,
    title_changes: &[i64],
    now: i64,
) -> Vec<ClipPlan> {
    if metas.is_empty() {
        return vec![ClipPlan {
            start: 0,
            end: None,
            reason: None,
            started_at,
            ended_at: now,
            media: None,
        }];
    }
    let split_enabled = split.on_title || split.max_duration.is_some() || split.max_size.is_some();
    if !split_enabled {
        return vec![ClipPlan {
            start: metas[0].0,
            end: None,
            reason: None,
            started_at,
            ended_at: now,
            media: None,
        }];
    }

    let mut sorted_changes: Vec<i64> = title_changes
        .iter()
        .copied()
        .filter(|ts| *ts > started_at)
        .collect();
    sorted_changes.sort_unstable();
    sorted_changes.dedup();
    let mut change_idx = 0usize;

    let mut plans = Vec::new();
    let mut start_pos = 0usize;
    let mut clip_started = started_at;
    let mut part_clock = started_at;
    let mut bytes = 0u64;
    let mut pending_reason: Option<String> = None;
    let seg_secs = i64::from(split.segment_secs);
    // metas 的第三个字段是该分片最后一次写入的时间；它比实际分片结束可能滞后
    // 或略早数秒，所以时长边界按标称分片数累计；标题变化则消费已触发时间戳，
    // 并在识别出短续录分片时按真实分片边界推进时钟，避免 1 变 2 误切或漏切。
    for (pos, (_index, size, ended)) in metas.iter().enumerate() {
        bytes = bytes.saturating_add(*size);
        if pos + 1 == metas.len() {
            break;
        }
        let span = (pos - start_pos + 1) as u64;
        let part_nominal = part_clock.saturating_add(seg_secs);
        let next_ended = metas[pos + 1].2;
        // 若当前分片因断流续录提前结束（mtime 明显早于标称结束，且下一片结束时刻也
        // 落在「本片早结束 + 下一片标称长度」以内），用真实 mtime 推进分片时钟。
        let short_part = *ended > part_clock
            && *ended < part_nominal
            && next_ended
                < part_nominal
                    .saturating_add(seg_secs)
                    .saturating_sub(if split.soop { 15.min(seg_secs / 2) } else { 15 });
        let part_end = if short_part { *ended } else { part_nominal };
        let title_end = if short_part {
            *ended
        } else {
            (*ended).max(part_nominal)
        };
        let mut title_hit = false;
        if split.on_title {
            while change_idx < sorted_changes.len() && sorted_changes[change_idx] <= title_end {
                title_hit = true;
                change_idx += 1;
            }
        }
        let duration_hit = split.max_duration.is_some_and(|limit| {
            span.saturating_mul(u64::from(split.segment_secs)) >= limit.as_secs()
        });
        let size_hit = split.size_boundary(bytes, metas[pos + 1].1);
        let reason = if title_hit {
            Some("title")
        } else if duration_hit {
            Some("duration")
        } else if size_hit {
            Some("size")
        } else {
            None
        };
        part_clock = part_end;
        if let Some(reason) = reason {
            let boundary_at = part_end;
            plans.push(ClipPlan {
                start: metas[start_pos].0,
                end: Some(metas[pos + 1].0),
                reason: pending_reason.take(),
                started_at: clip_started,
                ended_at: boundary_at,
                media: None,
            });
            start_pos = pos + 1;
            clip_started = boundary_at;
            bytes = 0;
            pending_reason = Some(reason.to_string());
        }
    }
    plans.push(ClipPlan {
        start: metas[start_pos].0,
        end: None,
        reason: pending_reason,
        started_at: clip_started,
        ended_at: now,
        media: None,
    });
    plans
}

/// 墙钟毫秒 → 有效媒体毫秒；缺口内归到前一段末尾，起播前或末尾之后返回 None。
fn timeline_media_clamped(timeline: &timeline::Timeline, wall_ms: i64) -> Option<i64> {
    let total = timeline.duration_ms();
    if total <= 0 {
        return None;
    }
    if let Some(media) = timeline.media_at(wall_ms) {
        return Some(media.clamp(0, total));
    }
    let first = timeline.runs().first()?;
    if wall_ms < first.wall_start_ms {
        return None;
    }
    let mut floor = 0i64;
    for run in timeline.runs() {
        if wall_ms >= run.wall_end_ms {
            floor = run.media_end_ms.clamp(0, total);
        } else if wall_ms >= run.wall_start_ms {
            return Some((run.media_start_ms + (wall_ms - run.wall_start_ms)).clamp(0, total));
        } else {
            break;
        }
    }
    Some(floor)
}

/// 有效媒体位置对应的实际墙钟秒；时间轴查不到时退回给定值。
fn timeline_wall_secs(timeline: &timeline::Timeline, media_ms: i64, fallback: i64) -> i64 {
    timeline
        .wall_at(media_ms)
        .map(|wall_ms| wall_ms.div_euclid(1000))
        .unwrap_or(fallback)
}

/// 断点续录的分片规划：时长与标题边界按有效媒体时间推进，缺口不算时长，
/// 缺口内的多次改标题只消费最后一个并落在恢复后首个有媒体分片之前。
fn plan_clips_timed(
    metas: &[(u32, u64, i64)],
    started_at: i64,
    split: &SplitPolicy,
    title_changes: &[i64],
    now: i64,
    timeline: &timeline::Timeline,
) -> Vec<ClipPlan> {
    let total = timeline.duration_ms().max(0);
    if metas.is_empty() || total <= 0 {
        return plan_clips(metas, started_at, split, title_changes, now);
    }
    // 各分片结束时的有效媒体位置：分片关闭墙钟经时间轴映射，末片止于已录总进度。
    let mut part_ends = Vec::with_capacity(metas.len());
    let mut prev = 0i64;
    for (pos, meta) in metas.iter().enumerate() {
        let end = if pos + 1 == metas.len() {
            total
        } else {
            // 拼接处的旧尾已被新片片首替代。文件 mtime 仍指向原片末端，不能再用于该切点。
            let next = metas[pos + 1].0;
            timeline
                .cuts()
                .iter()
                .find(|cut| cut.new_part == next)
                .and_then(|cut| {
                    timeline
                        .runs()
                        .iter()
                        .find(|run| run.first_part == next)
                        .map(|run| run.media_start_ms.saturating_sub(cut.overlap_ms))
                })
                .or_else(|| timeline_media_clamped(timeline, meta.2.saturating_mul(1000)))
                .unwrap_or(prev)
                .clamp(prev, total)
        };
        let end = end.max(prev);
        part_ends.push(end);
        prev = end;
    }
    // 标题变化按墙钟映射到媒体位置；gap 期间的多次变化都落在同一媒体位置，
    // 去重后由规划循环取最后一次，不会为没有视频的标题生成空段。
    let mut changes: Vec<i64> = title_changes
        .iter()
        .filter_map(|ts| timeline_media_clamped(timeline, ts.saturating_mul(1000)))
        .filter(|media| *media > 0 && *media < total)
        .collect();
    changes.sort_unstable();
    changes.dedup();
    let mut change_idx = 0usize;
    let split_enabled = split.on_title || split.max_duration.is_some() || split.max_size.is_some();
    if !split_enabled {
        return vec![ClipPlan {
            start: metas[0].0,
            end: None,
            reason: None,
            started_at,
            ended_at: now,
            media: Some((0, total)),
        }];
    }
    let limit_ms = split.max_duration.map(|limit| limit.as_millis() as i64);
    let mut plans = Vec::new();
    let mut start_pos = 0usize;
    let mut clip_started = started_at;
    let mut clip_media = 0i64;
    let mut bytes = 0u64;
    let mut pending_reason: Option<String> = None;
    for (pos, (_index, size, _ended)) in metas.iter().enumerate() {
        bytes = bytes.saturating_add(*size);
        if pos + 1 == metas.len() {
            break;
        }
        let part_end = part_ends[pos];
        let media_len = part_end.saturating_sub(clip_media);
        let mut title_hit = false;
        if split.on_title {
            while change_idx < changes.len() && changes[change_idx] <= part_end {
                title_hit = true;
                change_idx += 1;
            }
        }
        let duration_hit = limit_ms.is_some_and(|limit| media_len >= limit);
        let size_hit = split.size_boundary(bytes, metas[pos + 1].1);
        let reason = if title_hit {
            Some("title")
        } else if duration_hit {
            Some("duration")
        } else if size_hit {
            Some("size")
        } else {
            None
        };
        if let Some(reason) = reason {
            let boundary_wall = timeline_wall_secs(timeline, part_end, metas[pos].2);
            plans.push(ClipPlan {
                start: metas[start_pos].0,
                end: Some(metas[pos + 1].0),
                reason: pending_reason.take(),
                started_at: clip_started,
                ended_at: boundary_wall,
                media: Some((clip_media, part_end)),
            });
            start_pos = pos + 1;
            clip_media = part_end;
            clip_started = boundary_wall;
            bytes = 0;
            pending_reason = Some(reason.to_string());
        }
    }
    plans.push(ClipPlan {
        start: metas[start_pos].0,
        end: None,
        reason: pending_reason,
        started_at: clip_started,
        ended_at: now,
        media: Some((clip_media, total)),
    });
    plans
}

/// 后续片段沿用原文件名加 .clipNN 后缀，仍然走原子占位避免撞名。
fn clip_output_path(source: &Path, index: usize) -> std::io::Result<PathBuf> {
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "clip".into());
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    // 后续片段与母带同容器：源是 FLV 就切出 FLV，是 TS 就切出 TS。
    let ext = source
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("ts");
    let candidate = parent.join(format!("{stem}.clip{index:02}.{ext}"));
    crate::filename::reserve_unique_path(&candidate)
}

/// 把每个片段容器的实际时长累加成视频时间轴区间；任一段探测失败就整体退回标称时间。
fn clip_windows(durations: &[Option<i64>]) -> Option<Vec<(i64, i64)>> {
    if durations.is_empty() || durations.iter().any(Option::is_none) {
        return None;
    }
    let mut cursor = 0i64;
    let mut windows = Vec::with_capacity(durations.len());
    for duration in durations {
        let duration = duration.unwrap_or(0).max(0);
        windows.push((cursor, cursor + duration));
        cursor += duration;
    }
    Some(windows)
}

/// 片段在有效媒体时间轴上的窗口；任一计划缺少媒体窗口时返回 None。
fn plan_media_windows(plans: &[ClipPlan]) -> Option<Vec<(i64, i64)>> {
    plans.iter().map(|plan| plan.media).collect()
}

/// 断点录像片段的落库时长：优先实测；测时不可用才用有效区间估算，不拿墙钟差补。
fn corrected_clip_duration(measured: Option<i64>, media: Option<(i64, i64)>) -> Option<i64> {
    measured
        .filter(|ms| *ms > 0)
        .or_else(|| media.map(|(start, end)| (end - start).max(0)))
}

fn manifest_path(source: &Path) -> PathBuf {
    source.with_extension("split.json")
}

fn write_manifest(path: &Path, manifest: &SplitManifest) -> Result<(), String> {
    let body = serde_json::to_string_pretty(manifest).map_err(|err| err.to_string())?;
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
        .map_err(|e| e.to_string())?;
    tmp.write_all(body.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    tmp.persist(path)
        .map_err(|e| format!("提交 {}: {}", path.display(), e.error))?;
    Ok(())
}

pub(crate) fn split_manifest_needs_recovery(path: &Path) -> bool {
    path.is_file()
        && !read_manifest(path).is_ok_and(|manifest| {
            internal_finalize::manifest_version_supported(&manifest)
                && internal_finalize::manifest_internal_consistent(&manifest)
                && manifest.completed
        })
}

fn read_manifest(path: &Path) -> Result<SplitManifest, String> {
    let body =
        std::fs::read_to_string(path).map_err(|err| format!("读 {}: {err}", path.display()))?;
    serde_json::from_str(&body).map_err(|err| format!("解析 {}: {err}", path.display()))
}

/// 只有数据库提交成功后才允许删除源封装母带；删除失败保留源，不能丢录像。
async fn delete_source_after_commit(db: &Db, id: &str, source: Option<&Path>) {
    let Some(source) = source else { return };
    if let Err(err) = crate::post::trash_source(db, id, source).await {
        tracing::warn!(id, file = %source.display(), %err, "后处理提交后清理源文件未完成");
    }
}

/// 按范围收尾：先 concat 合成源封装母带，失败才退化为字节拼接的 .ts。
async fn finish_range(
    base: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
    soop: bool,
) -> (PathBuf, i64) {
    // 成品已完整时直接复用。恢复路径通常已经提前判断，这里再兜一层，
    // 避免 merge 因「目标已存在」失败后又走兜底把完整 mp4 删掉换成 .ts。
    if let Ok(meta) = tokio::fs::metadata(output).await {
        if meta.is_file() && meta.len() > 0 {
            return (output.to_path_buf(), meta.len() as i64);
        }
    }
    match segment::merge_range_with_clock(base, output, start, end, soop).await {
        Ok(size) => return (output.to_path_buf(), size as i64),
        Err(err) if soop => {
            tracing::warn!(%err,"SOOP 逐片解复用失败，保留清单和原片");
            return (output.to_owned(), 0);
        }
        Err(err) => {
            tracing::warn!(%err, path = %output.display(), "片段合成源封装失败，改用字节拼接")
        }
    }
    match segment::fallback_concat_range(base, output, start, end).await {
        Ok((target, size)) => {
            // 占位文件是给 mp4 准备的；兜底成 .ts 后别留 0 字节空壳。
            if target != output && output.metadata().is_ok_and(|m| m.is_file() && m.len() == 0) {
                let _ = std::fs::remove_file(output);
            }
            (target, size as i64)
        }
        Err(err) => {
            // 合并和字节拼接都失败：分片还在，绝不能再把 0 字节的 mp4 占位
            // 当成成品写进历史。返回 0 让调用方保留清单/分片，下次启动重试。
            let total: u64 = segment::collect_parts_range(base, start, end)
                .iter()
                .filter_map(|part| std::fs::metadata(part).ok())
                .map(|meta| meta.len())
                .sum();
            tracing::warn!(
                %err,
                path = %output.display(),
                parts_bytes = total,
                "片段拼接失败，保留分片等待恢复"
            );
            (output.to_path_buf(), 0)
        }
    }
}

// 使用开录快照和实际字节数。告警不能改变录像状态或触发再次转码。
fn note_soop_size(db: &Db, id: &str, index: usize, limit: Option<u64>, source: i64, output: i64) {
    let Some(limit) = limit.filter(|n| *n > 0) else {
        return;
    };
    if output <= 0 || source.max(output) as u64 <= limit {
        return;
    }
    let part = index + 1;
    let source = source.max(0);
    if let Err(err) = db.task_event_once(&omnirec_ipc::TaskEvent {
        id: 0,
        task_id: format!("finalize:notice:{id}:soop_size:{index}"),
        run_id: Some(format!("session:{id}")),
        kind: "finalize".into(),
        stage: "partial".into(),
        state: "partial".into(),
        percent: 100,
        message: Some(format!(
            "SOOP 分片超出目标 {part} {limit} {source} {output}"
        )),
        at: crate::db::now_ts(),
    }) {
        tracing::warn!(%err, "未能登记 SOOP 分片大小提示");
    }
}

async fn review_soop_clock(db: &Db, manifest: &SplitManifest, source: &Path) -> Result<(), String> {
    let base = source.to_owned();
    let locations = tokio::task::spawn_blocking(move || segment::ts_clock::review(&base))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if locations.is_empty() {
        return Ok(());
    }
    let id = &manifest.session_id;
    db.task_event_once(&omnirec_ipc::TaskEvent {
        id: 0,
        task_id: format!("finalize:notice:{id}:soop_clock"),
        run_id: Some(format!("session:{id}")),
        kind: "finalize".into(),
        stage: "partial".into(),
        state: "partial".into(),
        percent: 0,
        message: Some(format!(
            "SOOP 分片时间待核实，已保留可用原片。位置：{}",
            locations.join("、")
        )),
        at: crate::db::now_ts(),
    })
    .map(|_| ())
    .map_err(|e| e.to_string())
}

async fn register_originals(db: &Db, source: &Path, clip: &ManifestClip) -> Result<(), AppError> {
    let (path, start, end) = (source.to_owned(), clip.start, clip.end);
    let copies =
        tokio::task::spawn_blocking(move || segment::verified_recovery_copies(&path, start, end))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))??;
    for (path, size, sha256) in copies {
        db.register_recovery_copy(&clip.id, &path, size, &sha256)?;
    }
    Ok(())
}

async fn remove_range_parts(source: &Path, start: u32, end: Option<u32>) {
    for part in segment::collect_parts_range(source, start, end) {
        let _ = tokio::fs::remove_file(part).await;
    }
}

/// 裁剪模式合并：复用已验证的 Prepared 临时保留片；不修改原始分片。
/// 失败返回 0，由调用方决定回退原片（尚无成品时）或保留原件与清单重试。
async fn finish_range_with_prepared(
    base: &Path,
    output: &Path,
    start: u32,
    end: Option<u32>,
    prepared: Option<&segment::Prepared>,
    manifest: Option<&mut SplitManifest>,
) -> (PathBuf, i64) {
    let tracked = manifest
        .as_ref()
        .is_some_and(|m| m.internal_summary.is_some());
    if tracked && tokio::fs::metadata(output).await.is_ok_and(|m| m.len() > 0) {
        tracing::warn!("成片位置存在其他文件，禁止认领");
        return (output.to_owned(), 0);
    }
    let Some(prepared) = prepared else {
        let soop = manifest
            .as_ref()
            .and_then(|m| m.split_plan.as_ref())
            .is_some_and(|p| p.soop);
        return finish_range(base, output, start, end, soop).await;
    };
    if let Ok(meta) = tokio::fs::metadata(output).await {
        if meta.is_file() && meta.len() > 0 {
            return (output.to_path_buf(), meta.len() as i64);
        }
    }
    let mut manifest = manifest;
    let mut record = |hash: String| {
        let manifest = manifest.as_deref_mut().ok_or("收尾清单缺失")?;
        let summary = manifest.internal_summary.as_mut().ok_or("修复依据缺失")?;
        let name = output
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("无效输出路径")?;
        summary.outputs.insert(name.to_string(), hash);
        write_manifest(&manifest_path(base), manifest)
    };
    let callback: Option<&mut (dyn FnMut(String) -> Result<(), String> + Send)> =
        if tracked { Some(&mut record) } else { None };
    match prepared
        .merge_with_receipt(output, start, end, callback)
        .await
    {
        Ok(size) if size > 0 => (output.to_path_buf(), size as i64),
        Ok(_) => {
            tracing::warn!(path = %output.display(), "裁剪片段合并产物为空，保留原件等待恢复");
            (output.to_path_buf(), 0)
        }
        Err(err) => {
            tracing::warn!(%err, path = %output.display(), "裁剪片段合并失败，保留原件等待恢复");
            (output.to_path_buf(), 0)
        }
    }
}

/// 裁剪登记全部完成后清理本场全部原始分片（含被跳过的纯重复片与已吸收的旧尾）。
async fn remove_all_parts(source: &Path) {
    for part in segment::collect_parts(source) {
        let _ = tokio::fs::remove_file(part).await;
    }
}

/// 同一份收尾清单只允许一个手动重试，避免两个任务同时写清单/片段。
/// 分组录制的多个片段共用一份清单，锁必须按清单而不是 session id。
static FINALIZE_RETRYING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// 收尾清单的跨进程文件锁句柄：释放时先显式解锁，再关闭文件描述。
///
/// 只 close 时，若同一时刻别的线程 fork 出子进程（如并发拉起 ffmpeg/ffprobe）
/// 继承了这份打开文件描述，锁会拖到子进程 exec 关闭继承 fd 才真正释放；macOS
/// 上表现为刚 drop 后立刻重取锁误报占用。显式 unlock 直接清掉该描述上的锁，
/// 不同进程各自打开的句柄之间仍由 flock 互斥。
struct ManifestFileLock {
    file: Option<std::fs::File>,
}

impl Drop for ManifestFileLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // 解锁失败（如底层文件已不可用）不阻止随后 close 回收描述符。
            let _ = file.unlock();
            drop(file);
        }
    }
}

pub(crate) struct FinalizeRetryLease {
    manifest: String,
    /// 跨进程文件锁：进程退出时由内核释放，锁文件本身可以留着。
    _lock: Option<ManifestFileLock>,
}

impl Drop for FinalizeRetryLease {
    fn drop(&mut self) {
        let lock_file = self._lock.take();
        let should_unlink = lock_file.is_some() && !Path::new(&self.manifest).exists();
        if should_unlink {
            let lock_path = format!("{}.lock", self.manifest);
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(&lock_path);
                drop(lock_file);
            }
            #[cfg(not(unix))]
            {
                drop(lock_file);
                let _ = std::fs::remove_file(&lock_path);
            }
        } else {
            drop(lock_file);
        }
        if let Some(set) = FINALIZE_RETRYING.get() {
            if let Ok(mut guard) = set.lock() {
                guard.remove(&self.manifest);
            }
        }
    }
}

/// 尝试占用一份收尾清单；成功时返回的 lease 在离开作用域后自动释放。
///
/// 公开给命令层，让「重试收尾」在创建任务之前就拿到锁：拿不到锁时直接
/// 返回错误，不会留下一条假的失败任务。
pub(crate) fn acquire_finalize_retry(manifest: &str) -> Result<FinalizeRetryLease, AppError> {
    let mut lease = reserve_finalize(manifest)?;
    lease._lock = Some(lock_manifest_file(manifest)?);
    Ok(lease)
}

fn reserve_finalize(manifest: &str) -> Result<FinalizeRetryLease, AppError> {
    let set = FINALIZE_RETRYING.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = set
        .lock()
        .map_err(|_| AppError::Internal("收尾重试锁被污染".into()))?;
    if !guard.insert(manifest.to_string()) {
        return Err(AppError::User("这一场正在重试收尾，请稍候".into()));
    }
    Ok(FinalizeRetryLease {
        manifest: manifest.to_string(),
        _lock: None,
    })
}

fn lock_manifest_file(manifest: &str) -> Result<ManifestFileLock, AppError> {
    let path = format!("{manifest}.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| AppError::from_io(err, Path::new(&path)))?;
    match file.try_lock() {
        Ok(()) => Ok(ManifestFileLock { file: Some(file) }),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(AppError::User("这一场正在别的窗口重试收尾，请稍候".into()))
        }
        Err(err) => Err(AppError::from_io(err.into(), Path::new(&path))),
    }
}

/// 手动重试一次失败的收尾：只处理该场次留下的分割清单，不碰其它录像。
///
/// 收尾失败时清单会保留，里面记着每个片段的分片范围、已生成的源封装和
/// 后处理状态；这里复用启动恢复的逻辑，已完成的片段直接沿用，缺失的补齐。
///
/// 调用方必须先通过 acquire_finalize_retry 拿到清单锁，并在创建任务之前
/// 完成这一步；这样锁冲突会直接返回错误，不会留下假的失败任务。
pub(crate) async fn retry_finalize_with_lease(
    db: &Db,
    session_id: &str,
    lease: FinalizeRetryLease,
) -> Result<(), AppError> {
    if let Some(session) = db.get_session(session_id)? {
        if session.status == "recording" && db.capture_closed_at(session_id)?.is_none() {
            return Err(AppError::User("这段还在录制，先停下再重试收尾".into()));
        }
    }
    let manifest_path = PathBuf::from(&lease.manifest);
    tracing::info!(
        session = %session_id,
        manifest = %manifest_path.display(),
        "手动重试录制收尾"
    );
    let _media = db.use_media(session_id)?;
    let auto_ass = db.session_auto_ass(session_id)?;
    match recover_split_manifest(db, &manifest_path, session_id, auto_ass).await {
        Some((recovered, bytes)) if !manifest_path.exists() => {
            tracing::info!(
                session = %session_id,
                clips = recovered,
                bytes,
                "手动重试收尾完成"
            );
            Ok(())
        }
        Some((recovered, bytes)) => {
            tracing::warn!(
                session = %session_id,
                clips = recovered,
                bytes,
                "手动重试收尾仍未完成，清单已保留"
            );
            Err(AppError::User(
                "收尾仍未完成，缺失的分片或源文件可能已被清理".into(),
            ))
        }
        None => {
            tracing::warn!(session = %session_id, "手动重试收尾失败：清单不可读");
            Err(AppError::User("收尾清单损坏，无法继续重试".into()))
        }
    }
}

/// 按清单恢复一次分割收尾：已渲染的片段直接沿用，缺失的按分片范围重跑。
///
/// 返回 None 表示清单不可读，应保留整组和登记等待重试。
async fn recover_split_manifest(
    db: &Db,
    file: &Path,
    session_id: &str,
    auto_ass: bool,
) -> Option<(usize, u64)> {
    let mut manifest = match read_manifest(file) {
        Ok(manifest) => manifest,
        Err(err) => {
            tracing::warn!(%err, file = %file.display(), "读取分割清单失败");
            return None;
        }
    };
    if !internal_finalize::manifest_version_supported(&manifest)
        || !internal_finalize::manifest_internal_consistent(&manifest)
    {
        tracing::warn!(
            version = manifest.version,
            file = %file.display(),
            "分割清单版本不受支持或字段不一致，保留原件与清单"
        );
        return None;
    }
    if manifest.session_id != session_id || manifest.clips.is_empty() {
        return None;
    }
    if let Err(err) = internal_finalize::verify_products(&manifest).await {
        emit_incomplete_manifest_notice(db, &manifest, Path::new(&manifest.source), Some(&err))
            .await;
        return Some((0, 0));
    }
    // Old versions persisted a recoverable-looking receipt for an empty recording.
    // Require the terminal DB row, the exact single-output receipt and a readable directory.
    let legacy_receipt = manifest.clips.as_slice().first().is_some_and(|clip| {
        manifest.clips.len() == 1
            && clip.id == session_id
            && clip.start == 0
            && clip.end.is_none()
            && clip.final_path.is_none()
            && clip.path == manifest.source
            && clip.output == manifest.source
            && manifest_path(Path::new(&manifest.source)) == file
            && db
                .get_session(session_id)
                .ok()
                .flatten()
                .is_some_and(|row| {
                    row.status == "failed"
                        && row.file_size == 0
                        && row.file_path.as_deref() == Some(&manifest.source)
                })
    });
    let empty_legacy = if legacy_receipt {
        let source = PathBuf::from(&manifest.source);
        tokio::task::spawn_blocking(move || empty_attempt_without_media(&source))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    if manifest.completed || empty_legacy {
        match complete_split_manifest(db, file, &mut manifest) {
            Ok(()) => {
                if !empty_legacy {
                    if let Err(err) = reconcile_recovered_finalize_manifest(db, &manifest).await {
                        tracing::warn!(%err, "修正恢复成功的收尾失败场次失败");
                    }
                }
            }
            Err(err) => tracing::warn!(%err, "完成清单清理失败"),
        }
        return Some((0, 0));
    }

    let _merge_permit = MERGES.acquire().await.ok()?;
    // 清单里可能有多个片段要补后处理：作用域覆盖整轮，取消一次就停掉后面的片段。
    let _post_scope = crate::post::begin_session(&manifest.session_id);
    let source = PathBuf::from(&manifest.source);
    // An interrupted capture can predate its first split plan.
    let soop = match &manifest.split_plan {
        Some(plan) => plan.soop,
        None => match db.get_room(&manifest.room_id) {
            Ok(room) => room.is_some_and(|r| r.platform == "soop"),
            Err(err) => {
                tracing::warn!(%err,"无法核实恢复房间，保留清单");
                return Some((0, 0));
            }
        },
    };
    if soop {
        if let Err(err) = review_soop_clock(db, &manifest, &source).await {
            tracing::warn!(%err,"SOOP 核对副本写入失败，保留原片与清单");
            emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
            return Some((0, 0));
        }
    }
    let has_splicing = manifest.splicing.is_some();
    let has_fallback = manifest.fallback.is_some();
    let needs_timeline = manifest.timeline.is_some() || has_splicing || has_fallback;
    // 断点/裁剪录像恢复：加载时间轴旁挂供弹幕校正、切片与裁剪校验；旁挂损坏时
    // 普通缺口录像仍先保全视频待校准，裁剪清单则保留原件与清单等待重试。
    let loaded_raw = if needs_timeline {
        match timeline::Timeline::load(&source) {
            Ok(timeline) => Ok(timeline),
            Err(err) => {
                tracing::warn!(%err, source = %source.display(), "时间轴旁挂不可读，弹幕保持待校准");
                Err(err)
            }
        }
    } else {
        Ok(None)
    };
    let mut loaded_timeline: Option<timeline::Timeline> = match &loaded_raw {
        Ok(Some(timeline)) if timeline.has_mapping() || timeline.has_gap() => {
            Some(timeline.clone())
        }
        _ => None,
    };
    // 回退原片：识别 pending 未完成切换并收束；禁止旧裁剪清单配新原片时间轴。
    if let Some(fallback) = manifest.fallback.clone() {
        if manifest.splicing.is_some() {
            tracing::warn!(
                session = %manifest.session_id,
                source = %source.display(),
                "回退清单仍携带裁剪回执，保留原件与清单待修复"
            );
            emit_incomplete_manifest_notice(db, &manifest, &source, Some("收尾清单字段冲突")).await;
            return Some((0, 0));
        }
        if fallback.state == FALLBACK_STATE_PENDING {
            if let Err(err) = &loaded_raw {
                tracing::warn!(
                    %err,
                    session = %manifest.session_id,
                    source = %source.display(),
                    "回退切换待确认但时间轴不可读，保留原件与清单待重试"
                );
                emit_incomplete_manifest_notice(db, &manifest, &source, Some("时间轴不可读")).await;
                return Some((0, 0));
            }
            let Some(previous) = fallback.previous_splicing.as_ref() else {
                tracing::warn!(
                    session = %manifest.session_id,
                    "回退清单缺少原裁剪回执，保留原件与清单待修复"
                );
                emit_incomplete_manifest_notice(
                    db,
                    &manifest,
                    &source,
                    Some("回退清单缺少原始指纹"),
                )
                .await;
                return Some((0, 0));
            };
            match loaded_timeline.as_ref() {
                Some(timeline) if timeline.has_splicing() => {
                    if let Err(err) =
                        splicing::verify_manifest(&source, session_id, timeline, previous, true)
                            .await
                    {
                        tracing::warn!(
                            %err,
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退切换前原件指纹校验失败，禁止误合并"
                        );
                        emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
                        return Some((0, 0));
                    }
                    let Some(mut raw_timeline) = timeline.raw_restored() else {
                        tracing::warn!(
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退切换无法还原原片时间轴，保留原件与清单待修复"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("无法还原原片时间轴"),
                        )
                        .await;
                        return Some((0, 0));
                    };
                    raw_timeline.set_internal_hits(Vec::new());
                    if !fallback.raw_timeline_sha256.is_empty()
                        && raw_timeline.mapping_sha256() != fallback.raw_timeline_sha256
                    {
                        tracing::warn!(
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退清单与原片时间轴摘要不一致，保留原件与清单待修复"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("原片时间轴与清单不一致"),
                        )
                        .await;
                        return Some((0, 0));
                    }
                    if let Err(err) = raw_timeline.save_snapshot(&source) {
                        tracing::warn!(
                            %err,
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退切换写入原片时间轴失败，保留原件与清单待重试"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("时间轴写入失败"),
                        )
                        .await;
                        return Some((0, 0));
                    }
                    loaded_timeline = Some(raw_timeline);
                }
                Some(timeline) => {
                    if !fallback.raw_timeline_sha256.is_empty()
                        && timeline.mapping_sha256() != fallback.raw_timeline_sha256
                    {
                        tracing::warn!(
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退切换中的原片时间轴摘要不一致，保留原件与清单待修复"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("原片时间轴与清单不一致"),
                        )
                        .await;
                        return Some((0, 0));
                    }
                }
                None => {
                    if fallback.raw_has_sidecar || manifest.timeline.is_some() {
                        tracing::warn!(
                            session = %manifest.session_id,
                            source = %source.display(),
                            "回退切换缺少原片时间轴，保留原件与清单待修复"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("缺少原片时间轴"),
                        )
                        .await;
                        return Some((0, 0));
                    }
                }
            }
            if let Some(slot) = manifest.fallback.as_mut() {
                slot.state = FALLBACK_STATE_APPLIED.to_string();
            }
            if let Err(err) = write_manifest(file, &manifest) {
                tracing::warn!(%err, file = %file.display(), "回退切换更新清单失败，保留原件待重试");
                emit_incomplete_manifest_notice(db, &manifest, &source, Some("清单写入失败")).await;
                return Some((0, 0));
            }
        } else if fallback.state == FALLBACK_STATE_APPLIED {
            if let Err(err) = &loaded_raw {
                tracing::warn!(
                    %err,
                    session = %manifest.session_id,
                    source = %source.display(),
                    "回退清单时间轴不可读，保留原件与清单待重试"
                );
                emit_incomplete_manifest_notice(db, &manifest, &source, Some("时间轴不可读")).await;
                return Some((0, 0));
            }
            if let Some(timeline) = loaded_timeline.as_ref() {
                if timeline.has_splicing()
                    || (!fallback.raw_timeline_sha256.is_empty()
                        && timeline.mapping_sha256() != fallback.raw_timeline_sha256)
                {
                    tracing::warn!(
                        session = %manifest.session_id,
                        source = %source.display(),
                        "旧裁剪时间轴与回退原片清单不匹配，禁止混合合并"
                    );
                    emit_incomplete_manifest_notice(
                        db,
                        &manifest,
                        &source,
                        Some("旧裁剪时间轴与回退清单冲突"),
                    )
                    .await;
                    return Some((0, 0));
                }
            } else if fallback.raw_has_sidecar || manifest.timeline.is_some() {
                tracing::warn!(
                    session = %manifest.session_id,
                    source = %source.display(),
                    "回退原片时间轴缺失，保留原件与清单待修复"
                );
                emit_incomplete_manifest_notice(db, &manifest, &source, Some("缺少原片时间轴"))
                    .await;
                return Some((0, 0));
            }
        } else {
            tracing::warn!(
                session = %manifest.session_id,
                state = %fallback.state,
                "回退清单状态不受支持，保留原件与清单待修复"
            );
            emit_incomplete_manifest_notice(db, &manifest, &source, Some("回退清单状态无效")).await;
            return Some((0, 0));
        }
        if let Some(previous) = manifest
            .fallback
            .as_ref()
            .and_then(|fallback| fallback.previous_splicing.as_ref())
        {
            let has_product = manifest_has_saved_product(&manifest);
            if let Err(err) = splicing::verify_originals(&source, previous, has_product).await {
                tracing::warn!(
                    %err,
                    session = %manifest.session_id,
                    source = %source.display(),
                    "回退原片恢复前原件指纹与清单不一致，禁止误合并"
                );
                emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
                let _ = write_manifest(file, &manifest);
                return Some((0, 0));
            }
        }
    }
    let mut splicing_prepared: Option<segment::Prepared> = None;
    let clip_has_final = |clip: &ManifestClip| {
        clip.final_path
            .as_deref()
            .map(Path::new)
            .is_some_and(|path| {
                path.metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
            })
    };
    let clip_has_source = |clip: &ManifestClip| {
        let planned = PathBuf::from(&clip.output);
        [PathBuf::from(&clip.path), planned]
            .into_iter()
            .any(|candidate| {
                if clip.final_path.as_deref() == candidate.to_str()
                    && candidate != Path::new(&clip.path)
                {
                    return false;
                }
                candidate
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
            })
    };
    if let Some(receipt) = manifest.splicing.clone() {
        let Some(timeline) = loaded_timeline.as_ref() else {
            tracing::warn!(
                session = %manifest.session_id,
                source = %source.display(),
                "裁剪清单缺少可用时间轴，保留原件与清单待重试"
            );
            emit_incomplete_manifest_notice(db, &manifest, &source, Some("裁剪清单缺少时间轴"))
                .await;
            return Some((0, 0));
        };
        let needs_merge = manifest
            .clips
            .iter()
            .any(|clip| !clip_has_final(clip) && !clip_has_source(clip));
        if let Err(err) =
            splicing::verify_manifest(&source, session_id, timeline, &receipt, needs_merge).await
        {
            tracing::warn!(
                %err,
                session = %manifest.session_id,
                source = %source.display(),
                "裁剪清单校验失败，保留原件与清单待重试"
            );
            emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
            return Some((0, 0));
        }
        if needs_merge {
            let build_result = if receipt.internal.is_empty() {
                segment::Prepared::build(&source, &receipt.cuts, &receipt.duplicate_parts).await
            } else {
                segment::Prepared::build_for_runs(
                    &source,
                    &receipt.cuts,
                    &receipt.duplicate_parts,
                    &receipt.internal,
                    &timeline
                        .runs()
                        .iter()
                        .map(|r| r.first_part)
                        .collect::<Vec<_>>(),
                )
                .await
            };
            let build_result = build_result.and_then(|prepared| {
                if !receipt.internal.is_empty()
                    && manifest
                        .clips
                        .iter()
                        .any(|clip| prepared.conflict_split(clip.start, clip.end))
                {
                    Err("片内修复与片段独立播放冲突，无法安全恢复".to_string())
                } else {
                    Ok(prepared)
                }
            });
            let built = match build_result {
                Ok(prepared) => Some(prepared),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        session = %manifest.session_id,
                        source = %source.display(),
                        "裁剪恢复准备失败，检查是否可回退原片"
                    );
                    if !manifest_has_saved_product(&manifest) {
                        let now = manifest
                            .clips
                            .last()
                            .map(|clip| clip.ended_at)
                            .unwrap_or_else(crate::db::now_ts);
                        match prepare_raw_fallback_from_manifest(&manifest, &source, timeline, now)
                            .await
                        {
                            Ok(plan) => {
                                match commit_raw_fallback_switch(file, &source, plan).await {
                                    Ok(switched) => {
                                        tracing::warn!(
                                            source = %source.display(),
                                            "裁剪恢复准备失败且尚无成品，已切换为原片计划"
                                        );
                                        manifest = switched.manifest;
                                        loaded_timeline = Some(switched.timeline);
                                    }
                                    Err(switch_err) => {
                                        tracing::warn!(
                                            %switch_err,
                                            session = %manifest.session_id,
                                            "回退原片切换失败，保留原件与清单待重试"
                                        );
                                        emit_incomplete_manifest_notice(
                                            db,
                                            &manifest,
                                            &source,
                                            Some(switch_err.as_str()),
                                        )
                                        .await;
                                        return Some((0, 0));
                                    }
                                }
                            }
                            Err(fallback_err) => {
                                tracing::warn!(
                                    %fallback_err,
                                    session = %manifest.session_id,
                                    source = %source.display(),
                                    "裁剪恢复失败且原件指纹不符，禁止误回退合并"
                                );
                                emit_incomplete_manifest_notice(
                                    db,
                                    &manifest,
                                    &source,
                                    Some(&fallback_err),
                                )
                                .await;
                                return Some((0, 0));
                            }
                        }
                    } else {
                        emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
                        return Some((0, 0));
                    }
                    None
                }
            };
            if manifest.splicing.is_some() {
                let Some(built) = built else {
                    return Some((0, 0));
                };
                let metas = built.metas();
                if let Err(err) = splicing::verify_retained(&receipt, &metas) {
                    tracing::warn!(
                        %err,
                        session = %manifest.session_id,
                        source = %source.display(),
                        "裁剪保留片与清单不一致，保留原件与清单待重试"
                    );
                    emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err)).await;
                    return Some((0, 0));
                }
                if receipt.retained.is_empty() {
                    if let Some(slot) = manifest.splicing.as_mut() {
                        slot.retained = metas;
                    }
                    if let Err(err) = write_manifest(file, &manifest) {
                        tracing::warn!(
                            %err,
                            file = %file.display(),
                            "记录裁剪保留片失败，保留原件待重试"
                        );
                        emit_incomplete_manifest_notice(
                            db,
                            &manifest,
                            &source,
                            Some("清单写入失败"),
                        )
                        .await;
                        return Some((0, 0));
                    }
                }
                splicing_prepared = Some(built);
            }
        }
    } else if loaded_timeline
        .as_ref()
        .is_some_and(|timeline| timeline.has_splicing())
    {
        tracing::warn!(
            session = %manifest.session_id,
            source = %source.display(),
            "时间轴含裁剪决定但清单没有裁剪回执，保留原件与清单待重试"
        );
        emit_incomplete_manifest_notice(
            db,
            &manifest,
            &source,
            Some("时间轴含裁剪决定但清单没有裁剪回执"),
        )
        .await;
        return Some((0, 0));
    }
    // 分组与起始片段号与 finalize_active 保持同一口径：v2 画质升档产生的
    // 续录会话可能早已归属某个 group_id 且起始 clip_index > 0，分段后崩溃恢复
    // 必须沿用原分组和原起始号，不能被 session_id / 0 覆盖（F-35）。
    let head = db.get_session(&manifest.session_id).ok().flatten();
    let group_id = head
        .as_ref()
        .and_then(|row| row.group_id.clone())
        .unwrap_or_else(|| manifest.session_id.clone());
    let base_clip_index = head
        .as_ref()
        .filter(|row| row.group_id.is_some())
        .map_or(0, |row| row.clip_index);
    let mut recovered = 0usize;
    let mut bytes = 0u64;
    let mut db_ok = true;
    // 断点录像的每个片段都要有实测时长；只有估算值时登记后仍保留清单待重试确认。
    let mut timing_ok = true;
    let mut index = 0usize;
    while index < manifest.clips.len() {
        let clip = manifest.clips[index].clone();
        let planned = PathBuf::from(&clip.output);
        // 先找源封装母带。清单里 path 记录的就是源封装（v1 清单则是旧的 mp4 成品）。
        let mut source_path: Option<PathBuf> = None;
        let mut source_size = 0i64;
        for candidate in [PathBuf::from(&clip.path), planned.clone()] {
            if clip.final_path.as_deref() == candidate.to_str()
                && candidate != Path::new(&clip.path)
            {
                continue;
            }
            if let Ok(meta) = tokio::fs::metadata(&candidate).await {
                if meta.is_file() && meta.len() > 0 {
                    tracing::warn!(
                        session = %manifest.session_id,
                        clip = index,
                        file = %candidate.display(),
                        "发现已生成的片段源封装，直接沿用"
                    );
                    source_path = Some(candidate);
                    source_size = meta.len() as i64;
                    break;
                }
            }
        }

        let mut final_path = clip
            .final_path
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0));
        // 清单里已有 final_path 时，保留上次后处理结果；失败也要保留 failed，
        // 不能在恢复时被误标成 done。
        let mut post_state = clip
            .post_state
            .clone()
            .unwrap_or_else(|| crate::post::STATE_DONE.to_string());
        let mut post_error = clip.post_error.clone();
        let mut delete_source = source_path.clone().filter(|src| {
            manifest.post.delete_source
                && manifest.post.mode == crate::settings::POST_MODE_CONVERT
                && post_state == crate::post::STATE_DONE
                && final_path.as_ref().is_some_and(|target| target != src)
        });

        if source_size <= 0 && final_path.is_none() {
            let (target, got) = if manifest.splicing.is_some() {
                let Some(prepared) = splicing_prepared.as_ref() else {
                    tracing::warn!(
                        session = %manifest.session_id,
                        clip = index,
                        file = %planned.display(),
                        "裁剪恢复缺少 Prepared 保留片，保留原件与清单待重试"
                    );
                    db_ok = false;
                    let _ = write_manifest(file, &manifest);
                    index += 1;
                    continue;
                };
                let result = finish_range_with_prepared(
                    &source,
                    &planned,
                    clip.start,
                    clip.end,
                    Some(prepared),
                    Some(&mut manifest),
                )
                .await;
                if result.1 <= 0 && !manifest_has_saved_product(&manifest) {
                    let Some(timeline) = loaded_timeline.as_ref() else {
                        tracing::warn!(
                            session = %manifest.session_id,
                            clip = index,
                            "裁剪恢复合并失败且缺少时间轴，保留原件与清单待重试"
                        );
                        db_ok = false;
                        let _ = write_manifest(file, &manifest);
                        index += 1;
                        continue;
                    };
                    let now = manifest
                        .clips
                        .last()
                        .map(|clip| clip.ended_at)
                        .unwrap_or_else(crate::db::now_ts);
                    match prepare_raw_fallback_from_manifest(&manifest, &source, timeline, now)
                        .await
                    {
                        Ok(plan) => match commit_raw_fallback_switch(file, &source, plan).await {
                            Ok(switched) => {
                                tracing::warn!(
                                    clip = index,
                                    file = %planned.display(),
                                    "裁剪恢复合并失败且尚无成品，已回退原片重新合并"
                                );
                                manifest = switched.manifest;
                                loaded_timeline = Some(switched.timeline);
                                splicing_prepared = None;
                                recovered = 0;
                                bytes = 0;
                                db_ok = true;
                                timing_ok = true;
                                index = 0;
                                continue;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    %err,
                                    session = %manifest.session_id,
                                    clip = index,
                                    "裁剪恢复合并失败后回退切换失败，保留原件与清单待重试"
                                );
                                // 切换可能已把 pending 清单写到磁盘；重新读取盘上状态，
                                // 绝不能用旧裁剪清单覆盖，也停止本次合并与清理。
                                if let Ok(on_disk) = read_manifest(file) {
                                    manifest = on_disk;
                                }
                                db_ok = false;
                                emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err))
                                    .await;
                                break;
                            }
                        },
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                session = %manifest.session_id,
                                clip = index,
                                "裁剪恢复合并失败且原件指纹不符，禁止误回退合并"
                            );
                            db_ok = false;
                            emit_incomplete_manifest_notice(db, &manifest, &source, Some(&err))
                                .await;
                            break;
                        }
                    }
                }
                result
            } else if manifest.status == "aborted" && manifest.reason == "app_exit" {
                match segment::recover_interrupted_range(
                    &source, &planned, clip.start, clip.end, soop,
                )
                .await
                {
                    Ok((target, bytes)) => (target, bytes as i64),
                    Err(err) => {
                        tracing::warn!(%err, clip = index, "中断录像未通过恢复校验，保留分片");
                        manifest.clips[index].post_error = Some(err);
                        let _ = write_manifest(file, &manifest);
                        db_ok = false;
                        index += 1;
                        continue;
                    }
                }
            } else {
                finish_range(&source, &planned, clip.start, clip.end, soop).await
            };
            if got > 0 {
                source_path = Some(target);
            }
        }
        if final_path.is_none() {
            let Some(src) = source_path.as_deref() else {
                tracing::warn!(
                    session = %manifest.session_id,
                    clip = index,
                    file = %planned.display(),
                    "分割恢复失败：没有可用分片，继续尝试后续片段"
                );
                db_ok = false;
                let _ = write_manifest(file, &manifest);
                index += 1;
                continue;
            };
            // 崩溃可能发生在「母带已合并、后处理还没跑完」之间：从源重新执行。
            // 把索引留在最后，任务中心仍能解析片段号；前面加随机段避免跨重启
            // 用同一个 ID 覆写旧的失败历史。
            let task_id = format!(
                "auto:{}:manifest:{}:{index}",
                manifest.session_id,
                uuid::Uuid::new_v4()
            );
            // 恢复没有 AppHandle，post::run 不会经 Jobs 写入任务历史。仅在真正
            // 重跑时登记新尝试，用清单里的稳定片段 ID，沿用成品时不刷新失败时间。
            let attempt = omnirec_ipc::TaskRecord {
                id: task_id.clone(),
                kind: "post".into(),
                title: src
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                detail: Some(manifest.post.mode.clone()),
                state: "running".into(),
                stage: Some("post".into()),
                percent: 0,
                message: None,
                session_id: Some(clip.id.clone()),
                room_id: Some(manifest.room_id.clone()),
                started_at: crate::db::now_ts(),
                queued_at: None,
                started_running_at: None,
                finished_at: None,
            };
            if let Err(err) = db.task_start(&attempt) {
                tracing::warn!(%err, clip = index, "登记恢复后处理任务失败");
            }
            let outcome =
                crate::post::run(&task_id, &manifest.session_id, src, &manifest.post, None).await;
            if let Err(err) = db.task_finish(
                &task_id,
                &outcome.state,
                outcome.error.as_deref(),
                crate::db::now_ts(),
                None,
            ) {
                tracing::warn!(%err, clip = index, "登记恢复后处理任务结果失败");
            }
            post_state = outcome.state;
            post_error = outcome.error;
            delete_source = outcome.delete_source;
            final_path = Some(outcome.path);
        }
        let Some(final_path) = final_path else {
            db_ok = false;
            index += 1;
            continue;
        };
        let size = tokio::fs::metadata(&final_path)
            .await
            .ok()
            .filter(|m| m.is_file())
            .map(|meta| meta.len() as i64)
            .unwrap_or(0);
        if size <= 0 {
            tracing::warn!(
                session = %manifest.session_id,
                clip = index,
                file = %final_path.display(),
                "分割恢复失败：最终成品为空，继续尝试后续片段"
            );
            db_ok = false;
            let _ = write_manifest(file, &manifest);
            index += 1;
            continue;
        }

        if let Some(plan) = manifest.split_plan.as_ref().filter(|plan| plan.soop) {
            note_soop_size(
                db,
                &manifest.session_id,
                index,
                plan.max_size,
                source_size,
                size,
            );
        }
        if let Some(original) = source_path.as_deref() {
            if let Err(err) = internal_finalize::note_product(&mut manifest, original).await {
                tracing::warn!(%err,"恢复成片身份登记失败，保留原件");
                return Some((0, 0));
            }
        }
        if let Err(err) = internal_finalize::note_product(&mut manifest, &final_path).await {
            tracing::warn!(%err,"恢复最终文件身份登记失败，保留原件");
            return Some((0, 0));
        }
        manifest.clips[index].path = source_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| clip.path.clone());
        manifest.clips[index].final_path = Some(final_path.display().to_string());
        manifest.clips[index].post_state = Some(post_state.clone());
        manifest.clips[index].post_error = post_error.clone();
        manifest.rendered = index + 1;
        if let Err(err) = write_manifest(file, &manifest) {
            tracing::warn!(%err, file = %file.display(), "更新分割恢复清单失败");
            db_ok = false;
            index += 1;
            continue;
        }

        let existing = match db.get_session(&clip.id) {
            Ok(existing) => existing,
            Err(err) => {
                tracing::warn!(%err, id = %clip.id, "恢复片段时读取数据库失败");
                db_ok = false;
                index += 1;
                continue;
            }
        };
        let (measured_duration, measured_video_size) =
            crate::post::probe_media_duration_and_size(&final_path).await;
        let replace_video_size = manifest.clips.len() > 1
            || manifest.post.mode == crate::settings::POST_MODE_CUSTOM
            || size <= 0;
        // 有缺口时禁止用墙钟差补时长：实测不可用就按有效区间窗口估算并标明待确认。
        let media_window = manifest
            .timeline
            .as_ref()
            .and_then(|state| state.clip_windows.get(index).copied());
        if manifest.timeline.is_some() && measured_duration.is_none() {
            timing_ok = false;
        }
        let effective_duration = if manifest.timeline.is_some() {
            corrected_clip_duration(measured_duration, media_window)
        } else {
            measured_duration
        };
        let source_text = source_path.as_ref().map(|path| path.display().to_string());
        let clip_quality = if manifest.clips.len() > 1 {
            resolve_clip_quality(
                &manifest.quality_history,
                clip.started_at,
                clip.ended_at,
                manifest.quality.as_deref(),
            )
        } else {
            manifest.quality.clone()
        };
        let db_result = if let Some(existing) = existing.as_ref() {
            // 已分组的首片沿用开录时的交接标记，清单首片的空切分原因不能抹掉 quality_upgrade。
            // 未分组的首片和后续切片仍须补齐分组及片号。
            let grouped_head =
                index == 0 && clip.id == manifest.session_id && existing.group_id.is_some();
            if manifest.clips.len() > 1 && !grouped_head {
                let clip_index = base_clip_index.saturating_add(index as i64);
                if let Err(err) =
                    db.set_session_group(&clip.id, &group_id, clip_index, clip.reason.as_deref())
                {
                    tracing::warn!(%err, id = %clip.id, clip = index, "恢复片段分组失败");
                    db_ok = false;
                    index += 1;
                    continue;
                }
            }
            let mut count = existing.danmaku_count;
            let mut danmaku_path = existing.danmaku_path.clone();
            // In a split recording the original track can still span all clips.
            // Only a single-clip receipt unambiguously owns the complete writer track.
            // 断点录像不走这里：统一由 recover_split_tracks 先校正再统计，避免拿原始时间生成 ASS。
            if manifest.clips.len() == 1 && manifest.timeline.is_none() {
                if let Some(track) = existing.danmaku_path.as_deref().map(Path::new) {
                    match crate::postprocess::recovered_chat_count(track) {
                        Ok(n) => {
                            count = n;
                            if n > 0
                                && !(manifest.status == "failed"
                                    && manifest.reason == "finalize_failed")
                                && ((auto_ass && manifest.status == "finished")
                                    || track.with_extension("ass").is_file())
                            {
                                if let Err(err) = crate::postprocess::recover_danmaku_ass(track, n)
                                {
                                    tracing::warn!(%err, "恢复弹幕字幕失败，保留清单重试");
                                    post_error = Some(format!(
                                        "{}恢复弹幕字幕失败：{err}",
                                        post_error
                                            .as_ref()
                                            .map(|s| format!("{s}；"))
                                            .unwrap_or_default()
                                    ));
                                    db_ok = false;
                                }
                            }
                        }
                        Err(err)
                            if err.kind() == std::io::ErrorKind::NotFound
                                && track.parent().is_some_and(Path::is_dir) =>
                        {
                            // 父目录在线而 .jsonl 确实已缺失（如用户手动删除或退出时清理了 0 字节空弹幕）：
                            // 清空失效路径并按 0 条放行，避免收尾清单永不清零并反复触发恢复。
                            tracing::warn!(
                                path = %track.display(),
                                "弹幕文件已缺失，跳过弹幕恢复并继续完成收尾"
                            );
                            count = 0;
                            danmaku_path = None;
                        }
                        Err(err) => {
                            tracing::warn!(%err, "读取弹幕文件失败，保留清单重试");
                            post_error = Some(format!(
                                "{}恢复弹幕字幕失败：{err}",
                                post_error
                                    .as_ref()
                                    .map(|s| format!("{s}；"))
                                    .unwrap_or_default()
                            ));
                            db_ok = false;
                        }
                    }
                }
            }
            db.finish_session_with_post_and_video(
                &clip.id,
                &manifest.status,
                &manifest.reason,
                clip.ended_at,
                &final_path.display().to_string(),
                size,
                source_text.as_deref().or(existing.source_path.as_deref()),
                &manifest.post.mode,
                &post_state,
                existing.source_deleted,
                post_error.as_deref(),
                danmaku_path.as_deref(),
                count,
                manifest.error.as_deref(),
                effective_duration,
                measured_video_size,
                replace_video_size,
            )
            .and_then(|()| {
                if manifest.clips.len() > 1 {
                    db.set_session_quality_label(&clip.id, clip_quality.as_deref())
                } else {
                    Ok(())
                }
            })
        } else {
            let session = RecordSession {
                id: clip.id.clone(),
                room_id: manifest.room_id.clone(),
                started_at: clip.started_at,
                ended_at: Some(clip.ended_at),
                status: manifest.status.clone(),
                media_kind: omnirec_ipc::MediaKind::Recording,
                reason: Some(manifest.reason.clone()),
                file_path: Some(final_path.display().to_string()),
                file_size: size,
                // 断点录像用实测或有效区间估算；旧的无缺口清单保留墙钟兜底。
                duration_ms: effective_duration
                    .unwrap_or_else(|| (clip.ended_at - clip.started_at).max(0) * 1000),
                quality: clip_quality,
                video_width: measured_video_size.map(|(w, _)| w),
                video_height: measured_video_size.map(|(_, h)| h),
                output_mixed_dimensions: None,
                quality_history: manifest.quality_history.clone(),
                line: manifest.line.clone(),
                error: manifest.error.clone(),
                danmaku_path: None,
                danmaku_count: 0,
                source_path: source_text.clone(),
                post_mode: manifest.post.mode.clone(),
                post_state: post_state.clone(),
                source_deleted: false,
                post_error: post_error.clone(),
                burn_path: None,
                burn_state: "none".into(),
                burn_error: None,
                group_id: None,
                clip_index: 0,
            };
            let clip_index = base_clip_index.saturating_add(index as i64);
            let manifest_ids: Vec<String> = manifest.clips.iter().map(|c| c.id.clone()).collect();
            if index > 0 {
                let _ = db.shift_group_clip_indices_if_needed(
                    &group_id,
                    base_clip_index,
                    manifest.clips.len().saturating_sub(1) as i64,
                    &manifest_ids,
                );
            }
            // 首片段行不存在通常意味着数据库被重建过；create_clip 会补上
            // group_id/clip_index，finish_session_with_post 对不存在的行是静默 0 行更新。
            db.create_clip(&session, &group_id, clip_index, clip.reason.as_deref())
        };
        match db_result {
            Ok(()) => {
                if let Err(err) = db.bind_split_post_task(&manifest.session_id, index, &clip.id) {
                    tracing::warn!(%err, clip = index, "恢复片段后处理任务归属失败");
                }
                // 清单恢复沿用原登记的删除状态，无法定位源文件不等于已经移入回收站。
                delete_source_after_commit(db, &clip.id, delete_source.as_deref()).await;
            }
            Err(err) => {
                db_ok = false;
                tracing::warn!(%err, clip = index, "恢复片段历史失败");
                index += 1;
                continue;
            }
        }
        if soop || (manifest.status == "aborted" && manifest.reason == "app_exit") {
            let result = register_originals(db, &source, &clip).await;
            if let Err(err) = result {
                db_ok = false;
                tracing::warn!(%err, clip = index, "恢复副本登记失败，保留原分片与清单重试");
                index += 1;
                continue;
            }
        }
        if manifest.splicing.is_none() {
            remove_range_parts(&source, clip.start, clip.end).await;
        }
        recovered += 1;
        bytes += size as u64;
        index += 1;
    }

    let mut tracks_ok = true;
    let tracks_needed = manifest.timeline.is_some()
        || manifest.clips.len() > 1
        || chat_tracks::exists(&source)
        || source.with_extension("jsonl").is_file();
    if recovered == manifest.clips.len() && db_ok && tracks_needed {
        // 弹幕校正依赖时间轴而不是测时工具：时长待确认时也先完成校正与切分。
        if let Err(err) =
            recover_split_tracks(db, &mut manifest, file, auto_ass, loaded_timeline.as_ref()).await
        {
            tracing::warn!(%err, "弹幕轨恢复未完成，保留清单与原轨以便重试");
            tracks_ok = false;
        }
    }
    if manifest.timeline.is_some() && !timing_ok {
        // 先保全并登记可播放的视频与估算时长，清单和时间轴留待工具可用时重试实测。
        db_ok = false;
        tracing::warn!(
            session = %manifest.session_id,
            "断点录像时长只有有效区间估算，保留清单待重试确认"
        );
    }
    db_ok = db_ok && tracks_ok;
    let continuation_retained = manifest
        .retained
        .map(crate::db::RetainedCounts::normalized)
        .unwrap_or_default();
    let report_retained = internal_finalize::report_retained_counts(
        manifest.internal_summary.as_ref(),
        manifest.retained,
        manifest
            .fallback
            .as_ref()
            .and_then(|fallback| fallback.previous_splicing.as_ref()),
    );
    let fallback_used = manifest.fallback.is_some()
        || manifest.suspected_overlap
        || !continuation_retained.is_empty();
    if recovered == manifest.clips.len() && db_ok {
        if !report_retained.is_empty() {
            if let Err(err) = db.record_session_retained(&manifest.session_id, report_retained) {
                tracing::warn!(%err, "重复保留分类结果写入失败，保留清单待补发");
                let _ = write_manifest(file, &manifest);
                return Some((recovered, bytes));
            }
        }
        let mut internal_notice_sent = false;
        let has_internal_result = manifest.internal_summary.is_some()
            || manifest
                .splicing
                .as_ref()
                .is_some_and(|receipt| !receipt.internal.is_empty());
        if has_internal_result {
            let internal_legacy_overlap = internal_finalize::legacy_overlap_warning(&manifest);
            match internal_finalize::emit_repair_summary(db, &manifest, internal_legacy_overlap) {
                Ok(emitted) => internal_notice_sent = emitted,
                Err(err) => {
                    tracing::warn!(%err, "片内修复结果事件写入失败，保留清单待补发");
                    let _ = write_manifest(file, &manifest);
                    return Some((recovered, bytes));
                }
            }
        }
        if fallback_used && !internal_notice_sent {
            let notice_result =
                match internal_finalize::retained_notice_message(continuation_retained) {
                    Some(message) => emit_finalize_notice_with_message(
                        db,
                        &manifest.session_id,
                        Some(&manifest.room_id),
                        FinalizeNoticeKind::FallbackSuccess,
                        message,
                    ),
                    None => emit_finalize_notice(
                        db,
                        &manifest.session_id,
                        Some(&manifest.room_id),
                        FinalizeNoticeKind::FallbackSuccess,
                        true,
                        None,
                    ),
                };
            if let Err(err) = notice_result {
                tracing::warn!(%err, "可能重复提示写入失败，保留清单待补发");
                let _ = write_manifest(file, &manifest);
                return Some((recovered, bytes));
            }
        }
        if let Some(state) = manifest.timeline.as_mut() {
            state.duration_measured = true;
        }
        if manifest.splicing.is_some() {
            // 裁剪恢复：所有片段登记、弹幕与实测确认全部成功后才清理原件
            // （含被跳过的纯重复分片）；中途失败或待重试时原件完整保留。
            remove_all_parts(&source).await;
        }
        match complete_split_manifest(db, file, &mut manifest) {
            Ok(()) => {
                if let Err(err) = reconcile_recovered_finalize_manifest(db, &manifest).await {
                    tracing::warn!(%err, "修正恢复成功的收尾失败场次失败");
                }
            }
            Err(err) => tracing::warn!(%err, "完成清单清理失败"),
        }
    } else {
        // 保留完整状态与回退标志，失败提示按会话和事件类型去重补发。
        manifest.completed = false;
        let _ = write_manifest(file, &manifest);
        emit_incomplete_manifest_notice(db, &manifest, &source, manifest.error.as_deref()).await;
    }
    tracing::info!(
        session = %manifest.session_id,
        clips = recovered,
        total = manifest.clips.len(),
        bytes,
        db_ok,
        "按分割清单恢复崩溃收尾"
    );
    Some((recovered, bytes))
}

#[cfg(test)]
pub(crate) async fn recover_parts(db: &Db, deferred: &HashSet<String>) -> (usize, u64) {
    let (recovered, bytes, _) = recover_parts_with_changes(db, deferred).await;
    (recovered, bytes)
}

/// 启动时恢复上次崩溃留下的分片。单独记录状态变化，避免把纯校正计作新成片。
///
/// 在 close_orphan_sessions 之后调用（I2）：崩溃会话已被标成 aborted，
/// 先处理有清单的场次，再逐页检查其余失败或中止记录。
/// 由 state.rs 放在后台任务里跑，不挡窗口出现。
pub(crate) async fn recover_parts_with_changes(
    db: &Db,
    deferred: &HashSet<String>,
) -> (usize, u64, bool) {
    let mut recovered = 0usize;
    let mut bytes = 0u64;
    let mut changed = false;
    let mut handled = deferred.clone();
    let settings = crate::settings::load(db);
    let post = crate::post::PostConfig::from_settings(&settings);
    let rows = match db.manifest_sessions() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(%err, "读取分割清单失败");
            return (0, 0, false);
        }
    };
    for (id, file) in rows {
        match db.session_group_ids(&id) {
            Ok(group) => handled.extend(group),
            Err(err) => {
                tracing::warn!(%err, "查询待恢复分组失败");
                return (recovered, bytes, changed);
            }
        }
        if deferred.contains(&id) || !Path::new(&file).is_absolute() {
            continue;
        }
        let Ok(_media) = db.use_media(&id) else {
            continue;
        };
        let Ok(auto_ass) = db.session_auto_ass(&id) else {
            continue;
        };
        let Ok(_lease) = acquire_finalize_retry(&file) else {
            continue;
        };
        if let Some((count, size)) =
            recover_split_manifest(db, Path::new(&file), &id, auto_ass).await
        {
            recovered += count;
            bytes += size;
            // 已完成清单只需清理和校正，不会再次生成文件。
            changed |= count > 0
                || db
                    .split_manifest_owner(&id)
                    .is_ok_and(|owner| owner.is_none_or(|(pending, _)| pending != id));
        } else if let Err(err) = db.mark_manifest_unreadable(&id, &file) {
            tracing::warn!(%err, %id, "无法记录清单读取错误");
        }
    }

    // Only terminal sessions are eligible. The monitor can already be starting new recordings.
    let mut cursor = None;
    loop {
        let rows = match db.unfinished_sessions(cursor.as_deref()) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(%err, "读取待恢复会话失败");
                break;
            }
        };
        let Some((last, _)) = rows.last() else {
            break;
        };
        cursor = Some(last.clone());
        for (id, file) in rows {
            if handled.contains(&id) || !Path::new(&file).is_absolute() {
                continue;
            }
            let Ok(_media) = db.use_media(&id) else {
                continue;
            };
            let Ok(auto_ass) = db.session_auto_ass(&id) else {
                continue;
            };
            match recover_terminal_session(db, &id, Path::new(&file), &post, auto_ass).await {
                Ok(Some((count, size))) => {
                    recovered += count;
                    bytes += size;
                    changed = true;
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, %id, "恢复录像失败，保留记录重试"),
            }
        }
    }
    (recovered, bytes, changed)
}

/// Use the same durable output receipt as split finalization, including after a database error.
async fn recover_terminal_session(
    db: &Db,
    id: &str,
    path: &Path,
    post: &crate::post::PostConfig,
    auto_ass: bool,
) -> Result<Option<(usize, u64)>, AppError> {
    let Some(session) = db.get_session(id)? else {
        return Ok(None);
    };
    let parts = segment::collect_parts(path);
    let complete = path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
    let registered = session.file_size > 0
        && matches!(
            session.post_state.as_str(),
            crate::post::STATE_DONE | crate::post::STATE_FAILED | crate::post::STATE_CANCELLED
        );
    let old_chat = match session.danmaku_path.as_deref().map(Path::new) {
        Some(track)
            if parts.is_empty()
                && complete
                && registered
                && session.reason.as_deref() == Some("app_exit")
                && track.is_file()
                && (session.danmaku_count == 0
                    // 已登记的中断场次只修复实际存在的残缺旧字幕。
                    || (track.with_extension("ass").is_file()
                        && crate::postprocess::ass_needs_recovery(track, session.danmaku_count)?)) =>
        {
            db.session_group_ids(id)?.len() == 1
                && crate::postprocess::recovered_chat_count(track)? > 0
        }
        _ => false,
    };
    if parts.is_empty() && (!complete || (registered && !old_chat)) {
        if complete
            && session.status == "failed"
            && session.reason.as_deref() == Some("finalize_failed")
            && reconcile_recovered_finalize(db, id).await? > 0
        {
            return Ok(Some((0, 0)));
        }
        return Ok(None);
    }
    let file = manifest_path(path);
    let file_name = file.to_string_lossy();
    let _lease = acquire_finalize_retry(&file_name)?;
    if file.try_exists()? {
        let existing = read_manifest(&file).map_err(AppError::Internal)?;
        if existing.session_id != id {
            return Err(AppError::User("同名清单属于其他场次".into()));
        }
        if !internal_finalize::manifest_version_supported(&existing)
            || !internal_finalize::manifest_internal_consistent(&existing)
        {
            return Err(AppError::User("同名清单版本不受支持，已保留原件".into()));
        }
    } else {
        let already_done = complete && registered;
        let original = path.display().to_string();
        // 有断点时间轴旁挂时按 v4 清单恢复：时长以有效区间/实测为准，弹幕按有效时间校正。
        // 旁挂损坏也走 v4：保留原件与清单、时长标待确认，绝不退回墙钟差或错误平移弹幕。
        let sidecar_exists = timeline::timeline_path(path).try_exists().unwrap_or(false);
        let gap_loaded = timeline::Timeline::load(path);
        let corrupt_sidecar = gap_loaded.is_err();
        if let Err(err) = &gap_loaded {
            tracing::warn!(%err, source = %path.display(), "时间轴旁挂损坏，先保全媒体与原始弹幕待重试");
        }
        let mut loaded_timeline = gap_loaded.ok().flatten();
        if let Some(timeline) = loaded_timeline.as_ref() {
            if !timeline.session_id().is_empty() && timeline.session_id() != id {
                tracing::warn!(
                    source = %path.display(),
                    session_id = id,
                    "时间轴会话与待恢复场次不一致，保留原件与时间轴待处理"
                );
                return Ok(None);
            }
        }
        // 仅封口后留有本场完整进程、分片和弹幕依据的任务能首次扫描。
        // 既有清单和已发布文件不会走这条路径。
        let mut recovered_summary = None;
        let mut pending_only = false;
        if let Some(tl) = loaded_timeline.as_mut() {
            if let Some(pending) = tl.pending_scan.take() {
                if complete
                    || registered
                    || tl.session_id() != id
                    || pending.parts.is_empty()
                    || pending.parts != scan_part_metas(path)
                    || tl.duration_ms() <= 0
                    || pending.chat != chat_tracks::exists(path)
                    || (!pending.chat && path.with_extension("jsonl").is_file())
                {
                    tracing::warn!(session_id = id, "封口记录与现场不一致，保留原件");
                    return Ok(None);
                }
                let _budget = MERGES.acquire().await.expect("合并队列不关闭");
                let discovery = internal_finalize::discover(
                    path,
                    tl,
                    tl.cuts(),
                    tl.duplicate_parts(),
                    pending.chat,
                    true,
                    |_, _| {},
                )
                .await;
                if crate::process::shutting_down()
                    || crate::process::probes_stopped()
                    || pending.parts != scan_part_metas(path)
                {
                    return Ok(None);
                }
                let summary = internal_finalize::InternalRepairSummary {
                    protected: discovery.protected,
                    protected_unverified: discovery.protected_unverified,
                    unsafe_count: discovery.unsafe_count,
                    scan_incomplete: discovery.scan_incomplete,
                    ..Default::default()
                };
                recovered_summary = summary
                    .is_reportable(discovery.hits.len())
                    .then_some(summary);
                tl.set_internal_hits(discovery.hits);
                pending_only = !tl.has_mapping();
                tl.save_snapshot(path)?;
            }
        }
        let mut gap_timeline =
            loaded_timeline.filter(|timeline| timeline.has_mapping() && timeline.duration_ms() > 0);
        let mut recovered_retained = crate::db::RetainedCounts::default();
        // 在清单尚未建立时重启，也要先复核新弹幕。已发布或已有清单时沿用原裁剪结果。
        if !complete && !parts.is_empty() {
            if let Some(tl) = gap_timeline.as_mut().filter(|t| t.has_splicing()) {
                if chat_tracks::recover_input(path, id, Some(tl))? {
                    let cuts_before = tl.cuts().to_vec();
                    let dups_before = tl.duplicate_parts().to_vec();
                    chat_tracks::protect(path, tl).await?;
                    let cancelled = internal_finalize::count_cancelled_splicing(
                        &cuts_before,
                        tl.cuts(),
                        &dups_before,
                        tl.duplicate_parts(),
                    );
                    if cancelled > 0 {
                        recovered_retained.add_chat(cancelled);
                    }
                    tl.save_snapshot(path)?;
                }
            }
        }
        let splicing_receipt = match gap_timeline
            .as_ref()
            .filter(|timeline| timeline.has_splicing())
        {
            Some(timeline) => match splicing::receipt_from_timeline(path, id, timeline).await {
                Ok(receipt) => Some(receipt),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        source = %path.display(),
                        "无法从时间轴生成裁剪回执，保留原件与时间轴待重试"
                    );
                    return Ok(None);
                }
            },
            None => None,
        };
        let master_exists = path.with_extension("jsonl").is_file()
            || session
                .danmaku_path
                .as_deref()
                .is_some_and(|track| Path::new(track).is_file());
        let clip = ManifestClip {
            id: id.into(),
            output: path.display().to_string(),
            path: if already_done {
                session.source_path.clone().unwrap_or(original)
            } else {
                original
            },
            final_path: already_done.then(|| path.display().to_string()),
            post_state: already_done.then(|| session.post_state.clone()),
            post_error: session.post_error.clone(),
            start: 0,
            end: None,
            reason: None,
            started_at: session.started_at,
            ended_at: session.ended_at.unwrap_or(session.started_at),
        };
        let (version, timeline_receipt, writer_started_ms, danmaku_windows) =
            match gap_timeline.as_ref() {
                Some(timeline) => {
                    let total = timeline.duration_ms();
                    (
                        4u8,
                        Some(ManifestTimeline {
                            duration_ms: total,
                            clip_windows: vec![(0, total)],
                            danmaku_calibrated: timeline.is_calibrated(),
                            tracks_ready: false,
                            duration_measured: false,
                        }),
                        // 仅表示存在弹幕轨；断点路径按有效媒体窗口处理，不用墙钟起点偏移。
                        master_exists.then_some(0),
                        vec![(0, total)],
                    )
                }
                None if corrupt_sidecar || (sidecar_exists && !pending_only) => (
                    4u8,
                    Some(ManifestTimeline {
                        // 时长未知：保留 0 并标待确认，依赖时间轴的弹幕步骤暂缓。
                        duration_ms: 0,
                        clip_windows: vec![(0, 0)],
                        danmaku_calibrated: false,
                        tracks_ready: false,
                        duration_measured: false,
                    }),
                    master_exists.then_some(0),
                    vec![(0, 0)],
                ),
                None => (2u8, None, None, Vec::new()),
            };
        let has_internal_receipt = splicing_receipt
            .as_ref()
            .is_some_and(|receipt| !receipt.internal.is_empty());
        let manifest = SplitManifest {
            writer_started_ms,
            danmaku_windows,
            version: if has_internal_receipt || recovered_summary.is_some() {
                6
            } else if splicing_receipt.is_some() {
                5
            } else {
                version
            },
            session_id: id.into(),
            room_id: session.room_id,
            source: path.display().to_string(),
            status: session.status,
            reason: session.reason.unwrap_or_default(),
            error: session.error,
            quality: session.quality,
            quality_history: session.quality_history,
            line: session.line,
            post: if already_done {
                crate::post::PostConfig {
                    mode: session.post_mode,
                    delete_source: false,
                    ..post.clone()
                }
            } else {
                post.clone()
            },
            clips: vec![clip],
            rendered: 0,
            completed: false,
            timeline: timeline_receipt,
            splicing: splicing_receipt,
            split_plan: None,
            suspected_overlap: !recovered_retained.is_empty(),
            retained: (!recovered_retained.is_empty()).then_some(recovered_retained),
            fallback: None,
            internal_summary: recovered_summary.or_else(|| {
                has_internal_receipt.then(internal_finalize::InternalRepairSummary::default)
            }),
        };
        write_manifest(&file, &manifest).map_err(AppError::Internal)?;
    }
    db.set_split_manifest(id, Some(&file_name))?;
    Ok(recover_split_manifest(db, &file, id, auto_ass).await)
}

fn emit_notice(
    app: &AppHandle,
    kind: &str,
    room_id: &str,
    host_name: &str,
    detail: Option<String>,
) {
    let notice = AppNotice {
        kind: kind.to_string(),
        room_id: room_id.to_string(),
        host_name: host_name.to_string(),
        detail,
        suppress: false,
        ..Default::default()
    };
    let _ = app.emit(EVENT_APP_NOTICE, notice);
}

/// 同场换段/主动接管共用的通知开关判定：只在通知开启且画质或目标实际变化时发一次。
fn emit_quality_switch_notice(
    app: &AppHandle,
    room_id: &str,
    previous: &Active,
    notify_live: bool,
    actual_qn: u32,
    target_qn: u32,
    new_quality: &str,
) {
    if !notify_live
        || trusted_quality_qn(actual_qn).is_none()
        || trusted_quality_qn(previous.qn).is_none()
        || (previous.qn == actual_qn && previous.target_qn == target_qn)
    {
        return;
    }
    let kind = if matches!(target_qn, 0 | 40000) {
        crate::platform::compare_quality(
            &previous.platform,
            &previous.quality_ranks,
            actual_qn,
            previous.qn,
        )
        .map(|x| {
            if x.is_lt() {
                "quality_fallback"
            } else {
                "quality_upgraded"
            }
        })
    } else if actual_qn == target_qn && previous.target_qn == target_qn {
        Some("quality_upgraded")
    } else if actual_qn != target_qn {
        crate::platform::compare_quality(
            &previous.platform,
            &previous.quality_ranks,
            actual_qn,
            target_qn,
        )
        .map(|x| {
            if x.is_gt() {
                "quality_above"
            } else {
                "quality_fallback"
            }
        })
    } else {
        None
    };
    if let Some(kind) = kind {
        emit_notice(
            app,
            kind,
            room_id,
            &previous.host_name,
            Some(format!("{} → {}", previous.recording.quality, new_quality)),
        );
    }
}

/// 只有分辨率、没有平台 qn 时，把高度折算到统一档位。
///
/// 不能直接用 `height * 10`：1080p 会变成 10800，比「原画 10000」还高，
/// 用户显式选 250/400 时会被误判成超档。这里只做保守映射，宁可低估。
fn qn_from_height(height: u32) -> u32 {
    match height {
        h if h >= 2160 => crate::settings::RECORD_QN_HIGHEST,
        h if h >= 1440 => 10_000,
        h if h >= 1080 => 250,
        h if h >= 720 => 150,
        _ => 80,
    }
}

/// 已确认候选的编码短码；未知编码按缺证据处理，不伪造为实际编码。
fn candidate_codec_string(codec: Option<Codec>) -> Option<String> {
    codec
        .filter(|codec| *codec != Codec::Unknown)
        .map(|codec| codec.as_str().to_string())
}

/// 候选画质：平台 qn 优先；没有 qn 的平台（或字段缺失）退回分辨率。
fn candidate_qn(candidate: &StreamCandidate) -> u32 {
    candidate
        .attrs
        .get("qn")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .or_else(|| candidate.height.map(qn_from_height))
        .unwrap_or(0)
}

fn target_quality_label(
    qualities: &[omnirec_ipc::QualityInfo],
    record_qn: u32,
    _fallback: &str,
) -> String {
    if matches!(record_qn, 0 | crate::settings::RECORD_QN_HIGHEST) {
        return "最高可用".to_string();
    }
    qualities
        .iter()
        .find(|quality| quality.qn == record_qn)
        .map(|quality| quality.label.trim())
        .filter(|label| !label.is_empty() && !label.starts_with('#'))
        .unwrap_or("画质待确认")
        .to_string()
}

/// 0 字节的「正常结束」不能算成功：媒体库里留空文件、任务中心显示完成都会误导。
fn empty_recording_failure(file_size: i64) -> Option<(&'static str, Option<String>)> {
    (file_size <= 0).then(|| ("empty", Some("录制没有产生任何数据".to_string())))
}

/// 平台确认离线时把缺省停录原因补为 `stream_ended`，避免非 0 FFmpeg 退出被误判成失败。
fn resolve_offline_stop_reason(
    stop_reason: Option<String>,
    confirmed_offline: bool,
) -> Option<String> {
    if confirmed_offline {
        stop_reason.or_else(|| Some("stream_ended".into()))
    } else {
        stop_reason
    }
}

/// 当目标目录在录制中途消失且尚未收到显式停录原因时（FFmpeg 往往早于监控轮询报错退出），
/// 补足 `disk_lost` 停录原因以保留 `aborted/disk_lost` 语义。
fn resolve_disk_lost_stop_reason(
    stop_reason: Option<String>,
    target_dir_missing: bool,
) -> Option<String> {
    if target_dir_missing && matches!(stop_reason.as_deref(), None | Some("media_rejected")) {
        Some("disk_lost".into())
    } else {
        stop_reason
    }
}

/// 收尾前置阶段中止时的状态归类：只把「采集已正常结束、仅收尾未完成」归档为
/// `failed/finalize_failed`；采集阶段的真实中断或失败保留原状态与原因，避免把掉盘、
/// 磁盘满、应用退出和采集异常覆写成收尾失败。
fn pre_merge_failure_outcome(
    capture_status: &'static str,
    capture_reason: &'static str,
) -> (&'static str, &'static str, &'static str) {
    match capture_status {
        "finished" => ("failed", "finalize_failed", crate::post::STATE_FAILED),
        "aborted" => (capture_status, capture_reason, "skipped"),
        "failed" => (capture_status, capture_reason, crate::post::STATE_FAILED),
        _ => ("failed", "finalize_failed", crate::post::STATE_FAILED),
    }
}

/// 空录制失败（0 字节且无非空分片）时删除 0 字节占位母带与 0 字节空分片。
async fn cleanup_empty_recording_files(source: &Path) {
    if tokio::fs::symlink_metadata(source)
        .await
        .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
    {
        let _ = tokio::fs::remove_file(source).await;
    }
    for part in segment::collect_parts(source) {
        if tokio::fs::symlink_metadata(&part)
            .await
            .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
        {
            let _ = tokio::fs::remove_file(part).await;
        }
    }
}

/// 编码/源流格式是否真的变了。平台没给 codec 时按「已变化」处理：
/// 未知 → HEVC/AV1 若继续写同一容器，收尾合并可能得到非法文件；宁可多分一段。
fn container_changed(
    current_codec: Option<Codec>,
    next_codec: Option<Codec>,
    current_format: StreamFormat,
    next_format: StreamFormat,
) -> bool {
    current_codec != next_codec || current_format != next_format
}

fn parse_probe_codec(raw: &str) -> Option<Codec> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => Some(Codec::H264),
        "hevc" | "h265" | "hev1" | "hvc1" => Some(Codec::H265),
        "av1" | "av01" => Some(Codec::Av1),
        "aac" => Some(Codec::Aac),
        _ => None,
    }
}

/// 尽力从已有分片读取真实视频编码；平台未给 codec 时用它确认能否续写同一文件。
fn probe_parts_codec(path: &Path) -> Option<Codec> {
    let probe = crate::ffmpeg::probe_binary()?;
    let part = segment::collect_parts(path)
        .into_iter()
        .rev()
        .find(|part| part.metadata().is_ok_and(|meta| meta.len() > 0))?;
    let mut command = crate::process::background(&probe);
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(&part);
    let output = crate::process::tool_probe(&mut command, Duration::from_secs(5)).ok()?;
    if !output.status.success() {
        return None;
    }
    parse_probe_codec(&String::from_utf8_lossy(&output.stdout))
}

/// 续写同一文件前确认编码与源流格式可比较；无法确认时按不兼容换段，保护旧文件。
async fn respawn_media_compatible(
    current_codec: Option<Codec>,
    current_format: StreamFormat,
    candidate: &StreamCandidate,
    path: &Path,
) -> bool {
    if current_format != candidate.format {
        return false;
    }
    let Some(next) = candidate.codec.filter(|codec| *codec != Codec::Unknown) else {
        return false;
    };
    let current = match current_codec.filter(|codec| *codec != Codec::Unknown) {
        Some(codec) => Some(codec),
        None => {
            let path = path.to_path_buf();
            tokio::task::spawn_blocking(move || probe_parts_codec(&path))
                .await
                .unwrap_or(None)
        }
    };
    matches!(current, Some(codec) if codec == next && !container_changed(Some(codec), Some(next), current_format, candidate.format))
}

fn learns_quality_qn(previous: u32, next: u32) -> bool {
    trusted_quality_qn(previous).is_none() && trusted_quality_qn(next).is_some()
}

/// 同名、缺编号的续录仍须保护已经确认的不同视频尺寸。
fn video_dimensions_changed(current: &RecordingInfo, next: &StreamCandidate) -> bool {
    let differs =
        |a: Option<u32>, b: Option<u32>| a.zip(b).is_some_and(|(a, b)| a > 0 && b > 0 && a != b);
    differs(current.video_width, next.width) || differs(current.video_height, next.height)
}

/// 只有两端都有真实编号时才直接比较，否则按去掉格式和编码尾缀的档名判断。
fn actual_quality_changed(previous_qn: u32, previous: &str, next_qn: u32, next: &str) -> bool {
    if let Some((old, new)) = trusted_quality_qn(previous_qn).zip(trusted_quality_qn(next_qn)) {
        return old != new;
    }
    let previous_tier = crate::db::quality_tier_key(Some(previous));
    let next_tier = crate::db::quality_tier_key(Some(next));
    if previous_tier.is_empty() || next_tier.is_empty() {
        return previous.trim() != next.trim();
    }
    previous_tier != next_tier
}

/// 按半开区间 `[clip_started_at, clip_ended_at)` 从画质变更史解析单段实际画质，
/// 避免把末段档位套给此前不同档位的分段；段内跨多档时返回 `None` 保持诚实未知。
/// 可信平台 qn 优先作为同档身份，旧记录没有 qn 时才退回清理格式/编码尾缀后的档位名。
fn resolve_clip_quality(
    history: &[QualitySegment],
    clip_started_at: i64,
    clip_ended_at: i64,
    fallback: Option<&str>,
) -> Option<String> {
    let fallback_clean = fallback
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if history.is_empty() {
        return fallback_clean;
    }
    let relevant = crate::db::clip_quality_segments(history, clip_started_at, Some(clip_ended_at));
    let first = *relevant.first()?;
    let first_raw = first.quality.trim();
    let first_tier = crate::db::quality_tier_key(Some(first_raw));
    if first_tier.is_empty() {
        return None;
    }
    if crate::db::clip_quality_tier(&relevant) == crate::db::QualityTier::Mixed {
        return None;
    }
    let all_same_raw = relevant.iter().all(|seg| seg.quality.trim() == first_raw);
    if all_same_raw {
        Some(first_raw.to_owned())
    } else {
        Some(first_tier.to_owned())
    }
}

/// 用户明确选了档位，实际却拿到更低档：需要提示，但绝不能因此拒绝录制。
///
/// `requested == 0`（跟随平台）和 `requested == 40000`（最高可用）本来就会
/// 落在平台能给的最好档位，不算降级；`actual == 0` 是平台没给 qn，无法判断。
/// 用平台返回的画质清单顺序比较高低：斗鱼 401/400、虎牙 15000/20000/30000
/// 的裸 qn 并不单调，只有 qualities 的降序位置可靠；缺档时退回数值比较。
#[cfg(test)]
fn quality_is_better(plan: &crate::platform::StreamPlan, candidate: u32, current: u32) -> bool {
    let rank = |qn: u32| plan.qualities.iter().position(|quality| quality.qn == qn);
    match (rank(candidate), rank(current)) {
        (Some(next), Some(prev)) => next < prev,
        _ => candidate > current,
    }
}

#[cfg(test)]
fn quality_fallback(requested: u32, actual: u32) -> bool {
    requested > 0
        && requested < crate::settings::RECORD_QN_HIGHEST
        && actual > 0
        && actual < requested
}

/// 画质打分：显式档位优先选不高于目标的最高档；目标高于平台上限时直接取最高。
/// 返回 (是否在目标以内, 画质值)，用元组比较即可。
#[cfg(test)]
fn quality_rank(qn: u32, requested: u32) -> (u8, u32) {
    if requested == 0 || requested >= crate::settings::RECORD_QN_HIGHEST {
        return (1, qn);
    }
    if qn <= requested {
        (1, qn)
    } else {
        // 没有不高过目标的档位时，宁可超一点也不要落到最低档。
        (0, u32::MAX.saturating_sub(qn))
    }
}

/// 用户明确选了编码，平台却只给得出别的编码。没有编码信息（None）时无法判断，
/// 不告警；录制照常继续，绝不因为编码不符而拒绝开录。
fn codec_fallback(requested: Option<Codec>, actual: Option<Codec>) -> bool {
    requested.is_some() && actual.is_some() && requested != actual
}

/// 用户明确选了源流格式，实际拿到的格式不同。选 HLS 时 TS 视为同一类；
/// 其余不匹配都提示，但同样只降级、不拒绝录制。
fn format_fallback(requested: Option<StreamFormat>, actual: StreamFormat) -> bool {
    match requested {
        None => false,
        Some(want) if want == actual => false,
        Some(StreamFormat::Hls) if actual == StreamFormat::HttpTs => false,
        Some(_) => true,
    }
}

fn codec_rank(codec: Option<Codec>, preferred: Option<Codec>) -> u8 {
    let codec = codec.unwrap_or(Codec::Unknown);
    match preferred {
        Some(want) if codec == want => 3,
        Some(Codec::H264) if codec == Codec::H265 => 1,
        Some(Codec::H265) if codec == Codec::H264 => 1,
        Some(_) => 0,
        // 自动：H.264 兼容性最好，H.265 次之。
        None if codec == Codec::H264 => 2,
        None if codec == Codec::H265 => 1,
        None => 0,
    }
}

fn format_rank(format: StreamFormat, preferred: Option<StreamFormat>) -> u8 {
    if let Some(want) = preferred {
        return match (want, format) {
            // HLS/TS 同时属于 HLS 和 TS，选 HLS 时也应接受它。
            (StreamFormat::Hls, StreamFormat::HttpTs) => 2,
            _ if format == want => 3,
            _ => 0,
        };
    }
    match format {
        StreamFormat::Flv => 4,
        StreamFormat::HttpTs => 3,
        StreamFormat::Hls => 2,
        StreamFormat::Dash => 1,
        StreamFormat::AudioOnly => 0,
    }
}

#[cfg(test)]
fn candidate_score(candidate: &StreamCandidate, prefs: StreamPrefs) -> ((u8, u32), u8, u8, u64) {
    let qn = candidate_qn(candidate);
    (
        quality_rank(qn, prefs.qn),
        codec_rank(candidate.codec, prefs.codec),
        format_rank(candidate.format, prefs.format),
        // 同档位时码率高的通常更清晰；最后再按平台权重。
        u64::from(candidate.bitrate_kbps.unwrap_or(0)) * 1000 + candidate.weight.max(0.0) as u64,
    )
}

#[cfg(test)]
fn best_in_group(group: &StreamGroup, prefs: StreamPrefs) -> Option<&StreamCandidate> {
    group
        .candidates
        .iter()
        .filter(|candidate| candidate.url.is_some())
        // AV1 不能直接 copy 进 MPEG-TS/Matroska 分片：ffmpeg 会报
        // "Output file does not contain any stream"，产物为 0 字节。
        // 观看仍可走 AV1（MSE 有能力门禁），录制链路暂不支持。
        .filter(|candidate| candidate.codec != Some(Codec::Av1))
        .max_by_key(|candidate| candidate_score(candidate, prefs))
}

/// 直播只给 AV1 时，错误要说明原因，不能笼统报「没有可用的线路」。
fn only_av1_available(groups: &[StreamGroup]) -> bool {
    let mut saw_av1 = false;
    for candidate in groups.iter().flat_map(|group| group.candidates.iter()) {
        if candidate.url.is_none() {
            continue;
        }
        if candidate.codec == Some(Codec::Av1) {
            saw_av1 = true;
        } else {
            return false;
        }
    }
    saw_av1
}

/// 选流：画质 > 编码 > 格式。
///
/// 用户指定了线路就只在那条线上挑；线路上没有可用地址时再退回全局最优，
/// 否则「手动选了一条挂掉的线路」会让录制直接启动失败，反而更难用。
#[cfg(test)]
fn pick_candidate<'a>(
    groups: &'a [StreamGroup],
    preferred: Option<&str>,
    prefs: StreamPrefs,
) -> Option<(&'a StreamCandidate, &'a StreamGroup)> {
    if let Some(name) = preferred {
        if let Some(group) = groups.iter().find(|group| group.name == name) {
            if let Some(candidate) = best_in_group(group, prefs) {
                return Some((candidate, group));
            }
            tracing::warn!(line = name, "指定线路没有可用地址，改用其它线路");
        }
    }
    groups
        .iter()
        .filter_map(|group| best_in_group(group, prefs).map(|candidate| (candidate, group)))
        .max_by_key(|(candidate, _)| candidate_score(candidate, prefs))
}

fn platform_label(platform: &str) -> &'static str {
    match platform {
        "bilibili" => "哔哩哔哩",
        "douyu" => "斗鱼",
        "huya" => "虎牙",
        "douyin" => "抖音",
        "soop" => "SOOP",
        _ => "其他",
    }
}

/// 生成录制文件路径：媒体库/[平台/主播]/模板渲染出的文件名.ext
pub fn session_path(
    root: &Path,
    parts: &crate::filename::NameParts<'_>,
    started_at: i64,
    ext: &str,
    naming: &Naming,
) -> PathBuf {
    let mut dir = root.to_path_buf();
    if naming.group_dirs {
        dir.push(parts.platform);
        dir.push(crate::filename::sanitize(
            parts.host,
            "未知主播",
            40,
            naming.strip_emoji,
        ));
    }
    let budget = crate::filename::stem_budget(&dir, ext);
    let stem = crate::filename::render(
        &naming.template,
        parts,
        started_at,
        naming.strip_emoji,
        budget,
    )
    .unwrap_or_else(|_| {
        // 保存设置时已校验；这里只兜底手改库或并发写入留下的坏模板。
        crate::filename::render(
            crate::filename::DEFAULT_TEMPLATE,
            parts,
            started_at,
            naming.strip_emoji,
            budget,
        )
        .unwrap_or_else(|_| "未命名直播".to_string())
    });
    dir.join(format!("{stem}.{ext}"))
}

#[cfg(test)]
#[path = "recorder/continuity_tests.rs"]
mod continuity_tests;
#[cfg(test)]
mod huya_tests;
#[cfg(test)]
#[path = "recorder/line_tests.rs"]
mod line_tests;
#[cfg(test)]
#[path = "recorder/recovery_tests.rs"]
mod recovery_tests;
#[cfg(test)]
#[path = "recorder/restart_tests.rs"]
mod restart_tests;
#[cfg(test)]
#[path = "recorder/rolling_tests.rs"]
mod rolling_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn empty_attempt_requires_accessible_directory_and_no_media() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("r.flv");
        assert!(super::empty_attempt_without_media(&source));
        std::fs::write(&source, []).unwrap();
        assert!(super::empty_attempt_without_media(&source));
        std::fs::write(super::segment::part_name(&source, 0), b"recover").unwrap();
        assert!(!super::empty_attempt_without_media(&source));
        assert!(!super::empty_attempt_without_media(
            &root.path().join("offline/r.flv")
        ));
    }

    use super::*;

    #[test]
    fn sanitize_filters_illegal_chars() {
        assert_eq!(
            crate::filename::sanitize(". .foo . .", "x", 80, false),
            "foo"
        );
        assert_eq!(stderr_excerpt(&"界".repeat(400)), "界".repeat(400));
        assert_eq!(
            stderr_excerpt(&"界".repeat(401)),
            format!("{}…", "界".repeat(400))
        );
        let s = |input: &str, fallback: &str| crate::filename::sanitize(input, fallback, 40, false);
        assert_eq!(s("a/b:c*d?e\"f<g>h|i", "x"), "a_b_c_d_e_f_g_h_i");
        assert_eq!(s("  多   空格  ", "x"), "多 空格");
        assert_eq!(s("", "兜底"), "兜底");
        assert_eq!(s("...", "兜底"), "兜底");
    }

    #[test]
    fn preferred_line_wins_and_falls_back() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
        let candidate = |name: &str, url: Option<&str>| StreamCandidate {
            id: name.into(),
            name: name.into(),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: url.map(|value| value.to_string()),
            headers: Default::default(),
            attrs: Default::default(),
        };
        let groups = vec![
            StreamGroup {
                name: "线路A".into(),
                priority: 0,
                candidates: vec![candidate("a", Some("http://a"))],
            },
            StreamGroup {
                name: "线路B".into(),
                priority: 1,
                candidates: vec![candidate("b", Some("http://b"))],
            },
        ];
        let prefs = StreamPrefs {
            qn: 0,
            codec: None,
            format: None,
        };
        let (picked, group) =
            pick_candidate(&groups, Some("线路B"), prefs).expect("应能选到指定线路");
        assert_eq!(group.name, "线路B");
        assert_eq!(picked.url.as_deref(), Some("http://b"));

        // 指定线路没有可用地址时退回全局最优，而不是直接失败。
        let broken = vec![
            StreamGroup {
                name: "线路A".into(),
                priority: 0,
                candidates: vec![candidate("a", Some("http://a"))],
            },
            StreamGroup {
                name: "线路B".into(),
                priority: 1,
                candidates: vec![candidate("b", None)],
            },
        ];
        let (picked, group) =
            pick_candidate(&broken, Some("线路B"), prefs).expect("应退回其它线路");
        assert_eq!(group.name, "线路A");
        assert_eq!(picked.url.as_deref(), Some("http://a"));
    }

    #[test]
    fn segment_length_tracks_the_duration_limit() {
        let seconds = |value: u64| segment_for_duration(Duration::from_secs(value));
        assert_eq!(seconds(60), 60);
        assert_eq!(seconds(90), 90);
        assert_eq!(seconds(300), 300);
        // 能整除时正好卡在上限，不会 400 秒切出 600 秒的片段。
        assert_eq!(seconds(400), 200);
        assert_eq!(seconds(600), 300);
        // 除不尽时选超出最少的分片长度。
        assert_eq!(seconds(997), 111);
    }

    #[test]
    fn combined_split_rules_align_the_duration_cap_with_fine_segments() {
        let bounded = |value: u64| segment_for_duration_between(Duration::from_secs(value), 15, 60);
        assert_eq!(bounded(60), 60);
        // 90 秒上限：45 秒分片正好在 90 秒切，不会拖到 120 秒。
        assert_eq!(bounded(90), 45);
        assert_eq!(bounded(100), 50);
        // 除不尽时选超限最少的分片长度。
        assert_eq!(bounded(61), 31);
        assert_eq!(bounded(61) * 2, 62);
    }

    #[test]
    fn stream_choice_prefers_quality_then_codec_then_format() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
        let candidate = |name: &str, qn: u32, codec: Codec, format: StreamFormat| StreamCandidate {
            id: name.into(),
            name: name.into(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("http://{name}")),
            headers: Default::default(),
            attrs: [("qn".to_string(), qn.to_string())].into_iter().collect(),
        };
        let groups = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![
                candidate("h265-4k", 40_000, Codec::H265, StreamFormat::Hls),
                candidate("h264-origin", 10_000, Codec::H264, StreamFormat::Flv),
                candidate("h264-250", 250, Codec::H264, StreamFormat::Flv),
                candidate("h264-80", 80, Codec::H264, StreamFormat::Flv),
            ],
        }];
        let prefs = |qn, codec, format| StreamPrefs { qn, codec, format };
        // 画质优先：最高可用即使编码不如 H.264、格式不如 FLV，也先按画质选。
        let (picked, _) = pick_candidate(&groups, None, prefs(0, None, None)).expect("有候选");
        assert_eq!(picked.id, "h265-4k");
        // 显式 250：选不高于目标的最高档。
        let (picked, _) = pick_candidate(&groups, None, prefs(250, None, None)).expect("有候选");
        assert_eq!(picked.id, "h264-250");
        // 同画质下编码偏好优先于格式偏好。
        let same_qn = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![
                candidate("h265", 250, Codec::H265, StreamFormat::Flv),
                candidate("h264", 250, Codec::H264, StreamFormat::Hls),
            ],
        }];
        let (picked, _) =
            pick_candidate(&same_qn, None, prefs(250, Some(Codec::H265), None)).expect("有候选");
        assert_eq!(picked.id, "h265");
        // 编码相同再看格式。
        let same_codec = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![
                candidate("flv", 250, Codec::H264, StreamFormat::Flv),
                candidate("hls", 250, Codec::H264, StreamFormat::Hls),
            ],
        }];
        let (picked, _) =
            pick_candidate(&same_codec, None, prefs(250, None, Some(StreamFormat::Hls)))
                .expect("有候选");
        assert_eq!(picked.id, "hls");
    }

    #[test]
    fn recording_skips_av1_and_reports_av1_only_plans() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
        let candidate = |name: &str, codec: Codec| StreamCandidate {
            id: name.into(),
            name: name.into(),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("http://{name}")),
            headers: Default::default(),
            attrs: Default::default(),
        };
        let prefs = StreamPrefs {
            qn: 0,
            codec: None,
            format: None,
        };
        let mixed = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![candidate("av1", Codec::Av1), candidate("h264", Codec::H264)],
        }];
        let (picked, _) = pick_candidate(&mixed, None, prefs).expect("应跳过 AV1");
        assert_eq!(picked.id, "h264");
        assert!(!only_av1_available(&mixed));

        let av1_only = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![candidate("av1", Codec::Av1)],
        }];
        assert!(pick_candidate(&av1_only, None, prefs).is_none());
        assert!(only_av1_available(&av1_only));
    }

    #[test]
    fn format_preference_distinguishes_ts_from_flv_and_hls() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
        let candidate = |id: &str, format: StreamFormat| StreamCandidate {
            id: id.into(),
            name: id.into(),
            weight: 1.0,
            format,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("http://{id}")),
            headers: Default::default(),
            attrs: [("qn".to_string(), "250".to_string())]
                .into_iter()
                .collect(),
        };
        let groups = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![
                candidate("flv", StreamFormat::Flv),
                candidate("hls-fmp4", StreamFormat::Hls),
                candidate("hls-ts", StreamFormat::HttpTs),
            ],
        }];
        let prefs = |format| StreamPrefs {
            qn: 250,
            codec: None,
            format,
        };
        assert_eq!(
            pick_candidate(&groups, None, prefs(Some(StreamFormat::HttpTs)))
                .expect("有候选")
                .0
                .id,
            "hls-ts"
        );
        assert_eq!(
            pick_candidate(&groups, None, prefs(Some(StreamFormat::Hls)))
                .expect("有候选")
                .0
                .id,
            "hls-fmp4"
        );
        assert_eq!(
            pick_candidate(&groups, None, prefs(None))
                .expect("有候选")
                .0
                .id,
            "flv"
        );
    }

    #[test]
    fn respawn_keeps_the_first_segments_codec_and_format() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
        let candidate = |id: &str, codec: Codec, format: StreamFormat| StreamCandidate {
            id: id.into(),
            name: id.into(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("http://{id}")),
            headers: Default::default(),
            attrs: [("qn".to_string(), "250".to_string())]
                .into_iter()
                .collect(),
        };
        let groups = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![
                candidate("h265-flv", Codec::H265, StreamFormat::Flv),
                candidate("h264-hls", Codec::H264, StreamFormat::Hls),
            ],
        }];
        let user = StreamPrefs {
            qn: 250,
            codec: None,
            format: None,
        };
        // 首段是 H.264/HLS：续录即使 auto 也优先同编码同格式，不跟着默认偏好走。
        let pinned = respawn_prefs(250, user, Some(Codec::H264), StreamFormat::Hls);
        let (picked, _) = pick_candidate(&groups, None, pinned).expect("有候选");
        assert_eq!(picked.id, "h264-hls");
        // 平台只剩 H.265/FLV 时仍要续录，不能因为钉不住就放弃。
        let only_h265 = vec![StreamGroup {
            name: "线路".into(),
            priority: 0,
            candidates: vec![candidate("h265-flv", Codec::H265, StreamFormat::Flv)],
        }];
        let (picked, _) = pick_candidate(&only_h265, None, pinned).expect("应降级续录");
        assert_eq!(picked.id, "h265-flv");
    }

    #[test]
    fn quality_fallback_only_when_an_explicit_target_is_missed() {
        assert!(quality_fallback(400, 250));
        assert!(quality_fallback(10_000, 250));
        assert!(!quality_fallback(400, 400));
        assert!(!quality_fallback(250, 400));
        assert!(!quality_fallback(0, 250));
        assert!(!quality_fallback(crate::settings::RECORD_QN_HIGHEST, 250));
        assert!(!quality_fallback(400, 0));
    }

    #[test]
    fn quality_upgrade_uses_platform_order() {
        use crate::platform::StreamPlan;
        use omnirec_ipc::QualityInfo;
        let quality = |qn: u32| QualityInfo {
            qn,
            label: qn.to_string(),
            hint: None,
            available: true,
            codec: None,
            ..Default::default()
        };
        let plan = StreamPlan {
            groups: Vec::new(),
            qualities: vec![quality(40_000), quality(10_000), quality(250)],
        };
        assert!(quality_is_better(&plan, 10_000, 250));
        assert!(!quality_is_better(&plan, 250, 10_000));
        assert!(!quality_is_better(&plan, 250, 250));
    }

    #[test]
    fn zero_byte_finished_recording_is_downgraded() {
        let (reason, error) = empty_recording_failure(0).expect("0 字节应判失败");
        assert_eq!(reason, "empty");
        assert!(error.unwrap().contains("没有产生任何数据"));
        assert!(empty_recording_failure(1).is_none());
    }

    #[test]
    fn container_change_only_when_codec_or_format_really_differs() {
        use crate::platform::{Codec, StreamFormat};
        assert!(container_changed(
            Some(Codec::H264),
            Some(Codec::H265),
            StreamFormat::Flv,
            StreamFormat::Flv
        ));
        assert!(container_changed(
            Some(Codec::H264),
            Some(Codec::H264),
            StreamFormat::Flv,
            StreamFormat::Hls
        ));
        assert!(!container_changed(
            Some(Codec::H264),
            Some(Codec::H264),
            StreamFormat::Flv,
            StreamFormat::Flv
        ));
        assert!(
            container_changed(
                None,
                Some(Codec::H265),
                StreamFormat::Flv,
                StreamFormat::Flv
            ),
            "编码未知 → HEVC 必须分段，不能继续写同一容器"
        );
        assert!(!container_changed(
            None,
            None,
            StreamFormat::Flv,
            StreamFormat::Flv
        ));
    }

    #[test]
    fn respawn_quality_change_compares_actual_not_requested() {
        assert!(actual_quality_changed(10_000, "原画", 250, "超清"));
        assert!(actual_quality_changed(250, "超清", 10_000, "原画"));
        assert!(!actual_quality_changed(250, "超清", 250, "超清"));
        // 平台没给 qn 时退回清理媒体尾缀后的画质名，避免 0 == 0 掩盖换档。
        assert!(actual_quality_changed(0, "高清", 0, "标清"));
        assert!(!actual_quality_changed(0, "高清", 0, "高清"));
        // 可信 qn 相同则同档：平台改名/标签更新或仅格式尾缀变化都不算换档。
        assert!(!actual_quality_changed(
            100_000,
            "蓝光30M · FLV · H.264",
            100_000,
            "蓝光30M（高帧率） · FLV · H.264"
        ));
        assert!(!actual_quality_changed(
            0,
            "2K 原画（高帧率） · FLV · H.264",
            0,
            "2K 原画（高帧率） · HLS · H.265"
        ));
        assert!(actual_quality_changed(
            100_000,
            "蓝光30M · FLV · H.264",
            120_000,
            "蓝光20M · FLV · H.264"
        ));
    }

    #[test]
    fn target_quality_label_uses_trusted_name_and_neutral_pending() {
        let quality = |qn: u32, label: &str| omnirec_ipc::QualityInfo {
            qn,
            label: label.to_string(),
            ..Default::default()
        };
        let qualities = vec![
            quality(25_000, "2K 原画（高帧率）"),
            quality(250, "超清"),
            quality(150, "   "),
            quality(120, "#120"),
        ];
        assert_eq!(target_quality_label(&qualities, 0, "实际档"), "最高可用");
        assert_eq!(
            target_quality_label(&qualities, 40_000, "实际档"),
            "最高可用"
        );
        assert_eq!(
            target_quality_label(&qualities, 25_000, "实际档"),
            "2K 原画（高帧率）"
        );
        assert_eq!(
            target_quality_label(&qualities, 15_000, "实际档"),
            "画质待确认",
            "缺档不能用实际档名冒充目标或露出内部 #编号"
        );
        assert_eq!(
            target_quality_label(&qualities, 150, "实际档"),
            "画质待确认"
        );
        assert_eq!(
            target_quality_label(&qualities, 120, "实际档"),
            "画质待确认"
        );
    }

    #[test]
    fn explicit_codec_and_format_fallbacks_are_detected() {
        assert!(codec_fallback(Some(Codec::H265), Some(Codec::H264)));
        assert!(codec_fallback(Some(Codec::H264), Some(Codec::H265)));
        assert!(!codec_fallback(Some(Codec::H264), Some(Codec::H264)));
        assert!(!codec_fallback(None, Some(Codec::H265)), "auto 不算降级");
        assert!(
            !codec_fallback(Some(Codec::H265), None),
            "平台不给编码信息时无法判断"
        );

        assert!(format_fallback(Some(StreamFormat::Flv), StreamFormat::Hls));
        assert!(format_fallback(
            Some(StreamFormat::HttpTs),
            StreamFormat::Hls
        ));
        assert!(!format_fallback(
            Some(StreamFormat::Hls),
            StreamFormat::HttpTs
        ));
        assert!(!format_fallback(Some(StreamFormat::Flv), StreamFormat::Flv));
        assert!(!format_fallback(None, StreamFormat::Hls), "auto 不算降级");
    }

    #[test]
    fn height_fallback_uses_quality_tiers_not_raw_height_times_ten() {
        use crate::platform::{StreamCandidate, StreamFormat};
        let candidate = |height| StreamCandidate {
            id: format!("h{height}"),
            name: format!("{height}p"),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: None,
            width: None,
            height: Some(height),
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("http://h{height}")),
            headers: Default::default(),
            attrs: Default::default(),
        };
        assert_eq!(candidate_qn(&candidate(2160)), 40_000);
        assert_eq!(candidate_qn(&candidate(1440)), 10_000);
        // 旧实现会得到 10800，比原画 10000 还高，显式选 250 时会被判成超档。
        assert_eq!(candidate_qn(&candidate(1080)), 250);
        assert_eq!(candidate_qn(&candidate(720)), 150);
        assert_eq!(candidate_qn(&candidate(480)), 80);
    }

    #[test]
    fn clip_windows_follow_actual_container_durations() {
        let windows = clip_windows(&[Some(60_384), Some(60_500), Some(19_150)]).unwrap();
        assert_eq!(
            windows,
            vec![(0, 60_384), (60_384, 120_884), (120_884, 140_034)]
        );
        assert!(clip_windows(&[Some(60_384), None]).is_none());
        assert!(clip_windows(&[]).is_none());
    }

    #[test]
    fn soop_size_checks_the_next_whole_part_and_survives_recovery() {
        let mut settings = crate::settings::defaults();
        settings.split_max_size_mb = 64;
        settings.split_max_duration_sec = 0;
        let split = SplitPolicy::from_settings(&settings, "soop");
        assert_eq!(split.segment_secs, 4);
        let plan = ManifestSplitPlan::snapshot(&split, &[], 0);
        let restored: ManifestSplitPlan =
            serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        let policy = restored.policy();
        let mb = 1024 * 1024;
        let metas = [
            (0, 32 * mb, 4),
            (1, 32 * mb, 8),
            (2, 60 * mb, 12),
            (3, 5 * mb, 16),
            (4, 70 * mb, 20),
            (5, mb, 24),
        ];
        let plans = plan_clips(&metas, 0, &policy, &[], 24);
        assert_eq!(
            plans.iter().map(|p| p.start).collect::<Vec<_>>(),
            [0, 2, 3, 4, 5]
        );
        assert!(plans
            .iter()
            .skip(1)
            .all(|p| p.reason.as_deref() == Some("size")));
        let legacy: ManifestSplitPlan = serde_json::from_str("{}").unwrap();
        assert!(!legacy.policy().soop);
    }

    #[test]
    fn split_plan_honors_title_duration_and_size_boundaries() {
        let split = |on_title, duration: Option<u64>, size: Option<u64>| SplitPolicy {
            soop: false,
            on_title,
            max_duration: duration.map(Duration::from_secs),
            max_size: size,
            segment_secs: 60,
        };
        // 四片，每片 60 秒 / 100 字节；编号故意不连续，边界仍按实际编号。
        let metas = [(0, 100, 100), (2, 100, 160), (5, 100, 220), (9, 100, 280)];

        let none = plan_clips(&metas, 100, &split(false, None, None), &[], 300);
        assert_eq!(none.len(), 1);
        assert_eq!((none[0].start, none[0].end), (0, None));

        let duration = plan_clips(&metas, 100, &split(false, Some(120), None), &[], 300);
        assert_eq!(duration.len(), 2);
        assert_eq!((duration[0].start, duration[0].end), (0, Some(5)));
        assert_eq!(duration[0].reason, None);
        assert_eq!(duration[1].reason.as_deref(), Some("duration"));

        // 标题在第 1 片内（mtime 100..160）变化：边界应落在第 1 片结束，
        // 不能因为 mtime 偏早就拖到第 2 片。
        let title = plan_clips(&metas, 100, &split(true, None, None), &[150], 300);
        assert_eq!(title.len(), 2);
        assert_eq!((title[0].start, title[0].end), (0, Some(2)));
        assert_eq!(title[1].reason.as_deref(), Some("title"));

        // mtime 比标称结束早 6 秒，标题落在最后 6 秒内也要在第 1 片切。
        let late = plan_clips(&metas, 100, &split(true, None, None), &[158], 300);
        assert_eq!(late.len(), 2);
        assert_eq!((late[0].start, late[0].end), (0, Some(2)));

        let size = plan_clips(&metas, 100, &split(false, None, Some(250)), &[], 300);
        assert_eq!(size.len(), 2);
        assert_eq!((size[0].start, size[0].end), (0, Some(9)));
        assert_eq!(size[1].reason.as_deref(), Some("size"));

        // 最后一片不能再切：边界永远落在两片之间。
        let tiny = plan_clips(&metas[..1], 100, &split(false, Some(60), None), &[], 200);
        assert_eq!(tiny.len(), 1);
    }

    #[test]
    fn split_plan_uses_nominal_segment_length_for_duration() {
        let split = |duration| SplitPolicy {
            soop: false,
            on_title: false,
            max_duration: Some(Duration::from_secs(duration)),
            max_size: None,
            segment_secs: 60,
        };
        // mtime 比实际分片结束早 1 秒也不能把 60 秒目标拖成 120 秒一段。
        let jitter = [(0, 100, 59), (1, 100, 119), (2, 100, 179), (3, 100, 239)];
        let plans = plan_clips(&jitter, 0, &split(60), &[], 260);
        assert_eq!(plans.len(), 4);
        assert_eq!((plans[0].start, plans[0].end), (0, Some(1)));
        assert_eq!((plans[1].start, plans[1].end), (1, Some(2)));
        assert_eq!((plans[2].start, plans[2].end), (2, Some(3)));
        assert_eq!(plans[3].reason.as_deref(), Some("duration"));

        // 600 秒目标、300 秒分片，两片标称 600 秒就应切。
        let long = [(0, 100, 299), (1, 100, 598), (2, 100, 897)];
        let long_split = SplitPolicy {
            segment_secs: 300,
            ..split(600)
        };
        let plans = plan_clips(&long, 0, &long_split, &[], 920);
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].start, plans[0].end), (0, Some(2)));
    }

    #[test]
    fn session_path_shape() {
        let parts = crate::filename::NameParts {
            platform_id: "bilibili",
            platform: "哔哩哔哩",
            host: "主播",
            title: "标题",
            area: "",
            room_key: "6",
            qn: 10000,
        };
        // 用临时目录而不是 /tmp：Windows 上 /tmp 会被解析成当前盘根目录。
        let root = std::env::temp_dir().join("omnirec-path");
        let naming = Naming::default();
        let path = session_path(&root, &parts, 1_760_000_000, "flv", &naming);
        let rel = path.strip_prefix(&root).expect("必须落在媒体根下");
        let segments: Vec<String> = rel
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_string())
            .collect();
        assert_eq!(segments[0], "哔哩哔哩");
        assert_eq!(segments[1], "主播");
        assert!(segments[2].starts_with("哔哩哔哩-主播-标题-"));
        assert!(segments[2].ends_with(".flv"));

        let soop = crate::filename::NameParts {
            platform_id: "soop",
            platform: platform_label("soop"),
            ..parts
        };
        let path = session_path(&root, &soop, 1_760_000_000, "ts", &naming);
        assert_eq!(path.parent().unwrap(), root.join("SOOP").join("主播"));
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("SOOP-主播-标题-"));

        // 关掉分目录后直接落在根目录。
        let flat = Naming {
            group_dirs: false,
            ..naming.clone()
        };
        let path = session_path(&root, &parts, 1_760_000_000, "flv", &flat);
        assert_eq!(path.parent(), Some(root.as_path()));

        // 缺可信标题时只替换 {title} 变量，其他模板部分保持原样。
        let missing = crate::filename::NameParts { title: "", ..parts };
        let p = session_path(&root, &missing, 1_760_000_000, "flv", &flat);
        assert!(p
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(&format!("主播-{}", crate::filename::UNTITLED_TITLE)));
        let custom = Naming {
            template: "{host}-{date}".into(),
            group_dirs: false,
            ..naming
        };
        let p = session_path(&root, &missing, 1_760_000_000, "flv", &custom);
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("主播-"));
        assert!(!name.contains(crate::filename::UNTITLED_TITLE));
    }

    pub(super) fn test_recorder(tag: &str) -> Recorder {
        let db = Arc::new(Db::open(Path::new(":memory:")).expect("内存库"));
        let _ = tag;
        Recorder::new(db, PathBuf::from("/tmp"), None)
    }

    pub(super) fn dummy_child() -> Child {
        #[cfg(unix)]
        {
            tokio::process::Command::new("sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("启动测试子进程")
        }
        #[cfg(windows)]
        {
            tokio::process::Command::new("cmd")
                .args(["/C", "set /p x= & exit 0"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("启动测试子进程")
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("启动测试子进程")
        }
    }

    pub(super) fn test_active(
        room_id: &str,
        session_id: &str,
        path: &Path,
        child: Child,
        title: &str,
    ) -> Active {
        test_active_with_child(room_id, session_id, path, Some(child), title)
    }

    pub(super) fn test_active_with_child(
        room_id: &str,
        session_id: &str,
        path: &Path,
        child: Option<Child>,
        title: &str,
    ) -> Active {
        let now = Instant::now();
        Active {
            delivery: Default::default(),
            continuity: continuity_report::ContinuityState::for_session(session_id),
            restore: Default::default(),
            promotion_baseline_ms: 0,
            quality_ranks: vec![],
            pending_settings: None,
            recording: RecordingInfo {
                saved_codec: None,
                saved_source_format: None,
                saved_line: None,
                restore_stage: None,
                restore_reason: None,
                restore_attempts: 0,
                task_elapsed_base_ms: 0,
                task_id: None,
                quality_state: None,
                room_id: room_id.to_string(),
                session_id: session_id.to_string(),
                file_path: path.display().to_string(),
                started_at: crate::db::now_ts(),
                quality: "原画".into(),
                line: "线路1".into(),
                codec: None,
                source_format: None,
                video_width: None,
                video_height: None,
                target_qn: 10000,
                target_quality: "原画".into(),
                phase: "recording".into(),
                waiting_reason: None,
                waiting_since_ms: None,
                deadline_ms: None,
                media_duration_ms: None,
            },
            child,
            #[cfg(windows)]
            stop: WindowsRecordingStop::default(),
            #[cfg(not(windows))]
            stop_deadline: None,
            stop_reason: None,
            started: now,
            host_name: "主播".into(),
            danmaku: None,
            chat_create_failed: false,
            process_cdn: None,
            retry_limit: None,
            restarts: 0,
            live_started_at: Some(100),
            live_started_source: None,
            last_bytes: 0,
            flow_bytes: 0,
            last_growth: now,
            stalls: 0,
            eof_retries: 0,
            qn: 10000,
            target_qn: 10000,
            plan_qn: 10000,
            upgrading: false,
            upgrades: 0,
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            prefs: StreamPrefs {
                qn: 10000,
                codec: None,
                format: None,
            },
            codec: None,
            format: crate::platform::StreamFormat::Flv,
            split: SplitPolicy {
                soop: false,
                on_title: true,
                max_duration: None,
                max_size: None,
                segment_secs: 60,
            },
            title: title.to_string(),
            title_changes: Vec::new(),
            title_checked: Instant::now(),
            title_review: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            post: crate::post::PostConfig::default(),
            auto_ass: false,
            notify_live: false,
            notify_error: false,
            timeline: timeline::Timeline::default(),
            progress: timeline::Progress::default(),
            first_part: 0,
            soop_identity: None,
            soop_broadcast: None,
            media_input: None,
            platform: "bilibili".into(),
            writer_start_ms: 0,
            media_baseline_bytes: 0,
            process_media: false,
            stable_progress_ms: 0,
            stable_bytes: 0,
            confirmed_media: true,
            gap_open: false,
            wait: None,
            boundary: None,
            boundary_seam: None,
            pending_boundary_rechecks: Vec::new(),
            #[cfg(test)]
            boundary_recheck_override: VecDeque::new(),
            waiting_trial: None,
            pending_respawn: None,
            pending_media: None,
            line_exit_noted: None,
            cuts: Vec::new(),
            duplicate_parts: Vec::new(),
            process_diagnostics: Vec::new(),
            process_seq: 1,
            media_probe_gen: 0,
            process_budget: None,
            diagnostic_recorded: false,
            retry: huya_retry::SessionRetry::new(0),
            backup_summary: None,
        }
    }

    #[tokio::test]
    async fn shutdown_stops_other_room_while_watcher_is_in_recheck_sleep() {
        let rec = Arc::new(test_recorder("f01-shutdown"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("room-b.flv");
        let child = dummy_child();
        rec.inner.lock().unwrap().insert(
            "room-b".into(),
            test_active("room-b", "session-b", &path, child, "B"),
        );
        // Room A's watcher is holding watcher_work.read() while waiting in the
        // 20-second PLATFORM_RECHECK_DELAY sleep.
        let watcher_rec = rec.clone();
        let watcher = tokio::spawn(async move {
            let _work = watcher_rec.watcher_work.read().await;
            watcher_rec.sleep_or_shutdown(PLATFORM_RECHECK_DELAY).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        let started = Instant::now();
        rec.begin_shutdown();
        rec.signal_shutdown_stops().await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "向活跃录制发停录信号不能被其他房间的 watcher 锁阻塞"
        );
        assert_eq!(rec.stop_reason("room-b").as_deref(), Some("app_exit"));

        let drained = tokio::time::timeout(Duration::from_secs(3), rec.drain_watchers()).await;
        assert!(drained.is_ok(), "退出信号必须打断 20 秒平台复查睡眠");
        let interrupted = tokio::time::timeout(Duration::from_secs(3), watcher)
            .await
            .expect("watcher 必须被退出信号唤醒")
            .expect("watcher 任务不应 panic");
        assert!(interrupted, "sleep_or_shutdown 应返回被退出打断");

        let mut exited = false;
        for _ in 0..60 {
            if let Some((status, reason)) = rec.poll_exit("room-b") {
                exited = true;
                assert_eq!(reason.as_deref(), Some("app_exit"));
                let _ = status;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(exited, "Room B 的 FFmpeg 必须在 3 秒内优雅退出");
        assert!(started.elapsed() < Duration::from_secs(3));
        rec.inner.lock().unwrap().remove("room-b");
    }

    #[tokio::test]
    async fn auto_start_uses_fresh_room_row_for_title_started_at_and_rules() {
        let rec = test_recorder("f02-fresh");
        crate::monitor::evidence::forget("r1");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at) \
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','旧标题',1,1);",
            )
            .unwrap();
        rec.db
            .exec_batch_for_test(
                "UPDATE room SET host_name='主播', started_at=100, auto_record=1, is_live=1, \
                 monitor_paused=0, record_qn=0, split_max_duration_sec=300, split_max_size_mb=64 \
                 WHERE id='r1';",
            )
            .unwrap();
        let stale = rec.db.get_room("r1").unwrap().unwrap();
        assert_eq!(stale.title, "旧标题");
        assert_eq!(stale.started_at, Some(100));

        // Monitor persisted a new live session with a new title/started_at;
        // the user also changed per-room rules meanwhile.
        rec.db
            .update_room_info(
                "r1",
                &crate::platform::RoomInfo {
                    host_name: "主播".into(),
                    room_name: "新标题".into(),
                    avatar_url: None,
                    cover_url: None,
                    area_name: None,
                    is_live: true,
                    started_at: Some(250),
                    online: Some(10),
                    stable_id: None,
                    extra: serde_json::Value::Null,
                },
            )
            .unwrap();
        rec.db
            .exec_batch_for_test(
                "UPDATE room SET title_include='新', record_qn=4, \
                 split_max_duration_sec=600, split_max_size_mb=128 WHERE id='r1';",
            )
            .unwrap();
        let gate = rec.room_start_gate("r1");
        let generation = gate.removed_generation.load(Ordering::SeqCst);
        let fresh = rec
            .check_room_start_with_title("r1", &gate, generation, true, Some("新标题"))
            .expect("自动开录复查应返回最新行");
        assert_eq!(fresh.title, "新标题");
        assert_eq!(fresh.started_at, Some(250));
        assert_eq!(stale.title, "旧标题", "旧快照不能被直接用于开录");

        let (settings, record_qn, _prefs, split, _post) = rec.effective_start_settings(&fresh);
        assert_eq!(settings.split_max_duration_sec, 600);
        assert_eq!(settings.split_max_size_mb, 128);
        assert_eq!(record_qn, 4);
        assert_eq!(split.max_duration, Some(Duration::from_secs(600)));
        assert_eq!(split.max_size, Some(128 * 1024 * 1024));

        let dir = tempfile::tempdir().unwrap();
        let path = session_path(
            dir.path(),
            &crate::filename::NameParts {
                platform_id: &fresh.platform,
                platform: "哔哩哔哩",
                host: &fresh.host_name,
                title: &fresh.title,
                area: fresh.area_name.as_deref().unwrap_or(""),
                room_key: &fresh.room_key,
                qn: 10_000,
            },
            250,
            "flv",
            &rec.naming(),
        );
        assert!(
            path.to_string_lossy().contains("新标题"),
            "文件名应使用最新标题: {}",
            path.display()
        );
        assert!(!path.to_string_lossy().contains("旧标题"));

        // Active.title is initialized from the latest trusted title: after 5s the
        // title tracker must see no diff and must not create a spurious split at t=0.
        crate::monitor::evidence::seed_scene(
            "r1",
            "bilibili",
            fresh.started_at,
            None,
            Some(fresh.title.as_str()),
        );
        let mut active = test_active("r1", "s1", &path, dummy_child(), &fresh.title);
        active.live_started_at = fresh.started_at;
        active.title_checked = Instant::now() - Duration::from_secs(6);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.track_title("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert!(active.title_changes.is_empty(), "不应在 5 秒后误切第 0 段");
            assert_eq!(active.title, "新标题");
            assert_eq!(active.live_started_at, Some(250));
        }
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        crate::monitor::evidence::forget("r1");
    }

    #[tokio::test]
    async fn track_title_ignores_missing_and_cuts_only_on_real_rename() {
        let rec = test_recorder("track-title-first");
        let id = "track-title-first-room";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        crate::monitor::evidence::forget(id);
        let mut active = test_active(id, "s1", &path, dummy_child(), "");
        active.title_checked = Instant::now() - Duration::from_secs(6);
        rec.inner.lock().unwrap().insert(id.into(), active);

        // 空标题开录后的首个有效标题只作为比较基准，不切出开场短片。
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, Some("排位上分"));
        rec.track_title(id);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get(id).unwrap();
            assert_eq!(active.title, "排位上分");
            assert!(active.title_changes.is_empty(), "首次取得标题不得触发分割");
        }

        // 同标题不产生改名；未知/缺失也不覆盖已知标题或制造改名。
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut(id).unwrap().title_checked = Instant::now() - Duration::from_secs(6);
        }
        rec.track_title(id);
        crate::monitor::evidence::forget(id);
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, None);
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut(id).unwrap().title_checked = Instant::now() - Duration::from_secs(6);
        }
        rec.track_title(id);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get(id).unwrap();
            assert_eq!(active.title, "排位上分");
            assert!(active.title_changes.is_empty());
        }

        // 真实改名记录一次变化；关闭标题分割时仍更新展示标题但不切分。
        crate::monitor::evidence::forget(id);
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, Some("巅峰赛"));
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut(id).unwrap().title_checked = Instant::now() - Duration::from_secs(6);
        }
        rec.track_title(id);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get(id).unwrap();
            assert_eq!(active.title, "巅峰赛");
            assert_eq!(active.title_changes.len(), 1);
        }
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut(id).unwrap();
            active.split.on_title = false;
            active.title_checked = Instant::now() - Duration::from_secs(6);
        }
        crate::monitor::evidence::forget(id);
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, Some("新标题"));
        rec.track_title(id);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get(id).unwrap();
            assert_eq!(active.title, "新标题");
            assert_eq!(active.title_changes.len(), 1, "关闭分割后改名不追加切分点");
        }
        // 关闭分割时首个有效标题同样只更新 Active.title。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut(id).unwrap();
            active.title.clear();
            active.title_checked = Instant::now() - Duration::from_secs(6);
        }
        crate::monitor::evidence::forget(id);
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, Some("首个标题"));
        rec.track_title(id);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get(id).unwrap();
            assert_eq!(active.title, "首个标题");
            assert_eq!(active.title_changes.len(), 1);
        }

        let mut active = rec.inner.lock().unwrap().remove(id).unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        crate::monitor::evidence::forget(id);
    }

    #[tokio::test]
    async fn failed_v2_upgrade_keeps_old_session_watcher_alive_and_attached() {
        let rec = Arc::new(test_recorder("f03-v2"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        let old = test_active("r1", "old-session", &path, dummy_child(), "标题");
        rec.inner.lock().unwrap().insert("r1".into(), old);
        assert!(rec.reserve_watcher("r1", "old-session"));

        // Simulate v2 upgrade: mark upgrading, detach old Active, and let the
        // new-session start take >1.2s before failing.
        rec.set_upgrading("r1", true);
        let old = rec.inner.lock().unwrap().remove("r1").unwrap();
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert!(
            rec.watcher_should_continue("r1", "old-session"),
            "v2 升级窗口内旧 watcher 不能提前退出"
        );

        // Failure: restore old Active and clear upgrading, then re-attach watcher.
        rec.inner.lock().unwrap().insert("r1".into(), old);
        rec.set_upgrading("r1", false);
        assert!(
            !rec.reserve_watcher("r1", "old-session"),
            "原 watcher 仍存活时不得重复挂载"
        );
        assert!(rec.watcher_should_continue("r1", "old-session"));
        assert!(rec.active("r1").is_some());

        // Simulate a dead watcher: releasing then reserving re-attaches once.
        rec.release_watcher("r1", "old-session");
        assert!(rec.reserve_watcher("r1", "old-session"));
        assert!(!rec.reserve_watcher("r1", "old-session"));

        // After stop/finalize removes Active, watcher exits cleanly.
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        assert!(!rec.watcher_should_continue("r1", "old-session"));
        rec.release_watcher("r1", "old-session");
    }

    #[tokio::test]
    async fn finalize_checks_session_dir_and_classifies_both_disk_full_exit_codes() {
        let rec = test_recorder("f04-disk");
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("old-media");
        std::fs::create_dir_all(&session_dir).unwrap();
        let source = session_dir.join("live.flv");
        std::fs::write(&source, b"x").unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        rec.set_media_root(blocker.join("new-media"));
        assert_eq!(
            rec.session_disk_status(&source).await,
            crate::disk::DiskStatus::Ready,
            "应按录制实际落盘目录检查，而不是切换后的 media_root"
        );
        assert_eq!(
            crate::disk::status(&rec.media_root()),
            crate::disk::DiskStatus::Missing
        );

        assert!(ffmpeg_exited_with_disk_full(Some(228)));
        assert!(ffmpeg_exited_with_disk_full(Some(-28)));
        assert!(!ffmpeg_exited_with_disk_full(Some(1)));
        assert!(!ffmpeg_exited_with_disk_full(Some(-1)));
        assert!(!ffmpeg_exited_with_disk_full(None));
        assert_eq!(
            classify_abnormal_exit_disk(Some(-28), crate::disk::DiskStatus::Ready),
            Some("disk_full")
        );
        assert_eq!(
            classify_abnormal_exit_disk(Some(228), crate::disk::DiskStatus::Ready),
            Some("disk_full")
        );
    }

    #[tokio::test]
    async fn stop_during_respawn_aborts_before_spawn_and_preserves_pid_marker() {
        let rec = Arc::new(test_recorder("f05-respawn"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let marker = pid_file(&source);
        std::fs::write(&marker, "4242").unwrap();

        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.stop_reason = Some("stopped".into());
        rec.inner.lock().unwrap().insert("r1".into(), active);
        let result = rec
            .replace_respawn_child(
                "r1",
                "s1",
                RespawnSpawn {
                    cdn: None,
                    path: &source,
                    url: "http://127.0.0.1:9/unreachable",
                    headers: &[],
                    start_number: 1,
                    segment_secs: 60,
                    candidate_name: "原画",
                    group_name: "线路1",
                    actual_qn: 10_000,
                    count_restart: true,
                    count_upgrade: false,
                    notice_kind: "quality_fallback",
                    restarts: 0,
                    requested_qn: 10_000,
                    media_input: None,
                    check_boundary: false,
                    old_parts: &[],
                    egress_key: 0,
                },
            )
            .await;
        assert!(matches!(result, ReplaceOutcome::Cancelled));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "4242");

        // Removed room must also abort before spawning/overwriting PID.
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at) \
                 VALUES('r1','bilibili','1','fixture','标题',1,1);",
            )
            .unwrap();
        rec.inner.lock().unwrap().get_mut("r1").unwrap().stop_reason = None;
        rec.mark_room_removed("r1").await.unwrap();
        let result = rec
            .replace_respawn_child(
                "r1",
                "s1",
                RespawnSpawn {
                    cdn: None,
                    path: &source,
                    url: "http://127.0.0.1:9/unreachable",
                    headers: &[],
                    start_number: 1,
                    segment_secs: 60,
                    candidate_name: "原画",
                    group_name: "线路1",
                    actual_qn: 10_000,
                    count_restart: true,
                    count_upgrade: false,
                    notice_kind: "quality_fallback",
                    restarts: 0,
                    requested_qn: 10_000,
                    media_input: None,
                    check_boundary: false,
                    old_parts: &[],
                    egress_key: 0,
                },
            )
            .await;
        assert!(matches!(result, ReplaceOutcome::Cancelled));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "4242");

        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        remove_pid_file(&source);
    }

    #[tokio::test]
    async fn respawn_rollback_restores_original_pid_marker_without_double_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let marker = pid_file(&source);
        let doubled = pid_file(&marker);

        std::fs::write(&marker, "4242").unwrap();
        std::fs::write(&marker, "9999").unwrap();
        restore_respawn_pid_marker(source.clone(), Some(b"4242".to_vec())).await;
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "4242");
        assert!(
            !doubled.exists(),
            "恢复 PID 不能写到 .ffmpeg.pid.ffmpeg.pid：{}",
            doubled.display()
        );

        // 原来没有 marker 时回滚应删掉新写入的 PID，也不能留下双后缀垃圾文件。
        std::fs::write(&marker, "9999").unwrap();
        restore_respawn_pid_marker(source.clone(), None).await;
        assert!(!marker.exists());
        assert!(!doubled.exists());
    }

    #[test]
    fn refresh_clears_only_detection_errors_and_waits_for_two_offline_checks() {
        let recorder = test_recorder("refresh");
        recorder.note_detect_error("room", "try again");
        assert!(recorder.clear_detect_error("room"));
        assert_eq!(recorder.last_error("room"), None);
        recorder.note_detect_error("room", "try again");
        recorder.set_error("room", "disk unavailable");
        assert!(recorder.clear_detect_error("room"));
        assert_eq!(
            recorder.last_error("room").as_deref(),
            Some("disk unavailable")
        );

        let rid = "refresh-shared-confirm";
        recorder.mark_ended(rid);
        assert_eq!(
            crate::monitor::evidence::observe_parts(rid, 1, false, None),
            crate::monitor::evidence::Verdict::OfflinePending
        );
        assert!(recorder.auto_blocked(rid, None));
        let crate::monitor::evidence::Verdict::OfflineReady(token) =
            crate::monitor::evidence::observe_parts(rid, 2, false, None)
        else {
            panic!("两次独立离线应到期");
        };
        assert!(recorder.commit_offline_end(rid, token));
        assert!(!recorder.commit_offline_end(rid, token));
        assert!(!recorder.auto_blocked(rid, None));
        recorder.mark_ended(rid);
        assert!(recorder.new_session_after_offline(rid));
        crate::monitor::evidence::forget(rid);
    }

    #[test]
    fn new_session_requires_a_confirmed_offline_first() {
        // 平台单次误报在播不能解除上一场的静默；只有「先离线、后在播」才是新一场（H7）。
        let recorder = test_recorder("h7");
        recorder.mark_ended("r1");
        recorder
            .suppressed
            .lock()
            .expect("锁")
            .insert("r1".to_string(), 0);
        assert!(!recorder.new_session_after_offline("r1"));
        assert!(recorder.auto_blocked("r1", None));
        assert!(recorder.auto_suppressed("r1"));

        recorder.note_offline_seen("r1");
        assert!(recorder.new_session_after_offline("r1"));
        assert!(!recorder.auto_blocked("r1", None));
        assert!(!recorder.auto_suppressed("r1"));
        // 记号只消费一次，不会把之后的静默也一路放行。
        assert!(!recorder.new_session_after_offline("r1"));
        // 没有静默可解时返回 false，不刷「按新一场处理」的日志。
        recorder.note_offline_seen("r2");
        assert!(!recorder.new_session_after_offline("r2"));
    }

    #[tokio::test]
    async fn shutdown_waits_for_finalizing_watcher_even_after_active_is_empty() {
        let rec = test_recorder("drain");
        let work = rec.watcher_work.read().await;
        let drain = rec.drain_watchers();
        tokio::pin!(drain);
        assert!(futures_util::poll!(drain.as_mut()).is_pending());
        assert!(rec.is_shutting_down());
        assert_eq!(rec.active_count(), 0);
        drop(work);
        let _guard = drain.await;
    }

    #[test]
    fn idle_shutdown_waits_for_inflight_and_obeys_cancel() {
        let rec = test_recorder("idle-shutdown");
        let start = rec.begin_start("r1");
        assert!(!rec.begin_shutdown_if_idle(|| true));
        drop(start);
        let work = rec.watcher_work.try_read().unwrap();
        assert!(!rec.begin_shutdown_if_idle(|| true));
        drop(work);
        assert!(!rec.begin_shutdown_if_idle(|| false));
        assert!(!rec.is_shutting_down());
        assert!(rec.begin_shutdown_if_idle(|| true));
        assert!(rec.is_shutting_down());
    }

    #[test]
    fn recording_transition_is_display_only_and_prioritizes_new_start() {
        let rec = test_recorder("recording-transition");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at)
             VALUES('r1','bilibili','1','fixture','demo',1,1);",
            )
            .unwrap();
        let phase = || rec.room_view("r1").unwrap().recording_transition;
        assert_eq!(phase(), None);
        rec.finalizing.lock().unwrap().insert("r1".into());
        assert_eq!(phase().as_deref(), Some("finalizing"));
        rec.register_background_finalize("old", "r1");
        rec.finalizing.lock().unwrap().clear();
        assert_eq!(phase().as_deref(), Some("finalizing"));
        rec.background_finalizes.lock().unwrap().clear();
        let start = rec.begin_start("r1");
        assert_eq!(phase().as_deref(), Some("starting"));
        let center = crate::task_center::build(
            &rec.db,
            &rec,
            &crate::jobs::Jobs::new(),
            &Default::default(),
            None,
            10,
        )
        .unwrap();
        assert_eq!(center.summary.recording, 0);
        assert_eq!(center.running[0].stage, "starting");
        rec.register_background_finalize("old", "r1");
        assert_eq!(phase().as_deref(), Some("starting"));
        drop(start);
        assert_eq!(phase().as_deref(), Some("finalizing"));
        rec.background_finalizes.lock().unwrap().clear();
        assert_eq!(phase(), None);
    }

    #[test]
    fn starting_rooms_lists_inflight_starts() {
        // 退出流程要看得到「开录中但还没挂进 active」的房间（H6）。
        let recorder = test_recorder("h6");
        assert!(recorder.starting_rooms().is_empty());
        let guard = recorder.begin_start("r1");
        assert_eq!(recorder.starting_rooms(), vec!["r1".to_string()]);
        drop(guard);
        assert!(recorder.starting_rooms().is_empty());
    }

    fn task_center_for(recorder: &Recorder) -> omnirec_ipc::TaskCenter {
        crate::task_center::build(
            &recorder.db,
            recorder,
            &crate::jobs::Jobs::new(),
            &Default::default(),
            Some("ffmpeg"),
            50,
        )
        .expect("任务中心快照")
    }

    #[test]
    fn task_center_shows_unconfirmed_trial_once_as_starting_placeholder() {
        let rec = test_recorder("task-center-trial-placeholder");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host','room',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-1','r1',100,NULL,'recording',0,'recording');",
            )
            .unwrap();
        let attempt = rec.begin_start("r1");
        rec.note_start_session_created("r1", "trial-1");

        let center = task_center_for(&rec);
        assert_eq!(center.running.len(), 1, "同一开录尝试只能出现一条运行项");
        assert_eq!(center.running[0].id, "starting:r1");
        assert_eq!(center.running[0].state, "recording");
        assert_eq!(center.running[0].stage, "starting");
        assert_eq!(center.summary.running, 1, "DB 试录行不能虚增运行数");
        assert_eq!(
            center.summary.recording, 0,
            "未确认首帧的试录不能计为正式录制"
        );
        assert!(center.running.iter().all(|run| run.id != "session:trial-1"));
        assert!(center.history.iter().all(|run| run.id != "session:trial-1"));
        assert!(rec.db.get_session("trial-1").unwrap().is_some());

        drop(attempt);
    }

    #[tokio::test]
    async fn task_center_suppresses_starting_placeholder_once_claimed_session_is_active() {
        let rec = test_recorder("task-center-active-overlap");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host','room',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-1','r1',100,NULL,'recording',0,'recording');",
            )
            .unwrap();
        let attempt = rec.begin_start("r1");
        rec.note_start_session_created("r1", "trial-1");
        let active = test_active(
            "r1",
            "trial-1",
            Path::new("/tmp/omnirec-task-center-trial.flv"),
            dummy_child(),
            "room",
        );
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // active.insert 后 slot.finish 前的重叠：开录尝试仍在途，但同一会话已正式接管。
        let center = task_center_for(&rec);
        assert_eq!(center.running.len(), 1, "重叠窗口不能同时出现占位与正式行");
        assert_eq!(center.running[0].id, "session:trial-1");
        assert_eq!(center.running[0].state, "recording");
        assert_eq!(center.running[0].stage, "recording");
        assert_eq!(center.summary.running, 1);
        assert!(center.running.iter().all(|run| run.id != "starting:r1"));

        drop(attempt);
        let after_finish = task_center_for(&rec);
        assert_eq!(after_finish.running.len(), 1);
        assert_eq!(after_finish.running[0].id, "session:trial-1");

        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }

    #[test]
    fn task_center_hides_failed_trial_retries_and_keeps_old_same_room_sessions() {
        let rec = test_recorder("task-center-retry-history");
        let now = crate::db::now_ts();
        rec.db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host','room',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_size,post_state)
                 VALUES('old-done','r1',10,20,'finished','stopped',100,'done'),
                       ('old-final','r1',30,NULL,'recording',NULL,50,'recording');
                 UPDATE record_session SET file_path='/tmp/old-final.flv', capture_closed_at={} WHERE id='old-final';
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-a','r1',200,NULL,'recording',0,'recording'),
                       ('trial-b','r1',300,NULL,'recording',0,'recording');",
                now.saturating_sub(5)
            ))
            .unwrap();
        let attempt = rec.begin_start("r1");
        rec.note_start_session_created("r1", "trial-a");
        rec.note_start_session_discarded("trial-a");
        rec.note_start_session_created("r1", "trial-b");

        let center = task_center_for(&rec);
        assert_eq!(center.running.len(), 1);
        assert_eq!(center.running[0].id, "starting:r1");
        assert_eq!(center.summary.running, 1);
        assert_eq!(center.summary.recording, 0);
        assert!(center.running.iter().all(|run| run.id != "session:trial-a"));
        assert!(center.running.iter().all(|run| run.id != "session:trial-b"));

        // 同房旧场（已结束）与独立收尾中的旧场都必须保留，不能被新尝试按房间号吞掉。
        let history_ids: Vec<&str> = center.history.iter().map(|run| run.id.as_str()).collect();
        assert!(history_ids.contains(&"session:old-done"), "{history_ids:?}");
        assert!(
            history_ids.contains(&"session:old-final"),
            "{history_ids:?}"
        );
        assert!(!history_ids.contains(&"session:trial-a"));
        assert!(!history_ids.contains(&"session:trial-b"));
        drop(attempt);
    }

    #[test]
    fn task_center_discarded_trial_session_stays_hidden_after_attempt_ends() {
        let rec = test_recorder("task-center-trial-tombstone");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host','room',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-gone','r1',100,NULL,'recording',0,'recording');",
            )
            .unwrap();
        let attempt = rec.begin_start("r1");
        rec.note_start_session_created("r1", "trial-gone");
        rec.note_start_session_discarded("trial-gone");
        drop(attempt);

        // 模拟数据库分页先于 cleanup_trial 删除读到残留行，随后通过已丢弃标记隐藏。
        let center = task_center_for(&rec);
        assert!(center.running.is_empty(), "试录失败后不应残留假录制行");
        assert!(center.history.is_empty());
        assert_eq!(center.summary.running, 0);
        assert_eq!(center.summary.recording, 0);
    }

    #[tokio::test]
    async fn task_center_recording_snapshot_holds_starting_lock_across_active_read() {
        let rec = Arc::new(test_recorder("task-center-snapshot-lock"));
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host','room',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-1','r1',100,NULL,'recording',0,'recording');",
            )
            .unwrap();
        rec.starting.lock().unwrap().insert_room("r1");
        let active = test_active(
            "r1",
            "trial-1",
            Path::new("/tmp/omnirec-task-center-snapshot-lock.flv"),
            dummy_child(),
            "room",
        );
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let snapshot_rec = Arc::clone(&rec);
        let snapshot_thread = std::thread::spawn(move || {
            snapshot_rec.task_center_recording_state_checked(|| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        entered_rx.recv().unwrap();

        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
        let mutate_rec = Arc::clone(&rec);
        let mutate_thread = std::thread::spawn(move || {
            mutate_rec.note_start_session_created("r1", "trial-1");
            claimed_tx.send(()).unwrap();
            mutate_rec.inner.lock().unwrap().insert("r1".into(), active);
        });
        // 快照读取 active 前持有 starting：新 claim 必须等待，不能插入空关联占位 + active 的中间态。
        assert!(matches!(
            claimed_rx.recv_timeout(Duration::from_millis(80)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        release_tx.send(()).unwrap();
        let snapshot = snapshot_thread.join().unwrap();
        assert!(snapshot.recordings.is_empty());
        let attempt = snapshot
            .starting
            .iter()
            .find(|attempt| attempt.room_id == "r1")
            .expect("r1 开录占位");
        assert!(attempt.session_ids.is_empty());

        claimed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        mutate_thread.join().unwrap();
        let after = rec.task_center_recording_state();
        assert_eq!(after.recordings.len(), 1);
        assert_eq!(after.recordings[0].session_id, "trial-1");
        let attempt = after
            .starting
            .iter()
            .find(|attempt| attempt.room_id == "r1")
            .expect("r1 开录占位");
        assert_eq!(attempt.session_ids, vec!["trial-1".to_string()]);
        assert_eq!(rec.active_session_ids(), vec!["trial-1".to_string()]);

        // 关联与会话都落地后仍只展示正式会话一次。
        let center = task_center_for(&rec);
        assert_eq!(center.running.len(), 1);
        assert_eq!(center.running[0].id, "session:trial-1");
        assert!(center.running.iter().all(|run| run.id != "starting:r1"));

        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
        rec.starting.lock().unwrap().remove_room("r1");
    }

    #[tokio::test]
    async fn task_center_scopes_starting_attempt_associations_per_room_and_session() {
        let rec = test_recorder("task-center-room-scope");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','host1','room1',1,1),
                       ('r2','douyu','2','https://www.douyu.com/2','host2','room2',1,1);
                 INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
                 VALUES('trial-r1','r1',100,NULL,'recording',0,'recording'),
                       ('trial-r2','r2',200,NULL,'recording',0,'recording');",
            )
            .unwrap();
        let attempt_r1 = rec.begin_start("r1");
        rec.note_start_session_created("r1", "trial-r1");
        let attempt_r2 = rec.begin_start("r2");
        rec.note_start_session_created("r2", "trial-r2");
        let active = test_active(
            "r2",
            "trial-r2",
            Path::new("/tmp/omnirec-task-center-r2.flv"),
            dummy_child(),
            "room2",
        );
        rec.inner.lock().unwrap().insert("r2".into(), active);

        let center = task_center_for(&rec);
        assert_eq!(center.running.len(), 2);
        assert!(center.running.iter().any(|run| run.id == "starting:r1"));
        assert!(center
            .running
            .iter()
            .any(|run| run.id == "session:trial-r2"));
        assert!(center
            .running
            .iter()
            .all(|run| run.id != "session:trial-r1"));
        assert!(center.running.iter().all(|run| run.id != "starting:r2"));
        assert_eq!(center.summary.running, 2);
        assert_eq!(center.summary.recording, 1);

        drop(attempt_r1);
        drop(attempt_r2);
        let mut active = rec.inner.lock().unwrap().remove("r2").unwrap();
        stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn restored_room_rejects_starts_issued_before_removal() {
        let recorder = test_recorder("p1-start-removal");
        recorder
            .db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at)
             VALUES('r1','bilibili','1','fixture','allowed',1,1);",
            )
            .unwrap();
        let gate = recorder.room_start_gate("r1");
        let old = gate.removed_generation.load(Ordering::SeqCst);
        assert!(recorder.check_room_start("r1", &gate, old, true).is_ok());
        recorder.mark_room_removed("r1").await.unwrap();
        assert!(recorder.db.room_removed("r1").unwrap());
        recorder.db.restore_room("r1").unwrap();
        assert!(recorder.check_room_start("r1", &gate, old, true).is_err());
        let fresh = gate.removed_generation.load(Ordering::SeqCst);
        assert!(recorder.check_room_start("r1", &gate, fresh, true).is_ok());

        recorder
            .db
            .exec_batch_for_test(
                "UPDATE room SET title_include='LLOWED',title_exclude='BLOCKED' WHERE id='r1';",
            )
            .unwrap();
        assert!(recorder
            .check_room_start_with_title("r1", &gate, fresh, true, Some("allowed"))
            .is_ok());
        for title in ["other", "allowed BLOCKED"] {
            recorder
                .db
                .exec_batch_for_test(&format!("UPDATE room SET title='{title}' WHERE id='r1';"))
                .unwrap();
            assert!(recorder
                .check_room_start_with_title("r1", &gate, fresh, true, Some(title))
                .is_err());
            assert!(recorder.check_room_start("r1", &gate, fresh, false).is_ok());
        }
    }

    #[test]
    fn manual_stop_suppresses_auto_start() {
        let recorder = test_recorder("suppress");
        let room = "legacy-suppress-room";
        assert!(!recorder.auto_suppressed(room));
        recorder.record_manual_stop(room);
        assert!(recorder.auto_suppressed(room));
        recorder.resume_auto(room);
        assert!(!recorder.auto_suppressed(room));
    }

    #[test]
    fn soop_manual_stop_survives_restart_only_for_matching_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let restart = || {
            let db = Arc::new(Db::open(&path).unwrap());
            let rec = Recorder::new(db, dir.path().to_owned(), None);
            rec.restore_soop_manual_stops().unwrap();
            rec
        };
        let id = "soop-stop-restart";
        let rec = restart();
        stop_test_room(&rec, id);
        rec.record_manual_stop(id);
        assert!(rec.db.soop_manual_stops().unwrap().is_empty());
        rec.db
            .exec_batch_for_test("UPDATE room SET platform='soop', internal_room_id='61002'")
            .unwrap();
        rec.record_manual_stop(id);
        drop(rec);

        let rec = restart();
        assert!(rec.auto_suppressed(id));
        assert!(rec.reject_suppressed_auto_start(id, true).is_err());
        assert!(rec.reject_suppressed_auto_start(id, false).is_ok());
        rec.db
            .exec_batch_for_test("UPDATE room SET monitor_paused=1, is_live=0, started_at=NULL")
            .unwrap();
        drop(rec);
        let rec = restart();
        assert!(rec.auto_suppressed(id));
        rec.resume_auto(id);
        drop(rec);
        let rec = restart();
        assert!(!rec.auto_suppressed(id));
        rec.record_manual_stop(id);
        rec.db
            .exec_batch_for_test(
                "UPDATE room SET internal_room_id='61003', is_live=1, monitor_paused=0",
            )
            .unwrap();
        drop(rec);
        let rec = restart();
        assert!(!rec.auto_suppressed(id));
        rec.record_manual_stop(id);
        assert_eq!(rec.db.soop_manual_stops().unwrap(), [id]);
        rec.db.delete_room(id).unwrap();
        rec.db.restore_room(id).unwrap();
        drop(rec);
        assert!(!restart().auto_suppressed(id));
    }

    #[test]
    fn manual_stop_only_blocks_the_same_live_session() {
        let recorder = test_recorder("suppress-next");
        let room = "legacy-suppress-next-room";
        crate::monitor::evidence::forget(room);
        recorder.record_manual_stop(room);
        // 只有展示开播时间变化：没有已确认换场，不能解锁。
        assert!(recorder.auto_suppressed(room));
        // 取得真实场次证据并确认换场后才解除上一场停录。
        crate::monitor::evidence::seed_scene(room, "bilibili", Some(100), None, Some("旧标题"));
        assert_eq!(
            crate::monitor::evidence::observe_parts(room, 1, true, Some(200)),
            crate::monitor::evidence::Verdict::Live
        );
        let conf = crate::monitor::evidence::confirm_scene(
            room,
            "bilibili",
            Some(200),
            None,
            Some("新标题"),
        );
        assert!(conf.new_scene);
        assert!(!recorder.auto_suppressed(room));
        crate::monitor::evidence::forget(room);
    }

    #[test]
    fn natural_end_blocks_auto_start_until_offline_or_new_live() {
        let recorder = test_recorder("ended");
        let room = "legacy-ended-room";
        crate::monitor::evidence::forget(room);
        recorder.mark_ended(room);
        assert!(recorder.auto_blocked(room, Some(100)));
        // 仅展示时间不同（秒/毫秒、回填或回退）不能解除结束静默。
        assert!(recorder.auto_blocked(room, Some(200)));
        assert!(recorder.auto_blocked(room, Some(100_000)));
        // 成功看到离线后解除。
        recorder.resume_auto(room);
        assert!(!recorder.auto_blocked(room, Some(100)));
        // 取得真实场次证据并确认换场后才解除。
        recorder.mark_ended(room);
        crate::monitor::evidence::seed_scene(room, "bilibili", Some(100), None, Some("旧标题"));
        assert_eq!(
            crate::monitor::evidence::observe_parts(room, 1, true, Some(200)),
            crate::monitor::evidence::Verdict::Live
        );
        let conf = crate::monitor::evidence::confirm_scene(
            room,
            "bilibili",
            Some(200),
            None,
            Some("新标题"),
        );
        assert!(conf.new_scene);
        assert!(!recorder.auto_blocked(room, Some(200)));
        assert!(!recorder.auto_blocked(room, Some(100)));
        crate::monitor::evidence::forget(room);
    }

    #[test]
    fn platform_probe_covers_clean_eof_and_half_closed_stream() {
        // 干净 EOF：复核预算没用完就问平台（R1）。
        assert!(should_probe_platform(None, true, false, 0));
        assert!(should_probe_platform(
            None,
            true,
            false,
            MAX_EOF_RETRIES - 1
        ));
        // 复核次数用尽后不再问平台，避免「在播但没流」时无限重连（R1）。
        assert!(!should_probe_platform(None, true, false, MAX_EOF_RETRIES));
        // 非 0 退出但活过了秒退门槛：半关连接也会让 ffmpeg 报错，同样要问（A11）。
        assert!(should_probe_platform(None, false, false, 0));
        // 用户停录、秒退走各自的分支。
        assert!(!should_probe_platform(Some("stopped"), true, false, 0));
        assert!(!should_probe_platform(
            Some("stream_ended"),
            false,
            false,
            0
        ));
        assert!(!should_probe_platform(None, true, true, 0));
    }

    #[test]
    fn only_confirmed_offline_unblocks_jitter() {
        let recorder = test_recorder("jitter-plain");
        // 没经过「确认离线」的自然结束：按 S2 挡满 10 分钟。
        recorder.mark_ended("r1");
        assert!(recorder.auto_blocked("r1", Some(100)));
    }

    #[test]
    fn jitter_after_confirmed_offline_unblocks_auto_start() {
        let recorder = test_recorder("jitter-confirmed");
        // 监控确认离线后才停的录：记下「确认下播」。
        recorder.note_offline_stop("r1");
        recorder.mark_ended("r1");
        // 平台抖动：开播时间没变又报在播 → 立刻解除静默（A8）。
        assert!(!recorder.auto_blocked("r1", Some(100)));
        // 解除是一次性的：标记已消费，不会反复放行。
        assert!(!recorder.auto_blocked("r1", Some(100)));
    }

    #[test]
    fn confirmed_end_keeps_blocking_while_platform_says_offline() {
        let recorder = test_recorder("confirmed-offline");
        recorder.note_offline_stop("r1");
        recorder.mark_ended("r1");
        // 平台仍说离线（live_started 为空）：静默照旧，等真正开播再放行。
        assert!(recorder.auto_blocked("r1", None));
        let plain = test_recorder("mark-consumed");
        plain.note_offline_stop("r2");
        plain.mark_ended("r2");
        plain.mark_ended("r3");
        assert!(plain.auto_blocked("r3", Some(100)), "标记不能被别场消费");
    }

    #[test]
    fn monitor_start_rechecks_removed_or_paused_rooms() {
        assert!(monitor_start_allowed(false, false));
        assert!(!monitor_start_allowed(true, false));
        assert!(!monitor_start_allowed(false, true));
        assert!(!monitor_start_allowed(true, true));
    }

    #[test]
    fn enospc_exit_is_classified_as_disk_full() {
        assert!(ffmpeg_exited_with_disk_full(Some(228)));
        assert!(!ffmpeg_exited_with_disk_full(Some(1)));
        assert!(!ffmpeg_exited_with_disk_full(None));
    }

    #[test]
    fn abnormal_exit_distinguishes_disk_low_and_disk_missing() {
        use crate::disk::DiskStatus;
        assert_eq!(
            classify_abnormal_exit_disk(Some(228), DiskStatus::Ready),
            Some("disk_full")
        );
        assert_eq!(
            classify_abnormal_exit_disk(Some(228), DiskStatus::Missing),
            Some("disk_full")
        );
        assert_eq!(
            classify_abnormal_exit_disk(Some(1), DiskStatus::Low),
            Some("disk_full")
        );
        assert_eq!(
            classify_abnormal_exit_disk(Some(1), DiskStatus::Missing),
            Some("disk_lost")
        );
        assert_eq!(
            classify_abnormal_exit_disk(None, DiskStatus::Missing),
            Some("disk_lost")
        );
        assert_eq!(
            classify_abnormal_exit_disk(Some(1), DiskStatus::Ready),
            None
        );
    }

    #[test]
    fn repeated_failures_enter_long_cooldown() {
        let recorder = test_recorder("hard-failures");
        assert!(!recorder.in_failure_cooldown("r1"));
        // 头两次只是重试，第三次才进入长冷却（R6/R7）。
        assert_eq!(recorder.note_hard_failure("r1"), 1);
        assert!(!recorder.in_failure_cooldown("r1"));
        assert_eq!(recorder.note_hard_failure("r1"), 2);
        assert!(!recorder.in_failure_cooldown("r1"));
        assert_eq!(recorder.note_hard_failure("r1"), 3);
        assert!(recorder.in_failure_cooldown("r1"));
        // 成功录完一场后从零开始。
        recorder.clear_hard_failure("r1");
        assert!(!recorder.in_failure_cooldown("r1"));
        assert_eq!(recorder.note_hard_failure("r1"), 1);
    }

    #[test]
    fn repeated_start_failures_enter_cooldown() {
        let recorder = test_recorder("start-failures");
        assert!(!recorder.in_start_cooldown("r1"));
        // 头两次仍重试，第三次才进冷却（G5）。
        recorder.note_start_failure("r1");
        recorder.note_start_failure("r1");
        assert!(!recorder.in_start_cooldown("r1"));
        recorder.note_start_failure("r1");
        assert!(recorder.in_start_cooldown("r1"));
        recorder.clear_start_failure("r1");
        assert!(!recorder.in_start_cooldown("r1"));
    }

    #[test]
    fn start_failure_classification_skips_user_intent() {
        // 房间没了：重试也不会变好，不该算进「连续开录失败」。
        assert!(!start_failure_is_counted(&AppError::User(
            "房间已移除或监控已暂停".into()
        )));
        // 鉴权 / 取流失败：冷却后再试才合理。
        assert!(start_failure_is_counted(&AppError::Platform {
            code: "auth",
            message: "登录已过期".into()
        }));
        assert!(start_failure_is_counted(&AppError::Ffmpeg(
            "no stream".into()
        )));
        // 库错误不归因于源。
        assert!(!start_failure_is_counted(&AppError::Db("disk io".into())));
    }

    #[tokio::test]
    async fn late_offline_and_disk_callbacks_only_stop_their_own_capture() {
        let rec = test_recorder("old-stop");
        let mut active = test_active(
            "callback",
            "second",
            Path::new("test.flv"),
            dummy_child(),
            "second",
        );
        stop_test_active(&mut active).await;
        rec.inner.lock().unwrap().insert("callback".into(), active);
        for reason in ["stream_ended", "disk_lost", "disk_full"] {
            assert!(!rec.stop_observed_session("callback", "first", reason));
            assert_eq!(rec.stop_reason("callback"), None);
        }
        assert!(!rec.offline_stops.lock().unwrap().contains("callback"));
        assert!(rec.stop_observed_session("callback", "second", "stream_ended"));
        assert_eq!(rec.stop_reason("callback").as_deref(), Some("stream_ended"));
        assert!(!rec.stop_observed_session("callback", "second", "disk_lost"));
    }

    pub(super) fn stop_test_room(rec: &Recorder, id: &str) -> RoomRecord {
        rec.db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,auto_record,title_exclude,created_at,updated_at) VALUES('{id}','bilibili','123','https://example.org/123','昨日重播','host',1,1,'重播',1,1);"
            ))
            .unwrap();
        rec.db.get_room(id).unwrap().unwrap()
    }

    fn stop_test_info(title: &str, started_at: Option<i64>) -> crate::platform::RoomInfo {
        crate::platform::RoomInfo {
            host_name: "host".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at,
            online: None,
            stable_id: Some("123".into()),
            extra: serde_json::json!({}),
        }
    }

    fn prepare_pending_scene(rec: &Recorder, room: &RoomRecord) -> scene_start::SceneStartContext {
        use crate::monitor::evidence;
        evidence::forget(&room.id);
        evidence::seed_scene(&room.id, &room.platform, Some(100), None, Some("旧标题"));
        let info = stop_test_info("新场标题", Some(200));
        assert_eq!(evidence::observe(room, &info), evidence::Verdict::Live);
        let broker = StreamBroker::new();
        let outcome = rec.confirm_pending_scene(&broker, room, &info);
        let scene_start::SceneConfirmOutcome::Confirmed(conf) = outcome else {
            panic!("待核实新场应被确认");
        };
        scene_start::SceneStartContext {
            room_epoch: crate::monitor::room_epoch(&room.id),
            request_id: 1,
            scene_generation: conf.generation,
            scene_started_at: conf.started_at,
            scene_started_source: conf.source,
        }
    }

    async fn remove_stop_test_active(rec: &Recorder, room_id: &str) {
        let active = rec.inner.lock().unwrap().remove(room_id);
        if let Some(mut active) = active {
            stop_test_active(&mut active).await;
        }
    }

    #[tokio::test]
    async fn expected_stop_rejects_empty_and_old_session_without_side_effects() {
        let rec = test_recorder("expected-stop-stale");
        let room = stop_test_room(&rec, "expected-stop-stale");
        let started = prepare_pending_scene(&rec, &room);
        let mut active = test_active(&room.id, "s-new", Path::new("test.flv"), dummy_child(), "");
        active.title_review = title_review::Review::begin(&room, "s-new", true, "");
        assert!(active.title_review.is_some());
        rec.inner.lock().unwrap().insert(room.id.clone(), active);
        rec.set_error(&room.id, "等待确认本场标题");
        assert!(rec.scene_context_valid(&room.id, &started));

        for expected in ["", "   "] {
            let err = rec
                .stop_matched_session(&room.id, expected, "stopped")
                .expect_err("空会话必须拒绝");
            assert!(matches!(err, AppError::User(_)));
        }
        let err = rec
            .stop_matched_session(&room.id, "s-old", "stopped")
            .expect_err("旧会话确认必须拒绝");
        assert!(matches!(err, AppError::User(ref message) if message.contains("已变更")));

        assert_eq!(rec.stop_reason(&room.id), None, "同房间新场不得被停录");
        assert!(!rec.auto_suppressed(&room.id), "不得改动新场手停抑制");
        assert!(rec
            .inner
            .lock()
            .unwrap()
            .get(&room.id)
            .is_some_and(|active| active.title_review.is_some()));
        assert!(
            rec.scene_context_valid(&room.id, &started),
            "旧确认不得取消新场待启动"
        );
        assert_eq!(
            rec.last_error(&room.id).as_deref(),
            Some("等待确认本场标题")
        );
        assert!(rec.pending_stop.lock().unwrap().is_empty());
        assert!(!rec.starting.lock().unwrap().attempts.contains_key(&room.id));

        remove_stop_test_active(&rec, &room.id).await;
        crate::monitor::evidence::forget(&room.id);
    }

    #[test]
    fn expected_stop_rejects_missing_active_without_manual_side_effects() {
        let rec = test_recorder("expected-stop-missing");
        let room = stop_test_room(&rec, "expected-stop-missing");
        let started = prepare_pending_scene(&rec, &room);
        rec.set_error(&room.id, "等待确认本场标题");

        let err = rec
            .stop_matched_session(&room.id, "s-old", "stopped")
            .expect_err("没有 active 会话必须拒绝");
        assert!(matches!(err, AppError::User(ref message) if message.contains("已结束")));
        assert!(!rec.auto_suppressed(&room.id));
        assert!(rec.scene_context_valid(&room.id, &started));
        assert_eq!(
            rec.last_error(&room.id).as_deref(),
            Some("等待确认本场标题")
        );
        assert!(rec.pending_stop.lock().unwrap().is_empty());
        crate::monitor::evidence::forget(&room.id);
    }

    #[tokio::test]
    async fn expected_stop_matches_session_and_preserves_manual_semantics() {
        let rec = test_recorder("expected-stop-match");
        let room = stop_test_room(&rec, "expected-stop-match");
        let started = prepare_pending_scene(&rec, &room);
        rec.set_error(&room.id, "等待确认本场标题");
        let active = test_active(
            &room.id,
            "s-match",
            Path::new("test.flv"),
            dummy_child(),
            "",
        );
        rec.inner.lock().unwrap().insert(room.id.clone(), active);
        assert!(rec.scene_context_valid(&room.id, &started));

        assert!(rec
            .stop_matched_session(&room.id, "s-match", "stopped")
            .unwrap());
        assert_eq!(rec.stop_reason(&room.id).as_deref(), Some("stopped"));
        assert!(rec.auto_suppressed(&room.id));
        assert!(!rec.scene_context_valid(&room.id, &started));
        assert_eq!(rec.last_error(&room.id), None);
        // 同一会话重复确认保持幂等，不再发出第二次信号。
        assert!(!rec
            .stop_matched_session(&room.id, "s-match", "stopped")
            .unwrap());

        remove_stop_test_active(&rec, &room.id).await;
        crate::monitor::evidence::forget(&room.id);
    }

    #[tokio::test]
    async fn expected_stop_clears_title_review_and_excluded_result() {
        let rec = test_recorder("expected-stop-title");
        let room = stop_test_room(&rec, "expected-stop-title");
        let mut active = test_active(
            &room.id,
            "s-title",
            Path::new("test.flv"),
            dummy_child(),
            "",
        );
        active.title_review = title_review::Review::begin(&room, "s-title", true, "");
        assert!(active.title_review.is_some());
        rec.inner.lock().unwrap().insert(room.id.clone(), active);

        let info = stop_test_info("昨日重播", None);
        rec.review_live_title(
            None,
            &room,
            &info,
            Instant::now() + Duration::from_millis(5),
            true,
        );
        assert_eq!(
            rec.stop_reason(&room.id).as_deref(),
            Some(title_review::EXCLUDED)
        );
        assert!(rec.title_results.lock().unwrap().contains_key(&room.id));

        assert!(rec
            .stop_matched_session(&room.id, "s-title", "stopped")
            .unwrap());
        assert_eq!(rec.stop_reason(&room.id).as_deref(), Some("stopped"));
        assert!(rec.auto_suppressed(&room.id));
        assert!(rec.title_results.lock().unwrap().is_empty());
        assert!(rec
            .inner
            .lock()
            .unwrap()
            .get(&room.id)
            .is_some_and(|active| active.title_review.is_none()));

        remove_stop_test_active(&rec, &room.id).await;
        crate::monitor::evidence::forget(&room.id);
    }

    #[tokio::test]
    async fn legacy_stop_without_expected_keeps_original_semantics() {
        // 没有 active 时旧调用仍保留手停抑制、取消待启动与停录在途启动语义。
        let rec = test_recorder("legacy-stop-no-active");
        let room = stop_test_room(&rec, "legacy-stop-no-active");
        let started = prepare_pending_scene(&rec, &room);
        rec.starting.lock().unwrap().insert_room(&room.id);
        rec.set_error(&room.id, "等待确认本场标题");
        assert!(!rec.stop_room_unconditional(&room.id, "stopped"));
        assert!(rec.auto_suppressed(&room.id));
        assert!(!rec.scene_context_valid(&room.id, &started));
        assert_eq!(rec.last_error(&room.id), None);
        assert_eq!(
            rec.pending_stop
                .lock()
                .unwrap()
                .get(&room.id)
                .map(String::as_str),
            Some("stopped")
        );
        crate::monitor::evidence::forget(&room.id);

        // 有 active 时旧调用不校验会话，直接停当前场并清理标题复核。
        let rec = test_recorder("legacy-stop-active");
        let room = stop_test_room(&rec, "legacy-stop-active");
        let mut active = test_active(&room.id, "s-new", Path::new("test.flv"), dummy_child(), "");
        active.title_review = title_review::Review::begin(&room, "s-new", true, "");
        assert!(active.title_review.is_some());
        rec.inner.lock().unwrap().insert(room.id.clone(), active);
        assert!(rec.stop_room_unconditional(&room.id, "stopped"));
        assert_eq!(rec.stop_reason(&room.id).as_deref(), Some("stopped"));
        assert!(rec.auto_suppressed(&room.id));
        assert!(rec
            .inner
            .lock()
            .unwrap()
            .get(&room.id)
            .is_some_and(|active| active.title_review.is_none()));
        remove_stop_test_active(&rec, &room.id).await;
        crate::monitor::evidence::forget(&room.id);
    }

    #[test]
    fn stop_requests_are_idempotent() {
        // 第一次停录正常生效。
        assert!(should_restop(None, "disk_full"));
        // 同一理由重复请求（监控每秒一拍都会走到这里）直接忽略（B6）。
        assert!(!should_restop(Some("disk_full"), "disk_full"));
        assert!(!should_restop(Some("stopped"), "stopped"));
        // 用户手动停录可以覆盖磁盘红线，反过来不行。
        assert!(should_restop(Some("disk_full"), "stopped"));
        assert!(!should_restop(Some("stopped"), "disk_full"));
        assert!(!should_restop(Some("stream_ended"), "stalled"));
    }

    #[test]
    fn unconfirmed_clean_end_is_not_a_real_end() {
        // 平台在播 / 查不到：干净收尾也不能算确认下播（B1）。
        assert!(unconfirmed_end("finished", "stream_ended", false));
        assert!(unconfirmed_end("finished", "stream_interrupted", false));
        assert!(unconfirmed_end("finished", "stream_interrupted", true));
        // 有凭据、用户停录、异常收尾都不属于这一类。
        assert!(!unconfirmed_end("finished", "stream_ended", true));
        assert!(!unconfirmed_end("finished", "stopped", false));
        assert!(!unconfirmed_end("failed", "error", false));
        assert!(!unconfirmed_end("aborted", "app_exit", false));
    }

    #[test]
    fn media_rejection_is_not_a_clean_end_and_does_not_hide_storage_failures() {
        assert_eq!(
            resolve_disk_lost_stop_reason(Some("media_rejected".into()), true).as_deref(),
            Some("disk_lost")
        );
        assert_eq!(
            resolve_disk_lost_stop_reason(Some("stopped".into()), true).as_deref(),
            Some("stopped")
        );
        for success in [true, false] {
            assert_eq!(
                final_outcome_for_stop(Some("media_rejected"), success, false, None),
                ("failed", "error")
            );
        }
        assert_eq!(
            final_outcome_for_stop(Some("media_rejected"), false, false, Some("disk_full")),
            ("aborted", "disk_full")
        );
    }

    #[test]
    fn final_outcome_separates_confirmed_end_from_unconfirmed_interruption() {
        // 三次续录/复核仍未确认下播：干净退出只能记为未确认中断，不能写成下播。
        assert_eq!(
            final_outcome_for_stop(None, true, false, None),
            ("finished", "stream_interrupted")
        );
        // 误用显式 stream_ended 但缺确认凭据：无论退出码成功与否都不能冒充下播。
        for success in [true, false] {
            assert_eq!(
                final_outcome_for_stop(Some("stream_ended"), success, false, None),
                ("finished", "stream_interrupted")
            );
        }
        // 确认下播：正常退出或非 0 退出都保留 stream_ended。
        assert_eq!(
            final_outcome_for_stop(Some("stream_ended"), true, true, None),
            ("finished", "stream_ended")
        );
        assert_eq!(
            final_outcome_for_stop(Some("stream_ended"), false, true, None),
            ("finished", "stream_ended")
        );
        assert_eq!(
            final_outcome_for_stop(None, true, true, None),
            ("finished", "stream_ended")
        );
        // 用户停止、退出、画质升级、假死与普通失败各自保留原因。
        assert_eq!(
            final_outcome_for_stop(Some("stopped"), false, false, None),
            ("finished", "stopped")
        );
        assert_eq!(
            final_outcome_for_stop(Some("stopped"), true, true, None),
            ("finished", "stopped")
        );
        assert_eq!(
            final_outcome_for_stop(Some("app_exit"), true, true, None),
            ("aborted", "app_exit")
        );
        assert_eq!(
            final_outcome_for_stop(Some("quality_upgrade"), false, true, None),
            ("finished", "quality_upgrade")
        );
        assert_eq!(
            final_outcome_for_stop(Some("stalled"), true, true, None),
            ("failed", "stalled")
        );
        assert_eq!(
            final_outcome_for_stop(None, false, false, None),
            ("failed", "error")
        );
        // 真实磁盘错误即使退出码为 0 也优先按掉盘/写满收尾。
        assert_eq!(
            final_outcome_for_stop(Some("disk_full"), true, false, None),
            ("aborted", "disk_full")
        );
        assert_eq!(
            final_outcome_for_stop(Some("disk_lost"), true, false, None),
            ("aborted", "disk_lost")
        );
        let lost = resolve_disk_lost_stop_reason(None, true);
        assert_eq!(
            final_outcome_for_stop(lost.as_deref(), true, false, Some("disk_lost")),
            ("aborted", "disk_lost")
        );
        assert_eq!(
            final_outcome_for_stop(None, false, false, Some("disk_full")),
            ("aborted", "disk_full")
        );
        // 网络/修复等待超时保持独立原因，不算确认下播也不算未确认中断。
        assert_eq!(
            final_outcome_for_stop(Some("network_wait_timeout"), true, false, None),
            ("finished", "network_wait_timeout")
        );
        assert_eq!(
            final_outcome_for_stop(Some("proxy_repair_timeout"), true, false, None),
            ("finished", "proxy_repair_timeout")
        );
    }

    #[test]
    fn eof_retry_budget_exhausted_ends_as_unconfirmed_interruption() {
        // 干净 EOF 最多复核两次；第三次退出（首次 + 3 次续录重试失败）不再询问平台。
        for retries in 0..MAX_EOF_RETRIES {
            assert!(should_probe_platform(None, true, false, retries));
        }
        assert!(!should_probe_platform(None, true, false, MAX_EOF_RETRIES));
        let stop_reason = resolve_offline_stop_reason(None, false);
        assert_eq!(stop_reason, None);
        assert_eq!(
            final_outcome_for_stop(stop_reason.as_deref(), true, false, None),
            ("finished", "stream_interrupted")
        );
    }

    #[test]
    fn unconfirmed_interruption_trips_failure_cooldown_without_silence_or_notice() {
        let rec = test_recorder("f2-settlement");
        rec.failures
            .lock()
            .unwrap()
            .insert("r1".into(), (2, Instant::now()));
        // 三次续录重试后仍未确认下播：累计未确认失败并进入长冷却，但不写静默、不发通知。
        for expected in 1..=FAILED_STREAK_LIMIT {
            let streak =
                rec.settle_room_final_state("r1", "finished", "stream_interrupted", false, false);
            assert_eq!(streak, expected);
            assert_eq!(
                final_notice_kind("finished", "stream_interrupted", false, streak),
                None
            );
        }
        assert!(rec.in_failure_cooldown("r1"));
        assert!(
            rec.failures.lock().unwrap().contains_key("r1"),
            "未确认收尾不得清掉普通失败计数"
        );
        assert!(
            !rec.ended.lock().unwrap().contains_key("r1"),
            "未确认下播不得写静默标记"
        );

        // 确认下播才写静默、发 ended 通知，并清零失败计数与冷却。
        rec.note_offline_stop("r1");
        let streak = rec.settle_room_final_state("r1", "finished", "stream_ended", true, false);
        assert_eq!(streak, 0);
        assert_eq!(
            final_notice_kind("finished", "stream_ended", true, streak),
            Some("ended")
        );
        assert!(!rec.in_failure_cooldown("r1"));
        assert!(!rec.failures.lock().unwrap().contains_key("r1"));
        assert!(rec.auto_blocked("r1", None), "确认下播才写入结束静默");
        assert!(
            rec.offline_stops.lock().unwrap().is_empty(),
            "离线停录标记应由 mark_ended 消费"
        );

        // 历史遗留或误写的 finished/stream_ended（confirmed=false）同样不能算下播。
        let rec = test_recorder("f2-legacy-unconfirmed");
        let streak = rec.settle_room_final_state("r1", "finished", "stream_ended", false, false);
        assert_eq!(streak, 1);
        assert_eq!(
            final_notice_kind("finished", "stream_ended", false, streak),
            None
        );
        assert!(!rec.ended.lock().unwrap().contains_key("r1"));
    }

    #[test]
    fn finalize_timeouts_and_failures_keep_cooldown_and_notice_semantics() {
        for reason in ["network_wait_timeout", "proxy_repair_timeout"] {
            let rec = test_recorder(reason);
            rec.failures
                .lock()
                .unwrap()
                .insert("r1".into(), (2, Instant::now()));
            assert_eq!(rec.note_hard_failure("r1"), 1);
            assert_eq!(rec.note_hard_failure("r1"), 2);
            let streak = rec.settle_room_final_state("r1", "finished", reason, false, true);
            assert_eq!(streak, 0);
            assert_eq!(final_notice_kind("finished", reason, false, streak), None);
            assert!(
                rec.failures.lock().unwrap().contains_key("r1"),
                "{reason} 不得清掉普通失败计数"
            );
            assert_eq!(
                rec.hard_failures
                    .lock()
                    .unwrap()
                    .get("r1")
                    .map(|entry| entry.0),
                Some(2),
                "{reason} 不得新增或清掉硬失败计数与冷却"
            );
            assert!(!rec.ended.lock().unwrap().contains_key("r1"));
        }

        // 普通失败照常累计，并只在第 1 次与进入长冷却那一次提醒。
        let rec = test_recorder("f2-ordinary-fail");
        for (expected, notice) in [(1, Some("failed")), (2, None), (3, Some("failed"))] {
            let streak = rec.settle_room_final_state("r1", "failed", "error", false, false);
            assert_eq!(streak, expected);
            assert_eq!(final_notice_kind("failed", "error", false, streak), notice);
        }
        assert!(rec.in_failure_cooldown("r1"));
        assert!(!rec.ended.lock().unwrap().contains_key("r1"));

        // 停止、退出、磁盘错误保持各自通知与静默语义。
        let rec = test_recorder("f2-other-outcomes");
        assert_eq!(
            rec.settle_room_final_state("r1", "finished", "stopped", false, false),
            0
        );
        assert_eq!(final_notice_kind("finished", "stopped", false, 0), None);
        assert_eq!(
            rec.settle_room_final_state("r1", "aborted", "app_exit", true, false),
            0
        );
        assert_eq!(final_notice_kind("aborted", "app_exit", true, 0), None);
        assert_eq!(
            rec.settle_room_final_state("r1", "aborted", "disk_full", false, false),
            0
        );
        assert_eq!(
            final_notice_kind("aborted", "disk_full", false, 0),
            Some("disk_full")
        );
        assert_eq!(
            rec.settle_room_final_state("r1", "aborted", "disk_lost", false, false),
            0
        );
        assert_eq!(
            final_notice_kind("aborted", "disk_lost", false, 0),
            Some("disk_lost")
        );
        assert!(!rec.ended.lock().unwrap().contains_key("r1"));
    }

    #[test]
    fn shutdown_flag_rejects_new_starts_forever() {
        let recorder = test_recorder("shutdown");
        assert!(!recorder.is_shutting_down());
        recorder.begin_shutdown();
        assert!(recorder.is_shutting_down());
        // 再调用一次也不会被复位：退出流程可能重入（RunEvent::Exit）。
        recorder.begin_shutdown();
        assert!(recorder.is_shutting_down());
    }

    #[test]
    fn detect_errors_dedupe_by_message() {
        // 同一句检测失败只该告警/推事件一次；换了原因才再推一次（F1）。
        let recorder = test_recorder("detect");
        assert!(recorder.note_detect_error("r1", "房间不存在或已注销"));
        assert!(!recorder.note_detect_error("r1", "房间不存在或已注销"));
        assert!(recorder.note_detect_error("r1", "网络请求失败"));
        // 恢复正常只清一次。
        assert!(recorder.clear_detect_error("r1"));
        assert!(!recorder.clear_detect_error("r1"));
        // 清掉之后同样的错误可以重新告警。
        assert!(recorder.note_detect_error("r1", "网络请求失败"));
    }

    #[test]
    fn finished_start_consumes_pending_stop_and_keeps_old_cancel_epoch_stale() {
        let recorder = test_recorder("start-guard");
        let old_epoch = recorder.start_epoch("r1");
        let guard = recorder.begin_start("r1");
        recorder.cancel_start("r1");
        assert!(recorder.is_start_cancelled("r1", old_epoch));
        let fresh_epoch = recorder.start_epoch("r1");
        assert!(!recorder.is_start_cancelled("r1", fresh_epoch));
        recorder
            .pending_stop
            .lock()
            .unwrap()
            .insert("r1".into(), "stopped".into());
        assert_eq!(guard.finish(), Some("stopped".into()));
        assert_eq!(recorder.begin_start("r1").finish(), None);
        assert!(recorder.is_start_cancelled("r1", old_epoch));
        assert!(!recorder.is_start_cancelled("r1", fresh_epoch));
    }

    #[test]
    fn failed_start_drops_its_pending_stop() {
        let recorder = test_recorder("start-guard-fail");
        {
            let _guard = recorder.begin_start("r2");
            recorder
                .pending_stop
                .lock()
                .expect("锁")
                .insert("r2".to_string(), "stopped".to_string());
        }
        // 这一路根本没开起来：停录请求不能留给以后的开录，否则会莫名秒停（C5）。
        assert!(recorder.pending_stop.lock().expect("锁").is_empty());
        assert!(!recorder
            .starting
            .lock()
            .expect("锁")
            .attempts
            .contains_key("r2"));
    }

    #[test]
    fn finalizing_marker_blocks_auto_start() {
        let recorder = test_recorder("finalizing");
        recorder
            .finalizing
            .lock()
            .expect("锁")
            .insert("r3".to_string());
        assert!(recorder.is_finalizing("r3"));
        assert!(!recorder.is_finalizing("r4"));
    }

    #[test]
    fn offline_confirm_counts_consecutive_checks() {
        use crate::monitor::evidence::{observe_parts, Verdict};
        let rid = "offline-b5-shared";
        // 第一次离线只是候选，不能停录。
        assert_eq!(observe_parts(rid, 1, false, None), Verdict::OfflinePending);
        // 中间查到在播：共享证据清零，重新从第一次离线开始。
        assert_eq!(observe_parts(rid, 2, true, Some(100)), Verdict::Live);
        assert_eq!(observe_parts(rid, 3, false, None), Verdict::OfflinePending);
        let Verdict::OfflineReady(token) = observe_parts(rid, 4, false, None) else {
            panic!("两次独立离线应到期");
        };
        let recorder = test_recorder("offline-b5");
        assert!(recorder.commit_offline_end(rid, token));
        // 已结算旧场：后续同场离线不再重复发确认令牌。
        assert_eq!(
            observe_parts(rid, 5, false, None),
            Verdict::OfflineDuplicate
        );
        crate::monitor::evidence::forget(rid);
    }

    #[test]
    fn split_manifest_round_trips_and_can_be_completed() {
        let dir = std::env::temp_dir().join(format!("omnirec-manifest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let file = dir.join("2026-01-01.split.json");
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: dir.join("2026-01-01.mp4").display().to_string(),
            status: "finished".into(),
            reason: "stream_ended".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: dir.join("2026-01-01.mp4").display().to_string(),
                    path: dir.join("2026-01-01.mp4").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(2),
                    reason: None,
                    started_at: 100,
                    ended_at: 300,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: dir.join("2026-01-01.clip01.mp4").display().to_string(),
                    path: dir.join("2026-01-01.clip01.ts").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 2,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 300,
                    ended_at: 500,
                },
            ],
            rendered: 1,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).expect("写清单");
        let read = read_manifest(&file).expect("读清单");
        assert_eq!(read.clips.len(), 2);
        assert_eq!(read.rendered, 1);
        assert_eq!(read.clips[1].reason.as_deref(), Some("duration"));
        assert_eq!(read.clips[1].path, manifest.clips[1].path);
        assert!(!file.with_extension("split.tmp").exists());

        let mut done = read;
        done.completed = true;
        write_manifest(&file, &done).expect("完成清单");
        assert!(read_manifest(&file).expect("再读清单").completed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recovery_finishes_split_manifest_without_overwriting_the_first_clip() {
        let dir = std::env::temp_dir().join(format!("omnirec-recover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.insert_room(
            &RoomRecord {
                soop_start_source: None,
                id: "r1".into(),
                platform: "bilibili".into(),
                room_key: "1".into(),
                canonical_url: "https://live.bilibili.com/1".into(),
                title: "标题".into(),
                host_name: "主播".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1),
                online: Some(1),
                auto_record: true,
                monitor_paused: false,
                record_qn: 0,
                view_qn: 0,
                record_line: None,
                last_checked_at: Some(0),
                last_session_id: None,
                last_session_started_at: None,
                last_session_duration_ms: 0,
                last_session_status: None,
                last_session_reason: None,
                last_session_file_size: 0,
                last_session_quality: None,
                last_session_video_width: None,
                last_session_video_height: None,
                last_session_specs_mixed: false,
                platform_uid: None,
                batch_follow: false,
                internal_room_id: None,
                removed_at: None,
                note: String::new(),
                tags: String::new(),
                title_include: None,
                title_exclude: None,
                split_max_duration_sec: None,
                split_max_size_mb: None,
                notify_live: None,
                notify_error: None,
                created_at: 0,
                updated_at: 0,
            },
            &crate::platform::RoomInfo {
                host_name: "主播".into(),
                room_name: "标题".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1),
                online: Some(1),
                stable_id: None,
                extra: serde_json::Value::Null,
            },
        )
        .expect("建房间");
        let first = RecordSession {
            id: "s1".into(),
            room_id: "r1".into(),
            started_at: 100,
            ended_at: None,
            status: "recording".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: None,
            file_path: Some(source.display().to_string()),
            file_size: 0,
            duration_ms: 0,
            quality: Some("原画".into()),
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: None,
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        };
        db.create_session(&first).expect("建会话");

        // 四个假分片：前两个属于首片段，后两个属于第二段。
        for (index, size) in [(0, 100usize), (1, 110), (2, 120), (3, 130)] {
            let part = dir.join(format!("live.part{index:04}.omnirec-ts"));
            std::fs::write(part, vec![7u8; size]).expect("写分片");
        }
        let file = manifest_path(&source);
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stream_ended".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: source.display().to_string(),
                    path: source.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(2),
                    reason: None,
                    started_at: 100,
                    ended_at: 200,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: dir.join("live.clip01.mp4").display().to_string(),
                    path: dir.join("live.clip01.mp4").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 2,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 200,
                    ended_at: 300,
                },
            ],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).expect("写清单");
        db.set_split_manifest("s1", Some(&file.display().to_string()))
            .expect("登记清单");

        let (count, bytes) = recover_split_manifest(&db, &file, "s1", true)
            .await
            .expect("恢复");
        assert_eq!(count, 2);
        assert_eq!(bytes, 460);
        assert!(!file.exists());
        assert!(db.manifest_sessions().expect("清单列表").is_empty());
        // 首片段保住了自己的 210 字节，没有被后面两个分片覆盖。
        let first = db.get_session("s1").expect("查库").expect("首片段");
        assert_eq!(first.status, "finished");
        assert!(first
            .file_path
            .as_deref()
            .unwrap_or("")
            .ends_with("live.ts"));
        assert_eq!(first.file_size, 210);
        let second = db.get_session("s2").expect("查库").expect("第二段");
        assert_eq!(second.file_size, 250);
        assert_eq!(db.media_group_items("s1").expect("整组").len(), 2);
        assert!(!dir.join("live.part0000.omnirec-ts").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn seed_recovery_session(db: &Db, source: &Path) {
        seed_recovery_session_with_id(db, source, "s1");
    }

    pub(super) fn seed_recovery_session_with_id(db: &Db, source: &Path, id: &str) {
        db.insert_room(
            &RoomRecord {
                soop_start_source: None,
                id: "r1".into(),
                platform: "bilibili".into(),
                room_key: "1".into(),
                canonical_url: "https://live.bilibili.com/1".into(),
                title: "标题".into(),
                host_name: "主播".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1),
                online: Some(1),
                auto_record: true,
                monitor_paused: false,
                record_qn: 0,
                view_qn: 0,
                record_line: None,
                last_checked_at: Some(0),
                last_session_id: None,
                last_session_started_at: None,
                last_session_duration_ms: 0,
                last_session_status: None,
                last_session_reason: None,
                last_session_file_size: 0,
                last_session_quality: None,
                last_session_video_width: None,
                last_session_video_height: None,
                last_session_specs_mixed: false,
                platform_uid: None,
                batch_follow: false,
                internal_room_id: None,
                removed_at: None,
                note: String::new(),
                tags: String::new(),
                title_include: None,
                title_exclude: None,
                split_max_duration_sec: None,
                split_max_size_mb: None,
                notify_live: None,
                notify_error: None,
                created_at: 0,
                updated_at: 0,
            },
            &crate::platform::RoomInfo {
                host_name: "主播".into(),
                room_name: "标题".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(1),
                online: Some(1),
                stable_id: None,
                extra: serde_json::Value::Null,
            },
        )
        .expect("建房间");
        db.create_session(&RecordSession {
            id: id.into(),
            room_id: "r1".into(),
            started_at: 100,
            ended_at: None,
            status: "recording".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: None,
            file_path: Some(source.display().to_string()),
            file_size: 0,
            duration_ms: 0,
            quality: Some("原画".into()),
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: None,
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        })
        .expect("建会话");
    }

    #[test]
    #[ignore = "requires a disposable low-space test volume in OMNIREC_LOW_SPACE_DIR"]
    fn disk_pressure_blocks_start_and_classifies_actual_volume() {
        let path = PathBuf::from(std::env::var_os("OMNIREC_LOW_SPACE_DIR").unwrap());
        assert!(path.is_dir());
        assert!(crate::disk::free_bytes(&path).is_some_and(|bytes| bytes < 128 * 1024 * 1024));
        crate::disk::clear_cache();
        assert!(!crate::disk::can_start(&path));
        let status = crate::disk::status(&path);
        assert_eq!(status, crate::disk::DiskStatus::Low);
        assert_eq!(
            classify_abnormal_exit_disk(Some(1), status),
            Some("disk_full")
        );
    }

    #[test]
    fn soop_handover_groups_survive_restart_and_failed_registration_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Db::open(&path).unwrap();
        seed_recovery_session(&db, &dir.path().join("a.ts"));
        db.exec_batch_for_test("UPDATE room SET platform='soop' WHERE id='r1'")
            .unwrap();
        let mut next = db.get_session("s1").unwrap().unwrap();
        next.id = "s2".into();
        next.file_path = Some(dir.path().join("b.ts").display().to_string());
        next.source_path = next.file_path.clone();
        assert!(db
            .create_recording_segment(&next, false, Some("missing"))
            .is_err());
        assert!(db.get_session("s2").unwrap().is_none());
        db.create_recording_segment(&next, false, Some("s1"))
            .unwrap();
        db.mark_handover("s1", "s2").unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        let b = db.get_session("s2").unwrap().unwrap();
        assert_eq!(b.group_id.as_deref(), Some("s1"));
        assert_eq!(b.clip_index, 1);
        assert_eq!(db.group_sessions("s1").unwrap().len(), 2);
        assert_ne!(
            b.file_path,
            db.get_session("s1").unwrap().unwrap().file_path
        );
        assert_eq!(
            final_outcome_for_stop(Some("soop_access_changed"), false, false, None),
            ("finished", "soop_access_changed")
        );
    }

    #[test]
    fn soop_size_warns_once_for_long_gop_or_larger_product() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        for _ in 0..2 {
            note_soop_size(&db, "s1", 0, Some(64), 64, 64);
            note_soop_size(&db, "s1", 1, Some(64), 72, 61);
            note_soop_size(&db, "s1", 2, Some(64), 63, 70);
            note_soop_size(&db, "s1", 3, None, 78, 73);
            note_soop_size(&db, "s1", 4, Some(64), 90, 0);
        }
        let events = db
            .task_event_page(&["session:s1".into()], None, 100)
            .unwrap()
            .events;
        assert_eq!(events.len(), 2);
        for suffix in ["2 64 72 61", "3 64 63 70"] {
            assert!(events
                .iter()
                .any(|e| e.message.as_ref().unwrap().ends_with(suffix)));
        }
    }

    #[tokio::test]
    async fn soop_interrupted_review_survives_registration_failure_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let source = dir.path().join("live.mp4");
        let db = Db::open(&path).unwrap();
        seed_recovery_session(&db, &source);
        db.exec_batch_for_test(
            "UPDATE room SET platform='soop' WHERE id='r1';
            CREATE TRIGGER reject_clock_copy BEFORE INSERT ON recording_recovery_copy
            BEGIN SELECT RAISE(FAIL, 'test refuse registration'); END;",
        )
        .unwrap();
        let part = segment::part_name(&source, 0);
        std::fs::write(&source, [7; 210]).unwrap();
        std::fs::write(&part, [3; 187]).unwrap();
        db.close_orphan_sessions(&HashSet::new()).unwrap();
        assert_eq!(recover_parts(&db, &HashSet::new()).await, (0, 0));
        assert!(Path::new(&part).exists() && manifest_path(&source).exists());
        drop(db);
        let db = Db::open(&path).unwrap();
        db.exec_batch_for_test("DROP TRIGGER reject_clock_copy")
            .unwrap();
        assert_eq!(recover_parts(&db, &HashSet::new()).await, (1, 210));
        assert_eq!(recover_parts(&db, &HashSet::new()).await, (0, 0));
        assert_eq!(db.recovery_copies("s1").unwrap().len(), 1);
        let events = db
            .task_event_page(&["session:s1".to_owned()], None, 100)
            .unwrap()
            .events;
        let reviews: Vec<_> = events
            .iter()
            .filter(|e| e.task_id.ends_with(":soop_clock"))
            .collect();
        assert_eq!(reviews.len(), 1);
        assert!(reviews[0].message.as_deref().unwrap().contains("part0000"));
        assert!(!Path::new(&part).exists());
    }

    #[tokio::test]
    async fn recovery_reuses_a_finished_clip_when_its_parts_are_already_gone() {
        let dir = std::env::temp_dir().join(format!("omnirec-recover2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        seed_recovery_session(&db, &source);
        // 首段已经合并成功并删掉分片，但 manifest 还停在 rendered=0。
        std::fs::write(&source, vec![8u8; 210]).expect("首段成品");
        for (index, size) in [(2, 120usize), (3, 130)] {
            std::fs::write(
                dir.join(format!("live.part{index:04}.omnirec-ts")),
                vec![7u8; size],
            )
            .expect("写分片");
        }
        let file = manifest_path(&source);
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stream_ended".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: source.display().to_string(),
                    path: source.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(2),
                    reason: None,
                    started_at: 100,
                    ended_at: 200,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: dir.join("live.clip01.mp4").display().to_string(),
                    path: dir.join("live.clip01.mp4").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 2,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 200,
                    ended_at: 300,
                },
            ],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).expect("写清单");
        db.set_split_manifest("s1", Some(&file.display().to_string()))
            .expect("登记清单");

        let (count, bytes) = recover_split_manifest(&db, &file, "s1", true)
            .await
            .expect("恢复");
        assert_eq!(count, 2);
        assert_eq!(bytes, 460);
        let first = db.get_session("s1").expect("查库").expect("首片段");
        assert_eq!(first.file_size, 210);
        assert!(first
            .file_path
            .as_deref()
            .unwrap_or("")
            .ends_with("live.mp4"));
        let second = db.get_session("s2").expect("查库").expect("第二段");
        assert_eq!(second.file_size, 250);
        assert!(!dir.join("live.part0002.omnirec-ts").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recovery_preserves_interrupted_finished_status_in_manifest_and_history() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.mp4");
        std::fs::write(&source, vec![8u8; 210]).unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &source);
        let file = manifest_path(&source);
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stream_interrupted".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![ManifestClip {
                id: "s1".into(),
                output: source.display().to_string(),
                path: source.display().to_string(),
                final_path: Some(source.display().to_string()),
                post_state: Some("done".into()),
                post_error: None,
                start: 0,
                end: None,
                reason: None,
                started_at: 100,
                ended_at: 400,
            }],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).unwrap();
        db.set_split_manifest("s1", Some(&file.display().to_string()))
            .unwrap();

        let (count, bytes) = recover_split_manifest(&db, &file, "s1", false)
            .await
            .expect("恢复");
        assert_eq!(count, 1);
        assert_eq!(bytes, 210);
        let row = db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.status, "finished");
        assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
        assert_eq!(row.file_size, 210);
        let room = db.get_room("r1").unwrap().unwrap();
        assert_eq!(room.last_session_status.as_deref(), Some("finished"));
        assert_eq!(
            room.last_session_reason.as_deref(),
            Some("stream_interrupted")
        );
        assert!(!file.exists(), "恢复完成后应清理清单");
    }

    #[tokio::test]
    async fn recovery_prefers_a_complete_clip_even_when_parts_remain() {
        let dir = std::env::temp_dir().join(format!("omnirec-recover4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let second = dir.join("live.clip01.mp4");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        seed_recovery_session(&db, &source);
        // 模拟「改名成功、清单还没更新、分片也还没删」的崩溃现场。
        std::fs::write(&source, vec![8u8; 210]).expect("首段成品");
        std::fs::write(&second, vec![9u8; 250]).expect("第二段成品");
        for (index, size) in [(0, 50usize), (1, 60), (2, 70), (3, 80)] {
            std::fs::write(
                dir.join(format!("live.part{index:04}.omnirec-ts")),
                vec![7u8; size],
            )
            .expect("写分片");
        }
        let file = manifest_path(&source);
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stream_ended".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: source.display().to_string(),
                    path: source.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(2),
                    reason: None,
                    started_at: 100,
                    ended_at: 200,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: second.display().to_string(),
                    path: second.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 2,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 200,
                    ended_at: 300,
                },
            ],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).expect("写清单");
        db.set_split_manifest("s1", Some(&file.display().to_string()))
            .expect("登记清单");

        let (count, bytes) = recover_split_manifest(&db, &file, "s1", true)
            .await
            .expect("恢复");
        assert_eq!(count, 2);
        assert_eq!(bytes, 460);
        assert_eq!(
            db.get_session("s1").expect("查库").expect("首段").file_size,
            210
        );
        assert_eq!(
            db.get_session("s2").expect("查库").expect("二段").file_size,
            250
        );
        for index in 0..4 {
            assert!(
                !dir.join(format!("live.part{index:04}.omnirec-ts")).exists(),
                "成品已完整，分片应清理"
            );
        }
        assert!(!file.exists(), "所有片段都恢复后清单应删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn orphan_recovery_reuses_a_complete_file_without_remerging() {
        let dir = std::env::temp_dir().join(format!("omnirec-recover5-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let id = "recovery-copy-registration";
        seed_recovery_session_with_id(&db, &source, id);
        std::fs::write(&source, vec![8u8; 210]).expect("成品");
        for (index, size) in [(0, 50usize), (1, 60)] {
            std::fs::write(
                dir.join(format!("live.part{index:04}.omnirec-ts")),
                vec![7u8; size],
            )
            .expect("写分片");
        }
        let verified = dir.join("live.part0000.recovery-source.ts");
        let replaced = dir.join("live.part0001.recovery-source.ts");
        let unregistered = dir.join("live.part0002.recovery-source.ts");
        let neighbor = dir.join("live-other.part0000.recovery-source.ts");
        std::fs::write(&verified, [7; 50]).unwrap();
        std::fs::write(&replaced, [7; 60]).unwrap();
        std::fs::write(&unregistered, b"unproven legacy copy").unwrap();
        std::fs::write(&neighbor, b"neighbor").unwrap();

        assert_eq!(recover_parts(&db, &HashSet::new()).await, (0, 0));
        db.close_orphan_sessions(&HashSet::new()).unwrap();
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .unwrap();
        db.exec_batch_for_test(
            "CREATE TRIGGER refuse_recovery_copy BEFORE INSERT ON recording_recovery_copy
             BEGIN SELECT RAISE(FAIL, 'test refuse registration'); END;",
        )
        .unwrap();
        assert_eq!(recover_parts(&db, &HashSet::new()).await, (0, 0));
        assert!(db.split_manifest_for(id).unwrap().is_some());
        assert!(dir.join("live.part0000.omnirec-ts").exists());
        assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
        db.exec_batch_for_test("DROP TRIGGER refuse_recovery_copy;")
            .unwrap();
        let (count, bytes) = recover_parts(&db, &HashSet::new()).await;
        assert_eq!(count, 1);
        assert_eq!(bytes, 210);
        let row = db.get_session(id).expect("查库").expect("会话");
        assert_eq!(row.file_size, 210);
        assert_eq!(row.status, "aborted");
        assert!(!dir.join("live.part0000.omnirec-ts").exists());
        assert!(!dir.join("live.part0001.omnirec-ts").exists());
        assert!(db.split_manifest_for(id).unwrap().is_none());
        assert_eq!(db.recovery_copies(id).unwrap().len(), 2);

        std::fs::write(&replaced, [9; 60]).unwrap();
        let cleaned = crate::retention::enforce_from_settings(&db);
        assert_eq!(cleaned.deleted, 1);
        assert_eq!(cleaned.freed, 210 + 50);
        assert!(!source.exists());
        assert!(!verified.exists());
        assert_eq!(std::fs::read(&replaced).unwrap(), [9; 60]);
        assert_eq!(
            std::fs::read(&unregistered).unwrap(),
            b"unproven legacy copy"
        );
        assert_eq!(std::fs::read(&neighbor).unwrap(), b"neighbor");
        assert!(db.recovery_copies(id).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recovery_continues_past_a_missing_early_clip() {
        let dir = std::env::temp_dir().join(format!("omnirec-recover3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        seed_recovery_session(&db, &source);
        // 第一段的分片和成品都没了（例如用户手工清过），后两段仍完好。
        for (index, size) in [(2, 120usize), (3, 130), (4, 140), (5, 150)] {
            std::fs::write(
                dir.join(format!("live.part{index:04}.omnirec-ts")),
                vec![7u8; size],
            )
            .expect("写分片");
        }
        let file = manifest_path(&source);
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: Vec::new(),
            version: 2,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stream_ended".into(),
            error: None,
            quality: Some("原画".into()),
            quality_history: Vec::new(),
            line: Some("线路1".into()),
            post: Default::default(),
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: source.display().to_string(),
                    path: source.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(2),
                    reason: None,
                    started_at: 100,
                    ended_at: 200,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: dir.join("live.clip01.mp4").display().to_string(),
                    path: dir.join("live.clip01.mp4").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 2,
                    end: Some(4),
                    reason: Some("duration".into()),
                    started_at: 200,
                    ended_at: 300,
                },
                ManifestClip {
                    id: "s3".into(),
                    output: dir.join("live.clip02.mp4").display().to_string(),
                    path: dir.join("live.clip02.mp4").display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 4,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 300,
                    ended_at: 400,
                },
            ],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).expect("写清单");
        db.set_split_manifest("s1", Some(&file.display().to_string()))
            .expect("登记清单");

        let (count, bytes) = recover_split_manifest(&db, &file, "s1", true)
            .await
            .expect("恢复");
        assert_eq!(count, 2, "缺失的首段不能挡住后面两段");
        assert_eq!(bytes, 540);
        assert!(file.exists(), "还有片段没恢复时清单必须保留");
        assert!(!read_manifest(&file).expect("读清单").completed);
        assert!(db.get_session("s2").expect("查库").is_some());
        assert!(db.get_session("s3").expect("查库").is_some());
        assert!(!dir.join("live.part0002.omnirec-ts").exists());
        assert!(!dir.join("live.part0004.omnirec-ts").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn split_ranges_cut_real_ffmpeg_parts() {
        use std::time::{Duration, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("omnirec-split-real-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("live.mp4");
        let status = tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "10",
                "-c:a",
                "aac",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-f",
                "segment",
                "-segment_time",
                "1",
                "-reset_timestamps",
                "1",
                "-segment_format",
                "mpegts",
            ])
            .arg(segment::parts_pattern(&source))
            .status()
            .await
            .expect("生成分片");
        assert!(status.success());
        let parts = segment::collect_parts(&source);
        assert!(parts.len() >= 4, "至少要切出四片，实际 {}", parts.len());
        // 模拟录制时逐片写出的完成时间：每片 2 秒。
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (index, part) in parts.iter().enumerate() {
            std::fs::File::options()
                .write(true)
                .open(part)
                .expect("打开分片")
                .set_modified(base + Duration::from_secs(index as u64 * 2))
                .expect("改时间");
        }

        let first = dir.join("live.clip00.mp4");
        let second = dir.join("live.clip01.mp4");
        let (path, size) = finish_range(&source, &first, 0, Some(2), false).await;
        assert_eq!(path, first);
        assert!(size > 1000, "第一段太小：{size}");
        let (path, size) = finish_range(&source, &second, 2, None, false).await;
        assert_eq!(path, second);
        assert!(size > 1000, "第二段太小：{size}");
        assert!(first.is_file() && second.is_file());
        assert_eq!(
            segment::collect_parts(&source).len(),
            parts.len(),
            "登记前保留输入分片"
        );
        assert!(!dir.join(".live.clip00.merging.mp4").exists());
        assert!(!dir.join("live.clip00.concat.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_command_discards_corrupt_input_packets_and_keeps_existing_args() {
        let url = "https://cdn.example.test/live.flv?sign=keep";
        let headers = vec![(
            "Referer".to_string(),
            "https://example.test/room".to_string(),
        )];
        let command = build_command(Path::new("/tmp/live.flv"), url, &headers, None, 7, 300);
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let flag = args
            .windows(2)
            .position(|pair| pair[0].as_str() == "-fflags" && pair[1].as_str() == "+discardcorrupt")
            .expect("需要以输入选项丢弃损坏包");
        let input = args
            .iter()
            .position(|arg| arg.as_str() == "-i")
            .expect("-i");
        assert!(flag + 1 < input, "-fflags 必须位于 -i 之前: {args:?}");
        assert_eq!(args[input + 1], url);
        let headers_at = args
            .iter()
            .position(|arg| arg.as_str() == "-headers")
            .expect("-headers");
        assert_eq!(
            args[headers_at + 1],
            "Referer: https://example.test/room\r\n"
        );
        for pair in [
            ["-rw_timeout", "30000000"],
            ["-map", "0:V:0?"],
            ["-c", "copy"],
            ["-f", "segment"],
            ["-segment_time", "300"],
            ["-segment_format", "mpegts"],
            ["-reset_timestamps", "1"],
            ["-segment_start_number", "7"],
        ] {
            assert!(
                args.windows(2)
                    .any(|w| w[0].as_str() == pair[0] && w[1].as_str() == pair[1]),
                "缺少现有参数 {pair:?}: {args:?}"
            );
        }
        assert!(
            !args
                .iter()
                .any(|arg| arg.as_str() == "-xerror" || arg.as_str() == "-err_detect"),
            "生产录制不能靠吞错选项跳过错误检查: {args:?}"
        );
    }

    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn truncated_flv_tail_packet_is_not_copied_into_ts() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-truncated-flv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("source.flv");
        let status = tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10:duration=6",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "10",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "flv",
            ])
            .arg(&source)
            .status()
            .await
            .expect("生成合成 FLV");
        assert!(status.success(), "生成合成 FLV 失败");

        let full = std::fs::read(&source).expect("读取合成 FLV");
        assert_eq!(&full[..3], b"FLV");
        let data_offset = u32::from_be_bytes(full[5..9].try_into().unwrap()) as usize;
        let mut offset = data_offset + 4;
        let mut last_audio = None;
        while offset + 11 <= full.len() {
            let tag_type = full[offset];
            let data_size = ((full[offset + 1] as usize) << 16)
                | ((full[offset + 2] as usize) << 8)
                | full[offset + 3] as usize;
            let next = offset + 11 + data_size + 4;
            if next > full.len() {
                break;
            }
            if tag_type == 8 && data_size >= 8 && offset > full.len() / 2 {
                last_audio = Some((offset, data_size));
            }
            offset = next;
        }
        let (tag_start, tag_size) = last_audio.expect("后半段应有完整音频标签");
        let cut = tag_start + 11 + tag_size / 2;
        assert!(cut > full.len() / 2 && cut < full.len());
        assert!(
            cut > tag_start + 11 && cut < tag_start + 11 + tag_size,
            "截断点位于标签负载中间"
        );
        let damaged = dir.join("damaged.flv");
        std::fs::write(&damaged, &full[..cut]).expect("写入截断 FLV");

        let output_path = dir.join("recorded.flv");
        let mut record = build_command(&output_path, damaged.to_str().unwrap(), &[], None, 0, 300);
        let recorded = record.output().await.expect("运行 build_command");
        assert!(
            recorded.status.success(),
            "录制截断 FLV 失败: {}\n{}",
            recorded.status,
            String::from_utf8_lossy(&recorded.stderr)
        );
        let parts = segment::collect_parts(&output_path);
        assert_eq!(parts.len(), 1, "6 秒源应只生成一片: {parts:?}");
        let part = &parts[0];
        assert!(std::fs::metadata(part).unwrap().len() > 1000);

        let decoded = tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-xerror",
                "-progress",
                "pipe:1",
                "-i",
            ])
            .arg(part)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .output()
            .await
            .expect("运行 -xerror 解码检查");
        let stderr = String::from_utf8_lossy(&decoded.stderr);
        assert!(
            decoded.status.success(),
            "录出的 TS 应通过 -xerror 完整解码: {}\n{stderr}",
            decoded.status
        );
        let stdout = String::from_utf8_lossy(&decoded.stdout);
        let out_time_us = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("out_time_us="))
            .filter_map(|value| value.trim().parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let frames = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("frame="))
            .filter_map(|value| value.trim().parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        assert!(
            out_time_us >= 5_000_000,
            "完整媒体应基本保留，实际 {out_time_us}us"
        );
        assert!(frames >= 50, "视频帧应基本保留，实际 {frames}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_retry_lock_serializes_two_threads() {
        use std::sync::Barrier;
        use std::thread;

        let manifest = std::env::temp_dir()
            .join(format!("omnirec-test-finalize-race-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let start = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let manifest = manifest.clone();
            let start = start.clone();
            handles.push(thread::spawn(move || {
                start.wait();
                match acquire_finalize_retry(&manifest) {
                    Ok(lease) => {
                        // 占住锁一会儿，保证另一个线程一定能撞上。
                        std::thread::sleep(Duration::from_millis(100));
                        drop(lease);
                        true
                    }
                    Err(_) => false,
                }
            }));
        }
        start.wait();
        let acquired = handles
            .into_iter()
            .map(|handle| handle.join().expect("线程不应 panic"))
            .filter(|acquired| *acquired)
            .count();
        assert_eq!(acquired, 1, "同一份清单只能有一个线程拿到锁");
        // 锁文件落在临时目录，测试结束顺手清掉，避免污染工作区。
        let _ = std::fs::remove_file(format!("{manifest}.lock"));
    }

    #[test]
    fn finalize_retry_file_lock_is_exclusive_across_handles() {
        let manifest = std::env::temp_dir()
            .join(format!(
                "omnirec-test-finalize-file-lock-{}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned();
        let first = lock_manifest_file(&manifest).expect("第一把文件锁应成功");
        assert!(
            lock_manifest_file(&manifest).is_err(),
            "另一个文件句柄不能同时锁住同一份清单"
        );
        drop(first);
        assert!(
            lock_manifest_file(&manifest).is_ok(),
            "文件锁释放后应能再次占用"
        );
        let _ = std::fs::remove_file(format!("{manifest}.lock"));
    }

    #[test]
    fn finalize_retry_lock_is_per_manifest_and_released_on_drop() {
        let manifest = std::env::temp_dir()
            .join(format!("omnirec-test-finalize-lock-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let first = acquire_finalize_retry(&manifest).expect("第一份锁应成功");
        assert!(
            acquire_finalize_retry(&manifest).is_err(),
            "同一份清单不能同时重试"
        );
        // 不同清单互不影响，避免一个房间的收尾挡住另一个房间。
        let other = format!("{manifest}-other");
        let other_lease = acquire_finalize_retry(&other).expect("另一份清单应成功");
        drop(other_lease);
        drop(first);
        assert!(
            acquire_finalize_retry(&manifest).is_ok(),
            "lease 释放后应能再次占用"
        );
        let _ = std::fs::remove_file(format!("{manifest}.lock"));
        let _ = std::fs::remove_file(format!("{other}.lock"));
    }

    #[test]
    fn offline_needs_two_successful_checks() {
        use crate::monitor::evidence::{forget, observe_parts, revoke_offline, Verdict};
        let recorder = test_recorder("offline");
        let rid = "offline-two-shared";
        assert_eq!(observe_parts(rid, 1, false, None), Verdict::OfflinePending);
        let Verdict::OfflineReady(token) = observe_parts(rid, 2, false, None) else {
            panic!("两次独立离线应到期");
        };
        assert!(recorder.commit_offline_end(rid, token));
        // 同一令牌/已结束旧场不能重复结算。
        assert!(!recorder.commit_offline_end(rid, token));
        assert_eq!(
            observe_parts(rid, 3, false, None),
            Verdict::OfflineDuplicate
        );
        // 新有效写入撤销旧离线证据，重新需要两次独立离线。
        revoke_offline(rid);
        assert_eq!(observe_parts(rid, 4, false, None), Verdict::OfflinePending);
        forget(rid);
    }

    #[test]
    fn auto_ass_targets_require_finished_history_and_nonzero_count() {
        let clips = vec![
            Some(("a.jsonl".to_string(), 3)),
            None,
            Some(("b.jsonl".to_string(), 0)),
            Some(("c.jsonl".to_string(), 5)),
        ];
        assert!(Recorder::auto_ass_targets(
            false,
            "finished",
            true,
            &clips,
            Some("master.jsonl"),
            10
        )
        .is_empty());
        assert!(
            Recorder::auto_ass_targets(true, "failed", true, &clips, Some("master.jsonl"), 10)
                .is_empty()
        );
        assert!(Recorder::auto_ass_targets(
            true,
            "finished",
            false,
            &clips,
            Some("master.jsonl"),
            10
        )
        .is_empty());

        assert_eq!(
            Recorder::auto_ass_targets(true, "finished", true, &clips, Some("master.jsonl"), 10),
            vec![(PathBuf::from("a.jsonl"), 3), (PathBuf::from("c.jsonl"), 5)],
            "分割录像只导出有弹幕的片段"
        );
        assert!(Recorder::auto_ass_targets(
            true,
            "finished",
            true,
            &[None],
            Some("master.jsonl"),
            0
        )
        .is_empty());
        assert_eq!(
            Recorder::auto_ass_targets(true, "finished", true, &[None], Some("master.jsonl"), 7),
            vec![(PathBuf::from("master.jsonl"), 7)]
        );
    }

    #[test]
    fn auto_export_ass_handles_multiple_clips_and_keeps_existing() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-auto-ass-multi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("clip0.jsonl");
        let second = dir.join("clip1.jsonl");
        for (path, text) in [(&first, "第一条"), (&second, "第二条")] {
            std::fs::write(
                path,
                format!(r#"{{"t":1000,"k":"chat","c":"{text}","col":16777215}}"#) + "\n",
            )
            .unwrap();
        }
        let first_ass = first.with_extension("ass");
        std::fs::write(&first_ass, "user edited clip0\n").unwrap();

        Recorder::auto_export_ass_files(vec![(first.clone(), 1), (second.clone(), 1)]);

        assert_eq!(
            std::fs::read_to_string(&first_ass).unwrap(),
            "user edited clip0\n",
            "已有片段字幕不能被覆盖"
        );
        assert!(
            second.with_extension("ass").is_file(),
            "其它片段仍应正常生成"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires ffmpeg/ffprobe to generate a 4:3 fixture"]
    fn auto_export_ass_uses_video_aspect_canvas() {
        let dir = std::env::temp_dir().join(format!("omnirec-auto-ass-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        assert!(std::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=black:size=1440x1080:rate=1:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .arg(&video)
            .status()
            .unwrap()
            .success());
        let jsonl = dir.join("clip.jsonl");
        std::fs::write(
            &jsonl,
            "{\"t\":0,\"k\":\"chat\",\"c\":\"4:3 自动导出\",\"col\":16777215}\n",
        )
        .unwrap();
        Recorder::auto_export_ass_files(vec![(jsonl.clone(), 1)]);
        let ass = std::fs::read_to_string(jsonl.with_extension("ass")).unwrap();
        assert!(ass.contains("PlayResX: 960"), "{ass}");
        assert!(ass.contains("PlayResY: 720"), "{ass}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_export_ass_never_overwrites_existing_file() {
        let dir = std::env::temp_dir().join(format!("omnirec-auto-ass-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("clip.jsonl");
        std::fs::write(
            &jsonl,
            r#"{"t":1000,"k":"chat","c":"自动导出测试","col":16777215}"#.to_string() + "\n",
        )
        .unwrap();

        Recorder::auto_export_ass_files(vec![(jsonl.clone(), 1)]);
        let ass = jsonl.with_extension("ass");
        assert!(ass.is_file(), "开启开关后应生成同名 ASS");

        // 模拟用户手动编辑字幕；再次自动导出必须原样保留。
        std::fs::write(&ass, "user edited subtitle\n").unwrap();
        Recorder::auto_export_ass_files(vec![(jsonl.clone(), 1)]);
        assert_eq!(
            std::fs::read_to_string(&ass).unwrap(),
            "user edited subtitle\n",
            "自动导出不能覆盖已有 ASS"
        );

        // 0 条弹幕不生成；缺失 JSONL 也不报错。
        let empty = dir.join("empty.jsonl");
        std::fs::write(&empty, "").unwrap();
        Recorder::auto_export_ass_files(vec![(empty.clone(), 0)]);
        assert!(!empty.with_extension("ass").exists());
        Recorder::auto_export_ass_files(vec![(dir.join("missing.jsonl"), 10)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_lost_and_confirmed_offline_helpers_preserve_semantics() {
        assert_eq!(
            pre_merge_failure_outcome("aborted", "disk_lost"),
            ("aborted", "disk_lost", "skipped")
        );
        assert_eq!(
            pre_merge_failure_outcome("aborted", "app_exit"),
            ("aborted", "app_exit", "skipped")
        );
        assert_eq!(
            pre_merge_failure_outcome("aborted", "disk_full"),
            ("aborted", "disk_full", "skipped")
        );
        assert_eq!(
            pre_merge_failure_outcome("failed", "stalled"),
            ("failed", "stalled", crate::post::STATE_FAILED)
        );
        assert_eq!(
            pre_merge_failure_outcome("finished", "stopped"),
            ("failed", "finalize_failed", crate::post::STATE_FAILED)
        );
        assert_eq!(
            resolve_offline_stop_reason(None, true).as_deref(),
            Some("stream_ended")
        );
        assert_eq!(resolve_offline_stop_reason(None, false), None);
        assert_eq!(
            resolve_offline_stop_reason(Some("stopped".into()), true).as_deref(),
            Some("stopped")
        );
        assert_eq!(
            resolve_disk_lost_stop_reason(None, true).as_deref(),
            Some("disk_lost")
        );
        assert_eq!(resolve_disk_lost_stop_reason(None, false), None);
        assert_eq!(
            resolve_disk_lost_stop_reason(Some("stopped".into()), true).as_deref(),
            Some("stopped")
        );
    }

    #[test]
    fn plan_clips_consumes_title_change_on_mtime_drift_and_tracks_short_resumed_part() {
        let split = SplitPolicy {
            soop: false,
            on_title: true,
            max_duration: None,
            max_size: None,
            segment_secs: 300,
        };
        // 1) mtime 漂移晚于标称结束（310 > 300），单次改标题 305 只能切 1 次（2 段），不能误切 3 段。
        let drifted = [(0, 100, 310), (1, 100, 610), (2, 100, 910)];
        let plans = plan_clips(&drifted, 0, &split, &[305], 920);
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].start, plans[0].end), (0, Some(1)));
        assert_eq!((plans[1].start, plans[1].end), (1, None));

        // 2) 短续录分片（第 0 片 60s 即结束，第 1 片 60..360s）：50s 与 200s 两次改标题都必须准确切分。
        let short_resumed = [(0, 100, 60), (1, 100, 360), (2, 100, 660)];
        let plans2 = plan_clips(&short_resumed, 0, &split, &[50, 200], 680);
        assert_eq!(plans2.len(), 3);
        assert_eq!((plans2[0].start, plans2[0].end), (0, Some(1)));
        assert_eq!((plans2[1].start, plans2[1].end), (1, Some(2)));
        assert_eq!((plans2[2].start, plans2[2].end), (2, None));
    }

    #[test]
    fn slice_recording_tracks_keeps_tail_danmaku_after_resume_gap() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let clip2 = dir.path().join("live.clip01.flv");
        let master = source.with_extension("jsonl");
        // 模拟两段容器各 10s，但中间续录空窗导致末尾弹幕落在 t=35000ms（大于容器总和 20000ms）。
        std::fs::write(
            &master,
            "{\"t\":2000,\"type\":\"chat\",\"user\":\"u1\",\"text\":\"clip0\"}\n\
             {\"t\":12000,\"type\":\"chat\",\"user\":\"u2\",\"text\":\"clip1\"}\n\
             {\"t\":35000,\"type\":\"chat\",\"user\":\"u3\",\"text\":\"tail-after-gap\"}\n",
        )
        .unwrap();
        let manifest = SplitManifest {
            version: 3,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "stopped".into(),
            error: None,
            quality: None,
            quality_history: Vec::new(),
            line: None,
            post: crate::post::PostConfig::default(),
            writer_started_ms: Some(100_000),
            danmaku_windows: vec![(0, 10_000), (10_000, 20_000)],
            clips: vec![
                ManifestClip {
                    id: "s1".into(),
                    output: source.display().to_string(),
                    path: source.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 0,
                    end: Some(1),
                    reason: None,
                    started_at: 100,
                    ended_at: 110,
                },
                ManifestClip {
                    id: "s2".into(),
                    output: clip2.display().to_string(),
                    path: clip2.display().to_string(),
                    final_path: None,
                    post_state: None,
                    post_error: None,
                    start: 1,
                    end: None,
                    reason: Some("duration".into()),
                    started_at: 110,
                    ended_at: 140,
                },
            ],
            rendered: 2,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        let tracks = slice_recording_tracks(&manifest).unwrap();
        assert_eq!(tracks[0].as_ref().map(|(_, c)| *c), Some(1));
        assert_eq!(
            tracks[1].as_ref().map(|(_, c)| *c),
            Some(2),
            "尾段不应因容器累计上界裁掉续录空窗后的末尾弹幕"
        );
    }

    #[test]
    fn finalize_retry_lease_removes_lock_file_when_manifest_completed() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("demo.split.json");
        std::fs::write(&manifest_path, b"{}").unwrap();
        let manifest = manifest_path.to_string_lossy().into_owned();
        let lock_path = PathBuf::from(format!("{manifest}.lock"));

        let lease = acquire_finalize_retry(&manifest).expect("加锁成功");
        assert!(lock_path.is_file());
        std::fs::remove_file(&manifest_path).unwrap();
        drop(lease);
        assert!(
            !lock_path.exists(),
            "清单已消费删除后释放 lease 应同步清理 0 字节 .split.json.lock"
        );
    }

    #[tokio::test]
    async fn cleanup_empty_recording_files_and_tail_redaction_and_lifecycle_probes() {
        let dir = tempfile::tempdir().unwrap();
        let zero_flv = dir.path().join("empty.flv");
        let zero_part = zero_flv.with_extension("part0000.omnirec-ts");
        let keep_part = zero_flv.with_extension("part0001.omnirec-ts");
        std::fs::write(&zero_flv, b"").unwrap();
        std::fs::write(&zero_part, b"").unwrap();
        std::fs::write(&keep_part, b"nonempty").unwrap();
        cleanup_empty_recording_files(&zero_flv).await;
        assert!(!zero_flv.exists());
        assert!(!zero_part.exists());
        assert!(keep_part.is_file());

        let tail = Arc::new(Mutex::new(VecDeque::from([
            "Error opening https://user:pw@cdn.example.com/live/1.flv?sign=SECRET123&k=v".into(),
        ])));
        let redacted = tail_text(&tail);
        assert!(!redacted.contains("SECRET123"));
        assert!(!redacted.contains("pw"));
        assert!(redacted.contains("https://***@cdn.example.com/live/1.flv?<redacted>"));

        let rec = test_recorder("lifecycle-probes");
        assert!(rec.finalizing_rooms().is_empty());
        assert!(!rec.has_watcher_work());
        rec.finalizing.lock().unwrap().insert("r-fin".into());
        assert_eq!(rec.finalizing_rooms(), vec!["r-fin".to_string()]);
        let work = rec.watcher_work.read().await;
        assert!(rec.has_watcher_work());
        drop(work);
        assert!(!rec.has_watcher_work());
    }
    #[test]
    fn split_policy_clamps_legacy_tiny_values_but_zero_still_disables_split() {
        let mut settings = crate::settings::defaults();
        settings.split_max_duration_sec = 10;
        settings.split_max_size_mb = 5;
        let policy = SplitPolicy::from_settings(&settings, "bilibili");
        assert_eq!(policy.max_duration, Some(Duration::from_secs(60)));
        assert_eq!(policy.max_size, Some(64 * 1024 * 1024));

        settings.split_max_duration_sec = 0;
        settings.split_max_size_mb = 0;
        let disabled = SplitPolicy::from_settings(&settings, "bilibili");
        assert_eq!(disabled.max_duration, None);
        assert_eq!(disabled.max_size, None);

        // 单房规则覆盖同样经过统一夹紧，旧库极小值不会绕过下限。
        let rec = test_recorder("f21-room-override");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at,\
                    split_max_duration_sec,split_max_size_mb) \
                 VALUES('r1','bilibili','1','u','t',1,1,10,5);",
            )
            .unwrap();
        let room = rec.db.get_room("r1").unwrap().unwrap();
        let (_, _, _, split, _) = rec.effective_start_settings(&room);
        assert_eq!(split.max_duration, Some(Duration::from_secs(60)));
        assert_eq!(split.max_size, Some(64 * 1024 * 1024));
    }

    #[tokio::test]
    async fn respawn_install_refreshes_growth_baseline_and_avoids_immediate_stall() {
        let rec = test_recorder("f31-growth");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 0), vec![7u8; 128]).unwrap();
        let baseline = segment::parts_total(&source);
        assert_eq!(baseline, 128);

        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        active.last_growth = Instant::now() - STALL_TIMEOUT - Duration::from_secs(5);
        active.last_bytes = 0;
        active.restarts = 0;
        let req = RespawnSpawn {
            cdn: None,
            path: &source,
            url: "http://127.0.0.1:9/unreachable",
            headers: &[],
            start_number: 1,
            segment_secs: 60,
            candidate_name: "原画",
            group_name: "线路1",
            actual_qn: 10_000,
            count_restart: true,
            count_upgrade: false,
            notice_kind: "quality_fallback",
            restarts: 0,
            requested_qn: 10_000,
            media_input: None,
            check_boundary: false,
            old_parts: &[],
            egress_key: 0,
        };
        let now = Instant::now();
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &req,
            baseline,
            now,
        );
        assert_eq!(active.last_bytes, baseline);
        assert_eq!(active.last_growth, now);
        assert!(
            active.last_growth.elapsed() < Duration::from_secs(2),
            "重连安装后 1–2 秒内不能沿用旧的 60 秒假死计时"
        );
        assert!(
            (now + Duration::from_secs(2)).saturating_duration_since(active.last_growth)
                < STALL_TIMEOUT,
            "重连后 2 秒不应触发假死判定"
        );

        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    #[tokio::test]
    async fn stalled_and_flowing_async_probe_parts_outside_inner_lock() {
        let rec = Arc::new(test_recorder("f32-growth-probe"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 0), vec![3u8; 64]).unwrap();
        let active = test_active("r1", "s1", &source, dummy_child(), "标题");
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // tokio::spawn 要求 future 为 Send：若在 await 期间持有 std::sync::MutexGuard
        // 这里直接编译失败，从根上锁住「I/O 期间不得长期持 inner 锁」。
        let rec_for_probe = rec.clone();
        let stalled = tokio::spawn(async move { rec_for_probe.stalled(None, "r1").await });
        assert!(!stalled.await.unwrap());
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Growing);
        // 不再新增即停止增长；下一轮新写入仍能识别为增长。
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Stopped);
        std::fs::write(segment::part_name(&source, 0), vec![5u8; 80]).unwrap();
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Growing);
        // 读目录失败是增长未知，不能当成停止增长。
        std::fs::remove_dir_all(dir.path()).unwrap();
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn flowing_unknown_metadata_failure_is_not_stopped() {
        let rec = Arc::new(test_recorder("f32-growth-unknown"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let part = segment::part_name(&source, 0);
        // 目录可读但分片元数据失败（悬空符号链接）：不能静默当 0 字节而误判停止增长。
        std::os::unix::fs::symlink(dir.path().join("missing"), &part).unwrap();
        let active = test_active("r1", "s1", &source, dummy_child(), "标题");
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    #[tokio::test]
    async fn recover_split_manifest_preserves_group_and_starting_clip_index() {
        let make_clip = |id: &str, output: &Path, start: u32, end: Option<u32>| ManifestClip {
            id: id.into(),
            output: output.display().to_string(),
            path: output.display().to_string(),
            final_path: None,
            post_state: None,
            post_error: None,
            start,
            end,
            reason: None,
            started_at: 100 + i64::from(start),
            ended_at: 101 + i64::from(start),
        };
        for group_id in ["s1", "quality-upgrade-group"] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("live.mp4");
            let second = dir.path().join("live.clip01.mp4");
            let third = dir.path().join("live.clip02.mp4");
            let db = Db::open(Path::new(":memory:")).unwrap();
            seed_recovery_session(&db, &source);
            // 模拟 v2 画质升档后的续录会话：已经归属分组且起始片段号是 1。
            db.set_session_group("s1", group_id, 1, Some("quality_upgrade"))
                .unwrap();
            std::fs::write(&source, vec![8u8; 210]).unwrap();
            std::fs::write(&second, vec![9u8; 220]).unwrap();
            std::fs::write(&third, vec![10u8; 230]).unwrap();

            let file = manifest_path(&source);
            let manifest = SplitManifest {
                writer_started_ms: None,
                danmaku_windows: Vec::new(),
                version: 2,
                session_id: "s1".into(),
                room_id: "r1".into(),
                source: source.display().to_string(),
                status: "finished".into(),
                reason: "stream_ended".into(),
                error: None,
                quality: Some("原画".into()),
                quality_history: Vec::new(),
                line: Some("线路1".into()),
                post: Default::default(),
                clips: vec![
                    make_clip("s1", &source, 0, Some(1)),
                    make_clip("s2", &second, 1, Some(2)),
                    make_clip("s3", &third, 2, None),
                ],
                rendered: 0,
                completed: false,
                timeline: None,
                splicing: None,
                split_plan: None,
                suspected_overlap: false,
                retained: None,
                fallback: None,
                internal_summary: None,
            };
            write_manifest(&file, &manifest).unwrap();
            db.set_split_manifest("s1", Some(&file.display().to_string()))
                .unwrap();

            let (count, bytes) = recover_split_manifest(&db, &file, "s1", true)
                .await
                .expect("恢复");
            assert_eq!(count, 3);
            assert_eq!(bytes, 660);
            let history = db.task_history(10).unwrap();
            assert_eq!(history.len(), 3);
            for (id, expected_index) in [("s1", 1), ("s2", 2), ("s3", 3)] {
                let row = db.get_session(id).unwrap().expect("恢复后的片段行");
                assert_eq!(
                    row.group_id.as_deref(),
                    Some(group_id),
                    "{id} 必须保留原分组"
                );
                assert_eq!(row.clip_index, expected_index, "{id} 片段号应连续");
                let task = history
                    .iter()
                    .find(|task| task.session_id.as_deref() == Some(id))
                    .unwrap();
                assert!(task.id.starts_with("auto:s1:manifest:"));
                assert!(task.id.ends_with(&format!(":{}", expected_index - 1)));
                assert_eq!(task.state, row.post_state);
                assert!(task.finished_at.is_some_and(|at| at >= task.started_at));
            }
        }
    }
    #[test]
    fn auto_start_rejected_after_manual_stop_without_counting_failure() {
        let recorder = test_recorder("f63-2");
        let rid = "f63-2-room";
        crate::monitor::evidence::forget(rid);
        recorder
            .db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,auto_record,started_at,created_at,updated_at)
                 VALUES('{rid}','bilibili','{rid}','fixture','标题','主播',1,100,1,1);"
            ))
            .unwrap();
        let room = recorder.db.get_room(rid).unwrap().unwrap();
        assert_eq!(room.started_at, Some(100));

        // 模拟 stop(..., "stopped") 在 start_inner 的 begin_start 之前落入：
        // 只写 suppressed，还没登记 starting/active。
        recorder.record_manual_stop(rid);
        assert!(recorder.auto_suppressed(rid));

        let err = recorder
            .reject_suppressed_auto_start(rid, true)
            .expect_err("自动开录必须被手动停录标记拦截");
        assert_eq!(err.localized_message_for(false), "本场已手动停止录制");
        assert!(auto_start_stopped(&err));
        assert!(
            !start_failure_is_counted(&err),
            "用户手动停录不能计入连续开录失败"
        );
        assert!(
            recorder.auto_suppressed(rid),
            "拒绝自动开录后必须保留 suppressed"
        );
        assert!(!recorder.is_recording(rid));
        assert!(!recorder.in_start_cooldown(rid));

        // begin_start 之后、拉起 ffmpeg 之前的复查同样拦住，并清掉在途标记。
        {
            let _slot = recorder.begin_start(rid);
            let err = recorder
                .reject_suppressed_auto_start(rid, true)
                .expect_err("begin_start 之后仍须拦住");
            assert!(!start_failure_is_counted(&err));
            assert!(recorder.auto_suppressed(rid));
        }
        assert!(recorder.starting_rooms().is_empty());
        assert!(recorder.pending_stop.lock().unwrap().is_empty());
        assert!(!recorder.is_recording(rid));

        // 仅展示开播时间变化不能放行，必须有真实场次证据确认换场。
        assert!(recorder.reject_suppressed_auto_start(rid, true).is_err());
        crate::monitor::evidence::seed_scene(rid, "bilibili", Some(100), None, Some("旧标题"));
        assert_eq!(
            crate::monitor::evidence::observe_parts(rid, 1, true, Some(200)),
            crate::monitor::evidence::Verdict::Live
        );
        let conf = crate::monitor::evidence::confirm_scene(
            rid,
            "bilibili",
            Some(200),
            None,
            Some("新标题"),
        );
        assert!(conf.new_scene);
        assert!(recorder.reject_suppressed_auto_start(rid, true).is_ok());

        // 手动开录（recheck = false）不受上一场停录标记阻拦。
        recorder.record_manual_stop(rid);
        assert!(recorder.reject_suppressed_auto_start(rid, false).is_ok());
        assert!(recorder.auto_suppressed(rid));
        crate::monitor::evidence::forget(rid);
    }

    #[test]
    fn auto_start_cancel_error_is_not_counted_as_failure() {
        let cancelled = AppError::User("自动录制已关闭".into());
        assert!(auto_start_stopped(&cancelled));
        assert!(!start_failure_is_counted(&cancelled));
    }

    #[test]
    fn reenable_does_not_revive_an_old_auto_start_epoch() {
        let recorder = test_recorder("auto-off-reenable");
        let old_epoch = recorder.start_epoch("r1");
        recorder.cancel_auto_start("r1");
        // 恢复自动录制只清理停录抑制/结束静默，不回退取消代次。
        recorder.resume_auto("r1");
        assert!(recorder.auto_start_cancelled("r1", Some(old_epoch)));
        let fresh_epoch = recorder.start_epoch("r1");
        assert_eq!(fresh_epoch, old_epoch.wrapping_add(1));
        assert!(!recorder.auto_start_cancelled("r1", Some(fresh_epoch)));
        assert!(
            !recorder.auto_start_cancelled("r1", None),
            "手动开录不读取自动开录取消代次"
        );
    }

    #[tokio::test]
    async fn cancel_auto_start_keeps_active_and_manual_inflight_recordings() {
        let recorder = test_recorder("auto-off-active");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        recorder.inner.lock().unwrap().insert(
            "r1".into(),
            test_active("r1", "s1", &path, dummy_child(), "标题"),
        );
        let old_epoch = recorder.start_epoch("r1");
        recorder.cancel_auto_start("r1");
        assert!(recorder.auto_start_cancelled("r1", Some(old_epoch)));
        // 关闭自动录制不停止已开始录像、不写手动停录抑制、不留停录请求。
        assert!(recorder.is_recording("r1"));
        assert!(!recorder.stopping("r1"));
        assert_eq!(recorder.stop_reason("r1").as_deref(), None);
        assert!(!recorder.auto_suppressed("r1"));
        assert!(recorder.pending_stop.lock().unwrap().is_empty());

        // 手动开录在途没有自动代次：关闭自动录制不挂起它，也不留下取消/停录标记。
        let manual_guard = recorder.begin_start("manual");
        recorder.cancel_auto_start("manual");
        assert!(!recorder.auto_start_cancelled("manual", None));
        assert!(recorder
            .starting_rooms()
            .iter()
            .any(|id| id.as_str() == "manual"));
        assert!(recorder.pending_stop.lock().unwrap().is_empty());
        drop(manual_guard);
        assert!(recorder.starting_rooms().is_empty());

        let mut active = recorder.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    #[test]
    fn finalize_failure_text_uses_localized_message_instead_of_raw_display() {
        let err = AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into());
        assert!(err.to_string().contains("ffmpeg failed:"));
        let zh = err.localized_message_for(false);
        assert_eq!(zh, "启动 ffmpeg 失败：权限不足");
        assert!(!zh.contains("ffmpeg failed:"));
        let en = err.localized_message_for(true);
        assert!(!en.contains("ffmpeg failed:"));
    }

    #[test]
    fn purge_room_state_clears_room_maps_and_keeps_held_locks() {
        let recorder = test_recorder("f63-3");
        let now = Instant::now();
        let populate = |room: &str| {
            recorder
                .failures
                .lock()
                .unwrap()
                .insert(room.to_string(), (2, now));
            recorder
                .errors
                .lock()
                .unwrap()
                .insert(room.to_string(), "错误".into());
            recorder
                .detect_errors
                .lock()
                .unwrap()
                .insert(room.to_string(), "检测错误".into());
            recorder
                .suppressed
                .lock()
                .unwrap()
                .insert(room.to_string(), 0);
            recorder
                .ended
                .lock()
                .unwrap()
                .insert(room.to_string(), (now, 0, false));
            recorder
                .offline_stops
                .lock()
                .unwrap()
                .insert(room.to_string());
            recorder
                .offline_seen
                .lock()
                .unwrap()
                .insert(room.to_string());
            recorder
                .hard_failures
                .lock()
                .unwrap()
                .insert(room.to_string(), (1, now));
            recorder
                .start_failures
                .lock()
                .unwrap()
                .insert(room.to_string(), (1, now));
            recorder
                .start_epochs
                .lock()
                .unwrap()
                .insert(room.to_string(), 1);
            recorder
                .pending_stop
                .lock()
                .unwrap()
                .insert(room.to_string(), "stopped".into());
            recorder
                .upgrading_rooms
                .lock()
                .unwrap()
                .insert(room.to_string());
            let _ = recorder.room_start_gate(room);
            recorder
                .upgrade_locks
                .lock()
                .unwrap()
                .insert(room.to_string(), Arc::new(AsyncMutex::new(())));
        };
        let has_room_state = |room: &str| {
            recorder.failures.lock().unwrap().contains_key(room)
                || recorder.errors.lock().unwrap().contains_key(room)
                || recorder.detect_errors.lock().unwrap().contains_key(room)
                || recorder.suppressed.lock().unwrap().contains_key(room)
                || recorder.ended.lock().unwrap().contains_key(room)
                || recorder.offline_stops.lock().unwrap().contains(room)
                || recorder.offline_seen.lock().unwrap().contains(room)
                || recorder.hard_failures.lock().unwrap().contains_key(room)
                || recorder.start_failures.lock().unwrap().contains_key(room)
                || recorder.start_epochs.lock().unwrap().contains_key(room)
                || recorder.pending_stop.lock().unwrap().contains_key(room)
                || recorder.upgrading_rooms.lock().unwrap().contains(room)
                || recorder.start_locks.lock().unwrap().contains_key(room)
                || recorder.upgrade_locks.lock().unwrap().contains_key(room)
        };
        populate("r1");
        populate("r2");
        assert!(has_room_state("r1"));

        // 仍有调用方持有锁：清理不能移除 map 项或换成一把新锁。
        let held_start = recorder.room_start_gate("r1");
        let held_upgrade = Arc::new(AsyncMutex::new(()));
        recorder
            .upgrade_locks
            .lock()
            .unwrap()
            .insert("r1".to_string(), held_upgrade.clone());
        recorder.purge_room_state("r1");
        assert!(
            !recorder.failures.lock().unwrap().contains_key("r1")
                && !recorder.errors.lock().unwrap().contains_key("r1")
                && !recorder.detect_errors.lock().unwrap().contains_key("r1")
                && !recorder.suppressed.lock().unwrap().contains_key("r1")
                && !recorder.ended.lock().unwrap().contains_key("r1")
                && !recorder.offline_stops.lock().unwrap().contains("r1")
                && !recorder.offline_seen.lock().unwrap().contains("r1")
                && !recorder.hard_failures.lock().unwrap().contains_key("r1")
                && !recorder.start_failures.lock().unwrap().contains_key("r1")
                && !recorder.start_epochs.lock().unwrap().contains_key("r1")
                && !recorder.pending_stop.lock().unwrap().contains_key("r1")
                && !recorder.upgrading_rooms.lock().unwrap().contains("r1"),
            "非锁状态必须清干净"
        );
        assert!(Arc::ptr_eq(&held_start, &recorder.room_start_gate("r1")));
        assert!(Arc::ptr_eq(
            &held_upgrade,
            recorder.upgrade_locks.lock().unwrap().get("r1").unwrap()
        ));
        assert!(has_room_state("r2"), "清理 r1 不得误伤 r2 的状态");
        drop(held_start);
        drop(held_upgrade);
        recorder.purge_room_state("r1");
        assert!(!recorder.start_locks.lock().unwrap().contains_key("r1"));
        assert!(!recorder.upgrade_locks.lock().unwrap().contains_key("r1"));

        // 在途开录/收尾中的房间完全不清理，避免破坏收尾链路。
        populate("r3");
        {
            let _slot = recorder.begin_start("r3");
            recorder.purge_room_state("r3");
            assert!(recorder.errors.lock().unwrap().contains_key("r3"));
            assert!(recorder.suppressed.lock().unwrap().contains_key("r3"));
        }
        recorder.finalizing.lock().unwrap().insert("r3".to_string());
        recorder.purge_room_state("r3");
        assert!(recorder.errors.lock().unwrap().contains_key("r3"));
        recorder.finalizing.lock().unwrap().remove("r3");
        recorder.purge_room_state("r3");
        assert!(!recorder.errors.lock().unwrap().contains_key("r3"));
    }

    #[tokio::test]
    async fn mark_room_removed_purges_inactive_room_state() {
        let recorder = test_recorder("f63-3-remove");
        recorder
            .db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at)
                 VALUES('rm','bilibili','1','fixture','标题',1,1);",
            )
            .unwrap();
        recorder
            .suppressed
            .lock()
            .unwrap()
            .insert("rm".to_string(), 0);
        recorder
            .start_failures
            .lock()
            .unwrap()
            .insert("rm".to_string(), (2, Instant::now()));
        recorder.mark_room_removed("rm").await.unwrap();
        assert!(!recorder.suppressed.lock().unwrap().contains_key("rm"));
        assert!(!recorder.start_failures.lock().unwrap().contains_key("rm"));
        assert!(!recorder.start_locks.lock().unwrap().contains_key("rm"));
    }
    fn test_probe_room(live: bool, started_at: Option<i64>) -> crate::platform::RoomInfo {
        crate::platform::RoomInfo {
            host_name: "主播".into(),
            room_name: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: live,
            started_at,
            online: None,
            stable_id: None,
            extra: serde_json::Value::Null,
        }
    }

    #[test]
    fn wait_window_covers_zero_299_300_seconds_sleep_and_rollback() {
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        let mut wait = WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (1, 2, 3),
        );
        assert_eq!(wait.since_ms, wall);
        assert_eq!(wait.deadline_ms, wall + 300_000);
        assert_eq!(wait.now_ms(anchor, wall), wall);
        assert!(!wait.expired(anchor, wall));
        assert_eq!(wait.remaining(anchor, wall), Duration::from_secs(300));

        // 第 299 秒仍在窗口内，第 300 秒起到期。
        let at_299 = anchor + Duration::from_secs(299);
        assert_eq!(wait.now_ms(at_299, wall + 299_000), wall + 299_000);
        assert!(!wait.expired(at_299, wall + 299_000));
        assert_eq!(
            wait.remaining(at_299, wall + 299_000),
            Duration::from_millis(1000)
        );
        let at_300 = anchor + Duration::from_secs(300);
        assert!(wait.expired(at_300, wall + 300_000));
        assert_eq!(wait.remaining(at_300, wall + 300_000), Duration::ZERO);
        assert!(wait.expired(anchor + Duration::from_secs(301), wall + 301_000));

        // 系统休眠：单调时钟暂停而墙钟越过截止，唤醒即到期。
        assert!(wait.expired(anchor + Duration::from_secs(2), wall + 301_000));

        // 系统时间回拨：墙钟变小不能延长窗口，按单调时钟继续推进。
        let rolled_back = wall - 3_600_000;
        assert_eq!(
            wait.now_ms(anchor + Duration::from_secs(10), rolled_back),
            wall + 10_000
        );
        assert!(!wait.expired(anchor + Duration::from_secs(299), rolled_back));
        assert!(wait.expired(anchor + Duration::from_secs(300), rolled_back));

        // 网络/修复互转共用原截止时间。
        let deadline = wait.deadline_ms;
        let since = wait.since_ms;
        wait.transition(WaitKind::Repair, "proxy_config");
        assert_eq!(wait.kind, WaitKind::Repair);
        assert_eq!(wait.deadline_ms, deadline);
        assert_eq!(wait.since_ms, since);
        assert!(wait.expired(anchor + Duration::from_secs(300), rolled_back));
        wait.transition(WaitKind::Network, "proxy_unavailable");
        assert_eq!(wait.deadline_ms, deadline);

        // 极端墙钟值不溢出。
        let max_wall = i64::MAX - 10;
        let extreme = WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            max_wall,
            (0, 0, 0),
        );
        assert_eq!(extreme.deadline_ms, i64::MAX);
        assert!(!extreme.expired(anchor, max_wall));
        assert!(extreme.expired(anchor + Duration::from_secs(400), max_wall));
    }

    #[test]
    fn wait_retry_rules_block_repair_probing_but_allow_wake_and_backoff() {
        // 修复等待：版本未变、没有待补离线证据、未处于退避重试 → 不自动探测。
        assert!(!wait_retry_allowed(
            WaitKind::Repair,
            false,
            true,
            false,
            false
        ));
        assert!(!wait_retry_allowed(
            WaitKind::Repair,
            false,
            false,
            false,
            true
        ));
        // 配置/重检唤醒（任一用途版本变化）或退避到点后允许重试。
        assert!(wait_retry_allowed(
            WaitKind::Repair,
            true,
            false,
            false,
            false
        ));
        assert!(wait_retry_allowed(
            WaitKind::Repair,
            false,
            true,
            false,
            true
        ));
        // 第一次离线后的独立证据补查允许（即使处于修复等待）。
        assert!(wait_retry_allowed(
            WaitKind::Repair,
            false,
            true,
            true,
            false
        ));
        assert!(!wait_retry_allowed(
            WaitKind::Repair,
            false,
            false,
            true,
            false
        ));
        // 网络等待按时间间隔或版本变化重试。
        assert!(wait_retry_allowed(
            WaitKind::Network,
            false,
            true,
            false,
            false
        ));
        assert!(wait_retry_allowed(
            WaitKind::Network,
            true,
            false,
            false,
            false
        ));
        assert!(!wait_retry_allowed(
            WaitKind::Network,
            false,
            false,
            false,
            true
        ));
    }

    #[test]
    fn offline_evidence_needs_two_distinct_observations_and_saturates() {
        use crate::monitor::evidence::{forget, observe_parts, revoke_offline, Verdict};
        let recorder = test_recorder("shared-evidence");
        let rid = "shared-evidence-recorder";
        assert_eq!(observe_parts(rid, 7, false, None), Verdict::OfflinePending);
        // 同一 observation id 被重复返回：不能算第二次证据，也不能清零已有计数。
        assert_eq!(
            observe_parts(rid, 7, false, None),
            Verdict::OfflineDuplicate
        );
        assert_eq!(observe_parts(rid, 6, true, None), Verdict::Stale);
        // 新的独立证据才确认下播，且原场只结算一次。
        let Verdict::OfflineReady(token) = observe_parts(rid, 8, false, None) else {
            panic!("第二次独立离线应到期");
        };
        assert!(recorder.commit_offline_end(rid, token));
        assert!(!recorder.commit_offline_end(rid, token));
        assert_eq!(
            observe_parts(rid, 9, false, None),
            Verdict::OfflineDuplicate
        );
        // 新有效在播或重新写入撤销旧离线证据。
        assert_eq!(observe_parts(rid, 10, true, None), Verdict::Live);
        assert_eq!(observe_parts(rid, 11, false, None), Verdict::OfflinePending);
        revoke_offline(rid);
        assert_eq!(observe_parts(rid, 12, false, None), Verdict::OfflinePending);
        forget(rid);
    }

    #[test]
    fn waiting_notice_only_counts_network_waiting() {
        assert!(waiting_notice_enabled(
            Some(WaitKind::Network),
            true,
            true,
            true
        ));
        assert!(!waiting_notice_enabled(
            Some(WaitKind::Repair),
            true,
            true,
            true
        ));
        assert!(!waiting_notice_enabled(None, true, true, true));
        assert!(!waiting_notice_enabled(
            Some(WaitKind::Network),
            false,
            true,
            true
        ));
        assert!(!waiting_notice_enabled(
            Some(WaitKind::Network),
            true,
            false,
            true
        ));
        assert!(!waiting_notice_enabled(
            Some(WaitKind::Network),
            true,
            true,
            false
        ));
    }

    #[test]
    fn proxy_codes_classify_only_real_blocks_as_waiting() {
        assert_eq!(proxy_code_class("proxy_unavailable"), CodeClass::Network);
        assert_eq!(proxy_code_class("proxy_config"), CodeClass::Repair);
        assert_eq!(proxy_code_class("proxy_restricted"), CodeClass::Repair);
        assert_eq!(proxy_code_class("proxy_stale"), CodeClass::Transient);
        assert_eq!(proxy_code_class("proxy_retry"), CodeClass::Transient);
        assert_eq!(proxy_code_class("proxy_unknown"), CodeClass::Ordinary);
        assert_eq!(proxy_code_class("media_incompatible"), CodeClass::Ordinary);
        assert_eq!(
            wait_kind_for_code("proxy_unavailable"),
            Some(WaitKind::Network)
        );
        assert_eq!(
            wait_kind_for_code("proxy_restricted"),
            Some(WaitKind::Repair)
        );
        assert_eq!(wait_kind_for_code("proxy_stale"), None);
        assert_eq!(WaitKind::Network.timeout_reason(), "network_wait_timeout");
        assert_eq!(WaitKind::Repair.timeout_reason(), "proxy_repair_timeout");
    }

    #[test]
    fn scene_verdict_normalizes_time_and_accepts_missing_evidence() {
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(1_700_000_000),
                None,
                &test_probe_room(true, Some(1_700_000_000_000))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(1_700_000_000),
                None,
                &test_probe_room(true, Some(1_700_000_120))
            ),
            SceneVerdict::NewScene
        );
        // 缺开播时间：同房仍在播按缺标识规则续录。
        assert_eq!(
            scene_verdict(
                "bilibili",
                None,
                None,
                &test_probe_room(true, Some(1_700_000_000))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(1_700_000_000),
                None,
                &test_probe_room(true, None)
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(1_700_000_000),
                None,
                &test_probe_room(false, Some(1_700_000_000))
            ),
            SceneVerdict::Offline
        );
        // 极端时间戳不因取绝对值溢出；负数时间不可用，按缺失处理。
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(i64::MIN),
                None,
                &test_probe_room(true, Some(i64::MIN + 5_000))
            ),
            SceneVerdict::Same
        );
        // 极大正数仍能区分真实换场，且不溢出。
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(i64::MAX),
                None,
                &test_probe_room(true, Some(i64::MAX))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(i64::MAX - 5_000),
                None,
                &test_probe_room(true, Some(i64::MAX))
            ),
            SceneVerdict::NewScene
        );
    }

    #[test]
    fn invalid_or_unaligned_media_is_not_confirmed() {
        // 只有文件头（无进度）或没有超过进程基线都不算有效写入。
        assert!(!media_write_valid(0, 4096, 0));
        assert!(!media_write_valid(-1, 4096, 0));
        assert!(!media_write_valid(1000, 1024, 1024));
        assert!(!media_write_valid(1000, 512, 1024));
        assert!(media_write_valid(1, 1025, 1024));
        assert!(media_write_valid(500, 1, 0));

        let unknown = timeline::Progress::fixed_at(1, None, 0, 0).snapshot();
        assert!(media_write_before_deadline(unknown, 1, 0, None));
        let window = WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            Instant::now(),
            1,
            (0, 0, 0),
        );
        assert!(!media_write_before_deadline(unknown, 1, 0, Some(&window)));
    }

    #[tokio::test]
    async fn observe_active_media_uses_first_progress_write_time() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        // 进程首次正进度的单调秒、墙钟秒、最后有效进度墙钟秒、是否应清除等待。
        // 第 301 秒才观察，期间可能经历多次写入、墙钟回拨或休眠。
        let cases = [
            (299, 299, 299, true),
            (299, 299, 301, true),
            (299, 239, 241, true),
            (300, 300, 300, false),
            (300, 240, 240, false),
            (301, 241, 241, false),
            (301, 301, 301, false),
            (2, 301, 301, false),
        ];
        for (kind, code) in [
            (WaitKind::Network, "proxy_unavailable"),
            (WaitKind::Repair, "proxy_config"),
        ] {
            for (first, first_wall, last_wall, accepted) in cases {
                let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
                if let Some(mut child) = active.child.take() {
                    let _ = child.kill().await;
                }
                active.wait = Some(WaitWindow::open(kind, code, anchor, wall, (0, 0, 0)));
                active.set_waiting_phase();
                active.progress = timeline::Progress::fixed_at(
                    1000,
                    Some(anchor + Duration::from_secs(first)),
                    wall + 1000 * first_wall,
                    wall + 1000 * last_wall,
                );
                // 新段试启动与同段续录共用的判定。进度和字节增长缺一不可。
                let progress = active.progress.snapshot();
                assert!(!media_write_before_deadline(
                    progress,
                    0,
                    0,
                    active.wait.as_ref()
                ));
                assert_eq!(
                    media_write_before_deadline(progress, 4096, 0, active.wait.as_ref()),
                    accepted
                );
                let obs = observe_active_media(&mut active, &source, 4096, 0);
                assert_eq!(
                    (obs.wrote, obs.wait_cleared, obs.confirmed_now),
                    (accepted, accepted, accepted),
                    "{kind:?} first={first} wall={first_wall}"
                );
                assert_eq!(active.wait.is_none(), accepted);
                assert_eq!(active.process_media, accepted);
                assert_eq!(
                    active.recording.phase,
                    if accepted { "recording" } else { kind.phase() }
                );
                assert_eq!(
                    active.timeline.duration_ms(),
                    if accepted { 1000 } else { 0 }
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_media_never_clears_wait_even_after_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(child) = active.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        active.child = None;
        active.confirmed_media = false;
        active.recording.phase = "starting".into();
        active.progress = timeline::Progress::default();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            Instant::now(),
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        // 只有文件头增长：没有 FFmpeg 有效进度，不能确认开录，也不能解除等待。
        let obs = observe_active_media(&mut active, &source, 64 * 1024, 0);
        assert!(!obs.confirmed_now);
        assert!(!obs.wait_cleared);
        assert!(!active.process_media);
        assert!(!active.confirmed_media);
        assert!(active.wait.is_some());
        assert_eq!(active.recording.phase, "waiting_network");
        // 已过截止时间也只有无效媒体：窗口仍在，由超时收尾。
        let later = Instant::now() + Duration::from_secs(300);
        let obs = observe_active_media(&mut active, &source, 128 * 1024, 0);
        assert!(!obs.confirmed_now);
        assert!(!obs.wait_cleared);
        assert!(active
            .wait
            .as_ref()
            .is_some_and(|wait| wait.expired(later, wall + 300_000)));
    }

    #[tokio::test]
    async fn boundary_duplicate_does_not_count_as_write_or_clear_wait() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        active.platform = "huya".into();
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.progress = timeline::Progress::fixed_at(
            6_000,
            Some(anchor + Duration::from_secs(2)),
            wall + 2_000,
            wall + 6_000,
        );
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.inject_for_test(overlap::Decision::Duplicate, true);
        active.boundary = Some(tracker);
        // 纯重复整段：即便字节和进度都增长，也不能算有效写入、改时间轴或解除等待。
        let obs = observe_active_media(&mut active, &source, 8_192, 1);
        assert!(!obs.wrote);
        assert!(!obs.wait_cleared);
        assert!(!obs.confirmed_now);
        assert!(active.wait.is_some());
        assert!(!active.process_media);
        assert_eq!(active.timeline.duration_ms(), 0);
        assert!(active.recording.media_duration_ms.is_none());
        assert_eq!(active.duplicate_parts, vec![1]);
        assert!(active.cuts.is_empty());
        assert_eq!(active.recording.phase, "waiting_network");
    }

    #[tokio::test]
    async fn boundary_partial_counts_only_new_duration_and_registers_cut_once() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        active.platform = "huya".into();
        active.recording.media_duration_ms = Some(5_000);
        let wall = 1_700_000_000_000_i64;
        let now = Instant::now();
        active.first_part = 1;
        active.timeline.update(
            &source,
            wall - 5000,
            0,
            &timeline::Progress::fixed_at(5000, Some(now), wall - 5000, wall),
        );
        active.progress = timeline::Progress::fixed_at(10_000, Some(now), wall, wall + 10_000);
        let cut = overlap::Cut {
            old_part: 0,
            keep_video: 120,
            keep_audio: 150,
            new_part: 1,
            audio_shift_us: -49_000,
            overlap_ms: 4_000,
            video_offset_us: 20_000,
        };
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.inject_for_test(overlap::Decision::Partial(cut.clone()), false);
        active.boundary = Some(tracker);
        let obs = observe_active_media(&mut active, &source, 12_000, 1);
        assert!(obs.wrote && obs.confirmed_now);
        // 重叠 4 秒保留在旧时间位置，只把 10-4=6 秒新增计入，总时长 5+6=11 秒。
        assert_eq!(active.recording.media_duration_ms, Some(11_000));
        assert_eq!(active.cuts, vec![cut]);
        assert!(active.duplicate_parts.is_empty());
        // 再次观测（同一判定）不重复登记 Cut，时长按新增继续累计。
        let obs = observe_active_media(&mut active, &source, 20_000, 1);
        assert!(obs.wrote && !obs.confirmed_now);
        assert_eq!(active.cuts.len(), 1);
    }

    #[tokio::test]
    async fn boundary_unknown_falls_back_to_existing_deadline_determination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        active.platform = "huya".into();
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Repair,
            "proxy_config",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.progress = timeline::Progress::fixed_at(
            1_000,
            Some(anchor + Duration::from_secs(299)),
            wall + 299_000,
            wall + 299_000,
        );
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.inject_for_test(overlap::Decision::Unknown, false);
        active.boundary = Some(tracker);
        // 缺工具/不确定：保全退回现有“首次进度 + 增长”判定，299 秒恢复仍清除等待。
        let obs = observe_active_media(&mut active, &source, 4_096, 1);
        assert!(obs.wrote && obs.wait_cleared && obs.confirmed_now);
        assert!(active.wait.is_none());
        assert_eq!(active.recording.media_duration_ms, Some(1_000));
        assert!(active.cuts.is_empty());
        assert!(active.duplicate_parts.is_empty());
    }

    #[tokio::test]
    async fn boundary_event_sample_decides_deadline_without_poll_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 1), vec![1u8; 4096]).unwrap();
        let cut = overlap::Cut {
            old_part: 0,
            keep_video: 10,
            keep_audio: 10,
            new_part: 1,
            audio_shift_us: 0,
            overlap_ms: 4_000,
            video_offset_us: 0,
        };
        for (event_offset_ms, accepted) in [
            (299_000_i64, true),
            (300_000_i64, false),
            (301_000_i64, false),
        ] {
            let mut active = test_active("r-boundary-299", "s1", &source, dummy_child(), "标题");
            if let Some(mut child) = active.child.take() {
                let _ = child.kill().await;
            }
            active.platform = "huya".into();
            active.first_part = 1;
            active.waiting_trial = Some(1);
            let anchor = Instant::now();
            let wall = 1_700_000_000_000_i64;
            active.wait = Some(WaitWindow::open(
                WaitKind::Network,
                "proxy_unavailable",
                anchor,
                wall,
                (0, 0, 0),
            ));
            active.set_waiting_phase();
            active.timeline.update(
                &source,
                wall - 5000,
                0,
                &timeline::Progress::fixed_at(5000, Some(anchor), wall - 5000, wall),
            );
            active.recording.media_duration_ms = Some(5000);
            let event = timeline::ProgressSample {
                elapsed_ms: 4_500,
                wall_ms: wall + event_offset_ms,
                mono: anchor + Duration::from_millis(event_offset_ms as u64),
            };
            active.progress = timeline::Progress::from_samples(vec![event]);
            let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
            tracker.attach_progress(active.progress.clone());
            tracker.inject_for_test(overlap::Decision::Partial(cut.clone()), false);
            active.boundary = Some(tracker);
            // 轮询发生在 301 秒，但判定只用进度推进当刻保存的双时钟。
            let obs = observe_active_media(&mut active, &source, 8_192, 1);
            assert_eq!(active.waiting_trial, (!accepted).then_some(1));
            if accepted {
                assert!(obs.wrote && obs.wait_cleared && obs.confirmed_now);
                assert!(active.wait.is_none());
                assert_eq!(active.recording.media_duration_ms, Some(5_500));
                assert_eq!(active.cuts, vec![cut.clone()]);
            } else {
                assert!(!obs.wrote && !obs.wait_cleared && !obs.confirmed_now);
                assert!(active.wait.is_some());
                assert_eq!(active.recording.media_duration_ms, Some(5000));
                assert!(active.cuts.is_empty());
                assert_eq!(active.timeline.duration_ms(), 5000);
            }
        }
    }

    #[tokio::test]
    async fn update_flowing_keeps_offline_evidence_for_unknown_old_and_late_media() {
        let rec = Arc::new(test_recorder("flow-boundary"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        let insert = |rec: &Arc<Recorder>, active: Active| {
            rec.inner.lock().unwrap().insert("r1".into(), active);
        };
        let remove = |rec: &Arc<Recorder>| {
            let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
            if let Some(mut child) = active.child.take() {
                let _ = child.start_kill();
            }
        };
        // 字节增长先落盘，但边界尚未知：返回 Unknown 暂缓，绝不当作 Growing。
        std::fs::write(segment::part_name(&source, 1), vec![2u8; 64]).unwrap();
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        let progress = timeline::Progress::from_samples(vec![timeline::ProgressSample {
            elapsed_ms: 5_000,
            wall_ms: wall + 299_000,
            mono: anchor + Duration::from_millis(299_000),
        }]);
        active.first_part = 1;
        active.progress = progress.clone();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(progress.clone());
        active.boundary = Some(tracker);
        insert(&rec, active);
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        // 仅旧内容（Partial 尚未越过重叠区）：Unknown 暂缓，不算新增长。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            let tracker = active.boundary.as_mut().unwrap();
            tracker.inject_for_test(
                overlap::Decision::Partial(overlap::Cut {
                    old_part: 0,
                    keep_video: 10,
                    keep_audio: 10,
                    new_part: 1,
                    audio_shift_us: 0,
                    overlap_ms: 6_000,
                    video_offset_us: 0,
                }),
                false,
            );
            tracker.observe(
                progress.snapshot(),
                64,
                0,
                1,
                false,
                anchor + Duration::from_millis(299_000),
                wall + 299_000,
            );
        }
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        // 有新增但事件采样落在截止后：迟到内容也不能擦除证据或算 Growing。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.progress = timeline::Progress::from_samples(vec![timeline::ProgressSample {
                elapsed_ms: 7_000,
                wall_ms: wall + 300_000,
                mono: anchor + Duration::from_millis(300_000),
            }]);
            let tracker = active.boundary.as_mut().unwrap();
            tracker.attach_progress(active.progress.clone());
            tracker.inject_for_test(
                overlap::Decision::Partial(overlap::Cut {
                    old_part: 0,
                    keep_video: 10,
                    keep_audio: 10,
                    new_part: 1,
                    audio_shift_us: 0,
                    overlap_ms: 2_000,
                    video_offset_us: 0,
                }),
                false,
            );
            tracker.observe(
                active.progress.snapshot(),
                64,
                0,
                1,
                false,
                anchor + Duration::from_millis(300_000),
                wall + 300_000,
            );
            active.wait = Some(WaitWindow::open(
                WaitKind::Network,
                "proxy_unavailable",
                anchor,
                wall,
                (0, 0, 0),
            ));
        }
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Unknown);
        remove(&rec);

        // 已确认纯重复整段：返回 Stopped，允许结算下播。
        std::fs::write(segment::part_name(&source, 2), vec![3u8; 64]).unwrap();
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.first_part = 2;
        active.progress = progress.clone();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0, 1], 2);
        tracker.attach_progress(progress.clone());
        tracker.inject_for_test(overlap::Decision::Duplicate, true);
        tracker.observe(
            progress.snapshot(),
            64,
            0,
            2,
            true,
            anchor + Duration::from_millis(299_000),
            wall + 299_000,
        );
        assert_eq!(tracker.phase_code(), "duplicate_only");
        active.boundary = Some(tracker);
        insert(&rec, active);
        assert_eq!(rec.flowing_async("r1").await, FileGrowth::Stopped);
        remove(&rec);
    }

    #[tokio::test]
    async fn boundary_deadline_defer_is_bounded_by_monotonic_and_wall_grace() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r-grace", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.observe(
            timeline::ProgressSnapshot::default(),
            128,
            0,
            1,
            false,
            anchor,
            wall,
        );
        assert!(tracker.can_defer_deadline());
        active.boundary = Some(tracker);
        assert!(boundary_defer_allowed(
            &active,
            anchor + Duration::from_millis(311_999),
            wall + 311_999
        ));
        assert!(!boundary_defer_allowed(
            &active,
            anchor + Duration::from_millis(312_000),
            wall + 312_000
        ));
        // 墙钟回拨不能把已过宽限的等待重新算回允许范围。
        assert!(!boundary_defer_allowed(
            &active,
            anchor + Duration::from_millis(312_000),
            wall + 200_000
        ));
    }

    #[tokio::test]
    async fn settle_tail_before_stop_preserves_reason_wait_and_boundary_tail() {
        let rec = Arc::new(test_recorder("settle-tail"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 1), vec![4u8; 2048]).unwrap();
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        active.platform = "huya".into();
        active.first_part = 1;
        active.stop_reason = Some("stopped".into());
        active.wait = Some(WaitWindow::open(
            WaitKind::Repair,
            "proxy_config",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.timeline.update(
            &source,
            wall - 5000,
            0,
            &timeline::Progress::fixed_at(5000, Some(anchor), wall - 5000, wall),
        );
        active.recording.media_duration_ms = Some(5_000);
        let progress = timeline::Progress::from_samples(vec![timeline::ProgressSample {
            elapsed_ms: 10_000,
            wall_ms: wall + 10_000,
            mono: anchor + Duration::from_secs(10),
        }]);
        active.progress = progress.clone();
        let cut = overlap::Cut {
            old_part: 0,
            keep_video: 10,
            keep_audio: 10,
            new_part: 1,
            audio_shift_us: 0,
            overlap_ms: 4_000,
            video_offset_us: 0,
        };
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(progress);
        tracker.inject_for_test(overlap::Decision::Partial(cut.clone()), false);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);

        rec.settle_tail_before_stop(None, "r1").await;
        let inner = rec.inner.lock().unwrap();
        let active = inner.get("r1").unwrap();
        assert_eq!(active.stop_reason.as_deref(), Some("stopped"));
        assert!(active.wait.is_some(), "停止收尾不改写等待通知成员状态");
        assert_eq!(active.cuts, vec![cut]);
        assert_eq!(active.recording.media_duration_ms, Some(11_000));
        assert_eq!(active.boundary.as_ref().unwrap().phase_code(), "partial");
        drop(inner);
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(mut child) = active.child.take() {
            let _ = child.start_kill();
        }
    }

    #[tokio::test]
    async fn huya_process_diagnostic_is_sanitized_and_recorded_once() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.kill().await;
        }
        active.platform = "huya".into();
        active.recording.line = "华为云 2".into();
        active.recording.quality = "原画".into();
        active.first_part = 4;
        active.process_media = true;
        active.restarts = 2;
        active.process_budget = None;
        let wall = 1_700_000_000_000_i64;
        active.progress =
            timeline::Progress::fixed_at(12_000, Some(Instant::now()), wall, wall + 12_000);
        let status = std::process::ExitStatus::default();
        record_active_diagnostic(&mut active, Some(&status), None);
        assert_eq!(active.process_diagnostics.len(), 1);
        let diag = &active.process_diagnostics[0];
        assert_eq!(diag.platform, "huya");
        assert_eq!(diag.rebuild, "initial");
        assert_eq!(diag.egress, "none");
        assert_eq!(diag.seq, 1);
        assert_eq!(diag.media_seq, None);
        assert_eq!(diag.cdn, "HS2");
        assert_eq!(diag.effective_new_ms, 12_000);
        assert_eq!(diag.start_part, 4);
        assert_eq!(diag.restarts, 2);
        assert_eq!(diag.boundary, "none");
        assert_eq!(diag.boundary_ms, None);
        assert_eq!(diag.boundary_queue_ms, None);
        assert_eq!(diag.degrade_reason, None);
        assert_eq!(diag.outcome, "early_exit");
        // 重复收尾不重复记账。
        record_active_diagnostic(&mut active, Some(&status), Some("stopped"));
        assert_eq!(active.process_diagnostics.len(), 1);
        assert_eq!(active.process_diagnostics[0].outcome, "early_exit");

        // 所有注册平台都记录通用诊断字段。
        for platform in ["bilibili", "douyu", "huya", "douyin", "soop"] {
            active.diagnostic_recorded = false;
            active.process_diagnostics.clear();
            active.platform = platform.into();
            active.process_budget = None;
            record_active_diagnostic(&mut active, Some(&status), None);
            assert_eq!(
                active.process_diagnostics.len(),
                1,
                "{platform} 应记录进程诊断"
            );
            let diag = &active.process_diagnostics[0];
            assert_eq!(diag.platform, platform);
            assert_eq!(diag.rebuild, "initial");
            assert_eq!(diag.egress, "none");
            assert_eq!(diag.cdn, "HS2");
        }

        // 未知平台不记录，也不泄漏平台名。
        active.diagnostic_recorded = false;
        active.process_diagnostics.clear();
        active.platform = "kuaishou".into();
        record_active_diagnostic(&mut active, Some(&status), None);
        assert!(active.process_diagnostics.is_empty());

        // 启动/重建来源类别保持固定短码。
        for (budget, expected) in [
            (None, "initial"),
            (Some(RespawnBudget::Restart), "restart"),
            (Some(RespawnBudget::Resume), "resume"),
            (Some(RespawnBudget::Upgrade), "upgrade"),
        ] {
            active.diagnostic_recorded = false;
            active.process_diagnostics.clear();
            active.platform = "douyin".into();
            active.process_budget = budget;
            record_active_diagnostic(&mut active, Some(&status), None);
            assert_eq!(active.process_diagnostics.len(), 1);
            let diag = &active.process_diagnostics[0];
            assert_eq!(diag.platform, "douyin");
            assert_eq!(diag.rebuild, expected);
        }
        active.diagnostic_recorded = false;
        active.process_diagnostics.clear();
        active.platform = "douyu".into();
        active.process_budget = Some(RespawnBudget::Restart);
        record_active_diagnostic(&mut active, None, Some("stopped"));
        assert_eq!(active.process_diagnostics.len(), 1);
        let diag = &active.process_diagnostics[0];
        assert_eq!(diag.platform, "douyu");
        assert_eq!(diag.rebuild, "restart");
        assert_eq!(diag.outcome, "stopped");
        assert_eq!(diag.terminal_reason.as_deref(), Some("stopped"));
    }

    #[tokio::test]
    async fn respawn_compat_rejects_unknown_codec_and_format_change() {
        let candidate = |format: StreamFormat, codec: Option<Codec>| StreamCandidate {
            id: "c".into(),
            name: "原画".into(),
            weight: 1.0,
            format,
            codec,
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("http://127.0.0.1:9/unused".into()),
            headers: Default::default(),
            attrs: Default::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        assert!(
            respawn_media_compatible(
                Some(Codec::H264),
                StreamFormat::Flv,
                &candidate(StreamFormat::Flv, Some(Codec::H264)),
                &path
            )
            .await
        );
        assert!(
            !respawn_media_compatible(
                Some(Codec::H264),
                StreamFormat::Flv,
                &candidate(StreamFormat::Flv, Some(Codec::H265)),
                &path
            )
            .await
        );
        assert!(
            !respawn_media_compatible(
                Some(Codec::H264),
                StreamFormat::Flv,
                &candidate(StreamFormat::Hls, Some(Codec::H264)),
                &path
            )
            .await
        );
        // 任一侧编码未知且无法从已有分片确认：保守换段，保护旧文件。
        assert!(
            !respawn_media_compatible(
                Some(Codec::H264),
                StreamFormat::Flv,
                &candidate(StreamFormat::Flv, None),
                &path
            )
            .await
        );
        assert!(
            !respawn_media_compatible(
                Some(Codec::Unknown),
                StreamFormat::Flv,
                &candidate(StreamFormat::Flv, Some(Codec::H264)),
                &path
            )
            .await
        );
    }

    #[test]
    fn douyin_scene_verdict_only_compares_reliable_start_time_sources() {
        use crate::platform::douyin::{
            START_SOURCE_CREATE, START_SOURCE_FIELD, START_SOURCE_START,
        };
        let fresh = |started_at: Option<i64>, source: Option<&str>| {
            let mut info = test_probe_room(true, started_at);
            if let Some(source) = source {
                info.extra = serde_json::json!({ START_SOURCE_FIELD: source });
            }
            info
        };
        // 双方都是可靠 start_time 才比较开播时间；秒/毫秒先对齐。
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &fresh(Some(1_700_000_000_000), Some(START_SOURCE_START))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &fresh(Some(1_700_000_120), Some(START_SOURCE_START))
            ),
            SceneVerdict::NewScene
        );
        // create_time 或任一来源不可比：按缺失处理，不判新场。
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_699_000_000),
                Some(START_SOURCE_CREATE),
                &fresh(Some(1_700_000_000), Some(START_SOURCE_START))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &fresh(Some(1_699_000_000), Some(START_SOURCE_CREATE))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &fresh(Some(1_699_000_000), None)
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_699_000_000),
                None,
                &fresh(Some(1_700_000_000), Some(START_SOURCE_START))
            ),
            SceneVerdict::Same
        );
        // 零/负时间不可用。
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(0),
                Some(START_SOURCE_START),
                &fresh(Some(1_700_000_000), Some(START_SOURCE_START))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &fresh(Some(-10), Some(START_SOURCE_START))
            ),
            SceneVerdict::Same
        );
        // 非抖音保留原行为：来源标记不影响数值比较。
        assert_eq!(
            scene_verdict(
                "bilibili",
                Some(1_700_000_000),
                Some(START_SOURCE_CREATE),
                &fresh(Some(1_700_000_120), None)
            ),
            SceneVerdict::NewScene
        );
        assert_eq!(
            scene_verdict(
                "douyin",
                Some(1_700_000_000),
                Some(START_SOURCE_START),
                &test_probe_room(false, None)
            ),
            SceneVerdict::Offline
        );
    }
    fn huya_test_active(
        platform: &str,
        manual_line: Option<&str>,
        line: &str,
        egress: u64,
    ) -> Active {
        let mut active = test_active(
            "r1",
            "s1",
            Path::new("/tmp/omni-huya-retry.flv"),
            dummy_child(),
            "标题",
        );
        active.platform = platform.to_string();
        active.line = manual_line.map(str::to_string);
        active.recording.line = line.to_string();
        active.retry = huya_retry::SessionRetry::new(egress);
        active
    }

    pub(super) async fn stop_test_active(active: &mut Active) {
        if let Some(mut child) = active.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    #[test]
    fn huya_six_long_rounds_continue_after_real_stability_reset() {
        let mut retry = huya_retry::SessionRetry::new(11);
        let mut rolling = huya_retry::RollingRestarts::default();
        let mut restarts = 0u32;
        let mut eof_retries = 0u32;
        let mut now = 0i64;
        let rounds = [80i64, 85, 90, 95, 100, 82];
        let mut line = "华为云";
        let mut seen = Vec::new();
        for seconds in rounds {
            seen.push(line.to_string());
            // 一次连接 80-100 秒：真实时间内跨时段多次新增，满 60 秒时一起重置两项计数。
            let started = now;
            for offset in (1..seconds).step_by(10) {
                if retry.note_new_growth(started + offset * 1000, line) {
                    restarts = 0;
                    eof_retries = 0;
                }
            }
            now = started + seconds * 1000;
            assert!(is_normal_eof(true, false, false));
            // 60 秒稳定已重置预算，不会撞到正常 EOF 两次或普通续录三次保护。
            assert!(restarts == 0 && eof_retries == 0);
            assert!(eof_retries < MAX_EOF_RETRIES);
            assert!(restarts < MAX_RESTARTS);
            // 复核同场 → 记一次普通重建：延迟回到 3 秒，线路短期降权让下一次自动换线。
            retry.note_test_exit(line, false, now);
            let delay = respawn_backoff(&RespawnSpec::restart(true, true), restarts).unwrap();
            assert_eq!(delay, Duration::from_secs(3));
            assert!(retry.test_combo_demoted(11, line, now + 1));
            assert!(rolling.can_restart("r1", now));
            rolling.record_restart("r1", Some(100), now);
            restarts += 1;
            eof_retries += 1;
            now += delay.as_millis() as i64;
            // 下一轮自动选线避开刚出问题的线路，优先另一条 CDN。
            line = if line == "华为云" {
                "腾讯云"
            } else {
                "华为云"
            };
            retry.begin_connection(11);
        }
        assert_eq!(seen.len(), 6);
        assert_eq!(seen[0], "华为云");
        assert_eq!(seen[1], "腾讯云");
        assert_eq!(seen[5], "腾讯云");
        // 连续 6 轮远超原三次续录上限，仍全部继续；滚动记录累计 6 次且未被稳定清空。
        assert_eq!(rolling.rolling_restarts("r1", now), 6);
        assert!(rolling.rolling_restarts("r1", now) <= huya_retry::ROLLING_MAX_RESTARTS);
    }

    #[test]
    fn huya_short_streams_and_duplicates_use_their_own_limits_and_backoff() {
        // 连续秒退/纯重复走普通续录 3 次保护，EOF 复核计数不被消耗，延迟 3/6/12 秒。
        let mut retry = huya_retry::SessionRetry::new(3);
        let mut rolling = huya_retry::RollingRestarts::default();
        let mut restarts = 0u32;
        let eof_retries = 0u32;
        let mut delays = Vec::new();
        let mut now = 0i64;
        for round in 0..4 {
            let duplicate = round % 2 == 1;
            assert!(!is_normal_eof(true, !duplicate, duplicate));
            retry.note_test_exit("线路A", false, now);
            let delay = respawn_backoff(&RespawnSpec::restart(true, true), restarts).unwrap();
            delays.push(delay);
            if restarts >= MAX_RESTARTS {
                break;
            }
            assert!(rolling.can_restart("r1", now));
            rolling.record_restart("r1", Some(100), now);
            restarts += 1;
            now += delay.as_millis() as i64 + 500;
            retry.begin_connection(3);
        }
        assert_eq!(restarts, MAX_RESTARTS);
        assert_eq!(eof_retries, 0);
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(3),
                Duration::from_secs(6),
                Duration::from_secs(12),
                Duration::from_secs(12)
            ]
        );

        // 短流有新增但单连接未满 60 秒：不重置，正常 EOF 两次后收尾；延迟 3/6 秒。
        let mut short = huya_retry::SessionRetry::new(4);
        let mut short_rolling = huya_retry::RollingRestarts::default();
        let mut short_restarts = 0u32;
        let mut short_eof = 0u32;
        let mut short_delays = Vec::new();
        let mut base = 0i64;
        for _ in 0..3 {
            // 两次真实新增只跨 39 秒，不足以稳定。
            assert!(!short.note_new_growth(base + 1_000, "线路B"));
            assert!(!short.note_new_growth(base + 40_000, "线路B"));
            if short_eof >= MAX_EOF_RETRIES {
                break;
            }
            short.note_test_exit("线路B", false, base + 50_000);
            let delay = respawn_backoff(&RespawnSpec::restart(true, true), short_restarts).unwrap();
            short_delays.push(delay);
            short_restarts += 1;
            short_eof += 1;
            assert!(short_rolling.can_restart("r2", base + 50_000));
            short_rolling.record_restart("r2", Some(100), base + 50_000);
            base += 50_000 + delay.as_millis() as i64;
            short.begin_connection(4);
        }
        assert_eq!(short_eof, MAX_EOF_RETRIES);
        assert_eq!(short_restarts, MAX_EOF_RETRIES);
        assert_eq!(
            short_delays,
            vec![Duration::from_secs(3), Duration::from_secs(6)]
        );
    }

    #[tokio::test]
    async fn huya_stability_reset_ignores_uptime_duplicates_and_keeps_other_platforms() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 0), vec![5u8; 128]).unwrap();

        let make_active = |restarts: u32, eof: u32, started_ago: Duration| {
            let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
            active.platform = "huya".into();
            active.restarts = restarts;
            active.eof_retries = eof;
            active.retry = huya_retry::SessionRetry::new(7);
            active.started = Instant::now() - started_ago;
            active.last_bytes = 0;
            active.flow_bytes = 0;
            active.media_baseline_bytes = 0;
            active.last_growth = Instant::now();
            active.confirmed_media = true;
            active.progress = timeline::Progress::fixed_at(1000, None, 0, 0);
            active
        };

        // 四平台共用：真实新增跨 60 秒且多个时段增长后一起清零，并解除线路降权；滚动记录保留。
        let mut rec = test_recorder("huya-stable");
        rec.clock_anchor = Instant::now() - Duration::from_secs(61);
        let rec = Arc::new(rec);
        let mut active = make_active(2, 1, Duration::from_secs(31 * 60));
        active.progress = timeline::Progress::fixed_at(61_000, None, 0, 0);
        active.retry.note_test_exit("线路1", false, 0);
        rec.record_restart("r1", active.live_started_at, 0);
        assert!(!active.retry.note_new_growth(0, "线路1"));
        assert!(!active.retry.note_new_growth(30_000, "线路1"));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let mut guard = rec.inner.lock().unwrap();
            let active = guard.get_mut("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(active.restarts, 0, "60 秒多次真实新增后重置续录次数");
            assert_eq!(active.eof_retries, 0, "与续录次数一起重置 EOF 复核次数");
            assert!(!active.retry.test_combo_demoted(7, "线路1", now));
            assert_eq!(
                rec.rolling_restart_count("r1", now),
                1,
                "稳定不清空滚动记录"
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 虎牙：即使进程存活 31 分钟，只有一次新增（没有跨时段多次增长）也不重置。
        let rec = Arc::new(test_recorder("huya-uptime"));
        let active = make_active(2, 1, Duration::from_secs(31 * 60));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2);
            assert_eq!(active.eof_retries, 1);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 虎牙：没有新字节增长（进程仍活着）时，即使之前已有一次增长也不重置。
        let rec = Arc::new(test_recorder("huya-nogrow"));
        let mut active = make_active(2, 1, Duration::from_secs(31 * 60));
        active.last_bytes = 128;
        assert!(!active.retry.note_new_growth(0, "线路1"));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2);
            assert_eq!(active.eof_retries, 1);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 虎牙：文件字节增长但 FFmpeg 没有有效进度（重复/无效字节）不能算真实新增。
        let rec = Arc::new(test_recorder("huya-duplicate"));
        let mut active = make_active(2, 1, Duration::from_secs(31 * 60));
        active.progress = timeline::Progress::default();
        assert!(!active.retry.note_new_growth(0, "线路1"));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2);
            assert_eq!(active.eof_retries, 1);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 四平台统一 60 秒判定：单次增长、满 30 分钟存活或未满 60 秒都不再触发旧 30 分钟重置。
        let rec = Arc::new(test_recorder("bili-30min"));
        let mut active = make_active(2, 1, Duration::from_secs(31 * 60));
        active.platform = "bilibili".into();
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2);
            assert_eq!(active.eof_retries, 1);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 其他平台也按共用多重增长门槛；单次观测不重置。
        let rec = Arc::new(test_recorder("bili-short"));
        let active = make_active(2, 1, Duration::from_secs(1));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2);
            assert_eq!(active.eof_retries, 1);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }

    #[tokio::test]
    async fn huya_install_preserves_counts_for_wait_and_upgrade_and_records_rolling() {
        let rec = test_recorder("huya-install");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = huya_test_active("huya", None, "线路A", 7);
        stop_test_active(&mut active).await;
        active.restarts = 2;
        active.eof_retries = 1;
        active.retry.note_test_exit("线路A", false, 0);
        let req = |count_restart: bool, count_upgrade: bool, restarts: u32, egress_key: u64| {
            RespawnSpawn {
                cdn: None,
                path: &source,
                url: "http://127.0.0.1:9/unreachable",
                headers: &[],
                start_number: 1,
                segment_secs: 60,
                candidate_name: "原画",
                group_name: "线路A",
                actual_qn: 10_000,
                count_restart,
                count_upgrade,
                notice_kind: if count_upgrade {
                    "quality_upgraded"
                } else {
                    "quality_fallback"
                },
                restarts,
                requested_qn: 10_000,
                media_input: None,
                check_boundary: false,
                old_parts: &[],
                egress_key,
            }
        };
        let live = active.live_started_at;
        let now = Instant::now();
        // 普通重建在安装新进程前就占用一次 Recorder 级滚动名额（不兼容新文件的试开同走此扣减）。
        assert!(rec.try_record_restart("r1", live, rec.mono_now_ms()));
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &req(true, false, 2, 7),
            0,
            now,
        );
        let now_ms = rec.mono_now_ms();
        assert_eq!(active.restarts, 3);
        assert_eq!(active.eof_retries, 1, "普通重建不清空 EOF 复核计数");
        assert_eq!(
            rec.rolling_restart_count("r1", now_ms),
            1,
            "安装新进程不重复扣减滚动名额"
        );
        assert!(active.retry.test_combo_demoted(7, "线路A", now_ms));
        // 新连接重置稳定计时：需跨多个时段的真实增长才稳定。
        assert!(!active.retry.note_new_growth(now_ms + 1_000, "线路A"));
        assert!(!active.retry.note_new_growth(now_ms + 60_001, "线路A"));
        assert!(active.retry.note_new_growth(now_ms + 90_001, "线路A"));
        stop_test_active(&mut active).await;

        // 主动升级：不占滚动名额，不清空 restarts/eof/连续失败/线路记忆与滚动记录。
        active.restarts = 2;
        active.eof_retries = 1;
        let base = rec.mono_now_ms();
        active.retry.note_test_exit("线路A", false, base);
        assert!(!active.retry.note_new_growth(base, "线路A"));
        active.upgrading = true;
        rec.upgrading_rooms.lock().unwrap().insert("r1".to_string());
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &req(false, true, 2, 7),
            0,
            Instant::now(),
        );
        let after_upgrade = rec.mono_now_ms();
        assert_eq!(active.restarts, 2, "升级不改变普通续录次数");
        assert_eq!(active.eof_retries, 1);
        assert_eq!(active.upgrades, 1);
        assert!(!active.upgrading);
        assert_eq!(
            rec.rolling_restart_count("r1", after_upgrade),
            1,
            "升级不占滚动名额"
        );
        assert!(active.retry.test_combo_demoted(7, "线路A", after_upgrade));
        assert!(
            !active.retry.note_new_growth(base + 1_000, "线路A"),
            "升级重建后新连接需重新累计稳定写入"
        );
        assert!(!active.retry.note_new_growth(base + 60_001, "线路A"));
        assert!(active.retry.note_new_growth(base + 90_001, "线路A"));
        stop_test_active(&mut active).await;

        // 等待试连（resume）：不占滚动名额、不清空计数，但换出口会清理旧线路降权。
        active.restarts = 2;
        active.eof_retries = 1;
        let base = rec.mono_now_ms();
        active.retry.note_test_exit("线路A", false, base);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &req(false, false, 2, 8),
            0,
            Instant::now(),
        );
        let after_resume = rec.mono_now_ms();
        assert_eq!(active.restarts, 2, "等待试连不改变普通续录次数");
        assert_eq!(active.eof_retries, 1);
        assert_eq!(
            rec.rolling_restart_count("r1", after_resume),
            1,
            "等待试连不占滚动名额"
        );
        assert_eq!(active.retry.lines().egress(), 8);
        assert!(!active.retry.test_combo_demoted(8, "线路A", after_resume));
        assert!(!active.retry.test_combo_demoted(7, "线路A", after_resume));
        stop_test_active(&mut active).await;
    }

    pub(super) fn respawn_req<'a>(
        path: &'a Path,
        actual_qn: u32,
        candidate_name: &'a str,
        group_name: &'a str,
        count_upgrade: bool,
        requested_qn: u32,
    ) -> RespawnSpawn<'a> {
        RespawnSpawn {
            cdn: None,
            path,
            url: "http://127.0.0.1:9/unreachable",
            headers: &[],
            start_number: 1,
            segment_secs: 60,
            candidate_name,
            group_name,
            actual_qn,
            count_restart: false,
            count_upgrade,
            notice_kind: if count_upgrade {
                "quality_upgraded"
            } else {
                "quality_fallback"
            },
            restarts: 0,
            requested_qn,
            media_input: None,
            check_boundary: false,
            old_parts: &[],
            egress_key: 0,
        }
    }

    #[tokio::test]
    async fn compatible_respawn_commits_quality_line_history_only_after_valid_media_once() {
        let rec = Arc::new(test_recorder("respawn-deferred-commit"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_recovery_session(&rec.db, &source);
        let initial_history = vec![QualitySegment {
            at: 10,
            qn: 250,
            quality: "高清".into(),
            line: "线路1".into(),
        }];
        rec.db
            .update_session_quality("s1", "高清", "线路1", &initial_history)
            .unwrap();
        let part = segment::part_name(&source, 0);
        std::fs::write(&part, vec![1u8; 128]).unwrap();
        let baseline = segment::parts_total(&source);
        assert_eq!(baseline, 128);

        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        stop_test_active(&mut active).await;
        active.qn = 250;
        active.recording.quality = "高清".into();
        active.recording.line = "线路1".into();
        active.quality_history = initial_history.clone();
        active.notify_live = true;
        active.confirmed_media = true;
        let req = respawn_req(&source, 10_000, "原画", "线路2", true, 10_000);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &req,
            baseline,
            Instant::now(),
        );
        assert_eq!(active.qn, 250, "有效写入前不改当前画质");
        assert_eq!(active.recording.quality, "高清");
        assert_eq!(active.recording.line, "线路1", "有效写入前不改当前线路");
        assert_eq!(
            active.quality_history, initial_history,
            "有效写入前不追加历史"
        );
        assert!(active.pending_respawn.is_some());
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("高清"));
        assert_eq!(row.line.as_deref(), Some("线路1"));
        assert_eq!(row.quality_history, initial_history);

        rec.inner.lock().unwrap().insert("r1".into(), active);
        // 只有旧字节、没有 FFmpeg 有效进度：不提交。
        assert!(!rec.stalled(None, "r1").await);
        // 有进度但分片没有增长：仍不算有效新增。
        rec.inner.lock().unwrap().get_mut("r1").unwrap().progress =
            timeline::Progress::fixed_at(1_000, None, 0, 0);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.qn, 250);
            assert_eq!(active.recording.quality, "高清");
            assert_eq!(active.recording.line, "线路1");
            assert_eq!(active.quality_history, initial_history);
            assert!(active.pending_respawn.is_some());
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("高清"));
        assert_eq!(row.line.as_deref(), Some("线路1"));
        assert_eq!(row.quality_history, initial_history);

        // 真正有效新增后一次性提交画质、线路、历史与数据库。
        std::fs::write(&part, vec![2u8; 256]).unwrap();
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.qn, 10_000);
            assert_eq!(active.recording.quality, "原画");
            assert_eq!(active.recording.line, "线路2");
            assert_eq!(active.quality_history.len(), 2);
            let latest = active.quality_history.last().unwrap();
            assert_eq!(latest.qn, 10_000);
            assert_eq!(latest.quality, "原画");
            assert_eq!(latest.line, "线路2");
            assert!(active.pending_respawn.is_none());
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("原画"));
        assert_eq!(row.line.as_deref(), Some("线路2"));
        assert_eq!(row.quality_history.len(), 2);
        assert_eq!(row.quality_history[1].qn, 10_000);

        // 后续轮询不得重复追加历史或重复提交。
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            assert_eq!(inner.get("r1").unwrap().quality_history.len(), 2);
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality_history.len(), 2);
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn respawn_waits_for_boundary_acceptance_and_before_deadline_media() {
        let rec = Arc::new(test_recorder("respawn-boundary-wait"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let initial_history = vec![QualitySegment {
            at: 10,
            qn: 250,
            quality: "高清".into(),
            line: "线路1".into(),
        }];

        // 虎牙延迟判重：整段纯重复即使进度和字节都增长也不能提交待确认变化。
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        stop_test_active(&mut active).await;
        active.platform = "huya".into();
        active.qn = 250;
        active.recording.quality = "高清".into();
        active.recording.line = "线路1".into();
        active.quality_history = initial_history.clone();
        active.confirmed_media = true;
        let progress = timeline::Progress::fixed_at(
            6_000,
            Some(anchor + Duration::from_secs(2)),
            wall + 2_000,
            wall + 6_000,
        );
        let req = RespawnSpawn {
            cdn: None,
            check_boundary: true,
            old_parts: &[0],
            ..respawn_req(&source, 10_000, "原画", "线路2", false, 10_000)
        };
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            progress,
            &req,
            128,
            Instant::now(),
        );
        active
            .boundary
            .as_mut()
            .unwrap()
            .inject_for_test(overlap::Decision::Duplicate, true);
        let obs = observe_active_media(&mut active, &source, 8_192, 1);
        assert!(!obs.wrote);
        assert!(obs.respawn_commit.is_none());
        assert_eq!(active.qn, 250);
        assert_eq!(active.recording.quality, "高清");
        assert_eq!(active.recording.line, "线路1");
        assert_eq!(active.quality_history, initial_history);
        assert!(active.pending_respawn.is_some());
        stop_test_active(&mut active).await;

        // 等待截止：截止后的首次有效写入不能提交，也不能解除等待；299 秒写入提交一次。
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        stop_test_active(&mut active).await;
        active.qn = 250;
        active.recording.quality = "高清".into();
        active.recording.line = "线路1".into();
        active.quality_history = initial_history.clone();
        active.confirmed_media = true;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        let late = timeline::Progress::fixed_at(
            1_000,
            Some(anchor + Duration::from_secs(300)),
            wall + 300_000,
            wall + 300_000,
        );
        let req = respawn_req(&source, 10_000, "原画", "线路2", true, 10_000);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            late,
            &req,
            128,
            Instant::now(),
        );
        let obs = observe_active_media(&mut active, &source, 4_096, 1);
        assert!(!obs.wrote && !obs.wait_cleared);
        assert!(obs.respawn_commit.is_none());
        assert_eq!(active.qn, 250);
        assert_eq!(active.recording.quality, "高清");
        assert_eq!(active.recording.line, "线路1");
        assert_eq!(active.quality_history, initial_history);
        assert!(active.pending_respawn.is_some());
        assert!(active.wait.is_some());

        active.progress = timeline::Progress::fixed_at(
            1_000,
            Some(anchor + Duration::from_secs(299)),
            wall + 299_000,
            wall + 299_000,
        );
        let obs = observe_active_media(&mut active, &source, 4_096, 1);
        assert!(obs.wrote && obs.wait_cleared && obs.confirmed_now);
        let commit = obs.respawn_commit.expect("截止前有效新增应提交");
        assert!(commit.quality_changed);
        assert_eq!(commit.notice_kind, "quality_upgraded");
        assert_eq!(active.qn, 10_000);
        assert_eq!(active.recording.quality, "原画");
        assert_eq!(active.recording.line, "线路2");
        assert_eq!(active.quality_history.len(), 2);
        assert!(active.wait.is_none());
        assert!(active.pending_respawn.is_none());
        stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn respawn_fallback_and_no_first_frame_retry_or_stop_leave_original_metadata() {
        let rec = Arc::new(test_recorder("respawn-fallback-retry-stop"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_recovery_session(&rec.db, &source);
        let initial_history = vec![QualitySegment {
            at: 10,
            qn: 250,
            quality: "高清".into(),
            line: "线路1".into(),
        }];
        rec.db
            .update_session_quality("s1", "高清", "线路1", &initial_history)
            .unwrap();
        let part = segment::part_name(&source, 0);
        std::fs::write(&part, vec![1u8; 128]).unwrap();
        let baseline = segment::parts_total(&source);

        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        stop_test_active(&mut active).await;
        active.qn = 250;
        active.recording.quality = "高清".into();
        active.recording.line = "线路1".into();
        active.quality_history = initial_history.clone();
        active.notify_live = true;
        active.confirmed_media = true;

        // 先发起升级，再在无首帧时退回原档：退回后不应保留或提交升级候选。
        let upgrade = respawn_req(&source, 10_000, "原画", "线路2", true, 10_000);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &upgrade,
            baseline,
            Instant::now(),
        );
        assert!(active.pending_respawn.is_some());
        stop_test_active(&mut active).await;
        let fallback = respawn_req(&source, 250, "高清", "线路1", true, 250);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &fallback,
            baseline,
            Instant::now(),
        );
        assert!(active.pending_respawn.is_none(), "退回原档应清掉未提交升级");
        assert_eq!(active.qn, 250);
        assert_eq!(active.recording.quality, "高清");
        assert_eq!(active.recording.line, "线路1");
        assert_eq!(active.quality_history, initial_history);

        stop_test_active(&mut active).await;
        // 再次换档后在无首帧时失败退出：不提交、不污染历史。
        let retry = respawn_req(&source, 10_000, "原画", "线路2", true, 10_000);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            timeline::Progress::default(),
            &retry,
            baseline,
            Instant::now(),
        );
        stop_test_active(&mut active).await;
        rec.inner.lock().unwrap().insert("r1".into(), active);
        let (failure, wait_cleared) = rec
            .observe_process_end(None, "r1", std::process::ExitStatus::default(), None)
            .await;
        assert!(failure.is_none());
        assert!(!wait_cleared);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.qn, 250);
            assert_eq!(active.recording.quality, "高清");
            assert_eq!(active.recording.line, "线路1");
            assert_eq!(active.quality_history, initial_history);
            assert!(active.pending_respawn.is_some());
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("高清"));
        assert_eq!(row.line.as_deref(), Some("线路1"));
        assert_eq!(row.quality_history, initial_history);

        // 没首帧的失败重试换到新候选，只替换待确认项，不累积历史。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            let retry2 = respawn_req(&source, 400, "超清", "线路3", true, 400);
            rec.install_respawn_child(
                active,
                dummy_child(),
                Arc::new(Mutex::new(VecDeque::new())),
                timeline::Progress::default(),
                &retry2,
                baseline,
                Instant::now(),
            );
            assert_eq!(active.qn, 250);
            assert_eq!(active.recording.quality, "高清");
            assert_eq!(active.recording.line, "线路1");
            assert_eq!(active.quality_history, initial_history);
            let pending = active.pending_respawn.as_ref().unwrap();
            assert_eq!(pending.candidate_name, "超清");
            assert_eq!(pending.group_name, "线路3");
            active.stop_reason = Some("stopped".into());
        }
        // 没首帧时手动停止：清理/收尾也不提交。
        rec.settle_tail_before_stop(None, "r1").await;
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.qn, 250);
            assert_eq!(active.recording.quality, "高清");
            assert_eq!(active.recording.line, "线路1");
            assert_eq!(active.quality_history, initial_history);
            assert!(active.pending_respawn.is_some());
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("高清"));
        assert_eq!(row.line.as_deref(), Some("线路1"));
        assert_eq!(row.quality_history, initial_history);

        // 真正写出有效新增后再手停：只按有效写入提交一次。
        std::fs::write(&part, vec![2u8; 256]).unwrap();
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.progress = timeline::Progress::fixed_at(2_000, None, 0, 0);
        }
        rec.settle_tail_before_stop(None, "r1").await;
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.qn, 400);
            assert_eq!(active.recording.quality, "超清");
            assert_eq!(active.recording.line, "线路3");
            assert_eq!(active.quality_history.len(), 2);
            assert_eq!(active.quality_history.last().unwrap().qn, 400);
            assert!(active.pending_respawn.is_none());
        }
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.quality.as_deref(), Some("超清"));
        assert_eq!(row.line.as_deref(), Some("线路3"));
        assert_eq!(row.quality_history.len(), 2);
        rec.settle_tail_before_stop(None, "r1").await;
        assert_eq!(
            rec.db
                .get_session("s1")
                .unwrap()
                .unwrap()
                .quality_history
                .len(),
            2
        );
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }

    fn huya_select_candidate(
        name: &str,
        qn: u32,
        codec: Codec,
        format: StreamFormat,
        bitrate: u32,
    ) -> StreamCandidate {
        StreamCandidate {
            id: format!("{name}-{qn}-{codec:?}-{format:?}"),
            name: format!("{qn} · {name}"),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(bitrate),
            url: Some(format!("http://127.0.0.1:9/{name}/{qn}")),
            headers: Default::default(),
            attrs: [("qn".to_string(), qn.to_string())].into_iter().collect(),
        }
    }

    fn huya_select_groups() -> Vec<StreamGroup> {
        use crate::platform::{Codec, StreamFormat};
        vec![
            StreamGroup {
                name: "华为云A".into(),
                priority: 0,
                candidates: vec![huya_select_candidate(
                    "A",
                    250,
                    Codec::H264,
                    StreamFormat::Flv,
                    5_000,
                )],
            },
            StreamGroup {
                name: "腾讯云B".into(),
                priority: 1,
                candidates: vec![huya_select_candidate(
                    "B",
                    250,
                    Codec::H264,
                    StreamFormat::Flv,
                    3_000,
                )],
            },
            StreamGroup {
                name: "阿里云C".into(),
                priority: 2,
                candidates: vec![huya_select_candidate(
                    "C",
                    10_000,
                    Codec::H264,
                    StreamFormat::Flv,
                    2_000,
                )],
            },
        ]
    }

    #[test]
    fn huya_selection_prefers_same_profile_other_compliant_and_manual_recovers() {
        use crate::platform::{Codec, StreamFormat};
        let groups = huya_select_groups();
        let prefs = StreamPrefs {
            qn: 10_000,
            codec: Some(Codec::H264),
            format: Some(StreamFormat::Flv),
        };
        let profile = StreamProfile {
            qn: 250,
            codec: Some(Codec::H264),
            format: StreamFormat::Flv,
        };
        let qualities = vec![10_000, 250]
            .into_iter()
            .map(|qn| omnirec_ipc::QualityInfo {
                qn,
                label: qn.to_string(),
                hint: None,
                available: true,
                codec: Some("h264".into()),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let pick = |retry: &huya_retry::SessionRetry, now_ms, egress, qn, manual, count| {
            let selection = LineSelection {
                lines: retry.lines().clone(),
                profile,
                now_ms,
            };
            selection::choose(
                "huya",
                &groups[..count],
                &qualities,
                manual,
                StreamPrefs { qn, ..prefs },
                Some((&selection, egress)),
            )
            .unwrap()
            .1
            .name
            .clone()
        };
        let mut retry = huya_retry::SessionRetry::new(5);
        let a = "华为云A";
        let b = "腾讯云B";
        assert_eq!(pick(&retry, 0, 5, 10_000, None, 3), "阿里云C");
        retry.note_test_exit(a, true, 1_000);
        assert_eq!(pick(&retry, 1_001, 5, 250, Some(a), 3), a);
        retry.note_test_exit(a, true, 2_000);
        assert_eq!(pick(&retry, 2_001, 5, 250, Some(a), 3), b);
        assert_eq!(pick(&retry, 2_001, 5, 250, None, 1), a);
        assert_eq!(pick(&retry, 2_001, 6, 250, Some(a), 3), a);
        assert_eq!(
            pick(
                &retry,
                2_000 + huya_retry::LINE_DEMOTE_MS,
                5,
                250,
                Some(a),
                3
            ),
            a
        );
        assert!(!retry.note_new_growth(4_000, b));
        assert!(!retry.note_new_growth(34_000, b));
        assert!(retry.note_new_growth(64_000, b));
        assert_eq!(pick(&retry, 64_000, 5, 250, Some(a), 3), a);
    }

    #[test]
    fn soop_failed_media_still_probes_after_zero_exit_and_exhausted_eof_budget() {
        for code in [
            "media_upstream",
            "media_network",
            "media_transfer_timeout",
            "media_busy",
        ] {
            let success = media_exit_succeeded("soop", true, Some(code));
            assert!(!is_normal_eof(success, false, false));
            assert!(should_probe_platform(None, success, false, MAX_EOF_RETRIES));
            assert!(!should_probe_platform(Some("stopped"), success, false, 0));
        }
        assert!(media_exit_succeeded("soop", true, None));
        assert!(!media_exit_succeeded("soop", false, None));
        assert!(media_exit_succeeded("huya", true, Some("media_upstream")));
    }

    #[test]
    fn only_successful_non_early_new_content_counts_as_normal_eof() {
        for success in [false, true] {
            for early in [false, true] {
                for duplicate in [false, true] {
                    assert_eq!(
                        is_normal_eof(success, early, duplicate),
                        (success, early, duplicate) == (true, false, false)
                    );
                }
            }
        }
    }

    #[test]
    fn respawn_backoff_uses_restarts_for_all_platforms_and_skips_wait_upgrade() {
        let restart = RespawnSpec::restart(true, true);
        assert_eq!(respawn_backoff(&restart, 0), Some(Duration::from_secs(3)));
        assert_eq!(respawn_backoff(&restart, 1), Some(Duration::from_secs(6)));
        assert_eq!(respawn_backoff(&restart, 2), Some(Duration::from_secs(12)));
        assert_eq!(respawn_backoff(&restart, 3), Some(Duration::from_secs(12)));
        // 等待试连与主动升级都不等待，复用统一 skip_delay 语义。
        let resume = RespawnSpec::resume(true);
        assert_eq!(respawn_backoff(&resume, 2), None);
    }

    #[tokio::test]
    async fn unconfirmed_huya_trial_penalizes_the_attempted_line_only() {
        let rec = test_recorder("huya-trial-line");
        let mut active = huya_test_active("huya", None, "华为云 1", 7);
        stop_test_active(&mut active).await;
        active.pending_respawn = Some(PendingRespawnChange {
            actual_qn: 400,
            candidate_name: "超清".into(),
            group_name: "华为云 2".into(),
            notice_kind: "quality_upgraded",
        });
        record_active_diagnostic(&mut active, None, Some("stalled"));
        assert_eq!(active.process_diagnostics[0].cdn, "HS2");
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.note_line_exit("r1");
        let guard = rec.inner.lock().unwrap();
        let active = &guard["r1"];
        assert_eq!(active.recording.line, "华为云 1");
        let now = rec.mono_now_ms();
        assert!(active.retry.lines().selection_combo_demoted(
            7,
            400,
            active.codec,
            active.format,
            "华为云 2",
            now
        ));
        assert!(!active.retry.lines().selection_combo_demoted(
            7,
            active.qn,
            active.codec,
            active.format,
            "华为云 1",
            now
        ));
    }

    #[test]
    fn soop_recovery_needs_same_confirmed_broadcast_and_reports_interruption() {
        assert!(same_soop_broadcast_after_recovery(
            Some("01"),
            Some("01"),
            true
        ));
        assert!(!same_soop_broadcast_after_recovery(
            Some("01"),
            Some("02"),
            true
        ));
        assert!(!same_soop_broadcast_after_recovery(None, None, true));
        assert!(same_soop_broadcast_after_recovery(None, None, false));
        assert!(!same_soop_broadcast_after_recovery(
            Some("01"),
            Some("02"),
            false
        ));
        assert!(!same_soop_broadcast_after_recovery(Some("01"), None, false));
        assert_eq!(
            final_notice_kind("finished", "soop_access_changed", false, 0),
            Some("soop_interrupted")
        );
        assert_eq!(final_notice_kind("finished", "stopped", true, 0), None);
    }

    #[tokio::test]
    async fn soop_same_encoding_cannot_append_after_rebinding_or_removal() {
        let mut active = huya_test_active("soop", None, "SOOP", 7);
        let id = crate::soop_auth::identity();
        assert!(!active.soop_identity_expired());
        assert!(!active.requires_soop_segment(None));
        assert!(active.requires_soop_segment(Some(id)));
        active.soop_identity = Some(id);
        assert!(!active.requires_soop_segment(Some(id)));
        active.soop_identity = Some(id.wrapping_sub(1));
        assert!(active.soop_identity_expired());
        assert!(active.requires_soop_segment(Some(id)));
        assert!(active.requires_soop_segment(None));
        let attempt = line_exit_attempt(&active).unwrap();
        assert!(!active.record_line_exit_attempt(&attempt, 1000));
        stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn soop_line_failure_is_counted_once_per_process() {
        let mut active = huya_test_active("soop", None, "SOOP", 7);
        let attempt = line_exit_attempt(&active).expect("registered stream");
        assert!(active.record_line_exit_attempt(&attempt, 1_000));
        assert!(!active.record_line_exit_attempt(&attempt, 1_001));
        active.platform = "unknown".into();
        assert!(line_exit_attempt(&active).is_none());
        stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn huya_exit_helper_tracks_active_and_non_huya_auto_and_scene_helpers_apply() {
        let rec = test_recorder("huya-exit-helper");
        let active = huya_test_active("huya", None, "华为云A", 7);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(active.retry.lines().selection_combo_demoted(
                7,
                active.qn,
                active.codec,
                active.format,
                "华为云A",
                now
            ));
            assert_eq!(active.restarts, 0);
            assert_eq!(active.eof_retries, 0);
        }
        // 纯重复识别与自动线路短期降权适用四平台；手选首次重试由选线单测覆盖。
        assert!(!rec.duplicate_only("r1"));
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.first_part = 3;
            active.duplicate_parts.push(3);
        }
        assert!(rec.duplicate_only("r1"));
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.platform = "bilibili".into();
            active.retry = huya_retry::SessionRetry::new(7);
            active.process_seq += 1;
        }
        rec.note_line_exit("r1");
        assert!(rec.duplicate_only("r1"));
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert!(active.retry.lines().selection_combo_demoted(
                7,
                active.qn,
                active.codec,
                active.format,
                "华为云A",
                rec.mono_now_ms()
            ));
        }
        // 同场/换场/下播判定沿用现有场次规则。
        let room = |live: bool, started_at: Option<i64>| test_probe_room(live, started_at);
        assert_eq!(
            scene_verdict(
                "huya",
                Some(1_700_000_000),
                None,
                &room(true, Some(1_700_000_000))
            ),
            SceneVerdict::Same
        );
        assert_eq!(
            scene_verdict(
                "huya",
                Some(1_700_000_000),
                None,
                &room(true, Some(1_700_000_120))
            ),
            SceneVerdict::NewScene
        );
        assert_eq!(
            scene_verdict(
                "huya",
                Some(1_700_000_000),
                None,
                &room(false, Some(1_700_000_000))
            ),
            SceneVerdict::Offline
        );
        // 用户停止信号优先于保护分支。
        assert!(!rec.user_signal_pending("r1"));
        rec.inner.lock().unwrap().get_mut("r1").unwrap().stop_reason = Some("stopped".into());
        assert!(rec.user_signal_pending("r1"));
    }

    #[tokio::test]
    async fn huya_stability_reset_requires_advancing_progress_across_60s() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let part = segment::part_name(&source, 0);
        std::fs::write(&part, vec![1u8; 128]).unwrap();
        let mut rec = test_recorder("huya-progress");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.platform = "huya".into();
        active.restarts = 2;
        active.eof_retries = 1;
        active.retry = huya_retry::SessionRetry::new(7);
        active.progress = timeline::Progress::fixed_at(60_000, None, 0, 0);
        active.confirmed_media = true;
        active.last_bytes = 0;
        active.flow_bytes = 0;
        active.media_baseline_bytes = 0;
        active.last_growth = Instant::now();
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.clock_anchor = Instant::now();

        assert!(!rec.stalled(None, "r1").await);
        // 固定旧进度 60000ms：即使字节在多轮继续增长，也不累计新的增长时段。
        for secs in [20u64, 40] {
            let mut bytes = std::fs::read(&part).unwrap();
            bytes.extend(vec![2u8; 64]);
            std::fs::write(&part, bytes).unwrap();
            rec.clock_anchor = Instant::now() - Duration::from_secs(secs);
            assert!(!rec.stalled(None, "r1").await);
        }
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 2, "固定旧进度不能触发稳定重置");
            assert_eq!(active.eof_retries, 1);
        }

        // 进度真实推进到 61000ms（约 50 秒，第二次观测，未满 60 秒）。
        std::fs::write(&part, vec![3u8; 320]).unwrap();
        rec.inner.lock().unwrap().get_mut("r1").unwrap().progress =
            timeline::Progress::fixed_at(61_000, None, 0, 0);
        rec.clock_anchor = Instant::now() - Duration::from_secs(50);
        assert!(!rec.stalled(None, "r1").await);
        assert_eq!(rec.inner.lock().unwrap().get("r1").unwrap().restarts, 2);

        // 进度推进到 62000ms（约 62 秒，第三次不同时段观测）才重置两项预算。
        std::fs::write(&part, vec![4u8; 384]).unwrap();
        rec.inner.lock().unwrap().get_mut("r1").unwrap().progress =
            timeline::Progress::fixed_at(62_000, None, 0, 0);
        rec.clock_anchor = Instant::now() - Duration::from_secs(62);
        assert!(!rec.stalled(None, "r1").await);
        {
            let guard = rec.inner.lock().unwrap();
            let active = guard.get("r1").unwrap();
            assert_eq!(active.restarts, 0);
            assert_eq!(active.eof_retries, 0);
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }

    #[tokio::test]
    async fn rolling_restarts_is_recorder_level_across_active_rebuilds_and_cleanup() {
        let mut rec = test_recorder("huya-rolling-recorder");
        let live = Some(1_700_000_000i64);
        let mut now = 0i64;
        for index in 0..huya_retry::ROLLING_MAX_RESTARTS {
            assert!(
                rec.try_record_restart("r1", live, now),
                "第 {} 次应允许",
                index + 1
            );
            now += 40_000;
        }
        assert_eq!(rec.rolling_restart_count("r1", now), 12);
        // 同场重建 Active（监控重开/同场另存）仍沿用 Recorder 级上限。
        assert!(!rec.try_record_restart("r1", live, now));
        assert!(!rec.can_restart("r1", now));
        // 未知开播时间保守沿用同房记录；其他房间独立。
        assert!(!rec.can_restart("r1", now));
        assert!(rec.can_restart("r2", now));
        // 第一条在 0ms，满 10 分钟才释放名额。
        assert!(!rec.can_restart("r1", 599_999));
        assert!(rec.can_restart("r1", 600_000));
        // 未确认换场前预查不释放旧场限制；正式确认新场才获得新预算。
        assert_eq!(rec.rolling_restart_count("r1", 600_001), 11);
        assert!(rec.confirm_rolling_scene("r1", "huya", Some(1_700_000_120), None));
        assert_eq!(rec.rolling_restart_count("r1", 600_001), 0);
        assert!(rec.try_record_restart("r1", Some(1_700_000_120), 600_001));
        // 等待试连/升级不调用扣减，已有记录保持不变。
        assert_eq!(rec.rolling_restart_count("r1", 600_002), 1);

        // 录制清理移除该房记录，并清理窗口中已过期的其他房间记录。
        rec.record_restart("r2", live, 0);
        rec.purge_room_state("r1");
        assert_eq!(rec.rolling_restart_count("r1", 600_002), 0);
        assert_eq!(rec.rolling_restart_count("r2", 10), 1);
        rec.clock_anchor = Instant::now() - Duration::from_secs(601);
        rec.purge_room_state("r2");
        assert_eq!(rec.rolling_restart_count("r2", 10), 0);
    }

    #[test]
    fn automatic_start_gate_rejects_old_db_title_but_manual_is_not_blocked() {
        let rec = test_recorder("auto-title-gate");
        let id = "auto-title-gate-room";
        crate::monitor::evidence::forget(id);
        rec.db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,started_at,\
                 auto_record,monitor_paused,title_include,created_at,updated_at) \
                 VALUES('{id}','bilibili','1','https://live.bilibili.com/1','决赛','主播',1,100,1,0,'决赛',1,1);"
            ))
            .unwrap();
        let gate = rec.room_start_gate(id);
        let generation = gate.removed_generation.load(Ordering::SeqCst);
        let err = rec
            .check_room_start_with_title(id, &gate, generation, true, None)
            .expect_err("自动入口不能用库中旧标题通过包含词");
        assert!(matches!(
            err,
            AppError::StartDeferred(ref message) if message == "等待确认本场标题"
        ));
        assert!(!start_failure_is_counted(&err));
        // 有包含词时即使补查已结束仍缺标题也必须等待本场可信标题。
        let permit = crate::monitor::evidence::begin_title_refetch(id).expect("首次补查");
        assert!(crate::monitor::evidence::complete_title_refetch(id, permit));
        assert!(matches!(
            rec.check_room_start_with_title(id, &gate, generation, true, None),
            Err(AppError::StartDeferred(ref message)) if message == "等待确认本场标题"
        ));
        // 手动开录不受标题门禁影响，也不能把库中旧标题当作本场标题。
        let manual = rec
            .check_room_start_with_title(id, &gate, generation, false, None)
            .expect("手动开录允许");
        assert!(manual.title.is_empty(), "手动开录不能回退使用库中旧标题");
        crate::monitor::evidence::forget(id);

        // 仅排除“重播”：库中旧标题“决赛”不命中排除词，也不能凭旧标题提前放行；
        // 补查结束仍无标题后才允许尝试自动开录。
        rec.db
            .exec_batch_for_test(&format!(
                "UPDATE room SET title_include=NULL,title_exclude='重播' WHERE id='{id}';"
            ))
            .unwrap();
        let err = rec
            .check_room_start_with_title(id, &gate, generation, true, None)
            .expect_err("仅排除且补查未完成不得凭旧库标题开录");
        assert!(matches!(
            err,
            AppError::StartDeferred(ref message) if message == "等待确认本场标题"
        ));
        let permit = crate::monitor::evidence::begin_title_refetch(id).expect("首次补查");
        assert!(crate::monitor::evidence::title_refetch_in_flight(id));
        assert!(matches!(
            rec.check_room_start_with_title(id, &gate, generation, true, None),
            Err(AppError::StartDeferred(ref message)) if message == "等待确认本场标题"
        ));
        assert!(crate::monitor::evidence::complete_title_refetch(id, permit));
        let allowed = rec
            .check_room_start_with_title(id, &gate, generation, true, None)
            .expect("仅排除且补查已结束，缺标题允许尝试自动开录");
        assert!(allowed.title.is_empty(), "旧库标题不能成为本场可信标题");
        let excluded = rec
            .check_room_start_with_title(id, &gate, generation, true, Some("决赛重播"))
            .expect_err("排除词命中不得开录");
        assert!(matches!(
            excluded,
            AppError::User(ref message) if message == "直播标题不符合自动录制规则"
        ));
        assert!(!start_failure_is_counted(&excluded));
        assert!(rec
            .check_room_start_with_title(id, &gate, generation, true, Some("决赛"))
            .is_ok());
        crate::monitor::evidence::forget(id);
    }

    #[test]
    fn auto_start_guard_rejects_scene_switch_or_pending_scene_during_async_start() {
        let rec = test_recorder("auto-guard");
        let id = "auto-guard-room";
        crate::monitor::evidence::forget(id);
        rec.db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,started_at,\
                 auto_record,monitor_paused,created_at,updated_at) \
                 VALUES('{id}','bilibili','1','https://live.bilibili.com/1','旧标题','主播',1,100,1,0,1,1);"
            ))
            .unwrap();
        let guard = AutoStartGuard {
            room_epoch: crate::monitor::room_epoch(id),
            scene_generation: 0,
        };
        assert!(rec.check_auto_start_guard(id, Some(&guard)).is_ok());
        crate::monitor::evidence::seed_scene(id, "bilibili", Some(100), None, Some("旧标题"));
        assert_eq!(
            crate::monitor::evidence::observe_parts(id, 1, true, Some(200)),
            crate::monitor::evidence::Verdict::Live
        );
        assert!(crate::monitor::evidence::has_pending_scene(id));
        let err = rec
            .check_auto_start_guard(id, Some(&guard))
            .expect_err("异步取流期间出现新场待核实应停止旧场开录");
        assert!(matches!(
            err,
            AppError::User(ref message) if message == "开录场次已变更"
        ));
        assert!(auto_start_stopped(&err));
        assert!(!start_failure_is_counted(&err));
        let conf = crate::monitor::evidence::confirm_scene(
            id,
            "bilibili",
            Some(200),
            None,
            Some("新场标题"),
        );
        assert!(conf.new_scene);
        assert!(rec.check_auto_start_guard(id, Some(&guard)).is_err());
        let fresh_guard = AutoStartGuard {
            room_epoch: crate::monitor::room_epoch(id),
            scene_generation: crate::monitor::evidence::scene_generation(id),
        };
        assert!(rec.check_auto_start_guard(id, Some(&fresh_guard)).is_ok());
        crate::monitor::evidence::forget(id);
    }
}

#[cfg(test)]
mod gap_tests {
    use super::tests::seed_recovery_session;
    use super::*;

    fn write_timeline(
        source: &Path,
        w: i64,
        runs: serde_json::Value,
        gaps: serde_json::Value,
    ) -> timeline::Timeline {
        let json = serde_json::json!({
            "version": 1,
            "session_id": "s1",
            "writer_start_ms": w,
            "runs": runs,
            "gaps": gaps,
            "calibration": null
        });
        std::fs::write(timeline::timeline_path(source), json.to_string()).unwrap();
        timeline::Timeline::load(source)
            .unwrap()
            .expect("时间轴应可读")
    }

    /// 前段 1740s（分片 0..=5）+ 120s 缺口 + 后段 180s（分片 6..=7），总有效媒体 1920s。
    fn long_gap_timeline(source: &Path, w: i64) -> timeline::Timeline {
        write_timeline(
            source,
            w,
            serde_json::json!([
                {"media_start_ms": 0, "media_end_ms": 1_740_000, "wall_start_ms": w,
                 "wall_end_ms": w + 1_740_000, "first_part": 0, "last_part": 5, "recovered": false},
                {"media_start_ms": 1_740_000, "media_end_ms": 1_920_000, "wall_start_ms": w + 1_860_000,
                 "wall_end_ms": w + 2_040_000, "first_part": 6, "last_part": 7, "recovered": true}
            ]),
            serde_json::json!([
                {"from_wall_ms": w + 1_740_000, "to_wall_ms": w + 1_860_000,
                 "resume_part": 6, "resume_media_ms": 1_740_000}
            ]),
        )
    }

    fn long_gap_metas(w: i64) -> Vec<(u32, u64, i64)> {
        let sec = w / 1000;
        vec![
            (0, 100, sec + 300),
            (1, 100, sec + 600),
            (2, 100, sec + 900),
            (3, 100, sec + 1200),
            (4, 100, sec + 1500),
            (5, 100, sec + 1740),
            (6, 100, sec + 1860 + 60),
            (7, 100, sec + 2040),
        ]
    }

    #[test]
    fn plan_clips_timed_advances_duration_by_effective_media_and_cuts_gap_titles_once() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let w = 1_700_000_000_000i64;
        let timeline = long_gap_timeline(&source, w);
        let metas = long_gap_metas(w);
        let started = w / 1000;
        let now = started + 2040;

        let duration_split = SplitPolicy {
            soop: false,
            on_title: false,
            max_duration: Some(Duration::from_secs(1800)),
            max_size: None,
            segment_secs: 300,
        };
        let plans = plan_clips_timed(&metas, started, &duration_split, &[], now, &timeline);
        // 缺口前 1740s 有效媒体不足 30 分钟，恢复后第 60s 才满 1800s；缺口 120s 不计时长。
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].start, plans[0].end), (0, Some(7)));
        assert_eq!(plans[0].media, Some((0, 1_800_000)));
        assert_eq!(plans[1].reason.as_deref(), Some("duration"));
        assert_eq!((plans[1].start, plans[1].end), (7, None));
        assert_eq!(plans[1].media, Some((1_800_000, 1_920_000)));
        assert_eq!(plans[0].started_at, started);
        // 片段结束用实际墙钟（含缺口），不是「起点 + 有效片长」倒推。
        assert_eq!(plans[0].ended_at, started + 1860 + 60);
        assert_eq!(plans[1].started_at, plans[0].ended_at);
        assert_eq!(plans[1].ended_at, now);

        // 缺口期间改了两次标题：只消费最后一个，切在恢复后首个有媒体分片之前，不产生空段。
        let title_split = SplitPolicy {
            soop: false,
            on_title: true,
            max_duration: None,
            max_size: None,
            segment_secs: 300,
        };
        let titles = [started + 1800, started + 1840];
        let plans = plan_clips_timed(&metas, started, &title_split, &titles, now, &timeline);
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].start, plans[0].end), (0, Some(6)));
        assert_eq!(plans[0].ended_at, started + 1740);
        assert_eq!(plans[0].media, Some((0, 1_740_000)));
        assert_eq!(plans[1].reason.as_deref(), Some("title"));
        assert_eq!((plans[1].start, plans[1].end), (6, None));
        assert_eq!(plans[1].media, Some((1_740_000, 1_920_000)));

        // 最后一片之后的改标题不生成新段；无切分开关也带出整段有效窗口。
        let none = SplitPolicy {
            soop: false,
            on_title: false,
            max_duration: None,
            max_size: None,
            segment_secs: 300,
        };
        let whole = plan_clips_timed(&metas, started, &none, &[started + 2041], now, &timeline);
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].media, Some((0, 1_920_000)));

        // 按大小仍按实际字节累计：前三片 300 字节触发边界。
        let size_split = SplitPolicy {
            soop: false,
            on_title: false,
            max_duration: None,
            max_size: Some(300),
            segment_secs: 300,
        };
        let by_size = plan_clips_timed(&metas, started, &size_split, &[], now, &timeline);
        assert_eq!(by_size.len(), 3);
        assert_eq!((by_size[0].start, by_size[0].end), (0, Some(3)));
        assert_eq!(by_size[2].reason.as_deref(), Some("size"));
    }

    #[test]
    fn corrected_clip_duration_prefers_measured_then_media_window() {
        assert_eq!(
            corrected_clip_duration(Some(180_500), Some((0, 1_800_000))),
            Some(180_500)
        );
        assert_eq!(
            corrected_clip_duration(None, Some((1_740_000, 1_920_000))),
            Some(180_000)
        );
        // 没有有效窗口时返回 None：调用方不得退回墙钟差。
        assert_eq!(corrected_clip_duration(None, None), None);
    }

    #[test]
    fn wait_timeout_reasons_are_not_unconfirmed_offline_ends() {
        for reason in ["network_wait_timeout", "proxy_repair_timeout"] {
            assert!(!unconfirmed_end("finished", reason, false));
            assert!(!unconfirmed_end("finished", reason, true));
        }
        assert!(unconfirmed_end("finished", "stream_ended", false));
        assert!(!unconfirmed_end("finished", "stream_ended", true));
    }

    include!("recorder/chat_tests.rs");
    /// 小时间轴：前段 120s + 90s 缺口 + 后段 60s，总有效媒体 180s。
    fn short_gap_manifest(dir: &Path, w: i64) -> (SplitManifest, PathBuf) {
        let source = dir.join("live.flv");
        let clip2 = dir.join("live.clip01.flv");
        let raw = "{\"t\":2000,\"c\":\"a\"}\n\
                   {\"t\":119000,\"c\":\"b\"}\n\
                   {\"t\":150000,\"c\":\"gap\"}\n\
                   {\"t\":220000,\"c\":\"resume+10s\"}\n\
                   {\"t\":260000,\"c\":\"resume+50s\"}\n";
        std::fs::write(source.with_extension("jsonl"), raw).unwrap();
        let clip = |id: &str,
                    output: &Path,
                    start: u32,
                    end: Option<u32>,
                    reason: Option<&str>,
                    started_at: i64,
                    ended_at: i64| {
            ManifestClip {
                id: id.into(),
                output: output.display().to_string(),
                path: output.display().to_string(),
                final_path: Some(output.display().to_string()),
                post_state: Some("done".into()),
                post_error: None,
                start,
                end,
                reason: reason.map(str::to_string),
                started_at,
                ended_at,
            }
        };
        let manifest = SplitManifest {
            writer_started_ms: Some(w),
            danmaku_windows: vec![(0, 120_000), (120_000, 180_000)],
            version: 4,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "network_wait_timeout".into(),
            error: None,
            quality: None,
            quality_history: vec![],
            line: None,
            post: Default::default(),
            clips: vec![
                clip("s1", &source, 0, Some(1), None, w / 1000, w / 1000 + 120),
                clip(
                    "s2",
                    &clip2,
                    1,
                    None,
                    Some("title"),
                    w / 1000 + 210,
                    w / 1000 + 270,
                ),
            ],
            rendered: 0,
            completed: false,
            timeline: Some(ManifestTimeline {
                duration_ms: 180_000,
                clip_windows: vec![(0, 120_000), (120_000, 180_000)],
                danmaku_calibrated: false,
                tracks_ready: false,
                duration_measured: false,
            }),
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        (manifest, source)
    }

    fn short_gap_timeline(source: &Path, w: i64) -> timeline::Timeline {
        write_timeline(
            source,
            w,
            serde_json::json!([
                {"media_start_ms": 0, "media_end_ms": 120_000, "wall_start_ms": w,
                 "wall_end_ms": w + 120_000, "first_part": 0, "last_part": 0, "recovered": false},
                {"media_start_ms": 120_000, "media_end_ms": 180_000, "wall_start_ms": w + 210_000,
                 "wall_end_ms": w + 270_000, "first_part": 1, "last_part": 1, "recovered": true}
            ]),
            serde_json::json!([
                {"from_wall_ms": w + 120_000, "to_wall_ms": w + 210_000,
                 "resume_part": 1, "resume_media_ms": 120_000}
            ]),
        )
    }

    fn track_times(path: &Path) -> Vec<i64> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|value| value.get("t").and_then(serde_json::Value::as_i64))
            .collect()
    }

    #[test]
    fn gap_tracks_require_timeline_then_calibrate_and_slice_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let w = 1_700_000_000_000i64;
        let (mut manifest, source) = short_gap_manifest(dir.path(), w);
        let file = manifest_path(&source);
        let master = source.with_extension("jsonl");
        let clip2_track = dir.path().join("live.clip01.jsonl");
        let raw_backup = master.with_extension("timeline-raw.jsonl");
        let raw_bytes = std::fs::read(&master).unwrap();

        // 旁挂缺失：不猜测偏移，保留原始 JSONL 原样并返回错误供重试。
        let err = slice_gap_tracks(&mut manifest, &file, None).unwrap_err();
        assert!(err.to_string().contains("弹幕待校准") || err.to_string().contains("时间轴"));
        assert_eq!(std::fs::read(&master).unwrap(), raw_bytes);
        assert!(!clip2_track.exists());
        assert!(!manifest.timeline.as_ref().unwrap().danmaku_calibrated);

        // 旁挂恢复后：按有效媒体时间校正原件，再按窗口切片；缺口消息被丢弃。
        let timeline = short_gap_timeline(&source, w);
        let tracks = slice_gap_tracks(&mut manifest, &file, Some(&timeline)).unwrap();
        assert_eq!(
            tracks,
            vec![
                Some((master.display().to_string(), 2)),
                Some((clip2_track.display().to_string(), 2)),
            ]
        );
        assert_eq!(track_times(&master), vec![2000, 119_000]);
        // 恢复后第 10s 的弹幕落在成品约第 130s（第二段 10s），不堆到恢复首帧。
        assert_eq!(track_times(&clip2_track), vec![10_000, 50_000]);
        assert!(raw_backup.is_file(), "原件备份必须保留到登记完成");
        assert_eq!(std::fs::read(&raw_backup).unwrap(), raw_bytes);
        assert!(manifest.timeline.as_ref().unwrap().danmaku_calibrated);
        assert!(manifest.timeline.as_ref().unwrap().tracks_ready);
        let saved = read_manifest(&file).unwrap();
        assert!(saved.timeline.as_ref().unwrap().tracks_ready);

        // 重复进入不会二次平移，也不会重复扣减时间。
        let again = slice_gap_tracks(&mut manifest, &file, None).unwrap();
        assert_eq!(again, tracks);
        assert_eq!(track_times(&master), vec![2000, 119_000]);
        assert_eq!(track_times(&clip2_track), vec![10_000, 50_000]);

        // 登记成功后清理旁挂、原件备份与暂存；成品弹幕轨保留。
        cleanup_split_track(&manifest).unwrap();
        assert!(!timeline::timeline_path(&source).exists());
        assert!(!raw_backup.exists());
        assert!(!gap_clip0_stage_path(&master).exists());
        assert!(master.is_file() && clip2_track.is_file());
    }

    #[tokio::test]
    async fn gap_recovery_registers_effective_duration_and_keeps_manifest_when_unmeasured() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        // 非媒体字节：ffprobe 无法给出实测时长，只能按有效区间估算。
        std::fs::write(&source, b"not-a-real-media-file").unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &source);
        let file = manifest_path(&source);
        let clip = ManifestClip {
            id: "s1".into(),
            output: source.display().to_string(),
            path: source.display().to_string(),
            final_path: Some(source.display().to_string()),
            post_state: Some("done".into()),
            post_error: None,
            start: 0,
            end: None,
            reason: None,
            started_at: 1000,
            ended_at: 4000,
        };
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: vec![(0, 180_000)],
            version: 4,
            session_id: "s1".into(),
            room_id: "r1".into(),
            source: source.display().to_string(),
            status: "finished".into(),
            reason: "proxy_repair_timeout".into(),
            error: None,
            quality: None,
            quality_history: vec![],
            line: None,
            post: Default::default(),
            clips: vec![clip],
            rendered: 0,
            completed: false,
            timeline: Some(ManifestTimeline {
                duration_ms: 180_000,
                clip_windows: vec![(0, 180_000)],
                danmaku_calibrated: false,
                tracks_ready: false,
                duration_measured: false,
            }),
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        write_manifest(&file, &manifest).unwrap();
        db.set_split_manifest("s1", file.to_str()).unwrap();

        for _ in 0..2 {
            let recovered = recover_split_manifest(&db, &file, "s1", false)
                .await
                .expect("清单可读");
            assert_eq!(recovered.0, 1);
            let row = db.get_session("s1").unwrap().unwrap();
            // 实际结束保留墙钟 4000（不拿起点+片长倒推）；时长是有效区间估算 180s，
            // 不是墙钟差 (4000-100)s。
            assert_eq!(row.ended_at, Some(4000));
            assert_eq!(row.duration_ms, 180_000);
            assert_eq!(row.status, "finished");
            assert_eq!(row.reason.as_deref(), Some("proxy_repair_timeout"));
            assert_eq!(row.file_path.as_deref(), Some(source.to_str().unwrap()));
            // 时长未经实测：清单保留待重试确认，视频文件原样保留。
            assert!(file.is_file(), "估算时长不能把清单标成已完成");
            let saved = read_manifest(&file).unwrap();
            assert!(!saved.timeline.as_ref().unwrap().duration_measured);
            assert!(source.is_file());
        }
    }
}

#[cfg(all(test, not(windows)))]
mod stop_flush_tests;

#[cfg(test)]
mod capture_handoff_tests {
    use super::tests::{dummy_child, seed_recovery_session_with_id, test_active, test_recorder};
    use super::*;
    use std::cell::Cell;

    fn seed_part(source: &Path) {
        let part = PathBuf::from(segment::part_name(source, 0));
        std::fs::write(part, vec![7u8; 64]).expect("写分片");
    }

    async fn stopped_active(room_id: &str, session_id: &str, source: &Path) -> Active {
        let mut active = test_active(room_id, session_id, source, dummy_child(), "标题");
        if let Some(mut child) = active.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        active
    }

    #[tokio::test]
    async fn handoff_freezes_closed_at_and_does_not_wait_media_lock() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_part(&source);
        let rec = test_recorder("283-handoff-lock");
        seed_recovery_session_with_id(&rec.db, &source, "s1");
        let active = stopped_active("r1", "s1", &source).await;
        // 故意长期持有媒体写锁：短交接只需要进程退出证明与登记，不能被它挡住。
        let _media = rec.db.media_group_lock("s1").write_owned().await;
        let frozen = 1_700_000_123i64;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            rec.handoff_capture(
                "r1",
                active,
                std::process::ExitStatus::default(),
                Some("stopped".into()),
                true,
                true,
                Some(frozen),
            ),
        )
        .await
        .expect("短交接不能等待媒体锁")
        .ok()
        .expect("交接应成功");
        assert_eq!(result.closed_at, frozen);
        assert_eq!(result.final_status, "finished");
        assert_eq!(result.reason, "stopped");
        assert!(result.notice.is_none());
        assert_eq!(rec.db.capture_closed_at("s1").unwrap(), Some(frozen));
        let row = rec.db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.status, "recording", "短交接不提前把未合成记录标为完成");
        assert_eq!(row.ended_at, None);
        assert!(!rec.db.room_has_unclosed_recording("r1", None).unwrap());
    }

    #[tokio::test]
    async fn old_segment_handoff_keeps_new_session_room_state_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("old.flv");
        let new_source = dir.path().join("new.flv");
        seed_part(&source);
        seed_part(&new_source);
        let rec = test_recorder("283-old-segment");
        seed_recovery_session_with_id(&rec.db, &source, "s-old");
        let fresh = stopped_active("r1", "s-new", &new_source).await;
        rec.inner.lock().unwrap().insert("r1".into(), fresh);
        let now = Instant::now();
        rec.failures.lock().unwrap().insert("r1".into(), (3, now));
        rec.hard_failures
            .lock()
            .unwrap()
            .insert("r1".into(), (2, now));
        let old = stopped_active("r1", "s-old", &source).await;
        let frozen = 1_700_000_555i64;
        let result = rec
            .handoff_capture(
                "r1",
                old,
                std::process::ExitStatus::default(),
                Some("quality_upgrade".into()),
                true,
                false,
                Some(frozen),
            )
            .await
            .ok()
            .expect("旧段交接应成功");
        assert_eq!(result.closed_at, frozen);
        assert_eq!(result.final_status, "finished");
        assert_eq!(result.reason, "quality_upgrade");
        assert!(result.notice.is_none(), "同场旧段不触发房间级下播/失败通知");
        assert_eq!(rec.active("r1").expect("新段仍 active").session_id, "s-new");
        assert!(rec.cooling_down("r1"), "旧段交接不得清掉新段的失败冷却");
        assert!(rec.hard_failures.lock().unwrap().contains_key("r1"));
        assert!(!rec.ended.lock().unwrap().contains_key("r1"));
        assert_eq!(
            rec.db.capture_closed_at("s-old").unwrap(),
            Some(frozen),
            "同场旧段也要登记采集结束时刻，避免拖住未来换场"
        );
        let row = rec.db.get_session("s-old").unwrap().unwrap();
        assert_eq!(row.status, "recording");
    }

    #[tokio::test]
    async fn owner_handoff_settles_capture_state_once_before_background() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_part(&source);
        let rec = test_recorder("283-settle-stopped");
        seed_recovery_session_with_id(&rec.db, &source, "s1");
        let now = Instant::now();
        rec.failures.lock().unwrap().insert("r1".into(), (3, now));
        rec.hard_failures
            .lock()
            .unwrap()
            .insert("r1".into(), (2, now));
        let active = stopped_active("r1", "s1", &source).await;
        let handoff = rec
            .handoff_capture(
                "r1",
                active,
                std::process::ExitStatus::default(),
                Some("stopped".into()),
                true,
                true,
                Some(1_700_000_777),
            )
            .await
            .ok()
            .expect("交接应成功");
        assert!(!rec.cooling_down("r1"), "正常停录在交接时清掉采集失败冷却");
        assert!(!rec.in_failure_cooldown("r1"));
        assert!(!rec.failures.lock().unwrap().contains_key("r1"));
        assert!(!rec.hard_failures.lock().unwrap().contains_key("r1"));
        assert!(!rec.ended.lock().unwrap().contains_key("r1"));
        assert_eq!(handoff.closed_at, 1_700_000_777);
        assert_eq!(rec.db.capture_closed_at("s1").unwrap(), Some(1_700_000_777));

        // 确认下播的结束静默与通知也在短交接结算，而不是等后台合并完成才迟到。
        let dir2 = tempfile::tempdir().unwrap();
        let source2 = dir2.path().join("ended.flv");
        seed_part(&source2);
        let rec2 = test_recorder("283-settle-ended");
        seed_recovery_session_with_id(&rec2.db, &source2, "s1");
        let mut active2 = stopped_active("r1", "s1", &source2).await;
        active2.notify_live = true;
        let handoff2 = rec2
            .handoff_capture(
                "r1",
                active2,
                std::process::ExitStatus::default(),
                Some("stream_ended".into()),
                true,
                true,
                Some(1_700_000_778),
            )
            .await
            .ok()
            .expect("交接应成功");
        assert!(rec2.auto_blocked("r1", Some(100)));
        assert_eq!(
            handoff2.notice.as_ref().map(|notice| notice.kind),
            Some("ended")
        );
    }

    #[tokio::test]
    async fn handoff_refuses_unknown_process_and_retains_marker_for_review() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_part(&source);
        let rec = test_recorder("283-unknown-process");
        seed_recovery_session_with_id(&rec.db, &source, "s1");
        let active = stopped_active("r1", "s1", &source).await;
        std::fs::write(pid_file(&source), b"not-a-pid").unwrap();
        let failure = rec
            .handoff_capture(
                "r1",
                active,
                std::process::ExitStatus::default(),
                Some("stopped".into()),
                true,
                true,
                Some(999),
            )
            .await
            .err();
        let active = match failure {
            Some(HandoffFailure::ExitUnconfirmed { active, message }) => {
                assert!(message.contains("标记无效"), "{message}");
                *active
            }
            _ => panic!("未知进程标记必须暂缓交接"),
        };
        assert!(pid_file(&source).exists(), "未确认退出时不能删除进程标记");
        assert_eq!(rec.db.capture_closed_at("s1").unwrap(), None);
        assert!(
            rec.failures.lock().unwrap().is_empty(),
            "退出未确认不能提前结算采集状态"
        );
        // 下次复核能确认旧标记安全（非本场录制 ffmpeg）后补交，并复用第一次冻结时间。
        std::fs::write(pid_file(&source), std::process::id().to_string()).unwrap();
        let handoff = rec
            .handoff_capture(
                "r1",
                active,
                std::process::ExitStatus::default(),
                Some("stopped".into()),
                true,
                true,
                Some(999),
            )
            .await
            .ok()
            .expect("复核后应可补交");
        assert_eq!(handoff.closed_at, 999);
        assert!(!pid_file(&source).exists());
        assert_eq!(rec.db.capture_closed_at("s1").unwrap(), Some(999));
    }

    #[tokio::test]
    async fn handoff_confirms_running_child_exit_and_removes_pid_marker() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_part(&source);
        let rec = test_recorder("283-child-exit");
        seed_recovery_session_with_id(&rec.db, &source, "s1");
        let active = test_active("r1", "s1", &source, dummy_child(), "标题");
        let pid = active.child.as_ref().and_then(|child| child.id());
        write_pid_file(&source, pid).unwrap();
        assert!(pid_file(&source).is_file());
        let handoff = tokio::time::timeout(
            Duration::from_secs(8),
            rec.handoff_capture(
                "r1",
                active,
                std::process::ExitStatus::default(),
                Some("stopped".into()),
                true,
                true,
                Some(1234),
            ),
        )
        .await
        .expect("确认退出不能无限等待")
        .ok()
        .expect("进程退出后交接成功");
        assert!(handoff.active.child.is_none());
        assert!(!pid_file(&source).exists());
        assert_eq!(rec.db.capture_closed_at("s1").unwrap(), Some(1234));
    }

    #[tokio::test]
    async fn take_active_requires_matching_session_identity() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let new_active = stopped_active("r1", "new", &source).await;
        let mut inner = HashMap::new();
        inner.insert("r1".to_string(), new_active);
        assert!(take_active_for_session(&mut inner, "r1", "old").is_none());
        assert_eq!(
            inner.get("r1").map(|a| a.recording.session_id.as_str()),
            Some("new"),
            "旧回调不能摘掉新会话"
        );
        let taken = take_active_for_session(&mut inner, "r1", "new").expect("同会话应取出");
        assert_eq!(taken.recording.session_id, "new");
        assert!(inner.is_empty());
    }

    #[tokio::test]
    async fn capture_close_db_retry_is_bounded_and_only_retries_db_errors() {
        let attempts = Cell::new(0usize);
        let result: Result<i32, AppError> = retry_capture_db_operation("test", &[0, 0, 0], || {
            let next = attempts.get() + 1;
            attempts.set(next);
            if next < 3 {
                Err(AppError::Db("database is locked".into()))
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!(result.ok(), Some(7));
        assert_eq!(attempts.get(), 3);

        let attempts = Cell::new(0usize);
        let result: Result<(), AppError> = retry_capture_db_operation("test", &[0, 0, 0], || {
            attempts.set(attempts.get() + 1);
            Err(AppError::Db("database is locked".into()))
        })
        .await;
        assert!(matches!(result, Err(AppError::Db(_))));
        assert_eq!(attempts.get(), 4, "首次 + 三次有界重试后必须放弃并留证据");

        let attempts = Cell::new(0usize);
        let result: Result<(), AppError> = retry_capture_db_operation("test", &[0, 0, 0], || {
            attempts.set(attempts.get() + 1);
            Err(AppError::User("会话不存在".into()))
        })
        .await;
        assert!(matches!(result, Err(AppError::User(_))));
        assert_eq!(attempts.get(), 1, "非数据库繁忙错误不重试");
    }

    #[tokio::test]
    async fn capture_close_evidence_round_trip_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let active = stopped_active("r1", "s1", &source).await;
        let handoff = CaptureHandoff {
            active,
            stop_reason: Some("stopped".into()),
            closed_at: 4242,
            final_status: "finished",
            reason: "stopped",
            error: None,
            disk_status: crate::disk::DiskStatus::Ready,
            owns_capture: true,
            notice: None,
        };
        let path = capture_close_evidence_path(&source);
        write_capture_close_evidence(&path, &handoff).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["session_id"], "s1");
        assert_eq!(value["room_id"], "r1");
        assert_eq!(value["closed_at"], 4242);
        assert_eq!(value["file_path"], source.display().to_string());
        remove_capture_close_evidence(&path);
        assert!(!path.exists());
    }

    #[test]
    fn background_finalize_is_tracked_for_idle_shutdown_and_exit_protection() {
        let rec = test_recorder("283-background-track");
        rec.register_background_finalize("s1", "r1");
        let sessions = rec.finalize_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");
        assert_eq!(sessions[0].room_id, "r1");
        assert!(!sessions[0].pending);
        assert!(
            !rec.begin_shutdown_if_idle(|| true),
            "已有后台收尾时不能判定空闲退出"
        );
        rec.background_finalizes.lock().unwrap().clear();
        assert!(rec.finalize_sessions().is_empty());
        assert!(rec.begin_shutdown_if_idle(|| true));
    }

    #[tokio::test]
    async fn handoff_pending_errors_are_not_counted_as_start_failures() {
        let db = AppError::User(handoff_pending_message("database is locked"));
        assert!(!start_failure_is_counted(&db));
        let active = stopped_active("r1", "s1", Path::new("/nonexistent")).await;
        let pending = PendingCaptureClose::exit_unconfirmed(
            active,
            std::process::ExitStatus::default(),
            None,
            false,
            true,
            "录制进程尚未确认退出".into(),
        );
        let process = AppError::User(pending.message());
        assert!(!start_failure_is_counted(&process));
    }

    #[tokio::test]
    async fn clip_plans_use_frozen_handoff_closed_time() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_part(&source);
        let mut active = stopped_active("r1", "s1", &source).await;
        active.recording.started_at = 1000;
        active.split = SplitPolicy {
            soop: false,
            on_title: false,
            max_duration: None,
            max_size: None,
            segment_secs: 60,
        };
        let frozen = 1_700_000_999i64;
        let plans = clip_plans_async(&active, None, false, frozen).await;
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].ended_at, frozen,
            "后台排队/转码耗时不能算入旧场结束时间"
        );
    }

    #[test]
    fn clip_quality_ignores_request_markers_without_masking_conflicting_real_qns() {
        let segment = |at, qn, quality: &str| QualitySegment {
            at,
            qn,
            quality: quality.into(),
            line: "线路 1".into(),
        };
        let resolve =
            |history: &[QualitySegment]| resolve_clip_quality(history, 100, 250, Some("末段档名"));
        for marker in [0, 40_000] {
            for (left, right) in [(marker, 10_000), (10_000, marker), (marker, marker)] {
                let same = [
                    segment(100, left, "原画 · FLV"),
                    segment(150, right, "原画 · HLS"),
                ];
                assert_eq!(resolve(&same).as_deref(), Some("原画"));
                assert!(!actual_quality_changed(
                    left,
                    &same[0].quality,
                    right,
                    &same[1].quality
                ));
                assert!(actual_quality_changed(left, "蓝光", right, "原画"));
                assert_eq!(
                    resolve(&[same[0].clone(), segment(150, right, "蓝光")]),
                    None
                );
            }
            let conflict = [
                segment(100, 10_000, "原画"),
                segment(150, marker, "原画"),
                segment(200, 25_000, "原画"),
            ];
            assert_eq!(resolve(&conflict), None);
            assert_eq!(
                resolve_clip_quality(&conflict, 100, 200, None).as_deref(),
                Some("原画")
            );
            assert_eq!(
                resolve_clip_quality(&conflict, 200, 250, None).as_deref(),
                Some("原画")
            );
            let renamed = [
                segment(100, 100_000, "蓝光30M"),
                segment(150, marker, "原画 · HLS"),
                segment(200, 100_000, "原画 · FLV"),
            ];
            assert_eq!(resolve(&renamed).as_deref(), Some("蓝光30M"));
            assert_eq!(
                resolve(&[
                    renamed[0].clone(),
                    renamed[1].clone(),
                    segment(200, 120_000, "原画")
                ]),
                None
            );
        }
        assert!(!actual_quality_changed(
            qn_from_height(2160),
            "原画",
            10_000,
            "原画"
        ));
        assert!(actual_quality_changed(100_000, "原画", 120_000, "原画"));
    }

    #[test]
    fn resolve_clip_quality_keeps_each_split_segment_accurate() {
        let seg = |at: i64, qn: u32, quality: &str| QualitySegment {
            at,
            qn,
            quality: quality.into(),
            line: "l1".into(),
        };

        assert_eq!(
            resolve_clip_quality(&[], 100, 160, Some("原画 · FLV")),
            Some("原画 · FLV".into())
        );
        assert_eq!(resolve_clip_quality(&[], 100, 160, Some("   ")), None);

        let split_history = vec![seg(100, 400, "蓝光 · FLV"), seg(160, 250, "超清 · FLV")];
        assert_eq!(
            resolve_clip_quality(&split_history, 100, 160, Some("超清 · FLV")),
            Some("蓝光 · FLV".into()),
            "切档边界恰好在 clip_ended_at 时归属下一段，不能把末段档位套给前段"
        );
        assert_eq!(
            resolve_clip_quality(&split_history, 160, 220, Some("超清 · FLV")),
            Some("超清 · FLV".into())
        );

        let mid_clip_switch = vec![seg(100, 400, "蓝光 · FLV"), seg(170, 250, "超清 · FLV")];
        assert_eq!(
            resolve_clip_quality(&mid_clip_switch, 160, 220, Some("超清 · FLV")),
            None,
            "单段内跨多个基础档位时应留空，避免误贴单一档位"
        );

        let same_tier_suffix = vec![
            seg(100, 10000, "原画 · FLV · H.264"),
            seg(130, 10000, "原画 · HLS · H.265"),
        ];
        assert_eq!(
            resolve_clip_quality(&same_tier_suffix, 100, 160, Some("原画 · HLS · H.265")),
            Some("原画".into()),
            "同档仅协议/编码尾缀变化时归一化为基础档位名"
        );

        let skewed_mixed = vec![seg(170, 400, "蓝光 · FLV"), seg(200, 250, "超清 · FLV")];
        assert_eq!(
            resolve_clip_quality(&skewed_mixed, 100, 160, Some("超清 · FLV")),
            None
        );

        let skewed_same_tier = vec![seg(170, 400, "蓝光 · FLV"), seg(200, 400, "蓝光 · HLS")];
        assert_eq!(
            resolve_clip_quality(&skewed_same_tier, 100, 160, Some("蓝光 · HLS")),
            Some("蓝光".into())
        );

        // 相同可信 qn 足以确认同档：标签改名或后缀变化不再判为混合规格。
        let same_qn_rename = vec![
            seg(100, 25_000, "原画真彩（高帧率） · FLV"),
            seg(130, 25_000, "2K 原画（高帧率） · HLS"),
        ];
        assert_eq!(
            resolve_clip_quality(&same_qn_rename, 100, 160, Some("2K 原画（高帧率） · HLS")),
            Some("原画真彩（高帧率）".into())
        );
        // 可信 qn 不同即便显示名相同也保持未知/混合，不能用新标签覆盖正式身份。
        let same_name_different_qn =
            vec![seg(100, 400, "蓝光 · FLV"), seg(130, 104_000, "蓝光 · FLV")];
        assert_eq!(
            resolve_clip_quality(&same_name_different_qn, 100, 160, Some("蓝光 · FLV")),
            None
        );
        // 旧记录没有可信 qn 时仍按清理格式尾缀后的标签判断。
        let legacy_no_qn_suffix = vec![
            seg(100, 0, "2K 原画（高帧率 · HEVC） · FLV · H.264"),
            seg(130, 0, "2K 原画（高帧率 · HEVC） · HLS · H.265"),
        ];
        assert_eq!(
            resolve_clip_quality(&legacy_no_qn_suffix, 100, 160, None),
            Some("2K 原画（高帧率 · HEVC）".into())
        );
        let legacy_no_qn_mixed = vec![seg(100, 0, "蓝光 · FLV"), seg(130, 0, "超清 · HLS")];
        assert_eq!(
            resolve_clip_quality(&legacy_no_qn_mixed, 100, 160, Some("超清 · HLS")),
            None
        );
    }
}
