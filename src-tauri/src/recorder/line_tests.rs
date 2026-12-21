//! 四平台录制画质与线路选择、短期失败记忆单测（docs/275 §3、§4）。
//!
//! 使用生产选线入口和失败记录快照，覆盖同档换线、单线复用与恢复优先级。

use std::path::Path;

use super::tests::{dummy_child, stop_test_active, test_active, test_recorder};
use super::*;
use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};

fn candidate(
    name: &str,
    qn: u32,
    codec: Codec,
    format: StreamFormat,
    bitrate: u32,
) -> StreamCandidate {
    StreamCandidate {
        id: format!("{name}-{qn}-{codec:?}-{format:?}"),
        name: name.to_string(),
        weight: 1.0,
        format,
        codec: Some(codec),
        width: None,
        height: None,
        fps: None,
        bitrate_kbps: Some(bitrate),
        url: Some(format!("http://127.0.0.1:9/{name}")),
        headers: Default::default(),
        attrs: [("qn".to_string(), qn.to_string())].into_iter().collect(),
    }
}

fn group(name: &str, priority: u32, candidates: Vec<StreamCandidate>) -> StreamGroup {
    StreamGroup {
        name: name.to_string(),
        priority,
        candidates,
    }
}

fn quality(qn: u32, label: &str) -> omnirec_ipc::QualityInfo {
    omnirec_ipc::QualityInfo {
        qn,
        label: label.to_string(),
        hint: None,
        available: true,
        codec: Some("h264".into()),
        ..Default::default()
    }
}

fn qualities() -> Vec<omnirec_ipc::QualityInfo> {
    vec![
        quality(10_000, "原画"),
        quality(400, "蓝光"),
        quality(250, "超清"),
        quality(150, "高清"),
        quality(80, "标清"),
    ]
}

fn prefs(qn: u32) -> StreamPrefs {
    StreamPrefs {
        qn,
        codec: Some(Codec::H264),
        format: Some(StreamFormat::Flv),
    }
}

fn line_id(platform: &str, name: &str) -> String {
    if matches!(platform, "douyu" | "huya") {
        format!("cdn:{name}")
    } else {
        name.to_string()
    }
}

fn selection_from(retry: &huya_retry::SessionRetry, profile_qn: u32, now_ms: i64) -> LineSelection {
    LineSelection {
        lines: retry.lines().clone(),
        profile: StreamProfile {
            qn: profile_qn,
            codec: Some(Codec::H264),
            format: StreamFormat::Flv,
        },
        now_ms,
    }
}

fn auto_active(platform: &str, line: &str, source: &Path) -> Active {
    let mut active = test_active("r1", "s1", source, dummy_child(), "标题");
    active.platform = platform.to_string();
    active.process_cdn = Some(line.to_owned());
    active.line = None;
    active.recording.line = line.to_string();
    active.retry = huya_retry::SessionRetry::new(7);
    active.qn = 250;
    active.target_qn = 250;
    active.codec = Some(Codec::H264);
    active.format = StreamFormat::Flv;
    active
}

#[tokio::test]
async fn snapshot_keeps_new_selection_memory_for_four_platforms() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let mut active = auto_active(platform, "线路A", &source);
        let id = line_id(platform, "线路A");
        active.retry.note_selection_exit(
            &id,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        let select = LineSelection::snapshot(&active, 1_001);
        assert_eq!(
            select.profile,
            StreamProfile {
                qn: 250,
                codec: Some(Codec::H264),
                format: StreamFormat::Flv,
            },
            "{platform}"
        );
        assert!(
            select.lines.selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &id,
                1_001
            ),
            "{platform} 快照应保留新选择失败记录"
        );
        assert_eq!(
            select.lines.selection_quality_streak(7, 250, 1_001),
            1,
            "{platform}"
        );
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn production_note_line_exit_records_auto_selection_failure_on_all_four() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder(platform);
        let active = auto_active(platform, "线路A", &source);
        let id = line_id(platform, "线路A");
        rec.inner.lock().unwrap().insert("r1".into(), active);

        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(
                active.retry.lines().selection_combo_demoted(
                    7,
                    250,
                    Some(Codec::H264),
                    StreamFormat::Flv,
                    &id,
                    now
                ),
                "{platform} 自动普通失败应写入新失败记忆"
            );
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                1,
                "{platform}"
            );
        }
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn production_manual_line_gets_one_retry_then_yields_and_stable_resets() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder(platform);
        let mut active = auto_active(platform, "线路A", &source);
        active.line = Some("线路A".into());
        let id = line_id(platform, "线路A");
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // 手选线路首次普通失败仍保留偏好，组合暂不让位。
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(
                !active.retry.lines().selection_combo_demoted(
                    7,
                    250,
                    Some(Codec::H264),
                    StreamFormat::Flv,
                    &id,
                    now
                ),
                "{platform} 手选首次不暂让"
            );
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                1
            );
        }
        // 下一次普通续录进程退出：进程序号变化后才允许再记一次。
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut("r1").unwrap().process_seq += 1;
        }
        // 连续第二次未录稳后，同一组合暂让，供下一次优先选同档其他线路。
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(
                active.retry.lines().selection_combo_demoted(
                    7,
                    250,
                    Some(Codec::H264),
                    StreamFormat::Flv,
                    &id,
                    now
                ),
                "{platform} 手选连续两次应暂让组合"
            );
            assert!(
                active.retry.lines().selection_quality_streak(7, 250, now) >= 2,
                "{platform}"
            );
        }
        // 稳定写入清除新失败记忆。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            assert!(!active.retry.note_new_growth_with_progress(0, 60_000));
            assert!(!active.retry.note_new_growth_with_progress(30_000, 60_000));
            assert!(active.retry.note_new_growth_with_progress(60_000, 60_000));
            let now = rec.mono_now_ms();
            assert!(!active.retry.lines().selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &id,
                now
            ));
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                0
            );
        }
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }
}

