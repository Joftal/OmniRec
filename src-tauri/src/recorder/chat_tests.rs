mod chat_tests {
    use super::*;
    use crate::chat_archive::{self as archive, Summary};
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    fn events(src: &Path, w: i64, times: impl IntoIterator<Item = i64>) {
        let mut file =
            std::io::BufWriter::new(std::fs::File::create(src.with_extension("jsonl")).unwrap());
        for (i, t) in times.into_iter().enumerate() {
            writeln!(file,"{}",json!({"t":t,"rx":w+t,"rid":format!("batch:{i}"),"k":"chat","c":"666","col":16777215})).unwrap();
        }
    }
    fn read(path: &Path) -> Vec<Value> {
        BufReader::new(std::fs::File::open(path).unwrap())
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect()
    }
    fn summary(path: &Path) -> Summary {
        let v: Value = serde_json::from_reader(
            std::fs::File::open(path.with_extension("chat.map.json")).unwrap(),
        )
        .unwrap();
        serde_json::from_value(v["summary"].clone()).unwrap()
    }
    fn setup(
        dir: &Path,
        w: i64,
        times: &[i64],
        durations: &[i64],
        tl: &timeline::Timeline,
    ) -> SplitManifest {
        let (mut receipt, source) = short_gap_manifest(dir, w);
        if durations.len() == 3 {
            let mut clip = receipt.clips[1].clone();
            clip.id = "s3".into();
            clip.output = dir.join("third.mp4").display().to_string();
            receipt.clips.push(clip);
        }
        receipt.clips.truncate(durations.len());
        events(&source, w, times.iter().copied());
        chat_tracks::freeze(
            &source,
            &receipt.session_id,
            tl,
            times.len() as u64,
            0,
            0,
            Default::default(),
        )
        .unwrap();
        let durations = durations.iter().copied().map(Some).collect::<Vec<_>>();
        let first = chat_tracks::build(&receipt, Some(tl), &durations).unwrap();
        assert_eq!(
            first,
            chat_tracks::build(&receipt, None, &durations).unwrap()
        );
        receipt
    }
    fn seed(db: &Db, id: &str, base: &Path) {
        db.exec_batch_for_test(&format!("INSERT OR IGNORE INTO room(id,platform,room_key,canonical_url,created_at,updated_at) VALUES ('r','huya','1','test',0,0);
 INSERT INTO record_session(id,room_id,started_at,status,file_path,file_size,danmaku_path,group_id,clip_index) VALUES ('{id}','r',1,'finished','{}',10,'{}','s1',{});",base.display(),base.with_extension("jsonl").display(),id.trim_start_matches('s'))).unwrap();
        archive::register(db, id, base).unwrap();
    }
    #[test]
    fn protecting_a_whole_part_also_prevents_a_later_cut_from_erasing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let w = 1_000_000;
        let (receipt, src) = short_gap_manifest(tmp.path(), w);
        let mut tl = timeline::Timeline::default();
        tl.set_session("s1");
        tl.update(
            &src,
            w,
            0,
            &timeline::Progress::fixed_at(10000, None, w, w + 10000),
        );
        tl.gap(&src);
        tl.note_duplicates(
            &src,
            w,
            1,
            &timeline::Progress::fixed_at(2000, None, w + 12000, w + 14000),
            &[1],
        );
        let cut = overlap::Cut {
            old_part: 0,
            new_part: 2,
            keep_video: 10,
            keep_audio: 10,
            audio_shift_us: 0,
            video_offset_us: 0,
            overlap_ms: 2000,
        };
        tl.update_spliced(
            &src,
            w,
            2,
            &timeline::Progress::fixed_at(5000, None, w + 16000, w + 21000),
            &cut,
        );
        events(&src, w, [12000, 12500, 13500, 15500, 19500]);
        chat_tracks::freeze(&src, "s1", &tl, 5, 0, 0, ["batch:1".to_owned()].into()).unwrap();
        tl.retain_chat_replays(chat_tracks::affected(&src, &tl).unwrap())
            .unwrap();
        assert!(!tl.has_splicing());
        assert_eq!(tl.duration_ms(), 17000);
        chat_tracks::build(&receipt, Some(&tl), &[Some(10000), Some(7000)]).unwrap();
        let second = Path::new(&receipt.clips[1].output);
        assert_eq!(
            track_times(&second.with_extension("jsonl")),
            vec![0, 1500, 5500]
        );
        assert_eq!(summary(second).gap, 1);
        assert_eq!(summary(second).raw, 4);
    }

    #[tokio::test]
    async fn unavailable_duplicate_cannot_replace_a_valid_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let w = 1_000_000;
        let (mut receipt, src) = short_gap_manifest(tmp.path(), w);
        receipt.clips.truncate(1);
        let mut tl = timeline::Timeline::default();
        tl.set_session("s1");
        tl.update(
            &src,
            w,
            0,
            &timeline::Progress::fixed_at(10000, None, w, w + 10000),
        );
        tl.gap(&src);
        tl.note_duplicates(
            &src,
            w,
            1,
            &timeline::Progress::fixed_at(2000, None, w + 12000, w + 14000),
            &[1],
        );
        events(&src, w, [12500]);
        chat_tracks::freeze(&src, "s1", &tl, 1, 0, 0, Default::default()).unwrap();
        chat_tracks::protect(&src, &mut tl).await.unwrap();
        assert_eq!(tl.duplicate_parts(), &[1]);
        chat_tracks::build(&receipt, Some(&tl), &[Some(10000)]).unwrap();
        assert_eq!(summary(&src).raw, 1);
        assert_eq!(summary(&src).replay, 0);
    }

    #[test]
    #[ignore = "需要本机 ffmpeg 和 ffprobe"]
    fn upstream_jump_keeps_only_confirmed_gap_messages_out_of_replay() {
        use std::process::Command;
        for kind in ["both", "video", "audio", "neither"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let w = 1_000_000;
            let (mut receipt, src) = short_gap_manifest(dir, w);
            receipt.clips.truncate(1);
            receipt.clips[0].final_path = Some(src.display().to_string());
            let input = dir.join("base.ts");
            let ok = Command::new(crate::ffmpeg::binary())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x90:rate=25:duration=12",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=12",
                    "-c:v",
                    "libx264",
                    "-bf",
                    "0",
                    "-g",
                    "25",
                    "-c:a",
                    "aac",
                    "-ar",
                    "48000",
                    "-f",
                    "mpegts",
                ])
                .arg(&input)
                .status()
                .unwrap();
            assert!(ok.success());
            let mut c = Command::new(crate::ffmpeg::binary());
            c.args(["-v", "error", "-nostdin", "-i"])
                .arg(input)
                .args(["-c", "copy"]);
            if matches!(kind, "both" | "video") {
                c.args(["-bsf:v", "noise=drop='between(n,100,199)'"]);
            }
            if matches!(kind, "both" | "audio") {
                c.args(["-bsf:a", "noise=drop='between(n,188,375)'"]);
            }
            assert!(c.arg(&src).status().unwrap().success());
            let mut tl = timeline::Timeline::default();
            tl.set_session("s1");
            for n in [1000, 2000, 3000, 4000, 8040, 9000, 10000, 11000, 12000] {
                tl.update(&src, w, 0, &timeline::Progress::fixed_at(n, None, w, w + n));
            }
            if kind=="both" {
                // 模拟开发版实测的一次等待。进度在 3.584 秒卡住，文件时间随后跳过 4 秒。
                // 轮询未恰好落在跳跃两端，不能再扣一遍停顿。
                tl=timeline::Timeline::default();
                tl.set_session("s1");
                for (at,n) in [(1000,1000),(4053,3584),(8046,3584),(9200,8061),(11978,10839)]{
                    tl.update(&src,w,0,&timeline::Progress::fixed_at(n,None,w,w+at));
                    tl.sample_chat_clock(0,w+at,n);
                }
                assert!(tl.chat_interrupted());
            }
            events(&src, w, [3500, 5000, 6500, 9000]);
            chat_tracks::freeze(&src, "s1", &tl, 4, 0, 0, Default::default()).unwrap();
            for _ in 0..2 {
                chat_tracks::build(&receipt, Some(&tl), &[Some(12000)]).unwrap();
                let s = summary(&src);
                assert_eq!(s.raw, 4);
                if kind == "both" {
                    assert_eq!(s.gap, 2);
                    assert_eq!(track_times(&src.with_extension("jsonl")), vec![3500, 9000]);
                } else {
                    assert_eq!(s.gap, 0, "{kind}");
                    assert_eq!(s.replay, 4);
                }
            }
        }
    }
    #[test]
    fn whole_replay_protects_only_received_messages_and_preserves_other_cuts() {
        for received in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let w = 1_000_000;
            let (mut receipt, src) = short_gap_manifest(tmp.path(), w);
            receipt.clips.truncate(1);
            let mut tl = timeline::Timeline::default();
            tl.set_session("s1");
            let progress = |elapsed, end| {
                timeline::Progress::fixed_at(elapsed, None, w + end - elapsed, w + end)
            };
            tl.update(&src, w, 0, &progress(100000, 100000));
            tl.gap(&src);
            tl.note_duplicates(&src, w, 1, &progress(4000, 107000), &[1]);
            tl.note_duplicates(&src, w, 2, &progress(4000, 114000), &[2]);
            tl.update(&src, w, 3, &progress(10000, 127000));
            tl.gap(&src);
            let cut = overlap::Cut {
                old_part: 3,
                new_part: 4,
                keep_video: 10,
                keep_audio: 10,
                audio_shift_us: 0,
                video_offset_us: 0,
                overlap_ms: 4000,
            };
            tl.update_spliced(&src, w, 4, &progress(10000, 140000), &cut);
            let mut times = vec![98000, 101000, 119000, 135000];
            if received {
                times.splice(2..2, [103000, 105000, 105000]);
            }
            events(&src, w, times.iter().copied());
            chat_tracks::freeze(
                &src,
                "s1",
                &tl,
                times.len() as u64,
                0,
                0,
                Default::default(),
            )
            .unwrap();
            for _ in 0..2 {
                tl.retain_chat_replays(chat_tracks::affected(&src, &tl).unwrap())
                    .unwrap();
                tl.save_snapshot(&src).unwrap();
                tl = timeline::Timeline::load(&src).unwrap().unwrap();
            }
            assert_eq!(
                tl.duplicate_parts(),
                if received { vec![2] } else { vec![1, 2] }
            );
            assert_eq!(tl.cuts(), &[cut]);
            let length = if received { 120000 } else { 116000 };
            assert_eq!(tl.duration_ms(), length);
            chat_tracks::build(&receipt, Some(&tl), &[Some(length)]).unwrap();
            assert_eq!(summary(&src).raw, times.len() as u64);
            assert_eq!(summary(&src).gap, 1);
            assert_eq!(
                track_times(&src.with_extension("jsonl")),
                if received {
                    vec![98000, 100000, 102000, 102000, 106000, 115000]
                } else {
                    vec![98000, 102000, 111000]
                }
            );
        }
    }
    #[test]
    fn split_boundaries_preserve_equal_text_and_recovery_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let times = [9999, 10000, 10000, 10000, 10001, 19999, 20000, 20000, 20001];
        let receipt = setup(
            tmp.path(),
            1_000_000,
            &times,
            &[10000; 3],
            &Default::default(),
        );
        let mut ids = vec![];
        for (i, clip) in receipt.clips.iter().enumerate() {
            let path = Path::new(&clip.output);
            let s = summary(path);
            assert_eq!(s.raw, [1, 5, 3][i]);
            assert_eq!(s.raw, s.replay);
            let events = read(&path.with_extension("jsonl"));
            for v in events {
                assert_eq!(
                    v["t"].as_i64().unwrap() + i as i64 * 10000,
                    times[ids.len()]
                );
                ids.push(v["rid"].as_str().unwrap().to_string());
            }
        }
        assert_eq!(
            ids,
            (0..9).map(|i| format!("batch:{i}")).collect::<Vec<_>>()
        );
    }
    #[test]
    fn ten_thousand_receipts_keep_two_hundred_gap_rows_in_raw_export_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let w = 1_000_000;
        let tl = short_gap_timeline(&dir.join("live.flv"), w);
        let times = (0..4900).map(|i| 1000+i*20)
            .chain((0..200).map(|i| 125000+i*400))
            .chain((0..4900).map(|i| 211000+i*10)).collect::<Vec<_>>();
        let receipt=setup(dir,w,&times,&[120000,60000],&tl);
        let db=Db::open(&dir.join("test.db")).unwrap();
        let mut replay=Vec::new();
        for c in &receipt.clips {
            let path=Path::new(&c.output);
            seed(&db,&c.id,path);
            replay.extend(read(&path.with_extension("jsonl")));
        }
        let copy=dir.join("raw-export.jsonl");
        archive::export(&db,&db.group_sessions("s1").unwrap(),&copy).unwrap();
        let all=read(&copy);
        assert_eq!(all.len(),10000);
        assert_eq!(replay.len(),9800);
        assert_eq!(all.iter().filter(|v|v["play"].is_null() && v["reason"]=="gap").count(),200);
        assert!(all.iter().enumerate().all(|(i,v)|v["rid"]==format!("batch:{i}")));
        assert!(all.iter().filter(|v|!v["play"].is_null()).map(|v|&v["rid"]).eq(replay.iter().map(|v|&v["rid"])));
    }

    #[test]
    fn missing_picture_survives_merged_export_after_removing_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let w = 1_000_000;
        let tl = short_gap_timeline(&dir.join("live.flv"), w);
        let mut times = vec![2000, 119000];
        times.extend((0..36).map(|i| 125000 + i * 2000));
        times.push(220000);
        let receipt = setup(dir, w, &times, &[120000, 60000], &tl);
        let dbpath = dir.join("test.db");
        let target = dir.join("out.mp4");
        {
            let db = Db::open(&dbpath).unwrap();
            for c in &receipt.clips {
                seed(&db, &c.id, Path::new(&c.output));
            }
            let rows = db.group_sessions("s1").unwrap();
            let a = rows
                .iter()
                .map(|r| archive::locate(&db, r).unwrap())
                .collect::<Vec<_>>();
            archive::merge::merge(&a, &rows, &[120000, 60000], &[0, 0], &target, 180000).unwrap();
            seed(&db, "s3", &target);
            assert_eq!(
                track_times(&target.with_extension("jsonl")),
                vec![2000, 119000, 130000]
            );
            assert_eq!(summary(&target).gap, 36);
            for c in &receipt.clips {
                let p = Path::new(&c.output);
                for ext in ["jsonl", "chat.map.json", "chat.raw.jsonl"] {
                    std::fs::remove_file(p.with_extension(ext)).unwrap();
                }
            }
            db.exec_batch_for_test("DELETE FROM record_session WHERE id IN ('s1','s2')")
                .unwrap();
        }
        let db = Db::open(&dbpath).unwrap();
        let merged = db.get_session("s3").unwrap().unwrap();
        let copy = dir.join("export.jsonl");
        archive::export(&db, std::slice::from_ref(&merged), &copy).unwrap();
        let rows = read(&copy);
        assert_eq!(rows.len(), 39);
        for (i, v) in rows.iter().enumerate() {
            assert_eq!(v["rid"], format!("batch:{i}"));
            assert_eq!(v["t"], times[i]);
        }
        assert!(archive::export(&db, &[merged], &copy).is_err());
    }
    #[test]
    fn steady_time_after_missing_ten_seconds_is_not_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let mut tl = timeline::Timeline::default();
        let w = 100_000;
        let path = dir.path().join("live.flv");
        for (wall, media) in [(60, 60), (65, 60), (70, 60), (80, 70), (100, 90)] {
            tl.sample_chat_clock(0, w + wall * 1000, media * 1000);
            tl.update(
                &path,
                w,
                0,
                &timeline::Progress::fixed_at(media * 1000, None, w, w + wall * 1000),
            );
        }
        let receipt = setup(dir.path(), w, &[65000, 80000, 97000], &[90000], &tl);
        let out = Path::new(&receipt.clips[0].output);
        assert_eq!(
            track_times(&out.with_extension("jsonl")),
            vec![70000, 87000]
        );
        let s = summary(out);
        assert_eq!(s.gap + s.uncertain, 1);
        assert_eq!(s.raw, 3);
    }
    #[test]
    #[ignore = "百万条接收与归档压力测试"]
    fn million_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let w = 1_000_000;
        let (mut receipt, src) = short_gap_manifest(tmp.path(), w);
        receipt.clips.truncate(1);
        events(&src, w, 0..1_000_000);
        chat_tracks::freeze(
            &src,
            "s1",
            &Default::default(),
            1_000_000,
            0,
            0,
            Default::default(),
        )
        .unwrap();
        chat_tracks::build(&receipt, None, &[Some(1_000_000)]).unwrap();
        let s = summary(&src);
        assert_eq!(s.raw, 1_000_000);
        assert_eq!(s.raw, s.replay);
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed(&db, "s1", &src);
        let copy = tmp.path().join("export.jsonl");
        archive::export(&db, &db.group_sessions("s1").unwrap(), &copy).unwrap();
        assert_eq!(
            crate::fsutil::file_sha256(&copy).unwrap(),
            crate::fsutil::file_sha256(&src.with_extension("chat.raw.jsonl")).unwrap()
        );
    }

    #[test]
    fn buffered_then_partial_and_multiple_pauses() {
        use chat_clock::{ChatClock, Position};
        let mut c = ChatClock::default();
        for (wall, media) in [
            (60, 60),
            (65, 60),
            (70, 60),
            (72, 65),
            (76, 74),
            (78, 78),
            (90, 90),
        ] {
            c.observe(0, wall * 1000, media * 1000);
        }
        assert_eq!(c.position(0, 65000), Some(Position::At(65000)));
        assert!(!c.interrupted());
        for (wall, media) in [
            (60, 60),
            (65, 60),
            (70, 60),
            (80, 76),
            (90, 86),
            (95, 86),
            (100, 86),
            (110, 96),
        ] {
            c.observe(1, wall * 1000, media * 1000);
        }
        assert_eq!(c.position(1, 65000), Some(Position::Unclear));
        assert_eq!(c.position(1, 80000), Some(Position::At(76000)));
        assert_eq!(c.position(1, 95000), Some(Position::Gap));
        assert_eq!(c.position(1, 105000), Some(Position::At(91000)));
    }
    #[test]
    fn measured_tail_uses_continuous_media_and_stops_at_exclusive_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut tl = timeline::Timeline::default();
        let w = 1_000_000;
        let src = dir.path().join("live.flv");
        tl.update(
            &src,
            w,
            0,
            &timeline::Progress::fixed_at(67341, None, w, w + 67341),
        );
        setup(dir.path(), w, &[67344, 68202, 68483, 69000], &[68483], &tl);
        assert_eq!(
            track_times(&src.with_extension("jsonl")),
            vec![67344, 68202]
        );
        assert_eq!(summary(&src).uncertain, 2);
    }
    #[tokio::test]
    async fn same_file_replay_keeps_new_chat_or_retains_only_uncertain_boundary() {
        for mapped in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let w = 1_000_000;
            let (mut receipt, src) = short_gap_manifest(dir, w);
            receipt.clips.truncate(1);
            let mut tl = timeline::Timeline::default();
            tl.set_session("s1");
            tl.update(
                &src,
                w,
                0,
                &timeline::Progress::fixed_at(100000, None, w, w + 100000),
            );
            let cut = overlap::Cut {
                old_part: 0,
                new_part: 1,
                keep_video: 10,
                keep_audio: 10,
                audio_shift_us: 0,
                video_offset_us: 0,
                overlap_ms: 4000,
            };
            tl.update_spliced(
                &src,
                w,
                1,
                &timeline::Progress::fixed_at(10000, None, w + 100000, w + 110000),
                &cut,
            );
            if !mapped {
                let mut v = serde_json::to_value(&tl).unwrap();
                v.as_object_mut().unwrap().remove("clock");
                tl = serde_json::from_value(v).unwrap();
            }
            events(&src, w, [98000, 98000, 102000, 105000]);
            chat_tracks::freeze(&src, "s1", &tl, 4, 0, 0, Default::default()).unwrap();
            chat_tracks::protect(&src, &mut tl).await.unwrap();
            assert_eq!(tl.duration_ms(), if mapped { 106000 } else { 110000 });
            chat_tracks::build(&receipt, Some(&tl), &[Some(tl.duration_ms())]).unwrap();
            assert_eq!(
                track_times(&src.with_extension("jsonl")),
                if mapped {
                    vec![98000, 98000, 98000, 101000]
                } else {
                    vec![98000, 98000, 102000, 105000]
                }
            );
        }
    }
    #[tokio::test]
    async fn late_confirmed_overlap_keeps_locatable_new_chat_and_restores_unclear_overlap() {
        for mapped in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let w = 1_000_000;
            let (mut receipt, src) = short_gap_manifest(dir, w);
            receipt.clips.truncate(1);
            let mut tl = timeline::Timeline::default();
            tl.set_session("s1");
            tl.update(
                &src,
                w,
                0,
                &timeline::Progress::fixed_at(100_000, None, w, w + 100_000),
            );
            tl.gap(&src);
            // 实时未确定时先按原片累计新进程：墙钟 103s 开始，原始进度 10s，前 1.3s 是重放。
            tl.update(
                &src,
                w,
                1,
                &timeline::Progress::fixed_at(10_000, None, w + 103_000, w + 113_000),
            );
            let cut = overlap::Cut {
                old_part: 0,
                new_part: 1,
                keep_video: 10,
                keep_audio: 10,
                audio_shift_us: 0,
                video_offset_us: 0,
                overlap_ms: 1_300,
            };
            tl.apply_late_cut(&cut).unwrap();
            if !mapped {
                let mut value = serde_json::to_value(&tl).unwrap();
                value.as_object_mut().unwrap().remove("clock");
                tl = serde_json::from_value(value).unwrap();
            }
            // 98000 旧段消息；103500 落在重叠区的新消息；110000 恢复后的新内容消息。
            events(&src, w, [98000, 103500, 110000]);
            chat_tracks::freeze(&src, "s1", &tl, 3, 0, 0, Default::default()).unwrap();
            chat_tracks::protect(&src, &mut tl).await.unwrap();
            if mapped {
                assert_eq!(tl.cuts(), std::slice::from_ref(&cut));
                assert_eq!(tl.duration_ms(), 108_700);
                chat_tracks::build(&receipt, Some(&tl), &[Some(tl.duration_ms())]).unwrap();
                assert_eq!(summary(&src).raw, 3);
                assert_eq!(summary(&src).replay, 3);
                assert_eq!(
                    track_times(&src.with_extension("jsonl")),
                    vec![98000, 99200, 105700],
                    "可定位的重叠区新弹幕保留并映射到旧段对应位置，不误删"
                );
            } else {
                assert!(
                    tl.cuts().is_empty(),
                    "无法定位重叠区新弹幕时必须保留该处，撤销裁剪"
                );
                assert_eq!(tl.duration_ms(), 110_000);
                chat_tracks::build(&receipt, Some(&tl), &[Some(tl.duration_ms())]).unwrap();
                assert_eq!(
                    track_times(&src.with_extension("jsonl")),
                    vec![98000, 100500, 107000],
                    "原片时间轴下消息仍按原始接收墙钟保留"
                );
                assert_eq!(summary(&src).raw, 3);
                assert_eq!(summary(&src).replay, 3);
            }
        }
    }

    #[test]
    fn invalid_tail_is_preserved_and_never_counted_as_a_chat() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let w = 1_000_000;
        let (mut receipt, src) = short_gap_manifest(dir, w);
        receipt.clips.truncate(1);
        events(&src, w, [100, 100]);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(src.with_extension("jsonl"))
            .unwrap();
        f.write_all(b"{broken").unwrap();
        drop(f);
        chat_tracks::freeze(&src, "s1", &Default::default(), 3, 0, 0, Default::default()).unwrap();
        chat_tracks::build(&receipt, None, &[Some(1000)]).unwrap();
        let s = summary(&src);
        assert!(!s.complete);
        assert_eq!((s.raw, s.replay, s.invalid), (2, 2, 1));
        assert!(
            std::fs::read_to_string(src.with_extension("chat.raw.jsonl"))
                .unwrap()
                .contains("{broken")
        );
    }

    #[test]
    fn damaged_archive_cannot_replace_an_independent_export() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = Db::open(&root.join("test.db")).unwrap();
        let receipt = setup(
            root,
            1_000_000,
            &[100, 101, 101, 102],
            &[1000],
            &Default::default(),
        );
        let base = Path::new(&receipt.source);
        seed(&db, "s1", base);
        let rows = db.group_sessions("s1").unwrap();
        let copy = root.join("copy.jsonl");
        archive::export(&db, &rows, &copy).unwrap();
        let bytes = std::fs::read(&copy).unwrap();
        std::fs::write(base.with_extension("chat.raw.jsonl"), b"changed").unwrap();
        let new = root.join("new.jsonl");
        assert!(archive::export(&db, &rows, &new).is_err());
        assert!(!new.exists());
        assert_eq!(std::fs::read(&copy).unwrap(), bytes);
    }
    #[test]
    fn legacy_out_of_bounds_cannot_bleed_into_next_clip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let a = dir.join("a.jsonl");
        let b = dir.join("b.jsonl");
        std::fs::write(&a,"{\"t\":80000,\"c\":\"666\"}\n{\"t\":65000,\"c\":\"666\"}\n{\"t\":97000,\"c\":\"wrong\"}\n").unwrap();
        std::fs::write(&b, "{\"t\":1000,\"c\":\"ok\"}\n").unwrap();
        seed(&db, "s1", &a);
        seed(&db, "s2", &b);
        let rows = db.group_sessions("s1").unwrap();
        let out = dir.join("out.mp4");
        let chat =
            archive::merge::merge(&[None, None], &rows, &[90000, 10000], &[0, 0], &out, 100000)
                .unwrap();
        assert!(!chat.warnings.is_empty());
        assert_eq!(summary(&out).invalid, 1);
        assert_eq!(
            track_times(&out.with_extension("jsonl")),
            vec![65000, 80000, 91000]
        );
        assert!(!out.with_extension("chat.raw.jsonl").exists());
    }
}
