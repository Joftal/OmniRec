//! 虎牙账号：扫码登录、Cookie 校验与自动续期。
//!
//! 虎牙网页登录态由一组 udb_* Cookie 组成。真正能续期的是长期凭证 udb_cred：
//! 1. 匿名设备 Cookie（udb_guiddata/__yamid_new/guid/sdid/udb_deviceid 等）先向
//!    udblgn.huya.com 申请二维码，再由客户端轮询扫码阶段；
//! 2. 扫码确认后，用服务端给的 loginTime/sign 请求 huyaCallback 换取登录 Cookie；
//! 3. checkLogin 验证 uid/昵称，udb_cred 单独加密存 credential_secret；
//! 4. 之后每 20 分钟 cookieExchange 轮换 Cookie，失败回退 credLogin；
//! 5. 每 6 小时 checkLogin 复验，失效才标记过期，避免网络抖动误踢登录态。
//!
//! 手动粘贴的 Cookie 如果没有 udb_cred，只能校验、不能自动续期；这条降级路径
//! 与斗鱼一致，不能拿旧设备的 udb_cred 去换新账号的票。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use omnirec_ipc::{AppNotice, QrPoll, QrTicket, RefreshStatus};
use rand::RngExt;
use reqwest::header::{HeaderMap, ORIGIN, REFERER, SET_COOKIE};
use reqwest::{Response, StatusCode};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::account::Account;
use crate::db::{now_ts, CredentialRow, CredentialSecretRow, Db};
use crate::error::AppError;
use crate::platform::PlatformError;
use crate::proxy::Purpose;

const QR_API: &str = "https://udblgn.huya.com/qrLgn";
const LOGIN_API: &str = "https://udblgn.huya.com/web";
const CALLBACK: &str = "https://l.huya.com/udb_web/udbport2.php?m=HuyaLogin&do=huyaCallback";
const CHECK_LOGIN: &str = "https://l.huya.com/udb_web/udbport2.php?m=HuyaLogin&do=checkLogin";
const MAIN_REFERER: &str = "https://www.huya.com/";
const APP_ID: &str = "5002";
const APP_VERSION: &str = "2.6";
const APP_SIGN: &str = "1ce3bf682483d03f146f58232ec10635";
const QR_TTL: i64 = 225;
const EXCHANGE_EVERY: i64 = 20 * 60;
const RETRY_TRANSIENT: i64 = 6 * 60 * 60;
const RETRY_RESCAN: i64 = 24 * 60 * 60;
const REVALIDATE_EVERY: i64 = 6 * 60 * 60;
const MAX_BODY: usize = 2 * 1024 * 1024;

/// 定时续期与手动检查共用一把锁，避免两个 cookieExchange 同时换票。
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 扫码确认后的落库只执行一次；重复轮询直接返回已登录。
static QR_CONFIRM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 已确认的二维码只保留少量，防止集合无限增长。
static QR_CONFIRMED: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
/// 内存里的复验时间。复用 DB 的 checked_at 会和 20 分钟轮换互相覆盖。
static REVALIDATED_AT: AtomicI64 = AtomicI64::new(0);
/// 新扫码或保存虎牙 Cookie 后立即唤醒保活循环，避免在未登录 30 分钟睡眠里干等。
pub(crate) static MAINTENANCE_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// 扫码会话代际：手动粘贴 Cookie、退登或重新开码时递增，阻止延迟确认覆盖新凭据或复活已删账号。
static QR_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct QrSession {
    jar: BTreeMap<String, String>,
    created_at: i64,
    generation: u64,
}

/// 二维码只活 225 秒；用 Vec 保存少量会话，读取时顺手清理过期项。
static QR_SESSIONS: Mutex<Vec<(String, QrSession)>> = Mutex::new(Vec::new());
/// 扫码已确认并取得设备/登录 Cookie、但只读 checkLogin 被网络中断时的待核实凭据。
static QR_PENDING_LOGINS: Mutex<Vec<(String, BTreeMap<String, String>)>> = Mutex::new(Vec::new());

fn store_pending_login(qr_id: &str, jar: &BTreeMap<String, String>) {
    let mut pending = QR_PENDING_LOGINS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if let Some((_, entry)) = pending.iter_mut().find(|(key, _)| key == qr_id) {
        *entry = jar.clone();
    } else {
        pending.push((qr_id.to_string(), jar.clone()));
        if pending.len() > 16 {
            pending.remove(0);
        }
    }
}

fn peek_pending_login(qr_id: &str) -> Option<BTreeMap<String, String>> {
    let pending = QR_PENDING_LOGINS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    pending
        .iter()
        .find(|(key, _)| key == qr_id)
        .map(|(_, jar)| jar.clone())
}

fn forget_pending_login(qr_id: &str) {
    let mut pending = QR_PENDING_LOGINS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    pending.retain(|(key, _)| key != qr_id);
}

/// 失效所有未完成的虎牙二维码会话（粘贴 Cookie / 退登 / 开启新一轮扫码时调用）。
pub fn invalidate_qr() {
    QR_GENERATION.fetch_add(1, Ordering::SeqCst);
    lock_sessions().clear();
    QR_PENDING_LOGINS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clear();
    if let Ok(mut confirmed) = QR_CONFIRMED.lock() {
        confirmed.clear();
    }
}

fn lock_sessions() -> std::sync::MutexGuard<'static, Vec<(String, QrSession)>> {
    QR_SESSIONS.lock().unwrap_or_else(|err| err.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|_| now_ts() * 1000)
}

/// 虎牙账号请求统一经 P2H 执行入口，显式保留 Origin/Referer/Cookie 头与最多 5 跳约束。
async fn execute_huya(
    request: reqwest::RequestBuilder,
    replay: bool,
) -> Result<Response, AppError> {
    crate::platform::http::execute(
        "huya",
        Purpose::Account,
        request.timeout(Duration::from_secs(15)),
        replay,
        5,
    )
    .await
    .map_err(AppError::from)
}

fn base_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ORIGIN, "https://www.huya.com".parse().expect("固定 Origin"));
    headers.insert(REFERER, MAIN_REFERER.parse().expect("固定 Referer"));
    headers
}

fn upstream(message: impl Into<String>) -> AppError {
    AppError::Platform {
        code: "huya_upstream",
        message: message.into(),
    }
}

fn user(message: impl Into<String>) -> AppError {
    AppError::User(message.into())
}

fn random_hex(len: usize, upper: bool) -> String {
    let mut raw = String::new();
    while raw.len() < len {
        raw.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    raw.truncate(len);
    if upper {
        raw.to_uppercase()
    } else {
        raw
    }
}

fn random_digits(len: usize) -> String {
    let mut rng = rand::rng();
    (0..len)
        .map(|_| char::from(b'0' + rng.random_range(0..10)))
        .collect()
}

/// 官方网页会用这组匿名 Cookie 把二维码绑定到「同一台设备」。
/// 实测只给前 5 个时 tryQrLogin 会直接返回 stage=6，补上 deviceid/appid/passdata 才正常。
fn new_device_jar() -> BTreeMap<String, String> {
    let guid = random_hex(32, false);
    let mut jar = BTreeMap::new();
    jar.insert("udb_guiddata".into(), guid.clone());
    jar.insert("__yamid_new".into(), random_hex(32, true));
    jar.insert("guid".into(), guid);
    jar.insert("sdid".into(), format!("csid_{}", random_hex(32, false)));
    jar.insert("PHPSESSID".into(), random_hex(26, false));
    jar.insert(
        "udb_deviceid".into(),
        format!("w_{}{}", now_ms(), random_digits(6)),
    );
    jar.insert("udb_appid".into(), APP_ID.into());
    jar.insert("udb_passdata".into(), "3".into());
    jar
}

fn parse_cookie(raw: &str) -> BTreeMap<String, String> {
    let mut jar = BTreeMap::new();
    for part in raw.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        jar.insert(name.to_string(), value.trim().to_string());
    }
    jar
}

fn jar_cookie(jar: &BTreeMap<String, String>) -> String {
    jar.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    parse_cookie(cookie)
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
}