#[test]
fn no_downgrade_for_stable_or_single_line_and_uses_same_quality_remaining_choices() {
    let qs = qualities();
    let platform = "bilibili";
    let groups = vec![
        group(
            "A",
            0,
            vec![candidate("a", 250, Codec::H264, StreamFormat::Flv, 2_000)],
        ),
        group(
            "B",
            1,
            vec![candidate("b", 250, Codec::H264, StreamFormat::Flv, 2_000)],
        ),
        group(
            "C",
            2,
            vec![candidate("c", 250, Codec::H264, StreamFormat::Flv, 2_000)],
        ),
        group(
            "D",
            3,
            vec![candidate(
                "d-low",
                150,
                Codec::H264,
                StreamFormat::Flv,
                1_000,
            )],
        ),
    ];
    let mut retry = huya_retry::SessionRetry::new(7);
    let pick = |sel: &LineSelection| {
        super::selection::choose(platform, &groups, &qs, None, prefs(250), Some((sel, 7)))
            .unwrap()
            .0
            .name
            .clone()
    };
    // 自动 A 异常立即换同档 B。
    retry.note_selection_exit("A", 250, Some(Codec::H264), StreamFormat::Flv, false, 1_000);
    let sel = selection_from(&retry, 250, 1_001);
    assert_eq!(pick(&sel), "b");
    // A、B 各一次后仍先试未失败的 C，不降 D。
    retry.note_selection_exit("B", 250, Some(Codec::H264), StreamFormat::Flv, false, 2_000);
    let sel = selection_from(&retry, 250, 2_001);
    assert_eq!(pick(&sel), "c");
    // C 也失败后才降 D。
    retry.note_selection_exit("C", 250, Some(Codec::H264), StreamFormat::Flv, false, 3_000);
    let sel = selection_from(&retry, 250, 3_001);
    assert_eq!(pick(&sel), "d-low");

    // 只有一条线且没有低档可换时，连续失败也复用该组合，不出现无候选。
    let one = vec![groups[0].clone()];
    let mut single = huya_retry::SessionRetry::new(7);
    single.note_selection_exit("A", 250, Some(Codec::H264), StreamFormat::Flv, false, 1_000);
    let sel = selection_from(&single, 250, 1_001);
    assert_eq!(
        super::selection::choose(platform, &one, &qs, None, prefs(250), Some((&sel, 7)))
            .unwrap()
            .0
            .name,
        "a"
    );
    single.note_selection_exit("A", 250, Some(Codec::H264), StreamFormat::Flv, false, 2_000);
    let sel = selection_from(&single, 250, 2_001);
    assert!(
        super::selection::should_try_lower(250, Some((&sel, 7)))
            && super::selection::lower_targets(platform, &[quality(250, "超清")], 250).is_empty(),
        "两次不稳允许补取，但只有当前档的清单不能发起额外请求"
    );
    assert_eq!(
        super::selection::choose(platform, &one, &qs, None, prefs(250), Some((&sel, 7)))
            .unwrap()
            .0
            .name,
        "a",
        "唯一组合仍可复用，不空转"
    );

    // 单线有低档时：第一次仍原档，连续两次才尝试低档。
    let pair = vec![
        group(
            "A",
            0,
            vec![
                candidate("a-origin", 10_000, Codec::H264, StreamFormat::Flv, 5_000),
                candidate("a-blue", 400, Codec::H264, StreamFormat::Flv, 3_000),
            ],
        ),
        group(
            "低档",
            1,
            vec![candidate("low", 150, Codec::H264, StreamFormat::Flv, 1_000)],
        ),
    ];
    let mut line = huya_retry::SessionRetry::new(7);
    line.note_selection_exit(
        "A",
        10_000,
        Some(Codec::H264),
        StreamFormat::Flv,
        false,
        1_000,
    );
    let sel = selection_from(&line, 10_000, 1_001);
    assert_eq!(
        super::selection::choose(platform, &pair, &qs, None, prefs(10_000), Some((&sel, 7)))
            .unwrap()
            .0
            .name,
        "a-origin"
    );
    line.note_selection_exit(
        "A",
        10_000,
        Some(Codec::H264),
        StreamFormat::Flv,
        false,
        3_000,
    );
    let sel = selection_from(&line, 10_000, 3_001);
    assert_eq!(
        super::selection::choose(platform, &pair, &qs, None, prefs(10_000), Some((&sel, 7)))
            .unwrap()
            .0
            .name,
        "a-blue"
    );
    assert!(super::selection::should_try_lower(10_000, Some((&sel, 7))));

    // 稳定连接结束不算未录稳：不降档，仅自动模式可临时换同档其他线。
    let mut stable = huya_retry::SessionRetry::new(7);
    assert!(!stable.note_new_growth_with_progress(0, 60_000));
    assert!(!stable.note_new_growth_with_progress(30_000, 60_000));
    assert!(stable.note_new_growth_with_progress(60_000, 60_000));
    stable.note_selection_exit(
        "A",
        250,
        Some(Codec::H264),
        StreamFormat::Flv,
        false,
        70_000,
    );
    let sel = selection_from(&stable, 250, 70_001);
    assert_eq!(pick(&sel), "b");
    assert!(!super::selection::should_try_lower(250, Some((&sel, 7))));
    assert_eq!(
        super::selection::choose(
            platform,
            &[groups[0].clone(), groups[3].clone()],
            &qs,
            None,
            prefs(250),
            Some((&sel, 7))
        )
        .unwrap()
        .0
        .name,
        "a",
        "稳定结束的单线不因一次临时让位降档"
    );
}

