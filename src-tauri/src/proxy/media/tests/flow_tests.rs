// 回环合成源，只用各平台对应的共享组和生产代理，不访问账号或真实站点。
use super::super::share::{ShareContext, ShareKey, ShareRole, SharedStreamHub};
use super::*;

// 使用正式直连判定。MockBackend 的默认成功返回代表需换线的 proxy_retry，
// 会绕过普通直连的 media_network 分片补拉，导致百房测试与实际行为不同。
fn direct_backend() -> Arc<ManagerBackend> {
    Arc::new(ManagerBackend {
        manager: crate::proxy::ProxyManager::new(None, Default::default()),
    })
}

async fn pair(
    origin: &TestOrigin,
    hub: &Arc<SharedStreamHub>,
    backend: &Arc<ManagerBackend>,
    id: usize,
    platform: &str,
) -> (MediaInput, MediaInput) {
    let route = backend
        .manager
        .route(platform, Purpose::Media, None)
        .unwrap();
    assert!(route.direct && route.endpoint.is_none());
    let options = PrepareOptions {
        backend: Some(backend.clone()),
        allow_loopback: true,
        ..Default::default()
    };
    let (file, format) = if platform == "soop" {
        ("live.m3u8", StreamFormat::Hls)
    } else {
        ("live.flv", StreamFormat::Flv)
    };
    let mut cand = candidate(&origin.url(&format!("/{id}/{file}")), format, &[]);
    cand.attrs.insert("qn".into(), "1080".into());
    cand.attrs.insert("broadNo".into(), (id + 1).to_string());
    let mut watch = cand.clone();
    if platform == "douyu" {
        // 观看和录制分别取流，平台返回的原画估算码率可能不同。
        for (input, bit) in [(&mut cand, 5100), (&mut watch, 5230)] {
            input.bitrate_kbps = Some(bit);
            input.attrs.insert("qn".into(), "10000".into());
            input.attrs.insert("rate".into(), "0".into());
            input.attrs.insert("cdn".into(), "hw3a".into());
        }
    } else if platform == "douyin" {
        // 模拟两次独立 enter，核实追踪号后仅把回源地址替换成隔离的本地服务器。
        for (input, n) in [(&mut cand, 1), (&mut watch, 2)] {
            let log = format!("{id:033}{n}");
            let query = format!("unique_id={id}&sign=s{n}&expire={n}&t_id=100-{log}-test0{n}");
            input.url = Some(format!(
                "http://pull-flv-l11.douyincdn.com/{id}/{file}?{query}"
            ));
            crate::platform::douyin::mark_flv_trace(input, &log);
            input.url = Some(origin.url(&format!("/{id}/{file}?{query}")));
        }
    }
    let group = crate::platform::StreamGroup {
        name: "test".into(),
        priority: 0,
        candidates: vec![],
    };
    let prepare = |role| {
        let input = if role == ShareRole::Viewer {
            &watch
        } else {
            &cand
        };
        let ctx = ShareContext::new(
            role,
            platform,
            &id.to_string(),
            1,
            1,
            None,
            &group,
            input,
            1,
            role == ShareRole::Viewer,
        );
        prepare_shared_with(&route, input, ctx, options.clone(), hub.clone(), |_, _| {})
    };
    let (viewer, recorder) = tokio::join!(prepare(ShareRole::Viewer), prepare(ShareRole::Recorder));
    let pair = (viewer.unwrap(), recorder.unwrap());
    assert!(pair.0.is_shared() && pair.1.is_shared());
    if format == StreamFormat::Flv {
        assert!(pair.0.share_upstream_id().is_some());
        assert_eq!(pair.0.share_upstream_id(), pair.1.share_upstream_id());
    }
    pair
}

#[test]
fn douyin_only_shares_verified_traces_with_the_same_stream_and_scope() {
    let route = route_for("douyin", None, true);
    let group = crate::platform::StreamGroup {
        name: "c6 FLV".into(),
        priority: 0,
        candidates: vec![],
    };
    let make = |host: &str, trace: &str, log: &str, extra: &str| {
        let raw = format!("http://{host}/stage/a.flv?unique_id=room&t_id={trace}&{extra}");
        let mut input = candidate(&raw, StreamFormat::Flv, &[]);
        input.attrs.insert("qn".into(), "1080".into());
        crate::platform::douyin::mark_flv_trace(&mut input, log);
        assert_eq!(input.url.as_deref(), Some(raw.as_str()));
        input
    };
    let key = |input: &StreamCandidate| {
        let ctx = ShareContext::new(
            ShareRole::Viewer,
            "douyin",
            "room",
            1,
            1,
            None,
            &group,
            input,
            2,
            true,
        );
        ShareKey::build(&ctx, &route, input).unwrap()
    };
    let a = "A".repeat(34);
    let b = "B".repeat(34);
    let first = format!("100-{a}-abc123");
    let next = format!("100-{b}-def456");
    let cdn = "pull-flv-l11.douyincdn.com";
    let one = make(cdn, &first, &a, "expire=1&sign=first");
    let two = make(cdn, &next, &b, "expire=2&sign=next");
    let original = key(&one);
    assert_eq!(original, key(&two));
    for other in [
        make(cdn, &next, &a, "sign=next"),
        make(cdn, &next, "", "sign=next"),
        make(cdn, &next, &b, "t_id=other"),
        make(cdn, &next, &b, "extra=1"),
        make(cdn, &next, &b, "unique_id=other"),
        make(cdn, &next.replace("100-", "200-"), &b, "sign=next"),
        make(cdn, &next.replace("def456", "bad"), &b, "sign=next"),
        make(cdn, &next, &b, "k=0011223344556677&t=1800000000"),
        make("other.douyincdn.com.example.org", &next, &b, "sign=next"),
    ] {
        assert_ne!(original, key(&other));
    }
    for change in [
        ("room", "other"),
        ("stage/a.flv", "stage/b.flv"),
        ("l11.", "c11."),
        ("http:", "https:"),
    ] {
        let mut other = two.clone();
        other.url = other.url.map(|u| u.replace(change.0, change.1));
        assert_ne!(original, key(&other));
    }
    let mut changed = original.clone();
    changed.credential_generation += 1;
    assert_ne!(original, changed);

    let x0 = "pull-x0-t5.douyincdn.com";
    let h1 = "arch_hrchy=h1&exp_hrchy=h1";
    let h2 = "arch_hrchy=h1&exp_hrchy=h2";
    let base = key(&make(x0, &first, &a, h1));
    let second = make(x0, &next, &b, h2);
    assert_eq!(base, key(&second));
    assert!(second.url.as_deref().unwrap().ends_with(h2));
    for extra in [
        "arch_hrchy=h1",
        "arch_hrchy=h1&exp_hrchy=h3",
        "arch_hrchy=h1&exp_hrchy=h2&_neptune_token=other",
        "arch_hrchy=h1&exp_hrchy=h2&_report_type=other",
        "arch_hrchy=h1&exp_hrchy=h2&only_audio=1",
    ] {
        assert_ne!(base, key(&make(x0, &next, &b, extra)));
    }
    for (host, log, scope) in [
        (cdn, a.as_str(), "arch_hrchy=h1"),
        (x0, "", "arch_hrchy=h1"),
        (x0, &a, "arch_hrchy=h2"),
        (x0, &a, "arch_hrchy=h1&unique_id=other"),
        (x0, &a, "arch_hrchy=h1&arch_hrchy=h1"),
        (x0, &a, "arch_hrchy=h1&exp_hrchy=h1"),
    ] {
        let scoped = |value| {
            key(&make(
                host,
                &first,
                log,
                &format!("{scope}&exp_hrchy={value}"),
            ))
        };
        assert_ne!(scoped("h1"), scoped("h2"));
    }

    let signed = "k=0011223344556677&t=1800000000";
    let next_pair = "t=1800000001&k=8877665544332211";
    for other in [
        "pull-flv-e1.douyincdn.com",
        "pull-flv-h6-admin.douyincdn.com",
    ] {
        assert_ne!(
            key(&make(other, &first, &a, signed)),
            key(&make(other, &next, &b, next_pair))
        );
    }
    for host in ["pull-flv-c6.douyincdn.com", "pull-flv-h6.douyincdn.com"] {
        let base = key(&make(host, &first, &a, signed));
        assert_eq!(base, key(&make(host, &next, &b, next_pair)));
        assert_ne!(base, key(&make(host, &next, &a, next_pair)));
        for extra in [
            "",
            "k=0011223344556677",
            "t=1800000000",
            "k=other&t=1800000000",
            "k=0011223344556677&t=1800000000&t=1800000000",
            "k=0011223344556677&t=1800000000&scope=other",
            "k=0011223344556677&t=1800000000&only_audio=1",
        ] {
            assert_ne!(base, key(&make(host, &next, &b, extra)));
        }
    }
}

