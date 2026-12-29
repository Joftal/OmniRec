//! 房态证据：监控、手动刷新与录像复核共享的判定与顺序去重。
//!
//! 每次真实房态响应带平台判定 ID（缓存/在途合并的消费者共用同一 ID）。
//! 同一房间按 ID 顺序去重、按场次归集：首次离线只待复核，两次独立有效离线
//! 才进入「到期」状态，调用方复核录像无增长后再原子提交一次副作用。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::platform::RoomInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Live,
    DuplicateLive,
    OfflinePending,
    /// 两次独立有效离线已攒够，携带本次待复核令牌。
    OfflineReady(u64),
    OfflineDuplicate,
    /// 比已接受的判定更旧（迟到的旧回包）：不得写库或产生副作用。
    Stale,
}

/// 当前场次标题主动补查进度：未查 / 正在查 / 已结束（可据缺失标题放行）/
/// 已发起但无结论（访问受限、取消、过期或写库失败），未结束时不得把缺失当已确认空。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum TitleRefetchPhase {
    #[default]
    Unchecked,
    InFlight {
        generation: u64,
        request: u64,
    },
    Completed {
        generation: u64,
    },
    Blocked {
        generation: u64,
    },
}

/// 一次已占用的标题补查凭据；旧场或已被更新的明确空值取代时不再生效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TitleRefetchPermit {
    generation: u64,
    request: u64,
    epoch: u64,
}

impl TitleRefetchPermit {
    pub(crate) fn generation(self) -> u64 {
        self.generation
    }
}

#[derive(Default)]
struct RoomEvidence {
    soop_broadcast: Option<String>,
    previous_soop_broadcasts: std::collections::VecDeque<String>,
    last_obs: u64,
    last_live: Option<bool>,
    session_started: Option<i64>,
    /// 最近一次在播房态的开播时间来源（仅 start_time 可用于抖音同场判定）。
    session_source: Option<&'static str>,
    offline_count: u8,
    ready_token: u64,
    token_seq: u64,
    ended: bool,
    /// 已确认场次的代次：只有确认换场才递增，重复观测不重置待开录状态。
    scene_generation: u64,
    /// 已确认当前场次是否已有基准/标题状态（未初始化时保留旧回退行为）。
    scene_initialized: bool,
    committed_start: Option<i64>,
    committed_source: Option<&'static str>,
    committed_title: Option<String>,
    /// 观测到、尚待确认的新场可靠时间（旧录像仍增长时只挂起不切换）。
    pending_start: Option<i64>,
    /// 仍在采集时看到的新时间只能触发断流复核，不能单独证明已换场。
    pending_during_capture: bool,
    pending_source: Option<&'static str>,
    pending_title: Option<String>,
    /// 已提交确认下播后再次有效在播：无需开播时间也构成新场。
    pending_after_offline: bool,
    /// 当前场次标题补查进度；确认换场后随新代次清空。
    title_refetch: TitleRefetchPhase,
    title_refetch_seq: u64,
    /// 待确认新场的最新单房响应已明确查空（随确认带入新场）。
    pending_explicit_empty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SceneConfirmation {
    pub new_scene: bool,
    pub generation: u64,
    pub started_at: Option<i64>,
    pub source: Option<&'static str>,
    pub title: Option<String>,
}

#[derive(Default)]
struct Hub {
    rooms: HashMap<String, RoomEvidence>,
    epochs: HashMap<String, u64>,
    epoch_seq: u64,
}

fn hub() -> &'static Mutex<Hub> {
    static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(Hub::default()))
}

fn lock() -> std::sync::MutexGuard<'static, Hub> {
    hub()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn mark_title_refetch_completed(entry: &mut RoomEvidence) {
    let generation = entry.scene_generation;
    entry.title_refetch = TitleRefetchPhase::Completed { generation };
}

/// 同一已确认场次又收到新鲜的正常在播观测：明确单房查空直接算结束；
/// 之前因访问受限/取消终结的补查在新的可达观测出现后可按最新结果重判。
fn mark_title_refetch_live_observation(
    entry: &mut RoomEvidence,
    has_title: bool,
    explicit_empty_title: bool,
) {
    if has_title {
        return;
    }
    if explicit_empty_title
        || matches!(
            entry.title_refetch,
            TitleRefetchPhase::Blocked { generation }
                if generation == entry.scene_generation
        )
    {
        mark_title_refetch_completed(entry);
    }
}

/// 房间移除或重加时清空证据，旧任务/旧回包不能接续新房间。
pub(crate) fn forget(room_id: &str) {
    lock().rooms.remove(room_id);
}

/// 房间身份代次：删除、重加、恢复都会递增，在途请求返回后据此丢弃。
pub(crate) fn bump_epoch(room_id: &str) -> u64 {
    let mut guard = lock();
    guard.epoch_seq = guard.epoch_seq.wrapping_add(1).max(1);
    let next = guard.epoch_seq;
    guard.epochs.insert(room_id.to_string(), next);
    next
}

pub(crate) fn epoch(room_id: &str) -> u64 {
    lock().epochs.get(room_id).copied().unwrap_or(0)
}

/// 平台响应必须属于同一平台内的规范房间：任一已知稳定标识重合即可，
/// 双方都缺标识时保留原行为（无法证伪，不因缺字段丢状态）。
pub(crate) fn matches_room(room: &omnirec_ipc::RoomRecord, info: &RoomInfo) -> bool {
    if room.platform == "soop" {
        return info.stable_id.as_deref() == Some(room.room_key.as_str())
            && (!info.is_live || crate::db::internal_room_id_of(info).is_some());
    }
    let mut info_ids: Vec<String> = Vec::new();
    if let Some(id) = info
        .stable_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        info_ids.push(id.to_string());
    }
    match info.extra.get("roomId") {
        Some(serde_json::Value::String(id)) if !id.trim().is_empty() => {
            info_ids.push(id.trim().to_string())
        }
        Some(serde_json::Value::Number(id)) => info_ids.push(id.to_string()),
        _ => {}
    }
    if info_ids.is_empty() {
        return true;
    }
    let mut room_ids: Vec<&str> = vec![
        room.room_key.trim(),
        room.internal_room_id.as_deref().unwrap_or("").trim(),
    ];
    if let Some(tail) = room.canonical_url.trim_end_matches('/').rsplit('/').next() {
        room_ids.push(tail.trim());
    }
    info_ids.iter().any(|id| {
        room_ids
            .iter()
            .any(|known| !known.is_empty() && *known == id)
    })
}

pub(crate) fn observe(room: &omnirec_ipc::RoomRecord, info: &RoomInfo) -> Verdict {
    observe_capture(room, info, false)
}