#[test]
fn same_quality_remaining_format_choice_and_failed_combo_scope() {
    let qs = qualities();
    let platform = "douyin";
    // 同档 FLV/HLS 同节点：手选 FLV 连续未录稳后允许改用同档 HLS 保住目标画质。
    let groups = vec![
        group(
            "c13 FLV",
            0,
            vec![candidate("flv", 250, Codec::H264, StreamFormat::Flv, 2_000)],
        ),
        group(
            "c13 HLS",
            1,
            vec![candidate("hls", 250, Codec::H264, StreamFormat::Hls, 2_000)],
        ),
    ];
    let mut retry = huya_retry::SessionRetry::new(7);
    retry.note_selection_exit(
        "c13 FLV",
        250,
        Some(Codec::H264),
        StreamFormat::Flv,
        true,
        1_000,
    );
    retry.note_selection_exit(
        "c13 FLV",
        250,
        Some(Codec::H264),
        StreamFormat::Flv,
        true,
        2_000,
    );
    let sel = selection_from(&retry, 250, 2_001);
    assert_eq!(
        super::selection::choose(
            platform,
            &groups,
            &qs,
            Some("c13 FLV"),
            prefs(250),
            Some((&sel, 7))
        )
        .unwrap()
        .0
        .name,
        "hls",
        "同档剩余组合必须可用，不因封装不同直接降档或死锁"
    );

    // 失败只作用在具体编码/格式组合：同组 H264 失败仍可选 H265 同档候选。
    let bili = "bilibili";
    let same_group = vec![group(
        "线路A",
        0,
        vec![
            candidate("a-h264", 250, Codec::H264, StreamFormat::Flv, 2_000),
            candidate("a-h265", 250, Codec::H265, StreamFormat::Flv, 2_000),
        ],
    )];
    let mut retry = huya_retry::SessionRetry::new(7);
    retry.note_selection_exit(
        "线路A",
        250,
        Some(Codec::H264),
        StreamFormat::Flv,
        false,
        1_000,
    );
    let mut sel = selection_from(&retry, 250, 1_001);
    sel.profile.codec = Some(Codec::H264);
    let picked = super::selection::choose(
        bili,
        &same_group,
        &qs,
        Some("线路A"),
        prefs(250),
        Some((&sel, 7)),
    )
    .unwrap();
    assert_eq!(picked.0.name, "a-h265");
}

#[test]
fn douyu_uses_cdn_id_even_if_display_names_change_or_coincide() {
    let qs = qualities();
    let groups: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|id| {
            let mut stream = candidate(
                id,
                400,
                Codec::H264,
                StreamFormat::Flv,
                if id == "one" { 5000 } else { 2000 },
            );
            stream.attrs.insert("cdn".into(), id.to_owned());
            group("同名线路", if id == "one" { 0 } else { 1 }, vec![stream])
        })
        .collect();
    let choose = |preferred: Option<&str>, sel: Option<(&LineSelection, u64)>| {
        super::selection::choose("douyu", &groups, &qs, preferred, prefs(400), sel)
            .unwrap()
            .0
            .name
            .clone()
    };
    assert_eq!(choose(Some("cdn:two"), None), "two");
    assert_eq!(choose(Some("cdn:one"), None), "one");
    // 重名旧显示名无法唯一对应时按自动选择。
    assert_eq!(choose(Some("同名线路"), None), "one");
    // 精确 cdn:one 的失败记忆只让位给同档 cdn:two，不是按显示名误伤两条线。
    let mut retry = huya_retry::SessionRetry::new(7);
    retry.note_selection_exit(
        "cdn:one",
        400,
        Some(Codec::H264),
        StreamFormat::Flv,
        false,
        1_000,
    );
    let sel = selection_from(&retry, 400, 1_001);
    assert_eq!(choose(None, Some((&sel, 7))), "two");
    assert_eq!(choose(Some("cdn:one"), Some((&sel, 7))), "two");
}

