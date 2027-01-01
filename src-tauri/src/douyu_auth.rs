//! 斗鱼账号：扫码登录、Cookie 校验与自动续期。
//!
//! 斗鱼和 B 站不同：主站登录 Cookie（acf_*）大约只有 6 天有效期，网页端不会被动轮换。
//! 真正能续期的是扫码确认时 passport 下发的长期凭证 LTP0（数月有效）：
//! 1. 扫码生成 + 轮询，确认后跟随 data.url 的回调链，收集 Set-Cookie；
//! 2. 必需 acf_* 齐全才算登录成功，LTP0 / dy_did 单独加密存 credential_secret；
//! 3. 每 3 天用「只带 LTP0」的 safeAuth 链换一套新 acf_*，再用 follow/top3 探针确认登录态；
//! 4. 临时失败 6 小时后重试，LTP0 明确失效 24 小时后重试并提示重新扫码。
//!
//! 手动粘贴的 Cookie 没有 LTP0，只能校验、不能自动续期；这是一条明确的降级路径，
//! 不能把旧 LTP0 套到新 Cookie 上。

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use omnirec_ipc::{AppNotice, QrPoll, QrTicket, RefreshStatus};
use reqwest::header::{HeaderMap, LOCATION, REFERER, SET_COOKIE};
use reqwest::{RequestBuilder, StatusCode};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager};
use url::Url;

use crate::account::Account;
use crate::db::{now_ts, CredentialRow, CredentialSecretRow, Db};
use crate::error::AppError;
use crate::platform::PlatformError;
use crate::proxy::Purpose;

const PASSPORT: &str = "https://passport.douyu.com";
const GENERATE: &str = "https://passport.douyu.com/scan/generateCode";
const POLL: &str = "https://passport.douyu.com/japi/scan/auth";
const SAFE_AUTH: &str = "https://passport.douyu.com/lapi/passport/iframe/safeAuth";
const PROBE: &str = "https://www.douyu.com/wgapi/livenc/liveweb/follow/top3";
const LOGIN_REFERER: &str = "https://passport.douyu.com/index/login";
const FOLLOW_REFERER: &str = "https://www.douyu.com/directory/myFollow";
const MAIN_REFERER: &str = "https://www.douyu.com/";

const REQUIRED_COOKIES: [&str; 7] = [
    "acf_uid",
    "acf_auth",
    "acf_stk",
    "acf_ltkid",
    "acf_username",
    "acf_biz",
    "acf_ct",
];
const DEVICE_COOKIES: [&str; 3] = ["dy_did", "acf_did", "acf_devid"];
const REFRESH_EVERY: i64 = 3 * 24 * 60 * 60;
const RETRY_TRANSIENT: i64 = 6 * 60 * 60;
const RETRY_RESCAN: i64 = 24 * 60 * 60;
const MAX_BODY: usize = 1024 * 1024;

/// 定时与手动续期共用一把锁，避免两个 safeAuth 同时换票。
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub(crate) static MAINTENANCE_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();
/// 扫码确认的后处理（回调、落库）只执行一次；重复轮询直接返回已登录。
static QR_CONFIRM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 最近已处理的二维码 code（只保留少量，防止集合无限增长）。
static QR_CONFIRMED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|_| now_ts() * 1000)
}

/// 所有斗鱼账号请求统一走 P2H 执行入口；显式保留 Origin/Referer/Cookie 头，
/// 认证请求禁止自动重定向，由调用方逐跳校验回调。
async fn execute_douyu(
    request: RequestBuilder,
    replay: bool,
) -> Result<reqwest::Response, AppError> {
    crate::platform::http::execute(
        "douyu",
        Purpose::Account,
        request.timeout(Duration::from_secs(15)),
        replay,
        0,
    )
    .await
    .map_err(AppError::from)
}

/// 流式读取斗鱼响应体，超过 MAX_BODY 立即中止，避免异常代理把整包读入内存。
async fn read_body_limited(resp: reqwest::Response, url: &str) -> Result<Vec<u8>, AppError> {
    crate::platform::http::read_body_capped_limit(resp, url, MAX_BODY)
        .await
        .map_err(|err| match err {
            PlatformError::Parse(message) if message.contains("响应体超过上限") => {
                AppError::Platform {
                    code: "douyu_upstream",
                    message: "斗鱼响应过大".into(),
                }
            }
            other => AppError::from(other),
        })
}

fn base_headers(referer: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = reqwest::header::HeaderValue::from_str(referer) {
        headers.insert(REFERER, value);
    }
    headers.insert(
        reqwest::header::ORIGIN,
        reqwest::header::HeaderValue::from_static("https://passport.douyu.com"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("x-requested-with"),
        reqwest::header::HeaderValue::from_static("XMLHttpRequest"),
    );
    headers
}

/// 解析 Set-Cookie：只取 name=value，属性（Path/Expires/HttpOnly 等）全部丢弃。
/// 空值不覆盖已有值，避免平台用 name=; Max-Age=0 清 Cookie 时把登录态误删。
fn parse_set_cookie(raw: &str) -> Option<(String, String)> {
    let first = raw.split(';').next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    let value = value.trim();
    if name.is_empty() || value.is_empty() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "path"
            | "domain"
            | "expires"
            | "max-age"
            | "samesite"
            | "secure"
            | "httponly"
            | "priority"
            | "partitioned"
    ) {
        return None;
    }
    Some((name.to_string(), value.to_string()))
}

fn absorb_cookies(headers: &HeaderMap, jar: &mut BTreeMap<String, String>) -> bool {
    let mut any = false;
    for value in headers.get_all(SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        if let Some((name, value)) = parse_set_cookie(raw) {
            jar.insert(name, value);
            any = true;
        }
    }
    any
}

fn cookie_header(jar: &BTreeMap<String, String>) -> Option<String> {
    if jar.is_empty() {
        return None;
    }
    Some(
        jar.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn host_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == "douyu.com" || host.ends_with(".douyu.com"))
}

fn resolve_callback(base: &str, raw: &str) -> Result<Url, AppError> {
    let url = Url::parse(raw)
        .or_else(|_| Url::parse(base).and_then(|b| b.join(raw)))
        .map_err(|err| AppError::User(format!("斗鱼登录回调地址无效：{err}")))?;
    if !host_allowed(&url) {
        return Err(AppError::User("斗鱼登录回调跳转到了非斗鱼域名".into()));
    }
    Ok(url)
}

/// 手动跟随重定向：扫码回调与 safeAuth 都会在中间跳转里下发登录态，
/// 只看最后一跳会丢 Cookie；同时限制跳数和非斗鱼域名，避免被带到任意站点。
async fn follow_chain(
    mut url: Url,
    jar: &mut BTreeMap<String, String>,
    referer: &str,
) -> Result<(StatusCode, Url, HeaderMap, String), AppError> {
    for _ in 0..9 {
        let mut req = crate::platform::http::client()
            .get(url.clone())
            .headers(base_headers(referer));
        if let Some(cookie) = cookie_header(jar) {
            req = req.header(reqwest::header::COOKIE, cookie);
        }
        // 回调与换票链可能已提交登录态：禁止传输层透明重放，每跳由这里校验 Location。
        let resp = execute_douyu(req, false).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        absorb_cookies(&headers, jar);
        if status.is_redirection() {
            let Some(location) = headers.get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(AppError::User("斗鱼登录跳转缺少 Location".into()));
            };
            if let Ok(next) = url.join(location) {
                if !host_allowed(&next) {
                    return Err(AppError::User("斗鱼登录跳转到了非斗鱼域名".into()));
                }
                url = next;
                continue;
            }
            return Err(AppError::User("斗鱼登录跳转地址无效".into()));
        }
        let bytes = read_body_limited(resp, url.as_str()).await?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        return Ok((status, url, headers, body));
    }
    Err(AppError::User("斗鱼登录跳转次数过多".into()))
}

