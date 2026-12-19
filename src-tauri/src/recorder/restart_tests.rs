//! 批次 3 · 四平台普通重建、退避、次数与同场另存交接回归（U05 / U06 / U08）。

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use super::tests::{dummy_child, respawn_req, stop_test_active, test_active, test_recorder};
use super::*;
use crate::recorder::huya_retry::{restart_delay_ms, ROLLING_MAX_RESTARTS};

const PLATFORMS: [&str; 4] = ["bilibili", "douyu", "huya", "douyin"];

#[test]
fn u05_restart_backoff_uses_restarts_for_all_platforms_and_skips_wait_upgrade() {
    let restart = RespawnSpec::restart(true, true);
    assert_eq!(respawn_backoff(&restart, 0), Some(Duration::from_secs(3)));
    assert_eq!(respawn_backoff(&restart, 1), Some(Duration::from_secs(6)));
    assert_eq!(respawn_backoff(&restart, 2), Some(Duration::from_secs(12)));
    assert_eq!(respawn_backoff(&restart, 3), Some(Duration::from_secs(12)));
    for restarts in 0..=2u32 {
        let expected = Duration::from_millis(restart_delay_ms(restarts + 1).max(0) as u64);
        assert_eq!(respawn_backoff(&restart, restarts), Some(expected));
    }
    // 等待试连与主动升级直接跳过等待，也不读取普通重建次数。
    assert_eq!(respawn_backoff(&RespawnSpec::resume(true), 1), None);
}

#[test]
fn u05_ordinary_restart_eof_and_stall_limits_share_the_same_backoff() {
    assert_eq!(
        (MAX_RESTARTS, MAX_EOF_RETRIES, MAX_STALL_RESTARTS),
        (3, 2, 2)
    );
    let restart = RespawnSpec::restart(true, true);
    let delays: Vec<_> = (0..MAX_RESTARTS)
        .map(|restarts| respawn_backoff(&restart, restarts).unwrap())
        .collect();
    assert_eq!(
        delays,
        vec![
            Duration::from_secs(3),
            Duration::from_secs(6),
            Duration::from_secs(12)
        ]
    );
    assert_eq!(
        respawn_backoff(&restart, MAX_RESTARTS),
        Some(Duration::from_secs(12))
    );
    // 正常 EOF 同时消耗普通续录与 EOF 复核两项次数，不能相加成 5 次。
    let mut restarts = 0u32;
    let mut eof = 0u32;
    let mut eof_delays = Vec::new();
    while eof < MAX_EOF_RETRIES && restarts < MAX_RESTARTS {
        eof_delays.push(respawn_backoff(&restart, restarts).unwrap());
        restarts += 1;
        eof += 1;
    }
    assert_eq!((restarts, eof), (2, 2));
    assert_eq!(
        eof_delays,
        vec![Duration::from_secs(3), Duration::from_secs(6)]
    );
}

#[tokio::test]
async fn u05_sleep_respawn_delay_cancels_on_stop_or_session_change_for_all_platforms() {
    for platform in PLATFORMS {
        let rec = test_recorder("restart-delay-cancel");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.platform = platform.into();
        stop_test_active(&mut active).await;
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // 手停。
        rec.inner.lock().unwrap().get_mut("r1").unwrap().stop_reason = Some("stopped".into());
        let interrupted = tokio::time::timeout(
            Duration::from_secs(1),
            rec.sleep_respawn_delay("r1", "s1", Duration::from_secs(3)),
        )
        .await
        .unwrap_or_else(|_| panic!("{platform} 手停必须打断普通重建等待"));
        assert!(interrupted, "{platform}");

        // 会话更换/旧进程回调迟到。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.stop_reason = None;
            active.recording.session_id = "s2".into();
        }
        let interrupted = tokio::time::timeout(
            Duration::from_secs(1),
            rec.sleep_respawn_delay("r1", "s1", Duration::from_secs(3)),
        )
        .await
        .unwrap_or_else(|_| panic!("{platform} 会话更换必须打断普通重建等待"));
        assert!(interrupted, "{platform}");

        // 会话已不存在。
        rec.inner.lock().unwrap().remove("r1");
        let interrupted = tokio::time::timeout(
            Duration::from_secs(1),
            rec.sleep_respawn_delay("r1", "s1", Duration::from_secs(3)),
        )
        .await
        .unwrap_or_else(|_| panic!("{platform} 会话消失必须打断普通重建等待"));
        assert!(interrupted, "{platform}");
    }
}