#[test]
fn douyu_original_shares_across_bitrate_drift_only_for_the_same_source() {
    let route = route_for("douyu", None, true);
    let group = crate::platform::StreamGroup {
        name: "线路".into(),
        priority: 0,
        candidates: vec![],
    };
    let key = |input: &StreamCandidate| {
        let ctx = ShareContext::new(
            ShareRole::Viewer,
            "douyu",
            "1",
            1,
            1,
            None,
            &group,
            input,
            1,
            true,
        );
        ShareKey::build(&ctx, &route, input).unwrap()
    };
    let mut rec = candidate(
        "https://hw3a.douyucdn2.cn/live/a.flv",
        StreamFormat::Flv,
        &[],
    );
    rec.attrs.insert("cdn".into(), "hw3a".into());
    for (qn, rate, shared) in [
        ("10000", "0", true),
        ("400", "4", false),
        ("10000", "4", false),
    ] {
        rec.attrs.insert("rate".into(), rate.into());
        rec.attrs.insert("qn".into(), qn.into());
        rec.bitrate_kbps = Some(5100);
        let mut viewer = rec.clone();
        viewer.bitrate_kbps = Some(5230);
        assert_eq!(key(&rec) == key(&viewer), shared);
        viewer.attrs.insert("cdn".into(), "hw3".into());
        assert_ne!(key(&rec), key(&viewer));
        viewer.attrs = rec.attrs.clone();
        viewer.url = Some("https://hw3a.douyucdn2.cn/live/b.flv".into());
        assert_ne!(key(&rec), key(&viewer));
    }
}
fn playlist(text: &str) -> Vec<u8> {
    canned_response(
        200,
        "OK",
        &[("Content-Type", "application/vnd.apple.mpegurl")],
        text.as_bytes(),
    )
}
async fn urls(client: &reqwest::Client, input: &MediaInput) -> Vec<String> {
    String::from_utf8(local_get(client, &input.url, &[]).await.2)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("http://127.0.0.1:"))
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn complete_range_and_get_share_success_and_rejection() {
    let origin = TestOrigin::start(handler(|req, stream| async move {
        let reply = if req.path().ends_with(".m3u8") {
            playlist(concat!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
                "#EXT-X-MEDIA-SEQUENCE:1\n",
                "#EXTINF:2,\na.ts\n",
                "#EXTINF:2,\nb.ts\n",
                "#EXTINF:2,\nc.ts\n"
            ))
        } else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if req.path().ends_with("c.ts") {
                canned_response(429, "Busy", &[("Retry-After", "91")], b"")
            } else {
                canned_response(200, "OK", &[], b"0123456789")
            }
        };
        send_bytes(stream, &reply).await
    }))
    .await;
    let hub = SharedStreamHub::new();
    let (viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
    let client = local_client();
    let (a, b) = tokio::join!(urls(&client, &viewer), urls(&client, &recorder));
    for i in 0..3 {
        let full = local_get(&client, &a[i], &[]);
        let ranged = local_get(&client, &b[i], &[("Range", "bytes=0-")]);
        let (full, ranged) = if i == 1 {
            let (r, f) = tokio::join!(biased; ranged,full);
            (f, r)
        } else {
            tokio::join!(biased;full,ranged)
        };
        if i == 2 {
            assert_eq!((full.0, ranged.0), (429, 429));
            for input in [&viewer, &recorder] {
                assert_eq!(
                    controlled_core(input)
                        .diagnostic
                        .as_ref()
                        .unwrap()
                        .rejection(),
                    Some((429, 91))
                );
            }
        } else {
            assert_eq!((full.0, ranged.0), (200, 206));
            assert_eq!(ranged.1["content-range"], "bytes 0-9/10");
            assert_eq!(full.2, b"0123456789");
            assert_eq!(full.2, ranged.2);
        }
    }
    for path in ["a", "b", "c"] {
        assert_eq!(origin.hits(&format!("/0/{path}.ts")), 1);
    }
    assert_eq!(
        local_get(&client, &b[0], &[("Range", "bytes=2-5")]).await.2,
        b"2345"
    );
    assert_eq!(origin.hits("/0/a.ts"), 1);
    assert_eq!(local_get(&client, &b[2], &[]).await.0, 429);
    assert_eq!(origin.hits("/0/c.ts"), 2);
}

