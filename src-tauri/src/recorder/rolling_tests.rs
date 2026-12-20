//! 批次 4 · 滚动重建次数、场次确认与监控接管单测（U06 / U07 / U08）。

use std::time::{Duration, Instant};

use super::tests::{dummy_child, stop_test_active, test_active, test_recorder};
use super::*;
use crate::monitor::evidence::{self, Verdict};
use crate::recorder::huya_retry::{ROLLING_MAX_RESTARTS, ROLLING_WINDOW_MS};

const LIVE: i64 = 1_700_000_000;

#[test]
fn u06_rolling_limit_boundaries_and_retained_spawn_attempt() {
    let mut rec = test_recorder("u06");
    let room = "u06-room";
    let live = Some(LIVE);
    let base = rec.mono_now_ms();
    for i in 0..(ROLLING_MAX_RESTARTS - 1) {
        assert!(rec.try_record_restart(room, live, base + i as i64 * 1_000));
    }
    assert_eq!(
        rec.auto_start_rolling_remaining_ms(room),
        None,
        "未满额不返回剩余等待"
    );
    // 预查与启动前取消不扣次、不改变场次归属。
    assert!(rec.can_restart(room, base + 11_000));
    assert_eq!(rec.rolling_restart_count(room, base + 11_000), 11);
    assert_eq!(rec.rolling_restart_count(room, base + 11_000), 11);
    // 第 12 次真正发起即占用；即使随后启动失败也不回滚。
    assert!(rec.try_record_restart(room, live, base + 11_000));
    assert_eq!(rec.rolling_restart_count(room, base + 11_000), 12);
    assert!(!rec.try_record_restart(room, live, base + 11_001));
    let remaining = rec
        .auto_start_rolling_remaining_ms(room)
        .expect("满额应返回最早到期剩余时间");
    assert!(
        remaining > 0 && remaining <= ROLLING_WINDOW_MS,
        "剩余等待应在窗口内：{remaining}"
    );
    // 最早一条到期后只释放对应名额，其他房间不受影响。
    rec.clock_anchor = Instant::now() - Duration::from_secs(602);
    assert_eq!(rec.auto_start_rolling_remaining_ms(room), None);
    assert!(rec.can_restart(room, rec.mono_now_ms()));
    assert!(rec.can_restart("u06-other-room", rec.mono_now_ms()));
}

#[test]
fn u07_rolling_limit_defers_auto_without_failure_or_cooldown_and_manual_continues() {
    let mut rec = test_recorder("u07");
    let room = "u07-room";
    let live = Some(LIVE);
    let base = rec.mono_now_ms();
    for i in 0..ROLLING_MAX_RESTARTS {
        assert!(rec.try_record_restart(room, live, base + i as i64 * 1_000));
    }
    let err = rec
        .reject_rolling_limited_auto_start(room, true)
        .expect_err("满额必须跳过自动开录");
    assert!(auto_start_stopped(&err));
    assert!(!start_failure_is_counted(&err));
    assert!(!rec.in_start_cooldown(room));
    assert_eq!(rec.last_error(room), None);
    // 连续多轮满额检查仍不污染失败计数，也不清滚动次数。
    for _ in 0..3 {
        assert!(rec.reject_rolling_limited_auto_start(room, true).is_err());
    }
    assert!(!rec.in_start_cooldown(room));
    assert_eq!(rec.last_error(room), None);
    // 手动开录只豁免自动限制，不清除滚动次数。
    assert!(rec.reject_rolling_limited_auto_start(room, false).is_ok());
    assert_eq!(rec.rolling_restart_count(room, base), 12);

    // 到期只恢复自动开录资格，不修改其他保护计数。
    rec.note_start_failure(room);
    rec.note_start_failure(room);
    rec.note_start_failure(room);
    assert!(rec.in_start_cooldown(room));
    rec.clock_anchor = Instant::now() - Duration::from_secs(602);
    assert!(rec.reject_rolling_limited_auto_start(room, true).is_ok());
    assert!(
        rec.in_start_cooldown(room),
        "滚动到期不能越过仍有效的开录冷却"
    );
}

