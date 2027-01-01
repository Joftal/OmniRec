//! StreamBroker：应用内所有「取流 / 取房间信息」调用的唯一入口。
//!
//! 它不持有流会话，只负责把「房间 + 清晰度」翻译成候选线路，并做四件事：
//! 1. 缓存（流候选 60s，房间信息 15s）；
//! 2. 并发去重（同 key 同一时刻只有一个请求真的出门）；
//! 3. 限速（同一房间至少间隔 1.5 秒，房间信息与取流共用闸门）；
//! 4. 退避（-352 / 429 / 网络错误指数退避，退避期内有旧数据就先给旧数据）。
//!
//! 录制端和观看端各自持有不可变的 StreamLease，互不影响（见 docs/19 §3）。

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Mutex as AsyncMutex;

use crate::platform::{
    adapter_for, PlatformError, RoomInfo, RoomRef, StreamCandidate, StreamGroup, StreamPlan,
};
use crate::proxy::{Blocked, Purpose, Route, Target};

pub(crate) const GROUPS_TTL: Duration = Duration::from_secs(60);
const INFO_TTL: Duration = Duration::from_secs(15);
const MIN_INTERVAL: Duration = Duration::from_millis(1500);
const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// 房态证据 ID 在 extra 中的隐藏键；不参与前端展示，也不携带任何路由信息。
const OBSERVATION_FIELD: &str = "_omnirecObservationId";
/// 房态请求实际发起时刻（相对进程内单调锚点的纳秒偏移）；用于区分开录前后发出的请求。
const OBSERVATION_START_FIELD: &str = "_omnirecObservationStartedAtNanos";
/// 路由切换、凭据变化导致的过期结果最多重新解析次数，避免配置持续变动时死循环。
const MAX_RESOLVE_ATTEMPTS: usize = 4;

/// 与具体出口绑定的一次取流结果。`route` 是实际取得地址并用于本轮媒体的出口快照。
#[derive(Clone)]
pub struct RoutedPlan {
    pub plan: Arc<StreamPlan>,
    pub route: Route,
    credential_generation: u64,
}

impl std::fmt::Debug for RoutedPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 路由里含代理地址，Debug 只输出修订号和是否直连，不泄露地址。
        f.debug_struct("RoutedPlan")
            .field("groups", &self.plan.groups.len())
            .field("revision", &self.route.revision)
            .field("direct", &self.route.direct)
            .field("credential_generation", &self.credential_generation)
            .finish()
    }
}

impl Deref for RoutedPlan {
    type Target = StreamPlan;

    fn deref(&self) -> &Self::Target {
        &self.plan
    }
}

impl RoutedPlan {
    /// 出口、范围版本或凭据代次是否仍可用于启动尚未开始的媒体任务。
    pub fn current(&self) -> bool {
        self.credential_generation == crate::credential::generation(&self.route.platform)
            && crate::proxy::manager().current(&self.route)
    }

    /// 取流计划绑定的凭据代次；仅供内存资格摘要记录，不落盘、不进入日志。
    pub(crate) fn credential_generation(&self) -> u64 {
        self.credential_generation
    }

    #[cfg(test)]
    pub(crate) fn for_test(plan: StreamPlan, route: Route) -> Self {
        let credential_generation = crate::credential::generation(&route.platform);
        Self {
            plan: Arc::new(plan),
            route,
            credential_generation,
        }
    }
}

/// 读取房态结果附带的唯一证据 ID；缺失或格式异常返回 0（旧数据/测试夹具）。
pub fn observation_id(info: &RoomInfo) -> u64 {
    info.extra
        .get(OBSERVATION_FIELD)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// 把证据 ID 写入 extra 的隐藏字段，保留平台原有字段。
fn attach_observation_id(info: &mut RoomInfo, id: u64) {
    set_hidden_number(info, OBSERVATION_FIELD, id);
}

/// 隐藏数值字段统一写入逻辑：不破坏非对象 extra，原有内容包在 `value` 中保留。
fn set_hidden_number(info: &mut RoomInfo, key: &str, value: u64) {
    if let serde_json::Value::Object(map) = &mut info.extra {
        map.insert(key.to_string(), serde_json::Value::from(value));
        return;
    }
    let old = std::mem::replace(&mut info.extra, serde_json::Value::Null);
    let mut map = serde_json::Map::new();
    map.insert(key.to_string(), serde_json::Value::from(value));
    if !old.is_null() {
        map.insert("value".to_string(), old);
    }
    info.extra = serde_json::Value::Object(map);
}

fn observation_clock_anchor() -> Instant {
    static ANCHOR: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *ANCHOR.get_or_init(Instant::now)
}

/// 写入本次真实请求的发起时刻；读取时无需依赖 broker 实例或响应完成时刻。
fn attach_observation_start(info: &mut RoomInfo, started: Instant) {
    let anchor = observation_clock_anchor();
    let offset = match started.checked_duration_since(anchor) {
        Some(ahead) => ahead.as_nanos().min(i64::MAX as u128) as i64,
        None => {
            -(anchor
                .saturating_duration_since(started)
                .as_nanos()
                .min(i64::MAX as u128) as i64)
        }
    };
    if let serde_json::Value::Object(map) = &mut info.extra {
        map.insert(
            OBSERVATION_START_FIELD.to_string(),
            serde_json::Value::from(offset),
        );
        return;
    }
    let old = std::mem::replace(&mut info.extra, serde_json::Value::Null);
    let mut map = serde_json::Map::new();
    map.insert(
        OBSERVATION_START_FIELD.to_string(),
        serde_json::Value::from(offset),
    );
    if !old.is_null() {
        map.insert("value".to_string(), old);
    }
    info.extra = serde_json::Value::Object(map);
}

/// 本次房态响应对应的实际请求发起时间；缺失标记（合成/批量/快照数据）返回 None。
pub fn room_observation_start(info: &RoomInfo) -> Option<Instant> {
    let offset = info
        .extra
        .get(OBSERVATION_START_FIELD)
        .and_then(serde_json::Value::as_i64)?;
    let delta = Duration::from_nanos(offset.unsigned_abs());
    let anchor = observation_clock_anchor();
    Some(if offset >= 0 {
        anchor + delta
    } else {
        anchor - delta
    })
}

#[cfg(test)]
pub(crate) fn attach_observation_start_for_test(info: &mut RoomInfo, started: Instant) {
    attach_observation_start(info, started);
}

/// 只基于 Route 的公开字段生成可比较快照，避免依赖具体实现的私有字段。
#[derive(Clone, PartialEq, Eq, Hash)]
struct RouteStamp {
    platform: String,
    purpose: Purpose,
    endpoint: Option<String>,
    direct: bool,
    revision: u64,
}

impl std::fmt::Debug for RouteStamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不输出 endpoint 原文，避免代理地址进入日志或断言输出。
        f.debug_struct("RouteStamp")
            .field("platform", &self.platform)
            .field("purpose", &self.purpose)
            .field("direct", &self.direct)
            .field("revision", &self.revision)
            .finish()
    }
}

impl RouteStamp {
    fn from_route(route: &Route) -> Self {
        Self {
            platform: route.platform.clone(),
            purpose: route.purpose,
            endpoint: route.endpoint.clone(),
            direct: route.direct,
            revision: route.revision,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    recording: bool,
    platform: String,
    room_key: String,
    qn: u32,
    credential_generation: u64,
    /// 录制场次代次：换场后旧录制计划与在途结果都不再命中/写回新场缓存；观看固定 0。
    recording_scene: u64,
}

impl StreamKey {
    fn new(room: &RoomRef, qn: u32) -> Self {
        Self {
            recording: crate::platform::recording_selection(),
            platform: room.platform.to_string(),
            room_key: room.room_key.clone(),
            qn,
            credential_generation: crate::credential::generation(&room.platform),
            recording_scene: 0,
        }
    }

    fn for_scene(room: &RoomRef, qn: u32, scene: u64) -> Self {
        let mut key = Self::new(room, qn);
        key.recording_scene = if key.recording { scene } else { 0 };
        key
    }
}

/// 缓存与在途合并键：房间/档位/凭据代次之外，再绑定平台、用途、范围版本和实际出口。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    base: StreamKey,
    route: RouteStamp,
}

impl PlanKey {
    fn for_scene(room: &RoomRef, qn: u32, route: &Route, scene: u64) -> Self {
        Self {
            base: StreamKey::for_scene(room, qn, scene),
            route: RouteStamp::from_route(route),
        }
    }
}

fn room_gate(room: &RoomRef) -> String {
    format!("{}:{}", room.platform, room.room_key)
}

/// 与录制器一致的进程内出口指纹，仅用于内存快照比对。
fn egress_fingerprint(route: &Route) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    route.platform.hash(&mut hasher);
    route.direct.hash(&mut hasher);
    route.endpoint.hash(&mut hasher);
    route.revision.hash(&mut hasher);
    hasher.finish()
}

fn current_live_session(inner: &Inner, gate_key: &str) -> u64 {
    inner
        .live_sessions
        .get(gate_key)
        .copied()
        .unwrap_or(DEFAULT_LIVE_SESSION)
}

fn bump_live_session(inner: &mut Inner, gate_key: &str) -> u64 {
    let next = current_live_session(inner, gate_key).wrapping_add(1).max(1);
    inner.live_sessions.insert(gate_key.to_owned(), next);
    next
}

fn clear_douyu_evidence_for_gate(inner: &mut Inner, gate_key: &str) {
    inner
        .douyu_evidence
        .retain(|key, _| key.gate_key != gate_key);
}

fn purge_expired_douyu_evidence(inner: &mut Inner) {
    inner
        .douyu_evidence
        .retain(|_, entry| entry.at.elapsed() <= GROUPS_TTL);
}

/// 直播结束再开视为新场：下播时立即清证据并推进场次，再次在播时再推进一次。
fn observe_room_live_state(inner: &mut Inner, gate_key: &str, is_live: bool) {
    if is_live {
        if inner.offline_rooms.remove(gate_key) {
            bump_live_session(inner, gate_key);
            clear_douyu_evidence_for_gate(inner, gate_key);
        }
    } else {
        let newly_offline = inner.offline_rooms.insert(gate_key.to_owned());
        if newly_offline {
            bump_live_session(inner, gate_key);
        }
        clear_douyu_evidence_for_gate(inner, gate_key);
    }
}

fn douyu_evidence_key(
    inner: &Inner,
    room: &RoomRef,
    route: &Route,
    credential_generation: u64,
) -> DouyuEvidenceKey {
    let gate_key = room_gate(room);
    DouyuEvidenceKey {
        live_session: current_live_session(inner, &gate_key),
        gate_key,
        credential_generation,
        egress: egress_fingerprint(route),
    }
}

fn lookup_douyu_evidence(
    inner: &Inner,
    room: &RoomRef,
    route: &Route,
    credential_generation: u64,
) -> Option<crate::platform::douyu::DouyuQualityEvidence> {
    if room.platform != "douyu" {
        return None;
    }
    let key = douyu_evidence_key(inner, room, route, credential_generation);
    let entry = inner.douyu_evidence.get(&key)?;
    (entry.at.elapsed() <= GROUPS_TTL).then(|| entry.evidence.clone())
}

fn overlay_douyu_evidence(
    routed: RoutedPlan,
    evidence: Option<&crate::platform::douyu::DouyuQualityEvidence>,
    platform: &str,
) -> RoutedPlan {
    if platform != "douyu" {
        return routed;
    }
    let Some(evidence) = evidence else {
        return routed;
    };
    let mut plan = (*routed.plan).clone();
    crate::platform::douyu::apply_quality_evidence(&mut plan.qualities, Some(evidence));
    RoutedPlan {
        plan: Arc::new(plan),
        route: routed.route,
        credential_generation: routed.credential_generation,
    }
}

fn update_douyu_evidence_locked(
    inner: &mut Inner,
    room: &RoomRef,
    route: &Route,
    credential_generation: u64,
    observation: crate::platform::douyu::DouyuPlanObservation,
) {
    if room.platform != "douyu" {
        return;
    }
    purge_expired_douyu_evidence(inner);
    let key = douyu_evidence_key(inner, room, route, credential_generation);
    let existing = inner
        .douyu_evidence
        .get(&key)
        .map(|entry| entry.evidence.clone());
    match crate::platform::douyu::update_quality_evidence(existing.as_ref(), &observation) {
        crate::platform::douyu::DouyuEvidenceDecision::Keep => {}
        crate::platform::douyu::DouyuEvidenceDecision::Update(evidence) => {
            inner.douyu_evidence.insert(
                key,
                StoredDouyuEvidence {
                    at: Instant::now(),
                    evidence,
                },
            );
        }
        crate::platform::douyu::DouyuEvidenceDecision::Clear => {
            inner.douyu_evidence.remove(&key);
        }
    }
}

/// 取流发出前捕获的斗鱼请求代次与现场场次；返回时两者都必须仍匹配。
#[derive(Clone, Copy, Debug)]
struct DouyuRequestContext {
    request_seq: u64,
    live_session: u64,
    epoch: (u64, u64),
}

fn capture_douyu_request(inner: &mut Inner, gate_key: &str) -> DouyuRequestContext {
    inner.douyu_request_seq = inner.douyu_request_seq.wrapping_add(1).max(1);
    DouyuRequestContext {
        request_seq: inner.douyu_request_seq,
        live_session: current_live_session(inner, gate_key),
        epoch: inner.epoch_for("douyu"),
    }
}

fn douyu_request_is_current(inner: &Inner, gate_key: &str, context: DouyuRequestContext) -> bool {
    inner.epoch_for("douyu") == context.epoch
        && current_live_session(inner, gate_key) == context.live_session
        && context.request_seq
            > inner
                .douyu_last_applied_request
                .get(gate_key)
                .copied()
                .unwrap_or(0)
}

/// 只有发出时捕获的场次和请求代次仍是最新，成功响应才可更新现场状态与权限证据。
fn record_douyu_plan_success_locked(
    inner: &mut Inner,
    room: &RoomRef,
    route: &Route,
    credential_generation: u64,
    context: DouyuRequestContext,
    observation: Option<crate::platform::douyu::DouyuPlanObservation>,
) {
    if room.platform != "douyu" {
        return;
    }
    let gate_key = room_gate(room);
    if !douyu_request_is_current(inner, &gate_key, context) {
        return;
    }
    observe_room_live_state(inner, &gate_key, true);
    inner
        .douyu_last_applied_request
        .insert(gate_key, context.request_seq);
    if let Some(observation) = observation {
        update_douyu_evidence_locked(inner, room, route, credential_generation, observation);
    }
}

/// 丢掉这个房间的播放地址与房间信息缓存，但保留失败退避。
/// 录制续录、看播侧重连都只该丢地址，不该替监控清冷却（A5/B3）。
fn drop_address_cache(inner: &mut Inner, room: &RoomRef) {
    inner.groups.retain(|key, _| {
        !(key.base.platform == room.platform && key.base.room_key == room.room_key)
    });
    let gate = room_gate(room);
    inner.infos.remove(&gate);
    inner.fresh_info_results.remove(&gate);
}

/// 只丢弃该房录制用途的地址缓存，保留观看连接与观看计划缓存。
fn drop_recording_cache(inner: &mut Inner, room: &RoomRef) {
    inner.groups.retain(|key, _| {
        !(key.base.recording
            && key.base.platform == room.platform
            && key.base.room_key == room.room_key)
    });
}

struct Cached<T> {
    at: Instant,
    value: Arc<T>,
    route: Option<RouteStamp>,
    credential_generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    /// 平台明确限流/风控（429、412、-352 等）：任何换线、刷新、探测都不能清掉或绕过。
    RateLimit,
    /// 网络/代理传输失败：换出口或手动刷新可清理，续录可单次放行。
    Network,
}

struct Failure {
    attempts: u32,
    until: Instant,
    kind: FailureKind,
    /// 网络类失败绑定的路由快照与凭据代次；平台限流不随出口/凭据变化而失效。
    route: Option<RouteStamp>,
    credential_generation: Option<u64>,
}

struct FreshInfoResult {
    seq: u64,
    info: Arc<RoomInfo>,
    route: RouteStamp,
    credential_generation: u64,
}

/// 斗鱼短期权限上限证据的隔离键：房间实际直播场次、凭据代次与出口共同决定是否仍适用。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DouyuEvidenceKey {
    gate_key: String,
    live_session: u64,
    credential_generation: u64,
    egress: u64,
}

struct StoredDouyuEvidence {
    at: Instant,
    evidence: crate::platform::douyu::DouyuQualityEvidence,
}

const DEFAULT_LIVE_SESSION: u64 = 1;

#[derive(Default)]
struct Inner {
    groups: HashMap<PlanKey, Cached<RoutedPlan>>,
    infos: HashMap<String, Cached<RoomInfo>>,
    /// 同房间在途/同一瞬间的单查合并：只服务在本轮请求开始后才完成的等待者。
    fresh_info_results: HashMap<String, FreshInfoResult>,
    info_seq: u64,
    group_inflight: HashMap<PlanKey, std::sync::Weak<AsyncMutex<()>>>,
    info_inflight: HashMap<String, std::sync::Weak<AsyncMutex<()>>>,
    gates: HashMap<String, Instant>,
    failures: HashMap<String, Failure>,
    /// 媒体源明确拒绝时只约束该房录制，不影响正常监控和观看。
    recording_until: HashMap<String, Instant>,
    /// 同房观看共享源站冷却，独立于录制，换槽或手动重连不能提前绕过。
    viewing_until: HashMap<String, Instant>,
    /// 录制场次代次：换场时递增，旧录制地址缓存与旧计划结果失效。
    recording_scenes: HashMap<String, u64>,
    /// 房间实际直播场次代次：下播再开、确认新场与清房间时推进，供短期平台证据失效。
    live_sessions: HashMap<String, u64>,
    /// 已观察到下播的房间；再次在播时推进 live_session。
    offline_rooms: HashSet<String>,
    /// 斗鱼画质上限短期证据；只由 broker 在取计划返回处合并，不改写平台原始缓存计划。
    douyu_evidence: HashMap<DouyuEvidenceKey, StoredDouyuEvidence>,
    /// 斗鱼取流请求发出代次与每房最后采用的响应代次；阻止早发晚到的旧响应回写证据。
    douyu_request_seq: u64,
    douyu_last_applied_request: HashMap<String, u64>,
    /// 凭据变更代次：clear_groups 全局递增，clear_platform_groups 仅递增对应平台，用来丢弃在途请求的旧结果
    epoch: u64,
    platform_epochs: HashMap<String, u64>,
}

