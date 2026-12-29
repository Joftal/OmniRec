use super::tests::{seed_recovery_session, seed_recovery_session_with_id};
use super::*;

fn clip(id: &str, output: &Path, start: u32, end: Option<u32>) -> ManifestClip {
    ManifestClip {
        id: id.into(),
        output: output.display().to_string(),
        path: output.display().to_string(),
        final_path: None,
        post_state: None,
        post_error: None,
        start,
        end,
        reason: None,
        started_at: 100 + i64::from(start),
        ended_at: 101 + i64::from(start),
    }
}

fn receipt(source: &Path, clips: Vec<ManifestClip>) -> SplitManifest {
    SplitManifest {
        writer_started_ms: None,
        danmaku_windows: Vec::new(),
        version: 2,
        session_id: "s1".into(),
        room_id: "r1".into(),
        source: source.display().to_string(),
        status: "aborted".into(),
        reason: "app_exit".into(),
        error: None,
        quality: None,
        quality_history: vec![],
        line: None,
        post: Default::default(),
        clips,
        rendered: 0,
        completed: false,
        timeline: None,
        splicing: None,
        split_plan: None,
        fallback: None,
        suspected_overlap: false,
        retained: None,
        internal_summary: None,
    }
}

#[tokio::test]
async fn foreign_ts_is_not_a_completed_clip() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    let file = manifest_path(&source);
    let mut pending = clip("s1", &source, 0, None);
    let empty = dir.path().join("empty.mp4");
    std::fs::write(&empty, []).unwrap();
    pending.final_path = Some(empty.display().to_string());
    // Exercise the raw concatenation fallback of a normal stop. Interrupted
    // capture tails are validated against real media in the FFmpeg tests.
    let mut manifest = receipt(&source, vec![pending]);
    manifest.status = "finished".into();
    manifest.reason = "stopped".into();
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    let part = PathBuf::from(segment::part_name(&source, 0));
    let foreign = source.with_extension("ts");
    std::fs::write(&foreign, b"unrelated-file").unwrap();
    std::fs::write(&part, [7; 752]).unwrap();
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", true).await,
        Some((1, 752))
    );
    let row = db.get_session("s1").unwrap().unwrap();
    let path = PathBuf::from(row.file_path.unwrap());
    assert_ne!(path, foreign);
    assert_eq!(std::fs::read(&foreign).unwrap(), b"unrelated-file");
    assert_eq!(std::fs::read(path).unwrap(), [7; 752]);
    assert!(!part.exists() && !file.exists());
}

#[tokio::test]
async fn missing_and_truncated_split_receipts_preserve_later_parts_until_retry() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("live.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &first);
    db.close_orphan_sessions(&Default::default()).unwrap();
    let file = manifest_path(&first);
    let later = PathBuf::from(segment::part_name(&first, 2));
    std::fs::write(&first, [1; 210]).unwrap();
    std::fs::write(&later, [2; 250]).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    for _ in 0..2 {
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
        assert_eq!(db.manifest_sessions().unwrap().len(), 1);
        assert!(db
            .get_session("s1")
            .unwrap()
            .unwrap()
            .post_error
            .unwrap()
            .contains("清单"));
        let rows = db.retention_rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].protected);
        assert_eq!(std::fs::read(&later).unwrap(), [2; 250]);
        std::fs::write(&file, b"{").unwrap();
    }
    let second = dir.path().join("live.clip01.flv");
    std::fs::write(&second, [2; 250]).unwrap();
    write_manifest(
        &file,
        &receipt(
            &first,
            vec![clip("s1", &first, 0, Some(2)), clip("s2", &second, 2, None)],
        ),
    )
    .unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (2, 460));
    assert_eq!(db.get_session("s2").unwrap().unwrap().file_size, 250);
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
async fn registration_error_reuses_exact_output_and_recovers_chat() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let dbfile = dir.path().join("test.db");
    let db = Db::open(&dbfile).unwrap();
    db.set_setting("record.danmaku_auto_ass", "true").unwrap();
    seed_recovery_session(&db, &source);
    let chat = source.with_extension("jsonl");
    std::fs::write(
        &chat,
        b"{\"t\":0,\"c\":\"first\"}\n{\"t\":12,\"c\":\"second\"}\n{\"t\":",
    )
    .unwrap();
    let original = segment::part_name(&source, 0);
    std::fs::write(&original, [6; 188]).unwrap();
    std::fs::write(&source, [6; 188]).unwrap();
    let sql = rusqlite::Connection::open(&dbfile).unwrap();
    sql.execute(
        "UPDATE record_session SET post_state='recording',danmaku_path=?1",
        [chat.to_str().unwrap()],
    )
    .unwrap();
    db.close_orphan_sessions(&Default::default()).unwrap();
    sql.execute_batch("CREATE TRIGGER qa_fail BEFORE UPDATE OF post_state ON record_session BEGIN SELECT RAISE(ABORT,'qa-fail'); END;").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let saved = read_manifest(&manifest_path(&source))
        .unwrap()
        .clips
        .remove(0)
        .final_path
        .unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().file_size, 0);
    assert!(Path::new(&original).exists());
    let ass = source.with_extension("ass");
    assert!(!ass.exists(), "中断录制保留 JSONL，不自动产生新字幕");
    std::fs::write(&ass, b"preserve existing subtitles").unwrap();
    sql.execute_batch("DROP TRIGGER qa_fail").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 188));
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.file_path, Some(saved));
    assert_eq!(row.danmaku_count, 2);
    let (listed, total) = db
        .media_list(&crate::db::MediaFilter {
            only_danmaku: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(listed[0].id, "s1");
    assert_eq!(std::fs::read(&ass).unwrap(), b"preserve existing subtitles");
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
#[ignore = "需要真实 FFmpeg 和 ffprobe"]
async fn real_media_registration_retry_keeps_inputs_and_reuses_the_playable_output() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("valid.mp4");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.close_orphan_sessions(&Default::default()).unwrap();
    let part = PathBuf::from(segment::part_name(&source, 0));
    assert!(tokio::process::Command::new(crate::ffmpeg::binary())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=10",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-f",
            "mpegts"
        ])
        .arg(&part)
        .status()
        .await
        .unwrap()
        .success());
    db.exec_batch_for_test("CREATE TRIGGER qa BEFORE UPDATE OF post_state ON record_session BEGIN SELECT RAISE(ABORT,'qa'); END;").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert!(part.is_file());
    let stamp = source.metadata().unwrap().modified().unwrap();
    let size = source.metadata().unwrap().len();
    assert!(size > 1000);
    db.exec_batch_for_test("DROP TRIGGER qa").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, size));
    assert_eq!(source.metadata().unwrap().modified().unwrap(), stamp);
    assert!(!part.exists());
    assert_eq!(
        db.get_session("s1").unwrap().unwrap().post_state,
        crate::post::STATE_DONE
    );
    assert!(crate::post::media_duration_ms(&source)
        .await
        .is_some_and(|ms| (900..=1100).contains(&ms)));
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
async fn legacy_incomplete_subtitles_are_repaired_after_manifest_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("old.flv");
    let track = source.with_extension("jsonl");
    let ass = source.with_extension("ass");
    let dbfile = dir.path().join("test.db");
    let db = Db::open(&dbfile).unwrap();
    seed_recovery_session(&db, &source);
    std::fs::write(&source, b"already registered").unwrap();
    std::fs::write(
        &track,
        b"{\"t\":0,\"c\":\"one\"}\n{\"t\":10,\"c\":\"two\"}\n",
    )
    .unwrap();
    rusqlite::Connection::open(&dbfile).unwrap().execute(
        "UPDATE record_session SET file_size=18,status='aborted',reason='app_exit',post_state='done',danmaku_count=2,danmaku_path=?1",
        [track.to_str().unwrap()]).unwrap();
    for partial in [&b""[..], b"[Script Info]\nScriptTy"] {
        std::fs::write(&ass, partial).unwrap();
        assert_eq!(recover_parts(&db, &Default::default()).await, (1, 18));
        let subtitles = std::fs::read_to_string(&ass).unwrap();
        assert_eq!(
            subtitles
                .lines()
                .filter(|l| l.starts_with("Dialogue: "))
                .count(),
            2
        );
        assert!(!manifest_path(&source).exists());
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
        assert!(dir.path().read_dir().unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".omnirec-ass-backup-")
                && std::fs::read(e.path().join("original.ass")).unwrap() == partial
        }));
    }
    // An older, intentionally shortened but valid subtitle has no ownership receipt.
    let export = std::fs::read_to_string(&ass)
        .unwrap()
        .replace("; OmniRec subtitle export\n", "");
    let second = export.rfind("Dialogue: ").unwrap();
    let edited = &export[..second];
    std::fs::write(&ass, edited).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert_eq!(std::fs::read(&ass).unwrap(), edited.as_bytes());
    let custom = b"[Script Info]\nTitle: custom subtitles\n[Events]\nDialogue: user edits\n";
    std::fs::write(&ass, custom).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert_eq!(std::fs::read(ass).unwrap(), custom);
}

#[tokio::test]
async fn old_completed_crash_record_repairs_only_the_owned_track_once() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("old.flv");
    let chat = source.with_extension("jsonl");
    let dbfile = dir.path().join("test.db");
    let db = Db::open(&dbfile).unwrap();
    db.set_setting("record.danmaku_auto_ass", "true").unwrap();
    seed_recovery_session(&db, &source);
    std::fs::write(&source, b"already registered").unwrap();
    std::fs::write(&chat, b"{truncated").unwrap();
    let sql = rusqlite::Connection::open(&dbfile).unwrap();
    sql.execute("UPDATE record_session SET file_size=18, status='aborted',reason='app_exit',post_state='done',danmaku_path=?1", [chat.to_str().unwrap()]).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    std::fs::write(&chat, b"{\"t\":0,\"c\":\"saved\"}\n").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 18));
    assert_eq!(db.get_session("s1").unwrap().unwrap().danmaku_count, 1);
    assert!(!chat.with_extension("ass").exists(), "中断场次只修复计数");
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
async fn pending_recording_after_two_hundred_candidates_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("old.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    let mut row = db.get_session("s1").unwrap().unwrap();
    row.status = "failed".into();
    for i in 0..200 {
        row.id = format!("a{i:03}");
        row.started_at = 101 + i;
        row.file_path = Some(dir.path().join(format!("row{i}.flv")).display().to_string());
        db.create_session(&row).unwrap();
    }
    db.close_orphan_sessions(&Default::default()).unwrap();
    std::fs::write(&source, [1; 188]).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 188));
    assert_eq!(db.get_session("s1").unwrap().unwrap().file_size, 188);
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
#[ignore = "需要真实 FFmpeg 和系统进程枚举"]
async fn missing_marker_reaps_only_the_matching_live_process() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("test.flv");
    let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_recovery_session(&db, &source);
    let start = |path: &Path| {
        tokio::process::Command::new(crate::ffmpeg::binary())
            .kill_on_drop(true)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=size=128x96",
                "-map",
                "0:v",
                "-t",
                "45",
                "-c:v",
                "mpeg2video",
                "-f",
                "segment",
                "-segment_format",
                "mpegts",
                "-segment_time",
                "1",
            ])
            .arg(segment::parts_pattern(path))
            .spawn()
            .unwrap()
    };
    let mut owned = start(&source);
    let mut unrelated = start(&dir.path().join("other.flv"));
    tokio::time::timeout(Duration::from_secs(8), async {
        while !Path::new(&segment::part_name(&source, 0)).exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let scan_db = db.clone();
    let scan = tokio::task::spawn_blocking(move || reap_orphans(&scan_db).unwrap());
    let (deferred, exit) = tokio::join!(scan, owned.wait());
    let deferred = deferred.unwrap();
    assert!(deferred.is_empty() && !exit.unwrap().success());
    assert!(unrelated.try_wait().unwrap().is_none());
    assert_eq!(db.close_orphan_sessions(&deferred).unwrap(), 1);
    unrelated.kill().await.unwrap();
}

#[tokio::test]
async fn missing_danmaku_track_with_online_parent_completes_recovery_once() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("chat_gone.flv");
    let missing_chat = source.with_extension("jsonl");
    let dbfile = dir.path().join("test.db");
    let db = Db::open(&dbfile).unwrap();
    seed_recovery_session(&db, &source);
    std::fs::write(segment::part_name(&source, 0), [5; 188]).unwrap();
    std::fs::write(&source, [5; 188]).unwrap();
    let sql = rusqlite::Connection::open(&dbfile).unwrap();
    sql.execute(
        "UPDATE record_session SET post_state='recording', danmaku_path=?1",
        [missing_chat.to_str().unwrap()],
    )
    .unwrap();
    db.close_orphan_sessions(&Default::default()).unwrap();

    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 188));
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.file_size, 188);
    assert_eq!(row.danmaku_count, 0);
    assert!(row.danmaku_path.is_none());
    assert!(
        !row.post_error
            .as_deref()
            .is_some_and(|err| err.contains("弹幕")),
        "missing .jsonl with online parent must not record danmaku error: {:?}",
        row.post_error
    );
    assert!(db.manifest_sessions().unwrap().is_empty());
    assert!(!manifest_path(&source).exists());
    assert!(!Path::new(&segment::part_name(&source, 0)).exists());
    // 二次启动必须幂等，不能重复恢复。
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
}

#[tokio::test]
async fn missing_danmaku_track_with_offline_parent_keeps_manifest_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let offline_chat = dir.path().join("unmounted-drive").join("live.jsonl");
    let dbfile = dir.path().join("test.db");
    let db = Db::open(&dbfile).unwrap();
    seed_recovery_session(&db, &source);
    std::fs::write(segment::part_name(&source, 0), [5; 188]).unwrap();
    std::fs::write(&source, [5; 188]).unwrap();
    let sql = rusqlite::Connection::open(&dbfile).unwrap();
    sql.execute(
        "UPDATE record_session SET post_state='recording', danmaku_path=?1",
        [offline_chat.to_str().unwrap()],
    )
    .unwrap();
    db.close_orphan_sessions(&Default::default()).unwrap();

    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 188));
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.danmaku_path.as_deref(), offline_chat.to_str());
    assert!(row
        .post_error
        .as_deref()
        .is_some_and(|e| e.contains("弹幕")));
    assert_eq!(db.manifest_sessions().unwrap().len(), 1);
    assert!(manifest_path(&source).is_file());
}

