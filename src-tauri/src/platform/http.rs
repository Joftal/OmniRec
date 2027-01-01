//! 共享 HTTP 客户端：统一 UA、超时、gzip，并在每次请求前交给代理管理器选路。
//!
//! `client()` 只用来构造 `RequestBuilder`；生产请求统一走 [`execute`]，
//! 由它按平台、用途、实际出口与端点复用连接池，逐跳校验目标并处理跳转。

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::platform::PlatformError;
use crate::proxy::{Blocked, Fault, ProxyManager, Purpose, Route, Target};

/// 平台接口对 UA 比较敏感，统一在这里维护。
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 平台接口响应体上限（16 MiB），防止异常或无限响应导致内存暴涨。
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// 通用请求总时限（与旧共享客户端保持一致）。
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 走代理时给代理建连/外层握手留 3 秒，尽量给安全直连留出剩余预算。
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 未显式限制时最多跟随 10 跳（与 reqwest 默认策略一致）。
const DEFAULT_REDIRECTS: usize = 10;

/// 仅用于无代理构造 `RequestBuilder`；真正的连接由 [`execute`] 按路由选择。
pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(DEFAULT_TOTAL_TIMEOUT)
            .gzip(true)
            .no_proxy()
            .retry(reqwest::retry::never())
            .build()
            .expect("构建 HTTP 客户端失败")
    })
}

/// 连接池按「平台 + 选中端点 + 实际是否直连」隔离；用途不参与建池。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    platform: String,
    endpoint: Option<String>,
    direct: bool,
}

fn pool() -> &'static Mutex<HashMap<PoolKey, reqwest::Client>> {
    static POOL: OnceLock<Mutex<HashMap<PoolKey, reqwest::Client>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn build_route_client(route: &Route) -> Result<reqwest::Client, PlatformError> {
    let uses_proxy = !route.direct && route.endpoint.is_some();
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(if uses_proxy {
            PROXY_CONNECT_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        })
        .timeout(DEFAULT_TOTAL_TIMEOUT)
        .gzip(true)
        .redirect(reqwest::redirect::Policy::none())
        // 关闭 reqwest/hyper 的协议层自动重试，失败重试只由上层在安全边界决定。
        .retry(reqwest::retry::never());
    if route.platform == super::soop::ID {
        // SOOP 短时取流结束后，客户端仍常驻路由池。为定时清扫留出一个周期，
        // 使空闲连接在 60 秒内释放，同时保留连续接口请求的连接复用。
        builder = builder.pool_idle_timeout(Duration::from_secs(20));
    }
    if uses_proxy {
        let endpoint = route
            .endpoint
            .as_deref()
            .ok_or_else(|| PlatformError::Network("代理端点缺失".into()))?;
        // 不回显端点原文，避免地址/凭据进入日志与错误。
        let proxy = reqwest::Proxy::all(endpoint)
            .map_err(|_| PlatformError::Network("代理地址无法用于 HTTP 客户端".into()))?;
        builder = builder.proxy(proxy);
    } else {
        // 普通直连与临时直连都必须显式忽略环境变量代理。
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| PlatformError::Network("构建路由 HTTP 客户端失败".into()))
}

fn route_client(route: &Route) -> Result<reqwest::Client, PlatformError> {
    let key = PoolKey {
        platform: route.platform.clone(),
        endpoint: route.endpoint.clone(),
        direct: route.direct,
    };
    if let Ok(guard) = pool().lock() {
        if let Some(client) = guard.get(&key) {
            return Ok(client.clone());
        }
    }
    let client = build_route_client(route)?;
    if let Ok(mut guard) = pool().lock() {
        // 每个平台每类出口（直连/代理）只保留当前端点的一份池；换代理地址时
        // 替换旧端点池，避免历史代理地址无限累积。旧客户端仍被在途请求持有。
        guard.retain(|existing, _| {
            existing.platform != key.platform || existing.direct != key.direct
        });
        guard.insert(key, client.clone());
    }
    Ok(client)
}

pub(crate) async fn read_body_capped(
    response: reqwest::Response,
    url: &str,
) -> Result<Vec<u8>, PlatformError> {
    read_body_capped_limit(response, url, MAX_RESPONSE_BYTES).await
}

/// 与 [`read_body_capped`] 相同，但允许认证模块按自己的 `MAX_BODY` 边读边限流。
///
/// 读取中途断流属于传输失败（保留读体阶段），不能伪装成解析失败或空结果。
fn response_context(response: &reqwest::Response) -> Option<ResponseContext> {
    response.extensions().get::<ResponseContext>().cloned()
}

fn report_success(context: &ResponseContext) {
    let manager = crate::proxy::manager();
    if manager.current(&context.route) {
        manager.success(&context.route, &context.target);
    }
}

fn report_body_failure(context: &ResponseContext) {
    let manager = crate::proxy::manager();
    if manager.current(&context.route) {
        // 中途断流/解码失败不足以证明代理端点临时故障，保持代理优先且不自动直连。
        let _ = manager.failed(&context.route, &context.target, Fault::Other);
    }
}

/// 响应头到达不等于传输完整；只有读体结束才上报成功，中途断流单独上报失败。
pub(crate) async fn read_body_capped_limit(
    mut response: reqwest::Response,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, PlatformError> {
    let context = response_context(&response);
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(PlatformError::Parse(format!(
                "{} → 响应体超过上限（{} 字节）",
                redact_url(url),
                len
            )));
        }
    }
    let mut buf = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(PlatformError::Parse(format!(
                        "{} → 响应体超过上限（>{max_bytes} 字节）",
                        redact_url(url)
                    )));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => {
                if let Some(context) = &context {
                    report_success(context);
                }
                break;
            }
            Err(err) => {
                let detail = format!(
                    "{} → 读取响应体失败：{}",
                    redact_url(url),
                    err.without_url()
                );
                if let Some(context) = &context {
                    report_body_failure(context);
                }
                return Err(PlatformError::Network(detail));
            }
        }
    }
    Ok(buf)
}

/// 读取文本响应体并保留读体失败阶段（用于 HTML 页面等非 JSON 场景）。
pub(crate) async fn read_text_capped(
    response: reqwest::Response,
    url: &str,
) -> Result<String, PlatformError> {
    let bytes = read_body_capped(response, url).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 带响应元信息的结果。斗鱼签名要求用服务器时间（响应 Date 头）而不是本地时钟，
/// 所以这里把 Date 一并带出来。
pub struct Fetched<T> {
    pub data: T,
    /// 响应 Date 头对应的 Unix 秒
    pub date: Option<i64>,
}

const SENSITIVE_PATH_KEYS: [&str; 14] = [
    "access_token",
    "refresh_token",
    "authorization",
    "password",
    "passwd",
    "sessionid",
    "session",
    "ticket",
    "secret",
    "signature",
    "token",
    "sign",
    "sig",
    "key",
];

fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn looks_like_uuid(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(parts.iter())
            .all(|(want, part)| part.len() == *want && is_hex(part))
}

fn looks_like_secret(value: &str) -> bool {
    let len = value.len();
    if len >= 16
        && ["tok_", "token_", "sig_", "sk_", "secret_"]
            .iter()
            .any(|prefix| value.starts_with(prefix))
    {
        return true;
    }
    if len < 24 {
        return false;
    }
    if looks_like_uuid(value) {
        return true;
    }
    if len >= 32 && is_hex(value) {
        return true;
    }
    let allowed = value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%' | b'=' | b'+')
    });
    if len >= 32 && allowed {
        let digits = value.bytes().filter(|b| b.is_ascii_digit()).count();
        let letters = value.bytes().filter(|b| b.is_ascii_alphabetic()).count();
        if digits >= 8 && letters >= 8 {
            return true;
        }
    }
    false
}

