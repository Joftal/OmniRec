//! 抖音关注列表与关注在播流。
//!
//! 按需导入弹窗仍然通过 `following/list` 翻页读取关注列表；而离线关注开播
//! 转正与已转正关注房的批量状态统一交给 `webcast/web/feed/follow` 在播流，
//! 由监控循环按用户设置的监控间隔调度，不再有独立的低频关注池循环。
//!
//! 关注列表分页靠 max_time = 上一页 min_time，不是 offset；每页固定 20 条。
//! 在播流单次请求直接返回当前全部正在开播的关注主播，无分页字段。

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::Value;
use tauri::{AppHandle, Emitter};

use omnirec_ipc::{DouyinFollow, DouyinFollowingPage, RoomRecord};

use super::{abogus, douyin_batch, http, PlatformError, RoomInfo};
use crate::credential;
use crate::db::{now_ts, Db};
use crate::proxy::Purpose;
use crate::recorder::EVENT_ROOMS_CHANGED;

const FOLLOW_API: &str = "https://www.douyin.com/aweme/v1/web/user/following/list/";
const PROFILE_API: &str = "https://www.douyin.com/aweme/v1/web/user/profile/self/?device_platform=webapp&aid=6383&channel=channel_pc_web&publish_video_strategy_type=2&source=channel_pc_web";
const REFERER: &str = "https://www.douyin.com/follow";
pub(crate) const LIVE_FOLLOW_API: &str = "https://live.douyin.com/webcast/web/feed/follow/?aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&enter_from=web_live&cookie_enabled=true&scene=aweme_pc_follow_top";
pub(crate) const LIVE_REFERER: &str = "https://live.douyin.com/";
const PROFILE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Debug, Clone)]
pub(crate) struct DouyinLiveFollow {
    pub uid: String,
    pub sec_uid: String,
    pub web_rid: String,
    pub internal_room_id: String,
    pub uname: String,
    pub title: String,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub area_name: Option<String>,
    pub online: Option<u64>,
    pub started_at: Option<i64>,
    /// 开播时间来源（start_time 可用于同场判定；create_time/未知按缺失处理）。
    pub started_at_source: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Identity {
    uid: String,
    sec_uid: String,
}

/// 自己的 uid/sec_uid 在翻页时是固定参数，缓存起来避免每页都打一次 profile。
static IDENTITY: Mutex<Option<(u64, Identity, Instant)>> = Mutex::new(None);

fn cookie_hash(cookie: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cookie.hash(&mut hasher);
    hasher.finish()
}

fn login_cookie() -> Result<String, PlatformError> {
    credential::cookie_for_url(REFERER)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| PlatformError::Upstream {
            code: 0,
            message: "抖音未登录，无法读取关注列表".into(),
        })
}

async fn get_json(url: &str, cookie: &str) -> Result<Value, PlatformError> {
    let cookie = reqwest::header::HeaderValue::from_str(cookie)
        .map_err(|err| PlatformError::Network(format!("抖音 Cookie 头无效：{err}")))?;
    let request = http::client()
        .get(url)
        .header("User-Agent", abogus::SIGN_UA)
        .header("Referer", REFERER)
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header(reqwest::header::COOKIE, cookie);
    let response = http::execute("douyin", Purpose::Follow, request, true, 10).await?;

    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        if matches!(code, 401 | 403) {
            return Err(PlatformError::Upstream {
                code: code as i64,
                message: "抖音登录态已失效，请重新登录".into(),
            });
        }
        if matches!(code, 412 | 429) {
            return Err(PlatformError::Upstream {
                code: code as i64,
                message: format!("抖音关注列表请求被限流（HTTP {code}）"),
            });
        }
        return Err(PlatformError::Network(format!(
            "{} → HTTP {code}",
            http::redact_url(url)
        )));
    }

    let body = http::read_text_capped(response, url).await?;
    if body.trim().is_empty() {
        return Err(PlatformError::Upstream {
            code: 0,
            message: "抖音关注列表返回空响应（Cookie 或风控校验失败）".into(),
        });
    }
    serde_json::from_str(&body)
        .map_err(|err| PlatformError::Parse(format!("{} → {err}", http::redact_url(url))))
}

async fn identity(cookie: &str) -> Result<Identity, PlatformError> {
    let hash = cookie_hash(cookie);
    if let Ok(guard) = IDENTITY.lock() {
        if let Some((saved_hash, saved, at)) = guard.as_ref() {
            if *saved_hash == hash && at.elapsed() < PROFILE_TTL {
                return Ok(saved.clone());
            }
        }
    }

    let root = get_json(PROFILE_API, cookie).await?;
    let code = root.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = root
            .get("status_msg")
            .and_then(Value::as_str)
            .unwrap_or("抖音登录态已失效，请重新登录");
        return Err(PlatformError::Upstream {
            code,
            message: message.to_string(),
        });
    }
    let user = root.get("user").unwrap_or(&Value::Null);
    let uid = douyin_batch::text(user, &["uid"])
        .ok_or_else(|| PlatformError::Parse("抖音个人信息缺少 uid，无法读取关注列表".into()))?;
    let sec_uid = douyin_batch::text(user, &["sec_uid"])
        .ok_or_else(|| PlatformError::Parse("抖音个人信息缺少 sec_uid，无法读取关注列表".into()))?;
    let identity = Identity { uid, sec_uid };
    if let Ok(mut guard) = IDENTITY.lock() {
        *guard = Some((hash, identity.clone(), Instant::now()));
    }
    Ok(identity)
}

