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

#[derive(Default)]
struct RoomEvidence {
    last_obs: u64,
    last_live: Option<bool>,
    session_started: Option<i64>,
    /// 最近一次在播房态的开播时间来源（仅 start_time 可用于抖音同场判定）。
    session_source: Option<&'static str>,
    offline_count: u8,
    ready_token: u64,
    token_seq: u64,
    ended: bool,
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
    if !matches_room(room, info) {
        return Verdict::Stale;
    }
    observe_with_source(
        &room.id,
        crate::broker::observation_id(info),
        info.is_live,
        info.started_at,
        crate::platform::douyin::start_source_of(&info.extra),
    )
}

pub(crate) fn observe_parts(
    room_id: &str,
    obs_id: u64,
    is_live: bool,
    started_at: Option<i64>,
) -> Verdict {
    observe_with_source(room_id, obs_id, is_live, started_at, None)
}

fn observe_with_source(
    room_id: &str,
    obs_id: u64,
    is_live: bool,
    started_at: Option<i64>,
    started_source: Option<&'static str>,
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
    if obs_id != 0 {
        entry.last_obs = obs_id;
    }
    if is_live {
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
        return Verdict::Live;
    }
    // 平台给出不同开播时间：视为换场，旧场离线计数作废。
    if started_at.is_some()
        && entry.session_started.is_some()
        && entry.session_started != started_at
    {
        entry.session_started = started_at;
        entry.session_source = started_source;
        entry.offline_count = 0;
        entry.ready_token = 0;
    }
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
}
