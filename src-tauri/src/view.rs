//! 观看端会话（M2）：每个槽位一条独立的「取流 → 转封装 → 本地 HTTP」管道。
//!
//! 关键约束（docs/19 §3.1）：
//! - 槽位之间不共享任何状态：关掉 A 的声音、切 B 的画质都不影响别人；
//! - 观看与录制是两条独立租约：本模块从不触碰 recorder；
//! - 每次（重）启动都用新的 session 目录，前端拿新 URL 重挂 hls，旧目录立刻删除。

pub(crate) mod selection;

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnirec_ipc::{QualityInfo, RoomRecord, ViewCodecSupport, ViewSlotInfo};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;

use crate::broker::StreamBroker;
use crate::danmaku::DanmakuHub;
use crate::error::AppError;
use crate::ffmpeg;
use crate::platform::{Codec, RoomRef, StreamCandidate, StreamFormat, StreamGroup};
use crate::process::{send_graceful, wait_exit};
use crate::proxy::media::MediaInput;
use crate::stream::StreamServer;

pub const EVENT_VIEW_CHANGED: &str = "view://changed";
pub const MAX_SLOTS: u8 = 4;

/// 轮询子进程退出的间隔。
const POLL: Duration = Duration::from_millis(500);
/// 从拉起 ffmpeg 到出现第一个分片的上限。
const READY_TIMEOUT: Duration = Duration::from_secs(12);
const RETRY_BASE: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(8);
const MAX_RETRIES: u32 = 10;
/// 停止时等待 ffmpeg flush 的上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// 起播超时的统一错误文案（与子进程提前退出严格区分）。
const READY_TIMEOUT_MESSAGE: &str = "起播超时（12 秒内没有输出分片）";
/// 首片 ready 只用于尽快交给播放器起播；连续有效播放的判定按 index.m3u8 实际新增分片累计，
/// 不用进程存活墙钟时间代替（进程挂住无新分片不能恢复预算）。
const STABLE_PLAYBACK_MS: u64 = 60_000;
/// 至少连续观察到多个媒体分片，避免单条异常 EXTINF 直接判稳定。
const STABLE_MIN_SEGMENTS: u32 = 2;
/// 稳定判定读取 index.m3u8 的低频间隔与单次读取上限（ffmpeg 产出 6 片滑窗清单很小）。
const STABILITY_READ_INTERVAL: Duration = Duration::from_secs(2);
const STABILITY_PLAYLIST_MAX_BYTES: usize = 16 * 1024;
/// 普通直连（仅虎牙）从 FFmpeg 日志明确识别到源站 HTTP 拒绝（401/403/412/429）时的默认冷却秒数。
const DIRECT_REJECTION_COOLDOWN: u64 = 30;
/// ffmpeg.log 尾行排查上限：最多 20 行 / 2 KiB。
const FFMPEG_LOG_TAIL_LINES: usize = 20;
const FFMPEG_LOG_TAIL_BYTES: usize = 2 * 1024;
/// 临时目录删除失败后的有界后台重试次数与间隔（Windows 在途 HTTP 句柄释放需要一点时间）。
const CLEANUP_RETRIES: usize = 8;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(200);
/// 等待原因（ViewSlotInfo.waitingReason）：双路等待网络恢复 / 等待用户修复代理配置或受限目标。
const WAITING_NETWORK: &str = "network_wait";
const WAITING_REPAIR: &str = "proxy_repair";
/// stderr 脱敏落盘限额：原始行长、落盘行长、日志文件上限、轮转保留尾行数、每秒写入行数。
const STDERR_RAW_LINE_MAX: usize = 2048;
const STDERR_LINE_MAX: usize = 512;
const STDERR_FILE_MAX: usize = 64 * 1024;
const STDERR_RING_LINES: usize = 64;
const STDERR_LINES_PER_SEC: usize = 40;
/// 进程退出后等待 stderr 排空任务收尾的上限；超时即中止读取，避免旧管道拖住目录清理。
const STDERR_JOIN_TIMEOUT: Duration = Duration::from_millis(800);

/// 等待方式：普通退避 / 双路等待网络 / 等待修复（无定时探测）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitMode {
    Backoff,
    Network,
    Repair,
    Source(Duration),
}

impl WaitMode {
    fn delay(self, attempts: u32) -> Option<Duration> {
        match self {
            Self::Repair => None,
            Self::Source(remaining) => Some(remaining.max(backoff(attempts))),
            _ => Some(backoff(attempts)),
        }
    }
}

fn view_revision(manager: &crate::proxy::ProxyManager, platform: &str) -> (u64, u64) {
    use crate::proxy::Purpose;
    (
        manager.wait_revision(platform, Purpose::Stream),
        manager.wait_revision(platform, Purpose::Media),
    )
}

/// 观看「最高可用」与「自动」共用的最高档哨兵；具体档位必须按当场清单解释。
const VIEW_QN_HIGHEST: u32 = crate::settings::RECORD_QN_HIGHEST;

/// 同场稳定基线与档位解释绑定的场次标记。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SceneStamp {
    generation: u64,
    started_at: Option<i64>,
}

/// 同场最高可用基线档位已经出现的确证失败；原因未知时为 Other。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BaselineFailure {
    Decode,
    UnsupportedCodec,
    Permission,
    Other,
}

impl BaselineFailure {
    fn rank(self) -> u8 {
        match self {
            Self::Decode => 3,
            Self::UnsupportedCodec => 2,
            Self::Permission => 1,
            Self::Other => 0,
        }
    }
}

fn scene_stamp(room_id: &str, started_at: Option<i64>) -> SceneStamp {
    SceneStamp {
        generation: crate::monitor::evidence::scene_generation(room_id),
        started_at,
    }
}

/// 播放管线模式与轻量回退边界常量（脱敏短码，供 IPC 与日志测量）。
pub(crate) const PLAYBACK_MODE_LIGHT_FLV: &str = "light_flv";
pub(crate) const PLAYBACK_MODE_LIGHT_HLS: &str = "light_hls";
pub(crate) const PLAYBACK_MODE_FFMPEG_HLS: &str = "ffmpeg_hls";
/// 单轮取流内最多允许的轻量→FFmpeg 自动回退次数，防止异常流反复闪切。
const MAX_LIGHT_FALLBACKS_PER_ROUND: usize = 2;

/// 单轮取流的轻量回退状态：同候选回退到 FFmpeg 后不再跳回轻量。
#[derive(Default)]
struct LightFallbackState {
    flv_capability_off: bool,
    hls_capability_off: bool,
    ffmpeg_only_candidates: std::collections::HashSet<String>,
    fallbacks_used: usize,
}

impl LightFallbackState {
    fn candidate_key(candidate: &StreamCandidate) -> String {
        format!(
            "{}|{}",
            candidate.format.as_str(),
            candidate.url.as_deref().unwrap_or("")
        )
    }

    fn is_forced_ffmpeg(&self, candidate: &StreamCandidate) -> bool {
        self.ffmpeg_only_candidates
            .contains(&Self::candidate_key(candidate))
    }

    fn can_fallback(&self) -> bool {
        self.fallbacks_used < MAX_LIGHT_FALLBACKS_PER_ROUND
    }

    fn record_fallback(&mut self, mode: &str, candidate: &StreamCandidate, reason: &str) -> bool {
        if !self.can_fallback() {
            return false;
        }
        self.fallbacks_used += 1;
        self.ffmpeg_only_candidates
            .insert(Self::candidate_key(candidate));
        if reason == "light_capability_failed" {
            if mode == PLAYBACK_MODE_LIGHT_FLV {
                self.flv_capability_off = true;
            } else if mode == PLAYBACK_MODE_LIGHT_HLS {
                self.hls_capability_off = true;
            }
        }
        true
    }
}

/// 校验前端上报的轻量回退原因短码，仅放行约定白名单。
fn parse_light_fallback_reason(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim() {
        "light_capability_failed" => Some("light_capability_failed"),
        "light_first_frame_failed" => Some("light_first_frame_failed"),
        "light_decode_failed" => Some("light_decode_failed"),
        "light_stream_error" => Some("light_stream_error"),
        _ => None,
    }
}

/// 判断某候选能否走浏览器轻量直播播放（不启动观看 FFmpeg、不持续切片落盘）。
fn desired_light_mode(
    format: StreamFormat,
    codec: Option<Codec>,
    support: &ViewCodecSupport,
    state: &LightFallbackState,
) -> Result<&'static str, &'static str> {
    match format {
        StreamFormat::Flv => {
            if state.flv_capability_off || support.mse_flv != Some(true) {
                return Err("capability_unsupported");
            }
            let mse_ok = match codec {
                Some(Codec::H264) => support.mse_h264 == Some(true),
                // mpegts.js 仅走 MSE hvc1，不能借原生 HLS 的 HEVC 能力。
                Some(Codec::H265) => support.mse_h265 == Some(true),
                Some(Codec::Av1) => support.mse_av1 == Some(true),
                Some(Codec::Aac) => return Err("format_unsupported"),
                Some(Codec::Unknown) | None => true,
            };
            if !mse_ok {
                return Err("capability_unsupported");
            }
            Ok(PLAYBACK_MODE_LIGHT_FLV)
        }
        StreamFormat::Hls => {
            if state.hls_capability_off || support.hls_light != Some(true) {
                return Err("capability_unsupported");
            }
            Ok(PLAYBACK_MODE_LIGHT_HLS)
        }
        StreamFormat::HttpTs | StreamFormat::Dash | StreamFormat::AudioOnly => {
            Err("format_unsupported")
        }
    }
}

/// 探测真实响应正文后再复核轻量模式（例如 `.flv` 候选实为 HLS 清单）。
fn resolved_light_mode(
    desired: &'static str,
    probed_is_playlist: bool,
    support: &ViewCodecSupport,
    state: &LightFallbackState,
) -> Result<&'static str, &'static str> {
    if desired == PLAYBACK_MODE_LIGHT_FLV && probed_is_playlist {
        if state.hls_capability_off || support.hls_light != Some(true) {
            return Err("capability_unsupported");
        }
        return Ok(PLAYBACK_MODE_LIGHT_HLS);
    }
    Ok(desired)
}

/// 轻量直播稳定判定：须已确认首帧且实际交付字节持续推进满 60 秒；连接挂住不推进。
#[derive(Default)]
struct LightPlaybackStability {
    last_bytes: u64,
    last_tick: Option<Instant>,
    active_ms: u64,
}

impl LightPlaybackStability {
    fn is_stable(&self) -> bool {
        self.active_ms >= STABLE_PLAYBACK_MS
    }

    fn observe(&mut self, bytes_delivered: u64, first_frame_confirmed: bool, now: Instant) {
        if self.is_stable() {
            return;
        }
        let advanced = bytes_delivered > self.last_bytes;
        if let Some(prev) = self.last_tick {
            if first_frame_confirmed && advanced {
                let delta = now.saturating_duration_since(prev).as_millis() as u64;
                self.active_ms = self.active_ms.saturating_add(delta.min(5_000));
            }
        }
        self.last_bytes = bytes_delivered;
        self.last_tick = Some(now);
    }
}

struct SlotState {
    view_generation: u64,
    status: String,
    session_id: Option<String>,
    dir: Option<PathBuf>,
    child: Option<Child>,
    /// 本代进程使用的受控媒体输入；必须在进程退出后再释放（RAII 活动统计由它管理）。
    media_input: Option<MediaInput>,
    /// 本代 stderr 持续排空任务；删会话目录前必须先收尾，避免 Windows 上句柄占用。
    log_task: Option<tokio::task::JoinHandle<()>>,
    url: Option<String>,
    requested_qn: u32,
    actual_qn: u32,
    quality: Option<String>,
    line: Option<String>,
    /// 用户手选的线路；None 表示自动挑
    preferred_line: Option<String>,
    error: Option<String>,
    /// 最近一次失败的结构化错误码（如 proxy_unavailable / proxy_config / ffmpeg_failed）。
    error_code: Option<String>,
    /// 当前等待原因；只在等待网络/修复期间有值。
    waiting_reason: Option<String>,
    /// 重连倒计时的目标时刻（epoch 毫秒）；不在等待重连时为 None。
    retry_at: Option<i64>,
    /// 每次切画质/重试自增；监督循环据此判断该重启了。
    generation: u64,
    closed: bool,
    /// 监督循环是否还在跑；retry 用它判断要不要另起一个。
    alive: bool,
    /// 最近一次已取到计划的当场画质清单；只保存在本槽位内存中。
    qualities: Vec<QualityInfo>,
    /// 当前 WebView 可播放编码能力；None/未知均按允许尝试处理。
    support: ViewCodecSupport,
    /// 最近一次显式带入的房间开播时间，用于识别换场。
    scene_started_at: Option<i64>,
    /// 当前媒体源唯一标识；没有已发布的源时为 None。
    source_generation: Option<String>,
    /// SOOP 授权只返回一条线路，直接沿用已选中的候选摘要，不保留取流地址。
    source_line: Option<omnirec_ipc::LineInfo>,
    /// 当前媒体源建立时的场次标记；换场后的旧源不能参与新场基线。
    source_scene: Option<SceneStamp>,
    /// 当前媒体源首帧已由播放器确认解码。
    source_first_frame: bool,
    /// 当前媒体源已经收到一次确证解码失败。
    source_failed: bool,
    /// 当前媒体源确证解码失败，等待监督/候选循环消费。
    decode_failure_pending: bool,
    /// 前端上报的轻量回退原因短码，等待监督/候选循环消费。
    light_fallback_pending: Option<&'static str>,
    /// 发布源时填写的完整平台名。是否已解码由 source_first_frame 单独记录。
    actual_label: Option<String>,
    /// 手选档位的完整平台名，最高可用确认降档时为此前稳定档名。
    target_label: Option<String>,
    /// same / lower / higher / unknown。
    quality_relation: Option<String>,
    /// unsupported_codec / unavailable / permission / decode_failed / line_fallback。
    quality_reason: Option<String>,
    actual_codec: Option<String>,
    actual_format: Option<String>,
    playback_mode: Option<String>,
    stream_shared: Option<bool>,
    fallback_reason: Option<String>,
    /// 最高可用模式在同场、同一观看目标下已稳定播放的最高档位。
    baseline_qn: Option<u32>,
    /// 该稳定基线档位当时的完整平台名；仅在确有首帧确认的稳定记录时保存。
    baseline_label: Option<String>,
    baseline_scene: Option<SceneStamp>,
    baseline_failure: Option<BaselineFailure>,
}

impl SlotState {
    fn new(qn: u32) -> Self {
        // 一次打开一个标识，不能沿用换源时会变化的 source_generation。
        static NEXT_VIEW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            view_generation: NEXT_VIEW.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            status: "starting".into(),
            session_id: None,
            dir: None,
            child: None,
            media_input: None,
            log_task: None,
            url: None,
            requested_qn: qn,
            actual_qn: 0,
            quality: None,
            line: None,
            preferred_line: None,
            error: None,
            error_code: None,
            waiting_reason: None,
            retry_at: None,
            generation: 0,
            closed: false,
            alive: false,
            qualities: Vec::new(),
            support: ViewCodecSupport::default(),
            scene_started_at: None,
            source_generation: None,
            source_line: None,
            source_scene: None,
            source_first_frame: false,
            source_failed: false,
            decode_failure_pending: false,
            light_fallback_pending: None,
            actual_label: None,
            target_label: None,
            quality_relation: None,
            quality_reason: None,
            actual_codec: None,
            actual_format: None,
            playback_mode: None,
            stream_shared: None,
            fallback_reason: None,
            baseline_qn: None,
            baseline_label: None,
            baseline_scene: None,
            baseline_failure: None,
        }
    }

    fn claim_supervisor(&mut self) -> bool {
        if self.closed || self.alive {
            return false;
        }
        self.alive = true;
        true
    }

    /// 监督循环已退出且槽位未关闭时，重置为可重新拉起的状态。
    fn revive_dead_slot(&mut self) -> bool {
        if self.alive || self.closed {
            return false;
        }
        self.generation += 1;
        self.status = "starting".into();
        self.error = None;
        self.error_code = None;
        self.waiting_reason = None;
        self.retry_at = None;
        self.clear_source_result();
        true
    }

    /// 测试用旧入口：等价于无结构化错误码的普通退避失败。
    #[cfg(test)]
    fn publish_failure(&mut self, generation: u64, attempts: u32, message: &str) -> bool {
        self.publish_failure_detailed(generation, attempts, None, message, WaitMode::Backoff)
    }

    /// 发布一次失败：已关闭、监督器已退出或旧代次的回包直接忽略；修复等待不设重试次数与定时器，
    /// 网络等待与普通退避共享有界次数，耗尽后进入手动重试终态且不再被订阅唤醒。
    fn publish_failure_detailed(
        &mut self,
        generation: u64,
        attempts: u32,
        code: Option<&'static str>,
        message: &str,
        mode: WaitMode,
    ) -> bool {
        if self.closed || !self.alive || self.generation != generation {
            return false;
        }
        self.error = Some(message.into());
        self.error_code = code.map(str::to_string);
        if mode == WaitMode::Repair {
            self.status = "reconnecting".into();
            self.waiting_reason = Some(WAITING_REPAIR.into());
            self.retry_at = None;
            return true;
        }
        if attempts > MAX_RETRIES {
            self.status = "error".into();
            self.waiting_reason = None;
            self.retry_at = None;
            self.alive = false;
        } else {
            self.status = "reconnecting".into();
            self.waiting_reason = (mode == WaitMode::Network).then(|| WAITING_NETWORK.to_string());
            self.retry_at = mode
                .delay(attempts)
                .map(|d| crate::clock::now_ms() + d.as_millis() as i64);
        }
        true
    }

    fn info(&self, slot: u8, room_id: &str) -> ViewSlotInfo {
        ViewSlotInfo {
            slot,
            room_id: room_id.to_string(),
            view_generation: Some(self.view_generation.to_string()),
            status: self.status.clone(),
            url: self.url.clone(),
            requested_qn: self.requested_qn,
            actual_qn: self.actual_qn,
            quality: self.quality.clone(),
            line: self.line.clone(),
            preferred_line: self.preferred_line.clone(),
            error: self.error.clone(),
            retry_at: self.retry_at,
            error_code: self.error_code.clone(),
            waiting_reason: self.waiting_reason.clone(),
            source_generation: self.source_generation.clone(),
            source_options: self
                .source_line
                .as_ref()
                .map(|line| omnirec_ipc::StreamOptions {
                    qualities: self.qualities.clone(),
                    lines: vec![line.clone()],
                }),
            actual_label: self.actual_label.clone(),
            target_label: self.target_label.clone(),
            quality_relation: self.quality_relation.clone(),
            quality_reason: self.quality_reason.clone(),
            actual_codec: self.actual_codec.clone(),
            actual_format: self.actual_format.clone(),
            playback_mode: self.playback_mode.clone(),
            stream_shared: self.stream_shared,
            fallback_reason: self.fallback_reason.clone(),
        }
    }

    fn clear_source_result(&mut self) {
        self.source_generation = None;
        self.source_line = None;
        self.source_scene = None;
        self.source_first_frame = false;
        self.source_failed = false;
        self.decode_failure_pending = false;
        self.light_fallback_pending = None;
        self.actual_qn = 0;
        self.quality = None;
        self.line = None;
        self.actual_label = None;
        self.quality_relation = None;
        self.quality_reason = None;
        self.actual_codec = None;
        self.actual_format = None;
        self.playback_mode = None;
        self.stream_shared = None;
        self.fallback_reason = None;
    }

    fn reset_baseline(&mut self) {
        self.baseline_qn = None;
        self.baseline_label = None;
        self.baseline_scene = None;
        self.baseline_failure = None;
    }

    fn can_continue(&self, generation: u64) -> bool {
        !self.closed && self.generation == generation
    }

    fn scene_stamp(&self, room_id: &str) -> SceneStamp {
        scene_stamp(room_id, self.scene_started_at)
    }

    fn observe_scene(&mut self, room_id: &str, started_at: Option<i64>) -> SceneStamp {
        if let Some(started_at) = started_at {
            self.scene_started_at = Some(match self.scene_started_at {
                Some(current) => current.max(started_at),
                None => started_at,
            });
        }
        let scene = self.scene_stamp(room_id);
        self.refresh_baseline_scene(scene);
        scene
    }

    fn refresh_baseline_scene(&mut self, scene: SceneStamp) {
        if (self.baseline_qn.is_some()
            || self.baseline_label.is_some()
            || self.baseline_scene.is_some()
            || self.baseline_failure.is_some())
            && self.baseline_scene != Some(scene)
        {
            self.reset_baseline();
        }
    }

    fn mark_baseline_failure(&mut self, failure: BaselineFailure) {
        let next = match self.baseline_failure {
            Some(current) if current.rank() >= failure.rank() => current,
            _ => failure,
        };
        self.baseline_failure = Some(next);
    }

    fn record_stable_playback(
        &mut self,
        platform: &str,
        qualities: &[QualityInfo],
        qn: u32,
        scene: SceneStamp,
    ) {
        if self
            .source_scene
            .or(self.baseline_scene)
            .is_some_and(|source_scene| source_scene != scene)
        {
            self.refresh_baseline_scene(scene);
            return;
        }
        if self.requested_qn != VIEW_QN_HIGHEST || qn == 0 || qn == VIEW_QN_HIGHEST {
            return;
        }
        self.refresh_baseline_scene(scene);
        let label = self
            .actual_label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string);
        let Some(baseline) = self.baseline_qn else {
            self.baseline_qn = Some(qn);
            self.baseline_label = label;
            self.baseline_scene = Some(scene);
            self.baseline_failure = None;
            return;
        };
        match crate::platform::compare_quality(platform, qualities, qn, baseline) {
            Some(Ordering::Greater) => {
                self.baseline_qn = Some(qn);
                self.baseline_label = label;
                self.baseline_scene = Some(scene);
                self.baseline_failure = None;
            }
            Some(Ordering::Equal) => {
                self.baseline_scene = Some(scene);
                if label.is_some() {
                    self.baseline_label = label;
                }
                self.baseline_failure = None;
            }
            _ => {}
        }
    }

    fn note_baseline_candidate_failure(
        &mut self,
        platform: &str,
        qualities: &[QualityInfo],
        qn: u32,
        failure: BaselineFailure,
        scene: SceneStamp,
    ) {
        if self
            .source_scene
            .is_some_and(|source_scene| source_scene != scene)
        {
            self.refresh_baseline_scene(scene);
            return;
        }
        if self.requested_qn != VIEW_QN_HIGHEST {
            return;
        }
        self.refresh_baseline_scene(scene);
        let Some(baseline) = self.baseline_qn else {
            return;
        };
        if same_quality_tier(platform, qualities, baseline, qn) {
            self.mark_baseline_failure(failure);
        }
    }

    fn relation_for(&self, platform: &str, qualities: &[QualityInfo], actual_qn: u32) -> String {
        if actual_qn == 0 {
            return "unknown".into();
        }
        if self.requested_qn == 0 || self.requested_qn == VIEW_QN_HIGHEST {
            if self.requested_qn == VIEW_QN_HIGHEST && self.baseline_failure.is_some() {
                if let Some(baseline) = self.baseline_qn {
                    if crate::platform::compare_quality(platform, qualities, baseline, actual_qn)
                        == Some(Ordering::Greater)
                    {
                        return "lower".into();
                    }
                }
            }
            return "same".into();
        }
        selection::relation(platform, qualities, self.requested_qn, actual_qn).to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_source(
        &mut self,
        platform: &str,
        candidate: &StreamCandidate,
        group: &StreamGroup,
        qualities: &[QualityInfo],
        support: &ViewCodecSupport,
        decode_failed_qns: &[u32],
        scene: SceneStamp,
        source_generation: String,
        url: String,
    ) {
        self.url = Some(url);
        self.status = "playing".into();
        self.error = None;
        self.error_code = None;
        self.waiting_reason = None;
        self.retry_at = None;
        self.source_generation = Some(source_generation);
        self.source_line = (platform == crate::platform::soop::ID)
            .then(|| crate::commands::watch_line_info(group, candidate, qualities));
        self.source_scene = Some(scene);
        self.source_first_frame = false;
        self.source_failed = false;
        self.decode_failure_pending = false;
        self.light_fallback_pending = None;
        let actual_qn = actual_qn(candidate);
        self.actual_qn = actual_qn;
        self.quality = Some(candidate.name.clone());
        self.line = Some(group.name.clone());
        self.refresh_baseline_scene(scene);
        if self.requested_qn == VIEW_QN_HIGHEST {
            if let Some(baseline) = self.baseline_qn {
                if let Some(quality) = qualities.iter().find(|quality| quality.qn == baseline) {
                    if selection::unsupported(quality, support) {
                        self.mark_baseline_failure(BaselineFailure::UnsupportedCodec);
                    } else if quality.unavailable_reason.as_deref() == Some("permission") {
                        self.mark_baseline_failure(BaselineFailure::Permission);
                    }
                }
                if matches!(
                    crate::platform::compare_quality(platform, qualities, actual_qn, baseline),
                    Some(Ordering::Greater | Ordering::Equal)
                ) {
                    self.baseline_failure = None;
                }
            }
        }
        let relation = self.relation_for(platform, qualities, actual_qn);
        let target_quality = if self.requested_qn == 0 || self.requested_qn == VIEW_QN_HIGHEST {
            None
        } else {
            qualities
                .iter()
                .find(|quality| quality.qn == self.requested_qn)
        };
        let target_label = if self.requested_qn == VIEW_QN_HIGHEST && relation == "lower" {
            self.baseline_label
                .as_deref()
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
        } else {
            target_quality.and_then(quality_display_name)
        };
        self.target_label = target_label;
        let reason = quality_reason(
            platform,
            qualities,
            support,
            &QualityReasonContext {
                target: self.requested_qn,
                actual_qn,
                relation: &relation,
                preferred_line: self.preferred_line.as_deref(),
                actual_line: &group.name,
                decode_failed_qns,
                baseline_failure: self.baseline_failure,
            },
        );
        self.actual_label = Some(candidate_label(candidate));
        self.actual_codec = candidate_codec_short(candidate);
        self.actual_format = Some(candidate.format.as_str().to_string());
        self.quality_relation = Some(relation);
        self.quality_reason = reason.map(str::to_string);
    }

    fn apply_playback_feedback(
        &mut self,
        platform: &str,
        room_id: &str,
        source_generation: &str,
        decoded: bool,
        fallback_reason: Option<&str>,
    ) -> bool {
        if self.closed || self.source_generation.as_deref() != Some(source_generation) {
            return false;
        }
        if decoded {
            if self.source_failed || self.source_first_frame {
                return false;
            }
            self.source_first_frame = true;
            return true;
        }
        if self.source_failed {
            return false;
        }
        // 仅轻量模式接受受控回退短码；FFmpeg 模式忽略轻量短码并沿用原解码失败语义。
        if let Some(parsed) = parse_light_fallback_reason(fallback_reason) {
            if matches!(
                self.playback_mode.as_deref(),
                Some(PLAYBACK_MODE_LIGHT_FLV | PLAYBACK_MODE_LIGHT_HLS)
            ) {
                self.source_failed = true;
                self.light_fallback_pending = Some(parsed);
                return true;
            }
        }
        self.source_failed = true;
        self.decode_failure_pending = true;
        let scene = self.scene_stamp(room_id);
        let same_scene = self
            .source_scene
            .is_none_or(|source_scene| source_scene == scene);
        self.refresh_baseline_scene(scene);
        let source_qn = self.actual_qn;
        let baseline_failed = same_scene
            && self.requested_qn == VIEW_QN_HIGHEST
            && self.baseline_qn.is_some_and(|baseline| {
                same_quality_tier(platform, &self.qualities, baseline, source_qn)
            });
        if baseline_failed {
            self.mark_baseline_failure(BaselineFailure::Decode);
        }
        true
    }

    fn publish_terminal_failure(
        &mut self,
        generation: u64,
        code: Option<&'static str>,
        message: &str,
    ) -> bool {
        if self.closed || !self.alive || self.generation != generation {
            return false;
        }
        self.clear_source_result();
        self.status = "error".into();
        self.error = Some(message.to_string());
        self.error_code = code.map(str::to_string);
        self.waiting_reason = None;
        self.retry_at = None;
        self.alive = false;
        true
    }
}

