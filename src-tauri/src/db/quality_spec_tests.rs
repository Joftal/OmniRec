use super::*;
use std::path::Path;

fn segment(at: i64, qn: u32, quality: &str) -> QualitySegment {
    QualitySegment {
        at,
        qn,
        quality: quality.into(),
        line: "line-1".into(),
    }
}

fn history_json(history: &[QualitySegment]) -> String {
    serde_json::to_string(history).expect("序列化画质历史失败")
}

fn insert_room(db: &Db, id: &str) {
    db.lock()
        .execute(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES (?1, 'bilibili', ?1, ?2, '主播', '306', 0, 0)",
            rusqlite::params![id, format!("https://live.bilibili.com/{id}")],
        )
        .expect("插入房间失败");
}

#[allow(clippy::too_many_arguments)]
fn insert_clip(
    db: &Db,
    id: &str,
    room_id: &str,
    group_id: &str,
    clip_index: i64,
    started_at: i64,
    ended_at: i64,
    quality: &str,
    history: Option<&str>,
    size: (u32, u32),
) {
    db.lock()
        .execute(
            "INSERT INTO record_session (
                id, room_id, started_at, ended_at, status, reason, file_path, file_size,
                duration_ms, quality, group_id, clip_index, quality_history, video_width, video_height
             ) VALUES (?1, ?2, ?3, ?4, 'finished', 'stopped', ?5, 100, 1000, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                id,
                room_id,
                started_at,
                ended_at,
                format!("/tmp/{id}.mp4"),
                quality,
                group_id,
                clip_index,
                history,
                i64::from(size.0),
                i64::from(size.1),
            ],
        )
        .expect("插入片段失败");
}

fn refresh_rooms(db: &Db, rooms: &[&str]) {
    let conn = db.lock();
    for room in rooms {
        refresh_room_last_session(&conn, room).expect("刷新房间最近一场失败");
    }
}

fn assert_specs_mixed(db: &Db, room_id: &str, group_id: &str, expected: bool) {
    let room = db.get_room(room_id).unwrap().expect("房间存在");
    assert_eq!(
        room.last_session_specs_mixed, expected,
        "{room_id} 最近一场规格混合判断"
    );
    if expected {
        assert_eq!(
            (
                room.last_session_video_width,
                room.last_session_video_height
            ),
            (None, None)
        );
    }
    for offset in [0, 1] {
        let (page, _) = db
            .media_list(&MediaFilter {
                room_id: Some(room_id.into()),
                limit: 1,
                offset,
                ..Default::default()
            })
            .expect("读取媒体库分页");
        assert_eq!(page.len(), 1);
        assert_eq!(
            page[0].group_spec_mixed, expected,
            "{room_id} 媒体库 offset={offset} 组规格混合判断"
        );
    }
    let items = db.media_group_items(group_id).expect("读取整组片段");
    assert!(items.len() >= 2);
    assert!(
        items.iter().all(|item| item.group_spec_mixed == expected),
        "{room_id} 整组补齐的组规格混合判断"
    );
}

#[test]
fn clip_quality_segments_uses_half_open_window_and_recording_tail() {
    let history = vec![segment(100, 400, "蓝光"), segment(160, 250, "超清")];

    let first = clip_quality_segments(&history, 100, Some(160));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].qn, 400, "结束点恰好变更不计入本段");

    let second = clip_quality_segments(&history, 160, Some(220));
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].qn, 250, "起点取 <= 的最后一条");

    let spanning = clip_quality_segments(&history, 150, Some(170));
    assert_eq!(
        spanning.iter().map(|seg| seg.qn).collect::<Vec<_>>(),
        vec![400, 250]
    );

    let recording_initial = clip_quality_segments(&history, 150, None);
    assert_eq!(
        recording_initial
            .iter()
            .map(|seg| seg.qn)
            .collect::<Vec<_>>(),
        vec![400, 250],
        "None 结束表示仍在录制，保留后续变更"
    );
    let recording_latest = clip_quality_segments(&history, 200, None);
    assert_eq!(recording_latest.len(), 1);
    assert_eq!(recording_latest[0].qn, 250);

    let clock_skew = vec![segment(170, 400, "蓝光"), segment(200, 250, "超清")];
    let fallback = clip_quality_segments(&clock_skew, 100, Some(160));
    assert_eq!(
        fallback.iter().map(|seg| seg.qn).collect::<Vec<_>>(),
        vec![400, 250],
        "窗口空集时回退全史"
    );
    assert!(clip_quality_segments(&[], 100, Some(160)).is_empty());
}

#[test]
fn partial_history_compares_all_real_qns_in_room_and_paginated_media() {
    let db = Db::open(Path::new(":memory:")).unwrap();
    for (room, qns, mixed) in [
        ("same", [40_000, 0, 10_000], false),
        ("zero-gap", [10_000, 0, 25_000], true),
        ("highest-gap", [10_000, 40_000, 25_000], true),
        ("large-qns", [100_000, 0, 120_000], true),
    ] {
        insert_room(&db, room);
        let history = history_json(&[
            segment(100, qns[0], "原画 · FLV"),
            segment(150, qns[1], "原画 · HLS"),
            segment(200, qns[2], "原画"),
        ]);
        for (index, start, end) in [(0, 100, 250), (1, 250, 300)] {
            insert_clip(
                &db,
                &format!("{room}-{index}"),
                room,
                room,
                index,
                start,
                end,
                "原画",
                Some(&history),
                (1920, 1080),
            );
        }
        refresh_rooms(&db, &[room]);
        assert_specs_mixed(&db, room, room, mixed);
    }
}

