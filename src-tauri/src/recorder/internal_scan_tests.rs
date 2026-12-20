use super::*;
use std::path::PathBuf;

fn meta(index: u32, codec_type: &str, codec: &str) -> StreamMeta {
    StreamMeta {
        index,
        codec_type: codec_type.to_string(),
        codec: codec.to_string(),
        profile: "high".to_string(),
        width: if codec_type == "video" { 1280 } else { 0 },
        height: if codec_type == "video" { 720 } else { 0 },
        pix_fmt: if codec_type == "video" {
            "yuv420p".to_string()
        } else {
            String::new()
        },
        sample_rate: if codec_type == "audio" { 48000 } else { 0 },
        channels: if codec_type == "audio" { 2 } else { 0 },
        channel_layout: if codec_type == "audio" {
            "stereo".to_string()
        } else {
            String::new()
        },
        tb_num: 1,
        tb_den: 90_000,
    }
}

fn hash_packet(tag: u64, key: bool) -> HashPacket {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&tag.to_le_bytes());
    HashPacket {
        hash,
        dts: Some(tag as i64 * 3000),
        duration: Some(3000),
        key,
    }
}

fn packet_line(stream: u32, dts: i64, duration: i64, key: bool) -> String {
    format!(
        "stream_index={stream}|pts={dts}|dts={dts}|duration={duration}|flags={}",
        if key { "K__" } else { "___" }
    )
}

fn push_video_lines(state: &mut ScreenState, dts: &[i64]) -> Result<(), String> {
    for &value in dts {
        state.feed_line(&packet_line(0, value, 3000, false))?;
    }
    Ok(())
}

fn push_audio_lines(state: &mut ScreenState, dts: &[i64]) -> Result<(), String> {
    for &value in dts {
        state.feed_line(&packet_line(1, value, 1920, true))?;
    }
    Ok(())
}

fn push_stream_lines(state: &mut ScreenState) -> Result<(), String> {
    state.feed_line(
        "index=0|codec_name=h264|profile=High|codec_type=video|width=1280|height=720|pix_fmt=yuv420p|time_base=1/90000",
    )?;
    state.feed_line(
        "index=1|codec_name=aac|profile=LC|codec_type=audio|sample_rate=48000|channels=2|channel_layout=stereo|time_base=1/90000",
    )?;
    Ok(())
}

/// 视频第 20..40 包被压成每包 1 tick，音频正常；应只报告视频这一段密集簇。
#[test]
fn screen_detects_one_tick_cluster_in_video_only() {
    let mut state = ScreenState::new();
    let mut video = Vec::new();
    let mut dts = 100_000i64;
    for index in 0..50 {
        if (21..40).contains(&index) {
            dts += 1;
        } else if index > 0 {
            dts += 3000;
        }
        video.push(dts);
    }
    push_video_lines(&mut state, &video).unwrap();
    let audio: Vec<i64> = (0..100).map(|i| 90_000 + i * 1920).collect();
    push_audio_lines(&mut state, &audio).unwrap();
    push_stream_lines(&mut state).unwrap();
    let info = state.finish(1, PathBuf::from("part00000.ts")).unwrap();
    assert_eq!(
        info.anomalies,
        vec![VideoAnomaly {
            start: 20,
            end: 40,
            kind: AnomalyKind::Dense,
        }]
    );
    assert!(info.duration_us > 0);
}

/// 不依赖固定 30fps：10fps 下压成 1ms 间隔也应通过局部正常跨度比例命中。
#[test]
fn screen_detects_general_squeeze_without_hardcoded_frame_rate() {
    let mut track = ScanTrack::new();
    let mut dts = 0i64;
    for index in 0..30u64 {
        if index == 0 {
            dts = 0;
        } else if index <= 10 {
            dts += 9000;
        } else if index <= 20 {
            dts += 90;
        } else {
            dts += 9000;
        }
        track.push(index, Some(dts), Some(9000), index % 10 == 0);
    }
    track.finish_run();
    let video_meta = meta(0, "video", "h264");
    let anomalies = video_anomalies(&track, &video_meta, 1).unwrap();
    assert_eq!(
        anomalies,
        vec![VideoAnomaly {
            start: 10,
            end: 21,
            kind: AnomalyKind::Dense,
        }]
    );
}