/// 读取关注列表的一页。cursor 是上一页返回的 min_time；首页传 None。
pub async fn fetch_follow_page(cursor: Option<&str>) -> Result<DouyinFollowingPage, PlatformError> {
    let cookie = login_cookie()?;
    let me = identity(&cookie).await?;
    let max_time = cursor.map(str::trim).filter(|value| !value.is_empty());
    let params = format!(
        "device_platform=webapp&aid=6383&channel=channel_pc_web&user_id={}&sec_user_id={}&offset=0&min_time=0&max_time={}&count=20&source_type=2&gps_access=0&address_book_access=0&is_top=1",
        me.uid,
        me.sec_uid,
        max_time.unwrap_or("0")
    );
    let url = format!("{FOLLOW_API}?{params}");
    let root = get_json(&url, &cookie).await?;
    parse_follow_page(&root, max_time)
}

fn parse_follow_page(
    root: &Value,
    requested_cursor: Option<&str>,
) -> Result<DouyinFollowingPage, PlatformError> {
    let code = root.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = root
            .get("status_msg")
            .and_then(Value::as_str)
            .unwrap_or("抖音关注列表请求失败");
        return Err(PlatformError::Upstream {
            code,
            message: message.to_string(),
        });
    }

    let data = root.get("data").unwrap_or(&Value::Null);
    let items = data
        .get("followings")
        .or_else(|| root.get("followings"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_follow_item).collect())
        .unwrap_or_default();
    // 真实接口把 followings/has_more/min_time 放在响应根上（没有 data 包裹）；
    // 早期固定件与部分风控返回会包一层 data，所以两处都读，优先 data。
    let pick = |key: &str| data.get(key).or_else(|| root.get(key));
    let next_cursor = pick("min_time")
        .or_else(|| pick("max_time"))
        .and_then(number_text);
    let has_more_raw = pick("has_more")
        .and_then(|value| match value {
            Value::Bool(value) => Some(*value),
            Value::Number(number) => Some(number.as_i64().unwrap_or(0) != 0),
            _ => None,
        })
        .unwrap_or(false);
    // 最后一页的 min_time 可能为 0 或与当前游标相同；两种情况都说明翻完了。
    let next_cursor = next_cursor.filter(|value| {
        !value.is_empty() && value != "0" && Some(value.as_str()) != requested_cursor
    });
    let has_more = has_more_raw && next_cursor.is_some();
    Ok(DouyinFollowingPage {
        items,
        next_cursor,
        has_more,
    })
}

fn parse_follow_item(item: &Value) -> Option<DouyinFollow> {
    let uid = douyin_batch::text(item, &["uid", "sec_uid"]).or_else(|| {
        item.get("user")
            .and_then(|user| douyin_batch::text(user, &["uid"]))
    })?;
    let sec_uid = douyin_batch::text(item, &["sec_uid"]).unwrap_or_default();
    let uname = douyin_batch::text(item, &["nickname"])
        .or_else(|| {
            item.get("user")
                .and_then(|user| douyin_batch::text(user, &["nickname"]))
        })
        .unwrap_or_else(|| "抖音主播".to_string());
    let avatar_url = douyin_batch::first_url(item.get("avatar_medium"))
        .or_else(|| douyin_batch::first_url(item.get("avatar_thumb")))
        .or_else(|| {
            item.get("user")
                .and_then(|user| douyin_batch::first_url(user.get("avatar_medium")))
        });
    let is_live = item
        .get("live_status")
        .and_then(Value::as_i64)
        .map(|value| value == 1)
        .unwrap_or(false);
    let listed_room_id = douyin_batch::text(item, &["room_id"]).filter(|value| value != "0");
    let mut follow = DouyinFollow {
        uid,
        sec_uid,
        uname,
        avatar_url,
        is_live,
        web_rid: None,
        internal_room_id: listed_room_id,
        title: String::new(),
        cover_url: None,
        area_name: None,
        online: None,
        started_at: None,
        started_at_source: None,
        in_pool: false,
        monitor: true,
        auto_record: false,
        promoted_room_id: None,
    };

    // room_data 是字符串或对象；能解析就补标题/封面/在线人数与实际 web_rid。
    // 真实 following/list 的 room_data 只有 owner/stream_url，没有 id_str；
    // 这里把外层 room_id 补进去，否则 parse_room 会因为缺房间号整项丢弃，
    // 关注池就永远拿不到 web_rid、无法转正。
    if let Some(mut raw) = room_data(item) {
        let has_id = ["id_str", "id", "room_id"]
            .iter()
            .any(|key| raw.get(*key).is_some_and(|value| !value.is_null()));
        if !has_id {
            if let Some(listed) = douyin_batch::text(item, &["room_id"]) {
                if let Some(object) = raw.as_object_mut() {
                    object.insert("id_str".to_string(), Value::String(listed));
                }
            }
        }
        if let Some(status) = douyin_batch::parse_room(&raw) {
            follow.is_live = follow.is_live || status.is_live;
            follow.internal_room_id = Some(status.uid);
            if let Some(rid) = status
                .short_id
                .filter(|value| !value.trim().is_empty() && value.trim() != "0")
            {
                follow.web_rid = Some(rid);
            }
            if !status.title.trim().is_empty() {
                follow.title = status.title;
            }
            follow.cover_url = status.cover_url;
            follow.area_name = status.area_name;
            follow.online = status.online;
            if status.is_live {
                let (started_at, source) = super::douyin::room_started_at(
                    raw.get("start_time").and_then(Value::as_i64),
                    raw.get("create_time").and_then(Value::as_i64),
                );
                follow.started_at = started_at;
                follow.started_at_source = source.map(str::to_owned);
            }
            if !status.uname.trim().is_empty() && follow.uname == "抖音主播" {
                follow.uname = status.uname;
            }
        }
    }
    if !follow.is_live {
        follow.started_at = None;
        follow.online = None;
    }
    Some(follow)
}