fn absorb_cookies(headers: &HeaderMap, jar: &mut BTreeMap<String, String>) -> bool {
    let mut changed = false;
    for value in headers.get_all(SET_COOKIE) {
        let raw = value.to_str().unwrap_or("");
        let first = raw.split(';').next().unwrap_or("");
        let Some((name, val)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.is_empty() {
            continue;
        }
        let expired = val.is_empty() || raw.to_ascii_lowercase().contains("max-age=0");
        if expired {
            if jar.remove(name).is_some() {
                changed = true;
            }
            continue;
        }
        if jar.get(name).map(String::as_str) != Some(val) {
            jar.insert(name.to_string(), val.to_string());
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
fn merge_cookie(base: &str, extra: &BTreeMap<String, String>) -> String {
    let mut jar = parse_cookie(base);
    for (name, value) in extra {
        jar.insert(name.clone(), value.clone());
    }
    jar_cookie(&jar)
}

fn has_login_cookie(cookie: &str) -> bool {
    cookie_value(cookie, "udb_uid").is_some() && cookie_value(cookie, "udb_biztoken").is_some()
}

fn sdid_of(cookie: &str) -> String {
    cookie_value(cookie, "sdid").unwrap_or_default()
}

/// 读取响应体，但绝不一次性把远端内容全读进内存。
/// 超限仍按平台上游错误展示；读体中途断流保留 P2H 的网络/解析阶段错误，不冒充登录失效。
#[cfg(test)]
fn safe_http_error(err: reqwest::Error) -> reqwest::Error {
    err.without_url()
}

async fn read_body_limited(resp: Response, url: &str, what: &str) -> Result<Vec<u8>, AppError> {
    crate::platform::http::read_body_capped_limit(resp, url, MAX_BODY)
        .await
        .map_err(|err| match err {
            PlatformError::Parse(message) if message.contains("响应体超过上限") => {
                upstream(format!("{what}过大"))
            }
            other => AppError::from(other),
        })
}

async fn response_json(resp: Response, url: &str) -> Result<Value, AppError> {
    let status = resp.status();
    let bytes = read_body_limited(resp, url, "虎牙接口返回内容").await?;
    if !status.is_success() {
        return Err(upstream(format!("虎牙接口返回 HTTP {status}")));
    }
    let text = String::from_utf8(bytes).map_err(|_| upstream("虎牙接口响应不是有效 UTF-8"))?;
    serde_json::from_str(&text).map_err(|err| {
        // 不打印 body：扫码/换票响应可能带 biztoken，日志里只保留长度。
        tracing::warn!(error = %err, bytes = text.len(), "虎牙响应解析失败");
        upstream("虎牙接口响应解析失败")
    })
}

fn return_code(value: &Value) -> i64 {
    value
        .get("returnCode")
        .or_else(|| value.get("return_code"))
        .and_then(|v| v.as_i64())
        .unwrap_or(-1)
}

fn message_of(value: &Value) -> String {
    value
        .get("description")
        .or_else(|| value.get("message"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("虎牙接口返回错误")
        .to_string()
}

fn data_of(value: &Value) -> &Value {
    value.get("data").unwrap_or(&Value::Null)
}

fn value_i64(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn value_str(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn value_bool(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn page_encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

fn behavior() -> String {
    let raw = json!({
        "furl": MAIN_REFERER,
        "curl": MAIN_REFERER,
        "user_action": [],
    })
    .to_string();
    page_encode(&raw)
}

fn qr_context(jar: &BTreeMap<String, String>) -> String {
    format!(
        "WB-{}-{}-{}",
        jar.get("udb_guiddata").cloned().unwrap_or_default(),
        jar.get("__yamid_new").cloned().unwrap_or_default(),
        jar.get("guid").cloned().unwrap_or_default(),
    )
}

fn request_body(jar: &BTreeMap<String, String>, uri: &str, data: Value) -> Value {
    json!({
        "uri": uri,
        "version": APP_VERSION,
        "context": qr_context(jar),
        "appId": APP_ID,
        "appSign": APP_SIGN,
        "authId": "",
        "sdid": jar.get("sdid").cloned().unwrap_or_default(),
        "lcid": "2052",
        "byPass": "3",
        "requestId": random_digits(8),
        "data": data,
    })
}

async fn post_huya(
    url: &str,
    body: &Value,
    cookie: &str,
    replay: bool,
) -> Result<(BTreeMap<String, String>, Value), AppError> {
    let request = crate::platform::http::client()
        .post(url)
        .headers(base_headers())
        .header(reqwest::header::COOKIE, cookie)
        .json(body);
    let resp = execute_huya(request, replay).await.inspect_err(|err| {
        tracing::warn!(
            platform = "huya",
            code = err.code(),
            error = %crate::account::safe_error_text(err),
            "请求虎牙接口失败"
        );
    })?;
    let mut jar = BTreeMap::new();
    absorb_cookies(resp.headers(), &mut jar);
    let value = response_json(resp, url).await?;
    Ok((jar, value))
}

async fn get_huya(
    url: &str,
    cookie: &str,
    replay: bool,
) -> Result<(BTreeMap<String, String>, String, StatusCode), AppError> {
    let request = crate::platform::http::client()
        .get(url)
        .headers(base_headers())
        .header(reqwest::header::COOKIE, cookie);
    let resp = execute_huya(request, replay).await.inspect_err(|err| {
        tracing::warn!(
            platform = "huya",
            code = err.code(),
            error = %crate::account::safe_error_text(err),
            "请求虎牙接口失败"
        );
    })?;
    let status = resp.status();
    let mut jar = BTreeMap::new();
    absorb_cookies(resp.headers(), &mut jar);
    let bytes = read_body_limited(resp, url, "虎牙响应").await?;
    let text = String::from_utf8(bytes).map_err(|_| upstream("虎牙接口响应不是有效 UTF-8"))?;
    Ok((jar, text, status))
}

async fn fetch_qr_id(
    jar: &BTreeMap<String, String>,
) -> Result<(String, BTreeMap<String, String>), AppError> {
    let body = request_body(
        jar,
        "70001",
        json!({
            "behavior": behavior(),
            "type": "",
            "domainList": "",
            "page": page_encode(MAIN_REFERER),
        }),
    );
    let (extra, value) =
        post_huya(&format!("{QR_API}/getQrId"), &body, &jar_cookie(jar), true).await?;
    if return_code(&value) != 0 {
        return Err(upstream(format!(
            "生成虎牙二维码失败：{}",
            message_of(&value)
        )));
    }
    let qr_id = value_str(data_of(&value), "qrId");
    if qr_id.is_empty() {
        return Err(upstream("虎牙二维码响应缺少 qrId"));
    }
    Ok((qr_id, extra))
}

async fn fetch_qr_png(qr_id: &str, jar: &BTreeMap<String, String>) -> Result<Vec<u8>, AppError> {
    let url = format!("{QR_API}/getQrImg?k={}&appId={APP_ID}", page_encode(qr_id));
    let request = crate::platform::http::client()
        .get(&url)
        .headers(base_headers())
        .header(reqwest::header::COOKIE, jar_cookie(jar));
    let resp = execute_huya(request, true).await.inspect_err(|err| {
        tracing::warn!(
            platform = "huya",
            code = err.code(),
            error = %crate::account::safe_error_text(err),
            "下载虎牙二维码失败"
        );
    })?;
    let status = resp.status();
    let bytes = read_body_limited(resp, &url, "虎牙二维码图片").await?;
    if !status.is_success() || bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(upstream("虎牙二维码图片格式异常"));
    }
    Ok(bytes)
}

fn qr_svg(png: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128"><image width="128" height="128" href="data:image/png;base64,{encoded}"/></svg>"#
    )
}

/// 生成虎牙二维码。设备 Cookie 完全由客户端生成，不需要先打开网页。
pub async fn qr_start() -> Result<QrTicket, AppError> {
    let generation = {
        let _guard = crate::account::credential_write_guard();
        crate::account::begin_login_operation_locked("huya");
        QR_GENERATION.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    };
    let mut jar = new_device_jar();
    let (qr_id, extra) = fetch_qr_id(&jar).await?;
    for (name, value) in extra {
        jar.insert(name, value);
    }
    let png = fetch_qr_png(&qr_id, &jar).await?;
    let expires_in = QR_TTL;
    {
        let mut sessions = lock_sessions();
        if QR_GENERATION.load(Ordering::SeqCst) == generation {
            let cutoff = now_ts() - 10 * 60;
            sessions.retain(|(_, session)| session.created_at >= cutoff);
            sessions.push((
                qr_id.clone(),
                QrSession {
                    jar,
                    created_at: now_ts(),
                    generation,
                },
            ));
            if sessions.len() > 16 {
                let drop = sessions.len() - 16;
                sessions.drain(0..drop);
            }
        }
    }
    tracing::info!(expires_in, "虎牙扫码二维码已生成");
    Ok(QrTicket {
        qrcode_key: qr_id,
        url: MAIN_REFERER.into(),
        svg: qr_svg(&png),
        expires_in,
    })
}

fn qr_state(state: &str, message: impl Into<String>, expires_in: i64) -> QrPoll {
    QrPoll {
        state: state.into(),
        message: message.into(),
        expires_in,
        credential: None,
    }
}

fn update_session(qr_id: &str, extra: &BTreeMap<String, String>) {
    let mut sessions = lock_sessions();
    if let Some((_, session)) = sessions.iter_mut().find(|(key, _)| key == qr_id) {
        for (name, value) in extra {
            session.jar.insert(name.clone(), value.clone());
        }
    }
}

fn peek_session(qr_id: &str) -> Option<QrSession> {
    let sessions = lock_sessions();
    sessions
        .iter()
        .find(|(key, _)| key == qr_id)
        .map(|(_, session)| QrSession {
            jar: session.jar.clone(),
            created_at: session.created_at,
            generation: session.generation,
        })
}

fn is_confirmed(qr_id: &str) -> bool {
    let confirmed = QR_CONFIRMED.lock().unwrap_or_else(|err| err.into_inner());
    confirmed.iter().any(|key| key == qr_id)
}

fn remember_confirmed(qr_id: &str) {
    let mut confirmed = QR_CONFIRMED.lock().unwrap_or_else(|err| err.into_inner());
    confirmed.push_back(qr_id.to_string());
    while confirmed.len() > 32 {
        confirmed.pop_front();
    }
}

fn expire_session(qr_id: &str) {
    let mut sessions = lock_sessions();
    sessions.retain(|(key, _)| key != qr_id);
    forget_pending_login(qr_id);
}

/// 用户关闭/刷新扫码面板时立即释放内存里的设备 Cookie 与轮询状态。
/// 幂等且不访问网络；已确认的登录结果仍由 QR_CONFIRMED 保留，供重复轮询读取。
pub fn qr_cancel(qr_id: &str) {
    if qr_id.trim().is_empty() {
        return;
    }
    expire_session(qr_id);
}

/// 轮询扫码状态；成功时完成换票、校验、落库，返回 CredentialInfo。
pub async fn qr_poll(db: &Db, app: &AppHandle, qr_id: &str) -> Result<QrPoll, AppError> {
    if is_confirmed(qr_id) {
        return Ok(QrPoll {
            state: "confirmed".into(),
            message: "虎牙登录成功".into(),
            expires_in: 0,
            credential: credential_info(db, "huya"),
        });
    }
    let Some(session) = peek_session(qr_id) else {
        return Ok(qr_state("expired", "二维码已失效，请刷新", 0));
    };
    let elapsed = now_ts() - session.created_at;
    if elapsed > QR_TTL + 15 {
        expire_session(qr_id);
        return Ok(qr_state("expired", "二维码已过期，请刷新", 0));
    }
    // 已取得登录 Cookie、只差 checkLogin 核实的本次操作：恢复后直接继续核实，
    // 不重新轮询、不再次提交换票或回调。
    if let Some(pending_jar) = peek_pending_login(qr_id) {
        let _confirm = QR_CONFIRM_LOCK.lock().await;
        if is_confirmed(qr_id) {
            return Ok(QrPoll {
                state: "confirmed".into(),
                message: "虎牙登录成功".into(),
                expires_in: 0,
                credential: credential_info(db, "huya"),
            });
        }
        if peek_session(qr_id).is_none() {
            forget_pending_login(qr_id);
            return Ok(qr_state("expired", "二维码已取消，请刷新", 0));
        }
        return finish_login(db, app, qr_id, pending_jar, "resume").await;
    }
    let body = request_body(
        &session.jar,
        "70003",
        json!({
            "qrId": qr_id,
            "remember": "1",
            "domainList": "",
            "behavior": behavior(),
            "page": page_encode(MAIN_REFERER),
        }),
    );
    // 扫码轮询一次一查：禁止透明重放，网络/代理失败保留会话由前端恢复后沿用原码。
    let (extra, value) = post_huya(
        &format!("{QR_API}/tryQrLogin"),
        &body,
        &jar_cookie(&session.jar),
        false,
    )
    .await?;
    if !extra.is_empty() {
        update_session(qr_id, &extra);
    }
    if return_code(&value) != 0 {
        let message = message_of(&value);
        return Ok(qr_state("error", message, 0));
    }
    let stage = value_i64(data_of(&value), "stage");
    let remaining = (QR_TTL - elapsed).max(0);
    match stage {
        0 | 4 => Ok(qr_state("pending", "等待扫码", remaining)),
        1 | 10 => Ok(qr_state("scanned", "已扫码，请在手机上确认登录", remaining)),
        5 => {
            expire_session(qr_id);
            Ok(qr_state("expired", "二维码已过期，请刷新", 0))
        }
        6 => {
            expire_session(qr_id);
            Ok(qr_state("expired", "二维码已失效，请刷新", 0))
        }
        7 => {
            expire_session(qr_id);
            Ok(qr_state("expired", "已取消登录授权", 0))
        }
        8 => Ok(qr_state("error", "扫码账号异常，请更换账号后重试", 0)),
        2 | 3 => {
            // 请求期间用户可能已经关闭/刷新面板；取消后不要再换票落库。
            if peek_session(qr_id).is_none() {
                return Ok(qr_state("expired", "二维码已取消，请刷新", 0));
            }
            let mut jar = session.jar.clone();
            for (name, value) in extra {
                jar.insert(name, value);
            }
            let poll = confirm_login(db, app, qr_id, &jar, data_of(&value)).await?;
            Ok(poll)
        }
        other => Ok(qr_state(
            "error",
            format!("扫码登录失败（stage={other}）"),
            0,
        )),
    }
}

async fn confirm_login(
    db: &Db,
    app: &AppHandle,
    qr_id: &str,
    jar: &BTreeMap<String, String>,
    data: &Value,
) -> Result<QrPoll, AppError> {
    let _guard = QR_CONFIRM_LOCK.lock().await;
    if is_confirmed(qr_id) {
        return Ok(QrPoll {
            state: "confirmed".into(),
            message: "虎牙登录成功".into(),
            expires_in: 0,
            credential: credential_info(db, "huya"),
        });
    }
    let login_time = value_str(data, "loginTime");
    let sign = value_str(data, "sign");
    let mut jar = jar.clone();
    if login_time.is_empty() || sign.is_empty() {
        // 真机扫码常见分支：虎牙返回 uid + biztoken（快速登录票据），而不是
        // loginTime/sign。biztoken 本身即 udb_biztoken，直接落 Cookie 后
        // checkLogin 即可确认登录态；quickTicket 会返回 10052，不能再换一次。
        if let Err(message) = apply_quick_login(data, &mut jar) {
            return Ok(qr_state("error", message, 0));
        }
        let uid = value_str(data, "uid");
        tracing::info!(uid = %uid, "虎牙扫码返回快速登录票据，使用 uid+biztoken 落登录态");
        return finish_login(db, app, qr_id, jar, "quick").await;
    }
    let callback = format!(
        "{CALLBACK}&loginTime={}&sign={}&callback=cb",
        page_encode(&login_time),
        page_encode(&sign)
    );
    // 回调换取登录 Cookie 可能已在平台提交：禁止透明重放，失败后停用本次票据。
    let (extra, _, status) = match get_huya(&callback, &jar_cookie(&jar), false).await {
        Ok(value) => value,
        Err(err) => {
            expire_session(qr_id);
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                error = %crate::account::safe_error_text(&err),
                "虎牙扫码回调中断，本次登录结果不明"
            );
            return Ok(qr_state("error", "无法确认本次登录结果，请重新扫码", 0));
        }
    };
    if !status.is_success() {
        expire_session(qr_id);
        return Ok(qr_state(
            "error",
            "虎牙登录回调失败，无法确认本次登录结果，请重新扫码",
            0,
        ));
    }
    for (name, value) in extra {
        jar.insert(name, value);
    }
    finish_login(db, app, qr_id, jar, "qr").await
}

/// 把扫码返回的快速登录票据写进设备 Cookie。
/// 真机返回形如 {"uid":1199573670219,"biztoken":"...","passport":"","version":"1.0","stage":2}。
fn apply_quick_login(data: &Value, jar: &mut BTreeMap<String, String>) -> Result<(), &'static str> {
    let uid = value_str(data, "uid");
    let biztoken = value_str(data, "biztoken");
    if uid.is_empty() || biztoken.is_empty() {
        return Err("虎牙登录响应缺少换票参数，请刷新二维码重试");
    }
    jar.insert("udb_uid".into(), uid);
    jar.insert("udb_biztoken".into(), biztoken);
    let passport = value_str(data, "passport");
    if !passport.is_empty() {
        jar.insert("udb_passport".into(), passport);
    }
    let version = value_str(data, "version");
    if !version.is_empty() {
        jar.insert("udb_version".into(), version);
    }
    Ok(())
}

async fn finish_login(
    db: &Db,
    app: &AppHandle,
    qr_id: &str,
    mut jar: BTreeMap<String, String>,
    method: &str,
) -> Result<QrPoll, AppError> {
    let mut cookie = jar_cookie(&jar);
    // 已取得的登录 Cookie 先挂到本次二维码操作上：只读 checkLogin 被网络中断时，
    // 恢复后直接继续核实，绝不重复回调或换票。
    store_pending_login(qr_id, &jar);
    // 回调链有时要第二次请求才落全 Cookie；给服务端三次机会，避免刚扫码成功就报失败。
    let mut account = None;
    for attempt in 0..3 {
        let (check, extra) = match check_login_with_cookies(&cookie).await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    error = %crate::account::safe_error_text(&err),
                    "虎牙扫码登录态核实被网络中断，保留待核实凭据"
                );
                return Err(err);
            }
        };
        if merge_cookie_jar(&mut jar, extra) {
            cookie = jar_cookie(&jar);
            store_pending_login(qr_id, &jar);
        }
        match check {
            Check::LoggedIn(found) => {
                account = Some(found);
                break;
            }
            Check::LoggedOut => {
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
            Check::Transient => {
                expire_session(qr_id);
                return Ok(qr_state("error", "无法确认本次登录结果，请重新扫码", 0));
            }
        }
    }
    let Some(account) = account else {
        expire_session(qr_id);
        return Ok(qr_state(
            "error",
            "虎牙登录成功，但没有拿到完整登录 Cookie，请刷新重试",
            0,
        ));
    };
    if let Some(cred) = cookie_value(&cookie, "udb_cred") {
        jar.insert("udb_cred".into(), cred);
        cookie = jar_cookie(&jar);
    }
    // checkLogin 可能耗时数百毫秒；落库前再确认面板与代际未被取消/替换。
    let _guard = crate::account::credential_write_guard();
    let active_generation = QR_GENERATION.load(Ordering::SeqCst);
    if !peek_session(qr_id).is_some_and(|session| session.generation == active_generation) {
        forget_pending_login(qr_id);
        return Ok(qr_state("expired", "二维码已取消，请刷新", 0));
    }
    let row = match crate::account::store_account_locked(
        db,
        "huya",
        &cookie,
        &account,
        login_secret(&cookie).as_ref(),
    ) {
        Ok(row) => row,
        Err(err) => {
            expire_session(qr_id);
            return Ok(qr_state(
                "error",
                format!(
                    "保存登录状态失败：{}",
                    crate::account::safe_error_text(&err)
                ),
                0,
            ));
        }
    };
    remember_confirmed(qr_id);
    expire_session(qr_id);
    // 新账号使用自己的复验窗口，不能沿用上一个账号的 6 小时计时。
    reset_revalidation_clock();
    crate::account::clear_platform_stream_cache(app, "huya");
    crate::account::emit_account_refresh(app);
    tracing::info!(
        account = %account.name,
        uid = %account.uid,
        method,
        cookie_names = ?crate::credential::names(&cookie),
        "虎牙扫码登录成功"
    );
    Ok(QrPoll {
        state: "confirmed".into(),
        message: "虎牙登录成功".into(),
        expires_in: 0,
        credential: Some(crate::account::info_for_row(db, &row)),
    })
}

/// 手动粘贴 Cookie 时调用：只有当前 Cookie 带 udb_cred 才保存长期凭证。
pub(crate) fn login_secret(cookie: &str) -> Option<CredentialSecretRow> {
    let refresh_token = cookie_value(cookie, "udb_cred").filter(|cred| !cred.is_empty())?;
    Some(CredentialSecretRow {
        platform: "huya".into(),
        refresh_token,
        device_id: sdid_of(cookie),
        updated_at: now_ts(),
    })
}

pub fn has_refresh_token(db: &Db) -> bool {
    let has_secret = db
        .credential_secret("huya")
        .ok()
        .flatten()
        .is_some_and(|secret| !secret.refresh_token.trim().is_empty());
    if !has_secret {
        return false;
    }
    db.credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.platform == "huya"))
        .is_some_and(|row| cookie_value(&row.cookie, "udb_cred").is_some())
}

#[derive(Debug)]
enum Check {
    LoggedIn(Account),
    LoggedOut,
    Transient,
}

fn strip_jsonp(body: &str) -> &str {
    let text = body.trim();
    let Some(open) = text.find('(') else {
        return text;
    };
    if !text.ends_with(')') {
        return text;
    }
    text[open + 1..text.len() - 1].trim()
}

async fn check_login_with_cookies(
    cookie: &str,
) -> Result<(Check, BTreeMap<String, String>), AppError> {
    let url = format!("{CHECK_LOGIN}&callback=cb");
    // checkLogin 是只读核验：显式使用调用方 Cookie 快照，可安全换线一次。
    let (jar, body, status) = get_huya(&url, cookie, true).await?;
    Ok((classify_check(status, &body), jar))
}

fn classify_check(status: StatusCode, body: &str) -> Check {
    if status == StatusCode::UNAUTHORIZED {
        Check::LoggedOut
    } else if !status.is_success() {
        Check::Transient
    } else {
        match serde_json::from_str::<Value>(strip_jsonp(body)) {
            Ok(value) => {
                if !matches!(
                    value_str(&value, "isLogined").to_ascii_lowercase().as_str(),
                    "0" | "1" | "false" | "true"
                ) && !value.get("isLogined").is_some_and(Value::is_boolean)
                {
                    Check::Transient
                } else if !value_bool(&value, "isLogined") {
                    Check::LoggedOut
                } else {
                    let uid = value_str(&value, "uid");
                    if uid.is_empty() || uid == "0" {
                        Check::Transient
                    } else {
                        let name = {
                            let nick = value_str(&value, "userNick");
                            let user = value_str(&value, "userName");
                            if !nick.trim().is_empty() {
                                nick
                            } else if !user.trim().is_empty() {
                                user
                            } else {
                                "虎牙用户".into()
                            }
                        };
                        let avatar = {
                            let logo = value_str(&value, "userLogo");
                            (!logo.trim().is_empty()).then_some(logo)
                        };
                        Check::LoggedIn(Account { uid, name, avatar })
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "虎牙登录态响应解析失败");
                Check::Transient
            }
        }
    }
}

async fn check_login(cookie: &str) -> Result<Check, AppError> {
    Ok(check_login_with_cookies(cookie).await?.0)
}

/// 把 checkLogin 返回的 Set-Cookie 合并进当前设备 Cookie；返回是否有变化。
fn merge_cookie_jar(jar: &mut BTreeMap<String, String>, extra: BTreeMap<String, String>) -> bool {
    let before = jar.clone();
    for (name, value) in extra {
        jar.insert(name, value);
    }
    *jar != before
}

#[derive(Debug)]
enum RefreshFailure {
    Invalid,
    Transient,
    ProxyBlocked(AppError),
}

fn classify_return(value: &Value) -> Result<(), RefreshFailure> {
    match return_code(value) {
        0 => Ok(()),
        40002..=40005 => Err(RefreshFailure::Invalid),
        _ => Err(RefreshFailure::Transient),
    }
}

async fn cred_login(
    cookie: &str,
    sdid: &str,
) -> Result<(BTreeMap<String, String>, Value), RefreshFailure> {
    let body = json!({
        "uri": "70017",
        "version": APP_VERSION,
        "context": "1",
        "appId": APP_ID,
        "appSign": APP_SIGN,
        "lcid": "2052",
        "sdid": sdid,
        "data": { "page": page_encode(MAIN_REFERER) },
    });
    // 换票请求禁止透明重放；代理阻断保留结构化错误，由外层暂停等待恢复。
    let (jar, value) =
        match post_huya(&format!("{LOGIN_API}/credLogin"), &body, cookie, false).await {
            Ok(value) => value,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                return Err(RefreshFailure::ProxyBlocked(err));
            }
            Err(_) => return Err(RefreshFailure::Transient),
        };
    classify_return(&value)?;
    Ok((jar, value))
}

async fn cookie_exchange(
    cookie: &str,
    sdid: &str,
) -> Result<(BTreeMap<String, String>, Value, bool), RefreshFailure> {
    let body = json!({
        "uri": "70015",
        "version": APP_VERSION,
        "context": "1",
        "appId": APP_ID,
        "appSign": APP_SIGN,
        "lcid": "2052",
        "traceid": uuid::Uuid::new_v4().to_string(),
        "sdid": sdid,
        "data": { "page": page_encode(MAIN_REFERER) },
    });
    // 换票请求禁止透明重放；代理阻断保留结构化错误，由外层暂停等待恢复。
    let (jar, value) =
        match post_huya(&format!("{LOGIN_API}/cookieExchange"), &body, cookie, false).await {
            Ok(value) => value,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                return Err(RefreshFailure::ProxyBlocked(err));
            }
            Err(_) => return Err(RefreshFailure::Transient),
        };
    classify_return(&value)?;
    let write_flag = value_bool(data_of(&value), "writeCookieFlag");
    Ok((jar, value, write_flag))
}