#[test]
fn screen_keeps_normal_forward_duplicate_and_bframe_pts_reorder() {
    let mut state = ScreenState::new();
    // 两遍内容的时间都正常向前；PTS 字段故意回排也不影响只看 DTS 的判定。
    let video: Vec<i64> = (0..60).map(|i| 90_000 + i * 3000).collect();
    for &value in &video {
        state
            .feed_line(&format!(
                "stream_index=0|pts={}|dts={value}|duration=3000|flags=___",
                value + 9000
            ))
            .unwrap();
    }
    let audio: Vec<i64> = (0..120).map(|i| 90_000 + i * 1920).collect();
    push_audio_lines(&mut state, &audio).unwrap();
    push_stream_lines(&mut state).unwrap();
    let info = state.finish(1, PathBuf::from("part00000.ts")).unwrap();
    assert!(info.anomalies.is_empty());
}

#[test]
fn screen_ignores_short_dense_burst_below_threshold() {
    let mut track = ScanTrack::new();
    // 3 个包挤在一起只有 2 个间隔，不满足“至少 4 个包且正常跨度至少 100ms”。
    track.push(0, Some(0), Some(3000), false);
    track.push(1, Some(3000), Some(3000), false);
    track.push(2, Some(3001), Some(3000), false);
    track.push(3, Some(3002), Some(3000), false);
    track.push(4, Some(6002), Some(3000), false);
    track.push(5, Some(9002), Some(3000), false);
    track.finish_run();
    let video_meta = meta(0, "video", "h264");
    let anomalies = video_anomalies(&track, &video_meta, 1).unwrap();
    assert!(anomalies.is_empty());
}

#[test]
fn screen_detects_single_rollback_and_merges_adjacent_rollbacks() {
    let mut track = ScanTrack::new();
    let mut dts = 0i64;
    for index in 0..15u64 {
        if index == 8 {
            dts = 3000;
        } else if index > 0 {
            dts += 3000;
        }
        track.push(index, Some(dts), Some(3000), false);
    }
    track.finish_run();
    let video_meta = meta(0, "video", "h264");
    let anomalies = video_anomalies(&track, &video_meta, 1).unwrap();
    assert_eq!(
        anomalies,
        vec![VideoAnomaly {
            start: 8,
            end: 9,
            kind: AnomalyKind::Rollback,
        }]
    );
}

#[test]
fn screen_wrap_is_not_a_rollback() {
    let mut track = ScanTrack::new();
    let start = TS_WRAP_TICKS - 3000;
    track.push(0, Some(start), Some(3000), false);
    track.push(1, Some(0), Some(3000), false);
    track.push(2, Some(3000), Some(3000), false);
    track.push(3, Some(6000), Some(3000), false);
    track.finish_run();
    let video_meta = meta(0, "video", "h264");
    let anomalies = video_anomalies(&track, &video_meta, 1).unwrap();
    assert!(anomalies.is_empty());
}

#[test]
fn screen_wrap_still_produces_positive_part_duration() {
    let mut state = ScreenState::new();
    let start = TS_WRAP_TICKS - 9000;
    let video: Vec<i64> = (0..20)
        .map(|i| (start + i * 3000).rem_euclid(TS_WRAP_TICKS))
        .collect();
    push_video_lines(&mut state, &video).unwrap();
    let audio_start = TS_WRAP_TICKS - 8000;
    let audio: Vec<i64> = (0..12)
        .map(|i| (audio_start + i * 1920).rem_euclid(TS_WRAP_TICKS))
        .collect();
    push_audio_lines(&mut state, &audio).unwrap();
    push_stream_lines(&mut state).unwrap();
    let info = state.finish(1, PathBuf::from("part00000.ts")).unwrap();
    assert!(info.anomalies.is_empty());
    assert!(info.duration_us > 0);
}

