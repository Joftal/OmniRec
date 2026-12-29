//! 真实 FFmpeg 边界回归。只用本机生成的素材，覆盖连续重建、整段包含及跨片裁剪。
use std::path::Path;
use std::process::Command;

use super::overlap::{inspect, Decision};
use crate::{ffmpeg, segment};

fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn ff() -> Command {
    let mut c = Command::new(ffmpeg::binary());
    c.args(["-nostdin", "-v", "error", "-xerror"]);
    c
}

fn sample(path: &Path) {
    encoded_sample(path, "libx264", "10");
}

fn encoded_sample(path: &Path, codec: &str, seconds: &str) {
    let mut cmd = ff();
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=25",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.08*sin(2*PI*(250*t+5*t*t)):s=48000",
        "-t",
        seconds,
        "-c:v",
        codec,
        "-preset",
        "veryfast",
        "-g",
        "50",
        "-bf",
        "0",
        "-sc_threshold",
        "0",
        "-c:a",
        "aac",
        "-f",
        "mpegts",
    ]);
    if codec == "libx265" {
        cmd.args([
            "-x265-params",
            "open-gop=0:scenecut=0:pools=1:log-level=error",
        ]);
    }
    run(cmd.arg(path));
}

fn part(input: &Path, out: &Path, id: u32, video: (u32, u32), audio: (u32, u32)) {
    let keep = |(start, end)| format!("noise=drop='lt(n,{start})+gte(n,{end})'");
    run(ff()
        .arg("-i")
        .arg(input)
        .args([
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-c",
            "copy",
            "-bsf:v",
            &keep(video),
            "-bsf:a",
            &keep(audio),
            "-f",
            "mpegts",
        ])
        .arg(segment::part_name(out, id)));
}

// 对比整段解码画面及压缩音频包的顺序，重置时间戳不应影响内容。
fn hashes(input: &Path, video: bool) -> Vec<String> {
    let mut cmd = ff();
    cmd.arg("-i").arg(input);
    if video {
        cmd.args(["-map", "0:v", "-fps_mode", "passthrough"]);
    } else {
        cmd.args(["-map", "0:a", "-c:a", "copy"]);
    }
    String::from_utf8(run(cmd.args(["-f", "framehash", "-"])))
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit(',').next().unwrap().trim().to_string())
        .collect()
}

#[tokio::test]
#[ignore = "需要本机 ffmpeg 和 ffprobe"]
async fn huya_partial_across_parts_and_contained_attempt_keep_exact_content() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("original.ts");
    let output = dir.path().join("result.flv");
    crate::filename::reserve_unique_path(&output).unwrap();
    sample(&input);
    part(&input, &output, 0, (0, 150), (0, 282));
    part(&input, &output, 1, (150, 200), (282, 376));
    // 这次尝试只重放第 2～4 秒，还没有播到旧尾就断了。
    part(&input, &output, 2, (50, 100), (94, 188));
    assert!(matches!(
        inspect(&output, &[0, 1], 2, false).await,
        Decision::Pending
    ));
    assert!(matches!(
        inspect(&output, &[0, 1], 2, true).await,
        Decision::Duplicate
    ));
    part(&input, &output, 3, (100, 250), (188, 999));
    let originals = segment::collect_parts(&output);
    let raw = || {
        originals
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect::<Vec<_>>()
    };
    let before = raw();
    // 若同一进程还写了后续分片，单独核对第 2 片不能判定整次尝试重复。
    assert!(matches!(
        inspect(&output, &[0, 1], 2, true).await,
        Decision::Unknown
    ));
    let Decision::Partial(cut) = inspect(&output, &[0, 1], 3, true).await else {
        panic!("未识别跨片重叠")
    };
    assert_eq!(
        (cut.old_part, cut.new_part, cut.keep_video, cut.keep_audio),
        (0, 3, 100, 188)
    );
    let result = segment::Prepared::build(&output, &[cut], &[2])
        .await
        .unwrap();
    assert_eq!(
        result.metas().into_iter().map(|m| m.0).collect::<Vec<_>>(),
        [0, 3]
    );
    result.merge_range(&output, 0, None).await.unwrap();
    let reference = dir.path().join("reference.flv");
    run(ff()
        .arg("-i")
        .arg(&input)
        .args(["-c", "copy"])
        .arg(&reference));
    for track in [true, false] {
        let actual = hashes(&output, track);
        let expected = hashes(&reference, track);
        assert_eq!(actual.len(), expected.len());
        assert!(actual == expected);
    }
    assert!(before == raw(), "原始分片被修改");
}

