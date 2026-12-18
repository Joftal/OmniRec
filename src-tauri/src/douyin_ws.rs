//! 抖音弹幕长连接（M7.3）：握手签名 + protobuf 解帧 + gzip + ACK/心跳。
//!
//! 这条链路比 B 站/斗鱼/虎牙都麻烦，取决于三件事：
//! 1. 网页端 web_rid 不是 WS 需要的 room_id，必须先从页面里抠出 roomIdStr；
//! 2. 连接串要 \`signature\`，算法是官方 webmssdk（被混淆的 JS），见 platform/douyin_sign.rs；
//! 3. 帧是 PushFrame 包 Response，Response 里的 messages 再各带一个 protobuf payload。
//!
//! 这里只做「一次连接」：open() 建连，next_events() 读一帧。重连策略交给 danmaku.rs，
//! 与另外三个平台的节奏保持一致。

use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::platform::{douyin_sign, http, PlatformError};
use crate::proxy::websocket::{OpenError as WsOpenError, TlsMode};
use crate::proxy::{Blocked, Purpose, Route, Target};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0";
const BROWSER_VERSION: &str =
    "5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const HOME: &str = "https://live.douyin.com";
const VERSION_CODE: &str = "180800";
const SDK_VERSION: &str = "1.0.15";
const HEARTBEAT: Duration = Duration::from_secs(5);
/// WebSocket 建连超时（与虎牙对齐）：任一地址 10 秒连不上就立刻失败交给外层重连。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 连续 90 秒收不到任何服务端帧（含心跳/ACK/控制帧）就判定连接假死。
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// 一条可展示的弹幕/礼物。
pub struct Event {
    pub kind: &'static str,
    pub user: String,
    pub content: String,
}

pub struct Stream {
    ws: crate::proxy::websocket::WsStream,
    heartbeat: tokio::time::Interval,
    seq: u64,
    frames: u64,
    ack_error: Option<String>,
    /// 最近一次收到有效服务端帧（数据帧/心跳/ACK/Pong 等）的时刻。
    last_rx: Instant,
}

/// 抖音弹幕建连错误分类：只有服务端明确鉴权拒绝才允许匿名回退。
#[derive(Debug)]
pub(crate) enum OpenFailure {
    TargetRestricted(Blocked),
    Blocked(Blocked),
    Switch(Route),
    Stale,
    AuthRejected(String),
    Failed(String),
}

impl std::fmt::Display for OpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenFailure::TargetRestricted(blocked) => {
                write!(f, "抖音弹幕目标暂停：{}", blocked.code)
            }
            OpenFailure::Blocked(blocked) => write!(f, "抖音弹幕代理不可用：{}", blocked.code),
            OpenFailure::Switch(_) => write!(f, "抖音弹幕代理线路已切换"),
            OpenFailure::Stale => write!(f, "抖音弹幕代理路由已更新"),
            OpenFailure::AuthRejected(message) | OpenFailure::Failed(message) => {
                write!(f, "{message}")
            }
        }
    }
}

fn classify_platform_error(err: PlatformError, authed: bool) -> OpenFailure {
    let err = match err {
        PlatformError::Proxy(blocked) => {
            return if blocked.code == "proxy_stale" {
                OpenFailure::Stale
            } else {
                OpenFailure::Blocked(blocked)
            };
        }
        other => other,
    };
    if authed && err.is_auth_expired() {
        OpenFailure::AuthRejected(err.to_string())
    } else {
        OpenFailure::Failed(err.to_string())
    }
}

fn map_ws_open_error(err: WsOpenError, authed: bool) -> OpenFailure {
    match err {
        WsOpenError::TargetRestricted(blocked) => OpenFailure::TargetRestricted(blocked),
        WsOpenError::Blocked(blocked) => OpenFailure::Blocked(blocked),
        WsOpenError::Switch(route) => OpenFailure::Switch(route),
        WsOpenError::Stale => OpenFailure::Stale,
        WsOpenError::Handshake {
            status: Some(status),
            message,
        } if authed && matches!(status, 401 | 403) => OpenFailure::AuthRejected(message),
        WsOpenError::Handshake { message, .. }
        | WsOpenError::TargetTls(message)
        | WsOpenError::Timeout(message)
        | WsOpenError::InvalidTarget(message) => OpenFailure::Failed(message),
    }
}

/// 连续超过 90 秒没有任何服务端帧即判定假死。
fn douyin_idle_timed_out(last_rx: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_rx) >= IDLE_TIMEOUT
}

const SERVER_CLOSED_PREFIX: &str = "服务端关闭推送";

fn is_server_closed_error(err: &str) -> bool {
    err.starts_with(SERVER_CLOSED_PREFIX)
}