#[tokio::test]
async fn recovery_uses_the_recorded_export_choice_and_does_not_regenerate_removed_subtitles() {
    for (at_start, at_restart) in [(true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("test.flv");
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        seed_recovery_session(&db, &source);
        let mut session = db.get_session("s1").unwrap().unwrap();
        db.delete_session("s1").unwrap();
        let track = source.with_extension("jsonl");
        std::fs::write(&track, b"{\"t\":0,\"c\":\"message\"}\n").unwrap();
        std::fs::write(&source, b"published").unwrap();
        session.danmaku_path = Some(track.display().to_string());
        session.danmaku_count = 1;
        session.status = "finished".into();
        db.create_recording_session(&session, at_start).unwrap();
        db.set_setting(
            "record.danmaku_auto_ass",
            if at_restart { "true" } else { "false" },
        )
        .unwrap();
        let mut item = clip("s1", &source, 0, None);
        item.final_path = Some(source.display().to_string());
        let mut manifest = receipt(&source, vec![item]);
        manifest.status = "finished".into();
        let file = manifest_path(&source);
        write_manifest(&file, &manifest).unwrap();
        db.set_split_manifest("s1", file.to_str()).unwrap();
        assert_eq!(recover_parts(&db, &Default::default()).await.0, 1);
        let ass = source.with_extension("ass");
        assert_eq!(ass.is_file(), at_start);
        if at_start {
            std::fs::remove_file(&ass).unwrap();
        }
        db.exec_batch_for_test(
            "UPDATE record_session SET status='aborted',reason='app_exit' WHERE id='s1'",
        )
        .unwrap();
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
        assert!(!ass.exists());
    }
}

#[tokio::test]
#[ignore = "requires ffmpeg and ffprobe"]
async fn ffmpeg_private_segments_keep_audio_and_video_through_the_recording_command() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.ts");
    let status = crate::process::background_async(ffmpeg::binary())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=8",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "1",
            "-c:v",
            "mpeg2video",
            "-c:a",
            "aac",
        ])
        .arg(&input)
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let target = dir.path().join("capture.ts");
    let result = build_command(&target, input.to_str().unwrap(), &[], None, 0, 300)
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let parts = segment::collect_parts(&target);
    assert_eq!(parts.len(), 1);
    let streams = crate::process::background_async(ffmpeg::probe_binary().unwrap())
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
        ])
        .arg(&parts[0])
        .output()
        .await
        .unwrap();
    assert!(streams.status.success());
    let streams = String::from_utf8(streams.stdout).unwrap();
    assert!(
        streams.contains("audio") && streams.contains("video"),
        "{streams}"
    );
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires ffmpeg"]
async fn windows_recording_stop_flushes_the_live_segment_before_strict_decoding() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clean.ts");
    let generated = crate::process::background_async(ffmpeg::binary())
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "20",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-c:a",
            "aac",
        ])
        .arg(&input)
        .status()
        .await
        .unwrap();
    assert!(generated.success());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/live.ts", listener.local_addr().unwrap());
    let serve = tokio::spawn(async move {
        let bytes = tokio::fs::read(input).await.unwrap();
        let (mut client, _) = listener.accept().await.unwrap();
        let mut headers = BufReader::new(&mut client).lines();
        assert!(headers
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .starts_with("GET /live.ts "));
        while headers
            .next_line()
            .await
            .unwrap()
            .is_some_and(|line| !line.is_empty())
        {}
        client.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
        for chunk in bytes.chunks(16 * 1024) {
            if client.write_all(chunk).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
    });
    let output = dir.path().join("room.flv");
    let mut child = build_command(&output, &url, &[], None, 0, 300)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let part = PathBuf::from(segment::part_name(&output, 0));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !part.metadata().is_ok_and(|meta| meta.len() >= 524_288) {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let mut stop = WindowsRecordingStop::default();
    stop.request(&mut child);
    let status = tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            if let Some(status) = stop.poll(&mut child) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert!(status.success(), "FFmpeg did not flush normally: {status}");
    serve.abort();
    assert!(segment::merge(&output).await.unwrap() > 0);
    for file in [part, output] {
        let decoded = crate::process::background_async(ffmpeg::binary())
            .args(["-v", "error", "-xerror", "-i"])
            .arg(file)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_recording_stop_reaps_a_process_that_ignores_the_request() {
    let mut child = crate::process::background_async("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stop = WindowsRecordingStop::default();
    stop.request(&mut child);
    let deadline = stop.deadline;
    stop.request(&mut child);
    assert_eq!(stop.deadline, deadline);
    assert!(stop.poll(&mut child).is_none());
    let status = tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            if let Some(status) = stop.poll(&mut child) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(!status.success());
    assert!(Instant::now() >= deadline.unwrap());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_active_request_stop_uses_shared_timeout_and_stdin_q() {
    use super::tests::{dummy_child, stop_test_active, test_active};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    assert_eq!(RECORD_STOP_TIMEOUT, Duration::from_secs(4));
    let started = Instant::now();
    active.request_stop();
    let deadline = active.stop.deadline.expect("停止请求应设置共享的 4 秒截止");
    let delta = deadline.saturating_duration_since(started);
    assert!(
        delta >= Duration::from_millis(3900) && delta <= Duration::from_millis(4100),
        "Windows 停止截止应复用 RECORD_STOP_TIMEOUT: {delta:?}"
    );
    let status = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(status) = active.poll_child() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stdin q 应让等待输入的子进程及时退出");
    assert!(
        status.success(),
        "stdin q 应正常收尾而不是直接强杀: {status}"
    );
    stop_test_active(&mut active).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_room_removal_graceful_stop_uses_stdin_q_and_cleans_reconnect_state() {
    use super::tests::{dummy_child, test_active, test_recorder};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let rec = test_recorder("win-room-removal-stop");
    rec.inner.lock().unwrap().insert(
        "r1".into(),
        test_active("r1", "s1", &path, dummy_child(), "标题"),
    );
    let status = tokio::time::timeout(Duration::from_secs(3), rec.graceful_stop_and_wait("r1"))
        .await
        .expect("删房停止应有界")
        .expect("应拿到退出码");
    assert!(
        status.success(),
        "Windows 删房应通过 stdin q 正常收尾: {status}"
    );
    rec.detach_dead_child("r1");
    let inner = rec.inner.lock().unwrap();
    let active = inner.get("r1").expect("仍保留会话状态");
    assert!(active.child.is_none());
    assert!(
        active.stop.deadline.is_none(),
        "回收旧进程后必须清理停止状态，避免重连误用旧截止"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_confirm_capture_exit_requests_q_before_reaping() {
    use super::tests::{test_active, test_recorder};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let marker = dir.path().join("graceful-q.txt");
    let marker_text = marker.display().to_string().replace('\'', "''");
    let script = format!(
        "$line = [Console]::In.ReadLine(); if ($line -eq 'q') {{ Set-Content -LiteralPath '{marker_text}' -Value 'q'; exit 0 }}; exit 3"
    );
    let child = crate::process::background_async("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut active = test_active("r1", "s1", &source, child, "标题");
    let rec = test_recorder("win-confirm-q");
    tokio::time::timeout(
        Duration::from_secs(8),
        rec.confirm_capture_exit(&mut active),
    )
    .await
    .expect("交接确认退出应有界")
    .expect("子进程应已确认退出");
    assert!(
        marker.is_file(),
        "Windows 交接确认必须通过 stdin q 请求 FFmpeg 正常收尾，不能直接强杀"
    );
    assert!(active.child.is_none());
    assert!(active.stop.deadline.is_none());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_confirm_capture_exit_reaps_process_that_ignores_q() {
    use super::tests::{test_active, test_recorder};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let child = crate::process::background_async("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut active = test_active("r1", "s1", &source, child, "标题");
    let rec = test_recorder("win-confirm-reap");
    active.request_stop();
    // 模拟交接前已经用掉大部分停止窗口，不能再等完整的 4 秒。
    let deadline = Instant::now() + Duration::from_millis(300);
    active.stop.deadline = Some(deadline);
    tokio::time::timeout(
        Duration::from_secs(3),
        rec.confirm_capture_exit(&mut active),
    )
    .await
    .expect("交接确认退出应有界")
    .expect("忽略 q 的进程也应在超时强杀后回收");
    assert!(Instant::now() >= deadline, "交接不能提前强杀");
    assert!(active.child.is_none());
    assert!(active.stop.deadline.is_none());
}

#[tokio::test]
async fn split_recovery_writes_only_the_reserved_clip_stem_even_for_empty_tracks() {
    for first_has_events in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("room.ts");
        let second = dir.path().join("room.clip01.ts");
        let derived = dir.path().join("room.1.ts");
        let foreign =
            ["flv", "jsonl", "ass", "danmaku.profile.json"].map(|ext| derived.with_extension(ext));
        for path in &foreign {
            std::fs::write(path, b"other session").unwrap();
        }
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &first);
        let master = first.with_extension("jsonl");
        let events: &[u8] = if first_has_events {
            b"{\"t\":300,\"c\":\"first\"}\n{\"t\":1300,\"c\":\"second\"}\n"
        } else {
            b"{\"t\":1300,\"c\":\"second\"}\n"
        };
        std::fs::write(&master, events).unwrap();
        crate::postprocess::write_profile_sidecar(&master, &Default::default()).unwrap();
        for path in [&first, &derived, &second] {
            std::fs::write(path, b"rendered").unwrap();
        }
        let mut a = clip("s1", &first, 0, Some(1));
        a.final_path = Some(derived.display().to_string());
        let mut b = clip("s2", &second, 1, None);
        b.final_path = Some(second.display().to_string());
        let mut manifest = receipt(&first, vec![a, b]);
        manifest.version = 3;
        manifest.status = "finished".into();
        manifest.writer_started_ms = Some(100_000);
        manifest.danmaku_windows = vec![(0, 1000), (1000, 2000)];
        let file = manifest_path(&first);
        write_manifest(&file, &manifest).unwrap();
        db.set_split_manifest("s1", file.to_str()).unwrap();
        slice_recording_tracks(&manifest).unwrap();
        recover_split_manifest(&db, &file, "s1", true)
            .await
            .unwrap();
        assert!(!file.exists());
        for path in foreign {
            assert_eq!(std::fs::read(path).unwrap(), b"other session");
        }
        assert_eq!(master.is_file(), first_has_events);
        let registered = db.get_session("s1").unwrap().unwrap();
        assert_eq!(
            registered.danmaku_path.as_deref(),
            if first_has_events {
                master.to_str()
            } else {
                None
            }
        );
        assert_eq!(db.get_session("s2").unwrap().unwrap().danmaku_count, 1);
    }
}

#[cfg(windows)]
#[tokio::test]
async fn split_recovery_retries_unreadable_profile_before_removing_the_unique_original() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("room.ts");
    let second = dir.path().join("room.clip01.ts");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &first);
    let master = first.with_extension("jsonl");
    let original_profile = crate::postprocess::danmaku_profile_path(&master);
    let messages = b"{\"t\":1300,\"c\":\"second\"}\n";
    std::fs::write(&master, messages).unwrap();
    crate::postprocess::write_profile_sidecar(&master, &Default::default()).unwrap();
    let original_bytes = std::fs::read(&original_profile).unwrap();
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&original_profile)
        .unwrap();
    for path in [&first, &second] {
        std::fs::write(path, b"rendered").unwrap();
    }
    let mut a = clip("s1", &first, 0, Some(1));
    a.final_path = Some(first.display().to_string());
    let mut b = clip("s2", &second, 1, None);
    b.final_path = Some(second.display().to_string());
    let mut manifest = receipt(&first, vec![a, b]);
    manifest.version = 3;
    manifest.status = "finished".into();
    manifest.writer_started_ms = Some(100_000);
    manifest.danmaku_windows = vec![(0, 1000), (1000, 2000)];
    let file = manifest_path(&first);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    recover_split_manifest(&db, &file, "s1", true)
        .await
        .unwrap();
    assert!(original_profile.is_file() && file.is_file());
    assert_eq!(
        std::fs::read(first.with_extension("split-src")).unwrap(),
        messages
    );
    assert!(!second.with_extension("danmaku.profile.json").exists());
    drop(handle);
    recover_split_manifest(&db, &file, "s1", true)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(second.with_extension("danmaku.profile.json")).unwrap(),
        original_bytes
    );
    assert_eq!(db.get_session("s2").unwrap().unwrap().danmaku_count, 1);
    assert!(
        !file.exists() && !first.with_extension("split-src").exists() && !original_profile.exists()
    );
}

#[tokio::test]
async fn interrupted_split_recovers_both_tracks_from_original_and_keeps_edited_ass() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("show.flv");
    let second = dir.path().join("show.clip01.flv");
    let db = Db::open(&dir.path().join("app.db")).unwrap();
    seed_recovery_session(&db, &first);
    let master = first.with_extension("jsonl");
    let messages = b"{\"t\":120,\"c\":\"first\"}\n{\"t\":1300,\"c\":\"second\"}\n";
    std::fs::write(&master, messages).unwrap();
    crate::postprocess::write_profile_sidecar(&master, &Default::default()).unwrap();
    for p in [&first, &second] {
        std::fs::write(p, b"rendered clip").unwrap();
    }
    let mut a = clip("s1", &first, 0, Some(1));
    a.final_path = Some(first.display().to_string());
    let mut b = clip("s2", &second, 1, None);
    b.final_path = Some(second.display().to_string());
    let mut manifest = receipt(&first, vec![a, b]);
    manifest.version = 3;
    manifest.status = "finished".into();
    manifest.writer_started_ms = Some(100_000);
    manifest.danmaku_windows = vec![(0, 1000), (1000, 2000)];
    let file = manifest_path(&first);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    db.exec_batch_for_test(
        "CREATE TRIGGER reject_second_track BEFORE UPDATE OF danmaku_path ON record_session
                            WHEN NEW.id='s2' BEGIN SELECT RAISE(ABORT,'interrupt'); END;",
    )
    .unwrap();
    recover_split_manifest(&db, &file, "s1", true)
        .await
        .unwrap();
    assert!(file.is_file());
    assert_eq!(
        std::fs::read(first.with_extension("split-src")).unwrap(),
        messages
    );
    assert!(std::fs::read_to_string(&master).unwrap().contains("first"));
    assert!(!std::fs::read_to_string(&master).unwrap().contains("second"));
    std::fs::write(first.with_extension("ass"), b"user edits").unwrap();
    std::fs::write(second.with_extension("jsonl"), b"truncated").unwrap();
    db.exec_batch_for_test("DROP TRIGGER reject_second_track")
        .unwrap();
    recover_split_manifest(&db, &file, "s1", true)
        .await
        .unwrap();
    assert!(!file.exists() && !first.with_extension("split-src").exists());
    assert_eq!(
        std::fs::read(first.with_extension("ass")).unwrap(),
        b"user edits"
    );
    assert!(second.with_extension("ass").is_file());
    assert!(second.with_extension("danmaku.profile.json").is_file());
    for (id, path, at) in [("s1", first, 120), ("s2", second, 300)] {
        let row = db.get_session(id).unwrap().unwrap();
        assert_eq!(row.danmaku_count, 1);
        assert_eq!(
            row.danmaku_path.as_deref(),
            path.with_extension("jsonl").to_str()
        );
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("jsonl")).unwrap()).unwrap();
        assert_eq!(value["t"], at);
    }
}

#[tokio::test]
async fn splicing_recovery_rejects_tampered_originals_and_keeps_manifest_and_product() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let part0 = PathBuf::from(segment::part_name(&source, 0));
    let part1 = PathBuf::from(segment::part_name(&source, 1));
    let part2 = PathBuf::from(segment::part_name(&source, 2));
    std::fs::write(&part0, b"old-part").unwrap();
    std::fs::write(&part1, b"new-part").unwrap();
    std::fs::write(&part2, b"duplicate-part").unwrap();
    let w = 1_700_000_000_000i64;
    let cut = super::overlap::Cut {
        old_part: 0,
        keep_video: 10,
        keep_audio: 10,
        new_part: 1,
        audio_shift_us: 0,
        overlap_ms: 4_000,
        video_offset_us: 0,
    };
    let timeline_json = serde_json::json!({
        "version": 1,
        "session_id": "s1",
        "writer_start_ms": w,
        "runs": [
            {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
             "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
            {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
             "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
        ],
        "gaps": [],
        "cuts": [serde_json::to_value(&cut).unwrap()],
        "duplicate_parts": [2]
    });
    std::fs::write(timeline::timeline_path(&source), timeline_json.to_string()).unwrap();
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = super::splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();

    // 已有成品：恢复时不得重新裁剪或覆盖。
    std::fs::write(&source, vec![9u8; 256]).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    let mut item = clip("s1", &source, 0, None);
    item.final_path = Some(source.display().to_string());
    item.post_state = Some("done".into());
    let mut manifest = receipt(&source, vec![item]);
    manifest.version = 4;
    manifest.status = "finished".into();
    manifest.reason = "network_wait_timeout".into();
    manifest.splicing = Some(splice_receipt);
    manifest.split_plan = Some(ManifestSplitPlan {
        soop: false,
        on_title: false,
        max_duration_ms: None,
        max_size: None,
        segment_secs: 300,
        title_changes: Vec::new(),
        started_at: 1001,
    });
    manifest.timeline = Some(ManifestTimeline {
        duration_ms: 16_000,
        clip_windows: vec![(0, 16_000)],
        danmaku_calibrated: false,
        tracks_ready: false,
        duration_measured: false,
    });
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    let before = std::fs::read(&file).unwrap();

    // 原件被改动：拒绝继续裁剪/清理，保留成品、原件、时间轴与清单。
    std::fs::write(&part1, b"tampered-original").unwrap();
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert_eq!(std::fs::read(&source).unwrap(), vec![9u8; 256]);
    assert!(part0.is_file() && part1.is_file() && part2.is_file());
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(timeline::timeline_path(&source).is_file());
    assert_eq!(db.get_session("s1").unwrap().unwrap().file_size, 0);
}

fn restore_with_mtime(path: &Path, bytes: &[u8], modified: std::time::SystemTime) {
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn write_cut_fallback_fixture(source: &Path) {
    for index in 0..3u32 {
        let path = PathBuf::from(segment::part_name(source, index));
        std::fs::write(path, [index as u8 + 1; 100]).unwrap();
    }
    let w = 1_700_000_000_000i64;
    let cut = overlap::Cut {
        old_part: 0,
        keep_video: 10,
        keep_audio: 10,
        new_part: 1,
        audio_shift_us: 0,
        overlap_ms: 4_000,
        video_offset_us: 0,
    };
    let timeline_json = serde_json::json!({
        "version": 1,
        "session_id": "s1",
        "writer_start_ms": w,
        "runs": [
            {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
             "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
            {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
             "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
        ],
        "gaps": [],
        "cuts": [serde_json::to_value(&cut).unwrap()],
        "duplicate_parts": [2],
        "raw_runs": [
            {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
             "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
            {"media_start_ms": 10_000, "media_end_ms": 20_000, "wall_start_ms": w + 10_000,
             "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false},
            {"media_start_ms": 20_000, "media_end_ms": 25_000, "wall_start_ms": w + 25_000,
             "wall_end_ms": w + 30_000, "first_part": 2, "last_part": 2, "recovered": true}
        ],
        "raw_gaps": [
            {"from_wall_ms": w + 20_000, "to_wall_ms": w + 25_000,
             "resume_part": 2, "resume_media_ms": 20_000}
        ]
    });
    std::fs::write(timeline::timeline_path(source), timeline_json.to_string()).unwrap();
}

fn write_cut_only_fallback_fixture(source: &Path) {
    for index in 0..2u32 {
        let path = PathBuf::from(segment::part_name(source, index));
        std::fs::write(path, [index as u8 + 5; 100]).unwrap();
    }
    let w = 1_700_000_000_000i64;
    let cut = overlap::Cut {
        old_part: 0,
        keep_video: 10,
        keep_audio: 10,
        new_part: 1,
        audio_shift_us: 0,
        overlap_ms: 4_000,
        video_offset_us: 0,
    };
    let timeline_json = serde_json::json!({
        "version": 1,
        "session_id": "s1",
        "writer_start_ms": w,
        "runs": [
            {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
             "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
            {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
             "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
        ],
        "gaps": [],
        "cuts": [serde_json::to_value(&cut).unwrap()],
        "duplicate_parts": []
    });
    std::fs::write(timeline::timeline_path(source), timeline_json.to_string()).unwrap();
}

fn fallback_test_manifest(source: &Path, clips: Vec<ManifestClip>) -> SplitManifest {
    let mut manifest = receipt(source, clips);
    manifest.status = "finished".into();
    manifest.reason = "stream_ended".into();
    manifest
}

#[test]
fn f1_gap_title_changes_and_danmaku_map_to_effective_media_windows() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let w = 1_700_000_000_000i64;
    let timeline_json = serde_json::json!({
        "version": 1,
        "session_id": "s1",
        "writer_start_ms": w,
        "runs": [
            {"media_start_ms": 0, "media_end_ms": 100_000, "wall_start_ms": w,
             "wall_end_ms": w + 100_000, "first_part": 0, "last_part": 0, "recovered": false},
            {"media_start_ms": 100_000, "media_end_ms": 160_000, "wall_start_ms": w + 210_000,
             "wall_end_ms": w + 270_000, "first_part": 1, "last_part": 1, "recovered": true}
        ],
        "gaps": [
            {"from_wall_ms": w + 100_000, "to_wall_ms": w + 210_000,
             "resume_part": 1, "resume_media_ms": 100_000}
        ]
    });
    std::fs::write(timeline::timeline_path(&source), timeline_json.to_string()).unwrap();
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let metas = vec![
        (0u32, 100u64, (w / 1000) + 100),
        (1u32, 100u64, (w / 1000) + 270),
    ];
    let policy = SplitPolicy {
        soop: false,
        on_title: true,
        max_duration: None,
        max_size: None,
        segment_secs: 300,
    };
    // 空档内改标题落在前一段媒体末尾，不产生无媒体空段。
    let plans = plan_clips_timed(
        &metas,
        w / 1000,
        &policy,
        &[w / 1000 + 150],
        w / 1000 + 270,
        &timeline,
    );
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].media, Some((0, 100_000)));
    assert_eq!(plans[1].media, Some((100_000, 160_000)));
    assert_eq!(plans[0].end, Some(1));
    assert_eq!(plans[1].reason.as_deref(), Some("title"));
    assert_eq!(plans[1].started_at, (w / 1000) + 100);

    let master = source.with_extension("jsonl");
    std::fs::write(
        &master,
        b"{\"t\":0,\"c\":\"a\"}\n{\"t\":95000,\"c\":\"b\"}\n{\"t\":150000,\"c\":\"gap\"}\n{\"t\":220000,\"c\":\"resume+10s\"}\n",
    )
    .unwrap();
    let kept = timeline.calibrate(&master).unwrap();
    assert_eq!(kept, 3);
    let times: Vec<i64> = std::fs::read_to_string(&master)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| value.get("t").and_then(serde_json::Value::as_i64))
        .collect();
    assert_eq!(times, vec![0, 95_000, 110_000]);
    // 再次校正幂等，不重复平移。
    assert_eq!(timeline.calibrate(&master).unwrap(), 3);
    let times_again: Vec<i64> = std::fs::read_to_string(&master)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| value.get("t").and_then(serde_json::Value::as_i64))
        .collect();
    assert_eq!(times_again, times);
}

#[tokio::test]
async fn raw_fallback_requires_matching_originals_and_persists_manifest_before_switch() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    write_cut_fallback_fixture(&source);
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut base = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    base.version = 5;
    base.splicing = Some(splice_receipt);
    base.timeline = Some(ManifestTimeline {
        duration_ms: 16_000,
        clip_windows: vec![(0, 16_000)],
        danmaku_calibrated: false,
        tracks_ready: false,
        duration_measured: false,
    });
    let file = manifest_path(&source);
    write_manifest(&file, &base).unwrap();
    let timeline_file = timeline::timeline_path(&source);
    let before_timeline = std::fs::read(&timeline_file).unwrap();

    // 原件指纹不符：拒绝回退规划，时间轴与清单保持原样。
    let part1 = PathBuf::from(segment::part_name(&source, 1));
    let original = std::fs::read(&part1).unwrap();
    let original_mtime = std::fs::metadata(&part1).unwrap().modified().unwrap();
    std::fs::write(&part1, b"tampered").unwrap();
    assert!(
        prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&timeline_file).unwrap(), before_timeline);
    assert!(read_manifest(&file).unwrap().fallback.is_none());
    restore_with_mtime(&part1, &original, original_mtime);

    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
        .await
        .unwrap();
    assert_eq!(
        plan.manifest.fallback.as_ref().unwrap().state,
        FALLBACK_STATE_PENDING
    );
    assert!(plan.manifest.splicing.is_none());
    assert_eq!(plan.plans.len(), 1);
    assert_eq!((plan.plans[0].start, plan.plans[0].end), (0, None));
    // 原片计划纳入被跳过的重复片并保留原有效总时长。
    assert_eq!(plan.timeline.duration_ms(), 25_000);
    assert!(plan.timeline.cuts().is_empty());
    assert!(plan.timeline.duplicate_parts().is_empty());
    assert_eq!(plan.manifest.timeline.as_ref().unwrap().duration_ms, 25_000);
    assert_eq!(
        plan.manifest
            .fallback
            .as_ref()
            .unwrap()
            .previous_splicing
            .as_ref()
            .unwrap()
            .originals
            .len(),
        3
    );

    // 清单无法落盘时不得切换时间轴或进入清理；旧裁剪时间轴仍可验证。
    let bad_file = dir.path().join("missing-dir").join("live.split.json");
    assert!(commit_raw_fallback_switch(&bad_file, &source, plan)
        .await
        .is_err());
    assert_eq!(std::fs::read(&timeline_file).unwrap(), before_timeline);
    assert_eq!(
        timeline::Timeline::load(&source).unwrap().unwrap().cuts(),
        timeline.cuts()
    );

    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
        .await
        .unwrap();
    let switched = commit_raw_fallback_switch(&file, &source, plan)
        .await
        .unwrap();
    assert_eq!(
        switched.manifest.fallback.as_ref().unwrap().state,
        FALLBACK_STATE_APPLIED
    );
    let raw_timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    assert!(raw_timeline.cuts().is_empty());
    assert!(raw_timeline.duplicate_parts().is_empty());
    assert_eq!(raw_timeline.duration_ms(), 25_000);
    assert!(raw_timeline.has_gap());
    let saved = read_manifest(&file).unwrap();
    assert!(saved.splicing.is_none());
    assert_eq!(
        saved.fallback.as_ref().unwrap().state,
        FALLBACK_STATE_APPLIED
    );
}

#[tokio::test]
async fn fallback_raw_plan_recomputes_duration_split_and_keeps_duplicate_part() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    write_cut_fallback_fixture(&source);
    let w_secs = 1_700_000_000i64;
    for (index, secs) in [(0u32, w_secs + 10), (1, w_secs + 20), (2, w_secs + 30)] {
        let path = PathBuf::from(segment::part_name(&source, index));
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
            .unwrap();
    }
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut base = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    base.version = 5;
    base.splicing = Some(splice_receipt);
    base.split_plan = Some(ManifestSplitPlan {
        soop: false,
        on_title: false,
        max_duration_ms: Some(10_000),
        max_size: None,
        segment_secs: 60,
        title_changes: Vec::new(),
        started_at: w_secs,
    });
    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, w_secs + 30)
        .await
        .unwrap();
    assert_eq!(plan.plans.len(), 3);
    assert_eq!(
        plan.plans.iter().map(|clip| clip.media).collect::<Vec<_>>(),
        vec![
            Some((0, 10_000)),
            Some((10_000, 20_000)),
            Some((20_000, 25_000))
        ]
    );
    assert_eq!((plan.plans[0].start, plan.plans[0].end), (0, Some(1)));
    assert_eq!((plan.plans[1].start, plan.plans[1].end), (1, Some(2)));
    assert_eq!((plan.plans[2].start, plan.plans[2].end), (2, None));
    assert_eq!(plan.manifest.clips.len(), 3);
    assert_eq!(
        plan.manifest.timeline.as_ref().unwrap().clip_windows,
        vec![(0, 10_000), (10_000, 20_000), (20_000, 25_000)]
    );
    assert_eq!(plan.manifest.timeline.as_ref().unwrap().duration_ms, 25_000);
}

#[tokio::test]
async fn pending_fallback_recovery_completes_switch_merges_once_and_notifies_once() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    write_cut_only_fallback_fixture(&source);
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut base = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    base.version = 5;
    base.splicing = Some(splice_receipt);
    let file = manifest_path(&source);
    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
        .await
        .unwrap();
    assert!(plan.manifest.timeline.is_none());
    // 模拟断电在「pending 清单已写入、原片时间轴尚未替换」之间。
    write_manifest(&file, &plan.manifest).unwrap();
    assert_eq!(
        timeline::Timeline::load(&source).unwrap().unwrap().cuts(),
        timeline.cuts()
    );
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 200))
    );
    assert!(!file.exists());
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_ended"));
    assert_eq!(row.file_size, 200);
    let output_path = PathBuf::from(row.file_path.unwrap());
    assert_eq!(std::fs::read(&output_path).unwrap().len(), 200);
    assert!(timeline::Timeline::load(&source).unwrap().is_none());
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "fallback");
    assert_eq!(page.events[0].state, "done");
    assert_eq!(
        page.events[0].message.as_deref(),
        Some(NOTICE_FALLBACK_SUCCESS)
    );
    // 重复恢复不再合并、不重复登记、不重复计数提示。
    assert_eq!(recover_split_manifest(&db, &file, "s1", false).await, None);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(db.get_session("s1").unwrap().unwrap().file_size, 200);
}