#[tokio::test]
async fn explicit_rejection_is_counted_but_never_marks_line_bad() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for (platform, stderr) in [
        ("bilibili", "HTTP error 403 Forbidden"),
        ("douyu", "Server returned 401 Unauthorized"),
        ("huya", "HTTP error 429 Too Many Requests"),
        ("douyin", "Server returned 412 Precondition Failed"),
    ] {
        let rec = test_recorder(platform);
        let active = auto_active(platform, "线路A", &source);
        let id = line_id(platform, "线路A");
        active
            .stderr_tail
            .lock()
            .unwrap()
            .push_back(stderr.to_string());
        rec.inner.lock().unwrap().insert("r1".into(), active);

        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(
                !active.retry.lines().selection_combo_demoted(
                    7,
                    250,
                    Some(Codec::H264),
                    StreamFormat::Flv,
                    &id,
                    now
                ),
                "{platform} 明确拒绝不能计入新选择失败记忆"
            );
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                0
            );
        }
        // 拒绝证据只影响当次；之后真实的线路异常仍按规则记忆。
        {
            let inner = rec.inner.lock().unwrap();
            inner.get("r1").unwrap().stderr_tail.lock().unwrap().clear();
        }
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(active.retry.lines().selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &id,
                now
            ));
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }
}

#[tokio::test]
async fn source_rejection_cooldown_is_not_bypassed_by_line_selection() {
    let broker = crate::broker::StreamBroker::new();
    broker.note_recording_rejection("r1", 429, 45);
    for platform in ["huya", "bilibili", "douyu", "douyin"] {
        let reference = crate::platform::RoomRef {
            platform: platform.into(),
            room_key: "1".into(),
            canonical_url: String::new(),
            input: String::new(),
        };
        let outcome = acquire_media_once(
            &broker,
            "r1",
            &reference,
            None,
            StreamPrefs {
                qn: 0,
                codec: None,
                format: None,
            },
            false,
            None,
            None,
        )
        .await;
        match outcome {
            AcquireOutcome::Failed(err) => assert_eq!(err.code(), "platform_throttled"),
            _ => panic!("明确拒绝冷却中不能继续取流"),
        }
    }
}

#[tokio::test]
async fn confirmed_media_and_saved_preferences_stay_distinct_on_all_platforms() {
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder("275-settings");
        rec.db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at) VALUES ('r1','{platform}','1','test','test',1,1)"
        )).unwrap();
        let mut a = auto_active(platform, "A", Path::new("test.mp4"));
        a.process_media = true;
        a.quality_ranks = qualities();
        a.recording.quality = "超清".into();
        a.target_qn = 10_000;
        a.recording.target_qn = 10_000;
        a.recording.target_quality = "原画".into();
        let when = Instant::now();
        restoration::on_media(&mut a, when);
        assert_eq!(a.recording.quality_state.as_deref(), Some("lower"));
        let delay = a.restore.pending_check_at().unwrap().duration_since(when);
        assert!((600..=900).contains(&delay.as_secs()));
        rec.db.set_quality("r1", Some(150), None).unwrap();
        rec.db.set_record_line("r1", Some("B")).unwrap();
        rec.db.set_quality("r1", None, Some(400)).unwrap();
        let updated = rec.db.get_room("r1").unwrap().unwrap();
        assert_eq!((updated.record_qn, updated.view_qn), (150, 400));
        assert_eq!(updated.record_line.as_deref(), Some("B"));
        let next = rec.effective_start_settings(&updated).2;
        a.pending_settings = Some((next, updated.record_line, qualities()));
        assert_eq!(a.recording.target_qn, 10000);
        assert_eq!(a.recording.quality_state.as_deref(), Some("lower"));
        assert!(commit_pending_respawn(&mut a).is_none());
        assert_eq!(a.recording.target_qn, 150);
        assert_eq!(a.recording.saved_line.as_deref(), Some("B"));
        assert_eq!(a.recording.quality_state.as_deref(), Some("higher"));
        assert!(a.restore.pending_check_at().is_none());
        assert!(a.quality_history.is_empty());
        a.target_qn = 40000;
        a.qn = 10000;
        restoration::on_media(&mut a, when);
        assert!(a.restore.pending_check_at().is_none());
        a.qn = 250;
        restoration::on_media(&mut a, when);
        assert_eq!(a.recording.quality_state.as_deref(), Some("lower"));
        assert!(a.restore.pending_check_at().is_some());
        a.child.take().unwrap().kill().await.unwrap();
    }
}

