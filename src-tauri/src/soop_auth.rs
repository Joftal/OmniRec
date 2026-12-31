//! SOOP sign-in. Never replay a password submission with an unknown outcome.
//! Only persistent cookies and opaque Keychain / Credential Manager references enter the sealed column.
mod journal;
mod recovery;
pub(crate) use recovery::{recover, wait_for_session};
mod vault;

use crate::{
    account, credential,
    db::{now_ts, CredentialRow, Db},
    error::AppError,
    platform::{
        http,
        soop::{self, ID},
        PlatformError,
    },
    proxy::{self, Purpose},
    state::AppState,
};
use cookie_store::{serde::json as jar, CookieStore};
use omnirec_ipc::{CredentialInfo, RefreshStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::Duration,
};
use tauri::{AppHandle, Emitter, State};
use url::Url;
type Result<T> = std::result::Result<T, AppError>;
const LOGIN: &str = "https://login.sooplive.com/app/LoginAction.php";
const VERIFY: &str = "https://afevent2.sooplive.com/api/get_private_info.php";
const ORIGIN: &str = "https://play.sooplive.com";
// A regular cookie rotation should not interrupt an authorized media lease.
static IDENTITY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub(crate) fn identity() -> u64 {
    IDENTITY.load(std::sync::atomic::Ordering::Acquire)
}
#[cfg(test)]
pub(crate) static MEDIA_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(test)]
pub(crate) fn simulate_identity_change() {
    advance_identity();
}
fn advance_identity() {
    IDENTITY.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}
static SESSION: RwLock<Option<Active>> = RwLock::new(None);
static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static DB: OnceLock<std::sync::Weak<Db>> = OnceLock::new();
struct Active {
    uid: String,
    nick: String,
    jar: CookieStore,
}
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    cookies: Vec<u8>,
    reference: Option<String>,
}
impl Saved {
    fn parse(raw: &str) -> Result<Self> {
        serde_json::from_str(raw).map_err(|_| storage())
    }
    fn encode(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|_| storage())
    }
}
fn storage() -> AppError {
    AppError::Platform {
        code: "soop_storage",
        message: "SOOP 登录材料暂时无法读取或保存".into(),
    }
}
fn remember_failed() -> AppError {
    AppError::Platform {
        code: "soop_remember_failed",
        message: "无法记住 SOOP 登录信息，本次登录未生效，原绑定未改变。请检查设备凭据库或取消记住后重新登录".into(),
    }
}
fn stale() -> AppError {
    AppError::User("SOOP 登录操作已取消或账号已变化".into())
}
pub(crate) fn required() -> AppError {
    AppError::Platform {
        code: "soop_login",
        message: "请登录 SOOP 账号后重试".into(),
    }
}
fn identity_conflict() -> AppError {
    AppError::Platform {
        code: "soop_identity_conflict",
        message: "SOOP 当前会话身份与已绑定账号不一致，请手动重新登录确认".into(),
    }
}
fn expired_refresh_status(err: &AppError) -> RefreshStatus {
    let message = match err.code() {
        "soop_login" => None,
        "soop_challenge" => Some(
            crate::i18n::text(
                "请在 SOOP 官网完成追加验证后重新登录",
                "Complete additional verification on SOOP and sign in again",
            )
            .into(),
        ),
        "soop_credentials" => Some(
            crate::i18n::text(
                "已保存的 SOOP 账号或密码已失效，请重新登录",
                "Saved SOOP credentials were rejected. Sign in again",
            )
            .into(),
        ),
        "soop_identity_conflict" => Some(
            crate::i18n::text(
                "SOOP 会话身份与已绑定账号不一致，请手动重新登录确认",
                "SOOP session identity does not match the bound account. Sign in to confirm",
            )
            .into(),
        ),
        "soop_storage" => Some(
            crate::i18n::text(
                "SOOP 安全存储暂不可用，请解锁系统凭据库后重新登录",
                "SOOP credential store is unavailable. Unlock it and sign in again",
            )
            .into(),
        ),
        _ => Some(err.localized_message()),
    };
    RefreshStatus {
        checked_at: now_ts(),
        outcome: "failed".into(),
        message,
        ..Default::default()
    }
}
// Account maintenance starts before the webview is built. Give its notice
// listener the same startup window as the other account checks, without
// delaying verification or blocking the first recording.
static NOTICE_READY: OnceLock<std::time::Instant> = OnceLock::new();

pub fn init(app: &AppHandle, db: &Arc<Db>, path: &std::path::Path) {
    let _ = NOTICE_READY.set(std::time::Instant::now() + Duration::from_secs(5));
    vault::init(path);
    if !journal::recover(db) {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = app.emit(
                crate::recorder::EVENT_APP_NOTICE,
                omnirec_ipc::AppNotice {
                    kind: "soop_storage_pending".into(),
                    host_name: "SOOP".into(),
                    ..Default::default()
                },
            );
        });
    }
    let _ = DB.set(Arc::downgrade(db));
    let _ = APP.set(app.clone());
}
pub fn remembered(raw: &str) -> bool {
    Saved::parse(raw).is_ok_and(|v| v.reference.is_some())
}
fn header(j: &CookieStore, url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
        || !matches!(
            u.host_str(),
            Some("live.sooplive.com" | "afevent2.sooplive.com" | "myapi.sooplive.com")
        )
    {
        return None;
    }
    let s = j
        .get_request_values(&u)
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    (!s.is_empty()).then_some(s)
}
fn same_request_cookies(a: &CookieStore, b: &CookieStore) -> bool {
    [
        VERIFY,
        soop::LIVE,
        crate::platform::soop_follow::LIST,
        crate::platform::soop_follow::GROUPS,
    ]
    .iter()
    .all(|url| header(a, url) == header(b, url))
}
pub fn cookie(url: &str) -> Option<String> {
    if !credential::is_ok(ID) {
        return None;
    }
    let active = SESSION.read().ok()?;
    header(&active.as_ref()?.jar, url)
}
fn absorb(j: &mut CookieStore, r: &reqwest::Response) {
    for h in r.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = h.to_str() {
            let _ = j.parse(s, r.url());
        }
    }
}
async fn verify(j: &mut CookieStore) -> Result<Option<(String, String)>> {
    let Some(c) = header(j, VERIFY) else {
        return Ok(None);
    };
    let req = http::client()
        .get(VERIFY)
        .header("Cookie", c)
        .header("Origin", ORIGIN)
        .header("Referer", format!("{ORIGIN}/"));
    let r = http::execute(ID, Purpose::Account, req, true, 0).await?;
    let mut candidate = j.clone();
    absorb(&mut candidate, &r);
    let v = soop::read(r).await?;
    let identity = verified_identity(&v)?;
    if identity.is_some() {
        *j = candidate;
    }
    Ok(identity)
}
fn verified_identity(v: &serde_json::Value) -> Result<Option<(String, String)>> {
    let id = v["CHANNEL"]["LOGIN_ID"]
        .as_str()
        .ok_or_else(soop::malformed)?;
    if soop::text(&v["CHANNEL"]["IS_LOGIN"]) == "-1" {
        return if id.is_empty() {
            Ok(None)
        } else {
            Err(soop::malformed().into())
        };
    }
    if !soop::valid_id(id) {
        return Err(soop::malformed().into());
    }
    Ok(Some((
        id.to_owned(),
        soop::text(&v["CHANNEL"]["LOGIN_NICK"]),
    )))
}
// Never pass a response-supplied URL, message, or challenge material to the webview.
fn verification_required(body: &serde_json::Value) -> bool {
    [
        "REQUIRE_VERIFICATION",
        "NEED_VERIFY",
        "NEED_CAPTCHA",
        "require_verification",
    ]
    .iter()
    .any(|key| soop::flag(&body[key]))
        || ["VERIFY_URL", "AUTH_URL", "CAPTCHA_URL"].iter().any(|key| {
            body[key]
                .as_str()
                .and_then(|s| Url::parse(s).ok())
                .is_some_and(|url| {
                    url.scheme() == "https"
                        && url.host_str().is_some_and(|h| h.ends_with(".sooplive.com"))
                })
        })
}