impl Inner {
    fn epoch_for(&self, platform: &str) -> (u64, u64) {
        (
            self.epoch,
            self.platform_epochs.get(platform).copied().unwrap_or(0),
        )
    }
}

#[derive(Default)]
pub struct StreamBroker {
    pub(crate) huya_review: crate::platform::huya_follow::ReviewGate,
    inner: Mutex<Inner>,
    /// 每个 broker 实例自增的房态证据编号；不使用进程级可变全局表。
    next_observation: std::sync::atomic::AtomicU64,
}

#[derive(Clone, Copy, Default)]
struct ResolveOptions {
    /// true 表示本次必须触网重新解析，不读取旧地址缓存（仍需经过闸门与冷却）。
    fresh: bool,
    /// 允许本次请求穿过网络失败冷却；平台限流/风控冷却永不放行。
    bypass_cooldown: bool,
    /// 画质探测：成功/失败都不改写失败冷却。
    probe: bool,
}

enum FinalizeOutcome {
    Ready(RoutedPlan),
    Refetch { route: Route },
    Blocked(Blocked),
}

impl StreamBroker {
    pub(crate) fn note_recording_rejection(&self, id: &str, status: u16, seconds: u64) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let now = Instant::now();
        inner.recording_until.retain(|_, deadline| *deadline > now);
        let deadline = now + Duration::from_secs(seconds.clamp(5, 600));
        let entry = inner
            .recording_until
            .entry(id.to_owned())
            .or_insert(deadline);
        *entry = (*entry).max(deadline);
        tracing::warn!(status, seconds, "媒体源拒绝，暂停该房间录制重试");
    }

    pub(crate) fn note_view_rejection(&self, id: &str, status: u16, seconds: u64) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let now = Instant::now();
        inner.viewing_until.retain(|_, until| *until > now);
        let deadline = now + Duration::from_secs(seconds.clamp(5, 600));
        let entry = inner.viewing_until.entry(id.to_owned()).or_insert(deadline);
        *entry = (*entry).max(deadline);
        tracing::warn!(status, seconds, "媒体源拒绝，暂停该房间观看重试");
    }

    pub(crate) fn view_backoff(&self, id: &str) -> Option<Duration> {
        self.inner
            .lock()
            .expect("broker 状态被污染")
            .viewing_until
            .get(id)?
            .checked_duration_since(Instant::now())
    }

    pub(crate) fn recording_backoff(&self, id: &str) -> Option<PlatformError> {
        let inner = self.inner.lock().expect("broker 状态被污染");
        let remaining = inner
            .recording_until
            .get(id)?
            .checked_duration_since(Instant::now())?;
        Some(PlatformError::Throttled {
            retry_after: remaining.as_secs().max(1),
        })
    }

    /// 查询房间当前生效的请求退避（不改写状态、不触网），供提前重试被推迟后复核
    /// 是否遇到更长冷却。
    pub(crate) fn request_backoff(&self, room: &RoomRef, route: &Route) -> Option<PlatformError> {
        self.check_backoff(&room_gate(room), route, false)
    }

    /// 批量房态可以先于单房网络退避恢复。只读出房态请求的原始截止时刻，
    /// 不清理失败记录，也不把取流失败或源站限流转成自动重试。
    pub(crate) fn room_network_deadline(&self, room: &RoomRef) -> Option<Instant> {
        let inner = self.inner.lock().expect("broker 状态被污染");
        let failure = inner.failures.get(&room_gate(room))?;
        (failure.kind == FailureKind::Network
            && failure.route.as_ref()?.purpose == Purpose::Room
            && failure.until > Instant::now()
            && failure.credential_generation == Some(crate::credential::generation(&room.platform)))
        .then_some(failure.until)
    }

    /// 首次提前重试前的本地资格检查：不触网，只核对当前凭据/出口/目标限制，
    /// 并确认房间没有媒体拒绝冷却或平台/网络失败退避。任何一项无法确认即不放行。
    pub(crate) fn early_refetch_ready(
        &self,
        room: &RoomRef,
        recording_key: &str,
        route: &Route,
        credential_generation: u64,
        egress_key: u64,
        target: Option<&Target>,
    ) -> bool {
        if route.platform != room.platform
            || credential_generation != crate::credential::generation(&room.platform)
            || egress_fingerprint(route) != egress_key
        {
            return false;
        }
        let manager = crate::proxy::manager();
        if !manager.current(route) {
            return false;
        }
        let Ok(current) = manager.route(&room.platform, Purpose::Media, None) else {
            return false;
        };
        if egress_fingerprint(&current) != egress_key {
            return false;
        }
        if let Some(target) = target {
            if manager.check_target(route, target).is_err() {
                return false;
            }
            let Ok(media) = manager.route(&room.platform, Purpose::Media, Some(target)) else {
                return false;
            };
            if egress_fingerprint(&media) != egress_key {
                return false;
            }
        }
        let gate_key = room_gate(room);
        {
            let inner = self.inner.lock().expect("broker 状态被污染");
            if inner
                .recording_until
                .get(recording_key)
                .is_some_and(|until| *until > Instant::now())
            {
                return false;
            }
        }
        self.check_backoff(&gate_key, route, false).is_none()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// 取某房间某档位的线路组与真实画质清单。命中缓存时不会触网。
    pub async fn plan(&self, room: &RoomRef, qn: u32) -> Result<Arc<StreamPlan>, PlatformError> {
        Ok(self
            .plan_inner(room, qn, ResolveOptions::default())
            .await?
            .plan)
    }

    /// 画质恢复只查完整目标。遵守已有冷却，不因探测成功清除冷却。
    pub(crate) async fn restore_plan(
        &self,
        room: &RoomRef,
        qn: u32,
    ) -> Result<RoutedPlan, PlatformError> {
        self.plan_inner(
            room,
            qn,
            ResolveOptions {
                fresh: true,
                bypass_cooldown: false,
                probe: true,
            },
        )
        .await
    }

    /// 录制与观看共用的取流入口：结果同时绑定实际出口、筛选后的候选与凭据代次。
    ///
    /// `fresh=false` 用于初次取流，可复用 60 秒内且仍当前有效的缓存；
    /// `fresh=true` 用于媒体失败后的重取：只丢弃地址缓存，不清代理限制与平台冷却。
    pub async fn media_plan(
        &self,
        room: &RoomRef,
        qn: u32,
        fresh: bool,
    ) -> Result<RoutedPlan, PlatformError> {
        if fresh {
            let mut inner = self.inner.lock().expect("broker 状态被污染");
            drop_address_cache(&mut inner, room);
        }
        self.plan_inner(
            room,
            qn,
            ResolveOptions {
                fresh,
                bypass_cooldown: fresh,
                probe: false,
            },
        )
        .await
    }

    /// 首次提前重试的正式重取：和普通断流重取一样丢弃旧地址缓存并重新请求，
    /// 但不得借 `fresh` 的刷新选项绕过网络失败退避；平台限流仍由原有冷却保护。
    pub(crate) async fn media_plan_early(
        &self,
        room: &RoomRef,
        qn: u32,
    ) -> Result<RoutedPlan, PlatformError> {
        {
            let mut inner = self.inner.lock().expect("broker 状态被污染");
            drop_address_cache(&mut inner, room);
        }
        self.plan_inner(
            room,
            qn,
            ResolveOptions {
                fresh: true,
                bypass_cooldown: false,
                probe: false,
            },
        )
        .await
    }

    /// 新场录制专用：把“重新取地址”和“允许跳过网络冷却”分开。
    /// 首次/补试新场都必须尊重已有网络退避、平台限流与媒体拒绝冷却。
    pub async fn media_plan_scene(
        &self,
        room: &RoomRef,
        qn: u32,
        refetch: bool,
        bypass_network_cooldown: bool,
    ) -> Result<RoutedPlan, PlatformError> {
        if refetch {
            let mut inner = self.inner.lock().expect("broker 状态被污染");
            drop_recording_cache(&mut inner, room);
        }
        self.plan_inner(
            room,
            qn,
            ResolveOptions {
                fresh: refetch,
                bypass_cooldown: bypass_network_cooldown,
                probe: false,
            },
        )
        .await
    }

    /// 供同源共享键查询本房间当前直播场次代次（下播再开或换场时递增）。
    pub(crate) fn live_session(&self, room: &RoomRef) -> u64 {
        let inner = self.inner.lock().expect("broker 状态被污染");
        current_live_session(&inner, &room_gate(room))
    }

    /// 构造同源共享上下文（观看端与录制端共用同一入口，防止键口径漂移）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn share_context(
        &self,
        room_id: &str,
        room: &RoomRef,
        started_at: Option<i64>,
        group: &StreamGroup,
        candidate: &StreamCandidate,
        routed: &RoutedPlan,
        role: crate::proxy::media::share::ShareRole,
        allow_browser_cors: bool,
    ) -> crate::proxy::media::share::ShareContext {
        crate::proxy::media::share::ShareContext::new(
            role,
            &room.platform,
            &room.room_key,
            self.live_session(room),
            crate::monitor::evidence::scene_generation(room_id),
            started_at,
            group,
            candidate,
            routed.credential_generation(),
            allow_browser_cors,
        )
    }

    /// 正式确认换场：推进该房录制场次并作废旧场录制地址/单查合并结果；
    /// 观看计划、网络/平台退避与其它房间完全保留。
    pub(crate) fn begin_recording_scene(&self, room: &RoomRef) -> u64 {
        let gate_key = room_gate(room);
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let next = inner.recording_scenes.entry(gate_key.clone()).or_insert(0);
        *next = next.wrapping_add(1).max(1);
        let scene = *next;
        inner.groups.retain(|key, _| {
            !(key.base.recording
                && key.base.platform == room.platform
                && key.base.room_key == room.room_key)
        });
        inner.infos.remove(&gate_key);
        inner.fresh_info_results.remove(&gate_key);
        // 确认进入新直播场次：短期平台证据不能跨场沿用，观看与录制分别保留自己的计划缓存。
        bump_live_session(&mut inner, &gate_key);
        inner.offline_rooms.remove(&gate_key);
        clear_douyu_evidence_for_gate(&mut inner, &gate_key);
        tracing::debug!(
            platform = room.platform,
            room_key = room.room_key,
            scene,
            "已作废旧场录制计划，保留观看缓存与访问冷却"
        );
        scene
    }

    fn recording_scene(&self, gate_key: &str) -> u64 {
        self.inner
            .lock()
            .expect("broker 状态被污染")
            .recording_scenes
            .get(gate_key)
            .copied()
            .unwrap_or(0)
    }

    async fn plan_inner(
        &self,
        room: &RoomRef,
        qn: u32,
        opts: ResolveOptions,
    ) -> Result<RoutedPlan, PlatformError> {
        let gate_key = room_gate(room);
        let is_recording = crate::platform::recording_selection();
        let mut forced_route: Option<Route> = None;
        let mut line_switches = 0usize;
        let mut media_refetched = false;
        let mut last_error: Option<PlatformError> = None;

        let soop_operation =
            (room.platform == "soop").then(|| crate::account::current_login_operation("soop"));
        let mut soop_replay = false;
        let mut replay_source: Option<crate::account::recovery::Session> = None;
        let mut replay_permit = None;
        for _ in 0..MAX_RESOLVE_ATTEMPTS {
            if let Some(op) = soop_operation {
                crate::soop_auth::wait_for_session(Some(&room.room_key)).await;
                if op != crate::account::current_login_operation("soop") {
                    return Err(crate::platform::soop::upstream(
                        -606,
                        "SOOP 登录操作已取消或账号已变化",
                    ));
                }
            }
            let manager = crate::proxy::manager();
            let route = match forced_route.take() {
                Some(route) if manager.current(&route) => route,
                _ => match manager.route(&room.platform, Purpose::Stream, None) {
                    Ok(route) => route,
                    Err(blocked) => return Err(PlatformError::Proxy(blocked)),
                },
            };
            if !opts.fresh {
                if let Some(hit) = self.cached_routed_plan(room, qn, &manager) {
                    tracing::debug!(platform = room.platform, room = %room.room_key, qn, "取流命中缓存");
                    return Ok(hit);
                }
            }

            let scene = if is_recording {
                self.recording_scene(&gate_key)
            } else {
                0
            };
            let key = PlanKey::for_scene(room, qn, &route, scene);
            let gate = self.group_gate(&key);
            let guard = gate.lock().await;

            // 等锁期间配置/凭据/出口/场次可能已变化；旧键下的等待者必须重新选路。
            if !manager.current(&route)
                || key.base.credential_generation != crate::credential::generation(&room.platform)
                || (is_recording && self.recording_scene(&gate_key) != key.base.recording_scene)
            {
                drop(guard);
                continue;
            }
            if !opts.fresh {
                if let Some(hit) = self.cached_routed_plan(room, qn, &manager) {
                    drop(guard);
                    return Ok(hit);
                }
            }
            if let Some(err) = self.check_backoff(&gate_key, &route, opts.bypass_cooldown) {
                tracing::debug!(
                    platform = room.platform,
                    room = %room.room_key,
                    retry_after = err.retry_after(),
                    "取流仍在失败冷却中，直接返回"
                );
                drop(guard);
                return Err(err);
            }
            self.wait_turn(&gate_key).await;
            if is_recording && self.recording_scene(&gate_key) != key.base.recording_scene {
                drop(guard);
                continue;
            }

            let (epoch, douyu_request) = {
                let mut inner = self.inner.lock().expect("broker 状态被污染");
                let epoch = inner.epoch_for(&room.platform);
                let douyu_request = if room.platform == "douyu" {
                    Some(capture_douyu_request(&mut inner, &gate_key))
                } else {
                    None
                };
                (epoch, douyu_request)
            };
            if !manager.current(&route)
                || key.base.credential_generation != crate::credential::generation(&room.platform)
            {
                drop(guard);
                continue;
            }
            if let Some(source) = replay_source {
                source.check_replay(&room.platform)?;
            }
            let session = crate::account::recovery::Session::capture(&room.platform);
            let adapter = adapter_for(&room.platform)?;
            let started = Instant::now();
            let (result, next_route) = crate::platform::http::pinned(route.clone(), async {
                if soop_replay {
                    // Keep the recovery path boxed like PlatformAdapter::stream_plan.
                    // Inlining the full HTTP future here also enlarges non-SOOP recorders.
                    Box::pin(crate::platform::soop::replay_plan(&room.room_key, qn)).await
                } else {
                    adapter.stream_plan(room, qn).await
                }
            })
            .await;
            let elapsed_ms = started.elapsed().as_millis() as u64;

            let epoched = self
                .inner
                .lock()
                .expect("broker 状态被污染")
                .epoch_for(&room.platform)
                == epoch;
            let cred_current =
                key.base.credential_generation == crate::credential::generation(&room.platform);
            let scene_current =
                !key.base.recording || self.recording_scene(&gate_key) == key.base.recording_scene;
            if !scene_current {
                if let Err(err) = result {
                    if err.prevents_alternate() {
                        let mut inner = self.inner.lock().expect("broker 状态被污染");
                        if inner.epoch_for(&room.platform) == epoch && cred_current {
                            self.note_failure_on(&mut inner, &gate_key, &err, Some(&route));
                        }
                        drop(inner);
                        drop(guard);
                        return Err(err);
                    }
                }
                drop(guard);
                return Err(PlatformError::Network("取流场次已变更".into()));
            }

            // Keep the permit across any route re-selection until this resolution finishes.
            if replay_permit.is_none()
                && session.logged_in
                && result
                    .as_ref()
                    .is_err_and(|e| crate::account::recovery::signal(&room.platform, e, false))
            {
                // Never hold a room gate or a pinned media route across account work.
                drop(guard);
                replay_permit = crate::account::recovery::recover(&room.platform, session).await;
                if replay_permit.is_some() {
                    replay_source = Some(session);
                    continue;
                }
                let err = result.unwrap_err();
                if session == crate::account::recovery::Session::capture(&room.platform) {
                    let mut inner = self.inner.lock().expect("broker 状态被污染");
                    if inner.epoch_for(&room.platform) == epoch {
                        self.note_failure_on(&mut inner, &gate_key, &err, Some(&route));
                    }
                }
                return Err(err);
            }
            match result {
                Ok(plan) => {
                    tracing::debug!(
                        platform = room.platform,
                        room = %room.room_key,
                        qn,
                        groups = plan.groups.len(),
                        qualities = plan.qualities.len(),
                        elapsed_ms,
                        "取流请求完成"
                    );
                    if !epoched || !cred_current {
                        tracing::debug!(
                            platform = room.platform,
                            room = %room.room_key,
                            qn,
                            "解析期间凭据或路由代次已变更，丢弃本次取流结果并重试"
                        );
                        drop(guard);
                        continue;
                    }
                    let actual_route = match next_route {
                        Some(next) if manager.current(&next) => next,
                        Some(_) => {
                            drop(guard);
                            continue;
                        }
                        None => route.clone(),
                    };
                    if !manager.current(&actual_route) {
                        drop(guard);
                        continue;
                    }
                    let douyu_observation = if room.platform == "douyu" {
                        crate::platform::douyu::plan_observation(qn, &plan)
                    } else {
                        None
                    };
                    match finalize_plan(room, plan, &actual_route, &manager) {
                        FinalizeOutcome::Ready(routed) => {
                            if !routed.current() {
                                drop(guard);
                                continue;
                            }
                            let output = {
                                let mut inner = self.inner.lock().expect("broker 状态被污染");
                                if inner.epoch_for(&room.platform) == epoch
                                    && cred_current
                                    && routed.current()
                                {
                                    let douyu_write_allowed = match douyu_request {
                                        Some(context) => {
                                            douyu_request_is_current(&inner, &gate_key, context)
                                        }
                                        None => true,
                                    };
                                    if !douyu_write_allowed {
                                        None
                                    } else {
                                        // 探测成功也写入 60 秒地址缓存，但不清退避；普通取流成功才清冷却。
                                        if !opts.probe {
                                            inner.failures.remove(&gate_key);
                                        }
                                        if room.platform == "douyu" {
                                            if let Some(context) = douyu_request {
                                                // 只有取流发出时捕获的现场与请求代次仍最新，才可
                                                // 证明当前场次在播并更新当前场次权限证据。
                                                record_douyu_plan_success_locked(
                                                    &mut inner,
                                                    room,
                                                    &routed.route,
                                                    routed.credential_generation,
                                                    context,
                                                    douyu_observation,
                                                );
                                            }
                                        }
                                        let insert_route = RouteStamp::from_route(&routed.route);
                                        let insert_key = PlanKey {
                                            base: StreamKey {
                                                recording: key.base.recording,
                                                platform: room.platform.to_string(),
                                                room_key: room.room_key.clone(),
                                                qn,
                                                credential_generation: routed.credential_generation,
                                                recording_scene: key.base.recording_scene,
                                            },
                                            route: insert_route.clone(),
                                        };
                                        // 同一房间/档位只保留最新出口这一份有效计划，并清掉旧凭据条目。
                                        inner.groups.retain(|cached_key, _| {
                                            if cached_key.base.platform != room.platform {
                                                return true;
                                            }
                                            if cached_key.base.credential_generation
                                                != routed.credential_generation
                                            {
                                                return false;
                                            }
                                            !(cached_key.base.room_key == room.room_key
                                                && cached_key.base.recording == key.base.recording
                                                && cached_key.base.qn == qn)
                                        });
                                        purge_expired_douyu_evidence(&mut inner);
                                        // 缓存保留平台原始计划；返回时按当前短期证据叠加，避免旧状态固化。
                                        inner.groups.insert(
                                            insert_key,
                                            Cached {
                                                at: Instant::now(),
                                                value: Arc::new(routed.clone()),
                                                route: Some(insert_route),
                                                credential_generation: Some(
                                                    routed.credential_generation,
                                                ),
                                            },
                                        );
                                        let evidence = lookup_douyu_evidence(
                                            &inner,
                                            room,
                                            &routed.route,
                                            routed.credential_generation,
                                        );
                                        Some(overlay_douyu_evidence(
                                            routed.clone(),
                                            evidence.as_ref(),
                                            &room.platform,
                                        ))
                                    }
                                } else {
                                    None
                                }
                            };
                            drop(guard);
                            return Ok(output.unwrap_or(routed));
                        }
                        FinalizeOutcome::Refetch { route: next } => {
                            if media_refetched || line_switches >= 1 || !manager.current(&next) {
                                drop(guard);
                                last_error = Some(PlatformError::Network(
                                    "媒体出口在解析期间发生变化".into(),
                                ));
                                continue;
                            }
                            media_refetched = true;
                            drop(guard);
                            forced_route = Some(next);
                            continue;
                        }
                        FinalizeOutcome::Blocked(blocked) => {
                            drop(guard);
                            return Err(PlatformError::Proxy(blocked));
                        }
                    }
                }
                Err(err) => {
                    if soop_operation.is_some() && err.code() == "soop_login" {
                        if crate::soop_auth::account_blocked() && !crate::soop_auth::verifying() {
                            return Err(err);
                        }
                        if !cred_current {
                            if soop_replay {
                                return Err(err);
                            }
                            soop_replay = true;
                        }
                    }
                    if !epoched || !cred_current {
                        tracing::debug!(
                            platform = room.platform,
                            room = %room.room_key,
                            qn,
                            "解析期间凭据或路由代次已变更，丢弃本次取流失败并重试"
                        );
                        drop(guard);
                        continue;
                    }
                    tracing::warn!(
                        platform = room.platform,
                        room = %room.room_key,
                        qn,
                        elapsed_ms,
                        error = %err,
                        "取流请求失败"
                    );
                    let retry_route = next_route.clone();
                    let actual_route = next_route.unwrap_or_else(|| route.clone());
                    if !manager.current(&actual_route) {
                        // 旧线路已失效：丢弃旧失败，按最新配置重新选路。
                        drop(guard);
                        continue;
                    }
                    // scoped/pinned 在安全换线后返回新线路：由外层重做整次取流，
                    // 同一逻辑操作最多换线一次，不重发已经提交的业务步骤。
                    // 只有代理层要求换线的 Proxy 错误才重建；已到源站的业务错误直接返回。
                    if line_switches < 1 && matches!(&err, PlatformError::Proxy(_)) {
                        if let Some(next) = retry_route {
                            line_switches += 1;
                            drop(guard);
                            forced_route = Some(next);
                            continue;
                        }
                    }
                    let observe_not_live =
                        room.platform == "douyu" && matches!(&err, PlatformError::NotLive);
                    if !opts.probe || err.prevents_alternate() || observe_not_live {
                        let mut inner = self.inner.lock().expect("broker 状态被污染");
                        if inner.epoch_for(&room.platform) == epoch && cred_current {
                            if observe_not_live
                                && douyu_request.is_some_and(|context| {
                                    douyu_request_is_current(&inner, &gate_key, context)
                                })
                            {
                                observe_room_live_state(&mut inner, &gate_key, false);
                            }
                            if !opts.probe || err.prevents_alternate() {
                                self.note_failure_on(
                                    &mut inner,
                                    &gate_key,
                                    &err,
                                    Some(&actual_route),
                                );
                            }
                        }
                    }
                    drop(guard);
                    return Err(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| PlatformError::Network("路由持续变化，取流未完成".into())))
    }

    /// 取房间信息（开播状态 / 标题 / 人气）。手动刷新、开录前检查走这里。
    pub async fn room_info(&self, room: &RoomRef) -> Result<Arc<RoomInfo>, PlatformError> {
        self.room_info_inner(room, false).await
    }

    /// 监控轮询专用：跳过 15 秒信息缓存，但仍走房间闸门与失败退避。
    /// 间隔设得比缓存短时（例如 5 秒），用它可以真的按间隔取到新状态。
    pub async fn room_info_fresh(&self, room: &RoomRef) -> Result<Arc<RoomInfo>, PlatformError> {
        self.room_info_inner(room, true).await
    }

    async fn room_info_inner(
        &self,
        room: &RoomRef,
        fresh: bool,
    ) -> Result<Arc<RoomInfo>, PlatformError> {
        let gate_key = room_gate(room);
        let mut forced_route: Option<Route> = None;
        let mut line_switches = 0usize;
        let mut replay_source: Option<crate::account::recovery::Session> = None;
        let mut replay_permit = None;

        for _ in 0..MAX_RESOLVE_ATTEMPTS {
            let manager = crate::proxy::manager();
            let route = match forced_route.take() {
                Some(route) if manager.current(&route) => route,
                _ => match manager.route(&room.platform, Purpose::Room, None) {
                    Ok(route) => route,
                    Err(blocked) => return Err(PlatformError::Proxy(blocked)),
                },
            };
            if !fresh {
                if let Some(info) = self.cached_info_for(&gate_key, &route, &manager) {
                    tracing::debug!(platform = room.platform, room = %room.room_key, "房间信息命中缓存");
                    return Ok(info);
                }
            }

            let waiter_since = if fresh {
                self.inner.lock().expect("broker 状态被污染").info_seq
            } else {
                0
            };
            let gate = self.info_gate(&gate_key);
            let guard = gate.lock().await;

            // 等锁期间可能已切换出口或凭据，旧等待者必须按最新路由重来。
            if !manager.current(&route) {
                drop(guard);
                continue;
            }
            if fresh {
                // 合并在途的同房单查：只共享本次等待开始后才完成的同一份响应，
                // 已经结束/更早的结果不会被后续补查直接复用。
                let shared = {
                    let inner = self.inner.lock().expect("broker 状态被污染");
                    inner.fresh_info_results.get(&gate_key).and_then(|result| {
                        (result.seq > waiter_since
                            && result.credential_generation
                                == crate::credential::generation(&room.platform)
                            && result.route == RouteStamp::from_route(&route)
                            && manager.current(&route))
                        .then(|| result.info.clone())
                    })
                };
                if let Some(info) = shared {
                    drop(guard);
                    return Ok(info);
                }
            }
            if !fresh {
                if let Some(info) = self.cached_info_for(&gate_key, &route, &manager) {
                    drop(guard);
                    return Ok(info);
                }
            }
            if let Some(err) = self.check_backoff(&gate_key, &route, false) {
                tracing::debug!(
                    platform = room.platform,
                    room = %room.room_key,
                    retry_after = err.retry_after(),
                    "房间信息仍在失败冷却中，直接返回"
                );
                drop(guard);
                return Err(err);
            }
            self.wait_turn(&gate_key).await;

            let epoch = self
                .inner
                .lock()
                .expect("broker 状态被污染")
                .epoch_for(&room.platform);
            let cred_gen = crate::credential::generation(&room.platform);
            if !manager.current(&route) || cred_gen != crate::credential::generation(&room.platform)
            {
                drop(guard);
                continue;
            }
            if let Some(source) = replay_source {
                source.check_replay(&room.platform)?;
            }
            let session = crate::account::recovery::Session::capture(&room.platform);
            let adapter = adapter_for(&room.platform)?;
            let started = Instant::now();
            let (result, next_route) = crate::platform::http::pinned(route.clone(), async {
                adapter.room_info(room).await
            })
            .await;
            // 只采集上游明确限流。check_backoff 返回的本房本地冷却不能暂停其他房间。
            if room.platform == "huya" {
                if let Err(error) = &result {
                    self.huya_review.observe(error);
                }
            }
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let epoched = self
                .inner
                .lock()
                .expect("broker 状态被污染")
                .epoch_for(&room.platform)
                == epoch;
            let cred_current = cred_gen == crate::credential::generation(&room.platform);

            // Keep the permit across any route re-selection until this resolution finishes.
            if replay_permit.is_none()
                && session.logged_in
                && result
                    .as_ref()
                    .is_err_and(|e| crate::account::recovery::signal(&room.platform, e, false))
            {
                // Never hold a room gate or a pinned media route across account work.
                drop(guard);
                replay_permit = crate::account::recovery::recover(&room.platform, session).await;
                if replay_permit.is_some() {
                    replay_source = Some(session);
                    continue;
                }
                let err = result.unwrap_err();
                if session == crate::account::recovery::Session::capture(&room.platform) {
                    let mut inner = self.inner.lock().expect("broker 状态被污染");
                    if inner.epoch_for(&room.platform) == epoch {
                        self.note_failure_on(&mut inner, &gate_key, &err, Some(&route));
                    }
                }
                return Err(err);
            }
            match result {
                Ok(info) => {
                    tracing::debug!(
                        platform = room.platform,
                        room = %room.room_key,
                        live = info.is_live,
                        elapsed_ms,
                        "房间信息请求完成"
                    );
                    if !epoched || !cred_current {
                        tracing::debug!(
                            platform = room.platform,
                            room = %room.room_key,
                            "解析期间凭据已变更，丢弃本次房间信息缓存并重取"
                        );
                        drop(guard);
                        continue;
                    }
                    let actual_route = match next_route {
                        Some(next) if manager.current(&next) => next,
                        Some(_) => {
                            drop(guard);
                            continue;
                        }
                        None => route.clone(),
                    };
                    if !manager.current(&actual_route) {
                        drop(guard);
                        continue;
                    }
                    let mut info = info;
                    let observation = self
                        .next_observation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        .wrapping_add(1);
                    attach_observation_id(&mut info, observation);
                    attach_observation_start(&mut info, started);
                    let info = Arc::new(info);
                    let mut inner = self.inner.lock().expect("broker 状态被污染");
                    if inner.epoch_for(&room.platform) != epoch
                        || cred_gen != crate::credential::generation(&room.platform)
                        || !manager.current(&actual_route)
                    {
                        drop(inner);
                        drop(guard);
                        continue;
                    }
                    if room.platform == "douyu" {
                        observe_room_live_state(&mut inner, &gate_key, info.is_live);
                    }
                    inner.failures.remove(&gate_key);
                    let route_stamp = RouteStamp::from_route(&actual_route);
                    inner.infos.insert(
                        gate_key.clone(),
                        Cached {
                            at: Instant::now(),
                            value: info.clone(),
                            route: Some(route_stamp.clone()),
                            credential_generation: Some(cred_gen),
                        },
                    );
                    inner.info_seq = inner.info_seq.wrapping_add(1);
                    let seq = inner.info_seq;
                    inner.fresh_info_results.insert(
                        gate_key.clone(),
                        FreshInfoResult {
                            seq,
                            info: info.clone(),
                            route: route_stamp,
                            credential_generation: cred_gen,
                        },
                    );
                    drop(inner);
                    drop(guard);
                    return Ok(info);
                }
                Err(err) => {
                    tracing::warn!(
                        platform = room.platform,
                        room = %room.room_key,
                        elapsed_ms,
                        error = %err,
                        "房间信息请求失败"
                    );
                    if !epoched || !cred_current {
                        tracing::debug!(
                            platform = room.platform,
                            room = %room.room_key,
                            "解析期间凭据已变更，丢弃本次房间信息失败并重取"
                        );
                        drop(guard);
                        continue;
                    }
                    let retry_route = next_route.clone();
                    let actual_route = next_route.unwrap_or_else(|| route.clone());
                    if !manager.current(&actual_route) {
                        drop(guard);
                        continue;
                    }
                    if line_switches < 1 && matches!(&err, PlatformError::Proxy(_)) {
                        if let Some(next) = retry_route {
                            line_switches += 1;
                            drop(guard);
                            forced_route = Some(next);
                            continue;
                        }
                    }
                    let mut inner = self.inner.lock().expect("broker 状态被污染");
                    if inner.epoch_for(&room.platform) == epoch && cred_current {
                        self.note_failure_on(&mut inner, &gate_key, &err, Some(&actual_route));
                    }
                    drop(inner);
                    drop(guard);
                    return Err(err);
                }
            }
        }
        Err(PlatformError::Network(
            "路由持续变化，房间信息未完成".into(),
        ))
    }

    /// 斗鱼观看地址再次使用时可能立即断开。手动重连只丢本房的观看计划，
    /// 保留录制计划、房态、画质证据和所有失败退避。
    pub(crate) fn prepare_view_retry(&self, room: &RoomRef) {
        if room.platform == "douyu" {
            let mut inner = self.inner.lock().expect("broker 状态被污染");
            inner.groups.retain(|key, _| {
                key.base.recording
                    || key.base.platform != room.platform
                    || key.base.room_key != room.room_key
            });
        }
    }

    /// 只看播侧重连时用：只丢播放地址与房间信息，保留失败计数。
    ///
    /// 用 invalidate 会把共享的失败退避也清掉：看视频断一次线，录制侧的
    /// 限流保护就没了，监控会立刻再去打接口（A5）。
    pub fn invalidate_address(&self, room: &RoomRef) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        drop_address_cache(&mut inner, room);
        tracing::debug!(platform = room.platform, room = %room.room_key, "已失效地址缓存（保留失败冷却）");
    }

    /// 房间状态变化（下播 / 手动刷新）时主动失效缓存。
    /// 只清理网络类冷却；平台限流、风控与 Retry-After 必须保留。
    pub fn invalidate(&self, room: &RoomRef) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        drop_address_cache(&mut inner, room);
        let gate_key = room_gate(room);
        clear_douyu_evidence_for_gate(&mut inner, &gate_key);
        inner.douyu_last_applied_request.remove(&gate_key);
        if room.platform == "douyu" {
            bump_live_session(&mut inner, &gate_key);
        }
        if inner
            .failures
            .get(&gate_key)
            .is_some_and(|failure| failure.kind == FailureKind::Network)
        {
            inner.failures.remove(&gate_key);
        }
        tracing::debug!(platform = room.platform, room = %room.room_key, "已失效地址缓存与网络冷却（保留平台限流）");
    }

    /// 账号凭据变更（登录 / 退出 / 换号）后清空所有取流缓存。
    ///
    /// 候选地址里带着按登录态算出的画质，缓存 60 秒；不清的话，用户刚登录
    /// 仍可能按游客档位开录，直到下一次监控刷新。失败的冷却保留，避免把
    /// 一次凭据变更当成放行限流的理由。
    #[cfg(test)]
    pub fn clear_groups(&self) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        inner.groups.clear();
        inner.infos.clear();
        inner.fresh_info_results.clear();
        inner.douyu_evidence.clear();
        inner.douyu_last_applied_request.clear();
        inner.epoch = inner.epoch.wrapping_add(1);
        tracing::debug!("账号凭据变更，已清空取流与房间信息缓存");
    }

    /// 房间被移除后清理该房间在 broker 侧的全部缓存与冷却状态（F-63.3）。
    ///
    /// 只清目标房间的 `groups` / `infos` / `failures` / `gates`；
    /// 在途闸门仍被请求持有时保留共享项，避免换成新锁打破互斥。
    pub fn purge_room(&self, platform: &str, room_key: &str) {
        let gate_key = format!("{platform}:{room_key}");
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        inner
            .groups
            .retain(|key, _| !(key.base.platform == platform && key.base.room_key == room_key));
        inner.group_inflight.retain(|key, weak| {
            !(key.base.platform == platform && key.base.room_key == room_key)
                || weak.strong_count() > 0
        });
        inner.infos.remove(&gate_key);
        inner.fresh_info_results.remove(&gate_key);
        let scene = inner.recording_scenes.entry(gate_key.clone()).or_insert(0);
        *scene = scene.wrapping_add(1).max(1);
        inner
            .info_inflight
            .retain(|key, weak| key != &gate_key || weak.strong_count() > 0);
        inner.gates.remove(&gate_key);
        inner.failures.remove(&gate_key);
        clear_douyu_evidence_for_gate(&mut inner, &gate_key);
        inner.douyu_last_applied_request.remove(&gate_key);
        // 保留推进后的场次代次：清理前发出的在途请求返回时必须识别为过期，
        // 不能因默认值相同而重新命中或回写新状态。
        bump_live_session(&mut inner, &gate_key);
        inner.offline_rooms.remove(&gate_key);
        tracing::debug!(platform, room_key, "已清理房间流缓存");
    }

    /// 仅清空单个平台的取流与房间信息缓存，不影响其他三个平台的预热缓存。
    pub fn clear_platform_groups(&self, platform: &str) {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let prefix = format!("{platform}:");
        inner.groups.retain(|key, _| key.base.platform != platform);
        inner.infos.retain(|key, _| !key.starts_with(&prefix));
        inner
            .fresh_info_results
            .retain(|key, _| !key.starts_with(&prefix));
        inner
            .douyu_evidence
            .retain(|key, _| !key.gate_key.starts_with(&prefix));
        inner
            .douyu_last_applied_request
            .retain(|key, _| !key.starts_with(&prefix));
        let live_keys: Vec<String> = inner
            .live_sessions
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in live_keys {
            bump_live_session(&mut inner, &key);
        }
        let entry = inner
            .platform_epochs
            .entry(platform.to_string())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        tracing::debug!(platform, "平台凭据变更，已清空该平台取流与房间信息缓存");
    }

    fn cached_routed_plan(
        &self,
        room: &RoomRef,
        qn: u32,
        manager: &crate::proxy::ProxyManager,
    ) -> Option<RoutedPlan> {
        let recording = crate::platform::recording_selection();
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let scene = if recording {
            inner
                .recording_scenes
                .get(&room_gate(room))
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let mut base = StreamKey::new(room, qn);
        base.recording_scene = if recording { scene } else { 0 };
        let mut stale = Vec::new();
        let mut hit = None;
        for (key, cached) in inner.groups.iter() {
            if key.base != base {
                continue;
            }
            if cached.at.elapsed() > GROUPS_TTL {
                stale.push(key.clone());
                continue;
            }
            let routed = cached.value.as_ref();
            if routed.credential_generation != base.credential_generation
                || (room.platform == "soop"
                    && !crate::platform::soop::access::can_reuse(
                        &room.room_key,
                        &routed.plan,
                        recording,
                        cached.at,
                    ))
                || !manager.current(&routed.route)
                || !cached_plan_still_valid(&routed.plan, &routed.route, manager)
            {
                stale.push(key.clone());
                continue;
            }
            hit = Some(routed.clone());
            break;
        }
        for key in stale {
            inner.groups.remove(&key);
        }
        let routed = hit?;
        purge_expired_douyu_evidence(&mut inner);
        let evidence =
            lookup_douyu_evidence(&inner, room, &routed.route, routed.credential_generation);
        Some(overlay_douyu_evidence(
            routed,
            evidence.as_ref(),
            &room.platform,
        ))
    }

    fn cached_info_for(
        &self,
        gate_key: &str,
        route: &Route,
        manager: &crate::proxy::ProxyManager,
    ) -> Option<Arc<RoomInfo>> {
        let inner = self.inner.lock().expect("broker 状态被污染");
        let cached = inner.infos.get(gate_key)?;
        if cached.at.elapsed() > INFO_TTL || !manager.current(route) {
            return None;
        }
        if cached.route.as_ref() != Some(&RouteStamp::from_route(route)) {
            return None;
        }
        cached.value.extra.get(OBSERVATION_FIELD)?;
        (cached.credential_generation == Some(crate::credential::generation(&route.platform)))
            .then(|| cached.value.clone())
    }

    fn group_gate(&self, key: &PlanKey) -> Arc<AsyncMutex<()>> {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        share_gate(&mut inner.group_inflight, key.clone())
    }

    fn info_gate(&self, gate_key: &str) -> Arc<AsyncMutex<()>> {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        share_gate(&mut inner.info_inflight, gate_key.to_owned())
    }

    /// 保留给旧测试与诊断的冷却查询：不区分出口，只看该房间是否仍处冷却。
    #[cfg(test)]
    fn backoff_error(&self, gate_key: &str) -> Option<PlatformError> {
        let inner = self.inner.lock().expect("broker 状态被污染");
        cooldown_error(inner.failures.get(gate_key)?, Instant::now())
    }

    fn check_backoff(
        &self,
        gate_key: &str,
        route: &Route,
        bypass_network: bool,
    ) -> Option<PlatformError> {
        let mut inner = self.inner.lock().expect("broker 状态被污染");
        let now = Instant::now();
        let current_generation = crate::credential::generation(&route.platform);
        let (expired, kind, stale_scope) = {
            let failure = inner.failures.get(gate_key)?;
            let stale = if failure.kind == FailureKind::Network {
                let cred_stale = failure
                    .credential_generation
                    .is_some_and(|generation| generation != current_generation);
                let route_stale = failure.route.as_ref().is_some_and(|stored| {
                    stored.platform != route.platform
                        || stored.endpoint != route.endpoint
                        || stored.direct != route.direct
                        || (stored.purpose == route.purpose && stored.revision != route.revision)
                });
                cred_stale || route_stale
            } else {
                false
            };
            (now >= failure.until, failure.kind, stale)
        };
        if expired || stale_scope {
            // 冷却到期、出口/范围版本或凭据变化后，旧网络失败不再适用；平台限流保留。
            inner.failures.remove(gate_key);
            return None;
        }
        if kind == FailureKind::Network && bypass_network {
            return None;
        }
        let failure = inner.failures.get(gate_key)?;
        cooldown_error(failure, now)
    }

    async fn wait_turn(&self, gate_key: &str) {
        let wait = {
            let mut inner = self.inner.lock().expect("broker 状态被污染");
            reserve_turn(&mut inner.gates, gate_key, Instant::now())
        };
        tokio::time::sleep(wait).await;
    }

    #[cfg(test)]
    fn note_failure(&self, inner: &mut Inner, gate_key: &str, err: &PlatformError) {
        self.note_failure_on(inner, gate_key, err, None);
    }

    fn note_failure_on(
        &self,
        inner: &mut Inner,
        gate_key: &str,
        err: &PlatformError,
        route: Option<&Route>,
    ) {
        if !should_backoff(err) {
            return;
        }
        let kind = if err.prevents_alternate() {
            FailureKind::RateLimit
        } else {
            FailureKind::Network
        };
        let attempts = inner
            .failures
            .get(gate_key)
            .filter(|failure| failure.kind == kind)
            .map(|failure| failure.attempts + 1)
            .unwrap_or(1);
        let base = backoff(attempts);
        let delay = err
            .retry_after()
            .map(Duration::from_secs)
            .map(|ra| {
                if matches!(err, PlatformError::UpstreamRateLimited { .. }) {
                    ra
                } else {
                    ra.clamp(base, Duration::from_secs(600))
                }
            })
            .unwrap_or(base);
        inner.failures.insert(
            gate_key.to_string(),
            Failure {
                attempts,
                until: Instant::now() + delay,
                kind,
                route: route.map(RouteStamp::from_route),
                credential_generation: route
                    .map(|route| crate::credential::generation(&route.platform)),
            },
        );
        tracing::warn!(room = %gate_key, attempts, delay_secs = delay.as_secs(), error = %err, "平台请求失败，进入冷却");
    }
}