/// 手动粘贴的 Cookie：有 udb_cred 时先换票补 udb_uid/udb_biztoken，再检查登录态。
pub(crate) async fn prepare_cookie(cookie: &str) -> Result<(Account, String), AppError> {
    let mut jar = parse_cookie(cookie);
    let mut current = cookie.to_string();
    let mut tried_cred = false;
    if !has_login_cookie(&current) && cookie_value(&current, "udb_cred").is_some() {
        let sdid = sdid_of(&current);
        match cred_login(&current, &sdid).await {
            Ok((extra, _)) => {
                merge_cookie_jar(&mut jar, extra);
                current = jar_cookie(&jar);
                tried_cred = true;
            }
            Err(RefreshFailure::Invalid) => {
                return Err(user("虎牙 Cookie 已失效或未登录"));
            }
            Err(RefreshFailure::Transient) => {
                return Err(upstream("虎牙接口暂时不可用，无法校验 Cookie"));
            }
            Err(RefreshFailure::ProxyBlocked(err)) => return Err(err),
        }
    }
    loop {
        let (check, extra) = check_login_with_cookies(&current).await?;
        if merge_cookie_jar(&mut jar, extra) {
            current = jar_cookie(&jar);
        }
        match check {
            Check::LoggedIn(account) => return Ok((account, current)),
            Check::LoggedOut if !tried_cred && cookie_value(&current, "udb_cred").is_some() => {
                // 手动 Cookie 里的 udb_uid/udb_biztoken 可能已过期，但长期凭证
                // udb_cred 仍有效：先换票再校验，不能直接判失效。
                let sdid = sdid_of(&current);
                match cred_login(&current, &sdid).await {
                    Ok((extra, _)) => {
                        merge_cookie_jar(&mut jar, extra);
                        current = jar_cookie(&jar);
                        tried_cred = true;
                    }
                    Err(RefreshFailure::Invalid) => {
                        return Err(user("虎牙 Cookie 已失效或未登录"));
                    }
                    Err(RefreshFailure::Transient) => {
                        return Err(upstream("虎牙接口暂时不可用，无法校验 Cookie"));
                    }
                    Err(RefreshFailure::ProxyBlocked(err)) => return Err(err),
                }
            }
            Check::LoggedOut => return Err(user("虎牙 Cookie 已失效或未登录")),
            Check::Transient => {
                return Err(upstream("虎牙接口暂时不可用，无法校验 Cookie"));
            }
        }
    }
}