fn login_failure(body: &serde_json::Value) -> AppError {
    let code = soop::text(&body["ERROR_CODE"]).to_ascii_uppercase();
    let (code, message) = if verification_required(body) {
        ("soop_challenge", "请在 SOOP 官网完成追加验证后返回")
    } else if matches!(
        code.as_str(),
        "INVALID_PASSWORD" | "INVALID_CREDENTIALS" | "WRONG_PASSWORD"
    ) {
        ("soop_credentials", "SOOP 账号或密码错误，请重新输入")
    } else if matches!(
        code.as_str(),
        "TEMPORARILY_UNAVAILABLE" | "SERVICE_UNAVAILABLE" | "SERVER_ERROR"
    ) {
        ("soop_unavailable", "SOOP 登录服务暂时不可用，请稍后重试")
    } else {
        (
            "soop_verification",
            "SOOP 登录未通过，请检查账号密码或在官网完成验证后重试",
        )
    };
    AppError::Platform {
        code,
        message: message.into(),
    }
}
#[derive(Clone, Copy)]
enum AccountRequest {
    Verify,
    SubmitLogin,
}

impl AccountRequest {
    fn retry_delay(self, code: &str, attempt: usize) -> Option<Duration> {
        let retryable = match self {
            Self::Verify => matches!(code, "network" | "proxy_unavailable" | "platform_upstream"),
            // A password POST is retryable only when the transport proved the
            // request was never sent. A received 503 is ambiguous and must not
            // submit the credentials a second time.
            Self::SubmitLogin => code == "soop_submit_unsent",
        };
        if !retryable {
            return None;
        }
        [2, 6].get(attempt).copied().map(Duration::from_secs)
    }

