//! SOOP 一律用频道 ID 定位，直播编号只属于本场。媒体授权只存在于内存候选。
use super::{
    http, Codec, PlatformAdapter, PlatformError as Error, RoomInfo, RoomRef, StreamCandidate,
    StreamFormat, StreamGroup, StreamPlan,
};
use crate::{credential, proxy::Purpose, soop_auth};
use async_trait::async_trait;
use omnirec_ipc::QualityInfo;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use url::Url;

pub(crate) mod access;
pub struct Soop;
pub const ID: &str = "soop";
const PLAYER: &str = "https://play.sooplive.com";
pub(crate) const LIVE: &str = "https://live.sooplive.com/afreeca/player_live_api.php";

pub fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok_and(|n| n > 0)
}
pub fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
pub fn flag(v: &Value) -> bool {
    v.as_bool() == Some(true) || matches!(text(v).as_str(), "Y" | "1" | "true")
}
pub fn malformed() -> Error {
    Error::Parse("SOOP 响应不完整，请稍后重试".into())
}

fn resolve(input: &str) -> Option<RoomRef> {
    let id = if let Some(id) = input.strip_prefix("soop:") {
        id.to_owned()
    } else {
        if input.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }
        let u = Url::parse(input).ok()?;
        if !matches!(u.scheme(), "https" | "http")
            || !u.username().is_empty()
            || u.password().is_some()
            || u.port().is_some()
            || input.split(['?', '#']).next()?.contains(['\\', '%', '@'])
            || input
                .split(['?', '#'])
                .next()?
                .split('/')
                .any(|s| matches!(s, "." | ".."))
        {
            return None;
        }
        let path = u.path().strip_prefix('/')?;
        let pieces = path
            .strip_suffix('/')
            .unwrap_or(path)
            .split('/')
            .collect::<Vec<_>>();
        match (u.host_str()?, pieces.as_slice()) {
            ("www.sooplive.com", ["station", id]) | ("play.sooplive.com", [id]) => id.to_string(),
            ("play.sooplive.com", [id, n]) if number(n) => id.to_string(),
            _ => return None,
        }
    };
    if !valid_id(&id) {
        return None;
    }
    let canonical_url = format!("{PLAYER}/{id}");
    Some(RoomRef {
        platform: ID.into(),
        input: canonical_url.clone(),
        canonical_url,
        room_key: id,
    })
}