fn room_data(item: &Value) -> Option<Value> {
    match item.get("room_data") {
        Some(Value::String(text)) => serde_json::from_str(text).ok(),
        Some(Value::Object(_)) => item.get("room_data").cloned(),
        _ => None,
    }
}

fn number_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim().to_string();
            (!text.is_empty()).then_some(text)
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn view_stats_online(room: &Value) -> Option<u64> {
    let stats = room.get("room_view_stats")?;
    if stats
        .get("is_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    match stats.get("display_value")? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() || text.contains("隐藏") {
                return None;
            }
            douyin_batch::parse_count(text)
        }
        _ => None,
    }
}

fn parse_online(room: &Value) -> Option<u64> {
    view_stats_online(room)
        .or_else(|| {
            room.get("user_count").and_then(|value| match value {
                Value::Number(number) => number.as_u64(),
                Value::String(text) => douyin_batch::parse_count(text),
                _ => None,
            })
        })
        .or_else(|| {
            room.get("stats")
                .and_then(|stats| douyin_batch::text(stats, &["user_count_str"]))
                .and_then(|text| douyin_batch::parse_count(&text))
        })
        .or_else(|| {
            douyin_batch::text(room, &["user_count_str"])
                .and_then(|text| douyin_batch::parse_count(&text))
        })
}

/// 解析 `webcast/web/feed/follow` 在播关注流。
///
/// 实测该接口下所有在播项的 `room.status` 均为 0（不是 2），只有 `room.status == 4`
/// 或 `room.room_status == 2` 才代表已下播。
pub(crate) fn parse_live_follows(root: &Value) -> Result<Vec<DouyinLiveFollow>, PlatformError> {
    let status_code = root.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if status_code != 0 {
        let message = non_empty_str(root.get("status_msg"))
            .or_else(|| non_empty_str(root.get("data").and_then(|data| data.get("prompts"))))
            .or_else(|| non_empty_str(root.get("data").and_then(|data| data.get("message"))))
            .unwrap_or("抖音关注在播列表请求失败")
            .to_string();
        return Err(PlatformError::Upstream {
            code: status_code,
            message,
        });
    }

    let items = match root.get("data") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(data) => match data.get("data") {
            Some(Value::Array(items)) => items.as_slice(),
            _ => return Ok(Vec::new()),
        },
        None => return Ok(Vec::new()),
    };

    let mut seen = HashSet::new();
    let mut lives = Vec::new();
    for item in items {
        if item
            .get("is_recommend")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0
        {
            continue;
        }
        let Some(room) = item.get("room").filter(|room| room.is_object()) else {
            continue;
        };
        if room.get("status").and_then(Value::as_i64) == Some(4)
            || room.get("room_status").and_then(Value::as_i64) == Some(2)
        {
            continue;
        }
        let owner = room.get("owner");
        let Some(web_rid) = douyin_batch::non_zero_text(item, &["web_rid"])
            .or_else(|| owner.and_then(|owner| douyin_batch::non_zero_text(owner, &["web_rid"])))
        else {
            continue;
        };
        let Some(internal_room_id) =
            douyin_batch::non_zero_text(room, &["id_str", "id", "room_id"])
        else {
            continue;
        };
        let Some(uid) = owner
            .and_then(|owner| douyin_batch::non_zero_text(owner, &["id_str", "uid", "id"]))
            .or_else(|| douyin_batch::non_zero_text(room, &["owner_user_id_str", "owner_user_id"]))
        else {
            continue;
        };
        if !seen.insert(web_rid.clone()) {
            continue;
        }
        let sec_uid = owner
            .and_then(|owner| douyin_batch::text(owner, &["sec_uid"]))
            .unwrap_or_default();
        let uname = owner
            .and_then(|owner| douyin_batch::text(owner, &["nickname"]))
            .unwrap_or_default();
        let title = douyin_batch::text(room, &["title"]).unwrap_or_default();
        let avatar_url = owner
            .and_then(|owner| douyin_batch::first_url(owner.get("avatar_thumb")))
            .or_else(|| {
                owner.and_then(|owner| douyin_batch::first_url(owner.get("avatar_medium")))
            });
        let cover_url = douyin_batch::first_url(room.get("cover"));
        let area_name = douyin_batch::text(room, &["area_name"]);
        let online = parse_online(room);
        let (started_at, started_at_source) = super::douyin::room_started_at(
            room.get("start_time").and_then(Value::as_i64),
            room.get("create_time").and_then(Value::as_i64),
        );
        lives.push(DouyinLiveFollow {
            uid,
            sec_uid,
            web_rid,
            internal_room_id,
            uname,
            title,
            avatar_url,
            cover_url,
            area_name,
            online,
            started_at,
            started_at_source,
        });
    }
    Ok(lives)
}