#[tokio::test]
async fn soop_live_fetches_in_parallel_and_delivers_overlapping_windows_in_order() {
    let loads = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let origin = TestOrigin::start(handler(move |req, stream| {
        let loads = loads.clone();
        let gate = gate.clone();
        async move {
            let reply = if req.path().ends_with(".m3u8") {
                if loads.fetch_add(1, Ordering::SeqCst) == 0 {
                    playlist(concat!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
                        "#EXT-X-MEDIA-SEQUENCE:1\n",
                        "#EXTINF:2,\n1.ts\n",
                        "#EXTINF:2,\n2.ts\n",
                        "#EXTINF:2,\n3.ts\n",
                        "#EXTINF:2,\n4.ts\n"
                    ))
                } else {
                    playlist(concat!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
                        "#EXT-X-MEDIA-SEQUENCE:4\n",
                        "#EXTINF:2,\n4.ts\n",
                        "#EXTINF:2,\n5.ts\n",
                        "#EXTINF:2,\n6.ts\n#EXT-X-ENDLIST\n"
                    ))
                }
            } else {
                if req.path() == "/0/2.ts" {
                    tokio::time::timeout(Duration::from_secs(4), gate.notified())
                        .await
                        .unwrap();
                }
                if req.path() == "/0/4.ts" {
                    gate.notify_one();
                }
                canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "video/mp2t")],
                    &req.path().as_bytes()[3..4],
                )
            };
            send_bytes(stream, &reply).await;
        }
    }))
    .await;
    let hub = SharedStreamHub::new();
    let (viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
    recorder.for_recording();
    let client = local_client();
    assert_eq!(urls(&client, &viewer).await.len(), 4);
    let (status, headers, body) = local_get(&client, &recorder.url, &[("Range", "bytes=0-")]).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "video/mp2t");
    assert_eq!(body, b"23456");
    assert_eq!(origin.hits("/0/1.ts"), 0);
    for n in 2..=6 {
        assert_eq!(origin.hits(&format!("/0/{n}.ts")), 1);
    }
}

struct Sample {
    flv: Vec<u8>,
    manifest: String,
    segments: Vec<Vec<u8>>,
}
impl Sample {
    fn new(root: &std::path::Path) -> Self {
        Self::with_segment_seconds(root, 1)
    }

