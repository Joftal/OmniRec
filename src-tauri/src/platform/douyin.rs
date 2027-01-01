//! 抖音（live.douyin.com）适配器。
//!
//! 抖音的取流入口是 webcast/room/web/enter，必须带 a_bogus 签名与 ttwid Cookie：
//!   1. GET https://live.douyin.com/{web_rid} 拿 ttwid（响应头 set-cookie）
//!   2. 用 abogus 模块算出 a_bogus，拼在 enter 查询串后面
//!   3. 从 data.data[0].stream_url 取线路与清晰度
//!
//! 实测与坑见 docs/25 §2。这里只做「房间信息 + 流候选」，不开连接、不写文件。

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use omnirec_ipc::QualityInfo;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use url::Url;

use crate::credential;
use crate::platform::{http, PlatformAdapter, PlatformError, PlatformId, RoomInfo, RoomRef};
use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup, StreamPlan};
use crate::proxy::{Purpose, Target};

use super::abogus;
use super::douyin_batch;

const HOME: &str = "https://live.douyin.com";
const ENTER: &str = "https://live.douyin.com/webcast/room/web/enter/";

/// 抖音直播接口的 aid，写死在签名里，不能改。
const AID: &str = "6383";

/// 匿名 ttwid 缓存有效期：定期刷新避免长驻进程一直复用失效或被风控的 ttwid。
const ANON_TTWID_TTL: Duration = Duration::from_secs(6 * 60 * 60);

const TTWID_REGISTER_URL: &str = "https://ttwid.bytedance.com/ttwid/union/register/";

/// RoomInfo.extra 中记录开播时间来源：只有 start_time 可用于抖音同场判定。
pub(crate) const START_SOURCE_FIELD: &str = "_omnirecStartSource";
pub(crate) const START_SOURCE_START: &str = "start_time";
pub(crate) const START_SOURCE_CREATE: &str = "create_time";

fn usable_epoch_seconds(value: Option<i64>) -> Option<i64> {
    value
        .map(douyin_batch::epoch_seconds)
        .filter(|seconds| *seconds > 0)
}

/// 展示用开播时间：start_time 优先，缺失或非正数时退回 create_time；来源单独标记。
pub(crate) fn room_started_at(
    start_time: Option<i64>,
    create_time: Option<i64>,
) -> (Option<i64>, Option<&'static str>) {
    if let Some(started) = usable_epoch_seconds(start_time) {
        (Some(started), Some(START_SOURCE_START))
    } else if let Some(created) = usable_epoch_seconds(create_time) {
        (Some(created), Some(START_SOURCE_CREATE))
    } else {
        (None, None)
    }
}

pub(crate) fn start_source_of(extra: &serde_json::Value) -> Option<&'static str> {
    match extra
        .get(START_SOURCE_FIELD)
        .and_then(serde_json::Value::as_str)
    {
        Some(START_SOURCE_START) => Some(START_SOURCE_START),
        Some(START_SOURCE_CREATE) => Some(START_SOURCE_CREATE),
        _ => None,
    }
}

pub(crate) fn with_start_source(
    mut extra: serde_json::Value,
    source: Option<&'static str>,
) -> serde_json::Value {
    if let (Some(source), Some(map)) = (source, extra.as_object_mut()) {
        map.insert(
            START_SOURCE_FIELD.to_string(),
            serde_json::Value::String(source.to_string()),
        );
    }
    extra
}

/// 匿名 ttwid 缓存按实际出口/端点/路由版本隔离，换代理或重选路后不复用旧标识。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TtwidCacheKey {
    platform: String,
    purpose: Purpose,
    endpoint: Option<String>,
    direct: bool,
    revision: u64,
}

fn ttwid_cache_key(purpose: Purpose) -> Result<TtwidCacheKey, PlatformError> {
    let url = Url::parse(TTWID_REGISTER_URL).expect("固定 ttwid 地址应合法");
    let target = Target::from_url(&url)
        .ok_or_else(|| PlatformError::Parse("抖音匿名标识注册地址缺少主机".into()))?;
    let route = http::route_for("douyin", purpose, Some(&target))?;
    Ok(TtwidCacheKey {
        platform: route.platform,
        purpose: route.purpose,
        endpoint: route.endpoint,
        direct: route.direct,
        revision: route.revision,
    })
}

enum TtwidEntry {
    Ready(String, Instant),
    Limited(Instant),
}

type TtwidCache = tokio::sync::Mutex<HashMap<TtwidCacheKey, TtwidEntry>>;

/// 同一出口的等待者复用注册结果，包括源站明确给出的冷却期限。
pub(crate) async fn anon_ttwid_for(purpose: Purpose) -> Result<Option<String>, PlatformError> {
    static TTWID: std::sync::OnceLock<TtwidCache> = std::sync::OnceLock::new();
    cached_ttwid(
        TTWID.get_or_init(Default::default),
        ttwid_cache_key(purpose)?,
        register_ttwid(purpose),
    )
    .await
}

async fn cached_ttwid(
    cache: &TtwidCache,
    key: TtwidCacheKey,
    register: impl std::future::Future<Output = Result<reqwest::Response, PlatformError>>,
) -> Result<Option<String>, PlatformError> {
    let mut guard = cache.lock().await;
    let now = Instant::now();
    guard.retain(|_, entry| match entry {
        TtwidEntry::Ready(_, until) | TtwidEntry::Limited(until) => *until > now,
    });
    match guard.get(&key) {
        Some(TtwidEntry::Ready(value, _)) => return Ok(Some(value.clone())),
        Some(TtwidEntry::Limited(until)) => {
            let left = *until - now;
            return Err(PlatformError::UpstreamRateLimited {
                platform: "抖音",
                retry_after: left.as_secs() + u64::from(left.subsec_nanos() > 0),
            });
        }
        None => {}
    }
    let response = register.await?;
    // 保持原有 16 项上限，优先淘汰即将过期的标识，保留其他出口的冷却。
    if guard.len() >= 16 {
        if let Some(old) = guard
            .iter()
            .min_by_key(|(_, entry)| match entry {
                TtwidEntry::Ready(_, until) => (false, *until),
                TtwidEntry::Limited(until) => (true, *until),
            })
            .map(|(key, _)| key.clone())
        {
            guard.remove(&old);
        }
    }
    // 注册端点不校验登录态。只识别明确限流，不能把 401/403 误报为账号失效。
    if matches!(response.status().as_u16(), 412 | 429) {
        let err = PlatformError::upstream_limit("抖音", &response);
        let until = Instant::now() + Duration::from_secs(err.retry_after().unwrap_or(30));
        guard.insert(key, TtwidEntry::Limited(until));
        return Err(err);
    }
    let ttwid = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|text| text.split(';').next()?.strip_prefix("ttwid="))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let _ = http::read_body_capped(response, TTWID_REGISTER_URL).await?;
    let Some(ttwid) = ttwid else {
        return Ok(None);
    };
    tracing::debug!(ttwid_len = ttwid.len(), "抖音匿名 ttwid 注册完成");
    guard.insert(
        key,
        TtwidEntry::Ready(ttwid.clone(), Instant::now() + ANON_TTWID_TTL),
    );
    Ok(Some(ttwid))
}

async fn register_ttwid(purpose: Purpose) -> Result<reqwest::Response, PlatformError> {
    let body = json!({
        "region": "cn",
        "aid": 1768,
        "needFid": false,
        "service": "www.ixigua.com",
        "migrate_info": { "ticket": "", "source": "node" },
        "cbUrlProtocol": "https",
        "union": true,
    });
    let request = http::client()
        .post(TTWID_REGISTER_URL)
        .header("User-Agent", abogus::SIGN_UA)
        .header("Content-Type", "application/json")
        .json(&body);
    http::execute("douyin", purpose, request, true, 10).await
}

/// 弹幕兼容入口：默认用途 Danmaku；房间/取流内部使用 [`anon_ttwid_for`] 传递外层用途。
pub(crate) async fn anon_ttwid() -> Result<Option<String>, PlatformError> {
    anon_ttwid_for(Purpose::Danmaku).await
}

fn merge_anon_ttwid(saved: &str, ttwid: Option<String>) -> String {
    let Some(ttwid) = ttwid else {
        return saved.to_string();
    };
    let pair = format!("ttwid={ttwid}");
    if saved.trim().is_empty() {
        pair
    } else {
        credential::merge(saved, &pair)
    }
}

/// 检查 Cookie 串里是否已含非空 `ttwid=`。
pub(crate) fn has_non_empty_ttwid(cookie: &str) -> bool {
    cookie.split(';').any(|pair| {
        pair.trim()
            .strip_prefix("ttwid=")
            .is_some_and(|value| !value.trim().is_empty())
    })
}

/// 无论匿名还是已登录 Cookie 缺少 `ttwid`，都自动补齐匿名 `ttwid`，避免进房/弹幕被空响应拦截。
/// 网络/代理错误向上传递，不能吞成空 ttwid 后误报成登录失败。
pub(crate) async fn ensure_ttwid_cookie_for(
    purpose: Purpose,
    saved: &str,
) -> Result<String, PlatformError> {
    if has_non_empty_ttwid(saved) {
        return Ok(saved.to_string());
    }
    let ttwid = anon_ttwid_for(purpose).await?;
    Ok(merge_anon_ttwid(saved, ttwid))
}

/// 兼容外部弹幕入口（默认用途 Danmaku）。
pub(crate) async fn ensure_ttwid_cookie(saved: &str) -> Result<String, PlatformError> {
    if has_non_empty_ttwid(saved) {
        return Ok(saved.to_string());
    }
    let ttwid = anon_ttwid().await?;
    Ok(merge_anon_ttwid(saved, ttwid))
}

/// 将 `http://` 抖音分享短链升级为 `https://`，防止明文跳转。
fn upgrade_short_url_https(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        if parsed.scheme() == "http" && parsed.set_scheme("https").is_ok() {
            return parsed.to_string();
        }
    }
    trimmed.to_string()
}

/// 从 webcast.amemv.com 分享链接提取 web_rid：优先查询参数，其次纯数字尾段。
fn amemv_rid(url: &Url) -> Option<String> {
    for key in ["web_rid", "rid", "room_id"] {
        if let Some(value) = url
            .query_pairs()
            .find_map(|(name, value)| (name == key).then(|| value.into_owned()))
        {
            let value = value.trim();
            if is_web_rid(value) {
                return Some(value.to_string());
            }
        }
    }
    url.path_segments()?
        .rfind(|part| !part.is_empty())
        .filter(|part| is_web_rid(part))
        .map(str::to_owned)
}

pub struct DouyinAdapter;

impl DouyinAdapter {
    pub fn new() -> Self {
        Self
    }

    fn referer(rid: &str) -> String {
        format!("{HOME}/{rid}")
    }

