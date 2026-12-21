//! 监控循环：按可配置间隔刷新房间状态，并驱动「开播自动录 / 下播自动停」。
//!
//! 节奏来自设置（默认 30 秒，0 = 关闭自动检测）。调度与请求彻底解耦：
//! 每一拍只把到期的房间扔进后台任务，绝不等请求回来，因此某个平台抽风
//! 只会拖慢它自己的房间，不会把整轮调度卡住（HTTP 超时是 10 秒）。
//!
//! 排期用固定网格（上次排期 + 间隔），再叠加 ±10% 抖动，避免所有房间
//! 长期同相位、每隔一个间隔一起打一次尖峰。首次排期按房间 id 哈希散开。
//!
//! 退避只对「真限流」计数：broker 冷却期内返回 Throttled（带 retry_after），
//! 监控按它重排、不计失败，避免一次 429 被放大成五六次失败。
//! 房间不存在、解析失败这类错误只更新提示，不改节奏。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::AppHandle;
use tokio::sync::mpsc;

use crate::broker::StreamBroker;
use crate::db::Db;
use crate::disk;
use crate::platform::{PlatformError, RoomInfo, RoomRef};
use crate::recorder::Recorder;
use crate::settings;
use crate::tray::{TrayAppearance, TrayStatus};

pub(crate) mod evidence;

use crate::proxy::Purpose;

/// 房间身份代次与离线证据：删除/重加时递增代次并清空证据，旧回包不得接续新房间。
pub(crate) fn bump_room_epoch(room_id: &str) -> u64 {
    evidence::bump_epoch(room_id)
}

pub(crate) fn room_epoch(room_id: &str) -> u64 {
    evidence::epoch(room_id)
}

pub(crate) fn forget_room_evidence(room_id: &str) {
    evidence::forget(room_id);
}

/// 代理配置错误或已证明双路不可用：平台级网络暂停，不能逐房降级或触发开录。
fn proxy_scope_pause(err: &PlatformError) -> Option<(&'static str, u64)> {
    match err {
        PlatformError::Proxy(blocked) => match blocked.code.as_str() {
            "proxy_config" => Some(("proxy_config", 60)),
            "proxy_unavailable" => Some(("proxy_unavailable", 15)),
            _ => None,
        },
        _ => None,
    }
}

/// 平台级网络暂停：所有房间按确定性偏移暂缓，不在本轮降级逐房重查或开录。
fn send_proxy_pause_outcomes(
    tx: &mpsc::UnboundedSender<(String, Outcome)>,
    completed: &Mutex<HashSet<String>>,
    rooms: &[omnirec_ipc::RoomRecord],
    wait_secs: u64,
    revision: u64,
) {
    let now = Instant::now();
    for room in rooms {
        let until = proxy_pause_until(wait_secs, &room.id, now);
        send_batch_outcome(
            tx,
            completed,
            room.id.clone(),
            Outcome::Paused(until, Purpose::Follow, revision),
        );
    }
}

/// 独立记录批量请求的暂停。待首播关注池可能没有可回传结果的房间。
#[derive(Clone, Default)]
struct BatchPause(Arc<Mutex<Option<u64>>>);

impl BatchPause {
    fn set(&self, value: Option<u64>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    fn take_recovered(&self, current: impl FnOnce() -> u64) -> bool {
        let mut pause = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if pause.is_some_and(|rev| rev != current()) {
            *pause = None;
            return true;
        }
        false
    }
}

/// 连续限流时的最大退避倍数（相对基础间隔）。
const BACKOFF_MAX_SHIFT: u32 = 5;
/// 排期抖动幅度（占基础间隔的百分比）。
const JITTER_PCT: i64 = 10;
/// 退避抖动幅度（占退避时长的百分比），用来错开同时被限流的房间。
const BACKOFF_JITTER_PCT: i64 = 20;
/// 调度节拍：每秒检查一次谁到期。
const TICK: Duration = Duration::from_secs(1);
/// 设置与房间列表的读库缓存（B7）：每秒一拍、每次都查一遍 SQLite 没有意义。
/// 2 秒的延迟对「改间隔 / 加房间 / 暂停监控」完全无感，读库却从 1 次/秒降到 0.5 次/秒。
const SETTINGS_TTL: Duration = Duration::from_secs(2);
const ROOMS_TTL: Duration = Duration::from_secs(2);
/// 首次检测最多往后拖这么久（G1）。
///
/// 以前首个排期直接散在「一整个检测间隔」里：间隔调成 30 分钟，
/// 重启后房间可能要等半小时才第一次检测，界面一直显示「未检测」。
const FIRST_CHECK_MAX_DELAY: i64 = 30;
/// 平台信息没有结构性变化时，写库的最小间隔（G2）。
/// 在线人数这类字段每拍都在跳，但没必要每秒整行 UPDATE 一次。
const ROOM_TOUCH_INTERVAL: i64 = 10;
/// 虎牙/斗鱼关注房连续这么多拍在关注列表里缺失，就退回单房检查。
/// 取关后仍保留 batch_follow 的房间不会每 30 秒再打两次接口。
const FOLLOW_MISS_DEGRADE_AFTER: u32 = 3;
/// 抖音关注房在关注在播流里连续缺失、但单房确认仍在播这么多拍后降级为单房监控。
/// 取 2 兼顾 1 拍接口缓存抖动与较快发现取关。
const DOUYIN_UNFOLLOW_DEGRADE_AFTER: u32 = 2;
/// 离线且未在录制的抖音关注房，每这么多拍才做一次单房抽查。
/// 30 秒监控间隔下约 5 分钟抽查一次离线取关兜底；正常开播 30 秒内已由
/// `webcast/web/feed/follow` 发现。
const DOUYIN_OFFLINE_PROBE_EVERY: u32 = 10;
/// 单个批量拍最多对这么多个离线抖音关注房做单房抽查，避免齐步共振尖峰。
const DOUYIN_OFFLINE_PROBE_MAX_PER_TICK: usize = 3;

/// 每个房间的下次检测时间与失败计数。
#[derive(Clone, Copy)]
struct Schedule {
    /// 未加抖动的固定网格点。抖动只加在 next_at 上，网格本身严格按间隔推进，
    /// 否则每次重排都叠一次 ±10%，排期会慢慢漂移（C6）。
    grid_at: Instant,
    /// 下次检测时刻。用单调时钟：改系统时间不该让监控停摆或瞬间全部到期（R4）。
    next_at: Instant,
    /// 连续限流次数；成功即清零，普通错误不累加。
    throttle_streak: u32,
    /// 普通错误计数，只用于观测，不影响节奏。
    error_count: u32,
    /// 请求是否还在路上。
    inflight: bool,
    /// 当前 next_at 是不是退避算出来的（退避不跟随间隔设置收缩）。
    backoff: bool,
    /// 关闭自动检测期间遗留的排期；恢复后按新间隔重新散开，避免同一拍齐发（F-63.1）。
    paused: bool,
    /// 因代理配置错误或双路不可用而暂缓；仅在对应代理用途版本恢复后错峰重排。
    network_pause: Option<(Purpose, u64)>,
    /// 算出当前 next_at 时用的基础间隔（秒）。用来识别「用户把间隔调小了」，
    /// 不能拿 next_at 和 now+interval 直接比：成功排期里带着 +10% 抖动，
    /// 正抖动会让长间隔每次都被误判成「旧排期太远」而被重置（G7）。
    interval_secs: i64,
    /// 最近一次结果返回的墙钟时间与分类，详情抽屉做诊断展示。
    last_checked_at: Option<i64>,
    last_outcome: Option<&'static str>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            grid_at: Instant::now(),
            next_at: Instant::now(),
            throttle_streak: 0,
            error_count: 0,
            inflight: false,
            backoff: false,
            paused: false,
            network_pause: None,
            interval_secs: 0,
            last_checked_at: None,
            last_outcome: None,
        }
    }
}

/// 批量拍里这一路要不要带上。
///
/// 批量拍本身是整平台统一节奏，所以不能要求 `entry.next_at <= now`：成功排期
/// 带 ±10% 抖动，抖到拍点之后会让房间白等一整拍。但失败/限流退避必须尊重，
/// 否则单房兜底失败后仍会被下一拍重新塞进批量，退避形同虚设。
fn batch_room_ready(entry: &Schedule, batch_due: bool, batch_inflight: bool, now: Instant) -> bool {
    batch_due && !batch_inflight && !entry.inflight && (!entry.backoff || entry.next_at <= now)
}

/// 平台内存关注快照的数据部分。
///
/// 抖音来自 `webcast/web/feed/follow` 的在播关注流；斗鱼/虎牙来自关注列表
/// 批量拍（含免费搭便车探测到的手动房）。手动房在自己的错峰单房拍点到达时
/// 直接消费这份快照，命中即零请求晋升为批量房。
#[derive(Clone)]
enum FollowSnapshotData {
    Douyin {
        by_web_rid: HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
        by_uid: HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
        by_internal: HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
    },
    FollowList {
        by_uid: HashMap<String, omnirec_ipc::LiveStatus>,
        by_room_id: HashMap<String, omnirec_ipc::LiveStatus>,
        by_short_id: HashMap<String, omnirec_ipc::LiveStatus>,
    },
}

#[derive(Clone)]
struct FollowSnapshot {
    fetched_at: Instant,
    data: FollowSnapshotData,
}

/// 纯手动房低频探测的退避状态：记住上次探测时机与房间集合指纹。
///
/// 新增手动房或重新登录会让指纹变化，立即清零并安排一次新鲜探测。
#[derive(Debug, Default)]
struct ManualProbeState {
    misses: u32,
    next_at: Option<Instant>,
    fingerprint: u64,
}

/// 一个平台的批量状态节奏。
///
/// 每个平台各自持有拍点、间隔、在途标记与限流冷却：斗鱼的关注列表接口
/// 和 B 站的批量状态接口限流互不影响，不能共用一个拍点。
struct BatchState {
    at: Option<Instant>,
    interval: Option<i64>,
    inflight: Arc<AtomicBool>,
    not_before: Arc<Mutex<Option<Instant>>>,
    /// 连续批量缺项计数，按 room.id 记；用于虎牙/斗鱼降级与抖音离线周期确认。
    missing: Arc<Mutex<HashMap<String, u32>>>,
    /// 抖音取关降级计数：关注在播流里缺失但单房确认仍在播的连续拍数，
    /// 与 missing 离线抽查计数彻底隔离，互不干扰。
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    /// 最近一次成功关注接口的内存快照，供手动房在错峰拍点零请求晋升。
    follow_snapshot: Arc<Mutex<Option<FollowSnapshot>>>,
    /// 纯手动房低频探测（5m→15m→30m）的退避与指纹状态。
    manual_probe: Arc<Mutex<ManualProbeState>>,
    /// 关注请求被代理网络异常暂停后的恢复标记，只随本平台 Follow 版本恢复。
    pause: BatchPause,
}

impl BatchState {
    fn new() -> Self {
        Self {
            at: None,
            interval: None,
            inflight: Arc::new(AtomicBool::new(false)),
            not_before: Arc::new(Mutex::new(None)),
            missing: Arc::new(Mutex::new(HashMap::new())),
            unfollow_misses: Arc::new(Mutex::new(HashMap::new())),
            follow_snapshot: Arc::new(Mutex::new(None)),
            manual_probe: Arc::new(Mutex::new(ManualProbeState::default())),
            pause: BatchPause::default(),
        }
    }
}

/// 监控排期快照：命令层读取，详情抽屉轮询显示下次检查与退避。
pub type MonitorStatusMap = Arc<Mutex<HashMap<String, omnirec_ipc::MonitorStatus>>>;

/// 间隔被调小后，旧排期不要继续拖几分钟。只在「变小」时重排：
/// 调大间隔时让当前这一拍按旧节奏走完即可，下一拍自然按新间隔推进。
/// 退避条目也要算进来：退避按旧间隔算出的小时级等待，用户调小间隔后
/// 照样得等完（H8）。
fn needs_reschedule(entry: &Schedule, base: i64, now: Instant) -> bool {
    base > 0 && base < entry.interval_secs && entry.next_at > now
}

/// 关闭自动检测（`base <= 0`）时标记非在途排期为暂停遗留；
/// 在途条目保持原样，结果仍照常回收（F4）。
fn mark_paused_schedule(schedule: &mut HashMap<String, Schedule>) {
    for entry in schedule.values_mut() {
        if !entry.inflight {
            entry.paused = true;
        }
    }
}

/// 恢复到 `base > 0` 后重新散开暂停遗留或休眠过久的排期，避免同一拍齐发（F-63.1）。
///
/// 退避条目未过期时继续遵守退避；从暂停恢复或已过期的排期（含退避）按
/// `spread(&room.id, base)` 均匀散落到 `[now, now + base)`。
fn resume_schedule(schedule: &mut HashMap<String, Schedule>, base: i64, now: Instant) {
    if base <= 0 {
        return;
    }
    let base_dur = Duration::from_secs(base as u64);
    for (id, entry) in schedule.iter_mut() {
        // 仍在途的请求会自己回传结果并更新排期，不要替它清掉或重排。
        if entry.inflight {
            continue;
        }
        let overdue = now.saturating_duration_since(entry.next_at);
        // 只有暂停遗留或明显过期超过一个完整 base 周期（休眠唤醒）才重排；
        // 正常到期的退避房间（overdue 0..1s）必须保留原时刻，让 tick 准点重试。
        if entry.paused || overdue > base_dur {
            let first = now + Duration::from_secs(spread(id, base) as u64);
            entry.grid_at = first;
            entry.next_at = first;
            entry.interval_secs = base;
            entry.backoff = false;
            entry.paused = false;
            entry.network_pause = None;
        }
    }
}

/// 在原来的一秒节拍上检查受阻的业务。不要订阅全部租约变动重新跑调度。
/// 版本在请求失败处采样，恢复发生在队列消费之前也能识别。
fn resume_network_room(
    entry: &mut Schedule,
    id: &str,
    base: i64,
    now: Instant,
    current: impl FnOnce(Purpose) -> u64,
) {
    let Some((purpose, revision)) = entry.network_pause else {
        return;
    };
    if base <= 0 || entry.inflight || current(purpose) == revision {
        return;
    }
    let at = entry
        .next_at
        .min(now + Duration::from_secs(spread(id, base) as u64));
    entry.grid_at = at;
    entry.next_at = at;
    entry.interval_secs = base;
    entry.backoff = false;
    entry.network_pause = None;
}

fn resume_network_batch(
    state: &mut BatchState,
    platform: &str,
    base: i64,
    now: Instant,
    current: impl FnOnce() -> u64,
) {
    if base <= 0 || state.inflight.load(Ordering::Acquire) || !state.pause.take_recovered(current) {
        return;
    }
    // 不延后已排定的拍点。已有平台限流仍由 not_before 把关。
    let at = now + Duration::from_secs(spread(&format!("batch:{platform}"), base) as u64);
    state.at = Some(state.at.map_or(at, |old| old.min(at)));
}

/// 网络暂停的错峰截止时刻：基础等待 + 按房间确定性的偏移，避免恢复瞬间齐发。
fn proxy_pause_until(wait_secs: u64, id: &str, now: Instant) -> Instant {
    now + Duration::from_secs(wait_secs)
        + Duration::from_secs(spread(id, FIRST_CHECK_MAX_DELAY) as u64)
}

/// 一次检测的结果分类，决定下一拍怎么排期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// 正常返回（含「未开播」这种正常状态）。
    Ok,
    /// 平台限流 / 网络抖动：计入退避。
    Throttled,
    /// broker 冷却中：按给定秒数重排，不计失败。
    Retry(i64),
    /// 平台批量冷却中：与 `not_before` 共用同一单调截止时刻，避免 drain 延迟造成拍点漂移。
    RetryAt(Instant),
    /// 本次未取得可提交的有效房态（请求失败/复核未完成/未读页），保留上次状态，不计成功也不计失败。
    Unknown,
    /// 代理配置错误/双路不可用：按房间错峰暂缓，该平台房态用途恢复后再提前复查。
    Paused(Instant, Purpose, u64),
    /// 房间本身的问题（不存在、解析失败等）：按失败退避，不每拍硬打平台。
    Failed,
}

pub fn spawn(
    app: AppHandle,
    db: Arc<Db>,
    broker: Arc<StreamBroker>,
    recorder: Arc<Recorder>,
    statuses: MonitorStatusMap,
) {
    tokio::spawn(async move {
        // 启动后先等 2 秒，避免和窗口首帧抢资源。
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        let mut tray_appearance = None;
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Outcome)>();
        let mut settings = settings::load(&db);
        let mut settings_at = Instant::now();
        // 房间列表缓存：单独的 Option 而不是包在 tick 里，跨拍复用（B7）。
        // 第三项与房间列表共用 2 秒 TTL 缓存「是否存在待首播抖音关注」。
        let mut rooms_cache: Option<(Instant, Vec<omnirec_ipc::RoomRecord>, bool)> = None;
        // 每个平台各自的批量节奏：拍点只决定「什么时候发」，
        // 不替代每个房间的排期展示，也互不影响。
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let disk_checks = Arc::new(DiskProbeState::default());
        batches.insert("bilibili", BatchState::new());
        batches.insert("douyu", BatchState::new());
        batches.insert("douyin", BatchState::new());
        batches.insert("huya", BatchState::new());
        // 代理状态/配置变化只用于提前唤醒；实际恢复按对应平台用途版本判定，
        // 不再拉全量 runtime，也不会因租约、图片或其他平台变化重排批次。
        loop {
            if settings_at.elapsed() >= SETTINGS_TTL {
                settings = settings::load(&db);
                settings_at = Instant::now();
            }
            let base_secs = settings.monitor_interval_sec as i64;
            let cap_secs = settings.monitor_backoff_cap_sec as i64;
            let backoff_on = settings.monitor_backoff_enabled;
            // 间隔被调成 0（关闭自动检测）时排期不清理、在途结果也照收：
            // 否则 inflight 标记永远留着，重开检测时会以为「这一路已经在查」
            // 从而跳过，或者同一房间连着被查两次（F4）。
            // 落结果用最后一次有效的间隔，避免 base=0 把网格算成一拍 0 秒。
            let base = Duration::from_secs(base_secs.max(1) as u64);
            let cap = Duration::from_secs(cap_secs.max(1) as u64);
            drain(&mut rx, &mut schedule, base, cap, backoff_on);
            tick(
                &app,
                &db,
                &broker,
                &recorder,
                &disk_checks,
                &mut schedule,
                &tx,
                &mut rooms_cache,
                &mut batches,
                base_secs,
            );
            snapshot_statuses(&schedule, &statuses);
            // 自动检测关闭或所有房间都被手动暂停时显示「已暂停」；
            // 只有真的还有房间在轮询时才算监控中。
            let (configured_rooms, monitoring_rooms) = rooms_cache
                .as_ref()
                .map(|(_, rooms, _)| {
                    (
                        rooms.len(),
                        rooms.iter().filter(|room| !room.monitor_paused).count(),
                    )
                })
                .unwrap_or((0, 0));
            let auto_monitoring = base_secs > 0;
            let tray_status = TrayStatus::from_activity(
                recorder.active_count() > 0,
                auto_monitoring && monitoring_rooms > 0,
                configured_rooms > 0 && (monitoring_rooms == 0 || !auto_monitoring),
            );
            TrayAppearance::current(&app, tray_status).sync(&app, &mut tray_appearance);
            tokio::time::sleep(TICK).await;
        }
    });
}

pub fn room_ref(room: &omnirec_ipc::RoomRecord) -> RoomRef {
    RoomRef {
        platform: room.platform.clone(),
        room_key: room.room_key.clone(),
        canonical_url: room.canonical_url.clone(),
        input: room.canonical_url.clone(),
    }
}

/// 这个房间能不能进 B 站批量状态接口：必须真的是 B 站，且已经解析出 UID。
///
/// 缺 UID 的房间继续走单房间接口，不能因为「平台是 bilibili」就硬塞进批量，
/// 否则批量请求里会出现空 UID，接口返回的内容也对不上。
fn is_batchable(room: &omnirec_ipc::RoomRecord) -> bool {
    room.platform == "bilibili"
        && room
            .platform_uid
            .as_deref()
            .is_some_and(|uid| !uid.trim().is_empty())
}

/// 关注快照是否仍在 TTL 内：基础监控间隔 + 5 秒容忍。
fn snapshot_is_fresh(fetched_at: Instant, now: Instant, base_secs: i64) -> bool {
    now.saturating_duration_since(fetched_at) <= Duration::from_secs(base_secs.max(1) as u64 + 5)
}

/// 纯手动房低频探测的退避时长：5m → 15m → 30m 封顶。
fn manual_probe_backoff(misses: u32) -> Duration {
    if misses <= 1 {
        Duration::from_secs(5 * 60)
    } else if misses == 2 {
        Duration::from_secs(15 * 60)
    } else {
        Duration::from_secs(30 * 60)
    }
}

/// 手动房集合与登录态指纹：新增/删除手动房或重新登录都会变化。
fn manual_probe_fingerprint(logged_in: bool, manual_room_ids: &[&str]) -> u64 {
    let mut ids: Vec<&str> = manual_room_ids.to_vec();
    ids.sort_unstable();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    logged_in.hash(&mut hasher);
    ids.hash(&mut hasher);
    hasher.finish()
}

/// 同步手动房探测状态：未登录或指纹变化（新增手动房/重新登录）时清零退避，
/// 让下一拍立刻做一次新鲜探测。
fn sync_manual_probe_state(
    state: &mut ManualProbeState,
    logged_in: bool,
    manual_room_ids: &[&str],
) {
    let fingerprint = manual_probe_fingerprint(logged_in, manual_room_ids);
    if !logged_in || fingerprint != state.fingerprint {
        state.misses = 0;
        state.next_at = None;
        state.fingerprint = fingerprint;
    }
}

/// 纯手动房探测是否该发车：已登录、没有必须处理的关注/待首播工作、
/// 至少 2 个手动房，并且已过退避截止时间。
fn should_run_manual_probe(
    logged_in: bool,
    has_required_work: bool,
    manual_rooms: usize,
    next_at: Option<Instant>,
    now: Instant,
) -> bool {
    logged_in
        && !has_required_work
        && manual_rooms >= 2
        && match next_at {
            None => true,
            Some(at) => now >= at,
        }
}

/// 虎牙房间是否已具备完整的关注批量身份（`batch_follow = true` 且已有 `platform_uid`）。
fn is_huya_required_batch_room(room: &omnirec_ipc::RoomRecord) -> bool {
    room.platform == "huya"
        && room.batch_follow
        && room
            .platform_uid
            .as_deref()
            .is_some_and(|uid| !uid.trim().is_empty())
}

/// 一批关注接口成功返回后更新纯手动房探测退避：
/// - 命中 ≥1 个手动房：立刻重置（`misses = 0, next_at = None`）；
/// - 纯探测批 0 命中：累加失败并按 5m → 15m → 30m 推后下次探测；
/// - 常规批 0 命中不影响探测节奏；失败/限流路径不会调用这里。
fn update_manual_probe_after_batch(
    manual_probe: &Mutex<ManualProbeState>,
    manual_probe_only: bool,
    probe_count: usize,
    probe_hits: usize,
) {
    if probe_count == 0 && !manual_probe_only {
        return;
    }
    let mut state = manual_probe
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if probe_hits > 0 {
        state.misses = 0;
        state.next_at = None;
    } else if manual_probe_only {
        state.misses = state.misses.saturating_add(1);
        state.next_at = Some(Instant::now() + manual_probe_backoff(state.misses));
    }
}

/// 纯手动房探测遇到登录态失效或常规网络错误时，按最短 5 分钟冷却重试；
/// 不递增 `misses`，避免一次网络抖动把探测退避误升级到 15m/30m。
fn defer_manual_probe_on_error(manual_probe: &Mutex<ManualProbeState>, manual_probe_only: bool) {
    if !manual_probe_only {
        return;
    }
    let mut state = manual_probe
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.next_at = Some(Instant::now() + manual_probe_backoff(1));
}

/// 启用关注批量后，只有 `batch_follow = true` 的房间进平台批量拍。
/// 所有手动房（`batch_follow == false` 以及尚缺 `platform_uid` 的虎牙房）
/// 返回 `None`，全部回归各自独立的 `schedule` 错峰单房排期：
/// 1) 按 room.id 哈希均匀散开，不在批量拍点集中并发突刺；
/// 2) 关注接口触发限流/风控冷却时，手动房完全不受连坐。
fn batchable_platform(
    room: &omnirec_ipc::RoomRecord,
    douyu_ready: bool,
    douyin_ready: bool,
    huya_ready: bool,
) -> Option<&'static str> {
    if is_batchable(room) {
        return Some("bilibili");
    }
    if douyu_ready
        && room.platform == "douyu"
        && room.batch_follow
        && !room.room_key.trim().is_empty()
    {
        return Some("douyu");
    }
    // 抖音统一关注在播流仍不要求 internal_room_id，但必须是关注批量房。
    if douyin_ready
        && room.platform == "douyin"
        && room.batch_follow
        && !room.room_key.trim().is_empty()
    {
        return Some("douyin");
    }
    if huya_ready && is_huya_required_batch_room(room) {
        return Some("huya");
    }
    None
}

/// 抖音批量门槛：必须登录。关注页接口匿名只会返回 blocked。
fn douyin_batch_ready(logged_in: bool) -> bool {
    logged_in
}

/// 斗鱼批量门槛：只看登录态，不再限制房间数量。
///
/// 登录后 1 个房间也走一次关注列表请求：它同时刷新标题、封面、人气和
/// `videoLoop`，比单房 `betard` 多拿到的字段更完整；缺失房间仍会单房回退。
fn douyu_batch_ready(logged_in: bool) -> bool {
    logged_in
}

/// 虎牙批量门槛：只看登录态。关注列表接口用 WUP 登录态，未登录没有可用的
/// 关注列表；离线房间仍会逐页扫描，但只有导入房会进批量。
fn huya_batch_ready(logged_in: bool) -> bool {
    logged_in
}

/// 每秒把排期快照写给命令层；详情抽屉只读这一份，不直接碰调度内部。
fn snapshot_statuses(schedule: &HashMap<String, Schedule>, statuses: &MonitorStatusMap) {
    let now = Instant::now();
    let mut guard = statuses.lock().expect("监控状态锁被污染");
    guard.clear();
    for (id, entry) in schedule {
        guard.insert(
            id.clone(),
            omnirec_ipc::MonitorStatus {
                room_id: id.clone(),
                next_check_in_secs: entry.next_at.saturating_duration_since(now).as_secs() as i64,
                inflight: entry.inflight,
                backoff: entry.backoff,
                throttle_streak: entry.throttle_streak,
                error_count: entry.error_count,
                last_checked_at: entry.last_checked_at,
                last_outcome: entry.last_outcome.map(str::to_string),
            },
        );
    }
}

/// 把已经回来的结果落进排期表。只做内存操作，不会阻塞。
fn drain(
    rx: &mut mpsc::UnboundedReceiver<(String, Outcome)>,
    schedule: &mut HashMap<String, Schedule>,
    base: Duration,
    cap: Duration,
    backoff_on: bool,
) {
    while let Ok((id, outcome)) = rx.try_recv() {
        if let Some(entry) = schedule.get_mut(&id) {
            apply(&id, entry, outcome, base, cap, backoff_on);
        }
    }
}

