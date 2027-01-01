//! 受控出口：直连固定已验证地址；代理出口按协议区分明文绝对地址转发与 HTTPS CONNECT。
//!
//! 代理 HTTPS 目标由本机回环适配器承接 reqwest 的 CONNECT：适配器先校验本会话的短期随机令牌与
//! 已登记目标，再复用 `crate::proxy::tunnel` 建立上游连接（代理外层 TLS、CONNECT 状态与错误分类
//! 统一由路由模块负责），随后透明转发字节；目标 TLS 与证书/主机名校验由实际下载端 reqwest 端到端完成。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Method, Response};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use url::{Host, Url};

use super::policy::{resolve_error, MediaHost, MediaResolver, ResolveError, VerifiedResolver};
use super::session::{
    failure_message, http_status_for, read_head, wait_shutdown, Core, TransferStage, TunnelFailure,
    UpstreamFailure,
};
use crate::error::AppError;
use crate::proxy::{Fault, Route, Target};

/// 上游请求等待响应头的时限；流式读体由 reqwest read_timeout 管理空闲。
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const ADAPTER_REQUEST_LIMIT: usize = 16 * 1024;
const TUNNEL_FAILURE_TTL: Duration = Duration::from_secs(30);

/// 测试用额外信任根；生产路径始终为空，使用系统信任链。
#[derive(Clone, Default)]
pub(crate) struct TlsExtra {
    pub(crate) reqwest_roots_pem: Vec<String>,
}

pub(crate) struct ProxyEndpoint {
    /// 规范上游代理地址，交给 `crate::proxy::tunnel` 做外层 TLS 与 CONNECT。
    pub(crate) raw: String,
}

/// 每个媒体会话按主机保留有限数量的连接池。并行首批分片共享一次初始化。
pub(crate) struct DirectClients {
    allow_loopback: bool,
    extra: TlsExtra,
    hosts: Mutex<VecDeque<(String, Arc<OnceCell<Client>>)>>,
}

impl DirectClients {
    pub(super) fn new(extra: TlsExtra, allow_loopback: bool) -> Self {
        Self {
            extra,
            allow_loopback,
            hosts: Mutex::default(),
        }
    }

    fn slot(&self, host: &str) -> Arc<OnceCell<Client>> {
        const MAX_HOSTS: usize = 8;
        let mut hosts = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, slot)) = hosts.iter().find(|(name, _)| name == host) {
            return slot.clone();
        }
        if hosts.len() == MAX_HOSTS {
            hosts.pop_front();
        }
        let slot = Arc::new(OnceCell::new());
        hosts.push_back((host.to_owned(), slot.clone()));
        slot
    }

    async fn build(&self, host: Option<MediaHost<'_>>) -> Result<Client, ResolveError> {
        let Some(host) = host else {
            return public_client(&self.extra, self.allow_loopback)
                .map_err(|_| ResolveError::Temporary);
        };
        let resolver = MediaResolver::new(host).await?;
        let mut builder = base_builder(&self.extra).no_proxy().https_only(true);
        if let Some(tunnel) = &resolver.tunnel {
            builder = tunnel.bind(builder);
            #[cfg(test)]
            println!("media bound to verified Fake-IP tunnel");
        }
        builder
            .dns_resolver(Arc::new(VerifiedResolver::Media(Arc::new(resolver))))
            .build()
            .map_err(|_| ResolveError::Temporary)
    }

    async fn send<'a, F>(
        &self,
        core: &Core,
        target: &Target,
        spec: &'a RequestSpec,
        build: impl Fn(Option<MediaHost<'a>>) -> F,
    ) -> Result<Response, UpstreamFailure>
    where
        F: std::future::Future<Output = Result<Client, ResolveError>> + Send,
    {
        let denied = || {
            core.set_failure("media_incompatible");
            failure_from_code("media_incompatible")
        };
        let host = core.policy.tunnel_host(&spec.url, spec.special_redirect);
        // 空键只供普通公网解析器使用，不能复用已绑定隧道的连接。
        let key = host.map(MediaHost::name).unwrap_or_default();
        let mut retried = false;
        loop {
            let slot = self.slot(key);
            let client = match tokio::time::timeout(
                Duration::from_secs(5),
                slot.get_or_try_init(|| build(host)),
            )
            .await
            {
                Ok(Ok(client)) => client,
                Ok(Err(ResolveError::Denied)) => return Err(denied()),
                result => {
                    return Err(failure_from_code(core.report_transfer(
                        target,
                        TransferStage::Resolve,
                        result.is_err(),
                    )))
                }
            };
            // 首次解析或重建连接池时可能发生账号切换。
            if !core.policy.identity_current() {
                core.set_failure("soop_login");
                return Err(UpstreamFailure::new(
                    "soop_login",
                    "SOOP 观看权限需要重新确认",
                    403,
                ));
            }
            let err = match client
                .request(spec.method.clone(), spec.url.clone())
                .headers(spec.headers.clone())
                .send()
                .await
            {
                Ok(response) => return Ok(response),
                Err(err) => err,
            };
            if resolve_error(&err) != Some(ResolveError::BindingChanged) {
                return Err(classify_send_error(core, target, "", &err, false, false));
            }
            // 仅 DNS 建连前发现已验证的本机出口改变时重建。迟到的失败不能淘汰新池。
            self.hosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, current)| !Arc::ptr_eq(current, &slot));
            if retried {
                core.set_failure("proxy_stale");
                return Err(failure_from_code("proxy_stale"));
            }
            retried = true;
        }
    }
}