fn next_refresh_at(status: &RefreshStatus, updated_at: i64) -> i64 {
    match status.outcome.as_str() {
        // 续期周期只看上一次续期/凭据保存时间，不看 checked_at：
        // revalidate 写回 checked_at 不得把下一次 20 分钟 cookieExchange 往后推迟。
        "refreshed" | "fresh" => {
            let anchor = if status.last_refreshed_at > 0 {
                status.last_refreshed_at
            } else {
                updated_at
            };
            anchor + EXCHANGE_EVERY
        }
        "failed" | "not_refreshable" => {
            status.checked_at
                + if status.key_stale {
                    RETRY_RESCAN
                } else {
                    RETRY_TRANSIENT
                }
        }
        _ => updated_at.max(status.last_refreshed_at) + EXCHANGE_EVERY,
    }
}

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

fn write_status(db: &Db, status: &RefreshStatus) {
    crate::account::save_refresh_status(db, "huya", status);
}

fn cookie_is_current(row: &CredentialRow) -> bool {
    crate::credential::get("huya").as_deref() == Some(row.cookie.as_str())
}

fn notify_expired(app: &AppHandle, account_name: &str) {
    let notice = AppNotice {
        kind: "credential_expired".into(),
        room_id: String::new(),
        host_name: account_name.to_string(),
        detail: Some("huya".into()),
        suppress: false,
        ..Default::default()
    };
    if let Err(err) = app.emit(crate::recorder::EVENT_APP_NOTICE, notice) {
        tracing::warn!(error = %err, "虎牙登录失效通知发送失败");
    }
}