    /// v.douyin.com 短链要先跟随跳转拿到 web_rid；纯数字直接返回。
    async fn real_room_key(
        &self,
        room: &RoomRef,
        purpose: Purpose,
    ) -> Result<String, PlatformError> {
        if is_web_rid(&room.room_key) {
            return Ok(room.room_key.clone());
        }

        let target_url = upgrade_short_url_https(&room.canonical_url);
        let mut request = http::client()
            .get(&target_url)
            .header("User-Agent", http::USER_AGENT);
        if let Some(cookie) = credential::cookie_for_url(&target_url) {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie) {
                request = request.header(reqwest::header::COOKIE, value);
            }
        }
        let response = http::execute("douyin", purpose, request, true, 10).await?;
        check_short_link_status(&response)?;
        let final_url = response.url().clone();
        let rid = redirected_web_rid(&final_url);
        rid.ok_or_else(|| PlatformError::RoomNotFound(format!("抖音房间 {}", room.input)))
    }

    /// 拿 ttwid 并请求 enter 接口。
    async fn enter(&self, rid: &str, purpose: Purpose) -> Result<EnterResponse, PlatformError> {
        let page_url = Self::referer(rid);
        // 登录态参与房间信息与画质：抖音对已登录账号会返回更高的清晰度档位。
        // Cookie 只发给 douyin.com；响应里的新 ttwid 仍要合并，避免旧 ttwid 过期。
        let saved = credential::cookie_for_url(&page_url).unwrap_or_default();
        let base = ensure_ttwid_cookie_for(purpose, &saved).await?;
        let mut page_request = http::client()
            .get(&page_url)
            .header("User-Agent", abogus::SIGN_UA)
            .header("Accept-Language", "zh-CN,zh;q=0.9");
        if !base.is_empty() {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&base) {
                page_request = page_request.header(reqwest::header::COOKIE, value);
            }
        }
        let page = http::execute("douyin", purpose, page_request, true, 10).await?;

        check_access_status(&page)?;
        let mut cookie_parts: Vec<String> = Vec::new();
        for value in page.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(text) = value.to_str() {
                if let Some(pair) = text.split(';').next() {
                    let pair = pair.trim();
                    if !pair.is_empty() {
                        cookie_parts.push(pair.to_string());
                    }
                }
            }
        }
        // ttwid 是必须的，缺了会拿到空响应或风控页；页面完整读完才算成功并保留读体错误。
        let _ = http::read_body_capped(page, &page_url).await?;

        let fresh = cookie_parts.join("; ");
        let fresh_ttwid = cookie_parts.iter().any(|pair| pair.starts_with("ttwid="));
        let cookie = if base.is_empty() {
            fresh
        } else {
            credential::merge(&base, &fresh)
        };
        let has_ttwid = cookie
            .split(';')
            .any(|pair| pair.trim().starts_with("ttwid="));
        tracing::debug!(
            saved = !saved.is_empty(),
            fresh_ttwid,
            fresh_cookies = cookie_parts.len(),
            has_ttwid,
            "抖音房间页 Cookie 解析完成"
        );
        // 连 ttwid 都拿不到时，继续请求 enter 只会得到空 body。
        if !has_ttwid {
            return Err(PlatformError::Upstream {
                code: 0,
                message: "抖音匿名访问被风控拦截，请登录后再试".into(),
            });
        }

        let signed = abogus::sign(&enter_params(rid), "", &abogus::SignOptions::now());
        let url = format!("{ENTER}?{signed}");
        let mut request = http::client()
            .get(&url)
            .header("User-Agent", abogus::SIGN_UA)
            .header("Referer", &page_url)
            .header("Accept-Language", "zh-CN,zh;q=0.9");
        if !cookie.is_empty() {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie) {
                request = request.header(reqwest::header::COOKIE, value);
            }
        }

        let response = http::execute("douyin", purpose, request, true, 10).await?;
        check_access_status(&response)?;
        if !response.status().is_success() {
            return Err(PlatformError::Network(format!(
                "{ENTER} → HTTP {}",
                response.status()
            )));
        }
        let log_id = response.headers().get("x-tt-logid").cloned();
        let body = http::read_text_capped(response, ENTER).await?;
        // 签名不对时抖音不回 4xx，而是 200 + 空 body，只能自己兜底。
        if body.trim().is_empty() {
            return Err(PlatformError::Upstream {
                code: 0,
                message: format!("抖音房间 {rid} 返回空响应"),
            });
        }
        let mut entered: EnterResponse = serde_json::from_str(&body)
            .map_err(|err| PlatformError::Parse(format!("{ENTER} → {err}")))?;
        entered.log_id = log_id;
        Ok(entered)
    }
}

impl Default for DouyinAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PlatformAdapter for DouyinAdapter {
    fn id(&self) -> PlatformId {
        "douyin"
    }

    fn matches(&self, url: &Url) -> bool {
        url.host_str()
            .map(|host| {
                host == "douyin.com" || host.ends_with(".douyin.com") || host == "webcast.amemv.com"
            })
            .unwrap_or(false)
    }

    fn resolve(&self, input: &str) -> Option<RoomRef> {
        let key = extract_room_key(input)?;
        let canonical = if is_web_rid(&key) {
            format!("{HOME}/{key}")
        } else {
            // 短链强制规范升级为 HTTPS，避免首个跳转请求明文暴露凭据或被劫持。
            upgrade_short_url_https(input)
        };
        Some(RoomRef {
            platform: self.id().to_string(),
            canonical_url: canonical,
            room_key: key,
            input: input.to_string(),
        })
    }

    async fn room_info(&self, room: &RoomRef) -> Result<RoomInfo, PlatformError> {
        let rid = self.real_room_key(room, Purpose::Room).await?;
        let entered = self.enter(&rid, Purpose::Room).await?;
        let (payload, anchor, _) = match unwrap_enter(entered, &rid) {
            Ok(parts) => parts,
            // 30003 / data: null 代表明确未开播：返回离线 RoomInfo，
            // 避免监控收到 Err(NotLive) 跳过下播状态流转导致房间永久卡在「直播中」。
            Err(PlatformError::NotLive) => {
                return Ok(offline_room_info(rid));
            }
            Err(err) => return Err(err),
        };

        Ok(room_info_from_payload(payload, anchor, &rid))
    }

    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError> {
        let rid = self.real_room_key(room, Purpose::Stream).await?;
        let mut entered = self.enter(&rid, Purpose::Stream).await?;
        let log_id = entered.log_id.take();
        let (payload, _, _) = unwrap_enter(entered, &rid)?;

        let stream = payload.stream_url.as_ref().ok_or(PlatformError::NotLive)?;
        if payload.status != 2 {
            return Err(PlatformError::NotLive);
        }

        let qualities = collect_qualities(stream);
        let mut groups =
            groups_for_quality_with(&qualities, qn, crate::platform::recording_selection());
        if groups.is_empty() {
            return Err(empty_groups_error(&payload));
        }
        if let Some(log_id) = log_id.as_ref().and_then(|id| id.to_str().ok()) {
            for candidate in groups.iter_mut().flat_map(|g| &mut g.candidates) {
                mark_flv_trace(candidate, log_id);
            }
        }
        Ok(StreamPlan {
            groups,
            qualities: quality_infos(&qualities),
        })
    }
}

/// enter 接口的响应骨架。字段全部给默认值，抖音会随版本增删字段。
#[derive(Debug, Deserialize, Default)]
struct EnterResponse {
    #[serde(skip)]
    log_id: Option<reqwest::header::HeaderValue>,
    #[serde(default)]
    status_code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<EnterData>,
}

#[derive(Debug, Deserialize, Default)]
struct EnterData {
    #[serde(default)]
    room_status: i64,
    #[serde(default)]
    data: Vec<RoomPayload>,
    #[serde(default)]
    user: Option<Anchor>,
}

/// 只把字符串当作标题字段；缺失、null 或非字符串按未知处理。
fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(text) => Some(text),
        _ => None,
    })
}

#[derive(Debug, Deserialize, Default)]
struct RoomPayload {
    #[serde(default)]
    id_str: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    title: Option<String>,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    room_status: i64,
    #[serde(default)]
    user_count: Option<i64>,
    #[serde(default)]
    user_count_str: Option<String>,
    #[serde(default)]
    cover: Option<Image>,
    #[serde(default)]
    owner: Option<Anchor>,
    #[serde(default)]
    start_time: Option<i64>,
    #[serde(default)]
    create_time: Option<i64>,
    #[serde(default)]
    stream_url: Option<StreamUrl>,
}

#[derive(Debug, Deserialize, Default)]
struct Anchor {
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    sec_uid: String,
    #[serde(default)]
    avatar_thumb: Option<Image>,
}

#[derive(Debug, Deserialize, Default)]
struct Image {
    #[serde(default)]
    url_list: Vec<String>,
}

impl Image {
    fn first(&self) -> Option<String> {
        self.url_list.first().cloned()
    }
}

#[derive(Debug, Deserialize, Default)]
struct StreamUrl {
    #[serde(default)]
    flv_pull_url: Option<BTreeMap<String, String>>,
    #[serde(default)]
    hls_pull_url_map: Option<BTreeMap<String, String>>,
    #[serde(default)]
    resolution_name: BTreeMap<String, String>,
    #[serde(default)]
    live_core_sdk_data: Option<CoreSdk>,
}

#[derive(Debug, Deserialize, Default)]
struct CoreSdk {
    #[serde(default)]
    pull_data: Option<PullData>,
}

#[derive(Debug, Deserialize, Default)]
struct PullData {
    /// 这里是「字符串化的 JSON」，要再解析一次
    #[serde(default)]
    stream_data: Option<String>,
    #[serde(default)]
    options: Option<QualityOptions>,
}

#[derive(Debug, Deserialize, Default)]
struct QualityOptions {
    #[serde(default)]
    qualities: Vec<QualityOption>,
}

#[derive(Debug, Deserialize, Default)]
struct QualityOption {
    #[serde(default)]
    sdk_key: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize, Default)]
struct StreamData {
    #[serde(default)]
    data: BTreeMap<String, StreamWrap>,
}

#[derive(Debug, Deserialize, Default)]
struct StreamWrap {
    #[serde(default)]
    main: Option<MainStream>,
}