fn redact_path_segment(segment: &str) -> String {
    if segment.is_empty() {
        return String::new();
    }
    let lower = segment.to_ascii_lowercase();
    let mut out = String::new();
    let mut cursor = 0;
    let mut redacted = false;
    while cursor < segment.len() {
        let mut hit: Option<(usize, &str)> = None;
        for key in SENSITIVE_PATH_KEYS {
            let needle = format!("{key}=");
            let Some(pos) = lower[cursor..].find(&needle).map(|at| cursor + at) else {
                continue;
            };
            // monkey= 里的 key= 不是参数名；要求前面不是字母或数字。
            let boundary = pos == 0 || !lower.as_bytes()[pos - 1].is_ascii_alphanumeric();
            if boundary && hit.is_none_or(|(best, _)| pos < best) {
                hit = Some((pos, key));
            }
        }
        let Some((pos, key)) = hit else {
            out.push_str(&segment[cursor..]);
            break;
        };
        let value_start = pos + key.len() + 1;
        let value_end = segment[value_start..]
            .find('&')
            .map(|at| value_start + at)
            .unwrap_or(segment.len());
        out.push_str(&segment[cursor..value_start]);
        out.push_str("***");
        cursor = value_end;
        redacted = true;
    }
    if redacted {
        return out;
    }
    if looks_like_secret(segment) {
        return "***".into();
    }
    segment.to_string()
}

fn redact_path(path: &str) -> String {
    path.split('/')
        .map(redact_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// 受控输入以令牌开头，播放器与图片位于 /s、/i 下。保留可诊断的资源名。
pub(crate) fn log_path(url: &reqwest::Url) -> String {
    if matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) && url.path() != "/" {
        let mut parts = url.path().trim_start_matches('/').split('/');
        let prefix = match parts.next() {
            Some("s") => "/s/***",
            Some("i") => "/i/***",
            _ => return "/***".into(),
        };
        parts.next();
        let tail = parts.map(redact_path_segment).collect::<Vec<_>>().join("/");
        return if tail.is_empty() {
            prefix.into()
        } else {
            format!("{prefix}/{tail}")
        };
    }
    redact_path(url.path())
}

fn redact_raw_url(raw: &str) -> String {
    // 解析失败时按 scheme://authority/path 手工切分：userinfo 只可能出现在
    // authority 里，不能拿整串的最后一个 '@' 判断，否则 path 里的 '@' 会被误当 userinfo。
    let authority_start = raw.find("://").map(|at| at + 3).unwrap_or(0);
    let authority_end = raw[authority_start..]
        .find('/')
        .map(|at| authority_start + at)
        .unwrap_or(raw.len());
    let authority = &raw[authority_start..authority_end];
    let host = match authority.rfind('@') {
        Some(at) => format!("***@{}", &authority[at + 1..]),
        None => authority.to_string(),
    };
    let path = &raw[authority_end..];
    format!("{}{}{}", &raw[..authority_start], host, redact_path(path))
}

/// 日志/错误里只保留 URL 的 scheme/host/path 与查询参数的键。
///
/// 直播平台的取流地址常把 token、sign、deadline 放在 query 里（B 站、斗鱼都是），
/// 原样写进日志等于把可重放的地址留在磁盘上。这里把值统一替换成 `***`，
/// 既保留排障需要的接口名与参数名，又不泄露凭据。
pub fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        let raw = url.split(['?', '#']).next().unwrap_or(url);
        // 解析失败的 URL 也可能带 userinfo；不能只去掉 query 就把原文返回来。
        return redact_raw_url(raw);
    };
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("***");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("***"));
    }
    let redacted_path = log_path(&parsed);
    if redacted_path != parsed.path() {
        parsed.set_path(&redacted_path);
    }
    if parsed.query().is_some() {
        let keys: Vec<String> = parsed
            .query_pairs()
            .map(|(key, _)| format!("{key}=***"))
            .collect();
        parsed.set_query(Some(&keys.join("&")));
    }
    if parsed.fragment().is_some() {
        parsed.set_fragment(Some("***"));
    }
    parsed.to_string()
}

/// 请求错误里不要带原始 URL。
///
/// 扫码轮询把 qrcode_key 放在 query 上，URL 会随 reqwest 的错误 Display 一起
/// 进入日志；`redact_url` 只处理我们自己拼的那一段，必须再把错误自带的 URL
/// 摘掉，否则 qrcode_key、token 这类一次性凭据仍会落盘。
pub(crate) fn request_error(url: &str, err: reqwest::Error) -> String {
    format!("{} → {}", redact_url(url), err.without_url())
}

fn parse_date(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let value = headers.get(reqwest::header::DATE)?.to_str().ok()?;
    jiff::fmt::rfc2822::parse(value)
        .ok()
        .map(|date| date.timestamp().as_second())
}

// ---------------------------------------------------------------------------
// 路由上下文（scoped / pinned）
// ---------------------------------------------------------------------------

struct ScopeState {
    route: Route,
    next: Option<Route>,
}

tokio::task_local! {
    /// 只随当前 future 链传播，不跨 `tokio::spawn`。
    static ROUTE_SCOPE: Arc<Mutex<ScopeState>>;
    /// `pinned` 用来在作用域结束后取回本次操作中发现的新线路。
    static NEXT_SINK: Arc<Mutex<Option<Route>>>;
}

fn current_scope() -> Option<Arc<Mutex<ScopeState>>> {
    ROUTE_SCOPE.try_with(Arc::clone).ok()
}

fn record_scope_next(scope: &Option<Arc<Mutex<ScopeState>>>, route: Route) {
    let state = scope.as_ref().and_then(|scope| scope.lock().ok());
    if let Some(mut state) = state {
        let _ = state.next.get_or_insert_with(|| route.clone());
    }
    let _ = NEXT_SINK.try_with(|sink| {
        if let Ok(mut slot) = sink.lock() {
            let _ = slot.get_or_insert(route);
        }
    });
}

/// 查询当前实际会使用的路由（优先外层 scoped 固定路由），供依赖出口的缓存键使用。
pub(crate) fn route_for(
    platform: &str,
    purpose: Purpose,
    target: Option<&Target>,
) -> Result<Route, PlatformError> {
    let scoped = current_scope()
        .and_then(|scope| scope.lock().ok().map(|state| state.route.clone()))
        .filter(|route| route.platform == platform);
    if let Some(route) = scoped {
        return Ok(route);
    }
    crate::proxy::manager()
        .route(platform, purpose, target)
        .map_err(PlatformError::from)
}

/// 取流 / WS 等长操作的固定路由作用域。
///
/// 作用域内请求不再自行换线重发；失败时只更新健康并记录可用新线路。
pub async fn scoped<F: Future>(route: Route, f: F) -> F::Output {
    let state = Arc::new(Mutex::new(ScopeState { route, next: None }));
    ROUTE_SCOPE.scope(state, f).await
}

/// 与 [`scoped`] 相同，并收集本次操作中管理器允许尝试的新线路。
pub async fn pinned<F: Future>(route: Route, f: F) -> (F::Output, Option<Route>) {
    let sink = Arc::new(Mutex::new(None));
    let output = scoped(route, NEXT_SINK.scope(Arc::clone(&sink), f)).await;
    let next = sink.lock().ok().and_then(|slot| slot.clone());
    (output, next)
}