pub(crate) fn observe_capture(
    room: &omnirec_ipc::RoomRecord,
    info: &RoomInfo,
    capturing: bool,
) -> Verdict {
    if !matches_room(room, info) {
        return Verdict::Stale;
    }
    let title = crate::scene::usable_title(info);
    let explicit_empty = info.is_live && crate::scene::explicit_empty_title(info);
    observe_full(
        &room.id,
        Some(room.platform.as_str()),
        crate::broker::observation_id(info),
        info.is_live,
        info.started_at,
        crate::platform::douyin::start_source_of(&info.extra),
        title.as_deref(),
        explicit_empty,
        crate::scene::started_at_from_response(info),
        capturing,
        (room.platform == "soop" && info.is_live).then(|| {
            (
                room.internal_room_id.as_deref(),
                crate::db::internal_room_id_of(info).unwrap_or_default(),
                crate::platform::soop::rotation_from(info),
            )
        }),
    )
}

pub(crate) fn observe_parts(
    room_id: &str,
    obs_id: u64,
    is_live: bool,
    started_at: Option<i64>,
) -> Verdict {
    observe_full(
        room_id, None, obs_id, is_live, started_at, None, None, false, true, false, None,
    )
}

#[cfg(test)]
fn observe_with_source(
    room_id: &str,
    obs_id: u64,
    is_live: bool,
    started_at: Option<i64>,
    started_source: Option<&'static str>,
) -> Verdict {
    observe_full(
        room_id,
        None,
        obs_id,
        is_live,
        started_at,
        started_source,
        None,
        false,
        true,
        false,
        None,
    )
}