async fn send_json(
    req: RequestBuilder,
    url: &str,
) -> Result<(StatusCode, HeaderMap, Value), AppError> {
    // 扫码轮询一次一查：禁止透明重放，网络/代理错误保持结构化交给前端暂停或恢复续查。
    let resp = execute_douyu(req, false).await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = read_body_limited(resp, url).await?;
    let value = serde_json::from_slice(&bytes).map_err(|_| AppError::Platform {
        code: "douyu_upstream",
        message: "斗鱼接口返回的不是 JSON，可能触发了风控".into(),
    })?;
    Ok((status, headers, value))
}

fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn value_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn poll_state(error: i64) -> &'static str {
    match error {
        0 => "confirmed",
        1 => "scanned",
        -1 => "expired",
        -2 => "pending",
        _ => "error",
    }
}

fn poll_message(error: i64, fallback: &str) -> String {
    match error {
        0 => "登录成功".into(),
        1 => "已扫码，请在手机端确认".into(),
        -1 => "二维码已过期，请刷新".into(),
        -2 => "等待扫码".into(),
        _ if fallback.trim().is_empty() => "扫码状态异常，请刷新二维码".into(),
        _ => fallback.to_string(),
    }
}

fn already_confirmed(code: &str) -> bool {
    let handled = QR_CONFIRMED.lock().unwrap_or_else(|err| err.into_inner());
    handled.iter().any(|item| item == code)
}

fn remember_confirmed(code: &str) {
    let mut handled = QR_CONFIRMED.lock().unwrap_or_else(|err| err.into_inner());
    if handled.iter().any(|item| item == code) {
        return;
    }
    handled.push(code.to_string());
    if handled.len() > 32 {
        handled.remove(0);
    }
}

fn qr_error(message: impl Into<String>) -> QrPoll {
    QrPoll {
        state: "error".into(),
        message: message.into(),
        expires_in: 0,
        credential: None,
    }
}

fn qr_cancelled() -> QrPoll {
    QrPoll {
        state: "expired".into(),
        message: "二维码已取消，请刷新".into(),
        expires_in: 0,
        credential: None,
    }
}

fn qr_uncertain() -> QrPoll {
    QrPoll {
        state: "error".into(),
        message: "无法确认本次登录结果，请重新扫码".into(),
        expires_in: 0,
        credential: None,
    }
}

/// 让扫码状态可单测，也避免把任意字符直接拼进 URL。
fn valid_code(code: &str) -> bool {
    let len = code.len();
    (8..=64).contains(&len)
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

static QR: std::sync::Mutex<crate::account::QrOperation> =
    std::sync::Mutex::new(crate::account::QrOperation::new());

fn operation() -> std::sync::MutexGuard<'static, crate::account::QrOperation> {
    QR.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn invalidate_qr() {
    operation().replace();
}
pub fn qr_cancel(code: &str) {
    operation().cancel(code);
}

pub async fn qr_start() -> Result<QrTicket, AppError> {
    let generation = {
        let _guard = crate::account::credential_write_guard();
        crate::account::begin_login_operation_locked("douyu");
        operation().replace()
    };
    // 扫码开始尚未提交账号数据：代理不可用时允许安全换线一次。
    let request = crate::platform::http::client()
        .post(GENERATE)
        .headers(base_headers(LOGIN_REFERER))
        .form(&[("client_id", "1"), ("isMultiAccount", "0")]);
    let resp = execute_douyu(request, true).await?;
    let status = resp.status();
    let bytes = match read_body_limited(resp, GENERATE).await {
        Ok(bytes) => bytes,
        Err(_) if !status.is_success() => {
            return Err(AppError::User(format!(
                "斗鱼二维码接口异常（HTTP {}）",
                status.as_u16()
            )));
        }
        Err(err) => return Err(err),
    };
    if !status.is_success() {
        return Err(AppError::User(format!(
            "斗鱼二维码接口异常（HTTP {}）",
            status.as_u16()
        )));
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::User("斗鱼二维码接口返回格式异常".into()))?;
    let error = value_i64(&value, "error")
        .ok_or_else(|| AppError::User("斗鱼二维码接口缺少 error 字段，可能触发了风控".into()))?;
    if error != 0 {
        return Err(AppError::User(format!(
            "斗鱼二维码生成失败：{}",
            value_str(&value, "msg").unwrap_or("请稍后重试")
        )));
    }
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| AppError::User("斗鱼二维码返回缺少 data".into()))?;
    let code = data
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| valid_code(code))
        .ok_or_else(|| AppError::User("斗鱼二维码 code 无效".into()))?;
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| AppError::User("斗鱼二维码内容为空".into()))?;
    let expires_in = data
        .get("expire")
        .and_then(Value::as_i64)
        .unwrap_or(300)
        .clamp(60, 900);
    let svg = crate::account::render_qr(url)?;
    if !operation().set_ticket(generation, code) {
        return Err(AppError::User("二维码已取消".into()));
    }
    tracing::info!(expires_in, "斗鱼扫码二维码已生成");
    Ok(QrTicket {
        qrcode_key: code.to_string(),
        url: url.to_string(),
        svg,
        expires_in,
    })
}

/// 轮询入口的本地前置检查：格式非法或已取消时直接返回终态，不发任何 HTTP 请求。
fn qr_poll_preflight(code: &str) -> Option<QrPoll> {
    if !valid_code(code) {
        return Some(qr_error("二维码参数无效，请刷新"));
    }
    if !operation().owns(code) {
        return Some(qr_cancelled());
    }
    None
}