    async fn run<T, F: std::future::Future<Output = Result<T>>>(
        self,
        key: (u64, u64),
        mut send: impl FnMut() -> F,
    ) -> Result<T> {
        let mut attempt = 0;
        loop {
            if key != recovery::key() {
                return Err(stale());
            }
            let err = match send().await {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            let Some(delay) = self.retry_delay(err.code(), attempt) else {
                return Err(err);
            };
            attempt += 1;
            tokio::time::sleep(delay).await;
        }
    }
}

fn submit_unsent() -> AppError {
    AppError::Platform {
        code: "soop_submit_unsent",
        message: "SOOP 登录请求未发出，请稍后重试".into(),
    }
}

fn normalize_submit_error(err: AppError) -> AppError {
    if err.code() == "soop_submit_unsent" {
        AppError::Platform {
            code: "soop_unavailable",
            message: "SOOP 登录服务暂时不可用，请稍后重试".into(),
        }
    } else {
        err
    }
}

async fn verify_with_retry(
    j: &mut CookieStore,
    key: (u64, u64),
) -> Result<Option<(String, String)>> {
    let (jar, identity) = AccountRequest::Verify
        .run(key, || {
            let mut candidate = j.clone();
            async move {
                let identity = verify(&mut candidate).await?;
                Ok((candidate, identity))
            }
        })
        .await?;
    *j = jar;
    Ok(identity)
}

async fn submit_login(user: &str, password: &str) -> Result<CookieStore> {
    if !soop::valid_id(user) || password.is_empty() {
        return Err(required());
    }
    let fields = [
        ("szWork", "login"),
        ("szType", "json"),
        ("szUid", user),
        ("szPassword", password),
        ("isSaveId", "false"),
        ("isSavePw", "false"),
        ("isSaveJoin", "false"),
        ("isLoginRetain", "Y"),
    ];
    let req = http::client()
        .post(LOGIN)
        .header("Origin", ORIGIN)
        .header("Referer", format!("{ORIGIN}/"))
        .form(&fields);
    let mut j = CookieStore::default();
    let unavailable = || AppError::Platform {
        code: "soop_unavailable",
        message: "SOOP 登录服务暂时不可用，请稍后重试".into(),
    };
    let response = http::submit_once(ID, Purpose::Account, req)
        .await
        .map_err(|(e, unsent)| {
            if unsent {
                submit_unsent()
            } else {
                AppError::from(e)
            }
        })?;
    if response.status().as_u16() == 503 {
        return Err(unavailable());
    }
    absorb(&mut j, &response);
    let body = soop::read(response).await?;
    if soop::text(&body["RESULT"]) != "1" {
        return Err(login_failure(&body));
    }
    Ok(j)
}

async fn authenticate_auto(user: &str, password: &str, key: (u64, u64)) -> Result<Active> {
    let mut jar = AccountRequest::SubmitLogin
        .run(key, || submit_login(user, password))
        .await
        .map_err(normalize_submit_error)?;
    // A successful submission is never repeated because the read-only verification failed.
    let verified = verify_with_retry(&mut jar, key).await?;
    confirmed_login(user, jar, verified)
}

async fn authenticate(user: &str, password: &str) -> Result<Active> {
    let mut jar = submit_login(user, password)
        .await
        .map_err(normalize_submit_error)?;
    let verified = verify(&mut jar).await?;
    confirmed_login(user, jar, verified)
}

fn confirmed_login(
    user: &str,
    j: CookieStore,
    verified: Option<(String, String)>,
) -> Result<Active> {
    let (uid, nick) = match verified {
        Some((id, nick)) if id.eq_ignore_ascii_case(user) => (id, nick),
        Some(_) => return Err(identity_conflict()),
        None => return Err(required()),
    };
    Ok(Active { uid, nick, jar: j })
}
fn persist(
    db: &Db,
    active: Active,
    reference: Option<String>,
    automatic: bool,
) -> Result<CredentialInfo> {
    let mut cookies = Vec::new();
    jar::save(&active.jar, &mut cookies).map_err(|_| storage())?;
    let cookie = Saved { cookies, reference }.encode()?;
    let row = CredentialRow {
        platform: ID.into(),
        account_id: String::new(),
        uid: active.uid.clone(),
        account_name: if active.nick.is_empty() {
            active.uid.clone()
        } else {
            active.nick.clone()
        },
        avatar: soop::avatar(&active.uid),
        status: "ok".into(),
        updated_at: now_ts(),
        cookie,
    };
    db.save_login(&row, None)?;
    {
        let mut current = SESSION.write().unwrap_or_else(|e| e.into_inner());
        if current.as_ref().map(|s| &s.uid) != Some(&active.uid) {
            advance_identity();
        }
        if !automatic {
            crate::platform::soop_follow::invalidate();
        }
        // Install the jar before publishing its new generation to the broker.
        // Session-only cookies are intentionally absent from the persistent jar.
        let publish = !credential::is_ok(ID)
            || credential::get(ID).as_deref() != Some(&row.cookie)
            || current
                .as_ref()
                .is_none_or(|old| !same_request_cookies(&old.jar, &active.jar));
        *current = Some(active);
        if publish {
            credential::set(ID, &row.cookie);
        }
    }
    account::save_refresh_status(
        db,
        ID,
        &RefreshStatus {
            checked_at: now_ts(),
            outcome: "fresh".into(),
            ..Default::default()
        },
    );
    Ok(account::info_for_row(db, &row))
}
fn notify(app: &AppHandle) {
    account::clear_platform_stream_cache(app, ID);
    account::emit_account_refresh(app);
}
fn row(db: &Db) -> Result<CredentialRow> {
    db.credentials()?
        .into_iter()
        .find(|r| r.platform == ID)
        .ok_or_else(required)
}
fn clear_active() {
    advance_identity();
    crate::platform::soop_follow::invalidate();
    *SESSION.write().unwrap_or_else(|e| e.into_inner()) = None;
    active_rooms()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}
pub fn unbind(db: &Db) -> Result<()> {
    let _guard = account::credential_write_guard();
    account::begin_login_operation_locked(ID);
    let previous = credential::get(ID)
        .as_deref()
        .map(Saved::parse)
        .transpose()?
        .and_then(|s| s.reference);
    journal::track(db, previous.as_deref())?;
    db.delete_credential(ID)?;
    clear_active();
    credential::remove(ID);
    journal::retire(db, previous.as_deref());
    Ok(())
}

// Never enter the binding transaction if the requested durable save failed.
async fn prepare_reference<F>(
    remember: bool,
    prepare: impl FnOnce() -> Result<F>,
) -> Result<Option<String>>
where
    F: FnOnce() -> Result<String> + Send + 'static,
{
    if !remember {
        return Ok(None);
    }
    let save = prepare()?;
    tokio::task::spawn_blocking(save)
        .await
        .map_err(|_| remember_failed())?
        .map(Some)
        .map_err(|err| match err.code() {
            "soop_storage_capacity" => err,
            _ => remember_failed(),
        })
}

#[tauri::command]
pub async fn soop_login(
    app: AppHandle,
    state: State<'_, AppState>,
    username: String,
    password: String,
    remember: bool,
) -> Result<CredentialInfo> {
    let _busy = BUSY
        .try_lock()
        .map_err(|_| AppError::User("SOOP 正在检查账号，请稍后重试".into()))?;
    let route = http::route_for(ID, Purpose::Account, None)?;
    let seq = account::begin_login_operation(ID);
    let user = username.trim();
    let active = http::scoped(route.clone(), authenticate(user, &password)).await?;
    if account::current_login_operation(ID) != seq || !proxy::manager().current(&route) {
        return Err(stale());
    }
    // An OS prompt must not hold the global write lock or prevent cancellation.
    let reference = prepare_reference(remember, || {
        let data = serde_json::to_vec(&(user, &password)).map_err(|_| storage())?;
        let db = state.db.clone();
        Ok(move || journal::put(&db, &data))
    })
    .await?;
    let committed = account::commit_login_operation(ID, seq, || {
        if !proxy::manager().current(&route) {
            return Err(stale());
        }
        let previous = credential::get(ID)
            .as_deref()
            .map(Saved::parse)
            .transpose()?
            .and_then(|s| s.reference);
        journal::track(&state.db, previous.as_deref())?;
        let info = persist(&state.db, active, reference.clone(), false)?;
        active_rooms()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok((info, previous))
    })
    .and_then(|result| result.ok_or_else(stale));
    let (info, previous) = match committed {
        Ok(pair) => pair,
        Err(e) => {
            journal::retire(&state.db, reference.as_deref());
            return Err(e);
        }
    };
    journal::committed(&state.db, reference.as_deref());
    journal::retire(&state.db, previous.as_deref());
    soop::access::clear_after_login();
    notify(&app);
    state
        .recorder
        .recheck_all_quality(&app, state.broker.clone(), ID, "soop_login");
    Ok(info)
}
#[tauri::command]
pub fn soop_cancel_login() {
    account::begin_login_operation(ID);
}
#[tauri::command]
pub async fn soop_forget(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    {
        let _guard = account::credential_write_guard();
        account::begin_login_operation_locked(ID);
        let mut row = row(&state.db)?;
        let mut saved = Saved::parse(&row.cookie)?;
        if let Some(key) = saved.reference.take() {
            journal::track(&state.db, Some(&key))?;
            row.cookie = saved.encode()?;
            state.db.save_login(&row, None)?;
            credential::set(ID, &row.cookie);
            credential::set_status(ID, &row.status);
            journal::retire(&state.db, Some(&key));
        }
    }
    notify(&app);
    Ok(())
}
static APP: OnceLock<AppHandle> = OnceLock::new();
pub(crate) fn account_blocked() -> bool {
    credential::has(ID) && !credential::is_ok(ID)
}
pub(crate) fn verifying() -> bool {
    identity_pending() && recovery::checking()
}

async fn check_once(db: &Db, app: &AppHandle, flight: &recovery::Flight) -> Result<()> {
    let _busy = BUSY.lock().await;
    let key = flight.key;
    if key != recovery::key() {
        return Err(stale());
    }
    let seq = key.0;
    let was_active = credential::is_ok(ID);
    if was_active && identity_pending() {
        account::emit_account_refresh(app);
    }
    let result = check_session(db, app, key).await;
    if let Err(err) = &result {
        let _guard = account::credential_write_guard();
        // Keep the last good identity on transport errors, and never write
        // a delayed failure onto a replacement account or an unbound profile.
        if seq != account::current_login_operation(ID) {
            return result;
        }
        if was_active && !credential::is_ok(ID) {
            clear_active();
            account::save_refresh_status(db, ID, &expired_refresh_status(err));
            // One notice per transition, after any permitted recovery attempt.
            let notice = omnirec_ipc::AppNotice {
                kind: "credential_expired".into(),
                waiting_count: Some(flight.affected()),
                detail: Some(ID.into()),
                host_name: "SOOP".into(),
                ..Default::default()
            };
            if let Some(delay) = NOTICE_READY
                .get()
                .and_then(|at| at.checked_duration_since(std::time::Instant::now()))
            {
                let app = app.clone();
                let generation = credential::generation(ID);
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(delay).await;
                    if credential::generation(ID) == generation && account_blocked() {
                        let _ = app.emit(crate::recorder::EVENT_APP_NOTICE, notice);
                    }
                });
            } else {
                let _ = app.emit(crate::recorder::EVENT_APP_NOTICE, notice);
            }
        } else if credential::is_ok(ID) {
            account::save_refresh_status(
                db,
                ID,
                &RefreshStatus {
                    checked_at: now_ts(),
                    outcome: "failed".into(),
                    message: Some(
                        crate::i18n::text(
                            "SOOP 暂时无法验证",
                            "SOOP verification is temporarily unavailable",
                        )
                        .into(),
                    ),
                    ..Default::default()
                },
            );
        }
    }
    result
}