    fn with_segment_seconds(root: &std::path::Path, seconds: u32) -> Self {
        let duration = 8 * seconds;
        let gop = (20 * seconds).to_string();
        let run = |args: &[&str]| {
            assert!(std::process::Command::new(crate::ffmpeg::binary())
                .current_dir(root)
                .args(["-v", "error", "-nostdin"])
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        run(&[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=256x128:rate=20:duration={duration}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=sample_rate=48000:duration={duration}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            &gop,
            "-keyint_min",
            &gop,
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-f",
            "flv",
            "sample.flv",
        ]);
        run(&[
            "-i",
            "sample.flv",
            "-map",
            "0",
            "-c",
            "copy",
            "-hls_time",
            &seconds.to_string(),
            "-hls_playlist_type",
            "vod",
            "-hls_list_size",
            "0",
            "-hls_segment_filename",
            "s%d.ts",
            "live.m3u8",
        ]);
        Self {
            flv: std::fs::read(root.join("sample.flv")).unwrap(),
            manifest: std::fs::read_to_string(root.join("live.m3u8")).unwrap(),
            segments: (0..8)
                .map(|n| std::fs::read(root.join(format!("s{n}.ts"))).unwrap())
                .collect(),
        }
    }
    fn live_playlist(&self, initial: bool) -> Vec<u8> {
        let text = self.manifest.replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "");
        if initial {
            let end = text.find("s2.ts\n").unwrap() + "s2.ts\n".len();
            playlist(&text[..end])
        } else {
            playlist(&text)
        }
    }

    fn segment(&self, path: &str) -> Vec<u8> {
        let n = path
            .rsplit_once("/s")
            .unwrap()
            .1
            .strip_suffix(".ts")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        canned_response(
            200,
            "OK",
            &[("Content-Type", "video/mp2t")],
            &self.segments[n],
        )
    }
}
fn record(path: &std::path::Path, input: &MediaInput) -> tokio::process::Child {
    crate::recorder::build_command(path, &input.url, &[], Some(input), 0, 300)
        .spawn()
        .unwrap()
}
async fn check_recording(path: &std::path::Path, child: tokio::process::Child) -> Vec<String> {
    let result = tokio::time::timeout(Duration::from_secs(40), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(result.status.success());
    decoded_tracks(&crate::segment::part_name(path, 0)).await
}
async fn decoded_tracks(filename: &str) -> Vec<String> {
    let data = tokio::process::Command::new(crate::ffmpeg::binary())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-threads",
            "1",
            "-i",
            filename,
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "streamhash",
            "-hash",
            "sha256",
            "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(data.status.success());
    // FFmpeg 9 的 streamhash 加了 # 开头的版本、时间基等说明。
    let tracks: Vec<_> = String::from_utf8(data.stdout)
        .unwrap()
        .lines()
        .filter(|s| s.starts_with("0,") || s.starts_with("1,"))
        .map(|s| s.rsplit(',').next().unwrap().trim().to_owned())
        .collect();
    assert_eq!(tracks.len(), 2);
    tracks
}

#[tokio::test]
async fn recording_commit_rechecks_identity_stop_and_failed_spawn_before_publishing() {
    use crate::recorder::launch_recording;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.flv");
    let missing = dir.path().join("missing-ffmpeg");
    let cand = candidate("https://tx.flv.huya.com/src/a.flv", StreamFormat::Flv, &[]);
    let route = route_for("huya", None, true);
    let input = prepare_with(&route, &cand, options(&MockBackend::make()))
        .await
        .unwrap();
    let platform = "test-recording-commit";
    let generation = crate::credential::generation(platform);
    assert!(launch_recording(
        &missing,
        platform,
        generation + 1,
        &path,
        &input,
        300,
        || panic!("stale credentials")
    )
    .unwrap()
    .is_none());
    assert!(matches!(
        launch_recording(&missing, platform, generation, &path, &input, 300, || Err(
            AppError::User("stop".into())
        )),
        Err(AppError::User(_))
    ));
    assert!(matches!(
        launch_recording(
            &missing,
            platform,
            generation,
            &path,
            &input,
            300,
            || Ok(())
        ),
        Err(AppError::FfmpegMissing)
    ));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

// 100 个独立上游，各连一个播放器和一个真实 FFmpeg。先让所有消费者连接再放行。
async fn start_recordings(
    root: &std::path::Path,
    scenario: &str,
    pairs: &[(MediaInput, MediaInput)],
) -> Vec<(std::path::PathBuf, tokio::process::Child)> {
    use crate::ffmpeg::RECORDING_PROBES;
    use std::sync::atomic::Ordering;
    let before = RECORDING_PROBES.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    // 一次派发全部房间，使用正式开录的探测、凭据代次复验、文件预留和进程启动。
    let launches = pairs.iter().enumerate().map(|(i, (_, input))| {
        let path = root.join(format!("room-{scenario}-{i}.mp4"));
        let input = input.clone();
        tokio::spawn(async move {
            let platform = &controlled_core(&input).media_route.platform;
            let generation = crate::credential::generation(platform);
            let binary = crate::ffmpeg::recording_binary().await;
            let (reserved, child, _, _) = crate::recorder::launch_recording(
                &binary,
                platform,
                generation,
                &path,
                &input,
                300,
                || Ok(()),
            )
            .unwrap()
            .expect("unexpected account change");
            assert_eq!(reserved, path);
            (reserved, child)
        })
    });
    let children = futures_util::future::join_all(launches)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let probes = RECORDING_PROBES.load(Ordering::Relaxed) - before;
    println!(
        "launch={scenario} rooms={} probes={probes} elapsed={:?}",
        children.len(),
        started.elapsed()
    );
    assert!(probes <= 1, "a launch wave must reuse the recording binary");
    children
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "需要 FFmpeg、libx264 和足够的本机文件描述符，单独执行"]
async fn hundred_recordings_with_viewers_decode_and_share_downloads() {
    use futures_util::future::join_all;
    use futures_util::{stream, StreamExt};
    const N: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let sample = Arc::new(Sample::new(dir.path()));
    let source = decoded_tracks(dir.path().join("sample.flv").to_str().unwrap()).await;
    // 48 kHz AAC 的首个包比首个视频关键帧早 1024 个采样（FLV 时间基下 21 ms）。
    // 同时订阅时任一方都可能先建立连接。用独立的 FFmpeg 关键帧起点作晚加入基准，
    // 不把某个房间偶然拿到的音频前导包当作其他房间的基准。
    let late_path = dir.path().join("late.flv");
    assert!(std::process::Command::new(crate::ffmpeg::binary())
        .current_dir(dir.path())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-ss",
            "0.021",
            "-i",
            "sample.flv",
            "-map",
            "0",
            "-c",
            "copy",
            "late.flv"
        ])
        .status()
        .unwrap()
        .success());
    let late = decoded_tracks(late_path.to_str().unwrap()).await;
    assert_eq!(late[0], source[0]);
    let late_bytes = std::fs::metadata(late_path).unwrap().len();
    for (scenario, live, inject) in [
        ("soop", false, None),
        ("mixed", false, None),
        ("douyin", false, None),
        ("soop", true, None),
        ("soop", true, Some(0)),
        ("soop", true, Some(6)),
    ] {
        let backend = direct_backend();
        let hub = SharedStreamHub::new();
        let client = local_client();
        let (release, rx) = tokio::sync::watch::channel(false);
        let data = sample.clone();
        let faults = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let origin = TestOrigin::start(handler(move |req, mut stream| {
            let data = data.clone();
            let faults = faults.clone();
            let mut rx = rx.clone();
            async move {
                if req.path().ends_with(".m3u8") {
                    let reply = if live {
                        data.live_playlist(!*rx.borrow())
                    } else {
                        playlist(&data.manifest)
                    };
                    return send_bytes(stream, &reply).await;
                }
                if req.path().ends_with(".flv") {
                    let header = format!(
                        concat!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\n",
                            "Content-Length: {}\r\nConnection: close\r\n\r\n"
                        ),
                        data.flv.len()
                    );
                    stream.write_all(header.as_bytes()).await.unwrap();
                    stream.write_all(&data.flv[..32768]).await.unwrap();
                    rx.wait_for(|x| *x).await.unwrap();
                    send_bytes(stream, &data.flv[32768..]).await;
                } else {
                    rx.wait_for(|x| *x).await.unwrap();
                    if let Some(n) = inject.filter(|n| req.path().ends_with(&format!("/s{n}.ts"))) {
                        let room = req
                            .path()
                            .split('/')
                            .nth(1)
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        let first = faults.lock().unwrap().insert(room);
                        if first {
                            // 第七片增加 TCP 断开和声明长度截断，验证生产直连能原片补拉。
                            if n == 6 {
                                match room % 4 {
                                    0 => return,
                                    1 => {
                                        let mut bytes = data.segment(req.path());
                                        bytes.truncate(bytes.len() / 2);
                                        return send_bytes(stream, &bytes).await;
                                    }
                                    _ => {}
                                }
                            }
                            let code = if room % 2 == 0 { 200 } else { 503 };
                            return send_bytes(stream, &canned_response(code, "Test", &[], b""))
                                .await;
                        }
                    }
                    send_bytes(stream, &data.segment(req.path())).await;
                }
            }
        }))
        .await;
        let platform = |i: usize| {
            if scenario == "mixed" {
                ["bilibili", "douyu", "huya", "douyin", "soop"][i % 5]
            } else {
                scenario
            }
        };
        let pairs = join_all((0..N).map(|i| pair(&origin, &hub, &backend, i, platform(i)))).await;
        let recordings =
            start_recordings(dir.path(), &format!("{scenario}-{live}-{inject:?}"), &pairs).await;
        let watch = async |viewer: &MediaInput| {
            if viewer.is_soop_hls() {
                let mut next = 0;
                for _ in 0..2 {
                    let parts = urls(&client, viewer).await;
                    assert!(parts.len() == 8 || live && parts.len() == 3);
                    for part in &parts[next..] {
                        let mut reply = local_get(&client, part, &[]).await;
                        // 观看侧模拟播放器重试。录制必须自己补拉，观看延后验证缓存。
                        if inject == Some(next) && matches!(reply.0, 502 | 503) {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            reply = local_get(&client, part, &[]).await;
                        }
                        assert_eq!(reply.0, 200);
                        assert_eq!(reply.2, sample.segments[next]);
                        next += 1;
                    }
                    if next == 8 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(900)).await;
                }
                assert_eq!(next, 8);
            } else {
                let reply = local_get(&client, &viewer.url, &[]).await;
                assert_eq!(reply.0, 200);
                assert!(reply.2.starts_with(b"FLV") && reply.2.len() > sample.flv.len() / 2);
            }
        };
        let start = async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            release.send_replace(true);
        };
        tokio::join!(
            join_all(pairs.iter().map(|(viewer, _)| watch(viewer))),
            start
        );
        let hashes = stream::iter(recordings)
            .map(|(path, child)| async move { check_recording(&path, child).await })
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        let mut total = 0;
        // 所有消费者已结束，统一核对回源记录并保留失败房间的传输证据。
        let requests = origin.requests();
        let mut hits = HashMap::new();
        for r in &requests {
            *hits.entry(r.path()).or_insert(0usize) += 1;
        }
        let count = |key: &str| hits.get(key).copied().unwrap_or_default();
        let expected_bytes: usize = sample.segments.iter().map(Vec::len).sum();
        for (i, (_, input)) in pairs.iter().enumerate() {
            if platform(i) == "soop"
                && (hashes[i] != source
                    || input.failure().is_some()
                    || input.bytes_delivered() < expected_bytes as u64)
            {
                let ts: Vec<_> = (0..8).map(|n| count(&format!("/{i}/s{n}.ts"))).collect();
                println!("HLS room={i} live={live} fault_at={inject:?} delivered_with_manifests={} sample_bytes={} error={:?} queue={:?} manifests={} hits={ts:?}",input.bytes_delivered(),expected_bytes,input.failure(),input.recording_queue_delay(),count(&format!("/{i}/live.m3u8")));
            }
        }
        for (i, hash) in hashes.into_iter().enumerate() {
            let hls = platform(i) == "soop";
            assert_eq!(hash[0], source[0], "video room {i}");
            let input = &pairs[i].1;
            assert_eq!(input.failure(), None, "room {i}");
            if hls {
                assert_eq!(hash[1], source[1], "audio room {i}");
                for n in 0..8 {
                    assert_eq!(
                        count(&format!("/{i}/s{n}.ts")),
                        if inject == Some(n) { 2 } else { 1 }
                    );
                    total += 1;
                }
            } else {
                assert_eq!(count(&format!("/{i}/live.flv")), 1);
                // 看端先订阅时，若录制也在首个 tag 前加入，仍会从字节 0 收到完整正文。
                let expected = if input.bytes_delivered() == sample.flv.len() as u64 {
                    &source
                } else {
                    assert_eq!(input.share_join_order(), Some("watch_first"), "room {i}");
                    assert_eq!(input.bytes_delivered(), late_bytes, "room {i}");
                    &late
                };
                assert_eq!(hash[1], expected[1], "audio room {i}");
            }
        }
        let ranged = requests
            .iter()
            .filter(|r| r.path().ends_with(".ts") && r.header("range").is_some())
            .count();
        assert_eq!(ranged, 0);
        assert!(hub.hls_global_bytes() <= super::super::share::HLS_GLOBAL_MAX_BYTES);
        println!("scenario={scenario} live={live} fault_at={inject:?} decoded={N} unique_ts={total} ranged={ranged}");
        drop(pairs);
        assert_eq!(hub.hls_global_bytes(), 0);
    }
}