fn candidate_target(candidate: &crate::platform::StreamCandidate) -> Option<Target> {
    let raw = candidate.url.as_deref()?;
    let parsed = url::Url::parse(raw).ok()?;
    Target::from_url(&parsed)
}

/// 缓存命中时重新核对所有候选的当前媒体策略，确保受限目标、临时直连或切回代理后不会复用旧出口计划。
fn cached_plan_still_valid(
    plan: &StreamPlan,
    route: &Route,
    manager: &crate::proxy::ProxyManager,
) -> bool {
    if !manager.current(route) {
        return false;
    }
    let temp_direct_context = route.direct && route.endpoint.is_some();
    let mut saw_candidate = false;
    for candidate in plan.groups.iter().flat_map(|group| &group.candidates) {
        let Some(raw) = candidate.url.as_deref() else {
            continue;
        };
        saw_candidate = true;
        let Some(target) = candidate_target(candidate) else {
            return false;
        };
        if raw.is_empty() {
            return false;
        }
        if temp_direct_context {
            if manager.check_target(route, &target).is_err() {
                return false;
            }
            let Ok(media) = manager.route(&route.platform, Purpose::Media, Some(&target)) else {
                return false;
            };
            let media_same_direct = media.direct && media.endpoint == route.endpoint;
            if route.purpose == Purpose::Media {
                // 媒体单独降级后重取的临时直连计划：媒体用途必须仍处同一临时直连。
                if !media_same_direct || manager.check_target(&media, &target).is_err() {
                    return false;
                }
            } else if media_same_direct && manager.check_target(&media, &target).is_err() {
                return false;
            }
            continue;
        }
        let Ok(media) = manager.route(&route.platform, Purpose::Media, Some(&target)) else {
            return false;
        };
        if manager.check_target(&media, &target).is_err() {
            return false;
        }
        if media.direct != route.direct || media.endpoint != route.endpoint {
            return false;
        }
    }
    !saw_candidate || manager.current(route)
}