#[derive(Debug, Deserialize, Default)]
struct MainStream {
    #[serde(default)]
    flv: Option<String>,
    #[serde(default)]
    hls: Option<String>,
    #[serde(default)]
    sdk_params: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SdkParams {
    #[serde(default, rename = "VCodec")]
    v_codec: String,
    #[serde(default)]
    vbitrate: i64,
    #[serde(default)]
    resolution: String,
    #[serde(default)]
    fps: f64,
}

/// 一个可用的清晰度档位（同档不同协议会拆成多条候选）。
#[derive(Debug, Clone)]
struct Quality {
    key: String,
    name: String,
    qn: u32,
    bitrate_kbps: u32,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f32>,
    codec: Codec,
    flv: Option<String>,
    hls: Option<String>,
}

/// 弹幕长连接需要真实 room_id。页面 SSR 并不保证带 roomIdStr（实测常是 "$undefined"），
/// 所以统一走 enter 接口拿 id_str。
pub(crate) async fn live_room_id(
    web_rid: &str,
) -> Result<(String, bool), crate::platform::PlatformError> {
    let adapter = DouyinAdapter::new();
    let entered = adapter.enter(web_rid, Purpose::Danmaku).await?;
    let (payload, _, _) = unwrap_enter(entered, web_rid)?;
    if payload.id_str.is_empty() {
        return Err(crate::platform::PlatformError::Parse(
            "enter 响应缺少 id_str".into(),
        ));
    }
    Ok((payload.id_str, payload.status == 2))
}

fn room_info_from_payload(payload: RoomPayload, anchor: Option<Anchor>, rid: &str) -> RoomInfo {
    let host_name = anchor
        .as_ref()
        .map(|user| user.nickname.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            payload
                .owner
                .as_ref()
                .map(|user| user.nickname.clone())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| format!("主播 {rid}"));
    let title_field_present = payload.title.is_some();
    let room_name = payload.title.unwrap_or_default();
    let title_text = !room_name.trim().is_empty();
    let (started_at, start_source) = if payload.status == 2 {
        room_started_at(payload.start_time, payload.create_time)
    } else {
        (None, None)
    };
    let mut extra = with_start_source(
        json!({
            "roomId": payload.id_str,
            "status": payload.status,
            "roomStatus": payload.room_status,
            "secUid": anchor.as_ref().map(|user| user.sec_uid.clone()).unwrap_or_default(),
        }),
        start_source,
    );
    // 单房 enter 原始 title 字段缺失/null/非字符串按未知处理，字符串纯空白才算明确空。
    crate::scene::mark_title_from_response(&mut extra, title_field_present && title_text);
    crate::scene::mark_title_explicit_empty(&mut extra, title_field_present && !title_text);
    RoomInfo {
        host_name,
        room_name,
        avatar_url: anchor
            .as_ref()
            .and_then(|user| user.avatar_thumb.as_ref())
            .and_then(Image::first)
            .or_else(|| {
                payload
                    .owner
                    .as_ref()
                    .and_then(|user| user.avatar_thumb.as_ref())
                    .and_then(Image::first)
            }),
        cover_url: payload.cover.as_ref().and_then(Image::first),
        // enter 接口不给分区，room_view_stats 是「x 在线观众」，不能当分区用。
        area_name: None,
        // status: 2 直播中，4 已结束；room_status 同理（0 在播，2 结束）。
        is_live: payload.status == 2,
        started_at,
        online: payload
            .user_count_str
            .as_deref()
            .and_then(parse_count)
            .or(payload.user_count.map(|count| count.max(0) as u64)),
        stable_id: Some(rid.to_string()),
        extra,
    }
}

fn offline_room_info(rid: String) -> RoomInfo {
    RoomInfo {
        host_name: String::new(),
        room_name: String::new(),
        avatar_url: None,
        cover_url: None,
        area_name: None,
        is_live: false,
        started_at: None,
        online: None,
        stable_id: Some(rid),
        extra: json!({}),
    }
}

fn unwrap_enter(
    entered: EnterResponse,
    rid: &str,
) -> Result<(RoomPayload, Option<Anchor>, i64), PlatformError> {
    if entered.status_code != 0 {
        return Err(match entered.status_code {
            // 直播已结束
            30003 => PlatformError::NotLive,
            // 房间不存在 / web_rid 非法
            4001038 => PlatformError::RoomNotFound(format!("抖音房间 {rid}")),
            code => PlatformError::Upstream {
                code,
                message: if entered.message.is_empty() {
                    "抖音接口返回错误".to_string()
                } else {
                    entered.message
                },
            },
        });
    }

    let data = entered.data.ok_or(PlatformError::NotLive)?;
    let room_status = data.room_status;
    let user = data.user;
    let payload = data
        .data
        .into_iter()
        .next()
        .ok_or_else(|| PlatformError::RoomNotFound(format!("抖音房间 {rid}")))?;
    let payload = RoomPayload {
        room_status: if payload.room_status == 0 {
            room_status
        } else {
            payload.room_status
        },
        ..payload
    };
    Ok((payload, user, room_status))
}

/// enter 的查询参数，顺序固定（签名覆盖整个参数串，顺序不能换）。
fn enter_params(rid: &str) -> String {
    let pairs = [
        ("aid", AID),
        ("live_id", "1"),
        ("device_platform", "web"),
        ("language", "zh-CN"),
        ("enter_from", "web_live"),
        ("cookie_enabled", "true"),
        ("screen_width", "1920"),
        ("screen_height", "1080"),
        ("browser_language", "zh-CN"),
        ("browser_platform", "MacIntel"),
        ("browser_name", "Chrome"),
        ("browser_version", "131.0.0.0"),
        ("web_rid", rid),
        ("Room-Enter-User-Login-Ab", "0"),
        ("is_need_double_stream", "false"),
    ];
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", key, encode_query(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// URLSearchParams 风格的编码：只保留 unreserved 字符，空格转 +。
fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn check_access_status(response: &reqwest::Response) -> Result<(), PlatformError> {
    let code = response.status().as_u16();
    if matches!(code, 401 | 403) {
        return Err(PlatformError::Upstream {
            code: i64::from(code),
            message: format!("抖音接口拒绝访问（HTTP {code}）"),
        });
    }
    if matches!(code, 412 | 429) {
        return Err(PlatformError::upstream_limit("抖音", response));
    }
    Ok(())
}

/// 短链跳转上游 5xx 是临时故障，必须报上游错误而不是误判「房间不存在」。
fn check_short_link_status(response: &reqwest::Response) -> Result<(), PlatformError> {
    check_access_status(response)?;
    let code = response.status().as_u16();
    if code >= 500 {
        return Err(PlatformError::Upstream {
            code: i64::from(code),
            message: format!("抖音短链跳转上游暂时异常（HTTP {code}）"),
        });
    }
    Ok(())
}

fn redirected_web_rid(url: &url::Url) -> Option<String> {
    if url.host_str() == Some("webcast.amemv.com") {
        return amemv_rid(url);
    }
    if !matches!(
        url.host_str(),
        Some("live.douyin.com" | "www.douyin.com" | "douyin.com")
    ) {
        return None;
    }
    url.path_segments()?
        .rfind(|part| !part.is_empty())
        .filter(|part| is_web_rid(part))
        .map(str::to_owned)
}

fn is_web_rid(value: &str) -> bool {
    value.len() >= 3 && value.chars().all(|ch| ch.is_ascii_digit())
}

fn extract_room_key(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("douyin:") {
        let rest = rest.trim();
        // 显式前缀只接受纯数字 web_rid，拒绝 douyin:abc 生成非法 URL。
        return is_web_rid(rest).then(|| rest.to_string());
    }
    if is_web_rid(trimmed) {
        return Some(trimmed.to_string());
    }

    let url = Url::parse(trimmed).ok()?;
    let host = url.host_str()?;
    if host == "webcast.amemv.com" {
        if let Some(rid) = amemv_rid(&url) {
            return Some(rid);
        }
        let segment = url.path_segments()?.rfind(|part| !part.is_empty())?;
        return allowed_rid(segment).then(|| segment.to_string());
    }
    if !(host == "douyin.com" || host.ends_with(".douyin.com")) {
        return None;
    }
    let segment = url.path_segments()?.rfind(|part| !part.is_empty())?;
    allowed_rid(segment).then(|| segment.to_string())
}

fn allowed_rid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// 抖音档位：sdk_key 与 qn 的对应关系（见 docs/25 §2.4）。
/// ld/md 都曾映射到 80，这里拆成 80/79，保证标清与极速可以分别选择。
pub fn qn_for_key(key: &str) -> u32 {
    match key {
        "origin" => 10_000,
        "uhd" => 400,
        "hd" => 250,
        "sd" => 150,
        "ld" => 80,
        "md" => 79,
        "ao" => 0,
        _ => synthetic_qn(key),
    }
}

/// 平台新增未知 key 的稳定 qn 空间：远离 0/40000 和已知档位，也避开虎牙
/// 100000+码率的小号段，使用接近完整的 32 位 FNV1a 结果降低碰撞概率。
const UNKNOWN_QN_BASE: u32 = 200_000;
const UNKNOWN_QN_SPAN: u32 = 1_000_000_000;

/// 平台新增未知 key 时给一个稳定且可区分的大号段 qn，避免直接丢档或旧模 7000 碰撞。
fn synthetic_qn(key: &str) -> u32 {
    let hash = key.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    UNKNOWN_QN_BASE + hash % UNKNOWN_QN_SPAN
}

fn is_reserved_quality_qn(qn: u32) -> bool {
    matches!(qn, 0 | 79 | 80 | 150 | 250 | 400 | 10_000 | 40_000)
}

/// 未取得同场可信平台名称时只给中性文案，禁止用通用编号表或内部 sdk_key 改名。
fn neutral_quality_label() -> String {
    "画质待确认".to_string()
}

fn codec_display_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::H265 => "H.265",
        Codec::Av1 => "AV1",
        Codec::Aac => "AAC",
        Codec::Unknown => "未知编码",
    }
}

fn codec_label_present(label: &str, codec: Codec) -> bool {
    let lower = label.to_ascii_lowercase();
    match codec {
        Codec::H264 => lower.contains("h.264") || lower.contains("h264") || lower.contains("avc"),
        Codec::H265 => lower.contains("h.265") || lower.contains("h265") || lower.contains("hevc"),
        Codec::Av1 => lower.contains("av1"),
        Codec::Aac => lower.contains("aac"),
        Codec::Unknown => false,
    }
}

fn quality_hint(label: &str, codec: Codec, bitrate_kbps: u32) -> Option<String> {
    let lower = label.to_ascii_lowercase();
    let mut parts = Vec::new();
    if !codec_label_present(label, codec) {
        parts.push(codec_display_name(codec).to_string());
    }
    if bitrate_kbps > 0 {
        let bitrate = format!("{bitrate_kbps} kbps");
        if !lower.contains(&bitrate) {
            parts.push(bitrate);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// 去掉括号标签和分辨率/帧率尾缀，保留「蓝光4M」等码率关键字。
fn short_quality_label(label: &str) -> String {
    let mut text = label.trim();
    loop {
        let candidate = text
            .strip_suffix('）')
            .and_then(|rest| rest.rfind('（').map(|index| &rest[..index]))
            .or_else(|| {
                text.strip_suffix(')')
                    .and_then(|rest| rest.rfind('(').map(|index| &rest[..index]))
            });
        match candidate.map(str::trim_end) {
            Some(prefix) if !prefix.is_empty() => text = prefix,
            _ => break,
        }
    }
    let trimmed = text.trim_end();
    for suffix in ["帧", "fps", "FPS"] {
        if let Some(before) = trimmed.strip_suffix(suffix) {
            let before = before.trim_end();
            let bare = before.trim_end_matches(|ch: char| ch.is_ascii_digit());
            if bare.len() < before.len() && !bare.trim().is_empty() {
                return bare.trim_end().to_string();
            }
        }
    }
    let token_start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '.')
        .last()
        .map(|(index, _)| index)
        .unwrap_or(trimmed.len());
    let token = &trimmed[token_start..];
    if token.len() >= 2
        && token.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && token.chars().any(|ch| matches!(ch, 'k' | 'K' | 'p' | 'P'))
        && token
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, 'k' | 'K' | 'p' | 'P' | '.'))
    {
        let prefix = trimmed[..token_start].trim_end();
        if !prefix.is_empty() {
            return prefix.to_string();
        }
    }
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        label.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// 已知清晰度等级：origin > uhd > hd > sd > ld > md；未知合成 qn 返回 None。
fn known_quality_rank(qn: u32) -> Option<u8> {
    match qn {
        10_000 => Some(6),
        400 => Some(5),
        250 => Some(4),
        150 => Some(3),
        80 => Some(2),
        79 => Some(1),
        _ => None,
    }
}

/// flv_pull_url 的老式键名到 qn 的映射，SDK 数据缺失时用。
fn qn_for_legacy(key: &str) -> u32 {
    match key {
        "FULL_HD1" => 400,
        "HD1" => 250,
        "SD2" => 150,
        "SD1" => 80,
        "ORIGION" | "ORIGIN" => 10_000,
        _ => synthetic_qn(key),
    }
}

fn parse_count(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (number, unit) = if let Some(rest) = trimmed.strip_suffix('万') {
        (rest, 10_000f64)
    } else if let Some(rest) = trimmed.strip_suffix('亿') {
        (rest, 100_000_000f64)
    } else {
        (trimmed, 1f64)
    };
    number
        .parse::<f64>()
        .ok()
        .map(|value| (value * unit).round() as u64)
}

/// 把 stream_url 摊平成档位表：优先 live_core_sdk_data（有 origin 与码率），
/// 缺失时退回 flv_pull_url / hls_pull_url_map。
fn collect_qualities(stream: &StreamUrl) -> Vec<Quality> {
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let mut qualities: Vec<Quality> = Vec::new();

    if let Some(pull) = stream
        .live_core_sdk_data
        .as_ref()
        .and_then(|sdk| sdk.pull_data.as_ref())
    {
        if let Some(options) = &pull.options {
            for option in &options.qualities {
                let name = option.name.trim();
                if !option.sdk_key.is_empty() && !name.is_empty() {
                    names.insert(option.sdk_key.clone(), name.to_string());
                }
            }
        }

        if let Some(raw) = &pull.stream_data {
            if let Ok(parsed) = serde_json::from_str::<StreamData>(raw) {
                for (key, wrap) in parsed.data {
                    // ao 是纯音频，不参与清晰度选择
                    if key == "ao" || key == "hls" || key == "flv" {
                        continue;
                    }
                    let Some(main) = wrap.main else { continue };
                    let flv = main.flv.filter(|url| !url.trim().is_empty());
                    let hls = main.hls.filter(|url| !url.trim().is_empty());
                    if flv.is_none() && hls.is_none() {
                        continue;
                    }
                    let params = main
                        .sdk_params
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<SdkParams>(text).ok())
                        .unwrap_or_default();
                    let (width, height) = parse_resolution(&params.resolution);
                    qualities.push(Quality {
                        key: key.clone(),
                        name: names
                            .get(&key)
                            .cloned()
                            .unwrap_or_else(neutral_quality_label),
                        qn: qn_for_key(&key),
                        bitrate_kbps: (params.vbitrate.max(0) / 1000) as u32,
                        width,
                        height,
                        fps: (params.fps > 0.0).then_some(params.fps as f32),
                        codec: parse_codec(&params.v_codec),
                        flv,
                        hls,
                    });
                }
            }
        }
    }

    if qualities.is_empty() {
        // 老接口形态：同时遍历 flv_pull_url 与 hls_pull_url_map，避免仅 HLS 房间被误判离线。
        let flv_map = stream.flv_pull_url.as_ref();
        let hls_map = stream.hls_pull_url_map.as_ref();
        let mut keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for map in [flv_map, hls_map].into_iter().flatten() {
            keys.extend(map.keys().cloned());
        }
        for key in keys {
            let flv = flv_map
                .and_then(|map| map.get(&key))
                .cloned()
                .filter(|url| !url.trim().is_empty());
            let hls = hls_map
                .and_then(|map| map.get(&key))
                .cloned()
                .filter(|url| !url.trim().is_empty());
            if flv.is_none() && hls.is_none() {
                continue;
            }
            let qn = qn_for_legacy(&key);
            let trusted_name = stream
                .resolution_name
                .get(&key)
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            qualities.push(Quality {
                name: trusted_name.unwrap_or_else(neutral_quality_label),
                key,
                qn,
                bitrate_kbps: 0,
                width: None,
                height: None,
                fps: None,
                codec: Codec::Unknown,
                flv,
                hls,
            });
        }
    }

    ensure_unique_quality_qns(&mut qualities);
    let max_known_bitrate = qualities
        .iter()
        .filter(|quality| known_quality_rank(quality.qn).is_some())
        .map(|quality| quality.bitrate_kbps)
        .max()
        .unwrap_or(0);
    qualities.sort_by(|left, right| {
        let left_rank = known_quality_rank(left.qn).unwrap_or({
            if max_known_bitrate > 0 && left.bitrate_kbps > max_known_bitrate {
                7
            } else {
                0
            }
        });
        let right_rank = known_quality_rank(right.qn).unwrap_or({
            if max_known_bitrate > 0 && right.bitrate_kbps > max_known_bitrate {
                7
            } else {
                0
            }
        });
        right_rank
            .cmp(&left_rank)
            .then_with(|| right.bitrate_kbps.cmp(&left.bitrate_kbps))
            .then_with(|| left.key.cmp(&right.key))
    });
    qualities
}

