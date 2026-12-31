//! 平台远端图片的回环资源通道：准入、签发、逐跳校验、限量缓存与同资源合并回源。
//!
//! 安全边界：只接受登记平台的 HTTPS 图片域名（按域名边界与 443 端口逐跳复核）；
//! 回环入口只认签发过的资源 ID，不接受 URL 参数；直连仅使用已校验的公网地址，
//! 或经本机 TUN 确认并绑定的 Fake-IP。响应及日志不含上游地址或令牌。

mod fake_ip;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Bytes;
use base64::Engine as _;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use sha2::{Digest, Sha256};
use url::Url;

use super::preview::{self, AvatarCache, ImageKind};
use crate::platform::PlatformError;
use crate::proxy::{Purpose, Route, Target};

/// 单张远端图解码后的字节上限。
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// 批量签发上限，超出部分按失败返回。
pub const MAX_BATCH_ITEMS: usize = 512;
/// 签发资源的存活时间，过期后回环返回 410 由前端重签。
pub const IMAGE_TTL: Duration = Duration::from_secs(300);
/// 单次回源允许的重定向跳数。
pub const MAX_REDIRECTS: usize = 3;
/// 表情动图禁止跳转。
pub const NO_REDIRECTS: usize = 0;
pub const PLACEHOLDER_MIME: &str = "image/png";

const MAX_URL_LEN: usize = 4096;
const MAX_RESOURCES: usize = 4096;
const CACHE_TTL: Duration = Duration::from_secs(90);
const CACHE_ENTRIES: usize = 96;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CONCURRENT_FETCHES: usize = 8;
const IMAGE_ACCEPT: &str = "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.5";
const PLACEHOLDER_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// 各业务平台登记的远端图片域名（匹配子域，必须落在域名边界上）。
fn allowed_domains(platform: &str) -> Option<&'static [&'static str]> {
    Some(match platform {
        "bilibili" => &["hdslb.com", "biliimg.com", "bilibili.com"],
        "douyu" => &["douyucdn.cn", "douyucdn2.cn", "douyucdn.com", "douyu.com"],
        "soop" => &["sooplive.com"],
        "huya" => &["huya.com", "msstatic.com", "huyaimg.com", "huyacdn.com"],
        "douyin" => &[
            "douyinpic.com",
            "douyincdn.com",
            "douyin.com",
            "byteimg.com",
            "bytedance.com",
            "bytecdn.cn",
            "pstatp.com",
            "douyinstatic.com",
        ],
        _ => return None,
    })
}

fn unsafe_url_chars(raw: &str) -> bool {
    raw.chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
}

fn host_allowed(host: &str, domains: &[&str]) -> bool {
    domains.iter().any(|d| {
        host == *d
            || host
                .strip_suffix(d)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn validate_host(url: &Url, platform: &str) -> Option<()> {
    let domains = allowed_domains(platform)?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.port().is_some_and(|port| port != 443) {
        return None;
    }
    if matches!(
        url.host(),
        Some(url::Host::Ipv4(_)) | Some(url::Host::Ipv6(_))
    ) {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() || host.ends_with('.') {
        return None;
    }
    // 显式拒绝本机/内网/特殊用途名称，即使将来登记表误配也不会放行。
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
        || host.ends_with(".onion")
    {
        return None;
    }
    host_allowed(&host, domains).then_some(())
}

fn is_https_image_url(platform: &str, url: &Url) -> bool {
    url.scheme() == "https" && validate_host(url, platform).is_some()
}

/// 准入校验并规范化候选图片地址：协议相对地址补 HTTPS，旧数据里的 http 升级为 HTTPS，
/// 去掉片段；拒绝非登记域名、非默认端口、凭据、IP 字面量与内网名称。
pub fn normalize_image_url(platform: &str, raw: &str) -> Option<Url> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_URL_LEN || unsafe_url_chars(raw) {
        return None;
    }
    let candidate = match raw.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => raw.to_string(),
    };
    let mut url = Url::parse(&candidate).ok()?;
    match url.scheme() {
        "https" => {}
        "http" => {
            url.set_scheme("https").ok()?;
        }
        _ => return None,
    }
    validate_host(&url, platform)?;
    url.set_fragment(None);
    Some(url)
}

/// 重定向等后续跳转只接受基于当前 HTTPS 地址解析出的 HTTPS 地址，禁止降级与跨出登记域名。
pub fn validate_hop_url(platform: &str, base: &Url, location: &str) -> Option<Url> {
    let location = location.trim();
    if location.is_empty() || location.len() > MAX_URL_LEN || unsafe_url_chars(location) {
        return None;
    }
    let mut next = base.join(location).ok()?;
    if !is_https_image_url(platform, &next) {
        return None;
    }
    next.set_fragment(None);
    Some(next)
}

/// 公网可路由地址判断：拒绝回环、私网、链路本地、CGNAT、组播、文档/基准/保留段及其 IPv6 映射。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let special = o[0] == 0
                || o[0] == 10
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 127
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && matches!(o[2], 0 | 2))
                || (o[0] == 192 && o[1] == 88 && o[2] == 99)
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 198 && matches!(o[1], 18 | 19))
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                || o[0] >= 224;
            !special
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v6.segments();
            // 只放行全球单播 2000::/3，并剔除文档、Teredo、6to4、基准与保留段。
            if s[0] & 0xe000 != 0x2000 {
                return false;
            }
            if s[0] == 0x2001
                && (s[1] == 0x0db8
                    || s[1] == 0x0000
                    || (s[1] & 0xfff0) == 0x0010
                    || (s[1] & 0xfff0) == 0x0020
                    || (s[1] == 0x0002 && s[2] == 0x0000))
            {
                return false;
            }
            if s[0] == 0x2002 || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) {
                return false;
            }
            true
        }
    }
}

/// 按魔数识别允许的四种图片类型。
pub fn sniff_image_type(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if body.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if body.len() >= 12 && &body[..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// 严格图像检查：声明类型必须在白名单内且与内容魔数一致，空体、HTML/脚本一律拒绝。
pub fn check_image_payload(content_type: Option<&str>, body: &[u8]) -> Option<&'static str> {
    if body.is_empty() {
        return None;
    }
    let declared = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    let family = match declared.as_str() {
        "image/jpeg" | "image/jpg" | "image/pjpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        _ => return None,
    };
    let sniffed = sniff_image_type(body)?;
    (sniffed == family).then_some(sniffed)
}

pub fn placeholder_png() -> Bytes {
    static PLACEHOLDER: LazyLock<Bytes> = LazyLock::new(|| {
        Bytes::from(
            base64::engine::general_purpose::STANDARD
                .decode(PLACEHOLDER_PNG_B64)
                .expect("内置占位图编码有效"),
        )
    });
    PLACEHOLDER.clone()
}

#[derive(Debug, Clone)]
pub struct FetchedHop {
    pub status: u16,
    pub location: Option<String>,
    pub content_type: Option<String>,
    pub body: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    Blocked,
    TooLarge,
    Timeout,
    Network,
    BadResponse,
}

/// 缓存作用域：包含实际出口与路由版本，换线或版本变化后旧缓存自然失效。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitScope {
    pub revision: u64,
    pub key: String,
}

#[async_trait]
pub trait ImageTransport: Send + Sync {
    fn revision(&self, platform: &str) -> u64;
    fn scope(&self, platform: &str, url: &Url) -> Option<ExitScope>;
    async fn fetch_hop(
        &self,
        platform: &str,
        url: &Url,
        max_bytes: usize,
    ) -> Result<FetchedHop, FetchError>;
}