fn mark_expired_locked(db: &Db, app: &AppHandle, row: &CredentialRow) -> bool {
    if !crate::account::mark_expired_once_locked(db, "huya", row) {
        return false;
    }
    crate::account::clear_platform_stream_cache(app, "huya");
    crate::account::emit_account_refresh(app);
    notify_expired(app, &row.account_name);
    true
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshOutcome {
    NoCredential,
    NotRefreshable,
    Fresh,
    Refreshed,
    Invalid,
    Transient,
    Discarded,
}

/// 短 Cookie 探活失败后的处置：有长期 udb_cred 先静默续期，否则才标记过期并告警。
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
        RefreshOutcome::Refreshed | RefreshOutcome::Fresh => SilentRefreshOutcome::KeptOk,
        RefreshOutcome::Invalid => SilentRefreshOutcome::MarkExpired,
        _ => SilentRefreshOutcome::KeepForRetry,
    }
}

/// 返回 Err 仅表示被代理阻断且未写任何失败状态；恢复后由维护循环合并补查一次。
async fn refresh_once(
    db: &Db,
    app: &AppHandle,
    force: bool,
    rejected: Option<u64>,
) -> Result<RefreshOutcome, AppError> {
    let Some(row) = db
        .credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.platform == "huya"))
    else {
        return Ok(RefreshOutcome::NoCredential);
    };
    let Some(secret) = db.credential_secret("huya").ok().flatten() else {
        return Ok(RefreshOutcome::NotRefreshable);
    };
    if secret.refresh_token.trim().is_empty() {
        return Ok(RefreshOutcome::NotRefreshable);
    }
    let before = crate::account::load_refresh_status(db, "huya");
    if rejected.is_some_and(|expected| expected != crate::credential::generation("huya")) {
        return Ok(RefreshOutcome::Discarded);
    }
    if !refresh_due(
        force,
        rejected.is_some() || row.status == "expired" || crate::credential::is_suspended("huya"),
        &before,
        row.updated_at,
        now_ts(),
    ) {
        return Ok(if rejected.is_some() {
            RefreshOutcome::Discarded
        } else {
            RefreshOutcome::Fresh
        });
    }

    let _guard = REFRESH_LOCK.lock().await;
    // 等锁期间用户可能重新扫码/删除，或上一轮续期已完成；锁内重读凭据、长期凭证与续期状态。
    let Some(row) = db
        .credentials()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.platform == "huya"))
    else {
        return Ok(RefreshOutcome::NoCredential);
    };
    let Some(secret) = db.credential_secret("huya").ok().flatten() else {
        return Ok(RefreshOutcome::NotRefreshable);
    };
    let udb_cred = secret.refresh_token;
    if udb_cred.trim().is_empty() {
        return Ok(RefreshOutcome::NotRefreshable);
    }
    let before = crate::account::load_refresh_status(db, "huya");
    if rejected.is_some_and(|expected| expected != crate::credential::generation("huya")) {
        return Ok(RefreshOutcome::Discarded);
    }
    if !refresh_due(
        force,
        rejected.is_some() || row.status == "expired" || crate::credential::is_suspended("huya"),
        &before,
        row.updated_at,
        now_ts(),
    ) {
        return Ok(if rejected.is_some() {
            RefreshOutcome::Discarded
        } else {
            RefreshOutcome::Fresh
        });
    }
    let sdid = if secret.device_id.trim().is_empty() {
        sdid_of(&row.cookie)
    } else {
        secret.device_id.clone()
    };

    let mut jar = parse_cookie(&row.cookie);
    let mut merged = row.cookie.clone();
    let mut rotated = false;
    let mut exchange_ok = false;

    match cookie_exchange(&row.cookie, &sdid).await {
        Ok((extra, value, write_flag)) => {
            exchange_ok = true;
            let changed = {
                let before_len = jar.len();
                for (name, value) in &extra {
                    jar.insert(name.clone(), value.clone());
                }
                jar.len() != before_len
                    || extra.iter().any(|(name, value)| {
                        row.cookie
                            .split(';')
                            .filter_map(|part| part.trim().split_once('='))
                            .any(|(k, v)| k == name && v != value)
                    })
            };
            rotated = write_flag && changed;
            merged = jar_cookie(&jar);
            tracing::debug!(
                write_flag,
                changed,
                cookies = extra.len(),
                return_code = return_code(&value),
                "虎牙 cookieExchange 完成"
            );
        }
        Err(RefreshFailure::Invalid) => {
            tracing::info!("虎牙 cookieExchange 票据失效，尝试 credLogin");
        }
        Err(RefreshFailure::Transient) => {
            tracing::warn!("虎牙 cookieExchange 临时失败，尝试 credLogin");
        }
        Err(RefreshFailure::ProxyBlocked(err)) => {
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                "虎牙 cookieExchange 被代理阻断，保留原状态等待恢复"
            );
            return Err(err);
        }
    }

    // exchange 即使返回 0 也可能只是「没登录」；只有 checkLogin 才算数。
    let mut account = None;
    match check_login_with_cookies(&merged).await {
        Ok((check, extra)) => {
            if merge_cookie_jar(&mut jar, extra) {
                merged = jar_cookie(&jar);
            }
            match check {
                Check::LoggedIn(found) => account = Some(found),
                Check::LoggedOut => {}
                Check::Transient => {
                    return Ok(record_transient(
                        db,
                        &row,
                        &before,
                        "虎牙登录态校验暂时失败，稍后自动重试",
                    )
                    .await);
                }
            }
        }
        Err(err) if crate::account::error_is_proxy_blocked(&err) => {
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                "虎牙登录态校验被代理阻断，保留原状态等待恢复"
            );
            return Err(err);
        }
        Err(err) => {
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                error = %crate::account::safe_error_text(&err),
                "虎牙登录态校验请求中断，记录临时失败"
            );
            return Ok(
                record_transient(db, &row, &before, "虎牙登录态校验暂时失败，稍后自动重试").await,
            );
        }
    }

    // cookieExchange 可能轮换掉 udb_cred 本身；长期凭证仍单独保存在密钥表里，
    // credLogin 需要它。只在当前 Cookie 缺失时补回，绝不用旧设备的凭证覆盖新账号。
    if cookie_value(&merged, "udb_cred").is_none() {
        jar.insert("udb_cred".into(), udb_cred.clone());
        merged = jar_cookie(&jar);
    }

    let needed_login = account.is_none();
    if account.is_none() && (cookie_value(&merged, "udb_cred").is_some() || exchange_ok) {
        match cred_login(&merged, &sdid).await {
            Ok((extra, _)) => {
                for (name, value) in extra {
                    jar.insert(name, value);
                }
                merged = jar_cookie(&jar);
                match check_login_with_cookies(&merged).await {
                    Ok((check, extra)) => {
                        if merge_cookie_jar(&mut jar, extra) {
                            merged = jar_cookie(&jar);
                        }
                        match check {
                            Check::LoggedIn(found) => account = Some(found),
                            Check::LoggedOut => {}
                            Check::Transient => {
                                return Ok(record_transient(
                                    db,
                                    &row,
                                    &before,
                                    "虎牙登录态校验暂时失败，稍后自动重试",
                                )
                                .await);
                            }
                        }
                    }
                    Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                        tracing::warn!(
                            platform = "huya",
                            code = err.code(),
                            "虎牙 credLogin 后校验被代理阻断，保留原状态等待恢复"
                        );
                        return Err(err);
                    }
                    Err(err) => {
                        tracing::warn!(
                            platform = "huya",
                            code = err.code(),
                            error = %crate::account::safe_error_text(&err),
                            "虎牙 credLogin 后校验请求中断，记录临时失败"
                        );
                        return Ok(record_transient(
                            db,
                            &row,
                            &before,
                            "虎牙登录态校验暂时失败，稍后自动重试",
                        )
                        .await);
                    }
                }
            }
            Err(RefreshFailure::Invalid) => {}
            Err(RefreshFailure::Transient) => {
                return Ok(
                    record_transient(db, &row, &before, "虎牙续期临时失败，稍后自动重试").await,
                );
            }
            Err(RefreshFailure::ProxyBlocked(err)) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    "虎牙 credLogin 被代理阻断，保留原状态等待恢复"
                );
                return Err(err);
            }
        }
    }

    let Some(account) = account else {
        let guard = crate::account::credential_write_guard();
        if !cookie_is_current(&row) {
            drop(guard);
            tracing::info!("虎牙续期失败期间 Cookie 已更新，丢弃本次结果");
            return Ok(RefreshOutcome::Discarded);
        }
        let status = RefreshStatus {
            checked_at: now_ts(),
            outcome: "failed".into(),
            message: Some("虎牙长期凭证已失效，请重新扫码登录".into()),
            key_stale: true,
            last_refreshed_at: before.last_refreshed_at,
        };
        write_status(db, &status);
        mark_expired_locked(db, app, &row);
        drop(guard);
        return Ok(RefreshOutcome::Invalid);
    };

    let changed = merged != row.cookie;
    let was_expired = row.status == "expired" || crate::credential::is_suspended("huya");
    let profile_changed = row.account_name != account.name || row.avatar != account.avatar;
    let should_persist = changed || rotated || was_expired || profile_changed;
    if should_persist {
        let _guard = crate::account::credential_write_guard();
        if !cookie_is_current(&row) {
            tracing::info!("虎牙续期期间 Cookie 已更新，丢弃本轮结果");
            return Ok(RefreshOutcome::Discarded);
        }
        let updated = CredentialRow {
            cookie: merged.clone(),
            status: "ok".into(),
            account_name: account.name.clone(),
            avatar: account.avatar.clone(),
            updated_at: now_ts(),
            ..row.clone()
        };
        let mut secret = login_secret(&merged);
        if let Some(secret) = secret.as_mut() {
            secret.device_id.clone_from(&sdid);
        }
        if let Err(err) = db.save_login(&updated, secret.as_ref()) {
            tracing::warn!(error = %err, "保存虎牙续期 Cookie 失败");
            return Ok(RefreshOutcome::Transient);
        }
        crate::credential::set("huya", &merged);
        crate::credential::set_status("huya", "ok");
        // 长期凭证与 Cookie 必须在同一把写锁内落库，避免扫码登录刚好插进来后
        // 本次旧结果把新账号的 udb_cred 覆盖掉。
    }
    let refreshed_at = now_ts();
    let status = RefreshStatus {
        checked_at: refreshed_at,
        outcome: if changed || rotated {
            "refreshed"
        } else {
            "fresh"
        }
        .into(),
        message: Some(if changed || rotated {
            "已同步虎牙登录态".into()
        } else {
            "虎牙登录态有效".into()
        }),
        key_stale: false,
        // 无论本次 cookieExchange 是否下发新值，都推进 last_refreshed_at，
        // 让下一次 20 分钟续期窗口以本次续期为锚点、不再依赖 checked_at。
        last_refreshed_at: refreshed_at,
    };
    {
        // 保存 Cookie 与写续期状态之间不能插入一次新扫码登录，否则旧状态会覆盖
        // 新登录刚清空的检查结果。
        let _guard = crate::account::credential_write_guard();
        if crate::credential::get("huya").as_deref() != Some(merged.as_str()) {
            tracing::info!("虎牙写续期状态前发现 Cookie 已更新，丢弃本次结果");
            return Ok(RefreshOutcome::Discarded);
        }
        write_status(db, &status);
    }
    if changed || rotated || was_expired {
        crate::account::clear_platform_stream_cache(app, "huya");
        crate::account::emit_account_refresh(app);
    } else if force {
        crate::account::emit_account_refresh(app);
    }
    tracing::info!(
        changed,
        rotated,
        udb_cred_len = udb_cred.len(),
        "虎牙 Cookie 自动续期完成"
    );
    if was_expired || needed_login || rejected.is_some() {
        if let Some(state) = app.try_state::<crate::state::AppState>() {
            state
                .recorder
                .recheck_all_quality(app, state.broker.clone(), "huya", "huya_refreshed");
        }
    }
    if changed || rotated {
        Ok(RefreshOutcome::Refreshed)
    } else {
        Ok(RefreshOutcome::Fresh)
    }
}

