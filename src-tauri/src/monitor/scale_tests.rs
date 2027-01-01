//! 混合平台压力回归。只用内存库和调度回包，不把批量测试房号提交给平台。
use super::*;
use std::path::Path;

const PLATFORMS: [&str; 5] = ["bilibili", "douyu", "huya", "douyin", "soop"];

fn seed(n: usize, prefix: &str) -> Db {
    let db = Db::open(Path::new(":memory:")).unwrap();
    db.exec_batch_for_test(&format!(
        "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i+1 < {n})
        INSERT INTO room(id,platform,room_key,canonical_url,host_name,is_live,auto_record,created_at,updated_at)
        SELECT '{prefix}'||i,CASE i%5 WHEN 0 THEN 'bilibili' WHEN 1 THEN 'douyu' WHEN 2 THEN 'huya'
          WHEN 3 THEN 'douyin' ELSE 'soop' END, CAST(i AS TEXT), 'https://example.invalid/'||i,
          'Host'||i,0,1,i,i FROM seq;"
    )).unwrap();
    db
}

#[test]
fn douyin_failed_batches_release_rooms_rotate_and_yield_to_recovery() {
    let db = seed(1000, "dy-fallback-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            let entry = Schedule {
                next_at: start + secs(30),
                grid_at: start + secs(30),
                ..Default::default()
            };
            (r.id.clone(), entry)
        })
        .collect();
    let mut seen = HashSet::new();
    // 每秒一拍，连续六轮普通网络失败，第七轮批查恢复。
    // 保留真实的超期重排步骤，防止队尾每过 30 秒都被当成休眠房间而饿死。
    for tick in 0..=180 {
        let now = start + secs(tick);
        resume_schedule(&mut schedule, 30, now);
        let plan = fallback_queue(&rooms, &schedule, sessions, now);
        let due = tick % 30 == 0;
        if due {
            assert!(plan.probe_after.get("douyin").is_none_or(|at| *at <= now));
        }
        let before = seen.len();
        let mut launched = 0;
        for room in &rooms {
            let id = room.id.as_str();
            let entry = schedule.get_mut(id).unwrap();
            entry.queue = plan.slots.get(id).copied();
            if due {
                assert_eq!(
                    plan_batch_room(entry, true, false, false, now),
                    BatchRoomPlan::Batch
                );
                let outcome = if tick == 180 {
                    Outcome::Ok
                } else {
                    Outcome::BatchFallback(account)
                };
                apply_at(id, entry, outcome, policy, now, tick as i64);
                assert!(!entry.inflight && !entry.backoff);
            } else if entry.queue.is_some_and(|s| s.admitted) {
                launched += 1;
                seen.insert(id);
                entry.single_started = Some(now);
                apply_at(
                    id,
                    entry,
                    Outcome::Ok,
                    policy,
                    now + secs(1),
                    tick as i64 + 1,
                );
            }
        }
        assert!(launched <= FOLLOW_SINGLE_LIMIT);
        // 同一拍的名额同时发放，最后 4 间可与下一轮的前 2 间一起入选。
        let expected = if due {
            before
        } else {
            (before + 6).min(rooms.len())
        };
        assert_eq!(seen.len(), expected, "第 {tick} 秒有队尾房间被跳过");
        if tick == 172 {
            assert_eq!(seen.len(), 1000);
        }
    }
    // 最后一拍批查应立即清掉全部排队状态。
    let recovered = fallback_queue(&rooms, &schedule, sessions, start + secs(181));
    assert!(recovered.slots.is_empty() && recovered.probe_after.is_empty());
    assert!(schedule
        .values()
        .all(|s| s.last_outcome == Some("ok") && s.queue.is_none()));
}