pub(crate) enum Egress {
    Direct {
        client: Arc<DirectClients>,
    },
    Proxy {
        endpoint: Arc<ProxyEndpoint>,
        /// 明文 HTTP 目标：标准绝对地址转发，Host 由代理自行解析。
        client_http: Client,
        /// HTTPS 目标：经本机已授权 CONNECT 适配器交给路由模块建立的隧道。
        client_https: Client,
    },
    /// 纯本机扇出消费端（共享 FLV 订阅者），不持有 HTTP 客户端也不向外回源。
    LocalOnly,
}

impl Egress {
    pub(crate) fn proxy_endpoint(&self) -> Option<&ProxyEndpoint> {
        match self {
            Egress::Direct { .. } | Egress::LocalOnly => None,
            Egress::Proxy { endpoint, .. } => Some(endpoint),
        }
    }

    /// 脱敏出口类型，仅用于诊断关联，不暴露代理地址。
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Egress::Direct { .. } => "direct",
            Egress::Proxy { .. } => "proxy",
            Egress::LocalOnly => "local",
        }
    }
}

fn config_error(message: &'static str) -> AppError {
    AppError::Platform {
        code: "proxy_config",
        message: message.to_string(),
    }
}

fn authority_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn base_builder(extra: &TlsExtra) -> reqwest::ClientBuilder {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_gzip()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(8);
    if !extra.reqwest_roots_pem.is_empty() {
        let certs: Vec<reqwest::Certificate> = extra
            .reqwest_roots_pem
            .iter()
            .filter_map(|pem| reqwest::Certificate::from_pem(pem.as_bytes()).ok())
            .collect();
        builder = builder.tls_certs_only(certs);
    }
    builder
}

/// 权威地址中的主机与端口，用于登记目标与隧道去向。
pub(crate) fn authority_of(url: &Url) -> String {
    let host = match url.host() {
        Some(Host::Ipv6(ip)) => authority_host(&ip.to_string()),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Domain(domain)) => domain.to_ascii_lowercase(),
        None => String::new(),
    };
    let port = url.port_or_known_default().unwrap_or(443);
    format!("{host}:{port}")
}

fn public_client(extra: &TlsExtra, allow_loopback: bool) -> Result<Client, reqwest::Error> {
    base_builder(extra)
        .no_proxy()
        .dns_resolver(Arc::new(VerifiedResolver::Public { allow_loopback }))
        .build()
}