pub async fn qr_poll(db: &Db, app: &AppHandle, code: &str) -> Result<QrPoll, AppError> {
    if let Some(poll) = qr_poll_preflight(code) {
        return Ok(poll);
    }
    let url = format!("{POLL}?time={}&code={}", now_ms(), code);
    let (status, headers, value) = send_json(
        crate::platform::http::client()
            .get(&url)
            .headers(base_headers(LOGIN_REFERER)),
        &url,
    )
    .await?;
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Ok(qr_error("请求过于频繁，请稍后再试"));
    }
    if !status.is_success() {
        return Ok(qr_error(format!(
            "斗鱼扫码接口异常（HTTP {}）",
            status.as_u16()
        )));
    }
    let error = value_i64(&value, "error").unwrap_or(-99);
    let state = poll_state(error);
    if state != "confirmed" {
        return Ok(QrPoll {
            state: state.into(),
            message: poll_message(error, value_str(&value, "msg").unwrap_or("")),
            expires_in: 0,
            credential: None,
        });
    }

    // 前端可能因为网络抖动重试同一个 code；登录回调与写库必须幂等。
    // 锁覆盖整个回调链，避免两个并发请求同时通过 already_confirmed 检查。
    let _confirm = QR_CONFIRM_LOCK.lock().await;
    if already_confirmed(code) {
        tracing::debug!(code_len = code.len(), "重复的斗鱼扫码确认，已忽略");
        return Ok(QrPoll {
            state: "confirmed".into(),
            message: "登录成功".into(),
            expires_in: 0,
            credential: None,
        });
    }

    let Some(callback) = value
        .get("data")
        .and_then(|data| data.get("url"))
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
    else {
        operation().cancel(code);
        return Ok(qr_error("斗鱼已确认登录，但没有返回回调地址，请重新扫码"));
    };
    let callback = match resolve_callback(PASSPORT, callback) {
        Ok(callback) => callback,
        Err(_) => {
            operation().cancel(code);
            return Ok(qr_error("斗鱼登录回调地址无效，请重新扫码"));
        }
    };
    if !operation().owns(code) {
        return Ok(qr_cancelled());
    }

    let mut jar = BTreeMap::new();
    absorb_cookies(&headers, &mut jar);
    let (final_status, final_url, _, _) = match follow_chain(callback, &mut jar, MAIN_REFERER).await
    {
        Ok(value) => value,
        Err(err) => {
            // 手机已确认后回调中途失败：无法确认平台是否已下发本次登录态，
            // 停用旧票据并提示重新扫码，禁止再次提交同一确认。
            operation().cancel(code);
            if crate::account::error_is_proxy_blocked(&err) || err.code() == "network" {
                tracing::warn!(
                    platform = "douyu",
                    code = err.code(),
                    "斗鱼登录回调中断，本次登录结果不明"
                );
                return Ok(qr_uncertain());
            }
            tracing::warn!(
                platform = "douyu",
                error = %crate::account::safe_error_text(&err),
                "斗鱼登录回调失败，本次登录结果不明"
            );
            return Ok(qr_error(format!(
                "斗鱼登录回调失败，无法确认本次登录结果，请重新扫码（{}）",
                crate::account::safe_error_text(&err)
            )));
        }
    };
    if !final_status.is_success() {
        operation().cancel(code);
        return Ok(qr_error(format!(
            "斗鱼登录回调失败（HTTP {}），请重新扫码",
            final_status.as_u16()
        )));
    }
    let merged = merge_login_cookies(&jar);
    if !has_required_cookies(&merged) {
        operation().cancel(code);
        tracing::warn!(
            final_url = %crate::platform::http::redact_url(final_url.as_str()),
            cookie_names = ?credential_names(&merged),
            "斗鱼扫码回调缺少登录 Cookie"
        );
        return Ok(qr_error("登录没有完成：斗鱼未返回完整登录凭证，请重新扫码"));
    }
    let account = profile_from_cookie(&merged);

    let ltp0 = cookie_value(&merged, "LTP0").or_else(|| cookie_value(&merged, "ltp0"));
    let ltp0 = ltp0.or_else(|| {
        jar.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("LTP0"))
            .map(|(_, value)| value.clone())
    });
    let device = existing_device(&merged)
        .or_else(|| {
            jar.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("dy_did"))
                .map(|(_, value)| value.clone())
        })
        .unwrap_or_default();
    let secret = ltp0.map(|token| CredentialSecretRow {
        platform: "douyu".into(),
        refresh_token: token,
        device_id: device,
        updated_at: now_ts(),
    });
    let _guard = crate::account::credential_write_guard();
    let row = match operation().commit(code, || {
        crate::account::store_account_locked(db, "douyu", &merged, &account, secret.as_ref())
    }) {
        Ok(Some(row)) => row,
        Ok(None) => return Ok(qr_cancelled()),
        Err(err) => {
            operation().cancel(code);
            return Ok(qr_error(format!(
                "保存登录状态失败：{}",
                crate::account::safe_error_text(&err)
            )));
        }
    };
    remember_confirmed(code);
    crate::account::emit_account_refresh(app);
    tracing::info!(
        account = %row.account_name,
        uid = %row.uid,
        refreshable = has_refresh_token(db),
        "斗鱼扫码登录成功"
    );
    let info = crate::account::info_for_row(db, &row);
    let message = if info.refreshable {
        "登录成功，已启用 Cookie 自动续期".to_string()
    } else {
        "登录成功，但没有拿到长期凭证，自动续期不可用；可稍后重新扫码".to_string()
    };
    Ok(QrPoll {
        state: "confirmed".into(),
        message,
        expires_in: 0,
        credential: Some(info),
    })
}

fn merge_login_cookies(jar: &BTreeMap<String, String>) -> String {
    let mut extra = String::new();
    for (name, value) in jar {
        if name.eq_ignore_ascii_case("LTP0") {
            continue;
        }
        if !extra.is_empty() {
            extra.push_str("; ");
        }
        extra.push_str(name);
        extra.push('=');
        extra.push_str(value);
    }
    extra
}

fn credential_names(cookie: &str) -> Vec<String> {
    crate::credential::names(cookie)
}

fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    crate::credential::value(cookie, name)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn has_required_cookies(cookie: &str) -> bool {
    REQUIRED_COOKIES
        .iter()
        .all(|name| cookie_value(cookie, name).is_some())
}

fn existing_device(cookie: &str) -> Option<String> {
    DEVICE_COOKIES
        .iter()
        .find_map(|name| cookie_value(cookie, name))
}

fn is_device_cookie(name: &str) -> bool {
    DEVICE_COOKIES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

fn url_decode(raw: &str) -> String {
    let wrapped = format!("v={raw}");
    url::form_urlencoded::parse(wrapped.as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| raw.to_string())
}

fn profile_from_cookie(cookie: &str) -> Account {
    let uid = cookie_value(cookie, "acf_uid").unwrap_or_default();
    let name = cookie_value(cookie, "acf_nickname")
        .or_else(|| cookie_value(cookie, "acf_username"))
        .map(|name| url_decode(&name))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("斗鱼用户 {uid}"));
    Account {
        uid,
        name,
        avatar: None,
    }
}

enum Probe {
    Ok,
    Invalid,
    Transient,
}

fn classify_probe(status: StatusCode, body: &str) -> Probe {
    if status == StatusCode::UNAUTHORIZED {
        return Probe::Invalid;
    }
    if !status.is_success() {
        return Probe::Transient;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        // 风控页 / HTML 登录页没有 error 字段：不能当成确定失效，否则网络抖动会误踢登录态。
        return Probe::Transient;
    };
    match value_i64(&value, "error") {
        Some(0) => Probe::Ok,
        Some(-1 | 1) => Probe::Invalid,
        _ => Probe::Transient,
    }
}

async fn probe(cookie: &str) -> Result<Probe, AppError> {
    // 只读探针显式携带调用方 Cookie 快照，可按预算安全换线一次。
    let request = crate::platform::http::client()
        .get(PROBE)
        .headers(base_headers(MAIN_REFERER))
        .header(reqwest::header::COOKIE, cookie);
    let resp = execute_douyu(request, true).await?;
    let status = resp.status();
    let body = read_body_limited(resp, PROBE).await?;
    Ok(classify_probe(status, &String::from_utf8_lossy(&body)))
}