/// 读取当前全部正在开播的关注主播。
pub(crate) async fn fetch_live_follows() -> Result<Vec<DouyinLiveFollow>, PlatformError> {
    let cookie = credential::cookie_for_url(LIVE_FOLLOW_API)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| PlatformError::Upstream {
            code: 20003,
            message: "抖音未登录，无法读取关注在播列表".into(),
        })?;
    let cookie = reqwest::header::HeaderValue::from_str(&cookie)
        .map_err(|err| PlatformError::Network(format!("抖音 Cookie 头无效：{err}")))?;
    let request = http::client()
        .get(LIVE_FOLLOW_API)
        .header("User-Agent", abogus::SIGN_UA)
        .header("Referer", LIVE_REFERER)
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header(reqwest::header::COOKIE, cookie);
    let response = http::execute("douyin", Purpose::Follow, request, true, 10).await?;

    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        if matches!(code, 401 | 403) {
            return Err(PlatformError::Upstream {
                code: code as i64,
                message: "抖音登录态已失效，请重新登录".into(),
            });
        }
        if matches!(code, 412 | 429) {
            return Err(PlatformError::Upstream {
                code: code as i64,
                message: format!("抖音关注在播列表请求被限流（HTTP {code}）"),
            });
        }
        return Err(PlatformError::Network(format!(
            "{} → HTTP {code}",
            http::redact_url(LIVE_FOLLOW_API)
        )));
    }

    let body = http::read_text_capped(response, LIVE_FOLLOW_API).await?;
    if body.trim().is_empty() {
        return Err(PlatformError::Upstream {
            code: 0,
            message: "抖音关注在播列表返回空响应（Cookie 或风控校验失败）".into(),
        });
    }
    let root: Value = serde_json::from_str(&body).map_err(|err| {
        PlatformError::Parse(format!("{} → {err}", http::redact_url(LIVE_FOLLOW_API)))
    })?;
    parse_live_follows(&root)
}

/// 把在播关注流转成前端导入弹窗使用的关注项；web_rid 与内部房间号都保留。
pub(crate) fn live_follow_to_douyin_follow(live: DouyinLiveFollow) -> DouyinFollow {
    let uname = if live.uname.trim().is_empty() {
        "抖音主播".to_string()
    } else {
        live.uname
    };
    DouyinFollow {
        uid: live.uid,
        sec_uid: live.sec_uid,
        uname,
        avatar_url: live.avatar_url,
        is_live: true,
        web_rid: Some(live.web_rid),
        internal_room_id: Some(live.internal_room_id),
        title: live.title,
        cover_url: live.cover_url,
        area_name: live.area_name,
        online: live.online,
        started_at: live.started_at,
        started_at_source: live.started_at_source.map(str::to_owned),
        in_pool: false,
        monitor: true,
        auto_record: false,
        promoted_room_id: None,
    }
}

