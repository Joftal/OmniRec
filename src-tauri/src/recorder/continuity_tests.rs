//! 批次 2 · 四平台断流续录判重、等待截止与旧试连隔离的真实行为单测。

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::boundary;
use super::overlap;
use super::tests::{dummy_child, respawn_req, stop_test_active, test_active, test_recorder};
use super::timeline::{Progress, ProgressSample};
use super::*;

const PLATFORMS: [&str; 4] = ["bilibili", "douyu", "douyin", "huya"];

async fn idle_active(platform: &str, source: &Path) -> Active {
    let mut active = test_active("r1", "s1", source, dummy_child(), "标题");
    active.platform = platform.into();
    stop_test_active(&mut active).await;
    active
}

fn progress_sample(elapsed_ms: i64, wall_ms: i64, mono: Instant) -> ProgressSample {
    ProgressSample {
        elapsed_ms,
        wall_ms,
        mono,
    }
}

#[tokio::test]
async fn install_respawn_tracks_waiting_trial_and_pending_boundary_for_all_platforms() {
    let rec = Arc::new(test_recorder("continuity-install"));
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.confirmed_media = true;
        let old_parts = [0u32];
        let req = RespawnSpawn {
            check_boundary: true,
            old_parts: &old_parts,
            start_number: 1,
            group_name: "线路2",
            candidate_name: "原画",
            actual_qn: 10_000,
            requested_qn: 10_000,
            ..respawn_req(&source, 10_000, "原画", "线路2", false, 10_000)
        };
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            Progress::default(),
            &req,
            0,
            Instant::now(),
        );
        assert_eq!(
            active.waiting_trial,
            Some(1),
            "{platform} 等待中的重建必须跟踪试连首片"
        );
        let tracker = active
            .boundary
            .as_ref()
            .unwrap_or_else(|| panic!("{platform} 重建应建立边界判定"));
        assert_eq!(tracker.phase_code(), "pending");
        assert!(!tracker.is_resolved());
        // 有效新增前继续展示旧线路，失败诊断指向本次实际尝试的线路。
        assert_eq!(active.recording.line, "线路1");
        assert_eq!(active.process_line(), "线路2");
        assert!(active.pending_respawn.is_some());
        stop_test_active(&mut active).await;
    }

    // 即使本次不启用边界查重，等待窗口内的试连也必须跟踪 waiting_trial。
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let mut active = idle_active("bilibili", &source).await;
    active.wait = Some(WaitWindow::open(
        WaitKind::Repair,
        "proxy_config",
        Instant::now(),
        1_700_000_000_000,
        (0, 0, 0),
    ));
    active.set_waiting_phase();
    let req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
    rec.install_respawn_child(
        &mut active,
        dummy_child(),
        Arc::new(Mutex::new(VecDeque::new())),
        Progress::default(),
        &req,
        0,
        Instant::now(),
    );
    assert_eq!(active.waiting_trial, Some(1));
    assert!(active.boundary.is_none());
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn install_with_missing_old_parts_degrades_to_unverified_and_deadline_still_decides() {
    let rec = Arc::new(test_recorder("continuity-missing-old"));
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.confirmed_media = true;
        active.recording.media_duration_ms = Some(5_000);

        // 截止后才有第一份新增：即使字节/进度都在涨，也不能续入旧场或提交候选线路。
        let late = Progress::from_samples(vec![progress_sample(
            1_000,
            wall + 300_000,
            anchor + Duration::from_secs(300),
        )]);
        let req = RespawnSpawn {
            check_boundary: true,
            old_parts: &[],
            start_number: 1,
            group_name: "线路2",
            candidate_name: "原画",
            actual_qn: 10_000,
            requested_qn: 10_000,
            ..respawn_req(&source, 10_000, "原画", "线路2", false, 10_000)
        };
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            late,
            &req,
            0,
            Instant::now(),
        );
        let tracker = active
            .boundary
            .as_ref()
            .unwrap_or_else(|| panic!("{platform} 缺旧尾清单也要登记边界降级"));
        assert_eq!(tracker.phase_code(), "unverified");
        assert!(tracker.is_resolved());
        assert!(
            tracker.degrade_reason().is_some(),
            "{platform} 缺旧尾清单需记录未能查重原因"
        );
        assert_eq!(active.waiting_trial, Some(1));
        let obs = observe_active_media(&mut active, &source, 4_096, 1);
        assert!(
            !obs.wrote && !obs.wait_cleared && !obs.confirmed_now,
            "{platform}"
        );
        assert!(active.wait.is_some(), "{platform} 迟到写入不能解除等待");
        assert_eq!(
            active.waiting_trial,
            Some(1),
            "{platform} 过期试连仍需保留隔离标记"
        );
        assert!(active.pending_respawn.is_some());
        assert_eq!(active.recording.line, "线路1");
        assert_eq!(active.timeline.duration_ms(), 0);
        stop_test_active(&mut active).await;

        // 同平台若首次新增落在截止前，正常接受并清除等待与试连隔离标记。
        let mut active = idle_active(platform, &source).await;
        let anchor = Instant::now();
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.confirmed_media = true;
        active.recording.media_duration_ms = Some(5_000);
        let early = Progress::from_samples(vec![progress_sample(
            1_000,
            wall + 299_000,
            anchor + Duration::from_secs(299),
        )]);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            early,
            &req,
            0,
            Instant::now(),
        );
        let obs = observe_active_media(&mut active, &source, 4_096, 1);
        assert!(
            obs.wrote && obs.wait_cleared && obs.confirmed_now,
            "{platform}"
        );
        assert!(active.wait.is_none());
        assert_eq!(active.waiting_trial, None);
        assert_eq!(active.timeline.duration_ms(), 1_000);
        assert_eq!(active.recording.line, "线路2");
        assert!(active.pending_respawn.is_none());
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn partial_overlap_deadline_uses_crossing_event_for_all_platforms() {
    let rec = Arc::new(test_recorder("continuity-partial-deadline"));
    // 先占满普通重建窗口。网络与修复等待的试连独立于普通额度。
    for _ in 0..huya_retry::ROLLING_MAX_RESTARTS {
        assert!(rec.try_record_restart("r1", None, rec.mono_now_ms()));
    }
    for platform in PLATFORMS {
        for (kind, code) in [
            (WaitKind::Network, "proxy_unavailable"),
            (WaitKind::Repair, "proxy_config"),
        ] {
            for (offset_ms, accepted) in [
                (299_000_i64, true),
                (300_000_i64, false),
                (301_000_i64, false),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let source = dir.path().join("live.flv");
                let mut active = idle_active(platform, &source).await;
                let anchor = Instant::now();
                let wall = 1_700_000_000_000_i64;
                active.wait = Some(WaitWindow::open(kind, code, anchor, wall, (0, 0, 0)));
                active.set_waiting_phase();
                active.confirmed_media = true;
                active.recording.media_duration_ms = Some(5_000);
                let progress = Progress::from_samples(vec![
                    progress_sample(3_500, wall + 295_000, anchor + Duration::from_secs(295)),
                    progress_sample(
                        4_500,
                        wall + offset_ms,
                        anchor + Duration::from_millis(offset_ms as u64),
                    ),
                ]);
                let cut = overlap::Cut {
                    old_part: 0,
                    keep_video: 10,
                    keep_audio: 10,
                    new_part: 1,
                    audio_shift_us: 0,
                    overlap_ms: 4_000,
                    video_offset_us: 0,
                };
                let old_parts = [0u32];
                let req = RespawnSpawn {
                    check_boundary: true,
                    old_parts: &old_parts,
                    start_number: 1,
                    ..respawn_req(&source, 10_000, "原画", "线路1", false, 10_000)
                };
                assert!(!req.count_restart);
                assert!(!rec.can_restart("r1", rec.mono_now_ms()));
                rec.install_respawn_child(
                    &mut active,
                    dummy_child(),
                    Arc::new(Mutex::new(VecDeque::new())),
                    progress,
                    &req,
                    0,
                    Instant::now(),
                );
                active
                    .boundary
                    .as_mut()
                    .unwrap()
                    .inject_for_test(overlap::Decision::Partial(cut.clone()), false);
                assert_eq!(active.waiting_trial, Some(1));
                let obs = observe_active_media(&mut active, &source, 8_192, 1);
                if accepted {
                    assert!(
                        obs.wrote && obs.wait_cleared,
                        "{platform} {code} 299 秒越过重叠应接受"
                    );
                    assert_no_wait(&active);
                    assert_eq!(active.waiting_trial, None);
                    assert_eq!(active.cuts, vec![cut]);
                    assert_eq!(active.timeline.duration_ms(), 500);
                } else {
                    assert!(
                        !obs.wrote && !obs.wait_cleared,
                        "{platform} {code} 在 {offset_ms} ms 首次越过重叠应拒绝"
                    );
                    assert!(active.wait.is_some());
                    assert_eq!(active.waiting_trial, Some(1));
                    assert!(active.cuts.is_empty());
                    assert_eq!(active.timeline.duration_ms(), 0);
                }
                stop_test_active(&mut active).await;
            }
        }
    }
}