#[tokio::test]
async fn pending_fallback_recovery_accepts_an_already_switched_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    write_cut_only_fallback_fixture(&source);
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut base = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    base.version = 5;
    base.splicing = Some(splice_receipt);
    let file = manifest_path(&source);
    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
        .await
        .unwrap();
    // 模拟断电在「pending 清单 + 原片时间轴已落盘、清单尚未标 applied」之间。
    write_manifest(&file, &plan.manifest).unwrap();
    plan.timeline.save_snapshot(&source).unwrap();
    assert!(timeline::Timeline::load(&source).unwrap().is_none());
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 200))
    );
    assert!(!file.exists());
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_ended"));
    assert_eq!(row.file_size, 200);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "fallback");
}

#[tokio::test]
async fn pending_fallback_recovery_rejects_tampered_originals_without_merging() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    write_cut_only_fallback_fixture(&source);
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut base = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    base.version = 5;
    base.splicing = Some(splice_receipt);
    let file = manifest_path(&source);
    let plan = prepare_raw_fallback_from_manifest(&base, &source, &timeline, 1000)
        .await
        .unwrap();
    write_manifest(&file, &plan.manifest).unwrap();
    let part1 = PathBuf::from(segment::part_name(&source, 1));
    std::fs::write(&part1, b"tampered-after-pending").unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();
    let before_manifest = std::fs::read(&file).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert_eq!(std::fs::read(&file).unwrap(), before_manifest);
    assert!(timeline::Timeline::load(&source)
        .unwrap()
        .unwrap()
        .has_splicing());
    assert!(!source.exists());
    assert!(db.get_session("s1").unwrap().unwrap().file_size == 0);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "incomplete");
    assert!(page.events[0]
        .message
        .as_deref()
        .unwrap()
        .contains("原始分片缺失或不可读"));
}