async fn record_transient(
    db: &Db,
    row: &CredentialRow,
    before: &RefreshStatus,
    message: &str,
) -> RefreshOutcome {
    let _guard = crate::account::credential_write_guard();
    if !cookie_is_current(row) {
        tracing::info!("虎牙续期失败期间 Cookie 已更新，丢弃本次结果");
        return RefreshOutcome::Discarded;
    }
    let status = RefreshStatus {
        checked_at: now_ts(),
        outcome: "failed".into(),
        message: Some(message.into()),
        key_stale: false,
        last_refreshed_at: before.last_refreshed_at,
    };
    write_status(db, &status);
    RefreshOutcome::Transient
}

/// 设置页「立即检查」：强制走一遍续期链路；手动 Cookie（无 udb_cred）执行一次真实登录态复验。
pub async fn refresh_now(db: &Db, app: &AppHandle) -> Result<RefreshStatus, AppError> {
    let outcome = refresh_once(db, app, true, None).await?;
    match outcome {
        RefreshOutcome::NoCredential => Err(user("尚未登录虎牙")),
        RefreshOutcome::NotRefreshable => {
            let expected_cookie = db
                .credentials()
                .ok()
                .and_then(|rows| rows.into_iter().find(|row| row.platform == "huya"))
                .map(|row| row.cookie);
            revalidate_inner(db, app, true).await?;
            let status = crate::account::load_refresh_status(db, "huya");
            if status.checked_at > 0 && status.outcome != "never" {
                Ok(status)
            } else {
                let fallback = RefreshStatus {
                    checked_at: now_ts(),
                    outcome: "not_refreshable".into(),
                    message: Some("虎牙 Cookie 没有长期凭证，请扫码登录后启用自动续期".into()),
                    key_stale: false,
                    last_refreshed_at: 0,
                };
                let _guard = crate::account::credential_write_guard();
                let same_account = expected_cookie.as_deref().is_some_and(|expected| {
                    crate::credential::get("huya").as_deref() == Some(expected)
                });
                if same_account {
                    write_status(db, &fallback);
                } else {
                    tracing::info!("虎牙手动 Cookie 状态写入前发现凭据已更新，跳过");
                }
                Ok(fallback)
            }
        }
        _ => Ok(crate::account::load_refresh_status(db, "huya")),
    }
}

/// 虎牙单条保活循环：统一负责 6 小时 checkLogin 复验与 20 分钟 cookieExchange 续期，
/// 失败按 6 小时/24 小时退避；新扫码或保存 Cookie 时立即唤醒，不再干等 30 分钟。
pub async fn maintenance_loop(db: std::sync::Arc<Db>, app: AppHandle) {
    // 留出前端挂载 app://notice 监听器的短暂缓冲窗口，避免启动首轮过期通知丢失。
    let mut wait = Duration::from_secs(5);
    let mut retries = crate::account::SuspensionRetry::default();
    loop {
        // 先复验再续期：复验内置 6 小时节流与 10 分钟瞬态重试，失效且有长期 udb_cred 时
        // 会立刻触发强制恢复；复验若因代理阻断会等待恢复并合并补查一次。后续 refresh_once
        // 按 last_refreshed_at 判断 20 分钟窗口。
        let retry = retries.wait("huya", wait, &MAINTENANCE_WAKE).await;
        if retry.is_none() {
            revalidate(&db, &app).await;
            if crate::credential::is_suspended("huya") {
                continue;
            }
        }
        // 仅本代暂挂任务提前换票。refresh_once 在换票锁内外复核代次，换号或已恢复即丢弃。
        let outcome = match refresh_once(&db, &app, retry.is_some(), retry).await {
            Ok(outcome) => outcome,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    "虎牙续期因代理不可用暂停，等待恢复后合并补查"
                );
                crate::account::wait_for_account_route("huya", CHECK_LOGIN).await;
                wait = Duration::ZERO;
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    error = %crate::account::safe_error_text(&err),
                    "虎牙续期请求中断，稍后重试"
                );
                RefreshOutcome::Transient
            }
        };
        wait = if outcome == RefreshOutcome::NoCredential
            || outcome == RefreshOutcome::NotRefreshable
        {
            Duration::from_secs(30 * 60)
        } else {
            Duration::from_secs(EXCHANGE_EVERY as u64)
        };
    }
}

/// 新扫码/手动保存后重置复验计时并立即唤醒保活循环，避免新账号沿用旧窗口或干等 30 分钟。
pub(crate) fn reset_revalidation_clock() {
    REVALIDATED_AT.store(0, Ordering::Relaxed);
    MAINTENANCE_WAKE.notify_one();
}

/// 每 6 小时独立复验一次。cookieExchange 失败不一定代表登录失效，
/// 所以用 checkLogin 单独判断，避免把网络问题写成「需要重新登录」。
async fn revalidate(db: &Db, app: &AppHandle) {
    loop {
        match revalidate_inner(db, app, false).await {
            Ok(()) => break,
            Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    "虎牙登录态复验因代理不可用暂停，等待恢复后合并补查"
                );
                crate::account::wait_for_account_route("huya", CHECK_LOGIN).await;
            }
            Err(err) => {
                tracing::warn!(
                    platform = "huya",
                    code = err.code(),
                    error = %crate::account::safe_error_text(&err),
                    "虎牙登录态复验请求中断，保留原状态"
                );
                break;
            }
        }
    }
}