#[tokio::test]
async fn u05_sleep_respawn_delay_cancels_on_remove_and_shutdown_and_sleeps_once() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");

    // 删房。
    let rec = test_recorder("restart-delay-remove");
    rec.db
        .exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at) \
             VALUES('r1','bilibili','1','fixture','标题',1,1);",
        )
        .unwrap();
    rec.mark_room_removed("r1").await.unwrap();
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    stop_test_active(&mut active).await;
    rec.inner.lock().unwrap().insert("r1".into(), active);
    let interrupted = tokio::time::timeout(
        Duration::from_secs(1),
        rec.sleep_respawn_delay("r1", "s1", Duration::from_secs(3)),
    )
    .await
    .expect("删房必须打断普通重建等待");
    assert!(interrupted);
    rec.inner.lock().unwrap().remove("r1");

    // 应用退出。
    let rec = test_recorder("restart-delay-shutdown");
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    stop_test_active(&mut active).await;
    rec.inner.lock().unwrap().insert("r1".into(), active);
    rec.begin_shutdown();
    let interrupted = tokio::time::timeout(
        Duration::from_secs(1),
        rec.sleep_respawn_delay("r1", "s1", Duration::from_secs(3)),
    )
    .await
    .expect("退出必须打断普通重建等待");
    assert!(interrupted);
    rec.inner.lock().unwrap().remove("r1");

    // 未被打断时只睡满这一档，返回一次 false。
    let rec = test_recorder("restart-delay-timeout");
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    stop_test_active(&mut active).await;
    rec.inner.lock().unwrap().insert("r1".into(), active);
    let started = Instant::now();
    let interrupted = tokio::time::timeout(
        Duration::from_secs(2),
        rec.sleep_respawn_delay("r1", "s1", Duration::from_millis(30)),
    )
    .await
    .expect("短延迟应正常睡满");
    assert!(!interrupted);
    assert!(started.elapsed() >= Duration::from_millis(25));
    rec.inner.lock().unwrap().remove("r1");
}