#[test]
fn u08_scene_confirmation_handles_missing_stale_douyin_and_isolation() {
    let rec = test_recorder("u08");
    let room = "u08-room";
    let other_platform_same_key = "u08-room-other-platform";
    let live = Some(LIVE);
    let base = rec.mono_now_ms();
    for i in 0..ROLLING_MAX_RESTARTS {
        assert!(rec.try_record_restart(room, live, base + i as i64));
    }
    // 同场换出口/切画质/另存分片只沿用 Recorder 级记录。
    assert!(!rec.confirm_rolling_scene(room, "bilibili", live, None));
    assert_eq!(rec.rolling_restart_count(room, base + 20), 12);
    assert_eq!(
        rec.rolling_restart_count(room, base + 20),
        12,
        "未确认新场前预查不释放旧场限制"
    );
    // 旧回包更早时间、缺时间都不能清空或回退当前场次。
    assert!(!rec.confirm_rolling_scene(room, "bilibili", Some(LIVE - 1), None));
    assert!(!rec.confirm_rolling_scene(room, "bilibili", None, None));
    assert_eq!(rec.rolling_restart_count(room, base + 20), 12);
    // 其他平台即使公开房号相同，内部 room_id 不同也互不影响。
    assert!(rec.can_restart(other_platform_same_key, base + 20));
    // 可靠时间确认新场才清空旧场记录。
    assert!(rec.confirm_rolling_scene(room, "bilibili", Some(LIVE + 120), None));
    assert_eq!(rec.rolling_restart_count(room, base + 20), 0);

    // 抖音只有双方都是可靠 start_time 才按时间判换场，create_time 不代替。
    let rec_dy = test_recorder("u08-douyin");
    let dy = "u08-douyin-room";
    for i in 0..ROLLING_MAX_RESTARTS {
        assert!(rec_dy.try_record_restart(dy, live, base + i as i64));
    }
    use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
    assert!(!rec_dy.confirm_rolling_scene(
        dy,
        "douyin",
        Some(LIVE + 120),
        Some(START_SOURCE_CREATE)
    ));
    assert_eq!(rec_dy.rolling_restart_count(dy, base + 20), 12);
    assert!(rec_dy.confirm_rolling_scene(
        dy,
        "douyin",
        Some((LIVE + 120) * 1_000),
        Some(START_SOURCE_START)
    ));
    assert_eq!(rec_dy.rolling_restart_count(dy, base + 20), 0);

    // 两次独立离线确认后才算确认下播；旧令牌不发新场标记，旧回包也不能误清。
    let rec_off = test_recorder("u08-offline");
    let rid = "u08-offline-room";
    for i in 0..ROLLING_MAX_RESTARTS {
        assert!(rec_off.try_record_restart(rid, live, base + i as i64));
    }
    evidence::forget(rid);
    assert_eq!(
        evidence::observe_parts(rid, 1, false, None),
        Verdict::OfflinePending
    );
    let Verdict::OfflineReady(token) = evidence::observe_parts(rid, 2, false, None) else {
        panic!("两次独立离线应到期");
    };
    assert!(!rec_off.commit_offline_end(rid, token + 1));
    assert!(!rec_off.confirm_rolling_scene(rid, "douyu", None, None));
    assert_eq!(rec_off.rolling_restart_count(rid, base + 20), 12);
    assert!(rec_off.commit_offline_end(rid, token));
    // 确认下播后迟到的旧场在播回包不得清空当前场次或消费离线标记。
    assert!(!rec_off.confirm_rolling_scene(rid, "douyu", Some(LIVE - 1), None));
    assert_eq!(rec_off.rolling_restart_count(rid, base + 20), 12);
    // 确认下播后再次在播（即使缺开播时间）按新场清空。
    assert!(rec_off.confirm_rolling_scene(rid, "douyu", None, None));
    assert_eq!(rec_off.rolling_restart_count(rid, base + 20), 0);
    evidence::forget(rid);
}

#[tokio::test]
async fn u08_removing_room_clears_rolling_even_while_active() {
    let rec = test_recorder("u08-remove");
    let room = "u08-remove-room";
    let live = Some(LIVE);
    let base = rec.mono_now_ms();
    assert!(rec.try_record_restart(room, live, base));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    rec.inner.lock().unwrap().insert(
        room.to_string(),
        test_active(room, "session", &path, dummy_child(), "标题"),
    );
    rec.mark_room_removed(room).await.unwrap();
    assert_eq!(rec.rolling_restart_count(room, base), 0);
    let mut active = rec.inner.lock().unwrap().remove(room).unwrap();
    stop_test_active(&mut active).await;
}

fn scene_room_fixture(room_id: &str, platform: &str) -> omnirec_ipc::RoomRecord {
    serde_json::from_value(serde_json::json!({
        "id": room_id,
        "platform": platform,
        "roomKey": room_id,
        "canonicalUrl": format!("https://example.invalid/{room_id}"),
        "title": "旧标题",
        "hostName": "主播",
        "note": "",
        "tags": "",
        "isLive": true,
        "autoRecord": true,
        "monitorPaused": false,
        "recordQn": 0,
        "viewQn": 0,
        "createdAt": 0,
        "updatedAt": 0,
        "lastSessionDurationMs": 0,
        "lastSessionFileSize": 0,
        "internalRoomId": format!("{room_id}-internal")
    }))
    .expect("room fixture")
}