/// `replace` 命中同房间时的状态迁移：活槽保持幂等，死槽复活并需要重新拉起监督器。
fn prepare_same_room_replace(state: &mut SlotState) -> bool {
    state.revive_dead_slot()
}

/// `set_line` 的状态迁移：`None` 表示同线路且保持幂等无需重启；
/// `Some(needs_spawn)` 表示参数已变更或死槽已复活，按需拉起监督器。
fn prepare_line_update(state: &mut SlotState, line: Option<String>) -> Option<bool> {
    if state.preferred_line == line {
        return state.revive_dead_slot().then_some(true);
    }
    state.preferred_line = line;
    state.generation += 1;
    state.status = "starting".into();
    state.error = None;
    state.error_code = None;
    state.waiting_reason = None;
    state.retry_at = None;
    state.clear_source_result();
    state.reset_baseline();
    Some(!state.alive)
}

struct Slot {
    room: RoomRecord,
    state: Mutex<SlotState>,
    changed: tokio::sync::Notify,
    cleanup: tokio::sync::Mutex<()>,
}

impl Slot {
    fn new(room: RoomRecord) -> Self {
        let mut state = SlotState::new(room.view_qn);
        state.scene_started_at = room.started_at;
        Self {
            state: Mutex::new(state),
            changed: tokio::sync::Notify::new(),
            cleanup: tokio::sync::Mutex::new(()),
            room,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().expect("观看状态被污染")
    }

    fn info(&self, slot: u8) -> ViewSlotInfo {
        self.lock().info(slot, &self.room.id)
    }
}

/// 一条管道走完之后的结果，决定监督循环的下一步。
/// 槽位放弃重连时播报一次：前端据此弹系统通知（观看失败）。
/// 代理类错误由代理状态与汇总通知负责，这里不额外播报，只在非代理错误时调用。
fn notify_failure(app: &AppHandle, room: &RoomRecord, detail: &str, code: Option<&'static str>) {
    if room.platform == "soop" && code == Some("soop_login") && crate::soop_auth::account_blocked()
    {
        return; // The shared account check owns the expiry notification.
    }
    let detail = sanitize_log_line(detail);
    let notice = omnirec_ipc::AppNotice {
        kind: "view_failed".into(),
        room_id: room.id.clone(),
        host_name: room.host_name.clone(),
        detail: Some(detail.clone()),
        suppress: false,
        code: code.map(str::to_string),
        ..Default::default()
    };
    tracing::warn!(room_id = %room.id, room = %room.host_name, detail = %detail, "观看失败，通知前端");
    if let Err(err) = app.emit(crate::recorder::EVENT_APP_NOTICE, notice) {
        tracing::warn!(room_id = %room.id, error = %err, "观看失败通知发送失败");
    }
}

enum Cycle {
    /// 用户关掉了槽位
    Closed,
    /// 画质/线路变了，立刻用新参数重启
    Restart,
    /// 播放器确认当前候选无法解码，需要回收后在同一候选预算内换下一个
    DecodeFailed,
    /// 轻量播放失败/能力不足/首帧失败，需要有界回退到观看 FFmpeg
    LightFallback(&'static str),
    /// ffmpeg 或共享上游退出了，需要重连；`stable` 表示实际连续有效播放已满足稳定门槛
    Exited { stable: bool },
}

/// 一次成功起播的媒体最后正常退出，交回外层沿用原断流处理路径。
enum StartOutcome {
    Exited { stable: bool },
}

/// 一轮取流的结果：槽位已换代/关闭需回到外层重新读取，或者本轮失败进入等待。
enum RoundResult {
    Restart,
    Failed(RoundFailure),
}

/// 本轮失败的结构化证据；code 来自 MediaInput.failure() 或 AppError::Platform。
#[derive(Debug, Clone)]
struct RoundFailure {
    code: Option<&'static str>,
    message: String,
    /// 需要用户处理授权或解码问题时，等待手动操作，不自动重试。
    terminal: bool,
}

impl RoundFailure {
    fn from_error(err: &AppError) -> Self {
        let code = match err {
            AppError::Platform { code, .. } => Some(*code),
            other => Some(other.code()),
        };
        Self {
            code,
            message: sanitize_log_line(&err.localized_message()),
            // Wait for explicit user action instead of retrying a restricted room in the background.
            terminal: code == Some("soop_storage")
                || code.is_some_and(crate::platform::soop::access::is_restriction),
        }
    }

    fn start_candidate_failure(
        &mut self,
        input_code: Option<&'static str>,
        controlled: bool,
        early_exit: bool,
    ) -> bool {
        let Some(code) =
            input_code.or_else(|| (controlled && early_exit).then_some("media_start_failed"))
        else {
            return false;
        };
        self.code = Some(code);
        controlled && crate::broker::is_candidate_start_failure(code)
    }

    fn stale() -> Self {
        Self {
            code: Some("proxy_stale"),
            message: crate::i18n::text(
                "媒体线路已变更，需要重新取流",
                "The media route changed; a new stream request is required.",
            )
            .to_owned(),
            terminal: false,
        }
    }

    fn interrupted() -> Self {
        Self {
            code: Some("stream_interrupted"),
            message: crate::i18n::text("直播流已中断", "The live stream was interrupted.")
                .to_owned(),
            terminal: false,
        }
    }
}

/// 一轮内最多允许一次安全换线的可重建临时故障。
fn is_rebuildable(code: Option<&str>) -> bool {
    matches!(code, Some("proxy_retry") | Some("proxy_stale"))
}

/// 本轮是否还能为可重建临时网络故障换线：同一轮已换过一次就不再换，直接按本轮失败计数。
fn should_switch_round(code: Option<&str>, already_switched: bool) -> bool {
    !already_switched && is_rebuildable(code)
}

/// 一次观看可以跨越多次授权变更。每个新身份只自动复核一次，避免对失效输入反复取流。
fn claim_soop_recheck(last: &mut Option<u64>, identity: u64) -> bool {
    last.replace(identity) != Some(identity)
}

/// 代理类失败由代理状态与汇总通知覆盖，view 不再额外发 view_failed。
fn is_proxy_error(code: Option<&str>) -> bool {
    matches!(code, Some(code) if code.starts_with("proxy_"))
}

/// 配置错误与明确目标限制进入无定时探测的修复等待；双路/临时网络故障有限等待网络；其余沿用退避。
fn wait_mode_for(code: Option<&str>) -> WaitMode {
    match code {
        Some("proxy_config") | Some("proxy_restricted") => WaitMode::Repair,
        Some("proxy_unavailable") | Some("proxy_retry") | Some("proxy_stale") => WaitMode::Network,
        _ => WaitMode::Backoff,
    }
}

/// 观看重试计数：仅在换代或真正持续有效播放后清零；首片 ready、订阅提前唤醒与同代重取不重置次数。
#[derive(Default)]
struct RetryTracker {
    generation: Option<u64>,
    attempts: u32,
    consecutive_stream_ends: usize,
}

impl RetryTracker {
    /// 进入一轮：新代次返回 `false`（初次取流可用缓存），同代后续轮次返回 `true`（重取，fresh=true）。
    fn enter_round(&mut self, generation: u64) -> bool {
        if self.generation != Some(generation) {
            *self = Self {
                generation: Some(generation),
                ..Self::default()
            };
            false
        } else {
            true
        }
    }

    /// 首片 ready 只允许起播，不能清空此前累计的失败次数；稳定门槛由调用方按实际媒体分片输出判定。
    fn note_stable_playback(&mut self) {
        self.attempts = 0;
        self.consecutive_stream_ends = 0;
    }

    // 只在虎牙自动选线的连续流中断时轮换。平台拒绝、代理和解析失败不触发换线。
    fn note_stream_end(&mut self, platform: &str, code: Option<&str>) {
        if platform == "huya" && matches!(code, Some("ffmpeg_failed" | "stream_interrupted")) {
            self.consecutive_stream_ends += 1;
        } else {
            self.consecutive_stream_ends = 0;
        }
    }

    fn note_failure(&mut self) -> u32 {
        self.attempts = self.attempts.saturating_add(1);
        self.attempts
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }
}

enum StartFailure {
    /// 槽位已关闭或代次已变更：不能发布失败，也不能继续换线重试。
    Cancelled,
    Failed(RoundFailure),
}

pub struct ViewManager {
    root: PathBuf,
    server: Arc<StreamServer>,
    slots: Mutex<HashMap<u8, Arc<Slot>>>,
    /// 已摘除槽位的后台收尾任务；退出时要等它们把 FFmpeg/缓存目录收干净。
    teardowns: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// 串行化 open：StrictMode 下同一个 effect 会跑两遍，并发 open 会占掉两个格子。
    closed: tokio::sync::Mutex<bool>,
    /// 弹幕扇出：槽位存在期间持有引用，关掉最后一个消费者才断 WS。
    danmaku: Arc<DanmakuHub>,
}

/// 有界重试删除：按 `attempts` 次、间隔 `delay` 调用 `attempt`，NotFound 视为已删净。
async fn retry_remove_dir<F, Fut>(
    dir: &Path,
    attempts: usize,
    delay: Duration,
    mut attempt: F,
) -> std::io::Result<()>
where
    F: FnMut(&Path) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    let mut last_error = None;
    for _ in 0..attempts {
        tokio::time::sleep(delay).await;
        match attempt(dir).await {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("没有执行目录清理重试")))
}

/// 立即尝试删除一次目录；成功返回。失败时在后台做有界重试，不阻塞切窗响应。
async fn cleanup_dir(dir: PathBuf, context: &'static str) {
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::debug!(
                context,
                dir = %dir.display(),
                error = %err,
                "删除临时目录失败，转后台有限重试"
            );
            tokio::spawn(async move {
                let target = dir.clone();
                let result =
                    retry_remove_dir(&target, CLEANUP_RETRIES, CLEANUP_RETRY_DELAY, |path| {
                        let path = path.to_path_buf();
                        async move { tokio::fs::remove_dir_all(path).await }
                    })
                    .await;
                if let Err(err) = result {
                    tracing::debug!(
                        context,
                        dir = %dir.display(),
                        error = %err,
                        "重试删除临时目录仍失败"
                    );
                }
            });
        }
    }
}

impl ViewManager {
    pub fn new(root: PathBuf, server: Arc<StreamServer>, danmaku: Arc<DanmakuHub>) -> Arc<Self> {
        Arc::new(Self {
            root,
            server,
            slots: Mutex::new(HashMap::new()),
            teardowns: Mutex::new(Vec::new()),
            closed: tokio::sync::Mutex::new(false),
            danmaku,
        })
    }

    pub fn snapshot(&self) -> Vec<ViewSlotInfo> {
        let slots = self.slots.lock().expect("观看槽位被污染");
        let mut list: Vec<(u8, ViewSlotInfo)> = slots
            .iter()
            .map(|(slot, handle)| (*slot, handle.info(*slot)))
            .collect();
        list.sort_by_key(|(slot, _)| *slot);
        list.into_iter().map(|(_, info)| info).collect()
    }

    /// 打开一个房间到空闲槽位；同一房间已开时只返回现有槽位，不重复建会话。
    pub async fn open(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        room: &RoomRecord,
        support: Option<ViewCodecSupport>,
    ) -> Result<ViewSlotInfo, AppError> {
        let _gate = self.admit_open().await?;
        if let Some((slot, handle)) = self.find_by_room(&room.id) {
            {
                let mut state = handle.lock();
                if let Some(support) = &support {
                    state.support = support.clone();
                }
                state.observe_scene(&handle.room.id, room.started_at);
                if state.alive {
                    tracing::debug!(room_id = %room.id, slot, "观看已在运行，复用现有槽位");
                    return Ok(state.info(slot, &handle.room.id));
                }
                state.clear_source_result();
            }
            tracing::info!(room_id = %room.id, slot, "观看槽位已退出，重新拉起监督循环");
            // 上次失败的槽位：重新拉起，而不是再占一个格子。
            self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
            return Ok(handle.info(slot));
        }

        let (slot, handle) = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            let slot = (0..MAX_SLOTS)
                .find(|index| !slots.contains_key(index))
                .ok_or_else(|| {
                    tracing::warn!(room_id = %room.id, "观看被拒绝：槽位已满");
                    AppError::User("观看槽位已满（最多同时看 4 路）".into())
                })?;
            let handle = Arc::new(Slot::new(room.clone()));
            if let Some(support) = &support {
                handle.lock().support = support.clone();
            }
            slots.insert(slot, handle.clone());
            (slot, handle)
        };