// 占满的是生产限流器的实际额度，不向外网制造负载。启动与中途两次拥塞后
// 必须和无拥塞基准逐轨解码一致，不能仅依据 FFmpeg 退出码判定。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "独占全局并发额度；需要 FFmpeg、libx264"]
async fn ffmpeg_survives_full_capacity_at_start_and_across_live_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let sample = Arc::new(Sample::new(dir.path()));
    let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sliding = live.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let sample = sample.clone();
        let sliding = sliding.clone();
        async move {
            let reply = if req.path().ends_with(".m3u8") {
                sample.live_playlist(sliding.load(Ordering::Acquire))
            } else {
                if req.path().starts_with("/1/") {
                    tokio::time::sleep(Duration::from_millis(1550)).await;
                }
                sample.segment(req.path())
            };
            send_bytes(stream, &reply).await;
        }
    }))
    .await;
    let backend = direct_backend();
    let hub = SharedStreamHub::new();
    let mut reference = None;
    for i in 0..3 {
        live.store(i == 2, Ordering::Release);
        let (_viewer, recorder) = pair(&origin, &hub, &backend, i, "soop").await;
        let core = controlled_core(&recorder);
        let path = dir.path().join(format!("test-{i}.mp4"));
        let other = Arc::new(Semaphore::new(256));
        let saturate = || {
            let mut held = Vec::new();
            while let Some(pair) = session::try_acquire_permits(&other) {
                held.push(pair);
            }
            assert_eq!(held.len(), 256);
            held
        };
        let mut held = if i == 1 { saturate() } else { Vec::new() };
        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut child = record(&path, &recorder);
        if i == 2 {
            tokio::time::timeout(Duration::from_secs(5), async {
                while origin.hits("/2/s2.ts") == 0 || core.sem.available_permits() != 32 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            held = saturate();
        }
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(if i == 1 { 6850 } else { 3200 })).await;
            assert!(child.try_wait().unwrap().is_none());
            assert!(core.sem.available_permits() < 32);
            live.store(false, Ordering::Release);
            drop(held);
        }
        if i == 1 {
            tokio::time::sleep(Duration::from_millis(1250)).await;
            let queued = recorder.recording_queue_delay();
            // 多个并发片的等待时间取并集，不能相加后直接达到 8 秒上限。
            assert!(queued > Duration::from_secs(6) && queued < Duration::from_millis(7600));
            assert_eq!(crate::segment::parts_total(&path), 0);
            let expired = crate::recorder::recording_trial_expired;
            assert!(!expired(started.elapsed(), &recorder, deadline));
            assert!(expired(
                Duration::from_secs(8) + queued,
                &recorder,
                deadline
            ));
            assert!(expired(
                started.elapsed(),
                &recorder,
                tokio::time::Instant::now()
            ));
            println!(
                "elapsed={:?} queue={queued:?} bytes=0 trial=active",
                started.elapsed()
            );
        }
        let hash = check_recording(&path, child).await;
        assert_eq!(reference.get_or_insert_with(|| hash.clone()), &hash);
        for n in 0..8 {
            assert_eq!(origin.hits(&format!("/{i}/s{n}.ts")), 1);
        }
        assert_eq!(recorder.failure(), None);
        println!("case={i} segments=8 decode=identical");
    }
}

#[tokio::test]
async fn session_limit_queues_releases_and_cancels_on_close() {
    let core = session::resource_tests::test_core("douyu", "https://tc-tct.douyucdn.cn/a.flv");
    let first = session::acquire_permits(&core).await.unwrap();
    let waiting = session::acquire_permits(&core);
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(first);
    let second = waiting.await.unwrap();
    let cancelled = session::acquire_permits(&core);
    tokio::pin!(cancelled);
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    core.shutdown();
    assert!(cancelled.await.is_none());
    drop(second);
    assert_eq!(core.sem.available_permits(), 1);
}