fn apply(
    id: &str,
    entry: &mut Schedule,
    outcome: Outcome,
    base: Duration,
    cap: Duration,
    backoff_on: bool,
) {
    let now = Instant::now();
    entry.inflight = false;
    entry.paused = false;
    entry.interval_secs = base.as_secs() as i64;
    entry.last_checked_at = Some(crate::db::now_ts());
    entry.last_outcome = Some(match outcome {
        Outcome::Ok => "ok",
        Outcome::Throttled => "throttled",
        Outcome::Retry(_) | Outcome::RetryAt(_) => "retry",
        Outcome::Paused(..) => "paused",
        Outcome::Unknown => "unknown",
        Outcome::Failed => "failed",
    });
    entry.network_pause = match outcome {
        Outcome::Paused(_, purpose, revision) => Some((purpose, revision)),
        _ => None,
    };
    match outcome {
        Outcome::Ok => {
            entry.throttle_streak = 0;
            entry.error_count = 0;
            entry.backoff = false;
            // 网格点只按间隔推进；抖动只影响这一次的实际触发时刻（C6）。
            let grid = grid_next(entry.grid_at, now, base);
            entry.grid_at = grid;
            entry.next_at = add_jitter(grid, id, base.mul_f64(JITTER_PCT as f64 / 100.0))
                .max(now + Duration::from_secs(1));
        }
        Outcome::Unknown => {
            // 本次未取得可提交房态：保留上次有效房态与错误计数，按正常网格重排。
            let grid = grid_next(entry.grid_at, now, base);
            entry.grid_at = grid;
            entry.next_at = add_jitter(grid, id, base.mul_f64(JITTER_PCT as f64 / 100.0))
                .max(now + Duration::from_secs(1));
            entry.backoff = false;
        }
        Outcome::Throttled => {
            entry.throttle_streak = entry.throttle_streak.saturating_add(1);
            entry.error_count = entry.error_count.saturating_add(1);
            let wait = backoff_wait(base, entry.throttle_streak, cap, backoff_on);
            let fire_at = add_jitter(
                now + wait,
                id,
                wait.mul_f64(BACKOFF_JITTER_PCT as f64 / 100.0),
            );
            entry.next_at = fire_at.max(now + Duration::from_secs(1));
            entry.grid_at = entry.next_at;
            entry.backoff = backoff_on;
        }
        Outcome::Retry(secs) => {
            // broker 已经知道什么时候能恢复，照着排就行，不算失败。
            entry.next_at = now + Duration::from_secs(secs.max(1) as u64);
            entry.grid_at = entry.next_at;
            entry.backoff = true;
        }
        Outcome::RetryAt(until) => {
            // 与平台批量冷却 not_before 共用精确截止时刻，冷却结束那一拍立刻参与恢复。
            entry.next_at = until;
            entry.grid_at = until;
            entry.backoff = true;
        }
        Outcome::Paused(until, ..) => {
            // 网络暂停不累计失败计数；对应平台用途版本恢复后只重排这些条目并错峰。
            entry.next_at = until;
            entry.grid_at = until;
            entry.backoff = true;
        }
        Outcome::Failed => {
            entry.error_count = entry.error_count.saturating_add(1);
            // 房间本身出错也退避：不存在的房间不该按检测间隔一直打平台接口，
            // 那只会把同样一条错误刷进日志、刷到前端（F6）。
            let wait = backoff_wait(base, entry.error_count, cap, backoff_on);
            let fire_at = add_jitter(
                now + wait,
                id,
                wait.mul_f64(BACKOFF_JITTER_PCT as f64 / 100.0),
            );
            entry.next_at = fire_at.max(now + Duration::from_secs(1));
            entry.grid_at = entry.next_at;
            entry.backoff = backoff_on;
        }
    }
}

/// 固定网格：在上一拍上加一个间隔。落后太多（例如机器休眠）就从现在重算，
/// 避免恢复瞬间把欠下的检测一口气全补出去。
fn grid_next(previous: Instant, now: Instant, base: Duration) -> Instant {
    let next = previous + base;
    if next <= now {
        now + base
    } else {
        next
    }
}

/// 限流退避：基础间隔 × 2^streak，封顶 cap；关闭退避时维持基础间隔。
fn backoff_wait(base: Duration, streak: u32, cap: Duration, enabled: bool) -> Duration {
    if !enabled {
        return base;
    }
    let shift = streak.min(BACKOFF_MAX_SHIFT);
    let factor = 1u32 << shift;
    base.checked_mul(factor).unwrap_or(cap).min(cap.max(base))
}

/// 给时间点叠加 ±span 的确定性抖动；负偏移不会把时间推到过去。
fn add_jitter(at: Instant, id: &str, span: Duration) -> Instant {
    let ms = span.as_millis().min(i64::MAX as u128) as i64;
    let offset = jitter(id, ms);
    if offset >= 0 {
        at + Duration::from_millis(offset as u64)
    } else {
        at - Duration::from_millis((-offset) as u64)
    }
}

/// 首次排期把房间散在第一个间隔里，避免启动时所有房间同时到期。
///
/// 但最多散 `FIRST_CHECK_MAX_DELAY` 秒：间隔被设成几十分钟时，
/// 也要保证重启后很快能看到每个房间的真实状态（G1）。
fn spread(id: &str, base: i64) -> i64 {
    if base <= 1 {
        return 0;
    }
    let cap = base.min(FIRST_CHECK_MAX_DELAY);
    (hash64(id, 0) % cap as u64) as i64
}

/// 确定性抖动：只由房间 id 决定，同一房间每次重排落在同一偏移上。
///
/// 以前用全局自增盐，所谓「确定性」并不成立（同一房间每次都不同），
/// 而且盐在每拍重排时都会变，排期无法复现、也没法单测（C6）。
fn jitter(id: &str, span: i64) -> i64 {
    if span <= 0 {
        return 0;
    }
    (hash64(id, 0) % (span as u64 * 2 + 1)) as i64 - span
}

fn hash64(id: &str, salt: u64) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    salt.hash(&mut hasher);
    hasher.finish()
}

/// 去重并限制同一目录的磁盘探测并发，避免慢盘/网络卷上每拍堆叠 blocking 任务。
#[derive(Default)]
struct DiskProbeState {
    inflight: Mutex<HashSet<std::path::PathBuf>>,
}

impl DiskProbeState {
    fn try_begin(&self, dir: &std::path::Path) -> bool {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inflight.insert(dir.to_path_buf())
    }

    fn finish(&self, dir: &std::path::Path) {
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inflight.remove(dir);
    }
}

/// 磁盘状态到停录原因的纯映射，便于单测覆盖 Ready/Low/Missing 三态。
fn disk_stop_reason(status: disk::DiskStatus) -> Option<&'static str> {
    match status {
        disk::DiskStatus::Ready => None,
        disk::DiskStatus::Low => Some("disk_full"),
        disk::DiskStatus::Missing => Some("disk_lost"),
    }
}

/// 在 blocking 线程里探测磁盘状态：statvfs/写探针/元数据操作可能卡住，不能占用 Tokio 工作线程。
async fn probe_disk_status(dir: std::path::PathBuf) -> disk::DiskStatus {
    tokio::task::spawn_blocking(move || disk::status(&dir))
        .await
        .unwrap_or(disk::DiskStatus::Missing)
}

#[allow(clippy::too_many_arguments)]
fn tick(
    app: &AppHandle,
    db: &Arc<Db>,
    broker: &Arc<StreamBroker>,
    recorder: &Arc<Recorder>,
    disk_checks: &Arc<DiskProbeState>,
    schedule: &mut HashMap<String, Schedule>,
    tx: &mpsc::UnboundedSender<(String, Outcome)>,
    rooms_cache: &mut Option<(Instant, Vec<omnirec_ipc::RoomRecord>, bool)>,
    batches: &mut HashMap<&'static str, BatchState>,
    base: i64,
) {
    // 应用正在退出：监控每秒一拍，若继续检测就会在收尾窗口里再拉起一路，
    // 第二次收尾把它杀成 0 字节会话（C1）。
    if recorder.is_shutting_down() {
        return;
    }
    // 房间列表最多 2 秒读一次：调度本身仍按 1 秒一拍，只是不再每次都查库（B7）。
    let fresh = rooms_cache
        .as_ref()
        .is_some_and(|(at, _, _)| at.elapsed() < ROOMS_TTL);
    if !fresh {
        match db.list_rooms() {
            Ok(rooms) => {
                let has_pending = db.has_pending_douyin_follows().unwrap_or(false);
                *rooms_cache = Some((Instant::now(), rooms, has_pending));
            }
            Err(err) => {
                tracing::warn!(%err, "读取房间列表失败");
                // 读库失败时用上一拍快照兜底；一次都没有才放弃这一拍。
                if rooms_cache.is_none() {
                    return;
                }
            }
        }
    }
    let Some((_, cached_rooms, has_pending_douyin)) = rooms_cache.as_ref() else {
        return;
    };
    let has_pending_douyin = *has_pending_douyin;
    let rooms = cached_rooms.as_slice();

    // 磁盘红线：按每一路自己的落盘目录检查。用户中途换过媒体目录时，
    // 旧目录写满仍然要停掉还在写它的那一路，否则只能等 ffmpeg 报错（R5）。
    // 一次收齐所有异常目录上的录制再停：按卷去重时只停「遍历到的第一路」，
    // 同一块盘上的另外几路要等下一拍（C3），压盘时白写好几秒。
    //
    // 这里按「目录」查而不是按卷键（G3）：外接盘拔掉后 volume_key 会退化到根盘，
    // 拿卷键判定会把掉线的盘当成系统盘——系统盘还有空间，于是守卫完全失明。
    // 同一个目录的多路只查一次，5 秒缓存另算。
    let media_root = recorder.media_root();
    // 先在内存里按目录归并并跳过已收尾的房间，再把去重目录交给 blocking 线程探测：
    // 不在 tick 的 Tokio 调度线程上同步跑 disk::status(&dir)（F-32）。
    let mut targets_by_dir: HashMap<std::path::PathBuf, Vec<(String, String, String)>> =
        HashMap::new();
    for (id, session, host, file) in recorder.active_targets() {
        // 已经在收尾的这路不用再查：ffmpeg 退出前每秒重复发一次 stop 只会刷日志（B6）。
        if recorder.stopping(&id) {
            continue;
        }
        let dir = target_dir(&file, &media_root);
        targets_by_dir
            .entry(dir)
            .or_default()
            .push((id, session, host));
    }
    for (dir, targets) in targets_by_dir {
        // 同一目录上一轮探测还没结束就跳过本拍，避免慢盘/网络卷上任务堆叠。
        if !disk_checks.try_begin(&dir) {
            continue;
        }
        let disk_checks = disk_checks.clone();
        let app = app.clone();
        let recorder = recorder.clone();
        tokio::spawn(async move {
            let status = probe_disk_status(dir.clone()).await;
            disk_checks.finish(&dir);
            let Some(reason) = disk_stop_reason(status) else {
                return;
            };
            for (id, session, host) in targets {
                // 探测期间可能已经停录/开始收尾：重复 stop 只会刷日志。
                if recorder.stopping(&id) {
                    continue;
                }
                if reason == "disk_lost" {
                    tracing::warn!(
                        room = %host,
                        dir = %dir.display(),
                        "录制目录不可用，停止录制"
                    );
                } else {
                    tracing::warn!(
                        room = %host,
                        dir = %dir.display(),
                        "磁盘剩余空间低于红线，停止录制"
                    );
                }
                if recorder.stop_observed_session(&id, &session, reason) {
                    recorder.broadcast_room(&app, &id);
                }
            }
        });
    }

    if base <= 0 {
        // 关闭自动检测：撤销本专项待启动/延迟补试，但不打断已有录制或同场必要恢复。
        recorder.cancel_all_scene_starts();
        // 关闭自动检测时丢掉所有批量节奏；重新开启后按新间隔重新散开，
        // 不沿用关闭前的旧拍点。在途批量仍会回传，inflight 标记照常清。
        // 同时清掉内存关注快照，避免关闭/重开或登出后残留过期数据。
        mark_paused_schedule(schedule);
        for state in batches.values_mut() {
            state.interval = None;
            state.at = None;
            state.pause.set(None);
            *state
                .follow_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        return;
    }

    // 房间被删掉后清掉它的排期，避免长跑后 map 越来越大。
    let alive: HashSet<&str> = rooms.iter().map(|room| room.id.as_str()).collect();
    schedule.retain(|id, _| alive.contains(id.as_str()));

    let now = Instant::now();
    resume_schedule(schedule, base, now);
    let douyu_ready = douyu_batch_ready(crate::credential::is_ok("douyu"));
    let douyin_ready = douyin_batch_ready(crate::credential::is_ok("douyin"));
    let huya_ready = huya_batch_ready(crate::credential::is_ok("huya"));
    // 未登录（登出后）立即清掉对应平台的关注快照，避免残留旧关注数据。
    for (platform, ready) in [
        ("douyu", douyu_ready),
        ("douyin", douyin_ready),
        ("huya", huya_ready),
    ] {
        if !ready {
            if let Some(state) = batches.get(platform) {
                *state
                    .follow_snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            }
        }
    }
    // 本拍活跃（未暂停）的手动房：只作为关注批量接口的免费探测对象，
    // 不进入 batch_rooms、不标记 inflight，仍按自己的错峰单房排期运行。
    let mut manual_rooms_by_platform: HashMap<&'static str, Vec<omnirec_ipc::RoomRecord>> =
        HashMap::new();
    for room in rooms {
        if room.monitor_paused {
            continue;
        }
        match room.platform.as_str() {
            "douyu" if !room.room_key.trim().is_empty() && !room.batch_follow => {
                manual_rooms_by_platform
                    .entry("douyu")
                    .or_default()
                    .push(room.clone());
            }
            "douyin" if !room.room_key.trim().is_empty() && !room.batch_follow => {
                manual_rooms_by_platform
                    .entry("douyin")
                    .or_default()
                    .push(room.clone());
            }
            "huya"
                if (!room.room_key.trim().is_empty()
                    || room
                        .platform_uid
                        .as_deref()
                        .is_some_and(|uid| !uid.trim().is_empty()))
                    && !is_huya_required_batch_room(room) =>
            {
                manual_rooms_by_platform
                    .entry("huya")
                    .or_default()
                    .push(room.clone());
            }
            _ => {}
        }
    }
    // 批量节奏独立于单房间排期：每个平台首次按哈希散开，之后严格每间隔一次。
    // 间隔被用户改过（30s → 5m 或反过来）时不能继续按旧节奏：否则调大后
    // 仍会按旧间隔打接口，调小后房间要等旧的长间隔才被查。
    let mut batch_due: HashMap<&'static str, bool> = HashMap::new();
    for platform in ["bilibili", "douyu", "douyin", "huya"] {
        let state = batches.get_mut(platform).expect("批量状态表缺少平台");
        if matches!(platform, "douyin" | "douyu" | "huya") {
            let logged_in = crate::credential::is_ok(platform);
            let manual = manual_rooms_by_platform
                .get(platform)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let ids: Vec<&str> = manual.iter().map(|room| room.id.as_str()).collect();
            let mut probe_state = state
                .manual_probe
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sync_manual_probe_state(&mut probe_state, logged_in, &ids);
        }
        resume_network_batch(state, platform, base, now, || {
            crate::proxy::manager().wait_revision(platform, Purpose::Follow)
        });
        if state.interval != Some(base) {
            state.interval = Some(base);
            state.at =
                Some(now + Duration::from_secs(spread(&format!("batch:{platform}"), base) as u64));
        }
        let at = *state.at.get_or_insert_with(|| {
            now + Duration::from_secs(spread(&format!("batch:{platform}"), base) as u64)
        });
        let mut due = now >= at;
        // 上一批被平台明确限流：冷却没结束前不发下一批，也不把拍点往后推，
        // 冷却一结束就能立刻补上，而不是再白等一个完整间隔。
        let cooldown = *state
            .not_before
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(at) = cooldown {
            if now < at {
                due = false;
            } else {
                *state
                    .not_before
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            }
        }
        batch_due.insert(platform, due);
    }
    let mut batch_rooms: HashMap<&'static str, Vec<omnirec_ipc::RoomRecord>> = HashMap::new();

    for room in rooms {
        // 手动暂停监控的房间完全不参与轮询；已有录制继续，直到用户停止或平台断流。
        if room.monitor_paused {
            recorder.cancel_scene_start(&room.id);
            schedule.remove(&room.id);
            continue;
        }
        let entry = schedule.entry(room.id.clone()).or_insert_with(|| {
            let first = now + Duration::from_secs(spread(&room.id, base) as u64);
            Schedule {
                grid_at: first,
                next_at: first,
                interval_secs: base,
                ..Default::default()
            }
        });
        resume_network_room(entry, &room.id, base, now, |purpose| {
            crate::proxy::manager().wait_revision(&room.platform, purpose)
        });
        // 间隔被调小后，旧排期不要继续拖几分钟；网格点一起重置，避免下一拍
        // 又按旧网格 + 新间隔算出一个更远的时刻。
        if needs_reschedule(entry, base, now) {
            if entry.backoff {
                // 退避期间调小间隔：直接按新间隔重排，并退出退避状态，
                // 否则一次失败就把这个房间锁在旧的长等待里（H8）。
                let first = now + Duration::from_secs(base as u64);
                entry.grid_at = first;
                entry.next_at = first;
                entry.backoff = false;
                entry.paused = false;
                entry.interval_secs = base;
            } else {
                let first = now + Duration::from_secs(spread(&room.id, base) as u64);
                entry.grid_at = first;
                entry.next_at = first;
                entry.paused = false;
                entry.interval_secs = base;
            }
        }

        // 可批量房间走平台批量状态：每个批量拍检查全部可批量房间，
        // 而不是「谁刚好在拍点上到期才带谁」。后一种做法会让拍点前几秒
        // 到期的房间白等一个完整间隔，实测 30 秒会拖成 60 秒。
        if let Some(platform) = batchable_platform(room, douyu_ready, douyin_ready, huya_ready) {
            // 上一批还在路上时整批跳过；不要在每一拍把拍点往后推，
            // 否则长批次结束后的下一批会被硬生生拖过一个完整间隔。
            let due = batch_due.get(platform).copied().unwrap_or(false);
            let inflight = batches
                .get(platform)
                .is_some_and(|state| state.inflight.load(Ordering::Acquire));
            if batch_room_ready(entry, due, inflight, now) {
                entry.inflight = true;
                batch_rooms.entry(platform).or_default().push(room.clone());
            }
            continue;
        }

        if entry.inflight || entry.next_at > now {
            continue;
        }
        entry.inflight = true;

        let app = app.clone();
        let db = db.clone();
        let broker = broker.clone();
        let recorder = recorder.clone();
        let tx = tx.clone();
        let id = room.id.clone();
        // 手动房（含尚缺 platform_uid 的虎牙房）到达自己的错峰拍点时，
        // 先尝试消费对应平台的关注内存快照：命中即零单房请求自动晋升。
        let platform_manual_snapshot =
            matches!(room.platform.as_str(), "douyin" | "douyu" | "huya")
                && (!room.batch_follow
                    || (room.platform == "huya" && !is_huya_required_batch_room(room)));
        let follow_snapshot = platform_manual_snapshot
            .then(|| {
                batches
                    .get(room.platform.as_str())
                    .map(|state| state.follow_snapshot.clone())
            })
            .flatten();
        // 快照是借来的（缓存里的切片），扔进后台任务要自己的副本。
        let room = room.clone();
        tokio::spawn(async move {
            // 再套一层 spawn：检测任务 panic 时也要把结果发回去，否则 inflight
            // 永远清不掉，这个房间从此不再被检测（B8）。
            let check = tokio::spawn(async move {
                if let Some(snapshot) = follow_snapshot {
                    let matched = {
                        let guard = snapshot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        try_match_follow_snapshot(&db, &room, &guard, base, Instant::now())
                    };
                    if let Some(info) = matched {
                        let epoch = room_epoch(&room.id);
                        return check_room_info(
                            &app,
                            &db,
                            &broker,
                            &recorder,
                            &room,
                            Arc::new(info),
                            // 复用内存关注快照，不参与首次标题核对。
                            (Some(epoch), ObservationSource::Snapshot),
                        )
                        .await;
                    }
                }
                run_check(&app, &db, &broker, &recorder, &room).await
            });
            let outcome = match check.await {
                Ok(outcome) => outcome,
                Err(err) => {
                    tracing::warn!(%err, "房间检测任务异常退出");
                    Outcome::Failed
                }
            };
            let _ = tx.send((id, outcome));
        });
    }

    for platform in ["bilibili", "douyu", "douyin", "huya"] {
        if !batch_due.get(platform).copied().unwrap_or(false) {
            continue;
        }
        let state = batches.get_mut(platform).expect("批量状态表缺少平台");
        if state.inflight.load(Ordering::Acquire) {
            continue;
        }
        // 无论这一拍有没有可批量房间都推进拍点：没有该平台房间时不能每秒
        // 重复走一遍「到期但没有批次」的分支。
        state.at = Some((now + Duration::from_secs(base as u64)).max(now + Duration::from_secs(1)));
        let rooms = batch_rooms.remove(platform).unwrap_or_default();
        let douyin_pending_only = platform == "douyin" && douyin_ready && has_pending_douyin;
        let has_required_work = !rooms.is_empty() || douyin_pending_only;
        let probe_platform = matches!(platform, "douyin" | "douyu" | "huya");
        let manual_rooms = if probe_platform {
            manual_rooms_by_platform
                .get(platform)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut manual_probe_only = false;
        if probe_platform && !has_required_work {
            let next_at = state
                .manual_probe
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .next_at;
            if !should_run_manual_probe(
                crate::credential::is_ok(platform),
                has_required_work,
                manual_rooms.len(),
                next_at,
                now,
            ) {
                continue;
            }
            manual_probe_only = true;
        } else if rooms.is_empty() && !douyin_pending_only {
            continue;
        }
        let probe_rooms = if probe_platform {
            manual_rooms
        } else {
            Vec::new()
        };
        tracing::debug!(
            target: "omnirec_lib::monitor",
            platform,
            rooms = rooms.len(),
            probes = probe_rooms.len(),
            manual_probe_only,
            interval_sec = base,
            "批量状态检查开始"
        );
        let ids: Vec<String> = rooms.iter().map(|room| room.id.clone()).collect();
        let scope_rooms: Vec<String> = rooms
            .iter()
            .chain(probe_rooms.iter())
            .map(|room| room.id.clone())
            .collect();
        let app = app.clone();
        let db = db.clone();
        let broker = broker.clone();
        let recorder = recorder.clone();
        let tx = tx.clone();
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let completed_for_task = completed.clone();
        let inflight = state.inflight.clone();
        let not_before = state.not_before.clone();
        let missing_streaks = state.missing.clone();
        let unfollow_misses = state.unfollow_misses.clone();
        let follow_snapshot = state.follow_snapshot.clone();
        let manual_probe = state.manual_probe.clone();
        let batch_pause = state.pause.clone();
        inflight.store(true, Ordering::Release);
        tokio::spawn(async move {
            batch_pause.set(None);
            // 整批 panic 也要给每个房间回结果，否则 inflight 会卡死；
            // 但只补没回传的，已经成功的房间不能因 panic 再吃一次 Failed。
            let guard = tokio::spawn(crate::proxy::notice::with_rooms(
                scope_rooms,
                run_batch_check(
                    app,
                    db,
                    broker,
                    recorder,
                    platform,
                    rooms,
                    probe_rooms,
                    manual_probe_only,
                    tx.clone(),
                    completed_for_task,
                    not_before,
                    missing_streaks,
                    unfollow_misses,
                    follow_snapshot,
                    manual_probe,
                    batch_pause,
                ),
            ));
            if let Err(err) = guard.await {
                tracing::warn!(%err, platform, "批量检测任务异常退出");
                let sent = completed_ids(&completed);
                for id in ids {
                    if !sent.contains(&id) {
                        let _ = tx.send((id, Outcome::Failed));
                    }
                }
            }
            // 放在最后：批量结果都回传、panic 兜底也补完，下一拍才能再发。
            inflight.store(false, Ordering::Release);
        });
    }
}

/// 记录已经回传结果的房间，批量任务 panic 时只补没回传的。
///
/// 直接给整批所有 id 补 Failed 会把已经正常落库的房间再算一次失败，
/// 连带把退避计数翻倍，所以成功发送前先记一笔。
fn send_batch_outcome(
    tx: &mpsc::UnboundedSender<(String, Outcome)>,
    completed: &Mutex<HashSet<String>>,
    id: String,
    outcome: Outcome,
) {
    completed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id.clone());
    let _ = tx.send((id, outcome));
}

fn completed_ids(completed: &Mutex<HashSet<String>>) -> std::sync::MutexGuard<'_, HashSet<String>> {
    completed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 抖音统一在播关注周期：一次在播流请求服务待首播转正 + 全部本拍抖音房间。
#[allow(clippy::too_many_arguments)]
async fn run_douyin_follow_cycle(
    app: AppHandle,
    db: Arc<Db>,
    broker: Arc<StreamBroker>,
    recorder: Arc<Recorder>,
    rooms: Vec<omnirec_ipc::RoomRecord>,
    probe_rooms: Vec<omnirec_ipc::RoomRecord>,
    manual_probe_only: bool,
    tx: mpsc::UnboundedSender<(String, Outcome)>,
    completed: Arc<Mutex<HashSet<String>>>,
    not_before: Arc<Mutex<Option<Instant>>>,
    missing_streaks: Arc<Mutex<HashMap<String, u32>>>,
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    follow_snapshot: Arc<Mutex<Option<FollowSnapshot>>>,
    manual_probe: Arc<Mutex<ManualProbeState>>,
    batch_pause: BatchPause,
) {
    use crate::platform::douyin_follow;

    let started = Instant::now();
    let total = rooms.len();
    // 本轮关注在播流的真实发起时刻供批量结果对账，不能用返回时刻。
    let request_started = Instant::now();
    let epochs: HashMap<_, _> = rooms
        .iter()
        .chain(&probe_rooms)
        .map(|r| (r.id.as_str(), room_epoch(&r.id)))
        .collect();
    match douyin_follow::fetch_live_follows().await {
        Ok(lives) => {
            let mut by_web_rid: HashMap<String, douyin_follow::DouyinLiveFollow> = HashMap::new();
            let mut by_uid: HashMap<String, douyin_follow::DouyinLiveFollow> = HashMap::new();
            let mut by_internal_room_id: HashMap<String, douyin_follow::DouyinLiveFollow> =
                HashMap::new();
            for live in &lives {
                if !live.web_rid.trim().is_empty() {
                    by_web_rid
                        .entry(live.web_rid.clone())
                        .or_insert_with(|| live.clone());
                }
                if !live.uid.trim().is_empty() {
                    by_uid
                        .entry(live.uid.clone())
                        .or_insert_with(|| live.clone());
                }
                if !live.internal_room_id.trim().is_empty() {
                    by_internal_room_id
                        .entry(live.internal_room_id.clone())
                        .or_insert_with(|| live.clone());
                }
            }
            // 成功拉到在播关注流后立即写入内存快照：手动房到达自己的错峰
            // 单房拍点时可零请求命中并自动晋升为批量状态。
            *follow_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(FollowSnapshot {
                fetched_at: Instant::now(),
                data: FollowSnapshotData::Douyin {
                    by_web_rid: by_web_rid.clone(),
                    by_uid: by_uid.clone(),
                    by_internal: by_internal_room_id.clone(),
                },
            });

            // 免费搭便车探测到的手动房：命中即立即晋升，并统计命中数维护探测退避。
            let mut probe_hits = 0usize;
            for room in &probe_rooms {
                if let Some(live) =
                    match_douyin_live_follow(room, &by_web_rid, &by_uid, &by_internal_room_id)
                {
                    let _commit = recorder.room_commit(&room.id).await;
                    if !batch_snapshot_current(&db, room, epochs[room.id.as_str()]) {
                        continue;
                    }
                    probe_hits += 1;
                    if douyin_live_needs_batch_mark(room, live) {
                        match db.mark_douyin_batch_room(
                            &room.id,
                            Some(&live.uid),
                            Some(&live.internal_room_id),
                        ) {
                            Ok(()) => {
                                if !room.batch_follow {
                                    tracing::info!(
                                        target: "omnirec_lib::monitor",
                                        room_id = %room.id,
                                        room_key = %room.room_key,
                                        uid = %live.uid,
                                        "抖音手动房命中关注在播列表，自动加入批量状态"
                                    );
                                }
                            }
                            Err(err) => tracing::warn!(
                                target: "omnirec_lib::monitor",
                                room_id = %room.id,
                                error = %err,
                                "抖音房间补齐批量标记失败"
                            ),
                        }
                    }
                }
            }
            update_manual_probe_after_batch(
                &manual_probe,
                manual_probe_only,
                probe_rooms.len(),
                probe_hits,
            );
            let batch_by_key: HashMap<_, _> = rooms
                .iter()
                .map(|room| (room.room_key.as_str(), room))
                .collect();

            let mut promoted = 0usize;
            // 步骤 A：待首播关注转正（覆盖场景 4、5）。
            match db.pending_douyin_follows() {
                Ok(pending) => {
                    for follow in pending {
                        let Some(live) = by_uid.get(follow.uid.trim()) else {
                            continue;
                        };
                        // 已在本拍的正式关注房只关联关注池，房态和编号留给步骤 B。
                        // 不先改房间再重读，否则会把请求期间用户改过的规则当成旧请求的依据。
                        if let Some(room) = batch_by_key.get(live.web_rid.as_str()) {
                            let _commit = recorder.room_commit(&room.id).await;
                            if batch_snapshot_current(&db, room, epochs[room.id.as_str()]) {
                                let status =
                                    douyin_follow::live_follow_to_douyin_follow(live.clone());
                                match db.update_douyin_follow_status(&status).and_then(|_| {
                                    db.mark_douyin_follow_promoted(&follow.uid, &room.id)
                                }) {
                                    Ok(()) => {
                                        use tauri::Emitter;
                                        promoted += 1;
                                        let _ = app.emit(crate::recorder::EVENT_ROOMS_CHANGED, ());
                                    }
                                    Err(err) => tracing::warn!(%err, "关联已有抖音关注房失败"),
                                }
                            }
                            continue;
                        }
                        match douyin_follow::promote_live(&db, &app, live, &follow) {
                            Ok(Some((room_id, info))) => {
                                promoted += 1;
                                match db.get_room(&room_id) {
                                    Ok(Some(promoted_room)) => {
                                        if !promoted_room.monitor_paused {
                                            let _ = check_room_info_deferred(
                                                &app,
                                                &db,
                                                &broker,
                                                &recorder,
                                                &promoted_room,
                                                Arc::new(info),
                                                ObservationSource::ScheduledBatch(request_started),
                                            )
                                            .await;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(err) => tracing::warn!(
                                        target: "omnirec_lib::monitor",
                                        room_id = %room_id,
                                        error = %err,
                                        "读取刚转正的抖音房间失败"
                                    ),
                                }
                            }
                            Ok(None) => {}
                            Err(err) => tracing::warn!(
                                target: "omnirec_lib::monitor",
                                uid = %follow.uid,
                                error = %err,
                                "抖音关注转正失败，保留在关注池下一拍重试"
                            ),
                        }
                    }
                }
                Err(err) => tracing::warn!(
                    target: "omnirec_lib::monitor",
                    error = %err,
                    "读取抖音待首播关注失败"
                ),
            }

            // 步骤 B：先处理命中在播关注流的房间，再把未命中房收集起来由
            // 两遍批量选择器决定本拍哪些单房抽查、哪些合成离线保持。
            let mut missed_rooms: Vec<omnirec_ipc::RoomRecord> = Vec::new();
            for room in &rooms {
                if room.monitor_paused {
                    send_batch_outcome(&tx, &completed, room.id.clone(), Outcome::Ok);
                    continue;
                }
                match match_douyin_live_follow(room, &by_web_rid, &by_uid, &by_internal_room_id) {
                    Some(live) => {
                        clear_batch_missing(&missing_streaks, &room.id);
                        clear_batch_missing(&unfollow_misses, &room.id);
                        // 不在校验前预写 mark_douyin_batch_room（会改 updated_at 导致
                        // 旧快照被 apply_room_info 拒绝）；把身份变化与本次房态一起
                        // 通过 update_room_info 路径写入。
                        let info = Arc::new(douyin_follow::live_follow_to_room_info(
                            live,
                            Some(room),
                            None,
                            None,
                        ));
                        let outcome = check_room_info_deferred(
                            &app,
                            &db,
                            &broker,
                            &recorder,
                            room,
                            info,
                            ObservationSource::FollowBatch(
                                request_started,
                                epochs[room.id.as_str()],
                            ),
                        )
                        .await;
                        send_batch_outcome(&tx, &completed, room.id.clone(), outcome);
                    }
                    None => missed_rooms.push(room.clone()),
                }
            }

            let to_probe = select_douyin_offline_probes(
                &missed_rooms,
                |id| recorder.is_recording(id),
                &missing_streaks,
                DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
            );
            let mut missing_rooms: Vec<omnirec_ipc::RoomRecord> = Vec::new();
            let mut unfollow_candidates: HashSet<String> = HashSet::new();
            for room in missed_rooms {
                if to_probe.contains(&room.id) {
                    if room.batch_follow {
                        unfollow_candidates.insert(room.id.clone());
                    }
                    missing_rooms.push(room);
                } else {
                    let info = Arc::new(offline_room_info(&room));
                    let outcome = check_room_info_deferred(
                        &app,
                        &db,
                        &broker,
                        &recorder,
                        &room,
                        info,
                        ObservationSource::ScheduledBatch(request_started),
                    )
                    .await;
                    send_batch_outcome(&tx, &completed, room.id.clone(), outcome);
                }
            }

            // 步骤 C：单房回退 + 场景 6 取关自动降级。
            let app_ref = &app;
            let db_ref = &db;
            let broker_ref = &broker;
            let recorder_ref = &recorder;
            for chunk in missing_rooms.chunks(6) {
                let results = futures_util::future::join_all(chunk.iter().map(|room| async move {
                    let (outcome, confirmed_live) =
                        check_room_with_live(app_ref, db_ref, broker_ref, recorder_ref, room).await;
                    (room, outcome, confirmed_live)
                }))
                .await;
                for (room, outcome, confirmed_live) in results {
                    if unfollow_candidates.contains(&room.id) {
                        match confirmed_live {
                            Some(true) => {
                                note_douyin_unfollow_miss(&db, room, &unfollow_misses);
                            }
                            Some(false) => {
                                clear_batch_missing(&unfollow_misses, &room.id);
                            }
                            None => {}
                        }
                    }
                    send_batch_outcome(&tx, &completed, room.id.clone(), outcome);
                }
            }
            tracing::debug!(
                target: "omnirec_lib::monitor",
                platform = "douyin",
                rooms = total,
                lives = lives.len(),
                promoted,
                missing = missing_rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流检查完成"
            );
        }
        Err(err) if err.is_rate_limited() => {
            let wait = err.retry_after().unwrap_or(30).max(5);
            let until = Instant::now() + Duration::from_secs(wait);
            *not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(until);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                rooms = rooms.len(),
                retry_after = wait,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流被限流，整平台冷却"
            );
            for room in &rooms {
                send_batch_outcome(&tx, &completed, room.id.clone(), Outcome::RetryAt(until));
            }
        }
        Err(err) if err.is_auth_expired() => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流登录态失效，降级单房间检查"
            );
            fallback_single_checks(&app, &db, &broker, &recorder, &rooms, &tx, &completed).await;
        }
        Err(err) if err.is_risk_blocked() => {
            let wait = 120u64;
            let until = Instant::now() + Duration::from_secs(wait);
            *not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(until);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                rooms = rooms.len(),
                retry_after = wait,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流被风控，整平台暂停检查"
            );
            for room in &rooms {
                send_batch_outcome(&tx, &completed, room.id.clone(), Outcome::RetryAt(until));
            }
        }
        Err(err) if err.is_proxy_blocked() => {
            // 代理阻断：不逐房降级、不补跑，按房间错峰暂缓等待恢复。
            let revision = crate::proxy::manager().wait_revision("douyin", Purpose::Follow);
            batch_pause.set(Some(revision));
            let (code, wait) = proxy_scope_pause(&err).unwrap_or(("proxy_blocked", 30));
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                code,
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流被代理阻断，暂停本轮检查"
            );
            send_proxy_pause_outcomes(&tx, &completed, &rooms, wait, revision);
        }
        Err(err) => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流失败，全量降级单房间检查"
            );
            fallback_single_checks(&app, &db, &broker, &recorder, &rooms, &tx, &completed).await;
        }
    }
}

