//! 291. Construct an actual FLV replay before the capture muxer has corrected its timestamps.
use super::{build_command, internal_scan, segment};
use crate::ffmpeg;
use std::path::Path;
use std::process::Command;

fn ffmpeg_ok(command: &mut Command) -> Vec<u8> {
    let result = command.output().unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn source(dir: &Path) -> Vec<u8> {
    let path = dir.join("source.flv");
    ffmpeg_ok(
        Command::new(ffmpeg::binary())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=192x108:r=30",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.1*sin(2*PI*(175*t+7*t*t)):s=48000",
                "-t",
                "10",
                "-c:v",
                "libx264",
                "-g",
                "60",
                "-bf",
                "2",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
            ])
            .arg(&path),
    );
    std::fs::read(path).unwrap()
}

// Start the replay at an IDR and end on an ordinary predictive frame. Only the
// injected copy has old timestamps. The first new frame must still be retained.
fn replay(input: &[u8], only_video: bool, advance: bool) -> Vec<u8> {
    replay_span(input, only_video, advance, 1300)
}

fn replay_span(input: &[u8], only_video: bool, advance: bool, span_ms: u32) -> Vec<u8> {
    replay_tags(input, only_video, advance, span_ms, None)
}

// Some(n) ends the input after n extra copies, without a new frame after the last one.
fn replay_tags(
    input: &[u8],
    only_video: bool,
    advance: bool,
    span_ms: u32,
    tail: Option<u8>,
) -> Vec<u8> {
    let mut pos = 13;
    let mut start = None;
    let mut end = None;
    let mut tags = vec![];
    while pos + 11 <= input.len() {
        let size = u32::from_be_bytes([0, input[pos + 1], input[pos + 2], input[pos + 3]]) as usize;
        let next = pos + size + 15;
        let stamp = u32::from_be_bytes([
            input[pos + 7],
            input[pos + 4],
            input[pos + 5],
            input[pos + 6],
        ]);
        if input[pos] == 9 && input[pos + 12] == 1 {
            if input[pos + 11] == 0x17 && stamp >= 2000 && start.is_none() {
                start = Some(stamp);
            }
            if start.is_some_and(|a| stamp >= a + span_ms) && end.is_none() {
                end = Some(stamp);
            }
        }
        tags.push((stamp, &input[pos..next]));
        pos = next;
    }
    let (start, end) = (start.unwrap(), end.unwrap());
    let mut result = input[..13].to_vec();
    let mut add = |tag: &[u8], ms: u32| {
        let offset = result.len();
        result.extend_from_slice(tag);
        let [high, a, b, c] = ms.to_be_bytes();
        result[offset + 4..offset + 8].copy_from_slice(&[a, b, c, high]);
    };
    for &(stamp, tag) in &tags {
        if stamp < end {
            add(tag, stamp);
        }
    }
    let shift = if advance { end - start } else { 0 };
    for copy in 1..=tail.unwrap_or(1) {
        for &(stamp, tag) in &tags {
            if (start..end).contains(&stamp) && (!only_video || tag[0] == 9) {
                add(tag, stamp + shift * u32::from(copy));
            }
        }
    }
    if tail.is_some() {
        return result;
    }
    for &(stamp, tag) in &tags {
        if stamp >= end {
            add(tag, stamp + shift);
        }
    }
    result
}