pub fn kst(v: &Value) -> Option<i64> {
    let raw = v.as_str()?.trim();
    if let Ok(timestamp) = raw.parse::<jiff::Timestamp>() {
        return Some(timestamp.as_second());
    }
    let dt = match raw.len() {
        16 => format!("{raw}:00"),
        19 => raw.into(),
        _ => return None,
    };
    let dt = dt.replace(' ', "T");
    Some(
        format!("{dt}+09:00")
            .parse::<jiff::Timestamp>()
            .ok()?
            .as_second(),
    )
}
pub(crate) fn start_source(v: &Value, station: bool) -> Option<&'static str> {
    let text = v.as_str()?.trim();
    kst(v)?;
    let seconds = text.as_bytes().get(16) == Some(&b':');
    Some(match (station, seconds) {
        (true, true) => "station_second",
        (true, false) => "station_minute",
        (false, true) => "favorite_second",
        (false, false) => "favorite_minute",
    })
}
pub(crate) fn prefer_start(
    old: Option<i64>,
    source: Option<&str>,
    new: Option<i64>,
    incoming: Option<&str>,
) -> bool {
    let Some(new) = new else {
        return false;
    };
    let Some(old) = old else {
        return true;
    };
    if new / 60 != old / 60 {
        return false;
    }
    let Some(incoming) = incoming else {
        return false;
    };
    match source {
        Some(s) => s.ends_with("_minute") && incoming.ends_with("_second"),
        None => new == old,
    }
}
pub fn image(v: &Value) -> Option<String> {
    let raw = v.as_str()?;
    let u = Url::parse(&if raw.starts_with("//") {
        format!("https:{raw}")
    } else {
        raw.to_owned()
    })
    .ok()?;
    (trusted(&u) && !raw.contains("blind_background") && u.query().is_none()).then(|| u.to_string())
}
fn trusted(u: &Url) -> bool {
    u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str().is_some_and(|s| s.ends_with(".sooplive.com"))
}
pub fn avatar(id: &str) -> Option<String> {
    let prefix = id.get(..2)?;
    Some(format!(
        "https://profile.img.sooplive.com/LOGO/{prefix}/{id}/{id}.jpg"
    ))
}
pub fn upstream(code: i64, message: &str) -> Error {
    Error::Upstream {
        code,
        message: message.into(),
    }
}
fn retry_after(raw: Option<&str>, now: std::time::SystemTime) -> u64 {
    let Some(raw) = raw.map(str::trim) else {
        return 30;
    };
    let secs = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        raw.parse::<u64>().ok()
    } else {
        httpdate::parse_http_date(raw)
            .ok()
            .and_then(|at| at.duration_since(now).ok())
            .map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0))
    };
    secs.unwrap_or(30).clamp(1, 86400)
}
pub async fn read(response: reqwest::Response) -> Result<Value, Error> {
    let code = response.status().as_u16();
    if code == 429 {
        let wait = retry_after(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok()),
            std::time::SystemTime::now(),
        );
        return Err(Error::SoopRateLimited { retry_after: wait });
    }
    if code != 200 {
        return Err(upstream(
            if matches!(code, 401 | 403) {
                -610
            } else {
                code as i64
            },
            "SOOP 请求未获允许或服务暂不可用",
        ));
    }
    let bytes = http::read_body_capped(response, "https://www.sooplive.com/").await?;
    serde_json::from_slice(&bytes).map_err(|_| malformed())
}
pub fn request(req: reqwest::RequestBuilder, url: &str, origin: &str) -> reqwest::RequestBuilder {
    let mut req = req
        .header("Origin", origin)
        .header("Referer", format!("{origin}/"));
    if let Some(cookie) = soop_auth::cookie(url) {
        req = req.header("Cookie", cookie)
    }
    req
}
pub fn info(id: &str, nick: &str, b: &Value, start: Option<i64>) -> Result<RoomInfo, Error> {
    if !valid_id(id) {
        return Err(malformed());
    }
    let live = !b.is_null();
    let no = text(&b["broad_no"]);
    let owner = text(&b["user_id"]);
    if live && (!number(&no) || (!owner.is_empty() && !owner.eq_ignore_ascii_case(id))) {
        return Err(malformed());
    }
    let adult = flag(&b["is_adult"])
        || text(&b["broad_grade"])
            .parse::<u32>()
            .is_ok_and(|grade| grade >= 19);
    let subscription = flag(&b["subscription_only"])
        || text(&b["subscription_only"])
            .parse::<u32>()
            .is_ok_and(|tier| tier > 0);
    let mut extra = json!({
        "soopId": id,
        "password": flag(&b["is_password"]),
        "subscription": subscription,
        "adult": adult,
    });
    if live {
        extra["roomId"] = json!(no);
        extra["soopViewBlocked"] = json!(access::denied(&b["can_watch"]));
        extra["soopRecordBlocked"] =
            json!(access::denied(&b["can_record"]) || flag(&b["recording_prohibited"]));
        extra["soopViewAllowed"] = json!(flag(&b["can_watch"]));
        extra["soopRecordAllowed"] = json!(
            flag(&b["can_record"])
                && !flag(&extra["soopRecordBlocked"])
                && !flag(&extra["soopViewBlocked"])
        );
        // Never deduce continuity from PBNO, identical times, a title, or a URL.
        let previous = text(&b["previous_broad_no"]);
        if flag(&b["is_rotation"])
            && number(&previous)
            && previous != no
            && owner.eq_ignore_ascii_case(id)
        {
            extra["soopRotatedFrom"] = json!(previous);
        }
    }
    let title = text(&b["broad_title"]);
    crate::scene::mark_title_from_response(&mut extra, live && !title.is_empty());
    crate::scene::mark_title_explicit_empty(
        &mut extra,
        live && b["broad_title"].as_str() == Some(""),
    );
    crate::scene::mark_started_at_from_response(&mut extra, live && start.is_some());
    let viewers = |name: &str| text(&b[name]).parse::<u64>().ok();
    Ok(RoomInfo {
        host_name: if nick.trim().is_empty() {
            id.into()
        } else {
            nick.into()
        },
        room_name: title,
        avatar_url: avatar(id),
        cover_url: image(&b["broad_img"])
            .or_else(|| live.then(|| format!("https://liveimg.sooplive.com/m/{no}"))),
        area_name: b["broad_cate_name"].as_str().map(str::to_owned),
        is_live: live,
        started_at: start.filter(|_| live),
        online: viewers("current_sum_viewer")
            .or_else(|| viewers("total_view_cnt"))
            .or_else(|| viewers("pc_view_cnt")?.checked_add(viewers("mobile_view_cnt")?)),
        stable_id: Some(id.into()),
        extra,
    })
}
pub(crate) fn rotation_from(info: &RoomInfo) -> Option<&str> {
    info.is_live
        .then(|| info.extra["soopRotatedFrom"].as_str())
        .flatten()
}
fn parse_station(id: &str, v: &Value) -> Result<RoomInfo, Error> {
    let owner = text(&v["station"]["user_id"]);
    if !owner.eq_ignore_ascii_case(id) {
        return Err(malformed());
    }
    let b = v.get("broad").ok_or_else(malformed)?;
    let mut room = info(
        &owner,
        &text(&v["station"]["user_nick"]),
        b,
        kst(&v["station"]["broad_start"]),
    )?;
    if room.started_at.is_some() {
        room.extra["soopStartSource"] = json!(start_source(&v["station"]["broad_start"], true));
    }
    room.avatar_url = image(&v["profile_image"]).or(room.avatar_url);
    Ok(room)
}
async fn station(id: &str, purpose: Purpose) -> Result<RoomInfo, Error> {
    if !valid_id(id) {
        return Err(malformed());
    }
    let url = format!("https://chapi.sooplive.com/api/{id}/station");
    let r = http::execute(
        ID,
        purpose,
        http::client()
            .get(url)
            .header("Referer", "https://www.sooplive.com/"),
        true,
        0,
    )
    .await?;
    if matches!(r.status().as_u16(), 404 | 515) {
        return Err(Error::RoomNotFound(id.into()));
    }
    parse_station(id, &read(r).await?)
}
async fn channel_raw(
    id: &str,
    no: &str,
    quality: Option<&str>,
    password: &str,
) -> Result<Value, Error> {
    let mut fields = vec![
        ("from_api", "0"),
        ("mode", "landing"),
        ("player_type", "html5"),
        ("stream_type", "common"),
        ("bid", id),
        ("bno", no),
        ("pwd", password),
        ("type", if quality.is_some() { "aid" } else { "live" }),
    ];
    if let Some(q) = quality {
        fields.push(("quality", q))
    }
    let req = request(http::client().post(LIVE).form(&fields), LIVE, PLAYER);
    let response = http::execute(ID, Purpose::Stream, req, false, 0).await?;
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(upstream(-610, "SOOP 请求未获允许或服务暂不可用"));
    }
    let body = read(response).await?;
    body.get("CHANNEL")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(malformed)
}

async fn channel(
    id: &str,
    no: &str,
    quality: Option<&str>,
    password: &str,
) -> Result<Value, Error> {
    let c = channel_raw(id, no, quality, password).await?;
    if quality.is_none() && is_bare_result_zero(&c) {
        return Err(Error::NotLive);
    }
    channel_response(&c, !password.is_empty()).map(|()| c)
}

fn is_bare_result_zero(c: &Value) -> bool {
    text(&c["RESULT"]) == "0"
        && text(&c["ERROR_CODE"]).is_empty()
        && !flag(&c["BROAD_ENDED"])
        && !flag(&c["REGION_BLOCKED"])
        && !flag(&c["AGE_VERIFICATION_REQUIRED"])
        && !flag(&c["SUBSCRIPTION_REQUIRED"])
        && !flag(&c["WRONG_ROOM_PASSWORD"])
        && !flag(&c["DRM"])
        && !access::denied(&c["CAN_WATCH"])
        && !access::record_blocked(&Value::Null, c)
}