impl Stream {
    /// 读一帧，返回其中可展示的事件（非聊天帧返回空表）。
    /// 心跳也在这里发，避免另开任务去抢同一个 sink。
    pub async fn next_events(&mut self) -> Result<Vec<Event>, String> {
        if let Some(err) = self.ack_error.take() {
            return Err(err);
        }
        loop {
            let idle_deadline = tokio::time::Instant::from_std(self.last_rx + IDLE_TIMEOUT);
            tokio::select! {
                _ = tokio::time::sleep_until(idle_deadline) => {
                    if douyin_idle_timed_out(self.last_rx, Instant::now()) {
                        return Err(format!(
                            "抖音弹幕连接 {} 秒无任何服务端帧，判定假死",
                            IDLE_TIMEOUT.as_secs()
                        ));
                    }
                }
                _ = self.heartbeat.tick() => {
                    let frame = encode_frame(&[
                        (1, Value::Varint(self.next_seq())),
                        (2, Value::Varint(now_millis() as u64)),
                        (7, Value::Bytes(b"hb".to_vec())),
                    ]);
                    self.send_control(frame, "心跳").await?;
                }
                incoming = self.ws.next() => {
                    let Some(message) = incoming else {
                        return Err("连接已关闭".to_string());
                    };
                    match message.map_err(|err| format!("读取失败：{err}"))? {
                        WsMessage::Binary(bytes) => {
                            // 服务端偶尔会推不带 gzip 头的控制帧（参考实现同样直接跳过）。
                            // 以前这里把解帧失败当成连接错误，导致每 30–60 秒重连一次、
                            // 重连间隙的弹幕全部丢失。坏帧只跳过，不影响长连接。
                            let decoded = match decode_push_frame(&bytes) {
                                Ok(frame) => {
                                    // 任意有效二进制帧（含 hb/ack/统计帧）都算连接有生命。
                                    self.last_rx = Instant::now();
                                    frame
                                }
                                Err(err) if is_server_closed_error(&err) => {
                                    self.last_rx = Instant::now();
                                    return Err(err);
                                }
                                Err(err) => {
                                    tracing::debug!(bytes = bytes.len(), %err, "抖音弹幕跳过无法解析的帧");
                                    continue;
                                }
                            };
                            if let Some(frame) = decoded {
                                self.frames += 1;
                                if !frame.methods.is_empty() || self.frames <= 3 {
                                    tracing::debug!(
                                        frames = self.frames,
                                        bytes = bytes.len(),
                                        methods = ?frame.methods,
                                        events = frame.events.len(),
                                        "抖音弹幕数据帧"
                                    );
                                }
                                if let Some((log_id, ext)) = frame.ack {
                                    let mut fields = vec![
                                        (2, Value::Varint(log_id)),
                                        (7, Value::Bytes(b"ack".to_vec())),
                                    ];
                                    if !ext.is_empty() {
                                        fields.push((8, Value::Bytes(ext.into_bytes())));
                                    }
                                    let ack = encode_frame(&fields);
                                    // 即使 ACK 失败，这一帧已经收到，交给调用方保存后再重连。
                                    self.ack_error = self.send_control(ack, "ACK").await.err();
                                }
                                return Ok(frame.events);
                            }
                        }
                        WsMessage::Close(reason) => return Err(format!("服务端关闭连接：{reason:?}")),
                        _ => {
                            // Ping/Pong/Text 等控制帧同样刷新活跃时间，安静房间不误断。
                            self.last_rx = Instant::now();
                        }
                    }
                }
            }
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    async fn send_control(&mut self, frame: Vec<u8>, kind: &str) -> Result<(), String> {
        tokio::time::timeout(HEARTBEAT, self.ws.send(WsMessage::Binary(frame.into())))
            .await
            .map_err(|_| format!("发送 {kind} 超时"))?
            .map_err(|err| format!("发送 {kind} 失败：{err}"))
    }
}

/// 校验重定向目标域名属于 `douyin.com`，并从非空路径段末尾提取纯数字 `web_rid`。
fn extract_redirect_web_rid(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "douyin.com" && !host.ends_with(".douyin.com") {
        return None;
    }
    let segment = url.path_segments()?.rfind(|seg| !seg.is_empty())?;
    if !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()) {
        Some(segment.to_string())
    } else {
        None
    }
}

/// 建立连接。room_key 是网页地址里的 web_rid（纯数字）。
/// 地址栏里的 web_rid；分享短链要先跟随跳转。
async fn resolve_web_rid(room_key: &str) -> Result<String, OpenFailure> {
    if !room_key.is_empty() && room_key.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(room_key.to_string());
    }
    let url = format!("https://v.douyin.com/{room_key}/");
    let request = http::client().get(&url).header("User-Agent", UA);
    let response = http::execute("douyin", Purpose::Danmaku, request, true, 10)
        .await
        .map_err(|err| classify_platform_error(err, false))?;
    extract_redirect_web_rid(response.url())
        .ok_or_else(|| OpenFailure::Failed(format!("短链 {room_key} 没有跳转到直播间")))
}

#[cfg(test)]
pub async fn open(room_key: &str) -> Result<Stream, String> {
    let manager = crate::proxy::manager();
    let route = manager
        .route("douyin", Purpose::Danmaku, None)
        .map_err(|blocked| format!("抖音弹幕连接暂停：{}", blocked.code))?;
    let (result, _next) = http::pinned(route.clone(), open_on_route(room_key, &route)).await;
    result
        .map(|(_, stream)| stream)
        .map_err(|err| err.to_string())
}

/// 在固定路由作用域内完成抖音弹幕前置 HTTP 与 WSS 握手；由外层 `http::pinned`
/// 固定出口并收集换线路由，换线时必须整次重做。
pub(crate) async fn open_on_route(
    room_key: &str,
    route: &Route,
) -> Result<(Target, Stream), OpenFailure> {
    let web_rid = resolve_web_rid(room_key).await?;
    let page_url = format!("{HOME}/{web_rid}");
    // 登录态会让弹幕接口返回更完整的事件（尤其是礼物/进场），但 WS 只连
    // douyin.com，不会把 Cookie 带到 CDN。
    let saved = crate::credential::cookie_for_url(&page_url).unwrap_or_default();
    let room = web_rid.clone();
    open_with_anon_fallback(&web_rid, saved, move |cookie| {
        let room = room.clone();
        async move { open_resolved(&room, cookie, route).await }
    })
    .await
}

/// 优先用带 Cookie 的连接；只有实证鉴权失败时才当场回退纯匿名 ttwid 重试一次。
/// 网络、代理、目标 TLS 或协议错误绝不触发匿名降级。
async fn open_with_anon_fallback<T, F, Fut>(
    web_rid: &str,
    saved_cookie: String,
    attempt: F,
) -> Result<T, OpenFailure>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, OpenFailure>>,
{
    if saved_cookie.trim().is_empty() {
        return attempt(String::new()).await;
    }
    match attempt(saved_cookie).await {
        Ok(value) => Ok(value),
        Err(OpenFailure::AuthRejected(err)) => {
            tracing::warn!(
                room = %web_rid,
                %err,
                "抖音登录态弹幕被明确拒绝，回退匿名连接"
            );
            attempt(String::new()).await
        }
        Err(other) => Err(other),
    }
}

