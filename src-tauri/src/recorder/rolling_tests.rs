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