#[tokio::test]
async fn partial_cut_recovery_keeps_finished_clip_and_refuses_whole_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let second = dir.path().join("live.clip01.flv");
    write_cut_fallback_fixture(&source);
    let first_bytes = b"finished-first-clip".to_vec();
    std::fs::write(&source, &first_bytes).unwrap();
    let timeline = timeline::Timeline::load(&source).unwrap().unwrap();
    let splice_receipt = splicing::receipt_from_timeline(&source, "s1", &timeline)
        .await
        .unwrap();
    let mut first = clip("s1", &source, 0, Some(1));
    first.final_path = Some(source.display().to_string());
    first.post_state = Some("done".into());
    let second_clip = clip("s2", &second, 1, None);
    let mut manifest = fallback_test_manifest(&source, vec![first, second_clip]);
    manifest.version = 5;
    manifest.splicing = Some(splice_receipt);
    manifest.timeline = Some(ManifestTimeline {
        duration_ms: 16_000,
        clip_windows: vec![(0, 10_000), (10_000, 16_000)],
        danmaku_calibrated: false,
        tracks_ready: false,
        duration_measured: false,
    });
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();
    let before_manifest = std::fs::read(&file).unwrap();
    let before_timeline = std::fs::read(timeline::timeline_path(&source)).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert_eq!(std::fs::read(&source).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&file).unwrap(), before_manifest);
    assert_eq!(
        std::fs::read(timeline::timeline_path(&source)).unwrap(),
        before_timeline
    );
    assert!(timeline::Timeline::load(&source)
        .unwrap()
        .unwrap()
        .has_splicing());
    assert!(!second.exists());
    assert!(segment::collect_parts(&source)
        .iter()
        .all(|part| part.is_file()));
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "partial");
    assert_eq!(page.events[0].state, "partial");
    assert_eq!(
        page.events[0].message.as_deref(),
        Some(NOTICE_PARTIAL_PRESERVED)
    );
    // 重复重试只补缺：提示仍只有一条，已有成片不被覆盖或移除。
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert_eq!(std::fs::read(&source).unwrap(), first_bytes);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
}

#[tokio::test]
async fn fallback_notice_failure_keeps_manifest_and_resends_once_without_remerging() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    for index in 0..2u32 {
        std::fs::write(
            segment::part_name(&source, index),
            vec![index as u8 + 4; 120],
        )
        .unwrap();
    }
    let mut manifest = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    manifest.version = 3;
    manifest.fallback = Some(ManifestFallback {
        version: fallback_version(),
        state: FALLBACK_STATE_APPLIED.into(),
        previous_splicing: None,
        raw_timeline_sha256: String::new(),
        raw_has_sidecar: false,
    });
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();
    db.exec_batch_for_test(
        "CREATE TRIGGER reject_notice BEFORE INSERT ON task_event
         BEGIN SELECT RAISE(ABORT, 'notice failed'); END;",
    )
    .unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 240))
    );
    assert!(file.is_file(), "提示未写入时必须保留清单待补发");
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.file_size, 240);
    let output = PathBuf::from(row.file_path.unwrap());
    let rendered = std::fs::read(&output).unwrap();
    assert_eq!(rendered.len(), 240);
    db.exec_batch_for_test("DROP TRIGGER reject_notice")
        .unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 240))
    );
    assert!(!file.exists());
    assert_eq!(std::fs::read(&output).unwrap(), rendered);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "fallback");
    assert_eq!(page.events[0].state, "done");
    assert_eq!(recover_split_manifest(&db, &file, "s1", false).await, None);
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
}

#[test]
fn fallback_plan_reuses_safe_clip_identity_and_avoids_overwriting_suspicious_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let second = dir.path().join("live.clip01.flv");
    let old_first = clip("s1", &source, 0, Some(2));
    let old_second = clip("s2", &second, 2, None);
    let plans = vec![
        ClipPlan {
            start: 0,
            end: Some(2),
            reason: None,
            started_at: 100,
            ended_at: 200,
            media: None,
        },
        ClipPlan {
            start: 2,
            end: None,
            reason: Some("duration".into()),
            started_at: 200,
            ended_at: 300,
            media: None,
        },
    ];
    std::fs::write(&second, b"foreign-nonempty-file").unwrap();
    let (clips, stale) = rebuild_fallback_clips(
        &source,
        "s1",
        &[old_first.clone(), old_second.clone()],
        &plans,
    )
    .unwrap();
    assert_eq!(clips[0].id, "s1");
    assert_eq!(clips[0].output, source.display().to_string());
    assert_ne!(clips[1].id, "s2");
    assert_ne!(clips[1].output, second.display().to_string());
    assert!(Path::new(&clips[1].output)
        .metadata()
        .map_or(true, |meta| meta.len() == 0));
    assert_eq!(std::fs::read(&second).unwrap(), b"foreign-nonempty-file");
    assert!(stale.is_empty());

    // 0 字节占位可按原标识与原路径复用，额外旧零字节片段列入待清理。
    std::fs::write(&second, []).unwrap();
    let stale_zero = dir.path().join("live.clip02.flv");
    std::fs::write(&stale_zero, []).unwrap();
    let old_third = clip("s3", &stale_zero, 2, None);
    let (clips, stale) =
        rebuild_fallback_clips(&source, "s1", &[old_first, old_second, old_third], &plans).unwrap();
    assert_eq!(clips[1].id, "s2");
    assert_eq!(clips[1].output, second.display().to_string());
    assert_eq!(stale, vec![stale_zero]);
}

#[test]
fn finalize_notices_have_stable_types_and_chinese_english_messages() {
    assert_eq!(
        finalize_notice_message(FinalizeNoticeKind::FallbackSuccess, true, None),
        "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。"
    );
    assert_eq!(
        finalize_notice_message(FinalizeNoticeKind::Partial, true, None),
        "部分录像已保存，剩余片段尚未合并。原始分片已保留。"
    );
    assert_eq!(
        finalize_notice_message(
            FinalizeNoticeKind::MergeFailed,
            true,
            Some(REASON_DISK_FULL)
        ),
        "录像尚未合并，原始分片已保留。磁盘空间不足，请清理磁盘后重试。"
    );
    let missing = finalize_notice_message(
        FinalizeNoticeKind::MergeFailed,
        false,
        Some(REASON_MERGE_FAILED),
    );
    assert!(missing.starts_with("录像尚未合并，原始分片缺失或不可读。"));
    assert!(!missing.contains("原始分片已保留"));
    assert_eq!(
        crate::i18n::translate_to_english(NOTICE_FALLBACK_SUCCESS),
        "Recording saved. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects."
    );
    assert_eq!(
        crate::i18n::translate_to_english(NOTICE_PARTIAL_PRESERVED),
        "Some clips were saved, but the remaining segments have not been merged. The original segments were kept."
    );
    assert_eq!(
        crate::i18n::translate_to_english(&format!(
            "{NOTICE_MERGE_FAILED_PRESERVED}{REASON_DISK_FULL}"
        )),
        "The recording has not been merged. The original segments were kept. Not enough disk space. Free up space and try again."
    );
    assert_eq!(FinalizeNoticeKind::FallbackSuccess.stage(), "fallback");
    assert_eq!(FinalizeNoticeKind::Partial.stage(), "partial");
    assert_eq!(FinalizeNoticeKind::MergeFailed.stage(), "incomplete");
}

/// 模拟交接提交后崩溃。重启时按采集结束时间恢复第一场，后台恢复与新场录制并行。
#[tokio::test]
async fn closed_capture_recovers_once_without_touching_the_next_writer() {
    for with_manifest in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("one.flv");
        let second = dir.path().join("two.flv");
        let db_file = dir.path().join("history.db");
        {
            let db = Db::open(&db_file).unwrap();
            seed_recovery_session(&db, &first);
            std::fs::write(&first, [1; 210]).unwrap();
            db.mark_capture_closed("r1", "s1", 135).unwrap();
            if with_manifest {
                let file = manifest_path(&first);
                let mut finished = clip("s1", &first, 0, None);
                finished.ended_at = 135;
                write_manifest(&file, &receipt(&first, vec![finished])).unwrap();
                db.set_split_manifest("s1", file.to_str()).unwrap();
            }
        }
        let db = Db::open(&db_file).unwrap();
        assert!(db.recording_sessions().unwrap().is_empty());
        let deferred = reap_orphans(&db).unwrap();
        assert!(deferred.is_empty());
        assert_eq!(db.close_orphan_sessions(&deferred).unwrap(), 1);
        let first_row = db.get_session("s1").unwrap().unwrap();
        assert_eq!(first_row.ended_at, Some(135));
        assert!(!db.room_has_unclosed_recording("r1", None).unwrap());
        db.exec_batch_for_test(&format!(
            "INSERT INTO record_session(id, room_id, started_at, status, file_path)
             VALUES('s2', 'r1', 136, 'recording', '{}')",
            second.display()
        ))
        .unwrap();
        let part = segment::part_name(&second, 0);
        std::fs::write(&part, [2; 321]).unwrap();
        assert_eq!(recover_parts(&db, &deferred).await, (1, 210));
        assert_eq!(recover_parts(&db, &deferred).await, (0, 0));
        assert_eq!(db.get_session("s1").unwrap().unwrap().ended_at, Some(135));
        assert_eq!(db.get_session("s2").unwrap().unwrap().status, "recording");
        assert!(db.room_has_unclosed_recording("r1", None).unwrap());
        assert_eq!(std::fs::read(&part).unwrap(), [2; 321]);
        assert_eq!(std::fs::read(&first).unwrap(), [1; 210]);
    }
}

#[test]
fn restart_uses_only_matching_capture_receipts_after_process_verification() {
    for (matches, unknown_pid) in [(true, false), (false, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.flv");
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &path);
        let receipt = capture_close_evidence_path(&path);
        let evidence = CaptureCloseEvidence {
            version: 1,
            room_id: "r1".into(),
            session_id: if matches { "s1" } else { "other" }.into(),
            closed_at: 135,
            file_path: path.display().to_string(),
        };
        std::fs::write(&receipt, serde_json::to_vec(&evidence).unwrap()).unwrap();
        if unknown_pid {
            std::fs::write(pid_file(&path), "unknown").unwrap();
        }
        let deferred = reap_orphans(&db).unwrap();
        assert_eq!(deferred.contains("s1"), unknown_pid);
        let restored = matches && !unknown_pid;
        assert_eq!(db.capture_closed_at("s1").unwrap(), restored.then_some(135));
        assert_eq!(receipt.exists(), !restored);
    }
}

#[tokio::test]
async fn unknown_and_inconsistent_repair_versions_keep_the_files_and_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("unrecognized.flv");
    let part = PathBuf::from(segment::part_name(&source, 0));
    std::fs::write(&part, b"original").unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    let file = manifest_path(&source);
    for version in [0, 6, 7, 255] {
        let mut receipt = receipt(&source, vec![clip("s1", &source, 0, None)]);
        receipt.version = version;
        receipt.completed = true;
        write_manifest(&file, &receipt).unwrap();
        let before = std::fs::read(&file).unwrap();
        assert!(split_manifest_needs_recovery(&file));
        assert!(recover_split_manifest(&db, &file, "s1", false)
            .await
            .is_none());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert_eq!(std::fs::read(&part).unwrap(), b"original");
    }
}

#[tokio::test]
async fn chat_protected_recovery_reports_classification_without_legacy_warning() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("huya.flv");
    for index in 0..2u32 {
        std::fs::write(
            segment::part_name(&source, index),
            vec![index as u8 + 7; 120],
        )
        .unwrap();
    }
    let mut manifest = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    manifest.version = 3;
    manifest.suspected_overlap = true;
    manifest.retained = Some(crate::db::RetainedCounts::from_parts(1, 0, 0, 0));
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();
    assert!(!internal_finalize::legacy_overlap_warning(&manifest));

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 240))
    );
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "fallback");
    assert_eq!(
        page.events[0].message.as_deref(),
        Some("录像已保存。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。")
    );
    let mut obj = serde_json::Map::new();
    db.annotate_delivery("s1", &mut obj).unwrap();
    assert_eq!(obj.get("retainedJoins"), Some(&serde_json::json!(1)));
    assert_eq!(obj.get("retainedChat"), Some(&serde_json::json!(1)));
    assert_eq!(obj.get("retainedOverlap"), Some(&serde_json::json!(0)));
    assert_eq!(obj.get("retainedCut"), Some(&serde_json::json!(0)));
}