/// 按跳读取响应：3xx 不读体，2xx 边读边限容（gzip 已由客户端解码），其余状态仅返回码。
async fn read_hop_response(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<FetchedHop, FetchError> {
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Ok(FetchedHop {
            status,
            location,
            content_type,
            body: Bytes::new(),
        });
    }
    if !(200..=299).contains(&status) {
        return Ok(FetchedHop {
            status,
            location: None,
            content_type: None,
            body: Bytes::new(),
        });
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(FetchError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), response.chunk()).await {
            Err(_) => return Err(FetchError::Timeout),
            Ok(Err(_)) => return Err(FetchError::Network),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => {
                if body.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(FetchError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
        }
    }
    Ok(FetchedHop {
        status,
        location,
        content_type,
        body: Bytes::from(body),
    })
}

/// 只返回本跳已校验的地址，不二次解析。TLS 仍按原主机名校验。
struct PinnedResolver {
    host: String,
    addrs: Vec<SocketAddr>,
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let addrs = if name.as_str().eq_ignore_ascii_case(&self.host) {
            self.addrs.clone()
        } else {
            Vec::new()
        };
        Box::pin(async move {
            if addrs.is_empty() {
                let err = std::io::Error::new(std::io::ErrorKind::NotFound, "host not pinned");
                Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
            } else {
                Ok(Box::new(addrs.into_iter()) as Addrs)
            }
        })
    }
}

enum HopAttempt {
    Done(Result<FetchedHop, FetchError>),
    /// 管理器允许尝试的新路线（独立一次尝试，最多换线一次）。
    Switch(Option<Route>),
}

fn exit_digest(route: &Route) -> String {
    let mut hasher = Sha256::new();
    hasher.update(if route.direct {
        &b"direct"[..]
    } else {
        &b"proxy"[..]
    });
    if let Some(endpoint) = route.endpoint.as_deref() {
        hasher.update(endpoint.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 只有实际走代理但当前直连的路线（真实代理失败后的临时直连）才保留端点身份。
fn is_temporary_direct(route: &Route) -> bool {
    route.direct && route.endpoint.is_some()
}

fn has_tls_marker(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        let text = err.to_string().to_ascii_lowercase();
        if [
            "tls",
            "ssl",
            "certificate",
            "handshake",
            "rustls",
            "webpki",
            "unknownissuer",
            "notvalidforname",
            "fatal alert",
            "decrypterror",
            "bad record mac",
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            return true;
        }
        current = err.source();
    }
    false
}

/// 明确 TCP 网络失败：连接阶段错误且不是 DNS/TLS/证书错误；读体、策略与业务错误不在此列。
fn is_clear_tcp_failure(error: &reqwest::Error) -> bool {
    if error.is_builder()
        || error.is_body()
        || error.is_decode()
        || error.is_redirect()
        || error.is_dns()
    {
        return false;
    }
    error.is_connect() && !has_tls_marker(error)
}

/// 双路受阻证据：真实代理失败后的临时直连发生明确 TCP 网络失败才成立。
fn dual_blocked_evidence(route: &Route, error: &reqwest::Error) -> bool {
    is_temporary_direct(route) && is_clear_tcp_failure(error)
}

const IMAGE_BLOCK_TTL: Duration = Duration::from_secs(120);
const IMAGE_BLOCK_MIN_HOSTS: usize = 2;

#[derive(Default)]
struct RouteEvidence {
    /// 同平台同路由（含出口与路由版本）指纹，换配置/换线后旧证据作废。
    route: String,
    /// 各图片主机最近一次确认双路受阻的时刻。
    blocked: HashMap<String, Instant>,
    /// 同路由近期最近一次真实成功（传输完整或收到业务拒绝）。
    last_success: Option<Instant>,
    notified: bool,
    timer_gen: u64,
}

/// 整项图片服务双路证据统计：只用已有真实请求，不做额外测速。
#[derive(Default)]
struct ServiceTracker {
    inner: Mutex<HashMap<String, RouteEvidence>>,
}

enum NoticeAction {
    Blocked(String),
    Resolved(String),
}

struct TimerSpec {
    platform: String,
    route: String,
    generation: u64,
    delay: Duration,
}

impl ServiceTracker {
    fn ensure_route(
        inner: &mut HashMap<String, RouteEvidence>,
        platform: &str,
        route_key: &str,
        actions: &mut Vec<NoticeAction>,
    ) {
        match inner.get_mut(platform) {
            Some(state) if state.route == route_key => {}
            Some(state) => {
                let was_notified = state.notified;
                let next_gen = state.timer_gen.wrapping_add(1);
                *state = RouteEvidence {
                    route: route_key.to_string(),
                    timer_gen: next_gen,
                    ..RouteEvidence::default()
                };
                if was_notified {
                    actions.push(NoticeAction::Resolved(platform.to_string()));
                }
            }
            None => {
                inner.insert(
                    platform.to_string(),
                    RouteEvidence {
                        route: route_key.to_string(),
                        ..RouteEvidence::default()
                    },
                );
            }
        }
    }

    fn prune(state: &mut RouteEvidence, now: Instant) {
        state
            .blocked
            .retain(|_, at| now.saturating_duration_since(*at) < IMAGE_BLOCK_TTL);
        if state
            .last_success
            .is_some_and(|at| now.saturating_duration_since(at) >= IMAGE_BLOCK_TTL)
        {
            state.last_success = None;
        }
    }

    fn has_recent_success(state: &RouteEvidence, now: Instant) -> bool {
        state
            .last_success
            .is_some_and(|at| now.saturating_duration_since(at) < IMAGE_BLOCK_TTL)
    }

    fn next_timer(platform: &str, state: &mut RouteEvidence, now: Instant) -> Option<TimerSpec> {
        let earliest = state.blocked.values().min().copied()?;
        let expires = earliest + IMAGE_BLOCK_TTL;
        let delay = expires
            .saturating_duration_since(now)
            .max(Duration::from_millis(1));
        state.timer_gen = state.timer_gen.wrapping_add(1);
        Some(TimerSpec {
            platform: platform.to_string(),
            route: state.route.clone(),
            generation: state.timer_gen,
            delay,
        })
    }

    fn observe_route(&self, platform: &str, route_key: &str) -> Vec<NoticeAction> {
        let mut actions = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_route(&mut inner, platform, route_key, &mut actions);
        actions
    }

    fn record_success(
        &self,
        platform: &str,
        route_key: &str,
        _host: &str,
        now: Instant,
    ) -> (Vec<NoticeAction>, Option<TimerSpec>) {
        let mut actions = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_route(&mut inner, platform, route_key, &mut actions);
        let state = inner.get_mut(platform).expect("route evidence exists");
        // 任一真实成功都说明整项图片服务不是双路不可用：清空受阻证据并解除已登记成员。
        state.blocked.clear();
        state.last_success = Some(now);
        if state.notified {
            state.notified = false;
            actions.push(NoticeAction::Resolved(platform.to_string()));
        }
        (actions, None)
    }

    fn record_dual_blocked(
        &self,
        platform: &str,
        route_key: &str,
        host: &str,
        now: Instant,
    ) -> (Vec<NoticeAction>, Option<TimerSpec>) {
        let mut actions = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_route(&mut inner, platform, route_key, &mut actions);
        let state = inner.get_mut(platform).expect("route evidence exists");
        Self::prune(state, now);
        state.blocked.insert(host.to_string(), now);
        if Self::has_recent_success(state, now) {
            return (actions, None);
        }
        if state.blocked.len() >= IMAGE_BLOCK_MIN_HOSTS && !state.notified {
            state.notified = true;
            actions.push(NoticeAction::Blocked(platform.to_string()));
        }
        let timer = if state.notified {
            Self::next_timer(platform, state, now)
        } else {
            None
        };
        (actions, timer)
    }

    fn expire(
        &self,
        platform: &str,
        route_key: &str,
        generation: u64,
        now: Instant,
    ) -> (Vec<NoticeAction>, Option<TimerSpec>) {
        let mut actions = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = inner.get_mut(platform) else {
            return (actions, None);
        };
        if state.route != route_key || state.timer_gen != generation {
            return (actions, None);
        }
        Self::prune(state, now);
        if state.notified
            && (Self::has_recent_success(state, now) || state.blocked.len() < IMAGE_BLOCK_MIN_HOSTS)
        {
            state.notified = false;
            state.blocked.clear();
            actions.push(NoticeAction::Resolved(platform.to_string()));
            return (actions, None);
        }
        let timer = if state.notified {
            Self::next_timer(platform, state, now)
        } else {
            None
        };
        (actions, timer)
    }
}

fn image_tracker() -> &'static ServiceTracker {
    static TRACKER: LazyLock<ServiceTracker> = LazyLock::new(ServiceTracker::default);
    &TRACKER
}

fn route_identity(route: &Route) -> String {
    let current = crate::proxy::manager().revision(&route.platform, Purpose::Image);
    format!(
        "{}:{}:{}:{}",
        if route.direct { "d" } else { "p" },
        exit_digest(route),
        route.revision,
        current
    )
}

fn dispatch_tracker(actions: Vec<NoticeAction>, timer: Option<TimerSpec>) {
    for action in actions {
        match action {
            NoticeAction::Blocked(platform) => {
                crate::proxy::notice::image_service_blocked(&platform)
            }
            NoticeAction::Resolved(platform) => {
                crate::proxy::notice::image_service_resolved(&platform)
            }
        }
    }
    if let Some(spec) = timer {
        // 定时恢复只清理本地双路证据并解除成员，不发起任何探测或逐图测速。
        tokio::spawn(async move {
            tokio::time::sleep(spec.delay).await;
            let (actions, next) = image_tracker().expire(
                &spec.platform,
                &spec.route,
                spec.generation,
                Instant::now(),
            );
            dispatch_tracker(actions, next);
        });
    }
}

fn observe_image_route(platform: &str, route: &Route) {
    let actions = image_tracker().observe_route(platform, &route_identity(route));
    dispatch_tracker(actions, None);
}

fn record_image_success(platform: &str, route: &Route, host: &str) {
    let (actions, timer) =
        image_tracker().record_success(platform, &route_identity(route), host, Instant::now());
    dispatch_tracker(actions, timer);
}

fn record_image_dual_blocked(platform: &str, route: &Route, host: &str) {
    let (actions, timer) =
        image_tracker().record_dual_blocked(platform, &route_identity(route), host, Instant::now());
    dispatch_tracker(actions, timer);
}

/// 上报前复核当前路由与目标限制；迟到的旧路由或被拒目标的成功不反写健康与证据。
fn report_route_success(route: &Route, target: &Target) -> bool {
    let manager = crate::proxy::manager();
    if manager.current(route) && manager.check_target(route, target).is_ok() {
        manager.success(route, target);
        true
    } else {
        false
    }
}

async fn attempt_via_pinned_direct(
    platform: &str,
    route: &Route,
    target: &Target,
    url: &Url,
    max_bytes: usize,
) -> HopAttempt {
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return HopAttempt::Done(Err(FetchError::Blocked));
    };
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((host.as_str(), 443u16)).await {
        Ok(iter) => iter.collect(),
        Err(_) => return HopAttempt::Done(Err(FetchError::Network)),
    };
    if addrs.is_empty() {
        return HopAttempt::Done(Err(FetchError::Network));
    }
    let mut builder = reqwest::Client::builder()
        .user_agent(crate::platform::http::USER_AGENT)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .gzip(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if !addrs.iter().all(|addr| is_public_ip(addr.ip())) {
        let Some(destination) = fake_ip::destination(&addrs) else {
            return HopAttempt::Done(Err(FetchError::Blocked));
        };
        let Some(tunnel) = fake_ip::tunnel(destination) else {
            if crate::proxy::manager().current(route) {
                crate::proxy::notice::image_tunnel_missing();
            }
            return HopAttempt::Done(Err(FetchError::Blocked));
        };
        builder = tunnel.bind(builder);
    }
    let resolver = Arc::new(PinnedResolver { host, addrs });
    let client = builder.dns_resolver(resolver).build();
    let Ok(client) = client else {
        return HopAttempt::Done(Err(FetchError::Network));
    };
    let request = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, IMAGE_ACCEPT);
    let response = match tokio::time::timeout(Duration::from_secs(10), request.send()).await {
        Err(_) => return HopAttempt::Done(Err(FetchError::Timeout)),
        Ok(Err(err)) => {
            let error = if err.is_timeout() {
                FetchError::Timeout
            } else {
                FetchError::Network
            };
            // 单张图片的解析/连接/证书错误只换算成占位失败，不上报代理失败或通知；
            // 仅真实代理失败后的临时直连出现明确 TCP 网络失败，才累计该域名的双路受阻证据。
            if dual_blocked_evidence(route, &err) && crate::proxy::manager().current(route) {
                record_image_dual_blocked(platform, route, &target.host);
            }
            return HopAttempt::Done(Err(error));
        }
        Ok(Ok(response)) => response,
    };
    let hop = read_hop_response(response, max_bytes).await;
    match hop {
        Ok(hop) => {
            // 传输完整或收到业务拒绝（非 2xx）后才上报成功；读体失败不算成功。
            if report_route_success(route, target) {
                record_image_success(platform, route, &target.host);
            }
            HopAttempt::Done(Ok(hop))
        }
        Err(err) => HopAttempt::Done(Err(err)),
    }
}