pub(crate) fn live_follow_to_room_info(
    live: &DouyinLiveFollow,
    existing: Option<&RoomRecord>,
    fallback_uname: Option<&str>,
    fallback_avatar: Option<&str>,
) -> RoomInfo {
    let non_empty = |value: &str| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    let host_name = non_empty(&live.uname)
        .or_else(|| {
            existing
                .map(|room| room.host_name.clone())
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| fallback_uname.and_then(non_empty))
        .unwrap_or_else(|| "抖音主播".to_string());
    let live_title = non_empty(&live.title);
    let title_from_response = live_title.is_some();
    let room_name = live_title
        .or_else(|| existing.map(|room| room.title.clone()))
        .unwrap_or_default();
    let avatar_url = live
        .avatar_url
        .clone()
        .or_else(|| existing.and_then(|room| room.avatar_url.clone()))
        .or_else(|| fallback_avatar.and_then(non_empty));
    let cover_url = live
        .cover_url
        .clone()
        .or_else(|| existing.and_then(|room| room.cover_url.clone()));
    let area_name = live
        .area_name
        .clone()
        .or_else(|| existing.and_then(|room| room.area_name.clone()));
    // 展示值可沿用本场历史开播时间；但历史记录来源不可比，来源标记按缺失处理。
    let (started_at, started_at_source, start_from_response) =
        match live.started_at.filter(|value| *value > 0) {
            Some(value) => (Some(value), live.started_at_source, true),
            None => (
                existing
                    .filter(|room| room.is_live)
                    .and_then(|room| room.started_at)
                    .filter(|value| *value > 0),
                None,
                false,
            ),
        };
    let mut extra = super::douyin::with_start_source(
        serde_json::json!({
            "roomId": live.internal_room_id,
            "shortId": live.web_rid,
            "uid": live.uid,
            "secUid": live.sec_uid,
            "liveStatus": 1,
            "videoLoop": false,
        }),
        started_at_source,
    );
    crate::scene::mark_title_from_response(&mut extra, title_from_response);
    crate::scene::mark_started_at_from_response(&mut extra, start_from_response);
    RoomInfo {
        host_name,
        room_name,
        avatar_url,
        cover_url,
        area_name,
        is_live: true,
        started_at,
        online: live.online,
        stable_id: Some(live.web_rid.clone()),
        extra,
    }
}

/// 零额外 HTTP 请求地把在播关注转为正式房间（纯 DB 部分，便于单测）。
pub(crate) fn promote_live_in_db(
    db: &Db,
    live: &DouyinLiveFollow,
    pending: &DouyinFollow,
) -> anyhow::Result<Option<(String, RoomInfo)>> {
    let info = live_follow_to_room_info(
        live,
        None,
        Some(pending.uname.as_str()),
        pending.avatar_url.as_deref(),
    );
    let mut updated = pending.clone();
    if !live.sec_uid.trim().is_empty() {
        updated.sec_uid = live.sec_uid.clone();
    }
    if !live.uname.trim().is_empty() {
        updated.uname = live.uname.clone();
    }
    updated.avatar_url = live
        .avatar_url
        .clone()
        .or_else(|| pending.avatar_url.clone());
    updated.web_rid = Some(live.web_rid.clone());
    updated.internal_room_id = Some(live.internal_room_id.clone());
    updated.is_live = true;
    updated.title = live.title.clone();
    updated.cover_url = live.cover_url.clone();
    updated.area_name = live.area_name.clone();
    updated.online = live.online;
    updated.started_at = live.started_at;
    db.update_douyin_follow_status(&updated)?;

    let now = now_ts();
    let canonical_url = format!("https://live.douyin.com/{}", live.web_rid);
    let draft = RoomRecord {
        soop_start_source: None,
        id: uuid::Uuid::new_v4().to_string(),
        platform: "douyin".to_string(),
        room_key: live.web_rid.clone(),
        canonical_url: canonical_url.clone(),
        title: info.room_name.clone(),
        host_name: info.host_name.clone(),
        avatar_url: info.avatar_url.clone(),
        cover_url: info.cover_url.clone(),
        area_name: info.area_name.clone(),
        is_live: true,
        started_at: info.started_at,
        online: info.online,
        auto_record: pending.auto_record,
        monitor_paused: !pending.monitor,
        record_qn: 0,
        view_qn: promoted_view_qn(db),
        record_line: None,
        last_checked_at: Some(now),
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
        removed_at: None,
        note: String::new(),
        tags: String::new(),
        title_include: None,
        title_exclude: None,
        split_max_duration_sec: None,
        split_max_size_mb: None,
        notify_live: None,
        notify_error: None,
        created_at: now,
        updated_at: now,
        platform_uid: Some(live.uid.clone()),
        batch_follow: true,
        internal_room_id: Some(live.internal_room_id.clone()),
    };
    let Some(room_id) = db.promote_douyin_follow(&pending.uid, draft, &info)? else {
        return Ok(None);
    };
    Ok(Some((room_id, info)))
}

/// 把一条待转正的关注同步为正式房间，并通知前端刷新房间列表。
pub(crate) fn promote_live(
    db: &Db,
    app: &AppHandle,
    live: &DouyinLiveFollow,
    pending: &DouyinFollow,
) -> anyhow::Result<Option<(String, RoomInfo)>> {
    let Some((room_id, info)) = promote_live_in_db(db, live, pending)? else {
        return Ok(None);
    };
    let _ = app.emit(EVENT_ROOMS_CHANGED, ());
    tracing::info!(
        target: "omnirec_lib::douyin_follow",
        uid = %pending.uid,
        room = %live.web_rid,
        room_id = %room_id,
        auto_record = pending.auto_record,
        monitor = pending.monitor,
        "抖音关注开播，已转成正式房间"
    );
    Ok(Some((room_id, info)))
}

/// 转正房间继承用户在设置里配置的全局默认观看画质，而不是硬编码 0。
fn promoted_view_qn(db: &Db) -> u32 {
    crate::settings::load(db).default_view_qn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offline_follow_without_room_ids() {
        let root = serde_json::json!({
            "status_code": 0,
            "data": {
                "followings": [{
                    "uid": "123",
                    "sec_uid": "MS4wLjAB",
                    "nickname": "离线主播",
                    "live_status": 0,
                    "room_id": 0,
                    "room_data": null
                }],
                "has_more": true,
                "min_time": "1700000000"
            }
        });
        let page = parse_follow_page(&root, None).expect("解析");
        assert_eq!(page.items.len(), 1);
        assert!(!page.items[0].is_live);
        assert!(page.items[0].web_rid.is_none());
        assert!(page.items[0].internal_room_id.is_none());
        assert_eq!(page.next_cursor.as_deref(), Some("1700000000"));
        assert!(page.has_more);
    }

    #[test]
    fn parses_live_follow_with_room_data() {
        let room = serde_json::json!({
            "id_str": "7708331906513767187",
            "status": 2,
            "title": "直播标题",
            "user_count": 1234,
            "start_time": 1_700_000_000,
            "owner": {
                "nickname": "在播主播",
                "web_rid": "938611933111",
                "avatar_thumb": { "url_list": ["https://example.com/a.jpg"] }
            },
            "cover": { "url_list": ["https://example.com/c.jpg"] }
        });
        let root = serde_json::json!({
            "status_code": 0,
            "data": {
                "followings": [{
                    "uid": "456",
                    "sec_uid": "MS4wLjAB2",
                    "nickname": "在播主播",
                    "live_status": 1,
                    "room_id": "7708331906513767187",
                    "room_data": room.to_string()
                }],
                "has_more": false,
                "min_time": 0
            }
        });
        let page = parse_follow_page(&root, None).expect("解析");
        let item = &page.items[0];
        assert!(item.is_live);
        assert_eq!(item.web_rid.as_deref(), Some("938611933111"));
        assert_eq!(
            item.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );
        assert_eq!(item.title, "直播标题");
        assert_eq!(item.online, Some(1234));
        assert_eq!(item.started_at, Some(1_700_000_000));
        assert!(!page.has_more);
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn live_room_data_without_room_id_keeps_web_rid() {
        // 真实 following/list 的 room_data 没有 id_str，房间号只在外层。
        let room = serde_json::json!({
            "status": 2,
            "user_count": 5957,
            "title": "",
            "owner": { "web_rid": "205048140143" }
        });
        let root = serde_json::json!({
            "status_code": 0,
            "followings": [{
                "uid": "3250618555442916",
                "nickname": "偷心九月天",
                "live_status": 1,
                "room_id": 7708405304424041000i64,
                "room_data": room.to_string()
            }],
            "has_more": true,
            "min_time": "1787985326"
        });
        let page = parse_follow_page(&root, None).expect("解析");
        let item = &page.items[0];
        assert!(item.is_live);
        assert_eq!(item.web_rid.as_deref(), Some("205048140143"));
        assert_eq!(
            item.internal_room_id.as_deref(),
            Some("7708405304424041000")
        );
    }

    #[test]
    fn parses_root_level_page_from_real_api() {
        // 真实 following/list 响应把 followings/has_more/min_time 放在根上。
        let root = serde_json::json!({
            "status_code": 0,
            "followings": [{
                "uid": "3250618555442916",
                "sec_uid": "MS4wLjAB3",
                "nickname": "偷心九月天",
                "live_status": 1,
                "room_id": "7708405304424041000",
                "room_data": null
            }],
            "has_more": true,
            "min_time": "1787985326",
            "max_time": "1792743236"
        });
        let page = parse_follow_page(&root, None).expect("解析");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].uid, "3250618555442916");
        assert_eq!(page.next_cursor.as_deref(), Some("1787985326"));
        assert!(page.has_more);
    }

    #[test]
    fn same_cursor_stops_pagination() {
        let root = serde_json::json!({
            "status_code": 0,
            "data": { "followings": [], "has_more": true, "min_time": "1700000000" }
        });
        let page = parse_follow_page(&root, Some("1700000000")).expect("解析");
        assert!(!page.has_more);
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn non_zero_status_code_is_an_error() {
        let root = serde_json::json!({ "status_code": 8, "status_msg": "登录态失效" });
        let err = parse_follow_page(&root, None).expect_err("应报错");
        assert!(err.to_string().contains("登录态失效"));
    }

    fn live_item(web_rid: &str, uid: &str, room_id: &str) -> Value {
        serde_json::json!({
            "is_recommend": 0,
            "web_rid": web_rid,
            "room": {
                "id_str": room_id,
                "status": 0,
                "title": "直播标题",
                "room_view_stats": { "display_value": "1.2万" },
                "start_time": 1_700_000_000,
                "owner": {
                    "id_str": uid,
                    "sec_uid": "MS4wLjAB-live",
                    "nickname": "在播主播",
                    "avatar_thumb": { "url_list": ["https://example.com/a.jpg"] }
                },
                "cover": { "url_list": ["https://example.com/c.jpg"] }
            }
        })
    }

    fn live_root(items: Vec<Value>) -> Value {
        serde_json::json!({
            "status_code": 0,
            "data": { "data": items }
        })
    }

    #[test]
    fn parses_live_follow_feed_with_status_zero_and_view_stats() {
        let root = live_root(vec![live_item(
            "938611933111",
            "3250618555442916",
            "7708331906513767187",
        )]);
        let lives = parse_live_follows(&root).expect("解析");
        assert_eq!(lives.len(), 1);
        let live = &lives[0];
        assert_eq!(live.uid, "3250618555442916");
        assert_eq!(live.web_rid, "938611933111");
        assert_eq!(live.internal_room_id, "7708331906513767187");
        assert_eq!(live.uname, "在播主播");
        assert_eq!(live.title, "直播标题");
        assert_eq!(live.sec_uid, "MS4wLjAB-live");
        assert_eq!(live.online, Some(12_000));
        assert_eq!(live.started_at, Some(1_700_000_000));
        assert_eq!(
            live.avatar_url.as_deref(),
            Some("https://example.com/a.jpg")
        );
        assert_eq!(live.cover_url.as_deref(), Some("https://example.com/c.jpg"));
        assert_eq!(
            live_follow_to_room_info(live, None, None, None)
                .stable_id
                .as_deref(),
            Some("938611933111")
        );
    }

    #[test]
    fn live_follow_to_douyin_follow_preserves_web_rid_and_live_metadata() {
        let live = live_follow("u-live", "938611933111", "7708331906513767187");
        let follow = live_follow_to_douyin_follow(live);
        assert!(follow.is_live);
        assert_eq!(follow.uid, "u-live");
        assert_eq!(follow.web_rid.as_deref(), Some("938611933111"));
        assert_eq!(
            follow.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );
        assert_eq!(follow.uname, "在播-u-live");
        assert_eq!(follow.title, "正在直播");
        assert_eq!(follow.online, Some(123));
        assert_eq!(follow.started_at, Some(1_700_000_000));
        assert_eq!(follow.started_at_source.as_deref(), Some("start_time"));
        assert_eq!(
            follow.cover_url.as_deref(),
            Some("https://example.com/c.jpg")
        );
        assert!(!follow.in_pool);
        assert!(follow.monitor);
        assert!(!follow.auto_record);
        assert!(follow.promoted_room_id.is_none());

        let mut unnamed = live_follow("u-blank", "111222333444", "999888777666");
        unnamed.uname = "   ".into();
        assert_eq!(live_follow_to_douyin_follow(unnamed).uname, "抖音主播");
    }

    #[test]
    fn live_follow_feed_filters_recommendations_ended_and_malformed_items() {
        let mut recommend = live_item("111111111111", "u1", "r1");
        recommend["is_recommend"] = serde_json::json!(1);
        let mut ended = live_item("222222222222", "u2", "r2");
        ended["room"]["status"] = serde_json::json!(4);
        let mut offline = live_item("333333333333", "u3", "r3");
        offline["room"]["room_status"] = serde_json::json!(2);
        let zero_rid = live_item("0", "u4", "r4");
        let mut missing_room_id = live_item("555555555555", "u5", "r5");
        missing_room_id["room"]
            .as_object_mut()
            .unwrap()
            .remove("id_str");
        let mut missing_owner_id = live_item("666666666666", "u6", "r6");
        missing_owner_id["room"]["owner"]
            .as_object_mut()
            .unwrap()
            .remove("id_str");
        let duplicate = live_item("777777777777", "u7", "r7");
        let duplicate_again = live_item("777777777777", "u8", "r8");

        let root = live_root(vec![
            recommend,
            ended,
            offline,
            zero_rid,
            missing_room_id,
            missing_owner_id,
            duplicate,
            duplicate_again,
        ]);
        let lives = parse_live_follows(&root).expect("解析");
        assert_eq!(lives.len(), 1);
        assert_eq!(lives[0].web_rid, "777777777777");
        assert_eq!(lives[0].uid, "u7");
    }

    #[test]
    fn live_follow_feed_null_or_empty_means_nobody_live() {
        let null_root = serde_json::json!({
            "status_code": 0,
            "data": { "data": null }
        });
        assert!(parse_live_follows(&null_root).expect("解析").is_empty());
        let empty_root = live_root(vec![]);
        assert!(parse_live_follows(&empty_root).expect("解析").is_empty());
    }

    #[test]
    fn live_follow_feed_auth_and_risk_errors_are_classified() {
        let unauthorized = serde_json::json!({
            "data": {
                "message": "User doesn't login",
                "prompts": "请登录后进入直播间"
            },
            "extra": { "now": 1_700_000_000_000i64 },
            "status_code": 20003
        });
        let err = parse_live_follows(&unauthorized).expect_err("应报登录失效");
        assert!(err.is_auth_expired(), "{err}");
        assert!(!err.is_risk_blocked(), "{err}");
        assert!(err.to_string().contains("请登录后进入直播间"));

        let blocked = serde_json::json!({
            "status_code": 10011,
            "data": { "message": "blocked" }
        });
        let err = parse_live_follows(&blocked).expect_err("应报风控");
        assert!(err.is_risk_blocked(), "{err}");
        assert!(!err.is_auth_expired(), "{err}");
    }

    #[test]
    fn promoted_room_inherits_configured_default_view_qn() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("omnirec.db")).unwrap();
        assert_eq!(promoted_view_qn(&db), 0);
        db.set_setting("view.default_qn", "40000").unwrap();
        assert_eq!(
            promoted_view_qn(&db),
            40_000,
            "关注池转正房间必须继承用户设置的 default_view_qn"
        );
    }

    fn pending_follow(uid: &str, monitor: bool, auto_record: bool) -> DouyinFollow {
        DouyinFollow {
            uid: uid.to_string(),
            sec_uid: format!("sec-{uid}"),
            uname: format!("主播-{uid}"),
            avatar_url: Some("https://example.com/fallback.jpg".into()),
            is_live: false,
            web_rid: None,
            internal_room_id: None,
            title: String::new(),
            cover_url: None,
            area_name: None,
            online: None,
            started_at: None,
            started_at_source: None,
            in_pool: true,
            monitor,
            auto_record,
            promoted_room_id: None,
        }
    }

    fn live_follow(uid: &str, web_rid: &str, room_id: &str) -> DouyinLiveFollow {
        DouyinLiveFollow {
            uid: uid.to_string(),
            sec_uid: format!("sec-{uid}"),
            web_rid: web_rid.to_string(),
            internal_room_id: room_id.to_string(),
            uname: format!("在播-{uid}"),
            title: "正在直播".into(),
            avatar_url: Some("https://example.com/a.jpg".into()),
            cover_url: Some("https://example.com/c.jpg".into()),
            area_name: None,
            online: Some(123),
            started_at: Some(1_700_000_000),
            started_at_source: Some(crate::platform::douyin::START_SOURCE_START),
        }
    }

    #[test]
    fn promote_live_creates_room_and_marks_follow_promoted() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("omnirec.db")).unwrap();
        db.set_setting("view.default_qn", "40000").unwrap();
        let pending = pending_follow("u-1", true, true);
        db.upsert_douyin_follow(&pending, true, true).unwrap();

        let live = live_follow("u-1", "938611933111", "7708331906513767187");
        let (room_id, info) = promote_live_in_db(&db, &live, &pending)
            .unwrap()
            .expect("应转正");
        assert_eq!(info.host_name, "在播-u-1");
        assert!(info.is_live);
        assert_eq!(info.stable_id.as_deref(), Some("938611933111"));
        let room = db.get_room(&room_id).unwrap().expect("房间应存在");
        assert_eq!(room.platform, "douyin");
        assert_eq!(room.room_key, "938611933111");
        assert!(room.batch_follow);
        assert_eq!(room.platform_uid.as_deref(), Some("u-1"));
        assert_eq!(
            room.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );
        assert_eq!(room.view_qn, 40_000);
        assert!(room.auto_record);
        assert!(!room.monitor_paused);
        assert_eq!(db.pending_douyin_follows().unwrap().len(), 0);
        let follows = db.list_douyin_follows().unwrap();
        assert_eq!(
            follows[0].promoted_room_id.as_deref(),
            Some(room_id.as_str())
        );
        assert!(follows[0].is_live);
        assert_eq!(follows[0].web_rid.as_deref(), Some("938611933111"));
    }

    #[test]
    fn promote_live_merges_into_existing_manual_room_preserving_rules() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("omnirec.db")).unwrap();
        let manual_info = RoomInfo {
            host_name: "手动主播".into(),
            room_name: "离线标题".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            stable_id: Some("938611933111".into()),
            extra: serde_json::Value::Null,
        };
        let now = now_ts();
        let manual = RoomRecord {
            soop_start_source: None,
            id: "manual-room".into(),
            platform: "douyin".into(),
            room_key: "938611933111".into(),
            canonical_url: "https://live.douyin.com/938611933111".into(),
            title: "手动标题".into(),
            host_name: "手动主播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: None,
            online: None,
            auto_record: false,
            monitor_paused: true,
            record_qn: 0,
            view_qn: 25_000,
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
            removed_at: None,
            note: "我的备注".into(),
            tags: "tag".into(),
            title_include: None,
            title_exclude: None,
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: now,
            updated_at: now,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: None,
        };
        db.insert_room(&manual, &manual_info).unwrap();
        db.exec_batch_for_test(
            "UPDATE room SET note = '我的备注', tags = 'tag' WHERE id = 'manual-room'",
        )
        .unwrap();

        let pending = pending_follow("u-1", true, true);
        db.upsert_douyin_follow(&pending, true, true).unwrap();
        let live = live_follow("u-1", "938611933111", "7708331906513767187");
        let (room_id, _info) = promote_live_in_db(&db, &live, &pending)
            .unwrap()
            .expect("应合并到已有房间");
        assert_eq!(room_id, "manual-room");
        let rooms = db.list_rooms().unwrap();
        assert_eq!(rooms.len(), 1, "不得产生重复房间");
        let room = &rooms[0];
        assert!(room.batch_follow, "手动房应升级为关注批量房");
        assert_eq!(room.platform_uid.as_deref(), Some("u-1"));
        assert_eq!(
            room.internal_room_id.as_deref(),
            Some("7708331906513767187")
        );
        assert!(!room.auto_record, "保留原有自动录制规则");
        assert!(room.monitor_paused, "保留原有暂停监控设置");
        assert_eq!(room.view_qn, 25_000, "保留原有观看画质");
        assert_eq!(room.note, "我的备注", "保留原有备注");
    }
    #[test]
    fn live_follow_tracks_start_time_source_and_falls_back_to_create_time() {
        let mut with_start = live_item("938611933111", "u-start", "r-start");
        with_start["room"]["start_time"] = serde_json::json!(1_700_000_000_000_i64);
        with_start["room"]["create_time"] = serde_json::json!(1_699_000_000);

        let mut with_create = live_item("938611933112", "u-create", "r-create");
        with_create["room"]["start_time"] = serde_json::json!(0);
        with_create["room"]["create_time"] = serde_json::json!(1_699_000_000_000_i64);

        let mut invalid = live_item("938611933113", "u-invalid", "r-invalid");
        invalid["room"]["start_time"] = serde_json::json!(-5);
        invalid["room"]["create_time"] = serde_json::json!(0);

        let lives = parse_live_follows(&live_root(vec![with_start, with_create, invalid]))
            .expect("解析在播关注");
        assert_eq!(lives.len(), 3);

        // start_time 优先并统一到秒，可作同场判定依据。
        assert_eq!(lives[0].started_at, Some(1_700_000_000));
        assert_eq!(
            lives[0].started_at_source,
            Some(crate::platform::douyin::START_SOURCE_START)
        );
        let info = live_follow_to_room_info(&lives[0], None, None, None);
        assert_eq!(info.started_at, Some(1_700_000_000));
        assert_eq!(
            crate::platform::douyin::start_source_of(&info.extra),
            Some(crate::platform::douyin::START_SOURCE_START)
        );

        // start_time 无效时界面继续展示 create_time，但来源标记为 create_time。
        assert_eq!(lives[1].started_at, Some(1_699_000_000));
        assert_eq!(
            lives[1].started_at_source,
            Some(crate::platform::douyin::START_SOURCE_CREATE)
        );
        let info = live_follow_to_room_info(&lives[1], None, None, None);
        assert_eq!(info.started_at, Some(1_699_000_000));
        assert_eq!(
            crate::platform::douyin::start_source_of(&info.extra),
            Some(crate::platform::douyin::START_SOURCE_CREATE)
        );

        // 零/负时间不可用，缺失来源时 extra 不写来源字段。
        assert_eq!(lives[2].started_at, None);
        assert_eq!(lives[2].started_at_source, None);
        let info = live_follow_to_room_info(&lives[2], None, None, None);
        assert_eq!(info.started_at, None);
        assert_eq!(crate::platform::douyin::start_source_of(&info.extra), None);
        assert!(info
            .extra
            .get(crate::platform::douyin::START_SOURCE_FIELD)
            .is_none());

        // 历史/手工构造的关注数据没有来源：保留展示值但不标成 start_time。
        let mut legacy = live_follow("u-legacy", "938611933114", "r-legacy");
        legacy.started_at = Some(1_700_000_000);
        legacy.started_at_source = None;
        let info = live_follow_to_room_info(&legacy, None, None, None);
        assert_eq!(info.started_at, Some(1_700_000_000));
        assert_eq!(crate::platform::douyin::start_source_of(&info.extra), None);
    }

    #[test]
    fn t02_live_follow_and_feed_titles_never_claim_single_room_explicit_empty() {
        let live = live_follow("u-title", "938611933111", "r-title");
        let info = live_follow_to_room_info(&live, None, None, None);
        assert_eq!(
            crate::scene::usable_title(&info).as_deref(),
            Some("正在直播")
        );
        assert!(!crate::scene::explicit_empty_title(&info));
        assert!(crate::scene::title_from_response(&info));

        for title in ["", "   ", "\t"] {
            let mut blank = live.clone();
            blank.title = title.into();
            let info = live_follow_to_room_info(&blank, None, None, None);
            assert!(crate::scene::usable_title(&info).is_none());
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "列表/在播流空标题只能是未知，不能当成单房明确空"
            );
            assert!(!crate::scene::title_from_response(&info));
        }

        let mut placeholder = live.clone();
        placeholder.title = "-".into();
        let info = live_follow_to_room_info(&placeholder, None, None, None);
        assert!(crate::scene::usable_title(&info).is_none());
        assert!(!crate::scene::explicit_empty_title(&info));

        let mut missing = live_item("938611933112", "u-missing", "r-missing");
        missing["room"].as_object_mut().unwrap().remove("title");
        let mut blank = live_item("938611933113", "u-blank", "r-blank");
        blank["room"]["title"] = serde_json::json!("   ");
        let mut nulled = live_item("938611933114", "u-null", "r-null");
        nulled["room"]["title"] = serde_json::Value::Null;
        let lives =
            parse_live_follows(&live_root(vec![missing, blank, nulled])).expect("解析在播关注");
        assert_eq!(lives.len(), 3);
        for live in lives {
            assert_eq!(live.title, "");
            let info = live_follow_to_room_info(&live, None, None, None);
            assert!(crate::scene::usable_title(&info).is_none());
            assert!(!crate::scene::explicit_empty_title(&info));
        }
    }
}