// ---------------------------------------------------------------------------
// 请求执行
// ---------------------------------------------------------------------------

struct ExecOptions {
    replay: bool,
    redirects: usize,
    /// 发送前由 send_inner 自动注入过保存的 Cookie；跨域/协议变化时可重新评估。
    auto_cookie: bool,
}

/// 附加在最终响应上的路由上下文，供读体结束时上报传输成功/失败。
#[derive(Clone)]
struct ResponseContext {
    route: Route,
    target: Target,
}

/// 高层助手传给 `send_inner` 的执行选项。
#[derive(Clone, Copy)]
struct SendOptions {
    inject_cookie: bool,
    throttle_precondition: bool,
    replay: bool,
    redirects: usize,
}

fn is_followable_redirect(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn same_origin(previous: &reqwest::Url, next: &reqwest::Url) -> bool {
    previous.scheme() == next.scheme()
        && previous.host_str() == next.host_str()
        && previous.port_or_known_default() == next.port_or_known_default()
}

fn strip_sensitive_headers(headers: &mut reqwest::header::HeaderMap) {
    for name in [
        reqwest::header::COOKIE,
        reqwest::header::AUTHORIZATION,
        reqwest::header::PROXY_AUTHORIZATION,
        reqwest::header::HOST,
    ] {
        headers.remove(name);
    }
    headers.remove("cookie2");
    headers.remove("www-authenticate");
}

fn drop_payload_headers(headers: &mut reqwest::header::HeaderMap) {
    for name in [
        reqwest::header::CONTENT_TYPE,
        reqwest::header::CONTENT_LENGTH,
        reqwest::header::CONTENT_ENCODING,
        reqwest::header::TRANSFER_ENCODING,
    ] {
        headers.remove(name);
    }
}

/// 自动注入保存的 Cookie 时，只允许发给显式平台自己的 HTTPS 域名。
fn saved_cookie_for_platform_url(platform: &str, url: &reqwest::Url) -> Option<String> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    if crate::credential::platform_for_host(host) != Some(platform) {
        return None;
    }
    crate::credential::cookie_for_url(url.as_str())
}

fn error_stage(err: &reqwest::Error) -> &'static str {
    if err.is_connect() || err.is_dns() {
        "连接失败"
    } else if err.is_timeout() {
        "请求超时"
    } else if err.is_body() || err.is_decode() {
        "读取响应体失败"
    } else if err.is_redirect() {
        "重定向失败"
    } else {
        "请求失败"
    }
}

/// 只有明确在建立连接阶段失败，才能证明请求字节尚未发出。
fn provably_unsent(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_dns() || err.is_builder()
}