/// 校验用户粘贴的斗鱼 Cookie：必须能通过 follow/top3 探针，并尽量拿到昵称。
pub(crate) async fn validate_cookie(cookie: &str) -> Result<Account, AppError> {
    match probe(cookie).await? {
        Probe::Ok => Ok(profile_from_cookie(cookie)),
        Probe::Invalid => Err(AppError::User("斗鱼 Cookie 已失效或未登录".into())),
        Probe::Transient => Err(AppError::Platform {
            code: "douyu_upstream",
            message: "斗鱼接口暂时不可用，无法校验 Cookie，请稍后重试".into(),
        }),
    }
}

pub fn has_refresh_token(db: &Db) -> bool {
    db.credential_secret("douyu")
        .ok()
        .flatten()
        .is_some_and(|secret| !secret.refresh_token.trim().is_empty())
}

fn next_refresh_at(status: &RefreshStatus, updated_at: i64) -> i64 {
    match status.outcome.as_str() {
        "refreshed" | "fresh" => status.last_refreshed_at.max(updated_at) + REFRESH_EVERY,
        "failed" | "not_refreshable" => {
            status.checked_at
                + if status.key_stale {
                    RETRY_RESCAN
                } else {
                    RETRY_TRANSIENT
                }
        }
        _ => updated_at.max(status.last_refreshed_at) + REFRESH_EVERY,
    }
}

/// 到期续期之外，还有一个必须立即处理的场景：Cookie 在 3 天周期内先失效，
/// revalidate 已把账号标记为 expired。此时不能继续等 next_refresh_at，否则
/// 要再等满 3 天才会尝试用 LTP0 恢复。失败的续期仍按 6 小时/24 小时退避。
fn refresh_due(
    force: bool,
    expired: bool,
    before: &RefreshStatus,
    updated_at: i64,
    now: i64,
) -> bool {
    if force {
        return true;
    }
    if expired && before.outcome != "failed" {
        return true;
    }
    now >= next_refresh_at(before, updated_at)
}

fn refreshed_status(message: &str, last_refreshed_at: i64, key_stale: bool) -> RefreshStatus {
    RefreshStatus {
        checked_at: now_ts(),
        outcome: if key_stale { "failed" } else { "refreshed" }.into(),
        message: Some(message.to_string()),
        key_stale,
        last_refreshed_at,
    }
}

fn write_status(db: &Db, status: &RefreshStatus) {
    crate::account::save_refresh_status(db, "douyu", status);
}

/// 无长期凭证的手动 Cookie 只写一次 `not_refreshable` 占位；已有探活结论
/// （`fresh` / `failed` / `refreshed`）必须保留，不能被维护循环每轮覆盖。
fn record_not_refreshable_if_needed(db: &Db, row: &CredentialRow) -> bool {
    let _guard = crate::account::credential_write_guard();
    let Some(current_row) = db
        .credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|item| item.platform == "douyu"))
    else {
        return false;
    };
    if current_row.cookie != row.cookie || current_row.uid != row.uid {
        tracing::info!("斗鱼无长期凭证状态写入前发现凭据已更新，跳过");
        return false;
    }
    let current = crate::account::load_refresh_status(db, "douyu");
    if current.outcome != "never" {
        return false;
    }
    let status = RefreshStatus {
        checked_at: now_ts(),
        outcome: "not_refreshable".into(),
        message: Some("当前 Cookie 没有长期凭证，无法自动续期；请扫码登录".into()),
        key_stale: false,
        last_refreshed_at: 0,
    };
    write_status(db, &status);
    true
}

fn notify_expired(app: &AppHandle, account_name: &str) {
    let notice = AppNotice {
        kind: "credential_expired".into(),
        room_id: String::new(),
        host_name: account_name.to_string(),
        detail: Some("douyu".into()),
        suppress: false,
        ..Default::default()
    };
    if let Err(err) = app.emit(crate::recorder::EVENT_APP_NOTICE, notice) {
        tracing::warn!(error = %err, "斗鱼登录失效通知发送失败");
    }
}

/// 当前内存里的斗鱼 Cookie 是否仍是这次续期/复验读到的同一份。
///
/// 必须在持有 `credential_write_guard()` 时调用。扫码、粘贴 Cookie、退出登录
/// 都会在写锁内替换内存凭据；只比较数据库行会在“更新中”把新凭据误标成过期。
fn cookie_is_current(row: &CredentialRow) -> bool {
    crate::credential::get("douyu").as_deref() == Some(row.cookie.as_str())
}

/// 标记过期。调用方必须已持有 `credential_write_guard()`。
/// 登录态恢复后，让正在录制的房间按新权限重检画质。
///
/// 包括未先标过期的静默恢复；正常 token 轮换不触发。
fn recheck_recording(app: &AppHandle, reason: &'static str) {
    if let Some(state) = app.try_state::<crate::state::AppState>() {
        state
            .recorder
            .recheck_all_quality(app, state.broker.clone(), "douyu", reason);
    }
}

fn mark_expired_locked(db: &Db, app: &AppHandle, row: &CredentialRow) -> bool {
    if !crate::account::mark_expired_once_locked(db, "douyu", row) {
        return false;
    }
    crate::account::clear_platform_stream_cache(app, "douyu");
    crate::account::emit_account_refresh(app);
    notify_expired(app, &row.account_name);
    true
}

fn merge_refreshed_cookie(base: &str, jar: &BTreeMap<String, String>, keep_device: bool) -> String {
    let mut extra = String::new();
    for (name, value) in jar {
        if name.eq_ignore_ascii_case("LTP0") {
            continue;
        }
        if keep_device && is_device_cookie(name) {
            continue;
        }
        if !extra.is_empty() {
            extra.push_str("; ");
        }
        extra.push_str(name);
        extra.push('=');
        extra.push_str(value);
    }
    let merged = crate::credential::merge(base, &extra);
    crate::credential::without(&merged, "LTP0")
}

/// safeAuth 只带 LTP0（以及配套设备号）换票；返回探针结果与本次响应累积的 Cookie。
///
/// 只有代理阻断会以 Err 返回且不写失败状态；普通网络/响应中断沿用原有临时失败退避。
async fn safe_auth(
    ltp0: &str,
    device: &str,
) -> Result<(Probe, StatusCode, BTreeMap<String, String>), AppError> {
    let mut jar = BTreeMap::new();
    jar.insert("LTP0".to_string(), ltp0.to_string());
    if !device.trim().is_empty() {
        jar.insert("dy_did".to_string(), device.to_string());
    }
    let url = format!(
        "{SAFE_AUTH}?client_id=1&t={}&_={}&callback=cb",
        now_ms(),
        now_ms()
    );
    let Ok(url) = Url::parse(&url) else {
        return Ok((Probe::Transient, StatusCode::BAD_GATEWAY, jar));
    };
    let (status, final_url, _, body) = match follow_chain(url, &mut jar, FOLLOW_REFERER).await {
        Ok(value) => value,
        Err(err) if crate::account::error_is_proxy_blocked(&err) => return Err(err),
        Err(_) => return Ok((Probe::Transient, StatusCode::BAD_GATEWAY, jar)),
    };
    if status != StatusCode::OK {
        let probe = if status == StatusCode::UNAUTHORIZED {
            Probe::Invalid
        } else {
            Probe::Transient
        };
        return Ok((probe, status, jar));
    }
    let merged = merge_refreshed_cookie("", &jar, false);
    if has_required_cookies(&merged) {
        // 换票链自己有结果后再打一次业务探针，避免把风控页/登录页当成成功。
        let probe = match probe(&merged).await {
            Ok(probe) => probe,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => return Err(err),
            Err(_) => Probe::Transient,
        };
        return Ok((probe, status, jar));
    }
    let lower = body.to_ascii_lowercase();
    let probe = if final_url.as_str().contains("/login")
        || lower.contains("未登录")
        || lower.contains("请登录")
        || lower.contains("not login")
    {
        Probe::Invalid
    } else {
        Probe::Transient
    };
    Ok((probe, status, jar))
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshOutcome {
    NoCredential,
    NotRefreshable,
    Refreshed,
    Invalid,
    Transient,
    Discarded,
}

/// 短 Cookie 探活失败后的处置：有长期凭证先静默续期，否则才标记过期并告警。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortCookieAction {
    SilentRefresh,
    MarkExpired,
}