async fn check_session(db: &Db, app: &AppHandle, key: (u64, u64)) -> Result<()> {
    let seq = key.0;
    let row = row(db)?;
    if row.status == "expired" {
        return Err(required());
    }
    let saved = Saved::parse(&row.cookie)?;
    let route = http::route_for(ID, Purpose::Account, None)?;
    let existing = SESSION.read().ok().and_then(|s| {
        s.as_ref()
            .filter(|a| a.uid == row.uid)
            .map(|a| a.jar.clone())
    });
    let mut j = match existing {
        Some(j) => j,
        None => jar::load(saved.cookies.as_slice()).map_err(|_| storage())?,
    };
    let identity = http::scoped(route.clone(), verify_with_retry(&mut j, key)).await?;
    let previous = credential::generation(ID);
    let current = || {
        credential::get(ID).as_deref() == Some(row.cookie.as_str())
            && proxy::manager().current(&route)
            && account::current_login_operation(ID) == seq
    };
    let active = if let Some((uid, nick)) = identity.as_ref().filter(|(uid, _)| uid == &row.uid) {
        Active {
            uid: uid.clone(),
            nick: nick.clone(),
            jar: j,
        }
    } else {
        // Persist the lock before submission. Suspend cookie and room-secret use
        // immediately, but retain same-account, same-broadcast grants until completion.
        {
            let _guard = account::credential_write_guard();
            if !current() {
                return Err(stale());
            }
            if !db.update_credential_profile(
                ID,
                "expired",
                &row.account_name,
                row.avatar.as_deref(),
                now_ts(),
            )? {
                return Err(stale());
            }
            credential::set_status(ID, "expired");
            let prior = self::identity();
            advance_identity();
            soop::access::suspend(prior, self::identity());
            // The preview cannot be imported while the credential is suspended.
            // Only a confirmed renewal of the same UID may reuse its selections.
        }
        notify(app);
        let data = if identity.is_none() {
            saved.reference.as_deref().map(vault::read).transpose()?
        } else {
            return Err(identity_conflict());
        };
        let (user, password): (String, String) =
            serde_json::from_slice(&data.ok_or_else(required)?).map_err(|_| storage())?;
        if !user.eq_ignore_ascii_case(&row.uid) {
            return Err(identity_conflict());
        }
        if !current() {
            return Err(stale());
        }
        http::scoped(route.clone(), authenticate_auto(&user, &password, key)).await?
    };
    {
        let _guard = account::credential_write_guard();
        if !current() || active.uid != row.uid {
            return Err(stale());
        }
        let starting = SESSION.read().unwrap_or_else(|e| e.into_inner()).is_none();
        persist(db, active, saved.reference, true)?;
        if !starting && previous != credential::generation(ID) {
            crate::platform::soop_follow::renew_preview(previous, credential::generation(ID));
        }
        if starting || previous != credential::generation(ID) {
            soop::access::session_restored();
        }
    }
    if previous != credential::generation(ID) {
        account::clear_platform_stream_cache(app, ID);
    }
    Ok(())
}
#[tauri::command]
pub async fn soop_verify(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    recovery::check(&state.db, &app).await
}
pub async fn maintenance(db: Arc<Db>, app: AppHandle) {
    loop {
        if credential::is_ok(ID) {
            let _ = recovery::check(&db, &app).await;
        }
        tokio::time::sleep(Duration::from_secs(1800)).await;
    }
}

struct PendingView {
    room_id: String,
    epoch: u64,
    granted_at: std::time::Instant,
}
impl PendingView {
    fn current(&self, room_id: &str, epoch: u64) -> bool {
        self.room_id == room_id
            && self.epoch == epoch
            && self.granted_at.elapsed() < Duration::from_secs(90)
    }
}
struct RoomGrant {
    awaiting_view: Option<PendingView>,
    broadcast: String,
    value: String,
}
impl RoomGrant {
    fn take_view(&mut self, id: &str, epoch: u64) -> Option<String> {
        if !self.awaiting_view.as_ref()?.current(id, epoch) {
            return None;
        }
        self.awaiting_view = None;
        Some(self.broadcast.clone())
    }
}
fn active_rooms() -> &'static Mutex<HashMap<String, RoomGrant>> {
    static ROOMS: OnceLock<Mutex<HashMap<String, RoomGrant>>> = OnceLock::new();
    ROOMS.get_or_init(Default::default)
}
fn awaiting_view_in(
    rooms: &HashMap<String, RoomGrant>,
    room: &omnirec_ipc::RoomRecord,
    key: &str,
    epoch: u64,
) -> bool {
    if room.platform != ID {
        return false;
    }
    rooms.get(key).is_some_and(|grant| {
        room.internal_room_id.as_ref() == Some(&grant.broadcast)
            && grant
                .awaiting_view
                .as_ref()
                .is_some_and(|pending| pending.current(&room.id, epoch))
    })
}
pub(crate) fn awaiting_view(room: &omnirec_ipc::RoomRecord) -> bool {
    if room.platform != ID {
        return false;
    }
    let key = binding(&room.room_key);
    let epoch = crate::monitor::room_epoch(&room.id);
    let rooms = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
    awaiting_view_in(&rooms, room, &key, epoch)
}
/// Only an accepted first frame may consume a pending watch grant. An ordinary
/// poll can resume after a failed/abandoned player without changing user rules.
pub(crate) fn decoded_view(app: &AppHandle, state: &AppState, id: &str) {
    let epoch = crate::monitor::room_epoch(id);
    let owner = identity();
    let token = {
        let mut grants = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
        grants.iter_mut().find_map(|(key, grant)| {
            grant
                .take_view(id, epoch)
                .map(|broadcast| (key.clone(), broadcast))
        })
    };
    let Some((key, broadcast)) = token else {
        return;
    };
    let (app, db, broker, recorder, id) = (
        app.clone(),
        state.db.clone(),
        state.broker.clone(),
        state.recorder.clone(),
        id.to_owned(),
    );
    tauri::async_runtime::spawn(async move {
        let Ok(Some(room)) = db.get_room(&id) else {
            return;
        };
        if room.platform != ID
            || room.removed_at.is_some()
            || !room.is_live
            || !room.auto_record
            || room.monitor_paused
            || room.internal_room_id.as_ref() != Some(&broadcast)
            || crate::monitor::room_epoch(&id) != epoch
            || owner != identity()
            || binding(&room.room_key) != key
            || !crate::monitor::soop_budget::still_enabled(&db)
            || access_denied(&room)
        {
            return;
        }
        crate::monitor::recheck_soop_view(&app, &db, &broker, &recorder, &room, epoch, owner).await;
    });
}
pub(crate) fn access_denied(room: &omnirec_ipc::RoomRecord) -> bool {
    soop::access::record_block(room).is_some()
}
fn binding_for(uid: &str, id: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(format!("{uid}/{id}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("soop.room.{hash}")
}
fn binding(id: &str) -> String {
    let guard = SESSION.read().unwrap_or_else(|e| e.into_inner());
    let uid = guard.as_ref().map(|s| s.uid.as_str()).unwrap_or_default();
    binding_for(uid, id)
}
fn room_db() -> Result<Arc<Db>> {
    DB.get().and_then(|db| db.upgrade()).ok_or_else(storage)
}
fn saved_room(db: &Db, k: &str) -> Result<Option<String>> {
    Ok(db.get_setting(k)?.filter(|s| !s.is_empty()))
}
fn identity_pending() -> bool {
    credential::has(ID)
        && (!credential::is_ok(ID) || SESSION.read().map(|s| s.is_none()).unwrap_or(true))
}

fn room_password_status_in(
    db: &Db,
    rooms: &HashMap<String, RoomGrant>,
    room: &omnirec_ipc::RoomRecord,
    key: &str,
) -> Result<&'static str> {
    match saved_room(db, key)? {
        Some(value) if value.starts_with('!') => Ok("locked"),
        Some(value) if value.starts_with('?') => Ok("suspended"),
        Some(_) => Ok("saved"),
        None if rooms
            .get(key)
            .is_some_and(|g| Some(&g.broadcast) == room.internal_room_id.as_ref()) =>
        {
            Ok("temporary")
        }
        None => Ok("none"),
    }
}

#[tauri::command]
pub fn soop_room_password_status(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<&'static str> {
    let room = state
        .db
        .get_room(&room_id)?
        .filter(|r| r.platform == ID && r.removed_at.is_none())
        .ok_or_else(stale)?;
    if identity_pending() {
        return Err(required());
    }
    let key = binding(&room.room_key);
    let rooms = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
    room_password_status_in(&state.db, &rooms, &room, &key)
}

fn resolve_room_password_in(
    db: &Db,
    rooms: &mut HashMap<String, RoomGrant>,
    key: &str,
    no: &str,
    read_vault: impl Fn(&str) -> Result<Vec<u8>>,
) -> std::result::Result<Option<String>, PlatformError> {
    if let Some(g) = rooms.get(key).filter(|g| g.broadcast == no) {
        return Ok(Some(g.value.clone()));
    }
    rooms.remove(key);
    let err = || soop::upstream(-611, "SOOP 房间密码暂不可用");
    let Some(reference) = saved_room(db, key).map_err(|_| err())? else {
        return Ok(None);
    };
    if reference.starts_with('?') {
        return Err(soop::upstream(-605, "请确认是否重新启用 SOOP 房间密码"));
    }
    if reference.starts_with('!') {
        return Err(soop::upstream(-607, "SOOP 已保存的房间密码已锁止"));
    }
    load_room_secret_with(key, &reference, read_vault)
        .map(Some)
        .map_err(|_| err())
}

pub fn room_password(id: &str, no: &str) -> std::result::Result<Option<String>, PlatformError> {
    if identity_pending() {
        return Err(soop::upstream(-606, "请先确认 SOOP 账号"));
    }
    let key = binding(id);
    let mut rooms = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = rooms.get(&key).filter(|g| g.broadcast == no) {
        return Ok(Some(g.value.clone()));
    }
    rooms.remove(&key);
    drop(rooms);
    let err = || soop::upstream(-611, "SOOP 房间密码暂不可用");
    let db = room_db().map_err(|_| err())?;
    let mut empty = HashMap::new();
    resolve_room_password_in(&db, &mut empty, &key, no, vault::read)
}

fn load_room_secret_with(
    key: &str,
    reference: &str,
    read_vault: impl Fn(&str) -> Result<Vec<u8>>,
) -> Result<String> {
    let data = read_vault(reference)?;
    let (owner, value): (String, String) = serde_json::from_slice(&data).map_err(|_| storage())?;
    if owner != key {
        return Err(storage());
    }
    Ok(value)
}

fn load_room_secret(key: &str, reference: &str) -> Result<String> {
    load_room_secret_with(key, reference, vault::read)
}

fn evict_matching_grant(
    rooms: &mut HashMap<String, RoomGrant>,
    key: &str,
    no: &str,
    password: &str,
) -> bool {
    if let Some(grant) = rooms.get(key) {
        if grant.broadcast != no || grant.value != password {
            return false;
        }
        rooms.remove(key);
    }
    true
}

fn reject_room_with(
    db: &Db,
    id: &str,
    key: &str,
    no: &str,
    password: &str,
    evict_active: impl FnOnce() -> bool,
    read_vault: impl Fn(&str) -> Result<Vec<u8>>,
) {
    let Ok(Some(current)) = db.find_room(ID, id) else {
        return;
    };
    if current.removed_at.is_some()
        || !current.is_live
        || current.internal_room_id.as_deref() != Some(no)
    {
        return;
    }
    if !evict_active() {
        return;
    }
    if let Ok(Some(r)) = saved_room(db, key) {
        if !r.starts_with(['!', '?'])
            && read_vault(&r)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<(String, String)>(&bytes).ok())
                .is_some_and(|(k, p)| k == key && p == password)
        {
            let _ = db.set_setting(key, &format!("!{r}"));
        }
    }
}