#[tokio::test]
#[ignore = "独占实例并发额度，验证 32/240/256 请求排队、超时和回收"]
async fn saturated_viewers_leave_recording_capacity_and_timeout_is_bounded() {
    let backend = direct_backend();
    let hub = SharedStreamHub::new();
    let origin = TestOrigin::start(handler(|req, stream| async move {
        let reply = if req.path().ends_with(".m3u8") {
            playlist(concat!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
                "#EXT-X-MEDIA-SEQUENCE:1\n",
                "#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXT-X-ENDLIST\n"
            ))
        } else {
            canned_response(200, "OK", &[], b"0123456789")
        };
        send_bytes(stream, &reply).await
    }))
    .await;
    let pairs =
        futures_util::future::join_all((0..9).map(|i| pair(&origin, &hub, &backend, i, "soop")))
            .await;
    let client = local_client();
    let local_parts = urls(&client, &pairs[0].0).await;
    let viewer = urls(&client, &pairs[8].0).await;
    let recorder = &pairs[8].1;
    let parts = urls(&client, recorder).await;
    recorder.for_recording();
    let mut held = Vec::new();
    for n in 0..240 {
        held.push(
            session::acquire_permits(controlled_core(&pairs[n / 32].0))
                .await
                .unwrap(),
        );
    }
    // 未命中的独立资源仍须排队。观看先请求后，录制合流可使用预留名额。
    let local = local_get(&client, &local_parts[0], &[]);
    let global = local_get(&client, &viewer[0], &[]);
    tokio::pin!(local, global);
    let within = Duration::from_millis(150);
    assert!(tokio::time::timeout(within, &mut local).await.is_err());
    assert!(tokio::time::timeout(within, &mut global).await.is_err());
    assert_eq!(origin.hits("/8/a.ts"), 0);
    let share = local_get(&client, &parts[0], &[]);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), share)
            .await
            .unwrap()
            .0,
        200
    );
    assert_eq!(global.await.0, 200);
    assert_eq!(origin.hits("/8/a.ts"), 1);
    drop(held.remove(0));
    assert_eq!(local.await.0, 200);
    for _ in 0..17 {
        held.push(
            session::acquire_permits(controlled_core(recorder))
                .await
                .unwrap(),
        );
    }
    // 所有全局额度占满，缓存的整片和局部范围仍能立即交付。
    let range = local_get(&client, &parts[0], &[("Range", "bytes=2-5")]);
    let (status, _, data) = tokio::time::timeout(Duration::from_secs(1), range)
        .await
        .unwrap();
    assert_eq!(status, 206);
    assert_eq!(data, b"2345");
    assert_eq!(local_get(&client, &viewer[0], &[]).await.0, 200);
    assert_eq!(origin.hits("/8/a.ts"), 1);
    let start = std::time::Instant::now();
    let (first, second) = tokio::join!(
        local_get(&client, &parts[1], &[]),
        local_get(&client, &viewer[1], &[])
    );
    assert_eq!((first.0, second.0), (503, 503));
    assert!(start.elapsed() >= Duration::from_secs(8));
    assert_eq!(origin.hits("/8/b.ts"), 0);
    assert_eq!(recorder.failure(), Some("media_busy"));
    assert_eq!(pairs[8].0.failure(), Some("media_busy"));
    let delay = recorder.recording_queue_delay();
    assert!(delay > Duration::from_secs(7) && delay <= Duration::from_secs(8));
    drop(held);
    assert_eq!(local_get(&client, &parts[1], &[]).await.0, 200);
    assert_eq!(
        local_get(&client, &viewer[1], &[("Range", "bytes=0-")])
            .await
            .0,
        206
    );
    assert_eq!(recorder.failure(), None);
    assert_eq!(pairs[8].0.failure(), None);
    assert_eq!(controlled_core(recorder).sem.available_permits(), 32);
    assert_eq!(origin.hits("/8/b.ts"), 1);
}

#[tokio::test]
async fn soop_missing_sequence_stops_instead_of_silently_skipping() {
    let loads = AtomicUsize::new(0);
    let origin = TestOrigin::start(handler(move |req, stream| {
        let first = req.path().ends_with(".m3u8") && loads.fetch_add(1, Ordering::SeqCst) == 0;
        async move {
            let reply = if req.path().ends_with(".m3u8") {
                let id = if first { 1 } else { 3 };
                playlist(&format!(
                    concat!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n",
                        "#EXT-X-MEDIA-SEQUENCE:{}\n#EXTINF:1,\n{}.ts\n"
                    ),
                    id, id
                ))
            } else {
                canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"sample")
            };
            send_bytes(stream, &reply).await;
        }
    }))
    .await;
    let hub = SharedStreamHub::new();
    let (_viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
    recorder.for_recording();
    let mut response = local_client()
        .get(&recorder.url)
        .send()
        .await
        .expect("response");
    assert_eq!(&response.chunk().await.unwrap().unwrap()[..], b"sample");
    assert!(response.chunk().await.is_err());
    assert_eq!(recorder.failure(), Some("media_upstream"));
    assert_eq!(origin.hits("/0/3.ts"), 0);
}

// 滚动直播在第 5 片注入故障，首次拿到已结束清单时在首片注入。不能只看退出码。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "需要 FFmpeg、libx264，逐轨比较空片、503 和传输中断恢复结果"]
async fn soop_retry_before_delivery_keeps_both_tracks_complete() {
    let dir = tempfile::tempdir().unwrap();
    let sample = Arc::new(Sample::new(dir.path()));
    let reference = decoded_tracks(dir.path().join("sample.flv").to_str().unwrap()).await;
    for fault in ["ended", "empty", "503", "truncated", "disconnect"] {
        let ended = fault == "ended";
        let failed_part = if ended { 0 } else { 4 };
        let data = sample.clone();
        let initial = AtomicUsize::new(0);
        let attempts = AtomicUsize::new(0);
        let origin = TestOrigin::start(handler(move |req, stream| {
            let reply = if req.path().ends_with(".m3u8") {
                data.live_playlist(!ended && initial.fetch_add(1, Ordering::SeqCst) == 0)
            } else if req.path().ends_with(if ended { "s0.ts" } else { "s4.ts" })
                && attempts.fetch_add(1, Ordering::SeqCst) == 0
            {
                match fault {
                    "ended" | "empty" => canned_response(200, "OK", &[], b""),
                    "503" => canned_response(503, "Busy", &[], b""),
                    "truncated" => {
                        let mut bytes = data.segment(req.path());
                        bytes.truncate(bytes.len() / 2);
                        bytes
                    }
                    _ => Vec::new(),
                }
            } else {
                data.segment(req.path())
            };
            async move { send_bytes(stream, &reply).await }
        }))
        .await;
        let backend = direct_backend();
        let hub = SharedStreamHub::new();
        let (_viewer, recorder) = pair(&origin, &hub, &backend, 0, "soop").await;
        let path = dir.path().join(format!("{fault}.mp4"));
        let hash = check_recording(&path, record(&path, &recorder)).await;
        assert_eq!(hash, reference, "{fault}");
        for n in 0..8 {
            assert_eq!(
                origin.hits(&format!("/0/s{n}.ts")),
                if n == failed_part { 2 } else { 1 },
                "{fault} s{n}"
            );
        }
        assert_eq!(recorder.failure(), None, "{fault}");
        println!("fault={fault} attempts=2 segments=8 decode=identical");
    }
}

fn two_segment_playlist(end: bool) -> Vec<u8> {
    let list = concat!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n",
        "#EXTINF:1,\na.ts\n#EXTINF:1,\nb.ts\n"
    );
    if end {
        playlist(&format!("{list}#EXT-X-ENDLIST\n"))
    } else {
        playlist(list)
    }
}