fn reliable_from_observation(
    platform: Option<&str>,
    started_at: Option<i64>,
    started_source: Option<&'static str>,
    start_from_response: bool,
) -> Option<i64> {
    match platform {
        Some(platform) => crate::scene::reliable_start_seconds(
            platform,
            started_at,
            started_source,
            start_from_response,
        ),
        // 兼容旧的纯文本调用：create_time 来源与抖音一致，不当作可靠时间。
        None => {
            if started_source == Some(crate::platform::douyin::START_SOURCE_CREATE) {
                None
            } else {
                crate::scene::reliable_start_seconds(
                    "unknown",
                    started_at,
                    started_source,
                    start_from_response,
                )
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn observe_full(
    room_id: &str,
    platform: Option<&str>,
    obs_id: u64,
    is_live: bool,
    started_at: Option<i64>,
    started_source: Option<&'static str>,
    title: Option<&str>,
    explicit_empty_title: bool,
    start_from_response: bool,
    capturing: bool,
    soop: Option<(Option<&str>, String, Option<&str>)>,
) -> Verdict {
    let mut guard = lock();
    let entry = guard.rooms.entry(room_id.to_string()).or_default();
    if obs_id != 0 && entry.last_obs != 0 {
        if obs_id < entry.last_obs {
            return Verdict::Stale;
        }
        if obs_id == entry.last_obs {
            return match entry.last_live {
                Some(true) => Verdict::DuplicateLive,
                _ => Verdict::OfflineDuplicate,
            };
        }
    }
    // 先验证场次，再推进观测序号及在线状态。迟到的前场回包不能抹掉已收到的离线证据。
    let mut reliable =
        reliable_from_observation(platform, started_at, started_source, start_from_response);
    let mut broadcast_changed = false;
    if let Some((stored, no, rotated_from)) = soop {
        // The same broadcast can report minute precision in favorites, seconds
        // in station metadata, or a new date at midnight. None indicates a cut.
        let old = entry.soop_broadcast.as_deref().or(stored);
        broadcast_changed = old.is_some_and(|id| id != no);
        if broadcast_changed && entry.previous_soop_broadcasts.contains(&no) {
            return Verdict::Stale;
        }
        if broadcast_changed {
            if rotated_from.is_some() && !entry.ended {
                if rotated_from != old {
                    return Verdict::Stale;
                }
                broadcast_changed = false;
            }
            if let Some(old) = old {
                if entry.previous_soop_broadcasts.len() == 32 {
                    entry.previous_soop_broadcasts.pop_front();
                }
                entry.previous_soop_broadcasts.push_back(old.to_owned());
            }
        }
        if !broadcast_changed && !entry.ended {
            reliable = entry.committed_start.or(reliable);
        }
        entry.soop_broadcast = Some(no);
    }
    if is_live
        && !broadcast_changed
        && platform != Some("soop")
        && reliable
            .zip(entry.committed_start)
            .is_some_and(|(new, old)| new < old)
    {
        return Verdict::Stale;
    }
    if obs_id != 0 {
        entry.last_obs = obs_id;
    }
    if is_live {
        let was_ended = entry.ended || broadcast_changed;
        if let Some(value) = started_at {
            if entry.session_started != Some(value) || entry.ended {
                entry.session_started = Some(value);
                entry.session_source = started_source;
            } else if started_source == Some(crate::platform::douyin::START_SOURCE_START) {
                // 同一场后续观测拿到可靠 start_time 时补全/升级来源，不被 create_time 降级。
                entry.session_source = started_source;
            }
        } else if entry.ended {
            entry.session_source = None;
        }
        entry.ended = false;
        entry.offline_count = 0;
        entry.ready_token = 0;
        entry.last_live = Some(true);

        if was_ended {
            entry.pending_during_capture = false;
            // 确认下播后的下一次有效在播就是新场，不要求平台提供开播时间。
            entry.pending_after_offline = true;
            entry.pending_start = reliable;
            entry.pending_source = reliable.and(started_source);
            entry.pending_title = title.map(str::to_string);
            entry.pending_explicit_empty = explicit_empty_title && title.is_none();
            return Verdict::Live;
        }
        if entry.pending_after_offline {
            if reliable.is_some() {
                entry.pending_start = reliable;
                entry.pending_source = started_source;
            }
            if let Some(title) = title {
                entry.pending_title = Some(title.to_owned());
                entry.pending_explicit_empty = false;
            } else if explicit_empty_title {
                entry.pending_explicit_empty = true;
            }
            return Verdict::Live;
        }
        match reliable {
            Some(new) if entry.committed_start.is_some_and(|old| new > old) => {
                // 只保留一个待核实信号。重复回包缺标题时保留本场已核实的标题。
                if entry.pending_start != Some(new) {
                    entry.pending_title = None;
                    entry.pending_explicit_empty = false;
                }
                entry.pending_start = Some(new);
                entry.pending_during_capture = capturing;
                entry.pending_source = started_source;
                if let Some(title) = title {
                    entry.pending_title = Some(title.to_owned());
                    entry.pending_explicit_empty = false;
                } else if explicit_empty_title {
                    entry.pending_explicit_empty = true;
                }
            }
            Some(new) => {
                // 后续新鲜观测恢复旧时间时，撤销疑似换场。第一次拿到可靠时间只建基准。
                entry.pending_start = None;
                entry.pending_source = None;
                entry.pending_title = None;
                entry.pending_explicit_empty = false;
                entry.scene_initialized = true;
                entry.committed_start = Some(new);
                if started_source.is_some() {
                    entry.committed_source = started_source;
                }
                if let Some(title) = title {
                    entry.committed_title = Some(title.to_owned());
                }
                mark_title_refetch_live_observation(entry, title.is_some(), explicit_empty_title);
            }
            None => {
                if entry.pending_start.is_some() {
                    // 单查缺时间不能否定仍有效的同房新场证据；有效标题可补入待确认场次。
                    if let Some(title) = title {
                        entry.pending_title = Some(title.to_owned());
                        entry.pending_explicit_empty = false;
                    } else if explicit_empty_title {
                        entry.pending_explicit_empty = true;
                    }
                } else {
                    entry.scene_initialized = true;
                    if let Some(title) = title {
                        entry.committed_title = Some(title.to_string());
                    }
                    mark_title_refetch_live_observation(
                        entry,
                        title.is_some(),
                        explicit_empty_title,
                    );
                }
            }
        }
        return Verdict::Live;
    }
    // 离线响应可能附带上场时间，不据此修改在播基准。
    entry.last_live = Some(false);
    // 已结算的旧场对后续离线保持静默，直到新有效在播、重新写入或房间移除。
    if entry.ended {
        return Verdict::OfflineDuplicate;
    }
    if entry.offline_count < 2 {
        entry.offline_count += 1;
        if entry.offline_count < 2 {
            return Verdict::OfflinePending;
        }
    }
    // 已到期后的新独立离线重新发令牌，允许增长未知时再次复核；同一 ID 已被上面去重。
    entry.token_seq = entry.token_seq.wrapping_add(1).max(1);
    entry.ready_token = entry.token_seq;
    Verdict::OfflineReady(entry.ready_token)
}

/// 本次在播场次记录的开播时间来源；时间与已知场次不一致或没有记录时返回 None。
pub(crate) fn session_started_source(
    room_id: &str,
    started_at: Option<i64>,
) -> Option<&'static str> {
    let started_at = started_at?;
    let guard = lock();
    let entry = guard.rooms.get(room_id)?;
    (entry.session_started == Some(started_at))
        .then_some(entry.session_source)
        .flatten()
}

/// 从已有 Active（恢复/手动开录）补齐已确认场次基准，避免首次新观测被当基准而漏判换场。
pub(crate) fn seed_scene(
    room_id: &str,
    platform: &str,
    started_at: Option<i64>,
    source: Option<&'static str>,
    title: Option<&str>,
) {
    let mut guard = lock();
    let entry = guard.rooms.entry(room_id.to_string()).or_default();
    if entry.scene_initialized {
        return;
    }
    let reliable = crate::scene::reliable_start_seconds(platform, started_at, source, true);
    entry.scene_initialized = true;
    if let Some(start) = reliable {
        entry.committed_start = Some(start);
        entry.committed_source = source;
    }
    if let Some(title) = title.map(str::trim).filter(|value| !value.is_empty()) {
        entry.committed_title = Some(title.to_string());
    }
}

/// 是否观察到尚待确认的新场信号（可靠更晚开播时间，或确认下播后再次有效在播）。
pub(crate) fn pending_after_offline(room_id: &str) -> bool {
    lock()
        .rooms
        .get(room_id)
        .is_some_and(|entry| entry.pending_after_offline)
}

/// 断流复核缺时间时只丢弃采集期间的猜测。保留断流后独立取得的关注列表时间和已提交的下播。
pub(crate) fn dismiss_unverified_signal(room_id: &str) {
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return;
    };
    if entry.pending_during_capture && !entry.pending_after_offline {
        entry.pending_start = None;
        entry.pending_title = None;
        entry.pending_source = None;
        entry.pending_explicit_empty = false;
        entry.pending_during_capture = false;
    }
}

pub(crate) fn has_pending_scene(room_id: &str) -> bool {
    lock()
        .rooms
        .get(room_id)
        .is_some_and(|entry| entry.pending_start.is_some() || entry.pending_after_offline)
}

/// 补查普通失败后是否仍可沿用原在播判断：未确认离线、无待复核离线/待确认新场。
/// 没有任何证据记录时（直接命令入口）保留既有调用语义，由调用方保证在播。
pub(crate) fn live_judgment_usable(room_id: &str) -> bool {
    lock().rooms.get(room_id).is_none_or(|entry| {
        !entry.ended
            && entry.last_live != Some(false)
            && entry.offline_count == 0
            && entry.ready_token == 0
            && entry.pending_start.is_none()
            && !entry.pending_after_offline
    })
}

pub(crate) fn scene_generation(room_id: &str) -> u64 {
    lock()
        .rooms
        .get(room_id)
        .map_or(0, |entry| entry.scene_generation)
}

/// 已确认场次的标题状态：None 表示尚未初始化场景，Some(None) 表示本场缺少可信标题。
pub(crate) fn committed_title_state(room_id: &str) -> Option<Option<String>> {
    let guard = lock();
    let entry = guard.rooms.get(room_id)?;
    entry
        .scene_initialized
        .then(|| entry.committed_title.clone())
}

/// 已确认场次可用的可信标题；未初始化或本场尚无有效响应标题时返回 None。
pub(crate) fn committed_title(room_id: &str) -> Option<String> {
    committed_title_state(room_id).flatten()
}

/// 为当前场次开始唯一一次标题主动补查；已占用（在途/已结束/受限）时返回 None。
/// 无请求发出前不得调用；凭据把结束作用域限定在本场本次。
pub(crate) fn begin_title_refetch(room_id: &str) -> Option<TitleRefetchPermit> {
    let mut guard = lock();
    let epoch = guard.epochs.get(room_id).copied().unwrap_or(0);
    let entry = guard.rooms.entry(room_id.to_string()).or_default();
    let generation = entry.scene_generation;
    let claimed = match entry.title_refetch {
        TitleRefetchPhase::Unchecked => false,
        TitleRefetchPhase::InFlight { generation: g, .. }
        | TitleRefetchPhase::Completed { generation: g }
        | TitleRefetchPhase::Blocked { generation: g } => g == generation,
    };
    if claimed {
        return None;
    }
    entry.title_refetch_seq = entry.title_refetch_seq.wrapping_add(1).max(1);
    let request = entry.title_refetch_seq;
    entry.title_refetch = TitleRefetchPhase::InFlight {
        generation,
        request,
    };
    Some(TitleRefetchPermit {
        epoch,
        generation,
        request,
    })
}

/// 兼容旧调用：占用当前场次的一次标题补查名额。
#[cfg(test)]
pub(crate) fn claim_title_refetch(room_id: &str) -> bool {
    begin_title_refetch(room_id).is_some()
}

/// 补查完成：返回有效标题、仍缺标题（含明确单查空）或普通失败均可放行缺失判断。
/// 只结束凭据所属的那一次在途请求；换场/过期/已由明确单查空结算的回包不覆盖。
pub(crate) fn complete_title_refetch(room_id: &str, permit: TitleRefetchPermit) -> bool {
    let mut guard = lock();
    if guard.epochs.get(room_id).copied().unwrap_or(0) != permit.epoch {
        return false;
    }
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return false;
    };
    if entry.scene_generation != permit.generation {
        return false;
    }
    if matches!(
        entry.title_refetch,
        TitleRefetchPhase::InFlight { generation, request }
            if generation == permit.generation && request == permit.request
    ) {
        entry.title_refetch = TitleRefetchPhase::Completed {
            generation: permit.generation,
        };
        return true;
    }
    false
}

/// 补查在无有效结论时结束（访问受限、取消、离线、串房/过期等）：解除在途但不冒充已查空。
pub(crate) fn block_title_refetch(room_id: &str, permit: TitleRefetchPermit) -> bool {
    let mut guard = lock();
    if guard.epochs.get(room_id).copied().unwrap_or(0) != permit.epoch {
        return false;
    }
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return false;
    };
    if entry.scene_generation != permit.generation {
        return false;
    }
    if matches!(
        entry.title_refetch,
        TitleRefetchPhase::InFlight { generation, request }
            if generation == permit.generation && request == permit.request
    ) {
        entry.title_refetch = TitleRefetchPhase::Blocked {
            generation: permit.generation,
        };
        return true;
    }
    false
}