fn assert_no_wait(active: &Active) {
    assert!(active.wait.is_none());
    assert_eq!(active.recording.phase, "recording");
}

#[tokio::test]
async fn settle_tail_before_stop_handles_non_huya_boundary_without_changing_reason_or_wait() {
    for platform in ["bilibili", "douyu", "douyin", "huya"] {
        let rec = Arc::new(test_recorder("continuity-settle-tail"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 1), vec![4u8; 2048]).unwrap();
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        let mut active = idle_active(platform, &source).await;
        active.first_part = 1;
        active.stop_reason = Some("stopped".into());
        active.wait = Some(WaitWindow::open(
            WaitKind::Repair,
            "proxy_config",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.timeline.update(
            &source,
            wall - 5_000,
            0,
            &Progress::fixed_at(5_000, Some(anchor), wall - 5_000, wall),
        );
        active.recording.media_duration_ms = Some(5_000);
        let progress = Progress::from_samples(vec![progress_sample(
            10_000,
            wall + 10_000,
            anchor + Duration::from_secs(10),
        )]);
        active.progress = progress.clone();
        let cut = overlap::Cut {
            old_part: 0,
            keep_video: 10,
            keep_audio: 10,
            new_part: 1,
            audio_shift_us: 0,
            overlap_ms: 4_000,
            video_offset_us: 0,
        };
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(progress);
        tracker.inject_for_test(overlap::Decision::Partial(cut.clone()), false);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);

        rec.settle_tail_before_stop(None, "r1").await;
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        assert_eq!(active.stop_reason.as_deref(), Some("stopped"), "{platform}");
        assert!(active.wait.is_some(), "{platform} 停止不改变等待状态");
        assert_eq!(active.recording.phase, "waiting_repair");
        assert_eq!(active.cuts, vec![cut]);
        assert_eq!(active.recording.media_duration_ms, Some(11_000));
        assert_eq!(active.boundary.as_ref().unwrap().phase_code(), "partial");
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn stalled_pending_check_uses_physical_growth_without_effective_budget_reset() {
    let rec = Arc::new(test_recorder("continuity-pending-stall"));
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    std::fs::write(segment::part_name(&source, 1), vec![7u8; 128]).unwrap();
    let mut active = idle_active("bilibili", &source).await;
    active.first_part = 1;
    active.last_bytes = 0;
    active.flow_bytes = 0;
    active.media_baseline_bytes = 128;
    active.last_growth = Instant::now() - STALL_TIMEOUT - Duration::from_secs(5);
    active.started = Instant::now() - Duration::from_secs(31 * 60);
    active.restarts = 2;
    active.eof_retries = 1;
    active.confirmed_media = true;
    active.progress = Progress::fixed_at(
        1_000,
        Some(Instant::now()),
        1_700_000_000_000,
        1_700_000_001_000,
    );
    active.boundary = Some(boundary::Tracker::new(source.clone(), vec![0], 1));
    rec.inner.lock().unwrap().insert("r1".into(), active);

    let before = Instant::now();
    assert!(!rec.stalled(None, "r1").await);
    {
        let inner = rec.inner.lock().unwrap();
        let active = inner.get("r1").unwrap();
        assert!(
            active.last_growth >= before,
            "未决查重期间的物理字节增长不能把比对耗时算成假死"
        );
        assert_eq!(active.restarts, 2, "未确认有效新增不能触发 30 分钟重置");
        assert_eq!(active.eof_retries, 1);
        assert_eq!(active.timeline.duration_ms(), 0);
        assert!(active.boundary.as_ref().is_some_and(|t| !t.is_resolved()));
    }
    let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn confirmed_duplicate_never_updates_timeline_budget_or_stall_growth_for_all_platforms() {
    for platform in PLATFORMS {
        let rec = Arc::new(test_recorder("continuity-duplicate-stall"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(segment::part_name(&source, 1), vec![7u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        active.first_part = 1;
        active.last_bytes = 0;
        active.flow_bytes = 0;
        active.media_baseline_bytes = 0;
        let stale_growth = Instant::now() - STALL_TIMEOUT - Duration::from_secs(5);
        active.last_growth = stale_growth;
        active.started = Instant::now() - Duration::from_secs(31 * 60);
        active.restarts = 2;
        active.eof_retries = 1;
        active.confirmed_media = true;
        active.progress = Progress::fixed_at(
            6_000,
            Some(Instant::now()),
            1_700_000_000_000,
            1_700_000_006_000,
        );
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.inject_for_test(overlap::Decision::Duplicate, true);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);

        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(
                active.last_growth, stale_growth,
                "{platform} 纯重复不算有效增长"
            );
            assert_eq!(active.restarts, 2, "{platform} 纯重复不触发稳定重置");
            assert_eq!(active.eof_retries, 1);
            assert_eq!(active.timeline.duration_ms(), 0);
            assert_eq!(active.duplicate_parts, vec![1]);
            assert!(active.boundary.as_ref().unwrap().is_duplicate_only());
        }
        assert!(
            rec.duplicate_only("r1"),
            "{platform} 纯重复结论不能限定虎牙"
        );
        // 没有新字节后，旧 last_growth 仍会按 60 秒假死规则触发。
        assert!(rec.stalled(None, "r1").await);
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn duplicate_parts_registration_classifies_all_platforms_and_preserves_waiting_trial_rules() {
    let rec = Arc::new(test_recorder("continuity-duplicate-wait"));
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;
        let anchor = Instant::now();
        let wall = 1_700_000_000_000_i64;
        active.first_part = 1;
        active.wait = Some(WaitWindow::open(
            WaitKind::Network,
            "proxy_unavailable",
            anchor,
            wall,
            (0, 0, 0),
        ));
        active.set_waiting_phase();
        active.waiting_trial = Some(1);
        active.progress = Progress::from_samples(vec![progress_sample(
            6_000,
            wall + 2_000,
            anchor + Duration::from_secs(2),
        )]);
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(active.progress.clone());
        tracker.inject_for_test(overlap::Decision::Duplicate, true);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);

        assert!(!rec.duplicate_only("r1"));
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        let obs = observe_active_media(&mut active, &source, 8_192, 1);
        assert!(
            !obs.wrote && !obs.wait_cleared && !obs.confirmed_now,
            "{platform}"
        );
        assert!(active.wait.is_some());
        assert_eq!(active.timeline.duration_ms(), 0);
        assert_eq!(active.duplicate_parts, vec![1]);
        assert_eq!(
            active.waiting_trial, None,
            "已登记跳过的纯重复不用再按过期试连隔离"
        );
        assert_eq!(active.recording.phase, "waiting_network");
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn whole_replay_written_across_wait_deadline_still_needs_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let mut active = idle_active("douyin", &source).await;
    let anchor = Instant::now();
    let wall = 1_700_000_000_000_i64;
    active.first_part = 1;
    active.wait = Some(WaitWindow::open(
        WaitKind::Network,
        "proxy_unavailable",
        anchor,
        wall,
        (0, 0, 0),
    ));
    active.set_waiting_phase();
    active.waiting_trial = Some(1);
    active.progress = Progress::from_samples(vec![
        progress_sample(1_000, wall + 299_000, anchor + Duration::from_secs(299)),
        progress_sample(2_000, wall + 299_500, anchor + Duration::from_secs(300)),
    ]);
    let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
    tracker.attach_progress(active.progress.clone());
    tracker.inject_for_test(overlap::Decision::Duplicate, true);
    active.boundary = Some(tracker);
    let obs = observe_active_media(&mut active, &source, 8192, 1);
    assert!(!obs.wrote && !obs.wait_cleared);
    assert_eq!(active.waiting_trial, Some(1));
    assert!(active.duplicate_parts.is_empty());
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn expired_trial_is_isolated_before_rebuild_and_failure_keeps_marker_and_files() {
    let rec = Arc::new(test_recorder("continuity-isolate-trial"));
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let old_part = PathBuf::from(segment::part_name(&source, 0));
    let trial_part = PathBuf::from(segment::part_name(&source, 1));
    std::fs::write(&old_part, vec![1u8; 64]).unwrap();
    std::fs::write(&trial_part, vec![2u8; 96]).unwrap();
    let mut active = idle_active("douyu", &source).await;
    active.recording.session_id = "s1".into();
    active.waiting_trial = Some(1);
    rec.inner.lock().unwrap().insert("r1".into(), active);

    assert!(
        rec.isolate_waiting_trial("r1", "s1", &source, 1).await,
        "过期试连分片应成功隔离"
    );
    let remaining = segment::collect_parts(&source);
    assert_eq!(remaining, vec![old_part], "只移走试连分片，原保留分片仍在");
    assert!(!trial_part.exists());
    assert_eq!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".omnirec-late-")
            })
            .count(),
        1,
        "隔离目录保留原件且不删除"
    );
    assert_eq!(
        rec.inner.lock().unwrap().get("r1").unwrap().waiting_trial,
        None,
        "隔离成功后清除旧试连标记"
    );
    let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
    stop_test_active(&mut removed).await;

    // 原件目录不可读/不存在时隔离失败：标记与现场均保留，交给收尾继续保全。
    let missing = dir.path().join("missing/live.flv");
    let mut active = idle_active("douyin", &missing).await;
    active.waiting_trial = Some(2);
    rec.inner.lock().unwrap().insert("r1".into(), active);
    assert!(!rec.isolate_waiting_trial("r1", "s1", &missing, 2).await);
    assert_eq!(
        rec.inner.lock().unwrap().get("r1").unwrap().waiting_trial,
        Some(2)
    );
    let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
    stop_test_active(&mut removed).await;
}

fn reset_stability_for_test(active: &mut Active) {
    active.boundary = None;
    active.retry = super::huya_retry::SessionRetry::new(0);
    active.stable_progress_ms = 0;
    active.stable_bytes = 0;
    active.media_baseline_bytes = 0;
    active.restarts = 2;
    active.eof_retries = 1;
    active.confirmed_media = true;
}

fn append_part_bytes(source: &Path, extra: usize) -> u64 {
    let part = segment::part_name(source, 0);
    let mut content = std::fs::read(&part).unwrap_or_default();
    content.extend(std::iter::repeat_n(7u8, extra));
    std::fs::write(&part, content).unwrap();
    segment::parts_total(source)
}

#[tokio::test]
async fn u01_four_platforms_recover_restarts_and_eof_retries_after_each_stable_round() {
    for platform in PLATFORMS {
        let mut rec = test_recorder("u01-shared");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;
        active.restarts = 0;
        active.eof_retries = 0;
        active.confirmed_media = true;
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // 4 次正常结束 + 4 次非零退出；每次先稳定录满 60 秒恢复两项次数，再记下一次普通重建。
        for round in 0..8 {
            let normal = round < 4;
            let (prior_restarts, prior_eof) = {
                let inner = rec.inner.lock().unwrap();
                let active = inner.get("r1").unwrap();
                (active.restarts, active.eof_retries)
            };
            for (index, (progress_ms, offset_ms)) in
                [(1_000_i64, 0_i64), (300_000, 299_000), (600_000, 599_000)]
                    .into_iter()
                    .enumerate()
            {
                append_part_bytes(&source, 128);
                {
                    let mut inner = rec.inner.lock().unwrap();
                    let active = inner.get_mut("r1").unwrap();
                    active.progress = Progress::fixed_at(progress_ms, None, 0, 0);
                }
                rec.clock_anchor = Instant::now() - Duration::from_millis(offset_ms as u64);
                assert!(!rec.stalled(None, "r1").await);
                let guard = rec.inner.lock().unwrap();
                let active = guard.get("r1").unwrap();
                if index < 2 {
                    assert_eq!(
                        active.restarts, prior_restarts,
                        "{platform} round {round} 未满稳定不能提前恢复"
                    );
                    assert_eq!(active.eof_retries, prior_eof);
                } else {
                    assert_eq!(
                        active.restarts, 0,
                        "{platform} round {round} 稳定后应清零普通续录次数"
                    );
                    assert_eq!(
                        active.eof_retries, 0,
                        "{platform} round {round} 稳定后应清零正常结束复核次数"
                    );
                }
            }
            let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
            stop_test_active(&mut active).await;
            let baseline = segment::parts_total(&source);
            let mut req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
            req.count_restart = true;
            req.restarts = 0;
            rec.install_respawn_child(
                &mut active,
                dummy_child(),
                Arc::new(Mutex::new(VecDeque::new())),
                Progress::default(),
                &req,
                baseline,
                Instant::now(),
            );
            assert_eq!(
                active.restarts, 1,
                "{platform} round {round} 普通重建消耗一次名额"
            );
            active.eof_retries = u32::from(normal);
            assert_eq!(active.stable_progress_ms, 0);
            assert_eq!(active.stable_bytes, baseline);
            rec.inner.lock().unwrap().insert("r1".into(), active);
        }
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
        assert!(active.restarts < MAX_RESTARTS);
        assert!(active.eof_retries < MAX_EOF_RETRIES);
    }
}

#[tokio::test]
async fn u02_stability_thresholds_and_exit_last_growth_for_all_platforms() {
    for platform in PLATFORMS {
        let mut rec = test_recorder("u02-exit");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;

        // 只有 2 次增长，即使跨度与有效时长都达标也不重置。
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 60_000, 128, 0));
        assert!(!note_stability_growth(&mut active, 60_001, 256, 60_000));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));

        // 固定有效时长 60,000ms 合格，逐一验证跨度 59,999 / 60,000 / 60,001ms。
        for (span, expected) in [(59_999_i64, false), (60_000, true), (60_001, true)] {
            reset_stability_for_test(&mut active);
            assert!(!note_stability_growth(&mut active, 20_000, 128, 0));
            assert!(!note_stability_growth(&mut active, 40_000, 256, 30_000));
            assert_eq!(
                note_stability_growth(&mut active, 60_000, 384, span),
                expected,
                "{platform} span={span}"
            );
            assert_eq!(
                (active.restarts, active.eof_retries),
                if expected { (0, 0) } else { (2, 1) }
            );
        }

        // 固定跨度 60,000ms 合格，逐一验证有效时长 59,999 / 60,000 / 60,001ms。
        for (effective, expected) in [(59_999_i64, false), (60_000, true), (60_001, true)] {
            reset_stability_for_test(&mut active);
            assert!(!note_stability_growth(&mut active, 20_000, 128, 0));
            assert!(!note_stability_growth(&mut active, 40_000, 256, 30_000));
            assert_eq!(
                note_stability_growth(&mut active, effective, 384, 60_000),
                expected,
                "{platform} effective={effective}"
            );
            assert_eq!(
                (active.restarts, active.eof_retries),
                if expected { (0, 0) } else { (2, 1) }
            );
        }

        // 最后一次增长恰在退出复核时：先结算稳定再检查次数；同一退出观测重复进入不累加。
        let part = segment::part_name(&source, 0);
        std::fs::write(&part, vec![1u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 1_000, 128, 0));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        std::fs::write(&part, vec![2u8; 256]).unwrap();
        rec.inner.lock().unwrap().get_mut("r1").unwrap().progress =
            Progress::fixed_at(61_000, None, 0, 0);
        rec.clock_anchor = Instant::now() - Duration::from_secs(60);
        for _ in 0..2 {
            let _ = rec
                .observe_process_end(None, "r1", std::process::ExitStatus::default(), None)
                .await;
        }
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(
                (active.restarts, active.eof_retries),
                (2, 1),
                "{platform} 同一退出观测重复消费不累加"
            );
            assert_eq!(active.stable_progress_ms, 61_000);
        }
        std::fs::write(&part, vec![3u8; 384]).unwrap();
        rec.inner.lock().unwrap().get_mut("r1").unwrap().progress =
            Progress::fixed_at(62_000, None, 0, 0);
        rec.clock_anchor = Instant::now() - Duration::from_secs(61);
        let _ = rec
            .observe_process_end(None, "r1", std::process::ExitStatus::default(), None)
            .await;
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(
                (active.restarts, active.eof_retries),
                (0, 0),
                "{platform} 退出复核前最后一次增长满足稳定后重置两项次数"
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }
}