#[test]
fn douyin_slow_fallback_does_not_hold_the_next_batch_or_cross_accounts() {
    let db = seed(1000, "dy-slow-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let mut sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let stats = MonitorStats::new_at(crate::db::now_ts() - 1);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut schedule = HashMap::new();
    let secs = Duration::from_secs;
    for r in &rooms {
        let token = stats.dispatch_tracked("douyin", &r.id, 0, Instant::now(), CheckRoute::Batch);
        schedule.insert(
            r.id.clone(),
            Schedule {
                inflight: true,
                inflight_token: token,
                ..Default::default()
            },
        );
        tx.send(CheckReply {
            id: r.id.clone(),
            token,
            outcome: Outcome::BatchFallback(account),
        })
        .unwrap();
    }
    drain(
        &mut rx,
        &mut schedule,
        secs(30),
        secs(120),
        true,
        &stats,
        true,
    );
    let sample = stats.snapshot(crate::db::now_ts()).platforms["douyin"];
    assert_eq!(sample.check_unknown_24h, 1000);
    assert_eq!(sample.check_ok_24h + sample.check_failed_24h, 0);
    let now = Instant::now();
    let plan = fallback_queue(&rooms, &schedule, sessions, now);
    for r in &rooms {
        let s = schedule.get_mut(&r.id).unwrap();
        assert!(!s.inflight);
        s.queue = plan.slots.get(r.id.as_str()).copied();
        if s.queue.is_some_and(|slot| slot.admitted) {
            reserve_single_dispatch(
                s,
                &stats,
                "douyin",
                &r.id,
                CheckIdentity {
                    epoch: 0,
                    generation: 0,
                },
                now,
                false,
            );
        }
    }
    // 六路单查均未返回，不再派单；下一次批查仍能覆盖另外 994 间。
    let next = now + secs(30);
    let pending = fallback_queue(&rooms, &schedule, sessions, next);
    assert!(!pending.slots.values().any(|slot| slot.admitted));
    assert_eq!(
        schedule
            .values()
            .filter(|s| batch_room_ready(s, true, false, next))
            .count(),
        994
    );
    sessions[1].0 = account.wrapping_add(1);
    assert!(fallback_queue(&rooms, &schedule, sessions, next)
        .slots
        .is_empty());
}

#[test]
fn douyin_network_backoff_accepts_only_live_hits_and_keeps_misses_due() {
    let db = Arc::new(seed(1000, "dy-net-"));
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1")
        .unwrap();
    let recorder = Recorder::new(db.clone(), std::env::temp_dir(), None);
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let batch = start + secs(30);
    let mut schedule = HashMap::new();
    for (i, room) in rooms.iter().enumerate() {
        let id = room.id.as_str();
        let mut s = Schedule::default();
        apply_at(
            id,
            &mut s,
            Outcome::BatchFallback(account),
            policy,
            start,
            0,
        );
        s.single_started = Some(start + secs(1));
        let error = record_room_error_locked(
            &db,
            &recorder,
            room,
            PlatformError::Network("timeout".into()),
            Some(room_epoch(id)),
            room_check_generation(id),
        );
        apply_at(id, &mut s, error.outcome, policy, start + secs(2), 2);
        assert!(s.douyin_live_only(batch));
        assert_eq!((s.last_outcome, s.throttle_streak), (Some("failed"), 0));
        let deadline = s.next_at;
        assert!((start + secs(50)..=start + secs(74)).contains(&deadline));
        assert_eq!(next_check_at(&s, Some(batch), None), batch);
        assert_eq!(
            plan_batch_room(&s, true, false, false, batch),
            BatchRoomPlan::Batch
        );
        assert_eq!(
            plan_batch_room(&s, true, false, true, batch),
            BatchRoomPlan::Skip
        );
        assert_eq!(
            plan_batch_room(&s, true, true, false, batch),
            BatchRoomPlan::Skip
        );
        s.inflight = true;
        if i < 500 {
            apply_at(id, &mut s, Outcome::Ok, policy, batch, 30);
            assert!(!s.backoff && s.batch_gap.is_none() && !s.douyin_network_backoff);
            assert_eq!(s.last_outcome, Some("ok"));
        } else {
            apply_at(id, &mut s, Outcome::ProbeDeferred, policy, batch, 30);
            assert_eq!(
                (s.next_at, s.last_checked_at, s.error_count),
                (deadline, Some(2), 1)
            );
            apply_at(
                id,
                &mut s,
                Outcome::BatchFallback(account),
                policy,
                batch + secs(1),
                31,
            );
            assert_eq!(s.next_at, deadline);
            assert!(!s.douyin_live_only(deadline));
        }
        assert!(!s.inflight);
        schedule.insert(room.id.clone(), s);
    }
    let waiting = fallback_queue(&rooms, &schedule, sessions, batch + secs(2));
    assert_eq!(waiting.slots.len(), 500);
    assert!(!waiting.slots.values().any(|slot| slot.admitted));
    let ready = fallback_queue(&rooms, &schedule, sessions, start + secs(75));
    assert_eq!(
        ready.slots.values().filter(|s| s.admitted).count(),
        FOLLOW_SINGLE_LIMIT
    );
}

#[test]
fn douyin_probe_cooldown_does_not_block_batches_or_advance_waiting_rooms() {
    let db = seed(10000, "dy-limit-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let state = BatchState::new();
    let gate = &state.douyin_probes;
    for err in [
        PlatformError::Throttled { retry_after: 300 },
        PlatformError::Network("timeout".into()),
        PlatformError::Parse("invalid".into()),
        PlatformError::Upstream {
            code: 403,
            message: String::new(),
        },
    ] {
        gate.observe(&err, start);
        assert_eq!(gate.cooling(start), None);
    }
    let mut schedule = HashMap::new();
    for room in &rooms {
        let mut s = Schedule::default();
        apply_at(
            &room.id,
            &mut s,
            Outcome::BatchFallback(sessions[1].0),
            policy,
            start,
            0,
        );
        schedule.insert(room.id.clone(), s);
    }
    let first = fallback_queue(&rooms, &schedule, sessions, start);
    let mut sent = HashSet::new();
    for (id, slot) in first.slots {
        if slot.admitted {
            sent.insert(id);
            let entry = schedule.get_mut(id).unwrap();
            entry.single_started = Some(start);
            entry.inflight = true;
        }
    }
    assert_eq!(sent.len(), 6);
    // 六路响应乱序，较短的等待不能覆盖较长的。冷却只约束抖音单查。
    let until = start + secs(83);
    for (&id, wait) in sent.iter().zip([15, 83, 60, 30, 2, 1]) {
        gate.observe(
            &PlatformError::UpstreamRateLimited {
                platform: "抖音",
                retry_after: wait,
            },
            start,
        );
        apply_at(
            id,
            schedule.get_mut(id).unwrap(),
            Outcome::ThrottledUntil(start + secs(wait)),
            policy,
            start,
            0,
        );
    }
    assert_eq!(gate.cooling(start + secs(82)), Some(until));
    assert_eq!(batch_cooldown_until(&state), None);
    assert_eq!(
        platform_batch_due(
            start + secs(30),
            start + secs(30),
            batch_cooldown_until(&state)
        ),
        (true, false, false)
    );
    let first_waiting = fallback_queue(&rooms, &schedule, sessions, start + secs(1));
    for (id, slot) in first_waiting.slots {
        let entry = schedule.get_mut(id).unwrap();
        entry.queue = Some(slot);
        if !sent.contains(id) {
            assert!(batch_room_ready(entry, true, false, start + secs(30)));
        }
    }
    resume_schedule(&mut schedule, 30, until);
    assert_eq!(gate.cooling(until), None);
    let resumed = fallback_queue(&rooms, &schedule, sessions, until);
    let next: Vec<_> = resumed.slots.iter().filter(|(_, s)| s.admitted).collect();
    assert_eq!(next.len(), 6);
    assert!(next.into_iter().all(|(id, _)| !sent.contains(id)));
    gate.observe(
        &PlatformError::Upstream {
            code: 429,
            message: String::new(),
        },
        until,
    );
    assert_eq!(gate.cooling(until), Some(until + secs(30)));
}

#[tokio::test]
async fn douyin_thousand_pending_starts_recheck_each_room_after_network_cooldown() {
    let db = Arc::new(seed(1000, "dy-wait-"));
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let recorder = Recorder::new(db.clone(), std::env::temp_dir(), None);
    let rooms = db.list_monitor_rooms().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut starts = Box::pin(futures_util::future::join_all(
        rooms
            .iter()
            .map(|room| recorder.wait_for_probe_start(&room.id, deadline)),
    ));
    assert!(futures_util::poll!(&mut starts).is_pending());
    // 冷却期间分别取消、下播、暂停、关闭自动录制，余下的 600 路仍可开录。
    for i in 0..100 {
        recorder.cancel_auto_start(&format!("dy-wait-{i}"));
    }
    db.exec_batch_for_test(
        "UPDATE room SET is_live=0 WHERE CAST(room_key AS INTEGER) BETWEEN 100 AND 199;
         UPDATE room SET monitor_paused=1 WHERE CAST(room_key AS INTEGER) BETWEEN 200 AND 299;
         UPDATE room SET auto_record=0 WHERE CAST(room_key AS INTEGER) BETWEEN 300 AND 399;",
    )
    .unwrap();
    let ready = starts.await;
    assert!(Instant::now() >= deadline);
    assert_eq!(ready.iter().filter(|&&start| start).count(), 600);
    for (room, start) in rooms.iter().zip(ready) {
        assert_eq!(start, room.room_key.parse::<usize>().unwrap() >= 400);
    }
}

#[test]
fn mixed_room_snapshots_survive_chunk_boundaries_and_membership_changes() {
    let db = seed(10000, "scale-cache-");
    let (mut cache, mut meta) = (None, RoomsCacheMeta::default());
    let now = Instant::now();
    assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
    assert_eq!(meta.positions.len(), 10000);
    assert_eq!(db.room_aux_counts().unwrap(), (0, 0));
    // 1001 行跨越两个 500 行边界。查询返回的顺序可以与输入不同。
    for count in [1001, 5000, 10000, 0] {
        db.exec_batch_for_test(&format!(
            "UPDATE room SET is_live=created_at < {count} WHERE is_live != (created_at < {count})"
        ))
        .unwrap();
        for row in &cache.as_ref().unwrap().1 {
            if row.is_live != (row.created_at < count) {
                note_room_snapshot_changed_for(&row.id);
            }
        }
        let started = Instant::now();
        assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
        eprintln!("10000 rooms, {count} live, refresh {:?}", started.elapsed());
        let rooms = &cache.as_ref().unwrap().1;
        assert_eq!(rooms.len(), 10000);
        for (i, row) in rooms.iter().enumerate() {
            assert_eq!(row.is_live, row.created_at < count);
            assert_eq!(meta.positions[&row.id], i);
            assert_eq!(meta.room_revisions[i], room_snapshot_room_revision(&row.id));
        }
    }
    let id = "scale-cache-501";
    db.delete_room(id).unwrap();
    db.exec_batch_for_test("INSERT INTO douyin_follow(uid,created_at,updated_at) VALUES('pending',1,1);
        INSERT INTO douyin_follow(uid,promoted_room_id,created_at,updated_at) VALUES('converted','scale-cache-3',1,1);").unwrap();
    note_douyin_follows_changed();
    assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
    assert!(!meta.positions.contains_key(id));
    assert!(cache.as_ref().unwrap().2);
    assert_eq!(db.room_aux_counts().unwrap(), (1, 1));
    assert_eq!(db.list_removed_rooms().unwrap().len(), 1);
    assert_eq!(db.pending_douyin_follows().unwrap().len(), 1);
    db.restore_room(id).unwrap();
    assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
    assert!(!cache.as_ref().unwrap().1[meta.positions[id]].monitor_paused);
    assert_eq!(db.room_aux_counts().unwrap(), (0, 1));
    db.exec_batch_for_test("UPDATE room SET note='external' WHERE id='scale-cache-501'")
        .unwrap();
    assert!(refresh_rooms_cache(
        &db,
        &mut cache,
        &mut meta,
        now + ROOMS_TTL
    ));
    assert_eq!(
        cache.as_ref().unwrap().1[meta.positions[id]].note,
        "external"
    );
}

#[test]
fn mixed_network_failure_throttling_and_recovery_only_apply_once() {
    let now = Instant::now();
    let unix = crate::db::now_ts();
    let stats = MonitorStats::new_at(unix - 1);
    let mut schedule = HashMap::new();
    let db = seed(5000, "scale-net-");
    let (mut cache, mut meta) = (None, RoomsCacheMeta::default());
    assert!(refresh_rooms_cache(&db, &mut cache, &mut meta, now));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let statuses = MonitorStatusMap::default();
    let until = now + Duration::from_secs(120);
    let batches = HashMap::new();
    let base = Duration::from_secs(30);
    let rooms = &cache.as_ref().unwrap().1;
    for round in 0..2 {
        for room in rooms {
            let id = &room.id;
            let epoch = room_epoch(id);
            let token = stats.dispatch_tracked(&room.platform, id, epoch, now, CheckRoute::Batch);
            let entry = schedule.entry(id.clone()).or_insert_with(|| Schedule {
                epoch,
                check_generation: room_check_generation(id),
                ..Default::default()
            });
            entry.inflight = true;
            entry.inflight_token = token;
            let outcome = match (round, room.created_at / 5 % 4) {
                (0, 0) => Outcome::Paused(until, Purpose::Room, 7),
                (0, 1) => Outcome::ThrottledUntil(until),
                (0, 2) => Outcome::Failed,
                _ => Outcome::Ok,
            };
            for (token, outcome) in [
                (0, Outcome::Failed),
                (token, outcome),
                (token, Outcome::Failed),
            ] {
                tx.send(CheckReply {
                    id: id.clone(),
                    token,
                    outcome,
                })
                .unwrap();
            }
        }
        drain(&mut rx, &mut schedule, base, base * 4, true, &stats, true);
        snapshot_statuses_indexed(&schedule, &statuses, &batches, &cache, &meta.positions);
        let guard = statuses.lock().unwrap();
        assert_eq!(guard.len(), 5000);
        let mut offsets = HashSet::new();
        for room in rooms {
            let id = &room.id;
            let entry = schedule.get_mut(id).unwrap();
            assert!(!entry.inflight);
            let expected = match (round, room.created_at / 5 % 4) {
                (0, 0) => {
                    let original = entry.next_at;
                    resume_network_room(entry, id, 30, now, |_| 7);
                    assert_eq!(entry.next_at, original);
                    resume_network_room(entry, id, 30, now, |_| 8);
                    assert!(entry.network_pause.is_none());
                    assert!(entry.next_at <= now + base);
                    offsets.insert(entry.next_at);
                    "paused"
                }
                (0, 1) => {
                    assert!(entry.next_at >= until);
                    "throttled"
                }
                (0, 2) => "failed",
                _ => "ok",
            };
            assert_eq!(guard[id].last_outcome.as_deref(), Some(expected));
        }
        if round == 0 {
            assert!(offsets.len() > 1);
        }
        let report = stats.snapshot(crate::db::now_ts());
        for platform in PLATFORMS {
            let sample = report.platforms[platform];
            assert_eq!(sample.check_count_24h, 750 + 1000 * round);
            assert_eq!(sample.check_ok_24h, 250 + 1000 * round);
        }
    }
    schedule.clear();
    snapshot_statuses_indexed(&schedule, &statuses, &batches, &cache, &meta.positions);
    assert!(statuses.lock().unwrap().is_empty());
}

#[test]
fn burst_live_and_offline_requires_independent_evidence_and_respects_recording_guards() {
    use crate::recorder::FileGrowth;
    use evidence::{observe_parts, Verdict};
    let db = seed(1000, "scale-transition-");
    let mut rooms = db.list_monitor_rooms().unwrap();
    for room in &mut rooms {
        let id = &room.id;
        room.is_live = true;
        assert_eq!(observe_parts(id, 10, true, Some(123)), Verdict::Live);
        assert_eq!(
            observe_parts(id, 10, true, Some(123)),
            Verdict::DuplicateLive
        );
        let plan = |room: &omnirec_ipc::RoomRecord, safe, tracked| {
            plan_auto_start(room, Some("live"), None, safe, true, tracked, false)
        };
        assert_eq!(plan(room, true, false), AutoStartPlan::Start);
        assert_eq!(plan(room, true, true), AutoStartPlan::WakeTracked);
        assert_eq!(plan(room, false, false), AutoStartPlan::Idle);
        room.monitor_paused = true;
        assert_eq!(plan(room, true, false), AutoStartPlan::Idle);
        room.monitor_paused = false;
        room.auto_record = false;
        assert_eq!(plan(room, true, false), AutoStartPlan::Idle);
    }
    for room in rooms {
        let id = &room.id;
        assert_eq!(observe_parts(id, 11, false, None), Verdict::OfflinePending);
        assert_eq!(
            observe_parts(id, 11, false, None),
            Verdict::OfflineDuplicate
        );
        assert_eq!(observe_parts(id, 9, true, None), Verdict::Stale);
        let Verdict::OfflineReady(token) = observe_parts(id, 12, false, None) else {
            panic!("missing independent offline")
        };
        assert!(!should_stop_for_offline(true, FileGrowth::Growing));
        assert!(!should_stop_for_offline(true, FileGrowth::Unknown));
        assert!(should_stop_for_offline(true, FileGrowth::Stopped));
        assert!(evidence::commit_offline(id, token));
        assert!(!evidence::commit_offline(id, token));
        assert_eq!(observe_parts(id, 13, true, Some(234)), Verdict::Live);
        evidence::forget(id);
    }
}

/// 使用生产排期、退避和统计代码，不改变系统时钟，不调用真实平台。
#[test]
fn virtual_72h_schedule_recovers_without_replay_or_stale_statistics() {
    const DAY: i64 = stats::WINDOW_SECS;
    let origin = Instant::now();
    let unix = 1_800_000_000;
    let policy = RetryPolicy {
        base: Duration::from_secs(30),
        cap: Duration::from_secs(300),
        backoff_on: true,
    };
    for platform in PLATFORMS {
        let id = format!("clock-{platform}");
        let stats = MonitorStats::new_at(unix);
        let mut verified = 0;
        let mut entry = Schedule {
            next_at: origin,
            grid_at: origin,
            ..Default::default()
        };
        let mut per_day = [0_i64; 3];
        for sec in 0..=3 * DAY {
            // 边界处先结算上一天。实际排期有毫秒抖动，不能用下一次到期时间代替整秒节拍。
            if sec > 0 && sec % DAY == 0 {
                let stats_day = stats.snapshot(unix + sec - 1).platforms[platform];
                assert_eq!(stats_day.check_count_24h, per_day[verified]);
                assert_eq!(stats_day.check_throttled_24h, 1);
                assert!(stats_day.check_failed_24h > 0);
                verified += 1;
                if verified == 3 {
                    break;
                }
            }
            let now = origin + Duration::from_secs(sec as u64);
            let day = (sec / DAY) as usize;
            let phase = sec % DAY;
            // 一次睡眠跨过多个拍点，恢复后不得连续追补。
            if (36_000..39_600).contains(&phase) {
                continue;
            }
            if phase == 39_600 {
                assert!(entry.next_at < now);
            }
            if entry.network_pause.is_some() {
                let recovered = phase >= 18_120;
                resume_network_room(&mut entry, &id, 30, now, |_| if recovered { 2 } else { 1 });
                assert_eq!(entry.network_pause.is_none(), recovered);
            }
            if now < entry.next_at {
                continue;
            }
            let outcome = match phase {
                7200..=7259 => Outcome::ThrottledUntil(now + Duration::from_secs(90)),
                10800..=10859 => Outcome::Failed,
                18000..=18059 => Outcome::Paused(now + Duration::from_secs(600), Purpose::Room, 1),
                _ => Outcome::Ok,
            };
            let token = stats.dispatch_tracked(platform, &id, 0, now, CheckRoute::Batch);
            let stamp = unix + sec;
            assert!(stats.record_result_tracked(&id, token, outcome, now, stamp));
            assert!(!stats.record_result_tracked(&id, token, Outcome::Failed, now, stamp));
            apply_at(&id, &mut entry, outcome, policy, now, stamp);
            assert_eq!(entry.last_checked_at, Some(stamp));
            assert!(entry.next_at > now);
            if !matches!(outcome, Outcome::Paused(..)) {
                per_day[day] += 1;
            }
            match outcome {
                Outcome::ThrottledUntil(until) => assert_eq!(entry.next_at, until),
                Outcome::Failed => assert!(entry.backoff && entry.error_count > 0),
                Outcome::Ok => {
                    assert!(!entry.backoff && entry.error_count == 0);
                    if phase == 39_600 {
                        assert_eq!(entry.grid_at, now + policy.base);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(verified, 3);
        assert_eq!(
            stats.snapshot(unix + 4 * DAY).platforms[platform].check_count_24h,
            0
        );
        assert!(per_day.iter().all(|count| (2600..=2880).contains(count)));
    }
}

#[test]
fn douyin_ten_thousand_misses_release_batch_and_keep_queue_order_until_live() {
    let db = seed(10000, "dy-review-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let stats = MonitorStats::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut schedule = HashMap::new();
    let to_probe = select_douyin_offline_probes(&rooms, |_| false, &Mutex::default(), 3);
    assert_eq!(to_probe.len(), rooms.len());
    for r in &rooms {
        let token = stats.dispatch_tracked("douyin", &r.id, 0, start, CheckRoute::Batch);
        schedule.insert(
            r.id.clone(),
            Schedule {
                inflight: true,
                inflight_token: token,
                last_checked_at: Some(42),
                ..Default::default()
            },
        );
        tx.send(CheckReply {
            id: r.id.clone(),
            token,
            outcome: Outcome::DouyinReview(account),
        })
        .unwrap();
    }
    drain(
        &mut rx,
        &mut schedule,
        secs(30),
        secs(120),
        true,
        &stats,
        true,
    );
    assert!(stats.snapshot(crate::db::now_ts()).platforms.is_empty());
    assert!(schedule
        .values()
        .all(|s| !s.inflight && s.last_checked_at == Some(42)));
    let now = Instant::now();
    let plan = fallback_queue(&rooms, &schedule, sessions, now);
    assert_eq!(plan.slots.len(), 10000);
    assert!(plan.probe_after.is_empty());
    let mut slow = Vec::new();
    for r in &rooms {
        let entry = schedule.get_mut(&r.id).unwrap();
        entry.queue = Some(plan.slots[r.id.as_str()]);
        if plan_follow_room(entry, false, false, false, false, now) == BatchRoomPlan::QueuedSingle {
            let identity = CheckIdentity {
                epoch: 0,
                generation: 0,
            };
            let token = dispatch_due_single_room(
                r,
                entry,
                identity,
                room_snapshot_room_revision(&r.id),
                &stats,
                policy,
                now,
            )
            .unwrap();
            slow.push((r, token));
        }
    }
    assert_eq!(slow.len(), 6);
    let at = now + secs(30);
    let next = fallback_queue(&rooms, &schedule, sessions, at);
    assert!(!next.slots.values().any(|slot| slot.admitted));
    let mut processed = 0;
    for r in &rooms {
        let entry = schedule.get_mut(&r.id).unwrap();
        entry.queue = Some(next.slots[r.id.as_str()]);
        if plan_follow_room(entry, true, false, false, false, at) == BatchRoomPlan::Batch {
            // 模拟新一轮命中一半，另一半继续排队；等待期间既不写离线，也不刷新旧房态。
            let before = entry.next_at;
            let hit = processed % 2 == 0;
            apply_at(
                &r.id,
                entry,
                if hit {
                    Outcome::Ok
                } else {
                    Outcome::ProbeDeferred
                },
                policy,
                at,
                72,
            );
            if hit {
                assert!(entry.douyin_review.is_none() && entry.queue.is_none());
            } else {
                assert_eq!((entry.next_at, entry.last_checked_at), (before, Some(42)));
            }
            processed += 1;
        }
    }
    assert_eq!(processed, 9994);
    let (first, token) = slow[0];
    tx.send(CheckReply {
        id: first.id.clone(),
        token,
        outcome: Outcome::Ok,
    })
    .unwrap();
    tx.send(CheckReply {
        id: first.id.clone(),
        token,
        outcome: Outcome::Failed,
    })
    .unwrap();
    drain(
        &mut rx,
        &mut schedule,
        secs(30),
        secs(120),
        true,
        &stats,
        true,
    );
    let results = stats.snapshot(crate::db::now_ts()).platforms["douyin"];
    assert_eq!((results.check_ok_24h, results.check_count_24h), (1, 1));
    let done = &schedule[&first.id];
    assert!(done.douyin_review.is_none() && done.queue.is_none() && done.sample_period.is_none());
    let remaining = fallback_queue(&rooms, &schedule, sessions, at + secs(1));
    assert_eq!(remaining.slots.len(), 4997 + 5);
    assert_eq!(remaining.slots.values().filter(|s| s.admitted).count(), 1);
    let mut switched = sessions;
    switched[1].0 = account.wrapping_add(1);
    assert!(fallback_queue(&rooms, &schedule, switched, at)
        .slots
        .is_empty());
}

#[test]
fn douyin_review_progresses_even_when_every_follow_batch_is_overdue() {
    let db = seed(1000, "dy-occupied-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(5),
        cap: secs(120),
        backoff_on: true,
    };
    let mut schedule = HashMap::new();
    for r in &rooms {
        let mut s = Schedule::default();
        apply_at(
            &r.id,
            &mut s,
            Outcome::DouyinReview(sessions[1].0),
            policy,
            start,
            0,
        );
        schedule.insert(r.id.clone(), s);
    }
    let mut seen = HashSet::new();
    for cycle in 0..=167 {
        let at = start + secs(6 * cycle);
        resume_schedule(&mut schedule, 5, at);
        let plan = fallback_queue(&rooms, &schedule, sessions, at);
        assert!(plan.probe_after.is_empty());
        let mut launched = 0;
        for r in &rooms {
            let entry = schedule.get_mut(&r.id).unwrap();
            entry.queue = plan.slots.get(r.id.as_str()).copied();
            if seen.contains(r.id.as_str()) {
                continue;
            }
            assert_eq!(
                plan_follow_room(entry, true, true, false, false, at),
                BatchRoomPlan::Skip
            );
            assert_eq!(
                plan_follow_room(entry, true, false, true, false, at),
                BatchRoomPlan::Skip
            );
            assert_eq!(
                plan_follow_room(entry, true, false, false, true, at),
                BatchRoomPlan::Batch
            );
            match plan_follow_room(entry, true, false, false, false, at) {
                BatchRoomPlan::QueuedSingle => {
                    assert!(seen.insert(r.id.as_str()));
                    entry.single_started = Some(at);
                    apply_at(&r.id, entry, Outcome::Ok, policy, at + secs(4), 42);
                    launched += 1;
                }
                BatchRoomPlan::Batch => {
                    apply_at(&r.id, entry, Outcome::ProbeDeferred, policy, at, 43)
                }
                other => panic!("复查派发错误 {other:?}"),
            }
        }
        assert!(launched <= FOLLOW_SINGLE_LIMIT);
        assert_eq!(seen.len(), (cycle as usize * 6).min(1000));
    }
    assert!(
        fallback_queue(&rooms, &schedule, sessions, start + secs(1100))
            .slots
            .is_empty()
    );
}

#[test]
fn douyin_review_is_one_shot_and_only_current_success_counts_for_unfollow() {
    let db = seed(2, "dy-oneshot-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1,is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let room = &rooms[0];
    let account = crate::account::recovery::identity("douyin");
    let identity = CheckIdentity {
        epoch: room_epoch(&room.id),
        generation: room_check_generation(&room.id),
    };
    let misses = Mutex::default();
    let commit =
        |identity, owner, live| commit_douyin_review(&db, room, identity, owner, live, &misses);
    commit(identity, account.wrapping_add(1), Some(true));
    commit(
        CheckIdentity {
            generation: identity.generation + 1,
            ..identity
        },
        account,
        Some(true),
    );
    commit(
        CheckIdentity {
            epoch: identity.epoch + 1,
            ..identity
        },
        account,
        Some(true),
    );
    assert!(misses.lock().unwrap().is_empty());
    commit(identity, account, Some(true));
    commit(identity, account, None);
    assert_eq!(misses.lock().unwrap()[&room.id], 1);
    commit(identity, account, Some(false));
    assert!(misses.lock().unwrap().is_empty());
    commit(identity, account, Some(true));
    assert!(db.monitor_room(&room.id).unwrap().unwrap().batch_follow);
    commit(identity, account, Some(true));
    assert!(!db.monitor_room(&room.id).unwrap().unwrap().batch_follow);
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let now = Instant::now();
    let r = &rooms[1];
    let mut entry = Schedule::default();
    let queue = Outcome::DouyinReview(account);
    apply_at(&r.id, &mut entry, queue, policy, now, 1);
    apply_at(
        &r.id,
        &mut entry,
        Outcome::ProbeDeferred,
        policy,
        now + secs(1),
        2,
    );
    assert_eq!(entry.douyin_review, Some(account));
    apply_at(
        &r.id,
        &mut entry,
        Outcome::BatchFallback(account),
        policy,
        now + secs(30),
        31,
    );
    assert_eq!(entry.next_at, now);
    assert!(entry.douyin_review.is_none());
    assert!(entry.fallback_since(account).is_some());
    apply_at(&r.id, &mut entry, queue, policy, now + secs(60), 61);
    assert_eq!(entry.next_at, now);
    assert!(entry.batch_gap.is_none());
    entry.single_started = Some(now + secs(61));
    apply_at(
        &r.id,
        &mut entry,
        Outcome::DouyinNetwork,
        policy,
        now + secs(62),
        63,
    );
    assert!(entry.douyin_review.is_none() && entry.douyin_live_only(now + secs(63)));
    let mut schedule = HashMap::from([(r.id.clone(), entry)]);
    assert!(
        fallback_queue(&rooms, &schedule, test_sessions([true; 3]), now + secs(180))
            .slots
            .is_empty()
    );
    apply_at(
        &r.id,
        schedule.get_mut(&r.id).unwrap(),
        queue,
        policy,
        now + secs(180),
        181,
    );
    mark_paused_schedule(&mut schedule);
    assert!(schedule[&r.id].douyin_review.is_none());
}

#[test]
fn douyin_review_slots_survive_removal_and_are_returned_without_waiters() {
    let gate = DouyinProbes::default();
    let mut requests: Vec<_> = (0..FOLLOW_SINGLE_LIMIT)
        .map(|_| gate.slots.clone().try_acquire_owned().unwrap())
        .collect();
    // 排期已经移除，异步请求仍共享同一组名额。
    let resumed = gate.clone();
    drop(gate);
    assert!(resumed.slots.clone().try_acquire_owned().is_err());
    requests.pop();
    let replacement = resumed.slots.clone().try_acquire_owned().unwrap();
    assert!(resumed.slots.clone().try_acquire_owned().is_err());
    drop((requests, replacement));
    assert_eq!(resumed.slots.available_permits(), FOLLOW_SINGLE_LIMIT);
}

fn douyin_live_hit(
    r: &omnirec_ipc::RoomRecord,
) -> crate::platform::douyin_follow::DouyinLiveFollow {
    crate::platform::douyin_follow::DouyinLiveFollow {
        uid: format!("7{}", r.room_key),
        sec_uid: String::new(),
        web_rid: r.room_key.clone(),
        internal_room_id: format!("1{}", r.room_key),
        uname: r.host_name.clone(),
        title: "live title".into(),
        avatar_url: None,
        cover_url: None,
        area_name: None,
        online: None,
        started_at: Some(123),
        started_at_source: Some("start_time"),
    }
}

// 真实调度、队列、在途令牌和 DB 写入。只替换外部请求，确保两种返回顺序都可重现。
#[tokio::test]
async fn douyin_overlapping_live_hits_win_without_duplicate_checks_or_demotion() {
    let db = seed(10000, "dy-overlap-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin', batch_follow=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let policy = RetryPolicy {
        base: Duration::from_secs(30),
        cap: Duration::from_secs(120),
        backoff_on: true,
    };
    let stats = MonitorStats::new();
    let mut state = BatchState::new();
    let now = Instant::now();
    let identity = CheckIdentity {
        epoch: 0,
        generation: 0,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            let mut s = Schedule::default();
            apply_at(
                &r.id,
                &mut s,
                Outcome::DouyinReview(account),
                policy,
                now,
                1,
            );
            (r.id.clone(), s)
        })
        .collect();
    for same_tick in [false, true] {
        let at = now + Duration::from_secs(if same_tick { 60 } else { 29 });
        let plan = fallback_queue(&rooms, &schedule, sessions, at);
        let mut pending = Vec::new();
        let mut ordinary = 0;
        for r in &rooms {
            let entry = schedule.get_mut(&r.id).unwrap();
            entry.queue = plan.slots.get(r.id.as_str()).copied();
            if plan_follow_room(entry, same_tick, false, false, false, at)
                == BatchRoomPlan::QueuedSingle
            {
                let token = dispatch_due_single_room(
                    r,
                    entry,
                    identity,
                    room_snapshot_room_revision(&r.id),
                    &stats,
                    policy,
                    at,
                )
                .unwrap();
                let probe = state.active_probes.register(&r.id, token, account);
                assert!(state
                    .active_probes
                    .overlap(r, entry, account.wrapping_add(1))
                    .is_none());
                commit_douyin_review(
                    &db,
                    r,
                    identity,
                    account,
                    Some(true),
                    &state.unfollow_misses,
                );
                state.missing.lock().unwrap().insert(r.id.clone(), 1);
                let overlap = state.active_probes.overlap(r, entry, account).unwrap();
                pending.push((r, token, probe, overlap));
            } else if plan_follow_room(entry, true, false, false, false, at) == BatchRoomPlan::Batch
            {
                ordinary += 1;
            }
        }
        assert_eq!((ordinary, pending.len()), (9994, 6));
        for (n, (r, token, mut probe, overlap)) in pending.into_iter().enumerate() {
            let live = douyin_live_hit(r);
            let response = probe.resolve(async move {
                if n % 2 == 0 {
                    std::future::pending::<()>().await;
                }
                if n % 3 == 0 {
                    Outcome::DouyinNetwork
                } else {
                    Outcome::Ok
                }
            });
            tokio::pin!(response);
            assert!(futures_util::poll!(&mut response).is_pending());
            overlap.publish(account, at, &live);
            drop(overlap);
            let douyin_probe::Resolution::Live(hit) =
                tokio::time::timeout(Duration::from_secs(1), response)
                    .await
                    .unwrap()
            else {
                panic!("本拍在播结果未覆盖重叠单查")
            };
            assert!(hit.info.is_live && evidence::matches_room(r, &hit.info));
            assert_eq!(hit.started, at);
            assert!(stats.note_route(&r.id, token, CheckRoute::Batch));
            commit_room_info_write(&db, &r.id, &hit.info, true).unwrap();
            let finish = |identity, account, outcome| {
                douyin_probe::finish_hit(
                    &r.id,
                    identity,
                    account,
                    &state.missing,
                    &state.unfollow_misses,
                    outcome,
                )
            };
            assert_eq!(
                finish(identity, account, Outcome::Superseded),
                Outcome::Superseded
            );
            assert_eq!(
                finish(identity, account.wrapping_add(1), Outcome::Ok),
                Outcome::Discarded
            );
            assert_eq!(
                finish(
                    CheckIdentity {
                        generation: 1,
                        ..identity
                    },
                    account,
                    Outcome::Ok
                ),
                Outcome::Discarded
            );
            assert!(state.missing.lock().unwrap().contains_key(&r.id));
            assert!(state.unfollow_misses.lock().unwrap().contains_key(&r.id));
            let committed = finish(identity, account, Outcome::Ok);
            assert_eq!(committed, Outcome::DouyinHit);
            let saved = db.monitor_room(&r.id).unwrap().unwrap();
            assert!(
                saved.is_live
                    && saved.batch_follow
                    && auto_start_eligible(&saved, &saved.title, None)
            );
            for outcome in [committed, Outcome::DouyinNetwork] {
                tx.send(CheckReply {
                    id: r.id.clone(),
                    token,
                    outcome,
                })
                .unwrap();
            }
        }
        drain(
            &mut rx,
            &mut schedule,
            policy.base,
            policy.cap,
            true,
            &stats,
            true,
        );
        assert!(state.missing.lock().unwrap().is_empty());
        assert!(state.unfollow_misses.lock().unwrap().is_empty());
        let counts = stats.snapshot(crate::db::now_ts()).platforms["douyin"];
        assert_eq!(
            (counts.check_count_24h, counts.check_failed_24h),
            (if same_tick { 12 } else { 6 }, 0)
        );
        assert!(schedule
            .values()
            .filter(|s| s.last_outcome.is_some())
            .all(|s| s.last_outcome == Some("ok")
                && s.queue.is_none()
                && !s.backoff
                && !s.inflight
                && s.douyin_review.is_none()));
    }
}

#[tokio::test]
async fn douyin_overlap_miss_cancellation_and_account_change_keep_the_single_result() {
    let db = seed(1, "dy-release-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin',batch_follow=1")
        .unwrap();
    let room = &db.list_monitor_rooms().unwrap()[0];
    let mut active = douyin_probe::Active::default();
    let mut entry = Schedule {
        inflight: true,
        single_started: Some(Instant::now()),
        inflight_token: 1,
        ..Default::default()
    };
    let mut probe = active.register(&room.id, 1, 7);
    let overlap = active.overlap(room, &entry, 7).unwrap();
    let mut response = Box::pin(probe.resolve(async { Outcome::DouyinNetwork }));
    assert!(futures_util::poll!(&mut response).is_pending());
    drop(overlap);
    assert!(matches!(
        response.await,
        douyin_probe::Resolution::Single(Outcome::DouyinNetwork)
    ));
    let mut probe = active.register(&room.id, 1, 7);
    entry.inflight_token = 2;
    assert!(active.overlap(room, &entry, 7).is_none());
    entry.inflight_token = 1;
    entry.discard_inflight = true;
    assert!(active.overlap(room, &entry, 7).is_none());
    assert!(matches!(
        probe.resolve(async { Outcome::Ok }).await,
        douyin_probe::Resolution::Single(Outcome::Ok)
    ));
}

#[tokio::test]
async fn soop_ten_thousand_anonymous_rooms_yield_to_login_without_losing_cooldown() {
    let db = seed(10000, "soop-wait-");
    db.exec_batch_for_test("UPDATE room SET platform='soop'")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let stats = MonitorStats::new();
    let mut state = BatchState::new();
    let start = Instant::now();
    let interval = soop_budget::period(30, rooms.len(), Duration::ZERO);
    assert_eq!(interval, 5000);
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                Schedule {
                    next_at: start + Duration::from_secs(spread(&r.id, interval) as u64),
                    soop_single_secs: interval,
                    interval_secs: interval,
                    ..Default::default()
                },
            )
        })
        .collect();
    let now = start + Duration::from_secs(30);
    state.sync_soop_mode(None, &mut schedule, &stats, now);
    let slots = state
        .soop_stations
        .queue(&rooms, &schedule, now, interval, None);
    assert_eq!(slots.len(), 10000);
    assert_eq!(slots.values().filter(|s| s.admitted).count(), 2);
    assert_eq!(slots.values().filter_map(|s| s.position).max(), Some(9998));
    let mut pending = Vec::new();
    for (id, slot) in slots {
        let entry = schedule.get_mut(id).unwrap();
        entry.queue = Some(slot);
        if slot.admitted {
            let token = reserve_single_dispatch(
                entry,
                &stats,
                "soop",
                id,
                CheckIdentity {
                    epoch: 0,
                    generation: 0,
                },
                now,
                false,
            );
            pending.push((id, token, state.soop_stations.reserve(id, token)));
        }
    }
    assert!(state
        .soop_stations
        .queue(&rooms, &schedule, now, interval, None)
        .values()
        .all(|s| !s.admitted));
    let until = now + Duration::from_secs(8);
    soop_budget::extend(&state.not_before, until);
    state.at = Some(now + Duration::from_secs(5000));
    state.scheduled_from = Some(now);
    state.sync_soop_mode(Some(1), &mut schedule, &stats, now);
    assert_eq!(state.at, Some(now));
    assert!(state.scheduled_from.is_none());
    let cooldown = *state.not_before.lock().unwrap();
    assert_eq!(
        platform_batch_due(now, state.at.unwrap(), cooldown),
        (false, true, false)
    );
    assert_eq!(
        platform_batch_due(until, state.at.unwrap(), cooldown),
        (true, false, true)
    );
    assert_eq!(
        schedule
            .values()
            .filter(|s| batch_room_ready(s, true, false, until))
            .count(),
        10000
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    for (id, old, ticket) in pending {
        assert!(!ticket.start(None).await);
        let entry = schedule.get_mut(id).unwrap();
        let token = stats.dispatch_tracked("soop", id, 0, until, CheckRoute::Batch);
        entry.inflight = true;
        entry.inflight_token = token;
        entry.soop_single_secs = 0;
        tx.send(CheckReply {
            id: id.into(),
            token: old,
            outcome: Outcome::Failed,
        })
        .unwrap();
        tx.send(CheckReply {
            id: id.into(),
            token,
            outcome: Outcome::Ok,
        })
        .unwrap();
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
    let sample = stats.snapshot(crate::db::now_ts()).platforms["soop"];
    assert_eq!((sample.check_count_24h, sample.check_ok_24h), (2, 2));
    state.sync_soop_mode(Some(1), &mut schedule, &stats, until);
    assert_eq!(state.at, Some(now));
}

#[test]
fn soop_anonymous_rotation_preserves_the_oldest_due_rooms_across_ticks() {
    let db = seed(1000, "soop-turn-");
    db.exec_batch_for_test("UPDATE room SET platform='soop'")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let start = Instant::now();
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                Schedule {
                    next_at: start,
                    grid_at: start,
                    soop_single_secs: 500,
                    ..Default::default()
                },
            )
        })
        .collect();
    let mut queue = soop_budget::Stations::default();
    let mut seen = HashSet::new();
    for tick in 0..500 {
        let now = start + Duration::from_secs(tick);
        resume_schedule(&mut schedule, 30, now);
        let slots = queue.queue(&rooms, &schedule, now, 500, None);
        for r in &rooms {
            let entry = schedule.get_mut(&r.id).unwrap();
            entry.queue = slots.get(r.id.as_str()).copied();
            if entry.queue.is_some_and(|s| s.admitted) {
                assert!(seen.insert(&r.id));
                entry.next_at = now + Duration::from_secs(500);
            }
        }
        assert_eq!(seen.len(), (tick as usize + 1) * 2);
    }
}

// 单查已经进入开录业务后，名单才开始请求。控制两种完成顺序，既不能取消
// 已经开始的操作，也不能把新命中算作连续第二次取关证据。
#[tokio::test]
async fn douyin_late_hits_during_start_keep_all_six_follows_among_ten_thousand() {
    let db = seed(10_000, "dy-late-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin', batch_follow=1, is_live=1")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let sessions = test_sessions([true; 3]);
    let account = sessions[1].0;
    let mut state = BatchState::new();
    let stats = MonitorStats::new();
    let identity = CheckIdentity {
        epoch: 0,
        generation: 0,
    };
    let now = Instant::now();
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                Schedule {
                    next_at: now,
                    douyin_review: Some(account),
                    ..Default::default()
                },
            )
        })
        .collect();
    let plan = fallback_queue(&rooms, &schedule, sessions, now);
    let started = std::cell::Cell::new(0);
    let finished = std::cell::Cell::new(0);
    let release = tokio::sync::Notify::new();
    let mut active = Vec::new();
    let mut ordinary = 0;
    for r in &rooms {
        let entry = schedule.get_mut(&r.id).unwrap();
        entry.queue = plan.slots.get(r.id.as_str()).copied();
        if plan_follow_room(entry, false, false, false, false, now) != BatchRoomPlan::QueuedSingle {
            assert_eq!(
                plan_follow_room(entry, true, false, false, false, now),
                BatchRoomPlan::Batch
            );
            ordinary += 1;
            continue;
        }
        commit_douyin_review(
            &db,
            r,
            identity,
            account,
            Some(true),
            &state.unfollow_misses,
        );
        state.missing.lock().unwrap().insert(r.id.clone(), 1);
        let token = reserve_single_dispatch(entry, &stats, "douyin", &r.id, identity, now, false);
        let permit = state
            .douyin_probes
            .slots
            .clone()
            .try_acquire_owned()
            .unwrap();
        let dispatch = douyin_probe::Dispatch::new(&mut state, &r.id, entry, account, permit);
        let mut work = Box::pin(dispatch.settle(
            &db,
            r,
            &stats,
            async { Some(()) },
            |_| async {
                started.set(started.get() + 1);
                release.notified().await;
                finished.set(finished.get() + 1);
                (Outcome::Ok, Some(true))
            },
            |_| async { panic!("已经开始开录的房间不应二次执行业务") },
        ));
        assert!(futures_util::poll!(&mut work).is_pending());
        let overlap = state.active_probes.overlap(r, entry, account).unwrap();
        active.push((r, token, work, overlap));
    }
    assert_eq!((ordinary, active.len(), started.get()), (9994, 6, 6));
    assert_eq!(state.douyin_probes.slots.available_permits(), 0);
    for (r, _, _, overlap) in active.iter().take(3) {
        overlap.publish(account, now, &douyin_live_hit(r));
    }
    release.notify_waiters();
    for (r, _, work, overlap) in active.iter_mut().skip(3) {
        assert!(futures_util::poll!(&mut *work).is_pending());
        assert!(db.monitor_room(&r.id).unwrap().unwrap().batch_follow);
        overlap.publish(account, now, &douyin_live_hit(r));
    }
    for (r, token, work, overlap) in active {
        drop(overlap);
        let outcome = tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::DouyinHit);
        assert!(db.monitor_room(&r.id).unwrap().unwrap().batch_follow);
        assert!(stats.record_result_tracked(&r.id, token, outcome, now, 42));
        assert!(!stats.record_result_tracked(&r.id, token, Outcome::Failed, now, 42));
    }
    assert_eq!((started.get(), finished.get()), (6, 6));
    assert!(state.missing.lock().unwrap().is_empty());
    assert!(state.unfollow_misses.lock().unwrap().is_empty());
    assert_eq!(state.douyin_probes.slots.available_permits(), 6);
    assert_eq!(stats.snapshot(42).platforms["douyin"].check_ok_24h, 6);
}