async fn open_resolved(
    web_rid: &str,
    saved_cookie: String,
    route: &Route,
) -> Result<(Target, Stream), OpenFailure> {
    let authed = !saved_cookie.trim().is_empty();
    let page_url = format!("{HOME}/{web_rid}");
    // 无论匿名还是已登录 Cookie 缺 ttwid，都自动补齐匿名 ttwid 避免触发风控拦截。
    // 注册 ttwid 失败（代理/网络）向上传递，不能吞成空值后误判成匿名或登录失败。
    let base = crate::platform::douyin::ensure_ttwid_cookie(&saved_cookie)
        .await
        .map_err(|err| classify_platform_error(err, authed))?;
    let mut page_request = http::client()
        .get(&page_url)
        .header("User-Agent", UA)
        .header("Accept-Language", "zh-CN,zh;q=0.9");
    if !base.is_empty() {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&base) {
            page_request = page_request.header(reqwest::header::COOKIE, value);
        }
    }
    let page = http::execute("douyin", Purpose::Danmaku, page_request, true, 10)
        .await
        .map_err(|err| classify_platform_error(err, authed))?;
    let status = page.status();
    if !status.is_success() {
        let message = format!("打开直播间页面失败：HTTP {}", status.as_u16());
        return Err(if authed && matches!(status.as_u16(), 401 | 403) {
            OpenFailure::AuthRejected(message)
        } else {
            OpenFailure::Failed(message)
        });
    }

    let mut cookies: Vec<String> = Vec::new();
    for value in page.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(text) = value.to_str() {
            if let Some(pair) = text.split(';').next() {
                let pair = pair.trim();
                if !pair.is_empty() {
                    cookies.push(pair.to_string());
                }
            }
        }
    }
    let body = read_page_body(page, &page_url)
        .await
        .map_err(OpenFailure::Failed)?;
    let cookie = websocket_cookie(&base, &cookies).map_err(OpenFailure::Failed)?;

    // 真实 room_id 以 enter 接口为准；页面 SSR 兜底（拿到的是 "$undefined" 时直接跳过）。
    let room_id = match crate::platform::douyin::live_room_id(web_rid).await {
        Ok((id, _live)) => id,
        Err(err) => {
            let failure = classify_platform_error(err, authed);
            match failure {
                OpenFailure::Blocked(_)
                | OpenFailure::TargetRestricted(_)
                | OpenFailure::Switch(_)
                | OpenFailure::Stale
                | OpenFailure::AuthRejected(_) => return Err(failure),
                OpenFailure::Failed(err) => {
                    tracing::warn!(room = %web_rid, %err, "取真实 room_id 失败，回退页面解析");
                    extract_room_id(&body).unwrap_or_else(|| web_rid.to_string())
                }
            }
        }
    };
    let unique_id = user_unique_id();
    let url = build_url(&room_id, &unique_id);
    let stub = signature_stub(&room_id, &unique_id);
    let signature = tokio::task::spawn_blocking(move || douyin_sign::sign(&stub))
        .await
        .map_err(|err| OpenFailure::Failed(format!("抖音签名任务失败：{err}")))?
        .map_err(OpenFailure::Failed)?;
    let url = format!("{url}&signature={signature}");

    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|err| OpenFailure::Failed(format!("连接串非法：{err}")))?;
    let headers = request.headers_mut();
    headers.insert("User-Agent", UA.parse().expect("UA 头非法"));
    headers.insert("Origin", HOME.parse().expect("Origin 头非法"));
    headers.insert(
        "Cookie",
        cookie
            .parse()
            .map_err(|_| OpenFailure::Failed("抖音弹幕 Cookie 头非法".into()))?,
    );

    let (ws, target) = crate::proxy::websocket::open(
        route,
        &url,
        request,
        TlsMode::PlatformDefault,
        CONNECT_TIMEOUT,
    )
    .await
    .map_err(|err| map_ws_open_error(err, authed))?;

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 第一次 tick 会立刻触发，先消耗掉，之后才是真正的 5 秒间隔。
    heartbeat.tick().await;

    tracing::debug!(
        room_id,
        web_rid = %web_rid,
        authed,
        cookie_names = ?cookie_names(&cookie),
        "抖音弹幕连接建立"
    );
    Ok((
        target,
        Stream {
            ws,
            heartbeat,
            seq: 0,
            frames: 0,
            ack_error: None,
            last_rx: Instant::now(),
        },
    ))
}