enum CandidateDecision {
    Keep(Route),
    Refetch(Route),
    Blocked(Blocked),
    Drop,
}

fn decide_candidate(
    platform: &str,
    target: &Target,
    fetch_route: &Route,
    fetch_is_temp_direct: bool,
    manager: &crate::proxy::ProxyManager,
) -> CandidateDecision {
    if fetch_is_temp_direct {
        // 取流 API 已经通过临时直连（或媒体降级后的同出口上下文）取得，
        // 下载必须沿用同一出口；受限/配置暂停仍以 check_target 为准。
        if let Err(blocked) = manager.check_target(fetch_route, target) {
            return CandidateDecision::Blocked(blocked);
        }
        match manager.route(platform, Purpose::Media, Some(target)) {
            Err(blocked) => CandidateDecision::Blocked(blocked),
            Ok(media) => {
                if media.direct && media.endpoint == fetch_route.endpoint && manager.current(&media)
                {
                    CandidateDecision::Keep(media)
                } else {
                    CandidateDecision::Keep(fetch_route.clone())
                }
            }
        }
    } else {
        let media = match manager.route(platform, Purpose::Media, Some(target)) {
            Ok(route) => route,
            Err(blocked) => return CandidateDecision::Blocked(blocked),
        };
        if let Err(blocked) = manager.check_target(&media, target) {
            return CandidateDecision::Blocked(blocked);
        }
        let same_exit =
            media.direct == fetch_route.direct && media.endpoint == fetch_route.endpoint;
        if same_exit {
            CandidateDecision::Keep(media)
        } else if media.direct && media.endpoint.is_some() {
            // 仅媒体用途单独降级：本轮必须用同一临时直连出口重新取流，连同签名一起更新。
            CandidateDecision::Refetch(media)
        } else {
            CandidateDecision::Drop
        }
    }
}

fn finalize_plan(
    room: &RoomRef,
    plan: StreamPlan,
    fetch_route: &Route,
    manager: &crate::proxy::ProxyManager,
) -> FinalizeOutcome {
    let platform = room.platform.as_str();
    let fetch_is_temp_direct = fetch_route.direct && fetch_route.endpoint.is_some();
    let StreamPlan {
        groups: source_groups,
        qualities,
    } = plan;

    let mut decisions: Vec<Vec<Option<CandidateDecision>>> =
        Vec::with_capacity(source_groups.len());
    let mut had_target_candidate = false;
    let mut blocked: Option<Blocked> = None;
    let mut refetch_route: Option<Route> = None;
    let mut has_keep = false;

    for group in &source_groups {
        let mut row = Vec::with_capacity(group.candidates.len());
        for candidate in &group.candidates {
            if candidate.url.is_none() {
                row.push(None);
                continue;
            }
            had_target_candidate = true;
            let Some(target) = candidate_target(candidate) else {
                row.push(Some(CandidateDecision::Drop));
                continue;
            };
            let decision = decide_candidate(
                platform,
                &target,
                fetch_route,
                fetch_is_temp_direct,
                manager,
            );
            match &decision {
                CandidateDecision::Keep(_) => has_keep = true,
                CandidateDecision::Refetch(route) => {
                    if refetch_route.is_none() {
                        refetch_route = Some(route.clone());
                    }
                }
                CandidateDecision::Blocked(blocked_value) => {
                    // 优先保留需要修复配置/策略的阻断原因，便于外层直接提示修复。
                    if blocked
                        .as_ref()
                        .is_none_or(|existing| !existing.is_repair() && blocked_value.is_repair())
                    {
                        blocked = Some(blocked_value.clone());
                    }
                }
                CandidateDecision::Drop => {}
            }
            row.push(Some(decision));
        }
        decisions.push(row);
    }

    if !has_keep {
        if let Some(route) = refetch_route {
            return FinalizeOutcome::Refetch { route };
        }
        if let Some(blocked) = blocked {
            return FinalizeOutcome::Blocked(blocked);
        }
        if !had_target_candidate {
            // 没有 URL 候选的占位计划保持原样，但路由至少要能代表本次取流出口。
            let route = if fetch_route.purpose == Purpose::Media {
                fetch_route.clone()
            } else {
                manager
                    .route(platform, Purpose::Media, None)
                    .unwrap_or_else(|_| fetch_route.clone())
            };
            return FinalizeOutcome::Ready(RoutedPlan {
                plan: Arc::new(StreamPlan {
                    groups: source_groups,
                    qualities,
                }),
                credential_generation: crate::credential::generation(platform),
                route,
            });
        }
        // 候选全是非法媒体地址等无法路由的情况：返回空计划让调用方按“没有可用线路”处理。
        return FinalizeOutcome::Ready(RoutedPlan {
            plan: Arc::new(StreamPlan {
                groups: Vec::new(),
                qualities,
            }),
            credential_generation: crate::credential::generation(platform),
            route: fetch_route.clone(),
        });
    }

    let mut chosen_route: Option<Route> = None;
    let mut kept_groups = Vec::with_capacity(source_groups.len());
    for (group, row) in source_groups.into_iter().zip(decisions) {
        let mut candidates = Vec::with_capacity(group.candidates.len());
        for (candidate, decision) in group.candidates.into_iter().zip(row) {
            match decision {
                None => candidates.push(candidate),
                Some(CandidateDecision::Keep(route)) => {
                    // 优先使用 Purpose::Media 的路线快照；没有时退回取流时的同出口路线。
                    if chosen_route.is_none()
                        || (chosen_route.as_ref().is_some_and(|current| {
                            current.purpose != Purpose::Media && route.purpose == Purpose::Media
                        }))
                    {
                        chosen_route = Some(route);
                    }
                    candidates.push(candidate);
                }
                Some(_) => {}
            }
        }
        if !candidates.is_empty() {
            kept_groups.push(crate::platform::StreamGroup {
                name: group.name,
                priority: group.priority,
                candidates,
            });
        }
    }
    let route = chosen_route.unwrap_or_else(|| fetch_route.clone());
    let credential_generation = crate::credential::generation(platform);
    if !manager.current(&route) {
        // 路线在筛选期间失效：按当前策略再解析一次（调用方循环有上限）。
        return match manager.route(platform, Purpose::Stream, None) {
            Ok(current) => FinalizeOutcome::Refetch { route: current },
            Err(blocked) => FinalizeOutcome::Blocked(blocked),
        };
    }
    FinalizeOutcome::Ready(RoutedPlan {
        plan: Arc::new(StreamPlan {
            groups: kept_groups,
            qualities,
        }),
        route,
        credential_generation,
    })
}

fn reserve_turn(gates: &mut HashMap<String, Instant>, key: &str, now: Instant) -> Duration {
    let next = gates
        .entry(key.to_owned())
        .and_modify(|last| *last = (*last + MIN_INTERVAL).max(now))
        .or_insert(now);
    next.saturating_duration_since(now)
}