#[tokio::test]
async fn legacy_suspected_overlap_recovery_keeps_generic_warning_without_chat_label() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("legacy.flv");
    std::fs::write(segment::part_name(&source, 0), vec![9u8; 100]).unwrap();
    let mut manifest = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    manifest.version = 3;
    manifest.suspected_overlap = true;
    manifest.retained = None;
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();
    assert!(internal_finalize::legacy_overlap_warning(&manifest));

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 100))
    );
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(
        page.events[0].message.as_deref(),
        Some("录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。")
    );
    let mut obj = serde_json::Map::new();
    db.annotate_delivery("s1", &mut obj).unwrap();
    assert!(!obj.contains_key("retainedJoins"));
    assert!(!obj.contains_key("retainedChat"));
}

#[tokio::test]
async fn internal_unverified_and_chat_retained_keep_distinct_counts_and_notices() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("mixed.flv");
    std::fs::write(segment::part_name(&source, 0), vec![3u8; 100]).unwrap();
    let mut manifest = fallback_test_manifest(&source, vec![clip("s1", &source, 0, None)]);
    manifest.version = 6;
    manifest.suspected_overlap = true;
    manifest.retained = Some(crate::db::RetainedCounts::from_parts(1, 0, 0, 0));
    manifest.internal_summary = Some(internal_finalize::InternalRepairSummary {
        protected_unverified: 1,
        ..Default::default()
    });
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 100))
    );
    let page = db
        .task_event_page(&["session:s1".into()], None, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].stage, "internal_repair");
    assert_eq!(
        page.events[0].message.as_deref(),
        Some("录像已保存。有 1 处未能核对弹幕归档，保留了重复内容。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。")
    );
    let mut obj = serde_json::Map::new();
    db.annotate_delivery("s1", &mut obj).unwrap();
    assert_eq!(obj.get("retainedJoins"), Some(&serde_json::json!(2)));
    assert_eq!(obj.get("retainedChat"), Some(&serde_json::json!(1)));
    assert_eq!(obj.get("retainedOverlap"), Some(&serde_json::json!(0)));
    assert_eq!(obj.get("retainedCut"), Some(&serde_json::json!(0)));
}

fn mark_finalize_failed(db: &Db, id: &str, output: &Path, bytes: &[u8], error: &str) {
    std::fs::write(output, bytes).unwrap();
    db.finish_session_with_post_and_video(
        id,
        "failed",
        "finalize_failed",
        500,
        &output.display().to_string(),
        bytes.len() as i64,
        Some(&output.display().to_string()),
        "source",
        "done",
        false,
        None,
        None,
        0,
        Some(error),
        Some(1000),
        None,
        true,
    )
    .unwrap();
}

#[tokio::test]
async fn pure_finalize_failure_recovery_converges_only_after_manifest_consumed() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(
        &db,
        "s1",
        &source,
        b"recovered-media",
        "检查中止或分片发生变化，已保留原件等待重试",
    );
    db.exec_batch_for_test(
        "INSERT INTO task_history
            (id, kind, title, state, percent, stage, message, session_id, room_id, started_at, finished_at)
         VALUES ('job:finalize:s1','finalize','live.flv','failed',0,'finalize',
                 '检查中止或分片发生变化，已保留原件等待重试','s1','r1',100,400);",
    )
    .unwrap();
    let mut failed_clip = clip("s1", &source, 0, None);
    failed_clip.final_path = Some(source.display().to_string());
    failed_clip.post_state = Some("done".into());
    let mut manifest = receipt(&source, vec![failed_clip]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("检查中止或分片发生变化，已保留原件等待重试".into());
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 15))
    );
    assert!(!file.exists());
    assert!(db.split_manifest_for("s1").unwrap().is_none());
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    assert_eq!(row.post_error, None);
    assert_eq!(row.post_state, "done");
    assert_eq!(row.file_size, 15);
    assert_eq!(
        row.file_path.as_deref(),
        Some(source.display().to_string().as_str())
    );
    let files = db.media_files("s1").unwrap();
    let main = files.iter().find(|file| file.role == "main").unwrap();
    assert_eq!(main.path, source.display().to_string());
    assert_eq!(main.state, "present");
    assert_eq!(main.size, 15);
    assert!(main.exists);
    let room = db.get_room("r1").unwrap().unwrap();
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert_eq!(
        room.last_session_reason.as_deref(),
        Some("stream_interrupted")
    );
    assert_eq!(room.last_session_file_size, 15);
    // 历史失败任务保留作证据，但当前场次已不再失败。
    let history = db.task_history(10).unwrap();
    assert!(history.iter().any(|task| {
        task.id == "job:finalize:s1" && task.state == "failed" && task.percent == 0
    }));
    // 再次启动或重复恢复幂等，不重复改写、不删除媒体。
    assert_eq!(recover_split_manifest(&db, &file, "s1", false).await, None);
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let again = db.get_session("s1").unwrap().unwrap();
    assert_eq!(again.status, "finished");
    assert_eq!(again.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(again.file_size, 15);
}

#[tokio::test]
async fn reconcile_uses_db_evidence_when_rebuilt_manifest_clip_post_state_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("rebuilt.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"done-output", "旧收尾错误");
    // 模拟 recover_terminal_session 重建但片段后处理字段/路径尚未写入的清单。
    let rebuilt_clip = clip("s1", &source, 0, None);
    assert!(rebuilt_clip.post_state.is_none() && rebuilt_clip.final_path.is_none());
    let mut manifest = receipt(&source, vec![rebuilt_clip]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("旧收尾错误".into());
    assert_eq!(
        reconcile_recovered_finalize_manifest(&db, &manifest)
            .await
            .unwrap(),
        1
    );
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    assert_eq!(row.post_error, None);
    assert_eq!(row.file_size, 11);

    // 数据库行仍为后处理失败或主文件缺失时保持负例。
    for (case, remove_file) in [("post_failed", false), ("missing_file", true)] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("negative.flv");
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &source);
        std::fs::write(&source, b"complete-output").unwrap();
        db.finish_session_with_post_and_video(
            "s1",
            "failed",
            "finalize_failed",
            500,
            &source.display().to_string(),
            15,
            Some(&source.display().to_string()),
            "source",
            if case == "post_failed" {
                "failed"
            } else {
                "done"
            },
            false,
            (case == "post_failed").then_some("后处理失败"),
            None,
            0,
            Some("旧收尾错误"),
            Some(1000),
            None,
            true,
        )
        .unwrap();
        if remove_file {
            std::fs::remove_file(&source).unwrap();
        }
        let rebuilt_clip = clip("s1", &source, 0, None);
        let mut manifest = receipt(&source, vec![rebuilt_clip]);
        manifest.status = "failed".into();
        manifest.reason = "finalize_failed".into();
        manifest.error = Some("旧收尾错误".into());
        assert_eq!(
            reconcile_recovered_finalize_manifest(&db, &manifest)
                .await
                .unwrap(),
            0,
            "{case}"
        );
        let row = db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.status, "failed", "{case}");
        assert_eq!(row.reason.as_deref(), Some("finalize_failed"), "{case}");
        assert_eq!(row.error.as_deref(), Some("旧收尾错误"), "{case}");
    }

    // 清单片段明确记录后处理失败时也不得借 DB 行完成态误清。
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("manifest-post-failed.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"done-output", "旧收尾错误");
    let mut failed_clip = clip("s1", &source, 0, None);
    failed_clip.post_state = Some("failed".into());
    let mut manifest = receipt(&source, vec![failed_clip]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("旧收尾错误".into());
    assert_eq!(
        reconcile_recovered_finalize_manifest(&db, &manifest)
            .await
            .unwrap(),
        0
    );
    assert_eq!(db.get_session("s1").unwrap().unwrap().status, "failed");
}

#[tokio::test]
async fn finalize_convergence_preserves_independent_burn_failure() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("burn.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"complete-output", "收尾中止");
    db.exec_batch_for_test(
        "UPDATE record_session SET burn_state='failed', burn_error='烧录失败' WHERE id='s1';",
    )
    .unwrap();
    let mut done = clip("s1", &source, 0, None);
    done.final_path = Some(source.display().to_string());
    done.post_state = Some("done".into());
    let mut manifest = receipt(&source, vec![done]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("收尾中止".into());
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 15))
    );
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    assert_eq!(row.post_error, None);
    assert_eq!(row.burn_state, "failed");
    assert_eq!(row.burn_error.as_deref(), Some("烧录失败"));
}

#[tokio::test]
async fn completed_manifest_branch_converges_stale_finalize_failure() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("done.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"complete-output", "收尾中止");
    let mut done = clip("s1", &source, 0, None);
    done.final_path = Some(source.display().to_string());
    done.post_state = Some("done".into());
    let mut manifest = receipt(&source, vec![done]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("收尾中止".into());
    manifest.completed = true;
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();

    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert!(!file.exists());
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    assert_eq!(row.post_error, None);
}

#[tokio::test]
async fn partial_finalize_recovery_keeps_failed_until_retry_completes_every_clip() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("live.flv");
    let second = dir.path().join("live.clip01.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &first);
    mark_finalize_failed(&db, "s1", &first, b"first-clip", "收尾中止");
    seed_recovery_session_with_id(&db, &second, "s2");
    db.set_session_group("s1", "s1", 0, None).unwrap();
    db.set_session_group("s2", "s1", 1, None).unwrap();
    db.finish_session_with_post_and_video(
        "s2",
        "failed",
        "finalize_failed",
        500,
        &second.display().to_string(),
        0,
        Some(&second.display().to_string()),
        "source",
        "done",
        false,
        None,
        None,
        0,
        Some("收尾中止"),
        Some(1000),
        None,
        true,
    )
    .unwrap();
    let mut second_clip = clip("s2", &second, 1, None);
    second_clip.final_path = Some(second.display().to_string());
    second_clip.post_state = Some("done".into());
    let mut first_clip = clip("s1", &first, 0, Some(1));
    first_clip.final_path = Some(first.display().to_string());
    first_clip.post_state = Some("done".into());
    let mut manifest = receipt(&first, vec![first_clip, second_clip]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("收尾中止".into());
    let file = manifest_path(&first);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();

    // 第二段尚缺文件：只恢复第一段，不提前纠正整组。
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 10))
    );
    assert!(file.is_file());
    assert!(db.split_manifest_for("s1").unwrap().is_some());
    let first_row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(first_row.status, "failed");
    assert_eq!(first_row.reason.as_deref(), Some("finalize_failed"));
    assert_eq!(first_row.error.as_deref(), Some("收尾中止"));
    let second_row = db.get_session("s2").unwrap().unwrap();
    assert_eq!(second_row.status, "failed");
    assert_eq!(second_row.reason.as_deref(), Some("finalize_failed"));

    std::fs::write(&second, b"second-clip").unwrap();
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((2, 21))
    );
    assert!(!file.exists());
    for (id, expected_size) in [("s1", 10), ("s2", 11)] {
        let row = db.get_session(id).unwrap().unwrap();
        assert_eq!(row.status, "finished", "{id}");
        assert_eq!(row.reason.as_deref(), Some("stream_interrupted"), "{id}");
        assert_eq!(row.error, None, "{id}");
        assert_eq!(row.post_error, None, "{id}");
        assert_eq!(row.file_size, expected_size, "{id}");
        assert_eq!(row.group_id.as_deref(), Some("s1"), "{id}");
    }
    let room = db.get_room("r1").unwrap().unwrap();
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert_eq!(
        room.last_session_reason.as_deref(),
        Some("stream_interrupted")
    );
    assert_eq!(room.last_session_file_size, 21);
}

#[tokio::test]
async fn recovery_preserves_aborted_and_capture_failure_negatives() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    std::fs::write(&source, b"valid-output").unwrap();
    for (status, reason, error) in [
        ("aborted", "disk_full", Some("磁盘空间不足，录制已中断")),
        ("aborted", "disk_lost", None),
        ("failed", "stalled", Some("直播流长时间没有数据")),
        ("failed", "error", Some("ffmpeg 异常退出：exit 1")),
    ] {
        db.finish_session_with_post_and_video(
            "s1",
            status,
            reason,
            500,
            &source.display().to_string(),
            12,
            Some(&source.display().to_string()),
            "source",
            "done",
            false,
            None,
            None,
            0,
            error,
            Some(1000),
            None,
            true,
        )
        .unwrap();
        let mut done = clip("s1", &source, 0, None);
        done.final_path = Some(source.display().to_string());
        done.post_state = Some("done".into());
        let mut manifest = receipt(&source, vec![done]);
        manifest.status = status.into();
        manifest.reason = reason.into();
        manifest.error = error.map(str::to_string);
        let file = manifest_path(&source);
        write_manifest(&file, &manifest).unwrap();
        db.set_split_manifest("s1", file.to_str()).unwrap();
        assert_eq!(
            recover_split_manifest(&db, &file, "s1", false).await,
            Some((1, 12))
        );
        let row = db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.status, status, "{reason}");
        assert_eq!(row.reason.as_deref(), Some(reason), "{reason}");
        assert_eq!(row.post_state, "done", "{reason}");
        assert_eq!(
            row.error.as_deref(),
            error,
            "真实采集/磁盘失败原因不得被恢复流程清除: {reason}"
        );
        let room = db.get_room("r1").unwrap().unwrap();
        assert_eq!(room.last_session_status.as_deref(), Some(status));
        assert_eq!(room.last_session_reason.as_deref(), Some(reason));
    }
}

#[tokio::test]
async fn recovery_does_not_converge_missing_output_or_independent_post_failure() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("live.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"complete-output", "收尾中止");
    // 成品文件被删除：清单不能消费，场次保持失败与清单待重试。
    std::fs::remove_file(&source).unwrap();
    let mut missing = clip("s1", &source, 0, None);
    missing.final_path = Some(source.display().to_string());
    missing.post_state = Some("done".into());
    let mut manifest = receipt(&source, vec![missing]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("收尾中止".into());
    let file = manifest_path(&source);
    write_manifest(&file, &manifest).unwrap();
    db.set_split_manifest("s1", file.to_str()).unwrap();
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((0, 0))
    );
    assert!(file.is_file());
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.reason.as_deref(), Some("finalize_failed"));
    assert_eq!(row.error.as_deref(), Some("收尾中止"));

    // 后处理独立失败：即使成片存在也不得把场次改为恢复成功。
    std::fs::write(&source, b"complete-output").unwrap();
    let mut post_failed = clip("s1", &source, 0, None);
    post_failed.final_path = Some(source.display().to_string());
    post_failed.post_state = Some("failed".into());
    post_failed.post_error = Some("后处理失败".into());
    manifest.clips = vec![post_failed];
    write_manifest(&file, &manifest).unwrap();
    assert_eq!(
        recover_split_manifest(&db, &file, "s1", false).await,
        Some((1, 15))
    );
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.reason.as_deref(), Some("finalize_failed"));
    assert_eq!(row.post_state, "failed");
    assert_eq!(row.post_error.as_deref(), Some("后处理失败"));
    assert_eq!(row.error.as_deref(), Some("收尾中止"));
    // 旧清单只复用原成品，没有重跑后处理，不能把历史失败时间刷新为恢复时间。
    assert!(db.task_history(10).unwrap().is_empty());
}