#[tokio::test]
async fn failed_combination_does_not_rerank_other_streams_on_the_same_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut mismatches = Vec::new();
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder(platform);
        let active = auto_active(platform, "A", &dir.path().join("dummy.flv"));
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.note_line_exit("r1");
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
        let selection = LineSelection::snapshot(&active, rec.mono_now_ms());
        for (qn, codec, format, expected) in [
            (250, Codec::H264, StreamFormat::Flv, "B"),
            (150, Codec::H264, StreamFormat::Flv, "A"),
            (250, Codec::H265, StreamFormat::Flv, "A"),
            (250, Codec::H264, StreamFormat::Hls, "A"),
        ] {
            let groups: Vec<_> = ["A", "B"]
                .into_iter()
                .enumerate()
                .map(|(i, name)| {
                    let mut c = candidate(name, qn, codec, format, 2000);
                    if matches!(platform, "douyu" | "huya") {
                        c.attrs.insert("cdn".into(), name.into());
                    }
                    group(name, i as u32, vec![c])
                })
                .collect();
            let choose = |context| {
                super::selection::choose(platform, &groups, &qualities(), None, prefs(250), context)
                    .unwrap()
                    .1
                    .name
                    .clone()
            };
            assert_eq!(choose(None), "A");
            assert_eq!(
                choose(Some((&selection, 8))),
                "A",
                "出口改变应恢复正常优先级"
            );
            let chosen = choose(Some((&selection, 7)));
            if chosen != expected {
                mismatches.push(format!(
                    "{platform} {qn} {codec:?} {format:?} {chosen} != {expected}"
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

#[tokio::test]
async fn unconfirmed_reconnect_uses_attempted_line_preference_without_changing_saved_line() {
    let dir = tempfile::tempdir().unwrap();
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let id = line_id(platform, "B");
        for manual in [false, true] {
            let rec = test_recorder(platform);
            let mut active = auto_active(platform, "B", &dir.path().join("dummy.flv"));
            stop_test_active(&mut active).await;
            active.line = (!manual).then(|| id.clone());
            active.pending_settings = Some((prefs(250), manual.then(|| id.clone()), qualities()));
            rec.inner.lock().unwrap().insert("r1".into(), active);
            rec.note_line_exit("r1");
            let inner = rec.inner.lock().unwrap();
            let active = &inner["r1"];
            assert_eq!(active.line.is_some(), !manual);
            assert_eq!(
                active.retry.test_combo_demoted(7, &id, rec.mono_now_ms()),
                !manual,
                "{platform}"
            );
        }
    }
}

#[tokio::test]
async fn line_exit_dedups_same_process_and_excludes_stop_and_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder(platform);
        let mut active = auto_active(platform, "A", &source);
        active.retry = huya_retry::SessionRetry::new(7);
        rec.inner.lock().unwrap().insert("r1".into(), active);

        rec.note_line_exit("r1");
        // 同一会话同一进程序号重复调用（回收动作与退出观察重入）只记一次。
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                1
            );
        }

        // 新进程首次遇到源站明确拒绝：不记线路质量，也不占用该进程的去重位。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.process_seq += 1;
            active
                .stderr_tail
                .lock()
                .unwrap()
                .push_back("HTTP error 429 Too Many Requests".into());
        }
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                1
            );
        }
        {
            let mut inner = rec.inner.lock().unwrap();
            inner
                .get_mut("r1")
                .unwrap()
                .stderr_tail
                .lock()
                .unwrap()
                .clear();
        }
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                2
            );
        }

        // 停录/等待/升级等已接管状态不计普通线路异常。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.process_seq += 1;
            active.retry = huya_retry::SessionRetry::new(7);
            active.stop_reason = Some("stopped".into());
        }
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                0
            );
        }

        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;
    }
}

#[tokio::test]
async fn unconfirmed_trial_uses_actual_attempt_and_manual_preference_before_commit() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let rec = test_recorder(platform);
        let saved_a = line_id(platform, "A");
        let attempted_b = line_id(platform, "B");

        // 自动回退到 B：保存的手选仍是 A，试连未提交时界面仍保留上一段 A 与实际档位。
        let mut active = auto_active(platform, "B", &source);
        active.recording.line = "A".into();
        active.qn = 250;
        active.recording.quality = "超清".into();
        active.line = Some(saved_a.clone());
        active.process_cdn = Some("B".into());
        active.pending_respawn = Some(PendingRespawnChange {
            actual_qn: 150,
            candidate_name: "高清".into(),
            group_name: "B".into(),
            notice_kind: "quality_fallback",
        });
        active.pending_settings = Some((prefs(250), Some(saved_a.clone()), qualities()));
        active.retry = huya_retry::SessionRetry::new(7);
        rec.inner.lock().unwrap().insert("r1".into(), active);
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert_eq!(active.recording.line, "A", "{platform} 未提交保持旧界面值");
            assert_eq!(active.qn, 250, "{platform}");
            assert!(
                active.retry.lines().selection_combo_demoted(
                    7,
                    150,
                    Some(Codec::H264),
                    StreamFormat::Flv,
                    &attempted_b,
                    now
                ),
                "{platform} 失败按实际尝试的 B 高清自动组合记账"
            );
            assert!(!active.retry.lines().selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &saved_a,
                now
            ));
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 150, now),
                1
            );
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                0
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;

        // 手选 A 仍是本次实际尝试：首次只重试，连续第二次同组合才暂让。
        let mut manual = auto_active(platform, "A", &source);
        manual.line = Some(saved_a.clone());
        manual.process_cdn = Some("A".into());
        manual.retry = huya_retry::SessionRetry::new(7);
        rec.inner.lock().unwrap().insert("r1".into(), manual);
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(!active.retry.lines().selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &saved_a,
                now
            ));
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                1
            );
        }
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut("r1").unwrap().process_seq += 1;
        }
        rec.note_line_exit("r1");
        {
            let inner = rec.inner.lock().unwrap();
            let active = inner.get("r1").unwrap();
            let now = rec.mono_now_ms();
            assert!(active.retry.lines().selection_combo_demoted(
                7,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                &saved_a,
                now
            ));
            assert_eq!(
                active.retry.lines().selection_quality_streak(7, 250, now),
                2
            );
        }
        let mut removed = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut removed).await;
    }
}