fn share_gate<K: std::hash::Hash + Eq>(
    map: &mut HashMap<K, std::sync::Weak<AsyncMutex<()>>>,
    key: K,
) -> Arc<AsyncMutex<()>> {
    if let Some(existing) = map.get(&key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    map.retain(|_, weak| weak.strong_count() > 0);
    let gate = Arc::new(AsyncMutex::new(()));
    map.insert(key, Arc::downgrade(&gate));
    gate
}

fn cooldown_error(failure: &Failure, now: Instant) -> Option<PlatformError> {
    if now >= failure.until {
        return None;
    }
    let wait = failure.until.saturating_duration_since(now);
    Some(PlatformError::Throttled {
        retry_after: wait.as_secs().max(1),
    })
}

/// 与 PlatformError::is_throttle 共用一套判定，避免 broker 与监控对同一个
/// 错误码一个退避、一个不退避。
fn should_backoff(err: &PlatformError) -> bool {
    // 缺少房间密码或错密应终止本轮选流，但不代表平台限流。
    // 旧密码由 SOOP 授权层锁止，不能让录制冷却拦住用户更正后的房态复核。
    if crate::platform::soop::access::is_restriction(err.code())
        && !matches!(err, PlatformError::Upstream { code: -610, .. })
    {
        return false;
    }
    err.is_throttle() || (crate::platform::recording_selection() && err.prevents_alternate())
}

fn backoff(attempts: u32) -> Duration {
    let factor = 2u32.saturating_pow(attempts.saturating_sub(1).min(4));
    (BACKOFF_BASE * factor).min(BACKOFF_MAX)
}

/// 同一批计划内准备受控媒体的最大候选尝试数；只针对候选级拒绝/不兼容切换下一条。
pub const MEDIA_CANDIDATE_MAX_ATTEMPTS: usize = 5;
/// 同一批候选尝试的总时间预算，避免逐条 prepare 无限拖延。
pub const MEDIA_CANDIDATE_BUDGET: Duration = Duration::from_secs(20);
/// 单候选共享预读超时（小于 [`MEDIA_CANDIDATE_BUDGET`]），保证 A 挂死时 B 仍有同轮预算。
pub const SHARE_PREPARE_TIMEOUT: Duration = Duration::from_secs(8);

/// 成功准备好的候选与命中线路；`group` 只是选中的线路分组，业务使用其名称与（首次命中时的）原始元数据。
pub struct PreparedMediaCandidate<T> {
    pub candidate: StreamCandidate,
    pub group: StreamGroup,
    pub value: T,
}

fn media_candidate_stale_error() -> crate::error::AppError {
    crate::error::AppError::Platform {
        code: "proxy_stale",
        message: crate::i18n::text(
            "取流线路已失效，需要重新取流",
            "The media route changed; a new stream request is required.",
        )
        .to_owned(),
    }
}

pub(crate) fn media_candidate_timeout_error() -> crate::error::AppError {
    crate::error::AppError::Platform {
        code: "media_timeout",
        message: crate::i18n::text(
            "媒体线路准备超时，请稍后重试",
            "Preparing the media route timed out. Try again shortly.",
        )
        .to_owned(),
    }
}

/// 实际起播阶段（如预读成功后 FFmpeg 的 Range 重取）出现这些候选级失败时，
/// 可在同一路由的剩余合规候选内继续有界尝试；配置/双路/路由失效不在此列。
pub fn is_candidate_start_failure(code: &str) -> bool {
    matches!(
        code,
        "proxy_restricted"
            | "media_incompatible"
            | "media_upstream"
            | "media_start_failed"
            | "proxy_retry"
    )
}

/// 准备阶段（含轻量/共享预读）出现候选级失败（[`is_candidate_start_failure`]）或单候选超时时，
/// 允许在同一路由与剩余预算内切换下一个合规候选；代理配置/双路不可用/路由失效/
/// TLS 校验失败、本地繁忙与 401/403/412/429 限流冷却（platform_throttled）绝不换候选。
pub fn should_retry_prepare_candidate(code: Option<&str>, has_budget: bool) -> bool {
    has_budget && code.is_some_and(|raw| raw == "media_timeout" || is_candidate_start_failure(raw))
}

/// 比较候选准备阶段失败码的保留优先级（复用 [`failure_priority`]），避免后续低优先级
/// 错误（如超时或临时传输失败）覆盖先前的代理受限或明确上游错误。
pub fn candidate_failure_priority(code: &str) -> u8 {
    match code {
        "media_timeout" => 1,
        other => failure_priority(other),
    }
}

fn candidate_failure_message(code: &str) -> String {
    match code {
        "proxy_restricted" => crate::i18n::text(
            "代理限制了该媒体目标",
            "The proxy is blocking this media target.",
        ),
        "media_incompatible" => crate::i18n::text(
            "媒体线路不兼容或目标不在允许范围",
            "The media route is incompatible or the target is not allowed.",
        ),
        "media_upstream" => {
            crate::i18n::text("媒体源返回错误", "The media source returned an error.")
        }
        "media_start_failed" => crate::i18n::text(
            "媒体起播失败，未产生有效媒体",
            "The media failed to start and produced no valid media.",
        ),
        "proxy_retry" => crate::i18n::text(
            "媒体传输暂时失败，需要重新取流",
            "The media transfer failed temporarily; a new stream request is required.",
        ),
        _ => crate::i18n::text("媒体线路不可用", "The media route is unavailable."),
    }
    .to_owned()
}

fn candidate_quality_key(candidate: &StreamCandidate) -> String {
    candidate
        .attrs
        .get("qn")
        .filter(|qn| !qn.is_empty())
        .cloned()
        .unwrap_or_else(|| candidate.name.clone())
}

fn failure_priority(code: &str) -> u8 {
    match code {
        "proxy_restricted" => 4,
        "media_incompatible" => 3,
        "media_upstream" | "media_start_failed" => 2,
        "proxy_retry" => 1,
        _ => 0,
    }
}

/// 同一轮（同一路由快照）内跨“准备媒体输入 → 实际起播试启动”共享的候选尝试状态。
///
/// - `deadline` 与 `max_attempts` 覆盖整轮全部尝试，不因预读成功或换候选而重置；
/// - `tried` 记录已尝试 URL，后续选择自动排除，避免重复同一失败地址；
/// - `anchor_quality` 记录最近一次预读成功的画质，后续优先挑同画质剩余候选；
/// - `last_error` 保留候选级错误并在耗尽时返回，拒绝优先于不兼容，媒体不兼容优先于临时传输失败。
pub struct MediaCandidateRun {
    pub(crate) target: Option<u32>,
    pub(crate) supplemental: Vec<u32>,
    // 录制轮内的线路尝试记录，最多五项，观看不参与。
    pub(crate) recording_lines: Vec<(u32, String)>,
    deadline: tokio::time::Instant,
    max_attempts: usize,
    tried: HashSet<String>,
    attempts: usize,
    anchor_quality: Option<String>,
    last_error: Option<(&'static str, String)>,
}

impl Default for MediaCandidateRun {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaCandidateRun {
    pub fn new() -> Self {
        Self::with_limits(MEDIA_CANDIDATE_MAX_ATTEMPTS, MEDIA_CANDIDATE_BUDGET)
    }

    pub(crate) fn with_limits(max_attempts: usize, budget: Duration) -> Self {
        Self {
            target: None,
            supplemental: Vec::new(),
            recording_lines: Vec::new(),
            deadline: tokio::time::Instant::now() + budget,
            max_attempts,
            tried: HashSet::new(),
            attempts: 0,
            anchor_quality: None,
            last_error: None,
        }
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
    pub(crate) fn available(&self, groups: &[StreamGroup]) -> Vec<StreamGroup> {
        self.remaining_groups(groups, None)
    }
    pub(crate) fn has_budget(&self) -> bool {
        self.attempts < self.max_attempts && tokio::time::Instant::now() < self.deadline
    }
    pub(crate) fn can_supplement(&self) -> bool {
        self.has_budget() && self.supplemental.len() < 2
    }
    pub(crate) fn reselect(&mut self) {
        self.anchor_quality = None;
    }

    #[cfg(test)]
    fn attempts(&self) -> usize {
        self.attempts
    }

    /// 记录实际起播失败（在已成功 `prepare_next` 之后），供下一次 `prepare_next` 继续剩余候选。
    pub fn record_start_failure(&mut self, code: &'static str) {
        if !is_candidate_start_failure(code) {
            return;
        }
        self.record_candidate_error(code, candidate_failure_message(code));
    }

    fn record_candidate_error(&mut self, code: &'static str, message: String) {
        let replace = match &self.last_error {
            None => true,
            Some((current, _)) => failure_priority(code) >= failure_priority(current),
        };
        if replace {
            self.last_error = Some((code, message));
        }
    }

    fn retained_error(&self) -> Option<crate::error::AppError> {
        self.last_error
            .as_ref()
            .map(|(code, message)| crate::error::AppError::Platform {
                code,
                message: message.clone(),
            })
    }

    fn remaining_groups(&self, groups: &[StreamGroup], quality: Option<&str>) -> Vec<StreamGroup> {
        groups
            .iter()
            .filter_map(|group| {
                let candidates: Vec<StreamCandidate> = group
                    .candidates
                    .iter()
                    .filter(|candidate| {
                        let Some(url) = candidate
                            .url
                            .as_deref()
                            .map(str::trim)
                            .filter(|url| !url.is_empty())
                        else {
                            return false;
                        };
                        !self.tried.contains(url)
                            && quality.is_none_or(|want| candidate_quality_key(candidate) == want)
                    })
                    .cloned()
                    .collect();
                (!candidates.is_empty()).then(|| StreamGroup {
                    name: group.name.clone(),
                    priority: group.priority,
                    candidates,
                })
            })
            .collect()
    }

    /// 在已筛选的同一路由计划内准备下一个候选；可在一次成功预读后的实际起播失败后再次调用。
    pub async fn prepare_next<T, S, P, Fut>(
        &mut self,
        routed: &RoutedPlan,
        select: S,
        prepare: P,
    ) -> Result<Option<PreparedMediaCandidate<T>>, crate::error::AppError>
    where
        S: FnMut(&[StreamGroup]) -> Option<(StreamCandidate, StreamGroup)>,
        P: FnMut(StreamCandidate) -> Fut,
        Fut: std::future::Future<Output = Result<T, crate::error::AppError>>,
    {
        self.prepare_next_inner(&routed.groups, || routed.current(), select, prepare)
            .await
    }

    /// 供单测隔离全局代理管理器与平台凭据代次并发修改，保留真实候选选择、预算、错误保留与超时逻辑。
    #[cfg(test)]
    pub(crate) async fn prepare_next_for_test<T, S, P, Fut>(
        &mut self,
        groups: &[StreamGroup],
        select: S,
        prepare: P,
    ) -> Result<Option<PreparedMediaCandidate<T>>, crate::error::AppError>
    where
        S: FnMut(&[StreamGroup]) -> Option<(StreamCandidate, StreamGroup)>,
        P: FnMut(StreamCandidate) -> Fut,
        Fut: std::future::Future<Output = Result<T, crate::error::AppError>>,
    {
        self.prepare_next_inner(groups, || true, select, prepare)
            .await
    }

    async fn prepare_next_inner<T, S, P, Fut, C>(
        &mut self,
        groups: &[StreamGroup],
        mut is_current: C,
        mut select: S,
        mut prepare: P,
    ) -> Result<Option<PreparedMediaCandidate<T>>, crate::error::AppError>
    where
        C: FnMut() -> bool,
        S: FnMut(&[StreamGroup]) -> Option<(StreamCandidate, StreamGroup)>,
        P: FnMut(StreamCandidate) -> Fut,
        Fut: std::future::Future<Output = Result<T, crate::error::AppError>>,
    {
        loop {
            if self.attempts >= self.max_attempts {
                break;
            }
            if !is_current() {
                return Err(media_candidate_stale_error());
            }
            let mut picked = if let Some(quality) = self.anchor_quality.as_deref() {
                let preferred = self.remaining_groups(groups, Some(quality));
                if preferred.is_empty() {
                    None
                } else {
                    select(&preferred)
                }
            } else {
                None
            };
            if picked.is_none() {
                picked = if self.tried.is_empty() {
                    select(groups)
                } else {
                    select(&self.remaining_groups(groups, None))
                };
            }
            let Some((candidate, group)) = picked else {
                break;
            };
            let Some(url) = candidate
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
            else {
                return Err(crate::error::AppError::Platform {
                    code: "media_incompatible",
                    message: "流候选缺少播放地址".into(),
                });
            };
            // 同一 URL 只准备/起播一次；选择器异常重复返回旧项时立即停止，避免死循环。
            if !self.tried.insert(url) {
                break;
            }
            if tokio::time::Instant::now() >= self.deadline {
                return Err(media_candidate_timeout_error());
            }
            self.attempts += 1;
            let deadline = self.deadline;
            let err = match tokio::time::timeout_at(deadline, prepare(candidate.clone())).await {
                Err(_) => return Err(media_candidate_timeout_error()),
                Ok(Ok(value)) => {
                    if !is_current() {
                        drop(value);
                        return Err(media_candidate_stale_error());
                    }
                    self.anchor_quality = Some(candidate_quality_key(&candidate));
                    return Ok(Some(PreparedMediaCandidate {
                        candidate,
                        group,
                        value,
                    }));
                }
                Ok(Err(err)) => err,
            };
            match err.code() {
                "proxy_restricted" => {
                    let code = "proxy_restricted";
                    self.record_candidate_error(code, err.to_string());
                }
                "media_incompatible" => {
                    // 拒绝优先于不兼容：已有拒绝时不被后续不兼容覆盖，以便进入等待修复。
                    let code = "media_incompatible";
                    self.record_candidate_error(code, err.to_string());
                }
                _ => return Err(err),
            }
            // 录制逐地址交还选择器，换档前须先检查尚未请求的低档。
            if self.target.is_some() {
                break;
            }
        }
        match self.retained_error() {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }
}

/// 在同一份已取流计划里按调用方选择器依次准备候选。
///
/// - 所有尝试共用同一个 `routed.route`，不重新取流、不换出口、不重新请求签名。
/// - 选择器收到去掉已尝试 URL 后的剩余候选，因此沿用调用方的排序、画质、编码与偏好。
/// - 只有 `proxy_restricted` / `media_incompatible` 继续下一条；两者都耗尽时优先返回拒绝，
///   其他错误原样返回。计划失效返回 `proxy_stale`，本地超时返回普通错误 `media_timeout`。
#[cfg(test)]
async fn prepare_media_candidate_inner<T, S, P, Fut, C>(
    groups: &[StreamGroup],
    max_attempts: usize,
    budget: Duration,
    is_current: C,
    select: S,
    prepare: P,
) -> Result<Option<PreparedMediaCandidate<T>>, crate::error::AppError>
where
    C: FnMut() -> bool,
    S: FnMut(&[StreamGroup]) -> Option<(StreamCandidate, StreamGroup)>,
    P: FnMut(StreamCandidate) -> Fut,
    Fut: std::future::Future<Output = Result<T, crate::error::AppError>>,
{
    let mut run = MediaCandidateRun::with_limits(max_attempts, budget);
    run.prepare_next_inner(groups, is_current, select, prepare)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(platform: &str, key: &str) -> RoomRef {
        RoomRef {
            platform: platform.to_string(),
            room_key: key.to_string(),
            canonical_url: String::new(),
            input: String::new(),
        }
    }

    fn info(extra: serde_json::Value) -> RoomInfo {
        RoomInfo {
            host_name: "主播".into(),
            room_name: "房间".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: Some(1),
            online: None,
            stable_id: None,
            extra,
        }
    }

    #[test]
    fn soop_replay_does_not_inline_http_state_into_the_recording_stack() {
        // This future is nested in the desktop command, recording and retry
        // futures. Embedding the SOOP HTTP chain here overflowed a Tokio worker
        // on manual start during a pending account check.
        let broker = StreamBroker::new();
        let room = room("soop", "testroom");
        let request = broker.media_plan(&room, 360, true);
        let bytes = std::mem::size_of_val(&request);
        assert!(bytes < 16 * 1024, "media_plan future grew to {bytes} bytes");
    }

    #[test]
    fn changing_credentials_rekeys_only_the_affected_platform_plans() {
        let mut a = room("test-p1-platform-a", "123");
        let mut b = room("test-p1-platform-b", "123");
        let first = StreamKey::new(&a, 100);
        let other = StreamKey::new(&b, 100);
        crate::credential::set(&a.platform, "fixture=first");
        assert_ne!(StreamKey::new(&a, 100), first);
        assert_eq!(StreamKey::new(&b, 100), other);
        crate::credential::remove(&a.platform);
        let removed = StreamKey::new(&a, 100);
        assert_ne!(removed, first);
        b.room_key = "123".into();
        a.platform = b.platform;
        assert_eq!(StreamKey::new(&a, 100), other);
    }

    #[test]
    fn route_stamp_tracks_scope_version_and_actual_exit() {
        let base = RouteStamp {
            platform: "bilibili".into(),
            purpose: Purpose::Stream,
            endpoint: Some("http://127.0.0.1:7890".into()),
            direct: false,
            revision: 1,
        };
        let mut changed_revision = base.clone();
        changed_revision.revision = 2;
        assert_ne!(base, changed_revision);
        let mut changed_exit = base.clone();
        changed_exit.direct = true;
        assert_ne!(base, changed_exit);
        let mut changed_endpoint = base.clone();
        changed_endpoint.endpoint = Some("http://127.0.0.1:7891".into());
        assert_ne!(base, changed_endpoint);
        let mut changed_purpose = base.clone();
        changed_purpose.purpose = Purpose::Media;
        assert_ne!(base, changed_purpose);
    }

    #[test]
    fn simultaneous_turns_reserve_distinct_deadlines() {
        let mut gates = HashMap::new();
        let now = Instant::now();
        assert_eq!(reserve_turn(&mut gates, "same", now), Duration::ZERO);
        assert_eq!(reserve_turn(&mut gates, "same", now), MIN_INTERVAL);
        assert_eq!(reserve_turn(&mut gates, "same", now), 2 * MIN_INTERVAL);
        assert_eq!(reserve_turn(&mut gates, "other", now), Duration::ZERO);
    }

    #[test]
    fn gate_is_shared_until_last_waiter_drops() {
        let broker = StreamBroker::new();
        let first = broker.info_gate("a");
        let waiting = broker.info_gate("a");
        drop(first);
        assert!(Arc::ptr_eq(&waiting, &broker.info_gate("a")));
        drop(waiting);
        let _other = broker.info_gate("b");
        assert_eq!(broker.inner.lock().unwrap().info_inflight.len(), 1);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(1), Duration::from_secs(5));
        assert_eq!(backoff(2), Duration::from_secs(10));
        assert_eq!(backoff(3), Duration::from_secs(20));
        assert_eq!(backoff(9), BACKOFF_MAX);
    }

    #[test]
    fn only_transient_errors_backoff() {
        assert!(should_backoff(&PlatformError::Network("x".into())));
        assert!(should_backoff(&PlatformError::Upstream {
            code: -352,
            message: String::new()
        }));
        assert!(!should_backoff(&PlatformError::NotLive));
        assert!(!should_backoff(&PlatformError::RoomNotFound("1".into())));
    }

    #[tokio::test]
    async fn soop_password_prompt_does_not_block_corrected_grant() {
        crate::platform::for_recording(async {
            for code in [-605, -607] {
                let err = PlatformError::Upstream {
                    code,
                    message: String::new(),
                };
                assert!(err.prevents_alternate());
                assert!(!should_backoff(&err));
            }
            for code in [403, 429, -610] {
                assert!(should_backoff(&PlatformError::Upstream {
                    code,
                    message: String::new()
                }));
            }
        })
        .await;
    }

    #[test]
    fn cooldown_reports_retry_after_instead_of_a_fake_network_error() {
        let now = Instant::now();
        let failure = Failure {
            attempts: 2,
            until: now + Duration::from_secs(7),
            kind: FailureKind::RateLimit,
            route: None,
            credential_generation: None,
        };
        let err = cooldown_error(&failure, now).expect("冷却期内应返回错误");
        assert_eq!(err.retry_after(), Some(7));
        assert_eq!(err.code(), "platform_throttled");
        assert!(cooldown_error(&failure, now + Duration::from_secs(8)).is_none());
    }

    #[test]
    fn room_gate_ignores_quality() {
        let room = room("bilibili", "545068");
        assert_eq!(room_gate(&room), "bilibili:545068");
        assert_eq!(StreamKey::new(&room, 10000).room_key, "545068");
    }

    #[test]
    fn douyin_probe_deadline_exposes_only_active_room_network_failures() {
        let broker = StreamBroker::new();
        let reference = room("douyin", "probe-before-live");
        let key = room_gate(&reference);
        let probe = Route::new("douyin", Purpose::Room, None, true, 1, None);
        let stream = Route::new("douyin", Purpose::Stream, None, true, 1, None);
        let network = PlatformError::Network("timeout".into());
        let fail = |route: &Route, error: &PlatformError| {
            let mut inner = broker.inner.lock().unwrap();
            inner.failures.clear();
            broker.note_failure_on(&mut inner, &key, error, Some(route));
            inner.failures[&key].until
        };
        assert!(broker.room_network_deadline(&reference).is_none());
        let deadline = fail(&probe, &network);
        assert_eq!(broker.room_network_deadline(&reference), Some(deadline));
        assert!(broker.check_backoff(&key, &stream, false).is_some());
        assert!(broker
            .room_network_deadline(&room("douyin", "other"))
            .is_none());
        broker
            .inner
            .lock()
            .unwrap()
            .failures
            .get_mut(&key)
            .unwrap()
            .until = Instant::now();
        assert!(broker.room_network_deadline(&reference).is_none());
        assert!(broker.check_backoff(&key, &stream, false).is_none());
        fail(&stream, &network);
        assert!(broker.room_network_deadline(&reference).is_none());
        fail(
            &probe,
            &PlatformError::UpstreamRateLimited {
                platform: "抖音",
                retry_after: 90,
            },
        );
        assert!(broker.room_network_deadline(&reference).is_none());
        assert!(broker.check_backoff(&key, &stream, true).is_some());
    }

    #[test]
    fn invalidate_clears_network_cooldown_but_keeps_platform_rate_limit() {
        let broker = StreamBroker::new();
        let network_room = room("douyu", "9999");
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            broker.note_failure(
                &mut inner,
                &room_gate(&network_room),
                &PlatformError::Network("x".into()),
            );
        }
        assert!(broker.backoff_error(&room_gate(&network_room)).is_some());
        broker.invalidate(&network_room);
        assert!(broker.backoff_error(&room_gate(&network_room)).is_none());

        let limited_room = room("douyu", "8888");
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            broker.note_failure(
                &mut inner,
                &room_gate(&limited_room),
                &PlatformError::Throttled { retry_after: 45 },
            );
        }
        broker.invalidate(&limited_room);
        let kept = broker
            .backoff_error(&room_gate(&limited_room))
            .expect("平台限流冷却不得被刷新或换线清掉");
        assert!(kept.retry_after().is_some());
    }

    #[test]
    fn dropping_address_cache_keeps_cooldown_and_observation_field() {
        let broker = StreamBroker::new();
        let room = room("douyu", "9999");
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            broker.note_failure(
                &mut inner,
                &room_gate(&room),
                &PlatformError::Network("x".into()),
            );
            inner.infos.insert(
                room_gate(&room),
                Cached {
                    at: Instant::now(),
                    value: Arc::new(info(serde_json::Value::Null)),
                    route: None,
                    credential_generation: None,
                },
            );
        }
        broker.invalidate_address(&room);
        let inner = broker.inner.lock().expect("broker 状态被污染");
        assert!(!inner.infos.contains_key(&room_gate(&room)));
        assert!(!inner.failures.is_empty());
    }

    #[test]
    fn manual_douyu_retry_only_evicts_that_view_plan_and_keeps_cooldown() {
        let broker = StreamBroker::new();
        let target = room("douyu", "9999");
        let other = room("douyu", "8888");
        let huya = room("huya", "9999");
        {
            let mut inner = broker.inner.lock().unwrap();
            for (room, recording) in [
                (&target, false),
                (&target, true),
                (&other, false),
                (&huya, false),
            ] {
                let route = Route::new(&room.platform, Purpose::Stream, None, true, 1, None);
                let mut key = PlanKey::for_scene(room, 10_000, &route, 0);
                key.base.recording = recording;
                inner.groups.insert(
                    key,
                    Cached {
                        at: Instant::now(),
                        value: Arc::new(RoutedPlan::for_test(
                            StreamPlan {
                                groups: vec![],
                                qualities: vec![],
                            },
                            route,
                        )),
                        route: None,
                        credential_generation: None,
                    },
                );
            }
            broker.note_failure(
                &mut inner,
                &room_gate(&target),
                &PlatformError::Throttled { retry_after: 45 },
            );
        }
        broker.prepare_view_retry(&huya);
        assert_eq!(broker.inner.lock().unwrap().groups.len(), 4);
        broker.prepare_view_retry(&target);
        let inner = broker.inner.lock().unwrap();
        assert_eq!(inner.groups.len(), 3);
        assert!(!inner
            .groups
            .keys()
            .any(|k| k.base.platform == "douyu" && k.base.room_key == "9999" && !k.base.recording));
        assert!(inner.failures.contains_key(&room_gate(&target)));
    }

    #[test]
    fn new_scene_evicts_recording_plan_only_and_keeps_cooldown_controls() {
        let broker = StreamBroker::new();
        let target = room("bilibili", "300");
        let other = room("bilibili", "301");
        let route = Route::new("bilibili", Purpose::Stream, None, true, 1, None);
        let stamp = RouteStamp::from_route(&route);
        let plan = Arc::new(RoutedPlan {
            plan: Arc::new(StreamPlan {
                groups: Vec::new(),
                qualities: Vec::new(),
            }),
            route: route.clone(),
            credential_generation: crate::credential::generation("bilibili"),
        });
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            for (recording, room_ref) in [((true), &target), (false, &target), (true, &other)] {
                let key = PlanKey {
                    base: StreamKey {
                        recording,
                        platform: room_ref.platform.clone(),
                        room_key: room_ref.room_key.clone(),
                        qn: 10_000,
                        credential_generation: crate::credential::generation("bilibili"),
                        recording_scene: 0,
                    },
                    route: stamp.clone(),
                };
                inner.groups.insert(
                    key,
                    Cached {
                        at: Instant::now(),
                        value: plan.clone(),
                        route: Some(stamp.clone()),
                        credential_generation: None,
                    },
                );
            }
            broker.note_failure(
                &mut inner,
                &room_gate(&target),
                &PlatformError::Network("x".into()),
            );
        }
        let scene = broker.begin_recording_scene(&target);
        assert_eq!(scene, 1);
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(inner
                .groups
                .keys()
                .any(|key| { key.base.room_key == target.room_key && !key.base.recording }));
            assert!(!inner
                .groups
                .keys()
                .any(|key| { key.base.room_key == target.room_key && key.base.recording }));
            assert!(inner
                .groups
                .keys()
                .any(|key| { key.base.room_key == other.room_key && key.base.recording }));
            assert_eq!(inner.recording_scenes.get(&room_gate(&target)), Some(&1));
            assert!(inner.failures.contains_key(&room_gate(&target)));
        }
        // 新场计划键带递增代次，不会命中旧场缓存；网络冷却不因换场自动跳过，
        // 只有显式允许跳过时才不走冷却（且不会把失败清掉）。
        assert_eq!(broker.recording_scene(&room_gate(&target)), 1);
        assert_eq!(
            StreamKey::for_scene(&target, 10_000, scene).recording_scene,
            0,
            "测试外未开启录制 task-local 时观看键不携带录制代次"
        );
        assert!(broker
            .check_backoff(&room_gate(&target), &route, false)
            .is_some());
        assert!(broker
            .check_backoff(&room_gate(&target), &route, true)
            .is_none());
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(
                inner.failures.contains_key(&room_gate(&target)),
                "单次跳过网络冷却不能清掉已记录的退避"
            );
        }
    }

    #[test]
    fn clear_platform_groups_only_evicts_target_platform() {
        let broker = StreamBroker::new();
        let bili = room("bilibili", "100");
        let douyin = room("douyin", "200");
        {
            let mut inner = broker.inner.lock().unwrap();
            inner.infos.insert(
                room_gate(&bili),
                Cached {
                    at: Instant::now(),
                    value: Arc::new(info(serde_json::Value::Null)),
                    route: None,
                    credential_generation: None,
                },
            );
            inner.infos.insert(
                room_gate(&douyin),
                Cached {
                    at: Instant::now(),
                    value: Arc::new(info(serde_json::Value::Null)),
                    route: None,
                    credential_generation: None,
                },
            );
        }
        broker.clear_platform_groups("douyin");
        let inner = broker.inner.lock().unwrap();
        assert!(!inner.infos.contains_key(&room_gate(&douyin)));
        assert!(inner.infos.contains_key(&room_gate(&bili)));
        assert_eq!(inner.epoch_for("douyin"), (0, 1));
        assert_eq!(inner.epoch_for("bilibili"), (0, 0));
    }

    #[test]
    fn credential_change_advances_epoch_and_keeps_cooldown() {
        let broker = StreamBroker::new();
        let room = room("bilibili", "1");
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            broker.note_failure(
                &mut inner,
                &room_gate(&room),
                &PlatformError::Network("x".into()),
            );
            assert_eq!(inner.epoch, 0);
        }
        broker.clear_groups();
        let inner = broker.inner.lock().expect("broker 状态被污染");
        assert_eq!(inner.epoch, 1);
        assert!(inner.groups.is_empty());
        assert!(inner.infos.is_empty());
        assert!(inner.failures.contains_key(&room_gate(&room)));
    }

    #[test]
    fn soop_server_wait_overrides_broker_jitter_and_default_cap() {
        let broker = StreamBroker::new();
        for retry_after in [2, 900] {
            let key = format!("soop:qa-{retry_after}");
            broker.note_failure(
                &mut broker.inner.lock().unwrap(),
                &key,
                &PlatformError::UpstreamRateLimited {
                    platform: "SOOP",
                    retry_after,
                },
            );
            let err = broker.backoff_error(&key).unwrap();
            assert!(matches!(err, PlatformError::Throttled { .. }));
            assert!((retry_after - 1..=retry_after).contains(&err.retry_after().unwrap()));
        }
    }
    #[test]
    fn note_failure_respects_and_clamps_server_retry_after() {
        let broker = StreamBroker::new();
        let key = "bilibili:42";
        {
            let mut inner = broker.inner.lock().unwrap();
            broker.note_failure(
                &mut inner,
                key,
                &PlatformError::Throttled { retry_after: 45 },
            );
            assert_eq!(
                inner.failures.get(key).unwrap().kind,
                FailureKind::RateLimit
            );
        }
        let err = broker.backoff_error(key).expect("应处于退避冷却中");
        let wait = err.retry_after().expect("应返回 retry_after");
        assert!(
            (40..=45).contains(&wait),
            "应遵循服务端 retry_after=45s，而非硬编码 5s，实际={wait}"
        );

        let cap_key = "bilibili:43";
        {
            let mut inner = broker.inner.lock().unwrap();
            broker.note_failure(
                &mut inner,
                cap_key,
                &PlatformError::Throttled {
                    retry_after: 99_999,
                },
            );
        }
        let capped = broker
            .backoff_error(cap_key)
            .and_then(|e| e.retry_after())
            .expect("应处于退避冷却中");
        assert!(
            capped <= 600,
            "极端 retry_after 必须限制在 600s 上限内，实际={capped}"
        );
    }

    #[test]
    fn observation_id_is_unique_per_result_and_preserves_platform_extra() {
        let mut plain = info(serde_json::json!({ "roomId": 9999 }));
        assert_eq!(observation_id(&plain), 0, "缺省编号必须返回 0");
        attach_observation_id(&mut plain, 41);
        assert_eq!(observation_id(&plain), 41);
        assert_eq!(plain.extra["roomId"], 9999);
        // 重复覆盖同一结果时编号保持一致（缓存/多处消费同一离线回包）。
        let cached = plain.clone();
        assert_eq!(observation_id(&cached), 41);

        let mut null_extra = info(serde_json::Value::Null);
        attach_observation_id(&mut null_extra, 42);
        assert_eq!(observation_id(&null_extra), 42);

        let mut wrapped = info(serde_json::json!("legacy"));
        attach_observation_id(&mut wrapped, 43);
        assert_eq!(observation_id(&wrapped), 43);
        assert_eq!(wrapped.extra["value"], "legacy");

        let mut broker_result = info(serde_json::json!({}));
        let first = broker_result.clone();
        attach_observation_id(&mut broker_result, 1);
        assert_ne!(observation_id(&broker_result), observation_id(&first));

        // 隐藏字段只保存数字编号，不含代理地址等路由信息。
        let serialized = serde_json::to_string(&broker_result.extra).unwrap();
        assert!(!serialized.contains("http://"));
        assert!(!serialized.contains("127.0.0.1"));
    }

    #[test]
    fn observation_start_records_request_initiation_and_preserves_extra() {
        let mut plain = info(serde_json::json!({ "roomId": 9999 }));
        assert_eq!(room_observation_start(&plain), None);
        let first = Instant::now();
        attach_observation_start(&mut plain, first);
        attach_observation_id(&mut plain, 7);
        let decoded = room_observation_start(&plain).expect("应能读回请求发起时间");
        let drift = if decoded >= first {
            decoded - first
        } else {
            first - decoded
        };
        assert!(
            drift <= Duration::from_micros(1),
            "时间往返误差过大：{drift:?}"
        );
        assert_eq!(observation_id(&plain), 7);
        assert_eq!(plain.extra["roomId"], 9999);

        // 同一响应被多处消费/共享时携带同一发起时刻，不因读取时刻改变。
        let cached = Arc::new(plain.clone());
        let consumer = cached.clone();
        assert_eq!(
            room_observation_start(&cached),
            room_observation_start(&consumer)
        );
        let serialized = serde_json::to_string(&cached.extra).unwrap();
        assert!(!serialized.contains("http://"));
        assert!(!serialized.contains("127.0.0.1"));

        // 非对象 extra 也要保留原内容，并区分不同请求的发起时刻。
        let mut wrapped = info(serde_json::json!("legacy"));
        let second = first + Duration::from_secs(5);
        attach_observation_start(&mut wrapped, second);
        assert_eq!(wrapped.extra["value"], "legacy");
        let later = room_observation_start(&wrapped).expect("包装 extra 后仍可读取");
        assert!(later > decoded, "后发起的请求必须保持更晚的发起时刻");
        let later_drift = if later >= second {
            later - second
        } else {
            second - later
        };
        assert!(later_drift <= Duration::from_micros(1));
    }

    #[test]
    fn shared_fresh_info_result_keeps_original_request_start() {
        let started = Instant::now();
        let mut shared = info(serde_json::json!({ "roomId": 1 }));
        attach_observation_id(&mut shared, 11);
        attach_observation_start(&mut shared, started);
        let result = FreshInfoResult {
            seq: 1,
            info: Arc::new(shared),
            route: RouteStamp {
                platform: "bilibili".into(),
                purpose: Purpose::Room,
                endpoint: None,
                direct: true,
                revision: 1,
            },
            credential_generation: 0,
        };
        let waiter = result.info.clone();
        assert_eq!(
            room_observation_start(&result.info),
            room_observation_start(&waiter)
        );
        let decoded = room_observation_start(&waiter).expect("共享结果应带发起时间");
        let drift = if decoded >= started {
            decoded - started
        } else {
            started - decoded
        };
        assert!(drift <= Duration::from_micros(1));
    }

    #[test]
    fn purge_room_removes_only_target_room_and_keeps_held_gates() {
        let broker = StreamBroker::new();
        let target = room("bilibili", "100");
        let other = room("bilibili", "200");
        let stamp = RouteStamp {
            platform: "bilibili".into(),
            purpose: Purpose::Stream,
            endpoint: None,
            direct: true,
            revision: 1,
        };
        let target_key = PlanKey {
            base: StreamKey::new(&target, 10_000),
            route: stamp.clone(),
        };
        let target_high = PlanKey {
            base: StreamKey::new(&target, 40_000),
            route: stamp.clone(),
        };
        let other_key = PlanKey {
            base: StreamKey::new(&other, 10_000),
            route: stamp,
        };
        let held_group_gate = broker.group_gate(&target_key);
        let held_info_gate = broker.info_gate(&room_gate(&target));
        {
            let mut inner = broker.inner.lock().unwrap();
            inner.infos.insert(
                room_gate(&target),
                Cached {
                    at: Instant::now(),
                    value: Arc::new(info(serde_json::Value::Null)),
                    route: None,
                    credential_generation: None,
                },
            );
            inner.infos.insert(
                room_gate(&other),
                Cached {
                    at: Instant::now(),
                    value: Arc::new(info(serde_json::Value::Null)),
                    route: None,
                    credential_generation: None,
                },
            );
            for key in [room_gate(&target), room_gate(&other)] {
                inner.failures.insert(
                    key.clone(),
                    Failure {
                        attempts: 1,
                        until: Instant::now(),
                        kind: FailureKind::Network,
                        route: None,
                        credential_generation: None,
                    },
                );
                inner.gates.insert(key, Instant::now());
            }
        }

        broker.purge_room("bilibili", "100");
        {
            let inner = broker.inner.lock().unwrap();
            assert!(!inner.infos.contains_key(&room_gate(&target)));
            assert!(inner.infos.contains_key(&room_gate(&other)));
            assert!(!inner.failures.contains_key(&room_gate(&target)));
            assert!(inner.failures.contains_key(&room_gate(&other)));
            assert!(!inner.gates.contains_key(&room_gate(&target)));
            assert!(inner.gates.contains_key(&room_gate(&other)));
            assert!(inner.group_inflight.contains_key(&target_key));
            assert!(inner.info_inflight.contains_key(&room_gate(&target)));
        }
        assert!(Arc::ptr_eq(
            &held_group_gate,
            &broker.group_gate(&target_key)
        ));
        assert!(Arc::ptr_eq(
            &held_info_gate,
            &broker.info_gate(&room_gate(&target))
        ));
        // 未持有的其他档位/房间闸门不应被误删键空间，只验证同房其他档位键仍在保留逻辑内。
        let _ = target_high;
        let _ = other_key;

        drop(held_group_gate);
        drop(held_info_gate);
        broker.purge_room("bilibili", "100");
        let inner = broker.inner.lock().unwrap();
        assert!(!inner.group_inflight.contains_key(&target_key));
        assert!(!inner.info_inflight.contains_key(&room_gate(&target)));
    }
}