/// 观测写入失败等需要撤销本场刚登记的完成标记时使用；不跨场影响新场。
pub(crate) fn block_title_refetch_for_generation(room_id: &str, generation: u64) -> bool {
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return false;
    };
    if entry.scene_generation != generation {
        return false;
    }
    entry.title_refetch = TitleRefetchPhase::Blocked { generation };
    true
}

/// 当前场次标题补查是否已经结束（明确单查空/得到标题/普通失败均算结束）。
pub(crate) fn title_refetch_completed(room_id: &str) -> bool {
    lock().rooms.get(room_id).is_some_and(|entry| {
        matches!(
            entry.title_refetch,
            TitleRefetchPhase::Completed { generation }
                if generation == entry.scene_generation
        )
    })
}

/// 当前场次标题补查是否正在途中；不得把它当成查完仍空而抢先取流。
pub(crate) fn title_refetch_in_flight(room_id: &str) -> bool {
    lock().rooms.get(room_id).is_some_and(|entry| {
        matches!(
            entry.title_refetch,
            TitleRefetchPhase::InFlight { generation, .. }
                if generation == entry.scene_generation
        )
    })
}

/// 当前场次是否已经占用过唯一一次补查名额（在途、结束或受限终态）。
pub(crate) fn title_refetch_claimed(room_id: &str) -> bool {
    lock()
        .rooms
        .get(room_id)
        .is_some_and(|entry| match entry.title_refetch {
            TitleRefetchPhase::Unchecked => false,
            TitleRefetchPhase::InFlight { generation: g, .. }
            | TitleRefetchPhase::Completed { generation: g }
            | TitleRefetchPhase::Blocked { generation: g } => g == entry.scene_generation,
        })
}

/// 房态复核/手动开录拿到本次响应的有效标题后，写回当前已确认场次。
pub(crate) fn note_scene_title(room_id: &str, title: &str) {
    let title = title.trim();
    if title.is_empty() {
        return;
    }
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return;
    };
    entry.scene_initialized = true;
    entry.committed_title = Some(title.to_string());
    if entry.pending_start.is_some() || entry.pending_after_offline {
        entry.pending_title = Some(title.to_string());
        entry.pending_explicit_empty = false;
    }
}

/// 正式确认场次转换：只在这里推进代次并清掉待核实信号，返回最新有效场次依据。
pub(crate) fn confirm_scene(
    room_id: &str,
    platform: &str,
    started_at: Option<i64>,
    source: Option<&'static str>,
    title: Option<&str>,
) -> SceneConfirmation {
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return SceneConfirmation {
            new_scene: false,
            generation: 0,
            started_at: None,
            source: None,
            title: None,
        };
    };
    let incoming = crate::scene::reliable_start_seconds(platform, started_at, source, true);
    let pending = entry.pending_start;
    let after_offline = entry.pending_after_offline;
    let pending_newer = pending.is_some_and(|pending| {
        entry
            .committed_start
            .is_some_and(|committed| pending > committed)
    });
    let incoming_newer = platform != "soop"
        && incoming.is_some_and(|incoming| {
            entry
                .committed_start
                .is_some_and(|committed| incoming > committed)
        });
    let new_scene = after_offline || pending_newer || incoming_newer;
    let pending_explicit_empty = entry.pending_explicit_empty;
    if new_scene {
        entry.scene_generation = entry.scene_generation.wrapping_add(1).max(1);
        entry.title_refetch = TitleRefetchPhase::Unchecked;
        entry.pending_explicit_empty = false;
        entry.scene_initialized = true;
        let chosen = pending.or(incoming);
        entry.committed_start = if after_offline {
            chosen
        } else {
            chosen.or(entry.committed_start)
        };
        entry.committed_source = entry.pending_source.or(source);
        if entry.committed_start.is_none() {
            entry.committed_source = None;
        }
        let incoming_title = title.map(str::trim).filter(|value| !value.is_empty());
        entry.committed_title = entry
            .pending_title
            .clone()
            .or_else(|| incoming_title.map(str::to_string));
        entry.pending_start = None;
        entry.pending_source = None;
        entry.pending_title = None;
        entry.pending_after_offline = false;
        entry.ended = false;
        if entry.committed_title.is_none() && pending_explicit_empty {
            mark_title_refetch_completed(entry);
        }
    } else {
        if let Some(title) = title.map(str::trim).filter(|value| !value.is_empty()) {
            entry.scene_initialized = true;
            entry.committed_title = Some(title.to_string());
        }
        if let Some(incoming) = incoming {
            if entry.committed_start.is_none() {
                entry.scene_initialized = true;
                entry.committed_start = Some(incoming);
                entry.committed_source = source;
            } else if entry.committed_source.is_none() && source.is_some() {
                entry.committed_source = source;
            }
        }
    }
    SceneConfirmation {
        new_scene,
        generation: entry.scene_generation,
        started_at: entry.committed_start,
        source: entry.committed_source,
        title: entry.committed_title.clone(),
    }
}