/// Real SOOP `player_live_api.php?type=aid` returns bare `{"CHANNEL":{"RESULT":0}}`
/// both when a submitted room password is wrong and when the broadcast just ended.
/// Re-checking `type=live` distinguishes a confirmed live password mismatch (`-607`)
/// from stream end (`NotLive`), password removal (`-609`), or other restrictions.
fn classify_password_aid_zero(
    room_extra: &Value,
    id: &str,
    no: &str,
    recording: bool,
    confirm_live: &Value,
) -> Error {
    if is_bare_result_zero(confirm_live) {
        return Error::NotLive;
    }
    if let Err(err) = channel_response(confirm_live, false) {
        return err;
    }
    if text(&confirm_live["BNO"]) != no || !text(&confirm_live["BJID"]).eq_ignore_ascii_case(id) {
        return Error::NotLive;
    }
    if let Err(err) = access::check(room_extra, confirm_live, recording) {
        return err;
    }
    if !flag(&confirm_live["BPWD"]) {
        return upstream(-609, "SOOP 房间已不需要密码，请刷新");
    }
    if access::record_blocked(room_extra, confirm_live) {
        return if recording {
            upstream(-612, "SOOP 本场不允许录制")
        } else {
            upstream(-605, "SOOP 需要房间密码")
        };
    }
    upstream(-607, "SOOP 房间密码未通过验证")
}
// Restriction flags describe the actual refusal, not merely an adult or paid room.
// Never lock a saved secret based on a generic failure from a protected channel.
fn channel_response(c: &Value, submitted: bool) -> Result<(), Error> {
    let result = text(&c["RESULT"]);
    let reason = text(&c["ERROR_CODE"]).to_ascii_uppercase();
    let matches = |code: &str| reason == code || result == code;
    if matches("SERVICE_UNAVAILABLE") || matches("SERVER_ERROR") {
        return Err(upstream(-618, "SOOP 服务暂时不可用"));
    }
    if matches("BROAD_ENDED") || matches("NOT_LIVE") || flag(&c["BROAD_ENDED"]) {
        return Err(Error::NotLive);
    }
    if matches("REGION_BLOCKED") || flag(&c["REGION_BLOCKED"]) {
        return Err(upstream(-616, "SOOP 所在地区不可用"));
    }
    if matches("AGE_VERIFICATION_REQUIRED") || flag(&c["AGE_VERIFICATION_REQUIRED"]) {
        return Err(upstream(-615, "SOOP 需要年龄验证"));
    }
    if result == "-14" || matches("SUBSCRIPTION_REQUIRED") || flag(&c["SUBSCRIPTION_REQUIRED"]) {
        return Err(upstream(-614, "SOOP 需要订阅权限"));
    }
    if result == "-6" || matches("LOGIN_REQUIRED") {
        return Err(upstream(-606, "SOOP 需要账号登录或追加验证"));
    }
    access::check(&Value::Null, c, false)?;
    if matches("WRONG_ROOM_PASSWORD")
        || matches("INVALID_ROOM_PASSWORD")
        || flag(&c["WRONG_ROOM_PASSWORD"])
    {
        if access::record_blocked(&Value::Null, c) {
            // A mixed response cannot prove a wrong password. Keep the recording
            // prohibition out of the viewing role and do not lock the secret.
            return Err(if super::recording_selection() {
                upstream(-612, "SOOP 本场不允许录制")
            } else {
                upstream(-605, "SOOP 需要房间密码")
            });
        }
        return Err(if submitted {
            upstream(-607, "SOOP 房间密码未通过验证")
        } else {
            upstream(-605, "SOOP 需要房间密码")
        });
    }
    if matches("PASSWORD_REQUIRED") {
        return Err(upstream(-605, "SOOP 需要房间密码"));
    }
    match result.as_str() {
        "1" => Ok(()),
        "" => Err(malformed()),
        _ => Err(upstream(
            -608,
            "SOOP 尚未确认媒体访问资格，请刷新房态后重试",
        )),
    }
}
// A secondary preset encodes its height above a non-zero, five-digit name suffix.
// A vanished preset must still be comparable with today's catalog.
pub(crate) fn preset_height(qn: u32) -> Option<u32> {
    let height = if qn >= 100_000 {
        if qn.is_multiple_of(100_000) {
            return None;
        }
        qn / 100_000
    } else {
        qn
    };
    (1..10_000).contains(&height).then_some(height)
}

