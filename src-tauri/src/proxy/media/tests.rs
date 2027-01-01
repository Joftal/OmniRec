//! 本机可控合成源集成测试：覆盖有效路径与拒绝路径（不访问真实站点，不接触真实账号数据）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::HeaderMap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use url::Url;

use super::egress::{send_request_with_timeout, RequestSpec, TlsExtra};
use super::policy::platform_media_suffixes;
use super::session::Core;
use super::*;
use crate::platform::{Codec, StreamCandidate, StreamFormat};

// ===== 路由管理器替身 =====

#[derive(Default)]
struct MockState {
    current: bool,
    block_targets: HashMap<String, &'static str>,
    fail_next: VecDeque<Result<(), &'static str>>,
    default_fail: Option<&'static str>,
    success: Vec<String>,
    failures: Vec<(String, String)>,
    revision: u64,
}

struct MockBackend {
    state: Mutex<MockState>,
    active: Arc<AtomicUsize>,
}

impl MockBackend {
    fn make() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockState {
                current: true,
                ..Default::default()
            }),
            active: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut MockState) -> R) -> R {
        let mut guard = self.state.lock().unwrap();
        f(&mut guard)
    }

    fn blockers(&self) -> Vec<String> {
        self.with(|s| s.success.clone())
    }

    fn failures(&self) -> Vec<(String, String)> {
        self.with(|s| s.failures.clone())
    }
}

fn target_key(target: &Target) -> String {
    format!("{}:{}", target.host, target.port)
}

fn fault_label(fault: &Fault) -> &'static str {
    match fault {
        Fault::TemporaryEndpoint => "temporary_endpoint",
        Fault::TemporaryTarget => "temporary_target",
        Fault::Config("proxy_auth") => "config_auth",
        Fault::Config("proxy_tls") => "config_tls",
        Fault::Config("proxy_cert") => "config_cert",
        Fault::Config("proxy_protocol") => "config_protocol",
        Fault::Config("proxy_config") => "config_proxy",
        Fault::Config(_) => "config_other",
        Fault::Restricted => "restricted",
        Fault::Other => "other",
    }
}

struct LeaseGuard(Arc<AtomicUsize>);

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 直接委托真实路由管理器的测试后端：覆盖临时直连、恢复与稳定会话策略，
/// 不依赖全局单例或网络。
struct ManagerBackend {
    manager: Arc<crate::proxy::ProxyManager>,
}

impl Backend for ManagerBackend {
    fn current(&self, route: &Route) -> bool {
        self.manager.current(route)
    }

    fn check_target(&self, route: &Route, target: &Target) -> Result<(), Verdict> {
        self.manager
            .check_session_target(route, target)
            .map_err(super::verdict_from_blocked)
    }

    fn success(&self, route: &Route, target: &Target) {
        self.manager.success(route, target);
    }

    fn failed(&self, route: &Route, target: &Target, fault: Fault) -> Result<(), Verdict> {
        self.manager
            .failed(route, target, fault)
            .map(|_| ())
            .map_err(super::verdict_from_blocked)
    }

    fn revision(&self, platform: &str, purpose: Purpose) -> u64 {
        self.manager.revision(platform, purpose)
    }

    fn hold_active(&self, route: &Route) -> Box<dyn Send> {
        Box::new(self.manager.active(route))
    }
}

impl Backend for MockBackend {
    fn current(&self, _route: &Route) -> bool {
        self.with(|s| s.current)
    }

    fn check_target(&self, _route: &Route, target: &Target) -> Result<(), Verdict> {
        let key = target_key(target);
        self.with(|s| match s.block_targets.get(&key).copied() {
            Some(code) => Err(Verdict {
                code,
                message: format!("blocked {code}"),
            }),
            None => Ok(()),
        })
    }

    fn success(&self, _route: &Route, target: &Target) {
        let key = target_key(target);
        self.with(|s| s.success.push(key));
    }

    fn failed(&self, _route: &Route, target: &Target, fault: Fault) -> Result<(), Verdict> {
        let key = target_key(target);
        let label = fault_label(&fault).to_string();
        self.with(|s| {
            s.failures.push((key, label));
            let outcome = match s.fail_next.pop_front() {
                Some(outcome) => outcome,
                None => match s.default_fail {
                    Some(code) => Err(code),
                    None => Ok(()),
                },
            };
            outcome.map_err(|code| Verdict {
                code,
                message: format!("failed {code}"),
            })
        })
    }

    fn revision(&self, _platform: &str, _purpose: Purpose) -> u64 {
        self.with(|s| s.revision)
    }

    fn hold_active(&self, _route: &Route) -> Box<dyn Send> {
        self.active.fetch_add(1, Ordering::SeqCst);
        Box::new(LeaseGuard(self.active.clone()))
    }
}

// ===== 候选、路由与准备选项 =====

fn route_for(platform: &str, endpoint: Option<&str>, direct: bool) -> Route {
    Route {
        platform: platform.to_string(),
        purpose: Purpose::Media,
        endpoint: endpoint.map(str::to_string),
        direct,
        revision: 0,
        target_id: None,
    }
}

fn candidate(url: &str, format: StreamFormat, headers: &[(&str, &str)]) -> StreamCandidate {
    StreamCandidate {
        id: "test".into(),
        name: "test".into(),
        weight: 1.0,
        format,
        codec: Some(Codec::H264),
        width: None,
        height: None,
        fps: None,
        bitrate_kbps: None,
        url: Some(url.to_string()),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
        attrs: BTreeMap::new(),
    }
}

fn options(backend: &Arc<MockBackend>) -> PrepareOptions {
    PrepareOptions {
        backend: Some(backend.clone() as Arc<dyn Backend>),
        allow_loopback: true,
        tls_extra: TlsExtra::default(),
        allow_browser_cors: false,
    }
}

fn options_with_roots(backend: &Arc<MockBackend>, ca_pem: &str) -> PrepareOptions {
    PrepareOptions {
        backend: Some(backend.clone() as Arc<dyn Backend>),
        allow_loopback: true,
        tls_extra: TlsExtra {
            reqwest_roots_pem: vec![ca_pem.to_string()],
        },
        allow_browser_cors: false,
    }
}

// ===== 合成源服务 =====

#[derive(Clone, Debug)]
struct RecordedReq {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

impl RecordedReq {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or(&self.target)
    }
}

type OriginFuture = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
type OriginHandler = Arc<dyn Fn(RecordedReq, TcpStream) -> OriginFuture + Send + Sync>;

/// 把异步闭包包装成合成源处理器，明确签名便于类型推断。
fn handler<F, Fut>(f: F) -> OriginHandler
where
    F: Fn(RecordedReq, TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    Arc::new(move |req, stream| Box::pin(f(req, stream)))
}

struct TestOrigin {
    port: u16,
    log: Arc<Mutex<Vec<RecordedReq>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl TestOrigin {
    async fn start(handler: OriginHandler) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind origin");
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (shutdown, mut rx) = tokio::sync::watch::channel(false);
        let log2 = log.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => { if *rx.borrow() { break; } }
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let log = log2.clone();
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            if let Some(req) = read_request(&mut stream).await {
                                log.lock().unwrap().push(req.clone());
                                handler(req, stream).await;
                            }
                        });
                    }
                }
            }
        });
        Self {
            port,
            log,
            shutdown,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    fn requests(&self) -> Vec<RecordedReq> {
        self.log.lock().unwrap().clone()
    }

    fn hits(&self, path: &str) -> usize {
        self.requests().iter().filter(|r| r.path() == path).count()
    }
}

impl Drop for TestOrigin {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<RecordedReq> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(pos);
            break;
        }
        if buf.len() > 32 * 1024 {
            return None;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(RecordedReq {
        method,
        target,
        headers,
    })
}

fn canned_response(status: u16, reason: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    let mut has_length = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_length {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn redirect_response(status: u16, location: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

async fn send_bytes(mut stream: TcpStream, bytes: &[u8]) {
    let _ = stream.write_all(bytes).await;
    let _ = stream.shutdown().await;
}

// ===== 本机请求辅助 =====

fn local_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("local client")
}

async fn local_get(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
) -> (u16, HeaderMap, Vec<u8>) {
    let mut req = client.get(url);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let resp = req
        .send()
        .await
        .unwrap_or_else(|_| panic!("local request failed"));
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp
        .bytes()
        .await
        .unwrap_or_else(|_| panic!("local body failed"))
        .to_vec();
    (status, headers, body)
}

async fn raw_exchange(port: u16, request: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect local");
    stream.write_all(request.as_bytes()).await.unwrap();
    let _ = stream.flush().await;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(8), stream.read_to_end(&mut buf)).await;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head, buf[split..].to_vec())
}

fn local_parts(url: &str) -> (u16, String, String) {
    let parsed = Url::parse(url).expect("local url");
    let port = parsed.port().expect("port");
    let mut segments = parsed.path().split('/').filter(|p| !p.is_empty());
    let token = segments.next().expect("token").to_string();
    let rest: Vec<&str> = segments.collect();
    (port, token, rest.join("/"))
}

fn controlled_core(input: &MediaInput) -> &Arc<Core> {
    match &input.inner {
        InputInner::Controlled(session) => &session.core,
        InputInner::OrdinaryDirect { .. } => panic!("expected controlled input"),
    }
}

// ===== 基础回归 =====

#[tokio::test]
async fn ordinary_direct_keeps_original_https_url_headers_and_no_local_service() {
    let backend = MockBackend::make();
    let cand = candidate(
        "https://tx.flv.huya.com/src/123.flv?wsSecret=abc",
        StreamFormat::Flv,
        &[
            ("Referer", "https://www.huya.com/660000"),
            ("Origin", "https://www.huya.com"),
            ("User-Agent", "Mozilla/5.0 test"),
        ],
    );
    let route = route_for("huya", None, true);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("ordinary direct");
    assert_eq!(
        input.url,
        "https://tx.flv.huya.com/src/123.flv?wsSecret=abc"
    );
    assert_eq!(input.headers.len(), 3);
    assert!(input.failure().is_none());
    assert!(input.current());
    // 普通直连不增加协议白名单（HTTPS 保持可用），也不注入中转或代理变量。
    let args = input_args(&input);
    assert!(!args.iter().any(|a| a == "-protocol_whitelist"));
    assert!(!args.iter().any(|a| a == "-http_proxy"));
    let pos = args.iter().position(|a| a == "-headers").expect("-headers");
    let raw = &args[pos + 1];
    assert!(raw.contains("Referer: https://www.huya.com/660000\r\n"));
    assert!(raw.contains("User-Agent: Mozilla/5.0 test\r\n"));
    assert!(!input.url.contains("127.0.0.1"));
    // 没有受控会话：不占用活跃连接租约。
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    // 路由快照失效时 current() 反映出来，普通直连 failure 始终为空。
    backend.with(|s| s.current = false);
    assert!(!input.current());
    assert!(input.failure().is_none());
    // 普通直连不受受控域名策略限制（例如平台返回未登记 CDN 主机），保持原始地址。
    backend.with(|s| s.current = true);
    let odd = candidate(
        "https://unlisted-cdn.example.net/live/a.m3u8?k=1",
        StreamFormat::Hls,
        &[("Referer", "https://www.douyu.com/1")],
    );
    let odd_input = prepare_with(&route, &odd, options(&backend))
        .await
        .expect("普通直连保留原始地址");
    assert_eq!(
        odd_input.url,
        "https://unlisted-cdn.example.net/live/a.m3u8?k=1"
    );
    // 候选缺少地址仍按平台错误返回。
    let mut missing = cand.clone();
    missing.url = None;
    let err = prepare_with(&route, &missing, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "media_incompatible",
            ..
        }
    ));
}

#[tokio::test]
async fn ordinary_direct_preserves_candidate_headers_and_method_wrappers() {
    let backend = MockBackend::make();
    let cand = candidate(
        "https://tc-tct.douyucdn.cn/live/9999r4.flv?wsAuth=x",
        StreamFormat::Flv,
        &[
            ("Referer", "https://www.douyu.com/9999"),
            ("Origin", "https://www.douyu.com"),
            ("User-Agent", "Mozilla/5.0 test"),
            ("Cookie", "dy_did=abc123"),
        ],
    );
    let route = route_for("douyu", None, true);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .unwrap();
    assert_eq!(input.url, cand.url.clone().unwrap());
    let args = input_args(&input);
    assert_eq!(args.first().map(String::as_str), Some("-headers"));
    let raw = args[1].clone();
    assert!(raw.contains("Cookie: dy_did=abc123\r\n"));
    assert!(raw.contains("Referer: https://www.douyu.com/9999\r\n"));
    clean_env(&mut tokio::process::Command::new("echo"));
}

#[test]
fn clean_env_removes_proxy_variables_case_insensitively() {
    let mut cmd = tokio::process::Command::new("echo");
    clean_env(&mut cmd);
    let removed: Vec<String> = cmd
        .as_std()
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().to_string())
        .collect();
    for expected in ["http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
        assert!(
            removed.iter().any(|k| k.eq_ignore_ascii_case(expected)),
            "missing {expected}"
        );
    }
}

#[tokio::test]
async fn prepare_rechecks_current_route_before_starting() {
    let backend = MockBackend::make();
    backend.with(|s| s.current = false);
    let route = route_for("douyu", Some("http://127.0.0.1:9"), false);
    let cand = candidate(
        "https://tc-tct.douyucdn.cn/live/a.flv",
        StreamFormat::Flv,
        &[],
    );
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_stale",
            ..
        }
    ));
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[test]
fn permit_limits_and_release() {
    let sem = Arc::new(Semaphore::new(1));
    let first = super::session::try_acquire_permits(&sem).expect("first permit");
    assert!(super::session::try_acquire_permits(&sem).is_none());
    drop(first);
    assert!(super::session::try_acquire_permits(&sem).is_some());
}

#[test]
fn platform_cdn_lists_cover_four_platforms() {
    assert!(platform_media_suffixes("bilibili").contains(&"bilivideo.com"));
    assert!(platform_media_suffixes("douyu").contains(&"douyucdn.cn"));
    assert!(platform_media_suffixes("huya").contains(&"huya.com"));
    assert!(platform_media_suffixes("douyin").contains(&"douyincdn.com"));
}

// ===== HLS 与 FLV 受控下载 =====