#[tokio::test]
async fn u05_cancelled_pre_spawn_respawn_does_not_count_or_spawn_child() {
    for platform in PLATFORMS {
        let rec = Arc::new(test_recorder("restart-pre-spawn-cancel"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.platform = platform.into();
        stop_test_active(&mut active).await;
        active.restarts = 1;
        active.eof_retries = 1;
        active.live_started_at = Some(1_700_000_000);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.inner.lock().unwrap().get_mut("r1").unwrap().stop_reason = Some("stopped".into());

        let mut req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
        req.count_restart = true;
        req.restarts = 1;
        let outcome = rec.replace_respawn_child("r1", "s1", req).await;
        assert!(
            matches!(outcome, ReplaceOutcome::Cancelled),
            "{platform} 停录中应取消拉起"
        );
        let inner = rec.inner.lock().unwrap();
        let active = inner.get("r1").unwrap();
        assert_eq!(active.restarts, 1, "{platform} 取消不扣普通次数");
        assert_eq!(active.eof_retries, 1, "{platform} 取消不改 EOF 复核");
        assert!(active.child.is_none(), "{platform} 取消后不应有子进程残留");
        drop(inner);
        assert_eq!(
            rec.rolling_restart_count("r1", rec.mono_now_ms()),
            0,
            "{platform} 拉起前取消不占滚动名额"
        );
        assert!(!pid_file(&source).exists());
    }
}

#[tokio::test]
async fn u06_rolling_limit_rejects_the_13th_launch_before_spawn_for_all_platforms() {
    for platform in PLATFORMS {
        let rec = Arc::new(test_recorder("restart-rolling-13"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let live = Some(1_700_000_000i64);
        let now = rec.mono_now_ms();
        for index in 0..ROLLING_MAX_RESTARTS {
            assert!(
                rec.try_record_restart("r1", live, now + index as i64),
                "{platform} 前 12 次应允许"
            );
        }
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.platform = platform.into();
        stop_test_active(&mut active).await;
        active.restarts = 1;
        active.eof_retries = 1;
        active.live_started_at = live;
        rec.inner.lock().unwrap().insert("r1".into(), active);

        let mut req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
        req.count_restart = true;
        req.restarts = 1;
        let outcome = rec.replace_respawn_child("r1", "s1", req).await;
        assert!(
            matches!(outcome, ReplaceOutcome::Failed),
            "{platform} 第 13 次普通拉起必须被滚动上限拒绝"
        );
        let inner = rec.inner.lock().unwrap();
        let active = inner.get("r1").unwrap();
        assert_eq!(active.restarts, 1, "{platform} 满额拒绝不扣普通次数");
        assert_eq!(active.eof_retries, 1);
        assert!(active.child.is_none(), "{platform} 满额时不得启动进程");
        drop(inner);
        assert_eq!(
            rec.rolling_restart_count("r1", now),
            ROLLING_MAX_RESTARTS,
            "{platform} 满额不重复扣减"
        );
    }
}

#[test]
fn u06_rolling_slots_are_concurrent_atomic_expire_at_exact_boundary_and_ignore_other_room() {
    let rec = Arc::new(test_recorder("restart-u06-concurrent"));
    let live = Some(1_700_000_000i64);
    for index in 0..(ROLLING_MAX_RESTARTS - 1) {
        assert!(rec.try_record_restart("r1", live, index as i64));
    }
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let rec = rec.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                rec.try_record_restart("r1", live, 100_000)
            })
        })
        .collect();
    let winners = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .filter(|won| *won)
        .count();
    assert_eq!(winners, 1, "并发争用最后一个名额只能成功一次");
    assert!(!rec.try_record_restart("r1", live, 100_001));
    assert_eq!(
        rec.rolling_restart_count("r1", 100_001),
        ROLLING_MAX_RESTARTS
    );

    let rec = test_recorder("restart-u06-expiry");
    for index in 0..ROLLING_MAX_RESTARTS {
        assert!(rec.try_record_restart("r1", live, index as i64 * 1_000));
    }
    assert!(
        !rec.can_restart("r1", 599_999),
        "最早记录 599,999ms 时仍占名额"
    );
    assert_eq!(rec.rolling_restart_count("r1", 599_999), 12);
    assert!(
        rec.can_restart("r1", 600_000),
        "最早记录满 600,000ms 才释放对应名额"
    );
    assert_eq!(
        rec.rolling_restart_count("r1", 600_000),
        11,
        "到期只释放最早一条记录"
    );
    assert!(rec.try_record_restart("r1", live, 600_000));
    assert!(!rec.can_restart("r1", 600_001));
    assert!(rec.can_restart("r2", 600_001), "其他房间不受影响");
    assert!(!rec.confirm_rolling_scene("r1", "bilibili", live, None));
    assert_eq!(
        rec.rolling_restart_count("r1", 600_001),
        12,
        "同场确认不清空滚动记录"
    );
}