async fn attempt_via_proxy(
    platform: &str,
    route: &Route,
    target: &Target,
    url: &Url,
    max_bytes: usize,
) -> HopAttempt {
    let request = crate::platform::http::client()
        .get(url.clone())
        .header(reqwest::header::ACCEPT, IMAGE_ACCEPT);
    // 固定传入路线，避免底层自行降级直连时绕过已校验地址固定。
    let (result, next) = crate::platform::http::pinned(route.clone(), async {
        crate::platform::http::execute(platform, Purpose::Image, request, true, 0).await
    })
    .await;
    match result {
        Ok(response) => match read_hop_response(response, max_bytes).await {
            Ok(hop) => {
                // 真实业务代理响应读体完整或收到业务拒绝后，再复核当前路由并上报成功与证据。
                if report_route_success(route, target) {
                    record_image_success(platform, route, &target.host);
                }
                HopAttempt::Done(Ok(hop))
            }
            Err(err) => HopAttempt::Done(Err(err)),
        },
        Err(PlatformError::Proxy(_)) if next.is_some() => HopAttempt::Switch(next),
        Err(PlatformError::Proxy(_)) => HopAttempt::Done(Err(FetchError::Blocked)),
        Err(_) => HopAttempt::Done(Err(FetchError::Network)),
    }
}

async fn fetch_hop_real(
    platform: &str,
    url: &Url,
    max_bytes: usize,
) -> Result<FetchedHop, FetchError> {
    let target = Target::from_url(url).ok_or(FetchError::Blocked)?;
    let manager = crate::proxy::manager();
    let mut route = manager
        .route(platform, Purpose::Image, Some(&target))
        .map_err(|_| FetchError::Blocked)?;
    let mut switched = false;
    loop {
        manager
            .check_target(&route, &target)
            .map_err(|_| FetchError::Blocked)?;
        if !manager.current(&route) {
            if switched {
                return Err(FetchError::Blocked);
            }
            route = manager
                .route(platform, Purpose::Image, Some(&target))
                .map_err(|_| FetchError::Blocked)?;
            if !manager.current(&route) {
                return Err(FetchError::Blocked);
            }
        }
        // 换配置/换线后的首次真实请求即清理旧路由证据，并在需要时解除旧成员。
        observe_image_route(platform, &route);
        let lease = manager.active(&route);
        let outcome = if route.direct {
            attempt_via_pinned_direct(platform, &route, &target, url, max_bytes).await
        } else {
            attempt_via_proxy(platform, &route, &target, url, max_bytes).await
        };
        drop(lease);
        match outcome {
            HopAttempt::Done(result) => return result,
            HopAttempt::Switch(next) => {
                if switched {
                    return Err(FetchError::Blocked);
                }
                let Some(next) = next.filter(|next| manager.current(next)) else {
                    return Err(FetchError::Blocked);
                };
                route = next;
                switched = true;
            }
        }
    }
}