#[tokio::test]
async fn douyin_late_miss_releases_single_and_late_live_can_replace_failed_single() {
    let db = seed(3, "dy-late-miss-");
    db.exec_batch_for_test("UPDATE room SET platform='douyin', batch_follow=1")
        .unwrap();
    let account = test_sessions([true; 3])[1].0;
    let now = Instant::now();
    let stats = MonitorStats::new();
    let mut state = BatchState::new();
    let identity = CheckIdentity {
        epoch: 0,
        generation: 0,
    };
    for (n, r) in db.list_monitor_rooms().unwrap().iter().enumerate() {
        let mut entry = Schedule {
            douyin_review: Some(account),
            ..Default::default()
        };
        commit_douyin_review(
            &db,
            r,
            identity,
            account,
            Some(true),
            &state.unfollow_misses,
        );
        reserve_single_dispatch(&mut entry, &stats, "douyin", &r.id, identity, now, false);
        let slot = state
            .douyin_probes
            .slots
            .clone()
            .try_acquire_owned()
            .unwrap();
        let dispatch = douyin_probe::Dispatch::new(&mut state, &r.id, &entry, account, slot);
        let release = tokio::sync::Notify::new();
        let mut work = Box::pin(dispatch.settle(
            &db,
            r,
            &stats,
            async { Some(()) },
            |_| async {
                release.notified().await;
                match n {
                    0 => (Outcome::Ok, Some(true)),
                    1 => (Outcome::DouyinNetwork, None),
                    _ => (Outcome::Ok, Some(false)),
                }
            },
            |hit| {
                assert!(n > 0 && hit.info.is_live && hit.room.id == r.id);
                commit_room_info_write(&db, &r.id, &hit.info, true).unwrap();
                async { Outcome::Ok }
            },
        ));
        assert!(futures_util::poll!(&mut work).is_pending());
        let overlap = state.active_probes.overlap(r, &entry, account).unwrap();
        release.notify_waiters();
        assert!(futures_util::poll!(&mut work).is_pending());
        if n > 0 {
            overlap.publish(account, now, &douyin_live_hit(r));
        }
        drop(overlap);
        let outcome = tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            if n == 0 {
                Outcome::Ok
            } else {
                Outcome::DouyinHit
            }
        );
        let latest = db.monitor_room(&r.id).unwrap().unwrap();
        assert_eq!((latest.batch_follow, latest.is_live), (n > 0, n > 0));
    }
}