fn url_has_credentials(url: &reqwest::Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn platform_allows_redirect_host(platform: &str, host: &str) -> bool {
    if crate::credential::platform_for_host(host) == Some(platform) {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if platform == "douyin" && (lower == "amemv.com" || lower.ends_with(".amemv.com")) {
        return true;
    }
    crate::platform::adapter_for(platform).is_ok_and(|adapter| {
        reqwest::Url::parse(&format!("https://{host}/")).is_ok_and(|url| adapter.matches(&url))
    })
}

/// 逐跳限制：仅同平台/同主机、默认端口或原端口，禁止凭据、降级与未知协议。
fn validate_redirect_target(
    platform: &str,
    previous: &reqwest::Url,
    next: &reqwest::Url,
) -> Result<(), PlatformError> {
    let reject = |reason: &str| {
        PlatformError::Network(format!(
            "{} → 拒绝跳转：{reason}",
            redact_url(previous.as_str())
        ))
    };
    if !matches!(next.scheme(), "http" | "https") {
        return Err(reject("不支持的协议"));
    }
    if url_has_credentials(next) {
        return Err(reject("地址包含凭据"));
    }
    if previous.scheme() == "https" && next.scheme() == "http" {
        return Err(reject("禁止 HTTPS 降级"));
    }
    let Some(host) = next.host_str() else {
        return Err(reject("缺少主机"));
    };
    let same_host = previous
        .host_str()
        .is_some_and(|prev| prev.eq_ignore_ascii_case(host));
    if !same_host && !platform_allows_redirect_host(platform, host) {
        return Err(reject("目标主机不属于当前平台"));
    }
    let Some(next_port) = next.port_or_known_default() else {
        return Err(reject("缺少端口"));
    };
    if next_port == 0 {
        return Err(reject("端口非法"));
    }
    let default_port = if next.scheme() == "https" { 443 } else { 80 };
    let same_port = previous.port_or_known_default() == Some(next_port);
    if next_port != default_port && !same_port {
        return Err(reject("端口不在允许范围"));
    }
    Ok(())
}

async fn classify_failure(
    manager: &ProxyManager,
    route: &Route,
    target: &Target,
    err: &reqwest::Error,
    deadline: std::time::Instant,
) -> Fault {
    if err.is_body() || err.is_decode() || err.is_redirect() || err.is_builder() {
        return Fault::Other;
    }
    if err.is_connect() || err.is_dns() || err.is_timeout() || err.is_request() {
        if route.endpoint.is_some() {
            // 无凭据复核本身也受原请求剩余预算限制，单次最多 3 秒；超时按普通错误处理。
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .filter(|remaining| !remaining.is_zero());
            let Some(remaining) = remaining else {
                return Fault::Other;
            };
            let budget = remaining.min(Duration::from_secs(3));
            return match tokio::time::timeout(budget, manager.diagnose(route, target)).await {
                Ok(fault) => fault,
                Err(_) => Fault::Other,
            };
        }
        return Fault::TemporaryTarget;
    }
    Fault::Other
}

fn blocked_to_error(blocked: Blocked, network_detail: String) -> PlatformError {
    if blocked.code == "proxy_unknown" {
        PlatformError::Network(network_detail)
    } else {
        PlatformError::Proxy(blocked)
    }
}

fn stale_proxy_error() -> PlatformError {
    PlatformError::Proxy(Blocked {
        code: "proxy_stale".to_string(),
    })
}

async fn execute_request(
    platform: &str,
    purpose: Purpose,
    request: reqwest::Request,
    options: ExecOptions,
    unsent_request: &mut bool,
) -> Result<reqwest::Response, PlatformError> {
    let manager = crate::proxy::manager();
    let initial_url = request.url().clone();
    if url_has_credentials(&initial_url) {
        return Err(PlatformError::Network(format!(
            "{} → 请求地址不能包含凭据",
            redact_url(initial_url.as_str())
        )));
    }
    let initial_target = Target::from_url(&initial_url).ok_or_else(|| {
        PlatformError::Network(format!(
            "{} → 不支持的请求地址",
            redact_url(initial_url.as_str())
        ))
    })?;
    let total_budget = request.timeout().copied().unwrap_or(DEFAULT_TOTAL_TIMEOUT);
    let deadline = std::time::Instant::now() + total_budget;
    let scope = current_scope();
    let scoped_route = scope
        .as_ref()
        .and_then(|state| state.lock().ok().map(|guard| guard.route.clone()))
        .filter(|route| route.platform == platform);
    let in_scope = scoped_route.is_some();
    let mut route = match scoped_route {
        Some(route) => route,
        None => manager
            .route(platform, purpose, Some(&initial_target))
            .map_err(PlatformError::from)?,
    };
    let mut retry_base = request.try_clone();
    let mut next_request = Some(request);
    let mut failover_used = false;

    'attempt: loop {
        let mut current_req = next_request.take().ok_or_else(|| {
            PlatformError::Network(format!(
                "{} → 请求重试状态丢失",
                redact_url(initial_url.as_str())
            ))
        })?;
        let mut current_url = current_req.url().clone();
        let mut current_target = Target::from_url(&current_url).ok_or_else(|| {
            PlatformError::Network(format!(
                "{} → 不支持的请求地址",
                redact_url(current_url.as_str())
            ))
        })?;
        let mut redirects_used = 0usize;

        loop {
            if !manager.current(&route) {
                return Err(stale_proxy_error());
            }
            if let Err(blocked) = manager.check_target(&route, &current_target) {
                return Err(PlatformError::Proxy(blocked));
            }
            let now = std::time::Instant::now();
            let Some(remaining) = deadline
                .checked_duration_since(now)
                .filter(|d| !d.is_zero())
            else {
                return Err(PlatformError::Network(format!(
                    "{} → 请求超时：总时限已用尽",
                    redact_url(current_url.as_str())
                )));
            };
            *current_req.timeout_mut() = Some(remaining);
            let backup = current_req.try_clone();
            let client = route_client(&route)?;
            tracing::debug!(
                target: "omnirec_lib::platform",
                url = %redact_url(current_url.as_str()),
                platform = %platform,
                purpose = ?route.purpose,
                direct = route.direct,
                via_proxy = route.endpoint.is_some() && !route.direct,
                "请求平台接口"
            );
            #[cfg(test)]
            let started = std::time::Instant::now();
            let result = client.execute(current_req).await;
            let mut response = match result {
                Ok(response) => response,
                Err(err) => {
                    if !manager.current(&route) {
                        return Err(stale_proxy_error());
                    }
                    let fault =
                        classify_failure(&manager, &route, &current_target, &err, deadline).await;
                    let stage = error_stage(&err);
                    #[cfg(test)]
                    if platform == "soop" {
                        let api = match current_url.path() {
                            "/afreeca/player_live_api.php" => "player",
                            "/broad_stream_assign.html" => "assign",
                            path if path.ends_with("/station") => "station",
                            _ => "other",
                        };
                        println!(
                            "soop api stage={stage} api={api} elapsed={:?} timeout={} dns={} status={:?}",
                            started.elapsed(),
                            err.is_timeout(),
                            err.is_dns(),
                            err.status().map(|s| s.as_u16())
                        );
                    }
                    let unsent = provably_unsent(&err);
                    *unsent_request = unsent && redirects_used == 0 && !failover_used;
                    let detail = format!(
                        "{} → {}：{}",
                        redact_url(current_url.as_str()),
                        stage,
                        err.without_url()
                    );
                    match manager.failed(&route, &current_target, fault) {
                        Ok(new_route) => {
                            if in_scope {
                                record_scope_next(&scope, new_route);
                                return Err(stale_proxy_error());
                            }
                            // 一次性操作（replay=false）只有从未收到任何响应、且本次连接
                            // 明确未发出时才允许换线，绝不在已收到重定向后重发原请求。
                            let can_retry = !failover_used
                                && retry_base.is_some()
                                && (options.replay || (redirects_used == 0 && unsent));
                            if can_retry {
                                failover_used = true;
                                let Some(retry_request) = retry_base.take() else {
                                    return Err(PlatformError::Network(detail));
                                };
                                if let Err(blocked) =
                                    manager.check_target(&new_route, &initial_target)
                                {
                                    return Err(PlatformError::Proxy(blocked));
                                }
                                route = new_route;
                                next_request = Some(retry_request);
                                continue 'attempt;
                            }
                            return Err(PlatformError::Network(detail));
                        }
                        Err(blocked) => return Err(blocked_to_error(blocked, detail)),
                    }
                }
            };

            if !manager.current(&route) {
                return Err(stale_proxy_error());
            }

            // 只有明文 HTTP 经代理收到 407 才可能是上游代理要求认证；HTTPS 源站响应
            // 位于隧道内，407 属于平台业务响应，不能据此误判代理配置错误。
            if !route.direct
                && route.endpoint.is_some()
                && current_url.scheme() == "http"
                && !current_target.tunnel
                && response.status() == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED
            {
                let detail = format!(
                    "{} → HTTP {}",
                    redact_url(current_url.as_str()),
                    response.status()
                );
                match manager.failed(&route, &current_target, Fault::Config("proxy_auth")) {
                    Ok(new_route) => {
                        if in_scope {
                            record_scope_next(&scope, new_route);
                            return Err(stale_proxy_error());
                        }
                        return Err(PlatformError::Network(detail));
                    }
                    Err(blocked) => return Err(blocked_to_error(blocked, detail)),
                }
            }

            let next_redirect =
                if is_followable_redirect(response.status()) && options.redirects > 0 {
                    match response.headers().get(reqwest::header::LOCATION) {
                        Some(location) => {
                            if redirects_used >= options.redirects {
                                return Err(PlatformError::Network(format!(
                                    "{} → 重定向次数超过上限（{}）",
                                    redact_url(current_url.as_str()),
                                    options.redirects
                                )));
                            }
                            location
                                .to_str()
                                .ok()
                                .and_then(|text| current_url.join(text).ok())
                        }
                        None => None,
                    }
                } else {
                    None
                };

            if let Some(next_url) = next_redirect {
                validate_redirect_target(platform, &current_url, &next_url)?;
                let Some(next_target) = Target::from_url(&next_url) else {
                    return Err(PlatformError::Network(format!(
                        "{} → 跳转地址无效",
                        redact_url(current_url.as_str())
                    )));
                };
                if let Err(blocked) = manager.check_target(&route, &next_target) {
                    return Err(PlatformError::Proxy(blocked));
                }
                let Some(mut next_req) = backup else {
                    return Err(PlatformError::Network(format!(
                        "{} → 跳转需要重放请求体，但请求体无法复制",
                        redact_url(current_url.as_str())
                    )));
                };
                let status = response.status().as_u16();
                if status == 303 {
                    if *next_req.method() != reqwest::Method::HEAD {
                        *next_req.method_mut() = reqwest::Method::GET;
                    }
                    *next_req.body_mut() = None;
                    drop_payload_headers(next_req.headers_mut());
                } else if matches!(status, 301 | 302) && *next_req.method() == reqwest::Method::POST
                {
                    *next_req.method_mut() = reqwest::Method::GET;
                    *next_req.body_mut() = None;
                    drop_payload_headers(next_req.headers_mut());
                }
                let cross_origin = !same_origin(&current_url, &next_url);
                if cross_origin {
                    let preserves_body = next_req.body().is_some();
                    let preserves_method = *next_req.method() != reqwest::Method::GET
                        && *next_req.method() != reqwest::Method::HEAD;
                    // 跨站 307/308 不得携带原 POST body，其他跨域带体跳转同样拒绝。
                    if preserves_body || (matches!(status, 307 | 308) && preserves_method) {
                        return Err(PlatformError::Network(format!(
                            "{} → 拒绝跳转：跨站跳转不转发请求体",
                            redact_url(current_url.as_str())
                        )));
                    }
                }
                *next_req.url_mut() = next_url.clone();
                if cross_origin {
                    strip_sensitive_headers(next_req.headers_mut());
                    let redirect_cookie = if options.auto_cookie {
                        saved_cookie_for_platform_url(platform, &next_url)
                    } else {
                        None
                    };
                    if let Some(cookie) = redirect_cookie {
                        attach_cookie_header(
                            &mut next_req,
                            next_url.as_str(),
                            Some(cookie.as_str()),
                            true,
                        );
                    }
                }
                redirects_used += 1;
                current_req = next_req;
                current_url = next_url;
                current_target = next_target;
                continue;
            }

            if !manager.current(&route) {
                return Err(stale_proxy_error());
            }
            response.extensions_mut().insert(ResponseContext {
                route: route.clone(),
                target: current_target.clone(),
            });
            return Ok(response);
        }
    }
}

/// 低层请求执行入口：不自动注入 Cookie，也不拦截平台 HTTP 状态。
///
/// `replay` 表示该操作是否可安全重放；没有外层 [`scoped`] 时，临时故障最多安全换线一次。
pub async fn execute(
    platform: &str,
    purpose: Purpose,
    request: reqwest::RequestBuilder,
    replay: bool,
    redirects: usize,
) -> Result<reqwest::Response, PlatformError> {
    let url = request
        .try_clone()
        .and_then(|builder| builder.build().ok())
        .map(|request| request.url().to_string());
    let request = match request.build() {
        Ok(request) => request,
        Err(err) => {
            let target = url.as_deref().unwrap_or("");
            return Err(PlatformError::Network(request_error(target, err)));
        }
    };
    execute_request(
        platform,
        purpose,
        request,
        ExecOptions {
            replay,
            redirects,
            auto_cookie: false,
        },
        &mut false,
    )
    .await
}

/// Report a proven connection failure separately from an ambiguous POST timeout.
/// No redirects, automatic cookie injection or replay of submitted requests.
pub(crate) async fn submit_once(
    platform: &str,
    purpose: Purpose,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, (PlatformError, bool)> {
    let request = request
        .build()
        .map_err(|err| (PlatformError::Network(err.without_url().to_string()), false))?;
    let mut unsent = false;
    execute_request(
        platform,
        purpose,
        request,
        ExecOptions {
            replay: false,
            redirects: 0,
            auto_cookie: false,
        },
        &mut unsent,
    )
    .await
    .map_err(|e| (e, unsent))
}

/// 发请求时保留 HTTP 412 为普通 `Network` 错误（携带 `HTTP 412` 文案），
/// 供需要区分 412 的调用方（如 B 站 correspond 续期页）判断公钥是否失效；
/// 普通平台请求仍把 412 映射成 `Throttled`，不影响批量风控冷却。
async fn send_inner(
    platform: &str,
    purpose: Purpose,
    request: reqwest::RequestBuilder,
    url: &str,
    options: SendOptions,
) -> Result<reqwest::Response, PlatformError> {
    // 统一在这里挂登录态：调用方没显式给 Cookie（扫码校验、登录接口）才用本地存的，
    // 这样既不会把同一个 Cookie 头发两遍，也避免每个适配器都去查一次凭据。
    let mut request = request
        .build()
        .map_err(|err| PlatformError::Network(request_error(url, err)))?;
    let has_explicit_cookie = request.headers().contains_key(reqwest::header::COOKIE);
    attach_saved_cookie(&mut request, url, options.inject_cookie);
    let auto_cookie =
        !has_explicit_cookie && request.headers().contains_key(reqwest::header::COOKIE);

    tracing::debug!(target: "omnirec_lib::platform", url = %redact_url(url), platform = %platform, purpose = ?purpose, "请求平台接口");
    let response = execute_request(
        platform,
        purpose,
        request,
        ExecOptions {
            replay: options.replay,
            redirects: options.redirects,
            auto_cookie,
        },
        &mut false,
    )
    .await?;

    if !response.status().is_success() {
        // 收到源站 HTTP 响应即证明该出口传输可达；即使业务状态是 429/412/5xx。
        if let Some(context) = response_context(&response) {
            report_success(&context);
        }
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        tracing::warn!(
            target: "omnirec_lib::platform",
            url = %redact_url(url),
            status = status.as_u16(),
            retry_after = retry_after.unwrap_or_default(),
            "平台接口返回非 2xx"
        );
        // 429/412 是平台明确在说「慢一点」：映射成带秒数的 Throttled，
        // 批量检查才能整平台冷却，而不是把它当普通网络错误立刻重试。
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (options.throttle_precondition && status == reqwest::StatusCode::PRECONDITION_FAILED)
        {
            return Err(PlatformError::Throttled {
                retry_after: retry_after.unwrap_or(30),
            });
        }
        if matches!(status.as_u16(), 401 | 403)
            && matches!(purpose, Purpose::Follow | Purpose::Room | Purpose::Stream)
            && matches!(platform, "bilibili" | "douyu" | "huya" | "douyin")
            && (auto_cookie || purpose == Purpose::Follow)
        {
            if platform == "huya" && purpose != Purpose::Follow {
                return Err(PlatformError::PageAccessDenied(status.as_u16()));
            }
            return Err(PlatformError::Upstream {
                code: i64::from(status.as_u16()),
                message: format!("平台接口拒绝访问（HTTP {}）", status.as_u16()),
            });
        }
        return Err(PlatformError::Network(format!(
            "{} → HTTP {}",
            redact_url(url),
            status
        )));
    }
    Ok(response)
}

/// 把给定 Cookie 注入请求的纯辅助函数，不读取任何进程级全局状态。
/// `inject_cookie` 为 false 时严格匿名；请求已有 Cookie 头时不覆盖。
pub(crate) fn attach_cookie_header(
    request: &mut reqwest::Request,
    url: &str,
    saved_cookie: Option<&str>,
    inject_cookie: bool,
) {
    if !inject_cookie || request.headers().get(reqwest::header::COOKIE).is_some() {
        return;
    }
    let Some(cookie) = saved_cookie else {
        return;
    };
    match reqwest::header::HeaderValue::from_str(cookie) {
        Ok(value) => {
            request.headers_mut().insert(reqwest::header::COOKIE, value);
        }
        Err(_) => {
            // Cookie 里有非法字节时宁可这次不带，也不要把整个请求打挂。
            tracing::warn!(url = %redact_url(url), "Cookie 含非法字符，已跳过注入");
        }
    }
}

/// 把本地保存的平台 Cookie 注入请求；`inject_cookie` 为 false 时严格匿名。
pub(crate) fn attach_saved_cookie(request: &mut reqwest::Request, url: &str, inject_cookie: bool) {
    let saved = if inject_cookie {
        crate::credential::cookie_for_url(url)
    } else {
        None
    };
    attach_cookie_header(request, url, saved.as_deref(), inject_cookie);
}

/// 发 GET 并解析 JSON；错误统一收敛成 PlatformError，方便上层映射错误码。
pub async fn get_json<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<T, PlatformError> {
    get_json_with_date(platform, purpose, url, referer, extra_headers)
        .await
        .map(|fetched| fetched.data)
}

pub async fn get_json_with_date<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<Fetched<T>, PlatformError> {
    get_json_fetched(platform, purpose, url, referer, extra_headers, true, true).await
}

/// 匿名 JSON GET：不注入登录 Cookie，供弹幕 REST 接口使用。
pub async fn get_json_anon<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<T, PlatformError> {
    get_json_fetched(platform, purpose, url, referer, extra_headers, false, true)
        .await
        .map(|fetched| fetched.data)
}

async fn get_json_fetched<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
    inject_cookie: bool,
    replay: bool,
) -> Result<Fetched<T>, PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie,
            throttle_precondition: true,
            replay,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let date = parse_date(response.headers());
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(Fetched { data, date })
}

