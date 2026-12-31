//! Per-action evidence. A successful view does not constitute a recording grant.
use super::{flag, text, upstream, Error, StreamPlan, Value};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};

static APP: OnceLock<AppHandle> = OnceLock::new();
pub(crate) fn init(app: &AppHandle) {
    let _ = APP.set(app.clone());
}

struct Sample {
    owner: u64,
    // Order independent tier requests by start, even when replies are reversed.
    // None means this action has no evidence yet, regardless of the other action.
    updated: [Option<Instant>; 2],
    status: [&'static str; 2],
    // Station hints can prompt a recheck, but never override a media refusal
    // if the same hint was already present when the platform refused.
    allowed_at_check: [bool; 2],
}
type Evidence = HashMap<(String, String), Sample>;
static EVIDENCE: LazyLock<Mutex<Evidence>> = LazyLock::new(Default::default);
pub(super) fn denied(v: &Value) -> bool {
    v.as_bool() == Some(false) || matches!(text(v).to_lowercase().as_str(), "n" | "0" | "false")
}
pub(super) fn record_blocked(room: &Value, channel: &Value) -> bool {
    flag(&room["soopRecordBlocked"])
        || denied(&channel["CAN_RECORD"])
        || flag(&channel["RECORDING_PROHIBITED"])
}
pub(super) fn check(room: &Value, channel: &Value, recording: bool) -> Result<(), Error> {
    if flag(&channel["DRM"]) || flag(&room["soopViewBlocked"]) || denied(&channel["CAN_WATCH"]) {
        return Err(upstream(-613, "SOOP 当前媒体不可访问"));
    }
    if recording && record_blocked(room, channel) {
        return Err(upstream(-612, "SOOP 本场不允许录制"));
    }
    Ok(())
}
const EVIDENCE_TTL: Duration = Duration::from_secs(1800);
impl Sample {
    fn current(&self) -> [&'static str; 2] {
        std::array::from_fn(|i| {
            if self.updated[i].is_some_and(|at| at.elapsed() < EVIDENCE_TTL) {
                self.status[i]
            } else {
                "unknown"
            }
        })
    }
}
fn label(code: &'static str) -> &'static str {
    match code {
        "soop_record_denied" | "soop_watch_denied" => "denied",
        "soop_room_password" | "soop_room_password_invalid" => "password",
        "soop_login" => "login",
        "soop_subscription" => "subscription",
        "soop_age" => "age",
        "soop_region" => "region",
        "soop_restricted" => "restricted",
        "available" => "available",
        _ => "unknown",
    }
}

pub(crate) fn is_restriction(code: &'static str) -> bool {
    !matches!(label(code), "unknown" | "available")
}

fn changed() {
    if let Some(app) = APP.get() {
        // A shared renewal can update hundreds of room permissions in one burst.
        use std::sync::atomic::{AtomicBool, Ordering};
        static PENDING: AtomicBool = AtomicBool::new(false);
        if !PENDING.swap(true, Ordering::AcqRel) {
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                PENDING.store(false, Ordering::Release);
                let _ = app.emit(crate::recorder::EVENT_ROOMS_CHANGED, ());
            });
        }
    }
}
pub(crate) fn clear(id: &str) {
    EVIDENCE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(channel, _), _| channel != id);
    changed();
}

// Retire all previous media grants immediately. An account recovery does not
// turn a subscription, password or recording prohibition into permission.
pub(crate) fn suspend(previous: u64, next: u64) {
    let mut map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    for sample in map.values_mut().filter(|s| s.owner == previous) {
        sample.owner = next;
        for value in &mut sample.status {
            if *value == "available" {
                *value = "unknown";
            }
        }
    }
    drop(map);
    changed();
}

pub(crate) fn session_restored() {
    let mut map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    for sample in map.values_mut() {
        for value in &mut sample.status {
            if *value == "soop_login" {
                *value = "unknown";
            }
        }
    }
    drop(map);
    changed();
}

pub(crate) fn clear_after_login() {
    EVIDENCE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    changed();
}

// A password edit cannot cancel a separate recording prohibition.
pub(crate) fn password_changed(id: &str) {
    let mut map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    for ((channel, _), sample) in map.iter_mut() {
        if channel == id {
            for (i, value) in sample.status.iter_mut().enumerate() {
                if matches!(
                    *value,
                    "soop_room_password" | "soop_room_password_invalid" | "available"
                ) {
                    *value = "unknown";
                    sample.updated[i] = Some(Instant::now());
                }
            }
        }
    }
    drop(map);
    changed();
}

fn hints(extra: &Value) -> [bool; 2] {
    [
        flag(&extra["soopViewAllowed"]),
        flag(&extra["soopRecordAllowed"]),
    ]
}

#[cfg(test)]
pub(crate) fn observe(
    id: &str,
    extra: &Value,
    owner: u64,
    recording: bool,
    result: &Result<StreamPlan, Error>,
) {
    observe_at(id, extra, owner, recording, result, Instant::now()).unwrap();
}

