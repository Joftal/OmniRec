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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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

mod douyin_probe;
pub(crate) mod evidence;
#[cfg(test)]
mod scale_tests;
pub(crate) mod soop_budget;
pub(crate) mod stats;
pub(crate) use stats::{CheckRoute, MonitorStats};

use crate::proxy::Purpose;

/// 房间身份代次与离线证据：删除/重加时递增代次并清空证据，旧回包不得接续新房间。
pub(crate) fn bump_room_epoch(room_id: &str) -> u64 {
    check_generation_map()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(room_id);
    evidence::bump_epoch(room_id)
}

fn check_generation_map() -> &'static Mutex<HashMap<String, u64>> {
    static MAP: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 本进程监控检查代次：暂停/恢复、标题规则/自动录制开关等真正影响监控判断的配置边界递增。
/// 只用于让旧排期、旧回包与旧统计失效，不改房间身份代次，也不影响录制器状态。
pub(crate) fn bump_room_check_generation(room_id: &str) -> u64 {
    let mut guard = check_generation_map()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let next = guard
        .get(room_id)
        .copied()
        .unwrap_or(0)
        .wrapping_add(1)
        .max(1);
    guard.insert(room_id.to_string(), next);
    next
}

pub(crate) fn room_check_generation(room_id: &str) -> u64 {
    check_generation_map()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(room_id)
        .copied()
        .unwrap_or(0)
}

pub(crate) fn room_epoch(room_id: &str) -> u64 {
    evidence::epoch(room_id)
}

pub(crate) fn forget_room_evidence(room_id: &str) {
    evidence::forget(room_id);
}

/// 进程内房间快照写入版本：本地刷新、录制配置、关注晋升、暂停/恢复等写入成功后递增，
/// 让监控循环的房间缓存不会继续派发已知过期快照。
static ROOM_SNAPSHOT_REVISION: AtomicU64 = AtomicU64::new(0);
/// 房间集合变化（新增/恢复/合并/关注转正）会让缓存里出现或消失整行：
/// 这类低频变化只触发一次全量重读，普通房态/配置写入仍按房间局部换行。
static ROOM_MEMBERSHIP_REVISION: AtomicU64 = AtomicU64::new(0);
/// 抖音关注池是否需要转正会影响批量拍是否值得发车，单独记录轻量版本。
static DOUYIN_FOLLOWS_REVISION: AtomicU64 = AtomicU64::new(0);

fn room_snapshot_versions() -> &'static Mutex<HashMap<String, u64>> {
    static VERSIONS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    VERSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn room_snapshot_room_revision(room_id: &str) -> u64 {
    room_snapshot_versions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(room_id)
        .copied()
        .unwrap_or(0)
}

fn note_room_snapshot_revision() -> u64 {
    ROOM_SNAPSHOT_REVISION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
}

/// 只标记一个房间的快照需要刷新：下一次 tick 按 id 局部重读该行，
/// 不会因为大房间列表里单个房间的写入而全量重查房间表。
pub(crate) fn note_room_snapshot_changed_for(room_id: &str) -> u64 {
    // 先持锁，再发布版本。读端看到新全局版本后加同一把锁，必能看到对应行。
    let mut versions = room_snapshot_versions()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let revision = note_room_snapshot_revision();
    versions.insert(room_id.to_string(), revision);
    revision
}

pub(crate) fn room_membership_revision() -> u64 {
    ROOM_MEMBERSHIP_REVISION.load(Ordering::Acquire)
}

pub(crate) fn note_room_membership_changed() -> u64 {
    ROOM_MEMBERSHIP_REVISION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
}

pub(crate) fn douyin_follows_revision() -> u64 {
    DOUYIN_FOLLOWS_REVISION.load(Ordering::Acquire)
}

pub(crate) fn note_douyin_follows_changed() -> u64 {
    DOUYIN_FOLLOWS_REVISION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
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
    reporter: &BatchReporter,
    rooms: &[omnirec_ipc::RoomRecord],
    wait_secs: u64,
    revision: u64,
) {
    let now = Instant::now();
    for room in rooms {
        let until = proxy_pause_until(wait_secs, &room.id, now);
        reporter.send(&room.id, Outcome::Paused(until, Purpose::Follow, revision));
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
const SETTINGS_TTL: Duration = Duration::from_secs(2);
/// 每秒检查本地版本，房间集合变化立即重读。全表定期核对独立于各平台的检测间隔。
const ROOMS_TTL: Duration = Duration::from_secs(30);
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
/// 同一个房间连续被本地更新判为 Superseded 时最多安排几次短补查，避免忙等式无限重试。
const MAX_SUPERSEDED_RECHECKS: u8 = 2;

/// 每个房间的下次检测时间与失败计数。
#[derive(Clone, Copy)]
struct Schedule {
    /// 抖音补查网络错误只限制再次单查，允许消费关注列表中明确的在播结果。
    douyin_network_backoff: bool,
    /// 关注列表成功但缺少本房，等单房确认。只保存账号，派发时重新取最新房间快照。
    douyin_review: Option<u64>,
    // 单房成功不代表批量接口已恢复。只有批查重新覆盖该房间才退出轮转。
    batch_gap: Option<BatchGap>,
    single_started: Option<Instant>,
    queue: Option<QueueSlot>,
    sample_period: Option<i64>,
    last_single_ticks: u32,
    /// 已登录但名单未覆盖，保留到期时间直至命中或完成单查。
    soop_review: Option<soop_budget::Review>,
    soop_single_secs: i64,
    soop_base_secs: Option<i64>,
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
    /// 排期所属房间身份代次；删除/重加后旧排期与旧回包不可复用。
    epoch: u64,
    /// 当前在途派发的令牌；仅令牌一致的调度器回包可落回本条目/统计。
    inflight_token: u64,
    /// 关停/配置代次变化前派发的在途占位：匹配旧回包只释放占位，不恢复旧状态或采样。
    discard_inflight: bool,
    /// 排期所属监控检查代次；暂停/恢复或配置边界递增后旧排期不得复用。
    check_generation: u64,
    /// 批量回包被本地更新判为 Superseded 后，为仍健康/首检房间保留的一次短补查出口。
    superseded_recheck: bool,
    /// 连续 Superseded 已安排的短补查次数；成功/其他真实结果清零，达到上限后回到正常拍点。
    superseded_recheck_attempts: u8,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            douyin_network_backoff: false,
            douyin_review: None,
            batch_gap: None,
            single_started: None,
            queue: None,
            sample_period: None,
            last_single_ticks: 1,
            soop_review: None,
            soop_single_secs: 0,
            soop_base_secs: None,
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
            epoch: 0,
            inflight_token: 0,
            discard_inflight: false,
            check_generation: 0,
            superseded_recheck: false,
            superseded_recheck_attempts: 0,
        }
    }
}