#[tokio::test]
async fn segment_handoff_copies_line_memory_same_egress_only_and_keeps_original_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let id = line_id(platform, "A");
        let mut old = test_active("r1", "s1", &source, dummy_child(), "标题");
        stop_test_active(&mut old).await;
        old.platform = platform.into();
        old.qn = 250;
        old.retry = huya_retry::SessionRetry::new(7);
        old.retry
            .note_selection_exit(&id, 250, Some(Codec::H264), StreamFormat::Flv, false, 1_000);
        old.retry
            .note_selection_exit(&id, 250, Some(Codec::H264), StreamFormat::Flv, false, 2_000);
        old.restarts = 2;
        old.eof_retries = 1;
        old.recording.line = "A".into();

        let mut next = test_active("r1", "s2", &source, dummy_child(), "标题");
        stop_test_active(&mut next).await;
        next.platform = platform.into();
        next.retry = huya_retry::SessionRetry::new(7);
        SegmentTrial::inherit_retry_counts(&mut next, &old);

        assert_eq!(next.restarts, 2, "{platform}");
        assert_eq!(next.eof_retries, 1, "{platform}");
        assert!(!next.retry.is_stable(), "{platform} 稳定状态必须由新段重算");
        let now = 3_000;
        assert!(next.retry.lines().selection_combo_demoted(
            7,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            &id,
            now
        ));
        assert_eq!(next.retry.lines().selection_quality_streak(7, 250, now), 2);
        let deadline = 2_000 + huya_retry::LINE_DEMOTE_MS;
        assert!(next.retry.lines().selection_combo_demoted(
            7,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            &id,
            deadline - 1
        ));
        assert!(!next.retry.lines().selection_combo_demoted(
            7,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            &id,
            deadline
        ));
        assert_eq!(
            next.retry
                .lines()
                .selection_quality_streak(7, 250, deadline - 1),
            2
        );
        assert_eq!(
            next.retry
                .lines()
                .selection_quality_streak(7, 250, deadline),
            0
        );

        // 出口改变：不继承旧组合/档位记忆，也不重新计算或清掉旧任务自己的记录。
        let mut other_egress = test_active("r1", "s3", &source, dummy_child(), "标题");
        stop_test_active(&mut other_egress).await;
        other_egress.platform = platform.into();
        other_egress.retry = huya_retry::SessionRetry::new(8);
        SegmentTrial::inherit_retry_counts(&mut other_egress, &old);
        assert!(!other_egress.retry.lines().selection_combo_demoted(
            8,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            &id,
            now
        ));
        assert_eq!(
            other_egress
                .retry
                .lines()
                .selection_quality_streak(8, 250, now),
            0
        );
        assert!(old.retry.lines().selection_combo_demoted(
            7,
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            &id,
            now
        ));
    }
}

#[tokio::test]
async fn actual_codec_and_format_commit_only_after_confirmed_media_write() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    std::fs::write(segment::part_name(&source, 0), vec![1u8; 128]).unwrap();
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    active.recording.codec = None;
    active.recording.source_format = None;
    active.pending_media = Some((Some(Codec::H265), StreamFormat::Flv));
    active.media_baseline_bytes = 0;
    // 还没有有效进度：不提前把新候选写成实际值。
    active.progress = timeline::Progress::fixed_at(0, None, 0, 0);
    let _ = observe_active_media(&mut active, &source, 128, 0);
    assert_eq!(active.recording.codec, None);
    assert_eq!(active.recording.source_format, None);

    active.progress = timeline::Progress::fixed_at(1_000, None, 0, 0);
    let obs = observe_active_media(&mut active, &source, 128, 0);
    assert!(obs.wrote);
    assert_eq!(active.recording.codec.as_deref(), Some("h265"));
    assert_eq!(active.recording.source_format.as_deref(), Some("flv"));
    assert!(active.pending_media.is_none());
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn stream_change_resets_stale_video_dimensions_only_after_confirmed_write() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    std::fs::write(segment::part_name(&source, 0), vec![1u8; 128]).unwrap();
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    active.recording.codec = Some("h264".into());
    active.recording.source_format = Some("flv".into());
    active.recording.video_width = Some(1920);
    active.recording.video_height = Some(1080);
    active.media_probe_gen = 3;
    active.pending_media = Some((Some(Codec::H265), StreamFormat::Flv));
    active.media_baseline_bytes = 0;

    // 尚未确认有效写入：保留旧尺寸与探测代数。
    active.progress = timeline::Progress::fixed_at(0, None, 0, 0);
    let pending = observe_active_media(&mut active, &source, 128, 0);
    assert_eq!(active.recording.video_width, Some(1920));
    assert_eq!(active.recording.video_height, Some(1080));
    assert_eq!(active.media_probe_gen, 3);
    assert!(pending.probe_media.is_none());

    // 确认写入后编码变化：立即清空旧尺寸、递增代数并发起新探测。
    active.progress = timeline::Progress::fixed_at(1_000, None, 0, 0);
    let obs = observe_active_media(&mut active, &source, 128, 0);
    assert_eq!(active.recording.video_width, None);
    assert_eq!(active.recording.video_height, None);
    assert!(active.media_probe_gen > 3);
    assert!(obs.clear_db_video_size);
    assert!(obs.media_changed);
    assert_eq!(
        obs.probe_media.as_ref().map(|t| t.probe_gen),
        Some(active.media_probe_gen)
    );
    stop_test_active(&mut active).await;
}

