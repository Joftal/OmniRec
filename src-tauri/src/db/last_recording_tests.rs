use super::*;
use std::path::Path;

fn memory_db() -> Db {
    Db::open(Path::new(":memory:")).expect("打开内存库失败")
}

fn seed_room(db: &Db, id: &str) {
    db.exec_batch_for_test(&format!(
        "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
         VALUES ('{id}', 'bilibili', '{id}', 'https://live.bilibili.com/{id}', '主播', '房间', 0, 0);"
    ))
    .expect("播种房间失败");
}

fn room(db: &Db, id: &str) -> RoomRecord {
    db.get_room(id).expect("读取房间失败").expect("房间存在")
}

fn session(
    id: &str,
    room_id: &str,
    started_at: i64,
    file_path: Option<&str>,
    file_size: i64,
    duration_ms: i64,
    quality: Option<&str>,
) -> RecordSession {
    RecordSession {
        id: id.into(),
        room_id: room_id.into(),
        started_at,
        ended_at: Some(started_at + 10),
        status: "finished".into(),
        media_kind: MediaKind::Recording,
        reason: Some("stopped".into()),
        file_path: file_path.map(str::to_string),
        file_size,
        duration_ms,
        quality: quality.map(str::to_string),
        video_width: None,
        video_height: None,
        output_mixed_dimensions: None,
        quality_history: Vec::new(),
        line: None,
        error: None,
        danmaku_path: None,
        danmaku_count: 0,
        source_path: None,
        post_mode: "source".into(),
        post_state: "done".into(),
        source_deleted: false,
        post_error: None,
        burn_path: None,
        burn_state: "none".into(),
        burn_error: None,
        group_id: None,
        clip_index: 0,
    }
}

#[test]
fn room_summary_aggregates_split_group_and_ignores_merge() {
    let db = memory_db();
    seed_room(&db, "rm-split");
    seed_room(&db, "rm-merge");
    seed_room(&db, "rm-empty");
    db.exec_batch_for_test(
        "INSERT INTO record_session
            (id, room_id, started_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index)
         VALUES
            ('c0', 'rm-split', 1000, 'finished', 'stopped', '/tmp/c0.mp4', 1000, 60000, '720p', NULL, 0),
            ('c1', 'rm-split', 1060, 'finished', 'stopped', '/tmp/c1.mp4', 2000, 60000, '', 'c0', 1),
            ('c2', 'rm-split', 1120, 'finished', 'stopped', NULL, 3000, 60000, '1080p', 'c0', 2),
            ('c3', 'rm-split', 1175, 'finished', 'stopped', NULL, -10, -1000, '2K', 'c0', 3),
            ('merged', 'rm-split', 5000, 'finished', 'merge', '/tmp/merged.mp4', 999999, 999999, '8K', NULL, 0),
            ('merged-only', 'rm-merge', 6000, 'finished', 'merge', '/tmp/only.mp4', 999, 999, '8K', NULL, 0);",
    )
    .expect("播种会话失败");
    {
        let conn = db.lock();
        refresh_room_last_session(&conn, "rm-split").unwrap();
        refresh_room_last_session(&conn, "rm-merge").unwrap();
        refresh_room_last_session(&conn, "rm-empty").unwrap();
    }

    let split = room(&db, "rm-split");
    assert_eq!(split.last_session_id.as_deref(), Some("c1"));
    assert_eq!(split.last_session_started_at, Some(1000));
    assert_eq!(split.last_session_duration_ms, 180_000);
    assert_eq!(split.last_session_file_size, 6_000);
    assert_eq!(split.last_session_quality.as_deref(), Some("2K"));
    assert_eq!(split.last_session_status.as_deref(), Some("finished"));
    assert_eq!(split.last_session_reason.as_deref(), Some("stopped"));

    // 合并产物改开始时间/时长后只能刷新，不能顶替原录制组摘要。
    let mut merged = session(
        "merged",
        "rm-split",
        8000,
        Some("/tmp/merged.mp4"),
        888888,
        777777,
        Some("8K"),
    );
    merged.reason = Some("merge".into());
    db.update_merged_duration(&merged).unwrap();
    let after_merge = room(&db, "rm-split");
    assert_eq!(after_merge.last_session_id.as_deref(), Some("c1"));
    assert_eq!(after_merge.last_session_started_at, Some(1000));
    assert_eq!(after_merge.last_session_duration_ms, 180_000);
    assert_eq!(after_merge.last_session_quality.as_deref(), Some("2K"));

    for id in ["rm-merge", "rm-empty"] {
        let empty = room(&db, id);
        assert_eq!(empty.last_session_id, None);
        assert_eq!(empty.last_session_started_at, None);
        assert_eq!(empty.last_session_duration_ms, 0);
        assert_eq!(empty.last_session_status, None);
        assert_eq!(empty.last_session_reason, None);
        assert_eq!(empty.last_session_file_size, 0);
        assert_eq!(empty.last_session_quality, None);
    }
}

