//! 代理草稿测试与无凭据主动复核：复用 tunnel 的 TCP / 外层 TLS / CONNECT，再按需完成目标内层 TLS。
//!
//! 只访问固定平台公开目标或无凭据握手；不读写健康与配置，不携带 Cookie/签名，不触发直连兜底。

use omnirec_ipc::{ProxyDraft, ProxyTestResult};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout_at, Instant};

use super::tunnel::{self, bare_host, parse_status, StageError, TunnelIo};
use super::{Fault, ProxyManager, Route, Target};

const MAX_HTTP_HEADER: usize = 16 * 1024;

/// 目标内层 TLS 使用系统信任链，证书与主机名校验默认开启，绝不跳过。
fn strict_connector() -> Result<native_tls::TlsConnector, ()> {
    native_tls::TlsConnector::builder().build().map_err(|_| ())
}

/// 在隧道内完成目标内层 TLS；失败属于目标自身（`Fault::Other`），不污染代理健康、不触发兜底。
async fn target_tls(
    io: Box<dyn TunnelIo>,
    host: &str,
    deadline: Instant,
    connector: native_tls::TlsConnector,
) -> Result<Box<dyn TunnelIo>, StageError> {
    let Some(name) = bare_host(host) else {
        return Err(StageError::new("target_tls", "tls", Fault::Other));
    };
    let connector = tokio_native_tls::TlsConnector::from(connector);
    match timeout_at(deadline, connector.connect(name, io)).await {
        Err(_) => Err(StageError::timed("target_tls", Fault::Other)),
        Ok(Err(_)) => Err(StageError::new("target_tls", "tls", Fault::Other)),
        Ok(Ok(stream)) => Ok(Box::new(stream)),
    }
}

fn millis(started: Instant) -> u32 {
    started.elapsed().as_millis().min(u32::MAX as u128) as u32
}

/// 成功时 `Ok(Some(源站状态码))`；失败保留阶段、原因码与已取得的状态码。
fn test_result(
    platform: &str,
    started: Instant,
    outcome: Result<Option<u16>, StageError>,
) -> ProxyTestResult {
    let mut row = ProxyTestResult {
        platform: platform.to_string(),
        elapsed_ms: millis(started),
        ..Default::default()
    };
    match outcome {
        Ok(status) => {
            row.ok = true;
            row.stage = "done".into();
            row.code = Some("ok".into());
            row.status = status;
        }
        Err(err) => {
            row.stage = err.stage.into();
            row.code = Some(err.code.into());
            row.status = err.status;
        }
    }
    row
}