#[cfg(test)]
mod media_candidate_tests {
    use super::*;
    use crate::error::AppError;
    use crate::platform::{StreamCandidate, StreamFormat, StreamGroup};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn candidate(id: &str, url: &str, weight: f64) -> StreamCandidate {
        StreamCandidate {
            id: id.into(),
            name: id.into(),
            weight,
            format: StreamFormat::Flv,
            codec: None,
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(url.into()),
            headers: Default::default(),
            attrs: Default::default(),
        }
    }

    fn group(name: &str, candidates: Vec<StreamCandidate>) -> StreamGroup {
        StreamGroup {
            name: name.into(),
            priority: 0,
            candidates,
        }
    }

    #[tokio::test]
    async fn soop_cached_tiers_follow_the_latest_grant_for_each_action() {
        use crate::platform::soop::{self, access};
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let owner = crate::soop_auth::identity();
        let id = "qa_cached_tiers";
        let extra = serde_json::json!({"roomId":"321"});
        let mut item = candidate("original", "https://cdn.example/media.m3u8", 1.);
        item.format = StreamFormat::Hls;
        item.attrs.insert("broadNo".into(), "321".into());
        let plan = StreamPlan {
            groups: vec![group("SOOP", vec![item])],
            qualities: vec![],
        };
        let grant = Ok(plan.clone());
        access::observe(id, &extra, owner, false, &grant);
        assert!(access::can_reuse(id, &plan, false, Instant::now()));
        assert!(!access::can_reuse(id, &plan, true, Instant::now()));
        access::observe(id, &extra, owner, true, &grant);
        let cached = Instant::now();
        assert!(access::can_reuse(id, &plan, true, cached));
        access::observe(id, &extra, owner, true, &Err(soop::upstream(-612, "")));
        assert!(!access::can_reuse(id, &plan, true, cached));
        assert!(access::can_reuse(id, &plan, false, cached));
        access::observe(id, &extra, owner, true, &grant);
        assert!(!access::can_reuse(id, &plan, true, cached));
        assert!(access::can_reuse(id, &plan, true, Instant::now()));
        let mut other = plan.clone();
        other.groups[0].candidates[0]
            .attrs
            .insert("broadNo".into(), "322".into());
        assert!(!access::can_reuse(id, &other, true, Instant::now()));
        access::clear(id);
        assert!(!access::can_reuse(id, &plan, false, Instant::now()));
    }