#[test]
fn room_summary_preserves_activity_and_failure_status() {
    let db = memory_db();
    seed_room(&db, "rm-state");
    db.exec_batch_for_test(
        "INSERT INTO record_session
            (id, room_id, started_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index)
         VALUES
            ('f0', 'rm-state', 1000, 'failed', 'disk_full', '/tmp/f0.mp4', 10, 100, '720p', NULL, 0),
            ('f1', 'rm-state', 1060, 'finished', 'stopped', '/tmp/f1.mp4', 20, 200, '1080p', 'f0', 1);",
    )
    .unwrap();
    {
        let conn = db.lock();
        refresh_room_last_session(&conn, "rm-state").unwrap();
    }
    let failed = room(&db, "rm-state");
    assert_eq!(failed.last_session_status.as_deref(), Some("failed"));
    assert_eq!(failed.last_session_reason.as_deref(), Some("disk_full"));
    assert_eq!(failed.last_session_id.as_deref(), Some("f1"));
    assert_eq!(failed.last_session_started_at, Some(1000));
    assert_eq!(failed.last_session_duration_ms, 300);
    assert_eq!(failed.last_session_file_size, 30);
    assert_eq!(failed.last_session_quality.as_deref(), Some("1080p"));

    db.exec_batch_for_test(
        "INSERT INTO record_session
            (id, room_id, started_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index)
         VALUES ('a2', 'rm-state', 1120, 'recording', NULL, '/tmp/a2.mp4', 0, 0, NULL, 'f0', 2);",
    )
    .unwrap();
    {
        let conn = db.lock();
        refresh_room_last_session(&conn, "rm-state").unwrap();
    }
    let active = room(&db, "rm-state");
    assert_eq!(active.last_session_status.as_deref(), Some("recording"));
    assert_eq!(active.last_session_reason, None);
    assert_eq!(active.last_session_id.as_deref(), Some("a2"));
    assert_eq!(active.last_session_quality.as_deref(), Some("1080p"));
}

#[test]
fn room_summary_isolates_old_group_late_clip_and_same_second_order() {
    let db = memory_db();
    seed_room(&db, "rm-group");
    db.exec_batch_for_test(
        "INSERT INTO record_session
            (id, room_id, started_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index)
         VALUES
            ('o0', 'rm-group', 1000, 'finished', 'stopped', '/tmp/o0.mp4', 100, 1000, 'old', NULL, 0),
            ('n0', 'rm-group', 1000, 'finished', 'stopped', '/tmp/n0.mp4', 200, 2000, 'new', NULL, 0),
            ('o1', 'rm-group', 2000, 'finished', 'stopped', '/tmp/o1.mp4', 300, 3000, 'old2', 'o0', 1);",
    )
    .unwrap();
    {
        let conn = db.lock();
        refresh_room_last_session(&conn, "rm-group").unwrap();
    }
    let newer = room(&db, "rm-group");
    assert_eq!(newer.last_session_id.as_deref(), Some("n0"));
    assert_eq!(newer.last_session_started_at, Some(1000));
    assert_eq!(newer.last_session_duration_ms, 2000);
    assert_eq!(newer.last_session_file_size, 200);
    assert_eq!(newer.last_session_quality.as_deref(), Some("new"));

    db.delete_session("n0").unwrap();
    let old = room(&db, "rm-group");
    assert_eq!(old.last_session_id.as_deref(), Some("o1"));
    assert_eq!(old.last_session_started_at, Some(1000));
    assert_eq!(old.last_session_duration_ms, 4000);
    assert_eq!(old.last_session_file_size, 400);
    assert_eq!(old.last_session_quality.as_deref(), Some("old2"));
}