/// 仅用于测试/诊断读取待核实信号对应的可靠开播时间。
#[cfg(test)]
pub(crate) fn pending_scene_started_at(room_id: &str) -> Option<i64> {
    lock()
        .rooms
        .get(room_id)
        .and_then(|entry| entry.pending_start)
}

/// 新的有效媒体写入：撤销尚未结算或已结算的旧离线证据，但保留观测顺序去重。
pub(crate) fn revoke_offline(room_id: &str) {
    let mut guard = lock();
    if let Some(entry) = guard.rooms.get_mut(room_id) {
        entry.offline_count = 0;
        entry.ready_token = 0;
        entry.ended = false;
    }
}

/// 等待窗口的补查节奏：是否仍有待复核的离线证据（不参与确认计数）。
pub(crate) fn has_pending_offline(room_id: &str) -> bool {
    lock()
        .rooms
        .get(room_id)
        .is_some_and(|entry| entry.offline_count > 0 || entry.ready_token != 0)
}

/// 仅在令牌仍是最新且未出现更新的在播证据时提交下播，保证只结算一次。
pub(crate) fn commit_offline(room_id: &str, token: u64) -> bool {
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return false;
    };
    if entry.ready_token == 0 || entry.ready_token != token || entry.last_live != Some(false) {
        return false;
    }
    entry.ready_token = 0;
    entry.offline_count = 0;
    entry.ended = true;
    // 已确认旧场下播：此前增长期间挂起的新场时间由下一次有效在播重新建立。
    entry.pending_start = None;
    entry.pending_source = None;
    entry.pending_title = None;
    entry.pending_explicit_empty = false;
    entry.pending_after_offline = false;
    true
}