#[test]
fn menu_preview_matches_stream_prefs_and_reports_explicit_unrecordable_reason() {
    let qs = qualities();
    let sample = group(
        "线路A",
        0,
        vec![
            candidate("h264-flv", 250, Codec::H264, StreamFormat::Flv, 2_000),
            candidate("h265-hls", 250, Codec::H265, StreamFormat::Hls, 2_000),
            candidate("h264-hls", 250, Codec::H264, StreamFormat::Hls, 2_000),
            candidate("h265-flv", 250, Codec::H265, StreamFormat::Flv, 2_000),
        ],
    );
    let pick = |qn, codec, format| {
        menu_candidate("bilibili", &sample, &qs, StreamPrefs { qn, codec, format })
            .unwrap_or_else(|| panic!("应能预览可用候选 qn={qn} codec={codec:?} format={format:?}"))
            .name
            .clone()
    };
    // 自动：编码 H.264 优先于 H.265，再按格式 FLV > TS > HLS。
    assert_eq!(pick(250, None, None), "h264-flv");
    // 指定 H.265：同编码内仍优先 FLV。
    assert_eq!(pick(250, Some(Codec::H265), None), "h265-flv");
    // 指定 HLS：同格式内仍优先 H.264。
    assert_eq!(pick(250, None, Some(StreamFormat::Hls)), "h264-hls");
    assert_eq!(
        pick(250, Some(Codec::H265), Some(StreamFormat::Hls)),
        "h265-hls"
    );

    // 目标档缺失：先补较低档，不因组内第一个候选是高档就选高档。
    let tiers = group(
        "线路B",
        1,
        vec![
            candidate("high", 400, Codec::H264, StreamFormat::Flv, 3_000),
            candidate("low", 150, Codec::H264, StreamFormat::Flv, 1_000),
        ],
    );
    assert_eq!(
        menu_candidate("bilibili", &tiers, &qs, prefs(250))
            .unwrap()
            .name,
        "low"
    );

    // 只有 AV1：明确不可录；没有地址：能力仍待确认。
    let av1 = group(
        "仅AV1",
        0,
        vec![candidate("av1", 250, Codec::Av1, StreamFormat::Hls, 2_000)],
    );
    assert!(menu_candidate("bilibili", &av1, &qs, prefs(250)).is_none());
    assert_eq!(
        menu_unavailable_reason("bilibili", &av1, &qs, prefs(250)),
        Some("av1_only")
    );
    let mut pending = candidate("unverified", 250, Codec::H264, StreamFormat::Flv, 2_000);
    pending.url = None;
    let pending = group("待确认", 0, vec![pending]);
    assert!(menu_candidate("bilibili", &pending, &qs, prefs(250)).is_none());
    assert_eq!(
        menu_unavailable_reason("bilibili", &pending, &qs, prefs(250)),
        None
    );

    // 菜单预览与实际共用选择器：同编号的 HDR 候选不能冒充普通档预览。
    let regular_qs = vec![quality(10_000, "1080P 原画")];
    let mut hdr = candidate("hdr", 10_000, Codec::H265, StreamFormat::Flv, 5_000);
    hdr.attrs.insert("videoType".into(), "hdr".into());
    let only_hdr = group("线路HDR", 0, vec![hdr]);
    assert!(menu_candidate("bilibili", &only_hdr, &regular_qs, prefs(10_000)).is_none());
    assert_eq!(
        menu_unavailable_reason("bilibili", &only_hdr, &regular_qs, prefs(10_000)),
        Some("quality_unsupported")
    );
}