/// 未知 key 的哈希 qn 若与另一档碰撞，按当前档位集合稳定地探测下一个空闲值。
fn ensure_unique_quality_qns(qualities: &mut [Quality]) {
    let mut assigned: BTreeMap<u32, String> = BTreeMap::new();
    for quality in qualities.iter_mut() {
        if quality.qn == 0 {
            continue;
        }
        let original = quality.qn;
        // 已知 qn 是平台既有编号，绝不重排，只处理未知大号段碰撞。
        if known_quality_rank(original).is_some() {
            assigned.insert(original, quality.key.clone());
            continue;
        }
        let same_key = assigned
            .get(&original)
            .is_some_and(|owner| owner == &quality.key);
        if same_key {
            continue;
        }
        let occupied = assigned.contains_key(&original);
        if !occupied && !is_reserved_quality_qn(original) {
            assigned.insert(original, quality.key.clone());
            continue;
        }
        let mut candidate = original.saturating_add(1);
        while candidate <= 40_000
            || is_reserved_quality_qn(candidate)
            || assigned.contains_key(&candidate)
        {
            candidate = candidate
                .checked_add(1)
                .unwrap_or(UNKNOWN_QN_BASE + UNKNOWN_QN_SPAN - 1);
            if candidate <= 40_000 {
                candidate = UNKNOWN_QN_BASE;
            }
        }
        quality.qn = candidate;
        assigned.insert(candidate, quality.key.clone());
    }
}

fn quality_infos(qualities: &[Quality]) -> Vec<QualityInfo> {
    // 同一 qn 可能有 ld/md 等多个平台键，保留码率更高的展示项。
    let mut map: BTreeMap<u32, (u32, String, QualityInfo)> = BTreeMap::new();
    let max_known_bitrate = qualities
        .iter()
        .filter(|quality| known_quality_rank(quality.qn).is_some())
        .map(|quality| quality.bitrate_kbps)
        .max()
        .unwrap_or(0);
    for quality in qualities {
        if quality.qn == 0 {
            continue;
        }
        let label = quality.name.clone();
        let available = quality.flv.is_some() || quality.hls.is_some();
        let info = QualityInfo {
            qn: quality.qn,
            short_label: Some(short_quality_label(&label)),
            hint: quality_hint(&label, quality.codec, quality.bitrate_kbps),
            label,
            available,
            codec: Some(quality.codec.as_str().to_string()),
            codecs: vec![quality.codec.as_str().to_string()],
            unavailable_reason: (!available).then(|| "unavailable".to_string()),
            rank_kbps: (quality.bitrate_kbps > 0).then_some(quality.bitrate_kbps),
        };
        match map.get(&quality.qn) {
            Some((current, _, _)) if *current >= quality.bitrate_kbps => {}
            _ => {
                map.insert(
                    quality.qn,
                    (quality.bitrate_kbps, quality.key.clone(), info),
                );
            }
        }
    }
    let rank_of = |qn: u32, bitrate: u32| -> u8 {
        known_quality_rank(qn).unwrap_or({
            if max_known_bitrate > 0 && bitrate > max_known_bitrate {
                7
            } else {
                0
            }
        })
    };
    let mut infos: Vec<(u32, String, QualityInfo)> = map.into_values().collect();
    infos.sort_by(
        |(left_bit, left_key, left), (right_bit, right_key, right)| {
            let left_rank = rank_of(left.qn, *left_bit);
            let right_rank = rank_of(right.qn, *right_bit);
            right_rank
                .cmp(&left_rank)
                .then_with(|| right_bit.cmp(left_bit))
                .then_with(|| left_key.cmp(right_key))
        },
    );
    infos.into_iter().map(|(_, _, info)| info).collect()
}

fn parse_resolution(text: &str) -> (Option<u32>, Option<u32>) {
    let mut parts = text.split('x');
    let width = parts.next().and_then(|part| part.parse::<u32>().ok());
    let height = parts.next().and_then(|part| part.parse::<u32>().ok());
    match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => (Some(width), Some(height)),
        _ => (None, None),
    }
}

fn parse_codec(text: &str) -> Codec {
    match text.to_ascii_lowercase().as_str() {
        "264" | "h264" => Codec::H264,
        "265" | "h265" | "hevc" => Codec::H265,
        "av1" => Codec::Av1,
        _ => Codec::Unknown,
    }
}

/// 自动/40000「最高可用」选最高画质：已知清晰度按 origin > uhd > hd > sd > ld > md；
/// 未知 sdk_key 只有在真实码率高于全部已知档时才能胜出，不靠合成编号大小排序。
fn highest_quality(qualities: &[Quality]) -> Option<&Quality> {
    let mut best_known: Option<&Quality> = None;
    let mut max_known_bitrate = 0u32;
    let mut best_unknown: Option<&Quality> = None;
    for quality in qualities.iter().filter(|quality| quality.qn != 0) {
        if let Some(rank) = known_quality_rank(quality.qn) {
            max_known_bitrate = max_known_bitrate.max(quality.bitrate_kbps);
            best_known = match best_known {
                None => Some(quality),
                Some(current) => {
                    let current_rank = known_quality_rank(current.qn).unwrap_or(0);
                    let better = rank > current_rank
                        || (rank == current_rank
                            && (quality.bitrate_kbps > current.bitrate_kbps
                                || (quality.bitrate_kbps == current.bitrate_kbps
                                    && quality.qn > current.qn)));
                    Some(if better { quality } else { current })
                }
            };
        } else {
            best_unknown = match best_unknown {
                None => Some(quality),
                Some(current) => {
                    let better = quality.bitrate_kbps > current.bitrate_kbps
                        || (quality.bitrate_kbps == current.bitrate_kbps
                            && quality.key < current.key);
                    Some(if better { quality } else { current })
                }
            };
        }
    }
    match (best_known, best_unknown) {
        (Some(known), Some(unknown)) => {
            if max_known_bitrate > 0 && unknown.bitrate_kbps > max_known_bitrate {
                Some(unknown)
            } else {
                Some(known)
            }
        }
        (Some(known), None) => Some(known),
        (None, Some(unknown)) => Some(unknown),
        (None, None) => qualities.iter().max_by_key(|quality| {
            (
                quality.bitrate_kbps,
                std::cmp::Reverse(quality.key.as_str()),
            )
        }),
    }
}

/// 缺档回退：按已知层级优先最近较低档，其次最低较高档；未知 key 不按合成 qn
/// 距离猜测，按当场可信层级/可比较码率与稳定标识回退。
fn pick_missing_quality(qualities: &[Quality], qn: u32, recording: bool) -> Option<&Quality> {
    let Some(target_rank) = known_quality_rank(qn) else {
        // 目标未知档不在本次清单里：不做编号差猜测。
        if recording {
            let known = qualities
                .iter()
                .filter(|quality| known_quality_rank(quality.qn).is_some())
                .max_by_key(|quality| {
                    (
                        known_quality_rank(quality.qn).unwrap_or(0),
                        quality.bitrate_kbps,
                        std::cmp::Reverse(quality.key.as_str()),
                    )
                });
            return known.or_else(|| highest_quality(qualities));
        }
        return highest_quality(qualities);
    };
    let mut lower: Option<&Quality> = None;
    let mut higher: Option<&Quality> = None;
    for quality in qualities {
        let Some(rank) = known_quality_rank(quality.qn) else {
            continue;
        };
        if rank < target_rank {
            let replace = lower.is_none_or(|current| {
                let current_rank = known_quality_rank(current.qn).unwrap_or(0);
                rank > current_rank
                    || (rank == current_rank && quality.bitrate_kbps > current.bitrate_kbps)
            });
            if replace {
                lower = Some(quality);
            }
        } else if rank > target_rank {
            let replace = higher.is_none_or(|current| {
                let current_rank = known_quality_rank(current.qn).unwrap_or(0);
                rank < current_rank
                    || (rank == current_rank && quality.bitrate_kbps < current.bitrate_kbps)
            });
            if replace {
                higher = Some(quality);
            }
        }
    }
    lower.or(higher).or_else(|| highest_quality(qualities))
}

/// 观看选档：qn=0 或 40000（最高可用哨兵）按已知清晰度序/真实码率选最高；
/// 其余优先精确匹配平台键，缺档按已知层级/可比较码率回退。
fn pick_quality(qualities: &[Quality], qn: u32) -> Option<&Quality> {
    if qualities.is_empty() {
        return None;
    }
    if qn == 0 || qn == 40_000 {
        return highest_quality(qualities);
    }
    if let Some(exact) = qualities.iter().find(|quality| quality.qn == qn) {
        return Some(exact);
    }
    pick_missing_quality(qualities, qn, false)
}

/// 录制选档（D1/D2）：与观看共用精确匹配和缺档回退，不再按 qn 绝对差选档。
fn pick_quality_recording(qualities: &[Quality], qn: u32) -> Option<&Quality> {
    if qualities.is_empty() {
        return None;
    }
    if qn == 0 || qn == 40_000 {
        return highest_quality(qualities);
    }
    if let Some(exact) = qualities.iter().find(|quality| quality.qn == qn) {
        return Some(exact);
    }
    pick_missing_quality(qualities, qn, true)
}

#[cfg(test)]
fn build_groups(stream: &StreamUrl, qn: u32) -> Vec<StreamGroup> {
    let qualities = collect_qualities(stream);
    groups_for_quality(&qualities, qn)
}

/// 只有已确认在播（status=2）且响应中的原始地址容器显式存在并全部为空时，
/// 才能归入地址暂未就绪。字段缺失（默认反序列化为空）、空串地址、SDK 解析失败、
/// 以及列表非空但被清晰度/编码策略过滤空，都继续走原有 NotLive。
fn stream_url_has_explicit_empty_addresses(stream: &StreamUrl) -> bool {
    let mut explicitly_empty = false;
    for map in [
        stream.flv_pull_url.as_ref(),
        stream.hls_pull_url_map.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !map.is_empty() {
            return false;
        }
        explicitly_empty = true;
    }

    if let Some(sdk) = &stream.live_core_sdk_data {
        let Some(pull) = &sdk.pull_data else {
            return false;
        };
        let Some(raw) = &pull.stream_data else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
            return false;
        };
        let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
            return false;
        };
        if !data.is_empty() {
            return false;
        }
        explicitly_empty = true;
    }
    explicitly_empty
}

fn empty_groups_error(payload: &RoomPayload) -> PlatformError {
    if payload.status == 2
        && payload
            .stream_url
            .as_ref()
            .is_some_and(stream_url_has_explicit_empty_addresses)
    {
        PlatformError::StreamNotReady("抖音本场暂未生成播放地址".into())
    } else {
        PlatformError::NotLive
    }
}

fn append_quality_url(
    groups: &mut Vec<StreamGroup>,
    quality: &Quality,
    url: Option<&str>,
    format: StreamFormat,
    fixed_priority: Option<u32>,
    next_priority: &mut u32,
) {
    let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) else {
        return;
    };
    let group_name = format!("{} {}", cdn_tag(url), format.as_str().to_uppercase());
    let weight = match format {
        StreamFormat::Hls => (quality.bitrate_kbps.max(1) as f64) - 0.5,
        _ => quality.bitrate_kbps.max(1) as f64,
    };
    let item = candidate(quality, url, format, weight);
    if let Some(group) = groups.iter_mut().find(|group| group.name == group_name) {
        group.candidates.push(item);
        return;
    }
    let priority = match fixed_priority {
        Some(priority) => priority,
        None => {
            let priority = *next_priority;
            *next_priority = (*next_priority).saturating_add(1);
            priority
        }
    };
    groups.push(StreamGroup {
        name: group_name,
        priority,
        candidates: vec![item],
    });
}