#[test]
fn screen_audio_only_cluster_never_triggers() {
    let mut state = ScreenState::new();
    let video: Vec<i64> = (0..40).map(|i| 90_000 + i * 3000).collect();
    push_video_lines(&mut state, &video).unwrap();
    let mut audio_dts = 90_000i64;
    let mut audio = Vec::new();
    for index in 0..80 {
        if index == 20 {
            audio_dts += 1920;
        } else if index > 20 {
            audio_dts += 1;
        } else if index > 0 {
            audio_dts += 1920;
        }
        audio.push(audio_dts);
    }
    push_audio_lines(&mut state, &audio).unwrap();
    push_stream_lines(&mut state).unwrap();
    let info = state.finish(1, PathBuf::from("part00000.ts")).unwrap();
    assert!(info.anomalies.is_empty());
}

#[test]
fn square_search_finds_unique_adjacent_block() {
    let mut video: Vec<HashPacket> = Vec::new();
    for tag in [10u64, 11, 12, 13, 14, 15] {
        video.push(hash_packet(tag, tag == 10));
    }
    for tag in [10u64, 11, 12, 13, 14, 15] {
        video.push(hash_packet(tag, tag == 10));
    }
    for tag in [20u64, 21, 22, 23] {
        video.push(hash_packet(tag, false));
    }
    let outcome = find_video_square(&video, 6, 12, 64);
    assert_eq!(outcome, SquareOutcome::Found { b: 6, len: 6 });
}

#[test]
fn square_search_rejects_periodic_or_ambiguous_content() {
    let video: Vec<HashPacket> = [1u64, 2, 1, 2, 1, 2, 1, 2]
        .into_iter()
        .map(|tag| hash_packet(tag, false))
        .collect();
    assert_eq!(minimal_period(&video[..4]), 2);
    assert_eq!(minimal_period(&video[..3]), 3);
    let all_same: Vec<HashPacket> = (0..8).map(|_| hash_packet(1, false)).collect();
    assert_eq!(minimal_period(&all_same), 1);

    // 周期块会在同一异常点附近给出多个相邻匹配，必须按歧义拒绝。
    let periodic: Vec<HashPacket> = [1u64, 2, 1, 2, 1, 2, 1, 2, 1, 2, 1, 2, 3, 4]
        .into_iter()
        .map(|tag| hash_packet(tag, false))
        .collect();
    match find_video_square(&periodic, 4, 8, 8) {
        SquareOutcome::Ambiguous(reason) => assert!(reason.contains("multiple_matches")),
        other => panic!("周期序列不应得到唯一匹配：{other:?}"),
    }
}

#[test]
fn run_threshold_matches_spec() {
    assert!(run_is_suspicious(3, 2249, 3000, 1, 90_000));
    assert!(!run_is_suspicious(3, 2250, 3000, 1, 90_000));
    assert!(!run_is_suspicious(2, 1, 3000, 1, 90_000));
    assert!(!run_is_suspicious(3, 1, 2999, 1, 90_000));
    assert!(run_is_suspicious(3, 1, 3000, 1, 90_000));
}

#[test]
fn hash_line_parsing_and_sha256_roundtrip() {
    let line = "stream_index=1|pts=100|dts=120|duration=1920|flags=K__|data_hash=SHA256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    let (stream, packet) = parse_hash_line(line).unwrap();
    assert_eq!(stream, 1);
    assert_eq!(packet.dts, Some(120));
    assert_eq!(packet.duration, Some(1920));
    assert!(packet.key);
    assert_eq!(packet.hash[0], 0x00);
    assert_eq!(packet.hash[1], 0x11);
    assert_eq!(packet.hash[31], 0xff);
    assert!(parse_hash_line("stream_index=0|flags=___").is_err());
}