#[tokio::test]
async fn same_name_respawn_learns_real_qn_only_after_media_and_preserves_history() {
    let rec = test_recorder("respawn-learns-qn");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
    stop_test_active(&mut active).await;
    active.qn = 40_000;
    active.recording.quality = "原画 · FLV".into();
    active.recording.line = "线路A".into();
    active.recording.video_width = Some(3840);
    active.recording.video_height = Some(2160);
    let mut next = candidate("原画", 10_000, Codec::H264, StreamFormat::Flv, 10_000);
    next.height = Some(1080);
    assert!(video_dimensions_changed(&active.recording, &next));
    next.height = Some(2160);
    assert!(!video_dimensions_changed(&active.recording, &next));
    active.quality_history = vec![QualitySegment {
        at: 1,
        qn: active.qn,
        quality: active.recording.quality.clone(),
        line: active.recording.line.clone(),
    }];
    let initial = active.quality_history.clone();
    rec.install_respawn_child(
        &mut active,
        dummy_child(),
        Arc::new(Mutex::new(VecDeque::new())),
        timeline::Progress::default(),
        &super::tests::respawn_req(&source, 10_000, "原画", "线路A", false, 40_000),
        128,
        Instant::now(),
    );
    assert!(active.pending_respawn.is_some());
    assert_eq!(active.qn, 40_000);
    assert!(commit_pending_respawn(&mut active).is_none());
    assert_eq!(active.qn, 10_000);
    assert_eq!(active.quality_history, initial);
    assert!(actual_quality_changed(
        active.qn,
        &active.recording.quality,
        25_000,
        "原画"
    ));
    active.pending_respawn = Some(PendingRespawnChange {
        actual_qn: 40_000,
        candidate_name: "原画".into(),
        group_name: "线路B".into(),
        notice_kind: "quality_fallback",
    });
    let commit = commit_pending_respawn(&mut active).expect("记录换线");
    assert!(!commit.quality_changed);
    assert_eq!(active.qn, 10_000);
    assert_eq!(commit.history, initial);
    assert_eq!(commit.line, "线路B");
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn same_qn_rename_and_line_only_commit_keeps_quality_history() {
    let mut active = test_active("r1", "s1", Path::new("same-qn.flv"), dummy_child(), "标题");
    active.platform = "bilibili".into();
    active.qn = 10_000;
    active.target_qn = 10_000;
    active.recording.quality = "1080P 原画 · FLV · H.264".into();
    active.recording.line = "线路A".into();
    active.line = Some("线路A".into());
    active.quality_history = vec![omnirec_ipc::QualitySegment {
        at: 1,
        qn: 10_000,
        quality: "1080P 原画 · FLV · H.264".into(),
        line: "线路A".into(),
    }];
    active.pending_respawn = Some(PendingRespawnChange {
        actual_qn: 10_000,
        candidate_name: "1080P 原画（高帧率） · FLV · H.264".into(),
        group_name: "线路B".into(),
        notice_kind: "quality_fallback",
    });
    let commit = commit_pending_respawn(&mut active).expect("仅线路变化应提交线路");
    assert!(!commit.quality_changed);
    assert_eq!(
        commit.quality, "1080P 原画 · FLV · H.264",
        "同档更名不能覆盖录像已有档名"
    );
    assert_eq!(active.qn, 10_000);
    assert_eq!(active.recording.quality, "1080P 原画 · FLV · H.264");
    assert_eq!(active.recording.line, "线路B");
    assert_eq!(active.quality_history.len(), 1, "同档换线不追加画质历史");
    assert_ne!(active.recording.quality_state.as_deref(), Some("lower"));
    assert_ne!(active.recording.quality_state.as_deref(), Some("higher"));
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn empty_segment_counts_attempted_quality_without_committing_it_or_charging_twice() {
    let dir = tempfile::tempdir().unwrap();
    for platform in ["bilibili", "douyu", "huya", "douyin"] {
        let mut active = auto_active(platform, "old", &dir.path().join("old.flv"));
        stop_test_active(&mut active).await;
        active.stop_reason = None;
        active.child = None;
        let mut next = candidate("原画", 10000, Codec::H264, StreamFormat::Flv, 5000);
        next.attrs.insert("cdn".into(), "new".into());
        let id = line_id(platform, "new");
        for attempt in 1..=2 {
            SegmentTrial::note_launch(&mut active, true);
            let now = i64::from(attempt) * 1000;
            active.note_empty_segment(&next, "new", Some(&id), 7, now);
            assert_eq!(active.restarts, attempt);
            assert_eq!(active.eof_retries, 0);
            assert_eq!(active.recording.line, "old");
            assert_eq!(active.qn, 250);
            let lines = active.retry.lines();
            assert_eq!(lines.selection_quality_streak(7, 10000, now), attempt);
            assert_eq!(lines.selection_quality_streak(7, 250, now), 0);
            assert_eq!(
                lines.selection_combo_demoted(7, 10000, next.codec, next.format, &id, now),
                attempt == 2
            );
        }
        active.stop_reason = Some("stopped".into());
        active.note_empty_segment(&next, "new", None, 7, 3000);
        assert_eq!(
            active
                .retry
                .lines()
                .selection_quality_streak(7, 10000, 3000),
            2
        );
    }
}