/// 抖音在播关注命中后是否需要补写批量身份：手动房纳入批量，或关注 UID/内部房间号变化。
fn douyin_live_needs_batch_mark(
    room: &omnirec_ipc::RoomRecord,
    live: &crate::platform::douyin_follow::DouyinLiveFollow,
) -> bool {
    !room.batch_follow
        || room.platform_uid.as_deref() != Some(live.uid.as_str())
        || room.internal_room_id.as_deref() != Some(live.internal_room_id.as_str())
}

/// 按优先级用 web_rid、platform_uid、internal_room_id 匹配在播关注项。
fn match_douyin_live_follow<'a>(
    room: &omnirec_ipc::RoomRecord,
    by_web_rid: &'a HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
    by_uid: &'a HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
    by_internal_room_id: &'a HashMap<String, crate::platform::douyin_follow::DouyinLiveFollow>,
) -> Option<&'a crate::platform::douyin_follow::DouyinLiveFollow> {
    let web_rid = room.room_key.trim();
    if !web_rid.is_empty() {
        if let Some(live) = by_web_rid.get(web_rid) {
            return Some(live);
        }
    }
    if let Some(uid) = room
        .platform_uid
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
    {
        if let Some(live) = by_uid.get(uid) {
            return Some(live);
        }
    }
    if let Some(internal) = room
        .internal_room_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if let Some(live) = by_internal_room_id.get(internal) {
            return Some(live);
        }
    }
    None
}

/// 抖音关注在播流缺失、但单房确认仍在播：累加取关证据，达到阈值后降级为单房监控。
fn note_douyin_unfollow_miss(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    streaks: &Mutex<HashMap<String, u32>>,
) {
    let misses = {
        let mut guard = streaks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(room.id.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    if misses >= DOUYIN_UNFOLLOW_DEGRADE_AFTER {
        match db.clear_batch_follow(&room.id) {
            Ok(()) => {
                tracing::warn!(
                    target: "omnirec_lib::monitor",
                    platform = "douyin",
                    room_id = %room.id,
                    room_key = %room.room_key,
                    misses,
                    "抖音关注房已取关，降级为单房间检查"
                );
                clear_batch_missing(streaks, &room.id);
            }
            Err(err) => tracing::warn!(
                target: "omnirec_lib::monitor",
                platform = "douyin",
                room_id = %room.id,
                error = %err,
                "抖音取关降级写库失败"
            ),
        }
    }
}

/// 一次批查的完整结果：已复核状态与未完成范围分开，未完成项不能当离线/取关。
#[derive(Default)]
struct BatchFetchResult {
    statuses: Vec<omnirec_ipc::LiveStatus>,
    unresolved_uids: HashSet<String>,
    unresolved_room_ids: HashSet<String>,
    incomplete_coverage: bool,
    cooldown: Option<u64>,
    unreviewed: usize,
    /// 虎牙在播项复核阶段的实际发起时刻；其他平台直接用批量请求发起时刻。
    review_started: Option<Instant>,
}

impl BatchFetchResult {
    fn mark_unresolved_status(&mut self, status: &omnirec_ipc::LiveStatus) {
        let uid = status.uid.trim();
        if !uid.is_empty() {
            self.unresolved_uids.insert(uid.to_string());
        }
        for id in [status.room_id.as_deref(), status.short_id.as_deref()]
            .into_iter()
            .flatten()
        {
            let id = id.trim().to_ascii_lowercase();
            if !id.is_empty() {
                self.unresolved_room_ids.insert(id);
            }
        }
    }
}

fn room_is_unresolved(
    platform: &str,
    room: &omnirec_ipc::RoomRecord,
    uids: &HashSet<String>,
    room_ids: &HashSet<String>,
) -> bool {
    if let Some(uid) = room
        .platform_uid
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
    {
        if uids.contains(uid) {
            return true;
        }
    }
    if platform == "huya" {
        let key = room.room_key.trim().to_ascii_lowercase();
        return !key.is_empty() && room_ids.contains(&key);
    }
    // 斗鱼没有独立账号 UID，批量键就是房间号；B 站只认账号 UID。
    platform == "douyu" && uids.contains(room.room_key.trim())
}

/// 批量结果里未返回房间的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchMissAction {
    /// 平台部分冷却尚未结束，等到冷却截止再查。
    RetryAt,
    /// 查询失败/复核未完成/落在未读页：保留上次有效房态，不计缺项、不降级单查。
    Hold,
    /// 完整覆盖下确实缺项：沿用原缺项计数与单房回退。
    SingleCheck,
}

fn batch_miss_action(
    platform: &str,
    cooldown_active: bool,
    coverage_incomplete: bool,
    room_unresolved: bool,
    room_batch_follow: bool,
) -> BatchMissAction {
    if cooldown_active {
        return BatchMissAction::RetryAt;
    }
    if room_unresolved {
        return BatchMissAction::Hold;
    }
    if matches!(platform, "douyu" | "huya") && coverage_incomplete && room_batch_follow {
        return BatchMissAction::Hold;
    }
    BatchMissAction::SingleCheck
}

/// 一次 B 站批量状态请求，服务这一拍的全部可批量房间。
///
/// 批量接口只覆盖「有直播间的关注」：某个 UID 没返回时不能当离线，
/// 必须回落到单房间检查；整批失败时所有房间并发兜底，绝不凭一次失败
/// 改状态。真正的风控（429/-352/-412）不降级成几百个单房间请求，
/// 而是整平台短时冷却，等接口恢复后再发下一批。
#[allow(clippy::too_many_arguments)]
async fn run_batch_check(
    app: AppHandle,
    db: Arc<Db>,
    broker: Arc<StreamBroker>,
    recorder: Arc<Recorder>,
    platform: &'static str,
    rooms: Vec<omnirec_ipc::RoomRecord>,
    probe_rooms: Vec<omnirec_ipc::RoomRecord>,
    manual_probe_only: bool,
    tx: mpsc::UnboundedSender<(String, Outcome)>,
    completed: Arc<Mutex<HashSet<String>>>,
    not_before: Arc<Mutex<Option<Instant>>>,
    missing_streaks: Arc<Mutex<HashMap<String, u32>>>,
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    follow_snapshot: Arc<Mutex<Option<FollowSnapshot>>>,
    manual_probe: Arc<Mutex<ManualProbeState>>,
    batch_pause: BatchPause,
) {
    if platform == "douyin" {
        run_douyin_follow_cycle(
            app,
            db,
            broker,
            recorder,
            rooms,
            probe_rooms,
            manual_probe_only,
            tx,
            completed,
            not_before,
            missing_streaks,
            unfollow_misses,
            follow_snapshot,
            manual_probe,
            batch_pause,
        )
        .await;
        return;
    }
    let started = Instant::now();
    let total = rooms.len();
    let authed = crate::credential::is_ok(platform);
    // 虎牙保留必查房间的数字房号，UID 失效时仍能在同一批找到它。
    let mut huya_required = Vec::new();
    let mut keys = Vec::new();
    let mut probe_uids = Vec::new();
    let mut probe_room_keys = Vec::new();
    match platform {
        "huya" => {
            for room in rooms.iter().chain(&probe_rooms) {
                let uid = room.platform_uid.as_deref().unwrap_or("").trim();
                let key = room.room_key.trim();
                if is_huya_required_batch_room(room) {
                    huya_required.push((uid, key));
                    continue;
                }
                if !uid.is_empty() {
                    probe_uids.push(uid.to_owned());
                }
                if !key.is_empty() {
                    probe_room_keys.push(key.to_owned());
                }
            }
        }
        "douyu" => {
            for room in rooms.iter().chain(&probe_rooms) {
                let key = room.room_key.trim();
                if key.is_empty() {
                    continue;
                }
                if room.batch_follow {
                    keys.push(key.to_owned());
                } else if !probe_uids.iter().any(|probe| probe == key) {
                    probe_uids.push(key.to_owned());
                }
            }
        }
        _ => keys.extend(rooms.iter().filter_map(|room| room.platform_uid.clone())),
    }
    let key_count = keys.len() + huya_required.len();
    let epochs: Vec<_> = rooms.iter().map(|room| room_epoch(&room.id)).collect();
    let probe_epochs: Vec<_> = probe_rooms
        .iter()
        .map(|room| room_epoch(&room.id))
        .collect();
    // 本轮批量请求的真实发起时刻（不是返回/落库时刻），供标题核对和旧回包区分。
    let request_started = Instant::now();
    let fetched: Result<BatchFetchResult, crate::platform::PlatformError> = if platform == "douyu" {
        crate::platform::douyu_follow::fetch_live_statuses(&keys, &probe_uids)
            .await
            .map(|batch| BatchFetchResult {
                statuses: batch.statuses,
                incomplete_coverage: batch.coverage.incomplete,
                ..Default::default()
            })
    } else if platform == "huya" {
        match crate::platform::huya_follow::fetch_live_statuses(
            &huya_required,
            &probe_uids,
            &probe_room_keys,
        )
        .await
        {
            // 关注列表把重播也算在播：只复核在播项；未复核项单独标记，
            // 不进入可提交状态，也不能拿来开停录。
            Ok(batch) => {
                let review_started = Instant::now();
                let outcome = crate::platform::huya_follow::confirm_live(batch.statuses).await;
                let mut result = BatchFetchResult {
                    statuses: outcome.reviewed,
                    incomplete_coverage: batch.coverage.incomplete,
                    unreviewed: outcome.unreviewed.len(),
                    review_started: Some(review_started),
                    ..Default::default()
                };
                for item in &outcome.unreviewed {
                    result.mark_unresolved_status(item);
                }
                Ok(result)
            }
            Err(err) => Err(err),
        }
    } else {
        crate::platform::bilibili::fetch_live_statuses(&keys)
            .await
            .map(|batch| {
                let mut result = BatchFetchResult {
                    statuses: batch.statuses,
                    cooldown: batch.cooldown,
                    ..Default::default()
                };
                result.unresolved_uids.extend(
                    batch
                        .failed_uids
                        .iter()
                        .chain(batch.unrequested_uids.iter())
                        .map(|uid| uid.trim().to_string())
                        .filter(|uid| !uid.is_empty()),
                );
                result
            })
    };
    match fetched {
        Ok(batch) => {
            let BatchFetchResult {
                statuses,
                unresolved_uids,
                unresolved_room_ids,
                incomplete_coverage,
                cooldown,
                unreviewed: confirm_failed,
                review_started,
            } = batch;
            let batch_round_started = review_started.unwrap_or(request_started);
            let partial_until = cooldown.map(|wait| Instant::now() + Duration::from_secs(wait));
            if let Some(until) = partial_until {
                *not_before.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
            }
            let returned = statuses.len();
            let live = statuses.iter().filter(|status| status.is_live).count();
            let mut unresolved = 0usize;
            let mut missing_rooms = Vec::new();
            let mut missing_keys = Vec::new();
            let mut by_key: HashMap<String, omnirec_ipc::LiveStatus> = HashMap::new();
            let mut huya_by_room_id: HashMap<String, omnirec_ipc::LiveStatus> = HashMap::new();
            let mut huya_by_short_id: HashMap<String, omnirec_ipc::LiveStatus> = HashMap::new();
            for status in statuses {
                if platform == "huya" {
                    if let Some(room_id) = status
                        .room_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        huya_by_room_id
                            .entry(room_id.to_ascii_lowercase())
                            .or_insert_with(|| status.clone());
                    }
                    if let Some(short_id) = status
                        .short_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        huya_by_short_id
                            .entry(short_id.to_ascii_lowercase())
                            .or_insert_with(|| status.clone());
                    }
                }
                by_key.entry(status.uid.clone()).or_insert(status);
            }
            // 斗鱼/虎牙：把本拍关注列表结果写入内存快照，供手动房在各自
            // 错峰单房拍点零请求命中晋升；同时立即晋升本拍免费探测命中的手动房。
            let mut probe_hits = 0usize;
            if matches!(platform, "douyu" | "huya") {
                let snapshot = FollowSnapshot {
                    fetched_at: Instant::now(),
                    data: FollowSnapshotData::FollowList {
                        by_uid: by_key.clone(),
                        by_room_id: huya_by_room_id.clone(),
                        by_short_id: huya_by_short_id.clone(),
                    },
                };
                if !probe_rooms.is_empty() {
                    if let FollowSnapshotData::FollowList {
                        by_uid,
                        by_room_id,
                        by_short_id,
                    } = &snapshot.data
                    {
                        for (room, sent) in probe_rooms.iter().zip(probe_epochs) {
                            let matched = if platform == "huya" {
                                match_huya_follow_status(room, by_uid, by_room_id, by_short_id)
                            } else {
                                by_uid.get(room.room_key.trim())
                            };
                            if let Some(status) = matched {
                                let _commit = recorder.room_commit(&room.id).await;
                                if !batch_snapshot_current(&db, room, sent) {
                                    continue;
                                }
                                maybe_promote_follow_room(&db, platform, room, status);
                                probe_hits += 1;
                            }
                        }
                    }
                }
                *follow_snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
            }
            for (room, sent) in rooms.into_iter().zip(epochs) {
                let matched = if platform == "huya" {
                    match_huya_follow_status(&room, &by_key, &huya_by_room_id, &huya_by_short_id)
                } else {
                    let key = if platform == "douyu" {
                        Some(room.room_key.as_str())
                    } else {
                        room.platform_uid.as_deref()
                    };
                    key.and_then(|key| by_key.get(key))
                };
                match matched {
                    Some(status) => {
                        clear_batch_missing(&missing_streaks, &room.id);
                        // 正式批量房已带 batch_follow。此处预写 UID 会改 updated_at，
                        // 使本轮回包被自己的快照检查拒绝。交给房态提交一起写入。
                        let info = Arc::new(batch_room_info(status, &room, platform));
                        // 先写状态、推事件，再把开录/停录扔到独立任务：
                        // 第 50 个房间不该等前 49 个 ffmpeg 启动完才更新。
                        let outcome = check_room_info_deferred(
                            &app,
                            &db,
                            &broker,
                            &recorder,
                            &room,
                            info,
                            ObservationSource::FollowBatch(batch_round_started, sent),
                        )
                        .await;
                        send_batch_outcome(&tx, &completed, room.id, outcome);
                    }
                    // 批量没返回这个房间：先区分平台冷却、未完成/未读范围与真实缺项；
                    // 手动房直接回退单房不计缺项，关注导入房连续 3 拍真实缺项才降级。
                    None => {
                        let is_unresolved = room_is_unresolved(
                            platform,
                            &room,
                            &unresolved_uids,
                            &unresolved_room_ids,
                        );
                        match batch_miss_action(
                            platform,
                            partial_until.is_some(),
                            incomplete_coverage,
                            is_unresolved,
                            room.batch_follow,
                        ) {
                            BatchMissAction::RetryAt => {
                                unresolved += 1;
                                send_batch_outcome(
                                    &tx,
                                    &completed,
                                    room.id,
                                    Outcome::RetryAt(partial_until.expect("checked is_some")),
                                );
                            }
                            BatchMissAction::Hold => {
                                unresolved += 1;
                                tracing::debug!(
                                    target: "omnirec_lib::monitor",
                                    room = %room.host_name,
                                    room_id = %room.id,
                                    platform,
                                    "批量状态未完成，保留上次有效房态"
                                );
                                send_batch_outcome(&tx, &completed, room.id, Outcome::Unknown);
                            }
                            BatchMissAction::SingleCheck => {
                                let key = if platform == "douyu" {
                                    room.room_key.as_str()
                                } else {
                                    room.platform_uid
                                        .as_deref()
                                        .unwrap_or(room.room_key.as_str())
                                };
                                let misses =
                                    if matches!(platform, "douyu" | "huya") && !room.batch_follow {
                                        0
                                    } else {
                                        note_batch_missing(&db, platform, &room, &missing_streaks)
                                    };
                                tracing::debug!(
                                    target: "omnirec_lib::monitor",
                                    room = %room.host_name,
                                    room_id = %room.id,
                                    platform,
                                    key,
                                    misses,
                                    "批量状态缺少该房间，回退单房间检查"
                                );
                                missing_keys.push(key.to_string());
                                missing_rooms.push(room);
                            }
                        }
                    }
                }
            }
            // 缺失 UID 的单查并发跑：它们本来就互不依赖，串行只会让
            // 一个慢接口拖住整批结果。
            let missing = missing_rooms.len();
            fallback_single_checks(
                &app,
                &db,
                &broker,
                &recorder,
                &missing_rooms,
                &tx,
                &completed,
            )
            .await;
            if incomplete_coverage {
                // 关注列表有未读页时按网络失败延后纯手动房探测，不把未读当未命中。
                defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            } else {
                update_manual_probe_after_batch(
                    &manual_probe,
                    manual_probe_only,
                    probe_rooms.len(),
                    probe_hits,
                );
            }
            tracing::debug!(
                target: "omnirec_lib::monitor",
                platform,
                authed,
                rooms = total,
                keys = key_count,
                returned,
                live,
                missing,
                unresolved,
                confirm_failed,
                missing_keys_total = missing_keys.len(),
                missing_keys = ?missing_keys.iter().take(10).collect::<Vec<_>>(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态检查完成"
            );
        }
        Err(err) if err.is_rate_limited() => {
            // 整批被风控时再发 N 个单房间请求只会把冷却越拉越长。
            // 平台级短时冷却：这一拍所有房间统一按 retry_after 重排，
            // 下一批也至少等到冷却结束。
            let wait = err.retry_after().unwrap_or(30).max(5);
            let until = Instant::now() + Duration::from_secs(wait);
            *not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(until);
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                retry_after = wait,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态被限流，整平台冷却"
            );
            for room in rooms {
                send_batch_outcome(&tx, &completed, room.id, Outcome::RetryAt(until));
            }
        }
        Err(err) if err.is_auth_expired() => {
            // 登录态失效不是风控：批量接口不能再用当前 Cookie，但单房匿名
            // 接口通常还能查。先降级让这一拍的状态继续更新，账号维护循环
            // 会复验/轮换 Cookie，恢复后批量自动重新生效。
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态登录态失效，降级单房间检查"
            );
            fallback_single_checks(&app, &db, &broker, &recorder, &rooms, &tx, &completed).await;
        }
        Err(err) if err.is_risk_blocked() => {
            // 明确的风控拦截：逐房降级只会把 N 个请求变成新的风控证据，
            // 整平台暂停 2 分钟，等接口恢复再发下一批。
            let wait = 120u64;
            let until = Instant::now() + Duration::from_secs(wait);
            *not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(until);
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                retry_after = wait,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态被风控，整平台暂停检查"
            );
            for room in rooms {
                send_batch_outcome(&tx, &completed, room.id, Outcome::RetryAt(until));
            }
        }
        Err(err) if err.is_proxy_blocked() => {
            // 代理阻断：整平台暂停本轮，绝不降级为几百路单房请求。
            let revision = crate::proxy::manager().wait_revision(platform, Purpose::Follow);
            batch_pause.set(Some(revision));
            let (code, wait) = proxy_scope_pause(&err).unwrap_or(("proxy_blocked", 30));
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform,
                code,
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态被代理阻断，暂停本轮检查"
            );
            send_proxy_pause_outcomes(&tx, &completed, &rooms, wait, revision);
        }
        Err(err) => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态失败，全量降级单房间检查"
            );
            fallback_single_checks(&app, &db, &broker, &recorder, &rooms, &tx, &completed).await;
        }
    }
}

/// 批量失败后把这一拍的房间全部降级为单房检查。
///
/// 登录态失效与普通网络错误都走这里；缺失房间的单查也复用同样的并发方式，
/// 避免一个慢接口串行拖住整批结果。
async fn fallback_single_checks(
    app: &AppHandle,
    db: &Arc<Db>,
    broker: &Arc<StreamBroker>,
    recorder: &Arc<Recorder>,
    rooms: &[omnirec_ipc::RoomRecord],
    tx: &mpsc::UnboundedSender<(String, Outcome)>,
    completed: &Mutex<HashSet<String>>,
) {
    for chunk in rooms.chunks(6) {
        futures_util::future::join_all(chunk.iter().map(|room| async move {
            let outcome = run_check(app, db, broker, recorder, room).await;
            send_batch_outcome(tx, completed, room.id.clone(), outcome);
        }))
        .await;
    }
}

/// 虎牙关注列表命中查找：优先按 `platform_uid`，手动房尚缺 UID 时按 `room_key` 匹配数字房号或别名。
fn match_huya_follow_status<'a>(
    room: &omnirec_ipc::RoomRecord,
    by_uid: &'a HashMap<String, omnirec_ipc::LiveStatus>,
    by_room_id: &'a HashMap<String, omnirec_ipc::LiveStatus>,
    by_short_id: &'a HashMap<String, omnirec_ipc::LiveStatus>,
) -> Option<&'a omnirec_ipc::LiveStatus> {
    let key = room.room_key.trim();
    if let Some(uid) = room
        .platform_uid
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
    {
        if let Some(status) = by_uid.get(uid) {
            // 旧 UID 指向另一间时，优先使用本轮明确属于当前数字房号的结果。
            if !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_digit())
                && status.room_id.as_deref().map(str::trim) != Some(key)
            {
                if let Some(exact) = by_room_id.get(key) {
                    return Some(exact);
                }
            }
            return Some(status);
        }
    }
    let key = key.to_ascii_lowercase();
    if !key.is_empty() {
        if let Some(status) = by_room_id.get(&key) {
            return Some(status);
        }
        if let Some(status) = by_short_id.get(&key) {
            return Some(status);
        }
    }
    None
}