// 真实入队、令牌结算与派发选择。只推进模拟时钟，不向 SOOP 发送批量请求。
#[test]
fn soop_login_ten_thousand_separates_list_from_station_backlog_and_switches_owner() {
    let db = seed(10_000, "soop-list-");
    db.exec_batch_for_test("UPDATE room SET platform='soop'")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let stats = MonitorStats::new();
    let now = Instant::now();
    let secs = Duration::from_secs;
    let mut state = BatchState::new();
    let owner = 17;
    let mut schedule = HashMap::new();
    state.sync_soop_mode(Some(owner), &mut schedule, &stats, now);
    let round = Arc::new(soop_budget::Round::new(
        30,
        owner,
        state.soop_cursor.clone(),
        state.not_before.clone(),
    ));
    round.page();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let tokens = rooms
        .iter()
        .map(|r| {
            let token = stats.dispatch_tracked("soop", &r.id, 0, now, CheckRoute::Batch);
            schedule.insert(
                r.id.clone(),
                Schedule {
                    inflight: true,
                    inflight_token: token,
                    ..Default::default()
                },
            );
            (r.id.clone(), token)
        })
        .collect();
    let reporter = BatchReporter {
        douyin_probes: Default::default(),
        douyin_live_only: Default::default(),
        soop_requests: Some(round.clone()),
        tx,
        completed: Default::default(),
        tokens: Arc::new(tokens),
        stats: stats.clone(),
    };
    let (missing, hits) = rooms.split_at(5000);
    for r in hits {
        reporter.send(&r.id, Outcome::Ok);
    }
    round.enqueue(missing, &reporter);
    assert_eq!(round.counts(), (1, 5000));
    let (pages, elapsed) = round.list_cost(secs(1)).unwrap();
    assert_eq!(soop_budget::period(30, pages, elapsed), 30);
    assert_eq!(soop_budget::period(30, pages, secs(40)), 40);
    drain(
        &mut rx,
        &mut schedule,
        secs(30),
        secs(120),
        true,
        &stats,
        true,
    );
    assert_eq!(
        stats.snapshot(crate::db::now_ts()).platforms["soop"].check_count_24h,
        5000
    );
    assert!(schedule.values().all(|s| !s.inflight));
    assert!(missing
        .iter()
        .all(|r| schedule[&r.id].last_checked_at.is_none()));
    let later = Instant::now() + secs(30);
    let slots = state
        .soop_stations
        .queue(&rooms, &schedule, later, 30, Some(owner));
    assert_eq!(slots.len(), 5000);
    assert_eq!(slots.values().filter(|s| s.admitted).count(), 2);
    let mut pending = Vec::new();
    for r in &rooms {
        let entry = schedule.get_mut(&r.id).unwrap();
        entry.queue = slots.get(r.id.as_str()).copied();
        let plan = plan_follow_room(entry, true, false, false, false, later);
        if plan == BatchRoomPlan::QueuedSingle {
            let token = reserve_single_dispatch(
                entry,
                &stats,
                "soop",
                &r.id,
                CheckIdentity {
                    epoch: 0,
                    generation: 0,
                },
                later,
                false,
            );
            pending.push(state.soop_stations.reserve(&r.id, token));
        } else {
            assert_eq!(plan, BatchRoomPlan::Batch);
        }
    }
    assert_eq!(pending.len(), 2);
    assert!(hits
        .iter()
        .all(|r| batch_room_ready(&schedule[&r.id], true, false, later)));
    // 在限速锁上等待时切换账号。旧名额全部归还，旧队尾不得占用新账号配额。
    let until = later + secs(10);
    soop_budget::extend(&state.not_before, until);
    soop_budget::advance(&state.soop_cursor, "last");
    *state.soop_cost.lock().unwrap() = (99, secs(50));
    state.sync_soop_mode(Some(owner + 1), &mut schedule, &stats, later);
    assert_eq!(state.at, Some(later));
    assert_eq!(soop_budget::cooling(&state.not_before), Some(until));
    assert!(state.soop_cursor.lock().unwrap().is_none());
    assert_eq!(*state.soop_cost.lock().unwrap(), (0, Duration::ZERO));
    assert!(state
        .soop_stations
        .queue(&rooms, &schedule, later, 30, Some(owner + 1))
        .is_empty());
    assert_eq!(
        schedule
            .values()
            .filter(|s| batch_room_ready(s, true, false, until))
            .count(),
        10_000
    );
    mark_paused_schedule(&mut schedule);
    assert!(schedule.values().all(|s| s.soop_review.is_none()));
}