#[tokio::test]
async fn legacy_recovered_finalize_rows_converge_group_wide_on_restart_and_stay_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("old.flv");
    let second = dir.path().join("old.clip01.flv");
    let dbfile = dir.path().join("app.db");
    {
        let db = Db::open(&dbfile).unwrap();
        seed_recovery_session(&db, &first);
        db.set_session_group("s1", "s1", 0, None).unwrap();
        seed_recovery_session_with_id(&db, &second, "s2");
        db.set_session_group("s2", "s1", 1, None).unwrap();
        mark_finalize_failed(
            &db,
            "s1",
            &first,
            b"old-first",
            "检查中止或分片发生变化，已保留原件等待重试",
        );
        mark_finalize_failed(
            &db,
            "s2",
            &second,
            b"old-second",
            "检查中止或分片发生变化，已保留原件等待重试",
        );
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
        for (id, size) in [("s1", 9), ("s2", 10)] {
            let row = db.get_session(id).unwrap().unwrap();
            assert_eq!(row.status, "finished", "{id}");
            assert_eq!(row.reason.as_deref(), Some("stream_interrupted"), "{id}");
            assert_eq!(row.error, None, "{id}");
            assert_eq!(row.post_error, None, "{id}");
            assert_eq!(row.file_size, size, "{id}");
            assert_eq!(row.group_id.as_deref(), Some("s1"), "{id}");
            let files = db.media_files(id).unwrap();
            assert!(files
                .iter()
                .any(|file| file.role == "main" && file.state == "present" && file.size == size));
        }
        let room = db.get_room("r1").unwrap().unwrap();
        assert_eq!(room.last_session_status.as_deref(), Some("finished"));
        assert_eq!(
            room.last_session_reason.as_deref(),
            Some("stream_interrupted")
        );
        assert_eq!(room.last_session_file_size, 19);
    }
    // 模拟再次启动：旧库已无待修正失败行，重复扫描不改变结果或媒体。
    let db = Db::open(&dbfile).unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(std::fs::read(&first).unwrap(), b"old-first");
}

#[tokio::test]
async fn legacy_convergence_preserves_missing_mismatched_and_group_failure_negatives() {
    // 缺失成片、尺寸不符、媒体未登记、同组另一片段失败都不得修正。
    for case in [
        "missing_file",
        "size_mismatch",
        "media_missing",
        "group_other_failed",
        "group_media_missing",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("old.flv");
        let second = dir.path().join("old.clip01.flv");
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &first);
        db.set_session_group("s1", "s1", 0, None).unwrap();
        mark_finalize_failed(&db, "s1", &first, b"old-first", "旧收尾失败");
        match case {
            "missing_file" => std::fs::remove_file(&first).unwrap(),
            "size_mismatch" => std::fs::write(&first, b"short").unwrap(),
            "media_missing" => {
                db.exec_batch_for_test("DELETE FROM media_file WHERE session_id='s1';")
                    .unwrap();
            }
            "group_other_failed" => {
                seed_recovery_session_with_id(&db, &second, "s2");
                db.set_session_group("s2", "s1", 1, None).unwrap();
                std::fs::write(&second, b"second-ok").unwrap();
                db.finish_session_with_post_and_video(
                    "s2",
                    "failed",
                    "finalize_failed",
                    500,
                    &second.display().to_string(),
                    9,
                    Some(&second.display().to_string()),
                    "source",
                    "failed",
                    false,
                    Some("后处理失败"),
                    None,
                    0,
                    Some("旧收尾失败"),
                    Some(1000),
                    None,
                    true,
                )
                .unwrap();
            }
            "group_media_missing" => {
                seed_recovery_session_with_id(&db, &second, "s2");
                db.set_session_group("s2", "s1", 1, None).unwrap();
                mark_finalize_failed(&db, "s2", &second, b"second-ok", "旧收尾失败");
                db.exec_batch_for_test("DELETE FROM media_file WHERE session_id='s2';")
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            recover_parts(&db, &Default::default()).await,
            (0, 0),
            "{case}"
        );
        let row = db.get_session("s1").unwrap().unwrap();
        assert_eq!(row.status, "failed", "{case}");
        assert_eq!(row.reason.as_deref(), Some("finalize_failed"), "{case}");
        assert_eq!(row.error.as_deref(), Some("旧收尾失败"), "{case}");
        assert_eq!(row.post_state, "done", "{case}");
        if matches!(case, "group_other_failed" | "group_media_missing") {
            let other = db.get_session("s2").unwrap().unwrap();
            assert_eq!(other.status, "failed", "{case}");
            assert_eq!(other.reason.as_deref(), Some("finalize_failed"), "{case}");
            if case == "group_other_failed" {
                assert_eq!(other.post_state, "failed");
            }
        }
        let room = db.get_room("r1").unwrap().unwrap();
        assert_eq!(
            room.last_session_status.as_deref(),
            Some("failed"),
            "{case}"
        );
        assert_eq!(
            room.last_session_reason.as_deref(),
            Some("finalize_failed"),
            "{case}"
        );
    }
}

async fn generate_test_part(source: &Path) -> PathBuf {
    let part = PathBuf::from(segment::part_name(source, 0));
    let status = tokio::process::Command::new(crate::ffmpeg::binary())
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=10:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-f",
            "mpegts",
        ])
        .arg(&part)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "需要 ffmpeg 生成测试分片");
    part
}

#[tokio::test]
async fn real_empty_flv_with_part_recovers_to_valid_media_and_converges() {
    // 本机无 FFmpeg/ffprobe 时跳过真实媒体夹具；CI 与双端验收环境有 mock/真实工具。
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("mac-windows.flv");
    let part = generate_test_part(&source).await;
    std::fs::write(&source, b"").unwrap();
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    db.finish_session_with_post_and_video(
        "s1",
        "failed",
        "finalize_failed",
        500,
        &source.display().to_string(),
        0,
        Some(&source.display().to_string()),
        "source",
        "failed",
        false,
        Some("检查中止或分片发生变化，已保留原件等待重试"),
        None,
        0,
        Some("检查中止或分片发生变化，已保留原件等待重试"),
        None,
        None,
        true,
    )
    .unwrap();
    db.exec_batch_for_test(
        "INSERT INTO task_history
            (id, kind, title, state, percent, stage, message, session_id, room_id, started_at, finished_at)
         VALUES ('job:finalize-real','finalize','mac-windows.flv','failed',0,'finalize',
                 '检查中止或分片发生变化，已保留原件等待重试','s1','r1',100,400);",
    )
    .unwrap();
    let (count, bytes) = recover_parts(&db, &Default::default()).await;
    assert_eq!(count, 1);
    assert!(bytes > 1000, "有效成片字节数: {bytes}");
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    assert_eq!(row.post_error, None);
    assert_eq!(row.post_state, "done");
    assert_eq!(row.file_size, bytes as i64);
    assert!(Path::new(row.file_path.as_deref().unwrap()).is_file());
    assert!(!part.exists());
    assert!(db.split_manifest_for("s1").unwrap().is_none());
    let (duration_ms, size) =
        crate::post::probe_media_duration_and_size(Path::new(row.file_path.as_deref().unwrap()))
            .await;
    assert!(duration_ms.unwrap_or(0) > 0, "恢复成片必须可测时长且有效");
    assert_eq!(size, Some((160, 90)));
    let room = db.get_room("r1").unwrap().unwrap();
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert_eq!(
        room.last_session_reason.as_deref(),
        Some("stream_interrupted")
    );
    assert_eq!(room.last_session_file_size, bytes as i64);
    let history = db.task_history(10).unwrap();
    assert!(history
        .iter()
        .any(|task| task.id == "job:finalize-real" && task.state == "failed"));
    // 再次启动不重复恢复或改写。
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let again = db.get_session("s1").unwrap().unwrap();
    assert_eq!(again.status, "finished");
    assert_eq!(again.file_size, bytes as i64);
}

fn failed_receipt(source: &Path) -> SplitManifest {
    let mut item = clip("s1", source, 0, None);
    item.final_path = Some(item.path.clone());
    item.post_state = Some("done".into());
    let mut manifest = receipt(source, vec![item]);
    manifest.status = "failed".into();
    manifest.reason = "finalize_failed".into();
    manifest.error = Some("收尾中止".into());
    manifest
}

fn store_receipt(db: &Db, manifest: &SplitManifest) {
    let file = manifest_path(Path::new(&manifest.source));
    write_manifest(&file, manifest).unwrap();
    db.set_split_manifest(&manifest.session_id, file.to_str())
        .unwrap();
}

fn set_auto_track(db: &Db, source: &Path) {
    let track = source.with_extension("jsonl");
    std::fs::write(&track, b"{\"t\":300,\"c\":\"first\"}\n").unwrap();
    db.set_clip_track("s1", track.to_str(), 1).unwrap();
    db.exec_batch_for_test("UPDATE record_session SET auto_ass=1 WHERE id='s1'")
        .unwrap();
}

#[tokio::test]
async fn finalize_regression_retry_after_real_merge_and_custom_failure() {
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("retry.flv");
    let part = generate_test_part(&source).await;
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"", "收尾中止");
    set_auto_track(&db, &source);
    let now = crate::db::now_ts();
    db.exec_batch_for_test(&format!(
        "INSERT INTO task_history
         (id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
         VALUES ('job:finalize','finalize','retry','failed',0,'finalize','收尾中止','s1','r1',{now},{now});"
    )).unwrap();
    let mut manifest = failed_receipt(&source);
    manifest.clips[0] = clip("s1", &source, 0, None);
    manifest.post.mode = "custom".into();
    manifest.post.custom_command = "-i {input} -c:v unknown_encoder_for_test {output}".into();
    store_receipt(&db, &manifest);
    assert_eq!(recover_parts(&db, &Default::default()).await.0, 1);
    assert!(!part.exists() && !manifest_path(&source).exists());
    assert!(db.split_manifest_for("s1").unwrap().is_none());
    let failed = db.get_session("s1").unwrap().unwrap();
    assert_eq!(failed.post_state, "failed");
    assert!(failed.post_error.is_some());
    assert_eq!(failed.reason.as_deref(), Some("finalize_failed"));
    assert!(!source.with_extension("ass").exists());
    let src = Path::new(failed.source_path.as_deref().unwrap());
    crate::post::validate_media(src).await.unwrap();
    let cfg = crate::post::PostConfig {
        mode: "custom".into(),
        ..Default::default()
    };
    let outcome = crate::post::run_manual_for_test(
        db.clone(),
        "s1",
        src,
        &cfg,
        crate::post::ManualPost::Retry,
    )
    .await;
    assert_eq!(outcome.state, "done", "{outcome:?}");
    assert_ne!(outcome.path, src);
    crate::post::validate_media(&outcome.path).await.unwrap();
    let row = db.get_session("s1").unwrap().unwrap();
    assert_eq!(row.file_path.as_deref(), outcome.path.to_str());
    assert_eq!(row.post_state, "done");
    assert_eq!(row.post_error, None);
    eprintln!(
        "合并、后处理失败、重试成功后状态 {} / {:?}，成品 {} 字节",
        row.status, row.reason, row.file_size
    );
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(row.error, None);
    let room = db.get_room("r1").unwrap().unwrap();
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert_eq!(room.last_session_file_size, outcome.size);
    let recorder = Recorder::new(db.clone(), dir.path().to_owned(), None);
    let center = crate::task_center::build(
        &db,
        &recorder,
        &crate::jobs::Jobs::new(),
        &Default::default(),
        Some("ffmpeg"),
        10,
    )
    .unwrap();
    assert_eq!(center.history[0].state, "done");
    assert_eq!(center.summary.failed, 0);
    assert!(center
        .incidents
        .iter()
        .all(|item| item.room_id.as_deref() != Some("r1")));
    assert_eq!(db.task_history(10).unwrap()[0].state, "failed");
    assert!(source.with_extension("ass").is_file());
}

fn seed_upgrade_group(db: &Db, source: &Path) {
    let first = source.with_file_name("first.flv");
    seed_recovery_session_with_id(db, &first, "s0");
    mark_finalize_failed(db, "s0", &first, b"first", "old");
    db.set_session_group("s0", "s0", 0, None).unwrap();
    db.exec_batch_for_test(
        "UPDATE record_session SET status='finished',reason='quality_upgrade',error=NULL,started_at=10,ended_at=100 WHERE id='s0';"
    ).unwrap();
    seed_recovery_session(db, source);
    db.set_session_group("s1", "s0", 1, Some("quality_upgrade"))
        .unwrap();
    mark_finalize_failed(db, "s1", source, b"tail", "收尾中止");
}

