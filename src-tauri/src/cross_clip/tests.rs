//! 离线音画基准：两次独立编码同一条确定性信号，不使用平台文件、网络或真实用户库。
use super::*;
use std::process::Command;

fn sample(dir: &Path, name: &str, start: f64, codec: &str, variant: &str) -> PathBuf {
    let path = dir.join(format!("{name}.mp4"));
    let video = if variant == "static" {
        "color=black:s=320x180:r=25"
    } else {
        "testsrc2=s=320x180:r=25"
    };
    let audio = match variant {
        "mute" => "anullsrc=r=48000:cl=mono",
        "loop" => "sine=frequency=500:r=48000",
        _ => "anoisesrc=r=48000:c=pink:seed=731",
    };
    let (width, rate) = if codec == "libx265" {
        (480, 30)
    } else {
        (320, 25)
    };
    let at = if variant == "conflict" { 5.48 } else { start };
    let len = if variant == "pure" { 4.52 } else { 10. };
    let mut cmd = Command::new(crate::ffmpeg::binary());
    cmd.args(["-nostdin","-v","error","-f","lavfi","-i",video,"-f","lavfi","-i",audio,"-vf",
        &format!("trim=start={start}:duration={len},setpts=PTS-STARTPTS,scale={width}:-2,fps={rate},setsar=1"),"-af",
        &format!("atrim=start={at}:duration={len},asetpts=PTS-STARTPTS"),"-c:v",codec,"-pix_fmt","yuv420p","-bf","0","-g","25","-preset","veryfast","-threads","2","-c:a","aac","-b:a","128k"]);
    if codec == "libx265" {
        cmd.args(["-x265-params", "pools=1:log-level=error", "-tag:v", "hvc1"]);
    }
    assert!(cmd.arg(&path).status().unwrap().success());
    path
}