fn short_cookie_action(has_refresh_credential: bool) -> ShortCookieAction {
    if has_refresh_credential {
        ShortCookieAction::SilentRefresh
    } else {
        ShortCookieAction::MarkExpired
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SilentRefreshOutcome {
    KeptOk,
    MarkExpired,
    KeepForRetry,
}

fn silent_refresh_outcome(outcome: &RefreshOutcome) -> SilentRefreshOutcome {
    match outcome {
        RefreshOutcome::Refreshed => SilentRefreshOutcome::KeptOk,
        RefreshOutcome::Invalid => SilentRefreshOutcome::MarkExpired,
        _ => SilentRefreshOutcome::KeepForRetry,
    }
}

/// 返回 Err 仅表示被代理阻断、本轮未写任何续期状态；恢复后由维护循环合并补查。
async fn refresh_once(
    db: &Db,
    app: &AppHandle,
    force: bool,
    rejected: Option<u64>,
) -> Result<RefreshOutcome, AppError> {
    let Some(row) = db
        .credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.platform == "douyu"))
    else {
        return Ok(RefreshOutcome::NoCredential);
    };
    let Some(secret) = db.credential_secret("douyu").ok().flatten() else {
        // 手动 Cookie 每次维护循环都会走到这里；只写一次占位状态，
        // 且绝不覆盖 revalidate 已写入的 fresh/failed 探活结论。
        record_not_refreshable_if_needed(db, &row);
        return Ok(RefreshOutcome::NotRefreshable);
    };
    if secret.refresh_token.trim().is_empty() {
        return Ok(RefreshOutcome::NotRefreshable);
    }
    let before = crate::account::load_refresh_status(db, "douyu");
    if rejected.is_some_and(|expected| expected != crate::credential::generation("douyu")) {
        return Ok(RefreshOutcome::Discarded);
    }
    if !refresh_due(
        force,
        rejected.is_some() || row.status == "expired" || crate::credential::is_suspended("douyu"),
        &before,
        row.updated_at,
        now_ts(),
    ) {
        return Ok(RefreshOutcome::Discarded);
    }

    let _guard = REFRESH_LOCK.lock().await;
    // 等锁期间用户可能重新扫码/删除，或上一轮续期已完成；锁内重读凭据、LTP0 与续期状态。
    let Some(row) = db
        .credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.platform == "douyu"))
    else {
        return Ok(RefreshOutcome::NoCredential);
    };
    let Some(secret) = db.credential_secret("douyu").ok().flatten() else {
        return Ok(RefreshOutcome::NotRefreshable);
    };
    let ltp0 = secret.refresh_token.clone();
    if ltp0.trim().is_empty() {
        return Ok(RefreshOutcome::NotRefreshable);
    }
    let before = crate::account::load_refresh_status(db, "douyu");
    if rejected.is_some_and(|expected| expected != crate::credential::generation("douyu")) {
        return Ok(RefreshOutcome::Discarded);
    }
    if !refresh_due(
        force,
        rejected.is_some() || row.status == "expired" || crate::credential::is_suspended("douyu"),
        &before,
        row.updated_at,
        now_ts(),
    ) {
        return Ok(RefreshOutcome::Discarded);
    }

    let (probe_result, chain_status, jar) = safe_auth(&ltp0, &secret.device_id).await?;
    match probe_result {
        Probe::Ok => {}
        Probe::Invalid => {
            let guard = crate::account::credential_write_guard();
            if !cookie_is_current(&row) {
                drop(guard);
                tracing::info!("斗鱼续期失败期间 Cookie 已更新，丢弃本次结果");
                return Ok(RefreshOutcome::Discarded);
            }
            let status = RefreshStatus {
                checked_at: now_ts(),
                outcome: "failed".into(),
                message: Some("斗鱼长期凭证已失效，请重新扫码登录".into()),
                key_stale: true,
                last_refreshed_at: before.last_refreshed_at,
            };
            write_status(db, &status);
            mark_expired_locked(db, app, &row);
            drop(guard);
            return Ok(RefreshOutcome::Invalid);
        }
        Probe::Transient => {
            let guard = crate::account::credential_write_guard();
            if !cookie_is_current(&row) {
                drop(guard);
                tracing::info!("斗鱼续期失败期间 Cookie 已更新，丢弃本次结果");
                return Ok(RefreshOutcome::Discarded);
            }
            let status = RefreshStatus {
                checked_at: now_ts(),
                outcome: "failed".into(),
                message: Some("斗鱼续期临时失败，稍后自动重试".into()),
                key_stale: false,
                last_refreshed_at: before.last_refreshed_at,
            };
            write_status(db, &status);
            drop(guard);
            return Ok(RefreshOutcome::Transient);
        }
    }
    if chain_status != StatusCode::OK {
        return Ok(RefreshOutcome::Transient);
    }

    let keep_device = existing_device(&row.cookie).is_some();
    let merged = merge_refreshed_cookie(&row.cookie, &jar, keep_device);
    if !has_required_cookies(&merged) {
        let guard = crate::account::credential_write_guard();
        if !cookie_is_current(&row) {
            drop(guard);
            tracing::info!("斗鱼续期结果不完整期间 Cookie 已更新，丢弃本次结果");
            return Ok(RefreshOutcome::Discarded);
        }
        let status = RefreshStatus {
            checked_at: now_ts(),
            outcome: "failed".into(),
            message: Some("斗鱼续期没有返回完整登录 Cookie，稍后自动重试".into()),
            key_stale: false,
            last_refreshed_at: before.last_refreshed_at,
        };
        write_status(db, &status);
        drop(guard);
        return Ok(RefreshOutcome::Transient);
    }

    // 写回前在同一把写锁内复核 Cookie 与 LTP0：用户可能在 safeAuth 的几秒里
    // 重新扫码/粘贴/退出，晚到的续期结果绝不能覆盖新凭据。
    let was_expired = row.status == "expired" || crate::credential::is_suspended("douyu");
    let now = now_ts();
    let merged_for_save = merged.clone();
    {
        let _guard = crate::account::credential_write_guard();
        if !cookie_is_current(&row) {
            tracing::info!("斗鱼续期期间 Cookie 已更新，丢弃本轮结果");
            return Ok(RefreshOutcome::Discarded);
        }
        let current_ltp0 = db
            .credential_secret("douyu")
            .ok()
            .flatten()
            .map(|secret| secret.refresh_token)
            .unwrap_or_default();
        if current_ltp0 != ltp0 {
            tracing::warn!("斗鱼续期期间长期凭证已变化，丢弃本次结果");
            return Ok(RefreshOutcome::Discarded);
        }
        let updated = CredentialRow {
            cookie: merged_for_save,
            status: "ok".into(),
            updated_at: now,
            ..row
        };
        let next_device = (!keep_device).then(|| existing_device(&merged)).flatten();
        let result = if let Some(device) = next_device {
            db.save_login(
                &updated,
                Some(&CredentialSecretRow {
                    platform: "douyu".into(),
                    refresh_token: ltp0.clone(),
                    device_id: device,
                    updated_at: now,
                }),
            )
        } else {
            db.save_credential(&updated)
        };
        if let Err(err) = result {
            tracing::warn!(error = %err, "保存斗鱼续期 Cookie 失败");
            return Ok(RefreshOutcome::Transient);
        }
        crate::credential::set("douyu", &merged);
        if was_expired {
            crate::credential::set_status("douyu", "ok");
        }
        write_status(db, &refreshed_status("已自动续期", now, false));
    }
    crate::account::clear_platform_stream_cache(app, "douyu");
    crate::account::emit_account_refresh(app);
    tracing::info!("斗鱼 Cookie 自动续期完成");
    if was_expired || rejected.is_some() {
        recheck_recording(app, "douyu_refreshed");
    }
    Ok(RefreshOutcome::Refreshed)
}