/// 斗鱼/虎牙手动房命中关注列表时自动晋升 `batch_follow = true`（虎牙同步补齐 `platform_uid`）。
fn maybe_promote_follow_room(
    db: &Db,
    platform: &str,
    room: &omnirec_ipc::RoomRecord,
    status: &omnirec_ipc::LiveStatus,
) {
    match platform {
        "douyu" if !room.batch_follow => match db.mark_platform_batch_room(&room.id, "douyu", None)
        {
            Ok(()) => tracing::info!(
                target: "omnirec_lib::monitor",
                platform = "douyu",
                room_id = %room.id,
                room_key = %room.room_key,
                "斗鱼手动房命中关注列表，自动加入批量状态"
            ),
            Err(err) => tracing::warn!(
                target: "omnirec_lib::monitor",
                platform = "douyu",
                room_id = %room.id,
                error = %err,
                "斗鱼房间补齐批量标记失败"
            ),
        },
        "huya" if !is_huya_required_batch_room(room) => {
            let uid = status.uid.trim();
            if !uid.is_empty() {
                match db.mark_platform_batch_room(&room.id, "huya", Some(uid)) {
                    Ok(()) => {
                        if !room.batch_follow {
                            tracing::info!(
                                target: "omnirec_lib::monitor",
                                platform = "huya",
                                room_id = %room.id,
                                room_key = %room.room_key,
                                uid,
                                "虎牙手动房命中关注列表，自动加入批量状态"
                            );
                        }
                    }
                    Err(err) => tracing::warn!(
                        target: "omnirec_lib::monitor",
                        platform = "huya",
                        room_id = %room.id,
                        error = %err,
                        "虎牙房间补齐批量标记失败"
                    ),
                }
            }
        }
        _ => {}
    }
}

/// 手动房到达自己的错峰单房拍点时，尝试用对应平台的内存关注快照零请求晋升。
///
/// 快照过期或平台数据不匹配时返回 `None`（调用方回退常规单房检查）；
/// 命中时立即把房间写库晋升为 `batch_follow = true` 并返回命中项的 `RoomInfo`。
fn try_match_follow_snapshot(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    snapshot: &Option<FollowSnapshot>,
    base_secs: i64,
    now: Instant,
) -> Option<RoomInfo> {
    let snapshot = snapshot.as_ref()?;
    if !snapshot_is_fresh(snapshot.fetched_at, now, base_secs) {
        return None;
    }
    match (&snapshot.data, room.platform.as_str()) {
        (
            FollowSnapshotData::Douyin {
                by_web_rid,
                by_uid,
                by_internal,
            },
            "douyin",
        ) => {
            let live = match_douyin_live_follow(room, by_web_rid, by_uid, by_internal)?;
            let current = db.get_room(&room.id).ok().flatten();
            let target = current.as_ref().unwrap_or(room);
            if douyin_live_needs_batch_mark(target, live) {
                match db.mark_douyin_batch_room(
                    &target.id,
                    Some(&live.uid),
                    Some(&live.internal_room_id),
                ) {
                    Ok(()) => {
                        if !target.batch_follow {
                            tracing::info!(
                                target: "omnirec_lib::monitor",
                                room_id = %target.id,
                                room_key = %target.room_key,
                                uid = %live.uid,
                                "抖音手动房命中关注快照，自动加入批量状态"
                            );
                        }
                    }
                    Err(err) => tracing::warn!(
                        target: "omnirec_lib::monitor",
                        room_id = %target.id,
                        error = %err,
                        "抖音房间补齐批量标记失败"
                    ),
                }
            }
            Some(crate::platform::douyin_follow::live_follow_to_room_info(
                live,
                Some(target),
                None,
                None,
            ))
        }
        (FollowSnapshotData::FollowList { by_uid, .. }, "douyu") => {
            let status = by_uid.get(room.room_key.trim())?;
            let current = db.get_room(&room.id).ok().flatten();
            let target = current.as_ref().unwrap_or(room);
            maybe_promote_follow_room(db, "douyu", target, status);
            Some(batch_room_info(status, target, "douyu"))
        }
        (
            FollowSnapshotData::FollowList {
                by_uid,
                by_room_id,
                by_short_id,
            },
            "huya",
        ) => {
            let status = match_huya_follow_status(room, by_uid, by_room_id, by_short_id)?;
            let current = db.get_room(&room.id).ok().flatten();
            let target = current.as_ref().unwrap_or(room);
            maybe_promote_follow_room(db, "huya", target, status);
            Some(batch_room_info(status, target, "huya"))
        }
        _ => None,
    }
}

/// 这一拍在批量里命中了：清掉连续缺项计数。
fn clear_batch_missing(streaks: &Mutex<HashMap<String, u32>>, room_id: &str) {
    streaks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(room_id);
}

/// 连续缺项到阈值且仍标记为关注导入时，应该退回单房检查。
fn should_clear_batch_follow(platform: &str, misses: u32, batch_follow: bool) -> bool {
    matches!(platform, "huya" | "douyu") && misses >= FOLLOW_MISS_DEGRADE_AFTER && batch_follow
}

/// 记一次批量缺项；虎牙/斗鱼连续缺 3 拍后清掉 `batch_follow`，下一拍改走单房。
///
/// 不能一开始就清：关注列表可能因为服务端缓存/隐私设置短暂缺项，
/// 三次是「确实不在关注列表」和「临时抖动」之间的折中。
fn note_batch_missing(
    db: &Db,
    platform: &str,
    room: &omnirec_ipc::RoomRecord,
    streaks: &Mutex<HashMap<String, u32>>,
) -> u32 {
    let misses = {
        let mut guard = streaks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(room.id.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    if should_clear_batch_follow(platform, misses, room.batch_follow) {
        match db.clear_batch_follow(&room.id) {
            Ok(()) => {
                tracing::warn!(
                    target: "omnirec_lib::monitor",
                    platform,
                    room_id = %room.id,
                    room_key = %room.room_key,
                    misses,
                    "关注房连续缺项，改为单房间检查"
                );
                clear_batch_missing(streaks, &room.id);
            }
            Err(err) => tracing::warn!(
                target: "omnirec_lib::monitor",
                platform,
                room_id = %room.id,
                error = %err,
                "关注房缺项降级写库失败"
            ),
        }
    }
    misses
}

/// 抖音离线关注房两遍批量选择：决定本拍哪些未命中房需要单房抽查。
///
/// 第一遍：
/// - 非抖音、非关注批量、上一轮在播或正在录制：直接加入返回集合立即单房确认，
///   不消耗离线配额，也不写入 `streaks`；
/// - 其余离线关注房先清理 `streaks` 里已删除/暂停/在播/降级等无关旧条目，
///   再按确定性哈希错峰初始化并递增缺失计数。
///
/// 第二遍：把所有到期（`count >= DOUYIN_OFFLINE_PROBE_EVERY`）的候选按
/// `(count DESC, id ASC)` 排序，取前 `max_probes` 个加入返回集合并把计数归零；
/// 未获配额的到期房保留递增后的计数，下一拍自然最高优先，不会浪费单拍配额。
fn select_douyin_offline_probes<F>(
    missed_rooms: &[omnirec_ipc::RoomRecord],
    is_recording: F,
    streaks: &Mutex<HashMap<String, u32>>,
    max_probes: usize,
) -> HashSet<String>
where
    F: Fn(&str) -> bool,
{
    let mut to_probe: HashSet<String> = HashSet::new();
    let mut offline_ids: HashSet<&str> = HashSet::new();
    let mut candidates: Vec<&omnirec_ipc::RoomRecord> = Vec::new();
    for room in missed_rooms {
        if room.platform != "douyin" || !room.batch_follow || room.is_live || is_recording(&room.id)
        {
            to_probe.insert(room.id.clone());
        } else {
            offline_ids.insert(room.id.as_str());
            candidates.push(room);
        }
    }
    let mut guard = streaks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // 清理所有已删除、暂停、在播、手动或已取关降级的旧条目，彻底杜绝旧计数污染。
    guard.retain(|id, _| offline_ids.contains(id.as_str()));
    let mut due: Vec<(u32, String)> = Vec::new();
    for room in candidates {
        let initial = (hash64(&room.id, 1) % u64::from(DOUYIN_OFFLINE_PROBE_EVERY)) as u32;
        let misses = guard.entry(room.id.clone()).or_insert(initial);
        *misses = misses.saturating_add(1);
        if *misses >= DOUYIN_OFFLINE_PROBE_EVERY {
            due.push((*misses, room.id.clone()));
        }
    }
    due.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    for (_, id) in due.into_iter().take(max_probes) {
        if let Some(value) = guard.get_mut(&id) {
            *value = 0;
        }
        to_probe.insert(id);
    }
    to_probe
}

/// 抖音批量没返回、且上一轮已经离线的关注房：合成一条离线状态。
///
/// 不调用单房接口是这里的关键——关注页不返回就是离线或已取关，
/// 用户要的是「按配置间隔知道状态」，不是每 30 秒再打两个请求确认离线。
/// started_at 必须清空，否则 apply_room_info 会沿用上一场的时间。
fn offline_room_info(room: &omnirec_ipc::RoomRecord) -> crate::platform::RoomInfo {
    let mut extra = serde_json::json!({
        // 仅在已有内部 room_id 时回填；不要用 web_rid 冒充内部 room_id。
        "roomId": room.internal_room_id,
        "liveStatus": 0,
        "videoLoop": false,
    });
    crate::scene::mark_title_from_response(&mut extra, false);
    crate::scene::mark_started_at_from_response(&mut extra, false);
    crate::platform::RoomInfo {
        host_name: room.host_name.clone(),
        room_name: room.title.clone(),
        avatar_url: room.avatar_url.clone(),
        cover_url: room.cover_url.clone(),
        area_name: room.area_name.clone(),
        is_live: false,
        started_at: None,
        online: None,
        stable_id: Some(room.room_key.clone()),
        extra,
    }
}

/// 把批量状态映射成监控统一使用的房间信息。
///
/// 批量状态里的 live_time 是 Unix 秒；优先用平台真实开播时间，缺失时才沿用
/// 本地上一轮的值。这样快速下播重开能识别成新一场，不会沿用旧开播时间。
fn batch_room_info(
    status: &omnirec_ipc::LiveStatus,
    room: &omnirec_ipc::RoomRecord,
    platform: &str,
) -> crate::platform::RoomInfo {
    let text = |value: &str, fallback: &str| {
        if value.trim().is_empty() {
            fallback.to_string()
        } else {
            value.to_string()
        }
    };
    let title_from_response = !status.title.trim().is_empty();
    let (started_at, start_from_response) = match status.started_at {
        Some(value) => (Some(value), true),
        None => (if room.is_live { room.started_at } else { None }, false),
    };
    let mut extra = serde_json::json!({
        "roomId": status.room_id,
        "shortId": status.short_id,
        "liveStatus": if status.is_live { 1 } else { 0 },
        "videoLoop": status.video_loop,
    });
    // B 站和虎牙有账号 UID；斗鱼的 status.uid 就是房间号，写进 extra
    // 会被 platform_uid_of 当成账号 UID 落库，污染「斗鱼没有 UID」的约束。
    if platform == "bilibili" || platform == "huya" {
        extra["uid"] = serde_json::Value::String(status.uid.clone());
    }
    crate::scene::mark_title_from_response(&mut extra, title_from_response);
    crate::scene::mark_started_at_from_response(&mut extra, start_from_response);
    crate::platform::RoomInfo {
        host_name: text(&status.uname, &room.host_name),
        room_name: text(&status.title, &room.title),
        avatar_url: status
            .avatar_url
            .clone()
            .or_else(|| room.avatar_url.clone()),
        cover_url: status.cover_url.clone().or_else(|| room.cover_url.clone()),
        area_name: status.area_name.clone().or_else(|| room.area_name.clone()),
        is_live: status.is_live,
        started_at,
        online: status.online,
        stable_id: status
            .room_id
            .clone()
            .or_else(|| Some(room.room_key.clone())),
        extra,
    }
}

/// 本次房态结果的来源：决定是否参与首次标题核对以及用于对账的请求发起时刻。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObservationSource {
    /// 正常定时监控的单房请求（含关注批量失败/缺失后的单房回退）。
    Scheduled,
    /// 正常定时监控的批量/复核结果，携带本轮实际请求发起时刻，不依赖响应完成时间。
    ScheduledBatch(Instant),
    /// 由已登记房间发起的批量检查同时绑定请求发起时的房间代次。
    FollowBatch(Instant, u64),
    /// 用户手动刷新，不消耗定时核对次数。
    ManualRefresh,
    /// 新增、恢复、命令查询等主动入口，不消耗定时核对次数。
    Command,
    /// 复用关注列表/内存缓存快照，可能早于开录，不参与核对。
    Snapshot,
}

/// 可下发给录制器的一次有效观测轮次：真实请求发起时刻 + 是否正常定时监控。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ObservationRound {
    started: Instant,
    scheduled: bool,
}

impl ObservationSource {
    fn review_round(self, info: &RoomInfo) -> Option<ObservationRound> {
        match self {
            Self::Scheduled => {
                crate::broker::room_observation_start(info).map(|started| ObservationRound {
                    started,
                    scheduled: true,
                })
            }
            Self::ScheduledBatch(started) | Self::FollowBatch(started, _) => {
                Some(ObservationRound {
                    started,
                    scheduled: true,
                })
            }
            Self::ManualRefresh | Self::Command => {
                crate::broker::room_observation_start(info).map(|started| ObservationRound {
                    started,
                    scheduled: false,
                })
            }
            // 复用快照可能是旧请求/缓存数据，即使内容看起来新鲜也不能计次或触发清理。
            Self::Snapshot => None,
        }
    }
}

/// 单房间检查入口（监控内部）：正常定时轮次，允许首次标题核对计次。
///
/// 这里故意没有信号量：平台的请求节流交给 broker（同房间 1.5 秒闸门、
/// 平台失败退避）和房间自己的排期，不再用固定并发池把几百个房间串成队列。
async fn run_check(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
) -> Outcome {
    check_room_with_source(
        app,
        db,
        broker,
        recorder,
        room,
        ObservationSource::Scheduled,
    )
    .await
}

/// 平台报离线时到底停不停录（R2）。
///
/// 两次成功检查都离线只是「平台这么说」，分片仍在写说明源还活着；
/// 只有当确认离线且文件确实不再增长时才收尾。
pub(crate) fn should_stop_for_offline(
    confirmed: bool,
    growth: crate::recorder::FileGrowth,
) -> bool {
    confirmed && growth == crate::recorder::FileGrowth::Stopped
}

/// 按设计 286 第 2 节归一关键词：中英文逗号拆词、去首尾空白、忽略大小写并去重。
pub(crate) fn normalized_keywords(value: Option<&str>) -> Vec<String> {
    let mut words: Vec<String> = value
        .unwrap_or_default()
        .split([',', '，'])
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.sort_unstable();
    words.dedup();
    words
}

/// 先看排除词，再判断是否至少命中一个包含词。与设置保存和首次标题核对共用拆词规则。
pub(crate) fn title_mismatch(room: &omnirec_ipc::RoomRecord, name: &str) -> Option<&'static str> {
    let title = name.to_lowercase();
    let matches = |words: &[String]| words.iter().any(|word| title.contains(word));
    if matches(&normalized_keywords(room.title_exclude.as_deref())) {
        return Some("excluded");
    }
    let include = normalized_keywords(room.title_include.as_deref());
    (!include.is_empty() && !matches(&include)).then_some("notIncluded")
}

pub(crate) fn auto_record_allowed(room: &omnirec_ipc::RoomRecord, room_name: &str) -> bool {
    title_mismatch(room, room_name).is_none()
}

/// 这一路录制实际在往哪个目录写（R5）。
///
/// 正常都是录像文件所在目录；只有取不到父目录这种异常路径才退回当前媒体根。
fn target_dir(file: &std::path::Path, fallback: &std::path::Path) -> std::path::PathBuf {
    file.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| fallback.to_path_buf())
}

/// 统一取房间信息：绑定通知归属房间，监控始终走跳过缓存的新鲜结果。
async fn fetch_room_info_fresh(
    broker: &StreamBroker,
    room: &omnirec_ipc::RoomRecord,
) -> Result<Arc<RoomInfo>, PlatformError> {
    let reference = room_ref(room);
    crate::proxy::notice::with_rooms(vec![room.id.clone()], broker.room_info_fresh(&reference))
        .await
}

/// 检测一个房间，并把结果归类成排期需要的四种情况。
/// 命令/恢复/新增触发的主动查询按非定时轮次传递，不消耗首次标题核对次数。
pub(crate) async fn check_room(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
) -> Outcome {
    check_room_with_source(app, db, broker, recorder, room, ObservationSource::Command).await
}

async fn check_room_with_source(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    source: ObservationSource,
) -> Outcome {
    let epoch = room_epoch(&room.id);
    match fetch_room_info_fresh(broker, room).await {
        Ok(info) => {
            check_room_info(app, db, broker, recorder, room, info, (Some(epoch), source)).await
        }
        Err(PlatformError::NotLive) => {
            // 平台明确返回「未开播」：统一走离线状态推进，确保 is_live 归零并触发自动停录确认。
            let info = Arc::new(offline_room_info(room));
            check_room_info(app, db, broker, recorder, room, info, (Some(epoch), source)).await
        }
        Err(err) => check_room_error(app, db, recorder, room, err, Some(epoch)).await,
    }
}

/// 单房间检查，额外返回平台确认的实时开播状态（成功/明确离线为 Some，请求失败为 None）。
async fn check_room_with_live(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
) -> (Outcome, Option<bool>) {
    let epoch = room_epoch(&room.id);
    match fetch_room_info_fresh(broker, room).await {
        Ok(info) => {
            let is_live = info.is_live;
            let outcome = check_room_info(
                app,
                db,
                broker,
                recorder,
                room,
                info,
                (Some(epoch), ObservationSource::Scheduled),
            )
            .await;
            (outcome, Some(is_live))
        }
        Err(PlatformError::NotLive) => {
            let info = Arc::new(offline_room_info(room));
            let outcome = check_room_info(
                app,
                db,
                broker,
                recorder,
                room,
                info,
                (Some(epoch), ObservationSource::Scheduled),
            )
            .await;
            (outcome, Some(false))
        }
        Err(err) => (
            check_room_error(app, db, recorder, room, err, Some(epoch)).await,
            None,
        ),
    }
}

/// 拿到平台信息后要做的「动作」，和写库分开。
///
/// 批量检查时先落库、推事件，再把动作扔到独立任务；单房间检查仍同步等待。
#[derive(Clone)]
enum RoomAction {
    Start(Box<omnirec_ipc::RoomRecord>, u64, u64),
    Stop(u64, String),
}

/// 单房间检查：先应用状态，再同步执行开录/停录。
async fn check_room_info(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    info: Arc<crate::platform::RoomInfo>,
    context: (Option<u64>, ObservationSource),
) -> Outcome {
    let (outcome, action) = apply_room_info(app, db, broker, recorder, room, info, context).await;
    if let Some(action) = action {
        run_room_action(app, broker, recorder, room, action).await;
    }
    outcome
}

/// 批量检查专用：应用状态后立刻返回，开录/停录在后台独立执行。
///
/// 一个批次可能有几百个房间，如果每个都在循环里等 ffmpeg 拉起，
/// 后面的房间要等前面几十路开录完才轮到，状态数据就失真了。
async fn check_room_info_deferred(
    app: &AppHandle,
    db: &Db,
    broker: &Arc<StreamBroker>,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    info: Arc<crate::platform::RoomInfo>,
    source: ObservationSource,
) -> Outcome {
    let (outcome, action) =
        apply_room_info(app, db, broker, recorder, room, info, (None, source)).await;
    if let Some(action) = action {
        let app = app.clone();
        let broker = broker.clone();
        let recorder = recorder.clone();
        let room = room.clone();
        tokio::spawn(async move {
            run_room_action(&app, &broker, &recorder, &room, action).await;
        });
    }
    outcome
}

/// 这次成功检查是否需要整行写库。
///
/// 除了标题/主播/封面/开播状态这些用户可见字段，平台 UID 变化也要写：
/// 缺 UID 的房间进不了 B 站批量状态接口，如果只在 `touch_room_throttled`
/// 里更新在线人数，UID 永远补不上。
fn needs_room_write(room: &omnirec_ipc::RoomRecord, info: &RoomInfo) -> bool {
    // 资料接口失败产生的占位名不得覆盖历史昵称，也不该把它当成结构性变化反复写库。
    let placeholder_host = crate::db::is_placeholder_host(info)
        && !room.host_name.trim().is_empty()
        && room.host_name != info.host_name;
    info.is_live != room.is_live
        || (!info.room_name.is_empty() && info.room_name != room.title)
        || (!info.host_name.is_empty() && info.host_name != room.host_name && !placeholder_host)
        || (info.avatar_url.is_some() && info.avatar_url != room.avatar_url)
        || (info.cover_url.is_some() && info.cover_url != room.cover_url)
        || (info.area_name.is_some() && info.area_name != room.area_name)
        // 在播响应缺开播时间时保留本场已有证据，不算结构性变化。
        || (info.started_at != room.started_at && !(info.is_live && info.started_at.is_none() && room.is_live))
        || crate::db::platform_uid_of(info)
            .is_some_and(|uid| room.platform_uid.as_deref() != Some(uid.as_str()))
        || crate::db::internal_room_id_of(info)
            .is_some_and(|id| room.internal_room_id.as_deref() != Some(id.as_str()))
}

fn batch_snapshot_current(db: &Db, room: &omnirec_ipc::RoomRecord, sent: u64) -> bool {
    sent == room_epoch(&room.id) && room_snapshot_is_current(db, room, None, sent)
}

/// 批量/单查从快照到真正落库之间用户可能已经移除、删除重加或改动规则/暂停：
/// 软删行、旧代次结果、批量旧时间戳快照一律拒绝，不写状态也不触发开录/停录。
fn room_snapshot_is_current(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    expected_epoch: Option<u64>,
    epoch: u64,
) -> bool {
    if let Some(expected) = expected_epoch {
        return expected == epoch && matches!(db.room_removed(&room.id), Ok(false));
    }
    // 批量请求在发起时取得房间快照。updated_at 只有秒级精度，同一秒的设置变化也要拦住。
    let Ok(Some(current)) = db.get_room(&room.id) else {
        return false;
    };
    current.removed_at.is_none()
        && current.updated_at == room.updated_at
        && current.platform == room.platform
        && current.room_key == room.room_key
        && current.monitor_paused == room.monitor_paused
        && current.auto_record == room.auto_record
        && current.title_include == room.title_include
        && current.title_exclude == room.title_exclude
        && current.record_qn == room.record_qn
        && current.record_line == room.record_line
        && current.internal_room_id == room.internal_room_id
        && current.batch_follow == room.batch_follow
        && current.platform_uid == room.platform_uid
}

fn commit_room_info_write(
    db: &Db,
    room_id: &str,
    info: &RoomInfo,
    promote_douyin_batch: bool,
) -> Result<(), crate::error::AppError> {
    if promote_douyin_batch {
        db.update_room_info_and_mark_douyin_batch(room_id, info)
    } else {
        db.update_room_info(room_id, info)
    }
}

/// 供录制复核/标题补查共用：先核对房间代次、身份与在播证据再写库并读回最新行。
/// 写入失败返回 Err，调用方保留待核实状态；身份/代次不符或已移除返回 Ok(None)。
pub(crate) fn commit_refreshed_observation(
    room: &omnirec_ipc::RoomRecord,
    info: &RoomInfo,
    db: &Db,
    epoch: u64,
) -> Result<Option<omnirec_ipc::RoomRecord>, crate::error::AppError> {
    if db.room_removed(&room.id)? || room_epoch(&room.id) != epoch {
        return Ok(None);
    }
    if !evidence::matches_room(room, info) {
        return Ok(None);
    }
    if needs_room_write(room, info) {
        db.update_room_info(&room.id, info)?;
    } else {
        let _ = db.touch_room_throttled(&room.id, info.online, ROOM_TOUCH_INTERVAL)?;
    }
    Ok(db
        .get_room(&room.id)?
        .filter(|current| current.removed_at.is_none()))
}

fn auto_start_eligible(
    room: &omnirec_ipc::RoomRecord,
    effective_title: &str,
    rolling_wait_ms: Option<i64>,
) -> bool {
    room.auto_record
        && !room.monitor_paused
        && rolling_wait_ms.is_none()
        && auto_record_allowed(room, effective_title)
}

/// 监控自动开录判定：只接收已确认本场的可信标题；缺标题且关键词生效时
/// 每个房间场次最多安排一次补查，分清未查/在途/结束：在途不得当查空抢先开录，
/// 仅排除词且补查已结束（含明确单查空/普通失败）才允许按缺失标题尝试开录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoStartPlan {
    Idle,
    Start,
    FetchTitleThenStart,
    WaitTitle,
    WakeTracked,
    CancelTracked,
}

fn plan_auto_start(
    room: &omnirec_ipc::RoomRecord,
    trusted_title: Option<&str>,
    rolling_wait_ms: Option<i64>,
    safety_ok: bool,
    physical_ok: bool,
    tracked: bool,
    title_refetch_claimed: bool,
) -> AutoStartPlan {
    let keywords_active = crate::recorder::scene_keywords_active(room);
    let title_missing = keywords_active && trusted_title.is_none();
    let missing_allowed = title_missing && crate::recorder::title_allows_missing(room);
    let in_flight = title_missing && evidence::title_refetch_in_flight(&room.id);
    let effective_title = trusted_title.unwrap_or("");
    let eligible_now = (!title_missing || missing_allowed)
        && auto_start_eligible(room, effective_title, rolling_wait_ms);
    let user_ok = room.auto_record && !room.monitor_paused && rolling_wait_ms.is_none();
    if tracked {
        let intent_ok = safety_ok && (eligible_now || (user_ok && title_missing));
        if !intent_ok {
            AutoStartPlan::CancelTracked
        } else if physical_ok {
            AutoStartPlan::WakeTracked
        } else {
            AutoStartPlan::Idle
        }
    } else if title_missing {
        if !safety_ok || !user_ok || !physical_ok {
            AutoStartPlan::Idle
        } else if missing_allowed {
            AutoStartPlan::Start
        } else if title_refetch_claimed || in_flight {
            AutoStartPlan::WaitTitle
        } else {
            AutoStartPlan::FetchTitleThenStart
        }
    } else if safety_ok && eligible_now && physical_ok {
        AutoStartPlan::Start
    } else {
        AutoStartPlan::Idle
    }
}

/// 监控页可见的标题/可信状态快照：用于判断一次成功房态应用后是否需要补发单房事件。
/// 只包含用户可见字段与场次代次，同文字已确认、同场重复观测不会伪造成变化。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TitleVisibility {
    scene_generation: u64,
    live: bool,
    title: String,
    title_missing: bool,
    title_state: Option<String>,
}

impl TitleVisibility {
    pub(crate) fn capture(recorder: &Recorder, room: &omnirec_ipc::RoomRecord) -> Self {
        let view = recorder.view_for_room(room.clone());
        Self {
            scene_generation: evidence::scene_generation(&room.id),
            live: view.room.is_live,
            title: view.room.title,
            title_missing: view.title_missing,
            title_state: view.title_state,
        }
    }

    /// 标题补查可能直接命中排除词，之后不会有开录事件替它刷新界面。
    pub(crate) fn notify_if_changed(
        &self,
        app: &AppHandle,
        recorder: &Recorder,
        room: &omnirec_ipc::RoomRecord,
        force: bool,
    ) {
        if force || *self != Self::capture(recorder, room) {
            recorder.broadcast_room(app, &room.id);
        }
    }
}