#[tokio::test]
async fn finalize_regression_legacy_upgrade_preserves_finished_member() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("tail.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_upgrade_group(&db, &source);
    db.exec_batch_for_test(
        "CREATE TRIGGER keep_first BEFORE UPDATE ON record_session WHEN OLD.id='s0'
         BEGIN SELECT RAISE(FAIL,'finished member rewritten'); END;",
    )
    .unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let first = db.get_session("s0").unwrap().unwrap();
    assert_eq!(first.reason.as_deref(), Some("quality_upgrade"));
    let tail = db.get_session("s1").unwrap().unwrap();
    assert_eq!(tail.status, "finished");
    assert_eq!(tail.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(tail.clip_index, 1);
    let room = db.get_room("r1").unwrap().unwrap();
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert_eq!(room.last_session_file_size, 9);
}

#[tokio::test]
async fn finalize_regression_check_finished_sibling_before_manifest_convergence() {
    for fault in [
        "missing",
        "mismatch",
        "unregistered",
        "post",
        "manifest",
        "disk",
        "pending",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tail.flv");
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_upgrade_group(&db, &source);
        set_auto_track(&db, &source);
        let first = dir.path().join("first.flv");
        match fault {
            "missing" => std::fs::remove_file(&first).unwrap(),
            "mismatch" => std::fs::write(&first, b"shorter").unwrap(),
            "unregistered" => db
                .exec_batch_for_test("DELETE FROM media_file WHERE session_id='s0'")
                .unwrap(),
            "post" => db
                .exec_batch_for_test(
                    "UPDATE record_session SET post_state='cancelled' WHERE id='s0'",
                )
                .unwrap(),
            "manifest" => db
                .set_split_manifest("s0", Some("pending.split.json"))
                .unwrap(),
            "disk" => db
                .exec_batch_for_test(
                    "UPDATE record_session SET status='aborted',reason='disk_full' WHERE id='s0'",
                )
                .unwrap(),
            "pending" => db
                .exec_batch_for_test(
                    "INSERT INTO post_output_receipt(session_id,receipt) VALUES('s0','{}')",
                )
                .unwrap(),
            _ => unreachable!(),
        }
        store_receipt(&db, &failed_receipt(&source));
        let lease = acquire_finalize_retry(&manifest_path(&source).to_string_lossy()).unwrap();
        retry_finalize_with_lease(&db, "s1", lease).await.unwrap();
        assert_eq!(
            db.get_session("s1").unwrap().unwrap().status,
            "failed",
            "{fault}"
        );
        assert!(!source.with_extension("ass").exists(), "{fault}");
        assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
        assert_eq!(
            db.get_session("s1").unwrap().unwrap().status,
            "failed",
            "{fault}"
        );
    }
}

#[tokio::test]
async fn finalize_regression_source_retry_waits_for_last_group_member() {
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("tail.ts");
    let first = dir.path().join("first.flv");
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_upgrade_group(&db, &source);
    set_auto_track(&db, &source);
    db.exec_batch_for_test(
        "UPDATE record_session SET post_state='cancelled',post_error='cancelled';",
    )
    .unwrap();
    let part = generate_test_part(&source).await;
    let media = std::fs::read(part).unwrap();
    for (id, path) in [("s1", &source), ("s0", &first)] {
        std::fs::write(path, &media).unwrap();
        let outcome = crate::post::run_manual_for_test(
            db.clone(),
            id,
            path,
            &Default::default(),
            crate::post::ManualPost::Retry,
        )
        .await;
        assert_eq!(outcome.state, "done", "{outcome:?}");
        assert_eq!(outcome.path, *path);
        assert!(!outcome.published);
        let row = db.get_session("s1").unwrap().unwrap();
        if id == "s1" {
            assert_eq!(row.status, "failed");
            assert!(!source.with_extension("ass").exists());
        } else {
            assert_eq!(row.status, "finished");
            assert_eq!(
                db.get_session("s0").unwrap().unwrap().reason.as_deref(),
                Some("quality_upgrade")
            );
            assert!(source.with_extension("ass").is_file());
        }
    }
}

#[tokio::test]
async fn finalize_regression_retry_receipt_registration_and_restart() {
    use crate::post::ManualPost;
    for manual in [None, Some(ManualPost::Retry), Some(ManualPost::Remux)] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("tail.flv");
        let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
        seed_upgrade_group(&db, &source);
        set_auto_track(&db, &source);
        db.exec_batch_for_test(
            "UPDATE record_session SET post_state='cancelled',post_mode='convert' WHERE id='s1';
             CREATE TRIGGER fail_publication BEFORE UPDATE OF file_path ON record_session
             BEGIN SELECT RAISE(FAIL,'cannot register'); END;",
        )
        .unwrap();
        let staged = dir.path().join("staged.mp4");
        let target = dir.path().join("tail.mp4");
        std::fs::write(&staged, b"published").unwrap();
        assert!(matches!(
            db.publish_post_output(
                "s1",
                crate::post::ManualPost::Retry,
                "convert",
                &source,
                &staged,
                &target
            ),
            Err(AppError::Published { .. })
        ));
        assert!(db.has_pending_post_output("s1").unwrap());
        assert_eq!(db.get_session("s1").unwrap().unwrap().status, "failed");
        assert!(!source.with_extension("ass").exists());
        db.exec_batch_for_test("DROP TRIGGER fail_publication")
            .unwrap();
        if let Some(action) = manual {
            let cfg = crate::post::PostConfig {
                mode: "convert".into(),
                ..Default::default()
            };
            let outcome =
                crate::post::run_manual_for_test(db.clone(), "s1", &source, &cfg, action).await;
            assert_eq!(outcome.state, "done");
            assert!(outcome.published);
        } else {
            assert_eq!(db.recover_pending_post_outputs().unwrap(), 1);
            let mut events = Vec::new();
            crate::state::recover_recordings(
                &db,
                &crate::jobs::Jobs::new(),
                &Default::default(),
                true,
                |event| events.push(event),
            )
            .await;
            assert_eq!(events, [EVENT_MEDIA_CHANGED, EVENT_ROOMS_CHANGED]);
        }
        let row = db.get_session("s1").unwrap().unwrap();
        assert!(!db.has_pending_post_output("s1").unwrap());
        assert_eq!(row.file_path.as_deref(), target.to_str());
        assert_eq!(row.status, "finished");
        assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
        assert!(source.with_extension("ass").is_file());
        assert_eq!(
            db.get_session("s0").unwrap().unwrap().reason.as_deref(),
            Some("quality_upgrade")
        );
    }
}

#[tokio::test]
async fn finalize_regression_split_ass_follows_clip_tracks_and_preserves_existing() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("room.flv");
    let second = dir.path().join("room.clip01.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &first);
    mark_finalize_failed(&db, "s1", &first, b"one", "收尾中止");
    set_auto_track(&db, &first);
    let master = first.with_extension("jsonl");
    std::fs::write(
        &master,
        b"{\"t\":300,\"c\":\"first\"}\n{\"t\":1300,\"c\":\"second\"}\n",
    )
    .unwrap();
    std::fs::write(first.with_extension("ass"), b"user edits").unwrap();
    let mut manifest = failed_receipt(&first);
    manifest.version = 3;
    manifest.writer_started_ms = Some(100_000);
    manifest.danmaku_windows = vec![(0, 1000), (1000, 2000)];
    manifest.clips[0].end = Some(1);
    let mut tail = clip("s2", &second, 1, None);
    tail.final_path = Some(tail.path.clone());
    manifest.clips.push(tail);
    store_receipt(&db, &manifest);
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 3));
    assert_eq!(db.get_session("s1").unwrap().unwrap().status, "failed");
    assert!(!second.with_extension("ass").exists());
    std::fs::write(&second, b"two").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (2, 6));
    assert!(db.session_auto_ass("s2").unwrap());
    assert_eq!(db.get_session("s2").unwrap().unwrap().status, "finished");
    assert_eq!(
        std::fs::read(first.with_extension("ass")).unwrap(),
        b"user edits"
    );
    let text = std::fs::read_to_string(second.with_extension("ass")).unwrap();
    assert!(text.contains("second") && !text.contains("first"));
}

async fn check_startup_events(completed: Option<bool>) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("room.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"output", "收尾中止");
    if let Some(completed) = completed {
        let mut manifest = failed_receipt(&source);
        manifest.completed = completed;
        store_receipt(&db, &manifest);
    }
    let mut events = Vec::new();
    let jobs = crate::jobs::Jobs::new();
    crate::state::recover_recordings(&db, &jobs, &Default::default(), false, |event| {
        let room = db.get_room("r1").unwrap().unwrap();
        assert_eq!(room.last_session_status.as_deref(), Some("finished"));
        assert!(db.split_manifest_for("s1").unwrap().is_none());
        assert!(
            jobs.running_records().is_empty(),
            "收到刷新事件时启动恢复仍占用重试入口"
        );
        events.push(event);
    })
    .await;
    assert_eq!(db.get_session("s1").unwrap().unwrap().status, "finished");
    assert_eq!(events, [EVENT_MEDIA_CHANGED, EVENT_ROOMS_CHANGED]);
    crate::state::recover_recordings(&db, &jobs, &Default::default(), false, |event| {
        panic!("重复事件 {event}")
    })
    .await;
}

#[tokio::test]
async fn finalize_regression_startup_events_after_merge() {
    check_startup_events(Some(false)).await;
}

#[tokio::test]
async fn finalize_regression_startup_events_completed_receipt() {
    check_startup_events(Some(true)).await;
}

#[tokio::test]
async fn finalize_regression_startup_events_legacy() {
    check_startup_events(None).await;
}

#[tokio::test]
async fn finalize_regression_auto_ass_preserves_existing_file_and_app_exit_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("tail.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_upgrade_group(&db, &source);
    db.exec_batch_for_test(
        "UPDATE record_session SET status='aborted',reason='app_exit' WHERE id='s0';",
    )
    .unwrap();
    set_auto_track(&db, &source);
    let ass = source.with_extension("ass");
    std::fs::write(&ass, b"[Script Info]").unwrap();
    store_receipt(&db, &failed_receipt(&source));
    assert_eq!(recover_parts(&db, &Default::default()).await, (1, 4));
    assert_eq!(db.get_session("s1").unwrap().unwrap().status, "finished");
    let first = db.get_session("s0").unwrap().unwrap();
    assert_eq!(first.status, "aborted");
    assert_eq!(first.reason.as_deref(), Some("app_exit"));
    assert_eq!(std::fs::read(ass).unwrap(), b"[Script Info]");
}

#[test]
fn finalize_regression_revalidates_group_and_media_before_commit() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("tail.flv");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_upgrade_group(&db, &source);
    let snapshot = db.group_sessions("s0").unwrap();
    db.exec_batch_for_test(
        "UPDATE record_session SET file_path='other.flv' WHERE id='s0';
         UPDATE media_file SET path='other.flv' WHERE session_id='s0' AND role='main';",
    )
    .unwrap();
    assert_eq!(
        db.converge_recovered_finalize_sessions(&snapshot).unwrap(),
        0
    );
    let snapshot = db.group_sessions("s0").unwrap();
    seed_recovery_session_with_id(&db, &dir.path().join("new.flv"), "s2");
    db.set_session_group("s2", "s0", 2, None).unwrap();
    assert_eq!(
        db.converge_recovered_finalize_sessions(&snapshot).unwrap(),
        0
    );
    assert_eq!(db.get_session("s1").unwrap().unwrap().status, "failed");
}

#[tokio::test]
async fn finalize_regression_auto_ass_only_on_newly_converged_sessions() {
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("track.flv");
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_recovery_session(&db, &source);
        mark_finalize_failed(&db, "s1", &source, b"output", "收尾中止");
        set_auto_track(&db, &source);
        if !enabled {
            db.exec_batch_for_test("UPDATE record_session SET auto_ass=0")
                .unwrap();
        }
        db.set_setting(
            "record.danmaku_auto_ass",
            if enabled { "false" } else { "true" },
        )
        .unwrap();
        store_receipt(&db, &failed_receipt(&source));
        assert_eq!(recover_parts(&db, &Default::default()).await, (1, 6));
        assert_eq!(db.get_session("s1").unwrap().unwrap().status, "finished");
        let ass = source.with_extension("ass");
        assert_eq!(ass.is_file(), enabled);
        if enabled {
            assert!(std::fs::read_to_string(&ass).unwrap().contains("first"));
            std::fs::remove_file(&ass).unwrap();
            assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
            assert!(!ass.exists());
        }
    }
}

fn manual_changes(
    session: &RecordSession,
    outcome: &crate::post::PostOutcome,
) -> Vec<(&'static str, Option<String>)> {
    let mut changes = vec![];
    crate::commands::manual_post_changes(session, outcome, |event, group| {
        changes.push((event, group.map(str::to_owned)));
    });
    changes
}

fn assert_manual_success(changes: &[(&str, Option<String>)], group: &str) {
    assert_eq!(changes.len(), 3, "{changes:?}");
    assert!(changes.contains(&(EVENT_MEDIA_CHANGED, None)));
    assert!(changes.contains(&(EVENT_ROOMS_CHANGED, None)));
    assert!(changes.contains(&("recording://report-changed", Some(group.to_owned()))));
}

#[tokio::test]
async fn finalize_followup_ordinary_remux_recovers_without_receipt() {
    use crate::post::{ManualPost, PostConfig};
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("ordinary.flv");
    let part = generate_test_part(&source).await;
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_recovery_session(&db, &source);
    mark_finalize_failed(&db, "s1", &source, b"", "收尾中止");
    set_auto_track(&db, &source);
    let mut manifest = failed_receipt(&source);
    manifest.clips[0] = clip("s1", &source, 0, None);
    manifest.post.mode = "custom".into();
    manifest.post.custom_command = "-i {input} -c:v invalid_encoder_for_test {output}".into();
    store_receipt(&db, &manifest);
    assert_eq!(recover_parts(&db, &Default::default()).await.0, 1);
    assert!(!part.exists() && db.split_manifest_for("s1").unwrap().is_none());
    assert!(!db.has_pending_post_output("s1").unwrap());
    let _media = db
        .session_media_lock("s1")
        .unwrap()
        .try_write_owned()
        .unwrap();
    let before = db.get_session("s1").unwrap().unwrap();
    assert_eq!(before.post_state, "failed");
    let src = Path::new(before.file_path.as_deref().unwrap());
    assert_ne!(src.extension().unwrap(), "mp4");
    let cfg = PostConfig {
        mode: "convert".into(),
        ..Default::default()
    };
    let outcome =
        crate::post::run_manual_for_test(db.clone(), "s1", src, &cfg, ManualPost::Remux).await;
    assert_eq!(outcome.state, "done", "{outcome:?}");
    assert!(!outcome.published && src.exists());
    assert_eq!(outcome.path.extension().unwrap(), "mp4");
    crate::post::validate_media(&outcome.path).await.unwrap();
    let row = db.get_session("s1").unwrap().unwrap();
    let room = db.get_room("r1").unwrap().unwrap();
    let events = manual_changes(&before, &outcome);
    assert_eq!(row.post_state, "done");
    assert_eq!(row.file_path.as_deref(), outcome.path.to_str());
    assert!(db.split_manifest_for("s1").unwrap().is_none());
    assert!(crate::commands::post_retry_source(&db, &row).is_err());
    let ass = source.with_extension("ass");
    eprintln!(
        "F-1 无回执转封装 {} 字节，post={}，状态={}/{:?}，房间={:?}，ASS={}，事件={events:?}",
        outcome.size,
        row.post_state,
        row.status,
        row.reason,
        room.last_session_status,
        ass.exists()
    );
    assert_eq!(row.status, "finished");
    assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    assert_eq!(room.last_session_status.as_deref(), Some("finished"));
    assert!(ass.is_file());
    assert!(outcome.recovered_finalize);
    assert_manual_success(&events, "s1");
}