/// 设置页「立即检查」：强制走一遍续期链路；手动 Cookie（无 LTP0）执行一次真实探活复验。
pub async fn refresh_now(db: &Db, app: &AppHandle) -> Result<RefreshStatus, AppError> {
    let has_credential = db
        .credentials()
        .map(|rows| rows.iter().any(|row| row.platform == "douyu"))
        .unwrap_or(false);
    if !has_credential {
        return Err(AppError::User("尚未登录斗鱼".into()));
    }
    let outcome = refresh_once(db, app, true, None).await?;
    if outcome == RefreshOutcome::NoCredential {
        return Err(AppError::User("尚未登录斗鱼".into()));
    }
    if outcome == RefreshOutcome::NotRefreshable {
        revalidate_inner(db, app, true).await?;
    }
    Ok(crate::account::load_refresh_status(db, "douyu"))
}

/// 运行中定期复验斗鱼登录态：没有 LTP0 的手动 Cookie 也能被发现失效。
/// 仅因代理阻断时暂停等待恢复，再合并补查一次，不补发停顿期间每一轮。
pub async fn revalidate(db: &Db, app: &AppHandle) {
    loop {
        match revalidate_inner(db, app, false).await {
            Ok(()) => break,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                tracing::warn!(
                    platform = "douyu",
                    code = err.code(),
                    "斗鱼复验因代理不可用暂停，等待恢复后合并补查"
                );
                crate::account::wait_for_account_route("douyu", PROBE).await;
            }
            Err(err) => {
                tracing::warn!(
                    platform = "douyu",
                    code = err.code(),
                    "斗鱼复验请求中断，保留原状态"
                );
                break;
            }
        }
    }
}

/// 不能核实当前会话时将错误交给调用方，代理阻断由维护循环另行等待。
pub(crate) async fn revalidate_inner(
    db: &Db,
    app: &AppHandle,
    force: bool,
) -> Result<(), AppError> {
    let generation = crate::credential::generation("douyu");
    let Some(row) = db
        .credentials()?
        .into_iter()
        .find(|row| row.platform == "douyu")
    else {
        return Ok(());
    };
    let status = crate::account::load_refresh_status(db, "douyu");
    if !force && status.checked_at > 0 && now_ts() - status.checked_at < 300 {
        return Ok(());
    }
    let probe = match probe(&row.cookie).await {
        Ok(probe) => probe,
        Err(err) if crate::account::error_is_proxy_blocked(&err) => {
            tracing::warn!(
                platform = "douyu",
                code = err.code(),
                "斗鱼登录态复验被代理阻断，保留原状态等待恢复"
            );
            return Err(err);
        }
        Err(err) => {
            tracing::warn!(
                platform = "douyu",
                code = err.code(),
                error = %crate::account::safe_error_text(&err),
                "斗鱼登录态复验请求中断，保留原状态"
            );
            return Err(err);
        }
    };
    match probe {
        Probe::Ok => {
            let recovered = {
                let _guard = crate::account::credential_write_guard();
                if !cookie_is_current(&row) {
                    tracing::info!("斗鱼复验期间 Cookie 已更新，丢弃本次恢复结果");
                    false
                } else {
                    let recovered =
                        row.status == "expired" || crate::credential::is_suspended("douyu");
                    if recovered {
                        if !db.update_credential_profile(
                            "douyu",
                            "ok",
                            &row.account_name,
                            row.avatar.as_deref(),
                            now_ts(),
                        )? {
                            return Ok(());
                        }
                        crate::credential::set_status("douyu", "ok");
                        crate::account::clear_platform_stream_cache(app, "douyu");
                        tracing::info!("斗鱼登录态复验通过");
                    }
                    if recovered
                        || (force && (status.outcome != "failed" || !has_refresh_token(db)))
                    {
                        let has_ltp0 = has_refresh_token(db);
                        let next_status = RefreshStatus {
                            checked_at: now_ts(),
                            outcome: "fresh".into(),
                            message: Some(
                                if has_ltp0 {
                                    "斗鱼登录态有效"
                                } else {
                                    "斗鱼登录态有效（手动 Cookie 不支持自动续期）"
                                }
                                .into(),
                            ),
                            key_stale: false,
                            last_refreshed_at: status.last_refreshed_at,
                        };
                        write_status(db, &next_status);
                        crate::account::emit_account_refresh(app);
                    }
                    recovered
                }
            };
            if recovered {
                // 过期期间开录会被按匿名封顶；恢复登录态后主动重检一次，
                // 否则要等断流才会回到账号可用的最高档。
                recheck_recording(app, "douyu_revalidated");
            }
        }
        Probe::Invalid => {
            let refreshable = has_refresh_token(db);
            match short_cookie_action(refreshable) {
                ShortCookieAction::SilentRefresh => {
                    {
                        let _guard = crate::account::credential_write_guard();
                        if !cookie_is_current(&row) {
                            tracing::info!("斗鱼复验期间 Cookie 已更新，丢弃本次静默续期");
                            return Ok(());
                        }
                    }
                    // 探活明确失效但仍有长期凭证：先静默续期；若代理阻断则保留原状态，
                    // 由外层恢复后合并补查，不能提前标记过期。
                    let refresh = refresh_once(db, app, false, Some(generation)).await;
                    if refresh.as_ref().map_or(true, |outcome| {
                        matches!(
                            silent_refresh_outcome(outcome),
                            SilentRefreshOutcome::KeepForRetry
                        )
                    }) {
                        crate::account::suspend_rejected(db, app, &row, generation);
                    }
                    let outcome = refresh?;
                    match silent_refresh_outcome(&outcome) {
                        SilentRefreshOutcome::KeptOk => tracing::info!(
                            platform = "douyu",
                            "斗鱼登录复验失败后静默续期完成，保持正常状态"
                        ),
                        SilentRefreshOutcome::MarkExpired => {
                            tracing::warn!(platform = "douyu", "斗鱼长期凭证已失效，已标记过期")
                        }
                        SilentRefreshOutcome::KeepForRetry => tracing::debug!(
                            platform = "douyu",
                            "斗鱼静默续期暂时失败，等待下一轮重试"
                        ),
                    }
                }
                ShortCookieAction::MarkExpired => {
                    let _guard = crate::account::credential_write_guard();
                    if !cookie_is_current(&row) {
                        return Ok(());
                    }
                    if mark_expired_locked(db, app, &row) {
                        tracing::warn!("斗鱼登录态已失效，已标记过期");
                    }
                    if force {
                        let next_status = RefreshStatus {
                            checked_at: now_ts(),
                            outcome: "failed".into(),
                            message: Some("斗鱼登录态已失效，请重新登录".into()),
                            key_stale: false,
                            last_refreshed_at: status.last_refreshed_at,
                        };
                        write_status(db, &next_status);
                        crate::account::emit_account_refresh(app);
                    }
                }
            }
        }
        Probe::Transient if force => return Err(crate::account::check_unavailable()),
        Probe::Transient => {}
    }
    Ok(())
}