#[tokio::test]
async fn u03_shared_stability_is_monotonic_effective_and_per_process() {
    let wall = 1_700_000_000_000_i64;
    for platform in PLATFORMS {
        let mut rec = test_recorder("u03-shared");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let mut active = idle_active(platform, &source).await;

        // 2 秒内下载 90 秒缓存：有效时长足够但真实单调跨度不足。
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 30_000, 128, 0));
        assert!(!note_stability_growth(&mut active, 60_000, 256, 1_000));
        assert!(!note_stability_growth(&mut active, 90_000, 384, 2_000));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));

        // 65 秒内只新增 5 秒有效媒体：跨度足够但有效新增不足。
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 2_000, 128, 0));
        assert!(!note_stability_growth(&mut active, 4_000, 256, 30_000));
        assert!(!note_stability_growth(&mut active, 5_000, 384, 65_000));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));

        // 进度不变只增字节、重复采样不累计。
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 10_000, 128, 0));
        assert!(!note_stability_growth(&mut active, 10_000, 256, 30_000));
        assert!(!note_stability_growth(&mut active, 10_000, 384, 65_000));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));

        // 采样时钟回退：回退样本不累计增长时段，不触发重置。
        reset_stability_for_test(&mut active);
        assert!(!note_stability_growth(&mut active, 30_000, 128, 0));
        assert!(!note_stability_growth(&mut active, 60_000, 256, 70_000));
        assert!(!note_stability_growth(&mut active, 61_000, 384, 60_000));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));

        // 跨进程 40 秒 + 20 秒：换进程后增长基线重建，不能合算稳定。
        reset_stability_for_test(&mut active);
        let mut bytes = 0_u64;
        for (progress, now) in [(10_000_i64, 0_i64), (25_000, 20_000), (40_000, 40_000)] {
            bytes += 128;
            assert!(!note_stability_growth(&mut active, progress, bytes, now));
        }
        stop_test_active(&mut active).await;
        let baseline = 512_u64;
        let req = respawn_req(&source, 10_000, "原画", "线路1", false, 10_000);
        rec.install_respawn_child(
            &mut active,
            dummy_child(),
            Arc::new(Mutex::new(VecDeque::new())),
            Progress::default(),
            &req,
            baseline,
            Instant::now(),
        );
        assert_eq!((active.restarts, active.eof_retries), (2, 1));
        assert_eq!(active.stable_progress_ms, 0);
        assert_eq!(active.stable_bytes, baseline);
        let mut bytes = baseline;
        for (progress, now) in [(5_000_i64, 60_000_i64), (12_000, 70_000), (20_000, 80_000)] {
            bytes += 128;
            assert!(!note_stability_growth(&mut active, progress, bytes, now));
        }
        assert_eq!((active.restarts, active.eof_retries), (2, 1));
        // 新进程即使进度已满 60 秒，也必须在本进程内重新跨满 60 秒；旧进程时段不能合算。
        assert!(!note_stability_growth(
            &mut active,
            60_000,
            bytes + 128,
            80_001
        ));
        assert_eq!((active.restarts, active.eof_retries), (2, 1));
        stop_test_active(&mut active).await;

        // 目录扫描失败按增长未知处理，不能当成稳定增长。
        let missing = dir.path().join("missing/live.flv");
        let mut missing_active = idle_active(platform, &missing).await;
        missing_active.restarts = 2;
        missing_active.eof_retries = 1;
        rec.inner
            .lock()
            .unwrap()
            .insert("r1".into(), missing_active);
        rec.clock_anchor = Instant::now() - Duration::from_secs(60);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 系统墙钟前跳也不能补足单调跨度：2 秒真实时间、90 秒有效进度不重置。
        let part = segment::part_name(&source, 0);
        std::fs::write(&part, vec![1u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        for (progress, secs, wall_offset, size) in [
            (30_000_i64, 0_u64, 0_i64, 128_usize),
            (60_000, 1, 90_000, 256),
            (90_000, 2, 180_000, 384),
        ] {
            std::fs::write(&part, vec![2u8; size]).unwrap();
            let probe = Progress::from_samples(vec![progress_sample(
                progress,
                wall + wall_offset,
                Instant::now(),
            )]);
            rec.inner.lock().unwrap().get_mut("r1").unwrap().progress = probe;
            rec.clock_anchor = Instant::now() - Duration::from_secs(secs);
            assert!(!rec.stalled(None, "r1").await);
        }
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 65 秒只新增 5 秒：有效短段仍保存到时间轴，但不重置次数。
        std::fs::write(&part, vec![3u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        for (index, (progress, secs, size)) in [
            (2_000_i64, 0_u64, 128_usize),
            (4_000, 30, 256),
            (5_000, 66, 384),
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&part, vec![4u8; size]).unwrap();
            let probe = Progress::from_samples(vec![progress_sample(
                progress,
                wall + secs as i64 * 1_000,
                Instant::now(),
            )]);
            rec.inner.lock().unwrap().get_mut("r1").unwrap().progress = probe;
            rec.clock_anchor = Instant::now() - Duration::from_secs(secs);
            assert!(!rec.stalled(None, "r1").await);
            if index < 2 {
                assert_eq!(rec.inner.lock().unwrap().get("r1").unwrap().restarts, 2);
            }
        }
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
            assert_eq!(active.timeline.duration_ms(), 5_000);
            assert_eq!(active.recording.media_duration_ms, Some(5_000));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }
}

#[tokio::test]
async fn u04_partial_overlap_deduction_and_duplicate_unknown_boundaries() {
    let wall = 1_700_000_000_000_i64;
    for platform in PLATFORMS {
        let mut rec = test_recorder("u04-boundary");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let old_part = segment::part_name(&source, 0);
        let new_part = segment::part_name(&source, 1);
        std::fs::write(&old_part, vec![1u8; 64]).unwrap();

        // 部分重叠：媒体进度 67,999ms 扣 8 秒为 59,999ms 不重置；68,000ms 为 60,000ms 才重置。
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        active.first_part = 1;
        let cut = overlap::Cut {
            old_part: 0,
            keep_video: 10,
            keep_audio: 10,
            new_part: 1,
            audio_shift_us: 0,
            overlap_ms: 8_000,
            video_offset_us: 0,
        };
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.inject_for_test(overlap::Decision::Partial(cut.clone()), false);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        for (elapsed, offset, size) in [
            (10_000_i64, 0_i64, 128_usize),
            (35_000, 30_000, 256),
            (67_999, 60_001, 384),
        ] {
            std::fs::write(&new_part, vec![7u8; size]).unwrap();
            let probe = Progress::from_samples(vec![progress_sample(
                elapsed,
                wall + elapsed,
                Instant::now(),
            )]);
            {
                let mut inner = rec.inner.lock().unwrap();
                let active = inner.get_mut("r1").unwrap();
                active.progress = probe.clone();
                active.boundary.as_mut().unwrap().attach_progress(probe);
            }
            rec.clock_anchor = Instant::now() - Duration::from_millis(offset as u64);
            assert!(!rec.stalled(None, "r1").await);
        }
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(
                active.stable_progress_ms, 59_999,
                "{platform} 部分重叠应只扣一次 8 秒"
            );
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
            assert!(active.cuts.contains(&cut));
            assert!(!active.duplicate_parts.contains(&1));
        }
        std::fs::write(&new_part, vec![8u8; 512]).unwrap();
        let probe =
            Progress::from_samples(vec![progress_sample(68_000, wall + 68_000, Instant::now())]);
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.progress = probe.clone();
            active.boundary.as_mut().unwrap().attach_progress(probe);
        }
        rec.clock_anchor = Instant::now() - Duration::from_millis(61_000);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(active.stable_progress_ms, 60_000);
            assert_eq!(
                (active.restarts, active.eof_retries),
                (0, 0),
                "{platform} 扣重叠后有效新增满 60 秒应重置"
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 查重未决期间物理扫描已推进 last_bytes；解析后即使字节未再增加，
        // 本次有效进度增长仍必须计入稳定样本，不能被 grew 门控吞掉。
        std::fs::write(&new_part, vec![11u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        active.first_part = 1;
        active.last_bytes = 192;
        active.flow_bytes = 192;
        let probe =
            Progress::from_samples(vec![progress_sample(30_000, wall + 30_000, Instant::now())]);
        active.progress = probe.clone();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(probe);
        tracker.inject_for_test(overlap::Decision::Fresh, false);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.clock_anchor = Instant::now() - Duration::from_millis(30_000);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!(
                active.stable_progress_ms, 30_000,
                "{platform} 未决查重不能吞掉解析后的有效进度增长"
            );
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 整段纯重复不重置，登记待跳过并保留旧片。
        std::fs::write(&new_part, vec![9u8; 128]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        active.first_part = 1;
        let probe =
            Progress::from_samples(vec![progress_sample(68_000, wall + 68_000, Instant::now())]);
        active.progress = probe.clone();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(probe);
        tracker.inject_for_test(overlap::Decision::Duplicate, true);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.clock_anchor = Instant::now() - Duration::from_millis(62_000);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
            assert_eq!(active.timeline.duration_ms(), 0);
            assert_eq!(active.duplicate_parts, vec![1]);
            assert!(active_duplicate_only(active));
            assert_eq!(
                active.boundary.as_ref().unwrap().phase_code(),
                "duplicate_only"
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 未知/缺轨/超时退回未确认保守保留：记录原因，不冒充已验证无重复。
        std::fs::write(&new_part, vec![10u8; 256]).unwrap();
        let mut active = idle_active(platform, &source).await;
        reset_stability_for_test(&mut active);
        active.first_part = 1;
        let probe =
            Progress::from_samples(vec![progress_sample(33_000, wall + 33_000, Instant::now())]);
        active.progress = probe.clone();
        let mut tracker = boundary::Tracker::new(source.clone(), vec![0], 1);
        tracker.attach_progress(probe);
        tracker.inject_for_test(overlap::Decision::Unknown, false);
        active.boundary = Some(tracker);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.clock_anchor = Instant::now() - Duration::from_millis(63_000);
        assert!(!rec.stalled(None, "r1").await);
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let tracker = active.boundary.as_ref().unwrap();
            assert_eq!(tracker.phase_code(), "unverified");
            assert_eq!(tracker.degrade_reason(), Some("unknown"));
            assert!(!tracker.is_duplicate_only());
            assert!(!active_duplicate_only(active));
            assert!(active.duplicate_parts.is_empty());
            assert_eq!(active.timeline.duration_ms(), 33_000);
            assert_eq!((active.restarts, active.eof_retries), (2, 1));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }
}

#[test]
fn repeated_reconnect_does_not_compare_an_already_trimmed_tail() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.ts");
    for n in 0..=6 {
        std::fs::write(segment::part_name(&source, n), [0x47; 188]).unwrap();
    }
    // 首次在 1 号旧片裁尾、保留 3 号新头，4 号纯重放，6 号为本次新头。
    assert_eq!(boundary::retained_old_parts(&source, 3, 6, &[4]), [3, 5]);
    assert_eq!(boundary::retained_old_parts(&source, 0, 3, &[]), [0, 1, 2]);
}

#[tokio::test]
async fn blocked_scene_checks_share_one_deadline_and_do_not_spend_retries() {
    let dir = tempfile::tempdir().unwrap();
    for platform in PLATFORMS {
        for (first, expected) in [
            ("proxy_unavailable", WaitKind::Network),
            ("proxy_config", WaitKind::Repair),
            ("proxy_restricted", WaitKind::Repair),
        ] {
            let rec = test_recorder(platform);
            let mut a = idle_active(platform, &dir.path().join("test.flv")).await;
            a.restarts = 2;
            a.eof_retries = 1;
            a.process_media = true;
            rec.inner.lock().unwrap().insert("r1".into(), a);
            let blocked =
                |code: &str| rec.resolve_scene_check("r1", Err(crate::proxy::Blocked::code(code)));
            assert_eq!(blocked(first), None, "{platform} {first}");
            let info = rec.active("r1").unwrap();
            assert_eq!(info.phase, expected.phase());
            assert_eq!(info.waiting_reason.as_deref(), Some(first));
            assert_eq!(
                info.deadline_ms.unwrap() - info.waiting_since_ms.unwrap(),
                300_000
            );
            // 故障原因变化时沿用旧截止。将窗口向前移，防止重复开窗碰巧落在同一毫秒。
            let deadline = {
                let mut inner = rec.inner.lock().unwrap();
                let active = inner.get_mut("r1").unwrap();
                let wait = active.wait.as_mut().unwrap();
                wait.since_ms -= 90_000;
                wait.deadline_ms -= 90_000;
                wait.deadline_ms
            };
            for (code, kind) in [
                ("proxy_config", WaitKind::Repair),
                ("proxy_unavailable", WaitKind::Network),
            ] {
                assert_eq!(blocked(code), None);
                let inner = rec.inner.lock().unwrap();
                let active = &inner["r1"];
                assert_eq!(active.recording.phase, kind.phase());
                assert_eq!(active.recording.deadline_ms, Some(deadline));
                assert_eq!((active.restarts, active.eof_retries), (2, 1));
                assert!(active.gap_open && !active.process_media && active.child.is_none());
            }
            rec.inner
                .lock()
                .unwrap()
                .get_mut("r1")
                .unwrap()
                .wait
                .as_mut()
                .unwrap()
                .anchor_mono -= WAIT_WINDOW;
            assert_eq!(blocked("proxy_config"), None);
            assert_eq!(rec.wait_expired_kind("r1"), Some(WaitKind::Network));
            assert_eq!(rec.resolve_scene_check("r1", Ok(SceneCheck::Same)), None);
            rec.waiting_notice_by_room("r1", false);
        }
    }
}

#[tokio::test]
async fn ordinary_checks_unconfirmed_media_and_stop_never_open_scene_wait() {
    let dir = tempfile::tempdir().unwrap();
    for platform in PLATFORMS {
        let rec = test_recorder(platform);
        let a = idle_active(platform, &dir.path().join("test.flv")).await;
        rec.inner.lock().unwrap().insert("r1".into(), a);
        for scene in [
            SceneCheck::Same,
            SceneCheck::NewScene,
            SceneCheck::Unknown,
            SceneCheck::Offline(crate::monitor::evidence::Verdict::OfflinePending),
        ] {
            assert_eq!(rec.resolve_scene_check("r1", Ok(scene)), Some(scene));
        }
        let blocked =
            |code: &str| rec.resolve_scene_check("r1", Err(crate::proxy::Blocked::code(code)));
        for code in [
            "proxy_retry",
            "proxy_stale",
            "proxy_unknown",
            "media_upstream",
        ] {
            assert_eq!(blocked(code), Some(SceneCheck::Unknown));
        }
        assert!(!rec.has_wait("r1"));
        rec.inner
            .lock()
            .unwrap()
            .get_mut("r1")
            .unwrap()
            .confirmed_media = false;
        assert_eq!(blocked("proxy_unavailable"), Some(SceneCheck::Unknown));
        assert!(!rec.has_wait("r1"));
        {
            let mut inner = rec.inner.lock().unwrap();
            let a = inner.get_mut("r1").unwrap();
            a.confirmed_media = true;
            a.stop_reason = Some("user".into());
        }
        assert_eq!(blocked("proxy_restricted"), None);
        assert_eq!(rec.resolve_scene_check("r1", Ok(SceneCheck::Same)), None);
        assert!(!rec.has_wait("r1"));
        assert_eq!(rec.stop_reason("r1").as_deref(), Some("user"));
    }
}

fn late_overlap_cut() -> overlap::Cut {
    overlap::Cut {
        old_part: 0,
        new_part: 1,
        keep_video: 120,
        keep_audio: 150,
        audio_shift_us: 0,
        video_offset_us: 0,
        overlap_ms: 1_300,
    }
}

/// 实时查重返回未确定：新进程已经按回退口径写入时间轴，等待封口复核。
async fn unverified_overlap_active(
    platform: &str,
    source: &Path,
    wall: i64,
    anchor: Instant,
) -> Active {
    let mut active = idle_active(platform, source).await;
    active.first_part = 1;
    active.process_media = true;
    active.confirmed_media = true;
    active.timeline.set_session("s-late");
    active.timeline.update(
        source,
        wall,
        0,
        &Progress::fixed_at(100_000, Some(anchor), wall, wall + 100_000),
    );
    active.timeline.gap(source);
    active.timeline.update(
        source,
        wall,
        1,
        &Progress::fixed_at(30_000, Some(anchor), wall + 103_000, wall + 133_000),
    );
    active.recording.media_duration_ms = Some(active.timeline.duration_ms());
    let mut tracker = boundary::Tracker::new(source.to_path_buf(), vec![0], 1);
    tracker.inject_for_test(overlap::Decision::Unknown, false);
    tracker.observe(
        timeline::ProgressSnapshot::default(),
        1,
        0,
        1,
        false,
        anchor,
        wall + 133_000,
    );
    assert_eq!(tracker.phase_code(), "unverified");
    active.boundary = Some(tracker);
    active.boundary_seam = Some(BoundarySeam {
        new_part: 1,
        old_parts: vec![0],
        reason: Some(overlap::reasons::OFFSET_OR_AMBIGUOUS),
    });
    active
}

#[tokio::test]
async fn unverified_boundary_recheck_applies_confirmed_partial_for_all_platforms() {
    let wall = 1_700_000_000_000_i64;
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let anchor = Instant::now();
        let mut active = unverified_overlap_active(platform, &source, wall, anchor).await;
        let seams = pending_boundary_seams(&active);
        assert_eq!(seams.len(), 1, "{platform}");
        assert_eq!(seams[0].new_part, 1);
        assert_eq!(seams[0].old_parts, vec![0]);
        let cut = late_overlap_cut();
        active
            .boundary_recheck_override
            .push_back((1, Ok(overlap::Decision::Partial(cut.clone()))));
        let report = recheck_unverified_boundaries(&mut active, &source).await;
        assert_eq!(
            report,
            BoundaryRecheckReport {
                resolved: 1,
                unresolved: 0,
                cuts_applied: 1,
            },
            "{platform}"
        );
        assert!(!report.suspected());
        assert_eq!(active.cuts, vec![cut.clone()]);
        assert_eq!(active.timeline.cuts(), std::slice::from_ref(&cut));
        assert_eq!(active.timeline.duration_ms(), 128_700);
        assert_eq!(active.recording.media_duration_ms, Some(128_700));
        assert!(active.timeline.has_splicing());
        assert_eq!(
            active.timeline.raw_restored().unwrap().duration_ms(),
            130_000,
            "{platform} 必须保留未裁剪原片时间轴供失败回退"
        );
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn closed_recheck_fresh_does_not_warn_but_unconfirmed_keeps_original() {
    let wall = 1_700_000_000_000_i64;
    for platform in PLATFORMS {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let anchor = Instant::now();
        let mut active = unverified_overlap_active(platform, &source, wall, anchor).await;
        let before = active.timeline.mapping_sha256();
        active
            .boundary_recheck_override
            .push_back((1, Ok(overlap::Decision::Fresh)));
        let report = recheck_unverified_boundaries(&mut active, &source).await;
        assert_eq!(
            report,
            BoundaryRecheckReport {
                resolved: 1,
                unresolved: 0,
                cuts_applied: 0,
            },
            "{platform}"
        );
        assert!(!report.suspected(), "{platform} 正常无重叠不得误告");
        assert!(active.cuts.is_empty());
        assert!(!active.timeline.has_splicing());
        assert_eq!(active.timeline.duration_ms(), 130_000);
        assert_eq!(active.timeline.mapping_sha256(), before);
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn boundary_recheck_failure_protects_original_and_requests_duplicate_notice() {
    let wall = 1_700_000_000_000_i64;
    let valid = late_overlap_cut();
    let mut bad_old = valid.clone();
    bad_old.old_part = 9;
    let mut bad_new = valid.clone();
    bad_new.new_part = 2;
    let mut bad_negative = valid.clone();
    bad_negative.overlap_ms = -1;
    let mut bad_cover = valid.clone();
    bad_cover.overlap_ms = 30_000;
    let cases: Vec<(&str, Result<overlap::Decision, &'static str>)> = vec![
        ("unknown", Ok(overlap::Decision::Unknown)),
        ("pending", Ok(overlap::Decision::Pending)),
        ("duplicate", Ok(overlap::Decision::Duplicate)),
        ("timeout", Err("recheck_timeout")),
        ("bad_old", Ok(overlap::Decision::Partial(bad_old))),
        ("bad_new", Ok(overlap::Decision::Partial(bad_new))),
        (
            "negative_overlap",
            Ok(overlap::Decision::Partial(bad_negative)),
        ),
        (
            "overlap_covers_run",
            Ok(overlap::Decision::Partial(bad_cover)),
        ),
    ];
    for (name, injected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let anchor = Instant::now();
        let mut active = unverified_overlap_active("huya", &source, wall, anchor).await;
        let before_mapping = active.timeline.mapping_sha256();
        let before_runs = active.timeline.runs().to_vec();
        active.boundary_recheck_override.push_back((1, injected));
        let report = recheck_unverified_boundaries(&mut active, &source).await;
        assert_eq!(
            report,
            BoundaryRecheckReport {
                resolved: 0,
                unresolved: 1,
                cuts_applied: 0,
            },
            "{name}"
        );
        assert!(report.suspected(), "{name} 未确认必须提示可能重复");
        assert!(active.cuts.is_empty(), "{name}");
        assert!(active.timeline.cuts().is_empty(), "{name}");
        assert!(!active.timeline.has_splicing(), "{name}");
        assert_eq!(active.timeline.duration_ms(), 130_000, "{name}");
        assert_eq!(active.timeline.mapping_sha256(), before_mapping, "{name}");
        assert_eq!(active.timeline.runs(), before_runs.as_slice(), "{name}");
        assert!(active.timeline.raw_restored().is_none(), "{name}");
        assert_eq!(active.recording.media_duration_ms, Some(130_000), "{name}");
        stop_test_active(&mut active).await;
    }

    // 旧尾清单缺失时不能凭空复核，也不调用探测工具，直接保留原片并提示。
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let anchor = Instant::now();
    let mut active = unverified_overlap_active("huya", &source, wall, anchor).await;
    active.boundary_seam.as_mut().unwrap().old_parts.clear();
    let before = active.timeline.mapping_sha256();
    let report = recheck_unverified_boundaries(&mut active, &source).await;
    assert!(report.suspected());
    assert_eq!(report.unresolved, 1);
    assert!(active.cuts.is_empty());
    assert_eq!(active.timeline.mapping_sha256(), before);
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn new_respawn_archives_previous_unverified_seam_for_final_recheck() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let wall = 1_700_000_000_000_i64;
    let anchor = Instant::now();
    let rec = test_recorder("archive-unverified-seam");
    let mut active = unverified_overlap_active("huya", &source, wall, anchor).await;
    let old_parts = [0u32, 1];
    let req = RespawnSpawn {
        check_boundary: true,
        old_parts: &old_parts,
        start_number: 2,
        ..respawn_req(&source, 10_000, "原画", "线路2", false, 10_000)
    };
    rec.install_respawn_child(
        &mut active,
        dummy_child(),
        Arc::new(Mutex::new(VecDeque::new())),
        Progress::default(),
        &req,
        0,
        Instant::now(),
    );
    assert_eq!(active.pending_boundary_rechecks.len(), 1);
    assert_eq!(active.pending_boundary_rechecks[0].new_part, 1);
    assert_eq!(active.boundary_seam.as_ref().unwrap().new_part, 2);
    assert_eq!(active.boundary_seam.as_ref().unwrap().old_parts, vec![0, 1]);
    let seams = pending_boundary_seams(&active);
    // 新进程尚未写出结论（pending）也保留待封口复核，但旧接缝不能被覆盖丢失。
    assert_eq!(
        seams.iter().map(|seam| seam.new_part).collect::<Vec<_>>(),
        vec![1, 2]
    );
    stop_test_active(&mut active).await;
}

#[test]
fn suspected_overlap_reuses_existing_task_center_duplicate_notice() {
    assert!(
        finalize_notice_message(FinalizeNoticeKind::FallbackSuccess, true, None)
            .contains("可能出现重复")
    );
    assert!(is_false(&false) && !is_false(&true));
}