#[test]
fn group_spec_mixed_uses_history_qn_consistently_across_db_views() {
    let db = Db::open(Path::new(":memory:")).expect("打开内存库失败");

    // 同 qn 改名、换格式和标签不制造混合。
    insert_room(&db, "rm-rename");
    let rename_history = history_json(&[
        segment(100, 10_000, "原画 · FLV"),
        segment(160, 10_000, "2K 原画（高帧率） · HLS"),
    ]);
    insert_clip(
        &db,
        "rename-0",
        "rm-rename",
        "g-rename",
        0,
        100,
        150,
        "原画 · FLV · H.264",
        Some(&rename_history),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "rename-1",
        "rm-rename",
        "g-rename",
        1,
        150,
        200,
        "2K 原画（高帧率） · HLS · H.265",
        Some(&rename_history),
        (1920, 1080),
    );

    // 复用整场 history，当前片段窗口分别为不同 qn；同名同尺寸仍须判混合。
    insert_room(&db, "rm-qn-diff");
    let qn_diff_history =
        history_json(&[segment(100, 10_000, "原画"), segment(150, 25_000, "原画")]);
    insert_clip(
        &db,
        "qn-0",
        "rm-qn-diff",
        "g-qn",
        0,
        100,
        150,
        "原画 · FLV",
        Some(&qn_diff_history),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "qn-1",
        "rm-qn-diff",
        "g-qn",
        1,
        150,
        200,
        "原画 · HLS",
        Some(&qn_diff_history),
        (1920, 1080),
    );

    // 部分片段有 qn，部分缺失或 qn=0：展示档位相同则不能仅因历史格式不同判混合。
    insert_room(&db, "rm-partial");
    let qn_present = history_json(&[segment(100, 10_000, "原画")]);
    let qn_zero = history_json(&[segment(150, 0, "原画")]);
    insert_clip(
        &db,
        "partial-0",
        "rm-partial",
        "g-partial",
        0,
        100,
        150,
        "原画 · FLV · H.264",
        Some(&qn_present),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "partial-1",
        "rm-partial",
        "g-partial",
        1,
        150,
        200,
        "原画 · HLS · H.265",
        Some(&qn_zero),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "partial-2",
        "rm-partial",
        "g-partial",
        2,
        200,
        250,
        "原画",
        None,
        (1920, 1080),
    );

    // 同 qn 但实测尺寸不同仍算混合。
    insert_room(&db, "rm-dims");
    let same_qn_history = history_json(&[segment(100, 10_000, "原画")]);
    insert_clip(
        &db,
        "dims-0",
        "rm-dims",
        "g-dims",
        0,
        100,
        150,
        "原画",
        Some(&same_qn_history),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "dims-1",
        "rm-dims",
        "g-dims",
        1,
        150,
        200,
        "原画",
        Some(&same_qn_history),
        (1280, 720),
    );

    // 异常 JSON 保守回退到展示档位，不能阻断查询。
    insert_room(&db, "rm-bad-json");
    insert_clip(
        &db,
        "bad-0",
        "rm-bad-json",
        "g-bad",
        0,
        100,
        150,
        "原画 · FLV",
        Some("{not-json"),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "bad-1",
        "rm-bad-json",
        "g-bad",
        1,
        150,
        200,
        "原画 · HLS",
        None,
        (1920, 1080),
    );

    // 同一文件内部跨 qn 只按单条展示，不能说“多段规格不一致”；分辨率照常保留。
    insert_room(&db, "rm-single-file");
    let single_history = history_json(&[
        segment(100, 10_000, "原画"),
        segment(150, 25_000, "2K 原画"),
    ]);
    insert_clip(
        &db,
        "single-0",
        "rm-single-file",
        "single-0",
        0,
        100,
        200,
        "原画 · FLV",
        Some(&single_history),
        (2560, 1440),
    );

    // 40000 是“最高可用”哨兵而非真实档位 qn；与另一段真实 qn 同档时不能误报混合。
    insert_room(&db, "rm-sentinel-qn");
    let sentinel_history = history_json(&[segment(100, 40_000, "原画")]);
    let real_history = history_json(&[segment(150, 10_000, "原画")]);
    insert_clip(
        &db,
        "sentinel-0",
        "rm-sentinel-qn",
        "g-sentinel",
        0,
        100,
        150,
        "原画",
        Some(&sentinel_history),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "sentinel-1",
        "rm-sentinel-qn",
        "g-sentinel",
        1,
        150,
        200,
        "原画",
        Some(&real_history),
        (1920, 1080),
    );

    // 部分缺 qn 且展示档位对不上时保守判混合。
    insert_room(&db, "rm-partial-mismatch");
    insert_clip(
        &db,
        "pm-0",
        "rm-partial-mismatch",
        "g-pm",
        0,
        100,
        150,
        "原画",
        Some(&qn_present),
        (1920, 1080),
    );
    insert_clip(
        &db,
        "pm-1",
        "rm-partial-mismatch",
        "g-pm",
        1,
        150,
        200,
        "超清",
        None,
        (1920, 1080),
    );

    refresh_rooms(
        &db,
        &[
            "rm-rename",
            "rm-qn-diff",
            "rm-partial",
            "rm-dims",
            "rm-bad-json",
            "rm-partial-mismatch",
            "rm-single-file",
            "rm-sentinel-qn",
        ],
    );

    assert_specs_mixed(&db, "rm-rename", "g-rename", false);
    let rename_room = db.get_room("rm-rename").unwrap().unwrap();
    assert_eq!(
        (
            rename_room.last_session_video_width,
            rename_room.last_session_video_height
        ),
        (Some(1920), Some(1080))
    );
    assert_specs_mixed(&db, "rm-qn-diff", "g-qn", true);
    assert_specs_mixed(&db, "rm-partial", "g-partial", false);
    assert_specs_mixed(&db, "rm-dims", "g-dims", true);
    assert_specs_mixed(&db, "rm-bad-json", "g-bad", false);
    assert_specs_mixed(&db, "rm-partial-mismatch", "g-pm", true);
    assert_specs_mixed(&db, "rm-sentinel-qn", "g-sentinel", false);

    let single_room = db.get_room("rm-single-file").unwrap().unwrap();
    assert!(!single_room.last_session_specs_mixed);
    assert_eq!(single_room.last_session_video_width, Some(2560));
    assert_eq!(single_room.last_session_video_height, Some(1440));
    let (single_page, _) = db
        .media_list(&MediaFilter {
            room_id: Some("rm-single-file".into()),
            limit: 1,
            offset: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(single_page.len(), 1);
    assert!(!single_page[0].group_spec_mixed);
    assert_eq!(single_page[0].video_width, Some(2560));
    assert_eq!(single_page[0].video_height, Some(1440));
    let single_group = db.media_group_items("single-0").unwrap();
    assert_eq!(single_group.len(), 1);
    assert!(!single_group[0].group_spec_mixed);
    assert_eq!(single_group[0].video_width, Some(2560));
    assert_eq!(single_group[0].video_height, Some(1440));

    let listed = db
        .list_rooms()
        .expect("监控列表查询不能被异常 JSON 阻断")
        .into_iter()
        .find(|room| room.id == "rm-qn-diff")
        .unwrap();
    assert!(listed.last_session_specs_mixed);
}

#[test]
fn media_group_spec_mixed_aggregates_once_per_page_group() {
    let db = Db::open(Path::new(":memory:")).expect("打开内存库失败");
    let history = history_json(&[segment(100, 10_000, "原画")]);
    for (room, group, count, base_time) in [
        ("rm-scope-a", "g-scope-a", 3i64, 100i64),
        ("rm-scope-b", "g-scope-b", 2, 300),
        ("rm-scope-c", "g-scope-c", 2, 400),
    ] {
        insert_room(&db, room);
        for index in 0..count {
            let id = format!("{group}-{index}");
            insert_clip(
                &db,
                &id,
                room,
                group,
                index,
                base_time + index * 10,
                base_time + index * 10 + 10,
                "原画",
                Some(&history),
                (1920, 1080),
            );
        }
    }

    // 筛选 + 分页只覆盖本页涉及的组；同组 3 段即便分页只取 2 条，也只聚合 3 次（不是 6 次或全库 7 次）。
    reset_quality_spec_agg_steps();
    let (page, _) = db
        .media_list(&MediaFilter {
            room_id: Some("rm-scope-a".into()),
            limit: 2,
            offset: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(quality_spec_agg_steps(), 3);

    reset_quality_spec_agg_steps();
    let (page, _) = db
        .media_list(&MediaFilter {
            room_id: Some("rm-scope-a".into()),
            limit: 1,
            offset: 1,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(quality_spec_agg_steps(), 3, "offset 换页仍按整组汇总");

    // 跨组一页只聚合本页涉及的 g-scope-c 与 g-scope-b，共 2+2 段，不碰 g-scope-a。
    reset_quality_spec_agg_steps();
    let (page, _) = db
        .media_list(&MediaFilter {
            limit: 2,
            offset: 1,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.len(), 2);
    assert!(
        page.iter().any(|item| item.group_id == "g-scope-b")
            && page.iter().any(|item| item.group_id == "g-scope-c")
    );
    assert_eq!(quality_spec_agg_steps(), 4);

    // 整组补齐只聚合该组一次。
    reset_quality_spec_agg_steps();
    let group = db.media_group_items("g-scope-a").unwrap();
    assert_eq!(group.len(), 3);
    assert_eq!(quality_spec_agg_steps(), 3);

    reset_quality_spec_agg_steps();
    let group = db.media_group_items("g-scope-b").unwrap();
    assert_eq!(group.len(), 2);
    assert_eq!(quality_spec_agg_steps(), 2);
}