/// 独立维护循环：不动 B 站的 refresh_loop，避免斗鱼失败影响 B 站续期节奏。
pub async fn maintenance_loop(db: std::sync::Arc<Db>, app: AppHandle) {
    let mut wait = Duration::from_secs(30);
    let mut retries = crate::account::SuspensionRetry::default();
    loop {
        let mut blocked = false;
        // 先探活：手动 Cookie 没有 LTP0，refresh_once 只会返回 not_refreshable，
        // 若先跑它会把 checked_at 刷新到当前，导致 revalidate 永远被 5 分钟闸门跳过。
        // 代理阻断时 revalidate 内部等待恢复并合并补查一次，随后再执行本轮续期检查。
        let retry = retries.wait("douyu", wait, &MAINTENANCE_WAKE).await;
        if retry.is_none() {
            revalidate(&db, &app).await;
            if crate::credential::is_suspended("douyu") {
                continue;
            }
        }
        // 仅本代暂挂任务提前换票。refresh_once 在换票锁内外复核代次，换号或已恢复即丢弃。
        match refresh_once(&db, &app, retry.is_some(), retry).await {
            Ok(_) => {}
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                tracing::warn!(
                    platform = "douyu",
                    code = err.code(),
                    "斗鱼续期因代理不可用暂停，等待恢复后合并补查"
                );
                blocked = true;
            }
            Err(err) => {
                tracing::warn!(
                    platform = "douyu",
                    code = err.code(),
                    "斗鱼续期请求中断，稍后重试"
                );
            }
        }
        if blocked {
            // 等待路线恢复后立即重跑一次完整维护（合并补查），不补发停顿期间的多轮。
            crate::account::wait_for_account_route("douyu", PROBE).await;
            wait = Duration::ZERO;
            continue;
        }
        wait = Duration::from_secs(30 * 60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_status(outcome: &str, checked_at: i64, last: i64) -> RefreshStatus {
        RefreshStatus {
            checked_at,
            outcome: outcome.into(),
            message: None,
            key_stale: false,
            last_refreshed_at: last,
        }
    }

    #[test]
    fn expired_credential_refreshes_before_the_three_day_cycle() {
        let fresh = probe_status("refreshed", 100, 100);
        assert!(refresh_due(false, true, &fresh, 100, 200));
        assert!(!refresh_due(false, false, &fresh, 100, 200));
    }

    #[test]
    fn failed_refresh_keeps_backoff_even_when_expired() {
        let mut failed = probe_status("failed", 100, 100);
        failed.key_stale = true;
        assert!(!refresh_due(false, true, &failed, 100, 200));
        assert!(refresh_due(true, true, &failed, 100, 200));
    }

    #[test]
    fn qr_code_validation_rejects_unsafe_input() {
        assert!(valid_code("abcd1234"));
        assert!(valid_code("A1_b-c9xY"));
        assert!(!valid_code("short"));
        assert!(!valid_code("has space 12345"));
        assert!(!valid_code("../../etc/passwd"));
        assert!(!valid_code(&"a".repeat(65)));
        assert!(!valid_code("中文中文中文中文"));
    }

    #[test]
    fn douyu_poll_codes_map_to_states() {
        assert_eq!(poll_state(-2), "pending");
        assert_eq!(poll_state(1), "scanned");
        assert_eq!(poll_state(0), "confirmed");
        assert_eq!(poll_state(-1), "expired");
        assert_eq!(poll_state(99), "error");
    }

    #[test]
    fn set_cookie_parsing_skips_attributes_and_empty_values() {
        assert_eq!(
            parse_set_cookie("acf_uid=42; Path=/; HttpOnly"),
            Some(("acf_uid".into(), "42".into()))
        );
        assert_eq!(parse_set_cookie("acf_uid=; Max-Age=0"), None);
        assert_eq!(parse_set_cookie("Path=/"), None);
    }

    #[test]
    fn required_cookie_fields_are_enforced() {
        let good =
            "acf_uid=1; acf_auth=a; acf_stk=b; acf_ltkid=c; acf_username=u; acf_biz=d; acf_ct=e";
        assert!(has_required_cookies(good));
        assert!(!has_required_cookies("acf_uid=1; acf_auth=a"));
    }

    #[test]
    fn device_cookie_detection_covers_three_names() {
        assert_eq!(existing_device("dy_did=d1").as_deref(), Some("d1"));
        assert_eq!(existing_device("acf_did=d2").as_deref(), Some("d2"));
        assert_eq!(existing_device("acf_devid=d3").as_deref(), Some("d3"));
        assert_eq!(existing_device("acf_uid=1"), None);
        assert!(is_device_cookie("dy_did"));
        assert!(!is_device_cookie("acf_uid"));
    }

    #[test]
    fn profile_uses_nickname_and_decodes_it() {
        let account =
            profile_from_cookie("acf_uid=42; acf_nickname=%E6%96%97%E9%B1%BC%E7%94%A8%E6%88%B7");
        assert_eq!(account.uid, "42");
        assert_eq!(account.name, "斗鱼用户");
    }

    #[test]
    fn refresh_schedule_starts_three_days_after_login_and_retries_six_hours() {
        let now = 1_000_000;
        assert_eq!(
            next_refresh_at(&probe_status("never", 0, 0), now),
            now + REFRESH_EVERY
        );
        assert_eq!(
            next_refresh_at(&probe_status("failed", now, 0), now),
            now + RETRY_TRANSIENT
        );
        let mut stale = probe_status("failed", now, 0);
        stale.key_stale = true;
        assert_eq!(next_refresh_at(&stale, now), now + RETRY_RESCAN);
        assert_eq!(
            next_refresh_at(&probe_status("refreshed", now, now), now),
            now + REFRESH_EVERY
        );
    }

    #[test]
    fn callback_must_stay_on_douyu_https() {
        assert!(resolve_callback(PASSPORT, "https://www.douyu.com/foo").is_ok());
        assert!(resolve_callback(PASSPORT, "https://douyu.com/foo").is_ok());
        assert!(resolve_callback(PASSPORT, "https://evil.com/foo").is_err());
        assert!(resolve_callback(PASSPORT, "http://www.douyu.com/foo").is_err());
        assert!(resolve_callback(PASSPORT, "//www.douyu.com/foo").is_ok());
    }

    #[test]
    fn probe_classification_does_not_treat_risk_pages_as_expired() {
        assert!(matches!(
            classify_probe(StatusCode::FORBIDDEN, ""),
            Probe::Transient
        ));
        assert!(matches!(
            classify_probe(StatusCode::OK, r#"{"error":429}"#),
            Probe::Transient
        ));
        assert!(matches!(
            classify_probe(StatusCode::OK, r#"{"error":-1}"#),
            Probe::Invalid
        ));
        assert!(matches!(
            classify_probe(StatusCode::OK, r#"{"error":0}"#),
            Probe::Ok
        ));
        assert!(matches!(
            classify_probe(StatusCode::OK, r#"{"error":1}"#),
            Probe::Invalid
        ));
        assert!(matches!(
            classify_probe(StatusCode::OK, "<html>risk</html>"),
            Probe::Transient
        ));
        assert!(matches!(
            classify_probe(StatusCode::INTERNAL_SERVER_ERROR, ""),
            Probe::Transient
        ));
    }

    #[test]
    fn confirmed_code_is_processed_only_once() {
        let code = "unit-test-confirm-code-0001";
        assert!(!already_confirmed(code));
        remember_confirmed(code);
        assert!(already_confirmed(code));
        // 重复写入不会产生第二条记录。
        remember_confirmed(code);
        let handled = QR_CONFIRMED.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(handled.iter().filter(|item| *item == code).count(), 1);
    }

    #[test]
    fn short_cookie_invalid_refreshes_silently_and_only_invalid_marks_expired() {
        assert_eq!(
            short_cookie_action(true),
            ShortCookieAction::SilentRefresh,
            "有 LTP0 时短 Cookie 校验失败不能先标过期"
        );
        assert_eq!(short_cookie_action(false), ShortCookieAction::MarkExpired);
        assert_eq!(
            silent_refresh_outcome(&RefreshOutcome::Refreshed),
            SilentRefreshOutcome::KeptOk
        );
        assert_eq!(
            silent_refresh_outcome(&RefreshOutcome::Transient),
            SilentRefreshOutcome::KeepForRetry,
            "瞬态网络失败保留当前状态等待重试"
        );
        assert_eq!(
            silent_refresh_outcome(&RefreshOutcome::Invalid),
            SilentRefreshOutcome::MarkExpired
        );
    }

    #[test]
    fn manual_cookie_maintenance_preserves_probe_status() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("omnirec.db")).unwrap();
        let row = CredentialRow {
            platform: "douyu".into(),
            account_id: String::new(),
            cookie: "acf_uid=1".into(),
            uid: "1".into(),
            account_name: "手动用户".into(),
            avatar: None,
            status: "ok".into(),
            updated_at: 0,
        };
        db.save_credential(&row).unwrap();
        for outcome in ["fresh", "failed"] {
            let status = probe_status(outcome, 1_700_000_000, 0);
            crate::account::save_refresh_status(&db, "douyu", &status);
            assert!(
                !record_not_refreshable_if_needed(&db, &row),
                "{outcome} 探活结论不应被 not_refreshable 覆盖"
            );
            let saved = crate::account::load_refresh_status(&db, "douyu");
            assert_eq!(saved.outcome, outcome);
            assert_eq!(saved.checked_at, 1_700_000_000);
        }
        crate::account::save_refresh_status(&db, "douyu", &RefreshStatus::default());
        assert!(record_not_refreshable_if_needed(&db, &row));
        assert_eq!(
            crate::account::load_refresh_status(&db, "douyu").outcome,
            "not_refreshable"
        );
    }

    #[test]
    fn cancelled_qr_poll_short_circuits_before_network_or_callback_chain() {
        let generation = operation().replace();
        let code = "unit-cancel-poll-code-0001";
        assert!(operation().set_ticket(generation, code));
        qr_cancel(code);
        assert!(!operation().owns(code));

        let poll = qr_poll_preflight(code).expect("取消后必须在发请求前直接短路");
        assert_eq!(poll.state, "expired");
        assert!(poll.message.contains("取消"), "{}", poll.message);
        assert!(poll.credential.is_none());

        // 源码顺序断言：入口 owns 检查在第一次 POLL 请求前；调用 follow_chain 前再次检查 owns。
        let source = include_str!("douyu_auth.rs");
        let region = source
            .split("fn qr_poll_preflight")
            .nth(1)
            .unwrap()
            .split("fn merge_login_cookies")
            .next()
            .unwrap();
        let first_owns = region
            .find("operation().owns(code)")
            .expect("入口缺少 owns 检查");
        let first_send = region.find("send_json(").expect("缺少 POLL 请求");
        assert!(
            first_owns < first_send,
            "取消扫码后不能在入口检查前继续发 POLL 请求"
        );
        let follow = region.find("follow_chain(").expect("缺少登录回调链调用");
        let before_follow = &region[..follow];
        let last_owns = before_follow
            .rfind("operation().owns(code)")
            .expect("调用回调链前缺少 owns 检查");
        assert!(last_owns < follow, "取消扫码后不能继续执行登录回调链");
        let body = region
            .split("pub async fn qr_poll")
            .nth(1)
            .expect("缺少 qr_poll");
        assert!(
            body.contains("qr_poll_preflight(code)"),
            "qr_poll 入口必须使用本地预检"
        );
    }

    #[test]
    fn uncertain_confirmation_stops_instead_of_auto_retrying() {
        let poll = qr_uncertain();
        assert_eq!(poll.state, "error");
        assert!(poll.message.contains("无法确认本次登录结果"));
        assert!(poll.credential.is_none());

        let source = include_str!("douyu_auth.rs");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        let compact: String = production
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            !production.contains(".send()"),
            "斗鱼账号请求必须统一走 P2H execute"
        );
        assert!(!production.contains("dy_client"));
        assert!(compact.contains("http::execute(\"douyu\",Purpose::Account"));
        assert!(production.contains("follow_chain(callback, &mut jar, MAIN_REFERER)"));
        let callback_region = production
            .split("let (final_status, final_url, _, _) = match follow_chain")
            .nth(1)
            .unwrap()
            .split("if !final_status.is_success()")
            .next()
            .unwrap();
        assert!(callback_region.contains("operation().cancel(code)"));
        assert!(callback_region.contains("qr_uncertain()"));
    }

    #[test]
    fn merge_refresh_keeps_existing_device_when_requested() {
        let jar = BTreeMap::from([
            ("acf_uid".to_string(), "1".to_string()),
            ("dy_did".to_string(), "new-device".to_string()),
            ("LTP0".to_string(), "secret".to_string()),
        ]);
        let merged = merge_refreshed_cookie("acf_uid=1; dy_did=old-device", &jar, true);
        assert!(merged.contains("dy_did=old-device"));
        assert!(!merged.contains("new-device"));
        assert!(!merged.contains("LTP0"));
    }
}