/// 批量拍里这一路要不要带上。
///
/// 批量拍本身是整平台统一节奏，所以不能要求 `entry.next_at <= now`：成功排期
/// 带 ±10% 抖动，抖到拍点之后会让房间白等一整拍。通常应尊重失败和限流退避。
/// 抖音关注流无需按房间发请求，单房网络退避期间只允许接收明确在播的命中。
fn batch_room_ready(entry: &Schedule, batch_due: bool, batch_inflight: bool, now: Instant) -> bool {
    batch_due
        && !batch_inflight
        && !entry.inflight
        && (!entry.backoff || entry.next_at <= now || entry.douyin_network_backoff)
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
    account: u64,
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
    active_probes: douyin_probe::Active,
    /// 抖音房间接口限流不阻断关注列表请求。
    douyin_probes: DouyinProbes,
    follow_session: Option<(u64, bool)>,
    soop_stations: soop_budget::Stations,
    soop_cursor: soop_budget::Cursor,
    soop_cost: Arc<Mutex<(usize, Duration)>>,
    /// 记录正常排期的起点。到下一拍的计划周期不能扣除请求及快照等待耗时。
    scheduled_from: Option<Instant>,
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
    fn sync_soop_mode(
        &mut self,
        owner: Option<u64>,
        schedule: &mut HashMap<String, Schedule>,
        stats: &MonitorStats,
        now: Instant,
    ) {
        let session = (owner.unwrap_or_default(), owner.is_some());
        if self
            .follow_session
            .replace(session)
            .is_some_and(|old| old != session)
        {
            // 只撤销未发出的请求。旧账号队位、轮转游标不可复用，平台真实冷却仍生效。
            self.soop_stations.cancel_waiting(schedule, stats);
            self.soop_cursor = Default::default();
            self.soop_cost = Default::default();
            self.scheduled_from = None;
            self.at = Some(now);
        }
    }

    fn sync_follow_session(&mut self, session: (u64, bool), now: Instant) {
        let previous = self.follow_session.replace(session);
        let changed = previous.is_some_and(|old| old != session);
        if !session.1 || changed {
            *self
                .follow_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        if changed && session.1 {
            // 恢复后立即具备批查资格，平台冷却与尚未完成的单房请求仍由各自门槛控制。
            self.at = Some(now);
        }
        if previous.is_some_and(|old| old.0 != session.0) {
            self.missing
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.unfollow_misses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            *self.manual_probe.lock().unwrap_or_else(|e| e.into_inner()) =
                ManualProbeState::default();
        }
    }

    fn new() -> Self {
        Self {
            active_probes: Default::default(),
            douyin_probes: Default::default(),
            follow_session: None,
            soop_stations: Default::default(),
            soop_cursor: Default::default(),
            soop_cost: Default::default(),
            scheduled_from: None,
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

/// 一次检查的派发身份：房间身份代次 + 本进程监控检查代次。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckIdentity {
    pub(crate) epoch: u64,
    pub(crate) generation: u64,
}

/// 调度器内部回包：绑定派发令牌，旧/重复回包不得落到新排期或统计。
struct CheckReply {
    id: String,
    token: u64,
    outcome: Outcome,
}

/// 一次平台批量派发的回传句柄：记录实际执行路径，并只对每个房间发送一次结果。
#[derive(Clone)]
struct BatchReporter {
    douyin_probes: DouyinProbes,
    douyin_live_only: Arc<HashSet<String>>,
    soop_requests: Option<Arc<soop_budget::Round>>,
    tx: mpsc::UnboundedSender<CheckReply>,
    completed: Arc<Mutex<HashSet<String>>>,
    tokens: Arc<HashMap<String, u64>>,
    stats: MonitorStats,
}

impl BatchReporter {
    fn token(&self, id: &str) -> u64 {
        self.tokens.get(id).copied().unwrap_or(0)
    }

    fn send(&self, id: &str, outcome: Outcome) {
        let inserted = self
            .completed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.to_string());
        if !inserted {
            return;
        }
        let _ = self.tx.send(CheckReply {
            id: id.to_string(),
            token: self.token(id),
            outcome,
        });
    }

    /// 在真正开始单房回退/快照命中前更新本次派发路径；令牌不匹配时保持原路径。
    fn note_route(&self, id: &str, route: CheckRoute) {
        let token = self.token(id);
        if token != 0 {
            let _ = self.stats.note_route(id, token, route);
        }
    }
}

/// 批量房的派发选择：正常批查、短补查、队列单查或暂不派发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchRoomPlan {
    Skip,
    Batch,
    ShortRecheck,
    QueuedSingle,
}

/// 被取代后仍按健康/首检处理的房间：没有失败/限流退避，也没有生效中的网络暂停或停用占位。
/// 网络暂停恢复后 `network_pause` 与 `backoff` 已清除，但 `last_outcome` 仍保留 `paused`，
/// 此时按首检节奏重排，不冒充成功，也不再受暂停约束。
fn superseded_recheck_healthy(entry: &Schedule) -> bool {
    !entry.backoff
        && !entry.paused
        && entry.network_pause.is_none()
        && !matches!(entry.last_outcome, Some("failed" | "throttled" | "retry"))
}

/// 健康或首检房间被本地写入取代后是否仍可安排短补查：
/// 失败/退避、网络暂停、暂停状态和已用尽短补查次数的房间不重复打请求。
fn superseded_recheck_candidate(entry: &Schedule) -> bool {
    entry.superseded_recheck
        && entry.superseded_recheck_attempts > 0
        && entry.superseded_recheck_attempts <= MAX_SUPERSEDED_RECHECKS
        && !entry.inflight
        && superseded_recheck_healthy(entry)
}

fn superseded_recheck_ready(entry: &Schedule, now: Instant) -> bool {
    superseded_recheck_candidate(entry) && entry.next_at <= now
}

/// 被取代后沿用既有失败/限流退避步长重排下一次尝试；不递增错误计数，也不越过上限。
fn superseded_retry_wait(
    entry: &Schedule,
    base: Duration,
    cap: Duration,
    backoff_on: bool,
) -> Duration {
    let wait = match entry.last_outcome {
        Some("throttled") => backoff_wait(base, entry.throttle_streak, cap, backoff_on),
        Some("failed") => backoff_wait(base, entry.error_count, cap, backoff_on),
        _ => base,
    };
    wait.max(Duration::from_secs(1))
}

/// 平台拍点与限流冷却的共同判定：返回 `(是否到期, 冷却中, 是否应清除已过期冷却)`。
fn platform_batch_due(
    now: Instant,
    batch_at: Instant,
    not_before: Option<Instant>,
) -> (bool, bool, bool) {
    let mut due = now >= batch_at;
    let mut cooldown_active = false;
    let mut clear_cooldown = false;
    if let Some(until) = not_before {
        if now < until {
            due = false;
            cooldown_active = true;
        } else {
            clear_cooldown = true;
        }
    }
    (due, cooldown_active, clear_cooldown)
}

fn plan_batch_room(
    entry: &Schedule,
    batch_due: bool,
    batch_inflight: bool,
    batch_cooldown: bool,
    now: Instant,
) -> BatchRoomPlan {
    // 正常拍点保持整平台节奏，不因单房 next_at 抖动或短补查字段而改变。
    if !batch_cooldown && batch_room_ready(entry, batch_due, batch_inflight, now) {
        return BatchRoomPlan::Batch;
    }
    // 平台批量仍受冷却或在途时不得借短补查绕过；只补仍然健康/首检的受影响房间。
    if !batch_inflight && !batch_cooldown && superseded_recheck_ready(entry, now) {
        return BatchRoomPlan::ShortRecheck;
    }
    BatchRoomPlan::Skip
}

/// 正常拍点优先接收新在播命中。若关注接口本身持续慢过间隔，允许已等满一轮
/// 的队首单查和其余房间的批查同时派发，避免没有两批之间的空档而一直等不到复查。
fn plan_follow_room(
    entry: &Schedule,
    due: bool,
    inflight: bool,
    cooldown: bool,
    probe_cooling: bool,
    now: Instant,
) -> BatchRoomPlan {
    let waited_full_round = (entry.douyin_review.is_some() || entry.soop_review.is_some())
        && now.saturating_duration_since(entry.next_at)
            >= Duration::from_secs(entry.interval_secs.max(1) as u64);
    if !inflight
        && !entry.inflight
        && !cooldown
        && !probe_cooling
        && entry.queue.is_some_and(|s| s.admitted)
        && (!due || waited_full_round)
    {
        return BatchRoomPlan::QueuedSingle;
    }
    plan_batch_room(entry, due, inflight, cooldown, now)
}

/// 当前有效间隔与退避设置；由主循环/设置变化传入，用于排期与重排。
#[derive(Clone, Copy)]
struct RetryPolicy {
    base: Duration,
    cap: Duration,
    backoff_on: bool,
}

/// Superseded 回包或派发前复核发现本地已更新时，保留既有诊断结果与时间，
/// 只给仍可检查的房间安排短补查；达到上限后回落到正常平台拍点，避免无限重试。
/// 非健康条目若当前 `next_at` 已到期，则按既有退避步长/有效间隔向后重排，
/// 未到期的退避、冷却或网络暂停截止时间保持不变，绝不缩短。
fn schedule_superseded_recheck(id: &str, entry: &mut Schedule, policy: RetryPolicy, now: Instant) {
    let RetryPolicy {
        base,
        cap,
        backoff_on,
    } = policy;
    let healthy = superseded_recheck_healthy(entry);
    if healthy && entry.superseded_recheck_attempts < MAX_SUPERSEDED_RECHECKS {
        entry.superseded_recheck_attempts = entry.superseded_recheck_attempts.saturating_add(1);
        entry.superseded_recheck = true;
        let short = now + base.min(Duration::from_secs(1));
        // 已到期的 next_at 必须推进到下一次补查时刻，避免 drain 后同拍 tick 立即重派。
        if entry.next_at <= now || entry.next_at > short {
            entry.next_at = short;
        }
    } else if healthy {
        // 达到短补查上限：回到正常网格，避免单房入口沿用过期的短 next_at 每秒重试。
        entry.superseded_recheck = false;
        let grid = grid_next(entry.grid_at, now, base);
        entry.grid_at = grid;
        entry.next_at = add_jitter(grid, id, base.mul_f64(JITTER_PCT as f64 / 100.0))
            .max(now + Duration::from_secs(1));
    } else {
        // 既有失败/退避/网络暂停约束保持不变，不借 Superseded 绕过；
        // 但已经到期的排期必须按当前有效间隔/既有退避向后重排，不能沿用过期 next_at。
        entry.superseded_recheck = false;
        if entry.next_at <= now {
            let wait = superseded_retry_wait(entry, base, cap, backoff_on);
            let fire_at = add_jitter(
                now + wait,
                id,
                wait.mul_f64(BACKOFF_JITTER_PCT as f64 / 100.0),
            )
            .max(now + Duration::from_secs(1));
            entry.next_at = fire_at;
            entry.grid_at = fire_at;
        }
    }
}

/// 批量收集时把房间快照、身份代次和当时的缓存版本绑定，派发前逐项再验。
#[derive(Clone)]
struct BatchCandidate {
    room: omnirec_ipc::RoomRecord,
    identity: CheckIdentity,
    snapshot_revision: u64,
}

/// 收集阶段为批量候选保留无令牌占位，并把房间快照与派发身份绑定。
fn reserve_batch_candidate(
    entry: &mut Schedule,
    room: &omnirec_ipc::RoomRecord,
    identity: CheckIdentity,
    snapshot_revision: u64,
) -> BatchCandidate {
    entry.inflight = true;
    entry.inflight_token = 0;
    entry.discard_inflight = false;
    BatchCandidate {
        room: room.clone(),
        identity,
        snapshot_revision,
    }
}

fn validate_batch_candidate(candidate: &BatchCandidate) -> Outcome {
    let id = candidate.room.id.as_str();
    if candidate.identity.epoch != room_epoch(id)
        || candidate.identity.generation != room_check_generation(id)
    {
        return Outcome::Discarded;
    }
    if candidate.snapshot_revision != room_snapshot_room_revision(id) {
        return Outcome::Superseded;
    }
    Outcome::Ok
}

struct PreparedBatch {
    rooms: Vec<omnirec_ipc::RoomRecord>,
    identities: HashMap<String, CheckIdentity>,
    tokens: HashMap<String, u64>,
}

fn prepare_batch_dispatch(
    platform: &'static str,
    candidates: Vec<BatchCandidate>,
    schedule: &mut HashMap<String, Schedule>,
    stats: &MonitorStats,
    dispatch_at: Instant,
    policy: RetryPolicy,
    now: Instant,
) -> PreparedBatch {
    let mut prepared = PreparedBatch {
        rooms: Vec::with_capacity(candidates.len()),
        identities: HashMap::with_capacity(candidates.len()),
        tokens: HashMap::with_capacity(candidates.len()),
    };
    for candidate in candidates {
        let id = candidate.room.id.clone();
        match validate_batch_candidate(&candidate) {
            Outcome::Ok => {
                let Some(entry) = schedule.get_mut(&id) else {
                    stats.forget_room(&id);
                    continue;
                };
                // 只接管收集阶段为本批保存的无令牌占位；配置或身份已变的条目不得继承新令牌。
                if !entry.inflight
                    || entry.inflight_token != 0
                    || entry.epoch != candidate.identity.epoch
                    || entry.check_generation != candidate.identity.generation
                {
                    if entry.inflight && entry.inflight_token == 0 {
                        entry.inflight = false;
                        entry.discard_inflight = false;
                    }
                    stats.forget_room(&id);
                    continue;
                }
                let token = stats.dispatch_tracked(
                    platform,
                    &id,
                    candidate.identity.epoch,
                    dispatch_at,
                    CheckRoute::Batch,
                );
                entry.inflight = true;
                entry.single_started = None;
                entry.inflight_token = token;
                entry.discard_inflight = false;
                entry.superseded_recheck = false;
                // 新一轮正常平台批量检查重新获得短补查预算。
                entry.superseded_recheck_attempts = 0;
                prepared.tokens.insert(id.clone(), token);
                prepared.identities.insert(id.clone(), candidate.identity);
                prepared.rooms.push(candidate.room);
            }
            Outcome::Superseded => {
                if let Some(entry) = schedule.get_mut(&id) {
                    if entry.inflight && entry.inflight_token != 0 {
                        continue;
                    }
                    if entry.inflight {
                        entry.inflight = false;
                        entry.discard_inflight = false;
                    }
                    schedule_superseded_recheck(&id, entry, policy, now);
                }
            }
            Outcome::Discarded => {
                if let Some(entry) = schedule.get_mut(&id) {
                    if entry.inflight && entry.inflight_token != 0 {
                        continue;
                    }
                    if entry.inflight {
                        release_discarded_inflight(entry);
                    }
                }
                stats.forget_room(&id);
            }
            _ => {}
        }
    }
    prepared
}

/// 单房（含 Superseded 短补查）派发前复核：同时核对条目/当前身份代次与房间缓存版本，
/// 防止读取缓存到真正派发之间的配置、删除重加或本地刷新让旧快照拿到新令牌。
fn validate_single_dispatch(
    id: &str,
    entry: &mut Schedule,
    identity: CheckIdentity,
    cached_revision: u64,
    short_recheck: bool,
    policy: RetryPolicy,
    now: Instant,
) -> bool {
    if entry.epoch != identity.epoch
        || entry.check_generation != identity.generation
        || room_epoch(id) != identity.epoch
        || room_check_generation(id) != identity.generation
    {
        return false;
    }
    if room_snapshot_room_revision(id) != cached_revision {
        if short_recheck {
            schedule_superseded_recheck(id, entry, policy, now);
        }
        return false;
    }
    true
}

/// 单房（含 Superseded 短补查）派发占位与统计令牌：调用前已完成缓存/代次/版本校验。
fn reserve_single_dispatch(
    entry: &mut Schedule,
    stats: &MonitorStats,
    platform: &str,
    room_id: &str,
    identity: CheckIdentity,
    dispatch_at: Instant,
    short_recheck: bool,
) -> u64 {
    entry.inflight = true;
    entry.discard_inflight = false;
    entry.check_generation = identity.generation;
    entry.single_started = Some(dispatch_at);
    entry.superseded_recheck = false;
    if !short_recheck {
        // 正常单房拍点重新获得短补查预算；短补查本身继续沿用当前连续次数上限。
        entry.superseded_recheck_attempts = 0;
    }
    let token = stats.dispatch_tracked(
        platform,
        room_id,
        identity.epoch,
        dispatch_at,
        CheckRoute::Single,
    );
    entry.inflight_token = token;
    token
}

/// tick 单房入口（批量拍点回退与普通单房共用）：未到拍点、仍在途、或派发前
/// 身份/缓存版本失效时返回 None；否则占位并签发令牌。无论房间能否进入平台
/// 批量，都从条目当前排期继承 Superseded 短补查身份，确保版本失配重排与
/// reserve/回包共用同一连续次数预算。
fn dispatch_due_single_room(
    room: &omnirec_ipc::RoomRecord,
    entry: &mut Schedule,
    identity: CheckIdentity,
    cached_revision: u64,
    stats: &MonitorStats,
    policy: RetryPolicy,
    now: Instant,
) -> Option<u64> {
    if entry.inflight || entry.next_at > now {
        return None;
    }
    let short_recheck = superseded_recheck_ready(entry, now);
    if !validate_single_dispatch(
        &room.id,
        entry,
        identity,
        cached_revision,
        short_recheck,
        policy,
        now,
    ) {
        return None;
    }
    Some(reserve_single_dispatch(
        entry,
        stats,
        &room.platform,
        &room.id,
        identity,
        Instant::now(),
        short_recheck,
    ))
}

/// 间隔被调小后，旧排期不要继续拖几分钟。只在「变小」时重排：
/// 调大间隔时让当前这一拍按旧节奏走完即可，下一拍自然按新间隔推进。
/// 退避条目也要算进来：退避按旧间隔算出的小时级等待，用户调小间隔后
/// 照样得等完（H8）。
fn needs_reschedule(entry: &Schedule, base: i64, now: Instant) -> bool {
    base > 0 && base < entry.interval_secs && entry.next_at > now
}

/// 关闭自动检测（`base <= 0`）时暂停排期并清掉旧诊断状态。
/// 在途条目保留 inflight 占位与令牌（F4：旧请求未回不得重派），
/// 标记 discard_inflight 后，跨关停回包只释放占位、不采样也不恢复旧状态。
fn mark_paused_schedule(schedule: &mut HashMap<String, Schedule>) {
    for entry in schedule.values_mut() {
        entry.last_checked_at = None;
        entry.last_outcome = None;
        entry.douyin_review = None;
        entry.soop_review = None;
        entry.backoff = false;
        entry.network_pause = None;
        entry.superseded_recheck = false;
        entry.superseded_recheck_attempts = 0;
        if entry.inflight {
            entry.discard_inflight = true;
        } else {
            entry.paused = true;
        }
    }
}

/// 释放失效/关停/跨配置代次的在途占位：清掉旧诊断状态并等待恢复阶段错峰重排。
fn release_discarded_inflight(entry: &mut Schedule) {
    entry.inflight = false;
    entry.inflight_token = 0;
    entry.discard_inflight = false;
    entry.paused = true;
    entry.douyin_review = None;
    entry.soop_review = None;
    entry.backoff = false;
    entry.network_pause = None;
    entry.last_checked_at = None;
    entry.last_outcome = None;
    entry.superseded_recheck = false;
    entry.superseded_recheck_attempts = 0;
}

/// 暂停/恢复或监控配置切换推进检查代次：未在途的旧排期直接丢弃重建；
/// 在途条目保留占位到匹配旧回包被 drain 消费，期间旧状态清空且不得采样/复用。
fn discard_stale_generations(schedule: &mut HashMap<String, Schedule>, stats: &MonitorStats) {
    let stale: Vec<String> = schedule
        .iter()
        .filter(|(id, entry)| entry.check_generation != room_check_generation(id))
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale {
        let keep_placeholder = schedule.get_mut(&id).is_some_and(|entry| {
            entry.last_checked_at = None;
            entry.last_outcome = None;
            entry.backoff = false;
            entry.network_pause = None;
            entry.superseded_recheck = false;
            entry.superseded_recheck_attempts = 0;
            if entry.inflight {
                entry.discard_inflight = true;
                true
            } else {
                false
            }
        });
        if !keep_placeholder {
            schedule.remove(&id);
        }
        stats.forget_room(&id);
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
        // 等待补查超过一轮也可能只是房间多。队列已有并发限制，保留原到期
        // 时间，避免把排在后面的房间当作休眠遗留反复打散。
        if entry.paused
            || (overdue > base_dur && entry.queue.is_none() && entry.soop_review.is_none())
        {
            let first = now + Duration::from_secs(spread(id, base) as u64);
            entry.grid_at = first;
            entry.next_at = first;
            entry.interval_secs = base;
            entry.backoff = false;
            entry.paused = false;
            entry.network_pause = None;
            entry.superseded_recheck = false;
            entry.superseded_recheck_attempts = 0;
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
    entry.superseded_recheck = false;
    entry.superseded_recheck_attempts = 0;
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
    /// 结果被忽略或未形成可提交的有效房态（过期快照/身份不符/写库失败等）。
    /// 调度分支与 Ok 完全一致，但不计成功，观察结果为 unknown。
    Discarded,
    /// 旧快照已被本地刷新/录制配置/关注晋升等更新取代：不采样、不覆盖既有状态，
    /// 也不推迟整轮；健康结果保留并安排短重查。
    Superseded,
    /// 平台限流 / 网络抖动：计入退避。
    Throttled,
    /// 抖音关注房单查的普通网络错误，保留独立批查能力。
    DouyinNetwork,
    /// 原单查已由更新的关注在播结果结算，同时清除补查排期。
    DouyinHit,
    /// 成功的关注列表缺项，需要排队复查。入队本身不构成一次房态观测。
    DouyinReview(u64),
    /// SOOP 完整名单缺项或本轮选中的恢复检查。仅登记队位，不提交房态。
    SoopReview(soop_budget::Review),
    /// 仅等待在播命中或单查冷却结束，没有新的单房结果。
    ProbeDeferred,
    /// broker 冷却中：按给定秒数重排，不计失败。
    Retry(i64),
    /// 平台批量冷却中：与 `not_before` 共用同一单调截止时刻，避免 drain 延迟造成拍点漂移。
    RetryAt(Instant),
    /// 这一批实际收到了限流响应。保留统一截止时间，统计与普通冷却重试分开。
    ThrottledUntil(Instant),
    /// 本次未取得可提交的有效房态（请求失败/复核未完成/未读页），保留上次状态，不计成功也不计失败。
    Unknown,
    /// 批量鉴权被拒或关注列表未读到本房，保存所属账号，供下拍按房间错峰补查。
    BatchUnavailable(u64),
    /// 抖音关注在播流临时失败。本次即允许排队补查，不等待下一次失败。
    BatchFallback(u64),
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
    stats: MonitorStats,
) {
    tokio::spawn(async move {
        while crate::updater::waiting_for_ui() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // 启动后先等 2 秒，避免和窗口首帧抢资源。
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        let mut tray_appearance = None;
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let mut settings = settings::load(&db);
        let mut settings_at = Instant::now();
        // 房间列表缓存：单独的 Option 而不是包在 tick 里，跨拍复用（B7）。
        // 第三项单独跟踪版本以缓存「是否存在待首播抖音关注」。
        // 并行修订号记录读取时的房间快照版本，本地刷新/配置/晋升写入后立即失效重读。
        let mut rooms_cache: Option<RoomsCache> = None;
        let mut rooms_cache_meta = RoomsCacheMeta::default();
        // 每个平台各自的批量节奏：拍点只决定「什么时候发」，
        // 不替代每个房间的排期展示，也互不影响。
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let disk_checks = Arc::new(DiskProbeState::default());
        batches.insert("bilibili", BatchState::new());
        batches.insert("douyu", BatchState::new());
        batches.insert("douyin", BatchState::new());
        batches.insert("huya", BatchState::new());
        batches.insert("soop", BatchState::new());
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
            // 间隔被调成 0（关闭自动检测）时排期不清理、在途占位保留到匹配回包
            // 被 drain 消费，避免旧请求未回时重开检测再派一次（F4）。
            // 落结果用最后一次有效的间隔，避免 base=0 把网格算成一拍 0 秒。
            let base = Duration::from_secs(base_secs.max(1) as u64);
            let cap = Duration::from_secs(cap_secs.max(1) as u64);
            drain(
                &mut rx,
                &mut schedule,
                base,
                cap,
                backoff_on,
                &stats,
                base_secs > 0,
            );
            tick(
                &app,
                &db,
                &broker,
                &recorder,
                &disk_checks,
                &mut schedule,
                &tx,
                &mut rooms_cache,
                &mut rooms_cache_meta,
                &mut batches,
                base_secs,
                cap,
                backoff_on,
                &stats,
            );
            snapshot_statuses_indexed(
                &schedule,
                &statuses,
                &batches,
                &rooms_cache,
                &rooms_cache_meta.positions,
            );
            // 自动检测关闭或所有房间都被手动暂停时显示「已暂停」；
            // 活跃监控房间被网络/代理异常阻断或全部已检房间最近检查均失败时显示「异常」；
            // 只有真的还有房间在轮询时才算监控中。
            let (configured_rooms, monitoring_rooms, network_paused, checked_active, failed_active) =
                rooms_cache
                    .as_ref()
                    .map(|(_, rooms, _)| {
                        let mut active = 0usize;
                        let mut net_paused = false;
                        let mut checked = 0usize;
                        let mut failed = 0usize;
                        for room in rooms {
                            if room.monitor_paused {
                                continue;
                            }
                            active += 1;
                            if let Some(entry) = schedule.get(&room.id) {
                                if entry.network_pause.is_some() {
                                    net_paused = true;
                                }
                                if let Some(outcome) = entry.last_outcome {
                                    checked += 1;
                                    if outcome == "failed" {
                                        failed += 1;
                                    }
                                }
                            }
                        }
                        (rooms.len(), active, net_paused, checked, failed)
                    })
                    .unwrap_or((0, 0, false, 0, 0));
            let auto_monitoring = base_secs > 0;
            let monitor_error = auto_monitoring
                && monitoring_rooms > 0
                && (network_paused || (checked_active > 0 && failed_active == checked_active));
            let tray_status = TrayStatus::from_activity(
                recorder.active_count() > 0,
                monitor_error,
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

/// 同平台的匿名关注房、批量缺项和批查失败共享单查预算。
const FOLLOW_SINGLE_LIMIT: usize = 6;

#[derive(Clone)]
struct DouyinProbes {
    until: Arc<Mutex<Option<Instant>>>,
    // 排期会因暂停、删除或切换账号而失效，名额由实际请求持有至结束。
    slots: Arc<tokio::sync::Semaphore>,
}

impl Default for DouyinProbes {
    fn default() -> Self {
        Self {
            until: Default::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(FOLLOW_SINGLE_LIMIT)),
        }
    }
}

impl DouyinProbes {
    fn cooling(&self, now: Instant) -> Option<Instant> {
        self.until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|until| *until > now)
    }

    fn observe(&self, error: &PlatformError, now: Instant) {
        // Throttled 是 broker 的本地单房冷却，不能连带暂停其他房间。
        let wait = match error {
            PlatformError::UpstreamRateLimited { retry_after, .. } => *retry_after,
            PlatformError::Upstream { .. } if error.is_rate_limited() => 30,
            PlatformError::Upstream {
                code: 10011..=10013,
                ..
            } => 120,
            _ => return,
        };
        let until = now + Duration::from_secs(wait);
        let mut current = self.until.lock().unwrap_or_else(|e| e.into_inner());
        *current = Some(current.map_or(until, |old| old.max(until)));
    }
}

#[derive(Clone, Copy, Debug)]
struct QueueSlot {
    admitted: bool,
    position: Option<usize>,
    period: i64,
    wait_secs: i64,
}

#[derive(Clone, Copy)]
struct BatchGap {
    account: u64,
    fallback_at: Option<Instant>,
}

impl Schedule {
    fn douyin_live_only(&self, now: Instant) -> bool {
        self.douyin_network_backoff && self.backoff && self.next_at > now
    }

    fn fallback_since(&self, account: u64) -> Option<Instant> {
        self.batch_gap.filter(|r| r.account == account)?.fallback_at
    }
}

#[derive(Default)]
struct FallbackPlan<'a> {
    slots: HashMap<&'a str, QueueSlot>,
    probe_after: HashMap<&'static str, Instant>,
}

fn fallback_queue<'a>(
    rooms: &'a [omnirec_ipc::RoomRecord],
    schedule: &HashMap<String, Schedule>,
    sessions: [(u64, bool); 4],
    now: Instant,
) -> FallbackPlan<'a> {
    let mut plan = FallbackPlan::default();
    let mut groups: [Vec<_>; 4] = Default::default();
    for room in rooms.iter().filter(|room| !room.monitor_paused) {
        let index = match room.platform.as_str() {
            "douyu" if room.batch_follow => 0,
            "douyin" if room.batch_follow => 1,
            "huya" if room.batch_follow => 2,
            "bilibili" if is_batchable(room) => 3,
            _ => continue,
        };
        let Some(entry) = schedule.get(&room.id) else {
            continue;
        };
        let (account, logged_in) = sessions[index];
        let rejected_at = entry.fallback_since(account);
        let review = room.platform == "douyin"
            && (entry.douyin_review == Some(account) || superseded_recheck_candidate(entry));
        if !logged_in || rejected_at.is_some() || review {
            groups[index].push((room.id.as_str(), entry, rejected_at));
        }
    }
    for (platform, group) in ["douyu", "douyin", "huya", "bilibili"]
        .into_iter()
        .zip(groups)
    {
        if group.is_empty() {
            continue;
        }
        // 慢批次可能耗尽整个轮询间隔。连续鉴权失败或分页覆盖不完整时给补查至少 5 秒，
        // 避免批次刚结束就再次占满所有房间。正常批查与明确的冷却期限保持原节奏。
        if let Some(last) = group.iter().filter_map(|(_, _, last)| *last).max() {
            plan.probe_after
                .insert(platform, last + Duration::from_secs(5));
        }
        let mut free = FOLLOW_SINGLE_LIMIT;
        let mut due = Vec::new();
        // 仅用成功单查的占位拍数估计一轮耗时，排队、限流、重试不能延长旧结果。
        let ticks: usize = group
            .iter()
            .map(|(_, entry, _)| entry.last_single_ticks as usize)
            .sum();
        let period = ticks.div_ceil(FOLLOW_SINGLE_LIMIT) as i64;
        for (id, entry, _) in &group {
            if entry.inflight {
                free = free.saturating_sub(1);
            } else if entry.next_at <= now {
                due.push((entry.next_at, *id));
            }
            plan.slots.insert(
                *id,
                QueueSlot {
                    admitted: false,
                    position: None,
                    period,
                    wait_secs: 0,
                },
            );
        }
        due.sort_unstable();
        for (index, (_, id)) in due.iter().enumerate() {
            let slot = plan.slots.get_mut(id).unwrap();
            if index < free {
                slot.admitted = true;
            } else {
                let position = index - free + 1;
                slot.position = Some(position);
                slot.wait_secs =
                    (position * ticks).div_ceil(group.len() * FOLLOW_SINGLE_LIMIT) as i64;
            }
        }
    }
    plan
}

#[cfg(test)]
fn test_sessions(ready: [bool; 3]) -> [(u64, bool); 4] {
    let mut ready = ready.into_iter().chain([true]);
    ["douyu", "douyin", "huya", "bilibili"]
        .map(|p| (crate::account::recovery::identity(p), ready.next().unwrap()))
}

#[cfg(test)]
fn anonymous_due<'a>(
    rooms: &'a [omnirec_ipc::RoomRecord],
    schedule: &HashMap<String, Schedule>,
    ready: [bool; 3],
    now: Instant,
) -> HashSet<&'a str> {
    fallback_queue(rooms, schedule, test_sessions(ready), now)
        .slots
        .into_iter()
        .filter_map(|(id, slot)| slot.admitted.then_some(id))
        .collect()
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

fn soop_batch_ready() -> bool {
    crate::credential::is_ok("soop") || crate::soop_auth::verifying()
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
    soop_ready: bool,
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
    if room.platform == "soop" && soop_ready {
        return Some("soop");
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

/// 批量房间展示下一次检查时以平台真实批次拍点为基准；限流冷却和房间退避
/// 只能把时间下限推后，不得沿用单房网格 next_at。
#[cfg(test)]
fn effective_next_check_at(
    entry: &Schedule,
    batch_platform: Option<&'static str>,
    batches: &HashMap<&'static str, BatchState>,
) -> Instant {
    let batch = batch_platform.and_then(|platform| batches.get(platform));
    next_check_at(
        entry,
        batch.and_then(|b| b.at),
        batch.and_then(batch_cooldown_until),
    )
}

fn batch_cooldown_until(state: &BatchState) -> Option<Instant> {
    *state
        .not_before
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_check_at(
    entry: &Schedule,
    batch_at: Option<Instant>,
    cooldown_until: Option<Instant>,
) -> Instant {
    let Some(mut effective) = batch_at else {
        return entry.next_at;
    };
    if let Some(until) = cooldown_until {
        if until > effective {
            effective = until;
        }
    }
    if entry.backoff && !entry.douyin_network_backoff && entry.next_at > effective {
        effective = entry.next_at;
    }
    // 被本地更新取代的健康/首检房间有真正的短补查出口，倒计时必须与调度一致，
    // 不能仍显示整平台下一拍；平台冷却仍是不可突破的下限。
    if superseded_recheck_candidate(entry) {
        let short = match cooldown_until {
            Some(until) => entry.next_at.max(until),
            None => entry.next_at,
        };
        if short < effective {
            effective = short;
        }
    }
    effective
}

type RoomsCache = (Instant, Vec<omnirec_ipc::RoomRecord>, bool);

/// 房间缓存每行对应的进程内快照版本。写入方递增版本后再由 tick 按 id 局部换行，
/// 这样单个房间的手动刷新/配置修改不会迫使大列表全量重读，也不会继续派发旧行。
#[derive(Default)]
struct RoomsCacheMeta {
    revision: u64,
    positions: HashMap<String, usize>,
    membership_revision: u64,
    follows_revision: Option<u64>,
    // 与 rooms 同序，成员变化时同步重建；每拍不用再按房间 ID 重复查表。
    room_revisions: Vec<u64>,
}

fn snapshot_room_versions() -> HashMap<String, u64> {
    room_snapshot_versions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn load_rooms_cache(
    db: &Db,
    cache: &mut Option<RoomsCache>,
    meta: &mut RoomsCacheMeta,
    now: Instant,
) -> bool {
    // 版本快照必须在 list_monitor_rooms 之前取：读期间新发生的写入即使让行内容变新，
    // 其版本也只会比缓存记录更新，下一拍会按 id 再补读，不会出现旧行配新版本。
    let revision = ROOM_SNAPSHOT_REVISION.load(Ordering::Acquire);
    let versions_before = snapshot_room_versions();
    let membership_before = room_membership_revision();
    let follows_before = douyin_follows_revision();
    match db.list_monitor_rooms() {
        Ok(rooms) => {
            let (has_pending, follows_revision) = match db.has_pending_douyin_follows() {
                Ok(pending) => (pending, Some(follows_before)),
                Err(err) => {
                    // 关注池失败不能中断其他平台，也不能把失败当作空池缓存 30 秒。
                    tracing::warn!(%err, "读取待首播关注失败");
                    (cache.as_ref().is_some_and(|(_, _, pending)| *pending), None)
                }
            };
            let room_revisions = rooms
                .iter()
                .map(|room| versions_before.get(&room.id).copied().unwrap_or(0))
                .collect();
            let positions = rooms
                .iter()
                .enumerate()
                .map(|(i, room)| (room.id.clone(), i))
                .collect();
            *cache = Some((now, rooms, has_pending));
            *meta = RoomsCacheMeta {
                revision,
                positions,
                membership_revision: membership_before,
                follows_revision,
                room_revisions,
            };
            true
        }
        Err(err) => {
            tracing::warn!(%err, "读取房间列表失败");
            false
        }
    }
}

/// 刷新房间缓存：TTL 到期或全局失效才全量重读；普通房间写入按 id 局部换行。
/// 返回 false 表示本次没有安全可用的缓存快照，调用方应跳过这一拍。
fn refresh_rooms_cache(
    db: &Db,
    cache: &mut Option<RoomsCache>,
    meta: &mut RoomsCacheMeta,
    now: Instant,
) -> bool {
    let Some((at, _, _)) = cache.as_ref() else {
        return load_rooms_cache(db, cache, meta, now);
    };
    let ttl_expired = now.saturating_duration_since(*at) >= ROOMS_TTL;
    let membership_changed = meta.membership_revision != room_membership_revision();
    if ttl_expired || membership_changed {
        // 已知过期/成员已变时不能退回旧缓存继续派发：读库失败跳过本拍，下一拍重试。
        return load_rooms_cache(db, cache, meta, now);
    }
    if meta.follows_revision != Some(douyin_follows_revision()) {
        let before = douyin_follows_revision();
        match db.has_pending_douyin_follows() {
            Ok(has_pending) => {
                if let Some((_, _, pending)) = cache.as_mut() {
                    *pending = has_pending;
                }
                meta.follows_revision = Some(before);
            }
            Err(err) => tracing::warn!(%err, "读取待首播关注失败"),
        }
    }
    let revision = ROOM_SNAPSHOT_REVISION.load(Ordering::Acquire);
    if revision == meta.revision {
        return true;
    }
    let (_, rooms, _) = cache.as_mut().expect("房间缓存已初始化");
    // 直接保留位置，局部更新不会改变顺序。一次批量读前后分别核对版本。
    let dirty: Vec<_> = {
        let versions = room_snapshot_versions()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        rooms
            .iter()
            .enumerate()
            .filter_map(|(index, room)| {
                let current = versions.get(&room.id).copied().unwrap_or(0);
                (meta.room_revisions[index] != current).then_some((index, current))
            })
            .collect()
    };
    if dirty.len() >= 8 && dirty.len() * 4 >= rooms.len() {
        return load_rooms_cache(db, cache, meta, now);
    }
    if !dirty.is_empty() {
        let ids: Vec<_> = dirty
            .iter()
            .map(|&(idx, _)| rooms[idx].id.as_str())
            .collect();
        let changed = match db.monitor_room_changes(&ids) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(%err, "批量刷新监控房间失败");
                return false;
            }
        };
        if changed.len() != dirty.len() || changed.iter().any(|row| row.removed_at.is_some()) {
            return load_rooms_cache(db, cache, meta, now);
        }
        let versions = dirty.into_iter().collect::<HashMap<_, _>>();
        for mut row in changed {
            let Some(&idx) = meta.positions.get(&row.id) else {
                return load_rooms_cache(db, cache, meta, now);
            };
            let Some(mut before) = versions.get(&idx).copied() else {
                return false;
            };
            // 并发写入只重读有竞争的行。连续变化则跳过本拍，下次仍会对比版本。
            for _ in 0..2 {
                let after = room_snapshot_room_revision(&row.id);
                if before == after {
                    break;
                }
                before = after;
                match db.monitor_room(&row.id) {
                    Ok(Some(latest)) if latest.removed_at.is_none() => row = latest,
                    _ => return false,
                }
            }
            if before != room_snapshot_room_revision(&row.id) {
                return false;
            }
            meta.room_revisions[idx] = before;
            rooms[idx] = row;
        }
    }
    meta.revision = revision;
    true
}

// 从本次实际排期得到周期，不用倒计时反复延长有效期。受限批次的冷却
// 独立展示，不能用冷却时间为旧房态续期。
fn soop_planned_interval(
    entry: &Schedule,
    batch: Option<&BatchState>,
    previous: Option<&omnirec_ipc::MonitorStatus>,
    now: Instant,
) -> Option<i64> {
    let checked = entry.last_checked_at?;
    if entry.paused || entry.backoff || entry.last_outcome != Some("ok") {
        return None;
    }
    if let Some(old) = previous.filter(|old| old.last_checked_at == Some(checked)) {
        return old.planned_interval_secs;
    }
    if entry.inflight {
        return None;
    }
    // A single-room jitter belongs to the countdown only. It must not be
    // displayed as load shedding or increase the freshness window.
    if let Some(period) = entry.sample_period {
        return Some(period.max(entry.interval_secs));
    }
    if batch.is_none() && entry.soop_single_secs > 0 {
        return Some(entry.soop_single_secs.max(entry.interval_secs));
    }
    let (start, due) = batch
        .and_then(|b| b.scheduled_from.zip(b.at))
        .unwrap_or((now, entry.next_at));
    let scheduled = due.saturating_duration_since(start);
    let secs = i64::try_from(scheduled.as_secs()).ok()? + i64::from(scheduled.subsec_nanos() != 0);
    let budget = batch.map_or(entry.soop_single_secs, |batch| {
        let (count, elapsed) = *batch.soop_cost.lock().unwrap_or_else(|e| e.into_inner());
        soop_budget::period(entry.interval_secs, count, elapsed)
    });
    Some(entry.interval_secs.max(secs).max(budget).max(1))
}

#[cfg(test)]
fn snapshot_statuses(
    schedule: &HashMap<String, Schedule>,
    statuses: &MonitorStatusMap,
    batches: &HashMap<&'static str, BatchState>,
    cache: &Option<RoomsCache>,
) {
    let positions = cache
        .iter()
        .flat_map(|(_, rows, _)| rows.iter().enumerate())
        .map(|(idx, room)| (room.id.clone(), idx))
        .collect();
    snapshot_statuses_indexed(schedule, statuses, batches, cache, &positions);
}

/// 复用调度索引与状态对象。每拍仍核对代次、平台可用性和冷却后的实际倒计时。
fn snapshot_statuses_indexed(
    schedule: &HashMap<String, Schedule>,
    statuses: &MonitorStatusMap,
    batches: &HashMap<&'static str, BatchState>,
    rooms_cache: &Option<RoomsCache>,
    positions: &HashMap<String, usize>,
) {
    let now = Instant::now();
    let douyu_ready = douyu_batch_ready(crate::credential::is_ok("douyu"));
    let douyin_ready = douyin_batch_ready(crate::credential::is_ok("douyin"));
    let huya_ready = huya_batch_ready(crate::credential::is_ok("huya"));
    let soop_ready = soop_batch_ready();
    let douyin_until = batches
        .get("douyin")
        .and_then(|b| b.douyin_probes.cooling(now));
    let cooldowns: HashMap<_, _> = batches
        .iter()
        .filter_map(|(&platform, state)| Some((platform, batch_cooldown_until(state)?)))
        .collect();
    let mut guard = statuses.lock().expect("监控状态锁被污染");
    guard.retain(|id, _| schedule.contains_key(id));
    for (id, entry) in schedule {
        // 配置切换/删除恢复可能发生在 tick 之后、本函数之前：旧代次排期不得重新写回缓存。
        if entry.epoch != room_epoch(id) || entry.check_generation != room_check_generation(id) {
            guard.remove(id);
            continue;
        }
        let room = rooms_cache
            .as_ref()
            .and_then(|(_, rooms, _)| rooms.get(*positions.get(id)?))
            .filter(|room| !room.monitor_paused);
        let batch_platform = room.and_then(|room| {
            batchable_platform(room, douyu_ready, douyin_ready, huya_ready, soop_ready)
        });
        let batch = batch_platform.and_then(|platform| batches.get(platform));
        let cooldown = room.and_then(|r| cooldowns.get(r.platform.as_str()).copied());
        let mut next_at = next_check_at(entry, batch.and_then(|b| b.at), cooldown);
        let mut queue_position = None;
        if let (Some(slot), Some(room)) = (entry.queue, room) {
            let cooldown = cooldown.filter(|until| *until > now);
            let probe_until = douyin_until.filter(|_| room.platform == "douyin");
            let single_at = entry
                .next_at
                .max(probe_until.unwrap_or(now))
                .max(now + Duration::from_secs(slot.wait_secs as u64));
            next_at = if batch_platform.is_some() && entry.soop_review.is_none() {
                next_at.min(single_at)
            } else {
                single_at
            };
            if let Some(until) = cooldown {
                next_at = next_at.max(until);
            } else if !entry.inflight && probe_until.is_none() {
                queue_position = slot.position;
            }
        }
        // 只计算正常排期。冷却会推迟倒计时，但不能延长旧房态的有效期。
        let planned_interval_secs = if room.is_some_and(|r| r.platform == "soop") {
            soop_planned_interval(entry, batch, guard.get(id), now)
        } else if entry.last_outcome == Some("ok") && entry.queue.is_some() {
            entry.sample_period
        } else {
            None
        };
        let remaining = next_at.saturating_duration_since(now).as_secs() as i64;
        if let Some(status) = guard.get_mut(id) {
            status.next_check_in_secs = remaining;
            status.soop_base_secs = entry.soop_base_secs;
            status.planned_interval_secs = planned_interval_secs;
            status.queue_position = queue_position;
            status.inflight = entry.inflight;
            status.backoff = entry.backoff;
            status.throttle_streak = entry.throttle_streak;
            status.error_count = entry.error_count;
            status.last_checked_at = entry.last_checked_at;
            if status.last_outcome.as_deref() != entry.last_outcome {
                status.last_outcome = entry.last_outcome.map(str::to_owned);
            }
            continue;
        }
        guard.insert(
            id.clone(),
            omnirec_ipc::MonitorStatus {
                soop_base_secs: entry.soop_base_secs,
                room_id: id.clone(),
                next_check_in_secs: remaining,
                planned_interval_secs,
                queue_position,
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
    rx: &mut mpsc::UnboundedReceiver<CheckReply>,
    schedule: &mut HashMap<String, Schedule>,
    base: Duration,
    cap: Duration,
    backoff_on: bool,
    stats: &MonitorStats,
    monitoring_enabled: bool,
) {
    while let Ok(reply) = rx.try_recv() {
        let current_epoch = room_epoch(&reply.id);
        let current_generation = room_check_generation(&reply.id);
        if let Some(entry) = schedule.get_mut(&reply.id) {
            if !entry.inflight
                || entry.epoch != current_epoch
                || entry.inflight_token != reply.token
            {
                continue;
            }
            if !monitoring_enabled
                || entry.discard_inflight
                || entry.check_generation != current_generation
            {
                // 跨关停或跨暂停/配置代次回包：只释放占位，不恢复旧状态、不采样。
                release_discarded_inflight(entry);
                stats.forget_room(&reply.id);
                continue;
            }
            let received = Instant::now();
            // 先确认统计侧仍承认本次令牌，再改排期；暂停/关停已 forget 的旧回包
            // 不得先 apply 成旧状态，最后才在统计配对处失败。
            if !stats.record_result_tracked(
                &reply.id,
                reply.token,
                reply.outcome,
                received,
                crate::db::now_ts(),
            ) {
                release_discarded_inflight(entry);
                stats.forget_room(&reply.id);
                continue;
            }
            let effective = base.max(Duration::from_secs(entry.soop_single_secs.max(0) as u64));
            apply(
                &reply.id,
                entry,
                reply.outcome,
                effective,
                if entry.soop_single_secs > 0 {
                    cap.max(effective)
                } else {
                    cap
                },
                backoff_on,
            );
        } else {
            stats.forget_room(&reply.id);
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
    apply_at(
        id,
        entry,
        outcome,
        RetryPolicy {
            base,
            cap,
            backoff_on,
        },
        Instant::now(),
        crate::db::now_ts(),
    );
}

// 单调时间决定下一拍，墙钟时间只用于展示和统计。测试可独立推进两者。
fn apply_at(
    id: &str,
    entry: &mut Schedule,
    outcome: Outcome,
    policy: RetryPolicy,
    now: Instant,
    unix: i64,
) {
    let RetryPolicy {
        base,
        cap,
        backoff_on,
    } = policy;
    entry.inflight = false;
    entry.inflight_token = 0;
    entry.discard_inflight = false;
    entry.paused = false;
    entry.interval_secs = base.as_secs() as i64;
    let single = entry
        .single_started
        .take()
        .filter(|_| outcome != Outcome::DouyinHit);
    if matches!(outcome, Outcome::ProbeDeferred) {
        return;
    }
    if let Outcome::SoopReview(review) = outcome {
        if entry
            .soop_review
            .is_none_or(|old| old.owner != review.owner)
        {
            entry.next_at = now;
            entry.grid_at = now;
        }
        entry.soop_review = Some(review);
        return;
    }
    let soop_review = entry.soop_review.take();
    if let Outcome::DouyinReview(account) = outcome {
        // 成功列表的缺项不会推进平台拍点，也不沿用整批失败的 5 秒补查窗口。
        // 切回成功列表时保留同账号已到期的队位，不能让队尾反复从头等。
        let queued =
            entry.douyin_review == Some(account) || entry.fallback_since(account).is_some();
        entry.next_at = if queued { entry.next_at.min(now) } else { now };
        entry.grid_at = entry.next_at;
        entry.douyin_review = Some(account);
        entry.batch_gap = None;
        entry.sample_period = None;
        return;
    }
    let review = entry.douyin_review.take();
    if let Outcome::BatchUnavailable(account) | Outcome::BatchFallback(account) = outcome {
        let previous = entry.batch_gap.filter(|gap| gap.account == account);
        let immediate = matches!(outcome, Outcome::BatchFallback(_));
        entry.batch_gap = Some(BatchGap {
            account,
            fallback_at: (immediate || previous.is_some()).then_some(now),
        });
        if entry.douyin_live_only(now) {
            return;
        }
        if immediate
            && review != Some(account)
            && previous.is_none_or(|gap| gap.fallback_at.is_none())
        {
            // 首次进入队列时直接到期。后续失败不得重置队位或提前结束单查退避。
            entry.grid_at = now;
            entry.next_at = now;
        }
        // 重试批次不得把等待中的单查推回队尾，也不能覆盖仍然新鲜的单查结果。
        if previous.is_some() {
            return;
        }
    } else if matches!(outcome, Outcome::Ok | Outcome::DouyinHit) {
        if let Some(started) = single {
            if entry.queue.is_some() {
                entry.last_single_ticks = now
                    .saturating_duration_since(started)
                    .as_secs()
                    .clamp(1, 10) as u32;
            }
            // 一次性复查不延长本次房态的有效期。
            if review.is_some() {
                entry.queue = None;
            }
            entry.sample_period = soop_review
                .map(|r| r.period)
                .or_else(|| entry.queue.map(|s| s.period))
                .map(|period| period.max(entry.interval_secs));
        } else {
            entry.batch_gap = None;
            entry.queue = None;
            entry.sample_period = None;
            entry.last_single_ticks = 1;
        }
    }
    if matches!(outcome, Outcome::Superseded) {
        // 本地更新取代了旧快照：保留上一次有效结果与时间，不写成 unknown，
        // 也不清掉既有失败/退避约束。健康/首检房间由统一短补查出口调度，
        // 批量房不能再只改 next_at 而被平台拍点忽略。
        schedule_superseded_recheck(id, entry, policy, now);
        return;
    }
    entry.superseded_recheck = false;
    entry.superseded_recheck_attempts = 0;
    entry.douyin_network_backoff = matches!(outcome, Outcome::DouyinNetwork);
    entry.last_checked_at = Some(unix);
    entry.last_outcome = Some(match outcome {
        Outcome::Ok | Outcome::DouyinHit => "ok",
        Outcome::Discarded
        | Outcome::ProbeDeferred
        | Outcome::SoopReview(_)
        | Outcome::DouyinReview(_) => "unknown",
        Outcome::Superseded => "unknown",
        Outcome::Throttled | Outcome::ThrottledUntil(_) => "throttled",
        Outcome::Retry(_) | Outcome::RetryAt(_) => "retry",
        Outcome::Paused(..) => "paused",
        Outcome::Unknown | Outcome::BatchUnavailable(_) | Outcome::BatchFallback(_) => "unknown",
        Outcome::Failed | Outcome::DouyinNetwork => "failed",
    });
    entry.network_pause = match outcome {
        Outcome::Paused(_, purpose, revision) => Some((purpose, revision)),
        _ => None,
    };
    match outcome {
        Outcome::Ok | Outcome::DouyinHit | Outcome::Discarded => {
            entry.throttle_streak = 0;
            entry.error_count = 0;
            entry.backoff = false;
            // 网格点只按间隔推进；抖动只影响这一次的实际触发时刻（C6）。
            let grid = grid_next(entry.grid_at, now, base);
            entry.grid_at = grid;
            entry.next_at = add_jitter(grid, id, base.mul_f64(JITTER_PCT as f64 / 100.0))
                .max(now + Duration::from_secs(1));
        }
        Outcome::Unknown | Outcome::BatchUnavailable(_) => {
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
        Outcome::RetryAt(until) | Outcome::ThrottledUntil(until) => {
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
        Outcome::Failed | Outcome::DouyinNetwork => {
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
        Outcome::Superseded
        | Outcome::BatchFallback(_)
        | Outcome::ProbeDeferred
        | Outcome::SoopReview(_)
        | Outcome::DouyinReview(_) => {}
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
    tx: &mpsc::UnboundedSender<CheckReply>,
    rooms_cache: &mut Option<RoomsCache>,
    rooms_cache_meta: &mut RoomsCacheMeta,
    batches: &mut HashMap<&'static str, BatchState>,
    base: i64,
    cap: Duration,
    backoff_on: bool,
    stats: &MonitorStats,
) {
    // 应用正在退出：监控每秒一拍，若继续检测就会在收尾窗口里再拉起一路，
    // 第二次收尾把它杀成 0 字节会话（C1）。
    if recorder.is_shutting_down() {
        return;
    }
    // 调度仍为每秒一拍。无变化时只检查版本，定期核对全表。
    // 本地写入按房间版本增量刷新，避免旧快照被派发后才被 Superseded 拒收。
    if !refresh_rooms_cache(db, rooms_cache, rooms_cache_meta, Instant::now()) {
        return;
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
        // 不沿用关闭前的旧拍点。在途排期保留占位与令牌直到匹配回包被消费，
        // 但标记为关停派发，旧回包不得采样或恢复旧状态；同时清空路径与诊断状态。
        // 关注快照一并清掉，避免关闭/重开或登出后残留过期数据。
        mark_paused_schedule(schedule);
        stats.invalidate_inflight();
        for state in batches.values_mut() {
            state.interval = None;
            state.scheduled_from = None;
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
    let alive = &rooms_cache_meta.positions;
    schedule.retain(|id, _| alive.contains_key(id));
    stats.retain_rooms(alive);
    // 删除后重加会递增身份代次：旧排期（含在途令牌）与旧路径必须立即作废。
    let stale_epochs: Vec<String> = schedule
        .iter()
        .filter(|(id, entry)| entry.epoch != room_epoch(id))
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale_epochs {
        schedule.remove(&id);
        stats.forget_room(&id);
    }
    discard_stale_generations(schedule, stats);

    let now = Instant::now();
    let retry_policy = RetryPolicy {
        base: Duration::from_secs(base.max(1) as u64),
        cap,
        backoff_on,
    };
    resume_schedule(schedule, base, now);
    // 在同一个写入边界读取登录可用性和账号身份，整拍共用，避免新旧状态交叉。
    let sessions = {
        let _guard = crate::account::credential_write_guard();
        ["douyu", "douyin", "huya", "bilibili"].map(|platform| {
            (
                crate::account::recovery::identity(platform),
                platform == "bilibili" || crate::credential::is_ok(platform),
            )
        })
    };
    let [douyu_ready, douyin_ready, huya_ready, _] = sessions.map(|(_, ready)| ready);
    let soop_owner = soop_budget::owner();
    let soop_ready = soop_owner.is_some();
    let fallback = fallback_queue(rooms, schedule, sessions, now);
    // 本拍活跃（未暂停）的手动房：只作为关注批量接口的免费探测对象，
    // 不进入 batch_rooms、不标记 inflight，仍按自己的错峰单房排期运行。
    let mut manual_rooms_by_platform: HashMap<&'static str, Vec<&omnirec_ipc::RoomRecord>> =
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
                    .push(room);
            }
            "douyin" if !room.room_key.trim().is_empty() && !room.batch_follow => {
                manual_rooms_by_platform
                    .entry("douyin")
                    .or_default()
                    .push(room);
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
                    .push(room);
            }
            _ => {}
        }
    }
    // 批量节奏独立于单房间排期：每个平台首次按哈希散开，之后严格每间隔一次。
    // 间隔被用户改过（30s → 5m 或反过来）时不能继续按旧节奏：否则调大后
    // 仍会按旧间隔打接口，调小后房间要等旧的长间隔才被查。
    let mut batch_due = HashMap::new();
    let mut batch_inflight = HashMap::new();
    let mut batch_cooldown: HashMap<&'static str, bool> = HashMap::new();
    for platform in ["bilibili", "douyu", "douyin", "huya", "soop"] {
        let state = batches.get_mut(platform).expect("批量状态表缺少平台");
        if matches!(platform, "douyin" | "douyu" | "huya") {
            let session = match platform {
                "douyu" => sessions[0],
                "douyin" => sessions[1],
                _ => sessions[2],
            };
            let logged_in = session.1;
            state.sync_follow_session(session, now);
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
        if platform == "soop" && state.interval == Some(base) {
            if let Some(start) = state.scheduled_from {
                let (cost, elapsed) = *state.soop_cost.lock().unwrap_or_else(|e| e.into_inner());
                state.at = Some(
                    start + Duration::from_secs(soop_budget::period(base, cost, elapsed) as u64),
                );
            }
        }
        if state.interval != Some(base) {
            state.interval = Some(base);
            state.scheduled_from = None;
            state.at =
                Some(now + Duration::from_secs(spread(&format!("batch:{platform}"), base) as u64));
        }
        if platform == "soop" {
            state.sync_soop_mode(soop_owner, schedule, stats, now);
        }
        let at = state.at.get_or_insert_with(|| {
            now + Duration::from_secs(spread(&format!("batch:{platform}"), base) as u64)
        });
        if let Some(after) = fallback.probe_after.get(platform) {
            *at = (*at).max(*after);
        }
        let at = *at;
        // 上一批被平台明确限流：冷却没结束前不发下一批，也不把拍点往后推，
        // 冷却一结束就能立刻补上，而不是再白等一个完整间隔。
        let cooldown = *state
            .not_before
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A short Retry-After may expire before the next normal SOOP tick.
        let at = if platform == "soop" {
            cooldown.unwrap_or(at)
        } else {
            at
        };
        let (mut due, mut cooldown_active, clear_cooldown) = platform_batch_due(now, at, cooldown);
        if clear_cooldown {
            let mut guard = state
                .not_before
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *guard == cooldown {
                *guard = None;
            } else if let Some(newer) = *guard {
                // 并发批次刚写入更新冷却：保留更晚截止，重新判定本拍是否仍可发车。
                let (new_due, new_active, _) = platform_batch_due(now, at, Some(newer));
                due = new_due;
                cooldown_active = new_active;
            }
        }
        // 一拍只读一次。上一批恰好在遍历几千个房间时结束，也要等下拍整批派发。
        let inflight = state.inflight.load(Ordering::Acquire);
        batch_inflight.insert(platform, inflight);
        batch_due.insert(platform, due && !inflight);
        batch_cooldown.insert(platform, cooldown_active);
    }
    let anonymous_soop = if soop_ready {
        0
    } else {
        rooms
            .iter()
            .filter(|r| r.platform == "soop" && !r.monitor_paused)
            .count()
    };
    let anonymous_period = soop_budget::period(base, anonymous_soop, Duration::ZERO);
    let soop_queue = batches
        .get_mut("soop")
        .expect("SOOP 批量状态")
        .soop_stations
        .queue(rooms, schedule, now, anonymous_period, soop_owner);
    let mut batch_rooms: HashMap<&'static str, Vec<BatchCandidate>> = HashMap::new();
    let mut douyin_live_only = HashSet::new();
    let mut overlaps = Vec::new();
    let douyin_due = douyin_ready && batch_due["douyin"];
    let probe_cooling = batches["douyin"].douyin_probes.cooling(now).is_some();

    for (room_index, room) in rooms.iter().enumerate() {
        // 手动暂停监控的房间完全不参与轮询；已有录制继续，直到用户停止或平台断流。
        if room.monitor_paused {
            recorder.cancel_scene_start(&room.id);
            if schedule.remove(&room.id).is_some() {
                stats.forget_room(&room.id);
            }
            continue;
        }
        let soop_anonymous = room.platform == "soop" && !soop_ready;
        let soop_base_secs = (room.platform == "soop").then_some(base);
        let base = if soop_anonymous {
            anonymous_period
        } else {
            base
        };
        let room_monitor_epoch = room_epoch(&room.id);
        let room_monitor_generation = room_check_generation(&room.id);
        let entry = if let Some(entry) = schedule.get_mut(&room.id) {
            entry
        } else {
            schedule.entry(room.id.clone()).or_insert_with(|| {
                let first = now + Duration::from_secs(spread(&room.id, base) as u64);
                Schedule {
                    grid_at: first,
                    next_at: first,
                    interval_secs: base,
                    epoch: room_monitor_epoch,
                    check_generation: room_monitor_generation,
                    ..Default::default()
                }
            })
        };
        if entry
            .douyin_review
            .is_some_and(|account| !room.batch_follow || sessions[1] != (account, true))
        {
            entry.douyin_review = None;
        }
        if entry
            .soop_review
            .is_some_and(|r| Some(r.owner) != soop_owner)
        {
            entry.soop_review = None;
        }
        entry.queue = if room.platform == "soop" {
            soop_queue.get(room.id.as_str())
        } else {
            fallback.slots.get(room.id.as_str())
        }
        .copied();
        entry.soop_base_secs = soop_base_secs;
        entry.soop_single_secs = if soop_anonymous { base } else { 0 };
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
        if let Some(platform) =
            batchable_platform(room, douyu_ready, douyin_ready, huya_ready, soop_ready)
        {
            // 上一批还在路上时整批跳过；不要在每一拍把拍点往后推，
            // 否则长批次结束后的下一批会被硬生生拖过一个完整间隔。
            let due = batch_due.get(platform).copied().unwrap_or(false);
            let inflight = batch_inflight[platform];
            let cooldown = batch_cooldown.get(platform).copied().unwrap_or(false);
            let single_cooling = platform == "douyin" && probe_cooling;
            match plan_follow_room(entry, due, inflight, cooldown, single_cooling, now) {
                BatchRoomPlan::Batch => {
                    if platform == "douyin"
                        && (entry.douyin_live_only(now) || entry.douyin_review.is_some())
                    {
                        douyin_live_only.insert(room.id.clone());
                    }
                    // 收集时同时绑定房间快照、身份代次与缓存版本，派发前再验，
                    // 防止收集后被改配置/改房态的旧行拿新令牌或写回已清理状态。
                    let snapshot_revision = rooms_cache_meta.room_revisions[room_index];
                    let candidate = reserve_batch_candidate(
                        entry,
                        room,
                        CheckIdentity {
                            epoch: room_monitor_epoch,
                            generation: room_monitor_generation,
                        },
                        snapshot_revision,
                    );
                    batch_rooms.entry(platform).or_default().push(candidate);
                    continue;
                }
                // 两种补查都使用下方统一的单房派发、身份校验和回包处理。
                BatchRoomPlan::ShortRecheck | BatchRoomPlan::QueuedSingle => {}
                BatchRoomPlan::Skip => {
                    if platform == "douyin" && douyin_due {
                        if let Some(overlap) =
                            batches["douyin"]
                                .active_probes
                                .overlap(room, entry, sessions[1].0)
                        {
                            overlaps.push(overlap);
                        }
                    }
                    continue;
                }
            }
        }

        let anonymous = room.batch_follow
            && match room.platform.as_str() {
                "douyu" => !douyu_ready,
                "douyin" => !douyin_ready,
                "huya" => !huya_ready,
                _ => false,
            };
        // 关注房因本地更新引起的短补查也使用房间接口。手动房不经过这个入口。
        let douyin_single = room.platform == "douyin" && room.batch_follow;
        if douyin_single && probe_cooling {
            continue;
        }
        if (anonymous || room.platform == "soop" || entry.queue.is_some())
            && (!entry.queue.is_some_and(|s| s.admitted)
                || batch_cooldown
                    .get(room.platform.as_str())
                    .copied()
                    .unwrap_or(false))
        {
            continue;
        }
        // 即使旧房间已不在列表，也不能提前复用它的请求名额。拿不到时留在原位，不新建等待任务。
        let probe_slot = if douyin_single {
            let Ok(slot) = batches["douyin"]
                .douyin_probes
                .slots
                .clone()
                .try_acquire_owned()
            else {
                continue;
            };
            Some(slot)
        } else {
            None
        };
        let cached_revision = rooms_cache_meta.room_revisions[room_index];
        // 从缓存读入到真正派发之间的校验：配置代次/身份已变直接作废，
        // 本地房态写入导致缓存版本前进时也不拿旧快照发请求；短补查身份
        // 统一从条目继承，不因房间是非批量单房而退回普通拍点清零预算。
        let identity = CheckIdentity {
            epoch: room_monitor_epoch,
            generation: room_monitor_generation,
        };
        let Some(token) = dispatch_due_single_room(
            room,
            entry,
            identity,
            cached_revision,
            stats,
            retry_policy,
            now,
        ) else {
            continue;
        };

        let app = app.clone();
        let db = db.clone();
        let broker = broker.clone();
        let recorder = recorder.clone();
        let tx = tx.clone();
        let stats_task = stats.clone();
        let id = room.id.clone();
        let soop_ticket = (room.platform == "soop").then(|| {
            let state = batches.get_mut("soop").expect("SOOP 批量状态");
            let ticket = state.soop_stations.reserve(&room.id, token);
            let cursor = entry.soop_review.map(|_| state.soop_cursor.clone());
            (ticket, state.not_before.clone(), cursor)
        });
        let douyin_probe = probe_slot.map(|slot| {
            let state = batches.get_mut("douyin").expect("抖音批量状态");
            let account = sessions[1].0;
            let dispatch = douyin_probe::Dispatch::new(state, &room.id, entry, account, slot);
            // 已等待整轮的复查可与名单同拍发车，必须在 spawn 前登记。
            if douyin_due {
                if let Some(overlap) = state.active_probes.overlap(room, entry, account) {
                    overlaps.push(overlap);
                }
            }
            dispatch
        });
        let dispatch_epoch = room_monitor_epoch;
        let dispatch_generation = room_monitor_generation;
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
                    let current_epoch = room_epoch(&room.id);
                    if current_epoch != dispatch_epoch
                        || room_check_generation(&room.id) != dispatch_generation
                    {
                        return Outcome::Discarded;
                    }
                    match room_snapshot_state(&db, &room, Some(dispatch_epoch), current_epoch) {
                        SnapshotState::Current => {}
                        SnapshotState::Superseded => return Outcome::Superseded,
                        SnapshotState::Invalid => return Outcome::Discarded,
                    }
                    let matched = {
                        let _account = crate::account::credential_write_guard();
                        let guard = snapshot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        try_match_follow_snapshot(&db, &room, &guard, base, Instant::now())
                            .map(|info| (info, crate::account::recovery::identity(&room.platform)))
                    };
                    if let Some((info, account)) = matched {
                        if room_check_generation(&room.id) != dispatch_generation {
                            return Outcome::Discarded;
                        }
                        // 仅本次快照晋升允许改关注字段；仍须核对原派发 epoch 与其它配置。
                        let Some(current) =
                            snapshot_promotion_room(&db, &room, dispatch_epoch, &info)
                        else {
                            return match room_snapshot_state(
                                &db,
                                &room,
                                Some(dispatch_epoch),
                                room_epoch(&room.id),
                            ) {
                                SnapshotState::Superseded => Outcome::Superseded,
                                _ => Outcome::Discarded,
                            };
                        };
                        stats_task.note_route(&current.id, token, CheckRoute::Snapshot);
                        return check_room_info(
                            &app,
                            &db,
                            &broker,
                            &recorder,
                            &current,
                            Arc::new(info),
                            // 复用内存关注快照，不参与首次标题核对。
                            (
                                Some(dispatch_epoch),
                                ObservationSource::Snapshot(account),
                                dispatch_generation,
                            ),
                        )
                        .await;
                    }
                }
                if let Some((ticket, deadline, cursor)) = soop_ticket {
                    if !ticket.start(soop_owner).await {
                        return Outcome::ProbeDeferred;
                    }
                    if let Some(until) = soop_budget::cooling(&deadline) {
                        return Outcome::RetryAt(until);
                    }
                    if !soop_budget::still_enabled(&db) {
                        return Outcome::Discarded;
                    }
                    let check = batch_dispatch_snapshot_outcome(
                        &db,
                        &room,
                        dispatch_epoch,
                        dispatch_generation,
                    );
                    if check != Outcome::Ok {
                        return check;
                    }
                    if let Some(cursor) = cursor {
                        if !stats_task.note_route(&room.id, token, CheckRoute::Fallback) {
                            return Outcome::Discarded;
                        }
                        soop_budget::advance(&cursor, &room.id);
                    }
                    let source = soop_owner
                        .map_or(ObservationSource::Scheduled, ObservationSource::FollowProbe);
                    let outcome = check_room_with_source(
                        &app, &db, &broker, &recorder, &room, source, identity,
                    )
                    .await;
                    if let Outcome::ThrottledUntil(until) = outcome {
                        soop_budget::extend(&deadline, until);
                    }
                    return outcome;
                }
                if let Some(dispatch) = douyin_probe {
                    return dispatch
                        .run(&app, &db, &broker, &recorder, &room, &stats_task)
                        .await;
                }
                run_check(
                    &app,
                    &db,
                    &broker,
                    &recorder,
                    &room,
                    dispatch_epoch,
                    dispatch_generation,
                )
                .await
            });
            let outcome = match check.await {
                Ok(outcome) => outcome,
                Err(err) => {
                    tracing::warn!(%err, "房间检测任务异常退出");
                    Outcome::Failed
                }
            };
            let _ = tx.send(CheckReply { id, token, outcome });
        });
    }

    for platform in ["bilibili", "douyu", "douyin", "huya", "soop"] {
        if !batch_due.get(platform).copied().unwrap_or(false) {
            continue;
        }
        let state = batches.get_mut(platform).expect("批量状态表缺少平台");
        let candidates = batch_rooms.remove(platform).unwrap_or_default();
        let had_candidates = !candidates.is_empty();
        // 批量派发：本批每个会回传结果的房间都记录同一个派发起点与实际路径 batch。
        // 派发前按绑定的缓存版本/身份代次再验，旧快照不得进入本批或拿到新令牌。
        let dispatch_at = Instant::now();
        let PreparedBatch {
            rooms,
            identities: identity_map,
            tokens: token_map,
        } = prepare_batch_dispatch(
            platform,
            candidates,
            schedule,
            stats,
            dispatch_at,
            retry_policy,
            now,
        );
        let overlapping = if platform == "douyin" {
            std::mem::take(&mut overlaps)
        } else {
            Vec::new()
        };
        if had_candidates && rooms.is_empty() && overlapping.is_empty() {
            // 收集后的候选全部被配置/身份变化或本地更新作废：不推进平台拍点，
            // 下一拍按最新缓存和新代次重新判断，避免旧状态回写或整周期漏检。
            continue;
        }
        // 无论这一拍有没有可批量房间都推进拍点：没有该平台房间时不能每秒
        // 重复走一遍「到期但没有批次」的分支。
        state.scheduled_from = Some(now);
        state.at = Some((now + Duration::from_secs(base as u64)).max(now + Duration::from_secs(1)));
        let douyin_pending_only = platform == "douyin" && douyin_ready && has_pending_douyin;
        let has_required_work = !rooms.is_empty() || douyin_pending_only || !overlapping.is_empty();
        let probe_platform = matches!(platform, "douyin" | "douyu" | "huya");
        let manual_rooms = manual_rooms_by_platform
            .remove(platform)
            .unwrap_or_default();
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
        } else if !has_required_work {
            continue;
        }
        // 只有真正发车的异步批次才需要持有房间资料。
        let probe_rooms: Vec<_> = manual_rooms.into_iter().cloned().collect();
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
        let tokens = Arc::new(token_map);
        let identities = Arc::new(identity_map);
        let soop_requests = (platform == "soop").then(|| {
            Arc::new(soop_budget::Round::new(
                base,
                soop_owner.expect("SOOP 只有登录后才派发关注列表"),
                state.soop_cursor.clone(),
                state.not_before.clone(),
            ))
        });
        let reporter = BatchReporter {
            douyin_probes: state.douyin_probes.clone(),
            douyin_live_only: if platform == "douyin" {
                Arc::new(std::mem::take(&mut douyin_live_only))
            } else {
                Default::default()
            },
            soop_requests: soop_requests.clone(),
            tx: tx.clone(),
            completed: completed.clone(),
            tokens: tokens.clone(),
            stats: stats.clone(),
        };
        let inflight = state.inflight.clone();
        let not_before = state.not_before.clone();
        let missing_streaks = state.missing.clone();
        let unfollow_misses = state.unfollow_misses.clone();
        let follow_snapshot = state.follow_snapshot.clone();
        let manual_probe = state.manual_probe.clone();
        let batch_pause = state.pause.clone();
        let completed_cost = state.soop_cost.clone();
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
                    reporter,
                    identities,
                    not_before,
                    missing_streaks,
                    unfollow_misses,
                    follow_snapshot,
                    manual_probe,
                    batch_pause,
                    overlapping,
                ),
            ));
            if let Err(err) = guard.await {
                tracing::warn!(%err, platform, "批量检测任务异常退出");
                let sent = completed_ids(&completed);
                for id in ids {
                    if !sent.contains(&id) {
                        let token = tokens.get(&id).copied().unwrap_or(0);
                        let _ = tx.send(CheckReply {
                            id,
                            token,
                            outcome: Outcome::Failed,
                        });
                    }
                }
            }
            if let Some(requests) = soop_requests {
                let (pages, queued_checks) = requests.counts();
                let room_results = completed_ids(&completed).len();
                let elapsed = dispatch_at.elapsed();
                if let Some(cost) = requests.list_cost(elapsed) {
                    *completed_cost.lock().unwrap_or_else(|e| e.into_inner()) = cost;
                }
                tracing::debug!(
                    platform,
                    pages,
                    queued_checks,
                    room_results,
                    elapsed_ms = elapsed.as_millis() as u64,
                    "SOOP 本轮列表请求、补查入队和回包数量"
                );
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
fn completed_ids(completed: &Mutex<HashSet<String>>) -> std::sync::MutexGuard<'_, HashSet<String>> {
    completed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 只包围同步提交。不得在关注请求、房间锁等待或自动开录期间持有凭据锁。
fn douyin_commit<T>(account: u64, write: impl FnOnce() -> T) -> Option<T> {
    let _account = crate::account::credential_write_guard();
    (account == crate::account::recovery::identity("douyin")).then(write)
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
    reporter: BatchReporter,
    identities: Arc<HashMap<String, CheckIdentity>>,
    not_before: Arc<Mutex<Option<Instant>>>,
    missing_streaks: Arc<Mutex<HashMap<String, u32>>>,
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    follow_snapshot: Arc<Mutex<Option<FollowSnapshot>>>,
    manual_probe: Arc<Mutex<ManualProbeState>>,
    batch_pause: BatchPause,
    overlapping: Vec<douyin_probe::Overlap>,
) {
    use crate::platform::douyin_follow;

    let started = Instant::now();
    let total = rooms.len();
    // 本轮关注在播流的真实发起时刻供批量结果对账，不能用返回时刻。
    let request_started = Instant::now();
    let probe_identities: Vec<CheckIdentity> = probe_rooms
        .iter()
        .map(|room| CheckIdentity {
            epoch: room_epoch(&room.id),
            generation: room_check_generation(&room.id),
        })
        .collect();
    let account = crate::account::recovery::identity("douyin");
    match crate::account::recovery::follow("douyin", douyin_follow::fetch_live_follows).await {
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
            // 先唤醒与本拍重叠的单查。只交付明确的在播结果，沿用原令牌和房间代次。
            for pending in overlapping {
                if let Some(live) = match_douyin_live_follow(
                    &pending.room,
                    &by_web_rid,
                    &by_uid,
                    &by_internal_room_id,
                ) {
                    pending.publish(account, request_started, live);
                }
            }
            // 成功拉到在播关注流后立即写入内存快照：手动房到达自己的错峰
            // 单房拍点时可零请求命中并自动晋升为批量状态。
            let snapshot = FollowSnapshot {
                account,
                fetched_at: Instant::now(),
                data: FollowSnapshotData::Douyin {
                    by_web_rid: by_web_rid.clone(),
                    by_uid: by_uid.clone(),
                    by_internal: by_internal_room_id.clone(),
                },
            };
            let discard_batch = || {
                for room in &rooms {
                    reporter.send(&room.id, Outcome::Discarded);
                }
            };
            if douyin_commit(account, || {
                *follow_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
            })
            .is_none()
            {
                discard_batch();
                return;
            }

            // 免费搭便车探测到的手动房：命中即立即晋升，并统计命中数维护探测退避。
            let mut probe_hits = 0usize;
            for (room, sent) in probe_rooms.iter().zip(probe_identities) {
                if let Some(live) =
                    match_douyin_live_follow(room, &by_web_rid, &by_uid, &by_internal_room_id)
                {
                    let _commit = recorder.room_commit(&room.id).await;
                    let _account = crate::account::credential_write_guard();
                    if account != crate::account::recovery::identity("douyin")
                        || !matches!(
                            batch_dispatch_snapshot_outcome(&db, room, sent.epoch, sent.generation),
                            Outcome::Ok
                        )
                    {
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
            if douyin_commit(account, || {
                update_manual_probe_after_batch(
                    &manual_probe,
                    manual_probe_only,
                    probe_rooms.len(),
                    probe_hits,
                )
            })
            .is_none()
            {
                discard_batch();
                return;
            }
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
                            let _account = crate::account::credential_write_guard();
                            if account != crate::account::recovery::identity("douyin") {
                                discard_batch();
                                return;
                            }
                            let batch_identity = identities.get(&room.id).copied();
                            let snapshot_ok = batch_identity.is_some_and(|identity| {
                                matches!(
                                    batch_dispatch_snapshot_outcome(
                                        &db,
                                        room,
                                        identity.epoch,
                                        identity.generation
                                    ),
                                    Outcome::Ok
                                )
                            });
                            if snapshot_ok {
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
                        let Some(promotion) = douyin_commit(account, || {
                            douyin_follow::promote_live(&db, &app, live, &follow)
                        }) else {
                            discard_batch();
                            return;
                        };
                        match promotion {
                            Ok(Some((room_id, info))) => {
                                promoted += 1;
                                match db.get_room(&room_id) {
                                    Ok(Some(promoted_room)) => {
                                        if !promoted_room.monitor_paused {
                                            let generation =
                                                room_check_generation(&promoted_room.id);
                                            let _ = check_room_info_deferred(
                                                &app,
                                                &db,
                                                &broker,
                                                &recorder,
                                                &promoted_room,
                                                Arc::new(info),
                                                (
                                                    ObservationSource::FollowBatch(
                                                        request_started,
                                                        room_epoch(&promoted_room.id),
                                                        account,
                                                    ),
                                                    generation,
                                                ),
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
                    // 请求期间用户暂停监控：旧回包不再计为有效检查样本或路径。
                    reporter.stats.forget_room(&room.id);
                    reporter.send(&room.id, Outcome::Discarded);
                    continue;
                }
                match match_douyin_live_follow(room, &by_web_rid, &by_uid, &by_internal_room_id) {
                    Some(live) => {
                        let Some(identity) = identities.get(&room.id).copied() else {
                            reporter.send(&room.id, Outcome::Discarded);
                            continue;
                        };
                        if douyin_commit(account, || {
                            clear_batch_missing(&missing_streaks, &room.id);
                            clear_batch_missing(&unfollow_misses, &room.id);
                        })
                        .is_none()
                        {
                            discard_batch();
                            return;
                        }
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
                            (
                                ObservationSource::FollowBatch(
                                    request_started,
                                    identity.epoch,
                                    account,
                                ),
                                identity.generation,
                            ),
                        )
                        .await;
                        reporter.send(&room.id, outcome);
                    }
                    // 已排队的复查保留原队位，不重复抽查、合成离线或累积取关证据。
                    // 单查退避中的房间也只消费明确在播的命中。
                    None if reporter.douyin_live_only.contains(&room.id) => {
                        reporter.send(&room.id, Outcome::ProbeDeferred);
                    }
                    None => missed_rooms.push(room.clone()),
                }
            }

            let offline_budget = if reporter.douyin_probes.cooling(Instant::now()).is_some() {
                0
            } else {
                DOUYIN_OFFLINE_PROBE_MAX_PER_TICK
            };
            let Some(to_probe) = douyin_commit(account, || {
                select_douyin_offline_probes(
                    &missed_rooms,
                    |id| recorder.is_recording(id),
                    &missing_streaks,
                    offline_budget,
                )
            }) else {
                discard_batch();
                return;
            };
            // 只回传入队意图。单房请求由调度器独立派发，不持有整批在途标志。
            for room in missed_rooms {
                if to_probe.contains(&room.id) {
                    reporter.send(&room.id, Outcome::DouyinReview(account));
                } else {
                    let Some(identity) = identities.get(&room.id).copied() else {
                        reporter.send(&room.id, Outcome::Discarded);
                        continue;
                    };
                    let info = Arc::new(offline_room_info(&room));
                    let outcome = check_room_info_deferred(
                        &app,
                        &db,
                        &broker,
                        &recorder,
                        &room,
                        info,
                        (
                            ObservationSource::FollowBatch(
                                request_started,
                                identity.epoch,
                                account,
                            ),
                            identity.generation,
                        ),
                    )
                    .await;
                    reporter.send(&room.id, outcome);
                }
            }

            tracing::debug!(
                target: "omnirec_lib::monitor",
                platform = "douyin",
                rooms = total,
                lives = lives.len(),
                promoted,
                queued_reviews = to_probe.len(),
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
                reporter.send(&room.id, Outcome::RetryAt(until));
            }
        }
        Err(err)
            if matches!(err, PlatformError::AccountChanged)
                || (err.is_auth_expired() && !err.is_risk_blocked()) =>
        {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            // Account recovery already ran. A confirmed expiry will move these
            // rooms to the staggered anonymous schedule on the next tick.
            tracing::warn!(
                platform = "douyin",
                rooms = rooms.len(),
                "关注接口鉴权未通过或账号已变更，保留房态并错峰重排"
            );
            for room in &rooms {
                reporter.send(
                    &room.id,
                    if matches!(err, PlatformError::AccountChanged) {
                        Outcome::Discarded
                    } else {
                        Outcome::BatchUnavailable(account)
                    },
                );
            }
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
                reporter.send(&room.id, Outcome::RetryAt(until));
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
            send_proxy_pause_outcomes(&reporter, &rooms, wait, revision);
        }
        Err(err) => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform = "douyin",
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "抖音关注在播流失败，保留房态并在批次之间排队补查"
            );
            for room in &rooms {
                reporter.send(&room.id, Outcome::BatchFallback(account));
            }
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

/// 只有成功列表实际缺项后的复查能提供取关证据，批量请求失败或匿名单查均不能。
fn commit_douyin_review(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    identity: CheckIdentity,
    account: u64,
    live: Option<bool>,
    misses: &Mutex<HashMap<String, u32>>,
) {
    douyin_commit(account, || {
        if room_epoch(&room.id) != identity.epoch
            || room_check_generation(&room.id) != identity.generation
        {
            return;
        }
        match live {
            Some(true) => note_douyin_unfollow_miss(db, room, misses),
            Some(false) => clear_batch_missing(misses, &room.id),
            None => {}
        }
    });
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
    soop_sources: std::collections::BTreeMap<String, String>,
    statuses: Vec<omnirec_ipc::LiveStatus>,
    rejected_uids: HashSet<String>,
    unresolved_uids: HashSet<String>,
    unresolved_room_ids: HashSet<String>,
    incomplete_coverage: bool,
    cooldown: Option<u64>,
    unreviewed: usize,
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
    /// 翻页中断或达到上限：重复未覆盖才进入有界轮转，不计取关、不改 batch_follow。
    Unread,
    /// 查询失败/复核未完成：保留上次有效房态，不计缺项、不降级单查。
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
        return BatchMissAction::Unread;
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
    reporter: BatchReporter,
    identities: Arc<HashMap<String, CheckIdentity>>,
    not_before: Arc<Mutex<Option<Instant>>>,
    missing_streaks: Arc<Mutex<HashMap<String, u32>>>,
    unfollow_misses: Arc<Mutex<HashMap<String, u32>>>,
    follow_snapshot: Arc<Mutex<Option<FollowSnapshot>>>,
    manual_probe: Arc<Mutex<ManualProbeState>>,
    batch_pause: BatchPause,
    overlapping: Vec<douyin_probe::Overlap>,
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
            reporter,
            identities,
            not_before,
            missing_streaks,
            unfollow_misses,
            follow_snapshot,
            manual_probe,
            batch_pause,
            overlapping,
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
        _ => keys.extend(
            rooms
                .iter()
                .filter_map(|room| room.platform_uid.as_deref().map(str::trim))
                .filter(|uid| !uid.is_empty())
                .map(str::to_owned),
        ),
    }
    let key_count = keys.len() + huya_required.len();
    let probe_identities: Vec<CheckIdentity> = probe_rooms
        .iter()
        .map(|room| CheckIdentity {
            epoch: room_epoch(&room.id),
            generation: room_check_generation(&room.id),
        })
        .collect();
    // 本轮批量请求的真实发起时刻（不是返回/落库时刻），供标题核对和旧回包区分。
    let request_started = Instant::now();
    let session = crate::account::recovery::Session::capture(platform);
    let account = reporter
        .soop_requests
        .as_ref()
        .map_or(session.identity, |r| r.owner);
    let fetched: Result<BatchFetchResult, crate::platform::PlatformError> = if platform == "soop" {
        crate::platform::soop_follow::batch(reporter.soop_requests.as_deref())
            .await
            .map(|(page, _)| {
                let statuses = page.items;
                let incomplete_coverage = !page.complete;
                BatchFetchResult {
                    soop_sources: page.start_sources,
                    statuses,
                    incomplete_coverage,
                    ..Default::default()
                }
            })
    } else if platform == "douyu" {
        crate::account::recovery::follow("douyu", || {
            crate::platform::douyu_follow::fetch_live_statuses(&keys, &probe_uids)
        })
        .await
        .map(|batch| BatchFetchResult {
            statuses: batch.statuses,
            incomplete_coverage: batch.coverage.incomplete,
            ..Default::default()
        })
    } else if platform == "huya" {
        match crate::account::recovery::follow("huya", || {
            crate::platform::huya_follow::fetch_live_statuses(
                &huya_required,
                &probe_uids,
                &probe_room_keys,
            )
        })
        .await
        {
            // 关注列表把重播也算在播：只复核在播项；未复核项单独标记，
            // 不进入可提交状态，也不能拿来开停录。
            Ok(batch) => {
                let targets = huya_review_targets(&rooms, &batch.statuses);
                crate::platform::huya_follow::confirm_live_progress(
                    &broker,
                    session,
                    batch.statuses,
                    async |status: omnirec_ipc::LiveStatus, at: Option<Instant>| {
                        let Some(indices) = targets.get(&status.uid) else {
                            return status;
                        };
                        for &index in indices {
                            let room = &rooms[index];
                            let Some(identity) = identities.get(&room.id) else {
                                continue;
                            };
                            if session.check_identity(platform).is_err() {
                                return status;
                            }
                            clear_batch_missing(&missing_streaks, &room.id);
                            let info = Arc::new(batch_room_info(&status, room, platform));
                            let source = ObservationSource::FollowBatch(
                                at.unwrap_or(request_started),
                                identity.epoch,
                                account,
                            );
                            let outcome = check_room_info_deferred(
                                &app,
                                &db,
                                &broker,
                                &recorder,
                                room,
                                info,
                                (source, identity.generation),
                            )
                            .await;
                            reporter.send(&room.id, outcome);
                        }
                        status
                    },
                )
                .await
                .map(|outcome| {
                    let mut result = BatchFetchResult {
                        statuses: outcome.reviewed,
                        incomplete_coverage: batch.coverage.incomplete,
                        unreviewed: outcome.unreviewed.len(),
                        cooldown: broker.huya_review.deadline().map(|at| {
                            let remaining = at.saturating_duration_since(Instant::now());
                            remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
                        }),
                        ..Default::default()
                    };
                    for item in &outcome.unreviewed {
                        result.mark_unresolved_status(item);
                    }
                    result
                })
            }
            Err(err) => Err(err),
        }
    } else {
        crate::platform::bilibili::fetch_live_statuses(&keys)
            .await
            .map(|batch| {
                let mut result = BatchFetchResult {
                    statuses: batch.statuses,
                    rejected_uids: batch.rejected.into_iter().collect(),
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
    let current = || {
        if platform == "soop" && account != crate::soop_auth::identity() {
            return Err(PlatformError::AccountChanged);
        }
        session.check_identity(platform)
    };
    match fetched.and_then(|batch| current().map(|_| batch)) {
        Ok(batch) => {
            let BatchFetchResult {
                soop_sources,
                statuses,
                rejected_uids,
                unresolved_uids,
                unresolved_room_ids,
                incomplete_coverage,
                cooldown,
                unreviewed: confirm_failed,
            } = batch;
            let partial_until = cooldown.map(|wait| Instant::now() + Duration::from_secs(wait));
            if let Some(until) = partial_until {
                *not_before.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
            }
            let returned = statuses.len();
            let live = statuses.iter().filter(|status| status.is_live).count();
            let mut unresolved = 0usize;
            let mut missing_rooms: Vec<omnirec_ipc::RoomRecord> = Vec::new();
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
                by_key
                    .entry(status.uid.trim().to_string())
                    .or_insert(status);
            }
            // 斗鱼/虎牙：把本拍关注列表结果写入内存快照，供手动房在各自
            // 错峰单房拍点零请求命中晋升；同时立即晋升本拍免费探测命中的手动房。
            let mut probe_hits = 0usize;
            if matches!(platform, "douyu" | "huya") {
                let snapshot = FollowSnapshot {
                    account,
                    // 翻页和虎牙在播复核可能跨过整个监控间隔，不能在收尾时给早期结果续期。
                    fetched_at: request_started,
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
                        for (room, sent) in probe_rooms.iter().zip(probe_identities) {
                            let matched = if platform == "huya" {
                                match_huya_follow_status(room, by_uid, by_room_id, by_short_id)
                            } else {
                                by_uid.get(room.room_key.trim())
                            };
                            if let Some(status) = matched {
                                let _commit = recorder.room_commit(&room.id).await;
                                if !matches!(
                                    batch_dispatch_snapshot_outcome(
                                        &db,
                                        room,
                                        sent.epoch,
                                        sent.generation
                                    ),
                                    Outcome::Ok
                                ) {
                                    continue;
                                }
                                let _account = crate::account::credential_write_guard();
                                if session.check_identity(platform).is_err() {
                                    break;
                                }
                                maybe_promote_follow_room(&db, platform, room, status);
                                probe_hits += 1;
                            }
                        }
                    }
                }
                let _account = crate::account::credential_write_guard();
                if session.check_identity(platform).is_ok() && crate::credential::is_ok(platform) {
                    *follow_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
                }
            }
            for room in rooms {
                if current().is_err() {
                    reporter.send(&room.id, Outcome::Discarded);
                    continue;
                }
                let Some(identity) = identities.get(&room.id).copied() else {
                    reporter.send(&room.id, Outcome::Discarded);
                    continue;
                };
                let sent = identity.epoch;
                let matched = if platform == "huya" {
                    // 复核成功项已即时结算，聚合结果只供手动探测和快照使用。
                    if reporter
                        .completed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&room.id)
                    {
                        continue;
                    }
                    None
                } else if matches!(platform, "douyu" | "soop") {
                    by_key.get(room.room_key.trim())
                } else {
                    room.platform_uid
                        .as_deref()
                        .map(str::trim)
                        .and_then(|key| by_key.get(key))
                };
                // Favorites alone cannot prove that a replacement broadcast is a new scene.
                let matched = matched.filter(|s| {
                    platform != "soop"
                        || !room.is_live
                        || !s.is_live
                        || room.internal_room_id.is_none()
                        || s.short_id == room.internal_room_id
                });
                match matched {
                    Some(status) => {
                        clear_batch_missing(&missing_streaks, &room.id);
                        // 正式批量房已带 batch_follow。此处预写 UID 会改 updated_at，
                        // 使本轮回包被自己的快照检查拒绝。交给房态提交一起写入。
                        let mut info = batch_room_info(status, &room, platform);
                        if platform == "soop" {
                            let incoming = soop_sources.get(&status.uid).map(String::as_str);
                            if room.internal_room_id != status.short_id
                                || !room.is_live
                                || crate::platform::soop::prefer_start(
                                    room.started_at,
                                    room.soop_start_source.as_deref(),
                                    status.started_at,
                                    incoming,
                                )
                            {
                                info.started_at = status.started_at;
                                info.extra["soopStartSource"] = serde_json::json!(incoming);
                                crate::scene::mark_started_at_from_response(
                                    &mut info.extra,
                                    status.started_at.is_some(),
                                );
                            }
                        }
                        let info = Arc::new(info);
                        // 先写状态、推事件，再把开录/停录扔到独立任务：
                        // 第 50 个房间不该等前 49 个 ffmpeg 启动完才更新。
                        let outcome = check_room_info_deferred(
                            &app,
                            &db,
                            &broker,
                            &recorder,
                            &room,
                            info,
                            (
                                ObservationSource::FollowBatch(request_started, sent, account),
                                identity.generation,
                            ),
                        )
                        .await;
                        reporter.send(&room.id, outcome);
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
                                reporter.send(
                                    &room.id,
                                    Outcome::RetryAt(partial_until.expect("checked is_some")),
                                );
                            }
                            BatchMissAction::Unread => {
                                unresolved += 1;
                                reporter.send(&room.id, Outcome::BatchUnavailable(account));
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
                                let rejected = room
                                    .platform_uid
                                    .as_deref()
                                    .is_some_and(|uid| rejected_uids.contains(uid.trim()));
                                reporter.send(
                                    &room.id,
                                    if rejected {
                                        Outcome::BatchUnavailable(account)
                                    } else {
                                        Outcome::Unknown
                                    },
                                );
                            }
                            BatchMissAction::SingleCheck if platform == "soop" => {
                                // 不在名单任务里排队、查库或等待开录，实际发车时重新核对快照。
                                missing_rooms.push(room);
                            }
                            BatchMissAction::SingleCheck => {
                                match batch_dispatch_snapshot_outcome(
                                    &db,
                                    &room,
                                    sent,
                                    identity.generation,
                                ) {
                                    Outcome::Ok => {}
                                    outcome => {
                                        // 请求期间暂停/改配置/移除重加或本地刷新：
                                        // 旧快照不得触发降级或单房回退。
                                        reporter.send(&room.id, outcome);
                                        continue;
                                    }
                                }
                                let key = if matches!(platform, "douyu" | "soop") {
                                    room.room_key.as_str()
                                } else {
                                    room.platform_uid
                                        .as_deref()
                                        .unwrap_or(room.room_key.as_str())
                                };
                                let (misses, degraded) =
                                    if matches!(platform, "douyu" | "huya") && !room.batch_follow {
                                        (0, false)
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
                                let fallback_room = if degraded {
                                    let Some(current) = degraded_room_snapshot(&db, &room, sent)
                                    else {
                                        let outcome = batch_dispatch_snapshot_outcome(
                                            &db,
                                            &room,
                                            sent,
                                            identity.generation,
                                        );
                                        reporter.send(
                                            &room.id,
                                            if matches!(outcome, Outcome::Superseded) {
                                                Outcome::Superseded
                                            } else {
                                                Outcome::Discarded
                                            },
                                        );
                                        continue;
                                    };
                                    if room_check_generation(&room.id) != identity.generation {
                                        reporter.send(&room.id, Outcome::Discarded);
                                        continue;
                                    }
                                    current
                                } else {
                                    room
                                };
                                missing_rooms.push(fallback_room);
                            }
                        }
                    }
                }
            }
            // 缺失 UID 的单查并发跑：它们本来就互不依赖，串行只会让
            // 一个慢接口拖住整批结果。
            let missing = missing_rooms.len();
            if incomplete_coverage && platform == "soop" {
                missing_rooms = recovery_rooms(missing_rooms, &reporter);
            }
            fallback_single_checks(
                &app,
                &db,
                &broker,
                &recorder,
                &missing_rooms,
                &identities,
                &reporter,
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
            let wait = err
                .retry_after()
                .unwrap_or(30)
                .max(if platform == "soop" { 1 } else { 5 });
            let until = Instant::now() + Duration::from_secs(wait);
            let until = if platform == "soop" {
                soop_budget::extend(&not_before, until)
            } else {
                *not_before.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
                until
            };
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                retry_after = wait,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态被限流，整平台冷却"
            );
            for room in rooms {
                let outcome =
                    if platform == "soop" && !matches!(err, PlatformError::Throttled { .. }) {
                        Outcome::ThrottledUntil(until)
                    } else {
                        Outcome::RetryAt(until)
                    };
                reporter.send(&room.id, outcome);
            }
        }
        Err(err) if platform == "soop" && err.is_auth_expired() => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            let rooms = recovery_rooms(rooms, &reporter);
            fallback_single_checks(
                &app,
                &db,
                &broker,
                &recorder,
                &rooms,
                &identities,
                &reporter,
            )
            .await;
        }
        Err(err)
            if matches!(err, PlatformError::AccountChanged)
                || (err.is_auth_expired() && !err.is_risk_blocked()) =>
        {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            // Account recovery already ran. A confirmed expiry will move these
            // rooms to the staggered anonymous schedule on the next tick.
            tracing::warn!(
                platform = platform,
                rooms = rooms.len(),
                "关注接口鉴权未通过或账号已变更，保留房态并错峰重排"
            );
            for room in &rooms {
                reporter.send(
                    &room.id,
                    if matches!(err, PlatformError::AccountChanged) {
                        Outcome::Discarded
                    } else {
                        Outcome::BatchUnavailable(account)
                    },
                );
            }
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
                reporter.send(&room.id, Outcome::RetryAt(until));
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
            send_proxy_pause_outcomes(&reporter, &rooms, wait, revision);
        }
        Err(err) => {
            defer_manual_probe_on_error(&manual_probe, manual_probe_only);
            tracing::warn!(
                error = %err,
                platform,
                rooms = rooms.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "批量状态失败，按平台预算降级单房间检查"
            );
            let rooms = recovery_rooms(rooms, &reporter);
            fallback_single_checks(
                &app,
                &db,
                &broker,
                &recorder,
                &rooms,
                &identities,
                &reporter,
            )
            .await;
        }
    }
}

// 列表失败或不完整时只选取本轮预算内的补查，完整名单则由调度器公平轮转。
fn recovery_rooms(
    mut rooms: Vec<omnirec_ipc::RoomRecord>,
    reporter: &BatchReporter,
) -> Vec<omnirec_ipc::RoomRecord> {
    if let Some(round) = &reporter.soop_requests {
        round.rotate(&mut rooms, |r| &r.id);
        for room in rooms.drain(round.recovery_limit().min(rooms.len())..) {
            reporter.send(&room.id, Outcome::Unknown);
        }
        // Cursor moves only on a real dispatch. A mid-round 429 must not
        // starve the same queued rooms every time recovery resumes.
    }
    rooms
}

/// 批量失败或覆盖不全时补查选中的房间。
///
/// 登录态失效与普通网络错误都走这里；缺失房间的单查也复用同样的并发方式，
/// 避免一个慢接口串行拖住整批结果。
async fn fallback_single_checks(
    app: &AppHandle,
    db: &Arc<Db>,
    broker: &Arc<StreamBroker>,
    recorder: &Arc<Recorder>,
    rooms: &[omnirec_ipc::RoomRecord],
    identities: &HashMap<String, CheckIdentity>,
    reporter: &BatchReporter,
) {
    if let Some(round) = &reporter.soop_requests {
        round.enqueue(rooms, reporter);
        return;
    }
    for chunk in rooms.chunks(6) {
        futures_util::future::join_all(chunk.iter().map(|room| {
            let reporter = reporter.clone();
            let room = room.clone();
            async move {
                let Some(identity) = identities.get(&room.id).copied() else {
                    reporter.send(&room.id, Outcome::Discarded);
                    return;
                };
                match batch_dispatch_snapshot_outcome(
                    db,
                    &room,
                    identity.epoch,
                    identity.generation,
                ) {
                    Outcome::Ok => {}
                    outcome => {
                        // 批量回退也不能让旧派发的快照跨暂停/改配置/移除重加落库或发请求。
                        reporter.send(&room.id, outcome);
                        return;
                    }
                }
                // 真正发起单房回退前更新路径；不把样本重复派发，只更新同一令牌路径。
                reporter.note_route(&room.id, CheckRoute::Fallback);
                let outcome = run_check(
                    app,
                    db,
                    broker,
                    recorder,
                    &room,
                    identity.epoch,
                    identity.generation,
                )
                .await;
                reporter.send(&room.id, outcome);
            }
        }))
        .await;
    }
}

/// 虎牙关注列表命中查找：优先按 `platform_uid`，手动房尚缺 UID 时按 `room_key` 匹配数字房号或别名。
/// 先用整份列表消解旧 UID、数字房号和别名冲突。完成顺序不能改变匹配结果。
fn huya_review_targets(
    rooms: &[omnirec_ipc::RoomRecord],
    statuses: &[omnirec_ipc::LiveStatus],
) -> HashMap<String, Vec<usize>> {
    let mut by_uid = HashMap::new();
    let mut by_room = HashMap::new();
    let mut by_short = HashMap::new();
    for status in statuses {
        by_uid
            .entry(status.uid.trim().to_string())
            .or_insert(status);
        for (id, index) in [
            (&status.room_id, &mut by_room),
            (&status.short_id, &mut by_short),
        ] {
            if let Some(id) = id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
                index.entry(id.to_ascii_lowercase()).or_insert(status);
            }
        }
    }
    let mut targets = HashMap::<String, Vec<usize>>::new();
    for (idx, room) in rooms.iter().enumerate() {
        if let Some(status) = match_huya_follow_status(room, &by_uid, &by_room, &by_short) {
            targets.entry(status.uid.clone()).or_default().push(idx);
        }
    }
    targets
}

fn match_huya_follow_status<'a, T: std::borrow::Borrow<omnirec_ipc::LiveStatus>>(
    room: &omnirec_ipc::RoomRecord,
    by_uid: &'a HashMap<String, T>,
    by_room_id: &'a HashMap<String, T>,
    by_short_id: &'a HashMap<String, T>,
) -> Option<&'a omnirec_ipc::LiveStatus> {
    let key = room.room_key.trim();
    if let Some(uid) = room
        .platform_uid
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
    {
        if let Some(entry) = by_uid.get(uid) {
            let status = entry.borrow();
            // 旧 UID 指向另一间时，优先使用本轮明确属于当前数字房号的结果。
            if !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_digit())
                && status.room_id.as_deref().map(str::trim) != Some(key)
            {
                if let Some(exact) = by_room_id.get(key) {
                    return Some(exact.borrow());
                }
            }
            return Some(status);
        }
    }
    let key = key.to_ascii_lowercase();
    if !key.is_empty() {
        if let Some(status) = by_room_id.get(&key) {
            return Some(status.borrow());
        }
        if let Some(status) = by_short_id.get(&key) {
            return Some(status.borrow());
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
    if snapshot.account != crate::account::recovery::identity(&room.platform)
        || !snapshot_is_fresh(snapshot.fetched_at, now, base_secs)
    {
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
            let info = crate::platform::douyin_follow::live_follow_to_room_info(
                live,
                Some(target),
                None,
                None,
            );
            let can_promote = current
                .as_ref()
                .is_some_and(|current| snapshot_promotion_allowed(current, room, &info));
            if can_promote && douyin_live_needs_batch_mark(target, live) {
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
            Some(info)
        }
        (FollowSnapshotData::FollowList { by_uid, .. }, "douyu") => {
            let status = by_uid.get(room.room_key.trim())?;
            let current = db.get_room(&room.id).ok().flatten();
            let target = current.as_ref().unwrap_or(room);
            let info = batch_room_info(status, target, "douyu");
            let can_promote = current
                .as_ref()
                .is_some_and(|current| snapshot_promotion_allowed(current, room, &info));
            if can_promote {
                maybe_promote_follow_room(db, "douyu", target, status);
            }
            Some(info)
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
            let info = batch_room_info(status, target, "huya");
            let can_promote = current
                .as_ref()
                .is_some_and(|current| snapshot_promotion_allowed(current, room, &info));
            if can_promote {
                maybe_promote_follow_room(db, "huya", target, status);
            }
            Some(info)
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
) -> (u32, bool) {
    let misses = {
        let mut guard = streaks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(room.id.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    let mut degraded = false;
    if should_clear_batch_follow(platform, misses, room.batch_follow) {
        match db.clear_batch_follow(&room.id) {
            Ok(()) => {
                degraded = true;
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
    (misses, degraded)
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
        Some(_)
            if platform == "soop"
                && room.internal_room_id == status.short_id
                && room.started_at.is_some() =>
        {
            (room.started_at, false)
        }
        Some(value) => (Some(value), true),
        None if platform == "soop" && room.internal_room_id != status.short_id => (None, false),
        None => (if room.is_live { room.started_at } else { None }, false),
    };
    let mut extra = serde_json::json!({
        "roomId": status.room_id,
        "shortId": status.short_id,
        "liveStatus": if status.is_live { 1 } else { 0 },
        "videoLoop": status.video_loop,
    });
    if platform == "soop" {
        extra = serde_json::json!({"soopId":status.uid,"roomId":status.short_id});
    }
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
        // 在播缺图交由数据库结合前一场状态处理，不能把历史封面当成新响应。
        cover_url: if status.is_live {
            status.cover_url.clone()
        } else {
            status.cover_url.clone().or_else(|| room.cover_url.clone())
        },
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
    /// 由抖音在播列表缺项触发的单房复核。
    FollowProbe(u64),
    /// 由已登记房间发起的批量检查同时绑定请求发起时的房间代次。
    FollowBatch(Instant, u64, u64),
    /// 用户手动刷新，不消耗定时核对次数。
    ManualRefresh,
    /// 新增、恢复、命令查询等主动入口，不消耗定时核对次数。
    Command,
    /// 复用关注列表/内存缓存快照，可能早于开录，不参与核对。
    Snapshot(u64),
}

/// 可下发给录制器的一次有效观测轮次：真实请求发起时刻 + 是否正常定时监控。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ObservationRound {
    started: Instant,
    scheduled: bool,
}

impl ObservationSource {
    fn account(self) -> Option<u64> {
        match self {
            Self::FollowBatch(_, _, account)
            | Self::FollowProbe(account)
            | Self::Snapshot(account) => Some(account),
            _ => None,
        }
    }

    fn current(self, platform: &str) -> bool {
        self.account().is_none_or(|account| {
            if platform == "soop" {
                account == crate::soop_auth::identity()
            } else {
                account == crate::account::recovery::identity(platform)
            }
        })
    }

    fn review_round(self, info: &RoomInfo) -> Option<ObservationRound> {
        match self {
            Self::Scheduled | Self::FollowProbe(_) => crate::broker::room_observation_start(info)
                .map(|started| ObservationRound {
                    started,
                    scheduled: true,
                }),
            Self::FollowBatch(started, ..) => Some(ObservationRound {
                started,
                scheduled: true,
            }),
            Self::ManualRefresh | Self::Command => {
                crate::broker::room_observation_start(info).map(|started| ObservationRound {
                    started,
                    scheduled: false,
                })
            }
            // 复用快照可能是旧请求/缓存数据，即使内容看起来新鲜也不能计次或触发清理。
            Self::Snapshot(_) => None,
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
    dispatch_epoch: u64,
    dispatch_generation: u64,
) -> Outcome {
    check_room_with_source(
        app,
        db,
        broker,
        recorder,
        room,
        ObservationSource::Scheduled,
        CheckIdentity {
            epoch: dispatch_epoch,
            generation: dispatch_generation,
        },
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

fn same_soop_broadcast(room: &omnirec_ipc::RoomRecord, info: &RoomInfo) -> bool {
    room.platform == "soop"
        && room.is_live
        && info.is_live
        && room.internal_room_id.is_some()
        && room.internal_room_id == crate::db::internal_room_id_of(info)
        && info.extra["soopId"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(&room.room_key))
}

/// A slow first-frame follow-up cannot authorize a new broadcast. Leave ordinary
/// scene transitions and retry accounting to scheduled checks.
pub(crate) async fn recheck_soop_view(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    epoch: u64,
    owner: u64,
) {
    let generation = room_check_generation(&room.id);
    let Ok(info) = fetch_room_info_fresh(broker, room).await else {
        return;
    };
    if !same_soop_broadcast(room, &info)
        || owner != crate::soop_auth::identity()
        || room_epoch(&room.id) != epoch
        || !soop_budget::still_enabled(db)
    {
        return;
    }
    check_room_info(
        app,
        db,
        broker,
        recorder,
        room,
        info,
        (Some(epoch), ObservationSource::Command, generation),
    )
    .await;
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
    let epoch = room_epoch(&room.id);
    let generation = room_check_generation(&room.id);
    check_room_with_source(
        app,
        db,
        broker,
        recorder,
        room,
        ObservationSource::Command,
        CheckIdentity { epoch, generation },
    )
    .await
}

async fn check_room_with_source(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    source: ObservationSource,
    dispatch: CheckIdentity,
) -> Outcome {
    let epoch = dispatch.epoch;
    let dispatch_generation = dispatch.generation;
    let result = fetch_room_info_fresh(broker, room).await;
    if !source.current(&room.platform) {
        return Outcome::Discarded;
    }
    match result {
        Ok(info) => {
            check_room_info(
                app,
                db,
                broker,
                recorder,
                room,
                info,
                (Some(epoch), source, dispatch_generation),
            )
            .await
        }
        Err(PlatformError::NotLive) => {
            // 平台明确返回「未开播」：统一走离线状态推进，确保 is_live 归零并触发自动停录确认。
            let info = Arc::new(offline_room_info(room));
            check_room_info(
                app,
                db,
                broker,
                recorder,
                room,
                info,
                (Some(epoch), source, dispatch_generation),
            )
            .await
        }
        Err(err) => {
            check_room_error(
                app,
                db,
                recorder,
                room,
                err,
                Some(epoch),
                dispatch_generation,
            )
            .await
        }
    }
}

/// 单房间检查，额外返回平台确认的实时开播状态（成功/明确离线为 Some，请求失败为 None）。
/// `dispatch_epoch` 必须来自派发时快照，不能在请求前后重新读取当前身份。
#[allow(clippy::too_many_arguments)]
async fn check_room_with_live(
    app: &AppHandle,
    db: &Db,
    broker: &StreamBroker,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    identity: CheckIdentity,
    account: u64,
    response: Result<Arc<RoomInfo>, PlatformError>,
) -> (Outcome, Option<bool>) {
    let CheckIdentity {
        epoch,
        generation: dispatch_generation,
    } = identity;
    let source = ObservationSource::FollowProbe(account);
    if !source.current(&room.platform) {
        return (Outcome::Discarded, None);
    }
    match response {
        Ok(info) => {
            let is_live = info.is_live;
            let outcome = check_room_info(
                app,
                db,
                broker,
                recorder,
                room,
                info,
                (Some(epoch), source, dispatch_generation),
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
                (Some(epoch), source, dispatch_generation),
            )
            .await;
            (outcome, Some(false))
        }
        Err(err) => (
            check_room_error(
                app,
                db,
                recorder,
                room,
                err,
                Some(epoch),
                dispatch_generation,
            )
            .await,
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
    context: (Option<u64>, ObservationSource, u64),
) -> Outcome {
    let dispatch_generation = context.2;
    let (outcome, action) = apply_room_info(app, db, broker, recorder, room, info, context).await;
    if dispatch_generation != room_check_generation(&room.id) {
        return Outcome::Discarded;
    }
    if let Some(action) = action {
        run_room_action(app, broker, recorder, room, action, context.1).await;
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
    context: (ObservationSource, u64),
) -> Outcome {
    let (source, dispatch_generation) = context;
    let (outcome, action) = apply_room_info(
        app,
        db,
        broker,
        recorder,
        room,
        info,
        (None, source, dispatch_generation),
    )
    .await;
    if dispatch_generation != room_check_generation(&room.id) {
        return Outcome::Discarded;
    }
    if let Some(action) = action {
        let app = app.clone();
        let broker = broker.clone();
        let recorder = recorder.clone();
        let room = room.clone();
        tokio::spawn(async move {
            // 批查确认在播后仅推迟这一路开录，先让调度器收齐整批房态。
            // 到期仍走同一套代次、账号、场次、标题及取流冷却检查。
            if let RoomAction::Start(fresh, ..) = &action {
                if let Some(until) = Recorder::douyin_probe_deadline(&broker, fresh) {
                    if !recorder.wait_for_probe_start(&fresh.id, until).await {
                        return;
                    }
                }
            }
            if dispatch_generation != room_check_generation(&room.id) {
                return;
            }
            run_room_action(&app, &broker, &recorder, &room, action, source).await;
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
    let source = info.extra["soopStartSource"].as_str();
    let refine_soop_start = room.platform == "soop"
        && source.is_some()
        && room.soop_start_source.as_deref() != source
        && crate::platform::soop::prefer_start(
            room.started_at,
            room.soop_start_source.as_deref(),
            info.started_at,
            source,
        );
    info.is_live != room.is_live
        || refine_soop_start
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

#[cfg(test)]
fn batch_snapshot_current(db: &Db, room: &omnirec_ipc::RoomRecord, sent: u64) -> bool {
    sent == room_epoch(&room.id) && room_snapshot_is_current(db, room, None, sent)
}

/// 批量旧快照分类：身份代次变化仍按 Discarded；同身份但本地写入已更新则 Superseded。
fn batch_snapshot_outcome(db: &Db, room: &omnirec_ipc::RoomRecord, sent: u64) -> Outcome {
    let current_epoch = room_epoch(&room.id);
    if sent != current_epoch {
        return Outcome::Discarded;
    }
    snapshot_outcome(db, room, Some(sent), current_epoch)
}

fn batch_dispatch_snapshot_outcome(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    sent_epoch: u64,
    dispatch_generation: u64,
) -> Outcome {
    if room_check_generation(&room.id) != dispatch_generation {
        return Outcome::Discarded;
    }
    batch_snapshot_outcome(db, room, sent_epoch)
}

/// 除派发身份/关注晋升字段外的监控与建场配置；忽略在线人数、标题等监控动态字段，
/// 以及备注/标签、观看画质、通知等展示或观看偏好。
/// 录制画质/线路与分片配置参与比对，避免迟到的旧回包按旧配置触发自动录制。
fn room_config_fields_match(
    current: &omnirec_ipc::RoomRecord,
    room: &omnirec_ipc::RoomRecord,
) -> bool {
    current.id == room.id
        && current.platform == room.platform
        && current.room_key == room.room_key
        && current.canonical_url == room.canonical_url
        && current.auto_record == room.auto_record
        && current.monitor_paused == room.monitor_paused
        && current.record_qn == room.record_qn
        && current.record_line == room.record_line
        && current.split_max_duration_sec == room.split_max_duration_sec
        && current.split_max_size_mb == room.split_max_size_mb
        && normalized_keywords(current.title_include.as_deref())
            == normalized_keywords(room.title_include.as_deref())
        && normalized_keywords(current.title_exclude.as_deref())
            == normalized_keywords(room.title_exclude.as_deref())
        && current.created_at == room.created_at
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotState {
    Current,
    /// 房间仍属同一身份，但本地刷新/配置/关注字段已更新，旧快照不得回写或开停录。
    Superseded,
    /// 房间已移除、身份/代次变化或读取失败，不能确认旧快照仍属当前房间。
    Invalid,
}

fn room_identity_matches_snapshot(
    current: &omnirec_ipc::RoomRecord,
    room: &omnirec_ipc::RoomRecord,
) -> bool {
    current.id == room.id
        && current.platform == room.platform
        && current.room_key == room.room_key
        && current.canonical_url == room.canonical_url
        && current.created_at == room.created_at
}

fn room_config_matches_snapshot(
    current: &omnirec_ipc::RoomRecord,
    room: &omnirec_ipc::RoomRecord,
) -> bool {
    current.removed_at.is_none()
        && room_config_fields_match(current, room)
        && current.batch_follow == room.batch_follow
        && current.platform_uid == room.platform_uid
        && current.internal_room_id == room.internal_room_id
}

/// 快照晋升允许的字段变化：只允许关注批量字段（batch_follow/uid/internal_room_id），
/// 且当前行必须仍是同一配置与同一房态；较新房态或并发关注字段变化不得被旧快照覆盖。
fn snapshot_promotion_allowed(
    current: &omnirec_ipc::RoomRecord,
    original: &omnirec_ipc::RoomRecord,
    info: &RoomInfo,
) -> bool {
    if current.removed_at.is_some()
        || !room_config_fields_match(current, original)
        || !room_state_matches_snapshot(current, original)
    {
        return false;
    }
    // 关注晋升只允许 false -> true，不得反向清除或普通配置改写。
    if current.batch_follow != original.batch_follow
        && !(current.batch_follow && !original.batch_follow)
    {
        return false;
    }
    if current.platform_uid != original.platform_uid {
        let info_uid = match info.extra.get("uid") {
            Some(serde_json::Value::String(uid)) => {
                let trimmed = uid.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Some(serde_json::Value::Number(uid)) => Some(uid.to_string()),
            _ => None,
        };
        let current_uid = current
            .platform_uid
            .as_deref()
            .map(str::trim)
            .filter(|uid| !uid.is_empty())
            .map(str::to_string);
        if info_uid != current_uid {
            return false;
        }
    }
    if current.internal_room_id != original.internal_room_id {
        let info_room = crate::db::internal_room_id_of(info);
        let current_room = current
            .internal_room_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if info_room != current_room {
            return false;
        }
    }
    true
}

/// 快照命中后的合法晋升只允许改关注批量字段（batch_follow/uid/internal_room_id）。
/// 必须保持派发时的 epoch、暂停/规则/配置不变，禁止把旧快照回写到重加或改配后的房间。
fn snapshot_promotion_room(
    db: &Db,
    original: &omnirec_ipc::RoomRecord,
    dispatch_epoch: u64,
    info: &RoomInfo,
) -> Option<omnirec_ipc::RoomRecord> {
    if room_epoch(&original.id) != dispatch_epoch {
        return None;
    }
    let current = db.monitor_room(&original.id).ok().flatten()?;
    if !snapshot_promotion_allowed(&current, original, info) {
        return None;
    }
    if room_epoch(&original.id) != dispatch_epoch {
        return None;
    }
    Some(current)
}

/// 连续缺项降级只允许把 batch_follow 改为 false；仍需核对同一 epoch 与其余配置未变。
fn degraded_room_snapshot(
    db: &Db,
    original: &omnirec_ipc::RoomRecord,
    dispatch_epoch: u64,
) -> Option<omnirec_ipc::RoomRecord> {
    if room_epoch(&original.id) != dispatch_epoch || !original.batch_follow {
        return None;
    }
    let current = db.monitor_room(&original.id).ok().flatten()?;
    // 降级只能把本次关注批量标记改回单房，不能借较新落库的旧快照覆盖房态。
    if current.removed_at.is_some()
        || !room_config_fields_match(&current, original)
        || !room_state_matches_snapshot(&current, original)
    {
        return None;
    }
    if room_epoch(&original.id) != dispatch_epoch {
        return None;
    }
    if current.batch_follow
        || current.platform_uid != original.platform_uid
        || current.internal_room_id != original.internal_room_id
    {
        return None;
    }
    Some(current)
}

/// 快照到落库之间若已有更新房态落库，迟到回包不得覆盖：
/// 公开资料字段与最近有效检查时间必须仍与派发快照一致。
/// 备注/观看画质等本地偏好推进 updated_at 不在此列，不会无故丢弃在途检查。
fn room_state_matches_snapshot(
    current: &omnirec_ipc::RoomRecord,
    room: &omnirec_ipc::RoomRecord,
) -> bool {
    current.is_live == room.is_live
        && current.title == room.title
        && current.host_name == room.host_name
        && current.avatar_url == room.avatar_url
        && current.cover_url == room.cover_url
        && current.area_name == room.area_name
        && current.started_at == room.started_at
        && current.online == room.online
        && current.last_checked_at == room.last_checked_at
}

/// 批量/单查从快照到真正落库之间用户可能已经移除、删除重加、改动监控/建场配置，
/// 或已有更新房态落库：软删行、旧代次结果、配置/房态已变的旧快照一律拒绝，
/// 不写状态也不触发开录/停录或关注晋升。
fn room_snapshot_state(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    expected_epoch: Option<u64>,
    epoch: u64,
) -> SnapshotState {
    if expected_epoch.is_some_and(|expected| expected != epoch) {
        return SnapshotState::Invalid;
    }
    let Ok(Some(current)) = db.monitor_room(&room.id) else {
        return SnapshotState::Invalid;
    };
    if current.removed_at.is_some() || !room_identity_matches_snapshot(&current, room) {
        return SnapshotState::Invalid;
    }
    if room_state_matches_snapshot(&current, room) && room_config_matches_snapshot(&current, room) {
        SnapshotState::Current
    } else {
        SnapshotState::Superseded
    }
}

fn snapshot_outcome(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    expected_epoch: Option<u64>,
    epoch: u64,
) -> Outcome {
    match room_snapshot_state(db, room, expected_epoch, epoch) {
        SnapshotState::Current => Outcome::Ok,
        SnapshotState::Superseded => Outcome::Superseded,
        SnapshotState::Invalid => Outcome::Discarded,
    }
}

#[cfg(test)]
fn room_snapshot_is_current(
    db: &Db,
    room: &omnirec_ipc::RoomRecord,
    expected_epoch: Option<u64>,
    epoch: u64,
) -> bool {
    matches!(
        room_snapshot_state(db, room, expected_epoch, epoch),
        SnapshotState::Current
    )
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
    AccessBlocked(&'static str),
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
    if crate::soop_auth::awaiting_view(room) {
        return AutoStartPlan::Idle;
    }
    let keywords_active = crate::recorder::scene_keywords_active(room);
    let title_missing = keywords_active && trusted_title.is_none();
    let missing_allowed = title_missing && crate::recorder::title_allows_missing(room);
    let in_flight = title_missing && evidence::title_refetch_in_flight(&room.id);
    let effective_title = trusted_title.unwrap_or("");
    let eligible_now = (!title_missing || missing_allowed)
        && auto_start_eligible(room, effective_title, rolling_wait_ms);
    let user_ok = room.auto_record && !room.monitor_paused && rolling_wait_ms.is_none();
    if safety_ok && physical_ok && eligible_now {
        if let Some(code) = crate::platform::soop::access::record_block(room) {
            return AutoStartPlan::AccessBlocked(code);
        }
    }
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
    (expected_epoch, source, dispatch_generation): (Option<u64>, ObservationSource, u64),
) -> (Outcome, Option<RoomAction>) {
    let review_round = source.review_round(&info);
    let commit = recorder.room_commit(&room.id).await;
    let epoch = room_epoch(&room.id);
    let account_commit = (room.platform == "douyin" && source.account().is_some())
        .then(crate::account::credential_write_guard);
    let douyin_hit = info.is_live
        && room.platform == "douyin"
        && matches!(source, ObservationSource::FollowBatch(..));
    if dispatch_generation != room_check_generation(&room.id)
        || !source.current(&room.platform)
        || matches!(source, ObservationSource::FollowBatch(_, sent, _) if sent != epoch)
    {
        return (Outcome::Discarded, None);
    }
    match room_snapshot_state(db, room, expected_epoch, epoch) {
        SnapshotState::Current => {}
        SnapshotState::Superseded => return (Outcome::Superseded, None),
        SnapshotState::Invalid => return (Outcome::Discarded, None),
    }
    // 核实平台、规范房间与稳定标识；身份不符的迟到/串房回包不写库也不进证据。
    if !evidence::matches_room(room, &info) {
        tracing::debug!(room_id = %room.id, "房态回包房间身份不符，忽略本轮状态");
        return (Outcome::Discarded, None);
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
            return (Outcome::Discarded, None);
        }
        evidence::Verdict::OfflineDuplicate => {
            recorder.freeze_scene_start_for_offline(&room.id);
            // 已结算离线后的重复离线是正常持续离线；但若库中仍缓存 in_live，
            // 这条没有写库的结果不能冒充成功确认。
            return if room.is_live {
                (Outcome::Discarded, None)
            } else {
                (Outcome::Ok, None)
            };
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
            return (Outcome::Discarded, None);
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
                return (Outcome::Discarded, None);
            }
        }
    }
    // 这一拍查通了且落库成功：之前那条检测错误已经过时，清掉并合并进本轮广播，
    // 否则监控页会一直挂着「房间不存在」之类的旧提示（F1）。
    drop(account_commit);
    if recorder.clear_detect_error(&room.id) {
        force_broadcast = true;
    }

    // 状态落库后重新读取房间行：读取失败/已移除时不能拿旧快照启动或停录。
    let current = match db.monitor_room(&room.id) {
        Ok(Some(current)) if current.removed_at.is_none() => current,
        Ok(_) => return (Outcome::Discarded, None),
        Err(err) => {
            tracing::warn!(%err, room_id = %room.id, "回读房间失败，跳过本轮开停录");
            return (Outcome::Discarded, None);
        }
    };
    if room.platform == "soop" {
        let changed = crate::platform::soop::access::recheck_on_change(&current, &info);
        if changed || current.internal_room_id != room.internal_room_id {
            broker.invalidate(&room_ref(room));
            force_broadcast = true;
        }
    }
    // 首次核对、等待标题和本轮房态在同一房间锁内完成。只推送最终状态，
    // 避免先显示过时的提示，也不遗漏同名标题从暂缺到已确认的变化。
    let notify = |force| title_before.notify_if_changed(app, recorder, &current, force);
    match verdict {
        evidence::Verdict::Live | evidence::Verdict::DuplicateLive => {
            if room_epoch(&room.id) != epoch || recorder.room_removed(&room.id) {
                return (Outcome::Discarded, None);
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
            if let AutoStartPlan::AccessBlocked(code) = plan {
                recorder.notify_soop_access(app, &current, code);
                notify(force_broadcast);
                return (Outcome::Ok, None);
            }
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
            if !source.current(&room.platform)
                || db.room_removed(&room.id).unwrap_or(true)
                || room_epoch(&room.id) != epoch
                || observed.as_ref().map(|r| &r.session_id)
                    != recorder.active(&room.id).as_ref().map(|r| &r.session_id)
                || !recorder.commit_offline_end(&room.id, token)
            {
                return (Outcome::Discarded, None);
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
    source: ObservationSource,
) {
    if !source.current(&room.platform) {
        return;
    }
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
            if !source.current(&room.platform)
                || room_epoch(&room.id) != epoch
                || evidence::scene_generation(&room.id) != scene
                || evidence::has_pending_scene(&room.id)
                || evidence::has_pending_offline(&room.id)
                || recorder.is_recording(&room.id)
                || recorder.scene_start_tracked(&room.id)
                || crate::soop_auth::awaiting_view(&fresh_room)
                || crate::soop_auth::access_denied(&fresh_room)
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
    expected: Option<CheckIdentity>,
) -> Outcome {
    let (expected_epoch, expected_generation) = match expected {
        Some(identity) => (Some(identity.epoch), identity.generation),
        None => (None, room_check_generation(&room.id)),
    };
    let result = check_room_info(
        app,
        db,
        broker,
        recorder,
        room,
        info,
        (
            expected_epoch,
            ObservationSource::ManualRefresh,
            expected_generation,
        ),
    )
    .await;
    // 不在这里改动调度器的成功时间/新鲜度：手动刷新只更新房间事实，
    // 房间快照失效由实际写库方法按房间版本通知，调度器仍等下一轮真实检查。
    result
}

fn not_live_room_outcome(room: &omnirec_ipc::RoomRecord) -> Outcome {
    if room.is_live {
        Outcome::Discarded
    } else {
        Outcome::Ok
    }
}

struct RoomErrorRecord {
    outcome: Outcome,
    /// 需要提示的失败文案，以及是否与上次不同（决定是否告警/广播）。
    hint: Option<(String, bool)>,
}

/// 在调用方已持有同房 room_commit 时校验旧快照并写入失败提示/结果分类。
/// 与成功落库共用同一把房间提交锁，避免旧失败提示覆盖刚成功刷新后的状态。
fn record_room_error_locked(
    db: &Db,
    recorder: &Recorder,
    room: &omnirec_ipc::RoomRecord,
    err: PlatformError,
    expected_epoch: Option<u64>,
    dispatch_generation: u64,
) -> RoomErrorRecord {
    let current_epoch = room_epoch(&room.id);
    if dispatch_generation != room_check_generation(&room.id) {
        return RoomErrorRecord {
            outcome: Outcome::Discarded,
            hint: None,
        };
    }
    match snapshot_outcome(db, room, expected_epoch, current_epoch) {
        Outcome::Ok => {}
        Outcome::Superseded => {
            return RoomErrorRecord {
                outcome: Outcome::Superseded,
                hint: None,
            }
        }
        _ => {
            return RoomErrorRecord {
                outcome: Outcome::Discarded,
                hint: None,
            }
        }
    }
    let _ = db.touch_room(&room.id);
    // 未开播是正常状态，不算失败，也不该退避；但若库中仍缓存 in_live，
    // 这次未写库的 NotLive 与现有房态矛盾，不能确认成功。
    if matches!(err, PlatformError::NotLive) {
        return RoomErrorRecord {
            outcome: not_live_room_outcome(room),
            hint: None,
        };
    }
    // 代理配置错误/双路不可用：不按房间失败计数，不触发开录，错峰暂缓等待恢复唤醒。
    let paused = proxy_scope_pause(&err);
    // broker 冷却期内这次请求根本没出门，按它给的秒数重排即可。
    if let PlatformError::UpstreamRateLimited { retry_after, .. } = &err {
        return RoomErrorRecord {
            outcome: Outcome::ThrottledUntil(Instant::now() + Duration::from_secs(*retry_after)),
            hint: None,
        };
    }
    if paused.is_none() {
        if let Some(secs) = err.retry_after() {
            return RoomErrorRecord {
                outcome: Outcome::Retry(secs as i64),
                hint: None,
            };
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
    let changed = recorder.note_detect_error(&room.id, &hint);
    let outcome = if let Some((_code, wait)) = paused {
        Outcome::Paused(
            proxy_pause_until(wait, &room.id, Instant::now()),
            Purpose::Room,
            crate::proxy::manager().wait_revision(&room.platform, Purpose::Room),
        )
    } else if err.is_proxy_blocked() {
        // 受限目标/暂态阻断：短退避错峰，不升级成整平台补查。
        Outcome::Retry(5 + spread(&room.id, 30))
    } else if room.platform == "douyin"
        && room.batch_follow
        && matches!(err, PlatformError::Network(_))
    {
        Outcome::DouyinNetwork
    } else if err.is_throttle() {
        Outcome::Throttled
    } else {
        Outcome::Failed
    };
    RoomErrorRecord {
        outcome,
        hint: Some((hint, changed)),
    }
}

/// 平台请求失败：只更新提示与排期分类，不猜测开播状态，不覆盖上次成功时间。
async fn check_room_error(
    app: &AppHandle,
    db: &Db,
    recorder: &Arc<Recorder>,
    room: &omnirec_ipc::RoomRecord,
    err: PlatformError,
    expected_epoch: Option<u64>,
    dispatch_generation: u64,
) -> Outcome {
    // 网络请求已结束，只在这里按同一房间串行校验与写入失败提示：
    // 与成功刷新/落库使用同一把 room_commit，避免成功刚清掉旧提示又被迟到失败写回。
    let commit = recorder.room_commit(&room.id).await;
    let record =
        record_room_error_locked(db, recorder, room, err, expected_epoch, dispatch_generation);
    drop(commit);
    if let Some((hint, changed)) = record.hint {
        if changed {
            tracing::warn!(room = %room.host_name, %hint, "刷新房间失败");
            recorder.broadcast_room(app, &room.id);
        } else {
            tracing::debug!(room = %room.host_name, %hint, "刷新房间仍失败");
        }
    }
    record.outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_room() -> omnirec_ipc::RoomRecord {
        omnirec_ipc::RoomRecord {
            soop_start_source: None,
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
    fn fallback_queue_snapshot_accounts_for_work_cooldown_and_success_only() {
        let now = Instant::now();
        let mut rooms = Vec::new();
        let mut schedule = HashMap::new();
        let sessions = test_sessions([true; 3]);
        for i in 0..60 {
            let mut r = batch_room();
            r.id = format!("queue-{i:02}");
            let entry = Schedule {
                epoch: room_epoch(&r.id),
                check_generation: room_check_generation(&r.id),
                next_at: now,
                grid_at: now,
                last_single_ticks: 2,
                sample_period: Some(20),
                last_outcome: Some("ok"),
                batch_gap: Some(BatchGap {
                    account: sessions[3].0,
                    fallback_at: Some(now),
                }),
                ..Default::default()
            };
            schedule.insert(r.id.clone(), entry);
            rooms.push(r);
        }
        let plan = fallback_queue(&rooms, &schedule, sessions, now);
        assert_eq!(plan.probe_after["bilibili"], now + secs(5));
        assert_eq!(plan.slots.values().filter(|s| s.admitted).count(), 6);
        for (id, entry) in &mut schedule {
            entry.queue = Some(plan.slots[id.as_str()]);
        }
        let mut state = BatchState::new();
        state.at = Some(now + secs(30));
        let batches = HashMap::from([("bilibili", state)]);
        let cache = Some((now, rooms, false));
        let statuses = MonitorStatusMap::default();
        snapshot_statuses(&schedule, &statuses, &batches, &cache);
        let tail = || statuses.lock().unwrap()["queue-59"].clone();
        assert_eq!(tail().queue_position, Some(54));
        assert_eq!(tail().next_check_in_secs, 18);
        assert_eq!(tail().planned_interval_secs, Some(20));
        *batches["bilibili"].not_before.lock().unwrap() = Some(now + secs(120));
        snapshot_statuses(&schedule, &statuses, &batches, &cache);
        assert_eq!(tail().queue_position, None);
        assert!(tail().next_check_in_secs > 110);
        assert_eq!(tail().planned_interval_secs, Some(20));
        schedule.get_mut("queue-59").unwrap().last_outcome = Some("failed");
        snapshot_statuses(&schedule, &statuses, &batches, &cache);
        assert_eq!(tail().planned_interval_secs, None);
    }

    #[test]
    fn simultaneous_unread_pages_only_queue_repeated_gaps_until_batch_recovery() {
        let start = Instant::now();
        let policy = RetryPolicy {
            base: secs(30),
            cap: secs(600),
            backoff_on: true,
        };
        let mut rooms = Vec::new();
        let mut schedule = HashMap::new();
        let sessions = test_sessions([true; 3]);
        for platform in ["douyu", "huya"] {
            for i in 0..1000 {
                let mut room = batch_room();
                room.platform = platform.into();
                room.id = format!("{platform}-{i}");
                room.batch_follow = true;
                let entry = Schedule {
                    next_at: start,
                    grid_at: start,
                    ..Default::default()
                };
                schedule.insert(room.id.clone(), entry);
                rooms.push(room);
            }
        }
        // 首拍整页不可用，第二拍只有前半页恢复，第三拍完整返回。
        for wave in 0..3 {
            let now = start + secs(30 * wave);
            for (index, room) in rooms.iter().enumerate() {
                let entry = schedule.get_mut(&room.id).unwrap();
                let outcome = if index % 1000 < wave as usize * 500 {
                    Outcome::Ok
                } else {
                    assert_eq!(
                        batch_miss_action(&room.platform, false, true, false, room.batch_follow),
                        BatchMissAction::Unread
                    );
                    Outcome::BatchUnavailable(crate::account::recovery::identity(&room.platform))
                };
                apply_at(&room.id, entry, outcome, policy, now, 10 + 30 * wave as i64);
            }
            let plan = fallback_queue(&rooms, &schedule, sessions, now + secs(4));
            if wave != 1 {
                assert!(plan.slots.is_empty() && plan.probe_after.is_empty());
                continue;
            }
            assert_eq!(plan.slots.len(), 1000);
            for platform in ["douyu", "huya"] {
                assert_eq!(plan.probe_after[platform], now + secs(5));
                let mut admitted = 0;
                for (i, room) in rooms.iter().filter(|r| r.platform == platform).enumerate() {
                    let slot = plan.slots.get(room.id.as_str());
                    assert_eq!(slot.is_some(), i >= 500);
                    admitted += usize::from(slot.is_some_and(|s| s.admitted));
                }
                assert_eq!(admitted, FOLLOW_SINGLE_LIMIT);
            }
        }
    }

    #[test]
    fn simultaneous_batch_rejections_rotate_all_rooms_and_recover() {
        let start = Instant::now();
        let policy = RetryPolicy {
            base: secs(30),
            cap: secs(600),
            backoff_on: true,
        };
        let mut rooms = Vec::new();
        let mut schedule = HashMap::new();
        for platform in ["douyu", "huya", "douyin", "bilibili"] {
            let account = crate::account::recovery::identity(platform);
            for i in 0..1000 {
                let mut room = batch_room();
                room.platform = platform.into();
                room.id = format!("{platform}-{i}");
                room.batch_follow = platform != "bilibili";
                let mut entry = Schedule {
                    next_at: start,
                    grid_at: start,
                    ..Default::default()
                };
                apply_at(
                    &room.id,
                    &mut entry,
                    Outcome::BatchUnavailable(account),
                    policy,
                    start,
                    10,
                );
                assert!(entry.fallback_since(account).is_none());
                apply_at(
                    &room.id,
                    &mut entry,
                    Outcome::BatchUnavailable(account),
                    policy,
                    start + secs(30),
                    40,
                );
                assert!(entry.fallback_since(account).is_some());
                assert!(entry.fallback_since(account + 1).is_none());
                schedule.insert(room.id.clone(), entry);
                rooms.push(room);
            }
        }
        let mut seen = HashSet::new();
        for i in 0..=180 {
            let now = start + secs(40 + i);
            if i % 30 == 0 {
                for r in &rooms {
                    let s = schedule.get_mut(&r.id).unwrap();
                    let before = (s.next_at, s.last_checked_at);
                    apply_at(
                        &r.id,
                        s,
                        Outcome::BatchUnavailable(crate::account::recovery::identity(&r.platform)),
                        policy,
                        now,
                        50 + i as i64,
                    );
                    assert_eq!((s.next_at, s.last_checked_at), before);
                }
                continue;
            }
            let plan = fallback_queue(&rooms, &schedule, test_sessions([true; 3]), now).slots;
            assert_eq!(plan.len(), 4000);
            let mut selected = 0;
            for (id, slot) in plan {
                assert_eq!(slot.period, 167);
                if !slot.admitted {
                    continue;
                }
                selected += 1;
                seen.insert(id);
                let entry = schedule.get_mut(id).unwrap();
                entry.single_started = Some(now);
                entry.queue = Some(slot);
                apply_at(id, entry, Outcome::Ok, policy, now + secs(1), 51 + i as i64);
                assert_eq!(entry.sample_period, Some(167));
            }
            assert!(selected <= 24);
        }
        assert_eq!(seen.len(), 4000);
        for (id, entry) in &mut schedule {
            entry.single_started = None;
            apply_at(id, entry, Outcome::Ok, policy, start + secs(230), 240);
            assert!(entry.sample_period.is_none());
        }
        assert!(fallback_queue(
            &rooms,
            &schedule,
            test_sessions([true; 3]),
            start + secs(260)
        )
        .slots
        .is_empty());
    }

    #[test]
    fn simultaneous_expiry_anonymous_fallback_is_bounded_and_fair_until_relogin() {
        let mut rooms = Vec::new();
        let now = Instant::now();
        let mut schedule = HashMap::new();
        for platform in ["douyu", "douyin", "huya"] {
            for i in 0..1000 {
                let mut room = batch_room();
                room.platform = platform.into();
                room.id = format!("{platform}-{i}");
                room.batch_follow = true;
                schedule.insert(
                    room.id.clone(),
                    Schedule {
                        next_at: now,
                        ..Default::default()
                    },
                );
                rooms.push(room);
            }
        }
        let mut seen = HashSet::new();
        for tick in 0..167 {
            let at = now + Duration::from_secs(tick);
            let selected = anonymous_due(&rooms, &schedule, [false; 3], at);
            assert!(selected.len() <= FOLLOW_SINGLE_LIMIT * 3);
            for platform in ["douyu", "douyin", "huya"] {
                let mut due: Vec<_> = rooms
                    .iter()
                    .filter(|r| r.platform == platform)
                    .map(|r| (schedule[&r.id].next_at, r.id.as_str()))
                    .collect();
                due.sort_unstable();
                assert!(due
                    .iter()
                    .take(FOLLOW_SINGLE_LIMIT)
                    .all(|(_, id)| selected.contains(id)));
            }
            for id in &selected {
                seen.insert(*id);
                schedule.get_mut(*id).unwrap().inflight = true;
            }
            // Tick 167 has four remaining first checks and two due repeats per platform.
            assert_eq!(seen.len(), ((tick as usize + 1) * 18).min(3000));
            assert!(anonymous_due(&rooms, &schedule, [false; 3], at).is_empty());
            for id in selected {
                let entry = schedule.get_mut(id).unwrap();
                entry.inflight = false;
                entry.next_at = at + Duration::from_secs(30);
            }
        }
        assert_eq!(seen.len(), 3000);
        assert!(
            anonymous_due(&rooms, &schedule, [true; 3], now + Duration::from_secs(180)).is_empty()
        );
        for room in &rooms {
            assert_eq!(
                batchable_platform(room, true, true, true, false),
                Some(room.platform.as_str())
            );
        }
    }

    #[test]
    fn simultaneous_relogin_preserves_platform_cooldown_and_inflight_rooms() {
        let now = Instant::now();
        for platform in ["douyu", "douyin", "huya"] {
            let mut state = BatchState::new();
            state.at = Some(now + secs(300));
            state.sync_follow_session((1, true), now);
            state.sync_follow_session((1, false), now);
            let mut rooms = Vec::new();
            let mut schedule = HashMap::new();
            for n in 0..1000 {
                let mut room = batch_room();
                room.id = format!("{platform}-{n}");
                room.platform = platform.to_string();
                room.batch_follow = true;
                schedule.insert(
                    room.id.clone(),
                    Schedule {
                        next_at: now,
                        ..Default::default()
                    },
                );
                rooms.push(room);
            }
            let first = anonymous_due(&rooms, &schedule, [false; 3], now);
            assert_eq!(first.len(), 6);
            for id in first {
                schedule.get_mut(id).unwrap().inflight = true;
            }
            assert!(anonymous_due(&rooms, &schedule, [false; 3], now + secs(1)).is_empty());
            *state.not_before.lock().unwrap() = Some(now + secs(20));
            state.sync_follow_session((1, true), now + secs(1));
            let at = state.at.unwrap();
            assert_eq!(at, now + secs(1));
            let cooldown = *state.not_before.lock().unwrap();
            assert_eq!(
                platform_batch_due(now + secs(1), at, cooldown),
                (false, true, false)
            );
            assert!(anonymous_due(&rooms, &schedule, [true; 3], now + secs(20)).is_empty());
            let (due, cooling, _) = platform_batch_due(now + secs(20), at, cooldown);
            let batch_count = |schedule: &HashMap<String, Schedule>| {
                schedule
                    .values()
                    .filter(|entry| {
                        plan_batch_room(entry, due, false, cooling, now + secs(20))
                            == BatchRoomPlan::Batch
                    })
                    .count()
            };
            assert_eq!(batch_count(&schedule), 994);
            for entry in schedule.values_mut() {
                entry.inflight = false;
            }
            assert_eq!(batch_count(&schedule), 1000);
            state.missing.lock().unwrap().insert("old".into(), 2);
            state.sync_follow_session((2, true), now + secs(21));
            assert!(state.missing.lock().unwrap().is_empty());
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
            batchable_platform(&room, false, false, false, false),
            None,
            "未启用斗鱼关注列表批量时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false, false),
            None,
            "手动斗鱼房即使已登录也走独立错峰单房排期，不受关注批量冷却连坐"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, false, false),
            None,
            "未登录时不能进斗鱼批量"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false, false),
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
            batchable_platform(&room, false, false, false, false),
            None,
            "未登录且未启用统一在播流时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, false, true, false, false),
            None,
            "手动抖音房即使已登录也始终走独立错峰单房排期，靠关注快照自动晋升"
        );

        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, false, false),
            None,
            "未登录/未启用在播流时不能进抖音批量"
        );
        assert_eq!(
            batchable_platform(&room, false, true, false, false),
            Some("douyin"),
            "无需 internal_room_id 即可进统一在播流批量"
        );
        room.internal_room_id = Some("7708331906513767187".into());
        assert_eq!(
            batchable_platform(&room, false, true, false, false),
            Some("douyin")
        );

        room.room_key = "   ".into();
        assert_eq!(
            batchable_platform(&room, false, true, false, false),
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
            batchable_platform(&room, false, false, false, false),
            None,
            "未启用虎牙关注列表批量时必须单房检查"
        );
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
            Some("huya"),
            "启用后关注导入房按 lUid 进批量"
        );
        room.batch_follow = false;
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
            None,
            "手动虎牙房即使已登录且带 UID 也走独立错峰单房排期，不受关注批量冷却连坐"
        );
        room.platform_uid = None;
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
            None,
            "无 platform_uid 的手动虎牙房不满足批量身份，走独立单房排期"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
            None,
            "batch_follow 但尚缺 platform_uid 的虎牙房也不能进批量"
        );
        room.platform_uid = Some("   ".into());
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
            None,
            "空白 platform_uid 不能进虎牙批量"
        );
        room.room_key = "   ".into();
        room.platform_uid = Some("1346609715".into());
        assert_eq!(
            batchable_platform(&room, false, false, true, false),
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
    fn huya_progress_resolves_exact_room_before_any_out_of_order_result() {
        let mut room = batch_room();
        room.platform = "huya".into();
        room.room_key = "660000".into();
        room.platform_uid = Some("old".into());
        let mut alias = room.clone();
        alias.room_key = "Lpl".into();
        alias.platform_uid = None;
        let status = omnirec_ipc::LiveStatus {
            uid: "new".into(),
            room_id: Some("660000".into()),
            short_id: Some("lpl".into()),
            uname: String::new(),
            title: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: None,
        };
        let mut old = status.clone();
        old.uid = "old".into();
        old.room_id = Some("770000".into());
        old.short_id = None;
        let targets = huya_review_targets(&[room, alias], &[old, status]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets["new"], [0, 1]);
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
            account: 0,
            fetched_at,
            data: FollowSnapshotData::Douyin {
                by_web_rid: HashMap::from([("938611933111".to_string(), live.clone())]),
                by_uid: HashMap::from([("U1".to_string(), live.clone())]),
                by_internal: HashMap::from([("ROOM-1".to_string(), live.clone())]),
            },
        };
        let douyu_snapshot = FollowSnapshot {
            account: 0,
            fetched_at,
            data: FollowSnapshotData::FollowList {
                by_uid: HashMap::from([("9999".to_string(), douyu_status.clone())]),
                by_room_id: HashMap::new(),
                by_short_id: HashMap::new(),
            },
        };
        let huya_snapshot = FollowSnapshot {
            account: 0,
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
        let other_account = FollowSnapshot {
            account: u64::MAX,
            ..huya_snapshot.clone()
        };
        assert!(
            try_match_follow_snapshot(&db, &hy_room, &Some(other_account), 30, fetched_at)
                .is_none()
        );
        assert!(!db.get_room("hy-m").unwrap().unwrap().batch_follow);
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
        assert_eq!(ObservationSource::Snapshot(0).review_round(&info), None);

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
        assert_eq!(ObservationSource::Snapshot(0).review_round(&info), None);

        let batch_started = started + Duration::from_millis(25);
        assert_eq!(
            ObservationSource::FollowBatch(batch_started, 0, 0).review_round(&info),
            Some(ObservationRound {
                started: batch_started,
                scheduled: true,
            })
        );
        // 同一轮批量内所有平台共享同一发起时刻，供录制器按轮去重。
        let batch_round = ObservationSource::FollowBatch(batch_started, 0, 0);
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
            BatchMissAction::Unread,
            "斗鱼有未读页时未返回的关注房不能计取关/缺失"
        );
        assert_eq!(
            batch_miss_action("huya", false, true, false, true),
            BatchMissAction::Unread,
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
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url, host_name, title, cover_url, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('dy-289-change', 'douyin', 'W-CHANGE', 'U0', 'OLD-ROOM', 'https://live.douyin.com/W-CHANGE', '主播', '旧标题', 'old.jpg', 0, 1, 0, 1, 0, 0)",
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
        assert_eq!(after.cover_url, None, "关注流新场缺图不能带出旧封面");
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
    fn douyin_switch_discards_pending_promotion_missing_counts_and_actions() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        let live = live_follow_for("U-OLD", "W-OLD", "R-OLD");
        let pending = crate::platform::douyin_follow::live_follow_to_douyin_follow(live.clone());
        db.upsert_douyin_follow(&pending, true, true).unwrap();
        let stale = crate::account::recovery::identity("douyin").wrapping_add(1);
        let misses = Mutex::new(HashMap::new());
        let room = batch_room();
        for _ in 0..1000 {
            assert!(douyin_commit(stale, || {
                note_douyin_unfollow_miss(&db, &room, &misses);
                crate::platform::douyin_follow::promote_live_in_db(&db, &live, &pending)
            })
            .is_none());
        }
        assert!(misses.lock().unwrap().is_empty());
        assert_eq!(db.pending_douyin_follows().unwrap().len(), 1);
        for source in [
            ObservationSource::FollowProbe(stale),
            ObservationSource::FollowBatch(Instant::now(), 0, stale),
            ObservationSource::Snapshot(stale),
        ] {
            assert!(!source.current("douyin"));
        }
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
        let remove_sent = room_epoch("dy-289-remove");
        db.delete_room("dy-289-remove").unwrap();
        assert!(!room_snapshot_is_current(
            &db,
            &remove_snapshot,
            Some(remove_sent),
            room_epoch("dy-289-remove")
        ));
        assert!(!batch_snapshot_current(&db, &remove_snapshot, remove_sent));
        db.restore_room("dy-289-remove").unwrap();
        assert!(
            !batch_snapshot_current(&db, &remove_snapshot, remove_sent),
            "删除重加后的旧批量快照必须按身份代次拒绝"
        );
        assert!(
            !room_snapshot_is_current(
                &db,
                &remove_snapshot,
                Some(remove_sent),
                room_epoch("dy-289-remove")
            ),
            "删除重加后的旧单查快照必须按派发代次拒绝"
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
            batchable_platform(&room, false, false, false, false),
            None,
            "未启用斗鱼关注列表批量时走单房检查"
        );
        assert_eq!(
            batchable_platform(&room, true, false, false, false),
            None,
            "手动斗鱼房即使已登录也走独立错峰单房排期"
        );
        room.batch_follow = true;
        assert_eq!(
            batchable_platform(&room, true, false, false, false),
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
    fn soop_zero_seconds_can_refine_precision_without_moving_start() {
        let mut room = batch_room();
        room.platform = "soop".into();
        room.started_at = Some(120);
        room.soop_start_source = Some("favorite_minute".into());
        let mut info = room_info_for(&room, None);
        assert!(!needs_room_write(&room, &info));
        info.extra["soopStartSource"] = serde_json::json!("station_second");
        assert!(needs_room_write(&room, &info));
        room.soop_start_source = Some("station_second".into());
        assert!(!needs_room_write(&room, &info));
        assert!(!crate::platform::soop::prefer_start(
            Some(120),
            None,
            Some(137),
            Some("station_second")
        ));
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
        let live = omnirec_ipc::LiveStatus {
            is_live: true,
            ..offline.clone()
        };
        assert!(batch_room_info(&live, &offline_room, "bilibili")
            .cover_url
            .is_none());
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

    fn retry_policy(base: Duration, cap: Duration, backoff_on: bool) -> RetryPolicy {
        RetryPolicy {
            base,
            cap,
            backoff_on,
        }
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
    fn discarded_outcome_keeps_ok_scheduling_but_is_not_success() {
        let start = Instant::now() + secs(100);
        let initial = Schedule {
            grid_at: start,
            next_at: start,
            interval_secs: 30,
            inflight: true,
            throttle_streak: 2,
            error_count: 3,
            backoff: true,
            ..Default::default()
        };
        let mut ok = initial;
        let mut discarded = initial;
        apply(
            "rm-discard",
            &mut ok,
            Outcome::Ok,
            secs(30),
            secs(120),
            true,
        );
        apply(
            "rm-discard",
            &mut discarded,
            Outcome::Discarded,
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(ok.last_outcome, Some("ok"));
        assert_eq!(discarded.last_outcome, Some("unknown"));
        assert_eq!(discarded.inflight, ok.inflight);
        assert!(!discarded.inflight);
        assert_eq!(discarded.throttle_streak, ok.throttle_streak);
        assert_eq!(discarded.error_count, ok.error_count);
        assert_eq!(discarded.backoff, ok.backoff);
        assert_eq!(discarded.grid_at, ok.grid_at);
        assert_eq!(discarded.next_at, ok.next_at);
        assert!(discarded.next_at > Instant::now());
    }

    #[test]
    fn not_live_error_is_ok_only_when_room_already_offline() {
        let mut room = batch_room();
        room.is_live = false;
        assert_eq!(not_live_room_outcome(&room), Outcome::Ok);
        room.is_live = true;
        assert_eq!(not_live_room_outcome(&room), Outcome::Discarded);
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
    fn soop_round_settles_skipped_rooms_once_and_resumes_after_last_dispatch() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let round = Arc::new(soop_budget::Round::new(
            5,
            1,
            Default::default(),
            Default::default(),
        ));
        round.page();
        let reporter = BatchReporter {
            douyin_probes: Default::default(),
            douyin_live_only: Default::default(),
            tx,
            soop_requests: Some(round.clone()),
            completed: Default::default(),
            tokens: Default::default(),
            stats: MonitorStats::new(),
        };
        let rows: Vec<_> = (0..50)
            .rev()
            .map(|n| omnirec_ipc::RoomRecord {
                id: format!("room-{n:02}"),
                platform: "soop".into(),
                ..batch_room()
            })
            .collect();
        let selected = recovery_rooms(rows.clone(), &reporter);
        assert_eq!(selected.len(), 9);
        let mut seen = HashSet::new();
        while let Ok(reply) = rx.try_recv() {
            assert_eq!(reply.outcome, Outcome::Unknown);
            assert!(seen.insert(reply.id));
        }
        assert_eq!(seen.len(), 41);
        soop_budget::advance(&round.cursor, &selected[0].id);
        let until = Instant::now() + Duration::from_secs(3);
        soop_budget::extend(&round.deadline, until);
        assert_eq!(soop_budget::cooling(&round.deadline), Some(until));
        assert_eq!(round.counts(), (1, 0));
        assert_eq!(
            recovery_rooms(rows.clone(), &reporter)[0].id,
            selected[1].id
        );
        assert_eq!(
            recovery_rooms(
                rows,
                &BatchReporter {
                    soop_requests: None,
                    ..reporter
                }
            )
            .len(),
            50
        );
    }

    #[tokio::test]
    async fn soop_first_frame_rechecks_title_stop_and_recording_access() {
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let mut room = batch_room();
        room.platform = "soop".into();
        room.room_key = "qa_view_rules".into();
        room.id = "qa_view_rules".into();
        room.internal_room_id = Some("321".into());
        room.title_exclude = Some("excluded".into());
        let mut info = room_info_for(&room, None);
        info.extra = serde_json::json!({"soopId":"qa_view_rules","roomId":"321"});
        assert!(same_soop_broadcast(&room, &info));
        info.extra["roomId"] = serde_json::json!("322");
        assert!(!same_soop_broadcast(&room, &info));
        let decide =
            |title, safe, free| plan_auto_start(&room, Some(title), None, safe, free, false, false);
        assert_eq!(decide("live", true, true), AutoStartPlan::Start);
        assert_eq!(decide("excluded", true, true), AutoStartPlan::Idle);
        assert_eq!(decide("live", false, true), AutoStartPlan::Idle);
        assert_eq!(decide("live", true, false), AutoStartPlan::Idle);
        crate::platform::soop::access::observe(
            &room.room_key,
            &serde_json::json!({"roomId":"321"}),
            crate::soop_auth::identity(),
            true,
            &Err(crate::platform::soop::upstream(-612, "")),
        );
        assert_eq!(
            decide("live", true, true),
            AutoStartPlan::AccessBlocked("soop_record_denied")
        );
        assert_eq!(decide("excluded", true, true), AutoStartPlan::Idle);
        assert_eq!(decide("live", false, true), AutoStartPlan::Idle);
        crate::platform::soop::access::clear(&room.room_key);
    }
    #[tokio::test]
    async fn soop_auto_record_rechecks_only_new_evidence_and_keeps_independent_bans() {
        use crate::platform::soop::{self, access};
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let owner = crate::soop_auth::identity();
        let mut room = batch_room();
        room.platform = "soop".into();
        room.room_key = "qa_rights".into();
        room.internal_room_id = Some("723".into());
        let station = |no: &str, permission: serde_json::Value| {
            let mut info = soop::info(
                "qa_rights",
                "host",
                &serde_json::json!({"broad_no":no,"can_record":permission}),
                None,
            )
            .unwrap();
            crate::broker::attach_observation_start_for_test(&mut info, std::time::Instant::now());
            info
        };
        let stale = station("723", true.into());
        let info = station("723", false.into());
        let grant = Ok(crate::platform::StreamPlan {
            groups: vec![],
            qualities: vec![],
        });
        let denied = Err(soop::upstream(-612, ""));
        let watch_denied = Err(soop::upstream(-613, ""));
        let observe =
            |recording, result| access::observe("qa_rights", &info.extra, owner, recording, result);
        observe(false, &watch_denied);
        assert_eq!(access::record_block(&room), Some("soop_watch_denied"));
        observe(false, &grant);
        assert_eq!(access::status(&room).unwrap(), ["available", "unknown"]);
        observe(true, &denied);
        observe(false, &watch_denied);
        observe(false, &grant);
        access::observe(
            "qa_rights",
            &info.extra,
            owner.wrapping_sub(1),
            true,
            &grant,
        );
        access::observe(
            "qa_rights",
            &station("722", true.into()).extra,
            owner,
            true,
            &grant,
        );
        assert_eq!(access::status(&room).unwrap(), ["available", "denied"]);
        access::password_changed("qa_rights");
        for tracked in [false, true] {
            assert_eq!(
                plan_auto_start(&room, Some("live"), None, true, true, tracked, false),
                AutoStartPlan::AccessBlocked("soop_record_denied")
            );
        }
        for info in [
            stale,
            station("724", true.into()),
            station("723", serde_json::Value::Null),
        ] {
            assert!(!access::recheck_on_change(&room, &info));
        }
        let restored = station("723", true.into());
        assert!(access::recheck_on_change(&room, &restored));
        assert_eq!(access::record_block(&room), None);
        assert_eq!(
            plan_auto_start(&room, Some("live"), None, true, true, false, false),
            AutoStartPlan::Start
        );
        // A persistent optimistic station flag must not override the channel denial every tick.
        access::observe("qa_rights", &restored.extra, owner, true, &denied);
        assert!(!access::recheck_on_change(
            &room,
            &station("723", true.into())
        ));
        assert_eq!(access::record_block(&room), Some("soop_record_denied"));
        room.internal_room_id = Some("724".into());
        assert_eq!(access::record_block(&room), None);
        access::clear("qa_rights");
    }

    #[tokio::test]
    async fn soop_non_recordable_rooms_do_not_spin_or_count_as_network_failure() {
        use crate::platform::soop::{self, access};
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let mut room = batch_room();
        room.platform = "soop".into();
        room.room_key = "qa_limits".into();
        room.internal_room_id = Some("8".into());
        for code in [-605, -606, -607, -608, -610, -612, -613, -614, -615, -616] {
            let error = soop::upstream(code, "");
            let expected = error.code();
            access::observe(
                "qa_limits",
                &serde_json::json!({"roomId":"8"}),
                crate::soop_auth::identity(),
                true,
                &Err(error),
            );
            for _ in 0..3 {
                assert_eq!(
                    plan_auto_start(&room, Some("live"), None, true, true, false, false),
                    AutoStartPlan::AccessBlocked(expected)
                );
            }
            access::clear("qa_limits");
        }
    }

    #[test]
    fn soop_schedule_exposes_the_normal_room_period_only() {
        let now = Instant::now();
        let mut s = entry(0);
        apply(
            "soop-interval",
            &mut s,
            Outcome::Ok,
            secs(30),
            secs(120),
            true,
        );
        let mut batch = BatchState::new();
        batch.scheduled_from = Some(now);
        batch.at = Some(now + secs(67));
        assert_eq!(
            soop_planned_interval(&s, Some(&batch), None, now + secs(3)),
            Some(67)
        );
        *batch.soop_cost.lock().unwrap() = (201, Duration::ZERO);
        assert_eq!(
            soop_planned_interval(&s, Some(&batch), None, now),
            Some(101)
        );
        s.next_at = now + secs(67);
        assert_eq!(soop_planned_interval(&s, None, None, now), Some(67));
        s.soop_single_secs = 60;
        assert_eq!(soop_planned_interval(&s, None, None, now), Some(60));
        s.backoff = true;
        assert_eq!(soop_planned_interval(&s, Some(&batch), None, now), None);
    }

    #[test]
    fn soop_batch_rate_limit_preserves_cause_and_exact_deadline() {
        let until = Instant::now() + secs(30);
        let mut s = entry(0);
        apply(
            "soop-limit",
            &mut s,
            Outcome::ThrottledUntil(until),
            secs(5),
            secs(120),
            true,
        );
        assert_eq!(s.last_outcome, Some("throttled"));
        assert_eq!(s.next_at, until);
        assert!(s.backoff);
        assert!(!batch_room_ready(&s, true, false, until - secs(1)));
        assert!(batch_room_ready(&s, true, false, until));
        apply("soop-limit", &mut s, Outcome::Ok, secs(5), secs(120), true);
        assert_eq!(s.last_outcome, Some("ok"));
        assert!(!s.backoff);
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

    #[test]
    fn normal_preferences_keep_snapshot_current_while_config_and_state_changes_reject_late_replies()
    {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-nonmonitor-preferences";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-nonmonitor-preferences', 'bilibili', '123', 'https://example.org/123', 'host', 'title', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let snapshot = db.get_room(id).unwrap().unwrap();
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        assert!(room_snapshot_is_current(&db, &snapshot, None, epoch));

        // 备注/标签保留真实 updated_at 写入语义，但属于非监控偏好：
        // 不推进检查代次，也不让旧回包因更新时间被一刀切丢弃。
        db.set_room_rules(id, "备注", "标签", None, None, None, None, None, None)
            .unwrap();
        assert_eq!(room_check_generation(id), generation);
        let noted = db.get_room(id).unwrap().unwrap();
        assert!(noted.updated_at >= snapshot.updated_at);
        assert!(room_snapshot_is_current(&db, &snapshot, None, epoch));

        // 观看画质同样只写真实 updated_at，不改变直播检测/在途结果有效性。
        db.set_quality(id, None, Some(400)).unwrap();
        assert_eq!(room_check_generation(id), generation);
        let viewed = db.get_room(id).unwrap().unwrap();
        assert!(viewed.updated_at >= snapshot.updated_at);
        assert!(room_snapshot_is_current(&db, &snapshot, None, epoch));

        // 录制画质/线路/分片配置参与旧回包比对，避免迟到回包按旧配置触发自动录制；
        // 它们仍不推进监控检查代次。
        db.set_quality(id, Some(150), None).unwrap();
        assert_eq!(room_check_generation(id), generation);
        assert!(!room_snapshot_is_current(&db, &snapshot, None, epoch));
        let after_quality = db.get_room(id).unwrap().unwrap();
        assert!(room_snapshot_is_current(&db, &after_quality, None, epoch));

        db.set_record_line(id, Some("B")).unwrap();
        assert_eq!(room_check_generation(id), generation);
        assert!(!room_snapshot_is_current(&db, &after_quality, None, epoch));
        let after_line = db.get_room(id).unwrap().unwrap();

        db.set_room_rules(
            id,
            "备注",
            "标签",
            None,
            None,
            Some(120),
            Some(64),
            None,
            None,
        )
        .unwrap();
        assert_eq!(room_check_generation(id), generation);
        assert!(!room_snapshot_is_current(&db, &after_line, None, epoch));
        let after_split = db.get_room(id).unwrap().unwrap();

        // 标题规则真正变化影响自动开录判断：推进代次并拒绝旧快照。
        db.set_room_rules(
            id,
            "备注",
            "标签",
            Some("only"),
            None,
            Some(120),
            Some(64),
            None,
            None,
        )
        .unwrap();
        assert_ne!(room_check_generation(id), generation);
        assert!(!room_snapshot_is_current(&db, &after_split, None, epoch));
        let ruled = db.get_room(id).unwrap().unwrap();
        assert!(room_snapshot_is_current(&db, &ruled, None, epoch));

        // 自动录制/暂停开关只有实际变化才推进代次；重复设置同一值不得清掉当前健康状态。
        let after_rules = room_check_generation(id);
        db.set_auto_record(id, true).unwrap();
        assert_eq!(room_check_generation(id), after_rules);
        db.set_auto_record(id, false).unwrap();
        assert_ne!(room_check_generation(id), after_rules);
        assert!(!room_snapshot_is_current(&db, &ruled, None, epoch));
        let after_auto = db.get_room(id).unwrap().unwrap();
        let after_auto_generation = room_check_generation(id);
        db.set_monitor_paused(id, false).unwrap();
        assert_eq!(room_check_generation(id), after_auto_generation);
        db.set_monitor_paused(id, true).unwrap();
        assert_ne!(room_check_generation(id), after_auto_generation);
        assert!(!room_snapshot_is_current(&db, &after_auto, None, epoch));

        // 换新配置后的快照可正常继续比对，不被历史记录污染。
        let paused = db.get_room(id).unwrap().unwrap();
        assert!(room_snapshot_is_current(&db, &paused, None, epoch));

        // 较新的房态落库后，迟到旧回包必须被必要房态检查拒绝，不能覆盖新标题/在播/检查时间。
        let state_id = "rm-late-state-snapshot";
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,auto_record,monitor_paused,created_at,updated_at)
             VALUES ('rm-late-state-snapshot','bilibili','124','https://example.org/124','host','旧标题',0,1,0,1,1);",
        )
        .unwrap();
        let old_state = db.get_room(state_id).unwrap().unwrap();
        db.update_room_info(
            state_id,
            &RoomInfo {
                host_name: "host".into(),
                room_name: "新标题".into(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: Some(200),
                online: Some(12),
                stable_id: Some("124".into()),
                extra: serde_json::json!({}),
            },
        )
        .unwrap();
        assert!(
            !room_snapshot_is_current(&db, &old_state, None, room_epoch(state_id)),
            "迟到回包不得覆盖较新的房态/检查时间"
        );
    }

    #[test]
    fn local_room_updates_are_superseded_while_identity_and_removal_stay_invalid() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-superseded-class";
        let other = "rm-superseded-douyin";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-superseded-class', 'bilibili', '123', 'https://example.org/123', 'host', '旧标题', 0, 1, 0, 0, 100, 100),
                    ('rm-superseded-douyin', 'douyin', 'W1', 'https://live.douyin.com/W1', '主播', '旧标题', 0, 1, 0, 0, 100, 100);",
        )
        .unwrap();
        let epoch = room_epoch(id);
        let snapshot = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_snapshot_state(&db, &snapshot, Some(epoch), epoch),
            SnapshotState::Current
        );

        // 备注/标签、观看画质不改变监控快照语义，仍是当前快照。
        db.set_room_rules(id, "备注", "标签", None, None, None, None, None, None)
            .unwrap();
        db.set_quality(id, None, Some(400)).unwrap();
        assert_eq!(
            room_snapshot_state(&db, &snapshot, Some(epoch), epoch),
            SnapshotState::Current
        );

        // 手动刷新（较新房态写入）使在途旧快照成为 Superseded。
        let refreshed_info = RoomInfo {
            host_name: "host".into(),
            room_name: "新标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(200),
            online: Some(12),
            stable_id: Some("123".into()),
            extra: serde_json::json!({}),
        };
        db.update_room_info(id, &refreshed_info).unwrap();
        assert_eq!(
            room_snapshot_state(&db, &snapshot, None, epoch),
            SnapshotState::Superseded
        );
        let after_refresh = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_snapshot_state(&db, &after_refresh, None, epoch),
            SnapshotState::Current
        );

        // 录制画质/线路/分片配置与关注晋升都是本地写入替代旧快照，不是未知异常。
        db.set_quality(id, Some(150), None).unwrap();
        assert_eq!(
            room_snapshot_state(&db, &after_refresh, None, epoch),
            SnapshotState::Superseded
        );
        let after_quality = db.get_room(id).unwrap().unwrap();
        db.set_record_line(id, Some("B")).unwrap();
        assert_eq!(
            room_snapshot_state(&db, &after_quality, None, epoch),
            SnapshotState::Superseded
        );
        let after_line = db.get_room(id).unwrap().unwrap();
        db.set_room_rules(
            id,
            "备注",
            "标签",
            None,
            None,
            Some(120),
            Some(64),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            room_snapshot_state(&db, &after_line, None, epoch),
            SnapshotState::Superseded
        );
        let dy_epoch = room_epoch(other);
        let dy_snapshot = db.get_room(other).unwrap().unwrap();
        db.mark_douyin_batch_room(other, Some("U1"), Some("ROOM-1"))
            .unwrap();
        assert_eq!(
            room_snapshot_state(&db, &dy_snapshot, Some(dy_epoch), dy_epoch),
            SnapshotState::Superseded
        );

        // 身份代次不符与移除仍是 Invalid/Discarded，不能被当成 Superseded。
        let ruled = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_snapshot_state(&db, &ruled, Some(epoch + 1), epoch),
            SnapshotState::Invalid
        );
        db.delete_room(id).unwrap();
        assert_eq!(
            room_snapshot_state(&db, &ruled, None, room_epoch(id)),
            SnapshotState::Invalid
        );
        assert_eq!(
            snapshot_outcome(&db, &ruled, None, room_epoch(id)),
            Outcome::Discarded
        );
    }

    #[test]
    fn superseded_reply_preserves_previous_state_without_sampling_and_short_rechecks() {
        let unix = crate::db::now_ts();
        let id = "rm-superseded-reply";
        let now = Instant::now();
        let old_checked = unix - 5;
        let stats = MonitorStats::new_at(unix - 10);
        let token = stats.dispatch_tracked("bilibili", id, 0, now, CheckRoute::Batch);
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now + secs(30),
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch: room_epoch(id),
                check_generation: room_check_generation(id),
                last_outcome: Some("ok"),
                last_checked_at: Some(old_checked),
                ..Default::default()
            },
        );
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(
            &mut rx,
            &mut schedule,
            secs(30),
            secs(120),
            true,
            &stats,
            true,
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("ok"), "healthy result preserved");
        assert_eq!(entry.last_checked_at, Some(old_checked));
        assert!(
            entry.next_at <= Instant::now() + secs(2),
            "superseded reply should short-recheck instead of delaying a whole interval"
        );
        assert!(
            !stats.snapshot(unix).platforms.contains_key("bilibili"),
            "superseded old snapshot must not pollute 24h stats"
        );

        // 旧状态本就失败/退避时保持失败状态与退避约束，不伪装成功也不污染统计。
        let stats2 = MonitorStats::new_at(unix - 10);
        let id2 = "rm-superseded-failed";
        let token2 = stats2.dispatch_tracked("bilibili", id2, 0, now, CheckRoute::Batch);
        let mut failed = Schedule {
            grid_at: now,
            next_at: now + secs(20),
            interval_secs: 30,
            inflight: true,
            inflight_token: token2,
            epoch: room_epoch(id2),
            check_generation: room_check_generation(id2),
            last_outcome: Some("failed"),
            last_checked_at: Some(unix - 30),
            backoff: true,
            error_count: 2,
            throttle_streak: 1,
            ..Default::default()
        };
        let failed_next = failed.next_at;
        apply(
            id2,
            &mut failed,
            Outcome::Superseded,
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(failed.last_outcome, Some("failed"));
        assert_eq!(failed.last_checked_at, Some(unix - 30));
        assert_eq!(failed.next_at, failed_next);
        assert!(failed.backoff);
        assert_eq!(failed.error_count, 2);
        assert_eq!(failed.throttle_streak, 1);

        // 旧状态本就过期（ok 但时间旧）时保留旧时间，仍需新检查刷新。
        let mut stale = Schedule {
            grid_at: now,
            next_at: now + secs(30),
            interval_secs: 30,
            last_outcome: Some("ok"),
            last_checked_at: Some(unix - 3600),
            ..Default::default()
        };
        apply(
            id,
            &mut stale,
            Outcome::Superseded,
            secs(30),
            secs(120),
            true,
        );
        assert_eq!(stale.last_outcome, Some("ok"));
        assert_eq!(stale.last_checked_at, Some(unix - 3600));
        assert!(
            stale.next_at <= Instant::now() + secs(2),
            "stale prior ok should short-recheck without fabricating a fresh check time"
        );
    }

    #[test]
    fn rooms_cache_revision_invalidates_within_ttl_after_local_room_mutations() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-cache-rev";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-cache-rev', 'bilibili', '9', 'https://example.org/9', 'h', 't', 1, 1)",
        )
        .unwrap();
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        assert_eq!(cache.as_ref().unwrap().1.len(), 1);
        let before = room_snapshot_room_revision(id);
        db.set_quality(id, Some(150), None).unwrap();
        let after_quality = room_snapshot_room_revision(id);
        assert!(after_quality > before);
        assert!(
            refresh_rooms_cache(&db, &mut cache, &mut meta, now + secs(1)),
            "本地写入后内 TTL 内必须刷新缓存"
        );
        assert_eq!(cache.as_ref().unwrap().1[0].record_qn, 150);
        db.set_record_line(id, Some("B")).unwrap();
        let after_line = room_snapshot_room_revision(id);
        assert!(after_line > after_quality);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cache.as_ref().unwrap().1[0].record_line.as_deref(),
            Some("B")
        );
        db.set_room_rules(id, "", "", None, None, Some(120), Some(64), None, None)
            .unwrap();
        assert!(room_snapshot_room_revision(id) > after_line);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cache.as_ref().unwrap().1[0].split_max_duration_sec,
            Some(120)
        );
    }

    #[test]
    fn snapshot_statuses_never_reinserts_stale_generation_or_epoch_after_boundary() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-snapshot-filter-stale";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-snapshot-filter-stale', 'bilibili', '125', 'https://example.org/125', 'host', 'title', 1, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let now = Instant::now();
        let entry = Schedule {
            grid_at: now,
            next_at: now + Duration::from_secs(20),
            interval_secs: 30,
            epoch,
            check_generation: generation,
            last_outcome: Some("ok"),
            last_checked_at: Some(crate::db::now_ts()),
            ..Default::default()
        };
        let stale_schedule = HashMap::from([(id.to_string(), entry)]);
        let batches: HashMap<&'static str, BatchState> = HashMap::new();
        let statuses: MonitorStatusMap = Arc::new(Mutex::new(HashMap::new()));
        let rooms_cache: Option<(Instant, Vec<omnirec_ipc::RoomRecord>, bool)> = None;
        snapshot_statuses(&stale_schedule, &statuses, &batches, &rooms_cache);
        assert!(statuses.lock().unwrap().contains_key(id));

        // 同秒配置切换已清空状态缓存，但 tick 尚未清理旧排期：本拍快照不得把旧结果写回缓存。
        db.set_auto_record(id, false).unwrap();
        statuses.lock().unwrap().clear();
        snapshot_statuses(&stale_schedule, &statuses, &batches, &rooms_cache);
        assert!(
            !statuses.lock().unwrap().contains_key(id),
            "旧检查代次排期不得重新插入监控状态缓存"
        );

        // 身份代次（删除/重加）变化后的旧排期同样不得重新进入缓存。
        let fresh_generation = room_check_generation(id);
        let mut fresh = entry;
        fresh.check_generation = fresh_generation;
        fresh.epoch = room_epoch(id);
        let fresh_schedule = HashMap::from([(id.to_string(), fresh)]);
        snapshot_statuses(&fresh_schedule, &statuses, &batches, &rooms_cache);
        assert!(statuses.lock().unwrap().contains_key(id));
        bump_room_epoch(id);
        statuses.lock().unwrap().clear();
        snapshot_statuses(&fresh_schedule, &statuses, &batches, &rooms_cache);
        assert!(
            !statuses.lock().unwrap().contains_key(id),
            "旧身份代次排期不得重新插入监控状态缓存"
        );
    }

    #[test]
    fn single_check_snapshot_rejects_pause_resume_and_rule_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        let id = "rm-single-config-stale";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-single-config-stale', 'bilibili', '123', 'https://example.org/123', 'host', 'title', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let snapshot = db.get_room(id).unwrap().unwrap();
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        assert!(room_snapshot_is_current(&db, &snapshot, Some(epoch), epoch));

        // 暂停后配置字段已变，旧快照立即失效；马上恢复也要由检查代次拦住旧派发。
        db.set_monitor_paused(id, true).unwrap();
        assert!(!room_snapshot_is_current(
            &db,
            &snapshot,
            Some(epoch),
            epoch
        ));
        db.set_monitor_paused(id, false).unwrap();
        assert_ne!(
            room_check_generation(id),
            generation,
            "同秒暂停再恢复必须推进检查代次，调用方据此丢弃旧回包"
        );
        let resumed = db.get_room(id).unwrap().unwrap();
        assert!(room_snapshot_is_current(&db, &resumed, Some(epoch), epoch));

        // 规则/自动录制等配置切换同样拒绝旧快照。
        db.set_room_rules(id, "", "", Some("only"), None, None, None, None, None)
            .unwrap();
        assert!(!room_snapshot_is_current(&db, &resumed, Some(epoch), epoch));
        let ruled = db.get_room(id).unwrap().unwrap();
        assert!(room_snapshot_is_current(&db, &ruled, Some(epoch), epoch));

        // 身份代次不匹配必须拒绝，不依赖 DB 是否仍存在。
        assert!(!room_snapshot_is_current(
            &db,
            &ruled,
            Some(epoch + 1),
            epoch
        ));
    }

    #[test]
    fn drain_ignores_stale_token_and_counts_matching_reply_once() {
        let unix = crate::db::now_ts();
        let id = "rm-drain-token-test";
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        let token = stats.dispatch_tracked("bilibili", id, 0, now, CheckRoute::Batch);
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now,
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch: room_epoch(id),
                ..Default::default()
            },
        );
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        // 旧令牌/无令牌回包不能动新排期或统计。
        for stale_token in [0, token + 1] {
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token: stale_token,
                outcome: Outcome::Failed,
            });
        }
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        assert!(schedule[id].inflight);
        assert_eq!(schedule[id].last_outcome, None);
        assert_eq!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .map(|p| p.check_count_24h),
            None
        );

        // 正确令牌只配对一次；重复回包不能覆盖排期或再计样本。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        assert!(!schedule[id].inflight);
        assert_eq!(schedule[id].last_outcome, Some("ok"));
        let first_next_at = schedule[id].next_at;
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Failed,
        });
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        assert_eq!(schedule[id].last_outcome, Some("ok"));
        assert_eq!(schedule[id].next_at, first_next_at);
        let bili = stats
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .copied()
            .unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(stats.room_route("bilibili", id, 0), "batch");
    }

    #[test]
    fn batch_reporter_updates_fallback_and_snapshot_routes_at_execution() {
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let now = Instant::now();
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let room_id = "rm-reporter-route";
        let token = stats.dispatch_tracked("bilibili", room_id, 0, now, CheckRoute::Batch);
        assert_eq!(stats.room_route("bilibili", room_id, 0), "batch");
        let reporter = BatchReporter {
            douyin_probes: Default::default(),
            douyin_live_only: Default::default(),
            soop_requests: None,
            tx,
            completed: Arc::new(Mutex::new(HashSet::new())),
            tokens: Arc::new(HashMap::from([(room_id.to_string(), token)])),
            stats: stats.clone(),
        };
        reporter.note_route(room_id, CheckRoute::Fallback);
        reporter.send(room_id, Outcome::Ok);
        // 重复发送不得再产生回包；失败回包不能覆盖第一条结果。
        reporter.send(room_id, Outcome::Failed);
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            room_id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now,
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch: room_epoch(room_id),
                ..Default::default()
            },
        );
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        assert_eq!(stats.room_route("bilibili", room_id, 0), "fallback");
        assert!(!schedule[room_id].inflight);
        let bili = stats
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .copied()
            .unwrap();
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 1);
    }

    #[test]
    fn shutdown_and_reopen_keeps_inflight_placeholder_until_stale_reply_consumed() {
        let unix = crate::db::now_ts();
        let id = "rm-f4-shutdown-reopen";
        let stats = MonitorStats::new_at(unix - 10);
        let start = Instant::now();
        let token = stats.dispatch_tracked("bilibili", id, 0, start, CheckRoute::Batch);
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch: room_epoch(id),
                last_outcome: Some("ok"),
                last_checked_at: Some(unix),
                backoff: true,
                ..Default::default()
            },
        );
        // 与 tick(base <= 0) 相同：暂停排期并作废路径/在途统计，但保留在途占位。
        mark_paused_schedule(&mut schedule);
        stats.invalidate_inflight();
        let entry = &schedule[id];
        assert!(entry.inflight, "旧请求未回时必须保留在途占位（F4）");
        assert!(entry.discard_inflight);
        assert!(
            !entry.paused,
            "在途条目由关闭标记消费，不交给 resume 直接重排"
        );
        assert_eq!(entry.last_outcome, None);
        assert_eq!(entry.last_checked_at, None);
        assert!(!entry.backoff);
        assert_eq!(stats.room_route("bilibili", id, 0), "unknown");

        // 重开检测时旧请求仍在途：resume 不得清掉占位或重排它，因此不会重复派发。
        let reopened_at = start + Duration::from_secs(5);
        resume_schedule(&mut schedule, 30, reopened_at);
        assert!(schedule[id].inflight);
        assert!(schedule[id].discard_inflight);
        assert_eq!(schedule[id].next_at, start);

        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: token + 1,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        assert!(schedule[id].inflight, "错误令牌不能提前释放占位");

        // 旧回包在恢复后才到：只释放占位，不恢复 ok、不采样、不改路径。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert!(!entry.discard_inflight);
        assert!(entry.paused, "释放后等待恢复阶段错峰重排");
        assert_eq!(entry.last_outcome, None);
        assert_eq!(entry.last_checked_at, None);
        assert_eq!(stats.room_route("bilibili", id, 0), "unknown");
        assert!(stats
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .is_none_or(|p| p.check_count_24h == 0));

        // 再开启时按新间隔散开，不沿用关停前的旧拍点。
        let next_reopen = reopened_at + Duration::from_secs(10);
        resume_schedule(&mut schedule, 30, next_reopen);
        let entry = &schedule[id];
        assert!(!entry.paused);
        assert!(!entry.backoff);
        assert_eq!(entry.grid_at, entry.next_at);
        assert!(entry.next_at >= next_reopen);

        // 关停第一拍 drain 先于 tick：在途回包直接消费占位但不采样/恢复状态。
        let id2 = "rm-f4-shutdown-first-tick";
        let stats2 = MonitorStats::new_at(unix - 10);
        let token2 = stats2.dispatch_tracked("douyu", id2, 0, start, CheckRoute::Single);
        let mut schedule2: HashMap<String, Schedule> = HashMap::new();
        schedule2.insert(
            id2.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                inflight: true,
                inflight_token: token2,
                epoch: room_epoch(id2),
                ..Default::default()
            },
        );
        let (tx2, mut rx2) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx2.send(CheckReply {
            id: id2.to_string(),
            token: token2,
            outcome: Outcome::Failed,
        });
        drain(
            &mut rx2,
            &mut schedule2,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats2,
            false,
        );
        let entry = &schedule2[id2];
        assert!(!entry.inflight);
        assert!(entry.paused);
        assert_eq!(entry.last_outcome, None);
        assert_eq!(stats2.room_route("douyu", id2, 0), "unknown");
        assert!(stats2
            .snapshot(unix)
            .platforms
            .get("douyu")
            .is_none_or(|p| p.check_count_24h == 0));
    }

    #[test]
    fn fast_pause_resume_invalidates_old_schedule_status_and_inflight_reply() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        let id = "rm-fast-pause-resume";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-fast-pause-resume', 'bilibili', '321', 'https://example.org/321', 'host', 'title', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let old_generation = room_check_generation(id);
        let epoch = room_epoch(id);
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let start = Instant::now();
        let token = stats.dispatch_tracked("bilibili", id, epoch, start, CheckRoute::Single);
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch,
                check_generation: old_generation,
                last_outcome: Some("ok"),
                last_checked_at: Some(unix),
                ..Default::default()
            },
        );
        // 同秒内暂停再恢复：updated_at 可保持不变，但本进程检查代次必须推进。
        db.set_monitor_paused(id, true).unwrap();
        db.set_monitor_paused(id, false).unwrap();
        assert_ne!(room_check_generation(id), old_generation);
        // 与 room_set_monitor 一致：清掉统计路径，再让 tick 清理旧代次排期。
        stats.forget_room(id);
        discard_stale_generations(&mut schedule, &stats);
        let entry = &schedule[id];
        assert!(entry.inflight, "旧请求未回时保留占位防止重复派发");
        assert!(entry.discard_inflight);
        assert_eq!(entry.last_outcome, None);
        assert_eq!(entry.last_checked_at, None);
        assert_eq!(stats.room_route("bilibili", id, epoch), "unknown");

        // 旧回包迟到：只释放占位，不 apply 成旧 ok、不采样、不改路径。
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats,
            true,
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert!(entry.paused, "释放占位后等待恢复阶段错峰重排");
        assert_eq!(entry.last_outcome, None);
        assert_eq!(entry.last_checked_at, None);
        assert_eq!(stats.room_route("bilibili", id, epoch), "unknown");
        assert!(stats
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .is_none_or(|p| p.check_count_24h == 0));

        // 已完成的旧排期（非在途）也不能继承旧 ok/退避/路径，tick 清理直接丢弃重建。
        let id2 = "rm-fast-pause-resume-idle";
        let stats2 = MonitorStats::new_at(unix - 10);
        let old_generation2 = room_check_generation(id2);
        let epoch2 = room_epoch(id2);
        let _ = stats2.dispatch_tracked("bilibili", id2, epoch2, start, CheckRoute::Batch);
        let mut schedule2: HashMap<String, Schedule> = HashMap::new();
        schedule2.insert(
            id2.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                epoch: epoch2,
                check_generation: old_generation2,
                last_outcome: Some("ok"),
                last_checked_at: Some(unix),
                backoff: true,
                ..Default::default()
            },
        );
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('{id2}', 'bilibili', '322', 'https://example.org/322', 'host', 'title', 0, 1, 0, 0, 100, 100)"
        ))
        .unwrap();
        db.set_monitor_paused(id2, true).unwrap();
        db.set_monitor_paused(id2, false).unwrap();
        discard_stale_generations(&mut schedule2, &stats2);
        assert!(!schedule2.contains_key(id2), "旧代次非在途排期必须丢弃重建");
        assert_eq!(stats2.room_route("bilibili", id2, epoch2), "unknown");

        // drain 必须先确认统计令牌有效再改排期：仅令牌失效时也不能把旧结果 apply 进排期。
        let id3 = "rm-drain-validity-first";
        let stats3 = MonitorStats::new_at(unix - 10);
        let epoch3 = room_epoch(id3);
        let generation3 = room_check_generation(id3);
        let token3 = stats3.dispatch_tracked("bilibili", id3, epoch3, start, CheckRoute::Single);
        stats3.forget_room(id3); // 模拟边界清理已作废统计令牌，但排期尚未收到结果
        let mut schedule3: HashMap<String, Schedule> = HashMap::new();
        schedule3.insert(
            id3.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                inflight: true,
                inflight_token: token3,
                epoch: epoch3,
                check_generation: generation3,
                ..Default::default()
            },
        );
        let (tx3, mut rx3) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx3.send(CheckReply {
            id: id3.to_string(),
            token: token3,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx3,
            &mut schedule3,
            Duration::from_secs(30),
            Duration::from_secs(120),
            true,
            &stats3,
            true,
        );
        let entry = &schedule3[id3];
        assert!(!entry.inflight);
        assert!(entry.paused);
        assert_eq!(entry.last_outcome, None, "无效令牌不得先 apply 旧结果");
        assert!(stats3
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .is_none_or(|p| p.check_count_24h == 0));
    }

    #[test]
    fn snapshot_promotion_and_degrade_helpers_reject_stale_identity_or_config() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url, host_name, title, is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at) VALUES
             ('rm-snap-promo', 'douyin', 'W-PROMO', NULL, NULL, 'https://live.douyin.com/W-PROMO', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-snap-paused', 'douyin', 'W-PAUSE', NULL, NULL, 'https://live.douyin.com/W-PAUSE', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-snap-rule', 'douyin', 'W-RULE', NULL, NULL, 'https://live.douyin.com/W-RULE', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-snap-epoch', 'douyin', 'W-EPOCH', NULL, NULL, 'https://live.douyin.com/W-EPOCH', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-snap-uid', 'douyin', 'W-UID', NULL, NULL, 'https://live.douyin.com/W-UID', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-degrade', 'douyu', '9001', NULL, NULL, 'https://www.douyu.com/9001', '主播', '旧标题', 0, 1, 0, 1, 100, 100);",
        )
        .unwrap();
        let live = live_follow_for("U1", "W-PROMO", "ROOM-PROMO");
        let info =
            crate::platform::douyin_follow::live_follow_to_room_info(&live, None, None, None);

        let original = db.get_room("rm-snap-promo").unwrap().unwrap();
        let epoch = room_epoch("rm-snap-promo");
        db.mark_douyin_batch_room("rm-snap-promo", Some("U1"), Some("ROOM-PROMO"))
            .unwrap();
        let current = snapshot_promotion_room(&db, &original, epoch, &info)
            .expect("同一 epoch 的本次关注晋升应通过");
        assert!(current.batch_follow);
        assert_eq!(current.platform_uid.as_deref(), Some("U1"));
        assert_eq!(current.internal_room_id.as_deref(), Some("ROOM-PROMO"));

        // 暂停后即使被旧快照晋升也不能回写。
        let paused = db.get_room("rm-snap-paused").unwrap().unwrap();
        let paused_epoch = room_epoch("rm-snap-paused");
        db.set_monitor_paused("rm-snap-paused", true).unwrap();
        db.mark_douyin_batch_room("rm-snap-paused", Some("U1"), Some("ROOM-PROMO"))
            .unwrap();
        assert!(snapshot_promotion_room(&db, &paused, paused_epoch, &info).is_none());

        // 规则切换后旧快照不得晋升回写。
        let ruled = db.get_room("rm-snap-rule").unwrap().unwrap();
        let ruled_epoch = room_epoch("rm-snap-rule");
        db.set_room_rules(
            "rm-snap-rule",
            "",
            "",
            Some("only"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        db.mark_douyin_batch_room("rm-snap-rule", Some("U1"), Some("ROOM-PROMO"))
            .unwrap();
        assert!(snapshot_promotion_room(&db, &ruled, ruled_epoch, &info).is_none());

        // 删除重加后旧 epoch 不能认领新房间。
        let epoch_original = db.get_room("rm-snap-epoch").unwrap().unwrap();
        let old_epoch = room_epoch("rm-snap-epoch");
        bump_room_epoch("rm-snap-epoch");
        db.mark_douyin_batch_room("rm-snap-epoch", Some("U1"), Some("ROOM-PROMO"))
            .unwrap();
        assert!(snapshot_promotion_room(&db, &epoch_original, old_epoch, &info).is_none());

        // 晋升写入的 UID 必须来自本次快照，其它身份改动不能借机落库。
        let uid_original = db.get_room("rm-snap-uid").unwrap().unwrap();
        let uid_epoch = room_epoch("rm-snap-uid");
        db.mark_douyin_batch_room("rm-snap-uid", Some("OTHER-UID"), Some("ROOM-PROMO"))
            .unwrap();
        assert!(snapshot_promotion_room(&db, &uid_original, uid_epoch, &info).is_none());

        // 连续缺项降级仅允许 batch_follow=true -> false 且同一 epoch/其余配置未变。
        let degrade_original = db.get_room("rm-degrade").unwrap().unwrap();
        let degrade_epoch = room_epoch("rm-degrade");
        db.clear_batch_follow("rm-degrade").unwrap();
        let degraded = degraded_room_snapshot(&db, &degrade_original, degrade_epoch)
            .expect("本次缺项降级应通过");
        assert!(!degraded.batch_follow);
        assert!(room_snapshot_is_current(
            &db,
            &degraded,
            Some(degrade_epoch),
            room_epoch("rm-degrade")
        ));
    }

    #[test]
    fn batch_next_check_uses_platform_tick_and_cooldown_lower_bound() {
        let now = Instant::now();
        let batch_at = now + Duration::from_secs(30);
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let mut state = BatchState::new();
        state.at = Some(batch_at);
        batches.insert("bilibili", state);
        let mut entry = Schedule {
            grid_at: now + Duration::from_secs(40),
            next_at: now + Duration::from_secs(40),
            interval_secs: 30,
            ..Default::default()
        };
        assert_eq!(
            effective_next_check_at(&entry, Some("bilibili"), &batches),
            batch_at,
            "批量房间不能沿用单房 next_at"
        );
        assert_eq!(
            effective_next_check_at(&entry, None, &batches),
            entry.next_at,
            "单房仍使用自己的排期"
        );
        let cooldown = now + Duration::from_secs(120);
        *batches
            .get_mut("bilibili")
            .unwrap()
            .not_before
            .lock()
            .unwrap() = Some(cooldown);
        assert_eq!(
            effective_next_check_at(&entry, Some("bilibili"), &batches),
            cooldown,
            "平台冷却必须作为下次检查下限"
        );
        entry.backoff = true;
        entry.next_at = now + Duration::from_secs(200);
        assert_eq!(
            effective_next_check_at(&entry, Some("bilibili"), &batches),
            entry.next_at,
            "房间自身退避晚于批次拍点时以更晚者为下限"
        );
        entry.backoff = false;
        entry.next_at = now + Duration::from_secs(300);
        assert_eq!(
            effective_next_check_at(&entry, Some("bilibili"), &batches),
            cooldown,
            "非退避房间忽略单房 next_at"
        );

        // 真实快照输出：启用 UID 批量的 B 站房间（即使 batch_follow=false）
        // 在 UI 倒计时使用批次拍点/冷却，而不是单房 40s。
        let mut room = batch_room();
        room.id = "rm-countdown".into();
        room.platform_uid = Some("42".into());
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        entry.next_at = now + Duration::from_secs(300);
        entry.grid_at = entry.next_at;
        schedule.insert(room.id.clone(), entry);
        let rooms_cache = Some((now, vec![room], false));
        let statuses: MonitorStatusMap = Arc::new(Mutex::new(HashMap::new()));
        snapshot_statuses(&schedule, &statuses, &batches, &rooms_cache);
        let next = statuses
            .lock()
            .unwrap()
            .get("rm-countdown")
            .unwrap()
            .next_check_in_secs;
        assert!(
            (118..=120).contains(&next),
            "冷却下限应约 120s，实际 {next}s"
        );
        *batches
            .get_mut("bilibili")
            .unwrap()
            .not_before
            .lock()
            .unwrap() = None;
        snapshot_statuses(&schedule, &statuses, &batches, &rooms_cache);
        let next = statuses
            .lock()
            .unwrap()
            .get("rm-countdown")
            .unwrap()
            .next_check_in_secs;
        assert!((28..=30).contains(&next), "批次拍点应约 30s，实际 {next}s");
    }

    fn snapshot_info(title: &str, is_live: bool, online: Option<u64>, stable: &str) -> RoomInfo {
        RoomInfo {
            host_name: "主播".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live,
            started_at: is_live.then_some(200),
            online,
            stable_id: Some(stable.into()),
            extra: serde_json::json!({}),
        }
    }

    fn cached_room(cache: &Option<RoomsCache>, id: &str) -> Option<omnirec_ipc::RoomRecord> {
        cache
            .as_ref()
            .and_then(|(_, rooms, _)| rooms.iter().find(|room| room.id == id).cloned())
    }

    fn insert_monitor_test_room(db: &Db, id: &str, platform: &str, platform_uid: Option<&str>) {
        let uid = platform_uid.map_or_else(|| "NULL".to_string(), |uid| format!("'{uid}'"));
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('{id}', '{platform}', '{id}', {uid}, 'https://example.org/{id}',
                     '主播', '标题', 0, 1, 0, 0, 100, 100)"
        ))
        .unwrap();
    }

    fn load_monitor_test_cache(
        db: &Db,
        id: &str,
        now: Instant,
    ) -> (
        Option<RoomsCache>,
        RoomsCacheMeta,
        omnirec_ipc::RoomRecord,
        u64,
        CheckIdentity,
    ) {
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(db, &mut cache, &mut meta, now));
        let room = cached_room(&cache, id).expect("房间应进入监控缓存");
        let identity = CheckIdentity {
            epoch: room_epoch(id),
            generation: room_check_generation(id),
        };
        let revision = meta.room_revisions[meta.positions[id]];
        (cache, meta, room, revision, identity)
    }

    fn assert_superseded_retry_window(
        entry: &Schedule,
        id: &str,
        before: Instant,
        after: Instant,
        wait: Duration,
    ) {
        let span = wait.mul_f64(BACKOFF_JITTER_PCT as f64 / 100.0);
        let earliest = add_jitter(before + wait, id, span).max(before + Duration::from_secs(1));
        let latest = add_jitter(after + wait, id, span).max(after + Duration::from_secs(1));
        assert!(
            entry.next_at >= earliest && entry.next_at <= latest,
            "expected retry in [{earliest:?}, {latest:?}], got {:?}",
            entry.next_at
        );
        assert_eq!(entry.grid_at, entry.next_at);
    }

    #[test]
    fn room_cache_refreshes_after_real_db_writes_but_not_noop_or_touch_only() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-cache-real-write";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-cache-real-write', 'bilibili', '8801', 'U8801',
                     'https://example.org/8801', '旧主播', '旧标题', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        assert_eq!(cached_room(&cache, id).unwrap().title, "旧标题");

        // update_room_info 改标题/在播/成功时间：TTL 内立刻换入缓存行。
        let before = room_snapshot_room_revision(id);
        db.update_room_info(id, &snapshot_info("新标题", true, Some(12), "8801"))
            .unwrap();
        assert!(room_snapshot_room_revision(id) > before);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let row = cached_room(&cache, id).unwrap();
        assert_eq!(row.title, "新标题");
        assert!(row.is_live);
        assert_eq!(row.online, Some(12));

        // 成功时间与人数变化刷新；同一秒同一人数的重复触达只动 updated_at，不制造新版本。
        db.touch_room_throttled_at(id, Some(15), 10, 1_000_000)
            .unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let row = cached_room(&cache, id).unwrap();
        assert_eq!(row.online, Some(15));
        assert_eq!(row.last_checked_at, Some(1_000_000));
        let quiet_revision = room_snapshot_room_revision(id);
        db.touch_room_throttled_at(id, Some(15), 10, 1_000_000)
            .unwrap();
        assert_eq!(room_snapshot_room_revision(id), quiet_revision);

        // 失败尝试只写 updated_at：不失效缓存，也不改写新鲜的成功时间。
        db.touch_room_at(id, 1_100_000).unwrap();
        assert_eq!(room_snapshot_room_revision(id), quiet_revision);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, id).unwrap().last_checked_at,
            Some(1_000_000)
        );

        // 录制画质/线路参与快照比对；观看画质与重复同值不触发无效重读。
        db.set_quality(id, Some(150), Some(400)).unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let row = cached_room(&cache, id).unwrap();
        assert_eq!(row.record_qn, 150);
        assert_eq!(row.view_qn, 400);
        let quality_revision = room_snapshot_room_revision(id);
        db.set_quality(id, Some(150), Some(500)).unwrap();
        assert_eq!(room_snapshot_room_revision(id), quality_revision);

        let line_revision = room_snapshot_room_revision(id);
        db.set_record_line(id, Some("B")).unwrap();
        assert!(room_snapshot_room_revision(id) > line_revision);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, id).unwrap().record_line.as_deref(),
            Some("B")
        );
        let line_quiet = room_snapshot_room_revision(id);
        db.set_record_line(id, Some("B")).unwrap();
        assert_eq!(room_snapshot_room_revision(id), line_quiet);

        // 备注/标签等非监控偏好不失效；切分配置变化才需要刷新。
        let rules_revision = room_snapshot_room_revision(id);
        db.set_room_rules(id, "新备注", "新标签", None, None, None, None, None, None)
            .unwrap();
        assert_eq!(room_snapshot_room_revision(id), rules_revision);
        db.set_room_rules(
            id,
            "新备注",
            "新标签",
            None,
            None,
            Some(120),
            Some(64),
            None,
            None,
        )
        .unwrap();
        assert!(room_snapshot_room_revision(id) > rules_revision);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, id).unwrap().split_max_duration_sec,
            Some(120)
        );

        // 关注批量标记、退出门槛与 rekey 只有真实字段变化才刷新。
        let mark_revision = room_snapshot_room_revision(id);
        db.mark_platform_batch_room(id, "bilibili", Some("U8801"))
            .unwrap();
        assert!(room_snapshot_room_revision(id) > mark_revision);
        let mark_quiet = room_snapshot_room_revision(id);
        db.mark_platform_batch_room(id, "bilibili", Some("U8801"))
            .unwrap();
        assert_eq!(room_snapshot_room_revision(id), mark_quiet);
        db.clear_batch_follow(id).unwrap();
        assert!(room_snapshot_room_revision(id) > mark_quiet);
        let clear_quiet = room_snapshot_room_revision(id);
        db.clear_batch_follow(id).unwrap();
        assert_eq!(room_snapshot_room_revision(id), clear_quiet);
        db.rekey_room(id, "8801", "https://example.org/8801b")
            .unwrap();
        let rekey_revision = room_snapshot_room_revision(id);
        assert!(rekey_revision > clear_quiet);
        db.rekey_room(id, "8801", "https://example.org/8801b")
            .unwrap();
        assert_eq!(room_snapshot_room_revision(id), rekey_revision);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, id).unwrap().canonical_url,
            "https://example.org/8801b"
        );

        // 重复设置同一暂停值不清健康：SQL 无实际变化时不推进代次/版本。
        db.set_monitor_paused(id, true).unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert!(cached_room(&cache, id).unwrap().monitor_paused);
        let paused_generation = room_check_generation(id);
        let paused_revision = room_snapshot_room_revision(id);
        db.set_monitor_paused(id, true).unwrap();
        assert_eq!(room_check_generation(id), paused_generation);
        assert_eq!(room_snapshot_room_revision(id), paused_revision);

        // 新增/删除/恢复房间成员变化：TTL 内也能看到集合更新。
        let mut draft = batch_room();
        draft.id = "rm-cache-real-write-2".into();
        draft.room_key = "8802".into();
        draft.canonical_url = "https://example.org/8802".into();
        draft.platform_uid = None;
        draft.created_at = 101;
        draft.updated_at = 101;
        let saved = db
            .insert_room(&draft, &snapshot_info("第二间", false, None, "8802"))
            .unwrap();
        assert_eq!(saved.id, "rm-cache-real-write-2");
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert!(cached_room(&cache, "rm-cache-real-write-2").is_some());
        db.delete_room("rm-cache-real-write-2").unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert!(cached_room(&cache, "rm-cache-real-write-2").is_none());
        db.restore_room("rm-cache-real-write-2").unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let restored = cached_room(&cache, "rm-cache-real-write-2").unwrap();
        assert!(!restored.monitor_paused);
        assert_eq!(restored.last_checked_at, None);
    }

    #[test]
    fn room_cache_refuses_stale_snapshot_when_reload_fails() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let prefix = "rm-cache-reload-fail";
        for index in 0..8u32 {
            db.exec_batch_for_test(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title,
                                   is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
                 VALUES ('{prefix}-{index}', 'bilibili', '89{index:02}', 'https://example.org/89{index:02}',
                         '主播', '标题', 0, 1, 0, 0, 100, 100)"
            ))
            .unwrap();
        }
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        assert_eq!(cache.as_ref().unwrap().1.len(), 8);

        // 大量脏行触发的全量重读失败：不能退回已知旧缓存继续派发这一拍。
        for index in 0..8u32 {
            let id = format!("{prefix}-{index}");
            db.set_quality(&id, Some(150 + index), None).unwrap();
        }
        db.exec_batch_for_test("ALTER TABLE room RENAME TO room_reload_unavailable")
            .unwrap();
        assert!(!refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, &format!("{prefix}-0"))
                .unwrap()
                .record_qn,
            10000,
            "重读失败时保留旧缓存供下拍重试，但不得把失败当成可派发的成功刷新"
        );
        db.exec_batch_for_test("ALTER TABLE room_reload_unavailable RENAME TO room")
            .unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(
            cached_room(&cache, &format!("{prefix}-0"))
                .unwrap()
                .record_qn,
            150
        );

        // 成员变化触发的重读失败同样不能继续使用缺少新成员的旧列表。
        let mut draft = batch_room();
        draft.id = format!("{prefix}-8");
        draft.room_key = "8899".into();
        draft.canonical_url = "https://example.org/8899".into();
        draft.platform_uid = None;
        draft.created_at = 101;
        draft.updated_at = 101;
        db.insert_room(&draft, &snapshot_info("新房间", false, None, "8899"))
            .unwrap();
        db.exec_batch_for_test("ALTER TABLE room RENAME TO room_reload_unavailable")
            .unwrap();
        assert!(!refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(cache.as_ref().unwrap().1.len(), 8);
        db.exec_batch_for_test("ALTER TABLE room_reload_unavailable RENAME TO room")
            .unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(cache.as_ref().unwrap().1.len(), 9);
        assert!(cached_room(&cache, &format!("{prefix}-8")).is_some());
    }

    #[test]
    fn batch_dispatch_revalidates_snapshot_and_releases_cancelled_placeholder() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-batch-reval-config";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-batch-reval-config', 'bilibili', '8811', 'U8811',
                     'https://example.org/8811', '主播', '标题', 1, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        let room = cached_room(&cache, id).unwrap();
        let identity = CheckIdentity {
            epoch: room_epoch(id),
            generation: room_check_generation(id),
        };
        let mut schedule: HashMap<String, Schedule> = HashMap::new();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now,
                interval_secs: 30,
                epoch: identity.epoch,
                check_generation: identity.generation,
                last_outcome: Some("ok"),
                last_checked_at: Some(crate::db::now_ts()),
                ..Default::default()
            },
        );
        assert_eq!(
            plan_batch_room(&schedule[id], true, false, false, now),
            BatchRoomPlan::Batch
        );
        let snapshot_revision = meta.room_revisions[meta.positions[id]];
        let candidate = reserve_batch_candidate(
            schedule.get_mut(id).unwrap(),
            &room,
            identity,
            snapshot_revision,
        );
        assert!(schedule[id].inflight && schedule[id].inflight_token == 0);

        // 模拟收集与派发之间用户关闭自动录制：代次推进、命令层清理并取消旧候选。
        let stats = MonitorStats::new_at(crate::db::now_ts() - 10);
        db.set_auto_record(id, false).unwrap();
        stats.forget_room(id);
        assert_ne!(room_check_generation(id), identity.generation);

        let prepared = prepare_batch_dispatch(
            "bilibili",
            vec![candidate],
            &mut schedule,
            &stats,
            now,
            retry_policy(secs(30), secs(120), true),
            now,
        );
        assert!(prepared.rooms.is_empty());
        assert!(prepared.tokens.is_empty());
        assert_eq!(stats.room_route("bilibili", id, identity.epoch), "unknown");
        assert!(
            stats
                .snapshot(crate::db::now_ts())
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "被取消的旧候选不得写入新令牌或统计样本"
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.inflight_token, 0);
        assert!(entry.paused);
        assert_eq!(entry.last_outcome, None, "旧状态不得在作废后继续保留");
        discard_stale_generations(&mut schedule, &stats);
        assert!(!schedule.contains_key(id));
    }

    #[test]
    fn batch_dispatch_revalidates_state_change_and_routes_to_short_recheck() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-batch-reval-state";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-batch-reval-state', 'bilibili', '8812', 'U8812',
                     'https://example.org/8812', '主播', '旧标题', 1, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        let room = cached_room(&cache, id).unwrap();
        let identity = CheckIdentity {
            epoch: room_epoch(id),
            generation: room_check_generation(id),
        };
        let mut entry = Schedule {
            grid_at: now,
            next_at: now,
            interval_secs: 30,
            epoch: identity.epoch,
            check_generation: identity.generation,
            last_outcome: Some("ok"),
            last_checked_at: Some(123),
            ..Default::default()
        };
        let candidate = reserve_batch_candidate(
            &mut entry,
            &room,
            identity,
            meta.room_revisions[meta.positions[id]],
        );
        // 收集后本地刷新房态（同代次）：旧快照不得派发，保留既有健康结果并转短补查。
        let info = snapshot_info("新标题", false, Some(9), "8812");
        db.update_room_info(id, &info).unwrap();
        assert_eq!(room_check_generation(id), identity.generation);
        let stats = MonitorStats::new_at(crate::db::now_ts() - 10);
        let mut schedule = HashMap::from([(id.to_string(), entry)]);
        let prepared = prepare_batch_dispatch(
            "bilibili",
            vec![candidate],
            &mut schedule,
            &stats,
            now,
            retry_policy(secs(30), secs(120), true),
            now,
        );
        assert!(prepared.rooms.is_empty());
        assert_eq!(stats.room_route("bilibili", id, identity.epoch), "unknown");
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.last_checked_at, Some(123));
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 1);
        assert!(entry.next_at <= now + secs(2));

        // 下一次 tick 先局部刷新缓存，再按真实调度决策走单房短补查（不是只改 next_at）。
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let refreshed = cached_room(&cache, id).unwrap();
        assert_eq!(refreshed.title, "新标题");
        assert!(!refreshed.is_live);
        let ready_at = schedule[id].next_at;
        assert_eq!(
            plan_batch_room(&schedule[id], false, false, false, ready_at),
            BatchRoomPlan::ShortRecheck
        );

        // 单房派发同样在读取缓存到派发之间复核：本地房态更新导致版本前进时，
        // 普通单房派发放弃本次、短补查记一次受限重试，均不能拿旧快照拿新令牌。
        let mut single = Schedule {
            grid_at: now,
            next_at: now,
            interval_secs: 30,
            epoch: room_epoch(id),
            check_generation: room_check_generation(id),
            last_outcome: Some("ok"),
            ..Default::default()
        };
        let single_identity = CheckIdentity {
            epoch: single.epoch,
            generation: single.check_generation,
        };
        let stale_revision = meta.room_revisions[meta.positions[id]];
        db.update_room_info(id, &snapshot_info("再次刷新", true, Some(11), "8812"))
            .unwrap();
        assert!(
            !validate_single_dispatch(
                id,
                &mut single,
                single_identity,
                stale_revision,
                false,
                retry_policy(secs(30), secs(120), true),
                now
            ),
            "普通单房旧缓存版本不得派发"
        );
        assert!(!single.superseded_recheck);
        let mut short = Schedule {
            superseded_recheck: true,
            superseded_recheck_attempts: 1,
            ..single
        };
        assert!(
            !validate_single_dispatch(
                id,
                &mut short,
                single_identity,
                stale_revision,
                true,
                retry_policy(secs(30), secs(120), true),
                now
            ),
            "短补查旧缓存版本不得派发"
        );
        assert!(short.superseded_recheck);
        assert_eq!(short.superseded_recheck_attempts, 2);
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let fresh_revision = meta.room_revisions[meta.positions[id]];
        assert!(validate_single_dispatch(
            id,
            &mut short,
            single_identity,
            fresh_revision,
            true,
            retry_policy(secs(30), secs(120), true),
            now + secs(1)
        ));
    }

    #[test]
    fn superseded_reply_short_recheck_uses_shared_dispatch_freshness_and_stats() {
        let unix = crate::db::now_ts();
        let id = "rm-superseded-short-dispatch";
        let now = Instant::now();
        let stats = MonitorStats::new_at(unix - 10);
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let token = stats.dispatch_tracked("bilibili", id, epoch, now, CheckRoute::Batch);
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now + secs(30),
                interval_secs: 30,
                inflight: true,
                inflight_token: token,
                epoch,
                check_generation: generation,
                last_outcome: Some("ok"),
                last_checked_at: Some(unix - 5),
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(
            &mut rx,
            &mut schedule,
            secs(30),
            secs(120),
            true,
            &stats,
            true,
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.last_checked_at, Some(unix - 5));
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 1);
        assert_eq!(stats.room_route("bilibili", id, epoch), "batch");
        assert!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "Superseded 不得采样或污染 24h 统计"
        );

        // 批量倒计时必须显示短补查时刻，而不是整平台下一拍。
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let mut batch_state = BatchState::new();
        batch_state.at = Some(now + secs(30));
        batches.insert("bilibili", batch_state);
        let short_at = entry.next_at;
        assert!(short_at <= now + secs(2));
        assert_eq!(
            plan_batch_room(
                entry,
                false,
                false,
                false,
                short_at - Duration::from_millis(1)
            ),
            BatchRoomPlan::Skip,
            "未到短补查时刻不得提前派发"
        );
        assert_eq!(
            plan_batch_room(entry, false, false, false, short_at),
            BatchRoomPlan::ShortRecheck
        );
        assert_eq!(
            effective_next_check_at(entry, Some("bilibili"), &batches),
            short_at,
            "健康批量房的倒计时必须反映短补查出口"
        );

        // 真正执行短补查派发：占位、令牌、路径与统计共用生产路径。
        let identity = CheckIdentity { epoch, generation };
        let short_token = reserve_single_dispatch(
            schedule.get_mut(id).unwrap(),
            &stats,
            "bilibili",
            id,
            identity,
            short_at,
            true,
        );
        assert!(schedule[id].inflight);
        assert_eq!(schedule[id].inflight_token, short_token);
        assert!(!schedule[id].superseded_recheck);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");

        // 过期旧批次令牌回包必须被拒收，不能释放新占位或计数。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            secs(30),
            secs(120),
            true,
            &stats,
            true,
        );
        assert!(schedule[id].inflight, "旧令牌不得提前释放新补查占位");
        assert!(stats
            .snapshot(unix)
            .platforms
            .get("bilibili")
            .is_none_or(|platform| platform.check_count_24h == 0));

        let before_finish = crate::db::now_ts();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: short_token,
            outcome: Outcome::Ok,
        });
        drain(
            &mut rx,
            &mut schedule,
            secs(30),
            secs(120),
            true,
            &stats,
            true,
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert!(entry.last_checked_at.is_some_and(|at| at >= before_finish));
        assert_eq!(entry.last_outcome, Some("ok"));
        assert!(!entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 0);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        let platform = stats.snapshot(unix).platforms.remove("bilibili").unwrap();
        assert_eq!(platform.check_count_24h, 1);
        assert_eq!(platform.check_ok_24h, 1);
        assert_eq!(platform.check_alerts_24h, 0);
        assert_eq!(platform.check_unknown_24h, 0);
        let next_after = effective_next_check_at(entry, Some("bilibili"), &batches);
        assert!(next_after > short_at);
    }

    #[test]
    fn superseded_short_recheck_respects_cooldown_pause_backoff_and_retry_limit() {
        let now = Instant::now();
        let mut entry = Schedule {
            grid_at: now,
            next_at: now + secs(1),
            interval_secs: 30,
            last_outcome: Some("ok"),
            superseded_recheck: true,
            superseded_recheck_attempts: 1,
            ..Default::default()
        };
        let due_now = now + secs(1);
        assert_eq!(
            plan_batch_room(&entry, false, false, false, due_now),
            BatchRoomPlan::ShortRecheck
        );
        assert_eq!(
            plan_batch_room(&entry, false, false, true, due_now),
            BatchRoomPlan::Skip,
            "平台限流冷却期间不得借短补查重入"
        );
        assert_eq!(
            plan_batch_room(&entry, false, true, false, due_now),
            BatchRoomPlan::Skip,
            "平台批量在途时不得并发短补查"
        );
        entry.network_pause = Some((Purpose::Follow, 1));
        assert_eq!(
            plan_batch_room(&entry, false, false, false, due_now),
            BatchRoomPlan::Skip,
            "网络暂停未恢复不得短补查"
        );
        entry.network_pause = None;
        entry.backoff = true;
        assert_eq!(
            plan_batch_room(&entry, false, false, false, due_now),
            BatchRoomPlan::Skip
        );
        entry.backoff = false;
        entry.last_outcome = Some("failed");
        assert_eq!(
            plan_batch_room(&entry, false, false, false, due_now),
            BatchRoomPlan::Skip
        );
        entry.last_outcome = Some("ok");
        assert_eq!(
            plan_batch_room(&entry, true, false, false, due_now),
            BatchRoomPlan::Batch,
            "正常平台拍点仍整批派发，不改成单房 next_at 门控"
        );
        let mut healthy = entry;
        healthy.superseded_recheck = false;
        assert_eq!(
            plan_batch_room(&healthy, false, false, false, due_now),
            BatchRoomPlan::Skip,
            "健康批量房不会绕过平台拍点自动改单房"
        );

        // 平台拍点与冷却的共享判定：冷却中拒绝重入，过期后允许下一拍恢复。
        assert_eq!(
            platform_batch_due(now + secs(29), now + secs(30), None),
            (false, false, false)
        );
        assert_eq!(
            platform_batch_due(now + secs(30), now + secs(30), None),
            (true, false, false)
        );
        let cooldown_at = now + secs(120);
        assert_eq!(
            platform_batch_due(now + secs(30), now + secs(30), Some(cooldown_at)),
            (false, true, false),
            "限流冷却期内平台拍点不得重入"
        );
        assert_eq!(
            platform_batch_due(cooldown_at, now + secs(30), Some(cooldown_at)),
            (true, false, true),
            "冷却过期后清除冷却并按拍点恢复"
        );
        assert_eq!(
            platform_batch_due(now + secs(130), now + secs(200), Some(cooldown_at)),
            (false, false, true),
            "拍点未到但冷却已过期时只清除冷却，不提前重打"
        );

        // 冷却作为倒计时下限，短补查不能提前于冷却。
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let mut state = BatchState::new();
        state.at = Some(now + secs(30));
        *state.not_before.lock().unwrap() = Some(now + secs(120));
        batches.insert("bilibili", state);
        assert_eq!(
            effective_next_check_at(&entry, Some("bilibili"), &batches),
            now + secs(120)
        );

        // 连续 Superseded 最多安排 MAX_SUPERSEDED_RECHECKS 次短补查，之后回正常拍点。
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let id = "rm-superseded-retry-limit";
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: now,
                next_at: now + secs(30),
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("ok"),
                last_checked_at: Some(unix - 5),
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        for attempt in 1..=3u8 {
            let token = if attempt == 1 {
                let token = stats.dispatch_tracked("bilibili", id, epoch, now, CheckRoute::Batch);
                let entry = schedule.get_mut(id).unwrap();
                entry.inflight = true;
                entry.inflight_token = token;
                token
            } else {
                reserve_single_dispatch(
                    schedule.get_mut(id).unwrap(),
                    &stats,
                    "bilibili",
                    id,
                    CheckIdentity { epoch, generation },
                    now + Duration::from_secs(attempt as u64),
                    true,
                )
            };
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token,
                outcome: Outcome::Superseded,
            });
            drain(
                &mut rx,
                &mut schedule,
                secs(30),
                secs(120),
                true,
                &stats,
                true,
            );
            let entry = &schedule[id];
            assert_eq!(entry.superseded_recheck_attempts, attempt.min(2));
            assert_eq!(
                entry.superseded_recheck,
                attempt < 3,
                "第 {attempt} 次 Superseded 后是否还允许短补查"
            );
            assert_eq!(entry.last_outcome, Some("ok"));
        }
        assert!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "连续 Superseded 始终不采样"
        );
        assert_eq!(
            plan_batch_room(&schedule[id], false, false, false, now + secs(10)),
            BatchRoomPlan::Skip,
            "达到上限后停止短补查，等待正常平台拍点"
        );
    }

    #[test]
    fn non_batch_tick_dispatch_inherits_short_recheck_budget_across_version_change_and_retries() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-nonbatch-short-budget";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-nonbatch-short-budget', 'bilibili', '9101', NULL,
                     'https://example.org/9101', '主播', '旧标题', 1, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let start = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, start));
        let room = cached_room(&cache, id).unwrap();
        assert_eq!(
            batchable_platform(&room, true, true, true, false),
            None,
            "缺 UID 的 B 站房必须走非批量单房入口"
        );
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let identity = CheckIdentity { epoch, generation };
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: start,
                next_at: start,
                interval_secs: 30,
                epoch,
                check_generation: generation,
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let revision = meta.room_revisions[meta.positions[id]];

        // 正常单房拍点：从条目推导 short=false，按 single 路径占位。
        let normal_token = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            start,
        )
        .expect("普通单房拍点应派发");
        assert!(schedule[id].inflight);
        assert!(!schedule[id].superseded_recheck);
        assert_eq!(schedule[id].superseded_recheck_attempts, 0);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        // 并发限制：在途期间重复拍不得签发第二个令牌或改写占位。
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                start,
            ),
            None
        );
        assert_eq!(schedule[id].inflight_token, normal_token);

        // 首检被本地更新取代：健康首检安排第 1 次短补查并保留无结果状态。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: normal_token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 1);
        assert_eq!(entry.last_outcome, None);
        assert_eq!(entry.last_checked_at, None);

        // 短补查到期前不得提前派发。
        let short_due = schedule[id].next_at;
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                short_due - Duration::from_millis(1),
            ),
            None
        );
        assert!(schedule[id].superseded_recheck);

        // 派发前缓存版本已前进：仍按条目继承短补查身份计入预算，不能退回普通拍点清零。
        db.update_room_info(id, &snapshot_info("本地新标题", true, Some(7), "9101"))
            .unwrap();
        assert_ne!(room_snapshot_room_revision(id), revision);
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                short_due,
            ),
            None,
            "旧缓存版本不得派发"
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.superseded_recheck_attempts, 2);
        assert!(entry.superseded_recheck);
        assert!(entry.next_at <= short_due + secs(1));
        assert!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "Superseded 与派发前作废不得采样"
        );

        // 缓存刷新后第 2 次短补查正式派发：占位沿用 short 身份，连续次数保持 2。
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            start + secs(1)
        ));
        let fresh_room = cached_room(&cache, id).unwrap();
        let fresh_revision = meta.room_revisions[meta.positions[id]];
        assert_ne!(fresh_revision, revision);
        let short_due = schedule[id].next_at;
        let short_token = dispatch_due_single_room(
            &fresh_room,
            schedule.get_mut(id).unwrap(),
            identity,
            fresh_revision,
            &stats,
            retry_policy(base, cap, true),
            short_due,
        )
        .expect("第二次短补查应派发");
        assert_ne!(short_token, normal_token);
        assert!(schedule[id].inflight);
        assert!(!schedule[id].superseded_recheck);
        assert_eq!(schedule[id].superseded_recheck_attempts, 2);

        // 过期令牌回包不得释放新占位或采样。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: normal_token,
            outcome: Outcome::Ok,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        assert!(schedule[id].inflight);
        assert_eq!(schedule[id].inflight_token, short_token);
        assert_eq!(schedule[id].superseded_recheck_attempts, 2);

        // 第 2 次短补查仍被取代：达到上限，回落正常网格且不采样。
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: short_token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.superseded_recheck_attempts, 2);
        assert!(!entry.superseded_recheck);
        assert_eq!(entry.last_outcome, None);
        assert!(
            entry.next_at > Instant::now() + secs(10),
            "达到上限后回正常周期，而不是继续每秒短补查"
        );
        assert!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "连续 Superseded 始终不采样"
        );

        // 到达正常网格前不得派发；下一普通拍重新获得短补查预算并成功恢复。
        let normal_due = schedule[id].next_at;
        assert_eq!(
            dispatch_due_single_room(
                &fresh_room,
                schedule.get_mut(id).unwrap(),
                identity,
                fresh_revision,
                &stats,
                retry_policy(base, cap, true),
                normal_due - Duration::from_millis(1),
            ),
            None
        );
        let recover_token = dispatch_due_single_room(
            &fresh_room,
            schedule.get_mut(id).unwrap(),
            identity,
            fresh_revision,
            &stats,
            retry_policy(base, cap, true),
            normal_due,
        )
        .expect("正常网格到期应恢复单房派发");
        assert_eq!(schedule[id].superseded_recheck_attempts, 0);
        assert!(!schedule[id].superseded_recheck);
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: recover_token,
            outcome: Outcome::Ok,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.superseded_recheck_attempts, 0);
        assert!(!entry.superseded_recheck);
        assert_eq!(entry.last_outcome, Some("ok"));
        let platform = stats
            .snapshot(crate::db::now_ts())
            .platforms
            .remove("bilibili")
            .expect("恢复成功应采样");
        assert_eq!(platform.check_count_24h, 1);
        assert_eq!(platform.check_ok_24h, 1);

        // 连续三次 Superseded 回包：仅两次短补查，第三次回落正常网格。
        {
            let entry = schedule.get_mut(id).unwrap();
            entry.grid_at = Instant::now();
            entry.next_at = Instant::now() - secs(1);
            entry.last_outcome = Some("ok");
            entry.last_checked_at = Some(unix);
            entry.superseded_recheck = false;
            entry.superseded_recheck_attempts = 0;
        }
        for round in 1..=3u8 {
            let due = Instant::now();
            let token = dispatch_due_single_room(
                &fresh_room,
                schedule.get_mut(id).unwrap(),
                identity,
                fresh_revision,
                &stats,
                retry_policy(base, cap, true),
                due,
            )
            .unwrap_or_else(|| panic!("第 {round} 轮单房派发失败"));
            if round == 1 {
                assert_eq!(
                    schedule[id].superseded_recheck_attempts, 0,
                    "普通拍点重新获得预算"
                );
            } else {
                assert_eq!(schedule[id].superseded_recheck_attempts, round - 1);
                assert!(!schedule[id].superseded_recheck);
            }
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token,
                outcome: Outcome::Superseded,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let entry = &schedule[id];
            assert_eq!(entry.superseded_recheck_attempts, round.min(2));
            assert_eq!(
                entry.superseded_recheck,
                round < 3,
                "第 {round} 次连续 Superseded 后是否允许短补查"
            );
            assert_eq!(entry.last_outcome, Some("ok"));
            assert!(!entry.inflight);
            if round < 3 {
                schedule.get_mut(id).unwrap().next_at = Instant::now() - secs(1);
            }
        }
        assert!(schedule[id].next_at > Instant::now() + secs(10));
        assert_eq!(
            dispatch_due_single_room(
                &fresh_room,
                schedule.get_mut(id).unwrap(),
                identity,
                fresh_revision,
                &stats,
                retry_policy(base, cap, true),
                Instant::now(),
            ),
            None,
            "达到上限后必须等待正常拍点"
        );
        assert_eq!(
            stats
                .snapshot(crate::db::now_ts())
                .platforms
                .get("bilibili")
                .map(|platform| platform.check_count_24h),
            Some(1),
            "三次连续 Superseded 不额外采样"
        );
    }

    #[test]
    fn snapshot_promotion_and_degrade_do_not_override_newer_room_state() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, internal_room_id, canonical_url,
                               host_name, title, is_live, auto_record, monitor_paused, batch_follow,
                               created_at, updated_at) VALUES
             ('rm-promo-newer', 'douyin', 'W-NEWER', NULL, NULL,
              'https://live.douyin.com/W-NEWER', '主播', '旧标题', 0, 1, 0, 0, 100, 100),
             ('rm-degrade-newer', 'douyu', '9101', NULL, NULL,
              'https://www.douyu.com/9101', '主播', '旧标题', 0, 1, 0, 1, 100, 100);",
        )
        .unwrap();
        let live = live_follow_for("U1", "W-NEWER", "ROOM-NEWER");
        let info =
            crate::platform::douyin_follow::live_follow_to_room_info(&live, None, None, None);
        let original = db.get_room("rm-promo-newer").unwrap().unwrap();
        let epoch = room_epoch("rm-promo-newer");
        db.update_room_info(
            "rm-promo-newer",
            &snapshot_info("本地新标题", true, Some(88), "W-NEWER"),
        )
        .unwrap();
        let snapshot = FollowSnapshot {
            account: 0,
            fetched_at: Instant::now(),
            data: FollowSnapshotData::Douyin {
                by_web_rid: HashMap::from([("W-NEWER".into(), live.clone())]),
                by_uid: HashMap::from([("U1".into(), live.clone())]),
                by_internal: HashMap::from([("ROOM-NEWER".into(), live.clone())]),
            },
        };
        let matched =
            try_match_follow_snapshot(&db, &original, &Some(snapshot), 30, Instant::now());
        assert!(matched.is_some(), "快照内容命中但旧房态不得写库晋升");
        let after = db.get_room("rm-promo-newer").unwrap().unwrap();
        assert!(!after.batch_follow, "较新房态存在时不得借旧快照改关注字段");
        assert_eq!(after.platform_uid, None);
        assert_eq!(after.internal_room_id, None);
        assert!(snapshot_promotion_room(&db, &original, epoch, &info).is_none());
        assert_eq!(
            room_snapshot_state(&db, &original, Some(epoch), epoch),
            SnapshotState::Superseded
        );

        let degrade_original = db.get_room("rm-degrade-newer").unwrap().unwrap();
        let degrade_epoch = room_epoch("rm-degrade-newer");
        db.update_room_info(
            "rm-degrade-newer",
            &snapshot_info("本地新标题", true, Some(77), "9101"),
        )
        .unwrap();
        db.clear_batch_follow("rm-degrade-newer").unwrap();
        assert!(
            degraded_room_snapshot(&db, &degrade_original, degrade_epoch).is_none(),
            "降级不得借旧关注快照覆盖较新房态"
        );
    }

    #[test]
    fn manual_room_writes_do_not_fabricate_scheduler_success_or_freshness() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-manual-refresh-no-forge";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, is_live,
                               auto_record, monitor_paused, last_checked_at, created_at, updated_at)
             VALUES ('rm-manual-refresh-no-forge', 'bilibili', '8841',
                     'https://example.org/8841', '主播', '旧标题', 1, 1, 0, 100, 100, 100)",
        )
        .unwrap();
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: now + secs(30),
                next_at: now + secs(30),
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("failed"),
                last_checked_at: Some(100),
                ..Default::default()
            },
        )]);
        let statuses: MonitorStatusMap = Arc::new(Mutex::new(HashMap::new()));
        let batches: HashMap<&'static str, BatchState> = HashMap::new();
        snapshot_statuses(&schedule, &statuses, &batches, &cache);
        let before = statuses.lock().unwrap().get(id).cloned().unwrap();
        assert_eq!(before.last_outcome.as_deref(), Some("failed"));
        assert_eq!(before.last_checked_at, Some(100));

        // 手动刷新成功写库：房间行变新、缓存局部刷新，但调度器仍保留原失败状态与时间。
        db.update_room_info(id, &snapshot_info("手动新标题", true, Some(33), "8841"))
            .unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let refreshed_room = cached_room(&cache, id).unwrap();
        assert_eq!(refreshed_room.title, "手动新标题");
        assert_ne!(refreshed_room.last_checked_at, Some(100));
        let entry = &schedule[id];
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(100));
        assert_eq!(entry.next_at, now + secs(30));
        snapshot_statuses(&schedule, &statuses, &batches, &cache);
        let after = statuses.lock().unwrap().get(id).cloned().unwrap();
        assert_eq!(after.last_outcome.as_deref(), Some("failed"));
        assert_eq!(after.last_checked_at, Some(100));
        assert!((28..=30).contains(&before.next_check_in_secs));
        assert!((28..=30).contains(&after.next_check_in_secs));
        assert!(
            stats
                .snapshot(unix)
                .platforms
                .get("bilibili")
                .is_none_or(|platform| platform.check_count_24h == 0),
            "手动刷新不得产生调度检查样本"
        );

        // 手动刷新失败只更新尝试时间，不改变调度成功时间/新鲜度/状态。
        db.touch_room_at(id, unix + 5).unwrap();
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        assert_eq!(schedule[id].last_outcome, Some("failed"));
        assert_eq!(schedule[id].last_checked_at, Some(100));
        assert_eq!(stats.room_route("bilibili", id, epoch), "unknown");
    }

    #[tokio::test]
    async fn stale_room_error_hint_cannot_override_successful_refresh() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        let id = "rm-error-refresh-serial";
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, platform_uid, canonical_url, host_name, title,
                               is_live, auto_record, monitor_paused, batch_follow, created_at, updated_at)
             VALUES ('rm-error-refresh-serial', 'bilibili', '8821', 'U8821',
                     'https://example.org/8821', '主播', '旧标题', 0, 1, 0, 0, 100, 100)",
        )
        .unwrap();
        let recorder = Recorder::new(db.clone(), std::env::temp_dir(), None);
        let old_room = db.get_room(id).unwrap().unwrap();
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);

        // 旧快照的失败先写入提示；随后同房成功刷新（同一提交锁内落库并清错误）。
        let error = record_room_error_locked(
            &db,
            &recorder,
            &old_room,
            PlatformError::RoomNotFound("8821".into()),
            Some(epoch),
            generation,
        );
        assert_eq!(error.outcome, Outcome::Failed);
        assert!(error.hint.is_some_and(|(_, changed)| changed));
        assert!(recorder.last_error(id).is_some());
        {
            let _commit = recorder.room_commit(id).await;
            db.update_room_info(id, &snapshot_info("新标题", true, Some(5), "8821"))
                .unwrap();
            assert!(recorder.clear_detect_error(id));
        }
        assert_eq!(recorder.last_error(id), None);

        // 成功刷新后才回来的旧失败回包：快照已被判 Superseded，不得再把旧提示写回。
        let stale = record_room_error_locked(
            &db,
            &recorder,
            &old_room,
            PlatformError::RoomNotFound("8821".into()),
            Some(epoch),
            generation,
        );
        assert_eq!(stale.outcome, Outcome::Superseded);
        assert!(stale.hint.is_none());
        assert_eq!(recorder.last_error(id), None);

        // 对当前新快照的新失败仍能正常写入，并再次被后续成功刷新清掉。
        let current = db.get_room(id).unwrap().unwrap();
        let fresh_error = record_room_error_locked(
            &db,
            &recorder,
            &current,
            PlatformError::RoomNotFound("8821".into()),
            Some(epoch),
            generation,
        );
        assert_eq!(fresh_error.outcome, Outcome::Failed);
        assert!(recorder.last_error(id).is_some());
        {
            let _commit = recorder.room_commit(id).await;
            db.update_room_info(id, &snapshot_info("又刷新", false, Some(8), "8821"))
                .unwrap();
            assert!(recorder.clear_detect_error(id));
        }
        assert_eq!(recorder.last_error(id), None);
    }

    #[test]
    fn failed_single_room_superseded_when_due_reschedules_without_tight_retry_and_recovers() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-f02-failed-due";
        insert_monitor_test_room(&db, id, "bilibili", None);
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        let room = cached_room(&cache, id).unwrap();
        assert_eq!(
            batchable_platform(&room, true, true, true, false),
            None,
            "缺 UID 的 B 站房走单房入口"
        );
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let identity = CheckIdentity { epoch, generation };
        let revision = meta.room_revisions[meta.positions[id]];
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let due = now - Duration::from_millis(20);
        let last_checked = unix - 300;
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: due,
                next_at: due,
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("failed"),
                last_checked_at: Some(last_checked),
                backoff: true,
                error_count: 1,
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();

        // 已到期的失败房先正常派发一次，在途被本地更新取代。
        let token = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            now,
        )
        .expect("失败房退避到期应可派发");
        assert!(schedule[id].inflight);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        let before = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after = Instant::now();
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.error_count, 1, "Superseded 不增加错误计数");
        assert_eq!(entry.throttle_streak, 0);
        assert!(entry.backoff);
        assert!(!entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 0);
        let wait = backoff_wait(base, 1, cap, true);
        assert_eq!(wait, secs(60));
        assert_superseded_retry_window(entry, id, before, after, wait);
        assert!(
            entry.next_at > after + secs(10),
            "已到期失败房被取代后不能沿用过期 next_at 每秒重派"
        );
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        assert!(
            !stats.snapshot(unix).platforms.contains_key("bilibili"),
            "Superseded 不采样、不伪造结果或耗时"
        );
        // 同一拍与下一拍未到期都不得再次派发。
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                after,
            ),
            None
        );
        let next_due = schedule[id].next_at;
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                next_due - Duration::from_millis(1),
            ),
            None
        );

        // 再次到期并再次被取代：沿用既有退避步长，计数不增长、等待不无限延长。
        // 用把 next_at 拨到当前时刻之前模拟时间流逝，drain 始终使用真实单调时钟。
        let second_due = Instant::now();
        {
            let entry = schedule.get_mut(id).unwrap();
            entry.next_at = second_due - Duration::from_millis(1);
            entry.grid_at = entry.next_at;
        }
        let second = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            Instant::now(),
        )
        .expect("退避到期应重新派发");
        let before_second = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: second,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after_second = Instant::now();
        let entry = &schedule[id];
        assert_eq!(entry.error_count, 1);
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.last_outcome, Some("failed"));
        assert!(entry.backoff);
        assert_superseded_retry_window(entry, id, before_second, after_second, wait);
        assert!(entry.next_at > after_second + secs(10));
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));

        // 下一次到期换成真实成功结果：正常恢复并采样一次。
        let third_due = Instant::now();
        {
            let entry = schedule.get_mut(id).unwrap();
            entry.next_at = third_due - Duration::from_millis(1);
            entry.grid_at = entry.next_at;
        }
        let third = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            Instant::now(),
        )
        .expect("恢复检查应派发");
        let before_ok = crate::db::now_ts();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: third,
            outcome: Outcome::Ok,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.error_count, 0);
        assert_eq!(entry.throttle_streak, 0);
        assert!(!entry.backoff);
        assert!(!entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 0);
        assert!(entry.last_checked_at.is_some_and(|at| at >= before_ok));
        let platform = stats
            .snapshot(crate::db::now_ts())
            .platforms
            .remove("bilibili")
            .unwrap();
        assert_eq!(platform.check_count_24h, 1);
        assert_eq!(platform.check_ok_24h, 1);
        assert_eq!(platform.check_alerts_24h, 0);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
    }

    #[test]
    fn throttled_retry_and_expired_network_pause_reschedule_with_existing_constraints() {
        let base = secs(30);
        let cap = secs(120);
        let unix = crate::db::now_ts();

        // 限流：按既有 throttle_streak 退避（受 cap 限制）重排，计数不增长。
        {
            let db = Db::open(std::path::Path::new(":memory:")).unwrap();
            let id = "rm-f02-throttled-due";
            insert_monitor_test_room(&db, id, "bilibili", None);
            let now = Instant::now();
            let (_cache, _meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
            let stats = MonitorStats::new_at(unix - 10);
            let due = now - Duration::from_millis(20);
            let last_checked = unix - 180;
            let mut schedule = HashMap::from([(
                id.to_string(),
                Schedule {
                    grid_at: due,
                    next_at: due,
                    interval_secs: 30,
                    epoch: identity.epoch,
                    check_generation: identity.generation,
                    last_outcome: Some("throttled"),
                    last_checked_at: Some(last_checked),
                    backoff: true,
                    throttle_streak: 2,
                    error_count: 2,
                    ..Default::default()
                },
            )]);
            let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
            let token = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                now,
            )
            .expect("限流退避到期应派发");
            let before = Instant::now();
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token,
                outcome: Outcome::Superseded,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let after = Instant::now();
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("throttled"));
            assert_eq!(entry.last_checked_at, Some(last_checked));
            assert_eq!(entry.throttle_streak, 2);
            assert_eq!(entry.error_count, 2);
            assert!(entry.backoff);
            let wait = backoff_wait(base, 2, cap, true);
            assert_eq!(wait, secs(120), "限流退避受 cap 约束");
            assert_superseded_retry_window(entry, id, before, after, wait);
            assert!(entry.next_at > after + secs(60));
            assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
            assert_eq!(stats.room_route("bilibili", id, identity.epoch), "single");
            assert!(dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                after,
            )
            .is_none());
        }

        // retry：broker 冷却已到期后再被取代，按当前有效间隔重排且不计失败。
        {
            let db = Db::open(std::path::Path::new(":memory:")).unwrap();
            let id = "rm-f02-retry-due";
            insert_monitor_test_room(&db, id, "bilibili", None);
            let now = Instant::now();
            let (_cache, _meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
            let stats = MonitorStats::new_at(unix - 10);
            let due = now - Duration::from_millis(20);
            let last_checked = unix - 240;
            let mut schedule = HashMap::from([(
                id.to_string(),
                Schedule {
                    grid_at: due,
                    next_at: due,
                    interval_secs: 30,
                    epoch: identity.epoch,
                    check_generation: identity.generation,
                    last_outcome: Some("retry"),
                    last_checked_at: Some(last_checked),
                    backoff: true,
                    ..Default::default()
                },
            )]);
            let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
            let token = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                now,
            )
            .expect("retry 到期应派发");
            let before = Instant::now();
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token,
                outcome: Outcome::Superseded,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let after = Instant::now();
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("retry"));
            assert_eq!(entry.last_checked_at, Some(last_checked));
            assert_eq!(entry.error_count, 0);
            assert_eq!(entry.throttle_streak, 0);
            assert!(entry.backoff);
            assert_superseded_retry_window(entry, id, before, after, base);
            assert!(entry.next_at > after + secs(10));
            assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));

            let next_due = schedule[id].next_at;
            let recovered = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                next_due,
            )
            .expect("retry 重排后再次到期应派发");
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token: recovered,
                outcome: Outcome::Ok,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("ok"));
            assert!(!entry.backoff);
            assert_eq!(entry.error_count, 0);
            let platform = stats
                .snapshot(crate::db::now_ts())
                .platforms
                .remove("bilibili")
                .unwrap();
            assert_eq!(platform.check_count_24h, 1);
            assert_eq!(platform.check_ok_24h, 1);
        }

        // 已到期的网络暂停：仍保留 network_pause 与 paused 结果，不冒充健康或成功，
        // 按有效间隔向后重排；代理恢复后才回到正常/首检短补查路径。
        {
            let db = Db::open(std::path::Path::new(":memory:")).unwrap();
            let id = "rm-f02-paused-expired";
            insert_monitor_test_room(&db, id, "bilibili", None);
            let now = Instant::now();
            let (_cache, _meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
            let stats = MonitorStats::new_at(unix - 10);
            let due = now - Duration::from_millis(20);
            let last_checked = unix - 360;
            let mut schedule = HashMap::from([(
                id.to_string(),
                Schedule {
                    grid_at: due,
                    next_at: due,
                    interval_secs: 30,
                    epoch: identity.epoch,
                    check_generation: identity.generation,
                    last_outcome: Some("paused"),
                    last_checked_at: Some(last_checked),
                    backoff: true,
                    network_pause: Some((Purpose::Room, 7)),
                    ..Default::default()
                },
            )]);
            let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
            let token = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                now,
            )
            .expect("暂停截止到期后应可派发复核");
            let before = Instant::now();
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token,
                outcome: Outcome::Superseded,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let after = Instant::now();
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("paused"));
            assert_eq!(entry.last_checked_at, Some(last_checked));
            assert_eq!(entry.error_count, 0);
            assert_eq!(entry.network_pause, Some((Purpose::Room, 7)));
            assert!(entry.backoff);
            assert_superseded_retry_window(entry, id, before, after, base);
            assert!(entry.next_at > after + secs(10));
            assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
            let paused_next = entry.next_at;

            // 代理用途恢复：清除暂停，错峰提前复核；之后被取代按首检短补查（最多两次）。
            let recovery_now = Instant::now();
            resume_network_room(
                schedule.get_mut(id).unwrap(),
                id,
                30,
                recovery_now,
                |purpose| {
                    assert_eq!(purpose, Purpose::Room);
                    8
                },
            );
            let entry = &schedule[id];
            assert!(entry.network_pause.is_none());
            assert!(!entry.backoff);
            assert_eq!(entry.last_outcome, Some("paused"));
            assert!(entry.next_at <= paused_next);
            let recovered_due = entry.next_at;
            let recovered_token = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                recovered_due,
            )
            .expect("网络恢复后应可派发");
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token: recovered_token,
                outcome: Outcome::Superseded,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let after_recovered = Instant::now();
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("paused"));
            assert_eq!(entry.last_checked_at, Some(last_checked));
            assert!(entry.superseded_recheck);
            assert_eq!(entry.superseded_recheck_attempts, 1);
            assert!(entry.next_at > after_recovered);
            assert!(entry.next_at <= after_recovered + secs(2));
            assert!(entry.network_pause.is_none());
            assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
            assert_eq!(
                dispatch_due_single_room(
                    &room,
                    schedule.get_mut(id).unwrap(),
                    identity,
                    revision,
                    &stats,
                    retry_policy(base, cap, true),
                    after_recovered,
                ),
                None,
                "恢复后短补查未到期不得同拍重派"
            );

            let short_due = schedule[id].next_at;
            let short_token = dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                short_due,
            )
            .expect("恢复后的第一次短补查应派发");
            let _ = tx.send(CheckReply {
                id: id.to_string(),
                token: short_token,
                outcome: Outcome::Ok,
            });
            drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
            let entry = &schedule[id];
            assert_eq!(entry.last_outcome, Some("ok"));
            assert_eq!(entry.superseded_recheck_attempts, 0);
            assert!(!entry.superseded_recheck);
            let platform = stats
                .snapshot(crate::db::now_ts())
                .platforms
                .remove("bilibili")
                .unwrap();
            assert_eq!(platform.check_count_24h, 1);
            assert_eq!(platform.check_ok_24h, 1);
        }
    }

    #[test]
    fn unexpired_backoff_pause_and_disabled_backoff_superseded_do_not_shrink_or_inflate() {
        let base = secs(30);
        let cap = secs(120);
        let now = Instant::now();

        // 未到期的失败退避：Superseded 不得缩短原 next_at，也不改计数/时间。
        let mut failed = Schedule {
            grid_at: now + secs(20),
            next_at: now + secs(20),
            interval_secs: 30,
            last_outcome: Some("failed"),
            last_checked_at: Some(321),
            backoff: true,
            error_count: 2,
            ..Default::default()
        };
        let future = failed.next_at;
        apply(
            "rm-f02-unexpired-failed",
            &mut failed,
            Outcome::Superseded,
            base,
            cap,
            true,
        );
        assert_eq!(failed.next_at, future);
        assert_eq!(failed.grid_at, future);
        assert_eq!(failed.error_count, 2);
        assert_eq!(failed.last_checked_at, Some(321));
        assert_eq!(failed.last_outcome, Some("failed"));
        assert!(failed.backoff);
        assert!(!failed.superseded_recheck);

        // 未到期的网络暂停（含尚未恢复标记）：不缩短、不清状态。
        let mut paused = Schedule {
            grid_at: now + secs(35),
            next_at: now + secs(35),
            interval_secs: 30,
            last_outcome: Some("paused"),
            last_checked_at: Some(654),
            backoff: true,
            network_pause: Some((Purpose::Room, 3)),
            ..Default::default()
        };
        let pause_until = paused.next_at;
        apply(
            "rm-f02-unexpired-paused",
            &mut paused,
            Outcome::Superseded,
            base,
            cap,
            true,
        );
        assert_eq!(paused.next_at, pause_until);
        assert_eq!(paused.network_pause, Some((Purpose::Room, 3)));
        assert_eq!(paused.last_outcome, Some("paused"));
        assert_eq!(paused.last_checked_at, Some(654));
        assert!(paused.backoff);
        assert!(!paused.superseded_recheck);

        // 已到期但设置关闭退避：按当前有效间隔重排，不累加失败计数。
        let due = now - secs(1);
        let mut no_backoff = Schedule {
            grid_at: due,
            next_at: due,
            interval_secs: 30,
            last_outcome: Some("failed"),
            last_checked_at: Some(987),
            error_count: 3,
            ..Default::default()
        };
        let before = Instant::now();
        apply(
            "rm-f02-no-backoff",
            &mut no_backoff,
            Outcome::Superseded,
            base,
            cap,
            false,
        );
        let after = Instant::now();
        assert_eq!(no_backoff.last_outcome, Some("failed"));
        assert_eq!(no_backoff.last_checked_at, Some(987));
        assert_eq!(no_backoff.error_count, 3);
        assert!(!no_backoff.backoff);
        assert_superseded_retry_window(&no_backoff, "rm-f02-no-backoff", before, after, base);

        // 有效间隔变更后的已到期失败房按新间隔/既有步长重排。
        let mut changed_base = Schedule {
            grid_at: due,
            next_at: due,
            interval_secs: 30,
            last_outcome: Some("failed"),
            last_checked_at: Some(111),
            backoff: true,
            error_count: 1,
            ..Default::default()
        };
        let new_base = secs(10);
        let before_changed = Instant::now();
        apply(
            "rm-f02-changed-base",
            &mut changed_base,
            Outcome::Superseded,
            new_base,
            cap,
            true,
        );
        let after_changed = Instant::now();
        assert_eq!(changed_base.error_count, 1);
        assert_eq!(changed_base.last_checked_at, Some(111));
        assert_superseded_retry_window(
            &changed_base,
            "rm-f02-changed-base",
            before_changed,
            after_changed,
            backoff_wait(new_base, 1, cap, true),
        );
    }

    #[test]
    fn batch_failed_due_superseded_shares_reschedule_for_predispatch_and_inflight() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-f02-batch-failed";
        insert_monitor_test_room(&db, id, "bilibili", Some("U-F02"));
        let now = Instant::now();
        let mut cache: Option<RoomsCache> = None;
        let mut meta = RoomsCacheMeta::default();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        let room = cached_room(&cache, id).unwrap();
        assert_eq!(
            batchable_platform(&room, true, true, true, false),
            Some("bilibili")
        );
        let epoch = room_epoch(id);
        let generation = room_check_generation(id);
        let identity = CheckIdentity { epoch, generation };
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let wait = backoff_wait(base, 1, cap, true);
        let span = wait.mul_f64(BACKOFF_JITTER_PCT as f64 / 100.0);
        let due = now - Duration::from_millis(20);
        let last_checked = unix - 300;

        // 批量收集后、派发前同代次本地更新：失败房也不得沿用过期 next_at 或写路径/采样。
        let mut entry = Schedule {
            grid_at: due,
            next_at: due,
            interval_secs: 30,
            epoch,
            check_generation: generation,
            last_outcome: Some("failed"),
            last_checked_at: Some(last_checked),
            backoff: true,
            error_count: 1,
            ..Default::default()
        };
        let revision = meta.room_revisions[meta.positions[id]];
        let candidate = reserve_batch_candidate(&mut entry, &room, identity, revision);
        db.update_room_info(id, &snapshot_info("本地新标题", false, Some(5), id))
            .unwrap();
        assert_eq!(room_check_generation(id), generation);
        assert_ne!(room_snapshot_room_revision(id), revision);
        let mut schedule = HashMap::from([(id.to_string(), entry)]);
        let eval_now = Instant::now();
        let prepared = prepare_batch_dispatch(
            "bilibili",
            vec![candidate],
            &mut schedule,
            &stats,
            eval_now,
            retry_policy(base, cap, true),
            eval_now,
        );
        assert!(prepared.rooms.is_empty());
        assert!(prepared.tokens.is_empty());
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.inflight_token, 0);
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.error_count, 1);
        assert!(entry.backoff);
        assert!(!entry.superseded_recheck);
        assert_eq!(
            entry.next_at,
            add_jitter(eval_now + wait, id, span),
            "预派发失效按既有退避窗口重排"
        );
        assert_eq!(entry.grid_at, entry.next_at);
        assert_eq!(stats.room_route("bilibili", id, epoch), "unknown");
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
        assert_eq!(
            plan_batch_room(entry, true, false, false, eval_now),
            BatchRoomPlan::Skip,
            "批量拍点不能绕过未到期的房级退避"
        );
        let mut batches: HashMap<&'static str, BatchState> = HashMap::new();
        let mut batch_state = BatchState::new();
        batch_state.at = Some(eval_now + secs(30));
        batches.insert("bilibili", batch_state);
        assert_eq!(
            effective_next_check_at(entry, Some("bilibili"), &batches),
            entry.next_at,
            "倒计时显示新的退避截止而不是旧过期时间"
        );
        assert_eq!(
            plan_batch_room(entry, true, false, false, entry.next_at),
            BatchRoomPlan::Batch,
            "退避到期后的平台拍点恢复批量候选"
        );

        // 刷新缓存后让批量正常派发并在途被取代：保留 batch 派发路径、不采样。
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            eval_now + secs(1)
        ));
        let fresh_room = cached_room(&cache, id).unwrap();
        let fresh_revision = meta.room_revisions[meta.positions[id]];
        let due_now = Instant::now();
        schedule.insert(
            id.to_string(),
            Schedule {
                grid_at: due_now - Duration::from_millis(20),
                next_at: due_now - Duration::from_millis(20),
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("failed"),
                last_checked_at: Some(last_checked),
                backoff: true,
                error_count: 1,
                ..Default::default()
            },
        );
        let candidate = reserve_batch_candidate(
            schedule.get_mut(id).unwrap(),
            &fresh_room,
            identity,
            fresh_revision,
        );
        let prepared = prepare_batch_dispatch(
            "bilibili",
            vec![candidate],
            &mut schedule,
            &stats,
            due_now,
            retry_policy(base, cap, true),
            due_now,
        );
        assert_eq!(prepared.rooms.len(), 1);
        let token = prepared.tokens.get(id).copied().expect("批量令牌");
        assert_eq!(stats.room_route("bilibili", id, epoch), "batch");
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let before = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after = Instant::now();
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.error_count, 1);
        assert!(entry.backoff);
        assert!(!entry.superseded_recheck);
        assert_superseded_retry_window(entry, id, before, after, wait);
        assert!(entry.next_at > after + secs(10));
        assert_eq!(
            stats.room_route("bilibili", id, epoch),
            "batch",
            "在途被取代仍保留最近一次有效派发的批量路径"
        );
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
        assert_eq!(
            plan_batch_room(entry, true, false, false, after),
            BatchRoomPlan::Skip,
            "批量在途失效后下一拍不得重派"
        );
    }

    #[test]
    fn healthy_single_room_first_check_superseded_keeps_route_without_fabricating_state() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-f02-first-check-superseded";
        insert_monitor_test_room(&db, id, "bilibili", None);
        let now = Instant::now();
        let (_cache, _meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let due = now - Duration::from_millis(20);
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: due,
                next_at: due,
                interval_secs: 30,
                epoch: identity.epoch,
                check_generation: identity.generation,
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let token = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            now,
        )
        .expect("无时间戳首检到期应派发");
        assert_eq!(stats.room_route("bilibili", id, identity.epoch), "single");

        let before = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after = Instant::now();
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.last_outcome, None, "首检被取代不伪造结果");
        assert_eq!(entry.last_checked_at, None, "首检被取代不伪造上次检查");
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 1);
        assert!(entry.next_at >= before + secs(1));
        assert!(entry.next_at <= after + secs(1));
        assert_eq!(
            stats.room_route("bilibili", id, identity.epoch),
            "single",
            "在途被取代仍保留最近一次有效派发路径"
        );
        assert_eq!(
            stats.room_route("bilibili", id, identity.epoch + 1),
            "unknown"
        );
        assert!(
            !stats.snapshot(unix).platforms.contains_key("bilibili"),
            "首检路径记录不代表成功样本或耗时"
        );

        // 下一拍未到短补查时刻不得派发；到期后按共享单房入口继续短补查。
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                after,
            ),
            None
        );
        let short_due = schedule[id].next_at;
        let short_token = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            short_due,
        )
        .expect("短补查到期应派发");
        assert_eq!(schedule[id].superseded_recheck_attempts, 1);
        assert!(!schedule[id].superseded_recheck);
        assert_eq!(stats.room_route("bilibili", id, identity.epoch), "single");
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
        let _ = short_token;
    }

    #[test]
    fn same_generation_consecutive_local_updates_exhaust_short_rechecks_then_recover() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-f02-same-gen-recovery";
        insert_monitor_test_room(&db, id, "bilibili", None);
        let now = Instant::now();
        let (mut cache, mut meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
        let epoch = identity.epoch;
        let generation = identity.generation;
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let last_checked = unix - 120;
        let due = now - Duration::from_millis(20);
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: due,
                next_at: due,
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("ok"),
                last_checked_at: Some(last_checked),
                ..Default::default()
            },
        )]);
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();

        // 第 1 次：正常派发后在途被同代次本地更新取代 → 第 1 次受限短补查。
        let first = dispatch_due_single_room(
            &room,
            schedule.get_mut(id).unwrap(),
            identity,
            revision,
            &stats,
            retry_policy(base, cap, true),
            now,
        )
        .expect("健康单房到期应派发");
        db.update_room_info(id, &snapshot_info("本地更新一", false, Some(1), id))
            .unwrap();
        assert_eq!(room_check_generation(id), generation);
        let rev_after_first = room_snapshot_room_revision(id);
        assert_ne!(rev_after_first, revision);
        let before_first = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: first,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after_first = Instant::now();
        let entry = &schedule[id];
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 1);
        assert!(entry.next_at >= before_first + secs(1));
        assert!(entry.next_at <= after_first + secs(1));
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");

        // 第 2 次：短补查因旧缓存版本在派发前失效 → 第 2 次预算用完，仍不采样。
        let short_due = schedule[id].next_at;
        assert_eq!(
            dispatch_due_single_room(
                &room,
                schedule.get_mut(id).unwrap(),
                identity,
                revision,
                &stats,
                retry_policy(base, cap, true),
                short_due,
            ),
            None,
            "旧缓存版本不得派发"
        );
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert!(entry.superseded_recheck);
        assert_eq!(entry.superseded_recheck_attempts, 2);
        assert_eq!(entry.next_at, short_due + secs(1));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));

        // 刷新缓存后第 2 次短补查真正派发，再次在途被同代次更新取代：
        // 达到上限，回到正常网格而不是继续每秒重试。
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            short_due + secs(1)
        ));
        let refreshed = cached_room(&cache, id).unwrap();
        assert_eq!(refreshed.title, "本地更新一");
        let refreshed_revision = meta.room_revisions[meta.positions[id]];
        assert_ne!(refreshed_revision, revision);
        let second_due = schedule[id].next_at;
        let second = dispatch_due_single_room(
            &refreshed,
            schedule.get_mut(id).unwrap(),
            identity,
            refreshed_revision,
            &stats,
            retry_policy(base, cap, true),
            second_due,
        )
        .expect("第二次短补查应派发");
        db.update_room_info(id, &snapshot_info("本地更新二", true, Some(2), id))
            .unwrap();
        assert_eq!(room_check_generation(id), generation);
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: second,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after_second = Instant::now();
        let entry = &schedule[id];
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.superseded_recheck_attempts, 2);
        assert!(!entry.superseded_recheck);
        assert!(entry.next_at > after_second + secs(10));
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        assert_eq!(
            dispatch_due_single_room(
                &refreshed,
                schedule.get_mut(id).unwrap(),
                identity,
                refreshed_revision,
                &stats,
                retry_policy(base, cap, true),
                after_second,
            ),
            None,
            "达到上限后等待正常网格"
        );

        // 正常网格到期前刷新缓存并成功派发；真实 Ok 恢复并只采样一次。
        let normal_due = schedule[id].next_at;
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, normal_due));
        let latest = cached_room(&cache, id).unwrap();
        assert_eq!(latest.title, "本地更新二");
        let latest_revision = meta.room_revisions[meta.positions[id]];
        assert_ne!(latest_revision, refreshed_revision);
        assert_eq!(
            dispatch_due_single_room(
                &latest,
                schedule.get_mut(id).unwrap(),
                identity,
                latest_revision,
                &stats,
                retry_policy(base, cap, true),
                normal_due - Duration::from_millis(1),
            ),
            None
        );
        let recovered = dispatch_due_single_room(
            &latest,
            schedule.get_mut(id).unwrap(),
            identity,
            latest_revision,
            &stats,
            retry_policy(base, cap, true),
            normal_due,
        )
        .expect("正常网格到期应恢复");
        assert_eq!(schedule[id].superseded_recheck_attempts, 0);
        assert!(!schedule[id].superseded_recheck);
        let before_ok = crate::db::now_ts();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token: recovered,
            outcome: Outcome::Ok,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let entry = &schedule[id];
        assert_eq!(entry.last_outcome, Some("ok"));
        assert_eq!(entry.error_count, 0);
        assert!(!entry.backoff);
        assert_eq!(entry.superseded_recheck_attempts, 0);
        assert!(entry.last_checked_at.is_some_and(|at| at >= before_ok));
        let platform = stats
            .snapshot(crate::db::now_ts())
            .platforms
            .remove("bilibili")
            .unwrap();
        assert_eq!(platform.check_count_24h, 1);
        assert_eq!(platform.check_ok_24h, 1);
        assert_eq!(platform.check_alerts_24h, 0);
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
    }

    #[test]
    fn failed_single_predispatch_stale_cache_defers_then_inflight_superseded_reschedules() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = "rm-f02-failed-predispatch";
        insert_monitor_test_room(&db, id, "bilibili", None);
        let now = Instant::now();
        let (mut cache, mut meta, room, revision, identity) = load_monitor_test_cache(&db, id, now);
        let epoch = identity.epoch;
        let generation = identity.generation;
        let unix = crate::db::now_ts();
        let stats = MonitorStats::new_at(unix - 10);
        let base = secs(30);
        let cap = secs(120);
        let due = now - Duration::from_millis(20);
        let last_checked = unix - 300;
        let mut schedule = HashMap::from([(
            id.to_string(),
            Schedule {
                grid_at: due,
                next_at: due,
                interval_secs: 30,
                epoch,
                check_generation: generation,
                last_outcome: Some("failed"),
                last_checked_at: Some(last_checked),
                backoff: true,
                error_count: 1,
                ..Default::default()
            },
        )]);
        db.update_room_info(id, &snapshot_info("本地新标题", false, Some(3), id))
            .unwrap();
        assert_eq!(room_check_generation(id), generation);
        assert_ne!(room_snapshot_room_revision(id), revision);

        // 普通单房派发前缓存已过期：不签发令牌、不写路径、不采样，也不改失败状态。
        for _ in 0..2 {
            assert_eq!(
                dispatch_due_single_room(
                    &room,
                    schedule.get_mut(id).unwrap(),
                    identity,
                    revision,
                    &stats,
                    retry_policy(base, cap, true),
                    now,
                ),
                None
            );
        }
        let entry = &schedule[id];
        assert!(!entry.inflight);
        assert_eq!(entry.inflight_token, 0);
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.error_count, 1);
        assert_eq!(entry.next_at, due);
        assert_eq!(stats.room_route("bilibili", id, epoch), "unknown");
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));

        // 下一拍缓存刷新后正常派发；在途被取代才按既有失败退避窗口向后重排。
        assert!(refresh_rooms_cache(
            &db,
            &mut cache,
            &mut meta,
            now + secs(1)
        ));
        let fresh_room = cached_room(&cache, id).unwrap();
        assert_eq!(fresh_room.title, "本地新标题");
        let fresh_revision = meta.room_revisions[meta.positions[id]];
        assert_ne!(fresh_revision, revision);
        let token = dispatch_due_single_room(
            &fresh_room,
            schedule.get_mut(id).unwrap(),
            identity,
            fresh_revision,
            &stats,
            retry_policy(base, cap, true),
            now + secs(1),
        )
        .expect("缓存刷新后失败房到期应派发");
        assert_eq!(stats.room_route("bilibili", id, epoch), "single");
        let (tx, mut rx) = mpsc::unbounded_channel::<CheckReply>();
        let before = Instant::now();
        let _ = tx.send(CheckReply {
            id: id.to_string(),
            token,
            outcome: Outcome::Superseded,
        });
        drain(&mut rx, &mut schedule, base, cap, true, &stats, true);
        let after = Instant::now();
        let entry = &schedule[id];
        assert_eq!(entry.last_outcome, Some("failed"));
        assert_eq!(entry.last_checked_at, Some(last_checked));
        assert_eq!(entry.error_count, 1);
        assert!(entry.backoff);
        assert_superseded_retry_window(entry, id, before, after, backoff_wait(base, 1, cap, true));
        assert!(entry.next_at > after + secs(10));
        assert!(!stats.snapshot(unix).platforms.contains_key("bilibili"));
    }
}