/// 隧道建立后发送固定根路径的最小无凭据 GET 请求，只读响应头并返回源站业务状态码。
async fn http_status(
    mut io: Box<dyn TunnelIo>,
    target: &Target,
    deadline: Instant,
) -> Result<u16, StageError> {
    let fail = |code: &'static str| StageError::new("http", code, Fault::Other);
    let Some(host) = bare_host(&target.host) else {
        return Err(fail("http"));
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let host = if target.port == 443 {
        host
    } else {
        format!("{host}:{}", target.port)
    };
    // 无 Cookie、Authorization、Proxy-Authorization 或业务参数。
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: OmniRec-ProxyProbe/1.0\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    let write = async {
        io.write_all(request.as_bytes()).await?;
        io.flush().await
    };
    match timeout_at(deadline, write).await {
        Err(_) => return Err(fail("timeout")),
        Ok(Err(_)) => return Err(fail("http")),
        Ok(Ok(())) => {}
    }
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER {
            return Err(fail("http"));
        }
        let want = (MAX_HTTP_HEADER - buf.len()).min(chunk.len());
        match timeout_at(deadline, io.read(&mut chunk[..want])).await {
            Err(_) => return Err(fail("timeout")),
            Ok(Err(_)) | Ok(Ok(0)) => return Err(fail("http")),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    parse_status(&buf[..head_end]).ok_or_else(|| fail("http"))
}

/// 平台固定的公开轻量复验目标：仅用于连通性复验与草稿测试，不代表业务成功。
pub(super) fn public_target(platform: &str) -> Option<super::Target> {
    let host = match platform {
        "bilibili" => "api.live.bilibili.com",
        "douyu" => "www.douyu.com",
        "huya" => "www.huya.com",
        "soop" => "www.sooplive.com",
        "douyin" => "live.douyin.com",
        _ => return None,
    };
    Some(super::Target {
        host: host.to_string(),
        port: 443,
        tunnel: true,
    })
}

/// 零勾选仅检查代理地址：代理 TCP + （HTTPS 代理的）外层 TLS，不访问平台也不发 CONNECT。
async fn probe_address(endpoint: &str) -> ProxyTestResult {
    let started = Instant::now();
    let outcome = tunnel::open_proxy(endpoint, started + tunnel::BUDGET)
        .await
        .map(|_| None);
    test_result("", started, outcome)
}

/// 经草稿代理向固定公开目标发送真实匿名请求，按阶段记录耗时、原因与源站状态码。
async fn probe_platform_with(
    endpoint: &str,
    platform: &str,
    target: &Target,
    connector: native_tls::TlsConnector,
) -> ProxyTestResult {
    let started = Instant::now();
    let deadline = started + tunnel::BUDGET;
    let outcome = async {
        let io = tunnel::open_proxy(endpoint, deadline).await?;
        let io = tunnel::connect_tunnel(io, target, deadline).await?;
        let io = target_tls(io, &target.host, deadline, connector).await?;
        http_status(io, target, deadline).await.map(Some)
    }
    .await;
    test_result(platform, started, outcome)
}

async fn probe_platform(endpoint: &str, platform: &str, target: &Target) -> ProxyTestResult {
    match strict_connector() {
        Ok(connector) => probe_platform_with(endpoint, platform, target, connector).await,
        Err(()) => {
            let err = StageError::new("target_tls", "tls", Fault::Other);
            test_result(platform, Instant::now(), Err(err))
        }
    }
}

/// 强制指定出口的无凭据复核：
/// * `endpoint=None`：直连目标 TCP，不执行目标 TLS；
/// * `target=None`：只校验代理 TCP 与外层 TLS；
/// * 明文 HTTP 目标：只复核代理 TCP/外层 TLS，绝不另发 CONNECT；
/// * 隧道目标：必须 CONNECT 成功（不执行目标内层 TLS）。
pub(super) async fn check(endpoint: Option<&str>, target: Option<&Target>) -> Result<(), Fault> {
    let deadline = Instant::now() + tunnel::BUDGET;
    let Some(raw) = endpoint else {
        let Some(target) = target else {
            return Err(Fault::Other);
        };
        return tunnel::direct_tcp(target, deadline)
            .await
            .map(|_| ())
            .map_err(|err| err.fault);
    };
    let io = tunnel::open_proxy(raw, deadline)
        .await
        .map_err(|err| err.fault)?;
    match target {
        Some(target) if target.tunnel => tunnel::connect_tunnel(io, target, deadline)
            .await
            .map(|_| ())
            .map_err(|err| err.fault),
        _ => Ok(()),
    }
}

/// 复核原请求实际经过的阶段并返回故障分类；证据不足或目标自身问题返回 `Fault::Other`。
async fn diagnose_endpoint(endpoint: Option<&str>, target: &Target) -> Fault {
    let deadline = Instant::now() + tunnel::BUDGET;
    let Some(raw) = endpoint else {
        // 直连只确认 TCP 可达：失败即目标不可达；可达但原请求失败属于证据不足。
        return match tunnel::direct_tcp(target, deadline).await {
            Ok(_) => Fault::Other,
            Err(err) => err.fault,
        };
    };
    let io = match tunnel::open_proxy(raw, deadline).await {
        Ok(io) => io,
        Err(err) => return err.fault,
    };
    if !target.tunnel {
        // 普通 HTTP 不使用 CONNECT：代理建连成功即证据不足，保持代理优先。
        return Fault::Other;
    }
    let io = match tunnel::connect_tunnel(io, target, deadline).await {
        Ok(io) => io,
        Err(err) => return err.fault,
    };
    // CONNECT 已成功；目标内层 TLS 证书/握手错误属于目标自身，不归咎代理，也不触发兜底。
    if let Ok(connector) = strict_connector() {
        let _ = target_tls(io, &target.host, deadline, connector).await;
    }
    Fault::Other
}

impl ProxyManager {
    /// 草稿测试：只读取草稿，不写入配置、健康或通知，不因失败回退直连。
    pub async fn test(&self, draft: ProxyDraft) -> Result<Vec<ProxyTestResult>, String> {
        let config = super::config::validate(&draft)?;
        let endpoint = config.url;
        if config.platforms.is_empty() {
            // 零勾选只检测代理地址本身（TCP 与必要的外层 TLS）。
            return Ok(vec![probe_address(&endpoint).await]);
        }
        let results = futures_util::future::join_all(config.platforms.iter().map(|platform| {
            let (endpoint, platform) = (endpoint.clone(), platform.clone());
            async move {
                match public_target(&platform) {
                    Some(target) => probe_platform(&endpoint, &platform, &target).await,
                    None => {
                        let err = StageError::new("address", "proxy_config", Fault::Other);
                        test_result(&platform, Instant::now(), Err(err))
                    }
                }
            }
        }))
        .await;
        Ok(results)
    }

    /// 对同一路由与目标做一次无凭据复核；直连会话按实际出口复核，不复用失败原请求的参数。
    pub async fn diagnose(&self, route: &Route, target: &Target) -> Fault {
        let endpoint = if route.direct {
            None
        } else {
            route.endpoint.as_deref()
        };
        diagnose_endpoint(endpoint, target).await
    }
}

#[cfg(test)]
mod tests {
    use super::super::tunnel::test_support::test_tls;
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;

    async fn test_tls_serial() -> tokio::sync::MutexGuard<'static, ()> {
        super::super::tunnel::test_support::serial().await
    }

    fn target(host: &str, port: u16, tunnel: bool) -> Target {
        Target {
            host: host.to_string(),
            port,
            tunnel,
        }
    }

    async fn read_head(sock: &mut (impl tokio::io::AsyncRead + Unpin)) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        buf
    }

    /// 本机 mock 代理：读一个 CONNECT；`reply` 返回固定响应，`relay` 回 200 并转发到本机目标。
    async fn spawn_proxy(
        reply: Option<&'static str>,
        relay: Option<u16>,
    ) -> (u16, oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.expect("accept");
            let request = read_head(&mut client).await;
            let _ = tx.send(request);
            if let Some(to) = relay {
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                if let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", to)).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            } else if let Some(response) = reply {
                let _ = client.write_all(response.as_bytes()).await;
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            }
        });
        (port, rx)
    }

    /// 只接受连接并记录客户端是否发过任何字节；客户端关闭后返回。
    async fn spawn_silent_accept() -> (u16, oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 64];
            loop {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(800),
                    client.read(&mut tmp),
                )
                .await
                {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let _ = tx.send(buf);
        });
        (port, rx)
    }

    async fn spawn_tls_origin(
        acceptor: native_tls::TlsAcceptor,
        status_line: &'static str,
    ) -> (u16, oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let acceptor = tokio_native_tls::TlsAcceptor::from(acceptor);
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            let request = read_head(&mut tls).await;
            let _ = tx.send(request);
            let response =
                format!("{status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tls.write_all(response.as_bytes()).await;
            let _ = tls.shutdown().await;
        });
        (port, rx)
    }

    #[test]
    fn public_target_is_fixed_per_platform() {
        for (platform, host) in [
            ("bilibili", "api.live.bilibili.com"),
            ("douyu", "www.douyu.com"),
            ("huya", "www.huya.com"),
            ("douyin", "live.douyin.com"),
        ] {
            assert_eq!(
                public_target(platform),
                Some(Target {
                    host: host.to_string(),
                    port: 443,
                    tunnel: true,
                })
            );
        }
        assert_eq!(public_target("unknown"), None);
        assert_eq!(public_target(""), None);
    }

    #[tokio::test]
    async fn check_address_only_and_plain_target_never_send_connect() {
        let _guard = test_tls_serial().await;
        let (port, rx) = spawn_silent_accept().await;
        let endpoint = format!("http://127.0.0.1:{port}");
        assert_eq!(check(Some(&endpoint), None).await, Ok(()));
        assert!(
            rx.await.expect("recorded").is_empty(),
            "仅地址检查不得发送任何字节"
        );

        let (port, rx) = spawn_silent_accept().await;
        let endpoint = format!("http://127.0.0.1:{port}");
        let plain = target("example.com", 80, false);
        assert_eq!(check(Some(&endpoint), Some(&plain)).await, Ok(()));
        assert!(
            rx.await.expect("recorded").is_empty(),
            "普通 HTTP 目标禁止另发 CONNECT"
        );
    }

    #[tokio::test]
    async fn check_direct_and_refused_proxy_classification() {
        let _guard = test_tls_serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let open_port = listener.local_addr().expect("addr").port();
        assert_eq!(
            check(None, Some(&target("127.0.0.1", open_port, false))).await,
            Ok(())
        );
        drop(listener);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed = listener.local_addr().expect("addr").port();
        drop(listener);
        assert_eq!(
            check(None, Some(&target("127.0.0.1", closed, false))).await,
            Err(Fault::TemporaryTarget)
        );
        let endpoint = format!("http://127.0.0.1:{closed}");
        assert_eq!(
            check(Some(&endpoint), None).await,
            Err(Fault::TemporaryEndpoint)
        );
        assert_eq!(
            check(Some("http://user:secret@127.0.0.1:1"), None).await,
            Err(Fault::Config("proxy_config"))
        );
    }

    #[tokio::test]
    async fn check_tunnel_target_requires_connect_and_keeps_status_classification() {
        let _guard = test_tls_serial().await;
        let (port, rx) =
            spawn_proxy(Some("HTTP/1.1 200 Connection Established\r\n\r\n"), None).await;
        let endpoint = format!("http://127.0.0.1:{port}");
        assert_eq!(
            check(Some(&endpoint), Some(&target("example.com", 443, true))).await,
            Ok(())
        );
        assert_eq!(
            rx.await.expect("connect request"),
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n"
        );

        let (port, rx) = spawn_proxy(Some("HTTP/1.1 200 OK\r\n\r\n"), None).await;
        let endpoint = format!("http://127.0.0.1:{port}");
        assert_eq!(
            check(Some(&endpoint), Some(&target("::1", 9000, true))).await,
            Ok(())
        );
        assert!(rx
            .await
            .expect("connect request")
            .starts_with(b"CONNECT [::1]:9000 HTTP/1.1\r\n"));

        for (response, expected) in [
            ("HTTP/1.1 403 Forbidden\r\n\r\n", Fault::Restricted),
            (
                "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
                Fault::Config("proxy_auth"),
            ),
            ("HTTP/1.1 502 Bad Gateway\r\n\r\n", Fault::TemporaryTarget),
            (
                "HTTP/1.1 503 Service Unavailable\r\n\r\n",
                Fault::TemporaryTarget,
            ),
            (
                "HTTP/1.1 504 Gateway Timeout\r\n\r\n",
                Fault::TemporaryTarget,
            ),
        ] {
            let (port, _rx) = spawn_proxy(Some(response), None).await;
            let endpoint = format!("http://127.0.0.1:{port}");
            assert_eq!(
                check(Some(&endpoint), Some(&target("example.com", 443, true))).await,
                Err(expected),
                "{response}"
            );
        }
    }

    #[tokio::test]
    async fn diagnose_distinguishes_stages_and_unknown_evidence() {
        let _guard = test_tls_serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let open_port = listener.local_addr().expect("addr").port();
        assert_eq!(
            diagnose_endpoint(None, &target("127.0.0.1", open_port, false)).await,
            Fault::Other
        );
        drop(listener);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed = listener.local_addr().expect("addr").port();
        drop(listener);
        assert_eq!(
            diagnose_endpoint(None, &target("127.0.0.1", closed, false)).await,
            Fault::TemporaryTarget
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed = listener.local_addr().expect("addr").port();
        drop(listener);
        assert_eq!(
            diagnose_endpoint(
                Some(&format!("http://127.0.0.1:{closed}")),
                &target("example.com", 443, true)
            )
            .await,
            Fault::TemporaryEndpoint
        );

        // 明文 HTTP 目标：代理可达即证据不足，绝不另发 CONNECT。
        let (port, rx) = spawn_silent_accept().await;
        let endpoint = format!("http://127.0.0.1:{port}");
        assert_eq!(
            diagnose_endpoint(Some(&endpoint), &target("example.com", 80, false)).await,
            Fault::Other
        );
        assert!(
            rx.await.expect("recorded").is_empty(),
            "diagnose 不得为普通 HTTP 目标发送 CONNECT"
        );

        for (response, expected) in [
            ("HTTP/1.1 403 Forbidden\r\n\r\n", Fault::Restricted),
            (
                "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
                Fault::Config("proxy_auth"),
            ),
            ("HTTP/1.1 502 Bad Gateway\r\n\r\n", Fault::TemporaryTarget),
            (
                "HTTP/1.1 503 Service Unavailable\r\n\r\n",
                Fault::TemporaryTarget,
            ),
            (
                "HTTP/1.1 504 Gateway Timeout\r\n\r\n",
                Fault::TemporaryTarget,
            ),
        ] {
            let (port, _rx) = spawn_proxy(Some(response), None).await;
            let endpoint = format!("http://127.0.0.1:{port}");
            assert_eq!(
                diagnose_endpoint(Some(&endpoint), &target("example.com", 443, true)).await,
                expected,
                "{response}"
            );
        }
    }

    #[tokio::test]
    async fn target_certificate_failure_is_not_proxy_fault() {
        let _guard = test_tls_serial().await;
        let Some(tls) = test_tls() else {
            return;
        };
        let (origin_port, _origin_rx) = spawn_tls_origin(tls.acceptor(), "HTTP/1.1 200 OK").await;
        let (proxy_port, proxy_rx) = spawn_proxy(None, Some(origin_port)).await;
        let endpoint = format!("http://127.0.0.1:{proxy_port}");
        let origin_target = target("localhost", origin_port, true);

        // diagnose：CONNECT 成功、目标内层 TLS 自签被拒 => 目标自身问题，不误判为代理故障或临时故障。
        assert_eq!(
            diagnose_endpoint(Some(&endpoint), &origin_target).await,
            Fault::Other
        );
        assert!(proxy_rx
            .await
            .expect("connect request")
            .starts_with(format!("CONNECT localhost:{origin_port} ").as_bytes()));

        // 草稿测试入口（严格证书校验）：失败报告在 target_tls，而不是 connect。
        let (origin_port, _origin_rx) = spawn_tls_origin(tls.acceptor(), "HTTP/1.1 200 OK").await;
        let (proxy_port, _proxy_rx) = spawn_proxy(None, Some(origin_port)).await;
        let endpoint = format!("http://127.0.0.1:{proxy_port}");
        let strict = strict_connector().expect("严格 TLS 客户端");
        let result = probe_platform_with(
            &endpoint,
            "bilibili",
            &target("localhost", origin_port, true),
            strict,
        )
        .await;
        assert!(!result.ok);
        assert_eq!(result.platform, "bilibili");
        assert_eq!(result.stage, "target_tls");
        assert_eq!(result.code.as_deref(), Some("tls"));
        assert_eq!(result.status, None);
    }

    #[tokio::test]
    async fn platform_probe_reports_business_status_and_sends_no_credentials() {
        let _guard = test_tls_serial().await;
        let Some(tls) = test_tls() else {
            return;
        };
        let (origin_port, origin_rx) =
            spawn_tls_origin(tls.acceptor(), "HTTP/1.1 403 Forbidden").await;
        let (proxy_port, proxy_rx) = spawn_proxy(None, Some(origin_port)).await;
        let endpoint = format!("http://127.0.0.1:{proxy_port}");
        let origin_target = target("localhost", origin_port, true);
        // 测试用信任锚仍开启完整证书链与主机名校验，仅替代系统信任库以验证本机来源。
        let result = probe_platform_with(
            &endpoint,
            "bilibili",
            &origin_target,
            tls.trusted_connector(),
        )
        .await;
        assert!(result.ok, "传输到达源站即检测通过：{result:?}");
        assert_eq!(result.stage, "done");
        assert_eq!(result.code.as_deref(), Some("ok"));
        assert_eq!(
            result.status,
            Some(403),
            "源站业务状态单独展示，不标为传输失败"
        );
        assert!(result.elapsed_ms < 3000);

        let connect = String::from_utf8(proxy_rx.await.expect("connect request")).expect("utf8");
        assert!(connect.starts_with(&format!("CONNECT localhost:{origin_port} HTTP/1.1\r\n")));
        let request = String::from_utf8(origin_rx.await.expect("origin request")).expect("utf8");
        assert!(request.starts_with("GET / HTTP/1.1\r\n"), "{request}");
        assert!(
            request.contains(&format!("Host: localhost:{origin_port}\r\n")),
            "{request}"
        );
        let combined = format!("{connect}\n{request}").to_ascii_lowercase();
        for forbidden in [
            "cookie",
            "authorization",
            "proxy-authorization",
            "token",
            "signature",
        ] {
            assert!(
                !combined.contains(forbidden),
                "探测请求不得携带 {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn draft_test_zero_platforms_only_checks_proxy_address() {
        let _guard = test_tls_serial().await;
        let (port, rx) = spawn_silent_accept().await;
        let draft = ProxyDraft {
            url: format!("http://127.0.0.1:{port}"),
            platforms: vec![],
        };
        let results = crate::proxy::manager()
            .test(draft)
            .await
            .expect("合法草稿应返回结果");
        assert_eq!(results.len(), 1);
        let row = &results[0];
        assert_eq!(row.platform, "");
        assert!(row.ok, "{row:?}");
        assert_eq!(row.stage, "done");
        assert_eq!(row.code.as_deref(), Some("ok"));
        assert_eq!(row.status, None);
        assert!(
            rx.await.expect("recorded").is_empty(),
            "零勾选只检测代理地址，不得发送 CONNECT"
        );
    }

    #[tokio::test]
    async fn draft_test_rejects_invalid_draft_and_reports_platform_failure() {
        let _guard = test_tls_serial().await;
        let bad = ProxyDraft {
            url: "127.0.0.1:7890".into(),
            platforms: vec![],
        };
        assert!(crate::proxy::manager().test(bad).await.is_err());
        let unknown = ProxyDraft {
            url: "http://127.0.0.1:1".into(),
            platforms: vec!["unknown".into()],
        };
        assert!(crate::proxy::manager().test(unknown).await.is_err());

        // 本机 mock 代理明确返回 403：不直连兜底，结果保留平台、阶段与状态码。
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut client, _) = listener.accept().await.expect("accept");
                let request = read_head(&mut client).await;
                assert!(request.starts_with(b"CONNECT "), "{request:?}");
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        let draft = ProxyDraft {
            url: format!("http://127.0.0.1:{port}"),
            platforms: vec!["douyin".into(), "bilibili".into(), "douyin".into()],
        };
        let results = crate::proxy::manager()
            .test(draft)
            .await
            .expect("草稿应返回逐项结果");
        assert_eq!(
            results
                .iter()
                .map(|row| row.platform.as_str())
                .collect::<Vec<_>>(),
            vec!["bilibili", "douyin"]
        );
        for row in &results {
            assert!(!row.ok);
            assert_eq!(row.stage, "connect", "{row:?}");
            assert_eq!(row.code.as_deref(), Some("connect_forbidden"));
            assert_eq!(row.status, Some(403));
        }
        server.await.expect("mock proxy task");
    }

    #[tokio::test]
    async fn address_only_outer_tls_failure_is_reported_at_proxy_tls_stage() {
        let _guard = test_tls_serial().await;
        let Some(tls) = test_tls() else {
            return;
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let acceptor = tls.acceptor();
        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let _ = tokio_native_tls::TlsAcceptor::from(acceptor)
                .accept(tcp)
                .await;
        });
        let results = crate::proxy::manager()
            .test(ProxyDraft {
                url: format!("https://localhost:{port}"),
                platforms: vec![],
            })
            .await
            .expect("地址格式合法");
        let row = &results[0];
        assert!(!row.ok);
        assert_eq!(row.stage, "proxy_tls");
        assert_eq!(row.code.as_deref(), Some("proxy_cert"));
        assert_eq!(row.status, None);
    }

    #[test]
    fn probe_futures_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let direct = target("127.0.0.1", 1, false);
        assert_send(diagnose_endpoint(None, &direct));
        assert_send(crate::proxy::tunnel(None, &direct));
        assert_send(crate::proxy::manager().test(ProxyDraft::default()));
    }
}