/// 按传入路由构造固定出口；代理 HTTPS 目标时启动 127.0.0.1:0 的本机适配器并绑定短期令牌。
pub(crate) async fn build_egress(
    route: &Route,
    extra: &TlsExtra,
    allow_loopback: bool,
) -> Result<(Egress, Option<TcpListener>, String), AppError> {
    if route.direct {
        let client = Arc::new(DirectClients::new(extra.clone(), allow_loopback));
        return Ok((Egress::Direct { client }, None, String::new()));
    }
    let raw = route
        .endpoint
        .as_deref()
        .ok_or_else(|| config_error("代理线路缺少上游地址"))?;
    let url = Url::parse(raw).map_err(|_| config_error("代理地址无效"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(config_error("代理地址协议无效"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(config_error("代理地址不允许包含凭据"));
    }
    let host = match url.host().ok_or_else(|| config_error("代理地址缺少主机"))? {
        Host::Domain(domain) => domain.to_string(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    let https = url.scheme() == "https";
    let port = url
        .port_or_known_default()
        .ok_or_else(|| config_error("代理地址端口无效"))?;
    let origin = format!(
        "{}://{}:{}",
        if https { "https" } else { "http" },
        authority_host(&host),
        port
    );
    let proxy = reqwest::Proxy::all(origin.as_str()).map_err(|_| config_error("代理地址无效"))?;
    let client_http = base_builder(extra)
        .no_proxy()
        .proxy(proxy)
        .build()
        .map_err(|_| config_error("无法初始化代理媒体客户端"))?;
    let adapter = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(AppError::Io)?;
    let adapter_port = adapter.local_addr().map_err(AppError::Io)?.port();
    let tunnel_token = super::session::random_token();
    let auth = HeaderValue::from_str(&format!("Media {tunnel_token}"))
        .map_err(|_| config_error("无法初始化本机媒体适配器"))?;
    let local_proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{adapter_port}"))
        .map_err(|_| config_error("无法初始化本机媒体适配器"))?
        .custom_http_auth(auth);
    let client_https = base_builder(extra)
        .no_proxy()
        .proxy(local_proxy)
        .build()
        .map_err(|_| config_error("无法初始化受控媒体客户端"))?;
    Ok((
        Egress::Proxy {
            endpoint: Arc::new(ProxyEndpoint { raw: origin }),
            client_http,
            client_https,
        },
        Some(adapter),
        tunnel_token,
    ))
}

pub(crate) struct RequestSpec {
    pub(crate) special_redirect: bool,
    pub(crate) method: Method,
    pub(crate) url: Url,
    pub(crate) headers: HeaderMap,
}

fn failure_from_code(code: &'static str) -> UpstreamFailure {
    UpstreamFailure::new(code, failure_message(code), http_status_for(code))
}

fn reported(core: &Core, target: &Target, fault: Fault) -> UpstreamFailure {
    let code = core.report_fault(target, fault);
    failure_from_code(code)
}

fn error_chain_text(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = String::new();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(item) = cur {
        text.push_str(&item.to_string());
        text.push_str(" | ");
        cur = item.source();
    }
    text.to_ascii_lowercase()
}

/// 识别证书/握手失败；只用于判断目标 TLS 阶段错误（不据此换线或直连）。
pub(crate) fn looks_like_tls(text_lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "certificate",
        "unknownissuer",
        "notvalidforname",
        "invalid peer",
        "handshake",
        "rustls",
        "tls alert",
        "tls error",
        "tls handshake",
        "peer sent no certificates",
        "bad certificate",
        "wrong version number",
        "invalid server name",
        "received fatal alert",
        "alert received",
        "unknown ca",
    ];
    NEEDLES.iter().any(|needle| text_lower.contains(*needle))
}

/// 发送一次上游请求并按阶段归类失败；流内不换线，只把需要重新取流的结果交给调用方。
pub(crate) async fn send_request(
    core: &Core,
    target: &Target,
    spec: RequestSpec,
) -> Result<Response, UpstreamFailure> {
    send_request_with_timeout(core, target, spec, SEND_TIMEOUT).await
}

/// 带显式响应头等待时限的发送实现；生产固定使用 [`SEND_TIMEOUT`]，测试可注入短时限。
pub(crate) async fn send_request_with_timeout(
    core: &Core,
    target: &Target,
    spec: RequestSpec,
    timeout: Duration,
) -> Result<Response, UpstreamFailure> {
    let authority = authority_of(&spec.url);
    let (client, via_proxy_http) = match &core.egress {
        Egress::Direct { client: clients } => {
            let send = clients.send(core, target, &spec, |host| clients.build(host));
            return tokio::time::timeout(timeout, send)
                .await
                .unwrap_or_else(|_| {
                    Err(failure_from_code(core.report_transfer(
                        target,
                        TransferStage::Headers,
                        true,
                    )))
                });
        }
        Egress::LocalOnly => {
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "共享消费端不能直接回源",
                403,
            ));
        }
        Egress::Proxy {
            client_http,
            client_https,
            ..
        } => {
            if spec.url.scheme() == "http" {
                (client_http.clone(), true)
            } else {
                // HTTPS 目标经本机适配器：先登记本次隧道授权，请求结束（成功、失败或取消）后归还。
                core.grant_tunnel(&authority);
                (client_https.clone(), false)
            }
        }
    };
    let mut req = client.request(spec.method.clone(), spec.url.clone());
    if !spec.headers.is_empty() {
        req = req.headers(spec.headers);
    }
    let outcome = tokio::time::timeout(timeout, req.send()).await;
    if !via_proxy_http {
        core.release_tunnel_grant(&authority);
    }
    match outcome {
        Err(_) => {
            if !via_proxy_http {
                if let Some(code) = core.take_tunnel_failure(&authority) {
                    return Err(failure_from_code(code));
                }
            }
            // 响应头等待超时只说明本次请求/目标暂时无响应；明文 HTTP 经代理时无法据此证明
            // 共享代理端点不可用（真正建连失败会由 reqwest 连接错误单独归类），不得扩大影响。
            Err(failure_from_code(core.report_transfer(
                target,
                TransferStage::Headers,
                true,
            )))
        }
        Ok(Ok(response)) => {
            // 已确认本次为明文 HTTP 经上游代理且收到 407：上游要求代理认证，暂停修复；
            // 不要求附带 Proxy-Authenticate（部分代理会省略）。直连或 CONNECT 后内层源站的
            // 407 不经过该分支，仍按源站业务响应处理。
            if via_proxy_http && response.status().as_u16() == 407 {
                drop(response);
                return Err(reported(core, target, Fault::Config("proxy_auth")));
            }
            Ok(response)
        }
        Ok(Err(err)) => Err(classify_send_error(
            core,
            target,
            &authority,
            &err,
            true,
            via_proxy_http,
        )),
    }
}

/// 明文 HTTP 经代理的发送错误归类：只有明确的代理建连失败才属于共享端点故障；
/// 连接建立后的超时、响应头异常或请求读写错误仅按目标级临时故障处理。
fn classify_plain_proxy_error(is_connect: bool, tls: bool) -> Fault {
    if is_connect {
        if tls {
            // 连接 HTTPS 代理本身失败（外层证书/握手），属于代理配置问题。
            Fault::Config("proxy_tls")
        } else {
            Fault::TemporaryEndpoint
        }
    } else {
        Fault::TemporaryTarget
    }
}

fn classify_send_error(
    core: &Core,
    target: &Target,
    authority: &str,
    err: &reqwest::Error,
    via_proxy: bool,
    via_proxy_http: bool,
) -> UpstreamFailure {
    if resolve_error(err) == Some(ResolveError::Denied) {
        core.set_failure("media_incompatible");
        return failure_from_code("media_incompatible");
    }
    if via_proxy {
        // 适配器拒绝 CONNECT 时先记录结构化原因，优先采用，不解析错误文案。
        if let Some(code) = core.take_tunnel_failure(authority) {
            return failure_from_code(code);
        }
        let text = error_chain_text(err);
        if via_proxy_http {
            let fault = classify_plain_proxy_error(err.is_connect(), looks_like_tls(&text));
            return reported(core, target, fault);
        }
        // 隧道已建立（否则会有隧道失败记录）：此后属于目标阶段。
        // 证书/主机名等 TLS 错误单独报告且绝不触发换线；其余才按目标临时传输故障归因。
        if looks_like_tls(&text) {
            core.set_failure("media_tls");
            return failure_from_code("media_tls");
        }
        return reported(core, target, Fault::TemporaryTarget);
    }
    let text = error_chain_text(err);
    if looks_like_tls(&text) {
        core.set_failure("media_tls");
        return failure_from_code("media_tls");
    }
    let stage = if resolve_error(err) == Some(ResolveError::Temporary) || err.is_dns() {
        TransferStage::Resolve
    } else if err.is_connect() {
        TransferStage::Connect
    } else {
        TransferStage::Headers
    };
    failure_from_code(core.report_transfer(target, stage, err.is_timeout()))
}

// ===== 本机已授权 CONNECT 适配器（只服务本会话的 HTTPS 目标） =====

/// 写入本机 407 挑战（不记为代理故障，不消耗目标授权）。
async fn write_local_auth_required(stream: &mut TcpStream) {
    let text = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Media\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn write_reply(stream: &mut TcpStream, status: u16, reason: &str, extra: &str) {
    let text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n{extra}\r\n"
    );
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// 适配器接受循环：弱引用会话，最后一个 MediaInput 释放即退出；不占用下载并发许可。
pub(crate) async fn run_adapter(listener: TcpListener, core: std::sync::Weak<Core>) {
    let Some(initial) = core.upgrade() else {
        return;
    };
    let shutdown = initial.subscribe_shutdown();
    drop(initial);
    loop {
        tokio::select! {
            _ = wait_shutdown(shutdown.clone()) => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let Some(core) = core.upgrade() else { break };
                        tokio::spawn(async move {
                            handle_adapter_conn(stream, core).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }
    }
}

async fn handle_adapter_conn(stream: TcpStream, core: Arc<Core>) {
    let _ = stream.set_nodelay(true);
    let shutdown = core.subscribe_shutdown();
    tokio::select! {
        _ = wait_shutdown(shutdown) => {}
        _ = adapter_session(stream, &core) => {}
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn header_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = text.split("\r\n").skip(1);
    lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

fn parse_authority(raw: &str) -> Option<(String, u16)> {
    let raw = raw.trim();
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?;
        (host.to_string(), port)
    } else {
        let (host, port) = raw.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host.to_string(), port)
    };
    if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    let host = host.to_ascii_lowercase();
    if host
        .bytes()
        .any(|b| b == b'/' || b == b'@' || b == b' ' || b == b'\t' || b == b'\\')
    {
        return None;
    }
    Some((host, port))
}

/// 第一个 CONNECT 拒绝响应的状态码：本机 407 只表示适配器授权缺失，映射错误码时不当作上游 407。
fn reject_status(code: &str) -> (u16, &'static str) {
    match code {
        "proxy_config" => (407, "Proxy Authentication Required"),
        "proxy_restricted" | "media_incompatible" | "media_tls" => (403, "Forbidden"),
        "media_busy" => (503, "Service Unavailable"),
        _ => (502, "Bad Gateway"),
    }
}

async fn adapter_session(mut stream: TcpStream, core: &Core) {
    let head = match tokio::time::timeout(
        CONNECT_HEAD_TIMEOUT,
        read_head(&mut stream, ADAPTER_REQUEST_LIMIT),
    )
    .await
    {
        Ok(Ok((head, _))) => head,
        _ => {
            write_reply(&mut stream, 400, "Bad Request", "").await;
            return;
        }
    };
    let text = String::from_utf8_lossy(&head).into_owned();
    // 1. 最先检查本会话短期随机令牌；缺失或错误只回本机 407，不记录故障、不消耗目标授权。
    let expected_auth = format!("Media {}", core.tunnel_token);
    let provided = header_value(&text, "proxy-authorization").unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), expected_auth.as_bytes()) {
        write_local_auth_required(&mut stream).await;
        return;
    }
    let Some(first) = text.split("\r\n").next() else {
        write_reply(&mut stream, 400, "Bad Request", "").await;
        return;
    };
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        write_reply(&mut stream, 400, "Bad Request", "").await;
        return;
    }
    if parts[0] != "CONNECT" {
        write_reply(&mut stream, 405, "Method Not Allowed", "Allow: CONNECT\r\n").await;
        return;
    }
    let Some((host, port)) = parse_authority(parts[1]) else {
        write_reply(&mut stream, 400, "Bad Request", "").await;
        return;
    };
    let canonical = format!("{}:{}", authority_host(&host), port);
    // 2. 只接受本会话已登记的目标（由受控管线在检查策略后登记），不暴露通用隧道。
    if !core.has_tunnel_grant(&canonical) {
        core.record_tunnel_failure(&canonical, "media_incompatible");
        write_reply(&mut stream, 403, "Forbidden", "").await;
        return;
    }
    let target_url = match Url::parse(&format!("https://{canonical}/")) {
        Ok(url) => url,
        Err(_) => {
            core.record_tunnel_failure(&canonical, "media_incompatible");
            write_reply(&mut stream, 403, "Forbidden", "").await;
            return;
        }
    };
    // 3. 每个新隧道建立前重查域名/端口策略与会话端点限制（含旧会话限制）；
    // 复用 Core 的统一目标校验管线，特例主机只按精确形状放行，不做通用域名隧道。
    let target = match core.check_tunnel_target(&target_url) {
        Ok(target) => target,
        Err(failure) => {
            core.record_tunnel_failure(&canonical, failure.code);
            let (status, reason) = reject_status(failure.code);
            write_reply(&mut stream, status, reason, "").await;
            return;
        }
    };
    let Some(endpoint) = core.egress.proxy_endpoint() else {
        core.record_tunnel_failure(&canonical, "proxy_config");
        write_reply(&mut stream, 502, "Bad Gateway", "").await;
        return;
    };
    // 4. 上游连接、代理外层 TLS 与 CONNECT 统一复用路由模块的隧道实现及结构化故障。
    let mut upstream = match crate::proxy::tunnel(Some(endpoint.raw.as_str()), &target).await {
        Ok(io) => io,
        Err(fault) => {
            let code = core.report_fault(&target, fault);
            core.record_tunnel_failure(&canonical, code);
            let (status, reason) = reject_status(code);
            let extra = if status == 407 {
                "Proxy-Authenticate: MediaUpstream\r\n"
            } else {
                ""
            };
            write_reply(&mut stream, status, reason, extra).await;
            return;
        }
    };
    // 5. 隧道建立只证明这一阶段成功；透明双向转发至任一侧关闭或会话取消。
    if stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    let shutdown = core.subscribe_shutdown();
    tokio::select! {
        _ = wait_shutdown(shutdown) => {}
        _ = tokio::io::copy_bidirectional(&mut stream, upstream.as_mut()) => {}
    }
}

/// 清理超时的隧道失败记录（请求被取消时可能无人领取）。
pub(crate) fn prune_tunnel_failures(list: &mut Vec<TunnelFailure>) {
    let now = Instant::now();
    list.retain(|entry| now.saturating_duration_since(entry.at) <= TUNNEL_FAILURE_TTL);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_five_direct_media_routes_use_the_tunnel_aware_client() {
        use crate::proxy::Purpose;
        for platform in ["soop", "huya", "douyin", "bilibili", "douyu"] {
            for endpoint in [None, Some("http://127.0.0.1:23456".to_string())] {
                let route = Route::new(platform, Purpose::Media, endpoint, true, 0, None);
                let (egress, adapter, _) = build_egress(&route, &TlsExtra::default(), false)
                    .await
                    .unwrap();
                assert!(adapter.is_none());
                assert!(
                    matches!(egress, Egress::Direct {client} if !client.allow_loopback && client.hosts.lock().unwrap().is_empty())
                );
            }
        }
        let proxy = Route::new(
            "soop",
            Purpose::Media,
            Some("http://127.0.0.1:23456".into()),
            false,
            0,
            None,
        );
        let (egress, adapter, _) = build_egress(&proxy, &TlsExtra::default(), false)
            .await
            .unwrap();
        assert!(matches!(egress, Egress::Proxy { .. }));
        assert!(adapter.is_some());
    }

    #[tokio::test]
    async fn soop_rebinds_only_after_a_verified_change_and_retries_at_most_once() {
        use super::super::session::resource_tests::test_core;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct TestDns(ResolveError);
        impl reqwest::dns::Resolve for TestDns {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                let error = self.0;
                Box::pin(async move { Err(error.into()) })
            }
        }
        let url = "https://edge.sooplive.com/live/chunk.ts";
        let spec = RequestSpec {
            special_redirect: false,
            url: Url::parse(url).unwrap(),
            method: Method::GET,
            headers: HeaderMap::new(),
        };
        let target = Target::from_url(&spec.url).unwrap();
        use ResolveError::{BindingChanged, Denied};
        for (first, next, expected, code) in [
            (Denied, BindingChanged, 1, "media_incompatible"),
            (BindingChanged, Denied, 2, "media_incompatible"),
            (BindingChanged, BindingChanged, 2, "proxy_stale"),
        ] {
            let core = test_core("soop", url);
            let clients = DirectClients::new(TlsExtra::default(), false);
            let other = clients.slot("playlist.sooplive.com");
            let builds = AtomicUsize::new(0);
            let result = clients
                .send(&core, &target, &spec, |host| {
                    assert_eq!(host.unwrap().name(), "edge.sooplive.com");
                    let error = if builds.fetch_add(1, Ordering::Relaxed) == 0 {
                        first
                    } else {
                        next
                    };
                    async move {
                        Ok(Client::builder()
                            .no_proxy()
                            .dns_resolver(Arc::new(TestDns(error)))
                            .build()
                            .unwrap())
                    }
                })
                .await;
            assert_eq!(result.unwrap_err().code, code);
            assert_eq!(builds.load(Ordering::Relaxed), expected);
            assert!(Arc::ptr_eq(&other, &clients.slot("playlist.sooplive.com")));
        }
    }

    #[tokio::test]
    async fn soop_concurrent_fragments_reuse_one_host_pool_with_bounded_lifetime() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let clients = DirectClients::new(TlsExtra::default(), false);
        let initialized = AtomicUsize::new(0);
        let tasks = (0..1000).map(|_| async {
            let slot = clients.slot("edge.sooplive.com");
            slot.get_or_init(|| async {
                initialized.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                Client::builder().no_proxy().build().unwrap()
            })
            .await;
        });
        futures_util::future::join_all(tasks).await;
        assert_eq!(initialized.load(Ordering::Relaxed), 1);
        let slot = clients.slot("edge.sooplive.com");
        let first = Arc::downgrade(&slot);
        drop(slot);
        for i in 0..100 {
            let fresh = clients.slot(&format!("cdn-{i}.sooplive.com"));
            assert!(fresh.get().is_none());
        }
        assert_eq!(clients.hosts.lock().unwrap().len(), 8);
        assert!(first.upgrade().is_none());
        let last = Arc::downgrade(&clients.slot("cdn-99.sooplive.com"));
        drop(clients);
        assert!(last.upgrade().is_none());
    }

    #[test]
    fn authority_keeps_hostname_and_handles_ipv6() {
        let url = Url::parse("https://d1--cn-gotcha09.bilivideo.com/live/a.m3u8").unwrap();
        assert_eq!(authority_of(&url), "d1--cn-gotcha09.bilivideo.com:443");
        let url = Url::parse("http://[2001:db8::1]:8080/x").unwrap();
        assert_eq!(authority_of(&url), "[2001:db8::1]:8080");
        assert_eq!(
            parse_authority("[2001:db8::1]:443"),
            Some(("2001:db8::1".into(), 443))
        );
        assert_eq!(
            parse_authority("pull-flv-c13.douyincdn.com:443"),
            Some(("pull-flv-c13.douyincdn.com".into(), 443))
        );
        assert_eq!(parse_authority("host:0"), None);
        assert_eq!(parse_authority("host"), None);
    }

    #[test]
    fn extracts_proxy_authorization_case_insensitively() {
        let head = "CONNECT cdn.example:443 HTTP/1.1\r\nHost: cdn.example:443\r\nProxy-Authorization: Media abc\r\n\r\n";
        assert_eq!(header_value(head, "proxy-authorization"), Some("Media abc"));
        assert_eq!(header_value(head, "host"), Some("cdn.example:443"));
        assert_eq!(header_value(head, "missing"), None);
    }

    #[test]
    fn plain_proxy_error_classification_only_treats_connect_as_endpoint() {
        assert_eq!(
            classify_plain_proxy_error(true, false),
            Fault::TemporaryEndpoint
        );
        assert_eq!(
            classify_plain_proxy_error(true, true),
            Fault::Config("proxy_tls")
        );
        assert_eq!(
            classify_plain_proxy_error(false, false),
            Fault::TemporaryTarget
        );
        assert_eq!(
            classify_plain_proxy_error(false, true),
            Fault::TemporaryTarget
        );
    }
}