/// 生产传输：经统一选路管理器选择出口，逐跳独立解析并检查目标。
pub struct ProxyTransport;

#[async_trait]
impl ImageTransport for ProxyTransport {
    fn revision(&self, platform: &str) -> u64 {
        crate::proxy::manager().revision(platform, Purpose::Image)
    }

    fn scope(&self, platform: &str, url: &Url) -> Option<ExitScope> {
        let target = Target::from_url(url)?;
        let manager = crate::proxy::manager();
        let route = manager
            .route(platform, Purpose::Image, Some(&target))
            .ok()?;
        let revision = manager.revision(platform, Purpose::Image);
        let kind = if route.direct { "d" } else { "p" };
        Some(ExitScope {
            revision,
            key: format!(
                "{kind}:{}:{}:{revision}",
                exit_digest(&route),
                route.revision
            ),
        })
    }

    async fn fetch_hop(
        &self,
        platform: &str,
        url: &Url,
        max_bytes: usize,
    ) -> Result<FetchedHop, FetchError> {
        fetch_hop_real(platform, url, max_bytes).await
    }
}

async fn fetch_follow(
    transport: &dyn ImageTransport,
    platform: &str,
    mut url: Url,
    revision: u64,
    max_bytes: usize,
    max_hops: usize,
    kind: ImageKind,
) -> Result<(&'static str, Bytes), FetchError> {
    let mut hops = 0usize;
    loop {
        if transport.revision(platform) != revision || !is_https_image_url(platform, &url) {
            return Err(FetchError::Blocked);
        }
        let hop = transport.fetch_hop(platform, &url, max_bytes).await?;
        match hop.status {
            301 | 302 | 303 | 307 | 308 => {
                if hops >= max_hops {
                    return Err(FetchError::BadResponse);
                }
                let location = hop.location.as_deref().ok_or(FetchError::BadResponse)?;
                url = validate_hop_url(platform, &url, location).ok_or(FetchError::Blocked)?;
                hops += 1;
            }
            200..=299 => {
                let mime = check_image_payload(hop.content_type.as_deref(), &hop.body)
                    .or_else(|| {
                        // SOOP 的 .jpg 头像可能实际是 GIF 或 PNG。只允许头像重编码路径
                        // 接收这种错标，原图和表情仍须严格匹配声明。
                        if platform != "soop"
                            || kind != ImageKind::Avatar
                            || !hop
                                .content_type
                                .as_deref()?
                                .split(';')
                                .next()?
                                .trim()
                                .eq_ignore_ascii_case("image/jpeg")
                        {
                            return None;
                        }
                        sniff_image_type(&hop.body)
                    })
                    .ok_or(FetchError::BadResponse)?;
                return Ok((mime, hop.body));
            }
            _ => return Err(FetchError::BadResponse),
        }
    }
}

/// 不经缓存直接按图片路线取一张图（表情拆帧使用），返回规范 MIME 与解码后字节。
pub async fn fetch_platform_image(
    platform: &str,
    raw_url: &str,
    max_bytes: usize,
    max_hops: usize,
) -> Result<(&'static str, Vec<u8>), FetchError> {
    let transport = ProxyTransport;
    let url = normalize_image_url(platform, raw_url).ok_or(FetchError::Blocked)?;
    let revision = transport.revision(platform);
    let (mime, body) = tokio::time::timeout(
        FETCH_TIMEOUT,
        fetch_follow(
            &transport,
            platform,
            url,
            revision,
            max_bytes,
            max_hops,
            ImageKind::Original,
        ),
    )
    .await
    .map_err(|_| FetchError::Timeout)??;
    Ok((mime, body.to_vec()))
}

/// 当前路由作用域标识（出口 + 版本），供外部缓存（如表情帧图集）随换线失效。
pub fn image_scope(platform: &str, raw_url: &str) -> Option<String> {
    let url = normalize_image_url(platform, raw_url)?;
    let scope = ProxyTransport.scope(platform, &url)?;
    Some(format!("{}:{}", scope.revision, scope.key))
}

struct ImageResource {
    kind: ImageKind,
    platform: String,
    url: Url,
    route_revision: u64,
    expires_at: Instant,
}

#[derive(Default)]
struct Resources {
    entries: HashMap<String, ImageResource>,
    order: VecDeque<String>,
}

impl Resources {
    // 所有地址共用同一 TTL，锁内生成时间保证队首最早过期。提前失效的 ID
    // 在到达队首时跳过，连同这些空位在内也只保留有界的签发历史。
    fn issue(&mut self, id: String, resource: ImageResource, now: Instant) {
        while let Some(oldest) = self.order.front() {
            if self.entries.len() < MAX_RESOURCES
                && self.order.len() < MAX_RESOURCES * 2
                && self
                    .entries
                    .get(oldest)
                    .is_some_and(|entry| entry.expires_at > now)
            {
                break;
            }
            self.entries.remove(oldest);
            self.order.pop_front();
        }
        self.order.push_back(id.clone());
        self.entries.insert(id, resource);
    }
}

struct CacheEntry {
    mime: &'static str,
    body: Bytes,
    expires_at: Instant,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CacheEntry>,
    bytes: usize,
    clock: u64,
}

pub enum ServeOutcome {
    Image {
        mime: &'static str,
        body: Bytes,
        placeholder: bool,
    },
    /// 过期或路由版本已变化：前端应重新签发。
    Gone,
    /// 未签发或已清理的资源。
    NotFound,
}

/// 回环图片资源表 + 成功结果缓存 + 同资源单飞回源。
pub struct ImageHub {
    transport: Arc<dyn ImageTransport>,
    ttl: Duration,
    resources: Mutex<Resources>,
    cache: Mutex<CacheState>,
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    permits: Arc<tokio::sync::Semaphore>,
    decoders: Arc<tokio::sync::Semaphore>,
    avatars: Option<Arc<AvatarCache>>,
}

impl ImageHub {
    pub fn new(transport: Arc<dyn ImageTransport>) -> Self {
        Self::with_ttl(transport, IMAGE_TTL)
    }

    pub fn with_cache(mut self, root: &std::path::Path) -> Self {
        self.avatars = Some(Arc::new(AvatarCache::new(root)));
        self
    }