/// 已经拿到平台房间信息后的统一收尾：写库、判断是否需要开录/停录。
///
/// 单房间轮询和 B 站批量状态都走这里，避免两条路径对「在播/离线」的判断分叉。
async fn apply_room_info(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    info: Arc<crate::platform::RoomInfo>,
    (expected_epoch, source): (Option<u64>, ObservationSource),
) -> (Outcome, Option<RoomAction>) {
    let review_round = source.review_round(&info);
    let commit = recorder.room_commit(&room.id).await;
    let epoch = room_epoch(&room.id);
    let douyin_hit =
        room.platform == "douyin" && matches!(source, ObservationSource::FollowBatch(..));
    if matches!(source, ObservationSource::FollowBatch(_, sent) if sent != epoch)
        || !room_snapshot_is_current(db, room, expected_epoch, epoch)
    {
        return (Outcome::Ok, None);
    }
    // 核实平台、规范房间与稳定标识；身份不符的迟到/串房回包不写库也不进证据。
    if !evidence::matches_room(room, &info) {
        tracing::debug!(room_id = %room.id, "房态回包房间身份不符，忽略本轮状态");
        return (Outcome::Ok, None);
    }
    // 用户可见的标题/可信状态基线：只有这一行发生变化时才补广播。
    let title_before = TitleVisibility::capture(recorder, room);
    // 已有 Active 的旧场基准先写入证据，避免恢复后首次新观测被当作基准。
    recorder.seed_scene_evidence(&room.id);
    // 共享离线证据：迟到旧回包丢弃，同一判定 ID 的重复消费者不重复计数/开停录。
    let verdict = evidence::observe_capture(room, &info, recorder.capturing_media(&room.id));
    match verdict {
        evidence::Verdict::Stale => {
            tracing::debug!(room_id = %room.id, "收到过期房态回包或更早场次回包，忽略");
            return (Outcome::Ok, None);
        }
        evidence::Verdict::OfflineDuplicate => {
            recorder.freeze_scene_start_for_offline(&room.id);
            return (Outcome::Ok, None);
        }
        evidence::Verdict::DuplicateLive => {
            // 同一次有效响应被另一消费者先消费：不重复写证据，但下方仍要完成
            // 本轮的落库、场次判断与自动开录调度（已消费观测 != 已尝试开录）。
        }
        _ => {}
    }
    if !info.is_live {
        // 有更新离线信号先冻结自动开录，复核后再决定；不能一边报离线一边补开新场。
        recorder.freeze_scene_start_for_offline(&room.id);
    }
    let mut action = None;
    // 只有结构性字段变化才整行写库（G2）：在线人数按 10 秒节流，
    // 但每次有效房态都会推进成功时间，失败尝试不会覆盖它。
    let structural = needs_room_write(room, &info)
        || (douyin_hit
            && info.extra["uid"]
                .as_str()
                .is_some_and(|uid| !uid.is_empty() && Some(uid) != room.platform_uid.as_deref()));
    let mut force_broadcast = false;
    if structural {
        if info.is_live != room.is_live {
            tracing::info!(
                room = %room.host_name,
                room_id = %room.id,
                live = info.is_live,
                started_at = info.started_at,
                "房间开播状态变化"
            );
        }
        if let Err(err) = commit_room_info_write(db, &room.id, &info, douyin_hit) {
            // 关键写入失败：不拿旧快照继续判断开录/停录。明确单房查空也随写入失败
            // 撤销标题门禁完成标记，避免未落库的观测被后续当成已结束。
            if info.is_live
                && crate::scene::usable_title(&info).is_none()
                && crate::scene::explicit_empty_title(&info)
            {
                evidence::block_title_refetch_for_generation(
                    &room.id,
                    evidence::scene_generation(&room.id),
                );
            }
            tracing::warn!(%err, room_id = %room.id, "更新房间信息失败");
            return (Outcome::Ok, None);
        }
        force_broadcast = true;
    } else {
        match db.touch_room_throttled(&room.id, info.online, ROOM_TOUCH_INTERVAL) {
            Ok(touched) => {
                // 只在库中人数真的变化时广播；节流命中、人数缺失或同值不刷前端。
                if touched.online_changed {
                    force_broadcast = true;
                }
            }
            Err(err) => {
                tracing::warn!(%err, "节流更新房间信息失败，本轮不参与开录与首次标题核对");
                return (Outcome::Ok, None);
            }
        }
    }
    // 这一拍查通了且落库成功：之前那条检测错误已经过时，清掉并合并进本轮广播，
    // 否则监控页会一直挂着「房间不存在」之类的旧提示（F1）。
    if recorder.clear_detect_error(&room.id) {
        force_broadcast = true;
    }

    // 状态落库后重新读取房间行：读取失败/已移除时不能拿旧快照启动或停录。
    let current = match db.get_room(&room.id) {
        Ok(Some(current)) if current.removed_at.is_none() => current,
        Ok(_) => return (Outcome::Ok, None),
        Err(err) => {
            tracing::warn!(%err, room_id = %room.id, "回读房间失败，跳过本轮开停录");
            return (Outcome::Ok, None);
        }
    };
    // 首次核对、等待标题和本轮房态在同一房间锁内完成。只推送最终状态，
    // 避免先显示过时的提示，也不遗漏同名标题从暂缺到已确认的变化。
    let notify = |force| title_before.notify_if_changed(app, recorder, &current, force);
    match verdict {
        evidence::Verdict::Live | evidence::Verdict::DuplicateLive => {
            if room_epoch(&room.id) != epoch || recorder.room_removed(&room.id) {
                return (Outcome::Ok, None);
            }
            // 待核实新场：旧录像仍有效增长/采集时只挂起；旧任务已停或不存在时
            // 才推进场次代次、清旧场抑制并交给统一调度立即尝试开录。
            if evidence::has_pending_scene(&room.id) {
                match recorder.confirm_pending_scene(broker, &current, &info) {
                    crate::recorder::SceneConfirmOutcome::Confirmed(scene) => {
                        tracing::debug!(
                            generation = scene.generation,
                            "已确认新场，检查自动开录条件"
                        );
                        recorder.wake_scene_start(app, &room.id);
                        notify(force_broadcast);
                        return (Outcome::Ok, None);
                    }
                    crate::recorder::SceneConfirmOutcome::Deferred => {
                        tracing::debug!(
                            room_id = %room.id,
                            "新场信号待核实：旧录像仍有效录制，暂不切换或重置次数"
                        );
                        notify(force_broadcast);
                        return (Outcome::Ok, None);
                    }
                    crate::recorder::SceneConfirmOutcome::NotPending => {}
                }
            }
            // 上一拍确认过离线、这一拍又报在播：是新一场，解掉上一场的
            // 结束静默与手动停录抑制。没有开播时间的平台全靠这个信号（H7）。
            if recorder.new_session_after_offline(&room.id) {
                tracing::info!(room = %current.host_name, "离线后又报在播，按新一场处理");
            }
            let start_source = crate::scene::reliable_source_for(&current.platform, &info);
            let reliable_start = crate::scene::reliable_info_start(&current.platform, &info);
            // 共享证据已确认本轮在播有效；只有已确认同场/新场基准才更新滚动场次。
            recorder.confirm_rolling_scene(
                &room.id,
                &current.platform,
                reliable_start,
                start_source,
            );
            // 已确认同场/有效观测且状态已落库：把本轮真实请求发起时刻与来源交给首次标题核对。
            if let Some(round) = review_round {
                recorder.review_live_title(None, &current, &info, round.started, round.scheduled);
            }
            // 已确认新场阶段的同房观测只更新最新信息/可信标题，不重置标题补查或 5 秒补试。
            let tracked = recorder.note_scene_live_observation(&room.id, &info);
            // 只消费共享证据里属于本场的可信标题；回填/占位/旧库标题不作为依据。
            let trusted_title = evidence::committed_title(&room.id);
            if tracked {
                if let Some(title) = trusted_title.as_deref() {
                    recorder.note_scene_title(&room.id, title);
                }
            }
            let keywords_active = crate::recorder::scene_keywords_active(&current);
            if trusted_title.is_some()
                || !keywords_active
                || crate::recorder::title_allows_missing(&current)
            {
                recorder.clear_scene_title_waiting(None, &room.id);
            }
            let rolling_wait_ms = recorder.auto_start_rolling_remaining_ms(&room.id);
            let safety_ok = !recorder.auto_suppressed(&room.id)
                && !recorder.auto_blocked(&room.id, reliable_start)
                && !recorder.in_failure_cooldown(&room.id)
                && !recorder.in_start_cooldown(&room.id);
            let physical_ok = !recorder.is_recording(&room.id) && !recorder.is_finalizing(&room.id);
            let plan = plan_auto_start(
                &current,
                trusted_title.as_deref(),
                rolling_wait_ms,
                safety_ok,
                physical_ok,
                tracked,
                evidence::title_refetch_claimed(&room.id),
            );
            if tracked {
                // 新场阶段所有自动入口都走同一调度与标题门禁；不再直接开第二条。
                match plan {
                    AutoStartPlan::CancelTracked => {
                        let previous = recorder.last_error(&room.id);
                        recorder.cancel_scene_start(&room.id);
                        if previous != recorder.last_error(&room.id) {
                            force_broadcast = true;
                        }
                    }
                    AutoStartPlan::WakeTracked => {
                        recorder.reactivate_scene_start(app, &room.id);
                    }
                    _ => {}
                }
                notify(force_broadcast);
                return (Outcome::Ok, None);
            }
            match plan {
                AutoStartPlan::Start | AutoStartPlan::FetchTitleThenStart => {
                    action = Some(RoomAction::Start(
                        Box::new(current.clone()),
                        epoch,
                        evidence::scene_generation(&room.id),
                    ));
                }
                AutoStartPlan::WaitTitle => {
                    recorder.report_scene_title_waiting(None, &current);
                }
                _ => {}
            }
            notify(force_broadcast);
        }
        evidence::Verdict::OfflineReady(token) => {
            notify(force_broadcast);
            drop(commit);
            // 两次独立有效离线后复核录像是否仍在增长：增长则丢弃本轮证据并保留手停，
            // 增长未知（读目录/元数据/统计任务失败）暂缓，不能当成停止增长。
            let observed = recorder.active(&room.id);
            let growth = if observed.is_some() {
                recorder.flowing_async(&room.id).await
            } else {
                crate::recorder::FileGrowth::Stopped
            };
            if !should_stop_for_offline(true, growth) {
                if growth == crate::recorder::FileGrowth::Growing {
                    evidence::discard_offline(&room.id, token);
                    tracing::warn!(
                        room = %current.host_name,
                        "平台报离线，但录像仍在增长，丢弃本轮离线证据"
                    );
                } else {
                    tracing::debug!(room_id = %room.id, "录像增长未知，暂缓下播确认");
                }
                return (Outcome::Ok, None);
            }
            // 异步复核期间可能出现新在播/移除：提交前复查身份与令牌，副作用只结算一次。
            if db.room_removed(&room.id).unwrap_or(true)
                || room_epoch(&room.id) != epoch
                || observed.as_ref().map(|r| &r.session_id)
                    != recorder.active(&room.id).as_ref().map(|r| &r.session_id)
                || !recorder.commit_offline_end(&room.id, token)
            {
                return (Outcome::Ok, None);
            }
            if let Some(recording) = observed {
                action = Some(RoomAction::Stop(epoch, recording.session_id));
            }
        }
        _ => notify(force_broadcast),
    }
    (Outcome::Ok, action)
}

/// 执行开录/停录。批量路径在独立任务里跑，单房间路径原地等。
async fn run_room_action(
    app: &AppHandle,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    action: RoomAction,
) {
    match action {
        RoomAction::Start(fresh_room, epoch, scene) => {
            // 排队期间房间被移除/删除重加：旧任务不得接管新房间。
            if room_epoch(&room.id) != epoch || recorder.room_removed(&room.id) {
                return;
            }
            if recorder.scene_start_tracked(&room.id) {
                // 新场阶段已登记统一待开录请求：交给同一调度处理，避免第二套开录循环。
                recorder.wake_scene_start(app, &room.id);
                return;
            }
            let media_root = recorder.media_root();
            let disk_root = media_root.clone();
            let (can_start, message, missing) = tokio::task::spawn_blocking(move || {
                let can_start = disk::can_start(&disk_root);
                if can_start {
                    (true, String::new(), false)
                } else {
                    (
                        false,
                        disk::start_blocked_message(&disk_root),
                        disk::status(&disk_root) == disk::DiskStatus::Missing,
                    )
                }
            })
            .await
            .unwrap_or((false, "磁盘空间不足".to_string(), false));
            if room_epoch(&room.id) != epoch
                || evidence::scene_generation(&room.id) != scene
                || evidence::has_pending_scene(&room.id)
                || evidence::has_pending_offline(&room.id)
                || recorder.is_recording(&room.id)
                || recorder.scene_start_tracked(&room.id)
            {
                return;
            }
            if !can_start {
                // 磁盘不够时以前是「静默不录」，用户只看到一直没开始。
                // 现在把原因写进房间行内错误（同一个原因不重复刷）。
                if recorder.last_error(&room.id).as_deref() != Some(message.as_str()) {
                    // 掉盘和真的没空间是两回事，日志前缀分开写。
                    let reason = if missing {
                        "录制目录不可用，暂不自动开录"
                    } else {
                        "空间不足，暂不自动开录"
                    };
                    tracing::warn!(
                        room_id = %room.id,
                        room = %room.host_name,
                        reason,
                        detail = %message,
                        "自动开录已跳过"
                    );
                    recorder.set_error(&room.id, message);
                    recorder.broadcast_room(app, &room.id);
                }
                return;
            }
            if let Err(err) = recorder.start_checked(app, broker, &fresh_room).await {
                // 用户刚手动停录或关闭自动录制：是正常操作，不该写房间行错误或弹 WARN（F-63.2）。
                if crate::recorder::auto_start_stopped(&err) {
                    tracing::debug!(
                        room = %fresh_room.host_name,
                        room_id = %fresh_room.id,
                        %err,
                        "自动开录已按用户操作取消"
                    );
                    return;
                }
                // 自动开录可能每个检测周期失败一次：只在原因变化时告警 + 推送，
                // 否则间隔 10 秒就是每 10 秒一条 WARN（C7）。
                let message = err.localized_message();
                let changed =
                    recorder.last_error(&fresh_room.id).as_deref() != Some(message.as_str());
                if changed {
                    tracing::warn!(room = %fresh_room.host_name, %err, "自动开录失败");
                    recorder.set_error(&fresh_room.id, message);
                    recorder.broadcast_room(app, &fresh_room.id);
                } else {
                    tracing::debug!(room = %fresh_room.host_name, %err, "自动开录仍失败");
                }
            }
        }
        RoomAction::Stop(epoch, session) => {
            // 离线事件属于当时的采集。新的在播消息及待开录请求应继续处理。
            if room_epoch(&room.id) == epoch
                && !recorder.room_removed(&room.id)
                && recorder.stop_observed_session(&room.id, &session, "stream_ended")
            {
                recorder.broadcast_room(app, &room.id);
            }
        }
    }
}

/// 供手动刷新复用同一套房态应用与副作用（含证据去重、增长复核、开停录门槛）。
pub(crate) async fn apply_refreshed_room(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    info: Arc<crate::platform::RoomInfo>,
    expected_epoch: Option<u64>,
) -> Outcome {
    check_room_info(
        app,
        db,
        broker,
        recorder,
        room,
        info,
        (expected_epoch, ObservationSource::ManualRefresh),
    )
    .await
}