/// 需要读响应的 Set-Cookie 时用这个（B 站扫码登录成功后，登录态只在响应头里）。
pub struct FetchedWithHeaders<T> {
    pub data: T,
    pub set_cookies: Vec<String>,
}

/// 匿名 JSON GET 并带回 Set-Cookie；B 站扫码轮询用它避免向 passport 注入旧账号 Cookie。
///
/// 一次性扫码轮询禁止透明重放；只有明确未发出时底层才允许换线。
pub async fn get_json_with_headers_anon<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<FetchedWithHeaders<T>, PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: false,
            throttle_precondition: true,
            replay: false,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let set_cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| value.to_string())
        .collect();
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(FetchedWithHeaders { data, set_cookies })
}

/// 取文本（HTML 页面）；虎牙与斗鱼的取流参数都从页面上抠。
pub async fn get_text(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(String, Option<i64>), PlatformError> {
    get_text_fetched(platform, purpose, url, referer, extra_headers, false, true).await
}

/// 取文本并把 HTTP 412 保留为 `Network`（文案含 `HTTP 412`），供 B 站续期 correspond 页
/// 识别公钥失效；其他接口继续走 `Throttled` 冷却语义。
pub async fn get_text_preserving_precondition(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(String, Option<i64>), PlatformError> {
    get_text_fetched(platform, purpose, url, referer, extra_headers, true, true).await
}

async fn get_text_fetched(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
    preserve_precondition: bool,
    replay: bool,
) -> Result<(String, Option<i64>), PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: true,
            throttle_precondition: !preserve_precondition,
            replay,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let date = parse_date(response.headers());
    let body = read_text_capped(response, url).await?;
    Ok((body, date))
}

/// 以表单 POST 并解析 JSON。
///
/// 公共助手不硬编码任何平台的 Origin；需要携带 Origin 的调用方显式传入
/// `origin`（例如斗鱼 getH5PlayV1 传 `https://www.douyu.com`）。
pub async fn post_form_json<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    form: &[(&str, String)],
    extra_headers: &[(&str, &str)],
) -> Result<Fetched<T>, PlatformError> {
    let mut request = client().post(url).header("Referer", referer);
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    let mut request = request.form(form);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: true,
            throttle_precondition: true,
            replay: true,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let date = parse_date(response.headers());
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(Fetched { data, date })
}