fn seed_old_handoff(db: &Db, first: &Path, next: &Path, media: &[u8]) {
    seed_recovery_session_with_id(db, first, "s0");
    db.set_session_group("s0", "s0", 0, None).unwrap();
    db.set_setting(crate::settings::KEY_AUTO_MERGE_QUALITY, "true")
        .unwrap();
    db.auto_begin("s0").unwrap();
    seed_recovery_session(db, next);
    db.set_session_group("s1", "s0", 1, Some("quality_upgrade"))
        .unwrap();
    db.mark_handover("s0", "s1").unwrap();
    db.auto_handoff("s0", "s1", true, false).unwrap();
    mark_finalize_failed(db, "s0", first, media, "收尾中止");
    db.exec_batch_for_test(
        "UPDATE record_session SET ended_at=101 WHERE id='s0';
         UPDATE record_session SET started_at=102 WHERE id='s1';",
    )
    .unwrap();
    std::fs::write(next, media).unwrap();
    db.auto_end("s1", false).unwrap();
    db.finish_session_with_post_and_video(
        "s1",
        "finished",
        "stream_ended",
        103,
        &next.to_string_lossy(),
        media.len() as i64,
        Some(&next.to_string_lossy()),
        "source",
        "done",
        false,
        None,
        None,
        0,
        None,
        Some(1000),
        None,
        true,
    )
    .unwrap();
    assert_eq!(db.auto_rows().unwrap()[0].state, "waiting");
    assert_eq!(db.pending_clip_groups().unwrap(), ["s0"]);
    assert!(!db.auto_eligible("s0").unwrap());
}

#[tokio::test]
async fn finalize_followup_old_handoff_manifest_restores_pairs_and_eligibility() {
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("old.ts");
    let next = dir.path().join("next.ts");
    let media = std::fs::read(generate_test_part(&dir.path().join("sample.ts")).await).unwrap();
    let db = Db::open(&dir.path().join("handoff.db")).unwrap();
    seed_old_handoff(&db, &first, &next, &media);
    let mut manifest = failed_receipt(&first);
    manifest.session_id = "s0".into();
    manifest.clips[0].id = "s0".into();
    store_receipt(&db, &manifest);
    db.exec_batch_for_test(
        "CREATE TRIGGER preserve_next BEFORE UPDATE ON record_session WHEN OLD.id='s1'
         BEGIN SELECT RAISE(FAIL,'rewrote finished next session'); END;",
    )
    .unwrap();
    assert_eq!(
        recover_parts(&db, &Default::default()).await,
        (1, media.len() as u64)
    );
    assert!(db.split_manifest_for("s0").unwrap().is_none());
    let old = db.get_session("s0").unwrap().unwrap();
    assert_eq!(old.status, "finished");
    let sql = rusqlite::Connection::open(dir.path().join("handoff.db")).unwrap();
    let tail: Option<String> = sql
        .query_row(
            "SELECT old_tail FROM clip_link WHERE old_root='s0'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let pairs = db.clip_pairs("s0").unwrap();
    let eligible = db.auto_eligible("s0").unwrap();
    let summary =
        serde_json::to_value(crate::cross_clip::summary(&db, "s0").await.unwrap()).unwrap();
    let pending = db.pending_clip_groups().unwrap();
    eprintln!("F-2 旧段={:?}，尾片段={tail:?}，允许自动合并={eligible}，交界={pairs:?}，分析={summary}，待处理={pending:?}", old.reason);
    assert_eq!(old.reason.as_deref(), Some("quality_upgrade"));
    assert_eq!(tail.as_deref(), Some("s0"));
    assert_eq!(
        db.get_session("s1").unwrap().unwrap().reason.as_deref(),
        Some("stream_ended")
    );
    assert!(eligible);
    assert_eq!(pairs, [("s0".to_owned(), "s1".to_owned())]);
    assert_eq!(summary["checked"], 1);
    assert!(pending.is_empty());
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert!(db.pending_clip_groups().unwrap().is_empty());

    let rows = db.group_sessions("s0").unwrap();
    let preview = crate::cross_clip::prepare(&db, &rows, &[first.clone(), next.clone()])
        .await
        .unwrap()
        .preview;
    assert!(!preview.transcode);
    let result = crate::commands::run_merge_inner(
        &db,
        &crate::jobs::Jobs::new(),
        dir.path(),
        rows,
        None,
        None,
        crate::commands::MergeRequest::Automatic {
            group: "s0".into(),
            version: preview.token,
        },
    )
    .await
    .unwrap();
    crate::post::validate_media(Path::new(&result.path))
        .await
        .unwrap();
    assert!(db.auto_rows().unwrap().is_empty());
    assert_eq!(std::fs::read(first).unwrap(), media);
    assert_eq!(std::fs::read(next).unwrap(), media);
}

#[tokio::test]
async fn finalize_followup_recover_split_successor_preserves_handoff_marker() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("old.ts");
    let next = dir.path().join("next.ts");
    let next_tail = dir.path().join("next-tail.ts");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_old_handoff(&db, &first, &next, b"first");
    mark_finalize_failed(&db, "s1", &next, b"second", "收尾中止");
    std::fs::write(&next_tail, b"third").unwrap();
    let mut manifest = failed_receipt(&next);
    manifest.clips[0].started_at = 102;
    manifest.clips[0].ended_at = 103;
    manifest.clips[0].end = Some(1);
    let mut last = clip("s1-tail", &next_tail, 1, None);
    last.started_at = 103;
    last.ended_at = 104;
    last.reason = Some("duration".into());
    last.final_path = Some(last.path.clone());
    last.post_state = Some("done".into());
    manifest.clips.push(last);
    store_receipt(&db, &manifest);
    let lease = acquire_finalize_retry(manifest_path(&next).to_str().unwrap()).unwrap();
    retry_finalize_with_lease(&db, "s1", lease).await.unwrap();
    assert_eq!(
        db.get_session("s0").unwrap().unwrap().reason.as_deref(),
        Some("quality_upgrade")
    );
    assert_eq!(
        db.clip_pairs("s0").unwrap(),
        [("s0".to_owned(), "s1".to_owned())]
    );
    for id in ["s1", "s1-tail"] {
        let row = db.get_session(id).unwrap().unwrap();
        assert_eq!(row.reason.as_deref(), Some("stream_interrupted"));
    }
}

#[tokio::test]
async fn finalize_followup_manual_retry_binds_only_the_last_split_before_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("old.ts");
    let tail = dir.path().join("tail.ts");
    let next = dir.path().join("next.ts");
    let db = Db::open(Path::new(":memory:")).unwrap();
    seed_old_handoff(&db, &first, &next, b"first");
    let mut manifest = failed_receipt(&first);
    manifest.session_id = "s0".into();
    manifest.clips[0].id = "s0".into();
    manifest.clips[0].end = Some(1);
    let mut last = clip("s0-tail", &tail, 1, None);
    last.reason = Some("duration".into());
    last.final_path = Some(last.path.clone());
    last.post_state = Some("done".into());
    manifest.clips.push(last);
    store_receipt(&db, &manifest);
    let file = manifest_path(&first);
    let retry = || acquire_finalize_retry(file.to_str().unwrap()).unwrap();
    assert!(retry_finalize_with_lease(&db, "s0", retry()).await.is_err());
    assert_eq!(db.get_session("s0").unwrap().unwrap().status, "failed");
    assert!(db.clip_pairs("s0").unwrap().is_empty());
    assert!(file.exists());
    std::fs::write(&tail, b"tail").unwrap();
    retry_finalize_with_lease(&db, "s0", retry()).await.unwrap();
    assert!(!file.exists());
    for id in ["s0", "s0-tail"] {
        let row = db.get_session(id).unwrap().unwrap();
        assert_eq!(row.status, "finished");
        assert_eq!(row.reason.as_deref(), Some("quality_upgrade"));
    }
    let next = db.get_session("s1").unwrap().unwrap();
    assert_eq!(next.reason.as_deref(), Some("stream_ended"));
    assert_eq!(next.clip_index, 2);
    assert_eq!(
        db.clip_pairs("s0").unwrap(),
        [("s0-tail".to_owned(), "s1".to_owned())]
    );
    // 自动合并只处理未切片的升档组。
    assert!(!db.auto_eligible("s0").unwrap());
}

#[tokio::test]
async fn finalize_followup_handoff_rejects_ambiguous_or_incomplete_evidence() {
    for sql in [
        "UPDATE record_session SET split_reason='duration' WHERE id='s1'",
        "UPDATE record_session SET clip_index=2 WHERE id='s1'",
        "UPDATE record_session SET group_id='s1' WHERE id='s1'",
        "UPDATE record_session SET started_at=500,ended_at=501 WHERE id='s1'",
        "UPDATE record_session SET status='failed',reason='disk_lost' WHERE id='s1'",
        "UPDATE record_session SET post_state='cancelled' WHERE id='s1'",
        "UPDATE record_session SET split_manifest='pending' WHERE id='s1'",
        "UPDATE clip_link SET old_tail='wrong'",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_old_handoff(
            &db,
            &dir.path().join("old.ts"),
            &dir.path().join("next.ts"),
            b"media",
        );
        seed_recovery_session_with_id(&db, &dir.path().join("other.ts"), "wrong");
        db.exec_batch_for_test(sql).unwrap();
        db.exec_batch_for_test(
            "CREATE TRIGGER preserve_link BEFORE UPDATE ON clip_link
            BEGIN SELECT RAISE(FAIL,'overrode ambiguous link'); END;",
        )
        .unwrap();
        assert_eq!(
            reconcile_recovered_finalize(&db, "s0").await.unwrap(),
            0,
            "{sql}"
        );
        let old = db.get_session("s0").unwrap().unwrap();
        assert_eq!(old.reason.as_deref(), Some("finalize_failed"));
        assert!(old.error.is_some());
        assert!(!db.auto_eligible("s0").unwrap());
        assert!(db.clip_pairs("s0").unwrap().is_empty());
    }
}

#[tokio::test]
async fn finalize_followup_remux_recovers_old_handoff_but_preserves_normal_sessions() {
    use crate::post::{ManualPost, PostConfig};
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("old.ts");
    let next = dir.path().join("next.ts");
    let media = std::fs::read(generate_test_part(&dir.path().join("input.ts")).await).unwrap();
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_old_handoff(&db, &first, &next, &media);
    set_auto_track(&db, &next);
    db.exec_batch_for_test(
        "UPDATE record_session SET post_state='failed',post_error='failed' WHERE id='s0';
         CREATE TRIGGER preserve_next BEFORE UPDATE OF status,reason ON record_session WHEN OLD.id='s1'
         BEGIN SELECT RAISE(FAIL,'rewrote finished session'); END;",
    ).unwrap();
    let cfg = PostConfig {
        mode: "convert".into(),
        ..Default::default()
    };
    for (id, path) in [("s0", &first), ("s1", &next)] {
        let guard = db
            .session_media_lock(id)
            .unwrap()
            .try_write_owned()
            .unwrap();
        let before = db.get_session(id).unwrap().unwrap();
        assert!(!db.has_pending_post_output(id).unwrap());
        let outcome =
            crate::post::run_manual_for_test(db.clone(), id, path, &cfg, ManualPost::Remux).await;
        drop(guard);
        assert_eq!(outcome.state, "done", "{outcome:?}");
        assert_eq!(outcome.recovered_finalize, id == "s0");
        assert!(path.is_file());
        assert_manual_success(&manual_changes(&before, &outcome), "s0");
        assert!(db.auto_eligible("s0").unwrap());
        assert_eq!(
            db.clip_pairs("s0").unwrap(),
            [("s0".to_owned(), "s1".to_owned())]
        );
        assert_eq!(
            db.get_session("s1").unwrap().unwrap().reason.as_deref(),
            Some("stream_ended")
        );
        assert!(!next.with_extension("ass").exists());
    }
}

#[tokio::test]
async fn finalize_followup_retry_reports_group_after_delivery_is_joined() {
    use crate::post::ManualPost;
    if crate::ffmpeg::resolve().is_none() || crate::ffmpeg::probe_binary().is_none() {
        eprintln!("本例需要 ffmpeg 和 ffprobe");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("retry.ts");
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    seed_upgrade_group(&db, &source);
    let part = generate_test_part(&dir.path().join("input.ts")).await;
    mark_finalize_failed(
        &db,
        "s1",
        &source,
        &std::fs::read(part).unwrap(),
        "收尾中止",
    );
    db.exec_batch_for_test(
        "UPDATE record_session SET post_state='failed',post_error='error' WHERE id='s1'",
    )
    .unwrap();
    db.begin_recording_report("s0", "r1").unwrap();
    db.record_recording_change(&crate::db::recording_report::RecordingChange {
        group_id: "s0".into(),
        change_key: "line:s1:1->2".into(),
        old_id: "s1".into(),
        new_id: "s1".into(),
        reason: "line".into(),
        from_quality: None,
        to_quality: None,
        from_format: None,
        to_format: None,
        from_codec: None,
        to_codec: None,
        from_line: Some("阿里云".into()),
        to_line: Some("华为云".into()),
        line_changed: Some(true),
    })
    .unwrap();
    let report = db.recording_report("s0").unwrap();
    assert_eq!(report["changes"].as_array().unwrap().len(), 1);
    assert!(report["changes"][0].get("delivery").is_none());
    let _media = db
        .session_media_lock("s1")
        .unwrap()
        .try_write_owned()
        .unwrap();
    let before = db.get_session("s1").unwrap().unwrap();
    let src = crate::commands::post_retry_source(&db, &before).unwrap();
    let bad = crate::post::PostConfig {
        mode: "custom".into(),
        custom_command: "-i {input} -c:v invalid_encoder_for_test {output}".into(),
        ..Default::default()
    };
    let failed =
        crate::post::run_manual_for_test(db.clone(), "s1", &src, &bad, ManualPost::Retry).await;
    assert_eq!(failed.state, "failed");
    assert!(!failed.recovered_finalize);
    assert_eq!(
        manual_changes(&before, &failed),
        [(EVENT_ROOMS_CHANGED, None)]
    );
    assert!(db.recording_report("s0").unwrap()["changes"][0]
        .get("delivery")
        .is_none());
    let before = db.get_session("s1").unwrap().unwrap();
    let src = crate::commands::post_retry_source(&db, &before).unwrap();
    let result = crate::post::run_manual_for_test(
        db.clone(),
        "s1",
        &src,
        &Default::default(),
        ManualPost::Retry,
    )
    .await;
    assert_eq!(result.state, "done", "{result:?}");
    assert!(result.recovered_finalize);
    drop(_media);
    let mut events = vec![];
    crate::commands::manual_post_changes(&before, &result, |event, group| {
        if let Some(group) = group {
            assert_eq!(
                db.recording_report(group).unwrap()["changes"][0]["delivery"],
                "joined"
            );
        }
        events.push((event, group.map(str::to_owned)));
    });
    let after = db.get_session("s1").unwrap().unwrap();
    assert!(crate::commands::post_retry_source(&db, &after).is_err());
    let report = db.recording_report("s0").unwrap();
    assert_eq!(report["changes"][0]["delivery"], "joined");
    eprintln!("F-3 重试后报告 delivery=joined，事件={events:?}");
    assert_manual_success(&events, "s0");
}