/// 无法判断登录状态时向调用方报告错误，代理阻断由维护循环另行等待。
pub(crate) async fn revalidate_inner(
    db: &Db,
    app: &AppHandle,
    force: bool,
) -> Result<(), AppError> {
    let generation = crate::credential::generation("huya");
    let Some(row) = db
        .credentials()?
        .into_iter()
        .find(|row| row.platform == "huya")
    else {
        return Ok(());
    };
    if !force && !has_login_cookie(&row.cookie) {
        return Ok(());
    }
    let now = now_ts();
    let last = REVALIDATED_AT.load(Ordering::Relaxed);
    if !force && last > 0 && now - last < REVALIDATE_EVERY {
        return Ok(());
    }
    REVALIDATED_AT.store(now, Ordering::Relaxed);
    match check_login(&row.cookie).await {
        Ok(Check::LoggedIn(account)) => {
            let guard = crate::account::credential_write_guard();
            if !cookie_is_current(&row) {
                drop(guard);
                return Ok(());
            }
            let recovered = row.status == "expired" || crate::credential::is_suspended("huya");
            if recovered {
                if !db.update_credential_profile(
                    "huya",
                    "ok",
                    &account.name,
                    account.avatar.as_deref(),
                    now_ts(),
                )? {
                    return Ok(());
                }
                crate::credential::set_status("huya", "ok");
            }
            let mut status = crate::account::load_refresh_status(db, "huya");
            // A successful probe cannot reset an exchange failure's retry deadline.
            if !recovered && status.outcome == "failed" && has_refresh_token(db) {
                return Ok(());
            }
            status.checked_at = now_ts();
            if force || status.outcome == "never" || status.outcome == "failed" {
                let has_cred = db
                    .credential_secret("huya")
                    .ok()
                    .flatten()
                    .is_some_and(|s| !s.refresh_token.trim().is_empty());
                status.outcome = "fresh".into();
                status.message = Some(
                    if has_cred {
                        "虎牙登录态有效"
                    } else {
                        "虎牙登录态有效（手动 Cookie 不支持自动续期）"
                    }
                    .into(),
                );
                status.key_stale = false;
            }
            crate::account::save_refresh_status(db, "huya", &status);
            drop(guard);
            if recovered {
                crate::account::emit_account_refresh(app);
                crate::account::clear_platform_stream_cache(app, "huya");
                if let Some(state) = app.try_state::<crate::state::AppState>() {
                    state.recorder.recheck_all_quality(
                        app,
                        state.broker.clone(),
                        "huya",
                        "huya_revalidated",
                    );
                }
            } else if force {
                crate::account::emit_account_refresh(app);
            }
        }
        Ok(Check::LoggedOut) => {
            let has_cred = db
                .credential_secret("huya")
                .ok()
                .flatten()
                .is_some_and(|s| !s.refresh_token.trim().is_empty());
            match short_cookie_action(has_cred) {
                ShortCookieAction::SilentRefresh => {
                    {
                        let guard = crate::account::credential_write_guard();
                        if !cookie_is_current(&row) {
                            drop(guard);
                            return Ok(());
                        }
                    }
                    // 仍有长期 udb_cred 时先静默续期，不先标 expired、不发失效通知；
                    // 只有续期明确返回 Invalid 时 refresh_once 才会标记过期并告警一次。
                    let refresh = refresh_once(db, app, false, Some(generation)).await;
                    if refresh.as_ref().map_or(true, |outcome| {
                        matches!(
                            silent_refresh_outcome(outcome),
                            SilentRefreshOutcome::KeepForRetry
                        )
                    }) {
                        crate::account::suspend_rejected(db, app, &row, generation);
                    }
                    let outcome = match refresh {
                        Ok(outcome) => outcome,
                        Err(err) if crate::account::error_is_proxy_blocked(&err) => {
                            // 尚未完成续期/核实：恢复旧复验窗口，恢复后合并补查，不误标过期。
                            REVALIDATED_AT.store(last, Ordering::Relaxed);
                            return Err(err);
                        }
                        Err(err) => {
                            tracing::warn!(
                                platform = "huya",
                                code = err.code(),
                                error = %crate::account::safe_error_text(&err),
                                "虎牙静默续期请求中断，保留原状态"
                            );
                            return Ok(());
                        }
                    };
                    match silent_refresh_outcome(&outcome) {
                        SilentRefreshOutcome::KeptOk => tracing::info!(
                            platform = "huya",
                            "虎牙登录复验失败后静默续期完成，保持正常状态"
                        ),
                        SilentRefreshOutcome::MarkExpired => {
                            tracing::warn!(platform = "huya", "虎牙长期凭证已失效，已标记过期")
                        }
                        SilentRefreshOutcome::KeepForRetry => tracing::debug!(
                            platform = "huya",
                            "虎牙静默续期暂时失败，等待下一轮重试"
                        ),
                    }
                }
                ShortCookieAction::MarkExpired => {
                    let guard = crate::account::credential_write_guard();
                    if !cookie_is_current(&row) {
                        drop(guard);
                        return Ok(());
                    }
                    mark_expired_locked(db, app, &row);
                    let status = RefreshStatus {
                        checked_at: now_ts(),
                        outcome: "failed".into(),
                        message: Some("虎牙登录态已失效，请重新登录".into()),
                        key_stale: true,
                        last_refreshed_at: 0,
                    };
                    write_status(db, &status);
                    drop(guard);
                }
            }
        }
        Ok(Check::Transient) => {
            // 瞬态网络失败不锁死整整 6 小时：回退到 10 分钟后重试。
            let retry_clock = now.saturating_sub(REVALIDATE_EVERY.saturating_sub(600));
            REVALIDATED_AT.store(retry_clock, Ordering::Relaxed);
            if force {
                return Err(crate::account::check_unavailable());
            }
        }
        Err(err) if crate::account::error_is_proxy_blocked(&err) => {
            REVALIDATED_AT.store(last, Ordering::Relaxed);
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                "虎牙登录态复验被代理阻断，保留原状态等待恢复"
            );
            return Err(err);
        }
        Err(err) => {
            tracing::warn!(
                platform = "huya",
                code = err.code(),
                error = %crate::account::safe_error_text(&err),
                "虎牙登录态复验请求中断，保留原状态"
            );
            let retry_clock = now.saturating_sub(REVALIDATE_EVERY.saturating_sub(600));
            REVALIDATED_AT.store(retry_clock, Ordering::Relaxed);
            return Err(err);
        }
    }
    Ok(())
}