    fn platform_err(code: &'static str, message: &str) -> AppError {
        AppError::Platform {
            code,
            message: message.into(),
        }
    }

    fn pick_by_weight(groups: &[StreamGroup]) -> Option<(StreamCandidate, StreamGroup)> {
        groups
            .iter()
            .flat_map(|group| {
                group
                    .candidates
                    .iter()
                    .map(move |item| (item.clone(), group.clone()))
            })
            .max_by(|(a, _), (b, _)| a.weight.total_cmp(&b.weight))
    }

    #[tokio::test]
    async fn tries_remaining_candidates_in_order_dedupes_url_and_keeps_original_metadata() {
        let groups = vec![group(
            "line-a",
            vec![
                candidate("c1", "https://cdn.example/1.flv", 10.0),
                candidate("c2", "https://cdn.example/1.flv", 9.0),
                candidate("c3", "https://cdn.example/2.flv", 8.0),
                candidate("c4", "https://cdn.example/3.flv", 7.0),
            ],
        )];
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let recorded = attempts.clone();
        let result = prepare_media_candidate_inner(
            &groups,
            5,
            Duration::from_secs(5),
            || true,
            pick_by_weight,
            move |item| {
                recorded.lock().unwrap().push(item.id.clone());
                let code = match item.id.as_str() {
                    "c1" => Some("proxy_restricted"),
                    "c3" => Some("media_incompatible"),
                    "c4" => None,
                    _ => Some("media_incompatible"),
                };
                async move {
                    match code {
                        Some(code) => Err(platform_err(code, "candidate rejected")),
                        None => Ok(42usize),
                    }
                }
            },
        )
        .await
        .expect("第三条唯一 URL 候选应成功");
        let prepared = result.expect("应返回成功候选");
        assert_eq!(*attempts.lock().unwrap(), vec!["c1", "c3", "c4"]);
        assert_eq!(prepared.candidate.id, "c4");
        assert_eq!(prepared.value, 42);
        assert_eq!(prepared.group.name, "line-a");
    }