#[tokio::test]
async fn soop_retry_stops_on_rejection_or_second_failure() {
    let origin = TestOrigin::start(handler(move |req, stream| async move {
        let reply = if req.path().ends_with(".m3u8") {
            two_segment_playlist(false)
        } else if req.path().ends_with("a.ts") {
            canned_response(200, "OK", &[], b"first")
        } else {
            let code = req.path().split('/').nth(1).unwrap().parse().unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            canned_response(code, "Test", &[("Retry-After", "91")], b"")
        };
        send_bytes(stream, &reply).await
    }))
    .await;
    let hub = SharedStreamHub::new();
    let client = local_client();
    let backend = direct_backend();
    for code in [401, 403, 404, 412, 429, 200, 500, 502, 503, 504] {
        let (_viewer, recorder) = pair(&origin, &hub, &backend, code, "soop").await;
        recorder.for_recording();
        let mut response = client.get(&recorder.url).send().await.expect("response");
        assert_eq!(&response.chunk().await.unwrap().unwrap()[..], b"first");
        assert!(response.chunk().await.is_err(), "{code}");
        assert_eq!(
            origin.hits(&format!("/{code}/b.ts")),
            if code == 200 || code >= 500 { 2 } else { 1 }
        );
        assert_eq!(recorder.failure(), Some("media_upstream"));
        if code == 429 {
            assert_eq!(
                controlled_core(&recorder)
                    .diagnostic
                    .as_ref()
                    .unwrap()
                    .rejection(),
                Some((429, 91))
            );
        }
    }
}

#[tokio::test]
#[ignore = "独占网络额度，验证共享下载成功和未缓存空片的等待者"]
async fn hls_followers_do_not_borrow_network_slots() {
    let (release, rx) = tokio::sync::watch::channel(false);
    let origin = TestOrigin::start(handler(move |req, stream| {
        let mut rx = rx.clone();
        async move {
            let reply = if req.path().ends_with(".m3u8") {
                two_segment_playlist(true)
            } else {
                rx.wait_for(|x| *x).await.unwrap();
                let data: &[u8] = if req.path().ends_with("b.ts") {
                    b""
                } else {
                    b"0123456789"
                };
                canned_response(200, "OK", &[], data)
            };
            send_bytes(stream, &reply).await;
        }
    }))
    .await;
    let hub = SharedStreamHub::new();
    let (viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
    let client = local_client();
    let a = urls(&client, &viewer).await;
    let b = urls(&client, &recorder).await;
    recorder.for_recording();
    let first = local_get(&client, &a[0], &[]);
    tokio::pin!(first);
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut first)
        .await
        .is_err());
    assert_eq!(origin.hits("/0/a.ts"), 1);
    let other = Arc::new(Semaphore::new(256));
    let mut held = Vec::new();
    while let Some(permits) = session::try_acquire_permits(&other) {
        held.push(permits);
    }
    assert_eq!(held.len(), 255);
    let next = local_get(&client, &b[0], &[("Range", "bytes=0-")]);
    tokio::pin!(next);
    assert!(tokio::time::timeout(Duration::from_millis(150), &mut next)
        .await
        .is_err());
    assert_eq!(controlled_core(&recorder).sem.available_permits(), 32);
    assert_eq!(recorder.recording_queue_delay(), Duration::ZERO);
    release.send_replace(true);
    let (full, range) = tokio::join!(first, next);
    assert_eq!((full.0, range.0), (200, 206));
    assert_eq!(full.2, range.2);
    assert_eq!(origin.hits("/0/a.ts"), 1);
    drop(held);
    assert_eq!(local_get(&client, &a[1], &[]).await.0, 502);
    assert_eq!(local_get(&client, &b[1], &[]).await.0, 502);
    assert_eq!(origin.hits("/0/b.ts"), 2);
}

// 大片超过缓存上限时已经把前缀交给 FFmpeg，不能在半片后再拼接一个完整分片。
#[tokio::test]
async fn soop_partial_delivery_never_restarts_the_same_segment() {
    let (release, rx) = tokio::sync::watch::channel(false);
    let origin = TestOrigin::start(handler(move |req, mut stream| {
        let mut rx = rx.clone();
        async move {
            if req.path().ends_with(".m3u8") {
                return send_bytes(
                    stream,
                    &playlist(concat!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n",
                        "#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2,\na.ts\n"
                    )),
                )
                .await;
            }
            let length = (super::super::share::HLS_MAX_SEGMENT_BYTES + 1).to_string();
            let reply = canned_response(200, "OK", &[("Content-Length", &length)], b"ts-prefix");
            stream.write_all(&reply).await.unwrap();
            let _ = rx.wait_for(|done| *done).await;
        }
    }))
    .await;
    let backend = direct_backend();
    let hub = SharedStreamHub::new();
    let (_viewer, recorder) = pair(&origin, &hub, &backend, 0, "soop").await;
    recorder.for_recording();
    let mut response = local_client()
        .get(&recorder.url)
        .send()
        .await
        .expect("response");
    assert_eq!(&response.chunk().await.unwrap().unwrap()[..], b"ts-prefix");
    release.send_replace(true);
    assert!(response.chunk().await.is_err());
    assert_eq!(recorder.failure(), Some("media_network"));
    assert_eq!(origin.hits("/0/a.ts"), 1);
}