#[cfg(test)]
fn reject_room_in(
    db: &Db,
    rooms: &mut HashMap<String, RoomGrant>,
    id: &str,
    key: &str,
    no: &str,
    password: &str,
    read_vault: impl Fn(&str) -> Result<Vec<u8>>,
) {
    reject_room_with(
        db,
        id,
        key,
        no,
        password,
        || evict_matching_grant(rooms, key, no, password),
        read_vault,
    );
}

pub fn reject_room(id: &str, no: &str, password: &str, owner: u64) {
    let _guard = account::credential_write_guard();
    if owner != identity() {
        return;
    }
    let Ok(db) = room_db() else { return };
    let key = binding(id);
    reject_room_with(
        &db,
        id,
        &key,
        no,
        password,
        || {
            let mut rooms = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
            evict_matching_grant(&mut rooms, &key, no, password)
        },
        vault::read,
    );
}
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoomPasswordResult {
    Ok,
    TemporaryOnly,
    CleanupPending,
}

// Commit the new reference before removing the old one. Failure to save must not
// undo a successful per-broadcast grant or unlock an older, rejected password.
fn save_room_reference(
    previous: Option<&str>,
    put: impl FnOnce() -> Result<String>,
    commit: impl FnOnce(&str) -> Result<()>,
    delete: impl Fn(&str) -> Result<()>,
) -> RoomPasswordResult {
    let Ok(reference) = put() else {
        return RoomPasswordResult::TemporaryOnly;
    };
    if commit(&reference).is_err() {
        let _ = delete(&reference);
        return RoomPasswordResult::TemporaryOnly;
    }
    if let Some(old) = previous {
        if delete(old.trim_start_matches(['!', '?'])).is_err() {
            return RoomPasswordResult::CleanupPending;
        }
    }
    RoomPasswordResult::Ok
}

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GrantAction {
    Manual,
    Watch,
}

