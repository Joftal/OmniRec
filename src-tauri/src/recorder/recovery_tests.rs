use super::tests::seed_recovery_session;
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