// 首次响应慢和补拉超时必须分开计时。首个请求的等待不应挤掉唯一一次补拉机会。
#[tokio::test]
async fn soop_slow_first_response_still_allows_one_bounded_retry() {
    for slow_retry in [false, true] {
        let lists = AtomicUsize::new(0);
        let attempts = AtomicUsize::new(0);
        let origin = TestOrigin::start(handler(move |req, stream| {
            let is_list = req.path().ends_with(".m3u8");
            let end = is_list && lists.fetch_add(1, Ordering::SeqCst) > 0;
            let first =
                req.path().ends_with("b.ts") && attempts.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                let reply = if is_list {
                    two_segment_playlist(end)
                } else if req.path().ends_with("a.ts") {
                    canned_response(200, "OK", &[], b"first")
                } else if first {
                    if !slow_retry {
                        tokio::time::sleep(Duration::from_millis(2100)).await;
                    }
                    canned_response(503, "Busy", &[], b"")
                } else {
                    if slow_retry {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    canned_response(200, "OK", &[], b"second")
                };
                send_bytes(stream, &reply).await
            }
        }))
        .await;
        let hub = SharedStreamHub::new();
        let (_viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
        recorder.for_recording();
        let mut response = local_client()
            .get(&recorder.url)
            .send()
            .await
            .expect("response");
        assert_eq!(&response.chunk().await.unwrap().unwrap()[..], b"first");
        let body = tokio::time::timeout(Duration::from_secs(4), response.bytes())
            .await
            .unwrap();
        if slow_retry {
            assert!(body.is_err());
            assert_eq!(recorder.failure(), Some("media_transfer_timeout"));
        } else {
            assert_eq!(&body.unwrap()[..], b"second");
            assert_eq!(recorder.failure(), None);
        }
        assert_eq!(origin.hits("/0/b.ts"), 2);
    }
}

// 强制末片先失败，前两片在同一轮写入本机 HTTP。即使读端很慢，也必须
// 收齐这两片，随后收到断流信号。错误不能吞掉，后续分片也不允许越过缺口。
#[tokio::test]
async fn soop_terminal_error_preserves_every_preceding_byte() {
    for (size, status) in [(72_192, 403), (180_000, 503), (2_310_144, 403)] {
        let failed = Arc::new(tokio::sync::Notify::new());
        let attempts = AtomicUsize::new(0);
        let origin = TestOrigin::start(handler(move |req, stream| {
            let failed = failed.clone();
            let last = req.path().ends_with("c.ts");
            let terminal = last && (status == 403 || attempts.fetch_add(1, Ordering::SeqCst) != 0);
            async move {
                let reply = if req.path().ends_with(".m3u8") {
                    playlist(concat!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
                        "#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXTINF:2,\nc.ts\n#EXT-X-ENDLIST\n"
                    ))
                } else if last {
                    canned_response(status, "Failed", &[], b"")
                } else {
                    let first = req.path().ends_with("a.ts");
                    if first {
                        failed.notified().await;
                    }
                    canned_response(200, "OK", &[], &vec![if first { 1 } else { 2 }; size])
                };
                send_bytes(stream, &reply).await;
                if terminal {
                    failed.notify_one();
                }
            }
        }))
        .await;
        let hub = SharedStreamHub::new();
        let (_viewer, recorder) = pair(&origin, &hub, &direct_backend(), 0, "soop").await;
        recorder.for_recording();
        let mut response = local_client()
            .get(&recorder.url)
            .header("Range", "bytes=0-")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        if size > 1_000_000 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let mut data = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => data.extend_from_slice(&chunk),
                Err(err) if !err.is_timeout() => break,
                other => panic!("missing HTTP body error: {other:?}"),
            }
        }
        assert_eq!(data.len(), 2 * size, "status={status}");
        assert!(data[..size].iter().all(|v| *v == 1));
        assert!(data[size..].iter().all(|v| *v == 2));
        assert_eq!(recorder.failure(), Some("media_upstream"));
        assert_eq!(origin.hits("/0/c.ts"), if status == 503 { 2 } else { 1 });
    }
}

// 每组 25 间，单片 2 秒。前 7 片均可用，末片先拒绝、晚拒绝或补拉恢复。
// 64 MiB 缓存不足以容纳全部内容，观看可能重新回源，不以命中次数代替成片校验。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "需要 FFmpeg、libx264 和足够的文件描述符，百房同时看录并检查尾片"]
async fn soop_hundred_viewers_and_recordings_keep_the_valid_tail() {
    use futures_util::{future::join_all, stream, StreamExt};
    let dir = tempfile::tempdir().unwrap();
    let sample = Arc::new(Sample::with_segment_seconds(dir.path(), 2));
    let prefix = dir.path().join("first-seven.ts");
    std::fs::write(&prefix, sample.segments[..7].concat()).unwrap();
    let seven = decoded_tracks(prefix.to_str().unwrap()).await;
    let eight = decoded_tracks(dir.path().join("sample.flv").to_str().unwrap()).await;
    assert_ne!(seven, eight);
    let (release, rx) = tokio::sync::watch::channel(false);
    let data = sample.clone();
    let attempts = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let origin = TestOrigin::start(handler(move |req, stream| {
        let mut rx = rx.clone();
        let data = data.clone();
        let attempts = attempts.clone();
        async move {
            let path = req.path();
            if path.ends_with(".m3u8") {
                let playlist = data.live_playlist(!*rx.borrow());
                return send_bytes(stream, &playlist).await;
            }
            rx.wait_for(|v| *v).await.unwrap();
            let id = path.split('/').nth(1).unwrap().parse::<usize>().unwrap();
            let slow = ["s6.ts", "s5.ts", "s7.ts", "s6.ts"][id % 4];
            if path.ends_with(slow) {
                tokio::time::sleep(Duration::from_millis(480)).await;
            }
            if path.ends_with("s7.ts") {
                if id % 4 != 3 {
                    return send_bytes(stream, &canned_response(403, "Denied", &[], b"")).await;
                }
                let first = attempts.lock().unwrap().insert(id);
                if first {
                    return send_bytes(stream, &canned_response(503, "Busy", &[], b"")).await;
                }
            }
            send_bytes(stream, &data.segment(path)).await
        }
    }))
    .await;
    let backend = direct_backend();
    let hub = SharedStreamHub::new();
    let pairs = join_all((0..100).map(|i| pair(&origin, &hub, &backend, i, "soop"))).await;
    let children = start_recordings(dir.path(), "tail", &pairs).await;
    let client = local_client();
    let watch = async |i: usize, viewer: &MediaInput| {
        let mut next = 0;
        for _ in 0..2 {
            let parts = urls(&client, viewer).await;
            for part in &parts[next..] {
                let mut reply = local_get(&client, part, &[]).await;
                if next == 7 && i % 4 == 3 && reply.0 == 503 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    reply = local_get(&client, part, &[]).await;
                }
                if next == 7 && i % 4 != 3 {
                    assert_eq!(reply.0, 403);
                } else {
                    assert_eq!(reply.0, 200);
                    assert_eq!(reply.2, sample.segments[next]);
                }
                next += 1;
            }
            if next == 8 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
        panic!("viewer {i}: incomplete playlist");
    };
    tokio::join!(
        join_all(pairs.iter().enumerate().map(|(i, (v, _))| watch(i, v))),
        async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            release.send_replace(true);
        }
    );
    let hashes = stream::iter(children)
        .map(|(path, child)| async move { check_recording(&path, child).await })
        .buffered(4)
        .collect::<Vec<_>>()
        .await;
    let mut matched = [0; 4];
    for (i, hash) in hashes.iter().enumerate() {
        let recovered = i % 4 == 3;
        let failure = pairs[i].1.failure();
        if hash == if recovered { &eight } else { &seven }
            && failure == (!recovered).then_some("media_upstream")
        {
            matched[i % 4] += 1;
        } else {
            println!("room={i} failure={failure:?} decoded={hash:?}");
        }
    }
    println!("tail slow7/slow6/late403/recovered503={matched:?}");
    assert_eq!(matched, [25; 4]);
    drop(pairs);
    assert_eq!(hub.hls_global_bytes(), 0);
}