fn scene_live_info(
    room_id: &str,
    obs_id: u64,
    started_at: Option<i64>,
    start_source: Option<&'static str>,
) -> crate::platform::RoomInfo {
    let extra = serde_json::json!({
        "roomId": room_id,
        "_omnirecObservationId": obs_id,
    });
    crate::platform::RoomInfo {
        host_name: "主播".into(),
        room_name: "标题".into(),
        avatar_url: None,
        cover_url: None,
        area_name: None,
        is_live: true,
        started_at,
        online: None,
        stable_id: Some(room_id.to_string()),
        extra: crate::platform::douyin::with_start_source(extra, start_source),
    }
}

#[test]
fn manual_stop_first_scene_gen0_ignores_douyin_source_switch_and_display_changes() {
    use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
    let rec = test_recorder("manual-stop-gen0-douyin");
    let room_id = "rolling-stop-gen0-douyin";
    evidence::forget(room_id);
    let room = scene_room_fixture(room_id, "douyin");
    let base = LIVE + 10_000;
    // 首次观测只有 create_time：可信场次基准仍缺失，代次为 0。
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 1, Some(base), Some(START_SOURCE_CREATE))
        ),
        Verdict::Live
    );
    assert_eq!(evidence::scene_generation(room_id), 0);
    rec.record_manual_stop(room_id);
    assert!(rec.auto_suppressed(room_id));
    assert_eq!(
        rec.suppressed.lock().unwrap().get(room_id).copied(),
        Some(0),
        "首场手停也必须绑定明确的场次代次 0"
    );
    // 同一场后续补到 start_time，展示值改变但代次仍为 0，不得解锁。
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 2, Some(base + 120), Some(START_SOURCE_START))
        ),
        Verdict::Live
    );
    assert_eq!(evidence::scene_generation(room_id), 0);
    assert!(
        rec.auto_suppressed(room_id),
        "抖音 create_time 切到 start_time 不能仅因展示值不同解除抑制"
    );
    for (obs, value, source) in [
        (3, Some((base + 120) * 1_000), Some(START_SOURCE_START)),
        (4, Some(base), Some(START_SOURCE_CREATE)),
        (5, None, None),
    ] {
        assert_eq!(
            evidence::observe(&room, &scene_live_info(room_id, obs, value, source)),
            Verdict::Live
        );
        assert!(rec.auto_suppressed(room_id));
    }
    // 只有可靠 start_time 推进并确认换场后（代次 1）才正常放行。
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 6, Some(base + 240), Some(START_SOURCE_START))
        ),
        Verdict::Live
    );
    assert!(evidence::has_pending_scene(room_id));
    let conf = evidence::confirm_scene(
        room_id,
        "douyin",
        Some(base + 240),
        Some(START_SOURCE_START),
        Some("新场"),
    );
    assert!(conf.new_scene);
    assert_eq!(evidence::scene_generation(room_id), 1);
    assert!(!rec.auto_suppressed(room_id));
    // 新场待启动/取流中再次手停：按已确认代次 1 绑定，不依赖启动标记的展示值。
    rec.record_manual_stop(room_id);
    assert_eq!(
        rec.suppressed.lock().unwrap().get(room_id).copied(),
        Some(1)
    );
    assert!(rec.auto_suppressed(room_id));
    evidence::forget(room_id);
}

#[test]
fn manual_stop_without_scene_basis_and_first_fill_stays_bound_to_first_scene() {
    let rec = test_recorder("manual-stop-gen0-nobasis");
    let room_id = "rolling-stop-gen0-no-basis";
    evidence::forget(room_id);
    // 停录时没有已确认场次依据：仍按首场代次 0 绑定，不因缺时间而丢失。
    rec.record_manual_stop(room_id);
    assert_eq!(
        rec.suppressed.lock().unwrap().get(room_id).copied(),
        Some(0)
    );
    assert!(rec.auto_suppressed(room_id));
    // 首次补全开播时间只建立首场基准，代次保持 0，抑制继续生效。
    let room = scene_room_fixture(room_id, "bilibili");
    assert_eq!(
        evidence::observe(&room, &scene_live_info(room_id, 1, Some(100), None)),
        Verdict::Live
    );
    assert_eq!(evidence::scene_generation(room_id), 0);
    assert!(rec.auto_suppressed(room_id));
    // 真实新场时间进入待核实，确认后只解除旧场抑制。
    assert_eq!(
        evidence::observe(&room, &scene_live_info(room_id, 2, Some(200), None)),
        Verdict::Live
    );
    let conf = evidence::confirm_scene(room_id, "bilibili", Some(200), None, Some("新场"));
    assert!(conf.new_scene);
    assert!(!rec.auto_suppressed(room_id));
    evidence::forget(room_id);
}

