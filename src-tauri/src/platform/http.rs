//! 共享 HTTP 客户端：统一 UA、超时、gzip，并保留后续接 Cookie/代理的位置。

use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::platform::PlatformError;

/// 平台接口对 UA 比较敏感，统一在这里维护。
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 平台接口响应体上限（16 MiB），防止异常或无限响应导致内存暴涨。
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .gzip(true)
            .build()
            .expect("构建 HTTP 客户端失败")
    })
}

pub(crate) async fn read_body_capped(
    response: reqwest::Response,
    url: &str,
) -> Result<Vec<u8>, PlatformError> {
    read_body_capped_limit(response, url, MAX_RESPONSE_BYTES).await
}

/// 与 [`read_body_capped`] 相同，但允许认证模块按自己的 `MAX_BODY` 边读边限流。
pub(crate) async fn read_body_capped_limit(
    mut response: reqwest::Response,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, PlatformError> {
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
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| PlatformError::Parse(request_error(url, err)))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(PlatformError::Parse(format!(
                "{} → 响应体超过上限（>{max_bytes} 字节）",
                redact_url(url)
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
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
    let redacted_path = redact_path(parsed.path());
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

async fn send(
    request: reqwest::RequestBuilder,
    url: &str,
) -> Result<reqwest::Response, PlatformError> {
    send_inner(request, url, true, true).await
}

/// 发匿名请求：不注入本地登录 Cookie。
///
/// 弹幕接口（room_init / getDanmuInfo / getConf）只依赖 WBI 签名与房间 token，
/// 带上登录 Cookie 反而可能触发风控或拿到与匿名链路不同的 token；WS 握手本身
/// 也不带 Cookie，所以 REST 阶段保持一致。
async fn send_anon(
    request: reqwest::RequestBuilder,
    url: &str,
) -> Result<reqwest::Response, PlatformError> {
    send_inner(request, url, false, true).await
}

/// 发请求时保留 HTTP 412 为普通 `Network` 错误（携带 `HTTP 412` 文案），
/// 供需要区分 412 的调用方（如 B 站 correspond 续期页）判断公钥是否失效；
/// 普通平台请求仍把 412 映射成 `Throttled`，不影响批量风控冷却。
async fn send_preserving_precondition(
    request: reqwest::RequestBuilder,
    url: &str,
) -> Result<reqwest::Response, PlatformError> {
    send_inner(request, url, true, false).await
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

async fn send_inner(
    request: reqwest::RequestBuilder,
    url: &str,
    inject_cookie: bool,
    throttle_precondition: bool,
) -> Result<reqwest::Response, PlatformError> {
    // 统一在这里挂登录态：调用方没显式给 Cookie（扫码校验、登录接口）才用本地存的，
    // 这样既不会把同一个 Cookie 头发两遍，也避免每个适配器都去查一次凭据。
    let mut request = request
        .build()
        .map_err(|err| PlatformError::Network(request_error(url, err)))?;
    attach_saved_cookie(&mut request, url, inject_cookie);

    tracing::debug!(target: "omnirec_lib::platform", url = %redact_url(url), "请求平台接口");
    let response = client()
        .execute(request)
        .await
        .map_err(|err| PlatformError::Network(request_error(url, err)))?;

    if !response.status().is_success() {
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
            || (throttle_precondition && status == reqwest::StatusCode::PRECONDITION_FAILED)
        {
            return Err(PlatformError::Throttled {
                retry_after: retry_after.unwrap_or(30),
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

/// 发 GET 并解析 JSON；错误统一收敛成 PlatformError，方便上层映射错误码。
pub async fn get_json<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<T, PlatformError> {
    get_json_with_date(url, referer, extra_headers)
        .await
        .map(|fetched| fetched.data)
}

pub async fn get_json_with_date<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<Fetched<T>, PlatformError> {
    get_json_fetched(url, referer, extra_headers, true).await
}

/// 匿名 JSON GET：不注入登录 Cookie，供弹幕 REST 接口使用。
pub async fn get_json_anon<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<T, PlatformError> {
    get_json_fetched(url, referer, extra_headers, false)
        .await
        .map(|fetched| fetched.data)
}

async fn get_json_fetched<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
    inject_cookie: bool,
) -> Result<Fetched<T>, PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = if inject_cookie {
        send(request, url).await?
    } else {
        send_anon(request, url).await?
    };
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

#[allow(dead_code)] // 保留显式注入 Cookie 的版本，扫码换号与弹幕已统一走匿名接口。
pub async fn get_json_with_headers<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<FetchedWithHeaders<T>, PlatformError> {
    get_json_with_headers_fetched(url, referer, extra_headers, true).await
}

/// 匿名 JSON GET 并带回 Set-Cookie；B 站扫码轮询用它避免向 passport 注入旧账号 Cookie。
pub async fn get_json_with_headers_anon<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<FetchedWithHeaders<T>, PlatformError> {
    get_json_with_headers_fetched(url, referer, extra_headers, false).await
}

async fn get_json_with_headers_fetched<T: DeserializeOwned>(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
    inject_cookie: bool,
) -> Result<FetchedWithHeaders<T>, PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = if inject_cookie {
        send(request, url).await?
    } else {
        send_anon(request, url).await?
    };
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
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(String, Option<i64>), PlatformError> {
    get_text_fetched(url, referer, extra_headers, false).await
}

/// 取文本并把 HTTP 412 保留为 `Network`（文案含 `HTTP 412`），供 B 站续期 correspond 页
/// 识别公钥失效；其他接口继续走 `Throttled` 冷却语义。
pub async fn get_text_preserving_precondition(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(String, Option<i64>), PlatformError> {
    get_text_fetched(url, referer, extra_headers, true).await
}

async fn get_text_fetched(
    url: &str,
    referer: &str,
    extra_headers: &[(&str, &str)],
    preserve_precondition: bool,
) -> Result<(String, Option<i64>), PlatformError> {
    let mut request = client().get(url).header("Referer", referer);
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }

    let response = if preserve_precondition {
        send_preserving_precondition(request, url).await?
    } else {
        send(request, url).await?
    };
    let date = parse_date(response.headers());
    let bytes = read_body_capped(response, url).await?;
    let body = String::from_utf8_lossy(&bytes).into_owned();
    Ok((body, date))
}

/// 以表单 POST 并解析 JSON。
///
/// 公共助手不硬编码任何平台的 Origin；需要携带 Origin 的调用方显式传入
/// `origin`（例如斗鱼 getH5PlayV1 传 `https://www.douyu.com`）。
pub async fn post_form_json<T: DeserializeOwned>(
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

    let response = send(request, url).await?;
    let date = parse_date(response.headers());
    let bytes = read_body_capped(response, url).await?;
    let data = serde_json::from_slice::<T>(&bytes)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", redact_url(url))))?;
    Ok(Fetched { data, date })
}

/// 以 JSON body POST 并解析 JSON（B 站批量直播状态走这条路）。
pub async fn post_json<T: DeserializeOwned>(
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

    let response = send(request, url).await?;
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
    url: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
) -> Result<Vec<u8>, PlatformError> {
    let mut request = client().post(url).body(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = send_anon(request, url).await?;
    read_body_capped(response, url).await
}

/// 表单 POST，显式指定 Origin/Cookie，并读回 Set-Cookie（B 站 Cookie 续期走这条路）。
///
/// 与 post_form_json 的区别：不需要先单独传 Origin/Cookie 参数，返回值带 Set-Cookie；
/// 续期必须用调用方刚刚轮换出来的 Cookie，不能被内存里的旧值覆盖。
pub async fn post_form_json_with_headers<T: DeserializeOwned>(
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

    let response = send(request, url).await?;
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
    use super::{client, read_body_capped_limit, redact_url, request_error};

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
            let _: super::Fetched<serde_json::Value> =
                super::post_form_json(&url, "https://example.com/", origin, &form, &[])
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
}