// 用短片复现七次取流。每次发送六秒，其中后六段均重复两秒。
// 视频 25 fps，AAC 每包 1024 个采样，起止时间取整到下一包。
#[tokio::test]
#[ignore = "需要本机 ffmpeg、ffprobe、libx264 和 libx265"]
async fn six_reconnects_keep_each_frame_and_audio_packet_once() {
    for codec in ["libx264", "libx265"] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("original.ts");
        let output = dir.path().join("joined.ts");
        encoded_sample(&input, codec, "30");
        crate::filename::reserve_unique_path(&output).unwrap();
        let audio = |sec: u32| (sec * 48_000).div_ceil(1024);
        let mut cuts = Vec::new();
        for i in 0..7 {
            let start = i * 4;
            part(
                &input,
                &output,
                i,
                (start * 25, (start + 6) * 25),
                (
                    audio(start),
                    if i == 6 { u32::MAX } else { audio(start + 6) },
                ),
            );
            if i == 0 {
                continue;
            }
            let decision = inspect(&output, &[i - 1], i, true).await;
            let Decision::Partial(cut) = decision else {
                panic!("{codec} 第 {i} 次重建未识别重叠，得到 {decision:?}");
            };
            assert_eq!(cut.keep_video, 100);
            assert_eq!(cut.keep_audio, u64::from(audio(start) - audio(start - 4)));
            cuts.push(cut);
        }
        let prepared = segment::Prepared::build(&output, &cuts, &[]).await.unwrap();
        prepared.merge_range(&output, 0, None).await.unwrap();
        for video in [true, false] {
            let expected = hashes(&input, video);
            let got = hashes(&output, video);
            assert_eq!(got.len(), expected.len());
            assert!(got == expected, "{codec} video={video} 合并内容不一致");
        }
    }
}

fn progress(elapsed: i64, wall: i64) -> super::timeline::Progress {
    super::timeline::Progress::fixed_at(elapsed, Some(std::time::Instant::now()), wall, wall)
}

#[test]
fn split_seam_uses_first_occurrence_for_title_size_duration_and_chat() {
    use super::{overlap::Cut, plan_clips_timed, timeline::Timeline, SplitPolicy};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("test.flv");
    let w = 1_700_000_000_000i64;
    let start = w / 1000;
    let cut = Cut {
        old_part: 0,
        new_part: 1,
        keep_video: 2400,
        keep_audio: 4200,
        overlap_ms: 4000,
        video_offset_us: 96_000_000,
        audio_shift_us: 0,
    };
    let mut t = Timeline::default();
    t.update(&source, w, 0, &progress(100000, w + 100000));
    t.gap(&source);
    t.update_spliced(&source, w, 1, &progress(14000, w + 120000), &cut);
    assert_eq!(t.duration_ms(), 110000);
    assert_eq!(t.media_at(w + 98000), Some(98000));
    assert_eq!(t.media_at(w + 105000), None);
    assert_eq!(t.media_at(w + 112000), Some(102000));
    let metas = [(0, 1000, start + 100), (1, 250, start + 120)];
    for mode in ["title", "size", "duration"] {
        let split = SplitPolicy {
            soop: false,
            on_title: mode == "title",
            max_duration: (mode == "duration").then(|| std::time::Duration::from_secs(96)),
            max_size: (mode == "size").then_some(1000),
            segment_secs: 60,
        };
        let plans = plan_clips_timed(&metas, start, &split, &[start + 96], start + 120, &t);
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[1].reason.as_deref(), Some(mode));
        assert_eq!(plans[0].media, Some((0, 96000)));
        assert_eq!(plans[1].media, Some((96000, 110000)));
    }
}