#[test]
fn session_write_paths_refresh_group_summary() {
    let db = memory_db();
    seed_room(&db, "rm-write");

    db.create_session(&session(
        "s0",
        "rm-write",
        1000,
        Some("/tmp/s0.mp4"),
        100,
        1000,
        Some("720p"),
    ))
    .unwrap();
    let first = room(&db, "rm-write");
    assert_eq!(first.last_session_id.as_deref(), Some("s0"));
    assert_eq!(first.last_session_duration_ms, 1000);

    db.create_clip(
        &session(
            "s1",
            "rm-write",
            1060,
            Some("/tmp/s1.mp4"),
            200,
            2000,
            Some("1080p"),
        ),
        "s0",
        1,
        Some("duration"),
    )
    .unwrap();
    let split = room(&db, "rm-write");
    assert_eq!(split.last_session_id.as_deref(), Some("s1"));
    assert_eq!(split.last_session_started_at, Some(1000));
    assert_eq!(split.last_session_duration_ms, 3000);
    assert_eq!(split.last_session_file_size, 300);
    assert_eq!(split.last_session_quality.as_deref(), Some("1080p"));

    // 早片的时长和大小可能晚于尾片修正。
    db.update_session_duration("s0", 1500).unwrap();
    assert_eq!(room(&db, "rm-write").last_session_duration_ms, 3500);
    db.update_session_duration("s0", 1000).unwrap();
    db.update_session_duration("s1", 2500).unwrap();
    db.update_session_post_file(
        "s1",
        "/tmp/s1.mp4",
        250,
        None,
        "source",
        "done",
        false,
        None,
    )
    .unwrap();
    let updated = room(&db, "rm-write");
    assert_eq!(updated.last_session_duration_ms, 3500);
    assert_eq!(updated.last_session_file_size, 350);

    db.create_session(&session(
        "s2",
        "rm-write",
        1200,
        Some("/tmp/s2.mp4"),
        400,
        4000,
        Some("4K"),
    ))
    .unwrap();
    let separate = room(&db, "rm-write");
    assert_eq!(separate.last_session_id.as_deref(), Some("s2"));
    assert_eq!(separate.last_session_started_at, Some(1200));

    // 后写入的独立会话归入旧组后，摘要回到该组最早开始并累计组内全部片段。
    db.set_session_group("s2", "s0", 2, Some("quality_upgrade"))
        .unwrap();
    let grouped = room(&db, "rm-write");
    assert_eq!(grouped.last_session_id.as_deref(), Some("s2"));
    assert_eq!(grouped.last_session_started_at, Some(1000));
    assert_eq!(grouped.last_session_duration_ms, 7500);
    assert_eq!(grouped.last_session_file_size, 750);
    assert_eq!(grouped.last_session_quality.as_deref(), Some("4K"));

    db.update_session_quality("s2", "2K", "line-a", &[])
        .unwrap();
    assert_eq!(
        room(&db, "rm-write").last_session_quality.as_deref(),
        Some("2K")
    );

    db.delete_session("s2").unwrap();
    let after_delete = room(&db, "rm-write");
    assert_eq!(after_delete.last_session_id.as_deref(), Some("s1"));
    assert_eq!(after_delete.last_session_started_at, Some(1000));
    assert_eq!(after_delete.last_session_duration_ms, 3500);
    assert_eq!(after_delete.last_session_file_size, 350);
    assert_eq!(after_delete.last_session_quality.as_deref(), Some("1080p"));
}

#[test]
fn legacy_room_summary_backfills_once_and_skips_recompute() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-summary.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "INSERT INTO room (
                id, platform, room_key, canonical_url, created_at, updated_at,
                last_session_id, last_session_started_at, last_session_duration_ms,
                last_session_status, last_session_reason, last_session_file_size,
                last_session_quality
             ) VALUES (
                'rm-legacy', 'bilibili', '1', 'https://live.bilibili.com/1', 0, 0,
                'stale', 9999, 42, 'failed', 'stale', 999, '8K'
             );
             INSERT INTO record_session
                (id, room_id, started_at, status, reason, file_path, file_size, duration_ms, quality, group_id, clip_index)
             VALUES
                ('c0', 'rm-legacy', 1000, 'finished', 'stopped', '/tmp/c0.mp4', 100, 60000, '720p', NULL, 0),
                ('c1', 'rm-legacy', 1060, 'finished', 'stopped', '/tmp/c1.mp4', 200, 120000, '1080p', 'c0', 1),
                ('merged', 'rm-legacy', 2000, 'finished', 'merge', '/tmp/merged.mp4', 999999, 999999, '8K', NULL, 0);",
        )
        .unwrap();
    }

    {
        let db = Db::open(&path).expect("旧库首次升级失败");
        let room = room(&db, "rm-legacy");
        assert_eq!(room.last_session_id.as_deref(), Some("c1"));
        assert_eq!(room.last_session_started_at, Some(1000));
        assert_eq!(room.last_session_duration_ms, 180_000);
        assert_eq!(room.last_session_file_size, 300);
        assert_eq!(room.last_session_status.as_deref(), Some("finished"));
        assert_eq!(room.last_session_reason.as_deref(), Some("stopped"));
        assert_eq!(room.last_session_quality.as_deref(), Some("1080p"));
    }

    // 模拟只改 session 而未经 Db 刷新：重启后不应再全表重算覆盖已有摘要。
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE record_session SET duration_ms = 999999 WHERE id = 'c1'",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).expect("第二次打开旧库失败");
    let room = room(&db, "rm-legacy");
    assert_eq!(room.last_session_duration_ms, 180_000);
    assert_eq!(room.last_session_id.as_deref(), Some("c1"));
}