#[tokio::test]
async fn u06_failed_launch_keeps_one_rolling_record_without_leaving_child() {
    let rec = Arc::new(test_recorder("restart-u06-failed-launch"));
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing").join("live.flv");
    let live = Some(1_700_000_000i64);
    let mut active = test_active("r1", "s1", &missing, dummy_child(), "标题");
    active.platform = "bilibili".into();
    stop_test_active(&mut active).await;
    active.restarts = 1;
    active.eof_retries = 0;
    active.live_started_at = live;
    rec.inner.lock().unwrap().insert("r1".into(), active);

    let mut req = respawn_req(&missing, 10_000, "原画", "线路1", false, 10_000);
    req.count_restart = true;
    req.restarts = 1;
    let outcome = rec.replace_respawn_child("r1", "s1", req).await;
    assert!(
        matches!(outcome, ReplaceOutcome::Failed),
        "父目录不存在应在拉起阶段失败"
    );
    assert_eq!(
        rec.rolling_restart_count("r1", rec.mono_now_ms()),
        1,
        "实际调用启动后失败也保留 1 次滚动记录"
    );
    let inner = rec.inner.lock().unwrap();
    let active = inner.get("r1").unwrap();
    assert_eq!(active.restarts, 1, "启动未接管不重复扣普通次数");
    assert!(active.child.is_none(), "失败后无进程残留");
    assert!(!missing.exists());
}

#[tokio::test]
async fn u06_and_u08_compatible_respawn_counts_once_and_keeps_retry_counts() {
    let rec = Arc::new(test_recorder("restart-compatible-counts"));
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let live = Some(1_700_000_000i64);
    let now = rec.mono_now_ms();
    for index in 0..(ROLLING_MAX_RESTARTS - 1) {
        assert!(rec.try_record_restart("r1", live, now + index as i64));
    }
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    active.platform = "douyin".into();
    stop_test_active(&mut active).await;
    active.restarts = 1;
    active.eof_retries = 1;
    active.live_started_at = live;
    rec.inner.lock().unwrap().insert("r1".into(), active);

    let mut req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
    req.count_restart = true;
    req.restarts = 1;
    let outcome = rec.replace_respawn_child("r1", "s1", req).await;
    assert!(
        matches!(outcome, ReplaceOutcome::Installed),
        "非虎牙第 12 次兼容重建应直接拉起"
    );
    {
        let inner = rec.inner.lock().unwrap();
        let active = inner.get("r1").unwrap();
        assert_eq!(active.restarts, 2, "兼容启动只扣一次普通续录");
        assert_eq!(active.eof_retries, 1, "兼容启动不清空或重复 EOF 复核");
        assert!(active.child.is_some());
    }
    assert_eq!(
        rec.rolling_restart_count("r1", rec.mono_now_ms()),
        ROLLING_MAX_RESTARTS,
        "兼容启动只占一个滚动名额"
    );
    let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn u08_save_as_handover_inherits_latest_counts_once_and_wait_trial_does_not_deduct() {
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut old = test_active("r1", "s1", &source, dummy_child(), "标题");
        old.platform = platform.into();
        stop_test_active(&mut old).await;
        let mut handed = test_active("r1", "s2", &source, dummy_child(), "标题");
        handed.platform = platform.into();
        stop_test_active(&mut handed).await;

        old.restarts = 1;
        old.eof_retries = 0;
        SegmentTrial::note_launch(&mut old, true);
        assert_eq!(old.restarts, 2, "{platform} 另存试启动只记一次普通续录");
        // 正常结束复核在旧任务上刚递增：交接必须带上递增后的值。
        old.eof_retries = 1;
        SegmentTrial::inherit_retry_counts(&mut handed, &old);
        assert_eq!(
            (handed.restarts, handed.eof_retries),
            (2, 1),
            "{platform} 交接继承最新计数且不再次扣减"
        );
        assert_eq!(
            (old.restarts, old.eof_retries),
            (2, 1),
            "{platform} 旧任务计数不被交接改写"
        );

        // 等待试连/非普通预算不扣普通次数，交接沿用旧任务原值。
        handed.restarts = 0;
        handed.eof_retries = 0;
        SegmentTrial::note_launch(&mut old, false);
        assert_eq!(
            (old.restarts, old.eof_retries),
            (2, 1),
            "{platform} 等待试连不消耗普通次数"
        );
        SegmentTrial::inherit_retry_counts(&mut handed, &old);
        assert_eq!(
            (handed.restarts, handed.eof_retries),
            (2, 1),
            "{platform} 等待试连交接不按普通重建计次"
        );
    }
}