#[tokio::test]
#[ignore = "uses a process-local identity change; run in isolation with SOOP_TS_FIXTURE"]
async fn soop_identity_change_during_segment_rejects_only_restricted_delivery() {
    let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
    // 只推进本测试进程的内存代次。测试期间不加载账号，不接入系统凭据。
    let root = std::path::PathBuf::from(std::env::var_os("SOOP_TS_FIXTURE").unwrap());
    let start = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let origin = TestOrigin::start(handler({
        let start = start.clone();
        let release = release.clone();
        let root = root.clone();
        move |req, stream| {
            let start = start.clone();
            let release = release.clone();
            let root = root.clone();
            async move {
                let bytes = if req.path() == "/live.m3u8" {
                    canned_response(200, "OK", &[("Content-Type","application/vnd.apple.mpegurl")],
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2,\nfirst.ts\n#EXTINF:2,\nhold.ts\n#EXTINF:2,\nnext.ts\n")
                } else {
                    let part = match req.path() {
                        "/first.ts" => 0,
                        "/hold.ts" => {
                            start.notify_one();
                            release.notified().await;
                            1
                        },
                        "/next.ts" => 2,
                        _ => panic!("unexpected segment"),
                    };
                    let data = std::fs::read(root.join(format!("input-{part:02}.ts"))).unwrap();
                    canned_response(200, "OK", &[("Content-Type","video/mp2t")], &data)
                };
                send_bytes(stream,&bytes).await;
            }
        }
    })).await;
    let backend = MockBackend::make();
    let route = route_for("soop", None, true);
    let client = local_client();
    let open = async |restricted: bool| {
        let mut cand = candidate(&origin.url("/live.m3u8"), StreamFormat::Hls, &[]);
        if restricted {
            cand.attrs.insert(
                "soopIdentity".into(),
                crate::soop_auth::identity().to_string(),
            );
        }
        prepare_with(&route, &cand, options(&backend))
            .await
            .unwrap()
    };
    let paths = |bytes: Vec<u8>| {
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|s| s.starts_with("http://127.0.0.1:"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let public = open(false).await;
    let old = open(true).await;
    let public_urls = paths(local_get(&client, &public.url, &[]).await.2);
    let old_urls = paths(local_get(&client, &old.url, &[]).await.2);
    let save = |name: &str, bytes: &[u8]| {
        use std::io::Write;
        std::fs::File::create_new(root.join(name))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };
    save("before.ts", &local_get(&client, &old_urls[0], &[]).await.2);
    let change = async {
        tokio::time::timeout(Duration::from_secs(4), start.notified())
            .await
            .unwrap();
        crate::soop_auth::simulate_identity_change();
        release.notify_one();
    };
    let (denied, _) = tokio::join!(local_get(&client, &old_urls[1], &[]), change);
    assert_eq!(denied.0, 403);
    assert_eq!(old.failure(), Some("soop_identity_changed"));
    assert_eq!(local_get(&client, &old_urls[2], &[]).await.0, 403);
    assert_eq!(local_get(&client, &public_urls[2], &[]).await.0, 200);
    assert!(public.current());
    let next = open(true).await;
    assert_ne!(old.soop_identity(), next.soop_identity());
    let next_urls = paths(local_get(&client, &next.url, &[]).await.2);
    save("after.ts", &local_get(&client, &next_urls[2], &[]).await.2);
    crate::soop_auth::simulate_identity_change();
    assert_eq!(local_get(&client, &next.url, &[]).await.0, 403);
    assert_eq!(local_get(&client, &public.url, &[]).await.0, 200);
    assert!(backend.failures().is_empty());
}

#[tokio::test]
async fn soop_shared_media_scopes_and_releases_watch_record_cycles() {
    let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
    use super::share::{ShareContext, ShareRole, SharedStreamHub};
    let backend = MockBackend::make();
    let hub = SharedStreamHub::new();
    let origin = TestOrigin::start(handler(|req, stream| async move {
        let bytes = match req.path() {
            "/playlist.m3u8" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2,\npart.ts\n",
            ),
            "/part.ts" => {
                canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"public-part")
            }
            _ => canned_response(404, "Not Found", &[], b""),
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let route = route_for("soop", None, true);
    let client = local_client();
    let pair = |role, no: u64, restricted: bool| {
        // 同一场的两个客户端各自取得不同的短期地址，只有授权、出口和媒体相同才能合流。
        let url = origin.url(&format!(
            "/playlist.m3u8?aid={}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut cand = candidate(&url, StreamFormat::Hls, &[]);
        cand.attrs.insert("qn".into(), "540".into());
        cand.attrs.insert("broadNo".into(), no.to_string());
        if restricted {
            cand.attrs.insert(
                "soopIdentity".into(),
                crate::soop_auth::identity().to_string(),
            );
        }
        let ctx = ShareContext::new(
            role,
            "soop",
            "channel",
            1,
            1,
            Some(5),
            &crate::platform::StreamGroup {
                name: "SOOP".into(),
                priority: 0,
                candidates: vec![],
            },
            &cand,
            1,
            role == ShareRole::Viewer,
        );
        (cand, ctx)
    };
    for i in 0..20 {
        let mut inputs = Vec::new();
        let mut roles = [ShareRole::Recorder, ShareRole::Viewer];
        if i % 2 == 1 {
            roles.reverse();
        }
        for (role, no, restricted) in [
            (roles[0], 1, false),
            (roles[1], 1, false),
            (roles[1], 1, true),
            (roles[1], 2, false),
        ] {
            let (cand, ctx) = pair(role, no, restricted);
            let lease = prepare_shared_with(
                &route,
                &cand,
                ctx,
                options(&backend),
                hub.clone(),
                |_, _| {},
            )
            .await
            .expect("local SOOP lease");
            inputs.push(lease);
        }
        assert_eq!(hub.hls_group_count(), 3);
        assert!(inputs[0].is_shared() && inputs[1].is_shared());
        assert!(!inputs[2].is_shared() && !inputs[3].is_shared());
        let mut segments = Vec::new();
        for input in &inputs[..2] {
            let (status, _, body) = local_get(&client, &input.url, &[]).await;
            assert_eq!(status, 200);
            let url = String::from_utf8(body)
                .unwrap()
                .lines()
                .find(|s| s.starts_with("http://127.0.0.1:"))
                .unwrap()
                .to_owned();
            segments.push(url);
        }
        let before = origin.hits("/part.ts");
        for url in &segments {
            assert_eq!(local_get(&client, url, &[]).await.2, b"public-part");
        }
        assert_eq!(origin.hits("/part.ts"), before + 1);
        inputs.remove(0);
        assert_eq!(local_get(&client, &segments[1], &[]).await.0, 200);
        drop(inputs);
        tokio::time::timeout(Duration::from_secs(2), async {
            while hub.hls_group_count() != 0 || backend.active.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("all SOOP leases released");
        assert_eq!(hub.hls_global_bytes(), 0);
    }
    // 交替与原四平台混排。即使房间键和媒体路径碰巧相同，也不得复用另一平台的缓存。
    for platform in ["bilibili", "douyin", "douyu", "huya"] {
        let (cand, ctx) = pair(ShareRole::Viewer, 1, false);
        let mut other_ctx = ctx.clone();
        other_ctx.platform = platform.to_string();
        let soop = prepare_shared_with(
            &route,
            &cand,
            ctx,
            options(&backend),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        let other = prepare_shared_with(
            &route_for(platform, None, true),
            &cand,
            other_ctx,
            options(&backend),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(hub.hls_group_count(), 2, "{platform}");
        assert!(!soop.is_shared() && !other.is_shared());
        drop(soop);
        assert_eq!(local_get(&client, &other.url, &[]).await.0, 200);
        drop(other);
        assert_eq!(hub.hls_group_count(), 0);
    }
    let (mut cand, ctx) = pair(ShareRole::Viewer, 1, true);
    cand.attrs.insert("soopIdentity".into(), "invalid".into());
    assert!(
        prepare_shared_with(&route, &cand, ctx, options(&backend), hub, |_, _| {})
            .await
            .is_err()
    );
}

#[tokio::test]
async fn soop_preload_is_not_a_media_grant_then_real_media_is_served() {
    let backend = MockBackend::make();
    let live = Arc::new(AtomicUsize::new(0));
    let state = live.clone();
    let origin=TestOrigin::start(handler(move |req,stream| {
        let ready=state.load(Ordering::SeqCst)>0;
        async move {
            let bytes=match req.path() {
                "/playlist.m3u8" => {
                    let mut body=String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:20\n#EXTINF:2,\npreloading.ts\n");
                    if ready {body.push_str("#EXTINF:2,\nreal.ts\n");}
                    canned_response(200,"OK",&[("Content-Type","application/vnd.apple.mpegurl")],body.as_bytes())
                }
                "/real.ts"=>canned_response(200,"OK",&[("Content-Type","video/mp2t")],b"fixture-media"),
                _=>canned_response(404,"Not Found",&[],b"no"),
            };
            send_bytes(stream,&bytes).await;
        }
    })).await;
    let route = route_for("soop", None, true);
    let cand = candidate(&origin.url("/playlist.m3u8"), StreamFormat::Hls, &[]);
    for _ in 0..2 {
        let result = prepare_with(&route, &cand, options(&backend)).await;
        assert_eq!(
            result.err().expect("preloads cannot start").code(),
            "stream_not_ready"
        );
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    }
    live.store(1, Ordering::SeqCst);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("live");
    let client = local_client();
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    let playlist = String::from_utf8(body).unwrap();
    assert!(playlist.contains("SEQUENCE:21") && !playlist.contains("preloading"));
    let segments: Vec<_> = playlist
        .lines()
        .filter(|s| s.starts_with("http://127.0.0.1:"))
        .collect();
    assert_eq!(segments.len(), 1);
    let (status, _, data) = local_get(&client, segments[0], &[]).await;
    assert_eq!(status, 200);
    assert_eq!(data, b"fixture-media");
    live.store(0, Ordering::SeqCst);
    assert_eq!(local_get(&client, &input.url, &[]).await.0, 503);
    assert_eq!(input.failure(), Some("stream_not_ready"));
    assert!(backend.failures().is_empty());
}

#[tokio::test]
async fn controlled_hls_rewrites_variants_keys_init_segments_ranges_and_scopes_headers() {
    let backend = MockBackend::make();
    let port_a = Arc::new(AtomicUsize::new(0));
    // 跨域 CDN（另一个回环端口）：只返回清单和分片，不应看到 Cookie。
    let origin_b = TestOrigin::start(handler(|req, stream| async move {
        let bytes = match req.path() {
            "/alt/index.m3u8" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts?x=9\n#EXT-X-ENDLIST\n",
            ),
            "/alt/seg.ts" => {
                canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"ALT-SEGMENT")
            }
            _ => canned_response(404, "Not Found", &[], b"no"),
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let port_b = origin_b.port;
    let port_a_set = port_a.clone();
    let origin_a = TestOrigin::start(handler(move |req, stream| {
        let port_a = port_a_set.load(Ordering::SeqCst) as u16;
        async move {
            let bytes = match req.path() {
                "/live/master.m3u8" => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    format!(
                        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720\nvariant/index.m3u8?token=abc\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nhttp://127.0.0.1:{port_b}/alt/index.m3u8\n"
                    )
                    .as_bytes(),
                ),
                "/live/variant/index.m3u8" => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"../keys/k.bin\"\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"4@0\"\n#EXTINF:2.0,\nseg1.m4s\n#EXT-X-BYTERANGE:4@0\n#EXTINF:2.0,\nseg1.m4s\n#EXT-X-ENDLIST\n",
                ),
                "/live/keys/k.bin" => canned_response(200, "OK", &[("Content-Type", "application/octet-stream")], b"0123456789abcdef"),
                "/live/variant/init.mp4" => match req.header("range") {
                    Some("bytes=0-3") => canned_response(
                        206,
                        "Partial Content",
                        &[("Content-Type", "video/mp4"), ("Content-Range", "bytes 0-3/8")],
                        b"INIT",
                    ),
                    _ => canned_response(200, "OK", &[("Content-Type", "video/mp4")], b"INITDATA"),
                },
                "/live/variant/seg1.m4s" => match req.header("range") {
                    Some("bytes=0-3") => canned_response(
                        206,
                        "Partial Content",
                        &[("Content-Type", "video/iso.segment"), ("Content-Range", "bytes 0-3/8")],
                        b"SEG1",
                    ),
                    _ => canned_response(200, "OK", &[("Content-Type", "video/iso.segment")], b"SEG1DATA"),
                },
                "/live/variant/redir.ts" => redirect_response(302, &format!("http://127.0.0.1:{}/alt/seg.ts", port_a)),
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    port_a.store(origin_a.port as usize, Ordering::SeqCst);

    let cand = candidate(
        &origin_a.url("/live/master.m3u8"),
        StreamFormat::Hls,
        &[
            ("Referer", "https://www.douyu.com/9999"),
            ("Origin", "https://www.douyu.com"),
            ("User-Agent", "Mozilla/5.0 test"),
            ("Cookie", "SESSDATA=must_not_leak; dy_did=abc123; acf_uid=7"),
        ],
    );
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("prepare hls");
    assert!(input.failure().is_none());
    assert!(input.current());
    assert_eq!(backend.active.load(Ordering::SeqCst), 1);
    assert!(input.url.starts_with("http://127.0.0.1:"));
    assert!(input.url.ends_with("/index.m3u8"));
    assert!(input.headers.is_empty());
    let local_args = input_args(&input);
    assert_eq!(
        local_args,
        vec![
            "-protocol_whitelist".to_string(),
            "http,tcp,tls,crypto".to_string()
        ]
    );
    let (local_port, token, _) = local_parts(&input.url);
    assert!(token.len() >= 48, "会话令牌应为高熵随机值");

    let client = local_client();
    // 根清单每次重新拉取并改写：所有地址都变成带令牌的本机短期资源地址。
    let (status, _, master) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    let master_text = String::from_utf8(master).expect("utf8 manifest");
    assert!(master_text.contains("#EXT-X-STREAM-INF:BANDWIDTH=1000000"));
    assert!(!master_text.contains("variant/index.m3u8"));
    assert!(!master_text.contains(&format!(":{port_b}")));
    let local_lines: Vec<&str> = master_text
        .lines()
        .filter(|line| line.starts_with("http://127.0.0.1:"))
        .collect();
    assert_eq!(
        local_lines.len(),
        2,
        "两个变体都应改写为本地地址: {master_text}"
    );
    for line in &local_lines {
        assert!(line.starts_with(&format!("http://127.0.0.1:{local_port}/{token}/")));
        assert!(line.ends_with(".m3u8"));
    }

    // 变体 1（相对地址）：密钥、初始化段、分片全部改写。
    let (status, headers, variant) = local_get(&client, local_lines[0], &[]).await;
    assert_eq!(status, 200);
    assert!(headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("mpegurl")));
    let variant_text = String::from_utf8(variant).unwrap();
    assert!(variant_text.contains("#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1:"));
    assert!(variant_text.contains("#EXT-X-MAP:URI=\"http://127.0.0.1:"));
    assert!(variant_text.contains("BYTERANGE=\"4@0\""));
    assert!(variant_text.contains("#EXT-X-BYTERANGE:4@0"));
    let mut key_url = None;
    let mut map_url = None;
    let mut seg_url = None;
    for line in variant_text.lines() {
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:METHOD=AES-128,URI=\"") {
            key_url = Some(rest.trim_end_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:URI=\"") {
            map_url = Some(rest.split('"').next().unwrap().to_string());
        } else if line.starts_with("http://127.0.0.1:") {
            seg_url = Some(line.to_string());
        }
    }
    let key_url = key_url.expect("key url");
    let map_url = map_url.expect("map url");
    let seg_url = seg_url.expect("seg url");

    let (status, _, key) = local_get(&client, &key_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(key.as_slice(), &b"0123456789abcdef"[..]);

    // 初始化段按 Range 转发并透传 206 / Content-Range。
    let (status, headers, init) = local_get(&client, &map_url, &[("Range", "bytes=0-3")]).await;
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("content-range").and_then(|v| v.to_str().ok()),
        Some("bytes 0-3/8")
    );
    assert_eq!(init, b"INIT");

    // 分片：完整请求与 Range 请求同一资源不同字节。
    let (status, _, seg) = local_get(&client, &seg_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(seg, b"SEG1DATA");
    let (status, headers, part) = local_get(&client, &seg_url, &[("Range", "bytes=0-3")]).await;
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("content-range").and_then(|v| v.to_str().ok()),
        Some("bytes 0-3/8")
    );
    assert_eq!(part, b"SEG1");

    // 变体 2（跨域绝对地址）：清单改写后分片仍经本机令牌地址。
    let (status, _, variant2) = local_get(&client, local_lines[1], &[]).await;
    assert_eq!(status, 200);
    let variant2_text = String::from_utf8(variant2).unwrap();
    let seg2_url = variant2_text
        .lines()
        .find(|line| line.starts_with("http://127.0.0.1:"))
        .expect("cross-origin segment rewritten")
        .to_string();
    assert!(!seg2_url.contains(&format!(":{port_b}")));
    let (status, _, alt_seg) = local_get(&client, &seg2_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(alt_seg, b"ALT-SEGMENT");

    // 请求头范围：候选源只收到受限的 dy_did（无登录 Cookie），跨域源完全不带 Cookie。
    let reqs_a = origin_a.requests();
    assert!(reqs_a.iter().any(|r| r.path() == "/live/master.m3u8"));
    for req in reqs_a.iter().filter(|r| r.path().starts_with("/live/")) {
        assert_eq!(
            req.header("cookie"),
            Some("dy_did=abc123"),
            "path={}",
            req.path()
        );
        assert_eq!(req.header("referer"), Some("https://www.douyu.com/9999"));
        assert_eq!(req.header("user-agent"), Some("Mozilla/5.0 test"));
        assert!(req.header("x-custom").is_none());
    }
    let ranged_init = reqs_a
        .iter()
        .find(|r| r.path() == "/live/variant/init.mp4" && r.header("range").is_some())
        .expect("init range forwarded");
    assert_eq!(ranged_init.header("range"), Some("bytes=0-3"));
    for req in origin_b.requests() {
        assert!(
            req.header("cookie").is_none(),
            "跨域子请求不得携带 Cookie: {req:?}"
        );
        assert_eq!(req.header("user-agent"), Some("Mozilla/5.0 test"));
    }
    let reqs_b = origin_b.requests();
    assert!(reqs_b.iter().any(|r| r.path() == "/alt/index.m3u8"));
    assert!(reqs_b.iter().any(|r| r.path() == "/alt/seg.ts"));
    assert!(!backend.blockers().is_empty(), "收到源站响应应记成功");

    // 稳定会话期间即使路由快照不再“当前”（保存设置/全局恢复），服务也不中断。
    backend.with(|s| s.current = false);
    assert!(!input.current());
    let (status, _, alt_again) = local_get(&client, &seg2_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(alt_again, b"ALT-SEGMENT");
    assert!(input.failure().is_none());

    // RAII：最后一个克隆释放后监听器关闭、活跃租约归零、敏感资源表清理。
    let clone = input.clone();
    drop(input);
    let (status, _, alt_clone) = local_get(&client, &seg2_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(alt_clone, b"ALT-SEGMENT");
    assert_eq!(backend.active.load(Ordering::SeqCst), 1);
    let core = controlled_core(&clone).clone();
    drop(clone);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    assert!(core.resources.lock().unwrap().get("anything").is_none());
    let mut closed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if TcpStream::connect(("127.0.0.1", local_port)).await.is_err() {
            closed = true;
            break;
        }
    }
    assert!(closed, "最后一个 MediaInput 释放后监听器必须关闭");
}

#[tokio::test]
async fn raw_flv_and_ts_stream_reuse_probe_bytes_and_forward_range_head() {
    let backend = MockBackend::make();
    let body = b"FLV\x01\x05\x00\x00\x00\x09PREVIEW-BYTES";
    let body_for_handler = body.to_vec();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let body = body_for_handler.clone();
        async move {
            let bytes = match (req.method.as_str(), req.path(), req.header("range")) {
                ("GET", "/live/a.flv", Some("bytes=6-11")) => canned_response(
                    206,
                    "Partial Content",
                    &[
                        ("Content-Type", "video/x-flv"),
                        ("Content-Range", "bytes 6-11/22"),
                    ],
                    &body[6..12],
                ),
                ("GET", "/live/a.flv", None) => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &body)
                }
                ("HEAD", "/live/a.flv", _) => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &[])
                }
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let cand = candidate(
        &origin.url("/live/a.flv"),
        StreamFormat::Flv,
        &[("User-Agent", "Mozilla/5.0 test")],
    );
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("prepare flv");
    assert!(input.url.ends_with("/media.flv"));
    assert_eq!(origin.hits("/live/a.flv"), 1, "prepare 只探测一次");
    assert_eq!(backend.active.load(Ordering::SeqCst), 1);
    let client = local_client();
    // FFmpeg 首次无 Range GET 复用探测连接，不二次回源。
    let (status, headers, first) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("video/x-flv")
    );
    assert_eq!(first.as_slice(), &body[..]);
    assert_eq!(origin.hits("/live/a.flv"), 1, "首段复用预取数据");
    // 第二次 GET 重新回源。
    let (status, _, second) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(second.as_slice(), &body[..]);
    assert_eq!(origin.hits("/live/a.flv"), 2);
    // Range 请求：删除旧预取（此处已消费），向源站转发校验后的单向范围。
    let (status, headers, part) = local_get(&client, &input.url, &[("Range", "bytes=6-11")]).await;
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("content-range").and_then(|v| v.to_str().ok()),
        Some("bytes 6-11/22")
    );
    assert_eq!(part.as_slice(), &body[6..12]);
    let reqs = origin.requests();
    assert!(reqs.iter().any(|r| r.header("range") == Some("bytes=6-11")));
    // HEAD 转发。
    let resp = client.head(&input.url).send().await.expect("head");
    assert_eq!(resp.status().as_u16(), 200);
    assert!(origin.requests().iter().any(|r| r.method == "HEAD"));
    // 本地拒绝多段 Range。
    let (local_port, token, rest) = local_parts(&input.url);
    let (status, headers, _) = raw_exchange(
        local_port,
        &format!(
            "GET /{token}/{rest} HTTP/1.1\r\nHost: 127.0.0.1:{local_port}\r\nRange: bytes=0-1,4-5\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 416);
    assert!(headers
        .to_ascii_lowercase()
        .contains("content-range: bytes */*"));
    // TS 单流候选同样流式转发。
    let ts_origin = TestOrigin::start(handler(|req, stream| async move {
        let bytes = if req.path() == "/live/a.ts" {
            canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"TSDATA")
        } else {
            canned_response(404, "Not Found", &[], b"no")
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let ts_cand = candidate(&ts_origin.url("/live/a.ts"), StreamFormat::HttpTs, &[]);
    let ts_input = prepare_with(&route, &ts_cand, options(&backend))
        .await
        .expect("prepare ts");
    assert!(ts_input.url.ends_with("/segment.ts"));
    let (status, _, ts_body) = local_get(&client, &ts_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(ts_body, b"TSDATA");
}

// ===== 清单：重定向、不可信域名、格式拒绝 =====

#[tokio::test]
async fn hls_redirects_are_rechecked_and_untrusted_targets_rejected() {
    let backend = MockBackend::make();
    let origin = TestOrigin::start(handler(|req, stream| async move {
            let bytes = match req.path() {
                "/start.m3u8" => redirect_response(302, "/moved/master.m3u8"),
                "/moved/master.m3u8" => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nv.m3u8\n",
                ),
                "/moved/v.m3u8" => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\nseg.ts\n#EXT-X-ENDLIST\n",
                ),
                "/moved/seg.ts" => canned_response(200, "OK", &[], b"MOVED-SEG"),
                "/untrusted.m3u8" => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\nhttps://evil.example/seg.ts\n#EXT-X-ENDLIST\n",
                ),
                "/escape.m3u8" => redirect_response(302, "https://evil.example/x.m3u8"),
                "/file.m3u8" => redirect_response(302, "file:///etc/passwd"),
                "/loop-a.m3u8" => redirect_response(302, "/loop-b.m3u8"),
                "/loop-b.m3u8" => redirect_response(302, "/loop-a.m3u8"),
                "/raw403.flv" => canned_response(403, "Forbidden", &[], b"denied"),
                "/origin407.flv" => canned_response(407, "Authentication Required", &[], b"origin"),
                "/not-playlist.m3u8" => canned_response(200, "OK", &[("Content-Type", "video/x-flv")], b"FLV\x01not-a-manifest"),
                "/empty.m3u8" => canned_response(200, "OK", &[], b"#EXTM3U\n"),
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
    }))
    .await;
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);

    // 合法重定向：按最终地址解析相对路径，并能在后续正常播放。
    let good = candidate(&origin.url("/start.m3u8"), StreamFormat::Hls, &[]);
    let input = prepare_with(&route, &good, options(&backend))
        .await
        .expect("redirected hls");
    let client = local_client();
    let (status, _, master) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    let variant_url = String::from_utf8(master)
        .unwrap()
        .lines()
        .find(|l| l.starts_with("http://127.0.0.1:"))
        .unwrap()
        .to_string();
    let (status, _, variant) = local_get(&client, &variant_url, &[]).await;
    assert_eq!(status, 200);
    let seg_url = String::from_utf8(variant)
        .unwrap()
        .lines()
        .find(|l| l.starts_with("http://127.0.0.1:"))
        .unwrap()
        .to_string();
    let (status, _, seg) = local_get(&client, &seg_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(seg, b"MOVED-SEG");
    assert!(origin.hits("/moved/seg.ts") >= 1);
    drop(input);

    // 拒绝路径：未登记域名子资源、跳转到外部域名、降级为 file://、重定向循环、非清单、空清单、源站 403。
    let cases = [
        ("/untrusted.m3u8", StreamFormat::Hls, "media_incompatible"),
        ("/escape.m3u8", StreamFormat::Hls, "media_incompatible"),
        ("/file.m3u8", StreamFormat::Hls, "media_incompatible"),
        ("/loop-a.m3u8", StreamFormat::Hls, "media_incompatible"),
        (
            "/not-playlist.m3u8",
            StreamFormat::Hls,
            "media_incompatible",
        ),
        ("/empty.m3u8", StreamFormat::Hls, "media_incompatible"),
        ("/raw403.flv", StreamFormat::Flv, "media_upstream"),
        ("/origin407.flv", StreamFormat::Flv, "media_upstream"),
        ("/missing.m3u8", StreamFormat::Hls, "media_upstream"),
    ];
    for (path, format, expected) in cases {
        let cand = candidate(&origin.url(path), format, &[]);
        let err = prepare_with(&route, &cand, options(&backend))
            .await
            .err()
            .unwrap_or_else(|| panic!("{path} 应被拒绝"));
        match err {
            AppError::Platform { code, .. } => assert_eq!(code, expected, "{path}"),
            other => panic!("{path} 返回非平台错误: {other:?}"),
        }
        assert_eq!(
            backend.active.load(Ordering::SeqCst),
            0,
            "{path} 失败后租约应释放"
        );
    }
    // 直连下源站自身返回 407（或 403）及策略拒绝都不属于代理认证故障，不触发换线记账。
    assert!(
        backend.failures().is_empty(),
        "源站业务响应/策略拒绝不得记为代理故障"
    );

    // 本机候选拒绝：localhost、私网字面量、未选平台不允许的端口策略由 Policy 拒绝。
    for bad in [
        "http://localhost:8080/live/a.flv",
        "http://10.0.0.8/live/a.flv",
        "http://169.254.169.254/latest/meta-data",
    ] {
        let cand = candidate(bad, StreamFormat::Flv, &[]);
        let err = prepare_with(&route, &cand, options(&backend))
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err,
            AppError::Platform {
                code: "media_incompatible",
                ..
            }
        ));
    }
    // 目标受限时返回管理器的结构化阻断码，且不发网络请求。
    backend.with(|s| {
        s.block_targets
            .insert(format!("127.0.0.1:{}", origin.port), "proxy_restricted")
    });
    let blocked_cand = candidate(&origin.url("/moved/v.m3u8"), StreamFormat::Hls, &[]);
    let err = prepare_with(&route, &blocked_cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_restricted",
            ..
        }
    ));
    // DASH 候选不兼容。
    backend.with(|s| s.block_targets.clear());
    let dash = candidate(&origin.url("/moved/v.m3u8"), StreamFormat::Dash, &[]);
    let err = prepare_with(&route, &dash, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "media_incompatible",
            ..
        }
    ));
}

// ===== 本机授权服务拒绝路径 =====

#[tokio::test]
async fn local_service_rejects_unauthorized_requests_wrong_host_methods_and_bad_inputs() {
    let backend = MockBackend::make();
    let origin = TestOrigin::start(handler(|req, stream| async move {
        let bytes = if req.path() == "/live/a.flv" {
            canned_response(200, "OK", &[("Content-Type", "video/x-flv")], b"FLVDATA")
        } else {
            canned_response(404, "Not Found", &[], b"no")
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let cand = candidate(&origin.url("/live/a.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("prepare");
    let (port, token, rest) = local_parts(&input.url);
    let valid_path = format!("/{token}/{rest}");

    // 未授权/错误令牌 → 403；未知资源 → 404；方法限制；Host 校验；Range 格式；头部上限。
    let (status, _, _) = raw_exchange(
        port,
        &format!(
            "GET /wrong/{rest} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 403);
    let (status, _, _) = raw_exchange(
        port,
        &format!("GET {valid_path} HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 403);
    let (status, _, _) = raw_exchange(
        port,
        &format!(
            "GET /{token}/deadbeef HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 404);
    let (status, head, _) = raw_exchange(
        port,
        &format!("POST {valid_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 405);
    assert!(head.to_ascii_lowercase().contains("allow: get, head"));
    let (status, _, _) = raw_exchange(
        port,
        &format!(
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        (400..500).contains(&status),
        "CONNECT 必须被拒绝，实际 {status}"
    );
    assert_eq!(
        origin.hits("/live/a.flv"),
        1,
        "被拒绝的本机请求不得触发回源"
    );
    let (status, _, _) = raw_exchange(
        port,
        &format!("GET {valid_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody"),
    )
    .await;
    assert_eq!(status, 400);
    let (status, _, _) = raw_exchange(
        port,
        &format!("GET {valid_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=5-1\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 416);
    let big = "x".repeat(17 * 1024);
    let (status, _, _) = raw_exchange(
        port,
        &format!("GET {valid_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {big}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 431);
    // 合法读取仍然成功，且拒绝路径不污染结构化失败码。
    let client = local_client();
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"FLVDATA");
    assert!(input.failure().is_none());
}

// ===== 明文 HTTP 经代理：407 与跨源头范围 =====

#[tokio::test]
async fn plain_http_proxy_407_and_other_faults_use_structured_classification() {
    let backend = MockBackend::make();
    // 407：上游代理对明文请求返回真实 407 响应；即使代理省略 Proxy-Authenticate 也必须识别。
    let proxy_407 = TestOrigin::start(handler(|_req, stream| async move {
        let bytes = canned_response(407, "Proxy Authentication Required", &[], b"auth");
        send_bytes(stream, &bytes).await;
    }))
    .await;
    backend.with(|s| s.default_fail = Some("proxy_config"));
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy_407.port)),
        false,
    );
    let cand = candidate(
        "http://127.0.0.1:9/live/a.flv",
        StreamFormat::Flv,
        &[
            ("Cookie", "SESSDATA=x; dy_did=abc"),
            ("Referer", "https://www.douyu.com/1"),
        ],
    );
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_config",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "config_auth");
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);

    // 已到达源站的 403 按业务响应透传，不按代理故障换线。
    let backend2 = MockBackend::make();
    let origin = TestOrigin::start(handler(|_req, stream| async move {
        let bytes = canned_response(403, "Forbidden", &[], b"origin-denied");
        send_bytes(stream, &bytes).await;
    }))
    .await;
    backend2.with(|s| s.default_fail = Some("proxy_config"));
    let proxy = TestOrigin::start(handler(move |req, stream| {
        let origin_port = origin.port;
        async move {
            // 把绝对地址请求转发到源站，保留请求头。
            let target = req.target.strip_prefix("http://").unwrap_or(&req.target);
            let path = target.find('/').map(|i| &target[i..]).unwrap_or("/");
            let mut upstream = TcpStream::connect(("127.0.0.1", origin_port))
                .await
                .expect("connect origin");
            let mut head = format!("{} {path} HTTP/1.1\r\n", req.method);
            for (k, v) in &req.headers {
                if k == "proxy-connection" || k == "connection" {
                    continue;
                }
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("Connection: close\r\n\r\n");
            let _ = upstream.write_all(head.as_bytes()).await;
            let mut buf = Vec::new();
            let _ = upstream.read_to_end(&mut buf).await;
            send_bytes(stream, &buf).await;
        }
    }))
    .await;
    let route2 = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let cand2 = candidate(
        "http://127.0.0.1:9/live/a.flv",
        StreamFormat::Flv,
        &[
            ("Cookie", "SESSDATA=secret; dy_did=abc123"),
            ("Referer", "https://www.douyu.com/1"),
            ("User-Agent", "Mozilla/5.0 test"),
            ("X-Custom", "drop-me"),
        ],
    );
    let err = prepare_with(&route2, &cand2, options(&backend2))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "media_upstream",
            ..
        }
    ));
    assert!(
        backend2.failures().is_empty(),
        "源站 403 不得作为代理故障换线"
    );
    assert!(!backend2.blockers().is_empty(), "到达源站说明传输可达");
    let seen = proxy.requests();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].target.starts_with("http://127.0.0.1:9/live/a.flv"),
        "明文代理使用绝对地址转发: {}",
        seen[0].target
    );
    assert_eq!(seen[0].header("cookie"), Some("dy_did=abc123"));
    assert_eq!(seen[0].header("referer"), Some("https://www.douyu.com/1"));
    assert_eq!(seen[0].header("user-agent"), Some("Mozilla/5.0 test"));
    assert!(seen[0].header("x-custom").is_none());
    assert!(seen[0].header("proxy-authorization").is_none());

    // 成功路径：代理直接返回媒体字节，流式转发到本机资源地址。
    let backend3 = MockBackend::make();
    let proxy_ok = TestOrigin::start(handler(|_req, stream| async move {
        let bytes = canned_response(
            200,
            "OK",
            &[("Content-Type", "video/x-flv")],
            b"PROXIED-FLV",
        );
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let route3 = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy_ok.port)),
        false,
    );
    let input = prepare_with(&route3, &cand2, options(&backend3))
        .await
        .expect("proxied flv");
    assert!(input.url.starts_with("http://127.0.0.1:"));
    let client = local_client();
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"PROXIED-FLV");
    assert!(input.failure().is_none());
    assert!(proxy_ok
        .requests()
        .iter()
        .all(|r| r.target.starts_with("http://")));
}

// ===== 明文 HTTP 经代理：单一慢目标不得升级为共享端点故障 =====

/// 预读成功后，Range 请求响应头异常（超时、提前断开、残缺或非法状态行）同样只按目标级故障处理。
#[tokio::test]
async fn plain_http_proxy_range_header_faults_stay_target_scoped() {
    for case in ["timeout", "eof", "partial", "garbage"] {
        let backend = MockBackend::make();
        let proxy = TestOrigin::start(handler(move |req, mut stream| async move {
            if req.header("range").is_some() {
                match case {
                    "timeout" => tokio::time::sleep(Duration::from_secs(3)).await,
                    "eof" => {}
                    "partial" => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\n")
                            .await;
                        let _ = stream.shutdown().await;
                    }
                    _ => {
                        let _ = stream.write_all(b"NOT-HTTP\r\n\r\n").await;
                        let _ = stream.shutdown().await;
                    }
                }
                return;
            }
            let bytes = canned_response(
                200,
                "OK",
                &[("Content-Type", "video/x-flv")],
                b"FLV\x01\x05\x00\x00\x00\x09PREVIEW-BYTES",
            );
            send_bytes(stream, &bytes).await;
        }))
        .await;
        let route = route_for(
            "douyu",
            Some(&format!("http://127.0.0.1:{}", proxy.port)),
            false,
        );
        let url = "http://127.0.0.1:9/live/a.flv";
        let cand = candidate(url, StreamFormat::Flv, &[]);
        let input = prepare_with(&route, &cand, options(&backend))
            .await
            .expect("normal pre-read through proxy");
        let core = controlled_core(&input);
        let target = Target::from_url(&Url::parse(url).unwrap()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::RANGE,
            reqwest::header::HeaderValue::from_static("bytes=0-"),
        );
        let failure = send_request_with_timeout(
            core,
            &target,
            RequestSpec {
                special_redirect: false,
                method: reqwest::Method::GET,
                url: Url::parse(url).unwrap(),
                headers,
            },
            Duration::from_secs(1),
        )
        .await
        .expect_err("abnormal response head must fail");
        assert_eq!(failure.code, "proxy_retry", "case={case}");
        assert_eq!(failure.http_status, 502);
        assert_eq!(input.failure(), Some("proxy_retry"));
        let requests = proxy.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].header("range").is_none());
        assert_eq!(requests[1].header("range"), Some("bytes=0-"));
        let failures = backend.failures();
        assert_eq!(failures.len(), 1, "case={case}");
        assert_eq!(
            failures[0].1, "temporary_target",
            "响应头异常不得记为共享端点故障: case={case}"
        );
    }
}

/// 明文 HTTP 经代理时，代理端口真实拒绝连接仍按共享端点临时故障归类。
#[tokio::test]
async fn plain_http_proxy_connect_refusal_still_marks_endpoint() {
    let backend = MockBackend::make();
    let closed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{closed_port}")),
        false,
    );
    let cand = candidate("http://127.0.0.1:9/live/a.flv", StreamFormat::Flv, &[]);
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .expect("closed proxy port must fail");
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_retry",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "temporary_endpoint");
}

// ===== 代理 HTTPS：代理隧道 + 本机适配器授权/拒绝 =====

/// 简单转发代理：CONNECT 200 后透明转发字节，其它方法返回 405。
fn pipe_proxy_handler() -> OriginHandler {
    handler(|req, stream| async move {
        if req.method != "CONNECT" {
            send_bytes(
                stream,
                &canned_response(405, "Method Not Allowed", &[], b""),
            )
            .await;
            return;
        }
        let Some((host, port)) = req.target.rsplit_once(':') else {
            send_bytes(stream, &canned_response(400, "Bad Request", &[], b"")).await;
            return;
        };
        let Ok(port) = port.parse::<u16>() else {
            send_bytes(stream, &canned_response(400, "Bad Request", &[], b"")).await;
            return;
        };
        match TcpStream::connect((host, port)).await {
            Ok(mut upstream) => {
                let mut downstream = stream;
                if downstream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
            }
            Err(_) => {
                send_bytes(stream, &canned_response(502, "Bad Gateway", &[], b"")).await;
            }
        }
    })
}

fn fixed_proxy_handler(status: u16) -> OriginHandler {
    handler(move |_req, stream| async move {
        let bytes = if status == 200 {
            b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec()
        } else {
            format!("HTTP/1.1 {status} Scripted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .into_bytes()
        };
        send_bytes(stream, &bytes).await;
    })
}

#[tokio::test]
async fn proxy_https_connect_faults_are_reported_without_switching_or_leaking_tunnel() {
    // 1) CONNECT 407 → Config(proxy_auth)，管理器登记配置错误。
    let proxy = TestOrigin::start(fixed_proxy_handler(407)).await;
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let cand = candidate("https://127.0.0.1:9/live/a.flv", StreamFormat::Flv, &[]);
    let backend = MockBackend::make();
    backend.with(|s| s.default_fail = Some("proxy_config"));
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_config",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "config_auth");
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    drop(proxy);

    // 2) CONNECT 403 → Restricted，目标被暂停。
    let proxy = TestOrigin::start(fixed_proxy_handler(403)).await;
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let backend = MockBackend::make();
    backend.with(|s| s.default_fail = Some("proxy_restricted"));
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_restricted",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "restricted");
    drop(proxy);

    // 3) CONNECT 502 → TemporaryTarget；管理器允许尝试新线路时，流内不换线，只报告 proxy_retry。
    let proxy = TestOrigin::start(fixed_proxy_handler(502)).await;
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let backend = MockBackend::make();
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_retry",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "temporary_target");
    // 会话未直接回源：没有任何 success 记录。
    assert!(backend.blockers().is_empty());
    drop(proxy);

    // 4) CONNECT 502 且管理器返回双路失败 → proxy_unavailable。
    let proxy = TestOrigin::start(fixed_proxy_handler(502)).await;
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let backend = MockBackend::make();
    backend.with(|s| s.default_fail = Some("proxy_unavailable"));
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_unavailable",
            ..
        }
    ));
    drop(proxy);

    // 5) 代理端口未监听 → TemporaryEndpoint，不触碰源站。
    let closed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{closed_port}")),
        false,
    );
    let backend = MockBackend::make();
    let err = prepare_with(&route, &cand, options(&backend))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AppError::Platform {
            code: "proxy_retry",
            ..
        }
    ));
    let failures = backend.failures();
    assert_eq!(failures[0].1, "temporary_endpoint");
}

// ===== 直接/临时直连 HTTPS：证书与主机名校验保持开启 =====

/// 测试 PKI（运行时由本机 openssl 合成，私钥只存在临时目录，不进入源码）。
struct TestPki {
    _dir: tempfile::TempDir,
    ca_pem: String,
    server_pem: String,
    server_key: String,
}

fn run_openssl(args: &[&str]) -> bool {
    std::process::Command::new("openssl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn make_pki(sans: &str) -> Option<TestPki> {
    let dir = tempfile::tempdir().ok()?;
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let ca_cnf = path("ca.cnf");
    std::fs::write(
        &ca_cnf,
        "[req]\ndistinguished_name=dn\nx509_extensions=v3_ca\nprompt=no\n[dn]\nCN=OmniRec Test CA\n[v3_ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
    )
    .ok()?;
    let req_cnf = path("req.cnf");
    std::fs::write(
        &req_cnf,
        "[req]\ndistinguished_name=dn\nprompt=no\n[dn]\nCN=omni-media-test\n",
    )
    .ok()?;
    let ext = path("srv.ext");
    std::fs::write(
        &ext,
        format!(
            "basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName={sans}\n"
        ),
    )
    .ok()?;
    let ca_key = path("ca.key");
    let ca_pem_path = path("ca.pem");
    let srv_key = path("srv.key");
    let srv_csr = path("srv.csr");
    let srv_pem = path("srv.pem");
    if !run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        ca_key.as_str(),
        "-out",
        ca_pem_path.as_str(),
        "-days",
        "30",
        "-config",
        ca_cnf.as_str(),
    ]) {
        return None;
    }
    if !run_openssl(&[
        "req",
        "-new",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        srv_key.as_str(),
        "-out",
        srv_csr.as_str(),
        "-config",
        req_cnf.as_str(),
    ]) {
        return None;
    }
    if !run_openssl(&[
        "x509",
        "-req",
        "-in",
        srv_csr.as_str(),
        "-CA",
        ca_pem_path.as_str(),
        "-CAkey",
        ca_key.as_str(),
        "-CAcreateserial",
        "-out",
        srv_pem.as_str(),
        "-days",
        "30",
        "-sha256",
        "-extfile",
        ext.as_str(),
    ]) {
        return None;
    }
    let ca_pem = std::fs::read_to_string(path("ca.pem")).ok()?;
    let server_pem = std::fs::read_to_string(path("srv.pem")).ok()?;
    let server_key = std::fs::read_to_string(path("srv.key")).ok()?;
    Some(TestPki {
        _dir: dir,
        ca_pem,
        server_pem,
        server_key,
    })
}

impl TestPki {
    fn acceptor(&self) -> Option<tokio_native_tls::TlsAcceptor> {
        let identity = native_tls::Identity::from_pkcs8(
            self.server_pem.as_bytes(),
            self.server_key.as_bytes(),
        )
        .ok()?;
        let acceptor = native_tls::TlsAcceptor::new(identity).ok()?;
        Some(tokio_native_tls::TlsAcceptor::from(acceptor))
    }
}

struct TlsOrigin {
    port: u16,
    log: Arc<Mutex<Vec<RecordedReq>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl TlsOrigin {
    async fn start(acceptor: tokio_native_tls::TlsAcceptor, status: u16, body: Vec<u8>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind tls origin");
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (shutdown, mut rx) = tokio::sync::watch::channel(false);
        let log2 = log.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => { if *rx.borrow() { break; } }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let acceptor = acceptor.clone();
                        let log = log2.clone();
                        let body = body.clone();
                        tokio::spawn(async move {
                            let Ok(mut tls) = acceptor.accept(stream).await else { return; };
                            if let Some(req) = read_request(&mut tls).await {
                                log.lock().unwrap().push(req);
                                let bytes = canned_response(status, "OK", &[("Content-Type", "video/x-flv")], &body);
                                let _ = tls.write_all(&bytes).await;
                                let _ = tls.shutdown().await;
                            }
                        });
                    }
                }
            }
        });
        Self {
            port,
            log,
            shutdown,
        }
    }

    fn requests(&self) -> Vec<RecordedReq> {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for TlsOrigin {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

#[tokio::test]
async fn target_tls_verification_stays_enabled_and_failures_do_not_trigger_switch() {
    let Some(good_pki) = make_pki("DNS:localhost,IP:127.0.0.1") else {
        eprintln!("skipped: 本机无可用 openssl，跳过 TLS 合成用例");
        return;
    };
    let Some(other_pki) = make_pki("DNS:localhost,IP:127.0.0.1") else {
        return;
    };
    let Some(wrong_name_pki) = make_pki("DNS:other.invalid") else {
        return;
    };
    let (Some(good_acceptor), Some(other_acceptor), Some(wrong_acceptor)) = (
        good_pki.acceptor(),
        other_pki.acceptor(),
        wrong_name_pki.acceptor(),
    ) else {
        eprintln!("skipped: native-tls 无法导入测试身份");
        return;
    };
    let origin = TlsOrigin::start(good_acceptor, 200, b"TLSFLV".to_vec()).await;
    let other_origin = TlsOrigin::start(other_acceptor, 200, b"OTHER".to_vec()).await;
    let wrong_origin = TlsOrigin::start(wrong_acceptor, 200, b"WRONG".to_vec()).await;
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);

    // 1) 可信证书 + 匹配主机名：临时直连受控下载成功，FFmpeg 拿到的是本机资源地址。
    let backend = MockBackend::make();
    let cand = candidate(
        &format!("https://127.0.0.1:{}/live/a.flv", origin.port),
        StreamFormat::Flv,
        &[],
    );
    let opts = options_with_roots(&backend, &good_pki.ca_pem);
    let input = prepare_with(&route, &cand, opts)
        .await
        .expect("trusted tls");
    assert!(input.url.starts_with("http://127.0.0.1:"));
    let client = local_client();
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"TLSFLV");
    assert!(input.failure().is_none());
    assert!(!origin.requests().is_empty(), "可信证书请求应到达目标源站");
    drop(input);

    // 2) 不受信任的证书链：拒绝目标 TLS，不记代理故障，不换直连。
    let backend = MockBackend::make();
    let cand_other = candidate(
        &format!("https://127.0.0.1:{}/live/a.flv", other_origin.port),
        StreamFormat::Flv,
        &[],
    );
    let err = prepare_with(
        &route,
        &cand_other,
        options_with_roots(&backend, &good_pki.ca_pem),
    )
    .await
    .err()
    .expect("untrusted chain must fail");
    assert!(
        matches!(
            err,
            AppError::Platform {
                code: "media_tls",
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        backend.failures().is_empty(),
        "目标 TLS 失败不得触发换线记账"
    );
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);

    // 3) 证书可信但主机名不符：同样拒绝。
    let backend = MockBackend::make();
    let cand_wrong = candidate(
        &format!("https://127.0.0.1:{}/live/a.flv", wrong_origin.port),
        StreamFormat::Flv,
        &[],
    );
    let err = prepare_with(
        &route,
        &cand_wrong,
        options_with_roots(&backend, &wrong_name_pki.ca_pem),
    )
    .await
    .err()
    .expect("hostname mismatch must fail");
    assert!(
        matches!(
            err,
            AppError::Platform {
                code: "media_tls",
                ..
            }
        ),
        "{err:?}"
    );
    assert!(backend.failures().is_empty());
}

#[tokio::test]
async fn proxy_https_via_authorized_adapter_checks_token_and_registered_targets() {
    let Some(pki) = make_pki("DNS:localhost,IP:127.0.0.1") else {
        eprintln!("skipped: 本机无可用 openssl，跳过 TLS 代理用例");
        return;
    };
    let Some(acceptor) = pki.acceptor() else {
        eprintln!("skipped: native-tls 无法导入测试身份");
        return;
    };
    let origin = TlsOrigin::start(acceptor, 200, b"THROUGH-TUNNEL".to_vec()).await;
    let proxy = TestOrigin::start(pipe_proxy_handler()).await;
    let backend = MockBackend::make();
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let cand = candidate(
        &format!("https://127.0.0.1:{}/live/a.flv", origin.port),
        StreamFormat::Flv,
        &[],
    );
    let input = prepare_with(&route, &cand, options_with_roots(&backend, &pki.ca_pem))
        .await
        .expect("https via authorized adapter");
    let core = controlled_core(&input);
    let adapter_port = core.adapter_port.expect("adapter port");
    let token = core.tunnel_token.clone();
    assert!(token.len() >= 48);
    // 上游代理只收到 CONNECT 目标主机名/地址与端口，不带本机令牌。
    let proxy_reqs = proxy.requests();
    assert!(!proxy_reqs.is_empty());
    for req in &proxy_reqs {
        assert_eq!(req.method, "CONNECT");
        assert!(
            req.target.starts_with("127.0.0.1:"),
            "target={}",
            req.target
        );
        assert!(
            req.header("proxy-authorization").is_none(),
            "本机令牌不得透传上游"
        );
    }
    // 有效证书经隧道完成目标 TLS；流式数据可用。
    let client = local_client();
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"THROUGH-TUNNEL");
    assert!(input.failure().is_none());
    // 稳定代理会话：即使全局恢复/配置已变（current 为 false），后续分片仍沿用原出口。
    backend.with(|s| s.current = false);
    assert!(!input.current());
    let (status, _, again) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(again, b"THROUGH-TUNNEL");
    assert!(input.failure().is_none());

    // 1) 未带令牌 → 本机 407，不写失败码、不记代理故障。
    let (status, head, _) = raw_exchange(
        adapter_port,
        "CONNECT 127.0.0.1:1 HTTP/1.1\r\nHost: 127.0.0.1:1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 407);
    assert!(head
        .to_ascii_lowercase()
        .contains("proxy-authenticate: media"));
    assert!(input.failure().is_none());
    // 2) 错误令牌 → 同样只回本机 407。
    let (status, _, _) = raw_exchange(
        adapter_port,
        "CONNECT 127.0.0.1:1 HTTP/1.1\r\nHost: 127.0.0.1:1\r\nProxy-Authorization: Media deadbeef\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 407);
    assert!(input.failure().is_none());
    let failures_before = backend.failures().len();
    // 3) 令牌正确但目标未登记（无待消费授权）→ 403，不能当作通用隧道使用。
    let (status, _, _) = raw_exchange(
        adapter_port,
        &format!(
            "CONNECT 127.0.0.1:{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: Media {token}\r\nConnection: close\r\n\r\n",
            origin.port, origin.port
        ),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(input.failure(), Some("media_incompatible"));
    assert_eq!(
        backend.failures().len(),
        failures_before,
        "未登记目标只作本机拒绝，不记代理故障"
    );
    let proxy_count = proxy.requests().len();
    // 4) 令牌正确但目标是未登记域名 → 同样拒绝，且不连接上游代理。
    let (status, _, _) = raw_exchange(
        adapter_port,
        &format!(
            "CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\nProxy-Authorization: Media {token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        proxy.requests().len(),
        proxy_count,
        "未授权 CONNECT 不应到达上游代理"
    );

    // 释放会话后适配器一并关闭。
    drop(input);
    let mut closed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if TcpStream::connect(("127.0.0.1", adapter_port))
            .await
            .is_err()
        {
            closed = true;
            break;
        }
    }
    assert!(closed, "会话释放后 CONNECT 适配器应关闭");
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn inner_origin_407_after_connect_is_not_proxy_auth_failure() {
    let Some(pki) = make_pki("DNS:localhost,IP:127.0.0.1") else {
        eprintln!("skipped: 本机无可用 openssl，跳过 TLS 代理用例");
        return;
    };
    let Some(acceptor) = pki.acceptor() else {
        eprintln!("skipped: native-tls 无法导入测试身份");
        return;
    };
    let origin = TlsOrigin::start(acceptor, 407, b"origin-auth".to_vec()).await;
    let proxy = TestOrigin::start(pipe_proxy_handler()).await;
    let backend = MockBackend::make();
    let route = route_for(
        "douyu",
        Some(&format!("http://127.0.0.1:{}", proxy.port)),
        false,
    );
    let cand = candidate(
        &format!("https://127.0.0.1:{}/live/a.flv", origin.port),
        StreamFormat::Flv,
        &[],
    );
    let err = prepare_with(&route, &cand, options_with_roots(&backend, &pki.ca_pem))
        .await
        .err()
        .expect("source 407 must fail as upstream status");
    assert!(
        matches!(
            err,
            AppError::Platform {
                code: "media_upstream",
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        backend.failures().is_empty(),
        "CONNECT 后源站 407 不得记作代理认证故障"
    );
    assert!(!backend.blockers().is_empty(), "到达源站说明传输可达");
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

// ===== HttpTs/Flv 根按内容识别 HLS 与原始流前缀保护 =====

#[tokio::test]
async fn http_ts_candidate_detects_hls_by_content_for_m3u8_and_suffixless_urls() {
    let backend = MockBackend::make();
    let origin_b = TestOrigin::start(handler(|req, stream| async move {
        let bytes = match req.path() {
            "/alt/index.m3u8" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
            ),
            "/alt/seg.ts" => {
                canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"CROSS-SEG")
            }
            _ => canned_response(404, "Not Found", &[], b"no"),
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let port_b = origin_b.port;
    let origin_a = TestOrigin::start(handler(move |req, stream| async move {
        let master = format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nv/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nhttp://127.0.0.1:{port_b}/alt/index.m3u8\n"
        );
        let bytes = match req.path() {
            "/live/a.m3u8" | "/live/noext" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                master.as_bytes(),
            ),
            "/live/v/index.m3u8" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
            ),
            "/live/v/seg.ts" => canned_response(
                200,
                "OK",
                &[("Content-Type", "video/mp2t")],
                b"MAIN-SEG",
            ),
            _ => canned_response(404, "Not Found", &[], b"no"),
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let route = route_for("bilibili", Some("http://127.0.0.1:9"), true);
    let client = local_client();
    for (path, root_path) in [
        ("/live/a.m3u8", "/live/a.m3u8"),
        ("/live/noext?stream=1", "/live/noext"),
    ] {
        let cand = candidate(
            &origin_a.url(path),
            StreamFormat::HttpTs,
            &[
                ("Cookie", "SESSDATA=secret; dy_did=abc123"),
                ("Referer", "https://live.bilibili.com/1"),
                ("User-Agent", "Mozilla/5.0 test"),
            ],
        );
        let input = prepare_with(&route, &cand, options(&backend))
            .await
            .expect("HttpTs 候选返回清单正文时应识别为 HLS");
        assert!(
            input.url.ends_with("/index.m3u8"),
            "根资源应切换为清单: {}",
            input.url
        );
        assert!(input.failure().is_none());
        assert_eq!(backend.active.load(Ordering::SeqCst), 1);
        let before = origin_a.hits(root_path);
        for round in 0..2 {
            let (status, headers, body) = local_get(&client, &input.url, &[]).await;
            assert_eq!(status, 200, "round {round}");
            assert!(headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("mpegurl")));
            let text = String::from_utf8(body).expect("utf8 manifest");
            assert!(text.contains("#EXTM3U"));
            assert!(!text.contains("v/index.m3u8"), "清单必须改写: {text}");
            assert!(
                !text.contains(&format!(":{port_b}")),
                "跨域地址不得直出: {text}"
            );
            let lines: Vec<&str> = text
                .lines()
                .filter(|line| line.starts_with("http://127.0.0.1:"))
                .collect();
            assert_eq!(lines.len(), 2, "{text}");
            // 变体 1：同源相对地址清单与分片。
            let (status, _, variant) = local_get(&client, lines[0], &[]).await;
            assert_eq!(status, 200);
            let variant_text = String::from_utf8(variant).unwrap();
            let seg_url = variant_text
                .lines()
                .find(|line| line.starts_with("http://127.0.0.1:"))
                .expect("relative segment rewritten")
                .to_string();
            let (status, _, seg) = local_get(&client, &seg_url, &[]).await;
            assert_eq!(status, 200);
            assert_eq!(seg, b"MAIN-SEG");
            // 变体 2：跨域清单与其分片，同样改写后经本机令牌地址拉取。
            let (status, _, variant2) = local_get(&client, lines[1], &[]).await;
            assert_eq!(status, 200);
            let variant2_text = String::from_utf8(variant2).unwrap();
            let seg2_url = variant2_text
                .lines()
                .find(|line| line.starts_with("http://127.0.0.1:"))
                .expect("cross-origin segment rewritten")
                .to_string();
            let (status, _, seg2) = local_get(&client, &seg2_url, &[]).await;
            assert_eq!(status, 200);
            assert_eq!(seg2, b"CROSS-SEG");
        }
        assert_eq!(
            origin_a.hits(root_path),
            before + 2,
            "首次拉取与再次请求都应重新获取并改写清单"
        );
        for req in origin_a
            .requests()
            .iter()
            .filter(|req| req.path().starts_with("/live/"))
        {
            assert_eq!(
                req.header("cookie"),
                Some("dy_did=abc123"),
                "path={}",
                req.path()
            );
        }
        for req in origin_b.requests() {
            assert!(
                req.header("cookie").is_none(),
                "跨域清单/分片不得携带 Cookie: {req:?}"
            );
        }
        drop(input);
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn raw_ts_and_flv_keep_prefix_and_manifest_refetch_is_rejected() {
    let backend = MockBackend::make();
    let ts_body: Vec<u8> = (0..400u32)
        .map(|i| {
            if i % 188 == 0 {
                0x47
            } else {
                ((i % 200) + 1) as u8
            }
        })
        .collect();
    let flv_body = b"FLV\x01\x05\x00\x00\x00\x09PREFIX-DATA".to_vec();
    let ts_for_handler = ts_body.clone();
    let flv_for_handler = flv_body.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let ts = ts_for_handler.clone();
        let flv = flv_for_handler.clone();
        async move {
            let bytes = match (req.method.as_str(), req.path()) {
                ("GET", "/live/a.ts") => {
                    canned_response(200, "OK", &[("Content-Type", "video/mp2t")], &ts)
                }
                ("GET", "/live/b.flv") => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &flv)
                }
                ("HEAD", "/live/a.ts") | ("HEAD", "/live/b.flv") => {
                    canned_response(200, "OK", &[("Content-Type", "video/mp2t")], &[])
                }
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let route = route_for("bilibili", Some("http://127.0.0.1:9"), true);
    let client = local_client();
    // 真 TS（HttpTs 标签）与真 FLV：内容嗅探后仍按原始流处理，探测前缀不丢字节，二次请求同样完整。
    let ts_cand = candidate(&origin.url("/live/a.ts"), StreamFormat::HttpTs, &[]);
    let ts_input = prepare_with(&route, &ts_cand, options(&backend))
        .await
        .expect("raw ts");
    assert!(ts_input.url.ends_with("/segment.ts"));
    assert_eq!(origin.hits("/live/a.ts"), 1);
    let (status, headers, first) = local_get(&client, &ts_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("video/mp2t")
    );
    assert_eq!(
        first.as_slice(),
        ts_body.as_slice(),
        "首次拉取不得丢失或改写探测前缀"
    );
    assert_eq!(origin.hits("/live/a.ts"), 1, "首次拉取复用探测前缀");
    let (status, _, second) = local_get(&client, &ts_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(second.as_slice(), ts_body.as_slice(), "二次拉取同样完整");
    assert_eq!(origin.hits("/live/a.ts"), 2);
    // FFmpeg 常见的 Range: bytes=0- 请求同样读取前缀判定，正常 TS 字节完整保留。
    let (status, _, ranged_full) =
        local_get(&client, &ts_input.url, &[("Range", "bytes=0-")]).await;
    assert_eq!(status, 200);
    assert_eq!(
        ranged_full.as_slice(),
        ts_body.as_slice(),
        "Range: bytes=0- 不得丢失前缀"
    );
    assert_eq!(origin.hits("/live/a.ts"), 3);
    assert!(ts_input.failure().is_none());
    let flv_cand = candidate(&origin.url("/live/b.flv"), StreamFormat::Flv, &[]);
    let flv_input = prepare_with(&route, &flv_cand, options(&backend))
        .await
        .expect("raw flv");
    assert!(flv_input.url.ends_with("/media.flv"));
    let (status, _, first) = local_get(&client, &flv_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(first.as_slice(), flv_body.as_slice());
    assert_eq!(origin.hits("/live/b.flv"), 1);
    let (status, _, second) = local_get(&client, &flv_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(second.as_slice(), flv_body.as_slice());
    assert_eq!(origin.hits("/live/b.flv"), 2);
    drop(ts_input);
    drop(flv_input);

    // 首次探测为二进制流，后续重取上游变成清单（无 .m3u8 后缀）：必须拒绝，绝不当裸流透传。
    let flip_count = Arc::new(AtomicUsize::new(0));
    let declared_count = Arc::new(AtomicUsize::new(0));
    let range_count = Arc::new(AtomicUsize::new(0));
    let flip_set = flip_count.clone();
    let declared_set = declared_count.clone();
    let range_set = range_count.clone();
    let flip = TestOrigin::start(handler(move |req, stream| {
        let flip_set = flip_set.clone();
        let declared_set = declared_set.clone();
        let range_set = range_set.clone();
        async move {
            let bytes = match req.path() {
                "/live/flip.flv" => {
                    if flip_set.fetch_add(1, Ordering::SeqCst) == 0 {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "video/x-flv")],
                            b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST",
                        )
                    } else {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "application/octet-stream")],
                            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
                        )
                    }
                }
                "/live/flip-range.flv" => {
                    if range_set.fetch_add(1, Ordering::SeqCst) == 0 {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "video/x-flv")],
                            b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST",
                        )
                    } else {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "application/octet-stream")],
                            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
                        )
                    }
                }
                "/live/declared.flv" => {
                    if declared_set.fetch_add(1, Ordering::SeqCst) == 0 {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "video/x-flv")],
                            b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST",
                        )
                    } else {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "application/vnd.apple.mpegurl")],
                            b"declared-manifest",
                        )
                    }
                }
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;

    let flip_backend = MockBackend::make();
    let flip_cand = candidate(&flip.url("/live/flip.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &flip_cand, options(&flip_backend))
        .await
        .expect("probe raw");
    assert!(input.url.ends_with("/media.flv"));
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST");
    let (status, headers, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 403, "重取变成清单必须拒绝");
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("#EXTM3U"), "拒绝响应不得包含清单正文");
    assert_ne!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(input.failure(), Some("media_incompatible"));
    assert!(flip_backend.failures().is_empty());
    drop(input);

    // 重取声明为 mpegurl：原始资源同样不得透传未改写清单。
    let declared_backend = MockBackend::make();
    let declared_cand = candidate(&flip.url("/live/declared.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &declared_cand, options(&declared_backend))
        .await
        .expect("probe raw");
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(
        body.as_slice(),
        &b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST"[..]
    );
    let (status, _, _) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 403);
    assert_eq!(input.failure(), Some("media_incompatible"));
    assert!(declared_backend.failures().is_empty());
    drop(input);

    // 首次完整 GET 复用探测前缀；二次请求带 Range: bytes=0- 重取变成清单（MIME 非清单）也按正文拒绝。
    let range_backend = MockBackend::make();
    let range_cand = candidate(&flip.url("/live/flip-range.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &range_cand, options(&range_backend))
        .await
        .expect("probe raw");
    let (status, _, body) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST");
    let (status, headers, body) = local_get(&client, &input.url, &[("Range", "bytes=0-")]).await;
    assert_eq!(status, 403, "Range: bytes=0- 重取变成清单必须拒绝");
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("#EXTM3U"), "拒绝响应不得包含清单正文");
    assert_ne!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(input.failure(), Some("media_incompatible"));
    assert!(range_backend.failures().is_empty());
    drop(input);
}

#[tokio::test]
async fn douyu_and_huya_controlled_raw_flv_reuse_first_connection_and_support_explicit_range() {
    let flv = b"FLV\x01\x05\x00\x00\x00\x09SEEKABLE-DATA".to_vec();
    let flv_h = flv.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let flv = flv_h.clone();
        async move {
            let bytes = match (req.method.as_str(), req.path(), req.header("range")) {
                ("GET", "/live/a.flv", Some("bytes=0-3")) => canned_response(
                    206,
                    "Partial Content",
                    &[
                        ("Content-Type", "video/x-flv"),
                        ("Content-Range", "bytes 0-3/29"),
                    ],
                    &flv[..4],
                ),
                ("GET", "/live/a.flv", _) => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &flv)
                }
                ("GET", "/live/h.flv", _) => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &flv)
                }
                ("GET", "/live/a.ts", _) => {
                    canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"TSDATA")
                }
                ("GET", "/live/fake.flv", _) => canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
                ),
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let has_seekable = |input: &MediaInput| {
        input_args(input)
            .windows(2)
            .any(|pair| pair == ["-seekable", "0"])
    };

    let flv_cand = candidate(&origin.url("/live/a.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &flv_cand, options(&backend))
        .await
        .expect("douyu raw flv");
    let args = input_args(&input);
    assert_eq!(
        args.first().map(String::as_str),
        Some("-protocol_whitelist")
    );
    assert!(args.windows(2).any(|pair| pair == ["-seekable", "0"]));
    let client = local_client();
    // 显式 Range 兼容性保持：转发上游范围并返回部分内容。
    let (status, _, part) = local_get(&client, &input.url, &[("Range", "bytes=0-3")]).await;
    assert_eq!(status, 206);
    assert_eq!(part.as_slice(), &flv[..4]);
    drop(input);

    // 虎牙同样复用预读连接，首次 GET 必须收到完整前缀。
    let huya_route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let huya_cand = candidate(&origin.url("/live/h.flv"), StreamFormat::Flv, &[]);
    let huya = prepare_with(&huya_route, &huya_cand, options(&backend))
        .await
        .expect("huya flv");
    assert!(has_seekable(&huya));
    let (status, _, body) = local_get(&client, &huya.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, flv);
    assert_eq!(origin.hits("/live/h.flv"), 1);
    drop(huya);

    // 普通直连斗鱼 FLV 不加。
    let direct_route = route_for("douyu", None, true);
    let direct_cand = candidate(
        "https://tc-tct.douyucdn.cn/live/a.flv",
        StreamFormat::Flv,
        &[],
    );
    let direct = prepare_with(&direct_route, &direct_cand, options(&backend))
        .await
        .expect("direct flv");
    assert!(!has_seekable(&direct));
    drop(direct);

    // 斗鱼受控 TS 不加。
    let ts_cand = candidate(&origin.url("/live/a.ts"), StreamFormat::HttpTs, &[]);
    let ts_input = prepare_with(&route, &ts_cand, options(&backend))
        .await
        .expect("douyu ts");
    assert!(!has_seekable(&ts_input));
    drop(ts_input);

    // .flv 候选实际返回 HLS 清单（最终确认为 Playlist）不加。
    let fake_cand = candidate(&origin.url("/live/fake.flv"), StreamFormat::Flv, &[]);
    let fake = prepare_with(&route, &fake_cand, options(&backend))
        .await
        .expect("flv detected as hls");
    assert!(fake.url.ends_with("/index.m3u8"));
    assert!(!has_seekable(&fake));
    drop(fake);

    // 明确 HLS 候选不加。
    let hls_cand = candidate(&origin.url("/live/fake.flv"), StreamFormat::Hls, &[]);
    let hls = prepare_with(&route, &hls_cand, options(&backend))
        .await
        .expect("hls");
    assert!(!has_seekable(&hls));
    drop(hls);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn raw_flv_redirect_keeps_original_resource_and_rechecks_each_fetch() {
    let body = b"FLV\x01\x05\x00\x00\x00\x09MOVED-FLV".to_vec();
    let body_h = body.clone();
    let entries = Arc::new(AtomicUsize::new(0));
    let flip_targets = Arc::new(AtomicUsize::new(0));
    let entries_h = entries.clone();
    let flip_h = flip_targets.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let body = body_h.clone();
        let entries = entries_h.clone();
        let flip_targets = flip_h.clone();
        async move {
            let bytes = match (req.method.as_str(), req.path()) {
                ("GET", "/entry.flv") => {
                    entries.fetch_add(1, Ordering::SeqCst);
                    redirect_response(302, "/moved.flv")
                }
                ("GET", "/moved.flv") => {
                    canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &body)
                }
                ("GET", "/flip.flv") => {
                    entries.fetch_add(1, Ordering::SeqCst);
                    redirect_response(302, "/flip-target.flv")
                }
                ("GET", "/flip-target.flv") => {
                    if flip_targets.fetch_add(1, Ordering::SeqCst) == 0 {
                        canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &body)
                    } else {
                        canned_response(
                            200,
                            "OK",
                            &[("Content-Type", "application/octet-stream")],
                            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n",
                        )
                    }
                }
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let cand = candidate(&origin.url("/entry.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("redirected raw flv");
    assert!(input.url.ends_with("/media.flv"));
    let client = local_client();
    // 首次无 Range GET 复用探测连接。
    let (status, _, first) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(first, body);
    assert_eq!(entries.load(Ordering::SeqCst), 1);
    // 后续请求必须回到原候选地址重新跟随跳转，而不是永久保存跳转后的 URL。
    let (status, _, second) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(second, body);
    assert_eq!(entries.load(Ordering::SeqCst), 2);
    let (status, _, ranged) = local_get(&client, &input.url, &[("Range", "bytes=0-")]).await;
    assert_eq!(status, 200);
    assert_eq!(ranged, body);
    assert_eq!(entries.load(Ordering::SeqCst), 3);
    drop(input);

    // 后续重取时跳转后的响应变成清单：拒绝透传且保留原资源。
    let flip_cand = candidate(&origin.url("/flip.flv"), StreamFormat::Flv, &[]);
    let flip = prepare_with(&route, &flip_cand, options(&backend))
        .await
        .expect("flip redirect");
    let (status, _, body1) = local_get(&client, &flip.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body1, body);
    let (status, headers, body2) = local_get(&client, &flip.url, &[]).await;
    assert_eq!(status, 403);
    assert!(!String::from_utf8_lossy(&body2).contains("#EXTM3U"));
    assert_ne!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(flip.failure(), Some("media_incompatible"));
    assert!(backend.failures().is_empty());
    drop(flip);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn controlled_raw_playback_http_errors_mark_media_upstream_without_proxy_fault() {
    let hits = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let flv = b"FLV\x01\x05\x00\x00\x00\x09RAW-FIRST".to_vec();
    let hits_h = hits.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let hits = hits_h.clone();
        let flv = flv.clone();
        async move {
            let path = req.path().to_string();
            let n = {
                let mut guard = hits.lock().unwrap();
                let count = guard.entry(path.clone()).or_insert(0);
                let n = *count;
                *count += 1;
                n
            };
            let bytes = if n == 0 {
                canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &flv)
            } else {
                match path.as_str() {
                    "/e404.flv" => canned_response(404, "Not Found", &[], b"missing"),
                    "/e407.flv" => canned_response(407, "Auth Required", &[], b"inner"),
                    _ => canned_response(500, "Server Error", &[], b"boom"),
                }
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let client = local_client();
    for (path, expected_status) in [
        ("/e404.flv", 404u16),
        ("/e500.flv", 500u16),
        ("/e407.flv", 407u16),
    ] {
        let cand = candidate(&origin.url(path), StreamFormat::Flv, &[]);
        let input = prepare_with(&route, &cand, options(&backend))
            .await
            .expect("probe ok");
        let (status, _, _) = local_get(&client, &input.url, &[("Range", "bytes=0-1")]).await;
        assert_eq!(status, expected_status, "{path}");
        assert_eq!(input.failure(), Some("media_upstream"), "{path}");
        assert!(
            backend.failures().is_empty(),
            "{path} 源站 HTTP 错误不得误报代理故障"
        );
        drop(input);
    }
    // 已有代理阻断码不得被源站 HTTP 错误覆盖。
    hits.lock().unwrap().clear();
    let cand = candidate(&origin.url("/e500.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("probe ok");
    controlled_core(&input).set_failure("proxy_restricted");
    let (status, _, _) = local_get(&client, &input.url, &[("Range", "bytes=0-1")]).await;
    assert_eq!(status, 500);
    assert_eq!(input.failure(), Some("proxy_restricted"));
    assert!(backend.failures().is_empty());
    assert_eq!(backend.active.load(Ordering::SeqCst), 1);
    drop(input);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

// ===== 虎牙受控流脱敏诊断 =====

async fn wait_diag_count(
    input: &MediaInput,
    count: usize,
) -> Vec<super::diagnostics::DiagnosticEvent> {
    for _ in 0..200 {
        let events = input.diagnostic_events();
        if events.len() >= count {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    input.diagnostic_events()
}

#[tokio::test]
async fn huya_controlled_diagnostics_bind_input_lifecycle_and_skip_prefetch_head_other_platforms() {
    let body = b"FLV\x01\x05\x00\x00\x00\x09DIAG-BODY".to_vec();
    let body_h = body.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let body = body_h.clone();
        async move {
            let range_header = format!("bytes 0-3/{}", body.len());
            let bytes = match (req.method.as_str(), req.header("range")) {
                ("HEAD", _) => canned_response(200, "OK", &[("Content-Type", "video/x-flv")], b""),
                ("GET", Some("bytes=0-3")) => canned_response(
                    206,
                    "Partial Content",
                    &[
                        ("Content-Type", "video/x-flv"),
                        ("Content-Range", range_header.as_str()),
                    ],
                    &body[..4],
                ),
                ("GET", _) => canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &body),
                _ => canned_response(404, "Not Found", &[], b"no"),
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let cand = candidate(
        &origin.url("/live/a.flv?wsSecret=secret-room-token"),
        StreamFormat::Flv,
        &[("Cookie", "secret-cookie")],
    );
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("huya controlled");
    let id = input.diagnostic_id().expect("虎牙受控输入应有诊断序号");
    assert!(id > 0);
    let cloned = input.clone();
    assert_eq!(cloned.diagnostic_id(), Some(id), "输入克隆共享同一序号");
    assert!(input.diagnostic_events().is_empty(), "探测预读不产生流诊断");
    let client = local_client();
    // 首次无 Range GET 复用探测连接，仍记录一次真实起播流。
    let (status, _, first) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(first, body);
    let events = wait_diag_count(&input, 1).await;
    assert_eq!(events.len(), 1);
    let first_event = &events[0];
    assert_eq!(first_event.diagnostic_id, id);
    assert_eq!(first_event.state, "eof");
    assert_eq!(first_event.status, 200);
    assert!(!first_event.range);
    assert_eq!(first_event.bytes, body.len() as u64);
    assert_eq!(first_event.egress, "direct");
    assert!(first_event.code.is_none());
    assert!(first_event.duration_ms <= 10_000);
    assert!(input.failure().is_none(), "正常 EOF 不得判为代理异常");
    assert!(backend.failures().is_empty(), "正常 EOF 不得上报目标故障");
    let debug = format!("{events:?}");
    assert!(!debug.contains("wsSecret"));
    assert!(!debug.contains("secret-cookie"));
    assert!(!debug.contains(&origin.port.to_string()));

    // 普通 HEAD 不产生额外诊断。
    let head = client
        .head(&input.url)
        .send()
        .await
        .unwrap_or_else(|_| panic!("本机 HEAD 请求失败"));
    assert_eq!(head.status().as_u16(), 200);
    assert_eq!(input.diagnostic_events().len(), 1, "普通头请求不产生流诊断");

    // 后续无 Range GET 重新回源。
    let (status, _, second) = local_get(&client, &input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(second, body);
    let events = wait_diag_count(&input, 2).await;
    assert_eq!(events.len(), 2);
    let second_event = &events[1];
    assert_eq!(second_event.diagnostic_id, id);
    assert_eq!(second_event.state, "eof");
    assert_eq!(second_event.status, 200);
    assert!(!second_event.range);
    assert_eq!(second_event.bytes, body.len() as u64);
    assert!(second_event.code.is_none());

    // Range GET 单独记录 range 标记与部分字节数。
    let (status, _, part) = local_get(&client, &input.url, &[("Range", "bytes=0-3")]).await;
    assert_eq!(status, 206);
    assert_eq!(part, body[..4]);
    let events = wait_diag_count(&input, 3).await;
    assert_eq!(events.len(), 3);
    let range_event = &events[2];
    assert_eq!(range_event.diagnostic_id, id);
    assert_eq!(range_event.state, "eof");
    assert_eq!(range_event.status, 206);
    assert!(range_event.range);
    assert_eq!(range_event.bytes, 4);
    assert!(range_event.code.is_none());
    assert!(input.failure().is_none());
    assert!(backend.failures().is_empty());

    // 新输入获得新的短期序号；旧克隆释放不影响原输入序号。
    let cand2 = candidate(&origin.url("/live/b.flv"), StreamFormat::Flv, &[]);
    let input2 = prepare_with(&route, &cand2, options(&backend))
        .await
        .expect("second huya controlled");
    let id2 = input2.diagnostic_id().expect("second id");
    assert!(id2 > id, "序号应单调递增: {id} -> {id2}");
    drop(cloned);
    assert_eq!(input.diagnostic_id(), Some(id));
    drop(input);
    assert_eq!(input2.diagnostic_id(), Some(id2));

    // 非虎牙的受控输入不启用诊断序号。
    let douyu_route = route_for("douyu", Some("http://127.0.0.1:9"), true);
    let douyu_cand = candidate(&origin.url("/live/c.flv"), StreamFormat::Flv, &[]);
    let douyu = prepare_with(&douyu_route, &douyu_cand, options(&backend))
        .await
        .expect("douyu controlled");
    assert_eq!(douyu.diagnostic_id(), None);
    let (status, _, douyu_body) = local_get(&client, &douyu.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(douyu_body, body);
    assert!(douyu.diagnostic_events().is_empty());

    // 虎牙普通直连不建受控服务，也不返回诊断序号。
    let direct_route = route_for("huya", None, true);
    let direct_cand = candidate(
        "https://al.flv.huya.com/src/room.flv?wsSecret=secret",
        StreamFormat::Flv,
        &[],
    );
    let direct = prepare_with(&direct_route, &direct_cand, options(&backend))
        .await
        .expect("ordinary direct");
    assert_eq!(direct.diagnostic_id(), None);
    assert!(direct.diagnostic_events().is_empty());
    drop(douyu);
    drop(direct);
    drop(input2);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn huya_diagnostics_skip_hls_playlists_and_segments() {
    let origin = TestOrigin::start(handler(|req, stream| async move {
        let bytes = match req.path() {
            "/live/index.m3u8" => canned_response(
                200,
                "OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg.ts\n#EXT-X-ENDLIST\n",
            ),
            "/live/seg.ts" => {
                canned_response(200, "OK", &[("Content-Type", "video/mp2t")], b"TSDATA")
            }
            _ => canned_response(404, "Not Found", &[], b"no"),
        };
        send_bytes(stream, &bytes).await;
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let client = local_client();
    let hls_cand = candidate(&origin.url("/live/index.m3u8"), StreamFormat::Hls, &[]);
    let hls = prepare_with(&route, &hls_cand, options(&backend))
        .await
        .expect("huya hls");
    let hls_id = hls.diagnostic_id().expect("hls 仍有关联序号");
    assert!(hls_id > 0);
    let (status, _, manifest) = local_get(&client, &hls.url, &[]).await;
    assert_eq!(status, 200);
    let text = String::from_utf8(manifest).expect("utf8 manifest");
    let seg_url = text
        .lines()
        .find(|line| line.starts_with("http://127.0.0.1:"))
        .expect("rewritten segment url")
        .to_string();
    let (status, _, seg) = local_get(&client, &seg_url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(seg, b"TSDATA");
    assert!(
        hls.diagnostic_events().is_empty(),
        "HLS 清单与分片不产生逐请求诊断"
    );

    // 原始候选按正文识别为 HLS 后同样不刷屏。
    let mislabeled = candidate(&origin.url("/live/index.m3u8"), StreamFormat::Flv, &[]);
    let raw_hls = prepare_with(&route, &mislabeled, options(&backend))
        .await
        .expect("raw detected hls");
    assert!(raw_hls.url.ends_with("/index.m3u8"));
    let (status, _, _) = local_get(&client, &raw_hls.url, &[]).await;
    assert_eq!(status, 200);
    assert!(raw_hls.diagnostic_events().is_empty());
    drop(hls);
    drop(raw_hls);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn huya_diagnostic_distinguishes_body_read_error_from_eof() {
    let prefix = b"FLV\x01\x05\x00\x00\x00\x09ERR".to_vec();
    let prefix_h = prefix.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let release_h = release.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let prefix = prefix_h.clone();
        let release = release_h.clone();
        async move {
            if req.method != "GET" {
                return;
            }
            let mut stream = stream;
            // 声明 100 字节却只发送前缀后断开，使后续读体报错而不是 Ok(None)。
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head).await;
            let _ = stream.write_all(&prefix).await;
            let _ = stream.flush().await;
            // 同步等待测试读完本机响应头后再截断正文，避免读错误早于响应头发送。
            release.notified().await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let cand = candidate(&origin.url("/live/err.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .unwrap_or_else(|_| panic!("探测应已读到前缀"));
    let id = input.diagnostic_id().expect("id");
    assert!(input.diagnostic_events().is_empty(), "预读阶段不记流事件");
    let client = local_client();
    let resp = client
        .get(&input.url)
        .send()
        .await
        .unwrap_or_else(|_| panic!("本机响应头应可用"));
    assert_eq!(resp.status().as_u16(), 200);
    release.notify_one();
    assert!(resp.bytes().await.is_err(), "截断的上游正文应报读错误");
    let events = wait_diag_count(&input, 1).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.diagnostic_id, id);
    assert_eq!(event.state, "read_error");
    assert!(!event.range);
    assert_eq!(event.status, 200);
    assert_eq!(event.bytes, prefix.len() as u64);
    assert_eq!(event.code, Some("proxy_retry"));
    assert_eq!(event.egress, "direct");
    assert_eq!(input.failure(), Some("proxy_retry"));
    let failures = backend.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, "temporary_target");
    drop(input);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn huya_diagnostic_records_cancel_on_shutdown_not_eof() {
    let prefix = b"FLV\x01\x05\x00\x00\x00\x09SLOW".to_vec();
    let prefix_h = prefix.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let prefix = prefix_h.clone();
        async move {
            if req.method != "GET" {
                return;
            }
            let mut stream = stream;
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let chunk_head = format!("{:x}\r\n", prefix.len());
            let _ = stream.write_all(head).await;
            let _ = stream.write_all(chunk_head.as_bytes()).await;
            let _ = stream.write_all(&prefix).await;
            let _ = stream.write_all(b"\r\n").await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let cand = candidate(&origin.url("/live/slow.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("prepare slow");
    let id = input.diagnostic_id().expect("id");
    let (port, token, rest) = local_parts(&input.url);
    let mut sock = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect local");
    let request = format!(
        "GET /{token}/{rest} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut got_prefix = false;
    for _ in 0..50 {
        let n = match tokio::time::timeout(Duration::from_millis(100), sock.read(&mut chunk)).await
        {
            Ok(Ok(n)) if n > 0 => n,
            _ => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf
            .windows(prefix.len())
            .any(|window| window == prefix.as_slice())
        {
            got_prefix = true;
            break;
        }
    }
    assert!(got_prefix, "应已收到首段媒体内容");
    // 上游连接仍保持打开，此时撤销会话应记录取消而不是 EOF 或读错误。
    controlled_core(&input).shutdown();
    let mut cancelled = None;
    for _ in 0..200 {
        if let Some(event) = input
            .diagnostic_events()
            .into_iter()
            .find(|event| event.state == "cancel")
        {
            cancelled = Some(event);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let event = cancelled.unwrap_or_else(|| {
        panic!("未记录取消事件: {:?}", input.diagnostic_events());
    });
    assert_eq!(event.diagnostic_id, id);
    assert_eq!(event.state, "cancel");
    assert_eq!(event.status, 200);
    assert!(!event.range);
    assert!(event.bytes >= prefix.len() as u64);
    assert!(event.code.is_none());
    assert!(input.failure().is_none());
    assert!(backend.failures().is_empty());
    drop(sock);
    drop(input);
}

#[tokio::test]
async fn huya_diagnostic_records_upstream_http_status_without_marking_proxy_fault() {
    let body = b"FLV\x01\x05\x00\x00\x00\x09FIRST".to_vec();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_h = hits.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let body = body.clone();
        let hits = hits_h.clone();
        async move {
            let n = hits.fetch_add(1, Ordering::SeqCst);
            let bytes = if req.method == "GET" && n == 0 {
                canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &body)
            } else {
                canned_response(
                    403,
                    "Forbidden",
                    &[("Content-Type", "text/plain")],
                    b"denied",
                )
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;
    let backend = MockBackend::make();
    let route = route_for("huya", Some("http://127.0.0.1:9"), true);
    let cand = candidate(&origin.url("/live/deny.flv"), StreamFormat::Flv, &[]);
    let input = prepare_with(&route, &cand, options(&backend))
        .await
        .expect("probe ok");
    let id = input.diagnostic_id().expect("id");
    assert!(input.diagnostic_events().is_empty(), "预读阶段不记流事件");
    let client = local_client();
    // Range 请求不复用预取连接，回源得到 403 并记录状态，不误记为代理故障。
    let (status, _, _) = local_get(&client, &input.url, &[("Range", "bytes=0-3")]).await;
    assert_eq!(status, 403);
    let events = wait_diag_count(&input, 1).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.diagnostic_id, id);
    assert_eq!(event.state, "http_status");
    assert_eq!(event.status, 403);
    assert!(event.range);
    assert_eq!(event.bytes, 0);
    assert!(event.code.is_none());
    assert_eq!(input.failure(), Some("media_upstream"));
    assert!(backend.failures().is_empty());
    drop(input);
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn huya_rejected_probe_keeps_retry_after_without_a_proxy_fault() {
    let origin = TestOrigin::start(handler(move |_, stream| async move {
        send_bytes(
            stream,
            &canned_response(
                429,
                "Too Many Requests",
                &[("Retry-After", "87")],
                b"denied",
            ),
        )
        .await;
    }))
    .await;
    for platform in ["huya", "bilibili", "douyu", "douyin"] {
        let backend = MockBackend::make();
        let route = route_for(platform, Some("http://127.0.0.1:9"), true);
        let cand = candidate(&origin.url("/limit.flv"), StreamFormat::Flv, &[]);
        let diag = diagnostics::for_rejection(platform);
        let result =
            prepare_with_diagnostic(&route, &cand, options(&backend), Some(diag.clone())).await;
        assert!(matches!(
            result,
            Err(AppError::Platform {
                code: "media_upstream",
                ..
            })
        ));
        assert_eq!(diag.rejection(), Some((429, 87)));
        assert!(backend.failures().is_empty());
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn proxy_flv_disconnect_retries_direct_and_new_requests_return_to_recovered_proxy() {
    let direct_flv = b"FLV\x01\x05\x00\x00\x00\x09DIRECT-FRESH".to_vec();
    let direct_flv_h = direct_flv.clone();
    let origin = TestOrigin::start(handler(move |req, stream| {
        let direct_flv = direct_flv_h.clone();
        async move {
            let bytes = if req.path() == "/live/direct.flv" {
                canned_response(200, "OK", &[("Content-Type", "video/x-flv")], &direct_flv)
            } else {
                canned_response(404, "Not Found", &[], b"missing")
            };
            send_bytes(stream, &bytes).await;
        }
    }))
    .await;

    let release_disconnect = Arc::new(tokio::sync::Notify::new());
    let release_h = release_disconnect.clone();
    let proxy_prefix = b"FLV\x01\x05\x00\x00\x00\x09PROXY-FAULT".to_vec();
    let proxy_prefix_h = proxy_prefix.clone();
    let proxy_after = b"FLV\x01\x05\x00\x00\x00\x09PROXY-RECOVERED".to_vec();
    let proxy_after_h = proxy_after.clone();
    let proxy = TestOrigin::start(handler(move |req, mut stream| {
        let release = release_h.clone();
        let prefix = proxy_prefix_h.clone();
        let after = proxy_after_h.clone();
        async move {
            if req.target.contains("/live/old.flv") {
                // 与真实直播 FLV 相同：分块响应已发出首段正文，随后连接被代理侧截断，
                // 不发终止块，模拟代理进程关闭造成的真实 FLV 断开。
                let head = b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let chunk = format!("{:x}\r\n", prefix.len());
                let _ = stream.write_all(head).await;
                let _ = stream.write_all(chunk.as_bytes()).await;
                let _ = stream.write_all(&prefix).await;
                let _ = stream.write_all(b"\r\n").await;
                let _ = stream.flush().await;
                release.notified().await;
            } else if req.target.contains("/live/after.flv") {
                let bytes = canned_response(
                    200,
                    "OK",
                    &[("Content-Type", "video/x-flv")],
                    &after,
                );
                send_bytes(stream, &bytes).await;
            } else {
                let bytes = canned_response(404, "Not Found", &[], b"missing");
                send_bytes(stream, &bytes).await;
            }
        }
    }))
    .await;

    let proxy_url = format!("http://127.0.0.1:{}", proxy.port);
    let manager = crate::proxy::ProxyManager::new(
        None,
        crate::proxy::config::ProxyConfig {
            enabled: true,
            url: proxy_url.clone(),
            platforms: vec!["huya".into()],
            error: None,
        },
    );
    let backend: Arc<dyn Backend> = Arc::new(ManagerBackend {
        manager: manager.clone(),
    });
    let prepare_options = PrepareOptions {
        backend: Some(backend),
        allow_loopback: true,
        tls_extra: TlsExtra::default(),
        allow_browser_cors: false,
    };
    let old_cand = candidate(
        &origin.url("/live/old.flv?sign=before-outage"),
        StreamFormat::Flv,
        &[],
    );
    let old_url = Url::parse(old_cand.url.as_deref().unwrap()).unwrap();
    let target = Target::from_url(&old_url).unwrap();
    let proxy_route = manager
        .route("huya", Purpose::Media, Some(&target))
        .expect("应选中代理路线");
    assert!(!proxy_route.direct);
    assert_eq!(proxy_route.endpoint.as_deref(), Some(proxy_url.as_str()));
    let fault_input = prepare_with(&proxy_route, &old_cand, prepare_options.clone())
        .await
        .expect("经代理预读 FLV 应成功");
    assert!(fault_input.current());
    let client = local_client();
    let resp = client
        .get(&fault_input.url)
        .send()
        .await
        .expect("本机响应头应可用");
    assert_eq!(resp.status().as_u16(), 200);
    release_disconnect.notify_one();
    assert!(
        resp.bytes().await.is_err(),
        "代理中途断开必须让真实 FLV 正文报错而不是静默 EOF"
    );
    let events = wait_diag_count(&fault_input, 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].state, "read_error");
    assert_eq!(events[0].egress, "proxy");
    assert_eq!(events[0].code, Some("proxy_retry"));
    assert_eq!(events[0].bytes, proxy_prefix.len() as u64);
    assert_eq!(fault_input.failure(), Some("proxy_retry"));
    drop(fault_input);

    // 同一目标下一次取流得到临时直连路线，并重新取得新的签名地址直接回源。
    let direct_route = manager
        .route("huya", Purpose::Media, Some(&target))
        .expect("目标临时故障应允许一次直连");
    assert!(direct_route.direct);
    assert_eq!(direct_route.endpoint.as_deref(), Some(proxy_url.as_str()));
    let direct_cand = candidate(
        &origin.url("/live/direct.flv?sign=fresh"),
        StreamFormat::Flv,
        &[],
    );
    let direct_input = prepare_with(&direct_route, &direct_cand, prepare_options.clone())
        .await
        .expect("直连重取新签名应成功");
    assert!(direct_input.current());
    let proxy_requests_before_direct = proxy.requests().len();
    let (status, _, body) = local_get(&client, &direct_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, direct_flv);
    assert_eq!(
        proxy.requests().len(),
        proxy_requests_before_direct,
        "临时直连不得再向代理发请求"
    );
    assert_eq!(origin.hits("/live/direct.flv"), 1);
    let direct_events = wait_diag_count(&direct_input, 1).await;
    assert_eq!(direct_events[0].state, "eof");
    assert_eq!(direct_events[0].egress, "direct");
    assert!(direct_events[0].code.is_none());
    assert!(direct_input.failure().is_none());

    // 模拟代理恢复确认：新请求必须走代理；已建立的直连会话保持原出口不被回切。
    let target_id = format!("huya|{}", target.id());
    manager
        .recheck(Some("huya".into()), Some(target_id))
        .await
        .expect("本机模拟恢复复验应通过");
    let recovered_route = manager
        .route("huya", Purpose::Media, Some(&target))
        .expect("恢复后的新请求应回到代理");
    assert!(!recovered_route.direct);
    assert_eq!(
        recovered_route.endpoint.as_deref(),
        Some(proxy_url.as_str())
    );
    assert!(manager.current(&recovered_route));
    assert!(
        !direct_input.current(),
        "已建立的临时直连路线不再代表新请求，但现有会话不应被切断"
    );
    let proxy_before_stable = proxy.requests().len();
    let (status, _, again) = local_get(&client, &direct_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(again, direct_flv);
    assert_eq!(
        proxy.requests().len(),
        proxy_before_stable,
        "稳定直连不得因代理恢复而回切"
    );
    assert_eq!(origin.hits("/live/direct.flv"), 2);

    let after_cand = candidate(
        &origin.url("/live/after.flv?sign=after-recovery"),
        StreamFormat::Flv,
        &[],
    );
    let after_input = prepare_with(&recovered_route, &after_cand, prepare_options)
        .await
        .expect("恢复后新请求经代理预读应成功");
    assert!(after_input.current());
    let (status, _, body) = local_get(&client, &after_input.url, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body, proxy_after);
    let after_events = wait_diag_count(&after_input, 1).await;
    assert_eq!(after_events[0].state, "eof");
    assert_eq!(after_events[0].egress, "proxy");
    assert!(after_events[0].code.is_none());
    assert!(after_input.failure().is_none());
    assert_eq!(
        origin.hits("/live/after.flv"),
        0,
        "恢复后的新请求必须经代理而非直连源站"
    );
    let requests = proxy.requests();
    assert!(requests.iter().any(|r| r.target.contains("/live/old.flv")));
    assert!(requests
        .iter()
        .any(|r| r.target.contains("/live/after.flv")));
    drop(after_input);
    drop(direct_input);
}

#[tokio::test]
async fn direct_transfer_errors_preserve_stage_and_never_override_proxy_verdicts() {
    use super::session::{resource_tests::test_core, TransferStage};
    let raw = "https://edge.bilivideo.com/a.flv";
    let target = Target::from_url(&Url::parse(raw).unwrap()).unwrap();
    let backend = MockBackend::make();
    backend.with(|s| s.default_fail = Some("proxy_unknown"));
    let mut core = test_core("bilibili", raw);
    core.media_route = route_for("bilibili", None, true);
    core.backend = backend.clone();
    for stage in [
        TransferStage::Resolve,
        TransferStage::Connect,
        TransferStage::Headers,
        TransferStage::Body,
    ] {
        for (timeout, code) in [(false, "media_network"), (true, "media_transfer_timeout")] {
            assert_eq!(core.report_transfer(&target, stage, timeout), code);
            assert_eq!(core.failure_code(), Some(code));
            assert!(!crate::broker::should_retry_prepare_candidate(
                Some(code),
                true
            ));
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let local = Target::from_url(&url).unwrap();
    let request = || RequestSpec {
        special_redirect: false,
        method: reqwest::Method::GET,
        url: url.clone(),
        headers: HeaderMap::new(),
    };
    let failure = send_request_with_timeout(&core, &local, request(), Duration::from_millis(200))
        .await
        .unwrap_err();
    assert_eq!(failure.code, "media_transfer_timeout");
    drop(listener);
    // Windows 可能需要两秒以上才返回端口拒绝。使用生产时限，避免测试计时器抢先报超时。
    let failure = super::egress::send_request(&core, &local, request())
        .await
        .unwrap_err();
    assert_eq!(failure.code, "media_network");
    assert_eq!(backend.failures().len(), 10);
    for direct in [true, false] {
        core.media_route = route_for("bilibili", Some("http://127.0.0.1:9"), direct);
        for code in [
            "proxy_unknown",
            "proxy_unavailable",
            "proxy_config",
            "proxy_restricted",
            "proxy_stale",
        ] {
            backend.with(|s| s.default_fail = Some(code));
            assert_eq!(
                core.report_transfer(&target, TransferStage::Body, true),
                code
            );
        }
    }
}

/// 真实直播不适合反复大批量断流。用隔离回环源同时启动 100 对独立端口，
/// 第 2 轮在所有消费者开始读流后统一断开，第 3 轮用相同房间和地址重新建立。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "需要 FFmpeg、足够的文件描述符和独占的实例并发额度"]
async fn five_platform_watch_record_surge_disconnect_and_recover() {
    use super::share::{ShareContext, ShareRole, SharedStreamHub};
    use futures_util::future::join_all;
    use std::collections::HashSet;
    const ROOMS: usize = 100;
    const PLATFORMS: [&str; 5] = ["bilibili", "douyu", "huya", "douyin", "soop"];
    let backend = MockBackend::make();
    backend.with(|s| s.default_fail = Some("proxy_unknown"));
    let hub = SharedStreamHub::new();
    let client = local_client();
    let flv = Arc::new(super::share::tests::generate_test_flv_bytes(5).await);
    assert!(flv.len() > 65536);
    let (gate, rx) = tokio::sync::watch::channel(0usize);
    let round = Arc::new(AtomicUsize::new(1));
    let epoch = round.clone();
    let data = flv.clone();
    let origin = TestOrigin::start(handler(move |req,mut stream| {
        let mut rx=rx.clone();
        let wave=epoch.load(Ordering::SeqCst);
        let data=data.clone();
        async move {
            let path=req.path();
            if path.ends_with(".flv") {
                let head=format!("HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",data.len());
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&data[..32768]).await.unwrap();
                if rx.wait_for(|n| *n>=wave).await.is_ok() && wave!=2 {
                    stream.write_all(&data[32768..]).await.unwrap();
                }
                return;
            }
            let response=if path.ends_with(".m3u8") {
                canned_response(200,"OK",&[("Content-Type","application/vnd.apple.mpegurl")],
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n")
            } else if wave==2 && path.ends_with("/b.ts") {
                canned_response(503,"Unavailable",&[],b"")
            } else {
                canned_response(200,"OK",&[("Content-Type","video/mp2t")],format!("{wave}{path}").as_bytes())
            };
            send_bytes(stream,&response).await;
        }
    })).await;
    enum Reader {
        Flv(reqwest::Response),
        Hls(String),
    }
    let open = |i: usize, url: String| {
        let round = &round;
        let client = &client;
        async move {
            let mut r = client.get(url).send().await.expect("consumer");
            assert_eq!(r.status().as_u16(), 200);
            if i % 5 != 4 {
                let mut prefix = Vec::new();
                while prefix.len() < 4096 {
                    prefix.extend_from_slice(&r.chunk().await.unwrap().unwrap());
                }
                assert!(prefix.starts_with(b"FLV"));
                Reader::Flv(r)
            } else {
                let manifest = r.text().await.unwrap();
                let urls: Vec<_> = manifest
                    .lines()
                    .filter(|l| l.starts_with("http://127.0.0.1:"))
                    .collect();
                assert_eq!(urls.len(), 2);
                let (status, _, body) = local_get(client, urls[0], &[]).await;
                assert_eq!(status, 200);
                assert_eq!(
                    body,
                    format!("{}/{i}/a.ts", round.load(Ordering::SeqCst)).as_bytes()
                );
                Reader::Hls(urls[1].to_owned())
            }
        }
    };
    let mut previous = HashSet::new();
    for wave in 1..=3 {
        round.store(wave, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let start_pair = async |i: usize| {
            let platform = PLATFORMS[i % 5];
            let route = route_for(platform, None, true);
            let (name, format) = if platform == "soop" {
                ("index.m3u8", StreamFormat::Hls)
            } else {
                ("live.flv", StreamFormat::Flv)
            };
            let mut cand = candidate(&origin.url(&format!("/{i}/{name}")), format, &[]);
            cand.attrs.insert("qn".into(), "720".into());
            cand.attrs.insert("broadNo".into(), format!("{}", i + 1));
            let group = crate::platform::StreamGroup {
                name: "test".into(),
                priority: 0,
                candidates: vec![],
            };
            let prepare = |role| {
                let ctx = ShareContext::new(
                    role,
                    platform,
                    &i.to_string(),
                    1,
                    1,
                    None,
                    &group,
                    &cand,
                    1,
                    role == ShareRole::Viewer,
                );
                prepare_shared_with(
                    &route,
                    &cand,
                    ctx,
                    options(&backend),
                    hub.clone(),
                    |_, _| {},
                )
            };
            let (a, b) = tokio::join!(prepare(ShareRole::Viewer), prepare(ShareRole::Recorder));
            let (a, b) = (a.unwrap(), b.unwrap());
            assert!(a.is_shared() && b.is_shared() && a.url != b.url);
            assert_eq!(a.share_upstream_id(), b.share_upstream_id());
            let (x, y) = tokio::join!(open(i, a.url.clone()), open(i, b.url.clone()));
            ((a, x), (b, y))
        };
        let pairs = join_all((0..ROOMS).map(start_pair)).await;
        let ids: HashSet<_> = pairs
            .iter()
            .map(|((input, _), _)| input.share_upstream_id().unwrap())
            .collect();
        assert_eq!(ids.len(), ROOMS);
        assert!(ids.is_disjoint(&previous));
        previous = ids;
        assert_eq!((hub.flv_entry_count(), hub.hls_group_count()), (80, 20));
        assert!(hub.hls_global_bytes() > 0);
        let mut hits = HashMap::new();
        for req in origin.requests() {
            *hits.entry(req.path().to_owned()).or_insert(0usize) += 1;
        }
        for i in 0..ROOMS {
            let path = if i % 5 == 4 { "a.ts" } else { "live.flv" };
            assert_eq!(hits[&format!("/{i}/{path}")], wave);
        }
        println!(
            "wave={wave} rooms=100 consumers=200 flv=80 hls=20 ready={:?}",
            started.elapsed()
        );
        gate.send_replace(wave);
        let finish = |i: usize, (input, reader): (MediaInput, Reader)| {
            let client = &client;
            async move {
                match reader {
                    Reader::Flv(r) => {
                        let tail = r.bytes().await;
                        if wave == 2 {
                            assert!(tail.is_err());
                            assert_eq!(input.failure(), Some("media_network"));
                        } else {
                            assert!(tail.unwrap().len() > 32768);
                            assert!(input.failure().is_none());
                            assert!(input.bytes_delivered() > 65536);
                        }
                    }
                    Reader::Hls(url) => {
                        let (status, _, body) = local_get(client, &url, &[]).await;
                        if wave == 2 {
                            assert_eq!(status, 503);
                        } else {
                            assert_eq!(status, 200);
                            assert_eq!(body, format!("{wave}/{i}/b.ts").as_bytes());
                        }
                    }
                }
            }
        };
        join_all(pairs.into_iter().enumerate().map(|(i, (a, b))| async move {
            tokio::join!(finish(i, a), finish(i, b));
        }))
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.active.load(Ordering::SeqCst) > 0
                || hub.flv_entry_count() + hub.hls_group_count() + hub.hls_global_bytes() > 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("leaked media sessions");
        println!("wave={wave} released=true elapsed={:?}", started.elapsed());
    }
    assert_eq!(backend.failures().len(), 80);
}

mod flow_tests;