pub(super) fn observe_at(
    id: &str,
    extra: &Value,
    owner: u64,
    recording: bool,
    result: &Result<StreamPlan, Error>,
    started: Instant,
) -> Result<(), Error> {
    let value = match result {
        Ok(_) => "available",
        Err(e) if is_restriction(e.code()) => e.code(),
        _ => return Ok(()),
    };
    let no = text(&extra["roomId"]);
    if no.is_empty() {
        return Ok(());
    }
    let mut map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    if owner != crate::soop_auth::identity() {
        return Ok(());
    }
    // Reads check TTL independently. Sweep once per minute or identity change,
    // rather than scanning the whole table for each room in a recovery wave.
    static LAST_SWEEP: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
    let mut sweep = LAST_SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    if sweep.is_none_or(|(last, at)| last != owner || at.elapsed() >= Duration::from_secs(60)) {
        map.retain(|_, s| {
            s.owner == owner
                && s.updated
                    .iter()
                    .flatten()
                    .any(|time| time.elapsed() < EVIDENCE_TTL)
        });
        *sweep = Some((owner, Instant::now()));
    }
    drop(sweep);
    let sample = map.entry((id.into(), no)).or_insert_with(|| Sample {
        owner,
        updated: [None; 2],
        status: ["unknown"; 2],
        allowed_at_check: [false; 2],
    });
    let prior = sample.current();
    let index = usize::from(recording);
    if result.is_ok() && Some(started) < sample.updated[index] && prior[index] != "available" {
        // A late successful response must not reach the player or the broker cache.
        return Err(upstream(-608, "SOOP 访问权限已变化，请重新确认"));
    }
    let allowed = hints(extra);
    let mut write = |i: usize, code| {
        if Some(started) < sample.updated[i] {
            return;
        }
        sample.updated[i] = Some(started);
        sample.status[i] = code;
        sample.allowed_at_check[i] = allowed[i];
    };
    if value == "soop_watch_denied" {
        write(0, value);
        if prior[1] != "soop_record_denied" {
            write(1, value);
        }
    } else {
        write(index, value);
        // A successful watch can lift a derived watch block only. Never
        // turn that success into a recording grant or clear a record-only ban.
        if !recording && value == "available" && prior[1] == "soop_watch_denied" {
            write(1, "unknown");
        }
    }
    let notify = prior != sample.current();
    drop(map);
    if notify {
        changed();
    }
    Ok(())
}

fn key(room: &omnirec_ipc::RoomRecord) -> Option<(String, String)> {
    if room.platform != super::ID || !room.is_live {
        return None;
    }
    Some((room.room_key.clone(), room.internal_room_id.clone()?))
}

fn current(room: &omnirec_ipc::RoomRecord) -> [&'static str; 2] {
    let Some(key) = key(room) else {
        return ["unknown"; 2];
    };
    let map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&key)
        .filter(|s| s.owner == crate::soop_auth::identity())
        .map_or(["unknown"; 2], Sample::current)
}

pub(crate) fn record_block(room: &omnirec_ipc::RoomRecord) -> Option<&'static str> {
    let code = current(room)[1];
    is_restriction(code).then_some(code)
}

// A previously cached tier may predate a refusal of this action on another
// tier. Never use a viewing grant to validate a recording plan or vice versa.
pub(crate) fn can_reuse(id: &str, plan: &StreamPlan, recording: bool, at: Instant) -> bool {
    let Some(no) = plan
        .groups
        .first()
        .and_then(|g| g.candidates.first())
        .and_then(|c| c.attrs.get("broadNo"))
    else {
        return false;
    };
    let index = usize::from(recording);
    EVIDENCE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(id.into(), no.clone()))
        .is_some_and(|s| {
            s.owner == crate::soop_auth::identity()
                && s.current()[index] == "available"
                && s.updated[index].is_some_and(|updated| updated <= at)
        })
}

pub(crate) fn status(room: &omnirec_ipc::RoomRecord) -> Option<[String; 2]> {
    (room.platform == super::ID && room.is_live)
        .then(|| current(room).map(|code| label(code).to_owned()))
}