        // 先占住弹幕引用再起管道：这样弹幕能覆盖到第一帧，而不是等 ffmpeg 就绪。
        let generation = handle.lock().view_generation;
        if crate::danmaku::supports(room) {
            self.danmaku.retain(room, Some(generation));
        }
        self.emit(app);
        tracing::info!(room_id = %room.id, room = %room.host_name, slot, "打开观看");
        self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
        Ok(handle.info(slot))
    }

    /// 原子替换某个槽位的房间：停旧起新只广播一次，不出现「关掉再打开」的中间态。
    pub async fn replace(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        room: &RoomRecord,
        support: Option<ViewCodecSupport>,
    ) -> Result<ViewSlotInfo, AppError> {
        if slot >= MAX_SLOTS {
            return Err(AppError::User(format!(
                "观看槽位超出范围（最多同时看 {MAX_SLOTS} 路）"
            )));
        }
        let _gate = self.admit_open().await?;
        // 同一房间已经在别的槽位：先摘掉旧的，避免一个房间起两条管道。
        if let Some((other, handle)) = self.find_by_room(&room.id) {
            if other != slot {
                self.detach(app, other, &handle);
            }
        }
        let old = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.remove(&slot)
        };
        if let Some(old) = old {
            if old.room.id == room.id {
                self.slots
                    .lock()
                    .expect("观看槽位被污染")
                    .insert(slot, old.clone());
                let needs_spawn = {
                    let mut state = old.lock();
                    if let Some(support) = &support {
                        state.support = support.clone();
                    }
                    state.observe_scene(&old.room.id, room.started_at);
                    if !prepare_same_room_replace(&mut state) {
                        tracing::debug!(room_id = %room.id, slot, "观看替换目标与当前一致，保持原槽位");
                        return Ok(state.info(slot, &old.room.id));
                    }
                    old.changed.notify_one();
                    tracing::info!(room_id = %room.id, slot, "观看槽位已退出，替换时重新拉起监督循环");
                    true
                };
                self.emit(app);
                if needs_spawn {
                    self.restart_supervisor(app, broker, slot, old.clone(), room.clone());
                }
                return Ok(old.info(slot));
            }
            tracing::info!(room_id = %old.room.id, slot, "观看替换：摘掉旧房间");
            self.detach(app, slot, &old);
        }

        let handle = Arc::new(Slot::new(room.clone()));
        if let Some(support) = &support {
            handle.lock().support = support.clone();
        }
        self.slots
            .lock()
            .expect("观看槽位被污染")
            .insert(slot, handle.clone());
        let generation = handle.lock().view_generation;
        if crate::danmaku::supports(room) {
            self.danmaku.retain(room, Some(generation));
        }
        self.emit(app);
        tracing::info!(room_id = %room.id, room = %room.host_name, slot, "替换观看槽位");
        self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
        Ok(handle.info(slot))
    }

    /// 停掉一个槽位：从表里摘除、释放弹幕、通知监督循环退出，收尾放到后台。
    fn detach(
        self: &Arc<Self>,
        _app: &AppHandle,
        slot: u8,
        handle: &Arc<Slot>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        tracing::debug!(room_id = %handle.room.id, slot, "摘除观看槽位并排后台收尾");
        self.slots.lock().expect("观看槽位被污染").remove(&slot);
        let generation = handle.lock().view_generation;
        if crate::danmaku::supports(&handle.room) {
            self.danmaku.release(&handle.room.id, Some(generation));
        }
        {
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        let manager = self.clone();
        let handle = handle.clone();
        let (done, completion) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = manager.teardown(&handle).await;
            let _ = done.send(());
        });
        let mut tasks = self.teardowns.lock().expect("观看收尾任务表被污染");
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
        completion
    }

    pub async fn close(self: &Arc<Self>, app: &AppHandle, slot: u8) -> Result<(), AppError> {
        let _gate = self.closed.lock().await;
        let handle = self.slots.lock().expect("观看槽位被污染").remove(&slot);
        if let Some(handle) = handle {
            let completion = self.detach(app, slot, &handle);
            self.emit(app);
            drop(_gate);
            completion
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    /// 切换某槽位的画质。只影响这个槽位的租约，录制侧完全不受影响。
    pub fn set_quality(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        qn: u32,
        support: Option<ViewCodecSupport>,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        let needs_spawn = {
            let mut state = handle.lock();
            if let Some(support) = &support {
                state.support = support.clone();
            }
            if state.requested_qn == qn {
                // 监督循环已经退出时允许用同一个档位重新拉起，不再静默返回错误态。
                if state.alive || state.closed {
                    return Ok(state.info(slot, &handle.room.id));
                }
                state.generation += 1;
                handle.changed.notify_one();
                state.status = "starting".into();
                state.error = None;
                state.error_code = None;
                state.waiting_reason = None;
                state.retry_at = None;
                state.clear_source_result();
                true
            } else {
                tracing::info!(slot, room_id = %handle.room.id, from = state.requested_qn, to = qn, "切换观看画质");
                state.requested_qn = qn;
                state.generation += 1;
                handle.changed.notify_one();
                state.status = "starting".into();
                state.error = None;
                state.error_code = None;
                state.waiting_reason = None;
                state.retry_at = None;
                state.clear_source_result();
                state.reset_baseline();
                let target_label = target_label_for(&state.qualities, qn);
                state.target_label = target_label;
                !state.alive
            }
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 切换某槽位使用的线路。None 表示回到自动挑线路。
    pub fn set_line(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        line: Option<String>,
        support: Option<ViewCodecSupport>,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        let needs_spawn = {
            let mut state = handle.lock();
            if let Some(support) = &support {
                state.support = support.clone();
            }
            let changed = state.preferred_line != line;
            match prepare_line_update(&mut state, line) {
                None => return Ok(state.info(slot, &handle.room.id)),
                Some(needs_spawn) => {
                    if changed {
                        tracing::info!(slot, room_id = %handle.room.id, line = ?state.preferred_line, "切换观看线路");
                    } else {
                        tracing::info!(slot, room_id = %handle.room.id, "观看槽位已退出，重新拉起监督循环");
                    }
                    handle.changed.notify_one();
                    needs_spawn
                }
            }
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 失败后手动重试：监督循环已经退出就重新拉起，否则只让它按新参数重启。
    pub async fn retry(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        support: Option<ViewCodecSupport>,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        tracing::info!(slot, room_id = %handle.room.id, "手动重试观看");
        broker.prepare_view_retry(&room_ref(&handle.room));
        let needs_spawn = {
            let mut state = handle.lock();
            if let Some(support) = &support {
                state.support = support.clone();
            }
            state.generation += 1;
            handle.changed.notify_one();
            state.error = None;
            state.error_code = None;
            state.waiting_reason = None;
            state.retry_at = None;
            state.status = "starting".into();
            state.clear_source_result();
            !state.alive
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 播放器首帧确认、确证解码失败或轻量回退反馈：绑定槽位、房间和当前媒体源代次。
    pub fn playback_feedback(
        &self,
        slot: u8,
        room_id: &str,
        source_generation: &str,
        decoded: bool,
        reason: Option<&str>,
    ) -> bool {
        if source_generation.trim().is_empty() {
            return false;
        }
        let handle = {
            let slots = self.slots.lock().expect("观看槽位被污染");
            slots.get(&slot).cloned()
        };
        let Some(handle) = handle else {
            return false;
        };
        if handle.room.id != room_id {
            return false;
        }
        let accepted = {
            let mut state = handle.lock();
            let platform = handle.room.platform.clone();
            state.apply_playback_feedback(&platform, room_id, source_generation, decoded, reason)
        };
        if accepted && !decoded {
            handle.changed.notify_one();
        }
        accepted
    }

    /// 房间被删除时，把占用它的槽位一起关掉。
    /// 持 `closed` 锁核对 `handle.room.id == room_id` 后再摘除，避免并发替换关错新房间。
    pub async fn close_room(self: &Arc<Self>, app: &AppHandle, room_id: &str) {
        let _gate = self.closed.lock().await;
        let matched: Vec<(u8, Arc<Slot>)> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            let keys: Vec<u8> = slots
                .iter()
                .filter(|(_, handle)| handle.room.id == room_id)
                .map(|(slot, _)| *slot)
                .collect();
            keys.into_iter()
                .filter_map(|slot| slots.remove(&slot).map(|handle| (slot, handle)))
                .collect()
        };
        if matched.is_empty() {
            return;
        }
        tracing::info!(room_id, slots = matched.len(), "房间已删除，关闭其观看槽位");
        let completions: Vec<_> = matched
            .into_iter()
            .map(|(slot, handle)| self.detach(app, slot, &handle))
            .collect();
        self.emit(app);
        drop(_gate);
        for completion in completions {
            let _ = completion.await;
        }
    }

    /// 切走观看页：停掉所有转封装与分片缓存，但不动房间与布局（前端持久化）。
    /// 与 open/replace 共用锁，快速来回切 Tab 也不会把新旧会话搅在一起。
    pub async fn suspend_all(self: &Arc<Self>, app: &AppHandle) {
        let _gate = self.closed.lock().await;
        let handles: Vec<Arc<Slot>> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.drain().map(|(_, handle)| handle).collect()
        };
        if handles.is_empty() {
            tracing::debug!("离开观看页：没有需要收尾的槽位");
            return;
        }
        tracing::info!(count = handles.len(), "离开观看页，收尾全部槽位");
        for handle in &handles {
            let generation = handle.lock().view_generation;
            if crate::danmaku::supports(&handle.room) {
                self.danmaku.release(&handle.room.id, Some(generation));
            }
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        self.emit(app);
        // 四路并行收尾：每路最多等 4 秒，串行会让「离开观看页」卡十几秒。
        futures_util::future::join_all(handles.iter().map(|handle| self.teardown(handle))).await;
    }

    /// 退出应用：收掉所有槽位的 ffmpeg 与缓存目录。
    pub async fn shutdown_all(&self, app: &AppHandle) {
        let mut closed = self.closed.lock().await;
        *closed = true;
        let handles: Vec<Arc<Slot>> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.drain().map(|(_, handle)| handle).collect()
        };
        if !handles.is_empty() {
            tracing::info!(count = handles.len(), "退出前收尾全部观看槽位");
        }

        for handle in &handles {
            let generation = handle.lock().view_generation;
            if crate::danmaku::supports(&handle.room) {
                self.danmaku.release(&handle.room.id, Some(generation));
            }
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        // 四路并行收尾，避免退出被单个 4 秒超时串行拖到十几秒。
        futures_util::future::join_all(handles.iter().map(|handle| self.teardown(handle))).await;
        // detach() 摘除的槽位不在 slots 里，但它们同样持有 FFmpeg/缓存目录。
        loop {
            let pending: Vec<_> = {
                let mut tasks = self.teardowns.lock().expect("观看收尾任务表被污染");
                std::mem::take(&mut *tasks)
            };
            if pending.is_empty() {
                break;
            }
            futures_util::future::join_all(pending).await;
        }
        self.emit(app);
    }

    async fn admit_open(&self) -> Result<tokio::sync::MutexGuard<'_, bool>, AppError> {
        let closed = self.closed.lock().await;
        if *closed {
            return Err(AppError::User("应用正在退出".into()));
        }
        Ok(closed)
    }

    /// 启动时清掉上次异常退出留下的分片目录。
    pub async fn clean_cache(&self) {
        let root = self.root.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            std::fs::create_dir_all(&root)?;
            crate::session_cache::clean(&root)
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!(dir = %self.root.display(), ?result, "清理观看缓存失败");
        }
    }

    fn handle(&self, slot: u8) -> Result<Arc<Slot>, AppError> {
        self.slots
            .lock()
            .expect("观看槽位被污染")
            .get(&slot)
            .cloned()
            .ok_or_else(|| AppError::User(format!("槽位 {slot} 没有在观看")))
    }

    fn find_by_room(&self, room_id: &str) -> Option<(u8, Arc<Slot>)> {
        let slots = self.slots.lock().expect("观看槽位被污染");
        slots
            .iter()
            .find(|(_, handle)| handle.room.id == room_id)
            .map(|(slot, handle)| (*slot, handle.clone()))
    }

    fn emit(&self, app: &AppHandle) {
        if let Err(err) = app.emit(EVENT_VIEW_CHANGED, self.snapshot()) {
            tracing::debug!(error = %err, "广播观看状态失败");
        }
    }

    fn restart_supervisor(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        handle: Arc<Slot>,
        room: RoomRecord,
    ) {
        {
            let mut state = handle.lock();
            if !state.claim_supervisor() {
                return;
            }
        }
        let manager = self.clone();
        let app = app.clone();
        let room_id = room.id.clone();
        tokio::spawn(async move {
            // 房间归属带入任务作用域：代理失败与通知据此识别单房静默偏好。
            crate::proxy::notice::with_rooms(
                vec![room_id],
                manager.supervise(app, broker, slot, handle, room),
            )
            .await;
        });
    }

    async fn supervise(
        self: Arc<Self>,
        app: AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        handle: Arc<Slot>,
        room: RoomRecord,
    ) {
        let mut tracker = RetryTracker::default();
        loop {
            let (generation, qn, preferred) = {
                let mut state = handle.lock();
                if state.closed {
                    state.alive = false;
                    return;
                }
                (
                    state.generation,
                    state.requested_qn,
                    state.preferred_line.clone(),
                )
            };
            let fresh = tracker.enter_round(generation);
            // 先订阅再取流/等待，避免代理在失败处理与等待之间恢复时错过唯一一次唤醒。
            let manager = crate::proxy::manager();
            let mut revision = manager.subscribe();
            let before = view_revision(&manager, &room.platform);
            let result = self
                .run_round(
                    &app,
                    &broker,
                    &handle,
                    &room,
                    qn,
                    preferred.as_deref(),
                    generation,
                    fresh,
                    &mut tracker,
                )
                .await;
            let failure = match result {
                RoundResult::Restart => continue,
                RoundResult::Failed(failure) => failure,
            };
            if failure.terminal {
                let published = {
                    let mut state = handle.lock();
                    state.publish_terminal_failure(generation, failure.code, &failure.message)
                };
                if !published {
                    continue;
                }
                self.emit(&app);
                if !is_proxy_error(failure.code) {
                    notify_failure(&app, &room, &failure.message, failure.code);
                }
                tracing::warn!(
                    slot,
                    code = ?failure.code,
                    error = %failure.message,
                    "观看进入手动重试/换档终态，不再自动重试"
                );
                return;
            }
            let mode = broker
                .view_backoff(&room.id)
                .map_or_else(|| wait_mode_for(failure.code), WaitMode::Source);
            tracker.note_stream_end(&room.platform, failure.code);
            let attempts = if mode == WaitMode::Repair {
                tracker.attempts()
            } else {
                tracker.note_failure()
            };
            let published = handle.lock().publish_failure_detailed(
                generation,
                attempts,
                failure.code,
                &failure.message,
                mode,
            );
            if !published {
                continue;
            }
            self.emit(&app);
            // 修复等待不设上限也不定时探测；其余错误次数用尽后进入手动重试终态，订阅唤醒不再拉起。
            if mode != WaitMode::Repair && attempts > MAX_RETRIES {
                if !is_proxy_error(failure.code) {
                    notify_failure(&app, &room, &failure.message, failure.code);
                }
                return;
            }
            tracing::warn!(
                slot,
                attempts,
                code = ?failure.code,
                error = %failure.message,
                "观看起播失败，准备重连"
            );
            broker.invalidate_address(&room_ref(&room));
            wait_next_round(
                &handle,
                generation,
                &mut revision,
                mode.delay(attempts),
                || {
                    matches!(mode, WaitMode::Repair | WaitMode::Network)
                        && view_revision(&manager, &room.platform) != before
                },
            )
            .await;
        }
    }

    /// 跑一轮起播/续播：本轮内最多为可重建临时网络故障安全换线一次，不额外消耗重试次数。
    #[allow(clippy::too_many_arguments)]
    async fn run_round(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        handle: &Arc<Slot>,
        room: &RoomRecord,
        qn: u32,
        preferred: Option<&str>,
        generation: u64,
        first_fresh: bool,
        tracker: &mut RetryTracker,
    ) -> RoundResult {
        let mut fresh = first_fresh;
        let mut switched = false;
        let mut rechecked_identity = None;
        loop {
            let outcome = self
                .start_once(
                    app,
                    broker,
                    handle,
                    room,
                    qn,
                    preferred,
                    generation,
                    fresh,
                    tracker.consecutive_stream_ends,
                )
                .await;
            let mut diagnose_direct_rejection = false;
            let mut failure = match outcome {
                Ok(StartOutcome::Exited { stable }) => {
                    // 首片 ready 只用于起播，不在这里清空失败次数；只有持续有效播放才恢复预算。
                    if stable {
                        tracker.note_stable_playback();
                    } else {
                        diagnose_direct_rejection = true;
                    }
                    RoundFailure::interrupted()
                }
                Err(StartFailure::Cancelled) => {
                    let _ = self.teardown(handle).await;
                    return RoundResult::Restart;
                }
                Err(StartFailure::Failed(failure)) => failure,
            };
            // 子进程退出后再读走 MediaInput.failure()，最新阻断码优先于通用退出文案。
            let report = self.teardown_with(handle, diagnose_direct_rejection).await;
            if let Some((status, seconds)) = report.rejection {
                broker.note_view_rejection(&room.id, status, seconds);
                return RoundResult::Failed(source_rejection_with_status(Some(status), seconds));
            }
            if let Some(code) = report.failure {
                failure = media_failure(code);
            }
            // 旧输入失效时按当前身份重新取流，平台明确拒绝仍等待用户操作。
            if failure.code == Some("soop_identity_changed") {
                let state = handle.lock();
                if state.closed || state.generation != generation {
                    return RoundResult::Restart;
                }
                if !claim_soop_recheck(&mut rechecked_identity, crate::soop_auth::identity()) {
                    return RoundResult::Failed(media_failure("soop_login"));
                }
                fresh = true;
                continue;
            }
            if should_switch_round(failure.code, switched) {
                let (closed, stale) = {
                    let state = handle.lock();
                    (state.closed, state.generation != generation)
                };
                if closed || stale {
                    return RoundResult::Restart;
                }
                // 丢弃旧签名，按 fresh=true 重新取流并重新准备输入。
                switched = true;
                fresh = true;
                tracing::info!(
                    room_id = %room.id,
                    qn,
                    code = ?failure.code,
                    "观看遇到可重建的临时网络故障，本轮换线重试一次"
                );
                continue;
            }
            return RoundResult::Failed(failure);
        }
    }

    // 单次起播尝试：取计划 → 核验 → 兼容流走轻量播放（跳过 FFmpeg 与切片落盘），
    // 不兼容/能力不足/首帧或解码失败时有界回退 FFmpeg HLS。
    #[allow(clippy::too_many_arguments)]
    async fn start_once(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        handle: &Arc<Slot>,
        room: &RoomRecord,
        qn: u32,
        preferred: Option<&str>,
        generation: u64,
        fresh: bool,
        stream_ends: usize,
    ) -> Result<StartOutcome, StartFailure> {
        {
            let mut state = handle.lock();
            state.retry_at = None;
            state.waiting_reason = None;
        }

        if let Some(remaining) = broker.view_backoff(&room.id) {
            return Err(StartFailure::Failed(source_rejection(
                remaining.as_secs().max(1),
            )));
        }
        let routed = broker
            .media_plan(&room_ref(room), qn, fresh)
            .await
            .map_err(|err| {
                let failure = RoundFailure::from_error(&AppError::from(err));
                tracing::warn!(
                    room_id = %room.id,
                    qn,
                    code = ?failure.code,
                    error = %failure.message,
                    "观看解析线路失败"
                );
                StartFailure::Failed(failure)
            })?;
        {
            let mut state = handle.lock();
            if state.closed || state.generation != generation {
                return Err(StartFailure::Cancelled);
            }
            state.qualities = routed.qualities.clone();
            let target_label = target_label_for(&state.qualities, qn);
            state.target_label = target_label;
            state.observe_scene(&room.id, room.started_at);
        }
        // 候选预算只绑定这一份已成功取到的 routed 计划；等待下一轮或 fresh 重新取流会新建 run。
        let mut candidates = crate::broker::MediaCandidateRun::new();
        let mut decode_failed_qns: Vec<u32> = Vec::new();
        let mut last_candidate_failure: Option<RoundFailure> = None;
        let mut light_fallback = LightFallbackState::default();
        let mut replay_picked: Option<(StreamCandidate, StreamGroup, &'static str)> = None;
        // 预读成功后的实际起播（例如轻量首帧/解码失败、FFmpeg Range 重取）若失败，继续在同一路由内
        // 有界回退/尝试剩余合规候选；每次失败都先回收旧进程、缓存目录与媒体输入。
        loop {
            let can_continue = {
                let state = handle.lock();
                state.can_continue(generation)
            };
            if !can_continue {
                return Err(StartFailure::Cancelled);
            }
            let support = {
                let state = handle.lock();
                state.support.clone()
            };
            let (picked_candidate, picked_group, forced_fallback_reason) =
                if let Some((cand, grp, reason)) = replay_picked.take() {
                    (cand, grp, Some(reason))
                } else {
                    if !decode_failed_qns.is_empty() && !candidates.has_budget() {
                        let failure = exhausted_failure(true, last_candidate_failure.as_ref())
                            .unwrap_or_else(decode_exhausted_failure);
                        return Err(StartFailure::Failed(failure));
                    }
                    let available = candidates.available(&routed.groups);
                    let picked = selection::pick(
                        &room.platform,
                        &routed.qualities,
                        &available,
                        qn,
                        preferred,
                        stream_ends,
                        &support,
                    );
                    let Some((picked_candidate, picked_group)) = picked else {
                        if let Some(failure) = exhausted_failure(
                            !decode_failed_qns.is_empty(),
                            last_candidate_failure.as_ref(),
                        ) {
                            tracing::warn!(
                                room_id = %room.id,
                                qn,
                                code = ?failure.code,
                                "观看候选耗尽"
                            );
                            return Err(StartFailure::Failed(failure));
                        }
                        if no_compatible_codecs(&routed.qualities, &available, &support) {
                            tracing::warn!(room_id = %room.id, qn, "观看没有设备可解码的兼容编码");
                            return Err(StartFailure::Failed(no_compatible_codec_failure()));
                        }
                        tracing::warn!(room_id = %room.id, qn, "观看没有可用线路");
                        return Err(StartFailure::Failed(RoundFailure::from_error(
                            &AppError::User("没有可用的线路".into()),
                        )));
                    };
                    (picked_candidate, picked_group, None)
                };
            let (desired_mode, pre_fallback_reason) = if let Some(reason) = forced_fallback_reason {
                (None, Some(reason))
            } else if light_fallback.is_forced_ffmpeg(&picked_candidate) {
                (None, Some("light_fallback_sticky"))
            } else {
                match desired_light_mode(
                    picked_candidate.format,
                    picked_candidate.codec,
                    &support,
                    &light_fallback,
                ) {
                    Ok(mode) => (Some(mode), None),
                    Err(reason) => (None, Some(reason)),
                }
            };
            // 只有在真正需要 FFmpeg 回退时才检查可执行文件；兼容轻量路径不受 FFmpeg 缺失阻塞。
            if desired_mode.is_none() && ffmpeg::resolve().is_none() {
                tracing::warn!(
                    room_id = %room.id,
                    reason = pre_fallback_reason.unwrap_or("ffmpeg_required"),
                    "观看需要 FFmpeg 回退但找不到 ffmpeg"
                );
                return Err(StartFailure::Failed(RoundFailure::from_error(
                    &AppError::FfmpegMissing,
                )));
            }
            let chosen_qn = actual_qn(&picked_candidate);
            let is_replay_ffmpeg = forced_fallback_reason.is_some();
            let picked_candidate_copy = picked_candidate.clone();
            let picked_group_copy = picked_group.clone();
            let prepare_rejection = Mutex::new(None);
            let prepare_one = |candidate: StreamCandidate| {
                let routed_ref = &routed;
                let route = &routed.route;
                let prepare_rejection = &prepare_rejection;
                let share_group = picked_group_copy.clone();
                let room_reference = room_ref(room);
                let allow_browser_cors = desired_mode.is_some();
                async move {
                    let can_share =
                        matches!(candidate.format, StreamFormat::Flv | StreamFormat::Hls);
                    if can_share {
                        let share_ctx = broker.share_context(
                            &room.id,
                            &room_reference,
                            room.started_at,
                            &share_group,
                            &candidate,
                            routed_ref,
                            crate::proxy::media::share::ShareRole::Viewer,
                            allow_browser_cors,
                        );
                        let prepared = match tokio::time::timeout(
                            crate::broker::SHARE_PREPARE_TIMEOUT,
                            crate::proxy::media::prepare_shared(
                                route,
                                &candidate,
                                share_ctx,
                                |status, delay| {
                                    broker.note_view_rejection(&room.id, status, delay);
                                    if let Ok(mut slot) = prepare_rejection.lock() {
                                        *slot = Some((status, delay));
                                    }
                                },
                            ),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => Err(crate::broker::media_candidate_timeout_error()),
                        };
                        match prepared {
                            Ok(media) => return Ok(media),
                            Err(AppError::Platform {
                                code: "media_incompatible",
                                ..
                            }) if !allow_browser_cors && route.endpoint.is_none() => {
                                // FFmpeg 普通直连保留原有直连兼容性；代理路径绝不绕过策略。
                                return crate::proxy::media::prepare(route, &candidate).await;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    crate::proxy::media::prepare_with_rejection(
                        route,
                        &candidate,
                        |status, delay| {
                            broker.note_view_rejection(&room.id, status, delay);
                            if let Ok(mut slot) = prepare_rejection.lock() {
                                *slot = Some((status, delay));
                            }
                        },
                    )
                    .await
                }
            };
            let prepared = if is_replay_ffmpeg {
                prepare_one(picked_candidate.clone()).await.map(|input| {
                    Some(crate::broker::PreparedMediaCandidate {
                        candidate: picked_candidate,
                        group: picked_group,
                        value: input,
                    })
                })
            } else {
                let mut choice = Some((picked_candidate, picked_group));
                candidates
                    .prepare_next(&routed, |_| choice.take(), prepare_one)
                    .await
            };
            let crate::broker::PreparedMediaCandidate {
                candidate,
                group,
                value: input,
            } = match prepared {
                Ok(Some(prepared)) => {
                    last_candidate_failure = None;
                    prepared
                }
                Ok(None) => {
                    let failure = exhausted_failure(
                        !decode_failed_qns.is_empty(),
                        last_candidate_failure.as_ref(),
                    )
                    .or_else(|| {
                        let remaining = candidates.available(&routed.groups);
                        no_compatible_codecs(&routed.qualities, &remaining, &support)
                            .then(no_compatible_codec_failure)
                    })
                    .unwrap_or_else(|| {
                        RoundFailure::from_error(&AppError::User("没有可用的线路".into()))
                    });
                    tracing::warn!(room_id = %room.id, qn, groups = routed.groups.len(), "观看没有可用线路");
                    return Err(StartFailure::Failed(failure));
                }
                Err(err) => {
                    let rejection = prepare_rejection
                        .lock()
                        .ok()
                        .and_then(|mut slot| slot.take());
                    let failure = match rejection {
                        Some((status, delay)) => source_rejection_with_status(Some(status), delay),
                        None => RoundFailure::from_error(&err),
                    };
                    // 仅普通直连的轻量准备因策略不兼容被拒时，允许回退一次到原始直连 FFmpeg。
                    if let Some(mode) = desired_mode {
                        if routed.route.endpoint.is_none()
                            && failure.code == Some("media_incompatible")
                            && light_fallback.record_fallback(
                                mode,
                                &picked_candidate_copy,
                                "policy_incompatible",
                            )
                        {
                            if ffmpeg::resolve().is_none() {
                                return Err(StartFailure::Failed(RoundFailure::from_error(
                                    &AppError::FfmpegMissing,
                                )));
                            }
                            tracing::info!(
                                target: "omnirec_lib::view",
                                room_id = %room.id,
                                mode,
                                fallback_to = PLAYBACK_MODE_FFMPEG_HLS,
                                reason = "policy_incompatible",
                                "轻量直连策略不兼容，有界回退到观看 FFmpeg"
                            );
                            replay_picked = Some((
                                picked_candidate_copy,
                                picked_group_copy,
                                "policy_incompatible",
                            ));
                            continue;
                        }
                    }
                    tracing::warn!(
                        room_id = %room.id,
                        qn,
                        code = ?failure.code,
                        error = %failure.message,
                        "观看准备媒体输入失败"
                    );
                    if crate::broker::should_retry_prepare_candidate(
                        failure.code,
                        candidates.has_budget(),
                    ) {
                        if !routed.current() {
                            return Err(StartFailure::Failed(RoundFailure::stale()));
                        }
                        if failure.code == Some("media_incompatible") {
                            record_candidate_failure(
                                handle,
                                &room.id,
                                &room.platform,
                                &routed.qualities,
                                chosen_qn,
                                BaselineFailure::Other,
                            );
                        }
                        last_candidate_failure = Some(retain_prepare_failure(
                            last_candidate_failure.take(),
                            failure,
                        ));
                        continue;
                    }
                    if !decode_failed_qns.is_empty() && failure.code == Some("media_timeout") {
                        let failure = exhausted_failure(true, last_candidate_failure.as_ref())
                            .unwrap_or_else(decode_exhausted_failure);
                        return Err(StartFailure::Failed(failure));
                    }
                    return Err(StartFailure::Failed(failure));
                }
            };
            let can_continue = {
                let state = handle.lock();
                state.can_continue(generation)
            };
            if !can_continue {
                drop(input);
                return Err(StartFailure::Cancelled);
            }
            if !routed.current() || !input.current() {
                tracing::info!(room_id = %room.id, qn, "观看媒体输入或路由已过期，丢弃旧签名");
                return Err(StartFailure::Failed(RoundFailure::stale()));
            }

            // 探测正文后再复核轻量模式（例如 .flv 实际返回 HLS 清单）。
            let active_light_mode = match desired_mode {
                Some(desired) => {
                    match resolved_light_mode(
                        desired,
                        input.is_playlist(),
                        &support,
                        &light_fallback,
                    ) {
                        Ok(mode) => Some(mode),
                        Err(reason) => {
                            drop(input);
                            if !light_fallback.record_fallback(desired, &candidate, reason) {
                                return Err(StartFailure::Failed(RoundFailure::from_error(
                                    &AppError::User("没有可用的播放方式".into()),
                                )));
                            }
                            if ffmpeg::resolve().is_none() {
                                return Err(StartFailure::Failed(RoundFailure::from_error(
                                    &AppError::FfmpegMissing,
                                )));
                            }
                            replay_picked = Some((candidate, group, reason));
                            continue;
                        }
                    }
                }
                None => None,
            };

            // 兼容直播轻量路径：直接把本机受控 URL 交给前端 mpegts.js / hls.js / 原生 HLS，
            // 不启动观看 FFmpeg 进程，也不创建持续切片目录。
            if let Some(light_mode) = active_light_mode {
                let input_url = input.url.clone();
                // 先订阅再读快照，避免与并发加入/退出的共享状态切换擦肩而过。
                let share_rx = input.share_changed();
                let is_shared = share_rx
                    .as_ref()
                    .map(|rx| *rx.borrow())
                    .unwrap_or_else(|| input.is_shared());
                let share_upstream_id = input.share_upstream_id();
                let share_join_order = input.share_join_order();
                let egress_kind = input.diagnostic_route().1;
                let closed_rx = input.stream_closed();
                let source_generation = uuid::Uuid::new_v4().simple().to_string();
                {
                    let mut state = handle.lock();
                    if state.closed || state.generation != generation {
                        drop(state);
                        drop(input);
                        return Err(StartFailure::Cancelled);
                    }
                    if !routed.current() || !input.current() {
                        drop(state);
                        drop(input);
                        return Err(StartFailure::Failed(RoundFailure::stale()));
                    }
                    if let Some(old) = state.log_task.take() {
                        old.abort();
                    }
                    state.child = None;
                    state.session_id = None;
                    state.dir = None;
                    state.media_input = Some(input);
                    let scene = state.observe_scene(&room.id, room.started_at);
                    let support_now = state.support.clone();
                    state.playback_mode = Some(light_mode.to_string());
                    state.stream_shared = Some(is_shared);
                    state.fallback_reason = None;
                    state.publish_source(
                        &room.platform,
                        &candidate,
                        &group,
                        &routed.qualities,
                        &support_now,
                        &decode_failed_qns,
                        scene,
                        source_generation,
                        input_url,
                    );
                }
                self.emit(app);
                tracing::info!(
                    target: "omnirec_lib::view",
                    room_id = %handle.room.id,
                    platform = %room.platform,
                    mode = light_mode,
                    shared = is_shared,
                    upstream_id = share_upstream_id.unwrap_or(0),
                    join_order = share_join_order.unwrap_or("direct"),
                    egress = egress_kind,
                    format = candidate.format.as_str(),
                    codec = candidate.codec.map(Codec::as_str).unwrap_or("unknown"),
                    "观看轻量起播（跳过观看 FFmpeg 与切片落盘）"
                );
                match self
                    .wait_light_cycle(
                        app,
                        handle,
                        generation,
                        room,
                        &routed.qualities,
                        share_rx,
                        closed_rx,
                    )
                    .await
                {
                    Cycle::Closed | Cycle::Restart => {
                        return Err(StartFailure::Cancelled);
                    }
                    Cycle::Exited { stable } => {
                        return Ok(StartOutcome::Exited { stable });
                    }
                    Cycle::LightFallback(reason) => {
                        let report = self.teardown_with(handle, false).await;
                        if let Some((status, seconds)) = report.rejection {
                            broker.note_view_rejection(&room.id, status, seconds);
                            return Err(StartFailure::Failed(source_rejection_with_status(
                                Some(status),
                                seconds,
                            )));
                        }
                        if let Some(code) = report.failure {
                            let failure = media_failure(code);
                            if is_latest_media_rejection(code) || code == "proxy_retry" {
                                return Err(StartFailure::Failed(failure));
                            }
                        }
                        if reason == "light_stream_error" {
                            return Ok(StartOutcome::Exited { stable: false });
                        }
                        let (closed, stale) = {
                            let state = handle.lock();
                            (state.closed, state.generation != generation)
                        };
                        if closed || stale {
                            return Err(StartFailure::Cancelled);
                        }
                        if !routed.current() {
                            return Err(StartFailure::Failed(RoundFailure::stale()));
                        }
                        if light_fallback.record_fallback(light_mode, &candidate, reason) {
                            if ffmpeg::resolve().is_none() {
                                return Err(StartFailure::Failed(RoundFailure::from_error(
                                    &AppError::FfmpegMissing,
                                )));
                            }
                            tracing::info!(
                                target: "omnirec_lib::view",
                                room_id = %room.id,
                                mode = light_mode,
                                fallback_to = PLAYBACK_MODE_FFMPEG_HLS,
                                reason,
                                "轻量播放回退到观看 FFmpeg"
                            );
                            {
                                let mut state = handle.lock();
                                if !state.can_continue(generation) {
                                    return Err(StartFailure::Cancelled);
                                }
                                state.status = "starting".into();
                                state.url = None;
                                state.clear_source_result();
                            }
                            self.emit(app);
                            replay_picked = Some((candidate, group, reason));
                            continue;
                        }
                        let source_qn = actual_qn(&candidate);
                        decode_failed_qns.push(source_qn);
                        record_candidate_failure(
                            handle,
                            &room.id,
                            &room.platform,
                            &routed.qualities,
                            source_qn,
                            BaselineFailure::Decode,
                        );
                        last_candidate_failure = Some(decode_exhausted_failure());
                        continue;
                    }
                    Cycle::DecodeFailed => {
                        let source_qn = { handle.lock().actual_qn };
                        decode_failed_qns.push(source_qn);
                        let report = self.teardown_with(handle, false).await;
                        if let Some((status, seconds)) = report.rejection {
                            broker.note_view_rejection(&room.id, status, seconds);
                            return Err(StartFailure::Failed(source_rejection_with_status(
                                Some(status),
                                seconds,
                            )));
                        }
                        if let Some(code) = report.failure {
                            let failure = media_failure(code);
                            return Err(StartFailure::Failed(failure));
                        }
                        record_candidate_failure(
                            handle,
                            &room.id,
                            &room.platform,
                            &routed.qualities,
                            source_qn,
                            BaselineFailure::Decode,
                        );
                        let (closed, stale) = {
                            let state = handle.lock();
                            (state.closed, state.generation != generation)
                        };
                        if closed || stale {
                            return Err(StartFailure::Cancelled);
                        }
                        if !routed.current() {
                            return Err(StartFailure::Failed(RoundFailure::stale()));
                        }
                        {
                            let mut state = handle.lock();
                            if !state.can_continue(generation) {
                                return Err(StartFailure::Cancelled);
                            }
                            state.status = "starting".into();
                        }
                        self.emit(app);
                        continue;
                    }
                }
            }

            let session_id = uuid::Uuid::new_v4().simple().to_string();
            let dir = self.root.join(&session_id);
            if let Err(err) = tokio::fs::create_dir_all(&dir).await {
                tracing::warn!(room_id = %room.id, dir = %dir.display(), error = %err, "创建观看缓存目录失败");
                return Err(StartFailure::Failed(RoundFailure::from_error(
                    &AppError::from_io(err, &dir),
                )));
            }

            let mut command = crate::process::background_async(ffmpeg::binary());
            // 仅清理本子进程的环境与网络参数，不改主进程，避免影响离线任务与其它命令。
            crate::proxy::media::clean_env(&mut command);
            // 让 init.mp4 / 分片 / m3u8 都以会话目录为工作目录：
            // ffmpeg 的 -hls_fmp4_init_filename 是相对 cwd 的，之前会写到应用目录，
            // 播放器按 m3u8 请求播放会话目录里的 init.mp4 就会 404。
            command
                .current_dir(&dir)
                .arg("-hide_banner")
                .arg("-nostdin")
                .arg("-loglevel")
                .arg("warning")
                .arg("-y")
                .arg("-rw_timeout")
                .arg("10000000");
            for arg in crate::proxy::media::input_args(&input) {
                command.arg(arg);
            }
            command.arg("-i").arg(&input.url);
            for arg in view_ffmpeg_args(&candidate) {
                command.arg(arg);
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            {
                // 取流和建中转都在锁外；安装进程前在同一把锁下复核槽位与最新 current。
                let mut state = handle.lock();
                if state.closed || state.generation != generation {
                    drop(state);
                    drop(command);
                    drop(input);
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(StartFailure::Cancelled);
                }
                if !routed.current() || !input.current() {
                    drop(state);
                    drop(command);
                    drop(input);
                    let _ = std::fs::remove_dir_all(&dir);
                    tracing::info!(room_id = %room.id, qn, "观看启动前复核发现路由或输入已过期");
                    return Err(StartFailure::Failed(RoundFailure::stale()));
                }
                let child = match command.spawn() {
                    Ok(child) => child,
                    Err(err) => {
                        tracing::warn!(
                            room_id = %handle.room.id,
                            quality = %candidate.name,
                            line = %group.name,
                            error = %err,
                            "启动观看转封装失败"
                        );
                        drop(state);
                        drop(command);
                        drop(input);
                        let _ = std::fs::remove_dir_all(&dir);
                        let failure = if err.kind() == std::io::ErrorKind::NotFound {
                            AppError::FfmpegMissing
                        } else {
                            AppError::Ffmpeg(format!("启动转封装失败：{err}"))
                        };
                        return Err(StartFailure::Failed(RoundFailure::from_error(&failure)));
                    }
                };
                crate::process::track_child(&child);
                let mut child = child;
                let log_task = spawn_ffmpeg_log(&handle.room, child.stderr.take(), &dir);
                if let Some(old) = state.log_task.take() {
                    old.abort();
                }
                self.server.register(&session_id, dir.clone());
                let is_shared = input.is_shared();
                let share_upstream_id = input.share_upstream_id();
                let share_join_order = input.share_join_order();
                let egress_kind = input.diagnostic_route().1;
                state.child = Some(child);
                state.media_input = Some(input);
                state.log_task = log_task;
                state.session_id = Some(session_id.clone());
                state.dir = Some(dir.clone());
                state.status = "starting".into();
                state.error = None;
                state.error_code = None;
                state.waiting_reason = None;
                state.retry_at = None;
                state.actual_qn = actual_qn(&candidate);
                state.quality = Some(candidate.name.clone());
                state.line = Some(group.name.clone());
                state.url = None;
                state.source_generation = None;
                state.source_line = None;
                state.source_first_frame = false;
                state.source_failed = false;
                state.decode_failure_pending = false;
                state.light_fallback_pending = None;
                state.actual_label = None;
                state.quality_relation = None;
                state.quality_reason = None;
                state.actual_codec = None;
                state.actual_format = None;
                state.playback_mode = Some(PLAYBACK_MODE_FFMPEG_HLS.to_string());
                state.stream_shared = Some(is_shared);
                state.fallback_reason = pre_fallback_reason.map(str::to_string);
                tracing::info!(
                    target: "omnirec_lib::view",
                    room_id = %handle.room.id,
                    platform = %room.platform,
                    mode = PLAYBACK_MODE_FFMPEG_HLS,
                    fallback_reason = pre_fallback_reason.unwrap_or("none"),
                    shared = is_shared,
                    upstream_id = share_upstream_id.unwrap_or(0),
                    join_order = share_join_order.unwrap_or("direct"),
                    egress = egress_kind,
                    "观看启动 FFmpeg 转封装"
                );
            }
            self.emit(app);

            // 等第一个分片落盘再交给播放器，否则前端会拿到 404 的 m3u8 直接报错。
            let mut early_exit_without_media = false;
            let mut diagnose_direct_rejection = false;
            let failure = match self.wait_ready(handle, &dir, generation).await {
                Ready::Ok => {
                    let url = self.server.playlist_url(&session_id);
                    let source_generation = uuid::Uuid::new_v4().simple().to_string();
                    {
                        let mut state = handle.lock();
                        if state.closed || state.generation != generation {
                            return Err(StartFailure::Cancelled);
                        }
                        let scene = state.observe_scene(&room.id, room.started_at);
                        let support_now = state.support.clone();
                        state.publish_source(
                            &room.platform,
                            &candidate,
                            &group,
                            &routed.qualities,
                            &support_now,
                            &decode_failed_qns,
                            scene,
                            source_generation,
                            url,
                        );
                    }
                    self.emit(app);
                    tracing::info!(
                        room_id = handle.room.id,
                        quality = %candidate.name,
                        line = %group.name,
                        "观看起播"
                    );
                    match self
                        .wait_cycle(app, handle, generation, room, &routed.qualities)
                        .await
                    {
                        Cycle::Closed | Cycle::Restart => {
                            return Err(StartFailure::Cancelled);
                        }
                        Cycle::Exited { stable } => {
                            return Ok(StartOutcome::Exited { stable });
                        }
                        Cycle::LightFallback(_) => {
                            return Ok(StartOutcome::Exited { stable: false });
                        }
                        Cycle::DecodeFailed => {
                            let source_qn = { handle.lock().actual_qn };
                            decode_failed_qns.push(source_qn);
                            let report = self.teardown_with(handle, false).await;
                            if let Some((status, seconds)) = report.rejection {
                                broker.note_view_rejection(&room.id, status, seconds);
                                return Err(StartFailure::Failed(source_rejection_with_status(
                                    Some(status),
                                    seconds,
                                )));
                            }
                            if let Some(code) = report.failure {
                                let failure = media_failure(code);
                                tracing::warn!(
                                    room_id = %room.id,
                                    qn,
                                    code = ?failure.code,
                                    error = %failure.message,
                                    "观看解码失败回收时保留最新媒体阻断"
                                );
                                return Err(StartFailure::Failed(failure));
                            }
                            record_candidate_failure(
                                handle,
                                &room.id,
                                &room.platform,
                                &routed.qualities,
                                source_qn,
                                BaselineFailure::Decode,
                            );
                            let (closed, stale) = {
                                let state = handle.lock();
                                (state.closed, state.generation != generation)
                            };
                            if closed || stale {
                                return Err(StartFailure::Cancelled);
                            }
                            if !routed.current() {
                                return Err(StartFailure::Failed(RoundFailure::stale()));
                            }
                            {
                                let mut state = handle.lock();
                                if !state.can_continue(generation) {
                                    return Err(StartFailure::Cancelled);
                                }
                                state.status = "starting".into();
                            }
                            self.emit(app);
                            continue;
                        }
                    }
                }
                Ready::Closed => return Err(StartFailure::Cancelled),
                Ready::Timeout => {
                    tracing::warn!(
                        room_id = %handle.room.id,
                        quality = %candidate.name,
                        line = %group.name,
                        message = READY_TIMEOUT_MESSAGE,
                        "观看起播超时（12 秒内没有输出分片）"
                    );
                    let mut state = handle.lock();
                    if let Some(child) = state.child.as_mut() {
                        send_graceful(child);
                    }
                    RoundFailure::from_error(&AppError::Ffmpeg(READY_TIMEOUT_MESSAGE.into()))
                }
                Ready::Exited { code } => {
                    early_exit_without_media = true;
                    diagnose_direct_rejection = true;
                    finish_log_task(handle, STDERR_JOIN_TIMEOUT).await;
                    let detail = read_sanitized_ffmpeg_tail(&dir.join("ffmpeg.log")).await;
                    if let Some(detail) = detail.as_deref() {
                        tracing::warn!(
                            room_id = %handle.room.id,
                            quality = %candidate.name,
                            line = %group.name,
                            tail = detail,
                            "观看转封装 FFmpeg 提前退出，读取 ffmpeg.log 尾行"
                        );
                    }
                    tracing::warn!(
                        room_id = %handle.room.id,
                        quality = %candidate.name,
                        line = %group.name,
                        exit_code = ?code,
                        "观看起播失败：拉流进程提前退出"
                    );
                    let message = early_exit_message(code);
                    RoundFailure::from_error(&AppError::Ffmpeg(message))
                }
            };
            // teardown 在进程退出后取得输入层最后一次故障。FFmpeg 的通用退出码
            // 不能遮住输入层的配置错误，也不能阻止没有输入故障的空流换候选。
            let report = self.teardown_with(handle, diagnose_direct_rejection).await;
            if let Some((status, seconds)) = report.rejection {
                broker.note_view_rejection(&room.id, status, seconds);
                return Err(StartFailure::Failed(source_rejection_with_status(
                    Some(status),
                    seconds,
                )));
            }
            let mut failure = failure;
            let retry = failure.start_candidate_failure(
                report.failure,
                routed.route.endpoint.is_some(),
                early_exit_without_media,
            );
            if failure.code.is_some_and(|code| {
                !code.starts_with("proxy_") && code != "ffmpeg_missing" && code != "proxy_stale"
            }) {
                record_candidate_failure(
                    handle,
                    &room.id,
                    &room.platform,
                    &routed.qualities,
                    actual_qn(&candidate),
                    BaselineFailure::Other,
                );
            }
            if !retry {
                if !decode_failed_qns.is_empty()
                    && !failure.code.is_some_and(is_latest_media_rejection)
                {
                    let failure = exhausted_failure(true, last_candidate_failure.as_ref())
                        .unwrap_or_else(decode_exhausted_failure);
                    return Err(StartFailure::Failed(failure));
                }
                return Err(StartFailure::Failed(failure));
            }
            if !routed.current() {
                return Err(StartFailure::Failed(RoundFailure::stale()));
            }
            let code = failure.code.unwrap_or("media_start_failed");
            candidates.record_start_failure(code);
            last_candidate_failure = Some(failure);
            tracing::warn!(room_id = %room.id, qn, code, "观看起播候选失败，尝试同路由剩余合规候选");
        }
    }

    async fn wait_ready(&self, handle: &Arc<Slot>, dir: &Path, generation: u64) -> Ready {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            {
                let mut state = handle.lock();
                if state.closed || state.generation != generation {
                    if let Some(child) = state.child.as_mut() {
                        send_graceful(child);
                    }
                    return Ready::Closed;
                }
                if let Some(child) = state.child.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Ready::Exited {
                            code: status.code(),
                        };
                    }
                }
            }
            if playlist_ready(dir).await {
                return Ready::Ok;
            }
            if Instant::now() >= deadline {
                return Ready::Timeout;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_light_cycle(
        &self,
        app: &AppHandle,
        handle: &Arc<Slot>,
        generation: u64,
        room: &RoomRecord,
        qualities: &[QualityInfo],
        mut share_rx: Option<tokio::sync::watch::Receiver<bool>>,
        mut closed_rx: Option<tokio::sync::watch::Receiver<Option<&'static str>>>,
    ) -> Cycle {
        let mut stability = LightPlaybackStability::default();
        let mut recorded_stable = false;
        loop {
            let share_wait = async {
                match share_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            };
            let closed_wait = async {
                match closed_rx.as_mut() {
                    Some(rx) => {
                        if rx.borrow().is_some() {
                            true
                        } else {
                            rx.changed().await.is_ok() && rx.borrow().is_some()
                        }
                    }
                    None => std::future::pending::<bool>().await,
                }
            };
            let mut share_changed = false;
            tokio::select! {
                _ = tokio::time::sleep(POLL) => {}
                _ = handle.changed.notified() => {}
                ok = share_wait => {
                    if ok {
                        share_changed = true;
                    } else {
                        share_rx = None;
                    }
                }
                ended = closed_wait => {
                    if ended {
                        let first_frame_confirmed = {
                            let state = handle.lock();
                            state.source_first_frame && !state.source_failed
                        };
                        return Cycle::Exited {
                            stable: exit_is_stable(stability.is_stable(), first_frame_confirmed),
                        };
                    }
                    closed_rx = None;
                }
            }
            let (
                closed,
                restart,
                decode_failed,
                light_fallback,
                bytes,
                first_frame,
                input_failed,
                shared_now,
            ) = {
                let mut state = handle.lock();
                let decode_failed = state.decode_failure_pending;
                if decode_failed {
                    state.decode_failure_pending = false;
                }
                let light_fallback = state.light_fallback_pending.take();
                let bytes = state
                    .media_input
                    .as_ref()
                    .map_or(0, MediaInput::bytes_delivered);
                let input_failed = state
                    .media_input
                    .as_ref()
                    .is_some_and(|input| input.failure().is_some());
                let shared_now = state.media_input.as_ref().map(MediaInput::is_shared);
                let share_emit = share_changed && shared_now != state.stream_shared;
                if share_emit {
                    state.stream_shared = shared_now;
                }
                (
                    state.closed,
                    state.generation != generation,
                    decode_failed,
                    light_fallback,
                    bytes,
                    state.source_first_frame && !state.source_failed,
                    input_failed,
                    share_emit.then_some(shared_now),
                )
            };
            if shared_now.is_some() {
                self.emit(app);
            }
            if closed {
                return Cycle::Closed;
            }
            if restart {
                return Cycle::Restart;
            }
            stability.observe(bytes, first_frame, Instant::now());
            if !recorded_stable && stability.is_stable() {
                let mut state = handle.lock();
                let scene = state.scene_stamp(&room.id);
                state.refresh_baseline_scene(scene);
                if !state.closed
                    && state.generation == generation
                    && state.source_generation.is_some()
                    && state.source_scene == Some(scene)
                    && state.source_first_frame
                    && !state.source_failed
                {
                    let actual_qn = state.actual_qn;
                    state.record_stable_playback(&room.platform, qualities, actual_qn, scene);
                    recorded_stable = true;
                }
            }
            if let Some(reason) = light_fallback {
                return Cycle::LightFallback(reason);
            }
            if decode_failed {
                return Cycle::DecodeFailed;
            }
            if input_failed {
                return Cycle::Exited {
                    stable: exit_is_stable(stability.is_stable(), first_frame),
                };
            }
        }
    }

    async fn wait_cycle(
        &self,
        app: &AppHandle,
        handle: &Arc<Slot>,
        generation: u64,
        room: &RoomRecord,
        qualities: &[QualityInfo],
    ) -> Cycle {
        let (dir, mut share_rx) = {
            let state = handle.lock();
            (
                state.dir.clone(),
                state
                    .media_input
                    .as_ref()
                    .and_then(MediaInput::share_changed),
            )
        };
        let mut stability = PlaybackStability::default();
        let mut next_stability_read = Instant::now();
        let mut recorded_stable = false;
        loop {
            let share_wait = async {
                match share_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            };
            let mut share_changed = false;
            tokio::select! {
                _ = tokio::time::sleep(POLL) => {}
                _ = handle.changed.notified() => {}
                ok = share_wait => {
                    if ok {
                        share_changed = true;
                    } else {
                        share_rx = None;
                    }
                }
            }
            let (closed, restart, exited, decode_failed, emit_share) = {
                let mut state = handle.lock();
                let exited = match state.child.as_mut() {
                    Some(child) => matches!(child.try_wait(), Ok(Some(_))),
                    None => true,
                };
                let decode_failed = state.decode_failure_pending;
                if decode_failed {
                    state.decode_failure_pending = false;
                }
                let shared_now = state.media_input.as_ref().map(MediaInput::is_shared);
                let emit_share = share_changed && shared_now != state.stream_shared;
                if emit_share {
                    state.stream_shared = shared_now;
                }
                (
                    state.closed,
                    state.generation != generation,
                    exited,
                    decode_failed,
                    emit_share,
                )
            };
            if emit_share {
                self.emit(app);
            }
            if closed {
                return Cycle::Closed;
            }
            if restart {
                return Cycle::Restart;
            }
            if !stability.is_stable() && Instant::now() >= next_stability_read {
                if let Some(dir) = dir.as_deref() {
                    if let Some(playlist) = read_playlist_bounded(dir).await {
                        stability.observe(&playlist);
                    }
                }
                next_stability_read = Instant::now() + STABILITY_READ_INTERVAL;
            }
            if !recorded_stable && stability.is_stable() {
                let mut state = handle.lock();
                let scene = state.scene_stamp(&room.id);
                state.refresh_baseline_scene(scene);
                if !state.closed
                    && state.generation == generation
                    && state.source_generation.is_some()
                    && state.source_scene == Some(scene)
                    && state.source_first_frame
                    && !state.source_failed
                {
                    let actual_qn = state.actual_qn;
                    state.record_stable_playback(&room.platform, qualities, actual_qn, scene);
                    recorded_stable = true;
                }
            }
            if decode_failed {
                return Cycle::DecodeFailed;
            }
            if exited {
                let first_frame_confirmed = {
                    let state = handle.lock();
                    state.source_first_frame && !state.source_failed
                };
                return Cycle::Exited {
                    stable: exit_is_stable(stability.is_stable(), first_frame_confirmed),
                };
            }
        }
    }

    /// 收掉当前子进程、释放本代媒体输入、收尾日志任务、注销会话并删缓存目录。
    /// 返回本代 MediaInput 记录的最近阻断码，供断流/起播失败分类。
    async fn teardown(&self, handle: &Arc<Slot>) -> CleanReport {
        self.teardown_with(handle, false).await
    }

    async fn teardown_with(
        &self,
        handle: &Arc<Slot>,
        diagnose_direct_rejection: bool,
    ) -> CleanReport {
        Self::clean_slot(&self.server, handle, diagnose_direct_rejection).await
    }

    async fn clean_slot(
        server: &StreamServer,
        handle: &Slot,
        diagnose_direct_rejection: bool,
    ) -> CleanReport {
        let _cleanup = handle.cleanup.lock().await;
        let (session, dir, mut child) = {
            let mut state = handle.lock();
            state.clear_source_result();
            (
                state.session_id.take(),
                state.dir.take(),
                state.child.take(),
            )
        };

        if let Some(child) = child.as_mut() {
            send_graceful(child);
            if wait_exit(child, STOP_TIMEOUT).await.is_none() {
                tracing::warn!(room_id = handle.room.id, "转封装进程未在超时内退出，已强杀");
            }
        }
        // 先释放子进程句柄并收尾 stderr 排空任务，再删目录；Windows 上在途句柄会阻止删除。
        drop(child);
        finish_log_task(handle, STDERR_JOIN_TIMEOUT).await;
        // 进程确认退出后才释放本代 MediaInput：先取最新 failure()，再让 RAII 租约随 drop 归零。
        let (mut report, direct) = {
            let input = handle.lock().media_input.take();
            let direct = input
                .as_ref()
                .is_some_and(|input| input.diagnostic_route().0 == "direct");
            (
                CleanReport {
                    failure: input.as_ref().and_then(MediaInput::failure),
                    rejection: input.as_ref().and_then(MediaInput::huya_rejection),
                },
                direct,
            )
        };
        if let Some(session) = session.as_deref() {
            server.unregister(session);
        }
        if let Some(dir) = dir {
            // 目录删除后 ffmpeg.log 就没了：删前把最后几行脱敏后记入应用日志。
            // 异常退出已在 Ready::Exited 记过 warn，正常关闭这里只记 debug，避免刷告警。
            if let Some(tail) = read_sanitized_ffmpeg_tail(&dir.join("ffmpeg.log")).await {
                tracing::debug!(
                    room_id = %handle.room.id,
                    dir = %dir.display(),
                    tail = %tail,
                    "观看转封装 ffmpeg.log 尾行"
                );
                // 普通直连没有受控媒体诊断；仅虎牙非稳定异常退出时，才把 FFmpeg 明确记录
                // 的源站 HTTP 拒绝作为当前失败证据，避免历史日志、手停/切换和无关平台误报。
                if report.rejection.is_none() {
                    if let Some(diagnosis) = direct_rejection_diagnosis(
                        &handle.room.platform,
                        direct,
                        diagnose_direct_rejection,
                        &tail,
                    ) {
                        report.rejection = Some(diagnosis);
                    }
                }
            }
            cleanup_dir(dir, "观看分片目录").await;
        }

        let mut state = handle.lock();
        state.url = None;
        state.session_id = None;
        state.dir = None;
        report
    }
}

struct CleanReport {
    failure: Option<&'static str>,
    rejection: Option<(u16, u64)>,
}

/// 直连 FFmpeg 日志只在虎牙非稳定异常退出时作为拒绝证据；手停、切换、稳定播放或
/// 非虎牙平台不据此新增全线路冷却。
fn direct_rejection_diagnosis(
    platform: &str,
    direct: bool,
    diagnose_direct_rejection: bool,
    tail: &str,
) -> Option<(u16, u64)> {
    if !diagnose_direct_rejection || !direct || !platform.eq_ignore_ascii_case("huya") {
        return None;
    }
    direct_rejection(tail).map(|status| (status, DIRECT_REJECTION_COOLDOWN))
}

fn source_rejection(retry_after: u64) -> RoundFailure {
    source_rejection_with_status(None, retry_after)
}

/// 只有确认源站媒体拒绝（受控诊断或直连 FFmpeg 明确 HTTP 拒绝）才构造该失败文案。
fn source_rejection_with_status(status: Option<u16>, retry_after: u64) -> RoundFailure {
    RoundFailure {
        code: Some("platform_throttled"),
        message: rejection_message(crate::i18n::is_english(), status, retry_after.max(1)),
        terminal: false,
    }
}

fn rejection_message(english: bool, status: Option<u16>, seconds: u64) -> String {
    let seconds = seconds.max(1);
    match (english, status) {
        (true, Some(status)) => format!(
            "The streaming platform temporarily denied media access (HTTP {status}). Try again in {seconds} seconds."
        ),
        (true, None) => format!(
            "The streaming platform temporarily denied media access. Try again in {seconds} seconds."
        ),
        (false, Some(status)) => {
            format!("直播平台暂时拒绝访问媒体（HTTP {status}），请 {seconds} 秒后重试")
        }
        (false, None) => format!("直播平台暂时拒绝访问媒体，请 {seconds} 秒后重试"),
    }
}

/// 仅识别 FFmpeg 明确记录的源站 HTTP 拒绝行，用于普通直连（本机受控代理返回的 403 不算）。
fn direct_http_rejection(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    let tail = lower
        .split_once("http error ")
        .or_else(|| lower.split_once("server returned "))?
        .1;
    let status = tail.split_whitespace().next()?.parse::<u16>().ok()?;
    matches!(status, 401 | 403 | 412 | 429).then_some(status)
}

fn direct_rejection(tail: &str) -> Option<u16> {
    tail.lines().rev().find_map(direct_http_rejection)
}

/// 有界读取 index.m3u8；ffmpeg 产出 6 片滑窗清单很小，超过上限视为不可用。
async fn read_playlist_bounded(dir: &Path) -> Option<String> {
    let file = tokio::fs::File::open(dir.join("index.m3u8")).await.ok()?;
    let mut bytes = Vec::with_capacity(1024);
    let mut reader = file.take(STABILITY_PLAYLIST_MAX_BYTES as u64 + 1);
    reader.read_to_end(&mut bytes).await.ok()?;
    if bytes.len() > STABILITY_PLAYLIST_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn parse_extinf_ms(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().parse().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0).round().min(u64::MAX as f64) as u64)
}

fn segment_index_from_uri(uri: &str) -> Option<u64> {
    let name = uri.rsplit('/').next().unwrap_or(uri);
    let name = name.split(['?', '#']).next().unwrap_or(name);
    let digits = name.strip_prefix("seg_")?;
    let digits = digits.split('.').next().unwrap_or(digits);
    digits.parse::<u64>().ok()
}

fn parse_media_segments(playlist: &str) -> Vec<(u64, u64)> {
    let mut segments = Vec::new();
    let mut pending_ms = None;
    for raw in playlist.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_ms = rest.split(',').next().and_then(parse_extinf_ms);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(ms) = pending_ms.take() {
            if let Some(id) = segment_index_from_uri(line) {
                segments.push((id, ms));
            }
        }
    }
    segments
}

/// 观看稳定判定：按 index.m3u8 滑窗中实际连续新增的媒体分片及 EXTINF 时长累计。
/// 同一滑窗重复、进程挂住无新分片或单段时长不足都不会推进；分片编号跳变会清零重来。
#[derive(Default)]
struct PlaybackStability {
    last_segment: Option<u64>,
    media_ms: u64,
    segments: u32,
}

impl PlaybackStability {
    fn is_stable(&self) -> bool {
        self.media_ms >= STABLE_PLAYBACK_MS && self.segments >= STABLE_MIN_SEGMENTS
    }

    fn observe(&mut self, playlist: &str) {
        if self.is_stable() {
            return;
        }
        let parsed = parse_media_segments(playlist);
        for &(id, ms) in &parsed {
            if let Some(last) = self.last_segment {
                if id <= last {
                    continue;
                }
                if last.checked_add(1) != Some(id) {
                    // 跳过缺失的窗口，从下一张清单开始重新累计。
                    *self = Self {
                        last_segment: parsed.last().map(|entry| entry.0),
                        ..Self::default()
                    };
                    return;
                }
            }
            self.last_segment = Some(id);
            self.media_ms = self.media_ms.saturating_add(ms);
            self.segments = self.segments.saturating_add(1);
        }
    }
}

/// 等待下一轮：有退避则定时唤醒，同时订阅代理版本变化/槽位状态变化提前唤醒。
/// 修复等待没有定时器，只由代理版本或用户操作唤醒；次数由调用方保留，不在这里重置。
async fn wait_next_round(
    handle: &Arc<Slot>,
    generation: u64,
    revision: &mut tokio::sync::watch::Receiver<u64>,
    delay: Option<Duration>,
    recovered: impl Fn() -> bool,
) {
    let timer = async {
        match delay {
            Some(delay) => tokio::time::sleep(delay).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timer);
    loop {
        {
            let state = handle.lock();
            if state.closed || state.generation != generation {
                return;
            }
        }
        // 即使恢复通知先于进入等待到达也不会丢失。其他房间的租约事件只触发复核。
        if recovered() {
            return;
        }
        tokio::select! {
            _ = &mut timer => return,
            _ = handle.changed.notified() => {}
            changed = revision.changed() => {
                if changed.is_err() {
                    // 订阅源意外关闭：有退避就等完一轮，修复等待也给一个最小间隔避免空转。
                    let wait = delay.unwrap_or(Duration::from_secs(5));
                    tokio::time::sleep(wait).await;
                    return;
                }
            }
        }
    }
}

/// 取走当前 stderr 排空任务并等待其结束；超时则中止，保证管道读取端与文件句柄释放。
async fn finish_log_task(handle: &Slot, wait: Duration) {
    let task = { handle.lock().log_task.take() };
    if let Some(mut task) = task {
        if tokio::time::timeout(wait, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
}

enum Ready {
    Ok,
    Closed,
    Timeout,
    Exited { code: Option<i32> },
}

/// 子进程提前退出与 12 秒超时的文案必须可区分，方便日志/界面定位真实原因。
fn early_exit_message(code: Option<i32>) -> String {
    match code {
        // 界面只给自然语言提示；原始退出码仍保留在上方 tracing 的 exit_code 字段。
        Some(0) => crate::i18n::text(
            "直播流在开始播放前已结束",
            "The live stream ended before playback started.",
        )
        .to_string(),
        Some(code) => format!("拉流进程异常退出（退出码 {code}）"),
        None => "拉流进程异常退出（被信号终止）".to_string(),
    }
}

/// 从日志文本中把 URL 查询参数里的 token/sign 等敏感值统一替换成 `***`。
fn redact_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = find_url_start(rest) {
        out.push_str(&rest[..pos]);
        let candidate = &rest[pos..];
        let end = candidate
            .char_indices()
            .find(|(_, ch)| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | '(' | '<' | '>' | ',')
            })
            .map(|(index, _)| index)
            .unwrap_or(candidate.len());
        out.push_str(&crate::platform::http::redact_url(&candidate[..end]));
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

fn find_url_start(text: &str) -> Option<usize> {
    [
        "https://", "http://", "wss://", "ws://", "rtmps://", "rtmp://",
    ]
    .into_iter()
    .filter_map(|scheme| text.find(scheme))
    .min()
}

/// 写盘、保存尾行、转发之前统一调用：压平控制字符 → URL 脱敏 → 凭据片段脱敏 → 限制单行长度。
fn sanitize_log_line(line: &str) -> String {
    sanitize_log_text(line, STDERR_LINE_MAX)
}

fn sanitize_log_text(line: &str, max_bytes: usize) -> String {
    let mut flat = String::with_capacity(line.len().min(max_bytes + 16));
    for ch in line.chars() {
        if ch.is_control() {
            flat.push(' ');
        } else {
            flat.push(ch);
        }
    }
    let redacted = crate::logging::redact_sensitive_fragments(&redact_log_line(&flat));
    truncate_utf8(&redacted, max_bytes)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn redact_ffmpeg_tail(text: &str) -> String {
    text.lines()
        .map(sanitize_log_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 读取 ffmpeg.log 最后最多 20 行 / 2 KiB，并对其中 URL 与凭据做脱敏。
fn read_ffmpeg_log_tail(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let start = bytes.len().saturating_sub(FFMPEG_LOG_TAIL_BYTES);
    let mut text = String::from_utf8_lossy(&bytes[start..]).into_owned();
    if start > 0 {
        // 从 2 KiB 窗口中间切进来时丢掉可能残缺的首行，避免把半个 token 当排障信息。
        let newline = text.find('\n')?;
        text = text[newline + 1..].to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.len().saturating_sub(FFMPEG_LOG_TAIL_LINES);
    let tail = redact_ffmpeg_tail(&lines[first..].join("\n"));
    (!tail.trim().is_empty()).then_some(tail)
}

async fn read_sanitized_ffmpeg_tail(path: &Path) -> Option<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_ffmpeg_log_tail(&path))
        .await
        .ok()
        .flatten()
}

async fn playlist_ready(dir: &Path) -> bool {
    if !crate::stream::playlist_has_media(dir).await {
        return false;
    }
    // fMP4 的 init.mp4 可能比 m3u8 晚一拍落盘；先交给播放器会让 hls.js
    // 立刻请求 init.mp4 并拿到 404。等它真正可读再起播。
    tokio::fs::metadata(dir.join("init.mp4"))
        .await
        .map(|meta| meta.len() > 0)
        .unwrap_or(false)
}

#[derive(Clone, Copy)]
struct StderrLimits {
    raw_line_bytes: usize,
    line_bytes: usize,
    file_bytes: usize,
    ring_lines: usize,
    lines_per_sec: usize,
}

const STDERR_LIMITS: StderrLimits = StderrLimits {
    raw_line_bytes: STDERR_RAW_LINE_MAX,
    line_bytes: STDERR_LINE_MAX,
    file_bytes: STDERR_FILE_MAX,
    ring_lines: STDERR_RING_LINES,
    lines_per_sec: STDERR_LINES_PER_SEC,
};

/// 每秒最多写入/转发行数，防止异常 stderr 刷满磁盘或应用日志。
struct LineRate {
    window_start: Instant,
    written: usize,
    max: usize,
}

impl LineRate {
    fn new(max: usize) -> Self {
        Self {
            window_start: Instant::now(),
            written: 0,
            max: max.max(1),
        }
    }

    fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.written = 0;
        }
        if self.written >= self.max {
            return false;
        }
        self.written += 1;
        true
    }
}

/// 持续排空 stderr 的脱敏写盘器：先脱敏再落盘与转发；文件达到上限时只保留最近尾行重写。
struct StderrSink {
    path: PathBuf,
    room_id: String,
    platform: String,
    limits: StderrLimits,
    ring_cap: usize,
    file: Option<tokio::fs::File>,
    file_bytes: usize,
    recent: VecDeque<String>,
    rate: LineRate,
}

impl StderrSink {
    fn new(path: PathBuf, room_id: String, platform: String, limits: StderrLimits) -> Self {
        let line_budget = limits.line_bytes.saturating_add(1).max(1);
        let ring_cap = limits
            .ring_lines
            .max(1)
            .min((limits.file_bytes / line_budget).max(1));
        Self {
            path,
            room_id,
            platform,
            limits,
            ring_cap,
            file: None,
            file_bytes: 0,
            recent: VecDeque::new(),
            rate: LineRate::new(limits.lines_per_sec),
        }
    }

    async fn line(&mut self, raw: &[u8], overflow: bool) {
        let text = if overflow {
            "[stderr 行过长，已省略]".to_string()
        } else {
            sanitize_log_text(&String::from_utf8_lossy(raw), self.limits.line_bytes)
        };
        let text = text.trim().to_string();
        if text.is_empty() || !self.rate.allow() {
            return;
        }
        // 仅保留时间（tracing 字段）、平台、用途与关联标识；正文已在落盘前脱敏。
        tracing::debug!(
            platform = %self.platform,
            purpose = "view",
            room_id = %self.room_id,
            line = %text,
            "观看转封装 stderr"
        );
        let _ = self.write_line(text).await;
    }

    async fn write_line(&mut self, text: String) -> bool {
        let need = text.len() + 1;
        if need > self.limits.file_bytes {
            return false;
        }
        if self.recent.len() >= self.ring_cap {
            self.recent.pop_front();
        }
        self.recent.push_back(text);

        if self.file_bytes.saturating_add(need) > self.limits.file_bytes {
            // 达到文件上限：关闭旧句柄，只把最近尾行重写回文件，避免日志无界增长。
            self.file = None;
            let mut content = String::new();
            for line in &self.recent {
                content.push_str(line);
                content.push('\n');
            }
            if content.len() > self.limits.file_bytes {
                self.file_bytes = 0;
                return false;
            }
            if tokio::fs::write(&self.path, content.as_bytes())
                .await
                .is_err()
            {
                self.file_bytes = 0;
                return false;
            }
            self.file_bytes = content.len();
            match tokio::fs::OpenOptions::new()
                .append(true)
                .open(&self.path)
                .await
            {
                Ok(file) => {
                    self.file = Some(file);
                    return true;
                }
                Err(_) => {
                    self.file_bytes = 0;
                    return false;
                }
            }
        }

        if self.file.is_none() {
            match tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await
            {
                Ok(file) => {
                    self.file = Some(file);
                    self.file_bytes = tokio::fs::metadata(&self.path)
                        .await
                        .map(|meta| meta.len() as usize)
                        .unwrap_or(0);
                }
                Err(_) => return false,
            }
        }
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        let mut bytes = Vec::with_capacity(need);
        bytes.extend_from_slice(
            self.recent
                .back()
                .map(String::as_str)
                .unwrap_or("")
                .as_bytes(),
        );
        bytes.push(b'\n');
        if file.write_all(&bytes).await.is_ok() {
            self.file_bytes = self.file_bytes.saturating_add(need);
            true
        } else {
            self.file = None;
            self.file_bytes = 0;
            false
        }
    }

    async fn finish(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush().await;
        }
    }
}

/// 持续读取 stderr 管道直到 EOF；单行超长整行省略，不因写盘失败停止排空。
async fn drain_ffmpeg_stderr<R: AsyncRead + Unpin>(
    mut reader: R,
    path: PathBuf,
    room_id: String,
    platform: String,
    limits: StderrLimits,
) {
    let mut sink = StderrSink::new(path, room_id, platform, limits);
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let mut overflow = false;
    loop {
        let read = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut start = 0usize;
        for index in 0..read {
            if buf[index] != b'\n' {
                continue;
            }
            let segment = &buf[start..index];
            if overflow || pending.len().saturating_add(segment.len()) > limits.raw_line_bytes {
                overflow = true;
                pending.clear();
            } else {
                pending.extend_from_slice(segment);
            }
            sink.line(&pending, overflow).await;
            pending.clear();
            overflow = false;
            start = index + 1;
        }
        if start < read && !overflow {
            let rest = &buf[start..read];
            if pending.len().saturating_add(rest.len()) > limits.raw_line_bytes {
                overflow = true;
                pending.clear();
            } else {
                pending.extend_from_slice(rest);
            }
        }
    }
    if overflow || !pending.is_empty() {
        sink.line(&pending, overflow).await;
    }
    sink.finish().await;
}

/// 每个会话的 stderr 用管道交给持续排空任务，脱敏后再落盘到 ffmpeg.log。
fn spawn_ffmpeg_log(
    room: &RoomRecord,
    stderr: Option<tokio::process::ChildStderr>,
    dir: &Path,
) -> Option<tokio::task::JoinHandle<()>> {
    let stderr = stderr?;
    let path = dir.join("ffmpeg.log");
    let room_id = room.id.clone();
    let platform = room.platform.clone();
    Some(tokio::spawn(async move {
        drain_ffmpeg_stderr(stderr, path, room_id, platform, STDERR_LIMITS).await;
    }))
}

fn actual_qn(candidate: &StreamCandidate) -> u32 {
    candidate
        .attrs
        .get("qn")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn room_ref(room: &RoomRecord) -> RoomRef {
    RoomRef {
        platform: room.platform.clone(),
        room_key: room.room_key.clone(),
        canonical_url: room.canonical_url.clone(),
        input: room.canonical_url.clone(),
    }
}

fn backoff(attempts: u32) -> Duration {
    let factor = 2u32.saturating_pow(attempts.saturating_sub(1).min(3));
    (RETRY_BASE * factor).min(RETRY_MAX)
}

fn same_quality_tier(platform: &str, qualities: &[QualityInfo], left: u32, right: u32) -> bool {
    left == right
        || crate::platform::compare_quality(platform, qualities, left, right)
            == Some(Ordering::Equal)
}

fn target_label_for(qualities: &[QualityInfo], target: u32) -> Option<String> {
    if target == 0 || target == VIEW_QN_HIGHEST {
        return None;
    }
    qualities
        .iter()
        .find(|quality| quality.qn == target)
        .and_then(quality_display_name)
}

fn quality_display_name(quality: &QualityInfo) -> Option<String> {
    let label = quality.label.trim();
    if !label.is_empty() {
        return Some(label.to_string());
    }
    let short = quality
        .short_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(short.to_string())
}

fn candidate_label(candidate: &StreamCandidate) -> String {
    if let Some(label) = candidate
        .attrs
        .get("label")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return label.to_string();
    }
    strip_candidate_suffix(&candidate.name)
}

fn strip_candidate_suffix(name: &str) -> String {
    let mut label = name.trim();
    while let Some((head, tail)) = label.rsplit_once(" · ") {
        if !is_candidate_suffix_token(tail.trim()) {
            break;
        }
        label = head.trim_end();
    }
    label.to_string()
}

fn is_candidate_suffix_token(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "FLV"
            | "HLS"
            | "HLS/FMP4"
            | "HLS/TS"
            | "HTTP-TS"
            | "TS"
            | "DASH"
            | "AUDIO"
            | "H264"
            | "H.264"
            | "H265"
            | "H.265"
            | "HEVC"
            | "AV1"
            | "AAC"
            | "未知编码"
    )
}

fn candidate_codec_short(candidate: &StreamCandidate) -> Option<String> {
    match candidate.codec {
        Some(Codec::H264) => Some("h264".into()),
        Some(Codec::H265) => Some("h265".into()),
        Some(Codec::Av1) => Some("av1".into()),
        _ => None,
    }
}

/// 档位比较与原因码判定所需的当次播放上下文。
#[derive(Clone, Copy)]
struct QualityReasonContext<'a> {
    target: u32,
    actual_qn: u32,
    relation: &'a str,
    preferred_line: Option<&'a str>,
    actual_line: &'a str,
    decode_failed_qns: &'a [u32],
    baseline_failure: Option<BaselineFailure>,
}

fn quality_reason(
    platform: &str,
    qualities: &[QualityInfo],
    support: &ViewCodecSupport,
    context: &QualityReasonContext<'_>,
) -> Option<&'static str> {
    let QualityReasonContext {
        target,
        actual_qn,
        relation,
        preferred_line,
        actual_line,
        decode_failed_qns,
        baseline_failure,
    } = *context;
    let sentinel = target == 0 || target == VIEW_QN_HIGHEST;
    let target_quality = if sentinel {
        None
    } else {
        qualities.iter().find(|quality| quality.qn == target)
    };
    let differs = relation != "same";
    let line_fallback = preferred_line
        .map(str::trim)
        .filter(|preferred| !preferred.is_empty())
        .is_some_and(|preferred| preferred != actual_line);
    if target_quality.is_some_and(|quality| selection::unsupported(quality, support)) && differs {
        return Some("unsupported_codec");
    }
    if target_quality.and_then(|quality| quality.unavailable_reason.as_deref())
        == Some("permission")
        && differs
    {
        return Some("permission");
    }
    if relation == "lower" {
        match baseline_failure {
            Some(BaselineFailure::UnsupportedCodec) => return Some("unsupported_codec"),
            Some(BaselineFailure::Permission) => return Some("permission"),
            _ => {}
        }
    }
    let decode_failed = decode_failed_qns.iter().any(|failed| {
        if sentinel {
            true
        } else {
            same_quality_tier(platform, qualities, target, *failed)
                || same_quality_tier(platform, qualities, *failed, actual_qn)
        }
    }) || (relation == "lower"
        && baseline_failure == Some(BaselineFailure::Decode));
    if decode_failed {
        return Some("decode_failed");
    }
    if sentinel {
        if relation == "same" && line_fallback {
            return Some("line_fallback");
        }
        return None;
    }
    if relation == "same" {
        return line_fallback.then_some("line_fallback");
    }
    if line_fallback && target_quality.is_some_and(|quality| quality.available) {
        return Some("line_fallback");
    }
    Some("unavailable")
}

fn decode_exhausted_failure() -> RoundFailure {
    RoundFailure {
        code: Some("decode_failed"),
        message: crate::i18n::text(
            "所选画质的视频无法解码，请重试或切换其他画质。",
            "The selected quality could not be decoded. Retry or choose another quality.",
        )
        .to_owned(),
        terminal: true,
    }
}

fn no_compatible_codec_failure() -> RoundFailure {
    RoundFailure {
        code: Some("unsupported_codec"),
        message: crate::i18n::text(
            "当前设备没有兼容的视频编码，请切换画质或重试。",
            "No compatible video codec can be played on this device. Choose another quality or retry.",
        )
        .to_owned(),
        terminal: true,
    }
}

fn retain_prepare_failure(prev: Option<RoundFailure>, next: RoundFailure) -> RoundFailure {
    let rank = |code: Option<&str>| code.map_or(0, crate::broker::candidate_failure_priority);
    match prev {
        Some(existing) if rank(existing.code) > rank(next.code) => existing,
        _ => next,
    }
}

/// 最新媒体阻断/拒绝的本地化文案；保留原错误码，不归入解码终态。
fn media_failure(code: &'static str) -> RoundFailure {
    if code == "soop_login" {
        return RoundFailure::from_error(&AppError::Platform {
            code,
            message: crate::i18n::text(
                "请重新确认 SOOP 观看权限",
                "Please confirm SOOP viewing access again.",
            )
            .into(),
        });
    }
    if code.starts_with("proxy_") {
        return RoundFailure::from_error(&AppError::Platform {
            code,
            message: String::new(),
        });
    }
    let message = match code {
        "stream_not_ready" => crate::i18n::text(
            "媒体尚未就绪，请稍后重试",
            "Media is not ready yet. Try again shortly.",
        ),
        "media_incompatible" => crate::i18n::text(
            "媒体线路不兼容或目标不在允许范围",
            "The media route is incompatible or the target is not allowed.",
        ),
        "media_upstream" => {
            crate::i18n::text("媒体源返回错误", "The media source returned an error.")
        }
        "media_tls" => crate::i18n::text(
            "媒体目标 TLS 证书校验失败",
            "Media target TLS certificate verification failed.",
        ),
        "media_busy" => crate::i18n::text("本机媒体中转繁忙", "The local media relay is busy."),
        "media_network" => crate::i18n::text(
            "媒体传输中断，请检查网络后重试",
            "Media transfer interrupted. Check your network and try again.",
        ),
        "media_transfer_timeout" => crate::i18n::text(
            "媒体传输超时，请稍后重试",
            "Media transfer timed out. Try again shortly.",
        ),
        "media_timeout" => crate::i18n::text(
            "媒体线路准备超时，请稍后重试",
            "Preparing the media route timed out. Try again shortly.",
        ),
        "media_start_failed" => crate::i18n::text(
            "媒体起播失败，未产生有效媒体",
            "The media failed to start and produced no valid media.",
        ),
        _ => crate::i18n::text(
            "媒体传输暂时失败，请稍后重试",
            "The media transfer failed temporarily. Please try again shortly.",
        ),
    };
    RoundFailure {
        code: Some(code),
        message: message.to_owned(),
        terminal: false,
    }
}

/// 最新媒体拒绝/传输阻断不能被 decode_failed 覆盖，继续走既有退避或保护。
fn is_latest_media_rejection(code: &str) -> bool {
    code.starts_with("proxy_")
        || matches!(code, "soop_identity_changed" | "soop_login")
        || code == "platform_throttled"
        || matches!(
            code,
            "media_incompatible"
                | "media_upstream"
                | "media_tls"
                | "media_busy"
                | "media_network"
                | "media_transfer_timeout"
        )
}

fn exhausted_failure(
    decode_failed: bool,
    last_candidate_failure: Option<&RoundFailure>,
) -> Option<RoundFailure> {
    if let Some(failure) = last_candidate_failure {
        if failure.code.is_some_and(is_latest_media_rejection) {
            return Some(failure.clone());
        }
    }
    if decode_failed {
        return Some(decode_exhausted_failure());
    }
    last_candidate_failure.cloned()
}

fn candidate_quality_for<'a>(
    qualities: &'a [QualityInfo],
    candidate: &StreamCandidate,
) -> Option<&'a QualityInfo> {
    let qn = actual_qn(candidate);
    if qn == 0 {
        return None;
    }
    qualities.iter().find(|quality| quality.qn == qn)
}

fn candidate_structurally_available(
    qualities: &[QualityInfo],
    candidate: &StreamCandidate,
) -> bool {
    let Some(url) = candidate.url.as_deref() else {
        return false;
    };
    if url.trim().is_empty() {
        return false;
    }
    if matches!(
        candidate.format,
        StreamFormat::Dash | StreamFormat::AudioOnly
    ) {
        return false;
    }
    if candidate_quality_for(qualities, candidate).is_some_and(|quality| {
        quality
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
    }) {
        return false;
    }
    true
}

fn candidate_explicitly_unsupported(
    qualities: &[QualityInfo],
    candidate: &StreamCandidate,
    support: &ViewCodecSupport,
) -> bool {
    match candidate.codec {
        Some(Codec::H264) => support.h264 == Some(false),
        Some(Codec::H265) => support.h265 == Some(false),
        Some(Codec::Av1) => support.av1 == Some(false),
        Some(Codec::Aac) => true,
        Some(Codec::Unknown) | None => candidate_quality_for(qualities, candidate)
            .is_some_and(|quality| selection::unsupported(quality, support)),
    }
}

/// 存在结构上可尝试的候选，但全部被本机明确不支持的编码排除时返回 true。
fn no_compatible_codecs(
    qualities: &[QualityInfo],
    groups: &[StreamGroup],
    support: &ViewCodecSupport,
) -> bool {
    let mut saw_available = false;
    for group in groups {
        for candidate in &group.candidates {
            if !candidate_structurally_available(qualities, candidate) {
                continue;
            }
            saw_available = true;
            if !candidate_explicitly_unsupported(qualities, candidate, support) {
                return false;
            }
        }
    }
    saw_available
}

/// 只有播放器确认过当前源首帧的稳定清单才恢复重试预算；仅出清单后退出不能无限续命。
fn exit_is_stable(playlist_stable: bool, first_frame_confirmed: bool) -> bool {
    playlist_stable && first_frame_confirmed
}

fn record_candidate_failure(
    handle: &Slot,
    room_id: &str,
    platform: &str,
    qualities: &[QualityInfo],
    qn: u32,
    failure: BaselineFailure,
) {
    let mut state = handle.lock();
    let scene = state.scene_stamp(room_id);
    state.note_baseline_candidate_failure(platform, qualities, qn, failure, scene);
}

/// `-i` 之后的转封装输出参数。网络输入（URL、请求头、本机中转参数）全部由 MediaInput 提供，
/// 这里不再读取 candidate.url / candidate.headers。
fn view_ffmpeg_args(candidate: &StreamCandidate) -> Vec<String> {
    let mut args = Vec::with_capacity(28);
    args.extend([
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
    ]);
    // macOS WKWebView MSE 仅认 hvc1 盒标签，FFmpeg 封装 HEVC fMP4 默认写 hev1；
    // 显式指定 -tag:v hvc1 让 Safari/WKWebView 与 Chromium MSE 均能直接解码。
    if candidate.codec == Some(Codec::H265) {
        args.push("-tag:v".into());
        args.push("hvc1".into());
    }
    // B 站 HLS/TS 线路的音频是 AAC-ADTS；直接 copy 进 fMP4 会报
    // "Malformed AAC bitstream detected"，一个分片都写不出来。
    // 对 FLV 的 AAC 源该 bsf 是空操作，统一加上即可。
    args.extend([
        "-bsf:a".into(),
        "aac_adtstoasc".into(),
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        "1".into(),
        "-hls_list_size".into(),
        "6".into(),
        "-hls_flags".into(),
        "delete_segments+append_list+omit_endlist+temp_file".into(),
        "-hls_segment_type".into(),
        "fmp4".into(),
        "-hls_fmp4_init_filename".into(),
        "init.mp4".into(),
        "-hls_segment_filename".into(),
        "seg_%05d.m4s".into(),
        "index.m3u8".into(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};

    fn candidate(format: StreamFormat, codec: Codec, qn: u32) -> StreamCandidate {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("qn".to_string(), qn.to_string());
        StreamCandidate {
            id: format!("{qn}"),
            name: format!("{qn}"),
            weight: qn as f64,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("http://example.com/live".into()),
            headers: Default::default(),
            attrs,
        }
    }

    fn quality_info(qn: u32, label: &str, available: bool, codecs: &[&str]) -> QualityInfo {
        QualityInfo {
            qn,
            label: label.to_string(),
            available,
            codec: codecs.first().map(|codec| (*codec).to_string()),
            codecs: codecs.iter().map(|codec| (*codec).to_string()).collect(),
            ..Default::default()
        }
    }

    fn codec_support(
        h264: Option<bool>,
        h265: Option<bool>,
        av1: Option<bool>,
    ) -> ViewCodecSupport {
        ViewCodecSupport {
            h264,
            h265,
            av1,
            ..Default::default()
        }
    }

    fn reason_context<'a>(
        target: u32,
        actual_qn: u32,
        relation: &'a str,
        preferred_line: Option<&'a str>,
        actual_line: &'a str,
        decode_failed_qns: &'a [u32],
        baseline_failure: Option<BaselineFailure>,
    ) -> QualityReasonContext<'a> {
        QualityReasonContext {
            target,
            actual_qn,
            relation,
            preferred_line,
            actual_line,
            decode_failed_qns,
            baseline_failure,
        }
    }

    #[test]
    fn prefers_h264_flv_over_hevc() {
        let same_tier = StreamGroup {
            name: "line".into(),
            priority: 0,
            candidates: vec![
                candidate(StreamFormat::Flv, Codec::H265, 10000),
                candidate(StreamFormat::Flv, Codec::H264, 10000),
            ],
        };
        let qualities = vec![quality_info(10000, "1080P 高码率", true, &["h264", "h265"])];
        let support = codec_support(None, Some(true), None);
        let (picked, _) = selection::pick(
            "bilibili",
            &qualities,
            &[same_tier],
            10000,
            None,
            0,
            &support,
        )
        .expect("同档有候选");
        assert_eq!(picked.codec, Some(Codec::H264));

        let cross = StreamGroup {
            name: "line".into(),
            priority: 0,
            candidates: vec![
                candidate(StreamFormat::Flv, Codec::H265, 25000),
                candidate(StreamFormat::Flv, Codec::H264, 10000),
            ],
        };
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let hevc_supported = codec_support(Some(true), Some(true), None);
        let (picked, _) = selection::pick(
            "bilibili",
            &qualities,
            std::slice::from_ref(&cross),
            VIEW_QN_HIGHEST,
            None,
            0,
            &hevc_supported,
        )
        .expect("最高可用应有候选");
        assert_eq!(actual_qn(&picked), 25000);

        let hevc_unsupported = codec_support(Some(true), Some(false), None);
        let (picked, _) = selection::pick(
            "bilibili",
            &qualities,
            std::slice::from_ref(&cross),
            VIEW_QN_HIGHEST,
            None,
            0,
            &hevc_unsupported,
        )
        .expect("应回退到可播放的 H.264");
        assert_eq!(actual_qn(&picked), 10000);

        let (picked, _) = selection::pick(
            "bilibili",
            &qualities,
            std::slice::from_ref(&cross),
            10000,
            None,
            0,
            &hevc_supported,
        )
        .expect("手选 1080P 不应跳到更高档");
        assert_eq!(actual_qn(&picked), 10000);
    }

    #[test]
    fn skips_candidates_without_url() {
        let mut broken = candidate(StreamFormat::Flv, Codec::H264, 10000);
        broken.url = None;
        let group = StreamGroup {
            name: "line".into(),
            priority: 0,
            candidates: vec![broken],
        };
        assert!(selection::pick(
            "bilibili",
            &[quality_info(10000, "1080P", true, &["h264"])],
            &[group],
            10000,
            None,
            0,
            &ViewCodecSupport::default(),
        )
        .is_none());
    }

    #[tokio::test]
    async fn view_repair_wait_ignores_unrelated_events_then_resumes_without_a_timer() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&root.path().join("test.db")).unwrap();
        db.exec_batch_for_test("INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,created_at,updated_at) VALUES ('view','test','1','','','',0,0)").unwrap();
        let handle = Arc::new(Slot::new(db.get_room("view").unwrap().unwrap()));
        let (tx, mut rx) = tokio::sync::watch::channel(0);
        let recovered = std::sync::atomic::AtomicBool::new(false);
        let wait = wait_next_round(&handle, 0, &mut rx, None, || {
            recovered.load(std::sync::atomic::Ordering::SeqCst)
        });
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        tx.send(1).unwrap();
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        recovered.store(true, std::sync::atomic::Ordering::SeqCst);
        tx.send(2).unwrap();
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap();
    }

    #[test]
    fn huya_view_denial_honors_cooldown_without_affecting_recording_or_other_rooms() {
        let broker = StreamBroker::new();
        broker.note_view_rejection("room", 429, 45);
        broker.note_view_rejection("room", 403, 5);
        let remaining = broker.view_backoff("room").unwrap();
        assert!(remaining > Duration::from_secs(43));
        assert!(broker.recording_backoff("room").is_none());
        assert!(broker.view_backoff("other").is_none());
        let mode = WaitMode::Source(remaining);
        assert_eq!(mode.delay(1), Some(remaining));
        let mut state = SlotState::new(0);
        assert!(state.claim_supervisor());
        assert!(state.publish_failure_detailed(0, 1, None, "denied", mode));
        assert!(state.retry_at.unwrap() > crate::clock::now_ms() + 42000);
        assert!(state.waiting_reason.is_none());
    }

    #[tokio::test]
    async fn closing_waits_for_in_progress_cleanup_then_removes_session() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&root.path().join("test.db")).unwrap();
        db.exec_batch_for_test("INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,created_at,updated_at) VALUES ('view','test','1','','','',0,0)").unwrap();
        let slot = Slot::new(db.get_room("view").unwrap().unwrap());
        let dir = root.path().join("session");
        std::fs::create_dir(&dir).unwrap();
        slot.lock().dir = Some(dir.clone());
        let server = StreamServer::start().await.unwrap();
        let guard = slot.cleanup.lock().await;
        let close = ViewManager::clean_slot(&server, &slot, false);
        tokio::pin!(close);
        assert!(futures_util::poll!(close.as_mut()).is_pending());
        drop(guard);
        close.await;
        assert!(!dir.exists() && slot.lock().dir.is_none());
    }

    #[test]
    fn supervisor_claim_and_terminal_handoff_share_one_state() {
        let mut state = SlotState::new(0);
        assert!(state.claim_supervisor());
        assert!(!state.claim_supervisor());
        state.generation += 1;
        assert!(!state.publish_failure(0, MAX_RETRIES + 1, "old"));
        assert!(state.alive && state.retry_at.is_none() && state.error.is_none());
        assert!(state.publish_failure(1, MAX_RETRIES + 1, "current"));
        assert!(!state.alive);
        assert!(state.claim_supervisor());
    }

    #[test]
    fn view_generation_follows_the_slot_not_its_media_source() {
        let mut state = SlotState::new(0);
        let first = state.info(0, "a").view_generation.unwrap();
        state.source_generation = Some("source".into());
        state.generation += 1;
        state.clear_source_result();
        assert_eq!(state.info(0, "a").view_generation.as_ref(), Some(&first));
        assert_ne!(SlotState::new(0).info(0, "a").view_generation, Some(first));
    }

    #[test]
    fn replace_same_room_revives_dead_slot_and_keeps_live_slot_idempotent() {
        let mut dead = SlotState::new(10000);
        dead.alive = false;
        dead.closed = false;
        dead.generation = 4;
        dead.status = "error".into();
        dead.error = Some("拉流失败".into());
        dead.retry_at = Some(123);
        assert!(
            prepare_same_room_replace(&mut dead),
            "死槽 replace(同房) 应触发复活"
        );
        assert_eq!(dead.generation, 5);
        assert_eq!(dead.status, "starting");
        assert!(dead.error.is_none());
        assert!(dead.retry_at.is_none());
        assert!(dead.claim_supervisor(), "复活后应能重新拉起监督器");

        dead.alive = true;
        dead.status = "playing".into();
        let generation = dead.generation;
        assert!(!prepare_same_room_replace(&mut dead), "活槽应保持幂等");
        assert_eq!(dead.generation, generation);
        assert!(dead.alive);
        assert!(!dead.claim_supervisor(), "活槽不应重复拉起监督器");
    }

    #[test]
    fn set_line_same_line_revives_dead_slot_and_keeps_live_slot_idempotent() {
        let mut dead = SlotState::new(10000);
        dead.preferred_line = Some("line-a".into());
        dead.alive = false;
        dead.closed = false;
        dead.generation = 7;
        dead.status = "error".into();
        dead.error = Some("线路失败".into());
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-a".into())),
            Some(true)
        );
        assert_eq!(dead.generation, 8);
        assert_eq!(dead.status, "starting");
        assert!(dead.error.is_none());
        assert!(dead.claim_supervisor(), "复活后应能重新拉起监督器");

        dead.alive = true;
        dead.status = "playing".into();
        let generation = dead.generation;
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-a".into())),
            None,
            "同线路活槽应保持幂等"
        );
        assert_eq!(dead.generation, generation);
        assert!(dead.alive);
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-b".into())),
            Some(false),
            "活槽切换线路交给现有监督器按新 generation 重启"
        );
        assert_eq!(dead.generation, generation + 1);
        assert_eq!(dead.preferred_line.as_deref(), Some("line-b"));
    }

    #[tokio::test]
    async fn cleanup_retry_recovers_from_transient_failures_and_stays_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("slot-cache");
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(target.join("nested/seg.m4s"), b"x").unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_remove_dir(&target, CLEANUP_RETRIES, Duration::from_millis(1), {
            let attempts = attempts.clone();
            move |path| {
                let path = path.to_path_buf();
                let attempts = attempts.clone();
                async move {
                    let count = attempts.fetch_add(1, Ordering::SeqCst);
                    if count < 3 {
                        return Err(std::io::Error::other("ERROR_DIR_NOT_EMPTY"));
                    }
                    tokio::fs::remove_dir_all(path).await
                }
            }
        })
        .await;
        assert!(result.is_ok(), "临时失败后应在有限重试内删净目录");
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        assert!(!target.exists());

        let attempts = Arc::new(AtomicUsize::new(0));
        let bounded = tokio::time::timeout(
            Duration::from_secs(1),
            retry_remove_dir(&target, CLEANUP_RETRIES, Duration::from_millis(1), {
                let attempts = attempts.clone();
                move |_path| {
                    let attempts = attempts.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        Err(std::io::Error::other("still busy"))
                    }
                }
            }),
        )
        .await
        .expect("重试必须有界，不能无限挂起");
        assert!(bounded.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), CLEANUP_RETRIES);
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(2), Duration::from_secs(2));
        assert_eq!(backoff(4), Duration::from_secs(8));
        assert_eq!(backoff(9), RETRY_MAX);
    }

    fn line_group(name: &str, url: Option<&str>) -> StreamGroup {
        let mut item = candidate(StreamFormat::Flv, Codec::H264, 10000);
        item.url = url.map(str::to_string);
        StreamGroup {
            name: name.into(),
            priority: 0,
            candidates: vec![item],
        }
    }

    #[test]
    fn huya_unstable_auto_view_rotates_only_matching_lines_within_existing_rounds() {
        let mut groups = vec![
            line_group("A", Some("a")),
            line_group("lower", Some("c")),
            line_group("B", Some("b")),
            line_group("empty", None),
        ];
        groups[1].candidates[0] = candidate(StreamFormat::Flv, Codec::H264, 250);
        let qualities = vec![
            quality_info(10000, "蓝光", true, &["h264"]),
            quality_info(250, "超清", true, &["h264"]),
        ];
        let support = ViewCodecSupport::default();
        let line = |preferred, n| {
            selection::pick("huya", &qualities, &groups, 0, preferred, n, &support)
                .unwrap()
                .1
                .name
        };
        let mut t = RetryTracker::default();
        t.enter_round(1);
        for code in ["ffmpeg_failed", "stream_interrupted"] {
            assert_eq!(line(None, t.consecutive_stream_ends), "A");
            t.note_stream_end("huya", Some(code));
        }
        assert_eq!(line(None, t.consecutive_stream_ends), "B");
        assert_eq!(line(Some("A"), t.consecutive_stream_ends), "A");
        assert_eq!(line(None, 3), "A");
        assert_eq!(
            selection::pick("huya", &qualities, &groups[..2], 0, None, 2, &support,)
                .unwrap()
                .1
                .name,
            "A"
        );
        for code in [
            "platform_throttled",
            "proxy_config",
            "proxy_restricted",
            "proxy_retry",
        ] {
            t.note_stream_end("huya", Some("stream_interrupted"));
            t.note_stream_end("huya", Some(code));
            assert_eq!(t.consecutive_stream_ends, 0);
        }
        t.note_stream_end("douyin", Some("stream_interrupted"));
        assert_eq!(t.consecutive_stream_ends, 0);
        t.note_stream_end("huya", Some("ffmpeg_failed"));
        t.note_stable_playback();
        assert_eq!(t.consecutive_stream_ends, 0);
        t.note_stream_end("huya", Some("ffmpeg_failed"));
        t.enter_round(2);
        assert_eq!(t.consecutive_stream_ends, 0);
    }

    #[test]
    fn preferred_line_wins() {
        let groups = vec![
            line_group("A", Some("https://a/1.flv")),
            line_group("B", Some("https://b/1.flv")),
        ];
        let qualities = [quality_info(10000, "原画", true, &["h264"])];
        let support = ViewCodecSupport::default();
        let (picked, group) =
            selection::pick("bilibili", &qualities, &groups, 0, Some("B"), 0, &support)
                .expect("应该挑到候选");
        assert_eq!(group.name, "B");
        assert_eq!(picked.url.as_deref(), Some("https://b/1.flv"));
    }

    #[test]
    fn hevc_view_fmp4_sets_hvc1_tag_and_h264_does_not() {
        let hevc_args = view_ffmpeg_args(&candidate(StreamFormat::Flv, Codec::H265, 10000));
        let tag_pos = hevc_args
            .iter()
            .position(|arg| arg == "-tag:v")
            .expect("HEVC 直播 fMP4 必须携带 -tag:v hvc1");
        assert_eq!(hevc_args.get(tag_pos + 1).map(String::as_str), Some("hvc1"));

        let h264_args = view_ffmpeg_args(&candidate(StreamFormat::Flv, Codec::H264, 10000));
        assert!(!h264_args.iter().any(|arg| arg == "-tag:v"));
    }

    #[test]
    fn preferred_line_without_url_falls_back() {
        let groups = vec![
            line_group("A", Some("https://a/1.flv")),
            line_group("C", None),
        ];
        let qualities = [quality_info(10000, "原画", true, &["h264"])];
        let support = ViewCodecSupport::default();
        let (_, group) =
            selection::pick("bilibili", &qualities, &groups, 0, Some("C"), 0, &support)
                .expect("应该回退到可用线路");
        assert_eq!(group.name, "A");
    }

    #[test]
    fn unknown_preferred_line_falls_back() {
        let groups = vec![line_group("A", Some("https://a/1.flv"))];
        let qualities = [quality_info(10000, "原画", true, &["h264"])];
        let support = ViewCodecSupport::default();
        let (_, group) =
            selection::pick("bilibili", &qualities, &groups, 0, Some("Z"), 0, &support)
                .expect("应该回退到可用线路");
        assert_eq!(group.name, "A");
    }

    #[test]
    fn early_exit_and_timeout_messages_are_distinct() {
        let early = early_exit_message(Some(1));
        assert!(early.contains("拉流进程异常退出（退出码 1）"), "{early}");
        assert!(!early.contains("起播超时"), "提前退出不能误报超时：{early}");
        assert!(READY_TIMEOUT_MESSAGE.contains("起播超时"));
        assert!(!READY_TIMEOUT_MESSAGE.contains("拉流进程异常退出"));
        assert_ne!(early, READY_TIMEOUT_MESSAGE);
        let normal_end = early_exit_message(Some(0));
        let expected_end = crate::i18n::text(
            "直播流在开始播放前已结束",
            "The live stream ended before playback started.",
        );
        assert_eq!(normal_end.as_str(), expected_end);
        assert!(
            !normal_end.contains("异常退出"),
            "退出码 0 不应恐吓为异常：{normal_end}"
        );
        assert!(
            !normal_end.contains("退出码 0"),
            "界面不暴露原始退出码：{normal_end}"
        );
        assert!(!normal_end.contains("起播超时"), "{normal_end}");
        assert_ne!(normal_end, READY_TIMEOUT_MESSAGE);
        let signal = early_exit_message(None);
        assert!(signal.contains("被信号终止"), "{signal}");
        assert!(!signal.contains("起播超时"));
    }

    #[test]
    fn ffmpeg_log_tail_is_bounded_and_redacts_url_query_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ffmpeg.log");
        let mut body = String::new();
        for index in 0..40 {
            body.push_str(&format!("log line {index}\n"));
        }
        body.push_str(
            "https://cdn.example.com/live/stream.flv?token=SECRET_TOKEN&sign=SECRET_SIGN\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = read_ffmpeg_log_tail(&path).expect("应读到日志尾行");
        let lines: Vec<&str> = tail.lines().collect();
        assert!(lines.len() <= FFMPEG_LOG_TAIL_LINES, "尾行不应超过 20 行");
        assert!(!tail.contains("SECRET_TOKEN"));
        assert!(!tail.contains("SECRET_SIGN"));
        assert!(tail.contains("token=***"), "脱敏后应保留参数键：{tail}");
        assert!(tail.contains("sign=***"));
        assert!(tail.contains("log line 39"), "应包含最后几行诊断");

        let empty = dir.path().join("empty.log");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_ffmpeg_log_tail(&empty).is_none());
        assert!(read_ffmpeg_log_tail(&dir.path().join("missing.log")).is_none());
    }

    #[test]
    fn early_exit_uses_input_failure_before_generic_ffmpeg_code() {
        for (input, controlled, early, retry) in [
            (None, true, true, true),
            (None, false, true, false),
            (None, true, false, false),
            (Some("media_upstream"), true, true, true),
            (Some("proxy_config"), true, true, false),
            (Some("proxy_unavailable"), true, true, false),
            (Some("media_tls"), true, true, false),
        ] {
            let mut failure = RoundFailure::from_error(&AppError::Ffmpeg("exit".into()));
            assert_eq!(
                failure.start_candidate_failure(input, controlled, early),
                retry
            );
            if input.is_some() {
                assert_eq!(failure.code, input);
            }
        }
    }

    #[test]
    fn proxy_failure_codes_select_bounded_network_or_timerless_repair() {
        assert_eq!(
            wait_mode_for(Some("proxy_config")),
            WaitMode::Repair,
            "配置错误暂停等待修复"
        );
        assert_eq!(
            wait_mode_for(Some("proxy_restricted")),
            WaitMode::Repair,
            "明确目标限制暂停等待修复"
        );
        for code in ["proxy_unavailable", "proxy_retry", "proxy_stale"] {
            assert_eq!(wait_mode_for(Some(code)), WaitMode::Network, "{code}");
            assert!(is_proxy_error(Some(code)), "{code}");
        }
        for code in ["media_incompatible", "ffmpeg_failed", "stream_interrupted"] {
            assert_eq!(wait_mode_for(Some(code)), WaitMode::Backoff, "{code}");
            assert!(!is_proxy_error(Some(code)), "{code}");
        }
        assert_eq!(wait_mode_for(None), WaitMode::Backoff);
        assert!(!is_proxy_error(None));

        assert!(is_rebuildable(Some("proxy_retry")));
        assert!(is_rebuildable(Some("proxy_stale")));
        for code in [
            Some("proxy_unavailable"),
            Some("proxy_config"),
            Some("proxy_restricted"),
            Some("media_incompatible"),
            Some("ffmpeg_failed"),
            None,
        ] {
            assert!(!is_rebuildable(code), "{code:?} 不应本轮立即换线");
        }
        assert!(is_proxy_error(Some("proxy_config")));
        assert!(is_proxy_error(Some("proxy_restricted")));
        assert!(is_proxy_error(Some("proxy_unavailable")));

        // 一轮只允许一次安全换线：首次可重建故障可换，同一轮第二次失败按本轮失败计数。
        assert!(should_switch_round(Some("proxy_retry"), false));
        assert!(should_switch_round(Some("proxy_stale"), false));
        assert!(!should_switch_round(Some("proxy_retry"), true));
        assert!(!should_switch_round(Some("proxy_stale"), true));
        assert!(!should_switch_round(Some("proxy_unavailable"), false));
        assert!(!should_switch_round(Some("proxy_config"), false));
        assert!(!should_switch_round(Some("proxy_restricted"), false));
        assert!(!should_switch_round(Some("media_incompatible"), false));
        assert!(!should_switch_round(None, false));
    }

    #[test]
    fn repair_wait_has_no_timer_or_attempt_exhaustion() {
        let mut state = SlotState::new(10000);
        state.generation = 1;
        state.alive = true;
        assert!(state.publish_failure_detailed(
            1,
            1,
            Some("proxy_config"),
            "代理配置错误，请修复",
            WaitMode::Repair
        ));
        assert_eq!(state.status, "reconnecting");
        assert_eq!(state.waiting_reason.as_deref(), Some(WAITING_REPAIR));
        assert_eq!(state.error_code.as_deref(), Some("proxy_config"));
        assert!(state.retry_at.is_none(), "配置错误不能有周期重试定时");
        assert!(state.alive);
        // 即使此前失败次数已超过上限，修复等待也保持暂停，等待配置/重检唤醒。
        assert!(state.publish_failure_detailed(
            1,
            MAX_RETRIES + 3,
            Some("proxy_restricted"),
            "受限目标等待处理",
            WaitMode::Repair
        ));
        assert!(state.alive);
        assert_eq!(state.status, "reconnecting");
        assert_eq!(state.waiting_reason.as_deref(), Some(WAITING_REPAIR));
        assert_eq!(state.error_code.as_deref(), Some("proxy_restricted"));
        assert!(state.retry_at.is_none());

        let info = state.info(0, "room");
        assert_eq!(info.error_code.as_deref(), Some("proxy_restricted"));
        assert_eq!(info.waiting_reason.as_deref(), Some(WAITING_REPAIR));
        assert!(info.retry_at.is_none());
    }

    #[test]
    fn network_wait_is_bounded_and_terminal_slot_does_not_revive() {
        let mut state = SlotState::new(10000);
        state.generation = 3;
        state.alive = true;
        let mut tracker = RetryTracker::default();
        assert!(!tracker.enter_round(3), "新代次首轮使用 fresh=false");
        assert!(state.publish_failure_detailed(
            3,
            tracker.note_failure(),
            Some("proxy_unavailable"),
            "双路不可用",
            WaitMode::Network
        ));
        assert_eq!(state.status, "reconnecting");
        assert_eq!(state.waiting_reason.as_deref(), Some(WAITING_NETWORK));
        assert_eq!(state.error_code.as_deref(), Some("proxy_unavailable"));
        assert!(state.retry_at.is_some());
        assert!(state.alive);

        // 订阅提前唤醒：fresh=true 但次数保留，不重置预算。
        assert!(tracker.enter_round(3));
        assert_eq!(tracker.attempts(), 1);
        let mut attempts = 1;
        while tracker.attempts() <= MAX_RETRIES {
            attempts = tracker.note_failure();
            assert!(state.publish_failure_detailed(
                3,
                attempts,
                Some("proxy_unavailable"),
                "双路不可用",
                WaitMode::Network
            ));
            if attempts > MAX_RETRIES {
                break;
            }
            assert!(state.alive, "上限内保持等待网络");
            assert_eq!(state.status, "reconnecting");
            assert_eq!(state.waiting_reason.as_deref(), Some(WAITING_NETWORK));
        }
        assert_eq!(attempts, MAX_RETRIES + 1);
        assert!(!state.alive, "耗尽后进入手动重试终态");
        assert_eq!(state.status, "error");
        assert!(state.waiting_reason.is_none());
        assert!(state.retry_at.is_none());
        assert_eq!(state.error_code.as_deref(), Some("proxy_unavailable"));

        // 终态后的迟到回包或订阅唤醒不能把槽位复活。
        assert!(!state.publish_failure_detailed(
            3,
            1,
            Some("proxy_unavailable"),
            "迟到回包",
            WaitMode::Network
        ));
        assert!(!state.alive);
        assert_eq!(state.error_code.as_deref(), Some("proxy_unavailable"));
        assert_eq!(state.status, "error");

        // 只有显式重试/换代才能重新占用监督器。
        assert!(state.claim_supervisor());
        state.generation = 2;
        assert!(!state.publish_failure_detailed(
            3,
            1,
            Some("proxy_unavailable"),
            "旧代次",
            WaitMode::Network
        ));
        assert_eq!(state.error_code.as_deref(), Some("proxy_unavailable"));
    }

    async fn decode_live_frame(mut response: reqwest::Response) {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(ffmpeg::resolve().expect("FFmpeg"))
            .args([
                "-v",
                "error",
                "-f",
                "flv",
                "-i",
                "pipe:0",
                "-map",
                "0:v:0",
                "-frames:v",
                "1",
                "-f",
                "framemd5",
                "pipe:1",
            ])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut total = 0;
        while total < 4 * 1024 * 1024 {
            let Ok(Some(chunk)) = response.chunk().await else {
                break;
            };
            if stdin.write_all(&chunk).await.is_err() {
                break;
            }
            total += chunk.len();
        }
        drop(stdin);
        drop(response);
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("0,")),
            "未解码到视频帧"
        );
    }

    /// 两端都走受控入口，禁止回退到原始 URL。只向管道送入内存数据。
    #[tokio::test]
    #[ignore = "需要公开在播的 FLV 房间、联网及 FFmpeg"]
    async fn public_flv_pair_decodes_without_direct_fallback() {
        use crate::proxy::media::{prepare_shared, share::ShareRole};
        let platform = std::env::var("OMNIREC_PAIR_PLATFORM").unwrap();
        assert!(matches!(
            platform.as_str(),
            "douyu" | "douyin" | "bilibili" | "huya"
        ));
        assert!(!crate::credential::has(&platform));
        let key = std::env::var("OMNIREC_PAIR_ROOM").unwrap();
        let room = crate::platform::adapter_for(&platform)
            .unwrap()
            .resolve(&format!("{platform}:{key}"))
            .expect("无法解析公开房间");
        let broker = StreamBroker::new();
        let routed = broker
            .media_plan(&room, 0, false)
            .await
            .unwrap_or_else(|e| panic!("plan failed {}", e.code()));
        let (candidate, group) = selection::pick(
            &platform,
            &routed.qualities,
            &routed.groups,
            0,
            None,
            0,
            &ViewCodecSupport::default(),
        )
        .expect("no candidate");
        println!(
            "pair candidate format={} known_codec={} qn={}",
            candidate.format.as_str(),
            candidate.codec.is_some(),
            candidate
                .attrs
                .get("qn")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0)
        );
        assert_eq!(candidate.format, StreamFormat::Flv);
        let source = candidate
            .url
            .as_deref()
            .and_then(|raw| url::Url::parse(raw).ok())
            .unwrap();
        if platform == "douyin" {
            if let Some(label) = source
                .domain()
                .and_then(|host| host.strip_suffix(".douyincdn.com"))
            {
                println!("pair douyin_cdn={label}");
            }
        }
        println!(
            "pair https={} douyin_pull={}",
            source.scheme() == "https",
            source
                .domain()
                .is_some_and(|d| d.ends_with(".douyinliving.com"))
        );
        let prepare = |role| {
            prepare_shared(
                &routed.route,
                &candidate,
                broker.share_context(
                    "pair-test",
                    &room,
                    None,
                    &group,
                    &candidate,
                    &routed,
                    role,
                    role == ShareRole::Viewer,
                ),
                |_, _| {},
            )
        };
        let viewer = prepare(ShareRole::Viewer)
            .await
            .unwrap_or_else(|e| panic!("viewer failed {}", e.code()));
        let recorder = if platform == "douyin" {
            // 真实录制独立取流。复用观看候选无法覆盖两次 enter 的追踪号与签名变化。
            tokio::time::sleep(Duration::from_secs(2)).await;
            let plan =
                crate::platform::for_recording(broker.media_plan_scene(&room, 0, true, false))
                    .await
                    .unwrap_or_else(|e| panic!("record plan failed {}", e.code()));
            assert!(!Arc::ptr_eq(&routed.plan, &plan.plan));
            let (rec, line) = selection::pick(
                &platform,
                &plan.qualities,
                &plan.groups,
                0,
                None,
                0,
                &ViewCodecSupport::default(),
            )
            .expect("no recording candidate");
            println!(
                "pair same_line={} same_bitrate={} verified_traces={}",
                line.name == group.name,
                candidate.bitrate_kbps == rec.bitrate_kbps,
                [&candidate, &rec]
                    .iter()
                    .all(|c| c.attrs.contains_key("douyinTracePrefix"))
            );
            let ctx = broker.share_context(
                "pair-test",
                &room,
                None,
                &line,
                &rec,
                &plan,
                ShareRole::Recorder,
                false,
            );
            // 只记录相等性，便于区分独立计划发生变化和同源晚加入失败。
            use crate::proxy::media::share::ShareKey;
            let view_ctx = broker.share_context(
                "pair-test", &room, None, &group, &candidate, &routed, ShareRole::Viewer, true,
            );
            if let (Some(v), Some(r)) = (
                ShareKey::build(&view_ctx, &routed.route, &candidate),
                ShareKey::build(&ctx, &plan.route, &rec),
            ) {
                let other = url::Url::parse(rec.url.as_deref().unwrap()).unwrap();
                let field = |url: &url::Url, name: &str| {
                    url.query_pairs()
                        .filter(|(k, _)| k == name)
                        .map(|(_, value)| value.into_owned())
                        .collect::<Vec<_>>()
                };
                let changed = ["unique_id", "exp_hrchy", "arch_hrchy", "_neptune_token", "_report_type", "only_audio"]
                    .into_iter()
                    .filter(|name| field(&source, name) != field(&other, name))
                    .collect::<Vec<_>>();
                println!(
                    "pair key={} source={} path={} origin={} headers={} scene={} codec={} qn={} auth={} changed={changed:?}",
                    v == r, v.source == r.source, source.path() == other.path(),
                    source.origin() == other.origin(), v.headers == r.headers, v.scene == r.scene,
                    v.codec == r.codec, v.actual_qn == r.actual_qn, v.credential_generation == r.credential_generation,
                );
            }
            prepare_shared(&plan.route, &rec, ctx, |_, _| {}).await
        } else {
            prepare(ShareRole::Recorder).await
        }
        .unwrap_or_else(|e| panic!("recorder failed {}", e.code()));
        assert!(viewer.is_shared() && recorder.is_shared(), "not shared");
        assert!(viewer.share_upstream_id().is_some());
        assert_eq!(viewer.share_upstream_id(), recorder.share_upstream_id());
        assert!(
            viewer.url != recorder.url
                && [&viewer, &recorder]
                    .iter()
                    .all(|i| i.url.starts_with("http://127.0.0.1:") && i.headers.is_empty())
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(18))
            .build()
            .unwrap();
        let open = |url: String| {
            let request = client.get(url);
            async move {
                let response = request
                    .send()
                    .await
                    .unwrap_or_else(|_| panic!("open failed"));
                assert_eq!(response.status().as_u16(), 200);
                response
            }
        };
        let (view, record) = tokio::join!(open(viewer.url.clone()), open(recorder.url.clone()));
        decode_live_frame(view).await;
        drop(viewer);
        decode_live_frame(record).await;
        assert!(recorder.failure().is_none() && !recorder.is_shared());
        println!("pair shared=true decoded=2 survivor=true");
    }

    /// 用公开在播房间验证手动重连。只解码一个视频帧，不保存媒体文件，
    /// 上游地址、本机转发令牌和请求头均不写入测试输出或 FFmpeg 参数。
    #[tokio::test]
    #[ignore = "需要在播的斗鱼房间、联网及 FFmpeg"]
    async fn douyu_public_view_retry_decodes_a_new_first_frame() {
        let broker = StreamBroker::new();
        let key = std::env::var("OMNIREC_DOUYU_ROOM").unwrap_or_else(|_| "9999".into());
        let room = crate::platform::adapter_for("douyu")
            .unwrap()
            .resolve(&format!("douyu:{key}"))
            .expect("无法解析斗鱼房间");
        assert!(!crate::credential::has("douyu"));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap();
        let mut previous = None;
        for round in 0..3 {
            if round > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                broker.prepare_view_retry(&room);
            }
            let routed = broker
                .media_plan(&room, 0, false)
                .await
                .unwrap_or_else(|err| panic!("第 {round} 轮取流失败: {}", err.code()));
            if let Some(ref old) = previous {
                assert!(
                    !Arc::ptr_eq(&routed.plan, old),
                    "重连不得复用上一份播放计划"
                );
            }
            previous = Some(routed.plan.clone());
            let (candidate, group) = selection::pick(
                "douyu",
                &routed.qualities,
                &routed.groups,
                0,
                None,
                0,
                &ViewCodecSupport::default(),
            )
            .expect("未选出观看线路");
            assert_eq!(candidate.format, StreamFormat::Flv);
            let context = broker.share_context(
                "douyu-test",
                &room,
                None,
                &group,
                &candidate,
                &routed,
                crate::proxy::media::share::ShareRole::Viewer,
                false,
            );
            let input = match crate::proxy::media::prepare_shared(
                &routed.route,
                &candidate,
                context,
                |_, _| {},
            )
            .await
            {
                // 与观看端 FFmpeg 模式相同，直连线路不支持共享时沿用普通媒体输入。
                Err(AppError::Platform {
                    code: "media_incompatible",
                    ..
                }) if routed.route.endpoint.is_none() => {
                    crate::proxy::media::prepare(&routed.route, &candidate).await
                }
                other => other,
            }
            .unwrap_or_else(|err| panic!("第 {round} 轮准备失败: {}", err.code()));
            let mut request = client.get(&input.url);
            for (name, value) in &input.headers {
                request = request.header(name, value);
            }
            let response = request
                .send()
                .await
                .unwrap_or_else(|_| panic!("播放请求失败"));
            assert!(
                response.status().is_success(),
                "第 {round} 轮媒体 HTTP {}",
                response.status().as_u16()
            );
            decode_live_frame(response).await;
            println!("round={round} new_plan=true decoded=true");
        }
    }

    #[test]
    fn retry_tracker_only_resets_on_generation_change_or_stable_playback() {
        let mut tracker = RetryTracker::default();
        assert!(!tracker.enter_round(7), "同代初次取流 fresh=false");
        assert_eq!(tracker.note_failure(), 1);
        assert!(tracker.enter_round(7), "同代重取 fresh=true");
        assert_eq!(tracker.attempts(), 1, "同代唤醒/重取不重置次数");
        assert_eq!(tracker.note_failure(), 2);
        assert!(!tracker.enter_round(8), "换代后 fresh=false");
        assert_eq!(tracker.attempts(), 0, "换代清零次数");
        assert_eq!(tracker.note_failure(), 1);
        assert!(tracker.enter_round(8));
        // 首片 ready 只负责起播，同代短暂 ready 后退出不能清空失败预算。
        assert_eq!(tracker.attempts(), 1, "首片短暂 ready 不清空次数");
        tracker.note_stable_playback();
        assert_eq!(tracker.attempts(), 0, "持续有效播放后才清零次数");
        assert!(tracker.enter_round(8));
        assert_eq!(tracker.attempts(), 0);
    }

    #[test]
    fn brief_ready_repeated_exit_still_exhausts_bounded_retries() {
        let mut tracker = RetryTracker::default();
        assert!(!tracker.enter_round(3));
        for expected in 1..=MAX_RETRIES {
            // 模拟每轮首片短暂 ready 后马上退出：换代未变，失败次数继续累加。
            assert!(tracker.enter_round(3));
            assert_eq!(tracker.note_failure(), expected);
        }
        assert_eq!(
            tracker.note_failure(),
            MAX_RETRIES + 1,
            "短暂 ready 反复退出最终必须耗尽重试预算"
        );
        // 真正稳定播放后恢复预算，下一次失败从第 1 次重新累计。
        tracker.note_stable_playback();
        assert_eq!(tracker.attempts(), 0);
        assert_eq!(tracker.note_failure(), 1);
    }

    fn playlist_window(start: u64, count: u64, extinf: &str) -> String {
        let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
        for id in start..start + count {
            text.push_str(&format!("#EXTINF:{extinf},\nseg_{id:05}.m4s\n"));
        }
        text
    }

    #[test]
    fn playlist_stability_requires_continuous_media_segments_and_duration() {
        let mut stability = PlaybackStability::default();
        stability.observe(&playlist_window(1, 6, "1.000000"));
        assert_eq!(stability.media_ms, 6_000);
        assert!(!stability.is_stable(), "首窗 6 秒不足以稳定");
        // 进程挂住或重复同一 6 片滑窗，不能累计、也不能凭空恢复预算。
        for _ in 0..20 {
            stability.observe(&playlist_window(1, 6, "1.000000"));
        }
        assert_eq!(stability.media_ms, 6_000);
        assert!(!stability.is_stable());

        // 每次滑窗只前进 1 片，累计到 59 秒仍不稳定，第 60 秒才恢复。
        for last in 7..=59 {
            stability.observe(&playlist_window(last - 5, 6, "1.000000"));
        }
        assert_eq!(stability.media_ms, 59_000);
        assert!(!stability.is_stable(), "累计 59 秒不能恢复预算");
        // 重复最后窗口不能重复计数。
        stability.observe(&playlist_window(54, 6, "1.000000"));
        assert_eq!(stability.media_ms, 59_000);
        stability.observe(&playlist_window(55, 6, "1.000000"));
        assert!(stability.is_stable());
        assert_eq!(stability.media_ms, 60_000);
        assert_eq!(stability.segments, 60);

        // 稳定后不再推进内部计数（调用方也不再读盘）。
        stability.observe(&playlist_window(200, 6, "10.000000"));
        assert_eq!(stability.media_ms, 60_000);
    }

    #[test]
    fn playlist_stability_rejects_insufficient_output_growth_and_discontinuity() {
        let mut low = PlaybackStability::default();
        low.observe(&playlist_window(1, 6, "0.100000"));
        for last in 7..=205 {
            low.observe(&playlist_window(last - 5, 6, "0.100000"));
        }
        assert_eq!(low.segments, 205);
        assert_eq!(low.media_ms, 20_500);
        assert!(!low.is_stable(), "分片持续增加但媒体时长不足不能恢复预算");

        let mut gap = PlaybackStability::default();
        gap.observe(&playlist_window(1, 6, "1.000000"));
        gap.observe(&playlist_window(7, 6, "1.000000"));
        assert_eq!(gap.media_ms, 12_000);
        // 分片编号跳变视为不连续：旧累计清零，只把最新分片作为新基线。
        gap.observe(&playlist_window(100, 6, "1.000000"));
        assert_eq!(gap.media_ms, 0);
        assert_eq!(gap.segments, 0);
        assert!(!gap.is_stable());
        gap.observe(&playlist_window(101, 6, "1.000000"));
        assert_eq!(gap.media_ms, 1_000);
        assert!(!gap.is_stable());
    }

    #[test]
    fn playlist_parser_ignores_non_media_lines_and_keeps_extinf() {
        let playlist = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.500000,\nseg_00001.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:0.500000,\nseg_00002.m4s?token=x\n#EXTINF:1.000000,\n";
        let segments = parse_media_segments(playlist);
        assert_eq!(segments, vec![(1, 1_500), (2, 500)]);
    }

    #[tokio::test]
    async fn bounded_playlist_read_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.m3u8"),
            "#EXTM3U\n#EXTINF:1.0,\nseg_00001.m4s\n",
        )
        .unwrap();
        let text = read_playlist_bounded(dir.path())
            .await
            .expect("正常清单可读");
        assert!(text.contains("seg_00001.m4s"));

        std::fs::write(
            dir.path().join("index.m3u8"),
            "x".repeat(STABILITY_PLAYLIST_MAX_BYTES + 1),
        )
        .unwrap();
        assert!(
            read_playlist_bounded(dir.path()).await.is_none(),
            "超过读取上限的清单不能无界读取"
        );
    }

    #[test]
    fn media_rejection_message_mentions_platform_denial_only_for_media_rejection() {
        let zh = rejection_message(false, Some(403), 30);
        assert!(zh.contains("直播平台暂时拒绝访问媒体"), "{zh}");
        assert!(zh.contains("403") && zh.contains("30"), "{zh}");
        let en = rejection_message(true, Some(403), 30);
        assert!(
            en.contains("platform temporarily denied media access"),
            "{en}"
        );
        assert!(en.contains("403") && en.contains("30"), "{en}");
        let without_status = rejection_message(false, None, 5);
        assert!(
            without_status.contains("拒绝访问媒体") && without_status.contains("5"),
            "{without_status}"
        );

        let failure = source_rejection_with_status(Some(403), 30);
        assert_eq!(failure.code, Some("platform_throttled"));
        assert!(
            failure.message.contains("拒绝访问媒体")
                || failure.message.contains("denied media access"),
            "{}",
            failure.message
        );
        let generic =
            RoundFailure::from_error(&AppError::Ffmpeg("拉流进程异常退出（退出码 1）".into()));
        assert!(!generic.message.contains("拒绝访问媒体"));
        assert!(!generic.message.contains("denied media access"));
    }

    #[test]
    fn direct_ffmpeg_http_rejection_is_detected_without_local_403_false_positive() {
        for (line, expected) in [
            ("[http @ 0x1] HTTP error 403 Forbidden", Some(403)),
            ("Server returned 403 Forbidden", Some(403)),
            ("[http @ 0x1] HTTP error 401 Unauthorized", Some(401)),
            ("[http @ 0x1] HTTP error 412 Precondition Failed", Some(412)),
            ("[http @ 0x1] HTTP error 429 Too Many Requests", Some(429)),
            ("[http @ 0x1] HTTP error 500 Internal Server Error", None),
            ("[http @ 0x1] http error 403 forbidden", Some(403)),
            ("local 403 from policy", None),
            (
                "GET http://127.0.0.1:9999/s/index.m3u8 HTTP/1.1 403 Forbidden",
                None,
            ),
        ] {
            assert_eq!(direct_http_rejection(line), expected, "{line}");
        }
        let tail = "line one\n[http @ 0x1] HTTP error 403 Forbidden\n\n";
        assert_eq!(direct_rejection(tail), Some(403));
        assert_eq!(direct_rejection("Conversion failed!\n"), None);
    }

    #[test]
    fn direct_403_log_diagnosis_is_huya_only_and_skips_stop_or_historical_checks() {
        let tail = "[http @ 0x1] HTTP error 403 Forbidden\nServer returned 403 Forbidden\n";
        assert_eq!(
            direct_rejection_diagnosis("huya", true, true, tail),
            Some((403, DIRECT_REJECTION_COOLDOWN))
        );
        assert_eq!(
            direct_rejection_diagnosis("HUYA", true, true, tail),
            Some((403, DIRECT_REJECTION_COOLDOWN))
        );
        for (platform, direct, unexpected) in [
            ("bilibili", true, true),
            ("douyu", true, true),
            ("douyin", true, true),
            ("huya", false, true),
            ("huya", true, false),
        ] {
            assert_eq!(
                direct_rejection_diagnosis(platform, direct, unexpected, tail),
                None,
                "{platform}/{direct}/{unexpected} 不应新增直接流拒绝冷却"
            );
        }
        assert_eq!(
            direct_rejection_diagnosis("huya", true, true, "HTTP error 500\n"),
            None
        );
    }

    #[test]
    fn soop_view_rechecks_once_per_identity_during_the_same_playback() {
        let mut last = None;
        for identity in [2, 3, 5] {
            assert!(claim_soop_recheck(&mut last, identity));
            assert!(!claim_soop_recheck(&mut last, identity));
        }
    }

    #[test]
    fn soop_menu_snapshot_only_contains_published_options_and_expires_with_source() {
        let mut state = SlotState::new(0);
        state.alive = true;
        assert!(state.info(0, "room").source_options.is_none());
        let qualities = vec![
            quality_info(720, "720p", true, &["h264"]),
            quality_info(360, "360p", true, &["h264"]),
        ];
        state.qualities = qualities.clone();
        let item = candidate(StreamFormat::Hls, Codec::H264, 360);
        let group = StreamGroup {
            name: "SOOP".into(),
            priority: 0,
            candidates: vec![item.clone()],
        };
        for platform in ["bilibili", "douyu", "huya", "douyin", "soop"] {
            state.publish_source(
                platform,
                &item,
                &group,
                &qualities,
                &ViewCodecSupport::default(),
                &[],
                state.scene_stamp("room"),
                "1".into(),
                "local".into(),
            );
            let options = state.info(0, "room").source_options;
            if platform == "soop" {
                let options = options.unwrap();
                assert_eq!(options.qualities.len(), 2);
                assert_eq!(options.lines.len(), 1);
                assert_eq!(options.lines[0].quality, "360p");
                assert_eq!(options.lines[0].source_format.as_deref(), Some("hls"));
                assert!(!serde_json::to_string(&options)
                    .unwrap()
                    .contains("example.com"));
            } else {
                assert!(options.is_none());
            }
        }
        assert!(state.publish_terminal_failure(0, Some("soop_watch_denied"), "denied"));
        assert!(state.info(0, "room").source_options.is_none());
        assert!(state.revive_dead_slot());
        assert!(state.info(0, "room").source_options.is_none());
    }

    #[test]
    fn soop_access_prompt_waits_for_manual_action() {
        assert!(media_failure("soop_login").terminal);
        assert!(!media_failure("soop_identity_changed").terminal);
        assert!(is_latest_media_rejection("soop_identity_changed"));
        for code in [
            "soop_login",
            "soop_room_password",
            "soop_room_password_invalid",
            "soop_storage",
            "soop_record_denied",
            "soop_watch_denied",
            "soop_subscription",
            "soop_age",
            "soop_region",
            "soop_restricted",
            "network",
        ] {
            let failure = RoundFailure::from_error(&AppError::Platform {
                code,
                message: "test".into(),
            });
            assert_eq!(failure.code, Some(code));
            assert_eq!(failure.terminal, code != "network");
        }
    }

    #[test]
    fn revive_clears_stale_error_code_and_waiting_reason() {
        let mut dead = SlotState::new(10000);
        dead.alive = false;
        dead.closed = false;
        dead.generation = 4;
        dead.status = "reconnecting".into();
        dead.error_code = Some("proxy_unavailable".into());
        dead.waiting_reason = Some(WAITING_NETWORK.into());
        dead.retry_at = Some(123);
        assert!(prepare_same_room_replace(&mut dead));
        assert_eq!(dead.generation, 5);
        assert_eq!(dead.status, "starting");
        assert!(dead.error_code.is_none());
        assert!(dead.waiting_reason.is_none());
        assert!(dead.retry_at.is_none());

        let mut state = SlotState::new(10000);
        state.preferred_line = Some("line-a".into());
        state.alive = true;
        state.error_code = Some("proxy_config".into());
        state.waiting_reason = Some(WAITING_REPAIR.into());
        assert_eq!(prepare_line_update(&mut state, Some("line-a".into())), None);
        assert_eq!(state.error_code.as_deref(), Some("proxy_config"));
        assert_eq!(state.waiting_reason.as_deref(), Some(WAITING_REPAIR));
        // 活槽同线路不重启；换线路重启并清理等待信息。
        assert_eq!(
            prepare_line_update(&mut state, Some("line-b".into())),
            Some(false)
        );
        assert!(state.error_code.is_none());
        assert!(state.waiting_reason.is_none());
        assert_eq!(state.status, "starting");

        state.alive = false;
        state.error_code = Some("proxy_unavailable".into());
        state.waiting_reason = Some(WAITING_NETWORK.into());
        assert_eq!(
            prepare_line_update(&mut state, Some("line-b".into())),
            Some(true)
        );
        assert!(state.error_code.is_none());
        assert!(state.waiting_reason.is_none());
    }

    #[test]
    fn round_failure_prefers_structured_platform_code_and_redacts_message() {
        let err = AppError::Platform {
            code: "proxy_restricted",
            message: "GET https://cdn.example.com/live.flv?token=SECRET failed".into(),
        };
        let failure = RoundFailure::from_error(&err);
        assert_eq!(failure.code, Some("proxy_restricted"));
        assert!(!failure.message.contains("SECRET"), "{}", failure.message);
        assert_eq!(wait_mode_for(failure.code), WaitMode::Repair);

        let missing = RoundFailure::from_error(&AppError::FfmpegMissing);
        assert_eq!(missing.code, Some("ffmpeg_missing"));
        assert!(is_rebuildable(RoundFailure::stale().code));
        assert_eq!(RoundFailure::stale().code, Some("proxy_stale"));
        assert!(!is_rebuildable(RoundFailure::interrupted().code));
    }

    #[test]
    fn ffmpeg_output_args_do_not_embed_candidate_url_or_headers() {
        let mut item = candidate(StreamFormat::Flv, Codec::H264, 10000);
        item.url = Some("https://cdn.example.com/live.flv?token=SHOULD_NOT_LEAK".into());
        item.headers
            .insert("Cookie".into(), "SESSDATA=SHOULD_NOT_LEAK".into());
        let args = view_ffmpeg_args(&item);
        let joined = args.join(" ");
        assert!(!joined.contains("SHOULD_NOT_LEAK"), "{joined}");
        assert!(!args.iter().any(|arg| arg == "-i"));
        assert!(!args.iter().any(|arg| arg == "-headers"));
        assert!(!args.iter().any(|arg| arg == "-http_proxy"));
        assert!(joined.contains("-f hls"));
        assert_eq!(args.first().map(String::as_str), Some("-map"));
    }

    #[test]
    fn log_sanitizer_redacts_headers_query_tokens_and_controls() {
        let header = "Set-Cookie: SESSDATA=SECRET_COOKIE; bili_jct=SECRET_CSRF";
        let clean = sanitize_log_line(header);
        assert!(
            !clean.contains("SECRET_COOKIE") && !clean.contains("SECRET_CSRF"),
            "{clean}"
        );
        assert!(clean.contains("Set-Cookie:"), "{clean}");

        let auth = sanitize_log_line("Proxy-Authorization: Basic SECRET_BASIC");
        assert!(!auth.contains("SECRET_BASIC"), "{auth}");
        assert!(auth.contains("Proxy-Authorization:"), "{auth}");

        let request = sanitize_log_line(
            "[http @ 0x1] request: GET /live/abc.flv?token=SECRET_TOKEN&sign=SECRET_SIGN&deadline=99 HTTP/1.1",
        );
        assert!(
            !request.contains("SECRET_TOKEN") && !request.contains("SECRET_SIGN"),
            "{request}"
        );
        assert!(request.contains("token=***"), "{request}");
        assert!(request.contains("sign=***"), "{request}");
        assert!(
            request.contains("request: GET"),
            "保留排障需要的请求行：{request}"
        );

        let url = sanitize_log_line(
            "error opening https://cdn.example.com/live.flv?token=SECRET_URL&sig=SECRET_SIG",
        );
        assert!(
            !url.contains("SECRET_URL") && !url.contains("SECRET_SIG"),
            "{url}"
        );
        assert!(url.contains("token=***"), "{url}");

        let local = sanitize_log_line(
            "open 'http://127.0.0.1:5555/s/0123456789abcdef0123456789abcdef/sess/index.m3u8' failed",
        );
        assert!(
            !local.contains("0123456789abcdef0123456789abcdef"),
            "{local}"
        );
        assert!(local.contains("/s/***/sess/index.m3u8"), "{local}");

        let controlled = sanitize_log_line("bad\u{1b}[31m\r\nline\u{7}");
        assert!(!controlled.chars().any(char::is_control), "{controlled:?}");
        let long = format!("prefix {} suffix", "x".repeat(4096));
        let bounded = sanitize_log_text(&long, 64);
        assert!(bounded.len() <= 64, "{}", bounded.len());
        // 脱敏结果再次过滤不改变内容。
        assert_eq!(sanitize_log_line(&bounded), bounded);
        assert!(!sanitize_log_line(&url).contains("SECRET"));
    }

    #[test]
    fn line_rate_limits_writes_per_window() {
        let mut rate = LineRate::new(2);
        let start = rate.window_start;
        assert!(rate.allow_at(start));
        assert!(rate.allow_at(start));
        assert!(
            !rate.allow_at(start),
            "同一秒窗口内超出行数应丢弃但仍继续读管道"
        );
        assert!(rate.allow_at(start + Duration::from_secs(1)));
        assert!(rate.allow_at(start + Duration::from_secs(1)));
        assert!(!rate.allow_at(start + Duration::from_millis(1900)));
        assert!(rate.allow_at(start + Duration::from_secs(2)));
    }

    const TEST_LOG_LIMITS: StderrLimits = StderrLimits {
        raw_line_bytes: 96,
        line_bytes: 64,
        file_bytes: 120,
        ring_lines: 2,
        lines_per_sec: 1000,
    };

    #[tokio::test]
    async fn stderr_drain_redacts_before_disk_and_bounds_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ffmpeg.log");
        let mut body = String::new();
        for index in 0..12 {
            body.push_str(&format!(
                "line {index} Cookie: SESSDATA=SECRET_COOKIE_{index}\n"
            ));
        }
        body.push_str(
            "open http://127.0.0.1:9999/s/0123456789abcdef0123456789abcdef/s/index.m3u8?token=SECRET_TOKEN\n",
        );
        // 超长无换行刷屏：必须持续排空、整行省略，不能无限缓存。
        body.push_str(&"A".repeat(4000));
        body.push('\n');
        body.push_str("final line after flood\n");

        drain_ffmpeg_stderr(
            body.as_bytes(),
            path.clone(),
            "room-1".into(),
            "bilibili".into(),
            TEST_LOG_LIMITS,
        )
        .await;

        let written = std::fs::read_to_string(&path).expect("应写出脱敏日志");
        let bytes = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(
            bytes > 0 && bytes <= TEST_LOG_LIMITS.file_bytes,
            "日志大小必须有界：{bytes}"
        );
        assert!(!written.contains("SECRET_COOKIE"), "{written}");
        assert!(!written.contains("SECRET_TOKEN"), "{written}");
        assert!(
            !written.contains("0123456789abcdef0123456789abcdef"),
            "{written}"
        );
        assert!(
            !written.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            "超长行不能整段落盘"
        );
        assert!(written.contains("final line after flood"), "{written}");
    }

    #[tokio::test]
    async fn stderr_drain_keeps_draining_when_log_disk_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-subdir").join("ffmpeg.log");
        let body = "first failure line\nsecond failure line\nthird failure line\n";
        // 写盘路径不可用也必须读完并正常返回。
        drain_ffmpeg_stderr(
            body.as_bytes(),
            path.clone(),
            "room-2".into(),
            "douyu".into(),
            TEST_LOG_LIMITS,
        )
        .await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn stderr_drain_handles_long_line_without_newline_and_empty_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ffmpeg.log");
        let long = "B".repeat(5000);
        drain_ffmpeg_stderr(
            long.as_bytes(),
            path.clone(),
            "room-3".into(),
            "douyin".into(),
            TEST_LOG_LIMITS,
        )
        .await;
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("BBBBBBBB"), "{written}");
        assert!(!written.trim().is_empty());

        let empty_path = dir.path().join("empty.log");
        let empty: &[u8] = b"";
        drain_ffmpeg_stderr(
            empty,
            empty_path.clone(),
            "room-4".into(),
            "huya".into(),
            TEST_LOG_LIMITS,
        )
        .await;
        assert!(!empty_path.exists());
    }

    #[test]
    fn labels_use_full_platform_name_and_strip_format_codec_suffixes() {
        let mut item = candidate(StreamFormat::Flv, Codec::H264, 10000);
        item.name = "1080P 高码率（高帧率） · FLV · H.264".into();
        assert_eq!(candidate_label(&item), "1080P 高码率（高帧率）");
        item.attrs
            .insert("label".into(), "1080P 高码率（高帧率）".into());
        assert_eq!(candidate_label(&item), "1080P 高码率（高帧率）");
        assert_eq!(candidate_codec_short(&item).as_deref(), Some("h264"));
        assert_eq!(item.format.as_str(), "flv");

        let hevc = candidate(StreamFormat::Hls, Codec::H265, 25000);
        assert_eq!(candidate_codec_short(&hevc).as_deref(), Some("h265"));
        assert_eq!(hevc.format.as_str(), "hls");

        let unknown = candidate(StreamFormat::Flv, Codec::Unknown, 1);
        assert_eq!(candidate_codec_short(&unknown), None);
        assert_eq!(
            strip_candidate_suffix("2K 原画（高帧率） · HLS/fMP4 · HEVC"),
            "2K 原画（高帧率）"
        );

        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        assert_eq!(
            target_label_for(&qualities, 25000).as_deref(),
            Some("2K 原画（高帧率）")
        );
        assert_eq!(target_label_for(&qualities, 0), None);
        assert_eq!(target_label_for(&qualities, VIEW_QN_HIGHEST), None);
        assert_eq!(target_label_for(&qualities, 999), None);
    }

    #[test]
    fn quality_reason_reports_only_confirmed_factors_in_priority_order() {
        let mut permission = quality_info(400, "蓝光", false, &["h264"]);
        permission.unavailable_reason = Some("permission".into());
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
            permission,
        ];
        let default_support = ViewCodecSupport::default();
        let unsupported_hevc = codec_support(Some(true), Some(false), None);

        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &unsupported_hevc,
                &reason_context(25000, 10000, "lower", None, "线路1", &[], None,),
            ),
            Some("unsupported_codec")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(400, 10000, "lower", None, "线路1", &[], None,),
            ),
            Some("permission")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(25000, 10000, "lower", None, "线路1", &[25000], None,),
            ),
            Some("decode_failed")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(15000, 10000, "lower", None, "线路1", &[], None,),
            ),
            Some("unavailable")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(10000, 10000, "same", Some("线路2"), "线路1", &[], None,),
            ),
            Some("line_fallback")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(10000, 10000, "same", None, "线路1", &[], None,),
            ),
            None
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(
                    VIEW_QN_HIGHEST,
                    10000,
                    "lower",
                    None,
                    "线路1",
                    &[],
                    Some(BaselineFailure::Decode),
                ),
            ),
            Some("decode_failed")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(
                    VIEW_QN_HIGHEST,
                    10000,
                    "lower",
                    None,
                    "线路1",
                    &[],
                    Some(BaselineFailure::UnsupportedCodec),
                ),
            ),
            Some("unsupported_codec")
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &default_support,
                &reason_context(VIEW_QN_HIGHEST, 10000, "same", None, "线路1", &[], None,),
            ),
            None
        );
    }

    #[test]
    fn stable_highest_baseline_only_lowers_after_confirmed_failure_in_same_scene() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let mut state = SlotState::new(VIEW_QN_HIGHEST);
        state.scene_started_at = Some(100);
        state.qualities = qualities.clone();
        let scene = state.scene_stamp("room");
        state.record_stable_playback("bilibili", &qualities, 25000, scene);
        assert_eq!(state.baseline_qn, Some(25000));
        assert_eq!(state.baseline_scene, Some(scene));
        assert_eq!(
            state.relation_for("bilibili", &qualities, 10000),
            "same",
            "只有列表或更高档声明不能当成降档依据"
        );
        state.note_baseline_candidate_failure(
            "bilibili",
            &qualities,
            25000,
            BaselineFailure::Decode,
            scene,
        );
        assert_eq!(state.baseline_failure, Some(BaselineFailure::Decode));
        assert_eq!(state.relation_for("bilibili", &qualities, 10000), "lower");
        assert_eq!(
            state.relation_for("bilibili", &qualities, 25000),
            "same",
            "恢复到原档即清除降档关系"
        );
        assert_eq!(
            quality_reason(
                "bilibili",
                &qualities,
                &ViewCodecSupport::default(),
                &reason_context(
                    VIEW_QN_HIGHEST,
                    10000,
                    "lower",
                    None,
                    "线路1",
                    &[],
                    state.baseline_failure,
                ),
            ),
            Some("decode_failed")
        );

        let new_scene = SceneStamp {
            generation: scene.generation.wrapping_add(1),
            started_at: Some(200),
        };
        state.refresh_baseline_scene(new_scene);
        assert_eq!(state.baseline_qn, None);
        assert_eq!(state.baseline_failure, None);
        assert_eq!(
            state.relation_for("bilibili", &qualities, 10000),
            "same",
            "换场不继承上一次比较基准"
        );

        let mut concrete = SlotState::new(10000);
        concrete.record_stable_playback("bilibili", &qualities, 25000, scene);
        assert_eq!(concrete.baseline_qn, None, "普通手选档位不走最高可用基线");
        assert_eq!(
            concrete
                .relation_for("bilibili", &qualities, 25000)
                .as_str(),
            selection::relation("bilibili", &qualities, 10000, 25000)
        );
    }

    #[test]
    fn publish_source_clears_stale_fields_and_reports_candidate_metadata() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let mut state = SlotState::new(25000);
        state.qualities = qualities.clone();
        state.scene_started_at = Some(100);
        state.preferred_line = Some("线路2".into());
        let mut picked = candidate(StreamFormat::Flv, Codec::H264, 10000);
        picked
            .attrs
            .insert("label".into(), "1080P 高码率（高帧率）".into());
        let group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![picked.clone()],
        };
        let support = codec_support(Some(true), Some(false), None);
        let scene = state.scene_stamp("room");
        state.publish_source(
            "bilibili",
            &picked,
            &group,
            &qualities,
            &support,
            &[],
            scene,
            "gen-1".into(),
            "http://127.0.0.1/session/index.m3u8".into(),
        );
        assert_eq!(state.status, "playing");
        assert_eq!(state.source_generation.as_deref(), Some("gen-1"));
        assert_eq!(
            state.actual_label.as_deref(),
            Some("1080P 高码率（高帧率）")
        );
        assert_eq!(state.target_label.as_deref(), Some("2K 原画（高帧率）"));
        assert_eq!(state.actual_qn, 10000);
        assert_eq!(state.actual_codec.as_deref(), Some("h264"));
        assert_eq!(state.actual_format.as_deref(), Some("flv"));
        assert_eq!(state.line.as_deref(), Some("线路1"));
        assert_eq!(state.quality_relation.as_deref(), Some("lower"));
        assert_eq!(state.quality_reason.as_deref(), Some("unsupported_codec"));
        assert!(!state.source_first_frame);
        assert!(!state.source_failed);
        assert!(!state.decode_failure_pending);

        // 媒体源发布时已提供档名，只有同代播放器的解码反馈才能确认首帧。
        let published = serde_json::to_value(state.info(0, "room")).unwrap();
        assert_eq!(published["sourceGeneration"], "gen-1");
        assert_eq!(published["actualLabel"], "1080P 高码率（高帧率）");
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-0", true, None));
        assert!(!state.source_first_frame);
        assert!(state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        assert!(state.source_first_frame);
        assert_eq!(state.info(0, "room").actual_label, state.actual_label);
        state.clear_source_result();
        let cleared = state.info(0, "room");
        assert!(cleared.actual_label.is_none() && cleared.source_generation.is_none());
        assert!(!state.source_first_frame);
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));

        let mut line_state = SlotState::new(10000);
        line_state.qualities = qualities.clone();
        line_state.scene_started_at = Some(100);
        line_state.preferred_line = Some("线路2".into());
        let mut h264 = candidate(StreamFormat::Flv, Codec::H264, 10000);
        h264.attrs.insert("label".into(), "1080P 高码率".into());
        let h264_group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![h264.clone()],
        };
        let scene = line_state.scene_stamp("room");
        line_state.publish_source(
            "bilibili",
            &h264,
            &h264_group,
            &qualities,
            &ViewCodecSupport::default(),
            &[],
            scene,
            "gen-2".into(),
            "http://127.0.0.1/session/index.m3u8".into(),
        );
        assert_eq!(line_state.quality_relation.as_deref(), Some("same"));
        assert_eq!(line_state.quality_reason.as_deref(), Some("line_fallback"));
    }

    #[test]
    fn playback_feedback_accepts_first_frame_and_one_decode_failure_per_source() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let mut state = SlotState::new(VIEW_QN_HIGHEST);
        state.scene_started_at = Some(100);
        state.qualities = qualities.clone();
        state.source_generation = Some("gen-1".into());
        state.actual_qn = 25000;
        let scene = state.scene_stamp("room");
        state.record_stable_playback("bilibili", &qualities, 25000, scene);

        assert!(state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        assert!(state.source_first_frame);
        assert!(
            state.apply_playback_feedback("bilibili", "room", "gen-1", false, None),
            "首帧后仍可报一次确证解码失败"
        );
        assert_eq!(state.baseline_failure, Some(BaselineFailure::Decode));
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-1", false, None));
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        assert!(!state.apply_playback_feedback("bilibili", "room", "gen-old", true, None));
        assert!(state.decode_failure_pending);

        let mut before_frame = SlotState::new(10000);
        before_frame.source_generation = Some("gen-2".into());
        before_frame.actual_qn = 10000;
        assert!(before_frame.apply_playback_feedback("bilibili", "room", "gen-2", false, None));
        assert!(before_frame.decode_failure_pending);
        assert!(!before_frame.apply_playback_feedback("bilibili", "room", "gen-2", false, None));
        assert!(!before_frame.apply_playback_feedback("bilibili", "room", "gen-2", true, None));
        before_frame.closed = true;
        assert!(!before_frame.apply_playback_feedback("bilibili", "room", "gen-2", true, None));
    }

    #[test]
    fn switching_target_or_line_clears_old_playback_results() {
        let mut state = SlotState::new(10000);
        state.preferred_line = Some("A".into());
        state.alive = true;
        state.generation = 1;
        state.source_generation = Some("gen-1".into());
        state.source_first_frame = true;
        state.source_failed = true;
        state.decode_failure_pending = true;
        state.actual_qn = 10000;
        state.quality = Some("1080P · FLV · H.264".into());
        state.line = Some("A".into());
        state.actual_label = Some("1080P 高码率".into());
        state.target_label = Some("1080P 高码率".into());
        state.quality_relation = Some("lower".into());
        state.quality_reason = Some("decode_failed".into());
        state.actual_codec = Some("h264".into());
        state.actual_format = Some("flv".into());

        assert_eq!(
            prepare_line_update(&mut state, Some("B".into())),
            Some(false),
            "活槽换线重启"
        );
        assert_eq!(state.generation, 2);
        assert_eq!(state.status, "starting");
        assert_eq!(state.preferred_line.as_deref(), Some("B"));
        assert_eq!(state.source_generation, None);
        assert!(!state.source_first_frame);
        assert!(!state.source_failed);
        assert!(!state.decode_failure_pending);
        assert_eq!(state.actual_qn, 0);
        assert_eq!(state.quality, None);
        assert_eq!(state.line, None);
        assert_eq!(state.actual_label, None);
        assert_eq!(state.quality_relation, None);
        assert_eq!(state.quality_reason, None);
        assert_eq!(state.actual_codec, None);
        assert_eq!(state.actual_format, None);
    }

    #[test]
    fn decode_failure_exhaustion_preserves_proxy_and_platform_protection() {
        let proxy = RoundFailure {
            code: Some("proxy_restricted"),
            message: "restricted".into(),
            terminal: false,
        };
        let chosen = exhausted_failure(true, Some(&proxy)).expect("应保留代理限制");
        assert_eq!(chosen.code, Some("proxy_restricted"));
        assert!(!chosen.terminal);

        let throttled = RoundFailure {
            code: Some("platform_throttled"),
            message: "throttled".into(),
            terminal: false,
        };
        let chosen = exhausted_failure(true, Some(&throttled)).expect("应保留限流保护");
        assert_eq!(chosen.code, Some("platform_throttled"));
        assert!(!chosen.terminal);

        let media = RoundFailure {
            code: Some("media_incompatible"),
            message: "incompatible".into(),
            terminal: false,
        };
        let chosen = exhausted_failure(true, Some(&media)).expect("最新媒体拒绝不能被解码终态覆盖");
        assert_eq!(chosen.code, Some("media_incompatible"));
        assert!(!chosen.terminal);
        let chosen = exhausted_failure(false, Some(&media)).expect("传递候选级失败");
        assert_eq!(chosen.code, Some("media_incompatible"));
        assert!(exhausted_failure(false, None).is_none());

        let chosen = exhausted_failure(true, None).expect("解码失败耗尽进入终态");
        assert_eq!(chosen.code, Some("decode_failed"));
        assert!(chosen.terminal);
        assert!(
            chosen.message.contains("无法解码") || chosen.message.contains("could not be decoded"),
            "{}",
            chosen.message
        );
        assert!(!chosen.message.contains("已尝试"), "{}", chosen.message);
        assert!(
            !chosen.message.contains("tried other"),
            "{}",
            chosen.message
        );

        let no_codec = no_compatible_codec_failure();
        assert_eq!(no_codec.code, Some("unsupported_codec"));
        assert!(no_codec.terminal);
        assert!(
            no_codec.message.contains("兼容") || no_codec.message.contains("compatible"),
            "{}",
            no_codec.message
        );
        assert!(!no_codec.message.contains("已尝试"), "{}", no_codec.message);
        assert!(
            !no_codec.message.contains("tried other"),
            "{}",
            no_codec.message
        );

        let latest = media_failure("media_upstream");
        assert_eq!(latest.code, Some("media_upstream"));
        assert!(!latest.terminal);
        let proxy_media = media_failure("proxy_config");
        assert_eq!(proxy_media.code, Some("proxy_config"));
        assert!(!proxy_media.terminal);
        assert!(!proxy_media.message.is_empty());
    }

    #[test]
    fn no_compatible_codecs_requires_explicit_device_codec_rejection() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let no_hevc = codec_support(Some(true), Some(false), None);
        let unknown_hevc = codec_support(Some(true), None, None);
        let hevc = candidate(StreamFormat::Flv, Codec::H265, 25000);
        let h264 = candidate(StreamFormat::Flv, Codec::H264, 10000);
        let group = |candidates: Vec<StreamCandidate>| StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates,
        };

        assert!(no_compatible_codecs(
            &qualities,
            &[group(vec![hevc.clone()])],
            &no_hevc
        ));
        assert!(!no_compatible_codecs(
            &qualities,
            &[group(vec![hevc.clone()])],
            &unknown_hevc
        ));
        assert!(!no_compatible_codecs(
            &qualities,
            &[group(vec![hevc.clone(), h264])],
            &no_hevc
        ));

        let mut broken = hevc.clone();
        broken.url = None;
        assert!(!no_compatible_codecs(
            &qualities,
            &[group(vec![broken])],
            &no_hevc
        ));

        let mut permission = qualities.clone();
        permission[0].unavailable_reason = Some("permission".into());
        assert!(!no_compatible_codecs(
            &permission,
            &[group(vec![hevc.clone()])],
            &no_hevc
        ));

        let mut unknown_codec = hevc.clone();
        unknown_codec.codec = Some(Codec::Unknown);
        assert!(no_compatible_codecs(
            &qualities,
            &[group(vec![unknown_codec])],
            &no_hevc
        ));

        let mut dash = hevc.clone();
        dash.format = StreamFormat::Dash;
        assert!(!no_compatible_codecs(
            &qualities,
            &[group(vec![dash])],
            &no_hevc
        ));
    }

    #[test]
    fn stable_exit_requires_confirmed_first_frame() {
        assert!(exit_is_stable(true, true));
        assert!(!exit_is_stable(true, false));
        assert!(!exit_is_stable(false, true));
        assert!(!exit_is_stable(false, false));
    }

    #[test]
    fn terminal_failure_preserves_target_and_allows_manual_retry() {
        let mut state = SlotState::new(25000);
        state.alive = true;
        state.generation = 3;
        state.status = "playing".into();
        state.source_generation = Some("gen-1".into());
        state.actual_label = Some("2K 原画（高帧率）".into());
        state.target_label = Some("2K 原画（高帧率）".into());
        state.preferred_line = Some("A".into());
        assert!(!state.can_continue(2));
        assert!(state.can_continue(3));

        assert!(!state.publish_terminal_failure(2, Some("decode_failed"), "failed"));
        assert!(state.publish_terminal_failure(3, Some("decode_failed"), "failed"));
        assert_eq!(state.status, "error");
        assert!(!state.alive);
        assert_eq!(state.error_code.as_deref(), Some("decode_failed"));
        assert_eq!(state.error.as_deref(), Some("failed"));
        assert!(state.retry_at.is_none());
        assert!(state.waiting_reason.is_none());
        assert_eq!(state.source_generation, None);
        assert_eq!(state.actual_label, None);
        assert_eq!(state.requested_qn, 25000);
        assert_eq!(state.target_label.as_deref(), Some("2K 原画（高帧率）"));
        assert_eq!(state.preferred_line.as_deref(), Some("A"));
        assert!(state.revive_dead_slot());
        assert_eq!(state.generation, 4);
        assert_eq!(state.status, "starting");
        assert!(state.claim_supervisor());
        assert!(!state.can_continue(3));

        state.closed = true;
        assert!(!state.publish_terminal_failure(4, None, "closed"));
    }

    #[test]
    fn highest_baseline_label_is_returned_only_for_reliable_confirmed_fallback() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let mut state = SlotState::new(VIEW_QN_HIGHEST);
        state.qualities = qualities.clone();
        state.scene_started_at = Some(100);
        let scene = state.observe_scene("room", Some(100));

        let mut baseline = candidate(StreamFormat::Flv, Codec::H265, 25000);
        baseline
            .attrs
            .insert("label".into(), "2K 原画（高帧率）".into());
        let baseline_group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![baseline.clone()],
        };
        state.publish_source(
            "bilibili",
            &baseline,
            &baseline_group,
            &qualities,
            &codec_support(Some(true), Some(true), None),
            &[],
            scene,
            "gen-1".into(),
            "http://127.0.0.1/baseline.m3u8".into(),
        );
        assert!(state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        state.record_stable_playback("bilibili", &qualities, 25000, scene);
        assert_eq!(state.baseline_qn, Some(25000));
        assert_eq!(state.baseline_label.as_deref(), Some("2K 原画（高帧率）"));

        assert!(state.apply_playback_feedback("bilibili", "room", "gen-1", false, None));
        let mut fallback = candidate(StreamFormat::Flv, Codec::H264, 10000);
        fallback
            .attrs
            .insert("label".into(), "1080P 高码率（高帧率）".into());
        let fallback_group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![fallback.clone()],
        };
        state.publish_source(
            "bilibili",
            &fallback,
            &fallback_group,
            &qualities,
            &ViewCodecSupport::default(),
            &[25000],
            scene,
            "gen-2".into(),
            "http://127.0.0.1/fallback.m3u8".into(),
        );
        assert_eq!(state.quality_relation.as_deref(), Some("lower"));
        assert_eq!(state.quality_reason.as_deref(), Some("decode_failed"));
        assert_eq!(state.requested_qn, VIEW_QN_HIGHEST);
        assert_eq!(
            state.target_label.as_deref(),
            Some("2K 原画（高帧率）"),
            "最高可用降档时以稳定首帧原档名作为无障碍目标"
        );
        let info = state.info(0, "room");
        assert_eq!(info.requested_qn, VIEW_QN_HIGHEST);
        assert_eq!(info.target_label.as_deref(), Some("2K 原画（高帧率）"));
        assert_eq!(
            state.actual_label.as_deref(),
            Some("1080P 高码率（高帧率）")
        );

        state.publish_source(
            "bilibili",
            &baseline,
            &baseline_group,
            &qualities,
            &codec_support(Some(true), Some(true), None),
            &[],
            scene,
            "gen-3".into(),
            "http://127.0.0.1/restored.m3u8".into(),
        );
        assert_eq!(state.quality_relation.as_deref(), Some("same"));
        assert_eq!(state.target_label, None, "恢复原档后不再使用降档目标名");
        assert_eq!(state.info(0, "room").target_label, None);
        assert_eq!(state.baseline_qn, Some(25000));
        assert_eq!(state.baseline_failure, None);

        let mut unknown_label = SlotState::new(VIEW_QN_HIGHEST);
        unknown_label.qualities = qualities.clone();
        unknown_label.scene_started_at = Some(100);
        unknown_label.baseline_qn = Some(25000);
        unknown_label.baseline_label = None;
        unknown_label.baseline_scene = Some(scene);
        unknown_label.baseline_failure = Some(BaselineFailure::Other);
        unknown_label.source_scene = Some(scene);
        unknown_label.publish_source(
            "bilibili",
            &fallback,
            &fallback_group,
            &qualities,
            &ViewCodecSupport::default(),
            &[],
            scene,
            "gen-4".into(),
            "http://127.0.0.1/unknown.m3u8".into(),
        );
        assert_eq!(unknown_label.quality_relation.as_deref(), Some("lower"));
        assert_eq!(unknown_label.target_label, None, "没有可靠完整档名不编造");
    }

    #[test]
    fn scene_change_prevents_old_source_from_reestablishing_new_scene_baseline() {
        let qualities = vec![
            quality_info(25000, "2K 原画（高帧率）", true, &["h265"]),
            quality_info(10000, "1080P 高码率（高帧率）", true, &["h264"]),
        ];
        let mut state = SlotState::new(VIEW_QN_HIGHEST);
        state.qualities = qualities.clone();
        state.scene_started_at = Some(100);
        let scene1 = state.scene_stamp("room");
        let mut baseline = candidate(StreamFormat::Flv, Codec::H265, 25000);
        baseline
            .attrs
            .insert("label".into(), "2K 原画（高帧率）".into());
        let group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![baseline.clone()],
        };
        state.publish_source(
            "bilibili",
            &baseline,
            &group,
            &qualities,
            &codec_support(Some(true), Some(true), None),
            &[],
            scene1,
            "gen-1".into(),
            "http://127.0.0.1/old.m3u8".into(),
        );
        assert!(state.apply_playback_feedback("bilibili", "room", "gen-1", true, None));
        state.record_stable_playback("bilibili", &qualities, 25000, scene1);
        assert_eq!(state.baseline_qn, Some(25000));
        assert_eq!(state.baseline_label.as_deref(), Some("2K 原画（高帧率）"));

        let scene2 = state.observe_scene("room", Some(200));
        assert_ne!(scene1, scene2);
        assert_eq!(state.baseline_qn, None);
        assert_eq!(state.baseline_label, None);
        state.record_stable_playback("bilibili", &qualities, 25000, scene2);
        assert_eq!(state.baseline_qn, None, "换场后的旧源不得重新建立新场基线");
        assert_eq!(state.baseline_label, None);

        let mut new_source = candidate(StreamFormat::Flv, Codec::H265, 25000);
        new_source
            .attrs
            .insert("label".into(), "2K 原画（高帧率）".into());
        let new_group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![new_source.clone()],
        };
        state.publish_source(
            "bilibili",
            &new_source,
            &new_group,
            &qualities,
            &codec_support(Some(true), Some(true), None),
            &[],
            scene2,
            "gen-2".into(),
            "http://127.0.0.1/new.m3u8".into(),
        );
        assert!(state.apply_playback_feedback("bilibili", "room", "gen-2", true, None));
        state.record_stable_playback("bilibili", &qualities, 25000, scene2);
        assert_eq!(state.baseline_qn, Some(25000));
        assert_eq!(state.baseline_scene, Some(scene2));
    }

    #[test]
    fn desired_light_mode_respects_mse_codec_and_fallback_boundaries() {
        let full = ViewCodecSupport {
            h264: Some(true),
            h265: Some(true),
            av1: Some(true),
            mse_flv: Some(true),
            mse_h264: Some(true),
            mse_h265: Some(true),
            mse_av1: Some(true),
            hls_light: Some(true),
        };
        let empty_fb = LightFallbackState::default();
        assert_eq!(
            desired_light_mode(StreamFormat::Flv, Some(Codec::H264), &full, &empty_fb),
            Ok(PLAYBACK_MODE_LIGHT_FLV)
        );
        assert_eq!(
            desired_light_mode(StreamFormat::Flv, Some(Codec::H265), &full, &empty_fb),
            Ok(PLAYBACK_MODE_LIGHT_FLV)
        );
        assert_eq!(
            desired_light_mode(StreamFormat::Hls, Some(Codec::H265), &full, &empty_fb),
            Ok(PLAYBACK_MODE_LIGHT_HLS)
        );
        assert_eq!(
            desired_light_mode(StreamFormat::HttpTs, Some(Codec::H264), &full, &empty_fb),
            Err("format_unsupported")
        );
        // 仅原生 HLS 支持 HEVC、MSE 不支持 HEVC 时：FLV 必须回退 FFmpeg，HLS 仍走轻量。
        let native_only_hevc = ViewCodecSupport {
            mse_h265: Some(false),
            ..full.clone()
        };
        assert_eq!(
            desired_light_mode(
                StreamFormat::Flv,
                Some(Codec::H265),
                &native_only_hevc,
                &empty_fb
            ),
            Err("capability_unsupported")
        );
        assert_eq!(
            desired_light_mode(
                StreamFormat::Hls,
                Some(Codec::H265),
                &native_only_hevc,
                &empty_fb
            ),
            Ok(PLAYBACK_MODE_LIGHT_HLS)
        );
        // 旧版能力负载（新字段全 None）安全回退 FFmpeg，不假设 MSE 可用。
        let legacy = ViewCodecSupport {
            h264: Some(true),
            h265: Some(true),
            av1: Some(false),
            ..Default::default()
        };
        assert_eq!(
            desired_light_mode(StreamFormat::Flv, Some(Codec::H264), &legacy, &empty_fb),
            Err("capability_unsupported")
        );
        assert_eq!(
            desired_light_mode(StreamFormat::Hls, Some(Codec::H264), &legacy, &empty_fb),
            Err("capability_unsupported")
        );
        // .flv 探测为 HLS 清单时按 HLS 能力复核。
        assert_eq!(
            resolved_light_mode(PLAYBACK_MODE_LIGHT_FLV, true, &full, &empty_fb),
            Ok(PLAYBACK_MODE_LIGHT_HLS)
        );
        let no_hls = ViewCodecSupport {
            hls_light: Some(false),
            ..full
        };
        assert_eq!(
            resolved_light_mode(PLAYBACK_MODE_LIGHT_FLV, true, &no_hls, &empty_fb),
            Err("capability_unsupported")
        );
    }

    #[test]
    fn light_fallback_state_is_sticky_and_bounded() {
        let mut fb = LightFallbackState::default();
        let c1 = candidate(StreamFormat::Flv, Codec::H264, 10000);
        let mut c2 = candidate(StreamFormat::Flv, Codec::H264, 400);
        c2.url = Some("http://example.com/live2".into());
        let mut c3 = candidate(StreamFormat::Flv, Codec::H264, 250);
        c3.url = Some("http://example.com/live3".into());

        assert!(fb.record_fallback(PLAYBACK_MODE_LIGHT_FLV, &c1, "light_first_frame_failed"));
        assert!(fb.is_forced_ffmpeg(&c1));
        assert!(!fb.is_forced_ffmpeg(&c2));
        assert!(fb.record_fallback(PLAYBACK_MODE_LIGHT_FLV, &c2, "light_capability_failed"));
        assert!(fb.flv_capability_off);
        // 超过每轮上限后拒绝继续触发轻量回退，防止反复闪切。
        assert!(!fb.record_fallback(PLAYBACK_MODE_LIGHT_FLV, &c3, "light_decode_failed"));
    }

    #[test]
    fn light_playback_feedback_only_triggers_fallback_on_light_modes() {
        let mut light = SlotState::new(10000);
        light.source_generation = Some("gen-l".into());
        light.playback_mode = Some(PLAYBACK_MODE_LIGHT_FLV.into());
        assert!(light.apply_playback_feedback(
            "huya",
            "huya:333003",
            "gen-l",
            false,
            Some("light_first_frame_failed"),
        ));
        assert_eq!(
            light.light_fallback_pending,
            Some("light_first_frame_failed")
        );
        assert!(!light.decode_failure_pending);

        let mut ffmpeg_mode = SlotState::new(10000);
        ffmpeg_mode.source_generation = Some("gen-f".into());
        ffmpeg_mode.playback_mode = Some(PLAYBACK_MODE_FFMPEG_HLS.into());
        assert!(ffmpeg_mode.apply_playback_feedback(
            "huya",
            "huya:333003",
            "gen-f",
            false,
            Some("light_first_frame_failed"),
        ));
        assert_eq!(ffmpeg_mode.light_fallback_pending, None);
        assert!(ffmpeg_mode.decode_failure_pending);
    }

    #[test]
    fn light_stability_requires_first_frame_and_advancing_bytes() {
        let mut st = LightPlaybackStability::default();
        let t0 = Instant::now();
        st.observe(100, false, t0);
        st.observe(2000, false, t0 + Duration::from_secs(5));
        assert!(!st.is_stable(), "未确认首帧不得推进稳定计时");
        st.observe(2000, true, t0 + Duration::from_secs(10));
        assert_eq!(st.active_ms, 0, "字节未增长不得推进稳定计时");
        for i in 1..=15 {
            st.observe(2000 + i * 1024, true, t0 + Duration::from_secs(10 + i * 4));
        }
        assert!(st.is_stable(), "首帧确认且持续推进满 60 秒后应判定稳定");
    }

    #[test]
    fn prepare_candidate_retry_policy_preserves_proxy_cooldown_and_decode_priority() {
        for code in [
            "proxy_restricted",
            "media_incompatible",
            "media_upstream",
            "media_start_failed",
            "proxy_retry",
            "media_timeout",
        ] {
            assert!(
                crate::broker::should_retry_prepare_candidate(Some(code), true),
                "{code} 在有剩余预算时应允许同轮换候选"
            );
            assert!(
                !crate::broker::should_retry_prepare_candidate(Some(code), false),
                "{code} 在预算耗尽后不得再换候选"
            );
        }
        for code in [
            "platform_throttled",
            "proxy_config",
            "proxy_unavailable",
            "proxy_stale",
            "proxy_unknown",
            "media_network",
            "media_transfer_timeout",
            "media_tls",
            "media_busy",
        ] {
            assert!(
                !crate::broker::should_retry_prepare_candidate(Some(code), true),
                "{code} 不允许换候选"
            );
        }
        assert!(!crate::broker::should_retry_prepare_candidate(None, true));

        // 保留更高优先级的代理受限原因，不被后续普通上游或超时覆盖。
        let restricted = media_failure("proxy_restricted");
        let upstream = media_failure("media_upstream");
        let timeout = media_failure("media_timeout");
        assert_eq!(
            retain_prepare_failure(Some(restricted.clone()), upstream.clone()).code,
            Some("proxy_restricted")
        );
        assert_eq!(
            retain_prepare_failure(Some(upstream.clone()), restricted.clone()).code,
            Some("proxy_restricted")
        );
        assert_eq!(
            retain_prepare_failure(Some(upstream.clone()), timeout.clone()).code,
            Some("media_upstream")
        );
        // 解码耗尽 + 超时保持 decode_failed；最新媒体拒绝/上游错误优先。
        assert_eq!(
            exhausted_failure(true, Some(&timeout)).and_then(|f| f.code),
            Some("decode_failed")
        );
        assert_eq!(
            exhausted_failure(true, Some(&upstream)).and_then(|f| f.code),
            Some("media_upstream")
        );
        assert_eq!(
            exhausted_failure(true, Some(&source_rejection_with_status(Some(403), 45)))
                .and_then(|f| f.code),
            Some("platform_throttled")
        );
    }

    #[tokio::test]
    async fn prepare_shared_switches_from_503_or_timeout_a_to_healthy_b_and_stops_on_403() {
        use std::collections::BTreeMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_http_server(
            mode: &'static str,
        ) -> (
            u16,
            Arc<std::sync::atomic::AtomicUsize>,
            tokio::sync::watch::Sender<bool>,
        ) {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hits_bg = hits.clone();
            let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => break,
                        accepted = listener.accept() => {
                            let Ok((mut stream, _)) = accepted else { break; };
                            hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let mut buf = [0u8; 1024];
                            let _ = stream.read(&mut buf).await;
                            match mode {
                                "503" => {
                                    let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                                }
                                "403" => {
                                    let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nRetry-After: 45\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                                }
                                "hang" => {
                                    let _ = stop_rx.changed().await;
                                }
                                _ => {
                                    // 最小合法 FLV 头 + 空 Script tag 供预读探测通过。
                                    let mut body = vec![b'F', b'L', b'V', 1, 0x05, 0, 0, 0, 9, 0, 0, 0, 0];
                                    body.extend_from_slice(&[18, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 13]);
                                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                    let _ = stream.write_all(head.as_bytes()).await;
                                    let _ = stream.write_all(&body).await;
                                    let _ = stream.flush().await;
                                }
                            }
                            let _ = stream.flush().await;
                            let _ = stream.shutdown().await;
                        }
                    }
                }
            });
            (port, hits, stop_tx)
        }

        let make_cand = |id: &str, port: u16, weight: f64, cdn: &str| StreamCandidate {
            id: id.into(),
            name: "蓝光4M".into(),
            weight,
            format: StreamFormat::Flv,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(4000),
            url: Some(format!(
                "http://127.0.0.1:{port}/src/333003.flv?ratio=4000&codec=264"
            )),
            headers: BTreeMap::new(),
            attrs: BTreeMap::from([("qn".into(), "400".into()), ("cdn".into(), cdn.into())]),
        };

        let run_round = |mode_a: &'static str, timeout: Duration| async move {
            let (port_a, hits_a, stop_a) = spawn_http_server(mode_a).await;
            let (port_b, hits_b, stop_b) = spawn_http_server("flv").await;
            let cand_a = make_cand("a", port_a, 100.0, "TX");
            let cand_b = make_cand("b", port_b, 90.0, "AL");
            let group_a = StreamGroup {
                name: "TX".into(),
                priority: 0,
                candidates: vec![cand_a],
            };
            let group_b = StreamGroup {
                name: "AL".into(),
                priority: 1,
                candidates: vec![cand_b],
            };
            let qualities = vec![QualityInfo {
                qn: 400,
                label: "蓝光4M".into(),
                available: true,
                codec: Some("h264".into()),
                ..Default::default()
            }];
            struct AllowAllBackend;
            impl crate::proxy::media::Backend for AllowAllBackend {
                fn current(&self, _route: &crate::proxy::Route) -> bool {
                    true
                }
                fn check_target(
                    &self,
                    _route: &crate::proxy::Route,
                    _target: &crate::proxy::Target,
                ) -> Result<(), crate::proxy::media::Verdict> {
                    Ok(())
                }
                fn success(&self, _route: &crate::proxy::Route, _target: &crate::proxy::Target) {}
                fn failed(
                    &self,
                    _route: &crate::proxy::Route,
                    _target: &crate::proxy::Target,
                    _fault: crate::proxy::Fault,
                ) -> Result<(), crate::proxy::media::Verdict> {
                    Ok(())
                }
                fn revision(&self, _platform: &str, _purpose: crate::proxy::Purpose) -> u64 {
                    0
                }
                fn hold_active(&self, _route: &crate::proxy::Route) -> Box<dyn Send> {
                    Box::new(())
                }
            }
            // 不依赖进程全局 proxy::manager() 或 credential::generation()，避免并行单测修改导致 proxy_stale。
            let route =
                crate::proxy::Route::new("huya", crate::proxy::Purpose::Media, None, true, 0, None);
            let groups = vec![group_a, group_b];
            let mut candidates = crate::broker::MediaCandidateRun::new();
            let hub = crate::proxy::media::share::SharedStreamHub::new();
            let opts = crate::proxy::media::PrepareOptions {
                backend: Some(Arc::new(AllowAllBackend)),
                allow_loopback: true,
                allow_browser_cors: true,
                ..Default::default()
            };
            let mut last_failure: Option<RoundFailure> = None;
            let mut picked_id: Option<String> = None;
            let mut terminal: Option<RoundFailure> = None;
            loop {
                let avail = candidates.available(&groups);
                let Some((cand, grp)) = selection::pick(
                    "huya",
                    &qualities,
                    &avail,
                    400,
                    None,
                    0,
                    &ViewCodecSupport::default(),
                ) else {
                    break;
                };
                let ctx = crate::proxy::media::share::ShareContext::new(
                    crate::proxy::media::share::ShareRole::Viewer,
                    "huya",
                    "333003",
                    1,
                    1,
                    Some(10),
                    &grp,
                    &cand,
                    0,
                    true,
                );
                let denial = Mutex::new(None);
                let mut choice = Some((cand.clone(), grp.clone()));
                let prepared = candidates
                    .prepare_next_for_test(
                        &groups,
                        |_| choice.take(),
                        |c| {
                            let ctx = ctx.clone();
                            let opts = opts.clone();
                            let hub = hub.clone();
                            let denial = &denial;
                            let route_ref = &route;
                            async move {
                                match tokio::time::timeout(
                                    timeout,
                                    crate::proxy::media::prepare_shared_with(
                                        route_ref,
                                        &c,
                                        ctx,
                                        opts,
                                        hub,
                                        |status, delay| {
                                            *denial.lock().unwrap() = Some((status, delay));
                                        },
                                    ),
                                )
                                .await
                                {
                                    Ok(res) => res,
                                    Err(_) => Err(crate::broker::media_candidate_timeout_error()),
                                }
                            }
                        },
                    )
                    .await;
                match prepared {
                    Ok(Some(ok)) => {
                        picked_id = Some(ok.candidate.id);
                        break;
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let denied = denial.lock().ok().and_then(|mut g| g.take());
                        let failure = match denied {
                            Some((status, delay)) => {
                                source_rejection_with_status(Some(status), delay)
                            }
                            None => RoundFailure::from_error(&err),
                        };
                        if crate::broker::should_retry_prepare_candidate(
                            failure.code,
                            candidates.has_budget(),
                        ) {
                            last_failure =
                                Some(retain_prepare_failure(last_failure.take(), failure));
                            continue;
                        }
                        terminal = Some(failure);
                        break;
                    }
                }
            }
            let _ = stop_a.send(true);
            let _ = stop_b.send(true);
            (
                picked_id,
                terminal.and_then(|f| f.code),
                hits_a.load(std::sync::atomic::Ordering::SeqCst),
                hits_b.load(std::sync::atomic::Ordering::SeqCst),
            )
        };

        // A 持续 503，同档 B 正常 -> 同轮自动切换到 B。
        let (picked, term, ha, hb) = run_round("503", Duration::from_secs(2)).await;
        assert_eq!(picked.as_deref(), Some("b"), "A 503 后必须同轮切换到可用 B");
        assert_eq!(term, None);
        assert_eq!(ha, 1);
        assert_eq!(hb, 1);

        // A 单候选超时但轮预算未耗尽 -> 同轮自动切换到 B。
        let (picked_t, term_t, hta, htb) = run_round("hang", Duration::from_millis(250)).await;
        assert_eq!(picked_t.as_deref(), Some("b"), "A 超时后应同轮切换到可用 B");
        assert_eq!(term_t, None);
        assert_eq!(hta, 1);
        assert_eq!(htb, 1);

        // A 返回 403 + Retry-After -> 保留冷却语义，绝不尝试 B。
        let (picked_d, term_d, hda, hdb) = run_round("403", Duration::from_secs(2)).await;
        assert_eq!(picked_d, None);
        assert_eq!(term_d, Some("platform_throttled"));
        assert_eq!(hda, 1);
        assert_eq!(hdb, 0, "403 限流拒绝后不得跳过冷却去试 B");
    }
}