#[test]
fn manual_stop_released_by_confirmed_offline_live_and_resume_paths() {
    let rec = test_recorder("manual-stop-release");
    let room_id = "rolling-stop-release";
    evidence::forget(room_id);
    // 确认下播后再在播：共享离线证据结算时清掉手停，随后新场代次推进。
    rec.record_manual_stop(room_id);
    assert!(rec.auto_suppressed(room_id));
    assert_eq!(
        evidence::observe_parts(room_id, 1, false, None),
        Verdict::OfflinePending
    );
    let Verdict::OfflineReady(token) = evidence::observe_parts(room_id, 2, false, None) else {
        panic!("两次独立离线应到期");
    };
    assert!(rec.commit_offline_end(room_id, token));
    assert!(!rec.auto_suppressed(room_id));
    assert_eq!(
        evidence::observe_parts(room_id, 3, true, None),
        Verdict::Live
    );
    let conf = evidence::confirm_scene(room_id, "douyu", None, None, None);
    assert!(conf.new_scene);
    assert_eq!(conf.generation, 1);
    assert!(!rec.auto_suppressed(room_id));
    // 重新启用自动录制或手动开录走 resume_auto，正常放行。
    rec.record_manual_stop(room_id);
    assert!(rec.auto_suppressed(room_id));
    rec.resume_auto(room_id);
    assert!(!rec.auto_suppressed(room_id));
    // 离线后又报在播的 H7 路径同样解除首场抑制。
    rec.record_manual_stop(room_id);
    rec.note_offline_seen(room_id);
    assert!(rec.new_session_after_offline(room_id));
    assert!(!rec.auto_suppressed(room_id));
    evidence::forget(room_id);
}

#[test]
fn normal_end_block_ignores_display_changes_and_releases_by_scene_evidence() {
    let rec = test_recorder("ended-gen0");
    let room_id = "rolling-ended-gen0";
    evidence::forget(room_id);
    let base = LIVE + 20_000;
    rec.mark_ended(room_id);
    assert!(rec.auto_blocked(room_id, Some(base)));
    // 展示值不同（毫秒、回退、回填、缺失）不能解除正常结束保护。
    for value in [Some(base + 120), Some(base * 1_000), Some(base - 60), None] {
        assert!(
            rec.auto_blocked(room_id, value),
            "展示值变化不得解除结束保护: {value:?}"
        );
    }
    // 抖音来源切换和首次补全没有推进代次，仍按同场保护。
    let room = scene_room_fixture(room_id, "douyin");
    use crate::platform::douyin::{START_SOURCE_CREATE, START_SOURCE_START};
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 1, Some(base), Some(START_SOURCE_CREATE))
        ),
        Verdict::Live
    );
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 2, Some(base + 120), Some(START_SOURCE_START))
        ),
        Verdict::Live
    );
    assert_eq!(evidence::scene_generation(room_id), 0);
    assert!(rec.auto_blocked(room_id, Some(base + 120)));
    // 真实确认换场后代次推进，正常放行。
    assert_eq!(
        evidence::observe(
            &room,
            &scene_live_info(room_id, 6, Some(base + 240), Some(START_SOURCE_START))
        ),
        Verdict::Live
    );
    let conf = evidence::confirm_scene(
        room_id,
        "douyin",
        Some(base + 240),
        Some(START_SOURCE_START),
        Some("新场"),
    );
    assert!(conf.new_scene);
    assert!(!rec.auto_blocked(room_id, Some(base + 240)));
    // 离线/重新授权同样正常解除。
    evidence::forget(room_id);
    rec.mark_ended(room_id);
    assert!(rec.auto_blocked(room_id, Some(base)));
    rec.note_offline_seen(room_id);
    assert!(rec.new_session_after_offline(room_id));
    assert!(!rec.auto_blocked(room_id, Some(base)));
    rec.mark_ended(room_id);
    assert!(rec.auto_blocked(room_id, Some(base)));
    rec.resume_auto(room_id);
    assert!(!rec.auto_blocked(room_id, Some(base)));
    evidence::forget(room_id);
}

#[test]
fn rolling_saved_message_rounds_up_only_when_auto_can_retry() {
    let message = |ms| RetryLimit::Rolling.saved_message(ms);
    assert!(!message(None).contains("自动"));
    assert_eq!(message(None), message(Some(0)));
    assert!(message(Some(1)).contains("约 1 分钟"));
    assert!(message(Some(60_000)).contains("约 1 分钟"));
    assert!(message(Some(60_001)).contains("约 2 分钟"));
    for limit in [RetryLimit::Consecutive, RetryLimit::Eof] {
        assert!(!limit.saved_message(Some(2)).contains("自动"));
    }
}