fn groups_for_quality_with(qualities: &[Quality], qn: u32, recording: bool) -> Vec<StreamGroup> {
    let picked = if recording {
        pick_quality_recording(qualities, qn)
    } else {
        pick_quality(qualities, qn)
    };
    let Some(quality) = picked else {
        return Vec::new();
    };

    let mut groups = Vec::new();
    let mut next_priority = 2u32;
    // 选中档保持原始线路/封装优先级，自动模式仍优先本轮选择；录制只返回选中档。
    append_quality_url(
        &mut groups,
        quality,
        quality.flv.as_deref(),
        StreamFormat::Flv,
        Some(0),
        &mut next_priority,
    );
    append_quality_url(
        &mut groups,
        quality,
        quality.hls.as_deref(),
        StreamFormat::Hls,
        Some(1),
        &mut next_priority,
    );
    if recording {
        return groups;
    }
    // 观看时同一轮清单里其他可用档位也作为后备候选，供共用选择器按设备编码能力
    // 过滤回退；不发起新请求，候选始终归入自身 CDN 线路组，不贴到选中档线路。
    for other in qualities {
        if std::ptr::eq(other, quality) {
            continue;
        }
        append_quality_url(
            &mut groups,
            other,
            other.flv.as_deref(),
            StreamFormat::Flv,
            None,
            &mut next_priority,
        );
        append_quality_url(
            &mut groups,
            other,
            other.hls.as_deref(),
            StreamFormat::Hls,
            None,
            &mut next_priority,
        );
    }
    groups
}

#[cfg(test)]
fn groups_for_quality(qualities: &[Quality], qn: u32) -> Vec<StreamGroup> {
    groups_for_quality_with(qualities, qn, false)
}

fn candidate(quality: &Quality, url: &str, format: StreamFormat, weight: f64) -> StreamCandidate {
    let mut attrs = BTreeMap::new();
    attrs.insert("qn".to_string(), quality.qn.to_string());
    attrs.insert("sdkKey".to_string(), quality.key.clone());
    attrs.insert("bitrateKbps".to_string(), quality.bitrate_kbps.to_string());
    attrs.insert("label".to_string(), quality.name.clone());

    StreamCandidate {
        id: format!("{}-{}", quality.key, format.as_str()),
        name: format!(
            "{} · {} · {}",
            quality.name,
            format.as_str().to_uppercase(),
            codec_display_name(quality.codec)
        ),
        weight,
        format,
        codec: Some(quality.codec),
        width: quality.width,
        height: quality.height,
        fps: quality.fps,
        bitrate_kbps: Some(quality.bitrate_kbps),
        url: Some(url.to_string()),
        // CDN 只认签名参数，不需要登录 Cookie；这里只补 Referer/UA，
        // 避免把账号凭据发给第三方节点。证书由 ffmpeg 自己校验。
        headers: BTreeMap::from([
            ("Referer".to_string(), format!("{HOME}/")),
            ("User-Agent".to_string(), http::USER_AGENT.to_string()),
        ]),
        attrs,
    }
}

/// 仅标记与本次 enter 响应头完全对应的追踪号，保留业务前缀供共享键比较。
/// 原始 URL 原样用于回源，响应头和追踪号不写入附加属性。
pub(crate) fn mark_flv_trace(candidate: &mut StreamCandidate, log_id: &str) {
    if candidate.format != StreamFormat::Flv
        || log_id.len() != 34
        || !log_id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return;
    }
    let Some(url) = candidate.url.as_deref().and_then(|s| Url::parse(s).ok()) else {
        return;
    };
    if !url
        .domain()
        .is_some_and(|host| host.ends_with(".douyincdn.com"))
        || !url.path().ends_with(".flv")
    {
        return;
    }
    let mut traces = url.query_pairs().filter(|(key, _)| key == "t_id");
    let Some((_, trace)) = traces.next() else {
        return;
    };
    let Some((prefix, tail)) = trace.split_once('-') else {
        return;
    };
    let Some((request, suffix)) = tail.split_once('-') else {
        return;
    };
    if traces.next().is_none()
        && prefix.len() == 3
        && prefix.bytes().all(|b| b.is_ascii_digit())
        && request == log_id
        && suffix.len() == 6
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        candidate
            .attrs
            .insert("douyinTracePrefix".into(), prefix.into());
    }
}