/// 登录确认后给命令层用：把刚写入的账号信息转成界面条目。
fn credential_info(db: &Db, platform: &str) -> Option<omnirec_ipc::CredentialInfo> {
    let row = db
        .credentials()
        .ok()?
        .into_iter()
        .find(|row| row.platform == platform)?;
    Some(crate::account::info_for_row(db, &row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn qr_error_log_value_omits_url_and_ticket() {
        let url = "http://127.0.0.1:1/qr?ticket=synthetic-signature";
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap_err();
        assert_eq!(error.url().map(|u| u.as_str()), Some(url));
        let field = safe_http_error(error);
        assert!(field.url().is_none());
        assert!(!format!("{field}").contains("synthetic-signature"));
    }

    #[test]
    fn device_jar_has_required_binding_cookies() {
        let jar = new_device_jar();
        for name in [
            "udb_guiddata",
            "__yamid_new",
            "guid",
            "sdid",
            "PHPSESSID",
            "udb_deviceid",
            "udb_appid",
            "udb_passdata",
        ] {
            assert!(
                jar.get(name).is_some_and(|value| !value.is_empty()),
                "{name}"
            );
        }
        assert!(jar["udb_guiddata"].len() == 32);
        assert!(jar["__yamid_new"].len() == 32);
        assert!(jar["sdid"].starts_with("csid_"));
        assert!(jar["udb_deviceid"].starts_with("w_"));
        assert!(jar["udb_deviceid"].len() == 21);
    }

    #[test]
    fn cookie_merge_keeps_unrelated_values_and_drops_deletions() {
        let base = "udb_uid=1; udb_biztoken=old; foo=bar";
        let mut jar = BTreeMap::new();
        jar.insert("udb_biztoken".into(), "new".into());
        jar.insert("PHPSESSID".into(), "x".into());
        let merged = merge_cookie(base, &jar);
        assert!(merged.contains("udb_uid=1"));
        assert!(merged.contains("udb_biztoken=new"));
        assert!(merged.contains("foo=bar"));
        assert!(merged.contains("PHPSESSID=x"));
    }

    #[test]
    fn check_login_cookie_merge_reports_real_changes() {
        let mut jar = parse_cookie("udb_uid=1; foo=bar");
        assert!(!merge_cookie_jar(&mut jar, BTreeMap::new()));
        let mut extra = BTreeMap::new();
        extra.insert("foo".to_string(), "baz".to_string());
        assert!(merge_cookie_jar(&mut jar, extra));
        assert_eq!(jar.get("foo").map(String::as_str), Some("baz"));
    }

    #[test]
    fn qr_cancel_drops_the_session_and_is_idempotent() {
        let qr_id = "unit-qr-cancel";
        {
            let mut sessions = lock_sessions();
            sessions.push((
                qr_id.to_string(),
                QrSession {
                    jar: new_device_jar(),
                    created_at: now_ts(),
                    generation: QR_GENERATION.load(Ordering::Acquire),
                },
            ));
        }
        assert!(peek_session(qr_id).is_some());
        qr_cancel(qr_id);
        assert!(peek_session(qr_id).is_none());
        qr_cancel(qr_id);
        assert!(peek_session(qr_id).is_none());
    }

    #[test]
    fn parse_cookie_ignores_malformed_parts() {
        let jar = parse_cookie("a=1; broken; b = 2 ; =x; c=");
        assert_eq!(jar.get("a").map(String::as_str), Some("1"));
        assert_eq!(jar.get("b").map(String::as_str), Some("2"));
        assert_eq!(jar.get("c").map(String::as_str), Some(""));
        assert!(!jar.contains_key(""));
    }

    #[test]
    fn jsonp_body_is_unwrapped() {
        assert_eq!(
            strip_jsonp(r#"cb({"isLogined":false})"#),
            r#"{"isLogined":false}"#
        );
        assert_eq!(
            strip_jsonp(r#"{"isLogined":true}"#),
            r#"{"isLogined":true}"#
        );
    }

    #[test]
    fn cookie_headers_absorb_set_cookie_and_deletion() {
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            "udb_uid=42; Path=/; Domain=huya.com".parse().unwrap(),
        );
        headers.append(SET_COOKIE, "udb_cred=; Max-Age=0; Path=/".parse().unwrap());
        let mut jar = BTreeMap::new();
        jar.insert("udb_cred".into(), "old".into());
        assert!(absorb_cookies(&headers, &mut jar));
        assert_eq!(jar.get("udb_uid").map(String::as_str), Some("42"));
        assert!(!jar.contains_key("udb_cred"));
    }

    #[test]
    fn login_check_separates_upstream_failures_from_logout() {
        assert!(matches!(
            classify_check(StatusCode::FORBIDDEN, ""),
            Check::Transient
        ));
        for response in [
            "{}",
            "<html>",
            r#"cb({"isLogined":true})"#,
            r#"{"isLogined":"unknown"}"#,
        ] {
            assert!(matches!(
                classify_check(StatusCode::OK, response),
                Check::Transient
            ));
        }
        assert!(matches!(
            classify_check(StatusCode::OK, r#"cb({"isLogined":false})"#),
            Check::LoggedOut
        ));
        assert!(matches!(
            classify_check(StatusCode::OK, r#"cb({"isLogined":"1","uid":"1"})"#),
            Check::LoggedIn(_)
        ));
    }

    #[test]
    fn refresh_due_uses_exchange_window_and_backoff() {
        let now = 1_000_000;
        let mut status = RefreshStatus {
            checked_at: now - 60,
            last_refreshed_at: now - 60,
            outcome: "fresh".into(),
            ..RefreshStatus::default()
        };
        assert!(!refresh_due(false, false, &status, 0, now));
        status.last_refreshed_at = now - EXCHANGE_EVERY - 1;
        // 即使 revalidate 刚更新过 checked_at，也不能推迟已到期的 20 分钟续期窗口。
        assert!(refresh_due(false, false, &status, 0, now));

        // 首次尚未续期（last_refreshed_at == 0）：以凭据 updated_at 为基准，同样不受 checked_at 影响。
        status.last_refreshed_at = 0;
        assert!(!refresh_due(false, false, &status, now - 60, now));
        assert!(refresh_due(
            false,
            false,
            &status,
            now - EXCHANGE_EVERY - 1,
            now
        ));

        status.outcome = "failed".into();
        status.key_stale = false;
        status.checked_at = now - 60;
        assert!(!refresh_due(false, false, &status, 0, now));
        status.checked_at = now - RETRY_TRANSIENT - 1;
        assert!(refresh_due(false, false, &status, 0, now));
        status.key_stale = true;
        status.checked_at = now - RETRY_TRANSIENT - 1;
        assert!(!refresh_due(false, false, &status, 0, now));
        assert!(refresh_due(true, false, &status, 0, now));
    }

    #[test]
    fn login_cookie_requires_uid_and_biztoken() {
        assert!(has_login_cookie("udb_uid=1; udb_biztoken=t"));
        assert!(!has_login_cookie("udb_uid=1"));
        assert!(!has_login_cookie("udb_biztoken=t"));
    }

    #[test]
    fn quick_login_ticket_fills_device_cookie() {
        let mut jar = BTreeMap::new();
        apply_quick_login(
            &json!({
                "uid": 1199573670219_i64,
                "biztoken": "token-value",
                "passport": "passport-value",
                "version": "1.0",
                "stage": 2
            }),
            &mut jar,
        )
        .expect("快速登录票据应可用");
        assert_eq!(
            jar.get("udb_uid").map(String::as_str),
            Some("1199573670219")
        );
        assert_eq!(
            jar.get("udb_biztoken").map(String::as_str),
            Some("token-value")
        );
        assert_eq!(
            jar.get("udb_passport").map(String::as_str),
            Some("passport-value")
        );
        assert_eq!(jar.get("udb_version").map(String::as_str), Some("1.0"));
    }

    #[test]
    fn quick_login_ticket_requires_uid_and_token() {
        let mut jar = BTreeMap::new();
        assert!(apply_quick_login(&json!({ "uid": 1 }), &mut jar).is_err());
        assert!(apply_quick_login(&json!({ "biztoken": "t" }), &mut jar).is_err());
        assert!(!jar.contains_key("udb_uid"));
        assert!(!jar.contains_key("udb_biztoken"));
    }

    #[tokio::test]
    #[ignore = "访问虎牙真实接口，手动运行"]
    async fn live_qr_start_returns_png_svg() {
        let ticket = qr_start().await.expect("生成虎牙二维码");
        assert!(!ticket.qrcode_key.is_empty());
        assert!(ticket.svg.contains("data:image/png;base64,"));
        assert!(ticket.svg.starts_with("<svg"));
        assert_eq!(ticket.expires_in, QR_TTL);
    }

    #[test]
    fn invalidate_qr_advances_generation_and_clears_pending_sessions() {
        let qr_id = "unit-qr-invalidate";
        let before = QR_GENERATION.load(Ordering::Acquire);
        {
            let mut sessions = lock_sessions();
            sessions.push((
                qr_id.to_string(),
                QrSession {
                    jar: new_device_jar(),
                    created_at: now_ts(),
                    generation: before,
                },
            ));
        }
        assert!(peek_session(qr_id).is_some());
        invalidate_qr();
        assert!(QR_GENERATION.load(Ordering::Acquire) > before);
        assert!(
            peek_session(qr_id).is_none(),
            "手动保存或删除虎牙账号时必须使旧扫码会话失效"
        );
    }

    #[test]
    fn callback_url_encodes_ticket() {
        let encoded = page_encode("abc+/=");
        assert!(!encoded.contains('+'));
        assert!(!encoded.contains('/'));
        assert!(!encoded.contains('='));
    }

    #[test]
    fn pending_login_resumes_without_repeating_callback_and_is_cleared_on_cancel() {
        let qr_id = "unit-pending-login-resume";
        let mut jar = new_device_jar();
        jar.insert("udb_uid".into(), "42".into());
        jar.insert("udb_biztoken".into(), "token".into());
        store_pending_login(qr_id, &jar);
        assert_eq!(
            peek_pending_login(qr_id).and_then(|saved| saved.get("udb_uid").cloned()),
            Some("42".into())
        );
        {
            let mut sessions = lock_sessions();
            sessions.push((
                qr_id.to_string(),
                QrSession {
                    jar: new_device_jar(),
                    created_at: now_ts(),
                    generation: QR_GENERATION.load(Ordering::Acquire),
                },
            ));
        }
        qr_cancel(qr_id);
        assert!(peek_pending_login(qr_id).is_none());
        assert!(peek_session(qr_id).is_none());
    }

    #[test]
    fn huya_network_keeps_five_hop_policy_and_explicit_cookie_headers() {
        let source = include_str!("huya_auth.rs");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        let compact: String = production
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            !production.contains(".send()"),
            "虎牙账号请求必须统一走 P2H execute"
        );
        assert!(!production.contains("hy_client"));
        assert!(compact.contains("http::execute(\"huya\",Purpose::Account"));
        let execute_block = production
            .split("async fn execute_huya")
            .nth(1)
            .unwrap()
            .split("fn base_headers")
            .next()
            .unwrap();
        assert!(execute_block.contains("5,"), "虎牙认证最多 5 跳");
        assert!(
            compact.contains("post_huya(&format!(\"{LOGIN_API}/credLogin\"),&body,cookie,false)")
        );
        assert!(compact
            .contains("post_huya(&format!(\"{LOGIN_API}/cookieExchange\"),&body,cookie,false)"));
        assert!(compact.contains("get_huya(&callback,&jar_cookie(&jar),false)"));
        assert!(compact.contains(
            "post_huya(&format!(\"{QR_API}/tryQrLogin\"),&body,&jar_cookie(&session.jar),false"
        ));
    }

    #[test]
    fn short_cookie_logged_out_refreshes_silently_and_only_invalid_marks_expired() {
        assert_eq!(
            short_cookie_action(true),
            ShortCookieAction::SilentRefresh,
            "有 udb_cred 时短 Cookie 校验失败不能先标过期"
        );
        assert_eq!(short_cookie_action(false), ShortCookieAction::MarkExpired);
        assert_eq!(
            silent_refresh_outcome(&RefreshOutcome::Refreshed),
            SilentRefreshOutcome::KeptOk
        );
        assert_eq!(
            silent_refresh_outcome(&RefreshOutcome::Fresh),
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
}
