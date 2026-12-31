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