#[tauri::command]
pub async fn soop_room_password(
    app: AppHandle,
    state: State<'_, AppState>,
    room_id: String,
    password: Option<String>,
    remember: bool,
    action: Option<GrantAction>,
    resume: Option<bool>,
) -> Result<RoomPasswordResult> {
    let room = state
        .db
        .get_room(&room_id)?
        .filter(|r| r.platform == ID && r.removed_at.is_none())
        .ok_or_else(stale)?;
    let id = &room.room_key;
    let watching = action == Some(GrantAction::Watch);
    let operation = account::current_login_operation(ID);
    wait_for_session(Some(id)).await;
    if operation != account::current_login_operation(ID) {
        return Err(stale());
    }
    if identity_pending() {
        return Err(required());
    }
    let epoch = crate::monitor::room_epoch(&room_id);
    let mut generation = credential::generation(ID);
    let mut owner = identity();
    let key = binding(id);
    let previous = saved_room(&state.db, &key)?;
    let resume_key = if resume.unwrap_or(false) {
        if remember || password.is_some() {
            return Err(stale());
        }
        Some(
            previous
                .as_deref()
                .and_then(|v| v.strip_prefix('?'))
                .ok_or_else(stale)?,
        )
    } else {
        None
    };
    let password = match resume_key {
        Some(reference) => Some(load_room_secret(&key, reference)?),
        None => password,
    };
    let verified = if let Some(value) = password {
        let route = http::route_for(ID, Purpose::Stream, None)?;
        if owner != identity() || generation != credential::generation(ID) || key != binding(id) {
            return Err(stale());
        }
        let mut plan = http::scoped(route.clone(), soop::plan(id, 0, Some(&value))).await;
        if matches!(plan, Err(PlatformError::Upstream { code: -606, .. }))
            && operation == account::current_login_operation(ID)
            && generation != credential::generation(ID)
            && credential::is_ok(ID)
        {
            generation = credential::generation(ID);
            owner = identity();
            plan = http::scoped(
                route.clone(),
                soop::plan_after_recovery(id, 0, Some(&value)),
            )
            .await;
        }
        if let (Some(reference), Err(PlatformError::Upstream { code: -607, .. })) =
            (resume_key, &plan)
        {
            let _guard = account::credential_write_guard();
            if owner == identity()
                && generation == credential::generation(ID)
                && key == binding(id)
                && proxy::manager().current(&route)
                && crate::monitor::room_epoch(&room_id) == epoch
                && state.db.get_room(&room_id)?.is_some_and(|current| {
                    current.removed_at.is_none()
                        && current.internal_room_id == room.internal_room_id
                })
                && saved_room(&state.db, &key)? == previous
            {
                state.db.set_setting(&key, &format!("!{reference}"))?;
            }
        }
        let plan = plan?;
        if !proxy::manager().current(&route) {
            return Err(stale());
        }
        let broadcast = plan
            .groups
            .first()
            .and_then(|g| g.candidates.first())
            .and_then(|c| c.attrs.get("broadNo"))
            .cloned()
            .ok_or_else(stale)?;
        let awaiting_view = watching.then(|| PendingView {
            room_id: room_id.clone(),
            epoch,
            granted_at: std::time::Instant::now(),
        });
        Some(RoomGrant {
            broadcast,
            value,
            awaiting_view,
        })
    } else {
        None
    };
    let granted = verified.is_some();
    let mut outcome = RoomPasswordResult::Ok;
    {
        let _guard = account::credential_write_guard();
        if owner != identity()
            || generation != credential::generation(ID)
            || key != binding(id)
            || crate::monitor::room_epoch(&room_id) != epoch
            || state.db.room_removed(&room_id)?
        {
            return Err(stale());
        }
        let current = state.db.get_room(&room_id)?.ok_or_else(stale)?;
        if let Some(grant) = verified.as_ref() {
            if current
                .internal_room_id
                .as_ref()
                .is_some_and(|id| id != &grant.broadcast)
            {
                return Err(stale());
            }
        }
        let mut rooms = active_rooms().lock().unwrap_or_else(|e| e.into_inner());
        if saved_room(&state.db, &key)? != previous {
            return Err(stale());
        }
        if let Some(grant) = verified {
            if let Some(reference) = resume_key {
                state.db.set_setting(&key, reference)?;
            } else if remember {
                outcome = save_room_reference(
                    previous.as_deref(),
                    || {
                        let data =
                            serde_json::to_vec(&(&key, &grant.value)).map_err(|_| storage())?;
                        journal::track(&state.db, previous.as_deref())?;
                        journal::put(&state.db, &data)
                    },
                    |reference| {
                        state.db.set_setting(&key, reference)?;
                        journal::committed(&state.db, Some(reference));
                        Ok(())
                    },
                    |reference| journal::remove(&state.db, reference),
                );
            }
            rooms.insert(key, grant);
        } else {
            journal::track(&state.db, previous.as_deref())?;
            state.db.set_setting(&key, "")?;
            if previous
                .as_deref()
                .is_some_and(|old| journal::remove(&state.db, old).is_err())
            {
                outcome = RoomPasswordResult::CleanupPending;
            }
            rooms.remove(&key);
        }
    }
    // A watch-only authorization may have just confirmed recording is forbidden.
    soop::access::password_changed(&room.room_key);
    state.broker.invalidate(&crate::monitor::room_ref(&room));
    if granted
        && action.is_none()
        && room.auto_record
        && !room.monitor_paused
        && crate::monitor::soop_budget::still_enabled(&state.db)
    {
        // 授权已提交。后续监控查询的失败由监控行展示，不能让密码弹窗要求再次提交。
        crate::monitor::check_room(&app, &state.db, &state.broker, &state.recorder, &room).await;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn soop_refused_remember_does_not_commit_or_retry_without_consent() {
        let mut binding = Some("existing".to_string());
        let result = prepare_reference(true, || Ok(|| Err(storage())))
            .await
            .map(|r| binding = r);
        assert_eq!(result.unwrap_err().code(), "soop_remember_failed");
        assert_eq!(binding.as_deref(), Some("existing"));
        assert!(
            prepare_reference(false, || Ok(|| panic!("unexpected vault operation")))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn soop_view_wait_is_scoped_and_abandoned_requests_expire() {
        let mut pending = PendingView {
            room_id: "channel".into(),
            epoch: 7,
            granted_at: std::time::Instant::now(),
        };
        let mut grant = RoomGrant {
            awaiting_view: Some(PendingView {
                room_id: "channel".into(),
                epoch: 7,
                granted_at: pending.granted_at,
            }),
            broadcast: "10".into(),
            value: String::new(),
        };
        assert!(grant.take_view("channel", 8).is_none());
        assert_eq!(grant.take_view("channel", 7).as_deref(), Some("10"));
        assert!(grant.take_view("channel", 7).is_none());
        assert!(pending.current("channel", 7));
        assert!(!pending.current("other", 7));
        assert!(!pending.current("channel", 8));
        pending.granted_at -= Duration::from_secs(91);
        assert!(!pending.current("channel", 7));
    }
    #[test]
    fn soop_retry_budget_never_replays_an_ambiguous_password_submission() {
        use AccountRequest::*;
        for code in ["network", "proxy_unavailable", "platform_upstream"] {
            assert!(Verify.retry_delay(code, 0).is_some());
            assert_eq!(SubmitLogin.retry_delay(code, 0), None);
        }
        for code in [
            "soop_credentials",
            "soop_challenge",
            "soop_verification",
            "soop_identity_conflict",
            "platform_throttled",
            "parse",
            "proxy_stale",
        ] {
            assert_eq!(Verify.retry_delay(code, 0), None);
            assert_eq!(SubmitLogin.retry_delay(code, 0), None);
        }
        for (request, code) in [(SubmitLogin, "soop_submit_unsent"), (Verify, "network")] {
            assert_eq!(request.retry_delay(code, 0), Some(Duration::from_secs(2)));
            assert_eq!(request.retry_delay(code, 1), Some(Duration::from_secs(6)));
            assert_eq!(request.retry_delay(code, 2), None);
        }
        assert_eq!(SubmitLogin.retry_delay("soop_unavailable", 0), None);
    }

    #[test]
    fn soop_challenge_only_when_requested() {
        use serde_json::json;
        for (error, code) in [
            ("WRONG_PASSWORD", "soop_credentials"),
            ("SERVER_ERROR", "soop_unavailable"),
            ("OTHER", "soop_verification"),
        ] {
            assert!(
                matches!(login_failure(&json!({"ERROR_CODE":error})),AppError::Platform { code: actual,.. } if actual==code)
            );
        }
        assert!(matches!(
            login_failure(&json!({"NEED_VERIFY":true,"ERROR_CODE":"INVALID_PASSWORD"})),
            AppError::Platform {
                code: "soop_challenge",
                ..
            }
        ));
        assert!(verification_required(&json!({"NEED_VERIFY":"Y"})));
        assert!(verification_required(
            &json!({"AUTH_URL":"https://login.sooplive.com/"})
        ));
        assert!(!verification_required(
            &json!({"AUTH_URL":"https://sooplive.com.invalid/"})
        ));
        assert!(!verification_required(
            &json!({"RESULT":-1,"NEED_VERIFY":false})
        ));
    }
    #[test]
    fn soop_save_failure_never_unlinks_a_previous_reference() {
        use RoomPasswordResult::*;
        assert_eq!(
            save_room_reference(
                Some("!old"),
                || Err(storage()),
                |_| unreachable!(),
                |_| unreachable!()
            ),
            TemporaryOnly
        );
        let deleted = std::cell::RefCell::new(Vec::new());
        assert_eq!(
            save_room_reference(
                Some("!old"),
                || Result::Ok("new".into()),
                |_| Err(storage()),
                |r| {
                    deleted.borrow_mut().push(r.to_owned());
                    Result::Ok(())
                }
            ),
            TemporaryOnly
        );
        assert_eq!(*deleted.borrow(), ["new"]);
        assert_eq!(
            save_room_reference(
                Some("?old"),
                || Result::Ok("new".into()),
                |_| Result::Ok(()),
                |r| {
                    assert_eq!(r, "old");
                    Err(storage())
                }
            ),
            CleanupPending
        );
    }

    #[test]
    fn soop_identity_needs_independent_positive_evidence() {
        use serde_json::json;
        assert!(verified_identity(&json!({"RESULT":1})).is_err());
        assert!(
            verified_identity(&json!({"CHANNEL":{"LOGIN_ID":"","IS_LOGIN":-1}}))
                .unwrap()
                .is_none()
        );
        assert!(verified_identity(&json!({"CHANNEL":{"LOGIN_ID":"","IS_LOGIN":1}})).is_err());
        assert!(verified_identity(&json!({"CHANNEL":{"LOGIN_ID":"wrong","IS_LOGIN":-1}})).is_err());
        assert_eq!(
            verified_identity(
                &json!({"CHANNEL":{"LOGIN_ID":"001","LOGIN_NICK":"Name","IS_LOGIN":1}})
            )
            .unwrap(),
            Some(("001".into(), "Name".into()))
        );
    }
    #[test]
    fn soop_cookie_scope_and_persisted_lifetime() {
        let mut cookies = CookieStore::default();
        let login = Url::parse(LOGIN).unwrap();
        cookies
            .parse(
                "sample=temporary; Domain=sooplive.com; Secure; Path=/",
                &login,
            )
            .unwrap();
        cookies
            .parse(
                "sample2=persistent; Max-Age=600; Domain=sooplive.com; Secure; Path=/api",
                &login,
            )
            .unwrap();
        cookies
            .parse("sample3=private; Secure; Path=/", &login)
            .unwrap();
        assert_eq!(
            header(&cookies, "https://live.sooplive.com/live").unwrap(),
            "sample=temporary"
        );
        assert!(header(&cookies, VERIFY).unwrap().contains("sample2="));
        for url in [
            "https://cdn.sooplive.com/api",
            "https://myapi.sooplive.com.invalid/api",
            "http://myapi.sooplive.com/api",
            "https://myapi.sooplive.com:8443/api",
        ] {
            assert!(header(&cookies, url).is_none());
        }
        let mut buf = Vec::new();
        jar::save(&cookies, &mut buf).unwrap();
        let restored = jar::load(buf.as_slice()).unwrap();
        assert_eq!(header(&restored, VERIFY).unwrap(), "sample2=persistent");
        assert!(same_request_cookies(&cookies, &cookies.clone()));
        assert!(!same_request_cookies(&cookies, &restored));
        assert!(!remembered(
            &Saved {
                cookies: buf,
                reference: None
            }
            .encode()
            .unwrap()
        ));
        assert!(Saved::parse("unexpected").is_err());
    }
    #[tokio::test]
    async fn soop_refuses_cookie_paste() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        assert!(account::save_cookie(&db, ID, "sample=invalid")
            .await
            .is_err());
        assert!(db.credentials().unwrap().is_empty());
    }
    #[test]
    fn soop_expired_refresh_status_records_actionable_recovery_reason() {
        let plain = expired_refresh_status(&required());
        assert_eq!(plain.outcome, "failed");
        assert!(plain.message.is_none());
        for err in [
            login_failure(&serde_json::json!({"NEED_VERIFY": true})),
            login_failure(&serde_json::json!({"ERROR_CODE": "WRONG_PASSWORD"})),
            identity_conflict(),
            storage(),
        ] {
            let status = expired_refresh_status(&err);
            assert_eq!(status.outcome, "failed");
            assert!(
                status.message.as_deref().is_some_and(|m| !m.is_empty()),
                "missing reason for {}",
                err.code()
            );
        }
    }

    fn make_soop_room(
        id: &str,
        room_key: &str,
        broad_no: Option<&str>,
        is_live: bool,
    ) -> omnirec_ipc::RoomRecord {
        omnirec_ipc::RoomRecord {
            soop_start_source: None,
            id: id.into(),
            platform: ID.into(),
            room_key: room_key.into(),
            canonical_url: format!("https://play.sooplive.com/{room_key}"),
            title: "SOOP Password Room".into(),
            host_name: "Host".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live,
            started_at: Some(1_700_000_000),
            online: Some(10),
            auto_record: true,
            monitor_paused: false,
            record_qn: 10000,
            view_qn: 0,
            record_line: None,
            last_checked_at: None,
            last_session_id: None,
            last_session_started_at: None,
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
            note: String::new(),
            tags: String::new(),
            title_include: None,
            title_exclude: None,
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: broad_no.map(str::to_string),
            removed_at: None,
        }
    }

    fn insert_soop_room(db: &Db, room: &omnirec_ipc::RoomRecord) -> omnirec_ipc::RoomRecord {
        let info = crate::platform::RoomInfo {
            host_name: room.host_name.clone(),
            room_name: room.title.clone(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: room.is_live,
            started_at: room.started_at,
            online: room.online,
            stable_id: Some(room.room_key.clone()),
            extra: match &room.internal_room_id {
                Some(no) => serde_json::json!({ "roomId": no }),
                None => serde_json::Value::Null,
            },
        };
        db.insert_room(room, &info).unwrap()
    }

    #[test]
    fn soop_room_password_full_state_machine_lifecycle() {
        use std::cell::RefCell;

        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let mut room = insert_soop_room(&db, &make_soop_room("rm-pw", "pwchan", Some("100"), true));
        let key_anon = binding_for("", "pwchan");
        let key_user_a = binding_for("alice", "pwchan");
        let key_user_b = binding_for("bob", "pwchan");
        assert_ne!(key_anon, key_user_a);
        assert_ne!(key_user_a, key_user_b);
        assert_ne!(key_anon, key_user_b);

        let vault: RefCell<HashMap<String, Vec<u8>>> = RefCell::new(HashMap::new());
        let read_vault = |r: &str| vault.borrow().get(r).cloned().ok_or_else(storage);
        let mut rooms: HashMap<String, RoomGrant> = HashMap::new();

        // 1. Initial state: none
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "none"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", read_vault).unwrap(),
            None
        );

        // 2. Temporary grant (remember=false): hits matching broadcast, evicts on broadcast switch,
        //    leaves DB & vault empty, and suppresses auto-record while PendingView is active.
        let epoch = 3;
        rooms.insert(
            key_user_a.clone(),
            RoomGrant {
                broadcast: "100".into(),
                value: "temp-pass".into(),
                awaiting_view: Some(PendingView {
                    room_id: room.id.clone(),
                    epoch,
                    granted_at: std::time::Instant::now(),
                }),
            },
        );
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "temporary"
        );
        assert!(awaiting_view_in(&rooms, &room, &key_user_a, epoch));
        assert!(!awaiting_view_in(&rooms, &room, &key_user_a, epoch + 1));
        assert_eq!(
            rooms
                .get_mut(&key_user_a)
                .unwrap()
                .take_view(&room.id, epoch)
                .as_deref(),
            Some("100")
        );
        assert!(!awaiting_view_in(&rooms, &room, &key_user_a, epoch));
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", read_vault).unwrap(),
            Some("temp-pass".into())
        );
        assert!(saved_room(&db, &key_user_a).unwrap().is_none());
        // Broadcast switches from 100 -> 101: status drops to none and resolver evicts stale grant.
        room.internal_room_id = Some("101".into());
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "none"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key_user_a, "101", read_vault).unwrap(),
            None
        );
        assert!(!rooms.contains_key(&key_user_a));
        room.internal_room_id = Some("100".into());

        // 3. Remembered grant (saved) + cold restart simulation + cross-account isolation
        let ref1 = uuid::Uuid::new_v4().to_string();
        let outcome = save_room_reference(
            None,
            || {
                let payload = serde_json::to_vec(&(&key_user_a, "secret-v1")).unwrap();
                vault.borrow_mut().insert(ref1.clone(), payload);
                Ok(ref1.clone())
            },
            |r| db.set_setting(&key_user_a, r),
            |r| {
                vault.borrow_mut().remove(r);
                Ok(())
            },
        );
        assert_eq!(outcome, RoomPasswordResult::Ok);
        // Simulate cold restart by keeping `rooms` completely empty.
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "saved"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", read_vault).unwrap(),
            Some("secret-v1".into())
        );
        // Another account (bob) cannot see alice's saved password or read a mismatched-owner vault item.
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_b).unwrap(),
            "none"
        );
        assert!(load_room_secret_with(&key_user_b, &ref1, read_vault).is_err());

        // 4. reject_room guards: mismatched broadcast or mismatched password must NOT lock.
        reject_room_in(
            &db,
            &mut rooms,
            "pwchan",
            &key_user_a,
            "999",
            "secret-v1",
            read_vault,
        );
        reject_room_in(
            &db,
            &mut rooms,
            "pwchan",
            &key_user_a,
            "100",
            "other-pass",
            read_vault,
        );
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "saved"
        );
        // Matching broadcast + matching saved password -> flips DB to !ref1 (locked) & evicts active grant.
        rooms.insert(
            key_user_a.clone(),
            RoomGrant {
                broadcast: "100".into(),
                value: "secret-v1".into(),
                awaiting_view: None,
            },
        );
        reject_room_in(
            &db,
            &mut rooms,
            "pwchan",
            &key_user_a,
            "100",
            "secret-v1",
            read_vault,
        );
        assert!(!rooms.contains_key(&key_user_a));
        assert_eq!(
            db.get_setting(&key_user_a).unwrap().as_deref(),
            Some(format!("!{ref1}").as_str())
        );
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "locked"
        );
        let locked_err = resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", |_| {
            panic!("locked password must not read vault")
        })
        .unwrap_err();
        assert!(matches!(
            locked_err,
            PlatformError::Upstream { code: -607, .. }
        ));
        assert_eq!(locked_err.code(), "soop_room_password_invalid");

        // 5. Re-save over locked reference atomically replaces ref1 with ref2 and retires ref1.
        let ref2 = uuid::Uuid::new_v4().to_string();
        let prev = saved_room(&db, &key_user_a).unwrap();
        let outcome = save_room_reference(
            prev.as_deref(),
            || {
                let payload = serde_json::to_vec(&(&key_user_a, "secret-v2")).unwrap();
                vault.borrow_mut().insert(ref2.clone(), payload);
                Ok(ref2.clone())
            },
            |r| db.set_setting(&key_user_a, r),
            |r| {
                vault.borrow_mut().remove(r);
                Ok(())
            },
        );
        assert_eq!(outcome, RoomPasswordResult::Ok);
        assert!(!vault.borrow().contains_key(&ref1));
        assert!(vault.borrow().contains_key(&ref2));
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "saved"
        );

        // 6. Account change suspends saved room password (?ref2) and blocks silent reuse (-605).
        let mut login = CredentialRow {
            platform: ID.into(),
            uid: "alice".into(),
            account_id: String::new(),
            account_name: "Alice".into(),
            avatar: None,
            status: "ok".into(),
            updated_at: 1,
            cookie: Saved::default().encode().unwrap(),
        };
        db.save_login(&login, None).unwrap();
        // Same-uid renewal keeps saved? Wait: initial login transitioned "" -> "alice", so ref2 got suspended!
        assert_eq!(
            db.get_setting(&key_user_a).unwrap().as_deref(),
            Some(format!("?{ref2}").as_str())
        );
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "suspended"
        );
        let suspended_err = resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", |_| {
            panic!("suspended password must not silently read vault")
        })
        .unwrap_err();
        assert!(matches!(
            suspended_err,
            PlatformError::Upstream { code: -605, .. }
        ));
        assert_eq!(suspended_err.code(), "soop_room_password");

        // Explicit resume succeeds -> restores plain ref2 (saved); same-uid renewal preserves it.
        db.set_setting(&key_user_a, &ref2).unwrap();
        db.save_login(&login, None).unwrap();
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "saved"
        );
        // Switching to bob suspends ref2 again (?ref2).
        login.uid = "bob".into();
        db.save_login(&login, None).unwrap();
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "suspended"
        );

        // 7. Forget clears DB setting, evicts memory grant, removes vault item -> none.
        db.set_setting(&key_user_a, "").unwrap();
        vault.borrow_mut().remove(&ref2);
        rooms.remove(&key_user_a);
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key_user_a).unwrap(),
            "none"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key_user_a, "100", read_vault).unwrap(),
            None
        );

        // 8. Offline or removed room never gets falsely locked by reject_room_in.
        let ref3 = uuid::Uuid::new_v4().to_string();
        vault.borrow_mut().insert(
            ref3.clone(),
            serde_json::to_vec(&(&key_user_a, "secret-v3")).unwrap(),
        );
        db.set_setting(&key_user_a, &ref3).unwrap();
        let offline = make_soop_room("rm-pw", "pwchan", Some("100"), false);
        insert_soop_room(&db, &offline);
        reject_room_in(
            &db,
            &mut rooms,
            "pwchan",
            &key_user_a,
            "100",
            "secret-v3",
            read_vault,
        );
        assert_eq!(
            db.get_setting(&key_user_a).unwrap().as_deref(),
            Some(ref3.as_str())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn soop_room_password_real_macos_keychain_saved_to_locked_and_forget() {
        struct KeychainCleanup {
            service: String,
            keys: Vec<String>,
        }
        impl Drop for KeychainCleanup {
            fn drop(&mut self) {
                for k in &self.keys {
                    let _ = vault::os_remove_for_test(&self.service, k);
                }
            }
        }
        let service = format!(
            "com.omnirec.desktop.soop.test.room.{}",
            uuid::Uuid::new_v4()
        );
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let room = insert_soop_room(
            &db,
            &make_soop_room("rm-kc", "ncwtcwt55891", Some("299620717"), true),
        );
        let key = binding_for("", "ncwtcwt55891");
        let ref_id = uuid::Uuid::new_v4().to_string();
        let mut cleanup = KeychainCleanup {
            service: service.clone(),
            keys: vec![ref_id.clone()],
        };
        let payload = serde_json::to_vec(&(&key, "real-kc-wrong-pw")).unwrap();
        vault::os_set_for_test(&service, &ref_id, &payload).unwrap();
        db.set_setting(&key, &ref_id).unwrap();

        let read_kc = |r: &str| vault::os_get_for_test(&service, r);
        let mut rooms = HashMap::new();

        // 1. Saved state resolves secret directly from real macOS Keychain
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key).unwrap(),
            "saved"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key, "299620717", read_kc).unwrap(),
            Some("real-kc-wrong-pw".into())
        );

        // 2. Upstream -607 -> reject_room_in verifies secret from real macOS Keychain & flips to !ref_id
        reject_room_in(
            &db,
            &mut rooms,
            "ncwtcwt55891",
            &key,
            "299620717",
            "real-kc-wrong-pw",
            read_kc,
        );
        assert_eq!(
            db.get_setting(&key).unwrap().as_deref(),
            Some(format!("!{ref_id}").as_str())
        );
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key).unwrap(),
            "locked"
        );

        // 3. Locked state rejects locally with -607 (soop_room_password_invalid) without reading Keychain
        let err = resolve_room_password_in(&db, &mut rooms, &key, "299620717", |_| {
            panic!("locked room must never call Keychain")
        })
        .unwrap_err();
        assert!(matches!(err, PlatformError::Upstream { code: -607, .. }));
        assert_eq!(err.code(), "soop_room_password_invalid");

        // 4. Forget clears DB and deletes real macOS Keychain entry -> status returns to none
        db.set_setting(&key, "").unwrap();
        vault::os_remove_for_test(&service, &ref_id).unwrap();
        cleanup.keys.clear();
        assert!(vault::os_get_for_test(&service, &ref_id).is_err());
        assert_eq!(
            room_password_status_in(&db, &rooms, &room, &key).unwrap(),
            "none"
        );
        assert_eq!(
            resolve_room_password_in(&db, &mut rooms, &key, "299620717", read_kc).unwrap(),
            None
        );
    }
}