/// 以 JSON body POST 并解析 JSON（B 站批量直播状态走这条路）。
pub async fn post_json<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    origin: &str,
    body: &impl serde::Serialize,
    extra_headers: &[(&str, &str)],
) -> Result<Fetched<T>, PlatformError> {
    let mut request = client()
        .post(url)
        .header("Referer", referer)
        .header("Origin", origin)
        .json(body);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: true,
            throttle_precondition: true,
            replay: true,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let date = parse_date(response.headers());
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(Fetched { data, date })
}

/// 以二进制 body POST 并读回原始字节（虎牙关注列表走 WUP 二进制协议）。
///
/// WUP 把登录态放在请求体的 UserId.sCookie 里，HTTP 头不再注入本地 Cookie，
/// 避免同一份 Cookie 走两条路径、也避免被 CDN 侧按浏览器 Cookie 处理。
pub async fn post_octets(
    platform: &str,
    purpose: Purpose,
    url: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
) -> Result<Vec<u8>, PlatformError> {
    let mut request = client().post(url).body(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: false,
            throttle_precondition: true,
            replay: true,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    read_body_capped(response, url).await
}

/// 表单 POST，显式指定 Origin/Cookie，并读回 Set-Cookie（B 站 Cookie 续期走这条路）。
///
/// 与 post_form_json 的区别：不需要先单独传 Origin/Cookie 参数，返回值带 Set-Cookie；
/// 续期必须用调用方刚刚轮换出来的 Cookie，不能被内存里的旧值覆盖。
/// 票据确认等一次性操作禁止透明重放。
pub async fn post_form_json_with_headers<T: DeserializeOwned>(
    platform: &str,
    purpose: Purpose,
    url: &str,
    referer: &str,
    origin: &str,
    cookie: &str,
    form: &[(&str, String)],
) -> Result<FetchedWithHeaders<T>, PlatformError> {
    let request = client()
        .post(url)
        .header("Referer", referer)
        .header("Origin", origin)
        .header("Cookie", cookie)
        .form(form);

    let response = send_inner(
        platform,
        purpose,
        request,
        url,
        SendOptions {
            inject_cookie: true,
            throttle_precondition: true,
            replay: false,
            redirects: DEFAULT_REDIRECTS,
        },
    )
    .await?;
    let set_cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| value.to_string())
        .collect();
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(FetchedWithHeaders { data, set_cookies })
}

#[cfg(test)]
mod tests {
    use super::{
        client, read_body_capped_limit, read_text_capped, redact_url, request_error,
        validate_redirect_target, DEFAULT_REDIRECTS,
    };

    #[test]
    fn urls_in_logs_keep_keys_but_drop_secrets() {
        let url = "https://cdn.example.com/live/a.flv?token=SECRET&sign=ABC&deadline=123";
        let redacted = redact_url(url);
        assert!(redacted.contains("token=***"));
        assert!(redacted.contains("sign=***"));
        assert!(!redacted.contains("SECRET"));
        assert!(!redacted.contains("ABC"));
        assert_eq!(
            redact_url("https://api.live.bilibili.com/room/v1/Room/get_info?room_id=6"),
            "https://api.live.bilibili.com/room/v1/Room/get_info?room_id=***"
        );
    }

    #[test]
    fn urls_with_credentials_and_fragments_are_fully_redacted() {
        let callback =
            redact_url("https://passport.douyu.com/callback?ticket=test-value#test-fragment");
        assert!(!callback.contains("test-value") && !callback.contains("test-fragment"));
        let url =
            "https://alice:s3cr3t@example.com:8443/live/a.flv?token=one&token=two&room=6#frag";
        let redacted = redact_url(url);
        assert!(redacted.contains("example.com:8443/live/a.flv"));
        assert!(redacted.contains("token=***"));
        assert!(redacted.contains("room=***"));
        for secret in ["alice", "s3cr3t", "one", "two", "frag"] {
            assert!(!redacted.contains(secret), "泄露了 {secret}: {redacted}");
        }
    }

    #[test]
    fn path_tokens_and_long_hashes_are_redacted() {
        let hash = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let url = format!("https://cdn.example.com/live/{hash}/token=SECRET/index.m3u8?sign=ABC");
        let redacted = redact_url(&url);
        assert!(
            !redacted.contains(hash),
            "path 里的长哈希泄露了：{redacted}"
        );
        assert!(
            !redacted.contains("SECRET"),
            "path 里的 token 泄露了：{redacted}"
        );
        assert!(!redacted.contains("ABC"));
        assert!(redacted.contains("token=***"));
        assert!(redacted.contains("/live/***/"));
        assert!(redacted.contains("index.m3u8"));
    }

    #[test]
    fn multiple_path_parameters_are_all_redacted() {
        let url = "https://cdn.example.com/live/token=SECRET&sig=ABC/index.m3u8";
        let redacted = redact_url(url);
        assert!(!redacted.contains("SECRET"), "token 泄露了：{redacted}");
        assert!(!redacted.contains("ABC"), "sig 泄露了：{redacted}");
        assert!(redacted.contains("token=***&sig=***"));
    }

    #[test]
    fn path_uuids_and_prefixed_tokens_are_redacted() {
        let url = "https://cdn.example.com/v/550e8400-e29b-41d4-a716-446655440000/tok_abcdefghijklmnop/index.m3u8";
        let redacted = redact_url(url);
        assert!(!redacted.contains("550e8400"));
        assert!(!redacted.contains("tok_abcdefghijklmnop"));
        assert!(redacted.contains("index.m3u8"));
    }

