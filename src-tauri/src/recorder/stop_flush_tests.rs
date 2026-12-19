//! 录制进程停止与受控 HLS 连接隔离。
use super::tests::{dummy_child, stop_test_active, test_active};
use super::*;
use crate::platform::{Codec, StreamCandidate, StreamFormat};
use crate::proxy::media::{Backend, MediaInput, PrepareOptions, Verdict};
use crate::proxy::{Fault, Purpose, Route, Target};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct AllowBackend {
    failures: Arc<AtomicUsize>,
}

impl Backend for AllowBackend {
    fn current(&self, _route: &Route) -> bool {
        true
    }
    fn check_target(&self, _route: &Route, _target: &Target) -> Result<(), Verdict> {
        Ok(())
    }
    fn success(&self, _route: &Route, _target: &Target) {}
    fn failed(&self, _route: &Route, _target: &Target, _fault: Fault) -> Result<(), Verdict> {
        self.failures.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn revision(&self, _platform: &str, _purpose: Purpose) -> u64 {
        0
    }
    fn hold_active(&self, _route: &Route) -> Box<dyn Send> {
        Box::new(())
    }
}

struct SyntheticOrigin {
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SyntheticOrigin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn synthetic_origin() -> SyntheticOrigin {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind synthetic origin");
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = vec![0u8; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let text = String::from_utf8_lossy(&request[..n]);
                let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                let (content_type, body): (&str, &[u8]) = if path.starts_with("/live/index.m3u8") {
                    (
                        "application/vnd.apple.mpegurl",
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
                    )
                } else if path.starts_with("/live/a.flv") {
                    ("video/x-flv", b"FLV\x01\x05\x00\x00\x00\x09SYNTHETIC")
                } else {
                    ("text/plain", b"")
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    SyntheticOrigin {
        base: format!("http://127.0.0.1:{port}"),
        task,
    }
}

fn candidate_for(base: &str, format: StreamFormat, path: &str) -> StreamCandidate {
    StreamCandidate {
        id: "synthetic".into(),
        name: "synthetic".into(),
        weight: 1.0,
        format,
        codec: Some(Codec::H264),
        width: None,
        height: None,
        fps: None,
        bitrate_kbps: None,
        url: Some(format!("{base}{path}")),
        headers: BTreeMap::new(),
        attrs: BTreeMap::new(),
    }
}

fn controlled_route() -> Route {
    Route {
        platform: "douyin".into(),
        purpose: Purpose::Media,
        endpoint: Some("http://127.0.0.1:9".into()),
        direct: true,
        revision: 0,
        target_id: None,
    }
}

fn prepare_options(failures: &Arc<AtomicUsize>) -> PrepareOptions {
    PrepareOptions {
        backend: Some(Arc::new(AllowBackend {
            failures: failures.clone(),
        }) as Arc<dyn Backend>),
        allow_loopback: true,
        ..Default::default()
    }
}

async fn prepare_input(
    origin: &SyntheticOrigin,
    format: StreamFormat,
    path: &str,
    failures: &Arc<AtomicUsize>,
) -> MediaInput {
    crate::proxy::media::prepare_with(
        &controlled_route(),
        &candidate_for(&origin.base, format, path),
        prepare_options(failures),
    )
    .await
    .expect("prepare synthetic controlled input")
}

fn local_port(input: &MediaInput) -> u16 {
    url::Url::parse(&input.url)
        .expect("local url")
        .port()
        .expect("local port")
}

async fn local_reachable(input: &MediaInput) -> bool {
    TcpStream::connect(("127.0.0.1", local_port(input)))
        .await
        .is_ok()
}

async fn wait_local_closed(input: &MediaInput) -> bool {
    let port = local_port(input);
    for _ in 0..80 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[test]
fn build_command_sets_mpegts_flush_packets_and_keeps_old_args() {
    let command = build_command(
        Path::new("/tmp/live.flv"),
        "https://cdn.example.test/live.flv",
        &[],
        None,
        7,
        300,
    );
    let args: Vec<String> = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let format_at = args
        .windows(2)
        .position(|w| w[0] == "-segment_format" && w[1] == "mpegts")
        .expect("segment_format=mpegts");
    let flush_at = args
        .windows(2)
        .position(|w| w[0] == "-segment_format_options" && w[1] == "flush_packets=1")
        .expect("必须给内层 mpegts 开启 flush_packets=1");
    let reset_at = args
        .windows(2)
        .position(|w| w[0] == "-reset_timestamps" && w[1] == "1")
        .expect("reset_timestamps=1");
    assert!(
        format_at + 1 < flush_at && flush_at < reset_at,
        "参数顺序或旧选项被改动: {args:?}"
    );
    for pair in [
        ["-rw_timeout", "30000000"],
        ["-fflags", "+discardcorrupt"],
        ["-map", "0:V:0?"],
        ["-map", "0:a:0?"],
        ["-c", "copy"],
        ["-f", "segment"],
        ["-segment_time", "300"],
        ["-segment_format", "mpegts"],
        ["-segment_format_options", "flush_packets=1"],
        ["-reset_timestamps", "1"],
        ["-segment_start_number", "7"],
        ["-progress", "pipe:1"],
    ] {
        assert!(
            args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]),
            "缺少参数 {pair:?}: {args:?}"
        );
    }
    assert_eq!(
        args.last().map(String::as_str),
        Some("/tmp/live.part%04d.omnirec-ts")
    );
    assert!(
        !args
            .iter()
            .any(|arg| arg == "-xerror" || arg == "-err_detect"),
        "不能吞掉解码错误检查: {args:?}"
    );
}

#[tokio::test]
async fn request_stop_keeps_four_second_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    assert_eq!(RECORD_STOP_TIMEOUT, Duration::from_secs(4));
    let started = Instant::now();
    active.request_stop();
    let deadline = active.stop_deadline.expect("停止请求应设置原 4 秒截止");
    let delta = deadline.saturating_duration_since(started);
    assert!(
        delta >= Duration::from_millis(3900) && delta <= Duration::from_millis(4100),
        "停止截止被改动: {delta:?}"
    );
    let _ = active.poll_child();
    stop_test_active(&mut active).await;
}

#[tokio::test]
async fn poll_does_not_close_controlled_hls_before_sigint_grace() {
    let failures = Arc::new(AtomicUsize::new(0));
    let origin = synthetic_origin().await;
    let hls = prepare_input(&origin, StreamFormat::Hls, "/live/index.m3u8", &failures).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    active.media_input = Some(hls.clone());
    // 模拟刚发出 SIGINT、距离 4 秒截止还剩 4 秒：不能提前切断正常收尾。
    active.stop_deadline = Some(Instant::now() + RECORD_STOP_TIMEOUT);
    assert!(active.poll_child().is_none());
    assert!(
        hls.close_controlled_hls_for_stop(),
        "宽限期内的 poll 不应提前关闭受控 HLS 连接"
    );
    assert!(hls.failure().is_none());
    assert_eq!(failures.load(Ordering::SeqCst), 0);
    stop_test_active(&mut active).await;
    drop(origin);
}

#[tokio::test]
async fn poll_after_grace_closes_only_current_controlled_hls_session() {
    let failures = Arc::new(AtomicUsize::new(0));
    let origin = synthetic_origin().await;
    let first = prepare_input(&origin, StreamFormat::Hls, "/live/index.m3u8", &failures).await;
    let second = prepare_input(&origin, StreamFormat::Hls, "/live/index.m3u8", &failures).await;
    assert!(local_reachable(&first).await);
    assert!(local_reachable(&second).await);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    active.media_input = Some(first.clone());
    let deadline = Instant::now() + Duration::from_millis(1500);
    active.stop_deadline = Some(deadline);
    assert!(active.poll_child().is_none());
    assert!(
        wait_local_closed(&first).await,
        "SIGINT 宽限后仍阻塞应关闭当前这一路受控 HLS 会话连接"
    );
    assert!(
        !first.close_controlled_hls_for_stop(),
        "同一会话只应关闭一次"
    );
    assert!(local_reachable(&second).await, "另一路会话不能被连带关闭");
    assert!(second.close_controlled_hls_for_stop());
    assert!(wait_local_closed(&second).await);
    assert_eq!(
        active.stop_deadline,
        Some(deadline),
        "提前关连接不能取消原 4 秒截止"
    );
    assert!(first.failure().is_none() && second.failure().is_none());
    assert_eq!(failures.load(Ordering::SeqCst), 0, "关闭连接不应记代理故障");
    stop_test_active(&mut active).await;
    drop(origin);
}

#[tokio::test]
async fn poll_after_grace_leaves_controlled_raw_and_ordinary_direct_unchanged() {
    let failures = Arc::new(AtomicUsize::new(0));
    let origin = synthetic_origin().await;
    let raw = prepare_input(&origin, StreamFormat::Flv, "/live/a.flv", &failures).await;
    assert!(local_reachable(&raw).await);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    active.media_input = Some(raw.clone());
    active.stop_deadline = Some(Instant::now() + Duration::from_millis(1500));
    assert!(active.poll_child().is_none());
    assert!(local_reachable(&raw).await, "受控原始流连接不应被提前关闭");
    assert!(!raw.close_controlled_hls_for_stop());
    stop_test_active(&mut active).await;
    drop(raw);

    let direct_route = Route {
        platform: "douyin".into(),
        purpose: Purpose::Media,
        endpoint: None,
        direct: true,
        revision: 0,
        target_id: None,
    };
    let direct = crate::proxy::media::prepare_with(
        &direct_route,
        &candidate_for(
            "https://cdn.example.test",
            StreamFormat::Hls,
            "/live/index.m3u8",
        ),
        prepare_options(&failures),
    )
    .await
    .expect("prepare ordinary direct");
    assert!(!direct.close_controlled_hls_for_stop());
    assert!(direct.failure().is_none());
    assert_eq!(failures.load(Ordering::SeqCst), 0);
    drop(origin);
}

#[tokio::test]
async fn poll_at_old_deadline_still_force_kills_blocked_child() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.flv");
    let mut active = test_active("r1", "s1", &path, dummy_child(), "标题");
    active.stop_deadline = Some(Instant::now() - Duration::from_millis(1));
    assert!(active.poll_child().is_none());
    assert!(active.stop_deadline.is_none());
    let mut exited = false;
    for _ in 0..200 {
        if let Some(status) = active.poll_child() {
            assert!(!status.success(), "超时强杀后应是非零退出");
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(exited, "原 4 秒超时仍必须强杀未退出子进程");
    stop_test_active(&mut active).await;
}