    #[tokio::test]
    async fn exhausted_restricted_and_incompatible_returns_restricted_for_repair_wait() {
        let groups = vec![group(
            "line-a",
            vec![
                candidate("bad-format", "https://cdn.example/1.flv", 10.0),
                candidate("restricted", "https://cdn.example/2.flv", 9.0),
            ],
        )];
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let result = prepare_media_candidate_inner(
            &groups,
            5,
            Duration::from_secs(5),
            || true,
            pick_by_weight,
            move |item| {
                counter.fetch_add(1, Ordering::SeqCst);
                let code = if item.id == "restricted" {
                    "proxy_restricted"
                } else {
                    "media_incompatible"
                };
                async move { Err::<usize, _>(platform_err(code, "rejected")) }
            },
        )
        .await;
        let err = result.err().expect("全部拒绝/不兼容时不能通过");
        assert!(
            matches!(
                err,
                AppError::Platform {
                    code: "proxy_restricted",
                    ..
                }
            ),
            "只要存在受限目标必须返回拒绝进入等待修复，实际={err:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn non_candidate_errors_and_stale_plan_stop_without_switching_line() {
        for code in [
            "proxy_config",
            "proxy_retry",
            "proxy_stale",
            "proxy_unavailable",
        ] {
            let groups = vec![group(
                "line-a",
                vec![
                    candidate("first", "https://cdn.example/1.flv", 10.0),
                    candidate("second", "https://cdn.example/2.flv", 9.0),
                ],
            )];
            let attempts = Arc::new(AtomicUsize::new(0));
            let counter = attempts.clone();
            let result = prepare_media_candidate_inner(
                &groups,
                5,
                Duration::from_secs(5),
                || true,
                pick_by_weight,
                move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async move { Err::<usize, _>(platform_err(code, "line failure")) }
                },
            )
            .await;
            let err = result.err().expect("线路级错误必须直接返回");
            assert!(
                matches!(err, AppError::Platform { code: actual, .. } if actual == code),
                "错误码必须原样透传：{code} vs {err:?}"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "{code} 不允许换候选");
        }

        // 计划 current() 失效：一次 prepare 都不允许发生。
        let groups = vec![group(
            "line-a",
            vec![candidate("first", "https://cdn.example/1.flv", 10.0)],
        )];
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let stale = prepare_media_candidate_inner(
            &groups,
            5,
            Duration::from_secs(5),
            || false,
            pick_by_weight,
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Ok::<usize, AppError>(1) }
            },
        )
        .await
        .err()
        .expect("过期的计划不得再准备媒体");
        assert!(matches!(
            stale,
            AppError::Platform {
                code: "proxy_stale",
                ..
            }
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 0);

        // prepare 期间 current() 失效：成功结果也必须丢弃为 stale。
        let flag = Arc::new(AtomicBool::new(true));
        let flipped = flag.clone();
        let groups = vec![group(
            "line-a",
            vec![candidate("first", "https://cdn.example/1.flv", 10.0)],
        )];
        let stale_after = prepare_media_candidate_inner(
            &groups,
            5,
            Duration::from_secs(5),
            move || flag.load(Ordering::SeqCst),
            pick_by_weight,
            move |_| {
                flipped.store(false, Ordering::SeqCst);
                async { Ok::<usize, AppError>(1) }
            },
        )
        .await
        .err()
        .expect("准备期间线路失效必须丢弃结果");
        assert!(matches!(
            stale_after,
            AppError::Platform {
                code: "proxy_stale",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn attempt_and_time_limits_keep_the_loop_bounded() {
        let groups = vec![group(
            "line-a",
            (0..8)
                .map(|index| {
                    candidate(
                        &format!("c{index}"),
                        &format!("https://cdn.example/{index}.flv"),
                        100.0 - index as f64,
                    )
                })
                .collect(),
        )];
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let limited = prepare_media_candidate_inner(
            &groups,
            3,
            Duration::from_secs(5),
            || true,
            pick_by_weight,
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Err::<usize, _>(platform_err("proxy_restricted", "blocked")) }
            },
        )
        .await
        .err()
        .expect("达到尝试上限后应返回拒绝");
        assert!(matches!(
            limited,
            AppError::Platform {
                code: "proxy_restricted",
                ..
            }
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 3, "尝试次数必须有上限");

        let started = std::time::Instant::now();
        let timed_out = prepare_media_candidate_inner(
            &groups,
            3,
            Duration::from_millis(20),
            || true,
            pick_by_weight,
            |_| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<usize, AppError>(1)
            },
        )
        .await
        .err()
        .expect("超时必须返回错误而不是卡死");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "必须在时间预算内返回"
        );
        assert!(matches!(
            timed_out,
            AppError::Platform {
                code: "media_timeout",
                ..
            }
        ));
    }
    fn candidate_with_qn(id: &str, url: &str, weight: f64, qn: u32) -> StreamCandidate {
        let mut item = candidate(id, url, weight);
        item.attrs.insert("qn".into(), qn.to_string());
        item
    }

    #[tokio::test]
    async fn prefetch_success_then_actual_start_failure_tries_same_quality_backup() {
        let groups = vec![
            group(
                "line-a",
                vec![
                    candidate_with_qn("primary", "https://cdn.example/1.flv", 100.0, 1000),
                    candidate_with_qn("backup", "https://cdn.example/2.flv", 8.0, 1000),
                ],
            ),
            group(
                "line-b",
                vec![candidate_with_qn(
                    "lower-qn",
                    "https://cdn.example/3.flv",
                    99.0,
                    500,
                )],
            ),
        ];
        let prepared = Arc::new(Mutex::new(Vec::new()));
        let log = prepared.clone();
        let mut run = MediaCandidateRun::with_limits(5, Duration::from_secs(5));
        let first = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    log.lock().unwrap().push(item.id.clone());
                    async move { Ok::<String, AppError>(format!("input-{}", item.id)) }
                },
            )
            .await
            .expect("首候选预读成功")
            .expect("应有首候选");
        assert_eq!(first.candidate.id, "primary");
        assert_eq!(first.value, "input-primary");
        assert_eq!(run.attempts(), 1);

        // 预读成功后实际起播（如 FFmpeg Range 重取）失败，记录后继续剩余候选。
        run.record_start_failure("media_incompatible");
        let log = prepared.clone();
        let second = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    log.lock().unwrap().push(item.id.clone());
                    async move { Ok::<String, AppError>(format!("input-{}", item.id)) }
                },
            )
            .await
            .expect("备用候选应成功")
            .expect("应返回备用候选");
        assert_eq!(
            second.candidate.id, "backup",
            "应优先同画质备用而非跨档候选"
        );
        assert_eq!(second.group.name, "line-a");
        assert_eq!(second.value, "input-backup");
        assert_eq!(run.attempts(), 2);
        assert_eq!(*prepared.lock().unwrap(), vec!["primary", "backup"]);
    }

    #[tokio::test]
    async fn start_failure_exhausted_budget_stops_without_retrying_same_url() {
        let groups = vec![group(
            "line-a",
            vec![
                candidate_with_qn("primary", "https://cdn.example/1.flv", 10.0, 1000),
                candidate_with_qn("duplicate-url", "https://cdn.example/1.flv", 9.0, 1000),
                candidate_with_qn("backup", "https://cdn.example/2.flv", 8.0, 1000),
            ],
        )];
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let mut run = MediaCandidateRun::with_limits(5, Duration::from_millis(40));
        let first = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async move { Ok::<String, AppError>(item.id) }
                },
            )
            .await
            .expect("首候选应成功")
            .expect("应有首候选");
        assert_eq!(first.candidate.id, "primary");
        run.record_start_failure("proxy_retry");
        tokio::time::sleep(Duration::from_millis(60)).await;
        let calls_after = calls.clone();
        let counter_after = calls_after.clone();
        let err = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    counter_after.fetch_add(1, Ordering::SeqCst);
                    async move { Ok::<String, AppError>(item.id) }
                },
            )
            .await
            .err()
            .expect("预算耗尽必须返回错误");
        assert!(
            matches!(
                err,
                AppError::Platform {
                    code: "media_timeout",
                    ..
                }
            ),
            "预算耗尽应返回 media_timeout，实际={err:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "预算耗尽后不得再准备候选");
        assert_eq!(run.attempts(), 1);
    }

    #[tokio::test]
    async fn start_failure_attempt_limit_dedupes_urls_and_returns_clear_reason() {
        let groups = vec![group(
            "line-a",
            vec![
                candidate_with_qn("primary", "https://cdn.example/1.flv", 10.0, 1000),
                candidate_with_qn("duplicate", "https://cdn.example/1.flv", 9.5, 1000),
                candidate_with_qn("second", "https://cdn.example/2.flv", 9.0, 1000),
                candidate_with_qn("third", "https://cdn.example/3.flv", 8.0, 1000),
            ],
        )];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut run = MediaCandidateRun::with_limits(2, Duration::from_secs(5));
        let first = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    log.lock().unwrap().push(item.id.clone());
                    async move {
                        if item.id == "primary" {
                            Ok::<String, AppError>(item.id)
                        } else {
                            Err(platform_err("media_incompatible", "bad range"))
                        }
                    }
                },
            )
            .await
            .expect("首候选应成功")
            .expect("应有首候选");
        assert_eq!(first.candidate.id, "primary");
        // 代理临时失败先记录，随后备用不兼容应升级为明确的媒体不兼容。
        run.record_start_failure("proxy_retry");
        let log = seen.clone();
        let err = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    log.lock().unwrap().push(item.id.clone());
                    async move {
                        Err::<String, AppError>(platform_err("media_incompatible", "bad range"))
                    }
                },
            )
            .await
            .err()
            .expect("没有可用候选时应返回错误");
        assert!(
            matches!(
                err,
                AppError::Platform {
                    code: "media_incompatible",
                    ..
                }
            ),
            "媒体不兼容不应被归类成代理异常，实际={err:?}"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["primary", "second"],
            "重复 URL 必须跳过，且总尝试次数不超过上限"
        );
        assert_eq!(run.attempts(), 2);
        // 次数耗尽后再次调用仍返回同一明确错误，不再准备第三个 URL。
        let err_again = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .err()
            .expect("耗尽后保持错误");
        assert!(matches!(
            err_again,
            AppError::Platform {
                code: "media_incompatible",
                ..
            }
        ));
        assert_eq!(run.attempts(), 2);
    }

    #[tokio::test]
    async fn config_and_route_errors_do_not_switch_candidates_but_stale_plan_refetches() {
        assert!(is_candidate_start_failure("media_incompatible"));
        assert!(is_candidate_start_failure("proxy_restricted"));
        assert!(is_candidate_start_failure("proxy_retry"));
        assert!(is_candidate_start_failure("media_upstream"));
        assert!(is_candidate_start_failure("media_start_failed"));
        for code in [
            "proxy_config",
            "proxy_unavailable",
            "proxy_stale",
            "media_tls",
            "proxy_unknown",
        ] {
            assert!(!is_candidate_start_failure(code), "{code}");
        }
        let groups = vec![group(
            "line-a",
            vec![
                candidate_with_qn("primary", "https://cdn.example/1.flv", 10.0, 1000),
                candidate_with_qn("backup", "https://cdn.example/2.flv", 9.0, 1000),
            ],
        )];
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let mut run = MediaCandidateRun::with_limits(5, Duration::from_secs(5));
        let err = run
            .prepare_next_inner(
                &groups,
                || true,
                pick_by_weight,
                move |item| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let code = if item.id == "primary" {
                        "proxy_config"
                    } else {
                        "media_incompatible"
                    };
                    async move { Err::<String, AppError>(platform_err(code, "stop")) }
                },
            )
            .await
            .err()
            .expect("配置错误必须直接失败");
        assert!(matches!(
            err,
            AppError::Platform {
                code: "proxy_config",
                ..
            }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "配置错误不允许切换候选");

        // 起播成功后路由真实变化：下一次准备立即 stale，要求外层重新取流。
        let flag = Arc::new(AtomicBool::new(true));
        let flip = flag.clone();
        let mut fresh_run = MediaCandidateRun::with_limits(5, Duration::from_secs(5));
        fresh_run
            .prepare_next_inner(
                &groups,
                move || flag.load(Ordering::SeqCst),
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .expect("首候选成功")
            .expect("应有首候选");
        fresh_run.record_start_failure("proxy_retry");
        flip.store(false, Ordering::SeqCst);
        let stale = fresh_run
            .prepare_next_inner(
                &groups,
                || false,
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .err()
            .expect("路由变化必须要求重新取流");
        assert!(matches!(
            stale,
            AppError::Platform {
                code: "proxy_stale",
                ..
            }
        ));
        assert_eq!(fresh_run.attempts(), 1);
    }

    #[tokio::test]
    async fn upstream_and_empty_exit_failures_keep_accurate_reason() {
        let single = vec![group(
            "line-a",
            vec![candidate_with_qn(
                "only",
                "https://cdn.example/1.flv",
                10.0,
                1000,
            )],
        )];
        let mut run = MediaCandidateRun::with_limits(5, Duration::from_secs(5));
        run.prepare_next_inner(
            &single,
            || true,
            pick_by_weight,
            |item| async move { Ok::<String, AppError>(item.id) },
        )
        .await
        .expect("首候选应成功")
        .expect("应有首候选");
        run.record_start_failure("media_upstream");
        // 后续临时传输错误不得覆盖明确的源站错误。
        run.record_start_failure("proxy_retry");
        let err = run
            .prepare_next_inner(
                &single,
                || true,
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .err()
            .expect("无剩余候选应返回最后准确错误");
        assert!(
            matches!(
                err,
                AppError::Platform {
                    code: "media_upstream",
                    ..
                }
            ),
            "应保留源站错误码，实际={err:?}"
        );

        let mut empty_run = MediaCandidateRun::with_limits(5, Duration::from_secs(5));
        empty_run
            .prepare_next_inner(
                &single,
                || true,
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .expect("首候选应成功")
            .expect("应有首候选");
        empty_run.record_start_failure("media_start_failed");
        let err = empty_run
            .prepare_next_inner(
                &single,
                || true,
                pick_by_weight,
                |item| async move { Ok::<String, AppError>(item.id) },
            )
            .await
            .err()
            .expect("受控空早退无候选应返回媒体错误");
        assert!(
            matches!(
                err,
                AppError::Platform {
                    code: "media_start_failed",
                    ..
                }
            ),
            "空早退不得退化成代理错误，实际={err:?}"
        );
    }
    #[tokio::test]
    async fn early_refetch_ready_respects_egress_credential_recording_and_request_cooldowns() {
        let room_ref = |platform: &str, key: &str| RoomRef {
            platform: platform.to_string(),
            room_key: key.to_string(),
            canonical_url: String::new(),
            input: String::new(),
        };
        let platform = "early-retry-test-platform-a";
        let room = room_ref(platform, "991");
        let route = crate::proxy::manager()
            .route(platform, Purpose::Media, None)
            .expect("默认出口路由");
        let egress = egress_fingerprint(&route);
        let cred = crate::credential::generation(platform);
        let broker = StreamBroker::new();
        assert!(broker.early_refetch_ready(&room, "r1", &route, cred, egress, None));
        assert!(!broker.early_refetch_ready(&room, "r1", &route, cred + 1, egress, None));
        assert!(!broker.early_refetch_ready(&room, "r1", &route, cred, egress + 1, None));

        broker.note_recording_rejection("r1", 429, 30);
        assert!(
            !broker.early_refetch_ready(&room, "r1", &route, cred, egress, None),
            "录制目标拒绝冷却中不得提前请求"
        );

        let platform = "early-retry-test-platform-b";
        let room = room_ref(platform, "992");
        let route = crate::proxy::manager()
            .route(platform, Purpose::Media, None)
            .expect("默认出口路由");
        let egress = egress_fingerprint(&route);
        let cred = crate::credential::generation(platform);
        let broker = StreamBroker::new();
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            broker.note_failure_on(
                &mut inner,
                &room_gate(&room),
                &PlatformError::Network("fixture".into()),
                Some(&route),
            );
        }
        assert!(!broker.early_refetch_ready(&room, "r2", &route, cred, egress, None));
        assert!(broker.request_backoff(&room, &route).is_some());
        // 提前重取必须尊重网络退避，不能借普通重取的 fresh 跳过冷却。
        let err = broker
            .media_plan_early(&room, 10_000)
            .await
            .expect_err("提前重取不得绕过网络冷却");
        assert_eq!(err.code(), "platform_throttled");
        assert!(broker
            .check_backoff(&room_gate(&room), &route, true)
            .is_none());
    }

    fn douyu_room(room_key: &str) -> RoomRef {
        RoomRef {
            platform: "douyu".to_string(),
            room_key: room_key.to_string(),
            canonical_url: String::new(),
            input: String::new(),
        }
    }

    fn douyu_quality(qn: u32, label: &str, rank_kbps: Option<u32>) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            qn,
            label: label.to_string(),
            hint: None,
            available: true,
            codec: Some("h264".into()),
            short_label: Some(label.to_string()),
            codecs: vec!["h264".into()],
            unavailable_reason: None,
            rank_kbps,
        }
    }

    fn douyu_plan(lines: &[(i64, i64)], total_lines: usize) -> StreamPlan {
        let qualities = vec![
            douyu_quality(10_000, "原画2K60", None),
            douyu_quality(401, "蓝光8M", Some(8000)),
            douyu_quality(400, "蓝光4M", Some(4000)),
            douyu_quality(250, "超清", Some(2000)),
        ];
        let groups = lines
            .iter()
            .enumerate()
            .map(|(index, (rate, bit))| {
                let mut attrs = std::collections::BTreeMap::new();
                attrs.insert("rate".to_string(), rate.to_string());
                attrs.insert("bit".to_string(), bit.to_string());
                attrs.insert("lineTotal".to_string(), total_lines.to_string());
                attrs.insert("qn".to_string(), format!("rate-{rate}"));
                StreamGroup {
                    name: format!("line{}", index + 1),
                    priority: index as u32,
                    candidates: vec![StreamCandidate {
                        id: format!("{rate}-{index}"),
                        name: format!("{rate} · FLV · H.264"),
                        weight: *rate as f64,
                        format: crate::platform::StreamFormat::Flv,
                        codec: Some(crate::platform::Codec::H264),
                        width: None,
                        height: None,
                        fps: None,
                        bitrate_kbps: (*bit > 0).then_some(*bit as u32),
                        url: Some(format!("https://cdn.example/{index}.flv")),
                        headers: std::collections::BTreeMap::new(),
                        attrs,
                    }],
                }
            })
            .collect();
        StreamPlan { groups, qualities }
    }

    fn douyu_observation(
        qn: u32,
        lines: &[(i64, i64)],
        total_lines: usize,
    ) -> crate::platform::douyu::DouyuPlanObservation {
        crate::platform::douyu::plan_observation(qn, &douyu_plan(lines, total_lines))
            .expect("斗鱼观察应可解析")
    }

    fn quality_available(qualities: &[omnirec_ipc::QualityInfo], qn: u32) -> bool {
        qualities
            .iter()
            .find(|quality| quality.qn == qn)
            .expect("画质档位存在")
            .available
    }

    #[test]
    fn douyu_evidence_applies_on_cache_hit_and_expires_without_mutating_cached_plan() {
        let broker = StreamBroker::new();
        let target = douyu_room("test-cache-evidence");
        let manager = crate::proxy::manager();
        let route = manager
            .route("douyu", Purpose::Stream, None)
            .expect("默认出口路由");
        let credential_generation = crate::credential::generation("douyu");
        let raw_plan = Arc::new(StreamPlan {
            groups: Vec::new(),
            qualities: vec![
                douyu_quality(10_000, "原画2K60", None),
                douyu_quality(400, "蓝光4M", Some(4000)),
            ],
        });
        let raw_quality_available = raw_plan.qualities[0].available;
        let stamp = RouteStamp::from_route(&route);
        let key = PlanKey {
            base: StreamKey {
                recording: false,
                platform: target.platform.clone(),
                room_key: target.room_key.clone(),
                qn: 10_000,
                credential_generation,
                recording_scene: 0,
            },
            route: stamp.clone(),
        };
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            inner.groups.insert(
                key,
                Cached {
                    at: Instant::now(),
                    value: Arc::new(RoutedPlan {
                        plan: raw_plan.clone(),
                        route: route.clone(),
                        credential_generation,
                    }),
                    route: Some(stamp),
                    credential_generation: Some(credential_generation),
                },
            );
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2),
            );
        }

        let hit = broker
            .cached_routed_plan(&target, 10_000, &manager)
            .expect("缓存命中");
        assert!(!quality_available(&hit.qualities, 10_000));
        assert_eq!(
            hit.qualities
                .iter()
                .find(|quality| quality.qn == 10_000)
                .unwrap()
                .unavailable_reason
                .as_deref(),
            Some("unavailable")
        );
        assert!(quality_available(&hit.qualities, 400));
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            let cached = inner.groups.values().next().expect("缓存计划仍在");
            assert_eq!(
                cached.value.plan.qualities[0].available, raw_quality_available,
                "叠加证据不得改写缓存中的平台原始计划"
            );
        }

        // 证据超过取流缓存有效期后，同一条缓存命中立即恢复平台原始可用状态。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            for entry in inner.douyu_evidence.values_mut() {
                entry.at = Instant::now() - GROUPS_TTL - Duration::from_secs(1);
            }
        }
        let hit = broker
            .cached_routed_plan(&target, 10_000, &manager)
            .expect("过期证据不影响仍有效的地址缓存");
        assert!(quality_available(&hit.qualities, 10_000));
        assert_eq!(
            hit.qualities
                .iter()
                .find(|quality| quality.qn == 10_000)
                .unwrap()
                .unavailable_reason,
            None
        );
        assert!(
            broker
                .inner
                .lock()
                .expect("broker 状态被污染")
                .douyu_evidence
                .is_empty(),
            "过期证据应被清理"
        );
    }

    #[test]
    fn douyu_low_tier_success_keeps_cap_and_high_success_unlocks() {
        let broker = StreamBroker::new();
        let target = douyu_room("test-evidence-update");
        let route = crate::proxy::manager()
            .route("douyu", Purpose::Stream, None)
            .expect("默认出口路由");
        let credential_generation = crate::credential::generation("douyu");
        let gate = room_gate(&target);
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2),
            );
            broker.note_failure_on(
                &mut inner,
                &gate,
                &PlatformError::Network("fixture".into()),
                Some(&route),
            );
        }
        let cap_snapshot = {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            lookup_douyu_evidence(&inner, &target, &route, credential_generation)
                .expect("原画回退应有上限证据")
        };

        // 低档成功不能解除原画限制，也不能改动其它失败退避控制状态。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(400, &[(4, 4000), (4, 4000)], 2),
            );
            assert_eq!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation),
                Some(cap_snapshot)
            );
            assert!(inner.failures.contains_key(&gate));
        }
        let mut qualities = vec![
            douyu_quality(10_000, "原画2K60", None),
            douyu_quality(401, "蓝光8M", Some(8000)),
            douyu_quality(400, "蓝光4M", Some(4000)),
        ];
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            let evidence = lookup_douyu_evidence(&inner, &target, &route, credential_generation)
                .expect("低档成功后仍保留上限");
            crate::platform::douyu::apply_quality_evidence(&mut qualities, Some(&evidence));
        }
        assert!(!quality_available(&qualities, 10_000));
        assert!(!quality_available(&qualities, 401));
        assert!(quality_available(&qualities, 400));

        // 同场新鲜的高档成功（8M）立即解除旧 4M 上限到 8M。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(401, &[(8, 8000), (8, 8000)], 2),
            );
            let evidence = lookup_douyu_evidence(&inner, &target, &route, credential_generation)
                .expect("提升后的上限仍在");
            let mut raised = qualities.clone();
            crate::platform::douyu::apply_quality_evidence(&mut raised, Some(&evidence));
            assert!(quality_available(&raised, 401));
            assert!(!quality_available(&raised, 10_000));
        }
        // 原画真实成功立即清除限制。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(10_000, &[(0, 0), (0, 0)], 2),
            );
            assert_eq!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation),
                None
            );
        }
    }

    #[test]
    fn douyu_evidence_invalidates_on_offline_reopen_new_scene_credential_egress_and_purge() {
        let broker = StreamBroker::new();
        let platform = "douyu";
        let target = douyu_room("test-evidence-scope");
        let gate = room_gate(&target);
        let route = crate::proxy::manager()
            .route(platform, Purpose::Stream, None)
            .expect("默认出口路由");
        let credential_generation = crate::credential::generation(platform);
        let seed = |inner: &mut Inner| {
            update_douyu_evidence_locked(
                inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2),
            );
        };
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            seed(&mut inner);
        }
        let present = |inner: &Inner| {
            lookup_douyu_evidence(inner, &target, &route, credential_generation).is_some()
        };
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(present(&inner));
        }

        // 直播结束立即清证据；再次开播推进场次且不沿用旧限制。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            observe_room_live_state(&mut inner, &gate, false);
            assert!(!present(&inner));
            seed(&mut inner);
            observe_room_live_state(&mut inner, &gate, true);
            assert!(!present(&inner));
            assert_eq!(
                inner.live_sessions.get(&gate).copied(),
                Some(3),
                "下播与再次开播应推进实际直播场次"
            );
        }
        // 确认换场（录制/观看共享实际场次）也不沿用旧证据。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            seed(&mut inner);
        }
        let _ = broker.begin_recording_scene(&target);
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(!present(&inner));
        }

        // 凭据代次与出口变化后原键不再命中。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            seed(&mut inner);
            assert!(lookup_douyu_evidence(
                &inner,
                &target,
                &route,
                credential_generation.wrapping_add(1)
            )
            .is_none());
            let mut changed_egress = route.clone();
            changed_egress.revision = changed_egress.revision.wrapping_add(1);
            assert!(
                lookup_douyu_evidence(&inner, &target, &changed_egress, credential_generation)
                    .is_none()
            );
        }

        // 手动失效、清平台凭据缓存、清房间都清除证据。
        broker.invalidate(&target);
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(!present(&inner));
        }
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            seed(&mut inner);
        }
        broker.clear_platform_groups(platform);
        {
            let inner = broker.inner.lock().expect("broker 状态被污染");
            assert!(!present(&inner));
        }
        let session_before_purge = {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            seed(&mut inner);
            current_live_session(&inner, &gate)
        };
        broker.purge_room(platform, &target.room_key);
        let inner = broker.inner.lock().expect("broker 状态被污染");
        assert!(!present(&inner));
        assert!(
            current_live_session(&inner, &gate) > session_before_purge,
            "清理房间必须推进场次代次以拒绝清理前发出的在途响应"
        );
        assert!(!inner.offline_rooms.contains(&gate));
    }

    #[test]
    fn douyu_stale_scene_success_cannot_mark_live_or_write_new_scene_evidence() {
        let broker = StreamBroker::new();
        let target = douyu_room("test-stale-scene");
        let gate = room_gate(&target);
        let route = crate::proxy::manager()
            .route("douyu", Purpose::Stream, None)
            .expect("默认出口路由");
        let credential_generation = crate::credential::generation("douyu");
        let stale_context = {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            capture_douyu_request(&mut inner, &gate)
        };

        // 请求发出后才观察到下播；旧响应不能触发虚假开播或写回旧上限。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            observe_room_live_state(&mut inner, &gate, false);
            let session_after_offline = current_live_session(&inner, &gate);
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                stale_context,
                Some(douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2)),
            );
            assert!(
                inner.offline_rooms.contains(&gate),
                "过期成功响应不能清除下播状态造成虚假开播"
            );
            assert_eq!(
                current_live_session(&inner, &gate),
                session_after_offline,
                "过期响应不应推进或改写现场场次"
            );
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_none()
            );
        }

        // 之后真实下播再开进入新场；旧请求响应仍不能把旧上限写入新场次。
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            observe_room_live_state(&mut inner, &gate, true);
            assert!(!inner.offline_rooms.contains(&gate));
            let session_new_scene = current_live_session(&inner, &gate);
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                stale_context,
                Some(douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2)),
            );
            assert_eq!(current_live_session(&inner, &gate), session_new_scene);
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_none(),
                "旧场响应不能把旧上限写入新场次"
            );
        }

        // 清理房间同样推进场次；清理前发出的请求返回后不能重新写入证据。
        let purge_context = {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            capture_douyu_request(&mut inner, &gate)
        };
        broker.purge_room("douyu", &target.room_key);
        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                purge_context,
                Some(douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2)),
            );
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_none()
            );
        }
    }

    #[test]
    fn douyu_older_request_response_cannot_overwrite_newer_high_success_evidence() {
        let broker = StreamBroker::new();
        let target = douyu_room("test-request-order");
        let gate = room_gate(&target);
        let route = crate::proxy::manager()
            .route("douyu", Purpose::Stream, None)
            .expect("默认出口路由");
        let credential_generation = crate::credential::generation("douyu");
        let (low_context, high_context) = {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            update_douyu_evidence_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                douyu_observation(10_000, &[(4, 4000), (4, 4000)], 2),
            );
            let low = capture_douyu_request(&mut inner, &gate);
            let high = capture_douyu_request(&mut inner, &gate);
            assert!(low.request_seq < high.request_seq);
            (low, high)
        };

        {
            let mut inner = broker.inner.lock().expect("broker 状态被污染");
            // 低档请求先发出，但高档请求后发先成功：旧上限被解除。
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                high_context,
                Some(douyu_observation(10_000, &[(0, 0), (0, 0)], 2)),
            );
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_none()
            );
            assert_eq!(
                inner.douyu_last_applied_request.get(&gate).copied(),
                Some(high_context.request_seq)
            );

            // 早发低档请求晚到（即使结果看起来像新的权限上限）也不能回写旧权限。
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                low_context,
                Some(douyu_observation(400, &[(3, 3000), (3, 3000)], 2)),
            );
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_none()
            );
            assert_eq!(
                inner.douyu_last_applied_request.get(&gate).copied(),
                Some(high_context.request_seq)
            );

            // 后续真正更新的请求仍可建立新的短期证据。
            let newer = capture_douyu_request(&mut inner, &gate);
            record_douyu_plan_success_locked(
                &mut inner,
                &target,
                &route,
                credential_generation,
                newer,
                Some(douyu_observation(400, &[(3, 3000), (3, 3000)], 2)),
            );
            assert!(
                lookup_douyu_evidence(&inner, &target, &route, credential_generation).is_some()
            );
        }
    }
}