    fn with_ttl(transport: Arc<dyn ImageTransport>, ttl: Duration) -> Self {
        Self {
            transport,
            ttl,
            resources: Mutex::default(),
            cache: Mutex::new(CacheState::default()),
            inflight: Mutex::new(HashMap::new()),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES)),
            decoders: Arc::new(tokio::sync::Semaphore::new(2)),
            avatars: None,
        }
    }

    /// 校验并签发一个短期回环资源；只把不透明资源 ID 暴露给调用窗口。
    pub fn issue(
        &self,
        port: u16,
        token: &str,
        platform: &str,
        raw_url: &str,
        kind: ImageKind,
    ) -> Option<String> {
        let url = normalize_image_url(platform, raw_url)?;
        let revision = self.transport.revision(platform);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut resources = self.resources.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        resources.issue(
            id.clone(),
            ImageResource {
                kind,
                platform: platform.to_string(),
                url,
                route_revision: revision,
                expires_at: now + self.ttl,
            },
            now,
        );
        Some(format!("http://127.0.0.1:{port}/i/{token}/{id}"))
    }

    fn remove_resource(&self, id: &str) {
        self.resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .remove(id);
    }

    pub async fn serve(&self, id: &str) -> ServeOutcome {
        let Some((platform, url, kind, route_revision, expires_at)) = self
            .resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(id)
            .map(|res| {
                (
                    res.platform.clone(),
                    res.url.clone(),
                    res.kind,
                    res.route_revision,
                    res.expires_at,
                )
            })
        else {
            return ServeOutcome::NotFound;
        };
        if Instant::now() >= expires_at {
            self.remove_resource(id);
            return ServeOutcome::Gone;
        }
        if self.transport.revision(&platform) != route_revision {
            self.remove_resource(id);
            return ServeOutcome::Gone;
        }
        let result = self.load(&platform, &url, kind).await;
        if self.transport.revision(&platform) != route_revision {
            return ServeOutcome::Gone;
        }
        match result {
            Some((mime, body)) => ServeOutcome::Image {
                mime,
                body,
                placeholder: false,
            },
            None if kind != ImageKind::Original => ServeOutcome::NotFound,
            None => ServeOutcome::Image {
                mime: PLACEHOLDER_MIME,
                body: placeholder_png(),
                placeholder: true,
            },
        }
    }

    fn cache_get(&self, key: &str) -> Option<(&'static str, Bytes)> {
        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let expired = match cache.entries.get(key) {
            Some(entry) if entry.expires_at > now => false,
            Some(_) => true,
            None => return None,
        };
        if expired {
            if let Some(entry) = cache.entries.remove(key) {
                cache.bytes = cache.bytes.saturating_sub(entry.bytes);
            }
            return None;
        }
        cache.clock += 1;
        let clock = cache.clock;
        let entry = cache.entries.get_mut(key)?;
        entry.used = clock;
        Some((entry.mime, entry.body.clone()))
    }

    fn cache_put(&self, key: String, mime: &'static str, body: Bytes) {
        if body.is_empty() || body.len() > CACHE_BYTES {
            return;
        }
        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.entries.retain(|_, entry| entry.expires_at > now);
        cache.bytes = cache.entries.values().map(|entry| entry.bytes).sum();
        if let Some(old) = cache.entries.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(old.bytes);
        }
        cache.clock += 1;
        let used = cache.clock;
        let bytes = body.len();
        cache.entries.insert(
            key,
            CacheEntry {
                mime,
                body,
                expires_at: now + CACHE_TTL,
                bytes,
                used,
            },
        );
        cache.bytes += bytes;
        while cache.entries.len() > CACHE_ENTRIES || cache.bytes > CACHE_BYTES {
            let Some(victim) = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(removed) = cache.entries.remove(&victim) {
                cache.bytes = cache.bytes.saturating_sub(removed.bytes);
            }
        }
    }

    async fn load(
        &self,
        platform: &str,
        url: &Url,
        kind: ImageKind,
    ) -> Option<(&'static str, Bytes)> {
        let scope = self.transport.scope(platform, url)?;
        if scope.revision != self.transport.revision(platform) {
            return None;
        }
        // 路由版本显式进入缓存键，不依赖传输层把版本拼进 key。
        let key = format!(
            "{platform}\n{kind:?}\n{}\n{}\n{}",
            url.as_str(),
            scope.revision,
            scope.key
        );
        if let Some(hit) = self.cache_get(&key) {
            return Some(hit);
        }
        let gate = {
            let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if inflight.len() > 128 {
                inflight.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            inflight
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = gate.lock().await;
        if let Some(hit) = self.cache_get(&key) {
            return Some(hit);
        }
        // 磁盘命中不排在慢网络请求后面。解码、目录整理均离开异步运行线程。
        let avatars = self.avatars.clone().filter(|_| kind == ImageKind::Avatar);
        if let Some(cache) = avatars.clone() {
            let id = key.clone();
            let permit = self.decoders.clone().acquire_owned().await.ok()?;
            if let Ok(Some(body)) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                cache.read(&id)
            })
            .await
            {
                self.cache_put(key, "image/webp", body.clone());
                return Some(("image/webp", body));
            }
        }
        let _permit = self.permits.clone().acquire_owned().await.ok()?;
        let (mime, body) = tokio::time::timeout(
            FETCH_TIMEOUT,
            fetch_follow(
                self.transport.as_ref(),
                platform,
                url.clone(),
                scope.revision,
                MAX_IMAGE_BYTES,
                MAX_REDIRECTS,
                kind,
            ),
        )
        .await
        .ok()?
        .ok()?;
        let (mime, body) = if kind == ImageKind::Original {
            (mime, body)
        } else {
            let permit = self.decoders.clone().acquire_owned().await.ok()?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                preview::render(&body, kind)
            })
            .await
            .ok()??
        };
        // 回源期间线路/版本已变化时不写入缓存，交由下一次请求按新版本重签。
        if self.transport.scope(platform, url).as_ref() != Some(&scope) {
            return None;
        }
        if let Some(cache) = avatars {
            let id = key.clone();
            let bytes = body.clone();
            let _ = tokio::task::spawn_blocking(move || cache.write(&id, &bytes)).await;
        }
        self.cache_put(key, mime, body.clone());
        Some((mime, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];

    fn hop(status: u16, content_type: &str, body: &[u8]) -> FetchedHop {
        FetchedHop {
            status,
            location: None,
            content_type: Some(content_type.to_string()),
            body: Bytes::copy_from_slice(body),
        }
    }

    fn redirect(location: &str) -> FetchedHop {
        FetchedHop {
            status: 302,
            location: Some(location.to_string()),
            content_type: None,
            body: Bytes::new(),
        }
    }

    type Handler = Box<dyn Fn(&Url, usize) -> Result<FetchedHop, FetchError> + Send + Sync>;

    struct FakeTransport {
        revision: AtomicU64,
        exit: Mutex<String>,
        fetched: AtomicUsize,
        seen: Mutex<Vec<String>>,
        delay: Duration,
        handler: Handler,
    }

    impl FakeTransport {
        fn new(
            handler: impl Fn(&Url, usize) -> Result<FetchedHop, FetchError> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Self::with_delay(handler, Duration::ZERO)
        }
        fn with_delay(
            handler: impl Fn(&Url, usize) -> Result<FetchedHop, FetchError> + Send + Sync + 'static,
            delay: Duration,
        ) -> Arc<Self> {
            Arc::new(Self {
                revision: AtomicU64::new(1),
                exit: Mutex::new("exit-a".into()),
                fetched: AtomicUsize::new(0),
                seen: Mutex::new(Vec::new()),
                delay,
                handler: Box::new(handler),
            })
        }
        fn bump(&self) {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        fn set_exit(&self, exit: &str) {
            *self.exit.lock().unwrap() = exit.to_string();
        }
        fn fetched(&self) -> usize {
            self.fetched.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ImageTransport for FakeTransport {
        fn revision(&self, _platform: &str) -> u64 {
            self.revision.load(Ordering::SeqCst)
        }
        fn scope(&self, _platform: &str, _url: &Url) -> Option<ExitScope> {
            let exit = self.exit.lock().unwrap().clone();
            let revision = self.revision.load(Ordering::SeqCst);
            Some(ExitScope {
                revision,
                key: format!("{exit}:{revision}"),
            })
        }
        async fn fetch_hop(
            &self,
            _platform: &str,
            url: &Url,
            max_bytes: usize,
        ) -> Result<FetchedHop, FetchError> {
            self.fetched.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(url.to_string());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            (self.handler)(url, max_bytes)
        }
    }

    fn issue_id(hub: &ImageHub, platform: &str, url: &str) -> String {
        let signed = hub
            .issue(8080, "tok", platform, url, ImageKind::Original)
            .expect("应可签发");
        assert!(signed.starts_with("http://127.0.0.1:8080/i/tok/"));
        signed.rsplit('/').next().unwrap().to_string()
    }

    async fn served(hub: &ImageHub, platform: &str, url: &str) -> (bool, &'static str, Bytes) {
        let id = issue_id(hub, platform, url);
        match hub.serve(&id).await {
            ServeOutcome::Image {
                mime,
                body,
                placeholder,
            } => (placeholder, mime, body),
            _ => panic!("应返回图片或占位"),
        }
    }

    #[tokio::test]
    async fn mixed_platform_avatars_coalesce_cold_requests_and_reuse_hot_and_disk_cache() {
        let root = tempfile::tempdir().unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let transport = FakeTransport::new(move |_, _| Ok(hop(200, "image/png", png.get_ref())));
        let samples = [
            ("bilibili", "i0.hdslb.com"),
            ("douyu", "rpic.douyucdn.cn"),
            ("huya", "huyaimg.msstatic.com"),
            ("douyin", "p3-pc.douyinpic.com"),
            ("soop", "profile.img.sooplive.com"),
        ];
        let mut urls = Vec::new();
        for (platform, host) in samples {
            for index in 0..10 {
                let raw = format!("https://{host}/avatar/{index}.png");
                urls.push((platform, normalize_image_url(platform, &raw).unwrap()));
            }
        }
        for _ in 0..2 {
            let hub = ImageHub::new(transport.clone()).with_cache(root.path());
            for _ in 0..2 {
                let requests = urls
                    .iter()
                    .cycle()
                    .take(500)
                    .map(|(platform, url)| hub.load(platform, url, ImageKind::Avatar));
                let results = futures_util::future::join_all(requests).await;
                assert!(results
                    .iter()
                    .all(|result| matches!(result, Some(("image/webp", _)))));
                assert_eq!(transport.fetched(), urls.len());
            }
        }
    }

    #[tokio::test]
    async fn soop_mislabeled_avatar_is_reencoded_once_and_only_static_cache_persists() {
        let root = tempfile::tempdir().unwrap();
        let mut bytes = Vec::new();
        {
            let mut gif = image::codecs::gif::GifEncoder::new(&mut bytes);
            for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
                gif.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                    6,
                    6,
                    image::Rgba(color),
                )))
                .unwrap();
            }
        }
        let transport = FakeTransport::new(move |_, _| Ok(hop(200, "image/jpeg", &bytes)));
        let hub = ImageHub::new(transport.clone()).with_cache(root.path());
        let url =
            normalize_image_url("soop", "https://profile.img.sooplive.com/avatar.jpg").unwrap();
        let (one, two) = tokio::join!(
            hub.load("soop", &url, ImageKind::Avatar),
            hub.load("soop", &url, ImageKind::Avatar)
        );
        assert_eq!(one, two);
        let (mime, data) = one.unwrap();
        assert_eq!(mime, "image/webp");
        assert_eq!(transport.fetched(), 1);
        let restarted = ImageHub::new(transport.clone()).with_cache(root.path());
        assert_eq!(
            restarted
                .load("soop", &url, ImageKind::Avatar)
                .await
                .unwrap()
                .1,
            data
        );
        assert_eq!(transport.fetched(), 1);
        let changed = url.join("/changed.jpg").unwrap();
        assert!(restarted
            .load("soop", &changed, ImageKind::Avatar)
            .await
            .is_some());
        transport.bump();
        assert!(restarted
            .load("soop", &url, ImageKind::Avatar)
            .await
            .is_some());
        assert_eq!(transport.fetched(), 3);
        assert!(restarted
            .load("soop", &url, ImageKind::Cover)
            .await
            .is_none());
        assert!(restarted
            .load("soop", &url, ImageKind::Original)
            .await
            .is_none());
        let other = normalize_image_url("bilibili", "https://i0.hdslb.com/avatar.jpg").unwrap();
        assert!(restarted
            .load("bilibili", &other, ImageKind::Avatar)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn static_preview_errors_are_not_transparent_successes() {
        for (mime, body) in [
            ("text/html", PNG),
            ("image/jpeg", b"<svg></svg>".as_slice()),
            ("image/jpeg", PNG),
        ] {
            let transport = FakeTransport::new(move |_, _| Ok(hop(200, mime, body)));
            let hub = ImageHub::new(transport);
            let url = hub
                .issue(
                    80,
                    "test",
                    "soop",
                    "https://profile.img.sooplive.com/a.jpg",
                    ImageKind::Avatar,
                )
                .unwrap();
            assert!(matches!(
                hub.serve(url.rsplit('/').next().unwrap()).await,
                ServeOutcome::NotFound
            ));
        }
    }

    #[test]
    fn admission_normalizes_and_rejects_foreign_or_special_targets() {
        let url =
            normalize_image_url("bilibili", "//i0.hdslb.com/bfs/face/a.jpg?x=1#frag").unwrap();
        assert_eq!(url.as_str(), "https://i0.hdslb.com/bfs/face/a.jpg?x=1");
        let upgraded =
            normalize_image_url("bilibili", "http://i0.hdslb.com/bfs/emote/a.gif").unwrap();
        assert_eq!(upgraded.scheme(), "https");
        assert_eq!(upgraded.as_str(), "https://i0.hdslb.com/bfs/emote/a.gif");
        assert!(
            normalize_image_url("douyin", "https://p3-pc.douyinpic.com/aweme/a.jpeg").is_some()
        );
        assert!(normalize_image_url("huya", "https://huyaimg.msstatic.com/avatar/a.jpg").is_some());
        assert!(normalize_image_url("douyu", "https://rpic.douyucdn.cn/a.jpg").is_some());

        for (platform, raw) in [
            ("unknown", "https://i0.hdslb.com/a.jpg"),
            ("bilibili", ""),
            ("bilibili", "   "),
            ("bilibili", "data:image/png;base64,AAAA"),
            ("bilibili", "file:///etc/passwd"),
            ("bilibili", "javascript:alert(1)"),
            ("bilibili", "https://evil.com/a.jpg"),
            ("bilibili", "https://evil-hdslb.com/a.jpg"),
            ("bilibili", "https://hdslb.com.evil.com/a.jpg"),
            ("bilibili", "https://i0.hdslb.com.evil.com/a.jpg"),
            ("bilibili", "https://i0.hdslb.com:8443/a.jpg"),
            ("bilibili", "https://user:pass@i0.hdslb.com/a.jpg"),
            ("bilibili", "https://127.0.0.1/a.jpg"),
            ("bilibili", "https://localhost/a.jpg"),
            ("bilibili", "https://i0.hdslb.com\\@evil.com/a.jpg"),
            ("bilibili", "https://i0.hdslb.com/a b.jpg"),
            ("bilibili", "https://i0.hdslb.com./a.jpg"),
            (
                "bilibili",
                &format!("https://i0.hdslb.com/{}", "a".repeat(5000)),
            ),
        ] {
            assert!(
                normalize_image_url(platform, raw).is_none(),
                "{platform} {raw} 应被拒绝"
            );
        }
    }

    #[test]
    fn hop_validation_rejects_downgrade_escape_and_non_default_ports() {
        let base = Url::parse("https://i0.hdslb.com/bfs/live/a.jpg").unwrap();
        assert_eq!(
            validate_hop_url("bilibili", &base, "/bfs/live/b.jpg")
                .unwrap()
                .as_str(),
            "https://i0.hdslb.com/bfs/live/b.jpg"
        );
        assert_eq!(
            validate_hop_url("bilibili", &base, "//i1.hdslb.com/c.jpg")
                .unwrap()
                .as_str(),
            "https://i1.hdslb.com/c.jpg"
        );
        for bad in [
            "http://i0.hdslb.com/a.jpg",
            "http://evil.com/a.jpg",
            "https://evil.com/a.jpg",
            "https://i0.hdslb.com:8443/a.jpg",
            "https://i0.hdslb.com@evil.com/a.jpg",
            "https://127.0.0.1/a.jpg",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "",
        ] {
            assert!(
                validate_hop_url("bilibili", &base, bad).is_none(),
                "{bad} 应被拒绝"
            );
        }
    }

    #[test]
    fn public_ip_filter_rejects_private_and_special_ranges() {
        for bad in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "2002:7f00:1::1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public_ip(bad.parse().unwrap()), "{bad} 应为非公网");
        }
        for good in [
            "1.1.1.1",
            "8.8.8.8",
            "223.5.5.5",
            "2606:4700:4700::1111",
            "2400:3200::1",
        ] {
            assert!(is_public_ip(good.parse().unwrap()), "{good} 应为公网");
        }
    }

    #[test]
    fn image_payload_requires_whitelisted_type_and_matching_magic() {
        assert_eq!(
            check_image_payload(Some("image/png"), PNG),
            Some("image/png")
        );
        assert_eq!(
            check_image_payload(Some("image/jpeg; charset=binary"), &[0xff, 0xd8, 0xff, 1]),
            Some("image/jpeg")
        );
        assert_eq!(
            check_image_payload(Some("image/gif"), b"GIF89a...."),
            Some("image/gif")
        );
        assert_eq!(
            check_image_payload(Some("image/webp"), b"RIFF\x10\x00\x00\x00WEBPxx"),
            Some("image/webp")
        );
        for (ct, body) in [
            (
                Some("text/html"),
                b"<html><script>alert(1)</script></html>".as_slice(),
            ),
            (Some("image/svg+xml"), b"<svg onload=alert(1)>".as_slice()),
            (Some("image/png"), b"<html>not png</html>".as_slice()),
            (Some("image/png"), [0xffu8, 0xd8, 0xff, 1].as_slice()),
            (Some("image/gif"), PNG),
            (None, PNG),
            (Some("image/png"), b""),
        ] {
            assert!(check_image_payload(ct, body).is_none(), "{ct:?} 应被拒绝");
        }
    }

    #[test]
    fn placeholder_is_a_decodable_png() {
        let bytes = placeholder_png();
        assert_eq!(sniff_image_type(&bytes), Some("image/png"));
        let decoded = image::load_from_memory(&bytes).expect("占位图应可解码");
        assert_eq!((decoded.width(), decoded.height()), (1, 1));
    }

    #[test]
    fn issue_many_bounds_history_and_evicts_oldest_active_resource() {
        let hub = ImageHub::new(FakeTransport::new(|_, _| unreachable!()));
        let issue = || issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        let first = issue();
        let invalidated = issue();
        let second = issue();
        hub.remove_resource(&invalidated);
        for _ in 2..MAX_RESOURCES {
            issue();
        }
        assert!(hub.resources.lock().unwrap().entries.contains_key(&first));
        let newest = issue();
        let resources = hub.resources.lock().unwrap();
        assert_eq!(resources.entries.len(), MAX_RESOURCES);
        assert!(!resources.entries.contains_key(&first));
        assert!(resources.entries.contains_key(&second));
        assert!(resources.entries.contains_key(&newest));
        assert!(resources.order.len() <= MAX_RESOURCES * 2);
    }

    #[tokio::test]
    async fn hub_serves_caches_and_rejects_unknown_resources() {
        let transport = FakeTransport::new(|_, _| Ok(hop(200, "image/png", PNG)));
        let hub = ImageHub::new(transport.clone());
        assert!(hub
            .issue(
                8080,
                "tok",
                "bilibili",
                "https://evil.com/a.png",
                ImageKind::Original
            )
            .is_none());
        let id = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        let id2 = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        let first = match hub.serve(&id).await {
            ServeOutcome::Image {
                mime,
                body,
                placeholder,
            } => {
                assert!(!placeholder);
                (mime, body)
            }
            _ => panic!("应命中图片"),
        };
        assert_eq!(first.0, "image/png");
        assert_eq!(&first.1[..], PNG);
        // 同一资源再次请求走成功缓存；不同资源 ID 指向同平台同地址与同出口也合并。
        for id in [&id, &id2] {
            match hub.serve(id).await {
                ServeOutcome::Image { placeholder, .. } => assert!(!placeholder),
                _ => panic!("应命中图片"),
            }
        }
        assert_eq!(transport.fetched(), 1);
        assert!(matches!(
            hub.serve("00000000000000000000000000000000").await,
            ServeOutcome::NotFound
        ));
    }

    #[tokio::test]
    async fn hub_expires_and_invalidates_by_route_revision_then_resigns() {
        let transport = FakeTransport::new(|_, _| Ok(hop(200, "image/png", PNG)));
        let hub = ImageHub::with_ttl(transport.clone(), Duration::from_millis(30));
        let old_id = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        assert!(matches!(
            hub.serve(&old_id).await,
            ServeOutcome::Image { .. }
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(hub.serve(&old_id).await, ServeOutcome::Gone));

        // 资源过期重签但路由版本与出口未变：复用成功缓存，不重复回源。
        let id = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        assert!(matches!(
            hub.serve(&id).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 1);
        // 路由版本变化：旧资源失效，重签后缓存键变化，必须重新回源且不得命中旧版本结果。
        transport.bump();
        assert!(matches!(hub.serve(&id).await, ServeOutcome::Gone));
        let resigned = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        assert!(matches!(
            hub.serve(&resigned).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 2);
    }

    #[tokio::test]
    async fn hub_returns_placeholder_for_bad_types_oversize_and_network_failures() {
        for (label, handler) in [
            (
                "html",
                Box::new(|_: &Url, _: usize| Ok(hop(200, "text/html", b"<html></html>")))
                    as Handler,
            ),
            (
                "mismatch",
                Box::new(|_: &Url, _: usize| Ok(hop(200, "image/png", b"<html></html>"))),
            ),
            (
                "oversize",
                Box::new(|_: &Url, max: usize| Ok(hop(200, "image/png", &vec![0x89u8; max + 1]))),
            ),
            (
                "network",
                Box::new(|_: &Url, _: usize| Err(FetchError::Network)),
            ),
            (
                "status",
                Box::new(|_: &Url, _: usize| Ok(hop(403, "image/png", b""))),
            ),
        ] {
            let transport = FakeTransport::new(handler);
            let hub = ImageHub::new(transport.clone());
            let (placeholder, mime, body) =
                served(&hub, "bilibili", "https://i0.hdslb.com/a.png").await;
            assert!(placeholder, "{label} 应返回占位");
            assert_eq!(mime, PLACEHOLDER_MIME);
            assert_eq!(body, placeholder_png());
            // 失败不缓存：下一次请求必须重新回源。
            let _ = served(&hub, "bilibili", "https://i0.hdslb.com/a.png").await;
            assert_eq!(transport.fetched(), 2, "{label} 失败不应缓存");
        }
    }

    #[tokio::test]
    async fn hub_follows_registered_hops_and_rejects_escaping_redirects() {
        let transport = FakeTransport::new(|url, _| {
            if url.host_str() == Some("i0.hdslb.com") {
                Ok(redirect("//i1.hdslb.com/step2.png"))
            } else if url.path() == "/step2.png" {
                Ok(redirect("https://i2.hdslb.com/final.png"))
            } else {
                Ok(hop(200, "image/png", PNG))
            }
        });
        let hub = ImageHub::new(transport.clone());
        let (placeholder, _, _) = served(&hub, "bilibili", "https://i0.hdslb.com/start.png").await;
        assert!(!placeholder);
        let seen = transport.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "https://i0.hdslb.com/start.png",
                "https://i1.hdslb.com/step2.png",
                "https://i2.hdslb.com/final.png",
            ]
        );

        for location in [
            "https://evil.com/a.png",
            "http://i0.hdslb.com/a.png",
            "https://i0.hdslb.com:8443/a.png",
        ] {
            let transport = FakeTransport::new(move |_, _| Ok(redirect(location)));
            let hub = ImageHub::new(transport.clone());
            let (placeholder, _, _) = served(&hub, "bilibili", "https://i0.hdslb.com/a.png").await;
            assert!(placeholder, "{location} 应失败");
            assert_eq!(transport.fetched(), 1, "{location} 不得继续回源");
        }

        let transport = FakeTransport::new(|_, _| Ok(redirect("/loop.png")));
        let hub = ImageHub::new(transport.clone());
        let (placeholder, _, _) = served(&hub, "bilibili", "https://i0.hdslb.com/a.png").await;
        assert!(placeholder);
        assert_eq!(transport.fetched(), 1 + MAX_REDIRECTS);
    }

    #[tokio::test]
    async fn hub_merges_concurrent_same_resource_and_separates_platform_exit_and_revision() {
        let transport = FakeTransport::with_delay(
            |_, _| Ok(hop(200, "image/png", PNG)),
            Duration::from_millis(60),
        );
        let hub = ImageHub::new(transport.clone());
        let id_a = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        let id_b = issue_id(&hub, "bilibili", "https://i0.hdslb.com/a.png");
        let (r1, r2) = tokio::join!(hub.serve(&id_a), hub.serve(&id_b));
        assert!(matches!(
            r1,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert!(matches!(
            r2,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 1, "同平台同资源同出口并发只应回源一次");

        // 另一平台（同域名在 douyi 登记表外会被拒绝；这里换用其登记域名）独立回源。
        let douyu = issue_id(&hub, "douyu", "https://rpic.douyucdn.cn/a.png");
        assert!(matches!(
            hub.serve(&douyu).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 2);

        // 实际出口变化后缓存键变化，必须重新回源。
        transport.set_exit("exit-b");
        let b_id = issue_id(&hub, "bilibili", "https://i0.hdslb.com/b.png");
        assert!(matches!(
            hub.serve(&b_id).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 3);
        let b_cached = issue_id(&hub, "bilibili", "https://i0.hdslb.com/b.png");
        assert!(matches!(
            hub.serve(&b_cached).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 3);

        // 路由版本变化：旧资源失效，重新签发后重新回源。
        transport.bump();
        assert!(matches!(hub.serve(&b_cached).await, ServeOutcome::Gone));
        let b_new = issue_id(&hub, "bilibili", "https://i0.hdslb.com/b.png");
        assert!(matches!(
            hub.serve(&b_new).await,
            ServeOutcome::Image {
                placeholder: false,
                ..
            }
        ));
        assert_eq!(transport.fetched(), 4);
    }

    fn evidence_route(direct: bool, endpoint: Option<&str>) -> Route {
        Route::new(
            "bilibili",
            Purpose::Image,
            endpoint.map(str::to_string),
            direct,
            2,
            None,
        )
    }

    #[tokio::test]
    async fn tcp_evidence_only_applies_to_temporary_direct_connect_failures() {
        // 真实 reqwest 连接失败：绑定后立即释放的回环端口再连接得到明确 TCP 连接错误。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(800))
            .build()
            .unwrap();
        let err = client
            .get(format!("http://127.0.0.1:{port}/x.png"))
            .send()
            .await
            .expect_err("已释放端口应连接失败");
        assert!(err.is_connect(), "应识别为连接阶段错误");
        assert!(is_clear_tcp_failure(&err));
        assert!(dual_blocked_evidence(
            &evidence_route(true, Some("http://127.0.0.1:8080")),
            &err
        ));
        assert!(!dual_blocked_evidence(&evidence_route(true, None), &err));
        assert!(!dual_blocked_evidence(
            &evidence_route(false, Some("http://127.0.0.1:8080")),
            &err
        ));

        // TLS/证书错误和普通 IO 文本不得被当成明确 TCP 失败判据。
        let cert = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid peer certificate: UnknownIssuer",
        );
        assert!(has_tls_marker(&cert));
        let wrapped = std::io::Error::other(cert);
        assert!(has_tls_marker(&wrapped));
        let refused = std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "tcp connect error: Connection refused",
        );
        assert!(!has_tls_marker(&refused));
        let timeout = std::io::Error::new(std::io::ErrorKind::TimedOut, "operation timed out");
        assert!(!has_tls_marker(&timeout));
        let handshake = std::io::Error::other("received fatal alert: HandshakeFailure");
        assert!(has_tls_marker(&handshake));
    }

    #[test]
    fn tracker_requires_two_hosts_same_route_no_recent_success_and_expires() {
        let tracker = ServiceTracker::default();
        let t0 = Instant::now();
        let route_a = "d:aaaa:2:2";
        let route_b = "d:bbbb:3:3";

        // 同主机重复失败不算第二台；第二台不同主机才登记整项服务受阻。
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_a, "i0.hdslb.com", t0);
        assert!(actions.is_empty() && timer.is_none());
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_a, "i0.hdslb.com", t0);
        assert!(actions.is_empty() && timer.is_none());
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_a, "i1.hdslb.com", t0);
        assert!(matches!(actions.as_slice(), [NoticeAction::Blocked(p)] if p == "bilibili"));
        let timer = timer.expect("触发后应安排定时恢复");
        assert_eq!(timer.route, route_a);

        // 已触发后新增主机不重复 blocked，只重排定时器并让旧定时器代号失效。
        let (actions, timer2) = tracker.record_dual_blocked(
            "bilibili",
            route_a,
            "i2.hdslb.com",
            t0 + Duration::from_secs(1),
        );
        assert!(actions.is_empty());
        let timer2 = timer2.expect("应重排定时恢复");
        assert!(timer2.generation != timer.generation);
        let (actions, next) =
            tracker.expire("bilibili", route_a, timer.generation, t0 + IMAGE_BLOCK_TTL);
        assert!(
            actions.is_empty() && next.is_none(),
            "旧定时器不得解除新状态"
        );

        // 任一真实成功：清空证据并调用 resolved。
        let (actions, timer) = tracker.record_success(
            "bilibili",
            route_a,
            "i0.hdslb.com",
            t0 + Duration::from_secs(2),
        );
        assert!(matches!(actions.as_slice(), [NoticeAction::Resolved(p)] if p == "bilibili"));
        assert!(timer.is_none());

        // 近期有成功时，即使两台主机确认双路受阻也不得判整项服务不可用。
        let t1 = t0 + Duration::from_secs(10);
        let _ = tracker.record_dual_blocked("bilibili", route_a, "i0.hdslb.com", t1);
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_a, "i1.hdslb.com", t1);
        assert!(actions.is_empty() && timer.is_none(), "近期有成功不得触发");
        // 成功与旧失败都超过窗口后，新出现的两台主机失败才再次触发。
        let t2 = t1 + IMAGE_BLOCK_TTL + Duration::from_secs(1);
        let _ = tracker.record_dual_blocked("bilibili", route_a, "i0.hdslb.com", t2);
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_a, "i1.hdslb.com", t2);
        assert!(matches!(actions.as_slice(), [NoticeAction::Blocked(p)] if p == "bilibili"));
        let timer = timer.expect("再次触发应安排定时恢复");

        // 定时恢复：窗口到期清理全部成员并调用 resolved。
        let (actions, next) =
            tracker.expire("bilibili", route_a, timer.generation, t2 + IMAGE_BLOCK_TTL);
        assert!(matches!(actions.as_slice(), [NoticeAction::Resolved(p)] if p == "bilibili"));
        assert!(next.is_none());

        // 换配置/换路由：旧路由证据立即移除并 resolved，新路由必须重新累计两台主机。
        let t3 = t0 + Duration::from_secs(500);
        let _ = tracker.record_dual_blocked("bilibili", route_a, "i0.hdslb.com", t3);
        let (actions, _) = tracker.record_dual_blocked("bilibili", route_a, "i1.hdslb.com", t3);
        assert!(matches!(actions.as_slice(), [NoticeAction::Blocked(_)]));
        let actions = tracker.observe_route("bilibili", route_b);
        assert!(matches!(actions.as_slice(), [NoticeAction::Resolved(p)] if p == "bilibili"));
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_b, "i0.hdslb.com", t3);
        assert!(
            actions.is_empty() && timer.is_none(),
            "旧路由证据不得沿用到新路由"
        );
        let (actions, timer) = tracker.record_dual_blocked("bilibili", route_b, "i3.hdslb.com", t3);
        assert!(matches!(actions.as_slice(), [NoticeAction::Blocked(_)]));
        assert!(timer.is_some());

        // 不同平台独立统计。
        let (actions, timer) =
            tracker.record_dual_blocked("douyu", route_b, "rpic.douyucdn.cn", t3);
        assert!(actions.is_empty() && timer.is_none());
    }
}