#[test]
fn soop_thousand_reviews_rotate_across_lists_and_leave_on_hit() {
    let db = seed(1000, "soop-cycle-");
    db.exec_batch_for_test("UPDATE room SET platform='soop'")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let start = Instant::now();
    let secs = Duration::from_secs;
    let policy = RetryPolicy {
        base: secs(30),
        cap: secs(120),
        backoff_on: true,
    };
    let review = soop_budget::Review {
        owner: 7,
        period: 509,
    };
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| (r.id.clone(), Schedule::default()))
        .collect();
    let mut stations = soop_budget::Stations::default();
    let mut seen = HashSet::new();
    for tick in 0..=540 {
        let now = start + secs(tick);
        resume_schedule(&mut schedule, 30, now);
        let slots = stations.queue(&rooms, &schedule, now, 30, Some(review.owner));
        let due = tick % 30 == 0;
        let mut launched = 0;
        for r in &rooms {
            let entry = schedule.get_mut(&r.id).unwrap();
            entry.queue = slots.get(r.id.as_str()).copied();
            match plan_follow_room(entry, due, false, false, false, now) {
                BatchRoomPlan::Batch => {
                    let outcome = if tick >= 540 {
                        Outcome::Ok
                    } else {
                        Outcome::SoopReview(review)
                    };
                    apply_at(&r.id, entry, outcome, policy, now, tick as i64);
                    if !seen.contains(&r.id) && tick < 540 {
                        assert_eq!(entry.next_at, start);
                    }
                }
                BatchRoomPlan::QueuedSingle => {
                    launched += 1;
                    if seen.len() < 1000 {
                        assert!(seen.insert(r.id.clone()));
                    }
                    entry.single_started = Some(now);
                    // 下一拍在途单查已不在候选队列，实际完成时仍要记住原来的计划周期。
                    entry.queue = None;
                    apply_at(
                        &r.id,
                        entry,
                        Outcome::Ok,
                        policy,
                        now + secs(1),
                        tick as i64 + 1,
                    );
                    assert_eq!(
                        soop_planned_interval(entry, None, None, now),
                        Some(review.period)
                    );
                }
                BatchRoomPlan::Skip => assert!(!due),
                BatchRoomPlan::ShortRecheck => unreachable!(),
            }
        }
        assert!(launched <= 2);
        if tick == 500 {
            assert_eq!(seen.len(), 1000);
        }
    }
    // 列表重新覆盖所有未在途的缺项，下一拍不再重复单查。
    assert!(stations
        .queue(&rooms, &schedule, start + secs(541), 30, Some(7))
        .is_empty());
    assert!(schedule.values().all(|s| s.soop_review.is_none()));
}