#[tokio::test]
#[ignore = "需要 FFmpeg 和 libx265"]
async fn different_encoders_require_unique_moving_audio_and_video() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let first = sample(dir, "first", 0., "libx264", "");
    let mut failed = vec![];
    for (name, start, codec, kind, expected) in [
        ("different", 5.48, "libx265", "", 4520i64),
        ("short", 8.2, "libx265", "", 1800),
        ("continuous", 10., "libx264", "", 0),
        ("gap", 11., "libx264", "", 0),
        ("conflict", 0., "libx264", "conflict", 0),
        ("repeat", 5.48, "libx264", "pure", 0),
        ("still", 5.48, "libx264", "static", 0),
        ("silent", 5.48, "libx264", "mute", 0),
        ("music", 5.48, "libx264", "loop", 0),
    ] {
        let left = if matches!(kind, "mute" | "static" | "loop") {
            sample(dir, &format!("old-{name}"), 0., "libx264", kind)
        } else {
            first.clone()
        };
        let right = sample(dir, name, start, codec, kind);
        let actual = match detect::detect(
            &left,
            &right,
            10_000,
            if kind == "pure" { 4520 } else { 10000 },
        )
        .await
        .unwrap()
        {
            super::sample::DetectOutcome::Confirmed { overlap_ms } => overlap_ms,
            _ => 0,
        };
        if (actual - expected).abs() > 20 {
            failed.push((name, expected, actual))
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn summary_distinguishes_confirmed_insufficient_and_reliable_no_overlap() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let files = [dir.join("a.mp4"), dir.join("b.mp4"), dir.join("c.mp4")];
    for file in &files {
        std::fs::write(file, b"fixture").unwrap();
    }
    let (db, _rows) = grouped(dir, &files);
    let v01 = pair_version(
        "main",
        "main",
        &version(&files[0]).await.unwrap(),
        &version(&files[1]).await.unwrap(),
    );
    let v12 = pair_version(
        "main",
        "main",
        &version(&files[1]).await.unwrap(),
        &version(&files[2]).await.unwrap(),
    );
    db.store_overlap(
        "p0",
        "p1",
        &v01,
        3000,
        super::policy::OverlapReason::Confirmed,
    )
    .unwrap();
    db.store_overlap(
        "p1",
        "p2",
        &v12,
        0,
        super::policy::OverlapReason::Insufficient,
    )
    .unwrap();
    let first = summary(&db, "p0").await.unwrap();
    assert_eq!(
        (
            first.count,
            first.checked,
            first.confirmed,
            first.overlap_ms,
            first.insufficient,
            first.no_overlap,
            first.complete,
        ),
        (2, 2, 1, 3000, 1, 0, true)
    );
    db.store_overlap("p1", "p2", &v12, 0, super::policy::OverlapReason::NoOverlap)
        .unwrap();
    let second = summary(&db, "p0").await.unwrap();
    assert_eq!(
        (
            second.confirmed,
            second.insufficient,
            second.no_overlap,
            second.complete,
        ),
        (1, 0, 1, true)
    );
}

fn grouped(dir: &Path, files: &[PathBuf]) -> (Db, Vec<RecordSession>) {
    grouped_with_prefix(dir, files, "p")
}

// 合并取消按会话 ID 在进程内登记，使用不同的 ID 以便手动、自动合并用例并行运行。
fn grouped_with_prefix(dir: &Path, files: &[PathBuf], prefix: &str) -> (Db, Vec<RecordSession>) {
    let db = Db::open(&dir.join("test.db")).unwrap();
    db.exec_batch_for_test("INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES('test','huya','1','test','','',1,1)").unwrap();
    for (i, f) in files.iter().enumerate() {
        let id = format!("{prefix}{i}");
        let reason = if i + 1 < files.len() {
            "quality_upgrade"
        } else {
            "stopped"
        };
        let split = if i == 0 { "NULL" } else { "'quality_upgrade'" };
        let start = 1000 + 10 * i;
        db.exec_batch_for_test(&format!("INSERT INTO record_session(id,room_id,group_id,clip_index,status,reason,split_reason,file_path,file_size,started_at,ended_at,duration_ms) VALUES('{id}','test','{prefix}0',{i},'finished','{reason}',{split},'{}',{},{start},{},10000)",f.to_string_lossy().replace('\'',"''"),f.metadata().unwrap().len(),start+10)).unwrap();
    }
    let rows = db.group_sessions(&format!("{prefix}0")).unwrap();
    (db, rows)
}

#[tokio::test]
#[ignore = "uses ffmpeg and ffprobe"]
async fn transcode_preserves_full_flv_with_nonzero_origin_after_retaining_join() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let first = dir.join("origin.flv");
    // 复现 FLV 从 0.2 秒开始、元数据用绝对终点表示时长的直播样本。
    let status = Command::new(crate::ffmpeg::binary())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25:d=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:r=48000:d=9.8",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-threads",
            "2",
            "-preset",
            "veryfast",
            "-c:a",
            "aac",
            "-output_ts_offset",
            "0.2",
        ])
        .arg(&first)
        .status()
        .unwrap();
    assert!(status.success());
    let mut bytes = std::fs::read(&first).unwrap();
    let key = b"duration\0";
    let offset = bytes.windows(key.len()).position(|w| w == key).unwrap() + key.len();
    bytes[offset..offset + 8].copy_from_slice(&10.2f64.to_be_bytes());
    std::fs::write(&first, bytes).unwrap();
    let files = [first, sample(dir, "second", 12., "libx264", "")];
    let (db, rows) = grouped(dir, &files);
    let mut edit = prepare(&db, &rows, &files).await.unwrap();
    assert!(edit.preview.transcode);
    assert_eq!(edit.preview.removed_ms, 0);
    assert!(edit.preview.duration_ms.abs_diff(20_020) < 70);
    let out = dir.join("joined.mp4");
    let rendered = edit.render(&rows, &files, &out, None, None).await.unwrap();
    assert!(rendered.duration_ms.unwrap().abs_diff(20_020) < 100);
}