    #[test]
    fn unparsable_urls_redact_path_after_an_at_sign() {
        let url = "not a url://example.com/live/a@b/token=SECRET/index.m3u8";
        let redacted = redact_url(url);
        assert!(
            !redacted.contains("SECRET"),
            "path 里的 token 泄露了：{redacted}"
        );
        assert!(redacted.contains("token=***"));
        assert!(redacted.contains("index.m3u8"));
    }

    #[tokio::test]
    async fn request_errors_drop_the_url_so_qrcode_key_never_reaches_logs() {
        let url = "http://127.0.0.1:1/qrcode/poll?qrcode_key=SECRET&token=SECRET2";
        let err = reqwest::Client::new()
            .get(url)
            .send()
            .await
            .expect_err("连接 127.0.0.1:1 应当失败");
        let text = request_error(url, err);
        assert!(!text.contains("SECRET"), "凭据泄露了：{text}");
        assert!(text.contains("qrcode_key=***"));
        assert!(text.contains("token=***"));
    }

    #[test]
    fn unparsable_urls_do_not_keep_userinfo_or_query_values() {
        let hash = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let url = format!(
            "not a url://alice:s3cr3t@example.com/live/{hash}/index.m3u8?token=secret#frag"
        );
        let redacted = redact_url(&url);
        assert!(redacted.contains("example.com/live/***/index.m3u8"));
        assert!(
            !redacted.contains(hash),
            "path 里的长哈希泄露了：{redacted}"
        );
        for secret in ["alice", "s3cr3t", "secret", "frag"] {
            assert!(!redacted.contains(secret), "泄露了 {secret}: {redacted}");
        }
    }
    #[tokio::test]
    async fn read_body_capped_limit_rejects_oversized_content_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let url = format!("http://127.0.0.1:{}/too-large-length", addr.port());
        let response = client().get(&url).send().await.unwrap();
        let err = read_body_capped_limit(response, &url, 16)
            .await
            .expect_err("Content-Length 超过上限必须提前中止");
        assert!(err.to_string().contains("超过上限"), "{err}");
        let _ = server.await;
    }

    #[tokio::test]
    async fn read_body_capped_limit_aborts_oversized_chunked_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            if socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .is_err()
            {
                return;
            }
            let chunk = "0123456789abcdef";
            for _ in 0..1000 {
                let frame = format!("10\r\n{chunk}\r\n");
                if socket.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });
        let url = format!("http://127.0.0.1:{}/too-large-chunks", addr.port());
        let response = client().get(&url).send().await.unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_body_capped_limit(response, &url, 16),
        )
        .await
        .expect("无 Content-Length 的超限流式分块也必须边读边中止")
        .expect_err("超限流式分块应返回错误");
        assert!(err.to_string().contains("超过上限"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn read_body_capped_limit_reports_body_stage_on_midstream_disconnect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial",
                )
                .await;
            let _ = socket.shutdown().await;
        });
        let url = format!("http://127.0.0.1:{}/cut", addr.port());
        let response = client().get(&url).send().await.unwrap();
        let err = read_body_capped_limit(response, &url, 1024)
            .await
            .expect_err("响应体中途断开必须失败");
        assert!(
            matches!(err, super::PlatformError::Network(_)),
            "读体断流应是网络错误：{err}"
        );
        assert!(
            err.to_string().contains("读取响应体失败"),
            "应保留读体阶段：{err}"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn read_text_capped_keeps_utf8_lossy_behavior() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\xff",
                )
                .await;
        });
        let url = format!("http://127.0.0.1:{}/text", addr.port());
        let response = client().get(&url).send().await.unwrap();
        let text = read_text_capped(response, &url).await.unwrap();
        assert!(text.starts_with("ok"));
        let _ = server.await;
    }

    #[tokio::test]
    async fn post_form_json_only_sends_explicit_origin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn capture_request(origin: Option<&str>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let content_length = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + content_length {
                            break;
                        }
                    }
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
                String::from_utf8_lossy(&buf).into_owned()
            });
            let url = format!("http://127.0.0.1:{}/form", addr.port());
            let form = vec![("a", "b".to_string())];
            let _: super::Fetched<serde_json::Value> = super::post_form_json(
                "douyu",
                crate::proxy::Purpose::Follow,
                &url,
                "https://example.com/",
                origin,
                &form,
                &[],
            )
            .await
            .expect("本地表单 POST 应成功");
            server.await.unwrap()
        }

        let plain = capture_request(None).await.to_ascii_lowercase();
        assert!(
            !plain.contains("\r\norigin:") && !plain.starts_with("origin:"),
            "普通 post_form_json 不应自带斗鱼 Origin：{plain}"
        );
        let with_origin = capture_request(Some("https://www.douyu.com"))
            .await
            .to_ascii_lowercase();
        assert!(
            with_origin.contains("\r\norigin: https://www.douyu.com"),
            "显式传入的 Origin 必须保留：{with_origin}"
        );
    }

    #[test]
    fn default_redirect_budget_matches_legacy_client() {
        assert_eq!(DEFAULT_REDIRECTS, 10);
    }

    #[test]
    fn redirect_validation_blocks_credentials_downgrade_foreign_hosts_and_ports() {
        let url = |raw: &str| reqwest::Url::parse(raw).unwrap();
        let prev = url("https://live.bilibili.com/1");
        assert!(
            validate_redirect_target("bilibili", &prev, &url("https://live.bilibili.com/2"))
                .is_ok()
        );
        assert!(
            validate_redirect_target("bilibili", &prev, &url("https://www.bilibili.com/2")).is_ok()
        );
        assert!(
            validate_redirect_target("bilibili", &prev, &url("http://live.bilibili.com/2"))
                .is_err()
        );
        assert!(validate_redirect_target(
            "bilibili",
            &prev,
            &url("https://user:pass@live.bilibili.com/2")
        )
        .is_err());
        assert!(
            validate_redirect_target("bilibili", &prev, &url("https://evil.example/2")).is_err()
        );
        assert!(validate_redirect_target(
            "bilibili",
            &prev,
            &url("https://live.bilibili.com:8443/2")
        )
        .is_err());
        assert!(
            validate_redirect_target("bilibili", &prev, &url("ftp://live.bilibili.com/2")).is_err()
        );

        let short = url("https://b23.tv/abc");
        assert!(
            validate_redirect_target("bilibili", &short, &url("https://live.bilibili.com/6"))
                .is_ok()
        );
        let dy = url("https://v.douyin.com/abc/");
        assert!(
            validate_redirect_target("douyin", &dy, &url("https://webcast.amemv.com/share/x"))
                .is_ok()
        );
        assert!(
            validate_redirect_target("douyin", &dy, &url("https://live.douyin.com/123")).is_ok()
        );
        // 本地回环同主机同端口（测试服务）允许；跨端口拒绝。
        let local = url("http://127.0.0.1:18080/a");
        assert!(
            validate_redirect_target("bilibili", &local, &url("http://127.0.0.1:18080/b")).is_ok()
        );
        assert!(
            validate_redirect_target("bilibili", &local, &url("http://127.0.0.1:18081/b")).is_err()
        );
    }

    const MATRIX_CHILD_ENV: &str = "OMNIREC_HTTP_MATRIX_CHILD";
    const MATRIX_TEST_NAME: &str = "platform::http::tests::proxy_http_acceptance_matrix";

    #[tokio::test]
    #[ignore = "Measures actual idle keep-alive expiry on loopback, up to 55 seconds"]
    async fn soop_idle_connections_close_for_direct_and_proxy_routes() {
        use crate::proxy::{Purpose, Route};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn check(direct: bool) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let route = Route::new(
                "soop",
                Purpose::Stream,
                (!direct).then(|| endpoint.clone()),
                direct,
                1,
                None,
            );
            let client = super::build_route_client(&route).unwrap();
            let peer = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                for _ in 0..2 {
                    let head = read_mock_head(&mut socket).await.unwrap();
                    assert_eq!(head.starts_with("GET /"), direct);
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok").await.unwrap();
                }
                assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
            });
            for _ in 0..2 {
                let response = client.get(&endpoint).send().await.unwrap();
                assert_eq!(response.text().await.unwrap(), "ok");
            }
            // Keep the client alive, as the application route pool does after the last request.
            tokio::time::timeout(Duration::from_secs(55), peer)
                .await
                .expect("idle connection retained")
                .unwrap();
            drop(client);
        }
        tokio::join!(check(true), check(false));
    }

    async fn read_mock_head(socket: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while buf.len() < 16 * 1024 {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..read]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                return Some(String::from_utf8_lossy(&buf).into_owned());
            }
        }
        None
    }

    async fn write_mock_reply(socket: &mut tokio::net::TcpStream, status: u16, body: &str) {
        use tokio::io::AsyncWriteExt;
        let reason = if status == 200 {
            "OK"
        } else {
            "Proxy Authentication Required"
        };
        let reply = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    async fn spawn_http_mock(
        proxy: bool,
        mode_407: std::sync::Arc<std::sync::atomic::AtomicBool>,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::net::SocketAddr {
        use std::sync::atomic::Ordering;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mode_407 = std::sync::Arc::clone(&mode_407);
                let hits = std::sync::Arc::clone(&hits);
                tokio::spawn(async move {
                    let Some(head) = read_mock_head(&mut socket).await else {
                        return;
                    };
                    let target = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("");
                    let matrix = target.contains("/matrix/");
                    if matrix {
                        hits.fetch_add(1, Ordering::SeqCst);
                    }
                    if proxy && matrix && mode_407.load(Ordering::SeqCst) {
                        write_mock_reply(&mut socket, 407, "proxy auth required").await;
                    } else {
                        let kind = if proxy { "proxy" } else { "direct" };
                        write_mock_reply(&mut socket, 200, &format!("{kind}:{target}")).await;
                    }
                });
            }
        });
        addr
    }

    async fn run_proxy_matrix_child() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        let mode_407 = Arc::new(AtomicBool::new(false));
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let origin_hits = Arc::new(AtomicUsize::new(0));
        let proxy = spawn_http_mock(true, Arc::clone(&mode_407), Arc::clone(&proxy_hits)).await;
        let origin = spawn_http_mock(
            false,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&origin_hits),
        )
        .await;
        let proxy_url = format!("http://{proxy}");
        let origin_base = format!("http://{origin}");
        let platforms = ["bilibili", "douyu", "huya", "douyin"];
        let manager = crate::proxy::manager();
        let config = |platforms: Vec<String>, url: String| crate::proxy::config::ProxyConfig {
            enabled: true,
            url,
            platforms,
            error: None,
        };

        // 4 平台 × 16 种勾选组合 × 7 种 HTTP 用途；选中走代理、未选走直连。
        let mut responses = 0usize;
        for mask in 0u8..16 {
            let selected: Vec<String> = platforms
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, platform)| platform.to_string())
                .collect();
            manager.apply(config(selected, proxy_url.clone()));
            for (index, platform) in platforms.iter().enumerate() {
                for purpose in crate::proxy::Purpose::ALL {
                    let path = format!("/matrix/{mask}/{platform}/{purpose}");
                    let url = format!("{origin_base}{path}");
                    let response =
                        super::execute(platform, purpose, super::client().get(&url), true, 0)
                            .await
                            .unwrap();
                    let body = super::read_text_capped(response, &url).await.unwrap();
                    let want = if mask & (1 << index) != 0 {
                        "proxy:"
                    } else {
                        "direct:"
                    };
                    assert!(
                        body.starts_with(want) && body.contains(&path),
                        "mask={mask} platform={platform} body={body}"
                    );
                    responses += 1;
                }
            }
        }
        let expected = 16 * platforms.len() * crate::proxy::Purpose::ALL.len();
        assert_eq!(responses, expected);
        assert_eq!(proxy_hits.load(Ordering::SeqCst), expected / 2);
        assert_eq!(origin_hits.load(Ordering::SeqCst), expected / 2);

        // 明文 HTTP 代理返回 407：仅选中平台暂停，未选平台仍直连。
        mode_407.store(true, Ordering::SeqCst);
        manager.apply(config(
            vec!["bilibili".into(), "douyu".into()],
            proxy_url.clone(),
        ));
        let proxy_before = proxy_hits.load(Ordering::SeqCst);
        let origin_before = origin_hits.load(Ordering::SeqCst);
        let url = format!("{origin_base}/matrix/407/bilibili");
        let err = super::execute(
            "bilibili",
            crate::proxy::Purpose::Room,
            super::client().get(&url),
            true,
            0,
        )
        .await
        .expect_err("明文代理 407 应归类为代理配置错误");
        assert!(err.is_proxy_blocked(), "{err}");
        assert_eq!(err.code(), "proxy_config");
        let url = format!("{origin_base}/matrix/407/douyu");
        let paused = super::execute(
            "douyu",
            crate::proxy::Purpose::Room,
            super::client().get(&url),
            true,
            0,
        )
        .await
        .expect_err("配置错误应暂停其他选中平台");
        assert_eq!(paused.code(), "proxy_config");
        let url = format!("{origin_base}/matrix/407/huya");
        let body = super::read_text_capped(
            super::execute(
                "huya",
                crate::proxy::Purpose::Room,
                super::client().get(&url),
                true,
                0,
            )
            .await
            .unwrap(),
            &url,
        )
        .await
        .unwrap();
        assert!(body.starts_with("direct:"), "{body}");
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            proxy_before + 1,
            "暂停后不得再请求代理"
        );
        assert_eq!(
            origin_hits.load(Ordering::SeqCst),
            origin_before + 1,
            "只有未选平台走直连"
        );

        // 代理端口拒绝：选中平台自动安全直连。
        mode_407.store(false, Ordering::SeqCst);
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        manager.apply(config(
            vec!["bilibili".into()],
            format!("http://127.0.0.1:{dead_port}"),
        ));
        let url = format!("{origin_base}/matrix/refused/bilibili");
        let response = super::execute(
            "bilibili",
            crate::proxy::Purpose::Room,
            super::client().get(&url),
            true,
            0,
        )
        .await
        .expect("代理端口拒绝后应自动直连");
        let body = super::read_text_capped(response, &url).await.unwrap();
        assert!(body.starts_with("direct:"), "{body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_http_acceptance_matrix() {
        if std::env::var_os(MATRIX_CHILD_ENV).is_some() {
            run_proxy_matrix_child().await;
            return;
        }
        // 仅在子进程内设置干扰环境代理并配置独立进程的全局管理器；父进程环境与共享 manager 不变。
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_proxy = format!("http://127.0.0.1:{}", dead.local_addr().unwrap().port());
        drop(dead);
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([MATRIX_TEST_NAME, "--exact", "--nocapture"])
            .env(MATRIX_CHILD_ENV, "1");
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            command.env(key, &dead_proxy);
        }
        let status = command.status().unwrap();
        assert!(status.success(), "隔离代理回归子进程失败：{status}");
    }
}