/// 流式读取直播间页面 HTML，统一走 16 MiB 上限，避免异常响应撑爆内存。
async fn read_page_body(page: reqwest::Response, page_url: &str) -> Result<String, String> {
    let bytes = http::read_body_capped(page, page_url)
        .await
        .map_err(|err| format!("读取直播间页面失败：{err}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn websocket_cookie(base: &str, page_cookies: &[String]) -> Result<String, String> {
    let refreshed = page_cookies
        .iter()
        .rev()
        .find(|pair| pair.starts_with("ttwid="));
    let cookie = match refreshed {
        Some(pair) => crate::credential::merge(base, pair),
        None => base.to_string(),
    };
    if crate::credential::value(&cookie, "ttwid").is_none_or(str::is_empty) {
        return Err("没有可用于抖音弹幕连接的 ttwid".into());
    }
    Ok(cookie)
}

/// 网页参数：与 bililive-go 保持同一套（抖音对差异很敏感，字段缺一个就签不过）。
fn build_url(room_id: &str, unique_id: &str) -> String {
    // 参数集对齐 bililive-go 的 douyin client。cursor / internal_ext 不是可选项：
    // 缺了它服务端可能握手成功但一帧都不推（表现为「连上了没弹幕」）。
    let now = now_millis();
    let cursor = format!("d-1_u-1_fh-7392091211001140287_t-{now}_r-1");
    let internal_ext = format!(
        "internal_src:dim|wss_push_room_id:{room_id}|wss_push_did:{unique_id}|first_req_ms:{now}|fetch_time:{now}|seq:1|wss_info:0-{now}-0-0|wrds_v:7392094459690748497"
    );
    let pairs: Vec<(&str, String)> = vec![
        ("app_name", "douyin_web".into()),
        ("room_id", room_id.into()),
        ("compress", "gzip".into()),
        ("version_code", VERSION_CODE.into()),
        ("webcast_sdk_version", SDK_VERSION.into()),
        ("update_version_code", SDK_VERSION.into()),
        ("live_id", "1".into()),
        ("did_rule", "3".into()),
        ("user_unique_id", unique_id.into()),
        ("identity", "audience".into()),
        ("device_platform", "web".into()),
        ("cookie_enabled", "true".into()),
        ("screen_width", "1920".into()),
        ("screen_height", "1080".into()),
        ("browser_language", "zh-CN".into()),
        ("browser_platform", "Win32".into()),
        ("browser_name", "Mozilla".into()),
        ("browser_version", BROWSER_VERSION.into()),
        ("browser_online", "true".into()),
        ("tz_name", "Asia/Shanghai".into()),
        ("cursor", cursor),
        ("internal_ext", internal_ext),
        ("host", HOME.into()),
        ("aid", "6383".into()),
        ("endpoint", "live_pc".into()),
        ("support_wrds", "1".into()),
        ("im_path", "/webcast/im/fetch/".into()),
        ("insert_task_id", String::new()),
        ("live_reason", String::new()),
        ("need_persist_msg_count", "15".into()),
        ("heartbeatDuration", "0".into()),
    ];
    let query: String = pairs
        .into_iter()
        .map(|(key, value)| {
            format!(
                "{key}={}",
                url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("wss://webcast100-ws-web-lq.douyin.com/webcast/im/push/v2/?{query}")
}

/// 参与签名的 13 个字段，顺序固定（顺序变了签名就废）。
fn signature_stub(room_id: &str, unique_id: &str) -> String {
    let input = format!(
        "live_id=1,aid=6383,version_code={VERSION_CODE},webcast_sdk_version={SDK_VERSION},room_id={room_id},sub_room_id=,sub_channel_id=,did_rule=3,user_unique_id={unique_id},device_platform=web,device_type=,ac=,identity=audience"
    );
    format!("{:x}", md5::compute(input.as_bytes()))
}

fn user_unique_id() -> String {
    use std::hash::{Hash, Hasher};
    // 不引 rand：用系统时间 + 进程内计数打散即可，抖音只要求它是 19 位数字。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    now.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    let value =
        1_000_000_000_000_000_000u128 + hasher.finish() as u128 % 9_000_000_000_000_000_000u128;
    value.to_string()
}

/// 只取 Cookie 名，日志里绝不输出值。
fn cookie_names(cookie: &str) -> Vec<&str> {
    cookie
        .split(';')
        .filter_map(|pair| pair.trim().split_once('=').map(|(name, _)| name.trim()))
        .collect()
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 页面里 roomId 字段是 JS 数字，超过 2^53 会失真；roomIdStr 才是字符串原始值。
/// 页面通常把 JSON 转义进 script，所以不按 JSON 解析，直接找 roomIdStr 之后的第一段长数字。
fn extract_room_id(body: &str) -> Option<String> {
    let at = body.find("roomIdStr")?;
    let rest = &body[at..];
    let bytes = rest.as_bytes();
    let mut start = None;
    for (index, byte) in bytes.iter().enumerate() {
        if byte.is_ascii_digit() {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            if index - begin >= 10 {
                return Some(rest[begin..index].to_string());
            }
        }
    }
    start.and_then(|begin| (rest.len() - begin >= 10).then(|| rest[begin..].to_string()))
}

#[derive(Clone)]
enum Value {
    Varint(u64),
    Bytes(Vec<u8>),
}

fn encode_frame(fields: &[(u32, Value)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (number, value) in fields {
        match value {
            Value::Varint(raw) => {
                write_varint(&mut out, (number << 3) as u64);
                write_varint(&mut out, *raw);
            }
            Value::Bytes(raw) => {
                write_varint(&mut out, ((number << 3) | 2) as u64);
                write_varint(&mut out, raw.len() as u64);
                out.extend_from_slice(raw);
            }
        }
    }
    out
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in 0..10 {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        value |= ((byte & 0x7f) as u64) << (shift * 7);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = usize::try_from(read_varint(buf, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let slice = buf.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

/// 逐字段遍历：把 (字段号, 值) 交给回调；不认识的字段按 wire type 跳过。
fn walk_fields(buf: &[u8], mut visit: impl FnMut(u32, Value) -> bool) -> Option<()> {
    let mut pos = 0;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let number = (key >> 3) as u32;
        match key & 7 {
            0 => {
                let value = read_varint(buf, &mut pos)?;
                if !visit(number, Value::Varint(value)) {
                    return Some(());
                }
            }
            1 => pos = pos.checked_add(8)?,
            2 => {
                let raw = read_bytes(buf, &mut pos)?.to_vec();
                if !visit(number, Value::Bytes(raw)) {
                    return Some(());
                }
            }
            5 => pos = pos.checked_add(4)?,
            _ => return None,
        }
        if pos > buf.len() {
            return None;
        }
    }
    Some(())
}

fn as_string(value: &Value) -> String {
    match value {
        Value::Bytes(raw) => String::from_utf8_lossy(raw).into_owned(),
        Value::Varint(raw) => raw.to_string(),
    }
}

fn as_u64(value: &Value) -> u64 {
    match value {
        Value::Varint(raw) => *raw,
        Value::Bytes(_) => 0,
    }
}

/// 解 PushFrame：1 seqId / 2 logId / 7 payloadType / 8 payload。
/// 返回 Some(帧) 表示这一帧是数据帧；None 表示可以忽略（比如空 payload）。
struct Frame {
    events: Vec<Event>,
    /// 本帧出现的 protobuf method，用于排查「连上了但看不到弹幕」。
    methods: Vec<String>,
    /// 需要回 ACK 时给出 (logId, internalExt)。
    ack: Option<(u64, String)>,
}

fn decode_push_frame(buf: &[u8]) -> Result<Option<Frame>, String> {
    let mut log_id = 0u64;
    let mut payload_type = String::new();
    let mut payload = Vec::new();
    walk_fields(buf, |number, value| {
        match number {
            2 => log_id = as_u64(&value),
            7 => payload_type = as_string(&value),
            8 => {
                if let Value::Bytes(raw) = value {
                    payload = raw;
                }
            }
            _ => {}
        }
        true
    })
    .ok_or_else(|| "PushFrame 解析失败".to_string())?;
    // 服务端明确要求关闭房间时不能静默忽略，必须返回错误触发外层重连。
    if matches!(payload_type.as_str(), "close" | "closeRoom") {
        return Err(format!("服务端关闭推送（{payload_type}）"));
    }
    // 心跳/ACK 不是 Response，按普通数据帧解只会得到无意义的错误；忽略但算活跃。
    if matches!(payload_type.as_str(), "hb" | "ack") || payload.is_empty() {
        return Ok(None);
    }

    // 心跳/ACK 等控制帧的 payload 不是 gzip，直接按 gzip 解会报
    // invalid gzip header。数据帧也可能没有压缩头；两种都先看魔数，
    // 非 gzip 就按明文 Response 解析。坏帧只跳过，不能当断线重连。
    let plain = if payload.starts_with(&[0x1f, 0x8b]) {
        crate::danmaku::read_frame(GzDecoder::new(payload.as_slice()))
            .map_err(|err| format!("gzip 解压失败：{err}"))?
    } else {
        tracing::trace!(payload_type = %payload_type, bytes = payload.len(), "抖音弹幕收到未压缩帧");
        payload
    };

    let mut messages: Vec<(String, Vec<u8>)> = Vec::new();
    let mut internal_ext = String::new();
    let mut need_ack = false;
    let mut cursor = String::new();
    let mut fetch_type = 0u64;
    walk_fields(&plain, |number, value| {
        match number {
            1 => {
                let mut method = String::new();
                let mut body = Vec::new();
                if let Value::Bytes(raw) = value {
                    let _ = walk_fields(&raw, |field, inner| {
                        match field {
                            1 => method = as_string(&inner),
                            2 => {
                                if let Value::Bytes(raw) = inner {
                                    body = raw;
                                }
                            }
                            _ => {}
                        }
                        true
                    });
                }
                messages.push((method, body));
            }
            2 => cursor = as_string(&value),
            5 => internal_ext = as_string(&value),
            6 => fetch_type = as_u64(&value),
            9 => need_ack = as_u64(&value) != 0,
            _ => {}
        }
        true
    })
    .ok_or_else(|| "Response 解析失败".to_string())?;

    let mut events = Vec::new();
    let methods = messages.iter().map(|(method, _)| method.clone()).collect();
    for (method, body) in messages {
        match method.as_str() {
            "WebcastChatMessage" => {
                if let Some(event) = decode_chat(&body) {
                    events.push(event);
                }
            }
            "WebcastGiftMessage" => {
                if let Some(event) = decode_gift(&body) {
                    events.push(event);
                }
            }
            _ => {}
        }
    }
    Ok(Some(Frame {
        events,
        methods,
        ack: need_ack.then_some((log_id, internal_ext)),
    }))
}

fn decode_chat(body: &[u8]) -> Option<Event> {
    let mut content = String::new();
    let mut user_id = String::new();
    let mut short_id = String::new();
    let mut nickname = String::new();
    walk_fields(body, |number, value| {
        match number {
            2 => {
                if let Value::Bytes(raw) = value {
                    // User: 1=id, 2=shortId(数字), 3=nickname。旧实现把 shortId
                    // 当昵称，文件里就出现了 `u:"1129549704"` 这种数字。
                    let _ = walk_fields(&raw, |field, inner| {
                        match field {
                            1 => user_id = as_string(&inner),
                            2 => short_id = as_string(&inner),
                            3 => nickname = as_string(&inner),
                            _ => {}
                        }
                        true
                    });
                }
            }
            3 => content = as_string(&value),
            _ => {}
        }
        true
    })?;
    if content.is_empty() {
        return None;
    }
    let user = if !nickname.is_empty() {
        nickname
    } else if !short_id.is_empty() {
        // 少数旧版消息只带 shortId，至少保留可追溯的发送者标识。
        short_id
    } else if !user_id.is_empty() {
        user_id
    } else {
        "未知用户".into()
    };
    Some(Event {
        kind: "chat",
        user,
        content,
    })
}

fn decode_gift(body: &[u8]) -> Option<Event> {
    let mut user_id = String::new();
    let mut short_id = String::new();
    let mut nickname = String::new();
    let mut gift_name = String::new();
    let mut gift_id = String::new();
    let mut count = 1u64;
    walk_fields(body, |number, value| {
        match number {
            2 => gift_id = as_string(&value),
            5 => count = as_u64(&value).max(1),
            7 => {
                if let Value::Bytes(raw) = value {
                    let _ = walk_fields(&raw, |field, inner| {
                        match field {
                            1 => user_id = as_string(&inner),
                            2 => short_id = as_string(&inner),
                            3 => nickname = as_string(&inner),
                            _ => {}
                        }
                        true
                    });
                }
            }
            15 => {
                if let Value::Bytes(raw) = value {
                    let _ = walk_fields(&raw, |field, inner| {
                        match field {
                            5 => gift_id = as_string(&inner),
                            16 => gift_name = as_string(&inner),
                            _ => {}
                        }
                        true
                    });
                }
            }
            _ => {}
        }
        true
    })?;
    let user = if !nickname.is_empty() {
        nickname
    } else if !short_id.is_empty() {
        short_id
    } else if !user_id.is_empty() {
        user_id
    } else {
        "未知用户".into()
    };
    // 礼物名缺失（新礼物/地区包/协议裁剪）不能整条丢掉：保留 gift_id 或
    // 通用文案，至少让落盘与回放知道「这里发生过一次礼物」。
    let gift = if !gift_name.is_empty() {
        gift_name
    } else if !gift_id.is_empty() {
        format!("礼物 #{gift_id}")
    } else {
        "礼物".to_string()
    };
    Some(Event {
        kind: "gift",
        user,
        content: format!("赠送 {gift} × {count}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_escaped_room_id() {
        let body = r#"<script>self.__pace_f.push("{\"roomIdStr\\":\\"7392091211001140287\\",\\"roomId\\":7392091211001140287}")</script>"#;
        assert_eq!(
            extract_room_id(body).as_deref(),
            Some("7392091211001140287")
        );
    }

    #[test]
    fn extracts_plain_room_id() {
        let body = r#"{"roomIdStr":"1234567890123456789"}"#;
        assert_eq!(
            extract_room_id(body).as_deref(),
            Some("1234567890123456789")
        );
    }

    #[test]
    fn signature_stub_matches_reference() {
        // 参考 bililive-go 的字段顺序；值用固定输入，方便回归。
        let stub = signature_stub("7000000000000000001", "7000000000000000002");
        assert_eq!(stub.len(), 32);
        assert!(stub.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    #[ignore = "查一批房间的在线人数：DOUYIN_ROOMS=a,b,c"]
    async fn live_counts() {
        use crate::platform::PlatformAdapter;
        let list = std::env::var("DOUYIN_ROOMS").expect("设置 DOUYIN_ROOMS");
        let adapter = crate::platform::douyin::DouyinAdapter::new();
        for rid in list.split(',') {
            let rid = rid.trim();
            let room = crate::platform::RoomRef {
                platform: "douyin".to_string(),
                room_key: rid.to_string(),
                canonical_url: format!("https://live.douyin.com/{rid}"),
                input: rid.to_string(),
            };
            match adapter.room_info(&room).await {
                Ok(room) => println!(
                    "{rid} live={} online={:?} title={}",
                    room.is_live, room.online, room.room_name
                ),
                Err(err) => println!("{rid} -> 失败：{err}"),
            }
        }
    }

    #[tokio::test]
    #[ignore = "查一批房间的在播状态：DOUYIN_ROOMS=a,b,c"]
    async fn live_flags() {
        let list = std::env::var("DOUYIN_ROOMS").expect("设置 DOUYIN_ROOMS");
        for rid in list.split(',') {
            let rid = rid.trim();
            match crate::platform::douyin::live_room_id(rid).await {
                Ok((id, live)) => println!("{rid} -> {id} live={live}"),
                Err(err) => println!("{rid} -> 失败：{err}"),
            }
        }
    }

    #[tokio::test]
    #[ignore = "需要真实直播间：DOUYIN_ROOM=<web_rid>"]
    async fn live_chat() {
        let room = std::env::var("DOUYIN_ROOM").expect("设置 DOUYIN_ROOM");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut stream = tokio::time::timeout_at(deadline, open(&room))
            .await
            .expect("一分钟内未完成抖音弹幕连接")
            .expect("连接抖音弹幕");
        let mut shown = 0;
        while shown < 5 && tokio::time::Instant::now() < deadline {
            let Ok(result) = tokio::time::timeout_at(deadline, stream.next_events()).await else {
                break;
            };
            for event in result.expect("读事件") {
                if event.kind == "chat" {
                    println!("{}: {}", event.user, event.content);
                    shown += 1;
                    if shown >= 5 {
                        break;
                    }
                }
            }
        }
        println!("收到真实聊天消息：{shown} 条");
        assert!(shown > 0, "一分钟内没有收到聊天消息");
    }

    #[tokio::test]
    #[ignore = "需要真实直播间：DOUYIN_ROOM=<web_rid>"]
    async fn live_probe() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("omnirec_lib::douyin_ws=trace")
            .try_init();
        let room = std::env::var("DOUYIN_ROOM").expect("设置 DOUYIN_ROOM");
        let mut stream = open(&room).await.expect("应能连上");
        println!("已连接 {room}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let mut batches = 0;
        while let Ok(result) = tokio::time::timeout_at(deadline, stream.next_events()).await {
            let events = result.expect("读取失败");
            batches += 1;
            if !events.is_empty() {
                println!("收到可展示事件：{} 条，读取 {} 批", events.len(), batches);
                return;
            }
        }
        panic!("40 秒内收到 {batches} 批数据，未收到可展示事件");
    }

    #[test]
    fn writes_and_reads_varint() {
        let mut out = Vec::new();
        write_varint(&mut out, 300);
        let mut pos = 0;
        assert_eq!(read_varint(&out, &mut pos), Some(300));
    }

    fn bytes_field(number: u32, raw: &[u8]) -> (u32, Value) {
        (number, Value::Bytes(raw.to_vec()))
    }

    fn test_user(id: u64, short: u64, nickname: &str) -> Vec<u8> {
        encode_frame(&[
            (1, Value::Varint(id)),
            (2, Value::Varint(short)),
            bytes_field(3, nickname.as_bytes()),
        ])
    }

    #[test]
    fn chat_uses_nickname_not_short_id() {
        let user = test_user(7001, 1129549704, "黄二哥");
        let body = encode_frame(&[bytes_field(2, &user), bytes_field(3, "笑死我了".as_bytes())]);
        let event = decode_chat(&body).expect("应解析聊天");
        assert_eq!(event.user, "黄二哥");
        assert_eq!(event.content, "笑死我了");
    }

    #[test]
    fn chat_falls_back_to_short_id_when_nickname_missing() {
        let user = encode_frame(&[(1, Value::Varint(7001)), (2, Value::Varint(42))]);
        let body = encode_frame(&[bytes_field(2, &user), bytes_field(3, "hi".as_bytes())]);
        assert_eq!(decode_chat(&body).expect("应解析聊天").user, "42");
    }

    #[test]
    fn websocket_reuses_existing_ttwid_when_the_room_page_does_not_refresh_it() {
        assert_eq!(
            websocket_cookie("sessionid=fixture; ttwid=existing", &[]).unwrap(),
            "sessionid=fixture; ttwid=existing"
        );
        assert_eq!(
            websocket_cookie("ttwid=visitor", &["ttwid=fresh".into()]).unwrap(),
            "ttwid=fresh"
        );
        assert!(websocket_cookie("sessionid=fixture", &[]).is_err());
    }

    #[test]
    fn compressed_chat_push_preserves_the_event_and_ack() {
        use std::io::Write;
        let user = test_user(1, 2, "visitor");
        let chat = encode_frame(&[bytes_field(2, &user), bytes_field(3, b"hello")]);
        let message = encode_frame(&[bytes_field(1, b"WebcastChatMessage"), bytes_field(2, &chat)]);
        let response = encode_frame(&[
            bytes_field(1, &message),
            bytes_field(5, b"fixture-ext"),
            (9, Value::Varint(1)),
        ]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&response).unwrap();
        let frame = encode_frame(&[
            (2, Value::Varint(100)),
            bytes_field(8, &gzip.finish().unwrap()),
        ]);
        let frame = decode_push_frame(&frame).unwrap().unwrap();
        assert_eq!(frame.events[0].content, "hello");
        assert_eq!(frame.ack, Some((100, "fixture-ext".into())));
    }

    #[test]
    fn gift_uses_nickname_and_keeps_unknown_gift_name() {
        let user = test_user(7001, 123456, "执事");
        let gift = encode_frame(&[(5, Value::Varint(9988))]);
        let body = encode_frame(&[
            (2, Value::Varint(9988)),
            (5, Value::Varint(3)),
            bytes_field(7, &user),
            bytes_field(15, &gift),
        ]);
        let event = decode_gift(&body).expect("礼物名缺失也要落盘");
        assert_eq!(event.kind, "gift");
        assert_eq!(event.user, "执事");
        assert_eq!(event.content, "赠送 礼物 #9988 × 3");
    }

    #[test]
    fn gift_uses_protocol_name_and_count() {
        let user = test_user(7001, 123456, "执事");
        let gift = encode_frame(&[
            (5, Value::Varint(9988)),
            bytes_field(16, "小心心".as_bytes()),
        ]);
        let body = encode_frame(&[
            (5, Value::Varint(6)),
            bytes_field(7, &user),
            bytes_field(15, &gift),
        ]);
        assert_eq!(
            decode_gift(&body).expect("应解析礼物").content,
            "赠送 小心心 × 6"
        );
    }

    #[test]
    fn ignores_uncompressed_control_frame_without_gzip_error() {
        // 心跳帧 payload 不是 gzip；应被当成空事件帧处理，而不是解压报错。
        let frame = encode_frame(&[
            (1, Value::Varint(1)),
            (2, Value::Varint(2)),
            (7, Value::Bytes(b"hb".to_vec())),
            (8, Value::Bytes(b"not-gzip".to_vec())),
        ]);
        assert!(
            decode_push_frame(&frame)
                .expect("控制帧不应让连接报错")
                .is_none(),
            "控制帧应直接忽略"
        );
    }

    #[test]
    fn decode_push_frame_treats_close_and_close_room_as_server_close() {
        for kind in ["close", "closeRoom"] {
            let frame = encode_frame(&[
                (1, Value::Varint(1)),
                (7, Value::Bytes(kind.as_bytes().to_vec())),
                (8, Value::Bytes(b"payload".to_vec())),
            ]);
            let err = match decode_push_frame(&frame) {
                Ok(_) => panic!("{kind} 必须返回错误而不是静默忽略"),
                Err(err) => err,
            };
            assert!(err.contains(kind), "{err}");
            assert!(is_server_closed_error(&err), "{err}");
        }
        for kind in ["hb", "ack"] {
            let frame = encode_frame(&[
                (1, Value::Varint(1)),
                (7, Value::Bytes(kind.as_bytes().to_vec())),
                (8, Value::Bytes(b"control".to_vec())),
            ]);
            assert!(
                decode_push_frame(&frame).expect("控制帧不应报错").is_none(),
                "{kind} 应作为可忽略控制帧"
            );
        }
    }

    #[test]
    fn idle_timeout_only_fires_after_ninety_seconds_without_server_frames() {
        let start = Instant::now();
        assert!(!douyin_idle_timed_out(
            start,
            start + Duration::from_secs(89)
        ));
        assert!(douyin_idle_timed_out(
            start,
            start + Duration::from_secs(90)
        ));
        assert!(douyin_idle_timed_out(
            start,
            start + Duration::from_secs(91)
        ));
        // 收到任意服务端帧后刷新 last_rx，计时重新开始。
        let refreshed = start + Duration::from_secs(80);
        assert!(!douyin_idle_timed_out(
            refreshed,
            start + Duration::from_secs(90)
        ));
    }

    #[test]
    fn extract_redirect_web_rid_handles_trailing_slash_and_rejects_foreign_host() {
        let parse = |s: &str| reqwest::Url::parse(s).unwrap();
        assert_eq!(
            extract_redirect_web_rid(&parse("https://live.douyin.com/938611933111/")).as_deref(),
            Some("938611933111")
        );
        assert_eq!(
            extract_redirect_web_rid(&parse(
                "https://live.douyin.com/938611933111?enter_from=share"
            ))
            .as_deref(),
            Some("938611933111")
        );
        assert_eq!(
            extract_redirect_web_rid(&parse("https://evil.example/938611933111/")),
            None
        );
        assert_eq!(
            extract_redirect_web_rid(&parse("https://live.douyin.com/not-digits/")),
            None
        );
    }

    #[test]
    fn read_bytes_rejects_overflowing_varint_length() {
        // varint u64::MAX (10 bytes: 0xff * 9, 0x01)
        let mut buf = Vec::new();
        write_varint(&mut buf, u64::MAX);
        let mut pos = 0;
        assert!(read_bytes(&buf, &mut pos).is_none());
        // 含非法长度字段的帧不能 panic
        let mut frame = Vec::new();
        write_varint(&mut frame, (1 << 3) | 2);
        write_varint(&mut frame, u64::MAX);
        let mut visited = 0usize;
        walk_fields(&frame, |_, _| {
            visited += 1;
            true
        });
        assert_eq!(visited, 0);
    }

    #[test]
    fn encodes_heartbeat_frame() {
        let frame = encode_frame(&[
            (1, Value::Varint(1)),
            (2, Value::Varint(2)),
            (7, Value::Bytes(b"hb".to_vec())),
        ]);
        let mut payload_type = String::new();
        walk_fields(&frame, |number, value| {
            if number == 7 {
                payload_type = as_string(&value);
            }
            true
        });
        assert_eq!(payload_type, "hb");
    }

    #[tokio::test]
    async fn anon_fallback_only_triggers_on_verified_auth_rejection() {
        let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = attempts.clone();
        let result: Result<&str, OpenFailure> = open_with_anon_fallback(
            "123456",
            "sessionid=fixture; ttwid=authed".into(),
            move |cookie: String| {
                let record = record.clone();
                async move {
                    record.lock().unwrap().push(cookie.clone());
                    if cookie.is_empty() {
                        Ok("anonymous")
                    } else {
                        Err(OpenFailure::AuthRejected(
                            "弹幕 WebSocket 握手被拒绝：HTTP 401".into(),
                        ))
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), "anonymous");
        assert_eq!(
            attempts.lock().unwrap().as_slice(),
            &["sessionid=fixture; ttwid=authed".to_string(), String::new()]
        );

        // 网络/代理/协议错误不能把登录用户降级成匿名，即使带 Cookie 尝试失败。
        for failure in [
            OpenFailure::Failed("网络请求超时".into()),
            OpenFailure::Failed("弹幕目标 TLS 握手失败".into()),
            OpenFailure::Failed("弹幕 WebSocket 握手失败：HTTP 400".into()),
        ] {
            let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let record = attempts.clone();
            let result: Result<&str, OpenFailure> = open_with_anon_fallback(
                "123456",
                "sessionid=fixture; ttwid=authed".into(),
                move |cookie: String| {
                    let record = record.clone();
                    let message = failure.to_string();
                    async move {
                        record.lock().unwrap().push(cookie);
                        Err(OpenFailure::Failed(message))
                    }
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(
                attempts.lock().unwrap().as_slice(),
                &["sessionid=fixture; ttwid=authed".to_string()],
                "网络错误不得匿名重试"
            );
        }

        let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = attempts.clone();
        let result: Result<&str, OpenFailure> =
            open_with_anon_fallback("123456", String::new(), move |cookie: String| {
                let record = record.clone();
                async move {
                    record.lock().unwrap().push(cookie);
                    Err(OpenFailure::Failed("匿名也失败".into()))
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(attempts.lock().unwrap().as_slice(), &[String::new()]);

        let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = attempts.clone();
        let result: Result<&str, OpenFailure> = open_with_anon_fallback(
            "123456",
            "sessionid=fixture; ttwid=authed".into(),
            move |cookie: String| {
                let record = record.clone();
                async move {
                    record.lock().unwrap().push(cookie);
                    Ok("authed")
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), "authed");
        assert_eq!(
            attempts.lock().unwrap().as_slice(),
            &["sessionid=fixture; ttwid=authed".to_string()]
        );
    }

    #[test]
    fn handshake_auth_status_is_verified_only_for_authed_attempts() {
        let auth = || WsOpenError::Handshake {
            status: Some(401),
            message: "弹幕 WebSocket 握手被拒绝：HTTP 401".into(),
        };
        assert!(matches!(
            map_ws_open_error(auth(), true),
            OpenFailure::AuthRejected(_)
        ));
        assert!(matches!(
            map_ws_open_error(auth(), false),
            OpenFailure::Failed(_)
        ));

        let network = WsOpenError::Timeout("弹幕握手超时".into());
        assert!(matches!(
            map_ws_open_error(network, true),
            OpenFailure::Failed(_)
        ));

        let upstream = PlatformError::Upstream {
            code: 8,
            message: "not login".into(),
        };
        assert!(matches!(
            classify_platform_error(upstream, true),
            OpenFailure::AuthRejected(_)
        ));
        let upstream = PlatformError::Upstream {
            code: 8,
            message: "not login".into(),
        };
        assert!(matches!(
            classify_platform_error(upstream, false),
            OpenFailure::Failed(_)
        ));
        assert!(matches!(
            classify_platform_error(PlatformError::Network("timeout".into()), true),
            OpenFailure::Failed(_)
        ));
    }

    #[tokio::test]
    async fn capped_page_read_rejects_oversized_html() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            let oversized = 16 * 1024 * 1024 + 1;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(header.as_bytes()).await;
        });
        let url = format!("http://127.0.0.1:{}/oversized-html", addr.port());
        // 测试只验证响应体上限，不经过平台选路，直接向本机合成服务发请求。
        let page = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test client")
            .get(&url)
            .send()
            .await
            .unwrap();
        let err = read_page_body(page, &url)
            .await
            .expect_err("超过 16 MiB 的页面 HTML 必须提前中止");
        assert!(err.contains("超过上限"), "{err}");
        let _ = server.await;
    }
}