// Only a committed fresh station observation may release a denial early.
// A missing field (including favorite-list snapshots) is not permission.
pub(crate) fn recheck_on_change(room: &omnirec_ipc::RoomRecord, info: &super::RoomInfo) -> bool {
    let Some(key) = key(room) else { return false };
    let Some(start) = crate::broker::room_observation_start(info) else {
        return false;
    };
    if text(&info.extra["roomId"]) != key.1 || info.stable_id.as_ref() != Some(&key.0) {
        return false;
    }
    let mut map = EVIDENCE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = map
        .get_mut(&key)
        .filter(|s| s.owner == crate::soop_auth::identity())
    else {
        return false;
    };
    let prior = s.current();
    let allowed = hints(&info.extra);
    if Some(start) > s.updated[0] && flag(&info.extra["soopViewBlocked"]) {
        s.allowed_at_check[0] = false;
        s.status[0] = "soop_watch_denied";
        s.updated[0] = Some(start);
        if Some(start) > s.updated[1]
            && prior[1] != "soop_record_denied"
            && !flag(&info.extra["soopRecordBlocked"])
        {
            s.status[1] = "soop_watch_denied";
            s.updated[1] = Some(start);
        }
    }
    if Some(start) > s.updated[1] && flag(&info.extra["soopRecordBlocked"]) {
        s.allowed_at_check[1] = false;
        s.status[1] = "soop_record_denied";
        s.updated[1] = Some(start);
    }
    let watch_restored = Some(start) > s.updated[0]
        && allowed[0]
        && !s.allowed_at_check[0]
        && prior[0] == "soop_watch_denied";
    if watch_restored {
        s.status[0] = "unknown";
        s.updated[0] = Some(start);
        if Some(start) > s.updated[1] && s.status[1] == "soop_watch_denied" {
            s.status[1] = "unknown";
            s.updated[1] = Some(start);
        }
    }
    if Some(start) > s.updated[1]
        && allowed[1]
        && !s.allowed_at_check[1]
        && prior[1] == "soop_record_denied"
    {
        s.status[1] = "unknown";
        s.updated[1] = Some(start);
    }
    prior != s.current()
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn soop_same_account_recovery_only_removes_login_evidence() {
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let owner = crate::soop_auth::identity();
        let id = "qa_recovery";
        let extra = json!({"roomId":"92768"});
        for code in [-612, -614, -615, -605, -616, -610] {
            let denied = upstream(code, "");
            let expected = denied.code();
            observe(id, &extra, owner, true, &Err(denied));
            observe(id, &extra, owner, false, &Err(upstream(-606, "")));
            session_restored();
            let map = EVIDENCE.lock().unwrap();
            assert_eq!(
                map[&(id.into(), "92768".into())].current(),
                ["unknown", expected]
            );
        }
        observe(id, &extra, owner, true, &Err(upstream(-606, "")));
        session_restored();
        assert_eq!(
            EVIDENCE.lock().unwrap()[&(id.into(), "92768".into())].current(),
            ["unknown", "unknown"]
        );
        clear(id);
    }
    #[tokio::test]
    async fn soop_late_media_results_cannot_undo_a_newer_decision() {
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let owner = crate::soop_auth::identity();
        let id = "qa_delayed";
        let extra = json!({"roomId":"548"});
        let earlier = Instant::now() - Duration::from_secs(1);
        let grant = Ok(StreamPlan {
            groups: vec![],
            qualities: vec![],
        });
        let refusal = Err(upstream(-612, ""));
        observe(id, &extra, owner, true, &refusal);
        assert!(observe_at(id, &extra, owner, true, &grant, earlier).is_err());
        // A recording refusal must not invalidate an independent in-flight view.
        observe_at(id, &extra, owner, false, &grant, earlier).unwrap();
        let status = || EVIDENCE.lock().unwrap()[&(id.into(), "548".into())].current();
        assert_eq!(status(), ["available", "soop_record_denied"]);
        observe(id, &extra, owner, true, &grant);
        observe_at(id, &extra, owner, true, &refusal, earlier).unwrap();
        assert_eq!(status(), ["available", "available"]);
        clear(id);
    }

    #[test]
    fn soop_watch_refresh_cannot_renew_old_recording_evidence() {
        let now = Instant::now();
        let sample = Sample {
            owner: 1,
            allowed_at_check: [false; 2],
            status: ["available", "soop_record_denied"],
            updated: [Some(now), Some(now - EVIDENCE_TTL)],
        };
        assert_eq!(sample.current(), ["available", "unknown"]);
        assert!(record_blocked(
            &Value::Null,
            &json!({"RECORDING_PROHIBITED":"Y"})
        ));
    }
    #[test]
    fn soop_view_grant_does_not_grant_recording() {
        for (r, c) in [
            (json!({"soopRecordBlocked":true}), Value::Null),
            (Value::Null, json!({"CAN_RECORD":"N"})),
        ] {
            assert!(check(&r, &c, false).is_ok());
            let e = check(&r, &c, true).unwrap_err();
            assert!(e.prevents_alternate());
            assert_eq!(e.code(), "soop_record_denied");
        }
        for c in [json!({"DRM":"Y"}), json!({"CAN_WATCH":false})] {
            for rec in [true, false] {
                assert!(check(&Value::Null, &c, rec).is_err());
            }
        }
        assert!(check(&Value::Null, &json!({"DRM":"N"}), true).is_ok());
    }

    #[tokio::test]
    async fn soop_password_changed_clears_both_missing_and_invalid_password_evidence() {
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let owner = crate::soop_auth::identity();
        let id = "qa_pw_evidence";
        let extra = json!({"roomId": "777"});
        for code in [-605, -607] {
            let err: Result<StreamPlan, Error> = Err(upstream(code, ""));
            observe(id, &extra, owner, true, &err);
            let status = EVIDENCE.lock().unwrap()[&(id.into(), "777".into())].current();
            assert_eq!(label(status[1]), "password");
            password_changed(id);
            let cleared = EVIDENCE.lock().unwrap()[&(id.into(), "777".into())].current();
            assert_eq!(cleared[1], "unknown");
        }
        clear(id);
    }
}