#[test]
fn soop_slow_stations_cannot_fill_more_than_six_slots_or_block_the_list() {
    let db = seed(100, "soop-slow-");
    db.exec_batch_for_test("UPDATE room SET platform='soop'")
        .unwrap();
    let rooms = db.list_monitor_rooms().unwrap();
    let now = Instant::now();
    let mut schedule: HashMap<_, _> = rooms
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                Schedule {
                    next_at: now - Duration::from_secs(60),
                    interval_secs: 30,
                    soop_review: Some(soop_budget::Review {
                        owner: 9,
                        period: 51,
                    }),
                    ..Default::default()
                },
            )
        })
        .collect();
    let mut stations = soop_budget::Stations::default();
    for n in 0..5 {
        let queue = stations.queue(&rooms, &schedule, now, 30, Some(9));
        assert_eq!(
            queue.values().filter(|s| s.admitted).count(),
            if n < 3 { 2 } else { 0 }
        );
        for (id, slot) in queue {
            let entry = schedule.get_mut(id).unwrap();
            entry.queue = Some(slot);
            assert_eq!(
                plan_follow_room(entry, true, false, true, false, now),
                BatchRoomPlan::Skip
            );
            if slot.admitted {
                assert_eq!(
                    plan_follow_room(entry, true, false, false, false, now),
                    BatchRoomPlan::QueuedSingle
                );
                entry.inflight = true;
                entry.single_started = Some(now);
            }
        }
    }
    assert_eq!(
        schedule
            .values()
            .filter(|s| batch_room_ready(s, true, false, now))
            .count(),
        94
    );
}