fn presets(c: &Value) -> Vec<(String, QualityInfo)> {
    let mut out = Vec::new();
    let mut names = std::collections::HashMap::new();
    let mut ambiguous = std::collections::HashSet::new();
    for item in c["VIEWPRESET"].as_array().into_iter().flatten() {
        let name = text(&item["name"]);
        if !valid_id(&name) || name == "auto" {
            continue;
        }
        let label = text(&item["label"]);
        let height = text(&item["label_resolution"])
            .parse::<u32>()
            .ok()
            .or_else(|| label.trim_end_matches('p').parse().ok());
        let Some(qn) = height.filter(|h| (1..10000).contains(h)) else {
            continue;
        };
        let codec = text(&item["vcodec"]).to_ascii_lowercase();
        if let Some(previous) = names.insert(name.clone(), (qn, codec.clone())) {
            if previous != (qn, codec.clone()) {
                ambiguous.insert(name);
            }
            continue;
        }
        let quality = QualityInfo {
            qn,
            label: if label.is_empty() {
                format!("{qn}p")
            } else {
                label
            },
            available: true,
            rank_kbps: text(&item["bps"]).parse().ok(),
            codec: (!codec.is_empty()).then_some(codec),
            ..Default::default()
        };
        out.push((name, quality));
    }
    // A named preset can share a resolution with a different source. Keep a
    // stable sub-ID based on the upstream name, independent of order and bitrate.
    out.sort_by(|(a, x), (b, y)| {
        y.qn.cmp(&x.qn)
            .then_with(|| (b == "original").cmp(&(a == "original")))
            .then_with(|| a.cmp(b))
    });
    // Only the original keeps the legacy height-only key. Other presets
    // retain their name suffix even when all siblings disappear.
    out.retain(|(name, _)| !ambiguous.contains(name));
    let mut counts = std::collections::HashMap::new();
    for (name, q) in &mut out {
        if name != "original" {
            let suffix = name
                .bytes()
                .fold(0u32, |h, v| h.wrapping_mul(31).wrapping_add(v as u32))
                % 99999
                + 1;
            q.qn = q.qn * 100000 + suffix;
            q.label = format!("{} · {}", q.label, name);
        }
        *counts.entry(q.qn).or_insert(0usize) += 1;
    }
    // An ambiguous request key cannot safely select either conflicting name.
    out.retain(|(_, q)| counts[&q.qn] == 1);
    out
}
// Prefer the exact sub-tier, then the same height, lower tiers in descending
// order and finally the nearest higher one. Never change the user's preference.
fn tier_order(presets: &[(String, QualityInfo)], qn: u32) -> Vec<usize> {
    let target = preset_height(qn).unwrap_or(u32::MAX);
    let mut order: Vec<_> = (0..presets.len()).collect();
    order.sort_by_key(|&i| {
        let n = presets[i].1.qn;
        let height = preset_height(n).unwrap_or_default();
        (n != qn, height > target, height.abs_diff(target))
    });
    order
}
fn tier_unavailable(err: &Error) -> bool {
    matches!(
        err,
        Error::StreamNotReady(_)
            | Error::Upstream {
                code: 404 | 410 | 502 | 503 | 504,
                ..
            }
    )
}
async fn try_tiers<T, F: std::future::Future<Output = Result<T, Error>>>(
    order: Vec<usize>,
    mut request: impl FnMut(usize) -> F,
) -> Result<(usize, T), Error> {
    for index in order {
        match request(index).await {
            Ok(value) => return Ok((index, value)),
            Err(e) if tier_unavailable(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(Error::StreamNotReady("SOOP".into()))
}
pub(crate) async fn plan(id: &str, qn: u32, explicit: Option<&str>) -> Result<StreamPlan, Error> {
    Box::pin(resolve_plan(id, qn, explicit, true)).await
}

/// Re-check a password room after the shared account flight renewed the
/// session. This path deliberately cannot start another account check.
pub(crate) async fn plan_after_recovery(
    id: &str,
    qn: u32,
    explicit: Option<&str>,
) -> Result<StreamPlan, Error> {
    Box::pin(resolve_plan(id, qn, explicit, false)).await
}

// A refusal of the renewed session must not submit another login for the same lookup.
pub(crate) async fn replay_plan(id: &str, qn: u32) -> Result<StreamPlan, Error> {
    Box::pin(resolve_plan(id, qn, None, false)).await
}

// Recorders waiting for a shared login resume through plan(), while failed
// lookups use replay_plan(). Both compete for the same network slots.
static PLAN_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);

async fn resolve_plan(
    id: &str,
    qn: u32,
    explicit: Option<&str>,
    recover: bool,
) -> Result<StreamPlan, Error> {
    let version = credential::generation(ID);
    let identity = soop_auth::identity();
    let operation = crate::account::current_login_operation(ID);
    let started = std::time::Instant::now();
    let room = {
        let _slot = PLAN_SLOTS
            .acquire()
            .await
            .expect("SOOP plan gate never closes");
        if version != credential::generation(ID)
            || identity != soop_auth::identity()
            || operation != crate::account::current_login_operation(ID)
        {
            return Err(upstream(-606, "SOOP 登录状态已变化，请重新取流"));
        }
        station(id, Purpose::Stream).await?
    };
    if !room.is_live {
        return Err(Error::NotLive);
    }
    let id = room.stable_id.as_deref().ok_or_else(malformed)?;
    let no = text(&room.extra["roomId"]);
    let recording = super::recording_selection();
    let result = resolve_live(
        &room, id, &no, qn, explicit, version, identity, recording, started,
    )
    .await;
    // Only the authenticated player endpoint can request a session check.
    // The broker re-enters with the new generation, scene and route. No old
    // grant or rejected room password is replayed in the previous scope.
    if recover
        && matches!(
            result,
            Err(Error::Upstream {
                code: -606 | -610,
                ..
            })
        )
    {
        soop_auth::recover(version, Some(id)).await?;
        if soop_auth::account_blocked() && version != credential::generation(ID) {
            let failure = Err(upstream(-606, "请先登录 SOOP"));
            access::observe_at(
                id,
                &room.extra,
                soop_auth::identity(),
                recording,
                &failure,
                started,
            )?;
            return failure;
        }
    }
    if version != credential::generation(ID) || identity != soop_auth::identity() {
        return Err(upstream(-606, "SOOP 登录状态已变化，请重新取流"));
    }
    if explicit.is_none() || result.is_err() {
        access::observe_at(id, &room.extra, identity, recording, &result, started)?;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn resolve_live(
    room: &RoomInfo,
    id: &str,
    no: &str,
    qn: u32,
    explicit: Option<&str>,
    version: u64,
    identity: u64,
    recording: bool,
    started: std::time::Instant,
) -> Result<StreamPlan, Error> {
    let check = |channel: &Value| {
        if version != credential::generation(ID) || identity != soop_auth::identity() {
            return Err(malformed());
        }
        if !recording && access::record_blocked(&room.extra, channel) {
            access::observe_at(
                id,
                &room.extra,
                identity,
                true,
                &Err(upstream(-612, "")),
                started,
            )?;
        }
        access::check(&room.extra, channel, recording)
    };
    check(&Value::Null)?;
    let c = channel(id, no, None, "").await?;
    if text(&c["BNO"]) != no || !text(&c["BJID"]).eq_ignore_ascii_case(id) {
        return Err(malformed());
    }
    check(&c)?;
    let pw = flag(&c["BPWD"]) || flag(&room.extra["password"]);
    if explicit.is_some() && !pw {
        return Err(upstream(-609, "SOOP 房间已不需要密码，请刷新"));
    }
    // Do not race two password attempts when viewing and recording start together.
    static ROOM_AUTH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let authorization = if pw {
        Some(ROOM_AUTH.lock().await)
    } else {
        None
    };
    // Do not occupy a stream slot while waiting for the single password-room
    // lock. Public rooms must continue to make progress during that wait.
    let _slot = PLAN_SLOTS
        .acquire()
        .await
        .expect("SOOP plan gate never closes");
    if version != credential::generation(ID) || identity != soop_auth::identity() {
        return Err(malformed());
    }
    let saved = if pw && explicit.is_none() {
        soop_auth::room_password(id, no)?
    } else {
        None
    };
    let password = if pw {
        explicit
            .or(saved.as_deref())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| upstream(-605, "SOOP 需要房间密码"))?
    } else {
        ""
    };
    let presets = presets(&c);
    let height = |n| preset_height(n).unwrap_or(0);
    let order = tier_order(&presets, qn);
    let manager = Url::parse(&text(&c["RMD"])).map_err(|_| malformed())?;
    if !trusted(&manager)
        || !manager
            .host_str()
            .is_some_and(|h| h.starts_with("livestream-manager"))
    {
        return Err(malformed());
    }
    let cdn = text(&c["CDN"]);
    let rt = ["gs_cdn", "lg_cdn"]
        .into_iter()
        .find(|k| cdn.contains(k))
        .map(|k| format!("{k}_pc_web"))
        .unwrap_or(cdn);
    if version != credential::generation(ID) || identity != soop_auth::identity() {
        return Err(malformed());
    }
    let route_revision = crate::proxy::manager().revision(ID, Purpose::Stream);
    let selected = try_tiers(order, |i| {
        let name = &presets[i].0;
        let manager = &manager;
        let rt = &rt;
        async move {
            if version != credential::generation(ID) || identity != soop_auth::identity() {
                return Err(malformed());
            }
            let grant = channel_raw(id, no, Some(name), password).await?;
            if pw && !password.is_empty() && is_bare_result_zero(&grant) {
                let confirm = channel_raw(id, no, None, "").await?;
                if route_revision != crate::proxy::manager().revision(ID, Purpose::Stream)
                    || version != credential::generation(ID)
                    || identity != soop_auth::identity()
                {
                    return Err(malformed());
                }
                return Err(classify_password_aid_zero(
                    &room.extra,
                    id,
                    no,
                    recording,
                    &confirm,
                ));
            }
            channel_response(&grant, !password.is_empty())?;
            check(&grant)?;
            let aid = text(&grant["AID"]);
            if aid.is_empty() {
                return Err(Error::StreamNotReady("SOOP".into()));
            }
            if version != credential::generation(ID) || identity != soop_auth::identity() {
                return Err(malformed());
            }
            let mut assign = manager
                .join("/broad_stream_assign.html")
                .map_err(|_| malformed())?;
            assign
                .query_pairs_mut()
                .append_pair("return_type", rt)
                .append_pair("broad_key", &format!("{no}-common-{name}-hls"));
            let req = http::client()
                .get(assign)
                .header("Referer", format!("{PLAYER}/"));
            let v = read(http::execute(ID, Purpose::Stream, req, true, 0).await?)
                .await
                .map_err(|e| match e {
                    Error::Upstream { code: -610, .. } => upstream(-608, "SOOP 媒体地址分配被拒绝"),
                    other => other,
                })?;
            let value = text(&v["view_url"]);
            if value.is_empty() {
                if !v["error"].is_null() || v.get("result").is_some_and(|r| !flag(r)) {
                    return Err(malformed());
                }
                return Err(Error::StreamNotReady("SOOP".into()));
            }
            let mut url = Url::parse(&value).map_err(|_| malformed())?;
            if !trusted(&url) {
                return Err(malformed());
            }
            url.query_pairs_mut().append_pair("aid", &aid);
            Ok(url)
        }
    })
    .await;
    if route_revision != crate::proxy::manager().revision(ID, Purpose::Stream)
        || version != credential::generation(ID)
        || identity != soop_auth::identity()
    {
        return Err(malformed());
    }
    if saved.is_some() && matches!(selected, Err(Error::Upstream { code: -607, .. })) {
        soop_auth::reject_room(id, no, password, identity);
    }
    drop(authorization);
    let (idx, url) = selected?;
    let (name, q) = &presets[idx];
    let headers = BTreeMap::from([
        ("Referer".into(), format!("{PLAYER}/")),
        ("Origin".into(), PLAYER.into()),
        ("User-Agent".into(), http::USER_AGENT.into()),
    ]);
    let mut attrs = BTreeMap::from([
        ("qn".into(), q.qn.to_string()),
        ("broadNo".into(), no.to_owned()),
    ]);
    let adult_channel = flag(&room.extra["adult"])
        || flag(&c["IS_ADULT"])
        || text(&c["GRADE"])
            .parse::<u32>()
            .is_ok_and(|grade| grade >= 19);
    let subscription_channel = flag(&room.extra["subscription"])
        || text(&c["P_MIN_TIER"])
            .parse::<u32>()
            .is_ok_and(|tier| tier > 0);
    if pw || subscription_channel || adult_channel || flag(&c["BPAID"]) {
        attrs.insert("soopIdentity".into(), identity.to_string());
    }
    let candidate = StreamCandidate {
        id: format!("soop-{name}"),
        name: q.label.clone(),
        weight: height(q.qn) as f64,
        format: StreamFormat::Hls,
        codec: Some(match q.codec.as_deref() {
            Some("h264") => Codec::H264,
            Some("hevc" | "h265") => Codec::H265,
            Some("av1") => Codec::Av1,
            _ => Codec::Unknown,
        }),
        height: Some(height(q.qn)),
        width: None,
        fps: None,
        bitrate_kbps: q.rank_kbps,
        url: Some(url.to_string()),
        headers,
        attrs,
    };
    Ok(StreamPlan {
        groups: vec![StreamGroup {
            name: "SOOP".into(),
            priority: 0,
            candidates: vec![candidate],
        }],
        qualities: presets.into_iter().map(|(_, v)| v).collect(),
    })
}
#[async_trait]
impl PlatformAdapter for Soop {
    fn id(&self) -> super::PlatformId {
        ID
    }
    fn matches(&self, u: &Url) -> bool {
        matches!(u.host_str(), Some("www.sooplive.com" | "play.sooplive.com"))
    }
    fn resolve(&self, input: &str) -> Option<RoomRef> {
        resolve(input)
    }
    async fn room_info(&self, room: &RoomRef) -> Result<RoomInfo, Error> {
        station(&room.room_key, Purpose::Room).await
    }
    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, Error> {
        plan(&room.room_key, qn, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn soop_resumed_and_replayed_plans_share_slots_and_release_on_cancel_or_error() {
        // Invalid IDs fail immediately at station() without making HTTP requests.
        let held = PLAN_SLOTS.try_acquire_many(16).unwrap();
        let mut waiting = Vec::new();
        for i in 0..1024 {
            let mut request = Box::pin(async move {
                match i % 3 {
                    0 => plan("", 0, None).await,
                    1 => replay_plan("", 0).await,
                    _ => plan("", 0, Some("")).await,
                }
            });
            assert!(futures_util::poll!(&mut request).is_pending());
            waiting.push(request);
        }
        drop(held);
        assert_eq!(PLAN_SLOTS.available_permits(), 0);
        // Cancel both admitted requests and waiters. Let Tokio yield as needed
        // while draining a queue larger than its cooperative scheduling budget.
        waiting.drain(..32);
        let results = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures_util::future::join_all(waiting),
        )
        .await
        .expect("no SOOP request should remain blocked");
        assert!(results.iter().all(Result::is_err));
        assert_eq!(PLAN_SLOTS.available_permits(), 16);
    }

    #[tokio::test]
    async fn soop_fallback_stops_on_first_success_or_non_media_failure() {
        let mut calls = Vec::new();
        let result = try_tiers(vec![2, 1, 0, 3], |i| {
            calls.push(i);
            async move {
                match i {
                    2 => Err(upstream(503, "")),
                    1 => Err(Error::StreamNotReady("SOOP".into())),
                    _ => Ok("ready"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls, [2, 1, 0]);
        assert_eq!(result, (0, "ready"));
        for code in [-613, -612, -610, -607, -606, -605, 401, 403, 429] {
            calls.clear();
            let result = try_tiers::<(), _>(vec![1, 0], |i| {
                calls.push(i);
                std::future::ready(Err(upstream(code, "")))
            })
            .await;
            assert!(matches!(result, Err(Error::Upstream {code: c, ..}) if c == code));
            assert_eq!(calls, [1]);
        }
        let failed = try_tiers::<(), _>(vec![2, 1, 0], |_| async { Err(upstream(410, "")) }).await;
        assert!(matches!(failed, Err(Error::StreamNotReady(_))));
    }
    #[test]
    fn soop_unavailable_tiers_are_bounded_and_never_retry_auth() {
        let tiers = presets(
            &json!({"VIEWPRESET":[{"name":"hd","label":"720p"},{"name":"sd","label":"360p"},{"name":"original","label":"1080p"},{"name":"mid","label":"540p"}]}),
        );
        let order = |q| {
            tier_order(&tiers, q)
                .into_iter()
                .map(|i| preset_height(tiers[i].1.qn).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(720), [720, 540, 360, 1080]);
        assert_eq!(order(480), [360, 540, 720, 1080]);
        assert_eq!(order(180), [360, 540, 720, 1080]);
        assert_eq!(order(40000), [1080, 720, 540, 360]);
        for code in [-606, -607, -608, -610, -612, 401, 403, 429] {
            assert!(!tier_unavailable(&upstream(code, "")))
        }
        assert!(tier_unavailable(&upstream(503, "")));
        assert!(tier_unavailable(&Error::StreamNotReady("SOOP".into())));
    }
    #[tokio::test]
    async fn soop_http_429_reads_headers_before_json_and_does_not_retry_locally() {
        for (value, wait) in [
            (Some("2"), 2),
            (Some("800"), 800),
            (None, 30),
            (Some("oops"), 30),
        ] {
            let mut builder = axum::http::Response::builder().status(429);
            if let Some(value) = value {
                builder = builder.header("Retry-After", value);
            }
            let response = reqwest::Response::from(builder.body("no JSON").unwrap());
            assert!(
                matches!(read(response).await, Err(Error::SoopRateLimited{retry_after}) if retry_after==wait)
            );
        }
    }
    #[test]
    fn soop_retry_after_accepts_seconds_and_dates_without_losing_429() {
        use std::time::{Duration, UNIX_EPOCH};
        let now = UNIX_EPOCH + Duration::from_secs(1767225600);
        let date = httpdate::fmt_http_date(now + Duration::from_secs(83));
        for (raw, expected) in [
            (Some(" 45 "), 45),
            (Some(date.as_str()), 83),
            (None, 30),
            (Some("bad"), 30),
            (Some("0"), 1),
            (Some("999999"), 86400),
        ] {
            let err = Error::SoopRateLimited {
                retry_after: retry_after(raw, now),
            };
            assert!(err.is_rate_limited() && err.prevents_alternate());
            assert_eq!(err.retry_after(), Some(expected));
        }
    }
    #[test]
    fn soop_resolves_channel_only() {
        for raw in [
            "soop:001a_B",
            "https://www.sooplive.com/station/001a_B",
            "https://play.sooplive.com/001a_B/1234?share=1",
        ] {
            let r = super::super::resolve_input(raw).unwrap();
            assert_eq!(r.room_key, "001a_B");
            assert_eq!(r.canonical_url, "https://play.sooplive.com/001a_B");
        }
        for raw in [
            "soop:",
            "soop:x/y",
            "https://play.sooplive.com.evil.example/a",
            "https://www.sooplive.com/my/favorite",
            "https://play.sooplive.com/a/b",
            "https://play.sooplive.com/a/../b",
            "https://play.sooplive.com/a%2Fb",
        ] {
            assert!(resolve(raw).is_none());
        }
    }
    #[test]
    fn soop_requires_consistent_channel_and_live_number() {
        let mut v = json!({"station":{"user_id":"a1","user_nick":"主播","broad_start":"2026-01-02 00:01:17"},"broad":{"broad_no":123,"user_id":"a1","broad_title":"live"}});
        let r = parse_station("a1", &v).unwrap();
        assert_eq!(r.started_at, kst(&json!("2026-01-01T15:01:17Z")));
        assert!(r.is_live);
        assert!(parse_station("b", &v).is_err());
        assert_eq!(crate::db::internal_room_id_of(&r).as_deref(), Some("123"));
        v["broad"]["broad_no"] = Value::Null;
        assert!(parse_station("a1", &v).is_err());
        v["broad"] = Value::Null;
        let offline = parse_station("a1", &v).unwrap();
        assert!(!offline.is_live);
        assert!(offline.started_at.is_none());
        v.as_object_mut().unwrap().remove("broad");
        assert!(parse_station("a1", &v).is_err());
    }
    #[test]
    fn soop_broad_grade_19_marks_adult_channel() {
        let adult = info(
            "ch19",
            "host",
            &json!({"broad_no": 299639631, "user_id": "ch19", "broad_grade": 19, "subscription_only": 0, "is_password": false}),
            None,
        )
        .unwrap();
        assert!(flag(&adult.extra["adult"]));
        let public = info(
            "ch0",
            "host",
            &json!({"broad_no": 299639632, "user_id": "ch0", "broad_grade": 0}),
            None,
        )
        .unwrap();
        assert!(!flag(&public.extra["adult"]));
    }
    #[test]
    fn soop_restrictions_do_not_lock_password_on_ambiguous_responses() {
        let check = |body: Value| channel_response(&body, true).unwrap_err().code();
        for (reason, expected) in [
            ("WRONG_ROOM_PASSWORD", "soop_room_password_invalid"),
            ("REGION_BLOCKED", "soop_region"),
            ("SUBSCRIPTION_REQUIRED", "soop_subscription"),
            ("AGE_VERIFICATION_REQUIRED", "soop_age"),
            ("BROAD_ENDED", "room_not_live"),
            ("SERVER_ERROR", "soop_service"),
            ("OTHER", "soop_restricted"),
        ] {
            assert_eq!(check(json!({"RESULT":-1,"ERROR_CODE":reason})), expected);
        }
        assert_eq!(
            check(json!({"RESULT":-1,"WRONG_ROOM_PASSWORD":true,"DRM":"Y"})),
            "soop_watch_denied"
        );
        assert_eq!(
            check(json!({"RESULT":-1,"WRONG_ROOM_PASSWORD":true,"CAN_RECORD":false})),
            "soop_room_password"
        );
        assert_eq!(
            check(json!({"RESULT":-6,"WRONG_ROOM_PASSWORD":true})),
            "soop_login"
        );
        assert_eq!(
            check(json!({"RESULT":-1,"WRONG_ROOM_PASSWORD":true,"REGION_BLOCKED":true})),
            "soop_region"
        );
        assert!(matches!(
            channel_response(&json!({"RESULT":-1}), true),
            Err(Error::Upstream { code: -608, .. })
        ));
        assert!(matches!(
            channel_response(
                &json!({"RESULT":-1,"ERROR_CODE":"INVALID_ROOM_PASSWORD"}),
                false
            ),
            Err(Error::Upstream { code: -605, .. })
        ));
        assert!(channel_response(&json!({"RESULT":1,"BPAID":true,"BPWD":true}), true).is_ok());
    }
    #[test]
    fn soop_aid_result_zero_rechecks_live_to_distinguish_wrong_password_from_ended_or_restricted() {
        assert!(is_bare_result_zero(&json!({"RESULT": 0, "GDPR": false})));
        assert!(!is_bare_result_zero(&json!({"RESULT": -1})));
        assert!(!is_bare_result_zero(
            &json!({"RESULT": 0, "REGION_BLOCKED": true})
        ));
        assert!(!is_bare_result_zero(
            &json!({"RESULT": 0, "ERROR_CODE": "OTHER"})
        ));

        let extra = Value::Null;
        // 仍在播、同场次、仍需密码、无其他限制 -> 确认为密码未通过验证 (-607)
        let wrong = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            false,
            &json!({"RESULT": 1, "BNO": "299620717", "BJID": "ncwtcwt55891", "BPWD": "Y"}),
        );
        assert!(matches!(wrong, Error::Upstream { code: -607, .. }));
        assert_eq!(wrong.code(), "soop_room_password_invalid");

        // 复核时直播刚结束 -> NotLive（绝不误锁已存密码）
        let ended = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            true,
            &json!({"RESULT": 0, "GDPR": false}),
        );
        assert!(matches!(ended, Error::NotLive));

        // 复核时已换场次 -> NotLive（绝不误锁）
        let changed = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            true,
            &json!({"RESULT": 1, "BNO": "299999999", "BJID": "ncwtcwt55891", "BPWD": "Y"}),
        );
        assert!(matches!(changed, Error::NotLive));

        // 复核时主播已取消密码 -> -609
        let unlocked = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            false,
            &json!({"RESULT": 1, "BNO": "299620717", "BJID": "ncwtcwt55891", "BPWD": "N"}),
        );
        assert!(matches!(unlocked, Error::Upstream { code: -609, .. }));

        // 复核时登录失效 / 需订阅 -> -606 / -614（绝不误锁）
        let login = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            false,
            &json!({"RESULT": -6}),
        );
        assert!(matches!(login, Error::Upstream { code: -606, .. }));
        let sub = classify_password_aid_zero(
            &extra,
            "ncwtcwt55891",
            "299620717",
            false,
            &json!({"RESULT": -14}),
        );
        assert!(matches!(sub, Error::Upstream { code: -614, .. }));

        // 混合限制（禁止录制 + 密码房）：录制态报 -612，观看态报 -605（不返回 -607 锁死密码）
        let mixed = json!({"RESULT": 1, "BNO": "299620717", "BJID": "ncwtcwt55891", "BPWD": "Y", "CAN_RECORD": false});
        assert!(matches!(
            classify_password_aid_zero(&extra, "ncwtcwt55891", "299620717", true, &mixed),
            Error::Upstream { code: -612, .. }
        ));
        assert!(matches!(
            classify_password_aid_zero(&extra, "ncwtcwt55891", "299620717", false, &mixed),
            Error::Upstream { code: -605, .. }
        ));
    }
    #[test]
    fn soop_subscription_only_tier_and_result_minus_14_require_subscription() {
        let room = info(
            "anandchris",
            "RigRunner",
            &json!({
                "user_id": "anandchris",
                "broad_no": 299319193,
                "broad_title": "BTC Live!",
                "broad_grade": 0,
                "subscription_only": 2,
                "is_password": false,
            }),
            None,
        )
        .unwrap();
        assert_eq!(room.extra["subscription"], json!(true));
        let err = channel_response(
            &json!({
                "IS_EARN_LIMIT": 0,
                "RESULT": -14,
                "P_MIN_TIER": "2",
                "TIER_TYPE": 0,
                "GDPR": false,
            }),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Upstream { code: -614, .. }));
        assert_eq!(err.code(), "soop_subscription");
    }
    #[tokio::test]
    async fn soop_mixed_refusal_is_scoped_and_http_denial_is_terminal() {
        let response = json!({"RESULT":-1, "WRONG_ROOM_PASSWORD":true, "CAN_RECORD":false});
        let view = channel_response(&response, true);
        assert!(matches!(view, Err(Error::Upstream { code: -605, .. })));
        let record = super::super::for_recording(async { channel_response(&response, true) }).await;
        assert!(matches!(record, Err(Error::Upstream { code: -612, .. })));
        for status in [401, 403] {
            let response = axum::http::Response::builder()
                .status(status)
                .body("no JSON")
                .unwrap();
            let err = read(response.into()).await.unwrap_err();
            assert!(err.prevents_alternate());
            assert_eq!(err.code(), "soop_restricted");
        }
    }
    #[test]
    fn soop_subtier_survives_catalog_churn_and_ambiguous_names_are_not_guessed() {
        let item = |name: &str, h: u32| json!({"name":name,"label_resolution":h});
        let hd = item("hd", 720);
        let full = presets(&json!({"VIEWPRESET":[item("original",720),hd,item("low",360)]}));
        let preferred = full[1].1.qn;
        let subset = presets(&json!({"VIEWPRESET":[hd,item("low",360)]}));
        assert_eq!(subset[0].1.qn, preferred);
        assert_eq!(full[tier_order(&full, preferred)[0]].0, "hd");
        let alt = presets(&json!({"VIEWPRESET":[item("low",360),item("original",1080)]}));
        assert_eq!(alt[tier_order(&alt, preferred)[0]].0, "low");
        let conflict = presets(&json!({"VIEWPRESET":[hd,item("hd",480),item("original",720)]}));
        assert_eq!(conflict.len(), 1);
        assert_eq!(conflict[0].0, "original");
    }
    #[test]
    fn soop_duplicate_height_presets_preserve_source_and_stable_keys() {
        let mut v = json!({"VIEWPRESET":[{"name":"hd4k","label_resolution":"720","bps":1500},{"name":"original","label_resolution":720,"bps":3200},{"name":"auto","label_resolution":"1080"}]});
        let q = presets(&v);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].0, "original");
        assert_ne!(q[0].1.qn, q[1].1.qn);
        v["VIEWPRESET"].as_array_mut().unwrap().reverse();
        v["VIEWPRESET"][2]["bps"] = json!(4000);
        assert_eq!(presets(&v)[1].1.qn, q[1].1.qn);
    }

    #[tokio::test]
    #[ignore = "Uses a public live channel. No login, persistent cache or media files."]
    async fn soop_public_media() {
        let _guard = crate::soop_auth::MEDIA_TEST_LOCK.lock().await;
        let id = std::env::var("SOOP_TEST_CHANNEL").unwrap();
        let route = http::route_for(ID, Purpose::Stream, None).unwrap();
        let target = std::env::var("SOOP_TEST_QUALITY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(360);
        let p = http::scoped(route.clone(), plan(&id, target, None))
            .await
            .unwrap_or_else(|e| panic!("media plan failed {}", e.code()));
        assert!(!p.qualities.is_empty());
        let c = &p.groups[0].candidates[0];
        use crate::proxy::media::{
            prepare_shared,
            share::{ShareContext, ShareRole},
        };
        let context = |role| {
            ShareContext::new(
                role,
                ID,
                &id,
                1,
                1,
                None,
                &p.groups[0],
                c,
                credential::generation(ID),
                role == ShareRole::Viewer,
            )
        };
        let lease = prepare_shared(&route, c, context(ShareRole::Recorder), |_, _| {})
            .await
            .unwrap_or_else(|_| panic!("media lease failed"));
        let viewer = prepare_shared(&route, c, context(ShareRole::Viewer), |_, _| {})
            .await
            .unwrap_or_else(|_| panic!("viewer lease failed"));
        // Unknown codecs have no safe sharing key. Such plans must still be playable.
        if matches!(c.codec, Some(Codec::H264 | Codec::H265 | Codec::Av1)) {
            assert!(viewer.is_shared() && lease.is_shared());
        }
        assert!(viewer.url != lease.url);
        assert!(lease.url.starts_with("http://127.0.0.1:") && lease.headers.is_empty());
        let local = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(18))
            .build()
            .unwrap();
        // The public probe is memory only. Drop the viewer and check that the other lease
        // can still read and decode the live window without a persistent FFmpeg cache.
        let mut view_url = viewer.url.clone();
        let mut viewed = false;
        for _ in 0..3 {
            let body = local
                .get(&view_url)
                .send()
                .await
                .ok()
                .and_then(|r| r.error_for_status().ok())
                .expect("view response")
                .bytes()
                .await
                .unwrap_or_else(|_| panic!("view body"));
            if !body.starts_with(b"#EXTM3U") {
                viewed = body.len() > 188 * 5;
                break;
            }
            view_url = std::str::from_utf8(&body)
                .expect("playlist")
                .lines()
                .find(|line| line.starts_with("http://127.0.0.1:"))
                .expect("local view segment")
                .to_owned();
        }
        assert!(viewed);
        drop(viewer);
        assert!(!lease.is_shared());
        let mut url = lease.url.clone();
        let mut fragments = Vec::new();
        for _ in 0..3 {
            let data = local
                .get(&url)
                .send()
                .await
                .ok()
                .and_then(|r| r.error_for_status().ok())
                .expect("local media response")
                .bytes()
                .await
                .unwrap_or_else(|_| panic!("local media body"));
            if data.starts_with(b"#EXTM3U") {
                let playlist = std::str::from_utf8(&data).unwrap();
                assert!(!playlist.contains("aid="));
                let urls: Vec<_> = playlist
                    .lines()
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .collect();
                if playlist.contains("#EXTINF:") {
                    fragments = urls.iter().skip(1).take(4).map(|s| s.to_string()).collect();
                }
                let next = urls.first().expect("media uri");
                assert!(next.starts_with("http://127.0.0.1:"));
                url = next.to_string();
            } else {
                assert!(
                    data.len() > 188 * 5 && (data[0] == 0x47 || data.get(4..8) == Some(b"ftyp"))
                );
                println!(
                    "quality tiers {}, media bytes {}",
                    p.qualities.len(),
                    data.len()
                );
                if !fragments.is_empty() && data[0] == 0x47 {
                    let mut parts = vec![data];
                    for segment in fragments {
                        assert!(segment.starts_with("http://127.0.0.1:"));
                        let response = local
                            .get(segment)
                            .send()
                            .await
                            .ok()
                            .and_then(|r| r.error_for_status().ok())
                            .expect("segment");
                        parts.push(
                            response
                                .bytes()
                                .await
                                .unwrap_or_else(|_| panic!("media body")),
                        );
                    }
                    // Compare the same packets through independent demux and the FFmpeg recording path.
                    let probe = |b: Vec<u8>| {
                        use std::{
                            io::Write,
                            process::{Command, Stdio},
                        };
                        let mut child = Command::new("ffprobe")
                            .args([
                                "-v",
                                "error",
                                "-fflags",
                                "+discardcorrupt",
                                "-i",
                                "pipe:0",
                                "-show_packets",
                                "-show_data_hash",
                                "sha256",
                                "-show_entries",
                                "packet=codec_type,pts,data_hash:stream=codec_type,width,height,codec_name",
                                "-of",
                                "json",
                            ])
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                            .unwrap();
                        let mut input = child.stdin.take().unwrap();
                        let writer = std::thread::spawn(move || input.write_all(&b));
                        let result = child.wait_with_output().unwrap();
                        writer.join().unwrap().unwrap();
                        assert!(result.status.success());
                        let report = serde_json::from_slice::<Value>(&result.stdout).unwrap();
                        let video = report["streams"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|s| s["codec_type"] == "video")
                            .unwrap();
                        assert_eq!(
                            video["height"].as_u64(),
                            c.height.map(u64::from),
                            "advertised and actual tiers differ"
                        );
                        assert!(report["streams"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s["codec_type"] == "audio"));
                        report["packets"].as_array().unwrap().clone()
                    };
                    let separate = parts
                        .iter()
                        .flat_map(|b| probe(b.to_vec()))
                        .collect::<Vec<_>>();
                    let joined = probe(parts.concat());
                    // Strict decode entirely via pipes. No URLs or samples go to disk.
                    {
                        use std::{
                            io::Write,
                            process::{Command, Stdio},
                        };
                        let mut decode = Command::new("ffmpeg")
                            .args([
                                "-nostdin", "-v", "error", "-xerror", "-i", "pipe:0", "-map",
                                "0:v", "-map", "0:a", "-f", "null", "-",
                            ])
                            .stdin(Stdio::piped())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                            .unwrap();
                        decode
                            .stdin
                            .take()
                            .unwrap()
                            .write_all(&parts.concat())
                            .unwrap();
                        assert!(decode.wait().unwrap().success());
                        println!("requested {target}, decoded height {}", c.height.unwrap());
                    }
                    for kind in ["video", "audio"] {
                        let track = |p: &[Value]| {
                            p.iter()
                                .filter(|v| v["codec_type"] == kind)
                                .map(|v| (v["pts"].clone(), v["data_hash"].clone()))
                                .collect::<Vec<_>>()
                        };
                        let a = track(&separate);
                        let b = track(&joined);
                        println!(
                            "{} segments, {kind} packets {} / {}",
                            parts.len(),
                            b.len(),
                            a.len()
                        );
                        assert!(!a.is_empty() && a == b, "packet payload or timing mismatch");
                    }
                }
                return;
            }
        }
        panic!("no playable media")
    }
}