#[test]
fn split_range_and_conflict_helpers() {
    assert_eq!(split_local_range((10, 20), 0, 16), (10, 16));
    assert_eq!(split_local_range((10, 20), 16, 10), (0, 4));
    assert_eq!(split_local_range((10, 20), 30, 5), (0, 0));
    let a = Span {
        part: 1,
        video: [10, 20],
        audio: [4, 6],
        first: true,
    };
    let b = Span {
        part: 1,
        video: [20, 30],
        audio: [6, 8],
        first: false,
    };
    let c = Span {
        part: 1,
        video: [19, 25],
        audio: [6, 8],
        first: false,
    };
    assert!(!spans_conflict(std::slice::from_ref(&a), &[b]));
    assert!(spans_conflict(&[a], &[c]));
}

#[test]
fn hit_serialization_roundtrip() {
    let hit = Hit {
        spans: vec![
            Span {
                part: 3,
                video: [852, 921],
                audio: [1325, 1432],
                first: true,
            },
            Span {
                part: 3,
                video: [921, 990],
                audio: [1432, 1539],
                first: false,
            },
        ],
        start_ms: 28_270,
        end_ms: 30_534,
        audio_rate: 48_000,
        audio_samples: 1024,
        terminal: None,
    };
    let text = serde_json::to_string(&hit).unwrap();
    let back: Hit = serde_json::from_str(&text).unwrap();
    assert_eq!(hit, back);
}

#[test]
fn dense_terminal_replay_requires_entire_matching_tracks_and_final_part() {
    // 前文 32 帧，正常 32 帧配 50 个 AAC 包，后两份都被挤到最后几个毫秒。
    let packets = |size: usize, step: i64| -> Vec<HashPacket> {
        (0..4 * size)
            .map(|i| {
                let id = if i < size { i } else { size + i % size };
                let mut p = hash_packet(id as u64, id % size == 0);
                p.duration = Some(step);
                p.dts = Some(if i < 2 * size {
                    i as i64 * step
                } else {
                    (2 * size - 1) as i64 * step + (i + 1 - 2 * size) as i64
                });
                p
            })
            .collect()
    };
    let mut combined = Combined {
        infos: vec![0],
        video: packets(32, 3000),
        audio: packets(50, 1920),
        video_parts: vec![(0, 0, 128)],
        audio_parts: vec![(0, 0, 200)],
    };
    let mut state = ScreenState::new();
    for packet in &combined.video {
        state
            .feed_line(&packet_line(0, packet.dts.unwrap(), 3000, packet.key))
            .unwrap();
    }
    for packet in &combined.audio {
        state
            .feed_line(&packet_line(1, packet.dts.unwrap(), 1920, true))
            .unwrap();
    }
    push_stream_lines(&mut state).unwrap();
    let info = state.finish(0, PathBuf::from("part.ts")).unwrap();
    let candidate = CandidateRef {
        info_idx: 0,
        anomaly: info.anomalies[0].clone(),
    };
    let infos = std::slice::from_ref(&info);
    let EvalOutcome::Match(mut hit) = evaluate_combined(&combined, infos, &candidate).unwrap()
    else {
        panic!("双轨尾部重复未命中")
    };
    assert_eq!(hit.spans[1].video, [64, 128]);
    assert_eq!(hit.spans[1].audio, [100, 200]);
    assert!(hit.valid_terminal_layout());
    hit.spans[1].audio[1] -= 1;
    assert!(!hit.valid_terminal_layout());
    assert!(!matches!(
        evaluate_combined(&combined, &[info.clone(), info.clone()], &candidate),
        Ok(EvalOutcome::Match(_))
    ));
    combined.audio[199].hash[0] ^= 1;
    assert!(terminal_replay(&combined, infos, 64, 500).is_none());
    combined.audio[199].hash[0] ^= 1;
    combined.video[127].key = true;
    assert!(terminal_replay(&combined, infos, 64, 500).is_none());
    combined.video[127].key = false;
    for (i, p) in combined.audio.iter_mut().enumerate() {
        p.dts = Some(i as i64 * 1920);
    }
    assert!(terminal_replay(&combined, infos, 64, 500).is_none());
}