fn decoded(path: &Path) -> Vec<u8> {
    ffmpeg_ok(
        Command::new(ffmpeg::binary())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-err_detect",
                "explode",
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-fps_mode:v",
                "passthrough",
                "-enc_time_base:v",
                "1:1000",
                "-abort_on",
                "empty_output_stream",
                "-f",
                "streamhash",
                "-hash",
                "sha256",
                "-",
            ]),
    )
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe and libx264"]
async fn real_muxer_preserves_every_new_frame_and_audio_sample() {
    let dir = tempfile::tempdir().unwrap();
    let data = source(dir.path());
    let mut reference = None;
    for (name, raw, expected) in [
        ("clean", data.clone(), 0),
        ("forward", replay(&data, false, true), 0),
        ("video", replay(&data, true, false), 0),
        ("repeat", replay(&data, false, false), 1),
    ] {
        let input = dir.path().join(format!("{name}-in.flv"));
        std::fs::write(&input, &raw).unwrap();
        let output = dir.path().join(format!("{name}.flv"));
        let result = build_command(&output, input.to_str().unwrap(), &[], None, 0, 300)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let files = segment::collect_parts(&output);
        assert_eq!(files.len(), 1);
        let original = std::fs::read(&files[0]).unwrap();
        let hits = internal_scan::scan(&[(0, files[0].clone())]).await.unwrap();
        assert_eq!(hits.len(), expected, "{name} {hits:?}");
        if name == "clean" {
            segment::merge(&output).await.unwrap();
            reference = Some(decoded(&output));
        } else if expected > 0 {
            let prepared = segment::Prepared::build_internal(&output, &[], &[], &hits)
                .await
                .unwrap();
            prepared.merge_range(&output, 0, None).await.unwrap();
            assert_eq!(decoded(&output), *reference.as_ref().unwrap());
            assert_eq!(std::fs::read(&files[0]).unwrap(), original);
        }
    }
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe and libx264"]
async fn replay_can_straddle_a_segment_boundary_in_either_copy() {
    let dir = tempfile::tempdir().unwrap();
    let data = source(dir.path());
    let input = dir.path().join("replay.flv");
    std::fs::write(&input, replay_span(&data, false, false, 3300)).unwrap();
    let reference = decoded(&dir.path().join("source.flv"));
    // At 30 fps the 99-frame replay starts at frame 60. Split on the next
    // keyframe inside each copy, even though the replay has old timestamps.
    for (frame, first) in [("120", true), ("219", false)] {
        let output = dir.path().join(format!("split-{frame}.flv"));
        ffmpeg_ok(
            Command::new(ffmpeg::binary())
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&input)
                .args([
                    "-map",
                    "0:V:0",
                    "-map",
                    "0:a:0",
                    "-c",
                    "copy",
                    "-f",
                    "segment",
                    "-segment_frames",
                    frame,
                    "-segment_format",
                    "mpegts",
                    "-reset_timestamps",
                    "1",
                ])
                .arg(segment::parts_pattern(&output)),
        );
        let parts: Vec<_> = segment::collect_parts(&output)
            .into_iter()
            .map(|file| (segment::part_index(&file).unwrap(), file))
            .collect();
        assert_eq!(parts.len(), 2);
        let hits = internal_scan::scan(&parts).await.unwrap();
        assert_eq!(hits.len(), 1, "split frame {frame}");
        for (index, _) in &parts {
            assert!(
                hits[0].spans.iter().any(|span| {
                    span.first == first && span.part == *index && span.video[0] < span.video[1]
                }),
                "split frame {frame} {hits:?}"
            );
        }
        let prepared = segment::Prepared::build_internal(&output, &[], &[], &hits)
            .await
            .unwrap();
        prepared.merge_range(&output, 0, None).await.unwrap();
        assert_eq!(decoded(&output), reference, "split frame {frame}");
    }
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe and libx264"]
async fn sealed_replay_survives_registration_failure_and_restart() {
    use super::{recover_parts, scan_part_metas, tests::seed_recovery_session, timeline};
    let tmp = tempfile::tempdir().unwrap();
    let output = tmp.path().join("recovered.flv");
    let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
    seed_recovery_session(&db, &output);
    db.close_orphan_sessions(&Default::default()).unwrap();
    let clean = source(tmp.path());
    let input = tmp.path().join("repeat.flv");
    std::fs::write(&input, replay(&clean, false, false)).unwrap();
    let captured = build_command(&output, input.to_str().unwrap(), &[], None, 0, 300)
        .output()
        .await
        .unwrap();
    assert!(captured.status.success());
    let part = segment::collect_parts(&output)[0].clone();
    let mut tl = timeline::Timeline::default();
    tl.set_session("s1");
    let w = 1_700_000_000_000;
    tl.update(
        &output,
        w,
        0,
        &timeline::Progress::fixed_at(10_000, None, w, w + 10_000),
    );
    tl.pending_scan = Some(timeline::PendingScan {
        parts: scan_part_metas(&output),
        chat: false,
    });
    tl.save_snapshot(&output).unwrap();
    db.exec_batch_for_test("CREATE TRIGGER qa BEFORE UPDATE OF post_state ON record_session BEGIN SELECT RAISE(ABORT,'qa'); END;").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert!(part.is_file());
    let manifest = super::read_manifest(&super::manifest_path(&output)).unwrap();
    assert_eq!(manifest.version, 6);
    let receipt = manifest.splicing.unwrap();
    assert_eq!(receipt.version, 2);
    assert_eq!(receipt.internal.len(), 1);
    let stamp = output.metadata().unwrap().modified().unwrap();
    let product = std::fs::read(&output).unwrap();
    db.exec_batch_for_test("DROP TRIGGER qa").unwrap();
    // 同名非空文件不构成恢复依据。还原真正成片后才允许补登记。
    std::fs::write(&output, b"foreign").unwrap();
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    assert_eq!(std::fs::read(&output).unwrap(), b"foreign");
    assert!(part.is_file());
    std::fs::write(&output, &product).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&output)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let _ = recover_parts(&db, &Default::default()).await;
    assert_eq!(output.metadata().unwrap().modified().unwrap(), stamp);
    assert_eq!(std::fs::read(&output).unwrap(), product);
    assert_eq!(decoded(&output), decoded(&tmp.path().join("source.flv")));
    assert!(!part.exists());
    assert_eq!(recover_parts(&db, &Default::default()).await, (0, 0));
    let events = db.task_event_search("已修复", false, None, 30).unwrap();
    assert_eq!(
        events
            .hits
            .iter()
            .filter(|e| e.stage == "internal_repair")
            .count(),
        1
    );
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe and libx264"]
async fn terminal_replay_matches_clean_prefix_after_real_capture_and_merge() {
    let dir = tempfile::tempdir().unwrap();
    let data = source(dir.path());
    let mut reference = None;
    for (name, copies, only_video, advance) in [
        ("prefix", 0, false, false),
        ("forward", 2, false, true),
        ("video-only", 2, true, false),
        ("one", 1, false, false),
        ("two", 2, false, false),
    ] {
        let input = dir.path().join(format!("{name}-in.flv"));
        let output = dir.path().join(format!("{name}.flv"));
        std::fs::write(
            &input,
            replay_tags(&data, only_video, advance, 2470, Some(copies)),
        )
        .unwrap();
        let capture = build_command(&output, input.to_str().unwrap(), &[], None, 0, 300)
            .output()
            .await
            .unwrap();
        assert!(
            capture.status.success(),
            "{}",
            String::from_utf8_lossy(&capture.stderr)
        );
        let part = segment::collect_parts(&output).remove(0);
        let raw = std::fs::read(&part).unwrap();
        let hits = internal_scan::scan(&[(0, part.clone())]).await.unwrap();
        if copies == 0 {
            assert!(hits.is_empty());
            segment::merge(&output).await.unwrap();
            reference = Some(decoded(&output));
        } else if only_video || advance {
            assert!(hits.is_empty(), "{name}: {hits:?}");
        } else {
            assert_eq!(hits.len(), 1, "{name}: {hits:?}");
            assert_eq!(hits[0].terminal.map(|t| t.copies), Some(copies));
            super::splicing::validate_internal_shape(&hits[0]).unwrap();
            let prepared = segment::Prepared::build_internal(&output, &[], &[], &hits)
                .await
                .unwrap();
            prepared.merge_range(&output, 0, None).await.unwrap();
            assert_eq!(decoded(&output), *reference.as_ref().unwrap());
            assert_eq!(std::fs::read(&part).unwrap(), raw);
        }
    }
}