/// 从 CDN 域名里取线路标记：pull-flv-c13.douyincdn.com → c13
fn cdn_tag(url: &str) -> String {
    let host = Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_default();
    let first = host.split('.').next().unwrap_or_default();
    for prefix in ["pull-flv-", "pull-hls-", "pull-"] {
        if let Some(rest) = first.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    if first.is_empty() {
        "CDN".to_string()
    } else {
        first.to_string()
    }
}

#[cfg(test)]
mod tests {
    fn response_status(code: u16) -> reqwest::Response {
        axum::http::Response::builder()
            .status(code)
            .header("Retry-After", "83")
            .body("")
            .unwrap()
            .into()
    }
    #[test]
    fn access_limits_are_reported_to_scheduler() {
        assert!(check_access_status(&response_status(200)).is_ok());
        for code in [412, 429] {
            let err = check_access_status(&response_status(code)).unwrap_err();
            assert!(err.is_rate_limited());
            assert_eq!(err.retry_after(), Some(83));
        }
    }

    fn registration_key(purpose: Purpose) -> TtwidCacheKey {
        TtwidCacheKey {
            platform: "douyin".into(),
            purpose,
            endpoint: None,
            direct: true,
            revision: 1,
        }
    }

    #[tokio::test]
    async fn anonymous_registration_shares_limits_and_recovery_with_ten_thousand_waiters() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = TtwidCache::default();
        let key = registration_key(Purpose::Room);
        let calls = AtomicUsize::new(0);
        for status in [429, 412, 200] {
            let register = || async {
                calls.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                Ok(axum::http::Response::builder()
                    .status(status)
                    .header("Retry-After", "83")
                    .header("Set-Cookie", "ttwid=fixture; Path=/")
                    .body("")
                    .unwrap()
                    .into())
            };
            let wave = (0..10000).map(|_| cached_ttwid(&cache, key.clone(), register()));
            for reply in futures_util::future::join_all(wave).await {
                if status == 200 {
                    assert_eq!(reply.unwrap().as_deref(), Some("fixture"));
                } else {
                    let err = reply.unwrap_err();
                    assert!(matches!(err, PlatformError::UpstreamRateLimited { .. }));
                    assert!((1..=83).contains(&err.retry_after().unwrap()));
                }
            }
            assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
            if status != 200 {
                let mut entries = cache.lock().await;
                let TtwidEntry::Limited(until) = entries.get_mut(&key).unwrap() else {
                    panic!("限流响应不得写入匿名标识");
                };
                *until = Instant::now();
            }
        }
    }

    #[tokio::test]
    async fn anonymous_registration_only_cools_the_affected_scope_on_explicit_limits() {
        let cache = TtwidCache::default();
        let room = registration_key(Purpose::Room);
        for status in [401, 403, 500] {
            let result =
                cached_ttwid(&cache, room.clone(), async { Ok(response_status(status)) }).await;
            assert!(result.unwrap().is_none());
            assert!(cache.lock().await.is_empty());
        }
        let err = cached_ttwid(&cache, room.clone(), async { Ok(response_status(429)) })
            .await
            .unwrap_err();
        assert_eq!(err.retry_after(), Some(83));
        assert!(!err.is_auth_expired());
        let other = registration_key(Purpose::Stream);
        assert!(
            cached_ttwid(&cache, other, async { Ok(response_status(200)) })
                .await
                .unwrap()
                .is_none()
        );
        let limited = cached_ttwid(&cache, room, async {
            panic!("冷却中不应重新注册")
        })
        .await
        .unwrap_err();
        assert!(limited.is_rate_limited());
    }
    #[test]
    fn redirected_room_requires_douyin_host_and_accepts_trailing_slash() {
        for (url, valid) in [
            ("https://live.douyin.com/938611933111/", true),
            ("https://example.org/938611933111", false),
        ] {
            assert_eq!(
                super::redirected_web_rid(&url.parse().unwrap()).is_some(),
                valid
            );
        }
    }

    use super::*;

    fn sdk_stream_with_codecs(
        options: &[(&str, &str)],
        entries: &[(&str, u32, &str, &str)],
    ) -> StreamUrl {
        let qualities: Vec<serde_json::Value> = options
            .iter()
            .map(|(key, name)| json!({ "sdk_key": key, "name": name }))
            .collect();
        let data: serde_json::Map<String, serde_json::Value> = entries
            .iter()
            .map(|(key, bitrate, codec, cdn)| {
                let sdk_params = json!({
                    "VCodec": codec,
                    "vbitrate": bitrate * 1000,
                    "resolution": "1920x1080",
                    "fps": 25
                })
                .to_string();
                (
                    (*key).to_string(),
                    json!({
                        "main": {
                            "flv": format!("https://pull-flv-{cdn}.douyincdn.com/{key}.flv"),
                            "sdk_params": sdk_params
                        }
                    }),
                )
            })
            .collect();
        let stream_data = json!({ "data": data }).to_string();
        serde_json::from_value(json!({
            "live_core_sdk_data": {
                "pull_data": {
                    "options": { "qualities": qualities },
                    "stream_data": stream_data
                }
            }
        }))
        .expect("sdk stream fixture")
    }

    fn sdk_stream(options: &[(&str, &str)], entries: &[(&str, u32)]) -> StreamUrl {
        let with_codecs: Vec<(&str, u32, &str, &str)> = entries
            .iter()
            .map(|(key, bitrate)| (*key, *bitrate, "h264", "c13"))
            .collect();
        sdk_stream_with_codecs(options, &with_codecs)
    }

    #[test]
    fn resolves_room_ids_and_urls() {
        let adapter = DouyinAdapter::new();
        let cases = [
            "https://live.douyin.com/734977595361",
            "https://live.douyin.com/734977595361?enter_from=web_live",
            "734977595361",
            "douyin:734977595361",
        ];
        for input in cases {
            let room = adapter.resolve(input).expect(input);
            assert_eq!(room.room_key, "734977595361", "input={input}");
            assert_eq!(room.platform, "douyin");
        }

        let short = adapter
            .resolve("https://v.douyin.com/iAbCdEf/")
            .expect("短链也能收下");
        assert_eq!(short.canonical_url, "https://v.douyin.com/iAbCdEf/");
        assert!(!is_web_rid(&short.room_key));

        assert!(adapter.resolve("https://www.bilibili.com/1").is_none());
        assert!(adapter.resolve("").is_none());

        assert!(
            adapter.resolve("douyin:abc").is_none(),
            "非数字 douyin: 前缀必须拒绝"
        );
        assert!(adapter.resolve("douyin:123x").is_none());
        assert_eq!(
            adapter.resolve("douyin:734977595361").unwrap().room_key,
            "734977595361"
        );

        let webcast_path = adapter
            .resolve("https://webcast.amemv.com/douyinlive/gameplay/734977595361?is_x=1")
            .expect("webcast 分享链接尾段应能提取房间号");
        assert_eq!(webcast_path.room_key, "734977595361");
        assert_eq!(
            webcast_path.canonical_url,
            "https://live.douyin.com/734977595361"
        );

        let webcast_query = adapter
            .resolve("https://webcast.amemv.com/share/info?web_rid=734977595361")
            .expect("webcast 分享链接查询参数应能提取房间号");
        assert_eq!(webcast_query.room_key, "734977595361");

        let webcast_short = adapter
            .resolve("https://webcast.amemv.com/share/AbCdEf")
            .expect("webcast 短链应保留短链跳转链");
        assert_eq!(
            webcast_short.canonical_url,
            "https://webcast.amemv.com/share/AbCdEf"
        );
        assert!(!is_web_rid(&webcast_short.room_key));
        assert!(adapter.resolve("https://webcast.amemv.com/").is_none());
    }

    #[test]
    fn short_link_upstream_failures_are_not_reported_as_room_not_found() {
        for code in [500, 502, 503] {
            let err =
                check_short_link_status(&response_status(code)).expect_err("5xx 应返回上游错误");
            assert!(
                matches!(err, PlatformError::Upstream { code: err_code, .. } if err_code == i64::from(code)),
                "HTTP {code} 不能误报 RoomNotFound: {err}"
            );
            assert!(!matches!(err, PlatformError::RoomNotFound(_)));
        }
        assert!(check_short_link_status(&response_status(200)).is_ok());
        assert!(
            check_short_link_status(&response_status(404)).is_ok(),
            "404 交给落点解析判断"
        );
        assert!(check_access_status(&response_status(412))
            .unwrap_err()
            .is_rate_limited());
        assert!(check_short_link_status(&response_status(429))
            .unwrap_err()
            .is_rate_limited());
    }

    #[test]
    fn enter_params_keep_order() {
        let params = enter_params("123456");
        assert!(params.starts_with("aid=6383&live_id=1&device_platform=web"));
        assert!(params
            .contains("&web_rid=123456&Room-Enter-User-Login-Ab=0&is_need_double_stream=false"));
        assert!(!params.contains("a_bogus"));
    }

    #[test]
    fn maps_qn_and_keys() {
        assert_eq!(qn_for_key("origin"), 10_000);
        assert_eq!(qn_for_key("uhd"), 400);
        assert_eq!(qn_for_key("hd"), 250);
        assert_eq!(qn_for_key("sd"), 150);
        assert_eq!(qn_for_key("ld"), 80);
        assert_eq!(qn_for_key("md"), 79);
        assert_eq!(qn_for_key("ao"), 0);
        assert_eq!(qn_for_legacy("FULL_HD1"), 400);
        assert_eq!(qn_for_legacy("SD1"), 80);
        assert_eq!(neutral_quality_label(), "画质待确认");
        assert_eq!(short_quality_label("蓝光60帧"), "蓝光");
        assert_eq!(short_quality_label("蓝光4M"), "蓝光4M");
    }

    #[test]
    fn every_quality_key_gets_a_unique_qn() {
        let keys = ["origin", "uhd", "hd", "sd", "ld", "md", "custom-key"];
        let mut seen = std::collections::BTreeSet::new();
        for key in keys {
            let qn = qn_for_key(key);
            assert!(qn > 0, "{key} 应该映射到可用 qn");
            assert!(seen.insert(qn), "{key} 的 qn {qn} 与其它档位冲突");
        }
        let quality = |key: &str, name: &str, bitrate: u32| Quality {
            key: key.to_string(),
            name: name.to_string(),
            qn: qn_for_key(key),
            bitrate_kbps: bitrate,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            codec: Codec::H264,
            flv: Some("https://example.com/live.flv".to_string()),
            hls: None,
        };
        let infos = quality_infos(&[
            quality("ld", "标清", 800),
            quality("md", "极速", 500),
            quality("custom-key", "自定义", 1200),
            quality("ao", "纯音频", 0),
        ]);
        assert_eq!(infos.len(), 3, "纯音频不应进入画质清单");
        let qns: std::collections::BTreeSet<u32> = infos.iter().map(|info| info.qn).collect();
        assert_eq!(qns.len(), 3, "画质清单里 qn 必须唯一");
    }

    #[test]
    fn parses_counts() {
        assert_eq!(parse_count("0"), Some(0));
        assert_eq!(parse_count("1.2万"), Some(12_000));
        assert_eq!(parse_count("3.5亿"), Some(350_000_000));
        assert_eq!(parse_count(""), None);
    }

    const FIXTURE: &str = r#"{
      "status_code": 0,
      "data": {
        "room_status": 0,
        "user": {
          "nickname": "测试主播",
          "sec_uid": "MS4wLjABAAAA",
          "avatar_thumb": { "url_list": ["https://p3.douyinpic.com/avatar.jpeg"] }
        },
        "data": [
          {
            "id_str": "7704580089446419235",
            "title": "测试直播间",
            "status": 2,
            "user_count_str": "1.2万",
            "cover": { "url_list": ["https://p3.douyinpic.com/cover.jpeg"] },
            "room_view_stats": { "display_long": "游戏" },
            "stream_url": {
              "flv_pull_url": {
                "FULL_HD1": "http://pull-flv-c13.douyincdn.com/stage/stream-1_uhd.flv",
                "SD1": "http://pull-flv-c13.douyincdn.com/stage/stream-1_ld.flv"
              },
              "hls_pull_url_map": {
                "FULL_HD1": "http://pull-hls-c13.douyincdn.com/stage/stream-1_uhd.m3u8"
              },
              "live_core_sdk_data": {
                "pull_data": {
                  "options": {
                    "qualities": [
                      { "name": "原画", "sdk_key": "origin" },
                      { "name": "蓝光", "sdk_key": "uhd" },
                      { "name": "高清", "sdk_key": "sd" }
                    ]
                  },
                  "stream_data": "{\"data\":{\"origin\":{\"main\":{\"flv\":\"http://pull-flv-c13.douyincdn.com/stage/stream-1_or4.flv\",\"hls\":\"http://pull-hls-c13.douyincdn.com/stage/stream-1_or4.m3u8\",\"sdk_params\":\"{\\\"VCodec\\\":\\\"h264\\\",\\\"vbitrate\\\":9191424,\\\"resolution\\\":\\\"1920x1080\\\",\\\"fps\\\":59}\"}},\"sd\":{\"main\":{\"flv\":\"http://pull-flv-c13.douyincdn.com/stage/stream-1_sd.flv\",\"sdk_params\":\"{\\\"VCodec\\\":\\\"h264\\\",\\\"vbitrate\\\":2000000,\\\"resolution\\\":\\\"1280x720\\\",\\\"fps\\\":30}\"}},\"ao\":{\"main\":{\"flv\":\"http://pull-flv-c13.douyincdn.com/stage/stream-1_ao.flv\"}}}}"
                }
              }
            }
          }
        ]
      }
    }"#;

    fn fixture_room() -> (RoomPayload, Option<Anchor>) {
        let entered: EnterResponse = serde_json::from_str(FIXTURE).expect("fixture");
        let (payload, anchor, _) = unwrap_enter(entered, "7704580089446419235").expect("unwrap");
        (payload, anchor)
    }

    #[test]
    fn parses_enter_payload() {
        let (payload, anchor) = fixture_room();
        assert_eq!(payload.title.as_deref(), Some("测试直播间"));
        assert_eq!(payload.status, 2);
        assert_eq!(payload.user_count_str.as_deref(), Some("1.2万"));
        assert_eq!(
            anchor.map(|user| user.nickname),
            Some("测试主播".to_string())
        );

        let stream = payload.stream_url.expect("stream_url");
        let qualities = collect_qualities(&stream);
        // origin / sd 两条，ao 被丢弃
        assert_eq!(qualities.len(), 2);
        assert_eq!(qualities[0].key, "origin");
        assert_eq!(qualities[0].qn, 10_000);
        assert_eq!(qualities[0].bitrate_kbps, 9191);
        assert_eq!(qualities[0].width, Some(1920));
        assert_eq!(qualities[0].name, "原画");
        assert_eq!(qualities[1].key, "sd");
        assert_eq!(qualities[1].qn, 150);
    }

    #[test]
    fn t02_single_room_enter_title_marks_explicit_empty_only_for_present_blank_string() {
        let text = payload_from(serde_json::json!({
            "id_str": "7708331906513767187",
            "status": 2,
            "title": "今晚决赛",
            "start_time": 1_700_000_000
        }));
        let info = room_info_from_payload(text, None, "938611933111");
        assert_eq!(
            crate::scene::usable_title(&info).as_deref(),
            Some("今晚决赛")
        );
        assert!(!crate::scene::explicit_empty_title(&info));
        assert_eq!(start_source_of(&info.extra), Some(START_SOURCE_START));

        for blank in ["", "   ", "\t\n"] {
            let payload = payload_from(serde_json::json!({
                "id_str": "7708331906513767187",
                "status": 2,
                "title": blank,
                "create_time": 1_690_000_000
            }));
            let info = room_info_from_payload(payload, None, "938611933111");
            assert!(crate::scene::explicit_empty_title(&info), "{blank:?}");
            assert!(crate::scene::usable_title(&info).is_none());
            assert_eq!(start_source_of(&info.extra), Some(START_SOURCE_CREATE));
        }

        for raw in [
            serde_json::json!({"id_str": "7708331906513767187", "status": 2}),
            serde_json::json!({"id_str": "7708331906513767187", "status": 2, "title": null}),
            serde_json::json!({"id_str": "7708331906513767187", "status": 2, "title": 123}),
            serde_json::json!({"id_str": "7708331906513767187", "status": 2, "title": "-"}),
        ] {
            let info = room_info_from_payload(payload_from(raw), None, "938611933111");
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "缺失/null/非字符串/占位都不是单房明确空: {:?}",
                info.room_name
            );
            assert!(crate::scene::usable_title(&info).is_none());
        }

        let offline = payload_from(serde_json::json!({
            "id_str": "7708331906513767187",
            "status": 4,
            "title": ""
        }));
        let info = room_info_from_payload(offline, None, "938611933111");
        assert!(!crate::scene::explicit_empty_title(&info));
    }

    #[test]
    fn picks_exact_quality_and_falls_back_by_known_hierarchy() {
        let (payload, _) = fixture_room();
        let stream = payload.stream_url.expect("stream_url");

        let groups = build_groups(&stream, 10_000);
        assert_eq!(groups.len(), 2, "FLV 与 HLS 各一组");
        let candidate = &groups[0].candidates[0];
        assert_eq!(candidate.attrs.get("qn").map(String::as_str), Some("10000"));
        assert_eq!(candidate.name, "原画 · FLV · H.264");
        assert_eq!(
            candidate.attrs.get("label").map(String::as_str),
            Some("原画")
        );
        assert_eq!(candidate.format, StreamFormat::Flv);
        assert_eq!(groups[0].name, "c13 FLV");
        assert_eq!(candidate.width, Some(1920));

        // 请求 ld(80)：没有 ld 档，只有更高的 sd(150)，取最低较高档 sd。
        let groups = build_groups(&stream, 80);
        assert_eq!(
            groups[0].candidates[0].attrs.get("qn").map(String::as_str),
            Some("150")
        );

        // 自动：码率最高
        let groups = build_groups(&stream, 0);
        assert_eq!(
            groups[0].candidates[0].attrs.get("qn").map(String::as_str),
            Some("10000")
        );
    }

    #[test]
    fn falls_back_to_legacy_flv_map() {
        let stream: StreamUrl = serde_json::from_str(
            r#"{
              "flv_pull_url": { "FULL_HD1": "http://pull-flv-t5.douyincdn.com/a.flv", "SD1": "http://pull-flv-t5.douyincdn.com/b.flv" },
              "resolution_name": { "FULL_HD1": "蓝光", "SD1": "标清" }
            }"#,
        )
        .expect("legacy");
        let qualities = collect_qualities(&stream);
        assert_eq!(qualities.len(), 2);
        assert_eq!(qualities[0].qn, 400);

        let groups = build_groups(&stream, 400);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].candidates[0].name, "蓝光 · FLV · 未知编码");
        assert_eq!(
            groups[0].candidates[0]
                .attrs
                .get("label")
                .map(String::as_str),
            Some("蓝光")
        );
        assert_eq!(groups[0].name, "t5 FLV");
    }

    #[test]
    fn short_url_upgrades_cleartext_http_to_https() {
        let adapter = DouyinAdapter::new();
        let short = adapter
            .resolve("http://v.douyin.com/iAbCdEf/")
            .expect("http 短链应自动升级为 https");
        assert_eq!(short.canonical_url, "https://v.douyin.com/iAbCdEf/");
        assert_eq!(
            upgrade_short_url_https("http://v.douyin.com/abc/"),
            "https://v.douyin.com/abc/"
        );
        assert_eq!(
            upgrade_short_url_https("https://v.douyin.com/abc/"),
            "https://v.douyin.com/abc/"
        );
    }

    #[test]
    fn pick_quality_auto_breaks_zero_bitrate_ties_by_qn() {
        let stream: StreamUrl = serde_json::from_str(
            r#"{
              "flv_pull_url": {
                "FULL_HD1": "https://pull-flv-t5.douyincdn.com/hd.flv",
                "SD1": "https://pull-flv-t5.douyincdn.com/sd.flv"
              },
              "resolution_name": { "FULL_HD1": "蓝光", "SD1": "标清" }
            }"#,
        )
        .expect("legacy");
        let qualities = collect_qualities(&stream);
        assert!(qualities.iter().all(|q| q.bitrate_kbps == 0));
        let picked = pick_quality(&qualities, 0).expect("应选中最高档");
        assert_eq!(picked.qn, 400, "0 码率并列时应优先高 qn 而非最后一项 SD1");
    }

    #[test]
    fn pick_quality_40000_prefers_uhd_over_low_bitrate_synthetic_key() {
        let quality = |key: &str, qn: u32, bitrate: u32| Quality {
            key: key.to_string(),
            name: key.to_string(),
            qn,
            bitrate_kbps: bitrate,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            codec: Codec::H264,
            flv: Some(format!("https://example.com/{key}.flv")),
            hls: None,
        };
        let synthetic = synthetic_qn("low_test");
        let qualities = vec![
            quality("uhd", 400, 6000),
            quality("low_test", synthetic, 800),
        ];
        assert!(synthetic > 40_000);
        let picked = pick_quality(&qualities, 40_000).expect("应选出最高可用档位");
        assert_eq!(
            picked.key, "uhd",
            "未知低码率合成 qn 不能比 uhd(400) 更接近 40000"
        );
        let auto = pick_quality(&qualities, 0).expect("自动选档");
        assert_eq!(auto.key, "uhd");
        let infos = quality_infos(&qualities);
        assert_eq!(infos[0].qn, 400, "低码率未知档不能排到蓝光上面");

        // 未知 sdk_key 确有高于全部已知档的真实码率时才允许胜出。
        let high_unknown = vec![
            quality("uhd", 400, 6000),
            quality("low_test", synthetic, 12_000),
        ];
        assert_eq!(pick_quality(&high_unknown, 40_000).unwrap().key, "low_test");
    }

    #[test]
    fn same_session_platform_names_win_and_missing_names_stay_neutral() {
        // 同场把 250 命名为「蓝光」，原画与蓝光同为 1920x1080，仍保留独立档位。
        let stream = sdk_stream(
            &[("origin", "原画"), ("hd", "蓝光"), ("sd", "高清")],
            &[("origin", 8000), ("hd", 4000), ("sd", 2000)],
        );
        let qualities = collect_qualities(&stream);
        assert_eq!(qualities.len(), 3);
        assert!(qualities
            .iter()
            .all(|quality| quality.width == Some(1920) && quality.height == Some(1080)));
        let infos = quality_infos(&qualities);
        assert_eq!(infos.len(), 3, "同尺寸的不同平台档位必须保留为独立选项");
        let hd = infos.iter().find(|info| info.qn == 250).unwrap();
        assert_eq!(hd.label, "蓝光");
        assert_eq!(hd.short_label.as_deref(), Some("蓝光"));
        assert_eq!(hd.hint.as_deref(), Some("H.264 · 4000 kbps"));
        assert_eq!(hd.codec.as_deref(), Some("h264"));
        assert_eq!(hd.codecs, vec!["h264"]);
        assert_eq!(hd.rank_kbps, Some(4000));
        assert!(hd.available);
        assert_eq!(hd.unavailable_reason, None);
        assert!(infos.iter().all(|info| info.label != "超清"));
        let origin = infos.iter().find(|info| info.qn == 10_000).unwrap();
        assert_eq!(origin.label, "原画");
        assert_eq!(origin.rank_kbps, Some(8000));
        assert_eq!(origin.hint.as_deref(), Some("H.264 · 8000 kbps"));

        // 未提供可信名称时使用中性文案，不拼 sdk_key；同名档用已核实码率提示区分。
        let unnamed = sdk_stream(&[], &[("hd", 4000), ("new_key", 3000)]);
        let collected = collect_qualities(&unnamed);
        let keys: Vec<&str> = collected
            .iter()
            .map(|quality| quality.key.as_str())
            .collect();
        assert!(keys.contains(&"hd") && keys.contains(&"new_key"));
        let infos = quality_infos(&collected);
        assert_eq!(infos.len(), 2);
        assert!(infos.iter().all(|info| info.label == "画质待确认"));
        assert!(infos
            .iter()
            .all(|info| !info.label.contains("hd") && !info.label.contains("new_key")));
        assert_eq!(
            infos
                .iter()
                .find(|info| info.qn == 250)
                .unwrap()
                .hint
                .as_deref(),
            Some("H.264 · 4000 kbps")
        );
        let new_key = infos
            .iter()
            .find(|info| info.qn == qn_for_key("new_key"))
            .unwrap();
        assert_eq!(new_key.hint.as_deref(), Some("H.264 · 3000 kbps"));
        assert!(infos.iter().all(|info| !matches!(
            info.label.as_str(),
            "原画" | "蓝光" | "超清" | "高清" | "标清" | "极速"
        )));
        let unnamed_groups = groups_for_quality_with(&collected, 250, false);
        let hd_candidate = unnamed_groups
            .iter()
            .flat_map(|group| &group.candidates)
            .find(|candidate| candidate.attrs.get("sdkKey").map(String::as_str) == Some("hd"))
            .unwrap();
        assert_eq!(
            hd_candidate.attrs.get("label").map(String::as_str),
            Some("画质待确认")
        );
        assert!(hd_candidate.name.starts_with("画质待确认 · FLV"));
        assert_eq!(
            hd_candidate.attrs.get("sdkKey").map(String::as_str),
            Some("hd"),
            "sdk_key 本身不能因显示名缺失而改写"
        );

        // 只有旧地址表时保留明确 key 映射；缺少 resolution_name 也不能猜通用名或拼 key。
        let legacy: StreamUrl = serde_json::from_value(json!({
            "flv_pull_url": { "FULL_HD1": "https://pull-flv-t5.douyincdn.com/a.flv" }
        }))
        .expect("legacy");
        let legacy_qualities = collect_qualities(&legacy);
        assert_eq!(legacy_qualities[0].qn, 400);
        assert_eq!(legacy_qualities[0].name, "画质待确认");
        assert_eq!(legacy_qualities[0].key, "FULL_HD1");
        let infos = quality_infos(&legacy_qualities);
        assert_eq!(infos[0].label, "画质待确认");
        assert_eq!(infos[0].rank_kbps, None);
        assert_eq!(infos[0].codecs, vec!["unknown"]);
        assert_eq!(infos[0].hint.as_deref(), Some("未知编码"));
    }

    #[test]
    fn four_and_six_tier_rooms_show_their_own_catalogs() {
        let four = sdk_stream(
            &[
                ("origin", "原画"),
                ("uhd", "蓝光"),
                ("sd", "高清"),
                ("ld", "标清"),
            ],
            &[("origin", 8000), ("uhd", 4000), ("sd", 2000), ("ld", 1000)],
        );
        let six = sdk_stream(
            &[
                ("origin", "原画"),
                ("uhd", "蓝光"),
                ("hd", "超清"),
                ("sd", "高清"),
                ("ld", "标清"),
                ("md", "极速"),
            ],
            &[
                ("origin", 8000),
                ("uhd", 4000),
                ("hd", 3000),
                ("sd", 2000),
                ("ld", 1000),
                ("md", 500),
            ],
        );
        let four_infos = quality_infos(&collect_qualities(&four));
        let six_infos = quality_infos(&collect_qualities(&six));
        assert_eq!(
            four_infos
                .iter()
                .map(|info| info.label.as_str())
                .collect::<Vec<_>>(),
            vec!["原画", "蓝光", "高清", "标清"]
        );
        assert_eq!(
            six_infos
                .iter()
                .map(|info| info.label.as_str())
                .collect::<Vec<_>>(),
            vec!["原画", "蓝光", "超清", "高清", "标清", "极速"]
        );
        assert_eq!(four_infos.len(), 4);
        assert_eq!(six_infos.len(), 6);
    }

    #[test]
    fn missing_tier_fallback_never_uses_absolute_qn_distance() {
        let quality = |key: &str, qn: u32, bitrate: u32| Quality {
            key: key.to_string(),
            name: neutral_quality_label(),
            qn,
            bitrate_kbps: bitrate,
            width: Some(1920),
            height: Some(1080),
            fps: Some(25.0),
            codec: Codec::H264,
            flv: Some(format!("https://example.com/{key}.flv")),
            hls: None,
        };
        // 目标 250 缺档：未知 key 的合成 qn 恰好是 251，旧绝对差会选它；新规则应选已知较低档 sd。
        let with_neighbor = vec![quality("neighbor", 251, 9000), quality("sd", 150, 1000)];
        assert_eq!(
            pick_quality(&with_neighbor, 250).unwrap().key,
            "sd",
            "缺档不能按编号绝对差选择未知合成档"
        );
        assert_eq!(
            pick_quality_recording(&with_neighbor, 250).unwrap().key,
            "sd"
        );

        // 未知目标 key 不在清单：合成 qn 数值接近某个未知档时，也不能按距离选它。
        let missing_key = "missing_key";
        let target_qn = qn_for_key(missing_key);
        let neighbor_key = "neighbor_key";
        let neighbor_qn = target_qn.wrapping_add(1);
        let absent = vec![
            quality("origin", 10_000, 8000),
            quality("sd", 150, 1000),
            quality(neighbor_key, neighbor_qn, 1000),
        ];
        let picked = pick_quality(&absent, target_qn).expect("未知目标应回退");
        assert_eq!(picked.key, "origin", "未知目标不能按合成 qn 距离选档");
        assert_eq!(
            pick_quality_recording(&absent, target_qn).unwrap().key,
            "origin"
        );

        // 精确命中平台键仍优先于任何更高档。
        let present = vec![
            quality("origin", 10_000, 8000),
            quality(neighbor_key, neighbor_qn, 1000),
        ];
        assert_eq!(
            pick_quality(&present, neighbor_qn).unwrap().key,
            neighbor_key
        );
        assert_eq!(
            pick_quality(&present, neighbor_qn).unwrap().key,
            pick_quality(&present, neighbor_qn).unwrap().key
        );
    }

    #[test]
    fn viewing_candidates_include_same_catalog_fallback_without_touching_recording_or_lines() {
        let stream = sdk_stream_with_codecs(
            &[("origin", "原画"), ("hd", "蓝光"), ("sd", "高清")],
            &[
                ("origin", 6000, "h264", "c13"),
                ("hd", 4000, "h265", "t5"),
                ("sd", 2000, "h264", "c13"),
            ],
        );
        let qualities = collect_qualities(&stream);
        let infos = quality_infos(&qualities);

        let view_groups = groups_for_quality_with(&qualities, 250, false);
        let primary = view_groups
            .iter()
            .find(|group| group.name == "t5 FLV")
            .expect("选中档原线路");
        assert_eq!(primary.priority, 0);
        assert!(primary.candidates.iter().all(|candidate| candidate
            .attrs
            .get("qn")
            .map(String::as_str)
            == Some("250")));
        assert!(primary.candidates.iter().all(|candidate| {
            candidate
                .url
                .as_deref()
                .is_some_and(|url| url.contains("pull-flv-t5"))
        }));

        let fallback = view_groups
            .iter()
            .find(|group| group.name == "c13 FLV")
            .expect("其他档位的自身 CDN 线路组");
        assert!(fallback.priority > primary.priority);
        let fallback_qns: Vec<&str> = fallback
            .candidates
            .iter()
            .map(|candidate| candidate.attrs.get("qn").map(String::as_str).unwrap())
            .collect();
        assert!(fallback_qns.contains(&"10000") && fallback_qns.contains(&"150"));
        assert!(fallback.candidates.iter().all(|candidate| {
            candidate.codec == Some(Codec::H264)
                && candidate
                    .url
                    .as_deref()
                    .is_some_and(|url| url.contains("pull-flv-c13"))
        }));

        // 录制选流不附加任何其他档位后备候选。
        let recording_groups = groups_for_quality_with(&qualities, 250, true);
        assert_eq!(recording_groups.len(), 1);
        assert_eq!(recording_groups[0].name, "t5 FLV");
        assert_eq!(recording_groups[0].candidates.len(), 1);
        assert_eq!(
            recording_groups[0].candidates[0]
                .attrs
                .get("qn")
                .map(String::as_str),
            Some("250")
        );

        // 自动模式优先本轮平台选中的首选档，不因后备候选改变起播优先。
        let support_all = omnirec_ipc::ViewCodecSupport {
            h264: Some(true),
            h265: Some(true),
            av1: Some(true),
            ..Default::default()
        };
        let auto_groups = groups_for_quality_with(&qualities, 0, false);
        let auto =
            crate::view::selection::pick("douyin", &infos, &auto_groups, 0, None, 0, &support_all)
                .expect("自动模式应选出首选档");
        assert_eq!(auto.0.attrs.get("qn").map(String::as_str), Some("10000"));

        // 设备不支持选中的 H265 档时，共用观看选择器从同一清单取得 H264 合法后备，
        // 且返回的是后备档自己的 c13 线路，而不是被选中的 t5 线路。
        let support_h264_only = omnirec_ipc::ViewCodecSupport {
            h264: Some(true),
            h265: Some(false),
            av1: Some(false),
            ..Default::default()
        };
        let picked = crate::view::selection::pick(
            "douyin",
            &infos,
            &view_groups,
            250,
            None,
            0,
            &support_h264_only,
        )
        .expect("应有兼容编码后备候选");
        assert_eq!(picked.0.codec, Some(Codec::H264));
        assert_eq!(picked.0.attrs.get("qn").map(String::as_str), Some("150"));
        assert_eq!(picked.1.name, "c13 FLV");
        assert!(picked
            .0
            .url
            .as_deref()
            .is_some_and(|url| url.contains("pull-flv-c13")));

        // 设备支持选中档时仍精确命中该档及其原线路。
        let picked = crate::view::selection::pick(
            "douyin",
            &infos,
            &view_groups,
            250,
            None,
            0,
            &support_all,
        )
        .expect("支持编码时应命中选中档");
        assert_eq!(picked.0.codec, Some(Codec::H265));
        assert_eq!(picked.0.attrs.get("qn").map(String::as_str), Some("250"));
        assert_eq!(picked.1.name, "t5 FLV");
    }

    #[test]
    fn collect_qualities_ignores_blank_urls_and_keeps_hls_only_legacy() {
        let stream: StreamUrl = serde_json::from_str(
            r#"{
              "flv_pull_url": { "FULL_HD1": "   " },
              "hls_pull_url_map": {
                "FULL_HD1": "https://pull-hls-t5.douyincdn.com/hd.m3u8",
                "SD1": ""
              },
              "resolution_name": { "FULL_HD1": "蓝光", "SD1": "标清" }
            }"#,
        )
        .expect("hls-only legacy");
        let qualities = collect_qualities(&stream);
        assert_eq!(qualities.len(), 1);
        assert_eq!(qualities[0].qn, 400);
        assert!(qualities[0].flv.is_none());
        assert_eq!(
            qualities[0].hls.as_deref(),
            Some("https://pull-hls-t5.douyincdn.com/hd.m3u8")
        );
    }

    fn payload_from(value: serde_json::Value) -> RoomPayload {
        serde_json::from_value(value).expect("RoomPayload fixture")
    }

    #[test]
    fn explicit_empty_raw_addresses_are_stream_not_ready_only_when_live() {
        for stream_url in [
            json!({"flv_pull_url": {}, "hls_pull_url_map": {}}),
            json!({"flv_pull_url": {}}),
            json!({"hls_pull_url_map": {}}),
            json!({"live_core_sdk_data": {"pull_data": {"stream_data": "{\"data\":{}}"}}}),
            json!({
                "flv_pull_url": {},
                "hls_pull_url_map": {},
                "live_core_sdk_data": {"pull_data": {"stream_data": "{\"data\":{}}"}}
            }),
        ] {
            let payload = payload_from(json!({"status": 2, "stream_url": stream_url}));
            assert!(
                matches!(
                    empty_groups_error(&payload),
                    PlatformError::StreamNotReady(_)
                ),
                "显式空原始地址列表应归为未就绪"
            );
        }

        // 未确认在播（status != 2）时即使地址列表显式为空也不能归为未就绪。
        let offline = payload_from(json!({
            "status": 4,
            "stream_url": {"flv_pull_url": {}, "hls_pull_url_map": {}}
        }));
        assert!(matches!(
            empty_groups_error(&offline),
            PlatformError::NotLive
        ));
    }

    #[test]
    fn missing_or_malformed_or_nonempty_douyin_address_fields_stay_not_live() {
        for raw in [
            json!({"status": 2}),
            json!({"status": 2, "stream_url": {}}),
            json!({"status": 2, "stream_url": {"resolution_name": {}}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {}}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {"pull_data": {}}}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {
                "pull_data": {"stream_data": "not-json"}
            }}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {
                "pull_data": {"stream_data": "{\"data\":null}"}
            }}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {
                "pull_data": {"stream_data": "{\"other\":{}}"}
            }}}),
            // 原始列表非空，只是地址为空串/全部无有效媒体：属于原有分类，不是显式空列表。
            json!({"status": 2, "stream_url": {"flv_pull_url": {"FULL_HD1": "   "}}}),
            json!({"status": 2, "stream_url": {"live_core_sdk_data": {
                "pull_data": {"stream_data": "{\"data\":{\"origin\":{\"main\":{\"flv\":\" \",\"hls\":\"\"}}}}}"}
            }}}),
            // 已有非空原始列表时，即使 SDK 显式为空也不能归为地址未生成。
            json!({"status": 2, "stream_url": {
                "flv_pull_url": {"FULL_HD1": "   "},
                "live_core_sdk_data": {"pull_data": {"stream_data": "{\"data\":{}}"}}
            }}),
            // SDK 容器存在但缺少必要子字段，视为不完整/缺失，不能当成显式空。
            json!({"status": 2, "stream_url": {
                "flv_pull_url": {},
                "live_core_sdk_data": {}
            }}),
        ] {
            let payload = payload_from(raw);
            assert!(
                matches!(empty_groups_error(&payload), PlatformError::NotLive),
                "缺失、畸形或非空地址不能归为未就绪: {payload:?}"
            );
        }
    }

    #[test]
    fn unknown_quality_keys_get_distinct_deterministic_qns() {
        let keys: Vec<String> = (0..200).map(|index| format!("new_tier_{index}")).collect();
        let mut seen = std::collections::BTreeSet::new();
        for key in &keys {
            let first = qn_for_key(key);
            let again = qn_for_key(key);
            assert_eq!(first, again, "同一个未知 key 必须稳定");
            assert!(first > 40_000, "未知 key 不能占用 0/40000 或旧档位");
            assert!(
                seen.insert(first),
                "未知 key {key} 的 qn {first} 与其它 key 冲突"
            );
        }
        let mut qualities = vec![
            Quality {
                key: "new_a".into(),
                name: "新档A".into(),
                qn: 500,
                bitrate_kbps: 1000,
                width: None,
                height: None,
                fps: None,
                codec: Codec::H264,
                flv: Some("https://example.com/a.flv".into()),
                hls: None,
            },
            Quality {
                key: "new_b".into(),
                name: "新档B".into(),
                qn: 500,
                bitrate_kbps: 1200,
                width: None,
                height: None,
                fps: None,
                codec: Codec::H264,
                flv: Some("https://example.com/b.flv".into()),
                hls: None,
            },
        ];
        ensure_unique_quality_qns(&mut qualities);
        assert_ne!(qualities[0].qn, qualities[1].qn);
        assert!(!is_reserved_quality_qn(qualities[0].qn));
        assert!(!is_reserved_quality_qn(qualities[1].qn));
    }

    #[test]
    fn recording_super_hd_prefers_lower_sd_over_higher_bluray() {
        let quality = |key: &str, name: &str, bitrate: u32| Quality {
            key: key.to_string(),
            name: name.to_string(),
            qn: qn_for_key(key),
            bitrate_kbps: bitrate,
            width: Some(1920),
            height: Some(1080),
            fps: Some(30.0),
            codec: Codec::H264,
            flv: Some(format!("https://pull-flv-c13.douyincdn.com/{key}.flv")),
            hls: None,
        };
        let qualities = vec![quality("uhd", "蓝光", 6000), quality("sd", "标清", 1000)];
        // 目标超清(250)缺失：先找低档标清(150)，不能因为蓝光(400)编号更接近而上选。
        let picked = pick_quality_recording(&qualities, 250).expect("应回退低档");
        assert_eq!(picked.key, "sd");
        // 只有更高档时取最低的更高档。
        let higher = vec![
            quality("origin", "原画", 9000),
            quality("uhd", "蓝光", 6000),
        ];
        let picked = pick_quality_recording(&higher, 250).expect("应临时上选蓝光");
        assert_eq!(picked.key, "uhd");
        // 未知新档不参与普通目标回退，编号大也不能胜出。
        let with_unknown = vec![
            quality("sd", "标清", 1000),
            quality("new_future", "未知新档", 9000),
        ];
        let picked = pick_quality_recording(&with_unknown, 250).expect("应选已知低档");
        assert_eq!(picked.key, "sd");
    }

    #[test]
    fn same_quality_flv_and_hls_candidates_keep_format_identity() {
        let (payload, _) = fixture_room();
        let stream = payload.stream_url.expect("stream_url");
        let qualities = collect_qualities(&stream);
        let groups = groups_for_quality_with(&qualities, 10_000, true);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].candidates[0].format, StreamFormat::Flv);
        assert_eq!(groups[1].candidates[0].format, StreamFormat::Hls);
        assert_ne!(groups[0].candidates[0].id, groups[1].candidates[0].id);
        assert!(groups.iter().all(|group| {
            group.candidates[0].attrs.get("qn").map(String::as_str) == Some("10000")
        }));
    }

    #[test]
    fn has_non_empty_ttwid_checks_actual_cookie_value() {
        assert!(has_non_empty_ttwid("sessionid=a; ttwid=1%7Cabc"));
        assert!(!has_non_empty_ttwid("sessionid=a; ttwid="));
        assert!(!has_non_empty_ttwid("sessionid=a; other_ttwid=123"));
        assert!(!has_non_empty_ttwid("sessionid=a"));
    }

    #[test]
    fn maps_cdn_tags() {
        assert_eq!(cdn_tag("http://pull-flv-c13.douyincdn.com/x.flv"), "c13");
        assert_eq!(cdn_tag("https://pull-hls-t5.douyincdn.com/x.m3u8"), "t5");
        assert_eq!(cdn_tag("http://pull-t5.douyincdn.com/x.flv"), "t5");
        assert_eq!(cdn_tag("not a url"), "CDN");
    }

    /// 联网冒烟：OMNIREC_DOUYIN_ROOM=<web_rid> cargo test --lib -- --ignored --nocapture douyin
    #[tokio::test]
    #[ignore = "需要访问抖音接口"]
    async fn live_room_probe() {
        let rid =
            std::env::var("OMNIREC_DOUYIN_ROOM").unwrap_or_else(|_| "369324308707".to_string());
        let adapter = DouyinAdapter::new();
        let room = adapter
            .resolve(&format!("douyin:{rid}"))
            .expect("解析房间号失败");
        let info = adapter.room_info(&room).await.expect("取房间信息失败");
        println!(
            "room: {} / {} live={} area={:?} online={:?}",
            info.host_name, info.room_name, info.is_live, info.area_name, info.online
        );
        match adapter.stream_groups(&room, 10_000).await {
            Ok(groups) => {
                println!("groups={}", groups.len());
                for group in &groups {
                    for candidate in &group.candidates {
                        println!(
                            "  line {} / {} weight={} qn={} {}x{} bitrate={} format={}",
                            group.name,
                            candidate.name,
                            candidate.weight,
                            candidate.attrs.get("qn").cloned().unwrap_or_default(),
                            candidate.width.unwrap_or(0),
                            candidate.height.unwrap_or(0),
                            candidate.bitrate_kbps.unwrap_or(0),
                            candidate.format.as_str()
                        );
                    }
                }
                assert!(!groups.is_empty());
            }
            Err(PlatformError::NotLive) => println!("房间未开播，跳过流候选断言"),
            Err(err) => panic!("取流失败: {err}"),
        }
    }
    #[test]
    fn room_started_at_marks_reliable_start_time_and_normalizes_units() {
        // start_time 优先且可作为同场依据；秒与毫秒统一到秒。
        assert_eq!(
            room_started_at(Some(1_700_000_000), Some(1_690_000_000)),
            (Some(1_700_000_000), Some(START_SOURCE_START))
        );
        assert_eq!(
            room_started_at(Some(1_700_000_000_000), None),
            (Some(1_700_000_000), Some(START_SOURCE_START))
        );
        // 只有 create_time 时界面仍展示，但来源标记为 create_time（同场判定按缺失处理）。
        assert_eq!(
            room_started_at(None, Some(1_690_000_000)),
            (Some(1_690_000_000), Some(START_SOURCE_CREATE))
        );
        assert_eq!(
            room_started_at(Some(0), Some(1_690_000_000_000)),
            (Some(1_690_000_000), Some(START_SOURCE_CREATE))
        );
        // 零/负时间不可用。
        assert_eq!(room_started_at(Some(-5), Some(-1)), (None, None));
        assert_eq!(room_started_at(Some(0), None), (None, None));

        let mut extra = with_start_source(json!({ "roomId": "1" }), Some(START_SOURCE_START));
        assert_eq!(start_source_of(&extra), Some(START_SOURCE_START));
        extra = with_start_source(json!({ "roomId": "1" }), Some(START_SOURCE_CREATE));
        assert_eq!(start_source_of(&extra), Some(START_SOURCE_CREATE));
        let extra = with_start_source(json!({ "roomId": "1" }), None);
        assert_eq!(start_source_of(&extra), None);
        assert!(extra.get(START_SOURCE_FIELD).is_none());
        assert_eq!(
            start_source_of(&json!({ START_SOURCE_FIELD: "history" })),
            None
        );
    }
}