/// 平台请求失败：只更新提示与排期分类，不猜测开播状态，不覆盖上次成功时间。
async fn check_room_error(
    app: &AppHandle,
    db: &Db,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    err: PlatformError,
    expected_epoch: Option<u64>,
) -> Outcome {
    match db.room_removed(&room.id) {
        Ok(false) if expected_epoch.is_none_or(|epoch| room_epoch(&room.id) == epoch) => {}
        _ => return Outcome::Ok,
    }
    let _ = db.touch_room(&room.id);
    // 未开播是正常状态，不算失败，也不该退避。
    if matches!(err, PlatformError::NotLive) {
        return Outcome::Ok;
    }
    // 代理配置错误/双路不可用：不按房间失败计数，不触发开录，错峰暂缓等待恢复唤醒。
    let paused = proxy_scope_pause(&err);
    // broker 冷却期内这次请求根本没出门，按它给的秒数重排即可。
    if paused.is_none() {
        if let Some(secs) = err.retry_after() {
            return Outcome::Retry(secs as i64);
        }
    }
    let hint = match &err {
        PlatformError::RoomNotFound(_) => crate::i18n::text(
            "房间不存在或已注销",
            "The room does not exist or has been deactivated",
        )
        .to_string(),
        other => crate::i18n::translate(&other.to_string()),
    };
    // 同一句失败只告警、只推一次事件：坏房间会被退避到几分钟一次，
    // 但两次失败之间间隔可能很久，期间不该反复让前端全量重拉（F1）。
    if recorder.note_detect_error(&room.id, &hint) {
        tracing::warn!(room = %room.host_name, %hint, "刷新房间失败");
        recorder.broadcast_room(app, &room.id);
    } else {
        tracing::debug!(room = %room.host_name, %hint, "刷新房间仍失败");
    }
    if let Some((_code, wait)) = paused {
        return Outcome::Paused(
            proxy_pause_until(wait, &room.id, Instant::now()),
            Purpose::Room,
            crate::proxy::manager().wait_revision(&room.platform, Purpose::Room),
        );
    }
    if err.is_proxy_blocked() {
        // 受限目标/暂态阻断：短退避错峰，不升级成整平台补查。
        return Outcome::Retry(5 + spread(&room.id, 30));
    }
    if err.is_throttle() {
        Outcome::Throttled
    } else {
        Outcome::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_room() -> omnirec_ipc::RoomRecord {
        omnirec_ipc::RoomRecord {
            id: "room-1".into(),
            platform: "bilibili".into(),
            room_key: "old-key".into(),
            canonical_url: "https://live.bilibili.com/old-key".into(),
            title: "旧标题".into(),
            host_name: "旧主播".into(),
            avatar_url: None,
            cover_url: Some("https://old/cover.jpg".into()),
            area_name: Some("旧分区".into()),
            is_live: true,
            started_at: Some(100),
            online: Some(1),
            auto_record: true,
            monitor_paused: false,
            record_qn: 0,
            view_qn: 0,
            record_line: None,
            last_checked_at: None,
            last_session_id: None,
            last_session_started_at: Some(0),
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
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
            platform_uid: Some("42".into()),
            batch_follow: false,
            internal_room_id: None,
        }
    }

    #[test]
    fn batchable_requires_bilibili_and_a_real_uid() {
        let mut room = batch_room();
        assert!(is_batchable(&room));

        room.platform_uid = None;
        assert!(!is_batchable(&room), "缺 UID 的房间必须走单房间接口");

        room.platform_uid = Some("   ".into());
        assert!(!is_batchable(&room), "空白 UID 不能塞进批量");

        room.platform_uid = Some("42".into());
        room.platform = "douyu".into();
        room.room_key = "9999".into();
        assert!(!is_batchable(&room), "斗鱼不能复用 B 站的 UID 批量");
        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未启用斗鱼关注列表批量时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false),
            None,
            "手动斗鱼房即使已登录也走独立错峰单房排期，不受关注批量冷却连坐"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未登录时不能进斗鱼批量"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false),
            Some("douyu"),
            "登录后关注导入的斗鱼房按房间号进批量"
        );
    }

    #[test]
    fn douyin_batch_only_covers_imported_follow_rooms() {
        let mut room = batch_room();
        room.platform = "douyin".into();
        room.platform_uid = None;
        room.room_key = "938611933111".into();
        room.internal_room_id = None;
        room.batch_follow = false;

        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未登录且未启用统一在播流时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, false, true, false),
            None,
            "手动抖音房即使已登录也始终走独立错峰单房排期，靠关注快照自动晋升"
        );

        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未登录/未启用在播流时不能进抖音批量"
        );
        assert_eq!(
            batchable_platform(&room, false, true, false),
            Some("douyin"),
            "无需 internal_room_id 即可进统一在播流批量"
        );
        room.internal_room_id = Some("7708331906513767187".into());
        assert_eq!(
            batchable_platform(&room, false, true, false),
            Some("douyin")
        );

        room.room_key = "   ".into();
        assert_eq!(
            batchable_platform(&room, false, true, false),
            None,
            "空 room_key 不能进批量"
        );
        assert!(douyin_batch_ready(true));
        assert!(!douyin_batch_ready(false));
    }

    #[test]
    fn huya_batch_requires_login_and_uid_for_batch_follow_rooms() {
        let mut room = batch_room();
        room.platform = "huya".into();
        room.room_key = "660000".into();
        room.platform_uid = Some("1346609715".into());
        room.batch_follow = true;

        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未启用虎牙关注列表批量时必须单房检查"
        );
        assert_eq!(
            batchable_platform(&room, false, false, true),
            Some("huya"),
            "启用后关注导入房按 lUid 进批量"
        );
        room.batch_follow = false;
        assert_eq!(
            batchable_platform(&room, false, false, true),
            None,
            "手动虎牙房即使已登录且带 UID 也走独立错峰单房排期，不受关注批量冷却连坐"
        );
        room.platform_uid = None;
        assert_eq!(
            batchable_platform(&room, false, false, true),
            None,
            "无 platform_uid 的手动虎牙房不满足批量身份，走独立单房排期"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, true),
            None,
            "batch_follow 但尚缺 platform_uid 的虎牙房也不能进批量"
        );
        room.platform_uid = Some("   ".into());
        assert_eq!(
            batchable_platform(&room, false, false, true),
            None,
            "空白 platform_uid 不能进虎牙批量"
        );
        room.room_key = "   ".into();
        room.platform_uid = Some("1346609715".into());
        assert_eq!(
            batchable_platform(&room, false, false, true),
            Some("huya"),
            "虎牙批量按 platform_uid 判定，不依赖 room_key"
        );
    }

    #[test]
    fn manual_probe_backoff_and_reset_on_new_room_or_relogin() {
        assert_eq!(manual_probe_backoff(0), secs(300));
        assert_eq!(manual_probe_backoff(1), secs(300));
        assert_eq!(manual_probe_backoff(2), secs(900));
        assert_eq!(manual_probe_backoff(3), secs(1800));
        assert_eq!(manual_probe_backoff(4), secs(1800));

        let mut state = ManualProbeState::default();
        sync_manual_probe_state(&mut state, true, &["r1", "r2"]);
        assert_eq!(
            state.fingerprint,
            manual_probe_fingerprint(true, &["r1", "r2"])
        );
        assert_eq!(state.misses, 0);
        assert!(state.next_at.is_none());

        // 已有退避状态时，成员顺序变化不应刷新指纹；新增手动房立即清零。
        let next_at = Instant::now() + secs(1800);
        state.misses = 3;
        state.next_at = Some(next_at);
        sync_manual_probe_state(&mut state, true, &["r2", "r1"]);
        assert_eq!(state.misses, 3, "同一手动房集合不应重置探测退避");
        assert_eq!(state.next_at, Some(next_at));
        sync_manual_probe_state(&mut state, true, &["r1", "r2", "r3"]);
        assert_eq!(state.misses, 0, "新增手动房后指纹变化必须清零 misses");
        assert!(state.next_at.is_none(), "新增手动房后下一拍立即新鲜探测");

        // 未登录清空；重新登录（即使同一房间集合）指纹变化也必须清零。
        state.misses = 2;
        state.next_at = Some(Instant::now() + secs(900));
        sync_manual_probe_state(&mut state, false, &["r1", "r2", "r3"]);
        assert_eq!(state.misses, 0);
        assert!(state.next_at.is_none());
        state.misses = 3;
        state.next_at = Some(Instant::now() + secs(1800));
        sync_manual_probe_state(&mut state, true, &["r1", "r2", "r3"]);
        assert_eq!(state.misses, 0, "重新登录后必须清零旧退避");
        assert!(state.next_at.is_none(), "重新登录后下一拍立即新鲜探测");

        // 触发条件矩阵：未登录、手动房不足 2 个、已有必做工作、未到 next_at 均不探测。
        let now = Instant::now();
        assert!(!should_run_manual_probe(false, false, 2, None, now));
        assert!(!should_run_manual_probe(true, false, 0, None, now));
        assert!(!should_run_manual_probe(true, false, 1, None, now));
        assert!(!should_run_manual_probe(true, true, 2, None, now));
        assert!(!should_run_manual_probe(
            true,
            false,
            2,
            Some(now + secs(1)),
            now
        ));
        assert!(should_run_manual_probe(true, false, 2, None, now));
        assert!(should_run_manual_probe(true, false, 2, Some(now), now));
        assert!(should_run_manual_probe(true, false, 5, Some(now), now));

        // 纯探测批 0 命中按 5m → 15m → 30m 推后；任一命中立即重置。
        let probe = Mutex::new(ManualProbeState::default());
        for expected in [300u64, 900, 1800, 1800] {
            let before = Instant::now();
            update_manual_probe_after_batch(&probe, true, 2, 0);
            let state = probe.lock().unwrap();
            let wait = state
                .next_at
                .expect("0 命中必须设置下次探测时间")
                .saturating_duration_since(before);
            assert!(
                wait >= secs(expected) && wait <= secs(expected + 2),
                "期望退避约 {expected}s，实际 {wait:?}"
            );
        }
        assert_eq!(probe.lock().unwrap().misses, 4);
        update_manual_probe_after_batch(&probe, true, 2, 1);
        let state = probe.lock().unwrap();
        assert_eq!(state.misses, 0);
        assert!(state.next_at.is_none());
        drop(state);
        // 常规批 0 命中不惩罚探测退避。
        let regular = Mutex::new(ManualProbeState {
            misses: 2,
            next_at: Some(Instant::now() + secs(900)),
            fingerprint: 1,
        });
        update_manual_probe_after_batch(&regular, false, 2, 0);
        assert_eq!(regular.lock().unwrap().misses, 2);

        // 纯探测批遇到登录态失效/网络错误：设置约 5 分钟冷却且不递增 misses。
        let error_state = Mutex::new(ManualProbeState {
            misses: 2,
            next_at: None,
            fingerprint: 7,
        });
        let before = Instant::now();
        defer_manual_probe_on_error(&error_state, true);
        let state = error_state.lock().unwrap();
        assert_eq!(state.misses, 2, "错误冷却不得递增 misses");
        let wait = state
            .next_at
            .expect("纯探测错误后必须设置重试冷却")
            .saturating_duration_since(before);
        assert!(
            wait >= secs(300) && wait <= secs(302),
            "错误冷却应约 300s，实际 {wait:?}"
        );
        drop(state);
        // 非纯探测批无副作用。
        let untouched = Mutex::new(ManualProbeState {
            misses: 1,
            next_at: None,
            fingerprint: 9,
        });
        defer_manual_probe_on_error(&untouched, false);
        let state = untouched.lock().unwrap();
        assert_eq!(state.misses, 1);
        assert!(state.next_at.is_none());
    }

    #[test]
    fn match_huya_follow_status_prefers_uid_then_room_id_then_short_id() {
        let mut room = batch_room();
        room.platform = "huya".into();
        room.room_key = "660000".into();
        room.platform_uid = Some("1346609715".into());

        let status_uid = omnirec_ipc::LiveStatus {
            uid: "1346609715".into(),
            room_id: Some("660000".into()),
            short_id: Some("lpl".into()),
            uname: "虎牙主播".into(),
            title: "直播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        let by_uid = HashMap::from([("1346609715".to_string(), status_uid.clone())]);
        let by_room = HashMap::from([("660000".to_string(), status_uid.clone())]);
        let by_short = HashMap::from([("lpl".to_string(), status_uid.clone())]);

        assert_eq!(
            match_huya_follow_status(&room, &by_uid, &HashMap::new(), &HashMap::new())
                .unwrap()
                .uid,
            "1346609715"
        );
        let mut changed = status_uid.clone();
        changed.uid = "303".into();
        changed.room_id = Some("770000".into());
        room.room_key = "770000".into();
        let changed_room = HashMap::from([("770000".into(), changed)]);
        assert_eq!(
            match_huya_follow_status(&room, &by_uid, &changed_room, &by_short)
                .unwrap()
                .uid,
            "303",
            "旧 UID 命中其他房间时仍能找到本房的新 UID"
        );
        room.room_key = "660000".into();
        room.platform_uid = None;
        assert_eq!(
            match_huya_follow_status(&room, &HashMap::new(), &by_room, &HashMap::new())
                .unwrap()
                .uid,
            "1346609715",
            "手动添加的虎牙房缺 platform_uid 时按数字 room_key 命中"
        );
        room.room_key = "LPL".into();
        assert_eq!(
            match_huya_follow_status(&room, &HashMap::new(), &HashMap::new(), &by_short)
                .unwrap()
                .uid,
            "1346609715",
            "别名手动房大小写不敏感命中 short_id"
        );
    }

    #[test]
    fn huya_uid_change_is_committed_with_first_live_status_after_validation() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id, platform, room_key, canonical_url, platform_uid, batch_follow,
             auto_record, is_live, host_name, title, created_at, updated_at)
             VALUES ('hy-290', 'huya', '660000', 'https://www.huya.com/660000', '101', 1,
             1, 0, '主播', '上一场', 1, 1)",
        )
        .unwrap();
        let room = db.get_room("hy-290").unwrap().unwrap();
        let sent = room_epoch(&room.id);
        let status = omnirec_ipc::LiveStatus {
            uid: "303".into(),
            room_id: Some("660000".into()),
            short_id: None,
            uname: "主播".into(),
            title: "今天决赛".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        let by_id = HashMap::from([("660000".into(), status)]);
        let hit = match_huya_follow_status(&room, &HashMap::new(), &by_id, &HashMap::new())
            .cloned()
            .unwrap();
        // 即使另一个入口尝试晋升，正式房间的 UID 和时间戳也不能提前改变。
        maybe_promote_follow_room(&db, "huya", &room, &hit);
        assert!(batch_snapshot_current(&db, &room, sent));
        let info = batch_room_info(&hit, &room, "huya");
        assert!(evidence::matches_room(&room, &info));
        assert!(needs_room_write(&room, &info));
        assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
        commit_room_info_write(&db, &room.id, &info, false).unwrap();
        let fresh = db.get_room(&room.id).unwrap().unwrap();
        assert!(fresh.batch_follow && fresh.is_live);
        assert_eq!(fresh.platform_uid.as_deref(), Some("303"));
        assert_eq!(fresh.internal_room_id.as_deref(), Some("660000"));
        let title = evidence::committed_title(&room.id);
        assert_eq!(
            plan_auto_start(&fresh, title.as_deref(), None, true, true, false, false),
            AutoStartPlan::Start
        );
        evidence::forget(&room.id);
    }

    #[test]
    fn huya_old_batch_cannot_overwrite_a_same_second_edit_or_restored_room() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id, platform, room_key, canonical_url, platform_uid, batch_follow, created_at, updated_at)
             VALUES ('hy-290-stale', 'huya', '770000', 'https://www.huya.com/770000', '101', 1, 1, 1)",
        ).unwrap();
        let id = "hy-290-stale";
        let sent = room_epoch(id);
        for change in [
            "platform_uid='202'",
            "title_exclude='重播'",
            "monitor_paused=1",
            "batch_follow=0",
        ] {
            let snapshot = db.get_room(id).unwrap().unwrap();
            assert!(batch_snapshot_current(&db, &snapshot, sent));
            db.exec_batch_for_test(&format!("UPDATE room SET {change} WHERE id='hy-290-stale'"))
                .unwrap();
            assert!(!batch_snapshot_current(&db, &snapshot, sent));
        }
        let latest = db.get_room(id).unwrap().unwrap();
        bump_room_epoch(id);
        assert!(!batch_snapshot_current(&db, &latest, sent));
        evidence::forget(id);
    }

    #[test]
    fn maybe_promote_follow_room_upgrades_douyu_and_huya_manual_rooms() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, batch_follow, created_at, updated_at)
             VALUES
               ('dyu-1', 'douyu', '9999', 'https://www.douyu.com/9999', '斗鱼主播', '标题', 0, 0, 0),
               ('hy-1', 'huya', '660000', 'https://www.huya.com/660000', '虎牙主播', '标题', 0, 0, 0)",
        )
        .unwrap();

        let douyu_room = db.get_room("dyu-1").unwrap().unwrap();
        let douyu_status = omnirec_ipc::LiveStatus {
            uid: "9999".into(),
            room_id: Some("9999".into()),
            short_id: None,
            uname: "斗鱼主播".into(),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        maybe_promote_follow_room(&db, "douyu", &douyu_room, &douyu_status);
        let promoted_douyu = db.get_room("dyu-1").unwrap().unwrap();
        assert!(
            promoted_douyu.batch_follow,
            "斗鱼手动房应自动晋升 batch_follow"
        );
        assert_eq!(
            promoted_douyu.platform_uid, None,
            "斗鱼晋升不得写入 platform_uid"
        );

        let huya_room = db.get_room("hy-1").unwrap().unwrap();
        let huya_status = omnirec_ipc::LiveStatus {
            uid: "1346609715".into(),
            room_id: Some("660000".into()),
            short_id: Some("lpl".into()),
            uname: "虎牙主播".into(),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        maybe_promote_follow_room(&db, "huya", &huya_room, &huya_status);
        let promoted_huya = db.get_room("hy-1").unwrap().unwrap();
        assert!(
            promoted_huya.batch_follow,
            "虎牙手动房应自动晋升 batch_follow"
        );
        assert_eq!(
            promoted_huya.platform_uid.as_deref(),
            Some("1346609715"),
            "虎牙晋升必须同步补齐 platform_uid"
        );
    }

    #[test]
    fn try_match_follow_snapshot_promotes_manual_rooms_and_respects_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, batch_follow, created_at, updated_at)
             VALUES
               ('dy-m', 'douyin', '938611933111', 'https://live.douyin.com/938611933111', '抖音主播', '标题', 0, 0, 0),
               ('dyu-m', 'douyu', '9999', 'https://www.douyu.com/9999', '斗鱼主播', '标题', 0, 0, 0),
               ('hy-m', 'huya', '660000', 'https://www.huya.com/660000', '虎牙主播', '标题', 0, 0, 0)",
        )
        .unwrap();
        let make_status = |uid: &str, room_id: &str| omnirec_ipc::LiveStatus {
            uid: uid.into(),
            room_id: Some(room_id.into()),
            short_id: None,
            uname: format!("主播-{uid}"),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        let live = live_follow_for("U1", "938611933111", "ROOM-1");
        let douyu_status = make_status("9999", "9999");
        let huya_status = make_status("1346609715", "660000");
        let fetched_at = Instant::now();
        let douyin_snapshot = FollowSnapshot {
            fetched_at,
            data: FollowSnapshotData::Douyin {
                by_web_rid: HashMap::from([("938611933111".to_string(), live.clone())]),
                by_uid: HashMap::from([("U1".to_string(), live.clone())]),
                by_internal: HashMap::from([("ROOM-1".to_string(), live.clone())]),
            },
        };
        let douyu_snapshot = FollowSnapshot {
            fetched_at,
            data: FollowSnapshotData::FollowList {
                by_uid: HashMap::from([("9999".to_string(), douyu_status.clone())]),
                by_room_id: HashMap::new(),
                by_short_id: HashMap::new(),
            },
        };
        let huya_snapshot = FollowSnapshot {
            fetched_at,
            data: FollowSnapshotData::FollowList {
                by_uid: HashMap::from([("1346609715".to_string(), huya_status.clone())]),
                by_room_id: HashMap::from([("660000".to_string(), huya_status.clone())]),
                by_short_id: HashMap::from([("lpl".to_string(), huya_status.clone())]),
            },
        };
        let douyin_snapshot_reuse = douyin_snapshot.clone();
        let douyu_snapshot_reuse = douyu_snapshot.clone();
        let huya_snapshot_reuse = huya_snapshot.clone();

        assert!(snapshot_is_fresh(fetched_at, fetched_at + secs(35), 30));
        assert!(!snapshot_is_fresh(
            fetched_at,
            fetched_at + secs(35) + Duration::from_millis(1),
            30
        ));

        // 过期快照（超过 base + 5s）：全部返回 None 且绝不改 DB。
        let stale_now = fetched_at + secs(36);
        let dy_room = db.get_room("dy-m").unwrap().unwrap();
        let dyu_room = db.get_room("dyu-m").unwrap().unwrap();
        let hy_room = db.get_room("hy-m").unwrap().unwrap();
        assert!(try_match_follow_snapshot(
            &db,
            &dy_room,
            &Some(douyin_snapshot.clone()),
            30,
            stale_now
        )
        .is_none());
        assert!(try_match_follow_snapshot(
            &db,
            &dyu_room,
            &Some(douyu_snapshot.clone()),
            30,
            stale_now
        )
        .is_none());
        assert!(try_match_follow_snapshot(
            &db,
            &hy_room,
            &Some(huya_snapshot.clone()),
            30,
            stale_now
        )
        .is_none());
        assert!(try_match_follow_snapshot(&db, &dy_room, &None, 30, Instant::now()).is_none());
        for (id, platform_uid) in [("dy-m", None::<&str>), ("dyu-m", None), ("hy-m", None)] {
            let room = db.get_room(id).unwrap().unwrap();
            assert!(!room.batch_follow, "{id} 过期快照不得晋升");
            assert_eq!(room.platform_uid.as_deref(), platform_uid);
            assert_eq!(room.internal_room_id.as_deref(), None);
        }

        // 新鲜快照：手动房零请求命中并自动晋升。
        let fresh_now = Instant::now();
        let info = try_match_follow_snapshot(
            &db,
            &dy_room,
            &Some(FollowSnapshot {
                fetched_at: fresh_now,
                ..douyin_snapshot
            }),
            30,
            fresh_now,
        )
        .expect("抖音手动房应命中新鲜快照");
        assert!(info.is_live);
        let promoted_dy = db.get_room("dy-m").unwrap().unwrap();
        assert!(promoted_dy.batch_follow);
        assert_eq!(promoted_dy.platform_uid.as_deref(), Some("U1"));
        assert_eq!(
            promoted_dy.internal_room_id.as_deref(),
            Some("ROOM-1"),
            "抖音晋升需补齐 platform_uid 与 internal_room_id"
        );

        let info = try_match_follow_snapshot(
            &db,
            &dyu_room,
            &Some(FollowSnapshot {
                fetched_at: fresh_now,
                ..douyu_snapshot
            }),
            30,
            fresh_now,
        )
        .expect("斗鱼手动房应命中新鲜快照");
        assert!(info.is_live);
        let promoted_dyu = db.get_room("dyu-m").unwrap().unwrap();
        assert!(promoted_dyu.batch_follow);
        assert_eq!(
            promoted_dyu.platform_uid, None,
            "斗鱼晋升不得写入 platform_uid"
        );

        let info = try_match_follow_snapshot(
            &db,
            &hy_room,
            &Some(FollowSnapshot {
                fetched_at: fresh_now,
                ..huya_snapshot
            }),
            30,
            fresh_now,
        )
        .expect("虎牙手动房应命中新鲜快照");
        assert!(info.is_live);
        let promoted_hy = db.get_room("hy-m").unwrap().unwrap();
        assert!(promoted_hy.batch_follow);
        assert_eq!(
            promoted_hy.platform_uid.as_deref(),
            Some("1346609715"),
            "虎牙晋升必须补齐 platform_uid"
        );

        // 二次调用：仍传入陈旧的 batch_follow=false room，验证仍命中新鲜快照
        // 返回 RoomInfo，但不会重复写库晋升或破坏已晋升状态。
        let second_now = Instant::now();
        let info = try_match_follow_snapshot(
            &db,
            &dy_room,
            &Some(FollowSnapshot {
                fetched_at: second_now,
                ..douyin_snapshot_reuse
            }),
            30,
            second_now,
        )
        .expect("已晋升抖音房仍应返回快照命中的 RoomInfo");
        assert!(info.is_live);
        let again_dy = db.get_room("dy-m").unwrap().unwrap();
        assert!(again_dy.batch_follow);
        assert_eq!(again_dy.platform_uid.as_deref(), Some("U1"));
        assert_eq!(again_dy.internal_room_id.as_deref(), Some("ROOM-1"));

        let info = try_match_follow_snapshot(
            &db,
            &dyu_room,
            &Some(FollowSnapshot {
                fetched_at: second_now,
                ..douyu_snapshot_reuse
            }),
            30,
            second_now,
        )
        .expect("已晋升斗鱼房仍应返回快照命中的 RoomInfo");
        assert!(info.is_live);
        let again_dyu = db.get_room("dyu-m").unwrap().unwrap();
        assert!(again_dyu.batch_follow);
        assert_eq!(again_dyu.platform_uid, None);

        let info = try_match_follow_snapshot(
            &db,
            &hy_room,
            &Some(FollowSnapshot {
                fetched_at: second_now,
                ..huya_snapshot_reuse
            }),
            30,
            second_now,
        )
        .expect("已晋升虎牙房仍应返回快照命中的 RoomInfo");
        assert!(info.is_live);
        let again_hy = db.get_room("hy-m").unwrap().unwrap();
        assert!(again_hy.batch_follow);
        assert_eq!(again_hy.platform_uid.as_deref(), Some("1346609715"));
    }

    #[test]
    fn observation_source_distinguishes_scheduled_batch_refresh_command_and_snapshot() {
        let started = Instant::now();
        let mut info = RoomInfo {
            host_name: "主播".into(),
            room_name: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            stable_id: Some("1".into()),
            extra: serde_json::json!({ "roomId": 1 }),
        };
        // 没有 broker 真实发起时间（合成/缓存）不能把当前时刻当成请求发起时刻。
        assert_eq!(ObservationSource::Scheduled.review_round(&info), None);
        assert_eq!(ObservationSource::ManualRefresh.review_round(&info), None);
        assert_eq!(ObservationSource::Command.review_round(&info), None);
        assert_eq!(ObservationSource::Snapshot.review_round(&info), None);

        crate::broker::attach_observation_start_for_test(&mut info, started);
        let shared = info.clone();
        assert_eq!(
            ObservationSource::Scheduled.review_round(&info),
            Some(ObservationRound {
                started: ObservationSource::Scheduled
                    .review_round(&shared)
                    .unwrap()
                    .started,
                scheduled: true,
            })
        );
        for source in [ObservationSource::ManualRefresh, ObservationSource::Command] {
            let round = source.review_round(&info).expect("手动/命令可下发真实时间");
            assert_eq!(
                round.started,
                ObservationSource::Scheduled
                    .review_round(&info)
                    .unwrap()
                    .started
            );
            assert!(!round.scheduled, "只有正常定时监控计次");
        }
        // 复用关注快照即使内容/时间看似新鲜也不下发，避免旧结果触发清理。
        assert_eq!(ObservationSource::Snapshot.review_round(&info), None);

        let batch_started = started + Duration::from_millis(25);
        assert_eq!(
            ObservationSource::ScheduledBatch(batch_started).review_round(&info),
            Some(ObservationRound {
                started: batch_started,
                scheduled: true,
            })
        );
        // 同一轮批量内所有平台共享同一发起时刻，供录制器按轮去重。
        let batch_round = ObservationSource::ScheduledBatch(batch_started);
        assert_eq!(
            batch_round.review_round(&info).map(|r| r.started),
            batch_round.review_round(&shared).map(|r| r.started)
        );
    }

    #[test]
    fn huya_and_douyu_missing_degrade_only_after_three_misses() {
        for platform in ["huya", "douyu"] {
            assert!(!should_clear_batch_follow(platform, 1, true));
            assert!(!should_clear_batch_follow(platform, 2, true));
            assert!(should_clear_batch_follow(platform, 3, true));
            assert!(should_clear_batch_follow(platform, 4, true));
            assert!(!should_clear_batch_follow(platform, 3, false));
        }
        assert!(!should_clear_batch_follow("douyin", 3, true));
    }

    #[test]
    fn batch_miss_action_holds_unresolved_and_unread_ranges() {
        assert_eq!(
            batch_miss_action("bilibili", true, false, false, true),
            BatchMissAction::RetryAt,
            "冷却期间所有缺项都要等冷却结束"
        );
        assert_eq!(
            batch_miss_action("bilibili", false, false, true, true),
            BatchMissAction::Hold,
            "B 站失败或未请求 UID 不能按真实缺项降级"
        );
        assert_eq!(
            batch_miss_action("douyu", false, true, false, true),
            BatchMissAction::Hold,
            "斗鱼有未读页时未返回的关注房不能计取关/缺失"
        );
        assert_eq!(
            batch_miss_action("huya", false, true, false, true),
            BatchMissAction::Hold,
            "虎牙有未读页时未返回的关注房不能计取关/缺失"
        );
        assert_eq!(
            batch_miss_action("huya", false, true, false, false),
            BatchMissAction::SingleCheck,
            "仅顺带探测的手动房未命中沿用错峰单查"
        );
        assert_eq!(
            batch_miss_action("huya", false, false, false, true),
            BatchMissAction::SingleCheck,
            "完整覆盖下真实缺项才回退原单查规则"
        );
    }

    #[test]
    fn unresolved_scope_matches_failed_uids_and_huya_room_ids() {
        let mut huya = batch_room();
        huya.platform = "huya".into();
        huya.platform_uid = Some("uid-1".into());
        huya.room_key = "660000".into();
        let mut scope = BatchFetchResult::default();
        scope.unresolved_uids.insert("uid-1".into());
        assert!(room_is_unresolved(
            "huya",
            &huya,
            &scope.unresolved_uids,
            &scope.unresolved_room_ids
        ));

        let mut bili = batch_room();
        bili.platform = "bilibili".into();
        bili.platform_uid = Some("42".into());
        bili.room_key = "u2".into();
        let mut batch = BatchFetchResult {
            statuses: vec![],
            ..Default::default()
        };
        batch.mark_unresolved_status(&omnirec_ipc::LiveStatus {
            uid: "u2".into(),
            room_id: Some("770000".into()),
            short_id: Some("Alias".into()),
            uname: String::new(),
            title: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        });
        let mut huya2 = huya.clone();
        huya2.platform_uid = Some("u2".into());
        assert!(room_is_unresolved(
            "huya",
            &huya2,
            &batch.unresolved_uids,
            &batch.unresolved_room_ids
        ));
        let mut huya_alias = huya.clone();
        huya_alias.platform_uid = None;
        huya_alias.room_key = "ALIAS".into();
        assert!(room_is_unresolved(
            "huya",
            &huya_alias,
            &batch.unresolved_uids,
            &batch.unresolved_room_ids
        ));
        assert!(!room_is_unresolved(
            "bilibili",
            &bili,
            &batch.unresolved_uids,
            &batch.unresolved_room_ids
        ));
    }

    #[test]
    fn douyin_missing_keeps_only_known_offline_follow_rooms() {
        let mut room = batch_room();
        room.platform = "douyin".into();
        room.room_key = "7708331906513767187".into();
        room.batch_follow = true;
        room.is_live = false;

        // 上一轮在播：批量漏项不能直接判离线，必须立刻单房确认且不写入离线计数。
        let mut live = room.clone();
        live.is_live = true;
        let streaks = Mutex::new(HashMap::new());
        let selected = select_douyin_offline_probes(&[live.clone()], |_: &str| false, &streaks, 3);
        assert_eq!(selected, HashSet::from([live.id.clone()]));
        assert!(streaks.lock().unwrap().is_empty());

        // 正在录制时即使快照 is_live=false 也绝不跳过单房确认，且不写入离线计数。
        let selected = select_douyin_offline_probes(
            std::slice::from_ref(&room),
            |id: &str| id == room.id,
            &streaks,
            3,
        );
        assert!(selected.contains(&room.id));
        assert!(streaks.lock().unwrap().is_empty());

        // 非抖音或手动房同样立即进入抽查集合，不写离线计数。
        let mut other = room.clone();
        other.platform = "douyu".into();
        let selected = select_douyin_offline_probes(&[other.clone()], |_: &str| false, &streaks, 3);
        assert!(selected.contains(&other.id));
        let mut manual = room.clone();
        manual.batch_follow = false;
        let selected =
            select_douyin_offline_probes(&[manual.clone()], |_: &str| false, &streaks, 3);
        assert!(selected.contains(&manual.id));
        assert!(streaks.lock().unwrap().is_empty());

        // 离线关注房按哈希错峰计数，每 10 拍只抽查一次。
        let streaks = Mutex::new(HashMap::new());
        let mut probes = 0;
        for _ in 0..DOUYIN_OFFLINE_PROBE_EVERY {
            let selected = select_douyin_offline_probes(
                std::slice::from_ref(&room),
                |_: &str| false,
                &streaks,
                DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
            );
            if selected.contains(&room.id) {
                probes += 1;
            }
        }
        assert_eq!(probes, 1, "每 10 拍只抽查一次");
    }

    #[test]
    fn douyin_offline_probe_selection_cleans_stale_and_uses_full_budget() {
        // 旧条目（已删除/暂停/取关降级）高计数必须被清理，绝不能阻塞活跃房到阈值 10 的抽查。
        let mut active = batch_room();
        active.id = "active-room".into();
        active.platform = "douyin".into();
        active.room_key = "938611933111".into();
        active.batch_follow = true;
        active.is_live = false;
        let streaks = Mutex::new(HashMap::from([
            ("deleted-room".to_string(), 25u32),
            (active.id.clone(), DOUYIN_OFFLINE_PROBE_EVERY),
        ]));
        let selected = select_douyin_offline_probes(
            std::slice::from_ref(&active),
            |_: &str| false,
            &streaks,
            DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
        );
        assert_eq!(selected, HashSet::from([active.id.clone()]));
        {
            let guard = streaks.lock().unwrap();
            assert!(
                !guard.contains_key("deleted-room"),
                "已删除/暂停/降级的旧条目必须被清理"
            );
            assert_eq!(guard.get(&active.id).copied(), Some(0));
        }

        // [R0(9), R1(9), R2(9), R3(10)] 递增后为 [10,10,10,11]，
        // max_probes=3 时必须恰好抽查 3 个（含 R3），不能浪费单拍配额。
        let rooms: Vec<omnirec_ipc::RoomRecord> = (0..4)
            .map(|index| {
                let mut room = batch_room();
                room.id = format!("r{index}");
                room.platform = "douyin".into();
                room.room_key = format!("77083319065{:06}", index);
                room.batch_follow = true;
                room.is_live = false;
                room
            })
            .collect();
        let streaks = Mutex::new(HashMap::new());
        {
            let mut guard = streaks.lock().unwrap();
            for (index, room) in rooms.iter().enumerate() {
                let count = if index == 3 {
                    DOUYIN_OFFLINE_PROBE_EVERY
                } else {
                    DOUYIN_OFFLINE_PROBE_EVERY - 1
                };
                guard.insert(room.id.clone(), count);
            }
        }
        let selected = select_douyin_offline_probes(
            &rooms,
            |_: &str| false,
            &streaks,
            DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
        );
        assert_eq!(
            selected.len(),
            DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
            "应恰好用满 3 个抽查配额，不能有空转浪费"
        );
        assert!(selected.contains("r3"), "count 11 的 R3 必须优先命中");
        assert!(selected.contains("r0") && selected.contains("r1"));
        {
            let guard = streaks.lock().unwrap();
            assert_eq!(guard.get("r0").copied(), Some(0));
            assert_eq!(guard.get("r1").copied(), Some(0));
            assert_eq!(guard.get("r3").copied(), Some(0));
            assert_eq!(
                guard.get("r2").copied(),
                Some(DOUYIN_OFFLINE_PROBE_EVERY),
                "未获配额的到期房保留递增后的计数"
            );
        }
        let next = select_douyin_offline_probes(
            &rooms,
            |_: &str| false,
            &streaks,
            DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
        );
        assert_eq!(
            next,
            HashSet::from(["r2".to_string()]),
            "余下的到期房下一拍应最高优先被抽查"
        );
        {
            let guard = streaks.lock().unwrap();
            assert_eq!(guard.get("r2").copied(), Some(0));
            assert_eq!(guard.get("r0").copied(), Some(1));
        }
    }

    #[test]
    fn douyin_offline_probe_staggers_and_caps_per_tick() {
        let rooms: Vec<omnirec_ipc::RoomRecord> = (0..60)
            .map(|index| {
                let mut room = batch_room();
                room.id = format!("douyin-offline-{index}");
                room.platform = "douyin".into();
                room.room_key = format!("77083319065{:06}", index);
                room.batch_follow = true;
                room.is_live = false;
                room
            })
            .collect();
        let offsets: HashSet<u32> = rooms
            .iter()
            .map(|room| (hash64(&room.id, 1) % u64::from(DOUYIN_OFFLINE_PROBE_EVERY)) as u32)
            .collect();
        assert!(
            offsets.len() >= 5,
            "初始哈希偏移应把 60 个房间散在多个相位：{offsets:?}"
        );
        let streaks = Mutex::new(HashMap::new());
        let mut probed = HashSet::new();
        let mut max_per_tick = 0usize;
        let mut saw_capped_tick = false;

        for tick in 0..25 {
            let selected = select_douyin_offline_probes(
                &rooms,
                |_: &str| false,
                &streaks,
                DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
            );
            let tick_probes = selected.len();
            assert!(
                tick_probes <= DOUYIN_OFFLINE_PROBE_MAX_PER_TICK,
                "第 {tick} 拍单房抽查 {tick_probes} 个，超过单拍上限"
            );
            max_per_tick = max_per_tick.max(tick_probes);
            if tick_probes == DOUYIN_OFFLINE_PROBE_MAX_PER_TICK {
                saw_capped_tick = true;
            }
            for id in selected {
                probed.insert(id);
            }
        }
        assert_eq!(max_per_tick, DOUYIN_OFFLINE_PROBE_MAX_PER_TICK);
        assert!(saw_capped_tick, "应有拍点恰好用满单拍配额");
        assert_eq!(probed.len(), rooms.len(), "所有房间应在合理拍数内轮到抽查");

        // 在播/在录房间直接进入单房确认集合，不占用配额也不写入离线计数。
        let live = omnirec_ipc::RoomRecord {
            is_live: true,
            ..rooms[0].clone()
        };
        let immediate_streaks = Mutex::new(HashMap::new());
        let selected = select_douyin_offline_probes(
            std::slice::from_ref(&live),
            |_: &str| false,
            &immediate_streaks,
            0,
        );
        assert_eq!(selected, HashSet::from([live.id.clone()]));
        assert!(immediate_streaks.lock().unwrap().is_empty());
        let recording = rooms[0].clone();
        let selected = select_douyin_offline_probes(
            std::slice::from_ref(&recording),
            |id: &str| id == recording.id,
            &immediate_streaks,
            0,
        );
        assert_eq!(selected, HashSet::from([recording.id.clone()]));
        assert!(immediate_streaks.lock().unwrap().is_empty());
    }

    fn live_follow_for(
        uid: &str,
        web_rid: &str,
        internal: &str,
    ) -> crate::platform::douyin_follow::DouyinLiveFollow {
        crate::platform::douyin_follow::DouyinLiveFollow {
            uid: uid.into(),
            sec_uid: format!("sec-{uid}"),
            web_rid: web_rid.into(),
            internal_room_id: internal.into(),
            uname: format!("主播-{uid}"),
            title: "标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            online: None,
            started_at: None,
            started_at_source: None,
        }
    }

    #[test]
    fn douyin_batch_internal_id_change_accepts_first_round_and_starts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('dy-289-change', 'douyin', 'W-CHANGE', 'U0', 'OLD-ROOM', 'https://live.douyin.com/W-CHANGE', '主播', '旧标题', 0, 1, 0, 1, 0, 0)",
        )
        .unwrap();
        let snapshot = db.get_room("dy-289-change").unwrap().unwrap();
        let live = live_follow_for("U1", "W-CHANGE", "NEW-ROOM");
        let promote = douyin_live_needs_batch_mark(&snapshot, &live);
        assert!(promote, "内部 room_id 变化应触发本次身份一起写入");
        assert!(room_snapshot_is_current(
            &db,
            &snapshot,
            None,
            room_epoch(&snapshot.id)
        ));
        let info = crate::platform::douyin_follow::live_follow_to_room_info(
            &live,
            Some(&snapshot),
            None,
            None,
        );
        assert!(needs_room_write(&snapshot, &info) || promote);
        commit_room_info_write(&db, &snapshot.id, &info, promote).unwrap();

        let after = db.get_room(&snapshot.id).unwrap().unwrap();
        assert_eq!(after.id, snapshot.id, "首轮写入不得更换房间 ID");
        assert!(after.batch_follow);
        assert!(after.is_live);
        assert_eq!(after.platform_uid.as_deref(), Some("U1"));
        assert_eq!(after.internal_room_id.as_deref(), Some("NEW-ROOM"));

        evidence::forget(&snapshot.id);
        assert_eq!(
            evidence::observe(&snapshot, &info),
            evidence::Verdict::Live,
            "内部编号变化后旧快照仍应通过同房身份校验"
        );
        let trusted = evidence::committed_title(&snapshot.id);
        assert_eq!(
            plan_auto_start(&after, trusted.as_deref(), None, true, true, false, false),
            AutoStartPlan::Start,
            "首轮房态落库后应进入自动开录"
        );
        evidence::forget(&snapshot.id);
    }

    #[test]
    fn douyin_batch_unchanged_internal_id_keeps_identity_and_starts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('dy-289-same', 'douyin', 'W-SAME', 'U1', 'SAME-ROOM', 'https://live.douyin.com/W-SAME', '主播', '旧标题', 0, 1, 0, 1, 0, 0)",
        )
        .unwrap();
        let snapshot = db.get_room("dy-289-same").unwrap().unwrap();
        let live = live_follow_for("U1", "W-SAME", "SAME-ROOM");
        let promote = douyin_live_needs_batch_mark(&snapshot, &live);
        assert!(!promote, "关注身份与内部编号均未变化时无需补写批量标记");
        assert!(room_snapshot_is_current(
            &db,
            &snapshot,
            None,
            room_epoch(&snapshot.id)
        ));
        let info = crate::platform::douyin_follow::live_follow_to_room_info(
            &live,
            Some(&snapshot),
            None,
            None,
        );
        commit_room_info_write(&db, &snapshot.id, &info, promote).unwrap();

        let after = db.get_room(&snapshot.id).unwrap().unwrap();
        assert_eq!(after.id, snapshot.id);
        assert_eq!(after.internal_room_id.as_deref(), Some("SAME-ROOM"));
        assert!(after.is_live);
        evidence::forget(&snapshot.id);
        assert_eq!(evidence::observe(&snapshot, &info), evidence::Verdict::Live);
        let trusted = evidence::committed_title(&snapshot.id);
        assert_eq!(
            plan_auto_start(&after, trusted.as_deref(), None, true, true, false, false),
            AutoStartPlan::Start
        );
        evidence::forget(&snapshot.id);
    }

    #[test]
    fn douyin_pending_promotion_merge_keeps_room_id_and_accepts_first_round() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('dy-289-merge', 'douyin', 'W-MERGE', 'https://live.douyin.com/W-MERGE', '手动主播', '手动标题', 0, 1, 0, 0, 0, 0)",
        )
        .unwrap();
        let live = live_follow_for("U-MERGE", "W-MERGE", "ROOM-MERGE");
        let mut pending =
            crate::platform::douyin_follow::live_follow_to_douyin_follow(live.clone());
        pending.monitor = true;
        pending.auto_record = true;
        db.upsert_douyin_follow(&pending, true, true).unwrap();

        let (room_id, info) =
            crate::platform::douyin_follow::promote_live_in_db(&db, &live, &pending)
                .unwrap()
                .expect("应合并到已有手动房");
        assert_eq!(room_id, "dy-289-merge", "待首播合并不得改变原房间 ID");
        let promoted = db.get_room(&room_id).unwrap().unwrap();
        assert!(promoted.batch_follow);
        assert_eq!(promoted.platform_uid.as_deref(), Some("U-MERGE"));
        assert_eq!(promoted.internal_room_id.as_deref(), Some("ROOM-MERGE"));
        assert!(room_snapshot_is_current(
            &db,
            &promoted,
            None,
            room_epoch(&room_id)
        ));
        evidence::forget(&room_id);
        assert_eq!(evidence::observe(&promoted, &info), evidence::Verdict::Live);
        let trusted = evidence::committed_title(&room_id);
        assert_eq!(
            plan_auto_start(
                &promoted,
                trusted.as_deref(),
                None,
                true,
                true,
                false,
                false
            ),
            AutoStartPlan::Start
        );
        evidence::forget(&room_id);
    }

    #[test]
    fn douyin_batch_stale_rules_pause_removal_and_cross_room_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES
               ('dy-289-rule', 'douyin', 'W-RULE', 'U1', 'OLD-RULE', 'https://live.douyin.com/W-RULE', '主播', '旧标题', 0, 1, 0, 1, 0, 0),
               ('dy-289-pause', 'douyin', 'W-PAUSE', 'U1', 'OLD-PAUSE', 'https://live.douyin.com/W-PAUSE', '主播', '旧标题', 0, 1, 0, 1, 0, 0),
               ('dy-289-remove', 'douyin', 'W-REMOVE', 'U1', 'OLD-REMOVE', 'https://live.douyin.com/W-REMOVE', '主播', '旧标题', 0, 1, 0, 1, 0, 0),
               ('dy-289-cross', 'douyin', 'W-CROSS', 'U1', 'OLD-CROSS', 'https://live.douyin.com/W-CROSS', '主播', '旧标题', 0, 1, 0, 1, 0, 0)",
        )
        .unwrap();

        let rule_snapshot = db.get_room("dy-289-rule").unwrap().unwrap();
        db.set_room_rules(
            "dy-289-rule",
            "",
            "",
            Some("只录这个"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!room_snapshot_is_current(
            &db,
            &rule_snapshot,
            None,
            room_epoch("dy-289-rule")
        ));
        let rule_after = db.get_room("dy-289-rule").unwrap().unwrap();
        let mut same_second = rule_snapshot.clone();
        same_second.updated_at = rule_after.updated_at;
        assert!(!batch_snapshot_current(
            &db,
            &same_second,
            room_epoch(&same_second.id)
        ));
        assert!(!batch_snapshot_current(
            &db,
            &rule_after,
            room_epoch(&rule_after.id) + 1
        ));
        assert!(!rule_after.is_live);
        assert_eq!(rule_after.internal_room_id.as_deref(), Some("OLD-RULE"));

        let pause_snapshot = db.get_room("dy-289-pause").unwrap().unwrap();
        db.set_monitor_paused("dy-289-pause", true).unwrap();
        assert!(!room_snapshot_is_current(
            &db,
            &pause_snapshot,
            None,
            room_epoch("dy-289-pause")
        ));
        let pause_after = db.get_room("dy-289-pause").unwrap().unwrap();
        assert!(!pause_after.is_live);
        assert_eq!(pause_after.internal_room_id.as_deref(), Some("OLD-PAUSE"));

        let remove_snapshot = db.get_room("dy-289-remove").unwrap().unwrap();
        db.delete_room("dy-289-remove").unwrap();
        assert!(!room_snapshot_is_current(
            &db,
            &remove_snapshot,
            None,
            room_epoch("dy-289-remove")
        ));
        db.restore_room("dy-289-remove").unwrap();
        assert!(
            !room_snapshot_is_current(&db, &remove_snapshot, None, room_epoch("dy-289-remove")),
            "删除重加后的旧批量快照也必须拒绝"
        );

        let cross_snapshot = db.get_room("dy-289-cross").unwrap().unwrap();
        let foreign = live_follow_for("U-OTHER", "W-OTHER", "OTHER-ROOM");
        let foreign_info =
            crate::platform::douyin_follow::live_follow_to_room_info(&foreign, None, None, None);
        assert!(
            !evidence::matches_room(&cross_snapshot, &foreign_info),
            "其它房间的在播回包不得通过身份校验"
        );
    }

    #[test]
    fn match_douyin_live_follow_prefers_web_rid_then_uid_then_internal_id() {
        let mut room = batch_room();
        room.platform = "douyin".into();
        room.room_key = "W1".into();
        room.platform_uid = Some("U1".into());
        room.internal_room_id = Some("NEW-ROOM".into());

        let by_web = HashMap::from([(
            "W1".to_string(),
            live_follow_for("U-other", "W1", "OLD-ROOM"),
        )]);
        let by_uid =
            HashMap::from([("U1".to_string(), live_follow_for("U1", "W-uid", "ROOM-uid"))]);
        let by_internal = HashMap::from([(
            "NEW-ROOM".to_string(),
            live_follow_for("U-internal", "W-internal", "NEW-ROOM"),
        )]);
        assert_eq!(
            match_douyin_live_follow(&room, &by_web, &by_uid, &by_internal)
                .expect("web_rid 必须命中")
                .web_rid,
            "W1",
            "room_key 命中优先，即使 internal_room_id 已换成新场次"
        );

        let empty = HashMap::new();
        assert_eq!(
            match_douyin_live_follow(&room, &empty, &by_uid, &by_internal)
                .expect("uid 必须命中")
                .uid,
            "U1",
            "web_rid 未命中时按 platform_uid 匹配"
        );

        room.platform_uid = None;
        assert_eq!(
            match_douyin_live_follow(&room, &empty, &empty, &by_internal)
                .expect("internal id 必须命中")
                .internal_room_id,
            "NEW-ROOM",
            "最后按 internal_room_id 匹配"
        );
    }

    #[test]
    fn note_douyin_unfollow_miss_degrades_only_after_two_live_confirmations() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, batch_follow, created_at, updated_at)
             VALUES ('dy-1', 'douyin', '938611933111', 'https://live.douyin.com/938611933111', '主播', '标题', 1, 0, 0)",
        )
        .unwrap();
        let room = db.get_room("dy-1").unwrap().unwrap();
        assert!(room.batch_follow);

        // 第 1 次缺失但单房仍在播：容忍 1 拍缓存抖动，不降级。
        let misses = Mutex::new(HashMap::new());
        note_douyin_unfollow_miss(&db, &room, &misses);
        assert!(db.get_room("dy-1").unwrap().unwrap().batch_follow);
        assert_eq!(misses.lock().unwrap().get("dy-1"), Some(&1));

        // 中间命中或确认离线会清零计数：再次缺失从 1 重新开始。
        clear_batch_missing(&misses, "dy-1");
        assert!(misses.lock().unwrap().get("dy-1").is_none());
        note_douyin_unfollow_miss(&db, &room, &misses);
        assert!(db.get_room("dy-1").unwrap().unwrap().batch_follow);

        // 第 2 次连续缺失 + 单房仍在播：降级为单房监控并清零计数。
        note_douyin_unfollow_miss(&db, &room, &misses);
        assert!(!db.get_room("dy-1").unwrap().unwrap().batch_follow);
        assert!(misses.lock().unwrap().get("dy-1").is_none());
    }

    #[test]
    fn synthetic_offline_starts_a_new_session_without_reusing_old_time() {
        let mut room = batch_room();
        room.platform = "douyin".into();
        room.room_key = "7708331906513767187".into();
        room.title = "旧标题".into();
        room.started_at = Some(1_700_000_000);

        let info = offline_room_info(&room);
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "离线必须清掉上一场开播时间");
        assert_eq!(info.stable_id.as_deref(), Some("7708331906513767187"));
        assert_eq!(crate::db::platform_uid_of(&info), None);
    }

    #[test]
    fn douyu_batch_requires_login_and_batch_follow() {
        assert!(!douyu_batch_ready(false), "未登录时不能请求关注列表");
        assert!(douyu_batch_ready(true), "登录后关注房可走批量");

        let mut room = batch_room();
        room.platform = "douyu".into();
        room.platform_uid = None;
        room.room_key = "9999".into();
        room.batch_follow = false;
        assert_eq!(
            batchable_platform(&room, false, false, false),
            None,
            "未启用斗鱼关注列表批量时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false),
            None,
            "手动斗鱼房即使已登录也走独立错峰单房排期"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, true, false, false),
            Some("douyu"),
            "登录后关注导入的斗鱼房间进批量"
        );
    }

    fn room_info_for(
        room: &omnirec_ipc::RoomRecord,
        uid: Option<&str>,
    ) -> crate::platform::RoomInfo {
        crate::platform::RoomInfo {
            host_name: room.host_name.clone(),
            room_name: room.title.clone(),
            avatar_url: room.avatar_url.clone(),
            cover_url: room.cover_url.clone(),
            area_name: room.area_name.clone(),
            is_live: room.is_live,
            started_at: room.started_at,
            online: room.online,
            stable_id: None,
            extra: match uid {
                Some(uid) => serde_json::json!({ "uid": uid }),
                None => serde_json::json!({}),
            },
        }
    }

    #[test]
    fn uid_change_forces_a_room_write() {
        // 缺 UID 的存量房间：平台返回 UID 后必须走整行写库，
        // 否则 touch_room_throttled 不会写 platform_uid，房间永远进不了批量。
        let mut room = batch_room();
        room.platform_uid = None;
        assert!(needs_room_write(
            &room,
            &room_info_for(&room, Some("50329118"))
        ));

        // UID 相同、其他字段也相同：不制造额外写库。
        room.platform_uid = Some("42".into());
        assert!(!needs_room_write(&room, &room_info_for(&room, Some("42"))));

        // UID 变了：按最新值写回。
        assert!(needs_room_write(&room, &room_info_for(&room, Some("43"))));

        // 平台这次没给 UID：保留本地旧值，不因为空值反复写库。
        assert!(!needs_room_write(&room, &room_info_for(&room, None)));
    }

    #[test]
    fn batch_status_keeps_local_fallbacks_and_only_reuses_a_known_start_time() {
        let room = batch_room();
        let status = omnirec_ipc::LiveStatus {
            uid: "42".into(),
            room_id: Some("7734200".into()),
            short_id: Some("6".into()),
            uname: String::new(),
            title: String::new(),
            avatar_url: None,
            cover_url: Some("https://new/cover.jpg".into()),
            area_name: None,
            is_live: true,
            video_loop: false,
            online: Some(9),
            started_at: Some(200),
        };
        let info = batch_room_info(&status, &room, "bilibili");
        assert_eq!(info.host_name, "旧主播");
        assert_eq!(info.room_name, "旧标题");
        assert_eq!(info.cover_url.as_deref(), Some("https://new/cover.jpg"));
        assert_eq!(info.area_name.as_deref(), Some("旧分区"));
        assert_eq!(info.stable_id.as_deref(), Some("7734200"));
        assert_eq!(info.extra["videoLoop"], false);
        assert_eq!(
            info.started_at,
            Some(200),
            "批量状态带回新的开播时间时必须覆盖本地旧值"
        );

        let no_time = omnirec_ipc::LiveStatus {
            started_at: None,
            ..status.clone()
        };
        let info = batch_room_info(&no_time, &room, "bilibili");
        assert_eq!(
            info.started_at,
            Some(100),
            "批量没有给出开播时间时沿用本地上一轮"
        );

        let offline_room = omnirec_ipc::RoomRecord {
            is_live: false,
            started_at: None,
            ..batch_room()
        };
        let offline = omnirec_ipc::LiveStatus {
            is_live: false,
            online: None,
            cover_url: None,
            started_at: None,
            ..status
        };
        let info = batch_room_info(&offline, &offline_room, "bilibili");
        assert_eq!(info.started_at, None, "离线房间不能沿用上一场的开播时间");
        assert_eq!(info.cover_url.as_deref(), Some("https://old/cover.jpg"));
        assert_eq!(info.online, None);
    }

    #[test]
    fn batch_fallback_title_and_time_do_not_count_as_new_scene_evidence() {
        use crate::monitor::evidence;
        let room = batch_room();
        let status = omnirec_ipc::LiveStatus {
            uid: "42".into(),
            room_id: None,
            short_id: None,
            uname: String::new(),
            title: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: Some(2),
        };
        let info = batch_room_info(&status, &room, "bilibili");
        assert_eq!(info.room_name, "旧标题");
        assert_eq!(info.started_at, Some(100));
        assert!(
            crate::scene::usable_title(&info).is_none(),
            "库中旧标题回填展示不能当本场有效标题"
        );
        assert!(
            crate::scene::reliable_info_start("bilibili", &info).is_none(),
            "库中旧开播时间回填不能作为新场依据"
        );
        evidence::forget(&room.id);
        evidence::seed_scene(
            &room.id,
            "bilibili",
            room.started_at,
            None,
            Some(room.title.as_str()),
        );
        assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
        assert!(!evidence::has_pending_scene(&room.id));

        // 本次批量响应真正带回有效标题与更晚时间，才成为待核实新场信号。
        let fresh = omnirec_ipc::LiveStatus {
            title: "新场标题".into(),
            started_at: Some(200),
            ..status.clone()
        };
        let fresh_info = batch_room_info(&fresh, &room, "bilibili");
        assert_eq!(
            crate::scene::usable_title(&fresh_info).as_deref(),
            Some("新场标题")
        );
        assert_eq!(
            crate::scene::reliable_info_start("bilibili", &fresh_info),
            Some(200)
        );
        assert_eq!(
            evidence::observe(&room, &fresh_info),
            evidence::Verdict::Live
        );
        assert!(evidence::has_pending_scene(&room.id));
        evidence::forget(&room.id);
    }

    #[test]
    fn douyu_batch_status_does_not_pollute_platform_uid() {
        let mut room = batch_room();
        room.platform = "douyu".into();
        room.room_key = "9999".into();
        room.platform_uid = None;
        let status = omnirec_ipc::LiveStatus {
            uid: "9999".into(),
            room_id: Some("9999".into()),
            short_id: None,
            uname: "斗鱼主播".into(),
            title: "斗鱼标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            online: Some(10),
            started_at: None,
        };
        let info = batch_room_info(&status, &room, "douyu");
        assert!(
            crate::db::platform_uid_of(&info).is_none(),
            "斗鱼的 status.uid 是房间号，不能当成账号 UID 落库"
        );
        assert!(info.extra.get("uid").is_none());
        assert_eq!(info.extra["roomId"], "9999");
        assert_eq!(info.stable_id.as_deref(), Some("9999"));

        let bili = batch_room_info(&status, &batch_room(), "bilibili");
        assert_eq!(
            crate::db::platform_uid_of(&bili).as_deref(),
            Some("9999"),
            "B 站批量仍要写账号 UID"
        );
    }

    #[test]
    fn batch_skips_rooms_that_are_still_backing_off() {
        let now = Instant::now();
        let backing_off = Schedule {
            next_at: now + Duration::from_secs(30),
            backoff: true,
            ..Default::default()
        };
        assert!(
            !batch_room_ready(&backing_off, true, false, now),
            "退避未结束的房间不能被下一拍重新塞进批量"
        );

        let expired = Schedule {
            next_at: now.checked_sub(Duration::from_secs(1)).unwrap(),
            backoff: true,
            ..Default::default()
        };
        assert!(
            batch_room_ready(&expired, true, false, now),
            "退避结束后应重新参与批量"
        );

        let healthy = Schedule {
            next_at: now + Duration::from_secs(30),
            backoff: false,
            ..Default::default()
        };
        assert!(
            batch_room_ready(&healthy, true, false, now),
            "成功排期的抖动不能把房间挤出整平台批量拍"
        );
        assert!(!batch_room_ready(&healthy, true, true, now));
        assert!(!batch_room_ready(&healthy, false, false, now));
    }

    fn entry(offset_secs: u64) -> Schedule {
        Schedule {
            grid_at: Instant::now() + Duration::from_secs(offset_secs),
            next_at: Instant::now() + Duration::from_secs(offset_secs),
            ..Default::default()
        }
    }

    fn secs(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    #[test]
    fn long_interval_survives_positive_jitter() {
        // 成功排期带 +10% 抖动：next_at 比 now+interval 还远，但那不是「间隔被调小」，
        // 不能把 1800 秒的排期重置成 30 秒内（G7）。
        let now = Instant::now();
        let base = 1800;
        let entry = Schedule {
            grid_at: now + Duration::from_secs(1800),
            next_at: now + Duration::from_secs(1810),
            interval_secs: base,
            ..Default::default()
        };
        assert!(!needs_reschedule(&entry, base, now));
        // 同样状态把间隔调小到 30 秒：应当重排。
        assert!(needs_reschedule(&entry, 30, now));
        // 退避中的排期同样要跟着间隔收缩：退避按旧间隔算出的等待可能长达小时级，
        // 不重排等于「调小间隔对坏房间不生效」（H8）。
        let backing_off = Schedule {
            backoff: true,
            ..entry
        };
        assert!(needs_reschedule(&backing_off, 30, now));
        // 但间隔没变小的时候，退避照旧。
        assert!(!needs_reschedule(&backing_off, base, now));
    }

    #[test]
    fn spread_stays_inside_one_interval() {
        for id in ["a", "b", "c", "rm-b6", "rm-dy9999"] {
            let offset = spread(id, 30);
            assert!((0..30).contains(&offset), "{id} -> {offset}");
        }
        assert_eq!(spread("a", 0), 0);
        assert_eq!(spread("a", 1), 0);
        // 间隔很大时首个排期也只往后拖 30 秒，重启后不用干等半小时（G1）。
        for id in ["a", "b", "c", "rm-b6", "rm-dy9999"] {
            let offset = spread(id, 1800);
            assert!((0..30).contains(&offset), "{id} -> {offset}");
        }
    }

    #[test]
    fn jitter_is_bounded() {
        for _ in 0..200 {
            let value = jitter("rm-b6", 3);
            assert!((-3..=3).contains(&value), "{value}");
        }
        assert_eq!(jitter("rm-b6", 0), 0);
    }

    #[test]
    fn jitter_is_deterministic_and_room_specific() {
        // 同一房间重复算多次必须是同一个值：排期可复现（C6）。
        let first = jitter("rm-audit-1", 3);
        for _ in 0..50 {
            assert_eq!(jitter("rm-audit-1", 3), first);
        }
        // 不同房间应该落在不同偏移上（至少不是全部相同）。
        let offsets: std::collections::HashSet<i64> = ["r1", "r2", "r3", "r4"]
            .iter()
            .map(|id| jitter(id, 10))
            .collect();
        assert!(offsets.len() > 1, "所有房间抖动相同，散不开：{offsets:?}");
    }

    #[test]
    fn jitter_does_not_accumulate_across_reschedules() {
        // 固定网格 + 抖动：20 次正常轮询后，网格点应正好前进 20 个间隔，
        // 实际触发时刻只比网格多一个抖动偏移（旧实现每次都叠加，会漂移，C6）。
        let mut entry = entry(0);
        let start = entry.grid_at;
        let base = secs(30);
        for _ in 0..20 {
            apply("rm-drift", &mut entry, Outcome::Ok, base, secs(60), true);
            // apply 用 now 做基准、且会把过去的时间钳到 now+1s，这里只验证
            // 网格增量严格等于间隔，不受时钟影响。
        }
        let advance = entry.grid_at.duration_since(start);
        assert_eq!(advance, base * 20);
        let offset = if entry.next_at >= entry.grid_at {
            entry.next_at.duration_since(entry.grid_at)
        } else {
            entry.grid_at.duration_since(entry.next_at)
        };
        assert!(offset <= secs(3), "抖动偏移过大或串到了网格上");
    }

    #[test]
    fn grid_next_keeps_cadence_and_avoids_burst() {
        let start = Instant::now();
        // 准时完成：在上一拍上加一个间隔。
        assert_eq!(grid_next(start, start, secs(30)), start + secs(30));
        // 落后两拍（例如休眠）：从现在重算，不补发。
        assert_eq!(
            grid_next(start, start + secs(100), secs(30)),
            start + secs(130)
        );
        // 系统时间被改（墙钟跳变）不影响：这里只用单调时钟。
        assert_eq!(
            grid_next(start, start + secs(1), secs(30)),
            start + secs(30)
        );
    }

    #[test]
    fn backoff_grows_caps_and_respects_switch() {
        assert_eq!(backoff_wait(secs(30), 1, secs(120), true), secs(60));
        assert_eq!(backoff_wait(secs(30), 2, secs(120), true), secs(120));
        assert_eq!(backoff_wait(secs(30), 9, secs(120), true), secs(120));
        assert_eq!(backoff_wait(secs(30), 3, secs(120), false), secs(30));
        // cap 小于基础间隔时不该把间隔压得比基础还短。
        assert_eq!(backoff_wait(secs(30), 2, secs(10), true), secs(30));
    }

    #[test]
    fn failed_outcome_backs_off() {
        // 房间本身出错（不存在、解析失败）也要退避：不能按基础间隔每拍硬打平台（F6）。
        let base = secs(30);
        let cap = secs(120);
        let mut s = entry(0);
        for (round, expected) in [(1u32, 60u64), (2, 120), (3, 120)] {
            let before = Instant::now();
            apply("rm-f6", &mut s, Outcome::Failed, base, cap, true);
            let wait = s.next_at.saturating_duration_since(before);
            // 抖动是 ±BACKOFF_JITTER_PCT，放宽一点再比。
            let low = secs(expected).mul_f64(0.85);
            let high = secs(expected).mul_f64(1.2);
            assert!(
                wait >= low && wait <= high,
                "第 {round} 次失败排到 {wait:?}，期望 {low:?}~{high:?}"
            );
            assert_eq!(s.error_count, round);
            assert!(s.backoff, "退避期间应标记为退避");
        }
        // 关掉退避就回到基础间隔。
        let before = Instant::now();
        apply("rm-f6", &mut s, Outcome::Failed, base, cap, false);
        let wait = s.next_at.saturating_duration_since(before);
        assert!(wait >= secs(25) && wait <= secs(35), "关闭退避后 {wait:?}");
    }

    #[test]
    fn throttle_only_counts_real_throttles() {
        let mut s = entry(100);
        apply(
            "rm-b6",
            &mut s,
            Outcome::Throttled,
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(s.throttle_streak, 1);
        apply(
            "rm-b6",
            &mut s,
            Outcome::Throttled,
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(s.throttle_streak, 2);
        // 普通错误不累加限流计数，也不放大退避。
        apply("rm-b6", &mut s, Outcome::Failed, secs(30), secs(120), true);
        assert_eq!(s.throttle_streak, 2);
        assert_eq!(s.error_count, 3);
        apply("rm-b6", &mut s, Outcome::Ok, secs(30), secs(120), true);
        assert_eq!(s.throttle_streak, 0);
        assert_eq!(s.error_count, 0);
    }

    #[test]
    fn broker_cooldown_does_not_count_as_failure() {
        let mut s = entry(100);
        apply(
            "rm-b6",
            &mut s,
            Outcome::Retry(5),
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(s.throttle_streak, 0);
        assert_eq!(s.error_count, 0);
        assert!(s.next_at >= Instant::now() + secs(4));
    }

    #[test]
    fn offline_stops_only_when_the_file_stopped_growing() {
        use crate::recorder::FileGrowth::{Growing, Stopped, Unknown};
        // 确认了离线、文件也停了 → 收尾。
        assert!(should_stop_for_offline(true, Stopped));
        // 确认了离线但分片仍在写 → 更像接口误报，继续录（R2）。
        assert!(!should_stop_for_offline(true, Growing));
        // 增长未知（读目录/元数据/统计任务失败）不能当成停止增长。
        assert!(!should_stop_for_offline(true, Unknown));
        assert!(!should_stop_for_offline(false, Stopped));
        assert!(!should_stop_for_offline(false, Growing));
        assert!(!should_stop_for_offline(false, Unknown));
    }

    #[test]
    fn disk_probe_classifies_ready_low_and_missing() {
        assert_eq!(disk_stop_reason(disk::DiskStatus::Ready), None);
        assert_eq!(disk_stop_reason(disk::DiskStatus::Low), Some("disk_full"));
        assert_eq!(
            disk_stop_reason(disk::DiskStatus::Missing),
            Some("disk_lost")
        );
    }

    #[tokio::test]
    async fn disk_probe_runs_in_blocking_task_and_dedupes_inflight_dirs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            probe_disk_status(dir.path().to_path_buf()).await,
            disk::DiskStatus::Ready
        );
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        assert_eq!(
            probe_disk_status(blocker.join("sub")).await,
            disk::DiskStatus::Missing
        );

        let state = DiskProbeState::default();
        assert!(state.try_begin(dir.path()));
        assert!(
            !state.try_begin(dir.path()),
            "同一目录上一轮探测未结束前不能重复堆叠"
        );
        state.finish(dir.path());
        assert!(state.try_begin(dir.path()));
    }

    #[test]
    fn target_dir_prefers_the_recording_location() {
        use std::path::Path;
        // 换过媒体目录后，旧路径下的录制仍然按旧目录检查磁盘（R5）。
        assert_eq!(
            target_dir(Path::new("/old/dir/a.mp4"), Path::new("/new")),
            Path::new("/old/dir")
        );
        assert_eq!(
            target_dir(Path::new("a.mp4"), Path::new("/new")),
            Path::new("/new")
        );
    }

    #[test]
    fn jitter_never_moves_far_or_backwards_in_time() {
        let now = Instant::now();
        for _ in 0..100 {
            let at = add_jitter(now, "rm-b6", secs(3));
            assert!(at >= now - secs(3) && at <= now + secs(3));
        }
        assert_eq!(add_jitter(now, "rm-b6", secs(0)), now);
    }

    #[test]
    fn batch_retry_at_aligns_with_cooldown_deadline_without_drift() {
        let until = Instant::now() + secs(30);
        let mut s = entry(0);
        apply(
            "rm-b4-35",
            &mut s,
            Outcome::RetryAt(until),
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(s.next_at, until, "RetryAt 必须精确对齐平台冷却截止时刻");
        assert!(s.backoff);
        assert!(
            !batch_room_ready(&s, true, false, until - Duration::from_millis(1)),
            "冷却未到不能提前入批"
        );
        assert!(
            batch_room_ready(&s, true, false, until),
            "冷却解封同一拍必须立即可用，不再因 drain 延迟跳过整批"
        );
    }

    #[test]
    fn needs_room_write_ignores_empty_offline_metadata_placeholders() {
        let mut room = batch_room();
        room.platform = "douyin".into();
        room.is_live = false;
        room.started_at = None;
        room.title = "老标题".into();
        room.host_name = "老主播".into();
        room.avatar_url = Some("https://example.com/a.jpg".into());
        room.cover_url = Some("https://example.com/c.jpg".into());
        room.area_name = Some("分区".into());
        let placeholder_offline = RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some(room.room_key.clone()),
            extra: serde_json::json!({}),
        };
        assert!(
            !needs_room_write(&room, &placeholder_offline),
            "离线空元数据占位不应反复触发整行写库"
        );
        room.is_live = true;
        assert!(
            needs_room_write(&room, &placeholder_offline),
            "从在播翻到离线必须触发整行写库"
        );
    }

    #[test]
    fn in_flight_rooms_are_not_scheduled_twice() {
        let mut s = entry(0);
        s.inflight = true;
        assert!(s.inflight);
        apply("rm-b6", &mut s, Outcome::Ok, secs(30), secs(120), true);
        assert!(!s.inflight);
    }
    #[test]
    fn resume_from_pause_respreads_schedules_instead_of_bursting() {
        for (resume_base, label) in [(30i64, "same"), (60i64, "larger")] {
            let start = Instant::now();
            let mut schedule: HashMap<String, Schedule> = ["r1", "r2", "r3", "r4"]
                .iter()
                .map(|id| {
                    (
                        id.to_string(),
                        Schedule {
                            grid_at: start,
                            next_at: start,
                            interval_secs: 30,
                            ..Default::default()
                        },
                    )
                })
                .collect();
            // base = 0 一拍：全部非在途条目标记为暂停遗留。
            mark_paused_schedule(&mut schedule);
            assert!(schedule.values().all(|entry| entry.paused));
            let resumed_at = start + Duration::from_secs(125);
            resume_schedule(&mut schedule, resume_base, resumed_at);
            let mut offsets = HashSet::new();
            for (id, entry) in &schedule {
                let offset = entry.next_at.saturating_duration_since(resumed_at);
                assert!(
                    offset < Duration::from_secs(resume_base as u64),
                    "{label} {id} 应散落在 [now, now+base) 内，实际 {offset:?}"
                );
                assert_eq!(entry.grid_at, entry.next_at);
                assert_eq!(entry.interval_secs, resume_base);
                assert!(!entry.paused && !entry.backoff);
                offsets.insert(offset);
            }
            assert!(
                offsets.len() > 1,
                "{label} 单查房不应全部落在同一拍：{offsets:?}"
            );
        }
    }

    #[test]
    fn pause_keeps_inflight_entries_and_resume_does_not_drop_them() {
        let start = Instant::now();
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            "idle".into(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                ..Default::default()
            },
        );
        schedule.insert(
            "inflight".into(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                inflight: true,
                ..Default::default()
            },
        );
        mark_paused_schedule(&mut schedule);
        assert!(schedule["idle"].paused);
        assert!(!schedule["inflight"].paused);
        assert!(schedule["inflight"].inflight);
        let resumed_at = start + Duration::from_secs(125);
        resume_schedule(&mut schedule, 30, resumed_at);
        assert!(
            schedule.contains_key("inflight"),
            "在途排期不能在恢复时被丢掉"
        );
        assert!(schedule["inflight"].inflight);
        assert_eq!(
            schedule["inflight"].next_at, start,
            "在途条目由结果回收更新，恢复阶段不应重排"
        );
        assert!(!schedule["idle"].paused);
        assert!(schedule["idle"].next_at >= resumed_at);
    }

    #[test]
    fn resume_only_respreads_clearly_stale_or_expired_entries() {
        let now = Instant::now();
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            "due".into(),
            Schedule {
                grid_at: now - Duration::from_secs(2),
                next_at: now - Duration::from_secs(2),
                interval_secs: 30,
                ..Default::default()
            },
        );
        schedule.insert(
            "sleep".into(),
            Schedule {
                grid_at: now - Duration::from_secs(100),
                next_at: now - Duration::from_secs(100),
                interval_secs: 30,
                ..Default::default()
            },
        );
        let expiring_at = now - Duration::from_millis(500);
        schedule.insert(
            "backoff_expired".into(),
            Schedule {
                grid_at: expiring_at,
                next_at: expiring_at,
                interval_secs: 30,
                backoff: true,
                ..Default::default()
            },
        );
        let paused_at = now - Duration::from_secs(1);
        schedule.insert(
            "paused".into(),
            Schedule {
                grid_at: paused_at,
                next_at: paused_at,
                interval_secs: 30,
                paused: true,
                ..Default::default()
            },
        );
        let stale_backoff_at = now - Duration::from_secs(100);
        schedule.insert(
            "stale_backoff".into(),
            Schedule {
                grid_at: stale_backoff_at,
                next_at: stale_backoff_at,
                interval_secs: 30,
                backoff: true,
                ..Default::default()
            },
        );
        schedule.insert(
            "backoff".into(),
            Schedule {
                grid_at: now + Duration::from_secs(20),
                next_at: now + Duration::from_secs(20),
                interval_secs: 30,
                backoff: true,
                ..Default::default()
            },
        );
        resume_schedule(&mut schedule, 30, now);
        assert_eq!(
            schedule["due"].next_at,
            now - Duration::from_secs(2),
            "正常到期 1 秒内的房间应照常在本拍检测"
        );
        assert_eq!(
            schedule["backoff_expired"].next_at, expiring_at,
            "刚到期（overdue 0..1s）的退避房间不能被推后一整轮"
        );
        assert!(schedule["backoff_expired"].backoff);
        assert!(
            schedule["sleep"].next_at >= now
                && schedule["sleep"].next_at < now + Duration::from_secs(30),
            "休眠过久的排期应重新散开"
        );
        assert!(
            schedule["stale_backoff"].next_at >= now
                && schedule["stale_backoff"].next_at < now + Duration::from_secs(30),
            "过期超过完整 base 的退避房间应重新散开"
        );
        assert!(!schedule["stale_backoff"].backoff);
        assert!(
            schedule["paused"].next_at >= now
                && schedule["paused"].next_at < now + Duration::from_secs(30),
            "暂停恢复的排期应重新散开"
        );
        assert!(!schedule["paused"].paused);
        assert_eq!(
            schedule["backoff"].next_at,
            now + Duration::from_secs(20),
            "未过期退避继续遵守退避"
        );
        assert!(schedule["backoff"].backoff);
    }

    #[test]
    fn proxy_scope_pause_only_covers_config_and_dual_failure() {
        let blocked = |code: &str| {
            PlatformError::Proxy(crate::proxy::Blocked {
                code: code.to_string(),
            })
        };
        assert_eq!(
            proxy_scope_pause(&blocked("proxy_config")).map(|v| v.0),
            Some("proxy_config")
        );
        assert_eq!(
            proxy_scope_pause(&blocked("proxy_unavailable")).map(|v| v.0),
            Some("proxy_unavailable")
        );
        assert!(proxy_scope_pause(&blocked("proxy_restricted")).is_none());
        assert!(proxy_scope_pause(&blocked("proxy_stale")).is_none());
        assert!(proxy_scope_pause(&PlatformError::Network("reset".into())).is_none());
    }

    #[test]
    fn proxy_pause_is_staggered_and_recovery_respreads_without_backlog() {
        let now = Instant::now();
        let a = proxy_pause_until(15, "room-a", now);
        let b = proxy_pause_until(15, "room-b", now);
        assert!(a >= now + Duration::from_secs(15));
        assert!(b >= now + Duration::from_secs(15));
        assert!(a < now + Duration::from_secs(46) && b < now + Duration::from_secs(46));
        assert_ne!(a, b, "不同房间的暂停截止应错峰");

        let mut room = entry(0);
        let old = now + secs(200);
        room.network_pause = Some((Purpose::Room, 7));
        room.backoff = true;
        room.next_at = old;
        resume_network_room(&mut room, "rm-1", 0, now, |_| 8);
        resume_network_room(&mut room, "rm-1", 30, now, |purpose| {
            if purpose == Purpose::Room {
                7
            } else {
                8
            }
        });
        assert_eq!(room.next_at, old);
        room.inflight = true;
        resume_network_room(&mut room, "rm-1", 30, now, |_| 8);
        assert_eq!(room.next_at, old);
        room.inflight = false;
        resume_network_room(&mut room, "rm-1", 30, now, |_| 8);
        assert!(room.network_pause.is_none() && !room.backoff);
        assert!(room.next_at < now + secs(30));
        let mut normal = entry(0);
        normal.next_at = old;
        resume_network_room(&mut normal, "rm-2", 30, now, |_| panic!("不检查无关业务"));
        assert_eq!(normal.next_at, old);
    }

    #[test]
    fn only_recovered_follow_batch_advances_including_pending_only() {
        let now = Instant::now();
        let old = now + secs(200);
        let mut batches = [
            ("bilibili", BatchState::new()),
            ("douyin", BatchState::new()),
            ("huya", BatchState::new()),
        ];
        for (platform, state) in &mut batches {
            state.interval = Some(300);
            state.at = Some(old);
            *state.not_before.lock().unwrap() = Some(old);
            if *platform != "bilibili" {
                state.pause.set(Some(7));
            }
            for _ in 0..12 {
                resume_network_batch(state, platform, 300, now, || 7);
                assert_eq!(state.at, Some(old));
            }
            state.inflight.store(true, Ordering::Release);
            resume_network_batch(state, platform, 300, now, || 8);
            assert_eq!(state.at, Some(old));
            state.inflight.store(false, Ordering::Release);
            resume_network_batch(state, platform, 0, now, || 8);
            assert_eq!(state.at, Some(old));
            resume_network_batch(state, platform, 300, now, || {
                if *platform == "huya" {
                    7
                } else {
                    8
                }
            });
            if *platform == "douyin" {
                assert!(state.at.unwrap() < now + secs(30));
            } else {
                assert_eq!(state.at, Some(old));
            }
            assert_eq!(state.interval, Some(300));
            assert_eq!(*state.not_before.lock().unwrap(), Some(old));
        }
    }

    #[test]
    fn monitor_recovery_ignores_resource_leases_and_unrelated_platform_edits() {
        use crate::proxy::{config::ProxyConfig, ProxyManager};
        let mut config = ProxyConfig {
            enabled: true,
            url: "http://127.0.0.1:7890".into(),
            platforms: vec!["bilibili".into(), "douyu".into()],
            error: None,
        };
        let manager = ProxyManager::new(None, config.clone());
        let follow = || manager.wait_revision("bilibili", Purpose::Follow);
        let now = Instant::now();
        let old = now + secs(180);
        let mut batch = BatchState::new();
        batch.interval = Some(300);
        batch.at = Some(old);
        batch.pause.set(Some(follow()));
        let mut room = entry(0);
        room.network_pause = Some((
            Purpose::Room,
            manager.wait_revision("bilibili", Purpose::Room),
        ));
        room.next_at = old;
        let reconcile = |batch: &mut BatchState, room: &mut Schedule| {
            resume_network_batch(batch, "bilibili", 300, now, follow);
            resume_network_room(room, "r", 300, now, |purpose| {
                manager.wait_revision("bilibili", purpose)
            });
        };
        for purpose in [Purpose::Media, Purpose::Danmaku, Purpose::Image] {
            let route = manager.route("bilibili", purpose, None).unwrap();
            let lease = manager.active(&route);
            reconcile(&mut batch, &mut room);
            drop(lease);
            reconcile(&mut batch, &mut room);
        }
        config.platforms.retain(|platform| platform == "bilibili");
        manager.apply(config.clone());
        reconcile(&mut batch, &mut room);
        assert_eq!((batch.at, room.next_at), (Some(old), old));

        // 解除本平台代理勾选才让两类受阻工作恢复。下次编辑不再干扰已恢复的周期。
        config.platforms.clear();
        manager.apply(config.clone());
        reconcile(&mut batch, &mut room);
        assert!(batch.at.unwrap() < now + secs(30));
        assert!(room.next_at < now + secs(30));
        batch.at = Some(old);
        room.next_at = old;
        config.platforms.push("bilibili".into());
        manager.apply(config);
        reconcile(&mut batch, &mut room);
        assert_eq!((batch.at, room.next_at), (Some(old), old));
    }

    #[test]
    fn paused_outcome_marks_network_pause_and_releases_inflight() {
        let mut s = entry(0);
        s.inflight = true;
        let until = Instant::now() + Duration::from_secs(20);
        apply(
            "rm-p",
            &mut s,
            Outcome::Paused(until, Purpose::Follow, 12),
            secs(30),
            secs(120),
            true,
        );
        assert!(!s.inflight);
        assert_eq!(s.network_pause, Some((Purpose::Follow, 12)));
        assert_eq!(s.next_at, until);
        assert_eq!(s.error_count, 0, "网络暂停不计入房间失败");
        apply("rm-p", &mut s, Outcome::Ok, secs(30), secs(120), true);
        assert!(s.network_pause.is_none());
    }

    #[test]
    fn placeholder_host_does_not_force_structural_write() {
        let mut room = batch_room();
        room.platform = "bilibili".into();
        room.host_name = "历史昵称".into();
        let info = RoomInfo {
            host_name: "主播 42".into(),
            room_name: room.title.clone(),
            avatar_url: room.avatar_url.clone(),
            cover_url: room.cover_url.clone(),
            area_name: room.area_name.clone(),
            is_live: room.is_live,
            started_at: room.started_at,
            online: room.online,
            stable_id: Some(room.room_key.clone()),
            extra: serde_json::json!({ "uid": 42 }),
        };
        assert!(!needs_room_write(&room, &info));
        room.host_name.clear();
        assert!(
            needs_room_write(&room, &info),
            "没有历史昵称的新房仍可写入占位名"
        );
    }

    #[test]
    fn short_interval_monitor_touch_updates_online_without_unconditional_broadcast() {
        let mut snapshot = batch_room();
        snapshot.online = Some(7);
        let mut only_online = room_info_for(&snapshot, Some("42"));
        only_online.online = Some(8);
        assert!(
            !needs_room_write(&snapshot, &only_online),
            "只有人数变化时走 10 秒节流，不整行写库"
        );

        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("monitor-f5.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, title, host_name,
                online, last_checked_at, online_written_at, created_at, updated_at)
             VALUES ('rm-f5', 'bilibili', '1', '42', 'https://live.bilibili.com/1', '旧标题', '旧主播',
                7, 1000, 1000, 0, 0)",
        )
        .unwrap();

        // 每 5 秒送一次 8→12，使用受控时间验证 10 秒节流、成功时间独立推进与广播边界。
        let steps = [
            (1005, 8, false),
            (1010, 9, true),
            (1015, 10, false),
            (1020, 11, true),
            (1025, 12, false),
            (1030, 12, true),
            (1035, 12, false),
            (1040, 12, false),
        ];
        let mut broadcasts = 0;
        for (at, incoming, should_broadcast) in steps {
            let outcome = db
                .touch_room_throttled_at("rm-f5", Some(incoming), ROOM_TOUCH_INTERVAL, at)
                .expect("受控节流更新失败");
            if outcome.online_changed {
                broadcasts += 1;
            }
            assert_eq!(
                outcome.online_changed, should_broadcast,
                "t={at} 广播只在库中人数真的变化时发生"
            );
            let current = db.get_room("rm-f5").unwrap().unwrap();
            assert_eq!(
                current.last_checked_at,
                Some(at),
                "t={at} 有效房态必须推进成功时间"
            );
        }
        assert_eq!(broadcasts, 3);
        assert_eq!(db.get_room("rm-f5").unwrap().unwrap().online, Some(12));

        // 缺失人数：保留旧值、不广播，但成功时间推进。
        let missing = db
            .touch_room_throttled_at("rm-f5", None, ROOM_TOUCH_INTERVAL, 1045)
            .unwrap();
        assert!(!missing.online_changed);
        let current = db.get_room("rm-f5").unwrap().unwrap();
        assert_eq!(current.online, Some(12));
        assert_eq!(current.last_checked_at, Some(1045));

        // 真实失败只记录尝试时间，不推进成功时间，也不占用人次节流窗口。
        db.touch_room_at("rm-f5", 1048).unwrap();
        let current = db.get_room("rm-f5").unwrap().unwrap();
        assert_eq!(current.last_checked_at, Some(1045));
        assert_eq!(current.online, Some(12));

        let recovered = db
            .touch_room_throttled_at("rm-f5", Some(13), ROOM_TOUCH_INTERVAL, 1050)
            .unwrap();
        assert!(recovered.online_written);
        assert!(recovered.online_changed);
        let current = db.get_room("rm-f5").unwrap().unwrap();
        assert_eq!(current.online, Some(13));
        assert_eq!(current.last_checked_at, Some(1050));
    }

    #[test]
    fn u07_monitor_rolling_full_skips_auto_without_bypassing_other_guards() {
        let room = batch_room();
        let title = "直播标题";
        assert!(auto_start_eligible(&room, title, None));
        assert!(!auto_start_eligible(&room, title, Some(1)));
        let mut off = batch_room();
        off.auto_record = false;
        assert!(!auto_start_eligible(&off, title, None));
        let mut paused = batch_room();
        paused.monitor_paused = true;
        assert!(!auto_start_eligible(&paused, title, None));
        let mut filtered = batch_room();
        filtered.title_include = Some("只录这个".into());
        assert!(!auto_start_eligible(&filtered, title, None));
        // 滚动到期恢复资格后仍需全部既有条件成立。
        assert!(auto_start_eligible(&room, title, None));
    }

    #[test]
    fn monitor_auto_start_uses_only_trusted_scene_title_not_db_old_title() {
        use crate::monitor::evidence;
        let status = omnirec_ipc::LiveStatus {
            uid: "42".into(),
            room_id: None,
            short_id: None,
            uname: String::new(),
            title: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: Some(100),
            online: Some(2),
        };
        for (id, include, exclude) in [
            ("plan-old-include", Some("决赛"), None),
            ("plan-old-exclude", None, Some("重播")),
        ] {
            let mut room = batch_room();
            room.id = id.into();
            room.title = "决赛".into();
            room.title_include = include.map(str::to_string);
            room.title_exclude = exclude.map(str::to_string);
            let info = batch_room_info(&status, &room, "bilibili");
            evidence::forget(id);
            assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
            assert!(
                evidence::committed_title(id).is_none(),
                "{id}: 批量回填旧标题不能成为本场可信标题"
            );
            let trusted = evidence::committed_title(id);
            assert_eq!(
                plan_auto_start(&room, trusted.as_deref(), None, true, true, false, false),
                AutoStartPlan::FetchTitleThenStart,
                "{id}: 缺标题应安排一次补查，而不是直接放行"
            );
            let permit = evidence::begin_title_refetch(id).expect("应可占用本场一次补查");
            assert!(evidence::title_refetch_in_flight(id));
            assert_eq!(
                plan_auto_start(&room, trusted.as_deref(), None, true, true, false, true),
                AutoStartPlan::WaitTitle,
                "{id}: 补查在途不能当成查完仍空，不得抢先开录"
            );
            assert!(evidence::complete_title_refetch(id, permit));
            assert!(!evidence::title_refetch_in_flight(id));
            assert!(evidence::title_refetch_completed(id));
            if exclude.is_some() {
                assert_eq!(
                    plan_auto_start(&room, trusted.as_deref(), None, true, true, false, true),
                    AutoStartPlan::Start,
                    "{id}: 仅排除且补查已结束（仍缺标题）允许尝试开录"
                );
            } else {
                assert_eq!(
                    plan_auto_start(&room, trusted.as_deref(), None, true, true, false, true),
                    AutoStartPlan::WaitTitle,
                    "{id}: 包含词缺标题补查结束后仍须等待后续监控取得标题"
                );
            }
            // 无关键词缺标题不等待；已有可信同场标题按规则判断。
            let no_keywords = omnirec_ipc::RoomRecord {
                title_include: None,
                title_exclude: None,
                ..room.clone()
            };
            assert_eq!(
                plan_auto_start(&no_keywords, None, None, true, true, false, false),
                AutoStartPlan::Start
            );
            let allowed_title = if include.is_some() {
                "决赛"
            } else {
                "决赛下半场"
            };
            assert_eq!(
                plan_auto_start(&room, Some(allowed_title), None, true, true, false, false),
                AutoStartPlan::Start
            );
            if exclude.is_some() {
                assert_eq!(
                    plan_auto_start(&room, Some("决赛重播"), None, true, true, false, false),
                    AutoStartPlan::Idle,
                    "排除词优先：即使已有可信标题也不开录"
                );
            }
            // 手停/冷却/滚动等安全条件与已有录制状态仍优先。
            assert_eq!(
                plan_auto_start(&room, None, None, false, true, false, false),
                AutoStartPlan::Idle
            );
            assert_eq!(
                plan_auto_start(&room, None, Some(1), true, true, false, false),
                AutoStartPlan::Idle
            );
            assert_eq!(
                plan_auto_start(&room, Some(allowed_title), None, true, false, false, false),
                AutoStartPlan::Idle
            );
            evidence::forget(id);
        }
    }

    #[test]
    fn monitor_tracked_scene_missing_title_wakes_unified_title_gate() {
        let id = "plan-tracked-missing";
        evidence::forget(id);
        let mut room = batch_room();
        room.id = id.into();
        room.title = "决赛".into();
        room.title_include = Some("决赛".into());
        room.title_exclude = Some("重播".into());
        assert_eq!(
            plan_auto_start(&room, None, None, true, true, true, true),
            AutoStartPlan::WakeTracked,
            "已确认换场等待标题也交给统一调度等待提示"
        );
        assert_eq!(
            plan_auto_start(&room, Some("决赛重播"), None, true, true, true, true),
            AutoStartPlan::CancelTracked
        );
        evidence::forget(id);
    }

    fn title_visibility_room(
        platform: &str,
        title: &str,
        include: Option<&str>,
        exclude: Option<&str>,
    ) -> (Recorder, omnirec_ipc::RoomRecord) {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).expect("内存库"));
        let id = format!("title-vis-{platform}-{}", uuid::Uuid::new_v4());
        let sql_value = |value: Option<&str>| {
            value
                .map(|text| format!("'{text}'"))
                .unwrap_or_else(|| "NULL".into())
        };
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,\
             started_at,auto_record,title_include,title_exclude,created_at,updated_at) \
             VALUES('{id}','{platform}','123','https://example.org/123','{title}','host',1,100,1,{},{},1,1)",
            sql_value(include),
            sql_value(exclude)
        ))
        .unwrap();
        let recorder = Recorder::new(db.clone(), std::env::temp_dir(), None);
        let room = db.get_room(&id).unwrap().unwrap();
        evidence::forget(&id);
        (recorder, room)
    }

    fn title_visibility_info(title: &str, obs: u64, started_at: Option<i64>) -> RoomInfo {
        RoomInfo {
            host_name: "host".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at,
            online: Some(7),
            stable_id: Some("123".into()),
            extra: serde_json::json!({ "_omnirecObservationId": obs }),
        }
    }

    #[test]
    fn title_visibility_broadcasts_same_text_trust_change_once_and_not_when_unchanged() {
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let (recorder, room) =
                title_visibility_room(platform, "历史重播", Some("决赛"), Some("重播"));
            let before = TitleVisibility::capture(&recorder, &room);
            assert!(before.title_missing, "{platform}: 本场尚无可信标题");
            assert_eq!(before.title_state, None);

            // 新回包标题与库中旧文字完全相同，但这次是本场可信标题：用户可见状态仍变化。
            let first = title_visibility_info("历史重播", 1, Some(100));
            assert_eq!(evidence::observe(&room, &first), evidence::Verdict::Live);
            let after = TitleVisibility::capture(&recorder, &room);
            assert_eq!(after.title, "历史重播");
            assert!(
                !after.title_missing,
                "{platform}: 同文字可信标题应清除标题暂缺"
            );
            assert_eq!(
                after.title_state.as_deref(),
                Some("excluded"),
                "{platform}: 命中排除词应显示对应未录制原因"
            );
            assert!(
                before != after,
                "{platform}: 缺标题到可信/排除变化必须补广播"
            );

            // 同一文字、同一可信状态、同一人数再次确认：无变化不得再广播。
            let second = title_visibility_info("历史重播", 2, Some(100));
            assert_eq!(evidence::observe(&room, &second), evidence::Verdict::Live);
            let again = TitleVisibility::capture(&recorder, &room);
            assert_eq!(again, after, "{platform}: 同文字同状态不应产生可见变化");

            evidence::forget(&room.id);
        }
    }

    #[test]
    fn title_visibility_tracks_waiting_match_exclude_and_scene_changes() {
        let (recorder, room) = title_visibility_room("bilibili", "旧标题", Some("决赛"), None);
        let missing = TitleVisibility::capture(&recorder, &room);
        assert!(missing.title_missing);
        assert_eq!(missing.title_state, None);

        // 明确空标题结束本场补查：界面从暂缺转为“等待确认本场标题”。
        let mut empty = title_visibility_info("", 1, Some(100));
        crate::scene::mark_title_explicit_empty(&mut empty.extra, true);
        assert_eq!(evidence::observe(&room, &empty), evidence::Verdict::Live);
        let waiting = TitleVisibility::capture(&recorder, &room);
        assert!(waiting.title_missing);
        assert_eq!(waiting.title_state.as_deref(), Some("waiting"));
        assert!(missing != waiting);

        // 收到符合包含词的标题（即使文字需要替换展示）应结束等待。
        let matched_info = title_visibility_info("决赛下半场", 2, Some(100));
        assert_eq!(
            evidence::observe(&room, &matched_info),
            evidence::Verdict::Live
        );
        let matched = TitleVisibility::capture(&recorder, &room);
        assert!(!matched.title_missing);
        assert_eq!(matched.title, "决赛下半场");
        assert_eq!(matched.title_state, None);
        assert!(waiting != matched);

        let not_included_info = title_visibility_info("今日排位", 3, Some(100));
        assert_eq!(
            evidence::observe(&room, &not_included_info),
            evidence::Verdict::Live
        );
        let not_included = TitleVisibility::capture(&recorder, &room);
        assert_eq!(not_included.title_state.as_deref(), Some("notIncluded"));
        assert!(matched != not_included);

        // 换场即使标题文字和展示状态碰巧相同，可信场次代次变化也必须通知对应房间。
        let new_scene_info = title_visibility_info("今日排位", 4, Some(200));
        assert_eq!(
            evidence::observe(&room, &new_scene_info),
            evidence::Verdict::Live
        );
        let confirm =
            evidence::confirm_scene(&room.id, "bilibili", Some(200), None, Some("今日排位"));
        assert!(confirm.new_scene);
        let switched = TitleVisibility::capture(&recorder, &room);
        assert_eq!(switched.scene_generation, not_included.scene_generation + 1);
        assert_eq!(switched.title_state, not_included.title_state);
        assert_eq!(switched.title, not_included.title);
        assert!(not_included != switched);

        // 同场后续观测没有可信状态/标题/场次变化：不广播。
        let repeat = title_visibility_info("今日排位", 5, Some(200));
        assert_eq!(evidence::observe(&room, &repeat), evidence::Verdict::Live);
        let unchanged = TitleVisibility::capture(&recorder, &room);
        assert_eq!(unchanged, switched);
        evidence::forget(&room.id);
    }
}