#[tokio::test]
#[ignore = "需要 FFmpeg 和 libx265"]
async fn authorized_reencode_and_chat_offset_keep_first_occurrence() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let files = [
        sample(dir, "a", 0., "libx264", ""),
        sample(dir, "b", 5.48, "libx265", ""),
    ];
    let (db, mut rows) = grouped(dir, &files);
    let original = version(&files[0]).await.unwrap();
    let first_track = dir.join("a.jsonl");
    std::fs::write(&first_track, r#"{"t":8000,"k":"chat","c":"same"}"#).unwrap();
    rows[0].danmaku_path = Some(first_track.to_string_lossy().into());
    assert!(db.pending_clip_groups().unwrap().is_empty());
    assert_eq!(db.clip_pairs("p0").unwrap().len(), 1);
    assert_eq!(skip(&db, "p0", "p1", "main", "main").await.unwrap(), 0);
    let sum = summary(&db, "p0").await.unwrap();
    assert_eq!((sum.count, sum.checked, sum.confirmed), (1, 1, 1));
    assert!((sum.overlap_ms - 4520).abs() <= 20);
    assert_eq!(
        skip(&db, "p0", "p1", "main", "main").await.unwrap(),
        sum.overlap_ms
    );
    assert_eq!(skip(&db, "p1", "p0", "main", "main").await.unwrap(), 0);
    assert_eq!(skip(&db, "p0", "p1", "main", "burn").await.unwrap(), 0);
    let track = dir.join("b.jsonl");
    std::fs::write(&track, "{\"t\":300}\n").unwrap();
    rows[1].danmaku_path = Some(track.to_string_lossy().into());
    let retained = prepare(&db, &rows, &files).await.unwrap();
    assert_eq!(retained.preview.removed_ms, 0);
    std::fs::write(&track, r#"{"t":6520,"k":"chat","c":"same"}"#).unwrap();
    let mut edit = prepare(&db, &rows, &files).await.unwrap();
    let p = &edit.preview;
    assert!(p.transcode);
    assert_eq!((p.width, p.height), (480, 270));
    assert_eq!(p.removed_ms, sum.overlap_ms);
    assert!(edit.confirm(None).is_err());
    assert!(edit.confirm(Some(&retained.preview.token)).is_err());
    edit.confirm(Some(&p.token)).unwrap();
    assert!((edit.chat_durations()[0].unwrap() + 6520 - 12000).abs() <= 20);
    let out = dir.join("out.mp4");
    let (_, rx) = tokio::sync::watch::channel(true);
    assert!(edit
        .render(&rows, &files, &out, None, Some(rx))
        .await
        .is_err());
    assert!(!out.exists());
    let rendered = edit.render(&rows, &files, &out, None, None).await.unwrap();
    assert!(rendered.duration_ms.unwrap().abs_diff(15480) < 150);
    let tracks = rows
        .iter()
        .zip(edit.chat_durations())
        .map(|(r, d)| crate::postprocess::DanmakuSource {
            jsonl: r.danmaku_path.as_ref().map(PathBuf::from),
            duration_ms: d.unwrap(),
        })
        .collect::<Vec<_>>();
    let chat = crate::postprocess::merge_danmaku(&tracks, &out).unwrap();
    let events = std::fs::read_to_string(chat.path.unwrap()).unwrap();
    let times = events
        .lines()
        .map(|s| {
            serde_json::from_str::<serde_json::Value>(s).unwrap()["t"]
                .as_i64()
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(times, [8000, 12000]);
    assert_eq!(events.matches("same").count(), 2);
    assert_eq!(version(&files[0]).await.unwrap(), original);
    std::fs::copy(&files[0], &files[1]).unwrap();
    assert!(edit.ensure_current(&rows, &files).await.is_err());
    assert_eq!(skip(&db, "p0", "p1", "main", "main").await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "需要 FFmpeg"]
async fn compatible_copy_removes_only_safe_joins() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let files = [
        sample(dir, "a", 0., "libx264", ""),
        sample(dir, "b", 5.44, "libx264", ""),
        sample(dir, "c", 10.92, "libx264", ""),
    ];
    let (db, mut rows) = grouped(dir, &files);
    let track = dir.join("c.jsonl");
    std::fs::write(&track, "{\"t\":100}\n").unwrap();
    rows[2].danmaku_path = Some(track.to_string_lossy().into());
    let mut edit = prepare(&db, &rows, &files).await.unwrap();
    assert!(!edit.preview.transcode);
    assert_eq!(edit.removed, [0, 4560, 0]);
    assert_eq!(edit.retained_at, [2]);
    let result = edit
        .render(&rows, &files, &dir.join("out.mp4"), None, None)
        .await
        .unwrap();
    assert!(result.duration_ms.unwrap().abs_diff(25440) < 120);
    assert!(result.overlap_message.is_some());
}

#[tokio::test]
#[ignore = "需要 FFmpeg"]
async fn high_resolution_portrait_is_padded_and_hdr_conversion_is_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let build = |name: &str, size: &str, hdr: bool| {
        let file = dir.path().join(format!("{name}.mp4"));
        let mut cmd = Command::new(crate::ffmpeg::binary());
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=red:s={size}:r=10:d=1"),
            "-f",
            "lavfi",
            "-i",
            "sine=r=48000:d=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "2",
            "-c:a",
            "aac",
        ]);
        if hdr {
            // 直接在 H.264 的 VUI 中标记 BT.2020 / PQ，避免编码器丢弃容器色彩选项。
            cmd.args([
                "-bsf:v",
                "h264_metadata=colour_primaries=9:transfer_characteristics=16:matrix_coefficients=9",
            ]);
        }
        assert!(cmd.arg(&file).status().unwrap().success());
        file
    };
    let wide = build("wide", "2560x1440", false);
    let small = build("full", "1920x1080", false);
    let vertical = build("vertical", "720x1280", false);
    let hdr = build("hdr", "1920x1080", true);
    let mut files = [small, wide, vertical];
    let (db, rows) = grouped(dir.path(), &files);
    let mut edit = prepare(&db, &rows, &files).await.unwrap();
    let p = &edit.preview;
    assert!(p.transcode);
    assert_eq!((p.width, p.height), (2560, 1440));
    edit.confirm(Some(&p.token)).unwrap();
    let out = dir.path().join("wideOutput.mp4");
    edit.render(&rows, &files, &out, None, None).await.unwrap();
    let frame = Command::new(crate::ffmpeg::binary())
        .args(["-nostdin", "-v", "error", "-ss", "2.5", "-i"])
        .arg(&out)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=32:18,format=gray",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(frame.status.success());
    let mid = &frame.stdout[9 * 32..10 * 32];
    assert!(
        mid[0] < 10 && mid[16] > 40 && mid[31] < 10,
        "竖屏居中，两边应为黑边"
    );
    let tagged = profile::probe(&hdr).await.unwrap();
    assert_eq!(tagged.color_transfer, "smpte2084");
    assert!(tagged.special);
    files[0] = hdr;
    assert!(prepare(&db, &rows, &files).await.is_err());
}