#[tokio::test]
#[ignore = "需要本机 ffmpeg 和 ffprobe"]
async fn recover_splice_after_registration_failure_reuses_video_and_chat_twice() {
    use super::{
        manifest_path, read_manifest, recover_parts, tests::seed_recovery_session, timeline, Db,
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("original.ts");
    let source = dir.path().join("record.flv");
    let chat = source.with_extension("jsonl");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.close_orphan_sessions(&Default::default()).unwrap();
    crate::filename::reserve_unique_path(&source).unwrap();
    sample(&input);
    part(&input, &source, 0, (0, 200), (0, 376));
    part(&input, &source, 1, (100, 250), (188, 999));
    let Decision::Partial(cut) = inspect(&source, &[0], 1, true).await else {
        panic!("未检测到重叠")
    };
    let w = 1_700_000_000_000i64;
    let mut t = timeline::Timeline::default();
    t.set_session("s1");
    t.update(&source, w, 0, &progress(8000, w + 8000));
    t.gap(&source);
    t.update_spliced(&source, w, 1, &progress(6000, w + 14000), &cut);
    t.finish(&source).unwrap();
    std::fs::write(&chat,"{\"t\":7000,\"c\":\"first\",\"k\":\"chat\"}\n{\"t\":9500,\"c\":\"gap\",\"k\":\"chat\"}\n{\"t\":13000,\"c\":\"last\",\"k\":\"chat\"}\n").unwrap();
    db.exec_batch_for_test("CREATE TRIGGER qa BEFORE UPDATE OF post_state ON record_session BEGIN SELECT RAISE(ABORT,'qa'); END;").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let saved = read_manifest(&manifest_path(&source)).unwrap();
    assert!(saved.splicing.is_some());
    assert_eq!(saved.version, 5);
    assert_eq!(segment::collect_parts(&source).len(), 2);
    let output = std::fs::read(&source).unwrap();
    assert!(!output.is_empty());
    let written = source.metadata().unwrap().modified().unwrap();
    // 登记失败时保留原始弹幕，登记成功后才校时。
    assert!(std::fs::read_to_string(&chat).unwrap().contains("gap"));
    db.exec_batch_for_test("DROP TRIGGER qa").unwrap();
    assert_eq!(
        recover_parts(&db, &Default::default()).await,
        (1, output.len() as u64)
    );
    let calibrated = std::fs::read(&chat).unwrap();
    for _ in 0..2 {
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    }
    assert_eq!(source.metadata().unwrap().modified().unwrap(), written);
    assert!(std::fs::read(&source).unwrap() == output);
    assert_eq!(std::fs::read(&chat).unwrap(), calibrated);
    assert_eq!(hashes(&source, true), hashes(&input, true));
    let times: Vec<_> = std::fs::read_to_string(&chat)
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["t"]
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(times, [7000, 9000]);
    let row = db.get_session("s1").unwrap().unwrap();
    assert!((9900..10100).contains(&row.duration_ms));
    assert_eq!(row.danmaku_count, 2);
    assert!(segment::collect_parts(&source).is_empty());
    assert!(!manifest_path(&source).exists());
    assert!(!timeline::timeline_path(&source).exists());
    assert!(!timeline::raw_backup_path(&chat).exists());
    super::Recorder::auto_export_ass_files(vec![(chat.clone(), 2)]);
    let ass = std::fs::read_to_string(chat.with_extension("ass")).unwrap();
    assert!(ass.contains("first") && ass.contains("last") && !ass.contains("gap"));
}

#[test]
fn huya_origin_refusal_stops_recording_retries_without_changing_route() {
    use super::direct_http_rejection;
    assert_eq!(
        direct_http_rejection("[https] HTTP error 403 Forbidden"),
        Some(403)
    );
    assert_eq!(
        direct_http_rejection("Error opening input: Server returned 429 Too Many Requests"),
        Some(429)
    );
    assert_eq!(direct_http_rejection("dts=403 http://example/429"), None);
    assert_eq!(direct_http_rejection("Server returned 500"), None);
    let broker = crate::broker::StreamBroker::new();
    broker.note_recording_rejection("r1", 429, 45);
    broker.note_recording_rejection("r1", 403, 5);
    assert!(
        broker
            .recording_backoff("r1")
            .unwrap()
            .retry_after()
            .unwrap()
            >= 43
    );
    assert!(broker.recording_backoff("r2").is_none());
}

#[tokio::test]
#[ignore = "需要本机 ffmpeg 和 ffprobe"]
async fn whole_replay_chat_recovery_keeps_playable_part_once() {
    use super::{recover_parts, tests::seed_recovery_session, timeline, Db};
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("original.ts");
    let source = dir.path().join("record.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.close_orphan_sessions(&Default::default()).unwrap();
    crate::filename::reserve_unique_path(&source).unwrap();
    sample(&input);
    part(&input, &source, 0, (0, 200), (0, 376));
    part(&input, &source, 1, (50, 100), (94, 188));
    assert!(matches!(
        inspect(&source, &[0], 1, true).await,
        Decision::Duplicate
    ));
    let w = 1_700_000_000_000i64;
    let mut tl = timeline::Timeline::default();
    tl.set_session("s1");
    tl.update(&source, w, 0, &progress(8000, w + 8000));
    tl.gap(&source);
    tl.note_duplicates(&source, w, 1, &progress(2000, w + 13000), &[1]);
    tl.finish(&source).unwrap();
    let chat = source.with_extension("jsonl");
    let mut lines = String::new();
    for (i, t) in [7500, 9000, 11200, 11200, 12700].into_iter().enumerate() {
        lines.push_str(&format!(
            "{}\n",
            serde_json::json!({"t":t,"rid":i.to_string(),"rx":w+t,"c":"666","k":"chat"})
        ));
    }
    std::fs::write(&chat, lines).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await.0, 1);
    let read = || {
        std::fs::read_to_string(&chat)
            .unwrap()
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["t"]
                    .as_i64()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(read(), vec![7500, 8200, 8200, 9700]);
    assert_eq!(hashes(&source, true).len(), 250);
    assert_eq!(
        std::fs::read_to_string(source.with_extension("chat.raw.jsonl"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert_eq!(read(), vec![7500, 8200, 8200, 9700]);
}