/// 录像仍在增长：丢弃本轮离线证据，保留手停抑制与场次状态。
pub(crate) fn discard_offline(room_id: &str, token: u64) {
    let mut guard = lock();
    let Some(entry) = guard.rooms.get_mut(room_id) else {
        return;
    };
    if entry.ready_token == token {
        entry.ready_token = 0;
        entry.offline_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_observation_counts_once_and_stale_is_rejected() {
        assert_eq!(
            observe_parts("ev-a", 10, false, None),
            Verdict::OfflinePending
        );
        assert_eq!(
            observe_parts("ev-a", 10, false, None),
            Verdict::OfflineDuplicate
        );
        assert_eq!(observe_parts("ev-a", 9, true, None), Verdict::Stale);
        let Verdict::OfflineReady(token) = observe_parts("ev-a", 11, false, None) else {
            panic!("second independent offline should be ready");
        };
        // 同 ID 在到期后也不能重复发出确认。
        assert_eq!(
            observe_parts("ev-a", 11, false, None),
            Verdict::OfflineDuplicate
        );
        assert!(!commit_offline("ev-a", token + 1));
        assert!(commit_offline("ev-a", token));
        assert!(!commit_offline("ev-a", token));
        forget("ev-a");
    }

    #[test]
    fn live_clears_pending_and_growing_discards_round() {
        assert_eq!(
            observe_parts("ev-b", 1, false, None),
            Verdict::OfflinePending
        );
        assert_eq!(observe_parts("ev-b", 2, true, Some(100)), Verdict::Live);
        assert_eq!(
            observe_parts("ev-b", 3, false, Some(100)),
            Verdict::OfflinePending
        );
        let Verdict::OfflineReady(token) = observe_parts("ev-b", 4, false, Some(100)) else {
            panic!("ready expected");
        };
        discard_offline("ev-b", token);
        assert_eq!(
            observe_parts("ev-b", 5, false, Some(100)),
            Verdict::OfflinePending
        );
        let Verdict::OfflineReady(token) = observe_parts("ev-b", 6, false, Some(100)) else {
            panic!("two fresh offlines required after discard");
        };
        // 新在播使旧令牌失效，不能把新场停掉。
        assert_eq!(observe_parts("ev-b", 7, true, Some(200)), Verdict::Live);
        assert!(!commit_offline("ev-b", token));
        forget("ev-b");
    }

    #[test]
    fn ended_session_is_settled_once_until_new_live_or_valid_write() {
        assert_eq!(
            observe_parts("ev-c", 1, false, None),
            Verdict::OfflinePending
        );
        let Verdict::OfflineReady(token) = observe_parts("ev-c", 2, false, None) else {
            panic!("ready expected");
        };
        assert!(commit_offline("ev-c", token));
        // 同一旧场继续报离线（新 ID）也不能重复结算/重复副作用。
        assert_eq!(
            observe_parts("ev-c", 3, false, None),
            Verdict::OfflineDuplicate
        );
        assert_eq!(
            observe_parts("ev-c", 4, false, None),
            Verdict::OfflineDuplicate
        );
        assert!(!has_pending_offline("ev-c"));
        // 重新写入或新在播都能重新开始取证。
        revoke_offline("ev-c");
        assert_eq!(
            observe_parts("ev-c", 5, false, None),
            Verdict::OfflinePending
        );
        assert!(has_pending_offline("ev-c"));
        let Verdict::OfflineReady(token) = observe_parts("ev-c", 6, false, None) else {
            panic!("ready expected after revoke");
        };
        assert!(commit_offline("ev-c", token));
        assert_eq!(observe_parts("ev-c", 7, true, Some(300)), Verdict::Live);
        assert_eq!(
            observe_parts("ev-c", 8, false, Some(300)),
            Verdict::OfflinePending
        );
        forget("ev-c");
    }

    #[test]
    fn room_identity_mismatch_is_rejected_before_evidence_changes() {
        let room: omnirec_ipc::RoomRecord = serde_json::from_value(serde_json::json!({
            "id": "ev-id", "platform": "douyin", "roomKey": "web-rid",
            "canonicalUrl": "https://live.douyin.com/web-rid", "title": "",
            "hostName": "", "note": "", "tags": "", "isLive": false, "autoRecord": false,
            "monitorPaused": false,
            "recordQn": 0, "viewQn": 0, "createdAt": 0, "updatedAt": 0,
            "lastSessionDurationMs": 0, "lastSessionFileSize": 0,
            "internalRoomId": "7000000000000000001"
        }))
        .expect("room fixture");
        let mut info = RoomInfo {
            host_name: String::new(),
            room_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some("other-room".into()),
            extra: serde_json::json!({ "roomId": "7000000000000000002", "_omnirecObservationId": 1 }),
        };
        assert_eq!(observe(&room, &info), Verdict::Stale);
        assert!(!has_pending_offline("ev-id"));
        info.stable_id = Some("web-rid".into());
        info.extra["roomId"] = serde_json::json!("7000000000000000001");
        assert_eq!(observe(&room, &info), Verdict::OfflinePending);
        forget("ev-id");
    }
    #[test]
    fn session_source_prefers_reliable_start_time_and_follows_new_session() {
        use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
        assert_eq!(
            observe_with_source("ev-src", 1, true, Some(1000), Some(START_SOURCE_CREATE)),
            Verdict::Live
        );
        assert_eq!(
            session_started_source("ev-src", Some(1000)),
            Some(START_SOURCE_CREATE)
        );
        assert_eq!(session_started_source("ev-src", None), None);
        assert_eq!(session_started_source("ev-src", Some(999)), None);

        // 同一场后续拿到可靠 start_time 时升级来源，且不被后来的 create_time/缺来源降级。
        observe_with_source("ev-src", 2, true, Some(1000), Some(START_SOURCE_START));
        assert_eq!(
            session_started_source("ev-src", Some(1000)),
            Some(START_SOURCE_START)
        );
        observe_with_source("ev-src", 3, true, Some(1000), Some(START_SOURCE_CREATE));
        assert_eq!(
            session_started_source("ev-src", Some(1000)),
            Some(START_SOURCE_START)
        );
        observe_with_source("ev-src", 4, true, Some(1000), None);
        assert_eq!(
            session_started_source("ev-src", Some(1000)),
            Some(START_SOURCE_START)
        );

        // 换场后来源跟随新场次；旧场时间查询返回 None。
        observe_with_source("ev-src", 5, true, Some(2000), Some(START_SOURCE_CREATE));
        assert_eq!(
            session_started_source("ev-src", Some(2000)),
            Some(START_SOURCE_CREATE)
        );
        assert_eq!(session_started_source("ev-src", Some(1000)), None);

        // 重复的 observation id 不再消费，也不能改写来源。
        assert_eq!(
            observe_with_source("ev-src", 5, true, Some(2000), Some(START_SOURCE_START)),
            Verdict::DuplicateLive
        );
        assert_eq!(
            session_started_source("ev-src", Some(2000)),
            Some(START_SOURCE_CREATE)
        );
        forget("ev-src");
    }

    fn scene_room(id: &str, platform: &str, key: &str) -> omnirec_ipc::RoomRecord {
        serde_json::from_value(serde_json::json!({
            "id": id, "platform": platform, "roomKey": key,
            "canonicalUrl": format!("https://example.invalid/{key}"), "title": "旧标题",
            "hostName": "", "note": "", "tags": "", "isLive": true, "autoRecord": true,
            "monitorPaused": false,
            "recordQn": 0, "viewQn": 0, "createdAt": 0, "updatedAt": 0,
            "lastSessionDurationMs": 0, "lastSessionFileSize": 0,
            "internalRoomId": "100"
        }))
        .expect("room fixture")
    }

    #[test]
    fn soop_rotation_requires_explicit_continuity_and_matching_parent() {
        let mut room = scene_room("soop-rotation", "soop", "007");
        room.internal_room_id = Some("101".into());
        let r = |n: &str, old: &str, rotated: bool| {
            crate::platform::soop::info(
                "007",
                "host",
                &serde_json::json!({
                    "broad_no":n,"user_id":"007","is_rotation":rotated,"previous_broad_no":old
                }),
                Some(1_800_000_000),
            )
            .unwrap()
        };
        assert!(matches!(
            observe(&room, &r("101", "", false)),
            Verdict::Live
        ));
        assert!(matches!(
            observe(&room, &r("102", "99", true)),
            Verdict::Stale
        ));
        assert!(matches!(
            observe(&room, &r("102", "101", true)),
            Verdict::Live
        ));
        assert!(!has_pending_scene(&room.id));
        assert!(matches!(
            observe(&room, &r("101", "", false)),
            Verdict::Stale
        ));
        assert!(matches!(
            observe(&room, &r("103", "102", true)),
            Verdict::Live
        ));
        assert!(!has_pending_scene(&room.id));
        assert!(matches!(
            observe(&room, &r("101", "", false)),
            Verdict::Stale
        ));
        assert!(matches!(
            observe(&room, &r("104", "103", false)),
            Verdict::Live
        ));
        assert!(has_pending_scene(&room.id));
        forget(&room.id);
    }
    #[test]
    fn soop_broadcast_overrides_timestamp_precision_and_midnight() {
        let room = scene_room("soop-precision", "soop", "007");
        let sample = |no: &str, at: i64| {
            crate::platform::soop::info(
                "007",
                "host",
                &serde_json::json!({"broad_no":no,"broad_title":"stream"}),
                Some(at),
            )
            .unwrap()
        };
        let t = 1_800_000_000;
        for at in [t, t + 25, t + 86400, t - 60] {
            let info = sample("100", at);
            assert!(matches!(observe(&room, &info), Verdict::Live));
            assert!(!has_pending_scene(&room.id));
            assert!(!confirm_scene(&room.id, "soop", Some(at), None, None).new_scene);
        }
        assert!(matches!(observe(&room, &sample("101", t)), Verdict::Live));
        assert!(has_pending_scene(&room.id));
        assert!(confirm_scene(&room.id, "soop", Some(t), None, None).new_scene);
        assert!(matches!(observe(&room, &sample("100", t)), Verdict::Stale));
        assert!(!matches_room(&room, &scene_info("wrong host", Some(t))));
        forget(&room.id);
    }

    fn scene_info(title: &str, started_at: Option<i64>) -> RoomInfo {
        RoomInfo {
            host_name: "主播".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at,
            online: None,
            stable_id: Some("100".into()),
            extra: serde_json::json!({ "roomId": "100" }),
        }
    }

    #[test]
    fn new_time_during_capture_cannot_survive_an_inconclusive_recheck_on_its_own() {
        let id = "ev-while-writing";
        let room = scene_room(id, "douyu", "100");
        seed_scene(id, "douyu", Some(100), None, Some("旧标题"));
        let follow = scene_info("新标题", Some(200));
        let single = scene_info("仍在播", None);
        assert_eq!(observe_capture(&room, &follow, true), Verdict::Live);
        assert!(has_pending_scene(id));
        assert_eq!(observe(&room, &single), Verdict::Live);
        dismiss_unverified_signal(id);
        assert!(!has_pending_scene(id));
        assert_eq!(scene_generation(id), 0);
        assert_eq!(observe_capture(&room, &follow, false), Verdict::Live);
        assert_eq!(observe(&room, &single), Verdict::Live);
        dismiss_unverified_signal(id);
        assert_eq!(pending_scene_started_at(id), Some(200));
        forget(id);
    }

    #[test]
    fn douyu_new_time_pending_survives_single_query_without_time() {
        let room = scene_room("ev-douyu", "douyu", "100");
        forget("ev-douyu");
        seed_scene("ev-douyu", "douyu", Some(100), None, Some("旧标题"));
        let follow = scene_info("新标题", Some(200));
        assert_eq!(observe(&room, &follow), Verdict::Live);
        assert!(has_pending_scene("ev-douyu"));
        assert_eq!(pending_scene_started_at("ev-douyu"), Some(200));
        // 断流后单查缺开播时间：不能否定先前关注列表取得的有效新场证据。
        let mut single = scene_info("新标题", None);
        single.room_name = "新标题单查".into();
        assert_eq!(observe(&room, &single), Verdict::Live);
        assert_eq!(pending_scene_started_at("ev-douyu"), Some(200));
        let conf = confirm_scene("ev-douyu", "douyu", None, None, None);
        assert!(conf.new_scene);
        assert_eq!(conf.started_at, Some(200));
        assert_eq!(conf.generation, 1);
        assert_eq!(conf.title.as_deref(), Some("新标题单查"));
        assert!(!has_pending_scene("ev-douyu"));
        // 新场已确认后，明确更早时间迟到回包直接丢弃。
        let old = scene_info("旧回包", Some(100));
        assert_eq!(observe(&room, &old), Verdict::Stale);
        forget("ev-douyu");
    }

    #[test]
    fn backfilled_title_and_start_time_cannot_establish_new_scene() {
        let room = scene_room("ev-backfill", "bilibili", "100");
        forget("ev-backfill");
        seed_scene("ev-backfill", "bilibili", Some(100), None, Some("旧标题"));
        let mut info = scene_info("旧回填标题", Some(100));
        crate::scene::mark_title_from_response(&mut info.extra, false);
        crate::scene::mark_started_at_from_response(&mut info.extra, false);
        assert_eq!(observe(&room, &info), Verdict::Live);
        assert!(!has_pending_scene("ev-backfill"));
        assert_eq!(
            committed_title_state("ev-backfill"),
            Some(Some("旧标题".into())),
            "回填标题不能覆盖已确认场次标题"
        );
        // 真实单查响应拿到新时间与有效标题后，才进入待核实并保留来源标题。
        let fresh = scene_info("新场标题", Some(200));
        assert_eq!(observe(&room, &fresh), Verdict::Live);
        assert!(has_pending_scene("ev-backfill"));
        let conf = confirm_scene(
            "ev-backfill",
            "bilibili",
            Some(200),
            None,
            crate::scene::usable_title(&fresh).as_deref(),
        );
        assert!(conf.new_scene);
        assert_eq!(conf.title.as_deref(), Some("新场标题"));
        assert_eq!(
            committed_title_state("ev-backfill"),
            Some(Some("新场标题".into()))
        );
        forget("ev-backfill");
    }

    #[test]
    fn title_refetch_is_claimed_once_per_room_scene_and_resets_on_new_scene() {
        let id = "ev-title-claim";
        forget(id);
        assert!(!title_refetch_claimed(id));
        assert!(claim_title_refetch(id));
        assert!(title_refetch_claimed(id));
        assert!(!claim_title_refetch(id), "同场第二次不得再主动补查");
        seed_scene(id, "bilibili", Some(100), None, None);
        assert_eq!(observe_parts(id, 1, true, Some(100)), Verdict::Live);
        assert_eq!(committed_title(id), None);
        assert_eq!(
            observe(
                &scene_room(id, "bilibili", "100"),
                &scene_info("本场标题", Some(100))
            ),
            Verdict::Live
        );
        assert_eq!(committed_title(id).as_deref(), Some("本场标题"));
        // 确认新场后重置一次补查机会，旧场标题不再穿透。
        let conf = confirm_scene(id, "bilibili", Some(200), None, None);
        assert!(conf.new_scene);
        assert_eq!(committed_title(id), None);
        assert!(!title_refetch_claimed(id));
        assert!(claim_title_refetch(id));
        forget(id);
    }

    #[test]
    fn title_refetch_progress_distinguishes_inflight_completed_and_blocked() {
        let id = "ev-refetch-progress";
        forget(id);
        assert!(!title_refetch_in_flight(id));
        assert!(!title_refetch_completed(id));
        assert!(!title_refetch_claimed(id));
        let permit = begin_title_refetch(id).expect("首次应可占用");
        assert!(title_refetch_in_flight(id));
        assert!(!title_refetch_completed(id));
        assert!(title_refetch_claimed(id));
        assert!(begin_title_refetch(id).is_none(), "在途不得重复补查");
        assert!(block_title_refetch(id, permit));
        assert!(!title_refetch_in_flight(id));
        assert!(!title_refetch_completed(id), "访问阻断/取消不得当作已查空");
        assert!(title_refetch_claimed(id));
        assert!(begin_title_refetch(id).is_none(), "已发起补查不因失败重置");
        forget(id);

        let permit = begin_title_refetch(id).expect("新场/新记录可重新占用");
        assert!(complete_title_refetch(id, permit));
        assert!(!title_refetch_in_flight(id));
        assert!(title_refetch_completed(id));
        assert!(title_refetch_claimed(id));
        assert!(begin_title_refetch(id).is_none(), "同场结束不得重复补查");
        forget(id);
        assert!(!title_refetch_completed(id));
        assert!(!title_refetch_in_flight(id));
    }

    #[test]
    fn old_refetch_cannot_finish_the_first_request_after_readding_a_room() {
        let id = "refetch-readded-286";
        let old = begin_title_refetch(id).unwrap();
        bump_epoch(id);
        forget(id);
        let fresh = begin_title_refetch(id).unwrap();
        assert!(!complete_title_refetch(id, old));
        assert!(!block_title_refetch(id, old));
        assert!(title_refetch_in_flight(id));
        assert!(complete_title_refetch(id, fresh));
        forget(id);
    }

    #[test]
    fn old_refetch_permit_only_ends_its_own_scene_request() {
        let id = "ev-refetch-old-permit";
        forget(id);
        seed_scene(id, "bilibili", Some(100), None, Some("旧标题"));
        let old = begin_title_refetch(id).expect("第一场占用");
        assert_eq!(observe_parts(id, 1, true, Some(200)), Verdict::Live);
        assert!(has_pending_scene(id));
        let conf = confirm_scene(id, "bilibili", Some(200), None, None);
        assert!(conf.new_scene);
        assert_eq!(conf.generation, 1);
        assert!(!title_refetch_in_flight(id), "换场清空旧在途");
        assert!(!title_refetch_completed(id));
        assert!(!complete_title_refetch(id, old), "旧回包不得结束新场补查");
        assert!(!block_title_refetch(id, old));
        assert!(!title_refetch_completed(id));
        let fresh = begin_title_refetch(id).expect("新场重新拥有一次补查");
        assert!(title_refetch_in_flight(id));
        assert!(!complete_title_refetch(id, old), "新场在途不被旧凭据结束");
        assert!(title_refetch_in_flight(id));
        assert!(complete_title_refetch(id, fresh));
        assert!(title_refetch_completed(id));
        assert!(!title_refetch_in_flight(id));
        forget(id);
    }

    #[test]
    fn explicit_empty_single_query_completes_first_scene_and_confirmed_new_scene() {
        let id = "ev-explicit-empty-first";
        forget(id);
        let room = scene_room(id, "douyu", "100");
        let mut empty = scene_info("", Some(100));
        crate::scene::mark_title_from_response(&mut empty.extra, true);
        crate::scene::mark_title_explicit_empty(&mut empty.extra, true);
        assert!(crate::scene::explicit_empty_title(&empty));
        assert_eq!(observe(&room, &empty), Verdict::Live);
        assert!(title_refetch_completed(id));
        assert!(!title_refetch_in_flight(id));

        // 既有可信标题优先于后续明确空白，不被清掉。
        let mut titled = scene_info("今晚决赛", Some(100));
        crate::scene::mark_title_from_response(&mut titled.extra, true);
        assert_eq!(observe(&room, &titled), Verdict::Live);
        assert_eq!(committed_title(id).as_deref(), Some("今晚决赛"));
        let mut blank = scene_info("", Some(100));
        crate::scene::mark_title_from_response(&mut blank.extra, true);
        crate::scene::mark_title_explicit_empty(&mut blank.extra, true);
        assert_eq!(observe(&room, &blank), Verdict::Live);
        assert_eq!(committed_title(id).as_deref(), Some("今晚决赛"));
        forget(id);

        // 占位/回填不是明确单房查空，不得登记为已结束。
        for (id, name, from_response) in [
            ("ev-explicit-placeholder", "-", true),
            ("ev-explicit-backfill", "", false),
        ] {
            forget(id);
            let room = scene_room(id, "douyu", "100");
            let mut info = scene_info(name, Some(100));
            crate::scene::mark_title_from_response(&mut info.extra, from_response);
            assert_eq!(observe(&room, &info), Verdict::Live);
            assert!(!title_refetch_completed(id), "{id}: 非明确单房查空");
            forget(id);
        }

        // 换场：单查空属于待确认新场，确认前不结束旧场；确认后带入新场作为已结束。
        let id = "ev-explicit-empty-new-scene";
        forget(id);
        let old_room = scene_room(id, "douyu", "100");
        seed_scene(id, "douyu", Some(100), None, Some("旧标题"));
        let mut pending_empty = scene_info("", Some(200));
        crate::scene::mark_title_from_response(&mut pending_empty.extra, true);
        crate::scene::mark_title_explicit_empty(&mut pending_empty.extra, true);
        assert_eq!(observe(&old_room, &pending_empty), Verdict::Live);
        assert!(has_pending_scene(id));
        assert!(!title_refetch_completed(id), "待确认新场不能提前结束旧场");
        let conf = confirm_scene(id, "douyu", Some(200), None, None);
        assert!(conf.new_scene);
        assert_eq!(conf.generation, 1);
        assert_eq!(committed_title(id), None);
        assert!(title_refetch_completed(id), "确认换场后明确单查空归入新场");
        assert!(!title_refetch_in_flight(id));
        forget(id);
    }

    #[test]
    fn same_scene_title_change_is_kept_but_pending_title_not_used_as_new() {
        let room = scene_room("ev-title", "bilibili", "100");
        forget("ev-title");
        seed_scene("ev-title", "bilibili", Some(100), None, Some("旧标题"));
        let same = scene_info("同场真标题", Some(100));
        assert_eq!(observe(&room, &same), Verdict::Live);
        assert_eq!(
            committed_title_state("ev-title"),
            Some(Some("同场真标题".into()))
        );
        let newer = scene_info("新场标题", Some(200));
        assert_eq!(observe(&room, &newer), Verdict::Live);
        assert_eq!(pending_scene_started_at("ev-title"), Some(200));
        assert_eq!(
            committed_title_state("ev-title"),
            Some(Some("同场真标题".into())),
            "待核实新场标题不得提前穿透旧场已确认标题"
        );
        forget("ev-title");
    }
}

#[cfg(test)]
mod scene_order_tests {
    use super::*;
    #[test]
    fn fresh_correction_cancels_suspicion_but_stale_reply_cannot_change_offline_proof() {
        let id = "283-time-correction";
        assert_eq!(observe_parts(id, 1, true, Some(1700000000)), Verdict::Live);
        assert_eq!(observe_parts(id, 2, true, Some(1700000500)), Verdict::Live);
        assert_eq!(pending_scene_started_at(id), Some(1700000500));
        assert_eq!(
            observe_parts(id, 3, true, Some(1700000000000)),
            Verdict::Live
        );
        assert!(!has_pending_scene(id));
        assert_eq!(observe_parts(id, 4, false, None), Verdict::OfflinePending);
        assert_eq!(observe_parts(id, 5, true, Some(1699990000)), Verdict::Stale);
        assert!(matches!(
            observe_parts(id, 6, false, None),
            Verdict::OfflineReady(_)
        ));
    }
    #[test]
    fn missing_time_after_offline_requires_new_live_and_advances_only_once() {
        let id = "283-offline-generation";
        observe_parts(id, 1, true, None);
        assert_eq!(observe_parts(id, 2, false, None), Verdict::OfflinePending);
        assert_eq!(observe_parts(id, 2, false, None), Verdict::OfflineDuplicate);
        let Verdict::OfflineReady(token) = observe_parts(id, 3, false, None) else {
            panic!()
        };
        assert!(commit_offline(id, token));
        assert_eq!(observe_parts(id, 4, true, None), Verdict::Live);
        let scene = confirm_scene(id, "douyu", None, None, None);
        assert!(scene.new_scene);
        assert_eq!(scene.generation, 1);
        assert!(!confirm_scene(id, "douyu", None, None, Some("same")).new_scene);
        assert_eq!(scene_generation(id), 1);
    }
}