#[tokio::test]
#[ignore = "需要 FFmpeg 和 libx265，实测合并发布、清理与重启后导出"]
async fn independent_chat_in_new_legacy_and_mixed_merges() {
    use crate::chat_archive as archive;
    use serde_json::{json, Value};
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let base = std::env::var_os("OMNIREC_CHAT_CASE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.path().to_owned());
    for transcode in [false, true] {
        for new_count in 0..=2 {
            let dir = base.join(format!("archive-{transcode}-{new_count}"));
            fs::create_dir(&dir).unwrap();
            let files = [
                sample(&dir, "a", 0., "libx264", ""),
                sample(
                    &dir,
                    "b",
                    if transcode { 5.48 } else { 10. },
                    if transcode { "libx265" } else { "libx264" },
                    "",
                ),
            ];
            let (db, rows) = grouped(&dir, &files);
            let mut original = Vec::new();
            let mut legacy = vec![];
            for (i, row) in rows.iter().enumerate() {
                let path = &files[i];
                let track = path.with_extension("jsonl");
                let time = if i == 0 { 8000 } else { 1116 };
                let mut msg = json!({"k":"chat","t":time,"c":"666"});
                if i < new_count {
                    let mut lines = String::new();
                    let gap = if i == 0 { 36 } else { 0 };
                    for j in 0..=gap {
                        let rid = format!("rx{i}:{j}");
                        msg["rid"] = json!(rid);
                        msg["origin"] = json!(row.id);
                        msg["rx"] = json!(100000 + time + j);
                        msg["play"] = json!(time);
                        if j > 0 {
                            msg["reason"] = json!("gap");
                            msg["play"] = Value::Null
                        } else {
                            fs::write(&track, format!("{msg}\n")).unwrap()
                        }
                        original.push(rid);
                        lines += &format!("{msg}\n");
                    }
                    fs::write(path.with_extension("chat.raw.jsonl"), lines).unwrap();
                    archive::write_map(
                        path,
                        &archive::Summary {
                            raw: gap + 1,
                            replay: 1,
                            gap,
                            mapped: true,
                            complete: true,
                            ..Default::default()
                        },
                        &json!({"origin":row.id}),
                    )
                    .unwrap();
                    archive::register(&db, &row.id, path).unwrap();
                } else {
                    fs::write(&track, format!("{msg}\n")).unwrap();
                    legacy.push((
                        track.clone(),
                        fs::read(&track).unwrap(),
                        track.metadata().unwrap().modified().unwrap(),
                    ));
                }
                db.set_clip_track(&row.id, Some(track.to_str().unwrap()), 1)
                    .unwrap();
            }
            let rows = db.group_sessions("p0").unwrap();
            let edit = prepare(&db, &rows, &files).await.unwrap();
            assert_eq!(edit.preview.transcode, transcode);
            assert_eq!(edit.preview.legacy_clips, 2 - new_count);
            assert_eq!(edit.preview.removed_ms > 0, transcode && new_count == 2);
            assert_eq!(skip(&db, "p0", "p1", "main", "main").await.unwrap(), 0);
            let db = std::sync::Arc::new(db);
            let jobs = crate::jobs::Jobs::new();
            jobs.attach_db(db.clone());
            let result = crate::commands::run_merge_confirmed(
                &db,
                &jobs,
                &dir,
                rows,
                None,
                None,
                Some(edit.preview.token),
            )
            .await
            .unwrap();
            assert!(
                result.warning.is_none(),
                "完整归档里的待确认/无画面记录或旧版回放限制只是普通说明，不应报弹幕失败：{:?}",
                result.warning
            );
            let message = result.message.as_deref().unwrap_or_default();
            if new_count > 0 {
                assert!(
                    message.contains("36"),
                    "应准确提示 36 条无对应画面弹幕：{message}"
                );
                assert!(
                    message.contains("无对应画面") || message.contains("no matching video"),
                    "{message}"
                );
                assert!(
                    message.contains("成片已独立保存原始弹幕")
                        || message.contains("Original chat saved with the merged recording"),
                    "{message}"
                );
            }
            if new_count < 2 {
                assert!(
                    message.contains("旧录像") || message.contains("legacy clip"),
                    "旧版只有回放弹幕应作为普通说明提示：{message}"
                );
            }
            let history = db.task_history(10).unwrap();
            assert_eq!(history.len(), 1);
            let task = &history[0];
            let id = task.session_id.as_deref().unwrap();
            let merged = db.get_session(id).unwrap().unwrap();
            assert_eq!(merged.reason.as_deref(), Some("merge"));
            assert_eq!(merged.file_path.as_deref(), Some(result.path.as_str()));
            assert!(task
                .message
                .as_deref()
                .unwrap_or_default()
                .contains(message));
            let events = db
                .task_event_page(&[format!("session:{id}")], None, 20)
                .unwrap()
                .events;
            assert!(events.iter().all(|e| e.task_id == task.id));
            for stage in ["preparing", "merging", "validating", "committing"] {
                assert!(
                    events.iter().any(|e| e.stage == stage),
                    "{stage}: {events:?}"
                );
            }
            if transcode {
                assert!(events
                    .iter()
                    .any(|e| e.stage == "converting" && (1..100).contains(&e.percent)));
                assert!(events
                    .iter()
                    .any(|e| e.stage == "converting" && e.message.as_deref() == Some("2 / 2")));
            }
            assert!(events
                .iter()
                .filter(|e| e.state != "done")
                .all(|e| e.percent < 100));
            assert!(events
                .windows(2)
                .all(|pair| pair[0].percent <= pair[1].percent));
            assert_eq!(events.last().unwrap().percent, 100);
            assert_eq!(events.last().unwrap().state, "done");
            let room = db.get_room("test").unwrap().unwrap();
            assert_eq!(room.last_session_id.as_deref(), Some("p1"));
            assert_eq!(room.last_session_duration_ms, 20_000);
            drop(jobs);
            let output = Path::new(&result.path);
            let plays = fs::read_to_string(output.with_extension("jsonl")).unwrap();
            let ts: Vec<_> = plays
                .lines()
                .map(|l| {
                    serde_json::from_str::<Value>(l).unwrap()["t"]
                        .as_i64()
                        .unwrap()
                })
                .collect();
            assert_eq!(ts.len(), 2);
            assert!(ts.windows(2).all(|p| p[0] <= p[1]));
            assert!(ts.contains(&8000));
            assert!(ts
                .iter()
                .any(|t| (*t - (11116 - edit.preview.removed_ms)).abs() <= 50));
            for (p, bytes, stamp) in legacy {
                assert_eq!(fs::read(&p).unwrap(), bytes);
                assert_eq!(p.metadata().unwrap().modified().unwrap(), stamp)
            }
            db.exec_batch_for_test("DELETE FROM record_session WHERE id IN ('p0','p1')")
                .unwrap();
            for path in files {
                for ext in ["jsonl", "chat.map.json", "chat.raw.jsonl"] {
                    let p = path.with_extension(ext);
                    if p.exists() {
                        fs::remove_file(p).unwrap();
                    }
                }
                fs::rename(&path, path.with_extension("original.mp4")).unwrap();
            }
            drop(db);
            let db = Db::open(&dir.join("test.db")).unwrap();
            let rows = db.list_sessions(None, 10, 0).unwrap();
            assert_eq!(rows.len(), 1);
            let copy = dir.join("export.jsonl");
            let exported = archive::export(&db, &rows, &copy);
            if new_count == 0 {
                assert!(exported.is_err());
                assert!(!copy.exists())
            } else {
                exported.unwrap();
                let lines = fs::read_to_string(copy).unwrap();
                let rids = lines
                    .lines()
                    .map(|l| {
                        serde_json::from_str::<Value>(l).unwrap()["rid"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(rids, original);
            }
        }
    }
}

/// 真实平台很难稳定提供同参数的两个交接档位，使用已知时间轴验证正式交接到成片登记。
#[tokio::test]
#[ignore = "requires FFmpeg and libx264"]
async fn automatic_lossless_merge_saves_one_copy_without_touching_originals() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let files = [
        sample(dir, "a", 0., "libx264", ""),
        sample(dir, "b", 10., "libx264", ""),
    ];
    let hashes = files
        .each_ref()
        .map(|f| crate::fsutil::file_sha256(f).unwrap());
    let (db, rows) = grouped_with_prefix(dir, &files, "auto");
    db.set_setting("record.auto_merge_quality", "true").unwrap();
    db.auto_begin("auto0").unwrap();
    db.mark_handover("auto0", "auto1").unwrap();
    db.auto_handoff("auto0", "auto1", true, false).unwrap();
    db.auto_end("auto1", false).unwrap();
    assert!(!db.auto_eligible("auto0").unwrap());
    db.bind_tail("auto0", "auto0").unwrap();
    assert!(db.auto_eligible("auto0").unwrap());
    let preview = prepare(&db, &rows, &files).await.unwrap().preview;
    assert!(!preview.transcode);
    let jobs = crate::jobs::Jobs::new();
    let request = || crate::commands::MergeRequest::Automatic {
        group: "auto0".into(),
        version: preview.token.clone(),
    };
    let result =
        crate::commands::run_merge_inner(&db, &jobs, dir, rows.clone(), None, None, request())
            .await
            .unwrap();
    assert!(Path::new(&result.path).is_file());
    assert_eq!(
        (result.video_width, result.video_height),
        (Some(320), Some(180))
    );
    assert_eq!(result.mixed_dimensions, Some(false));
    assert!(db.auto_rows().unwrap().is_empty());
    assert!(
        crate::commands::run_merge_inner(&db, &jobs, dir, rows, None, None, request())
            .await
            .is_err()
    );
    assert_eq!(
        hashes,
        files
            .each_ref()
            .map(|f| crate::fsutil::file_sha256(f).unwrap())
    );
}

#[tokio::test]
#[ignore = "uses ffmpeg and ffprobe"]
async fn long_gop_ts_reads_the_original_tail_and_never_skips_new_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("long.ts");
    let second = tmp.path().join("new.ts");
    for (file, start, duration) in [(&path, 0., 44.), (&second, 33.28, 20.)] {
        let video = format!(
            "testsrc2=s=320x180:r=25,trim=start={start}:duration={duration},setpts=PTS-STARTPTS"
        );
        let audio=format!("anoisesrc=r=48000:c=pink:seed=731,atrim=start={start}:duration={duration},asetpts=PTS-STARTPTS");
        let result = Command::new(crate::ffmpeg::binary())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &video,
                "-f",
                "lavfi",
                "-i",
                &audio,
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-g",
                "200",
                "-keyint_min",
                "200",
                "-sc_threshold",
                "0",
                "-bf",
                "2",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(file)
            .status()
            .unwrap();
        assert!(result.success());
    }
    let old = profile::probe(&path).await.unwrap();
    let new = profile::probe(&second).await.unwrap();
    let outcome = detect::detect(&path, &second, old.duration_ms, new.duration_ms)
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            DetectOutcome::Confirmed {
                overlap_ms: 10_550..=10_720
            }
        ),
        "{outcome:?}"
    );
}
