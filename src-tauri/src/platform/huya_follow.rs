//! 虎牙关注列表：WUP/JCE 二进制协议。
//!
//! 虎牙没有给关注列表提供普通 JSON 接口，页面走的是 TAF/WUP（servant
//! huyauserui、func getUserSubscribeToInfoList）。这里直接拼 JCE 请求、
//! POST 到 cdnws.api.huya.com，再解出 GetUserSubscribeToInfoListRsp。
//!
//! 关注列表一行同时带主播、房间号、昵称、头像、分区、开播状态、人气和开播时间，
//! 因此它既能给导入弹窗供数据，也能给监控做批量状态检查；取流、画质探测、
//! 线路选择、弹幕 token 仍然必须逐房独立请求。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use omnirec_ipc::{HuyaFollowingPage, LiveStatus};
use std::time::Instant;

use crate::proxy::Purpose;

use super::{http, PlatformError, RoomInfo, RoomRef};

const WUP_HOST: &str = "https://cdnws.api.huya.com";
const REFERER: &str = "https://www.huya.com/myFollow";
const SERVANT: &str = "huyauserui";
const FUNC: &str = "getUserSubscribeToInfoList";
/// 服务端固定返回 120 条/页，请求结构里没有 pageSize 字段。
const PAGE_SIZE: u32 = 120;
/// 关注很多时最多翻 50 页（6000 位）；再多说明账号异常或服务端分页失控。
const MAX_PAGES: u32 = 50;

const T_INT8: u8 = 0;
const T_INT16: u8 = 1;
const T_INT32: u8 = 2;
const T_INT64: u8 = 3;
const T_FLOAT: u8 = 4;
const T_DOUBLE: u8 = 5;
const T_STRING1: u8 = 6;
const T_STRING4: u8 = 7;
const T_MAP: u8 = 8;
const T_LIST: u8 = 9;
const T_STRUCT_BEGIN: u8 = 10;
const T_STRUCT_END: u8 = 11;
const T_ZERO: u8 = 12;
const T_SIMPLE_LIST: u8 = 13;

/// 拉取一页关注。
///
/// page 从 1 开始（协议里 iPageIndex 从 0 开始，这里在内部减一）。
/// 弹窗翻页不再逐房复核在播项，避免打开导入时卡住；勾选导入后在
/// `commands::rooms_import` 里只对真正要导入的在播项调用 `confirm_live` 排重播。
pub async fn fetch_follow_page(page: u32) -> Result<HuyaFollowingPage, PlatformError> {
    fetch_follow_page_raw(page).await
}

async fn fetch_follow_page_raw(page: u32) -> Result<HuyaFollowingPage, PlatformError> {
    let page = page.max(1);
    let cookie = crate::credential::cookie_for_url("https://www.huya.com").ok_or_else(|| {
        PlatformError::Upstream {
            code: -1,
            message: "虎牙关注列表需要登录".to_string(),
        }
    })?;
    let uid = cookie_value(&cookie, "udb_uid")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| PlatformError::Upstream {
            code: -1,
            message: "虎牙登录态缺少 udb_uid，请重新扫码登录".to_string(),
        })?;
    let guid = cookie_value(&cookie, "guid").unwrap_or_default();

    let request = build_request(uid, &guid, &cookie, page - 1)?;
    let url = format!("{WUP_HOST}?baseinfo=default&timestamp={}", now_millis());
    let body = http::post_octets(
        "huya",
        Purpose::Follow,
        &url,
        request,
        &[
            ("Content-Type", "application/octet-stream"),
            ("Referer", REFERER),
        ],
    )
    .await?;
    let parsed = parse_response(&body)?;
    if parsed.bcode != 0 {
        let message = if parsed.message.trim().is_empty() {
            format!("虎牙关注列表请求失败（bcode={}）", parsed.bcode)
        } else {
            parsed.message
        };
        return Err(PlatformError::Upstream {
            code: parsed.bcode,
            message,
        });
    }

    let total = u64::try_from(parsed.total).unwrap_or(0);
    let page_size = if parsed.page_size > 0 {
        u32::try_from(parsed.page_size).map_err(|_| protocol_error("分页大小超出 u32 范围"))?
    } else {
        PAGE_SIZE
    };
    let page_count = page_count(total, page_size);
    let items = parsed
        .items
        .into_iter()
        .filter_map(LiveItem::into_status)
        .collect();
    Ok(HuyaFollowingPage {
        total,
        page,
        page_size,
        page_count,
        items,
    })
}

/// 批量状态：按 lUid 取关注列表，同时免费搭便车探测手动添加房是否已出现在已翻页面里。
///
/// - `required_rooms` 每项为已有关注房的 (主播 UID, 数字房号)，
///   决定翻页早停条件，找齐后立即停翻，绝不因为未关注的手动房多翻一页。
/// - `probe_uids` / `probe_room_keys` 是手动添加房（或尚缺 `platform_uid` 的房间）：
///   - 当 `required_rooms` 非空时，只在已翻页面顺带匹配（0 额外 WUP 请求）；
///   - 当 `required_rooms` 为空（全是手动房）时，严格只拉第 1 页（前 120 条，在播置顶），
///     绝不翻第 2..50 页。
///
/// 一次关注批量查询的覆盖范围；`incomplete` 表示还有未读页，
/// 未读页里的必查项不能算取关、离线或连续缺失。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FollowCoverage {
    pub fetched_pages: u32,
    pub page_count: u32,
    pub next_page: Option<u32>,
    pub incomplete: bool,
}

#[derive(Debug, Default)]
pub struct FollowStatusBatch {
    pub statuses: Vec<LiveStatus>,
    pub coverage: FollowCoverage,
}

/// 缺项由调用方按覆盖范围区分未读与真实缺项，这里绝不把「没返回」解释成「已下播」。
pub async fn fetch_live_statuses(
    required_rooms: &[(&str, &str)],
    probe_uids: &[String],
    probe_room_keys: &[String],
) -> Result<FollowStatusBatch, PlatformError> {
    fetch_live_statuses_with(
        required_rooms,
        probe_uids,
        probe_room_keys,
        Duration::from_millis(150),
        fetch_follow_page_raw,
    )
    .await
}

fn matches_probe(
    status: &LiveStatus,
    probe_uids: &HashSet<&str>,
    probe_keys_lower: &HashSet<String>,
) -> bool {
    if probe_uids.contains(status.uid.as_str()) {
        return true;
    }
    if let Some(room_id) = status
        .room_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if probe_keys_lower.contains(&room_id.to_ascii_lowercase()) {
            return true;
        }
    }
    if let Some(short_id) = status
        .short_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if probe_keys_lower.contains(&short_id.to_ascii_lowercase()) {
            return true;
        }
    }
    false
}

async fn fetch_live_statuses_with<F, Fut>(
    required_rooms: &[(&str, &str)],
    probe_uids: &[String],
    probe_room_keys: &[String],
    inter_page_delay: Duration,
    mut fetch_page: F,
) -> Result<FollowStatusBatch, PlatformError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<HuyaFollowingPage, PlatformError>>,
{
    let required: HashSet<&str> = required_rooms
        .iter()
        .map(|(uid, _)| uid.trim())
        .filter(|uid| !uid.is_empty())
        .collect();
    // 旧 UID 在关注流里消失时，同一数字房号仍是本轮必查项。不能仅凭别名更换 UID。
    let required_by_room: HashMap<_, _> = required_rooms
        .iter()
        .map(|(uid, key)| (key.trim(), uid.trim()))
        .filter(|(key, uid)| {
            !uid.is_empty() && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit())
        })
        .collect();
    let probes: HashSet<&str> = probe_uids
        .iter()
        .map(|uid| uid.trim())
        .filter(|uid| !uid.is_empty() && !required.contains(uid))
        .collect();
    let probe_keys_lower: HashSet<String> = probe_room_keys
        .iter()
        .map(|key| key.trim().to_ascii_lowercase())
        .filter(|key| !key.is_empty())
        .collect();
    let mut coverage = FollowCoverage {
        page_count: 1,
        ..Default::default()
    };
    if required.is_empty() && probes.is_empty() && probe_keys_lower.is_empty() {
        return Ok(FollowStatusBatch {
            statuses: Vec::new(),
            coverage,
        });
    }

    let max_pages = if required.is_empty() { 1 } else { MAX_PAGES };
    let mut found: HashMap<String, LiveStatus> = HashMap::new();
    let mut found_required: HashSet<&str> = HashSet::new();
    let mut page = 1u32;
    loop {
        // 批量只复核调用方要的房间，不能为页内每个在播关注都打一次页面。
        let fetched = match fetch_page(page).await {
            Ok(fetched) => fetched,
            Err(err)
                if !err.is_rate_limited() && !err.is_risk_blocked() && !err.is_auth_expired() =>
            {
                // 网络类失败保留已读页，未读范围交给调用方保留旧状态，
                // 不把未读页里的必查项算作取关，也不全量逐房补查。
                tracing::warn!(
                    page,
                    error = %err,
                    "虎牙关注列表翻页失败，保留已读页并标记未读范围"
                );
                coverage.next_page = Some(page);
                coverage.incomplete = true;
                break;
            }
            Err(err) => return Err(err),
        };
        coverage.fetched_pages = page;
        coverage.page_count = fetched.page_count.max(1);
        for status in fetched.items {
            let uid_match = required.get(status.uid.as_str());
            let room_match = status
                .room_id
                .as_deref()
                .and_then(|key| required_by_room.get(key.trim()));
            // 新 UID 可能恰好是另一个房间的旧 UID。一条记录只算一个房间，
            // 以明确的数字房号为准，避免漏掉下一页的另一个房间。
            if let Some(&matched) = room_match.or(uid_match) {
                found_required.insert(matched);
            } else if !matches_probe(&status, &probes, &probe_keys_lower) {
                continue;
            }
            found.entry(status.uid.clone()).or_insert(status);
        }
        let required_done = !required.is_empty() && found_required.len() >= required.len();
        if required_done || page >= coverage.page_count {
            break;
        }
        if page >= max_pages {
            // 纯手动房探测只取第 1 页是刻意限制，对探测目的而言覆盖已完成。
            if !required.is_empty() {
                coverage.next_page = Some(page + 1);
                coverage.incomplete = true;
            }
            break;
        }
        page += 1;
        // 关注列表是登录态接口，翻页稍作停顿，避免一次性打满风控。
        if !inter_page_delay.is_zero() {
            tokio::time::sleep(inter_page_delay).await;
        }
    }
    Ok(FollowStatusBatch {
        statuses: found.into_values().collect(),
        coverage,
    })
}

/// 虎牙在播项复核结果：`reviewed` 是已确认项（重播/下播已改为非直播），
/// `unreviewed` 是复核失败或缺少房号的具体项，不能用于开停录。
#[derive(Debug, Default)]
pub struct ConfirmLiveOutcome {
    pub reviewed: Vec<LiveStatus>,
    pub unreviewed: Vec<LiveStatus>,
}

/// 关注导入和监控共用复核并发与冷却。普通单房网络错误只影响对应房间。
const REVIEW_LIMIT: usize = 6;

pub(crate) struct ReviewGate {
    permits: tokio::sync::Semaphore,
    until: std::sync::Mutex<Option<Instant>>,
}

impl Default for ReviewGate {
    fn default() -> Self {
        Self {
            permits: tokio::sync::Semaphore::new(REVIEW_LIMIT),
            until: Default::default(),
        }
    }
}

impl ReviewGate {
    pub(crate) fn observe(&self, error: &PlatformError) {
        let seconds = if error.is_rate_limited() {
            error.retry_after().unwrap_or(30).max(5)
        } else if error.is_risk_blocked() {
            120
        } else {
            return;
        };
        let now = Instant::now();
        let next = now
            .checked_add(Duration::from_secs(seconds))
            .unwrap_or(now + Duration::from_secs(120));
        let mut until = self.until.lock().unwrap_or_else(|e| e.into_inner());
        *until = Some(until.map_or(next, |old| old.max(next)));
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|at| *at > Instant::now())
    }
}

/// 关注列表把重播也标为在播。导入等待完整结果，监控每确认一项即可推进对应房态。
pub async fn confirm_live(
    broker: &crate::broker::StreamBroker,
    session: crate::account::recovery::Session,
    statuses: Vec<LiveStatus>,
) -> Result<ConfirmLiveOutcome, PlatformError> {
    confirm_live_progress(broker, session, statuses, async |status, _| status).await
}

pub(crate) async fn confirm_live_progress<P: Future<Output = LiveStatus>>(
    broker: &crate::broker::StreamBroker,
    session: crate::account::recovery::Session,
    statuses: Vec<LiveStatus>,
    publish: impl FnMut(LiveStatus, Option<Instant>) -> P,
) -> Result<ConfirmLiveOutcome, PlatformError> {
    confirm_live_with(
        &broker.huya_review,
        statuses,
        || session.check_identity("huya"),
        |room| async move { broker.room_info_fresh(&room).await },
        publish,
    )
    .await
}

async fn confirm_live_with<F, Fut, P: Future<Output = LiveStatus>>(
    gate: &ReviewGate,
    statuses: Vec<LiveStatus>,
    current: impl Fn() -> Result<(), PlatformError>,
    fetch: F,
    mut publish: impl FnMut(LiveStatus, Option<Instant>) -> P,
) -> Result<ConfirmLiveOutcome, PlatformError>
where
    F: Fn(RoomRef) -> Fut,
    Fut: Future<Output = Result<std::sync::Arc<RoomInfo>, PlatformError>>,
{
    let mut outcomes = Vec::with_capacity(statuses.len());
    let mut live = Vec::new();
    for status in statuses {
        if status.is_live {
            live.push(status);
        } else {
            current()?;
            outcomes.push((publish(status, None).await, true));
        }
    }
    let fetch = &fetch;
    let current = &current;
    let mut pending = futures_util::stream::iter(live.into_iter().map(|mut status| async move {
        current()?;
        let Some(key) = status
            .room_id
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            return Ok::<_, PlatformError>((status, None));
        };
        let _permit = gate.permits.acquire().await.expect("复核信号量不会关闭");
        current()?;
        if gate.deadline().is_some() {
            return Ok((status, None));
        }
        let room = RoomRef {
            platform: "huya".to_string(),
            room_key: key.to_string(),
            canonical_url: format!("https://www.huya.com/{key}"),
            input: String::new(),
        };
        let started = Instant::now();
        let result = fetch(room).await;
        current()?;
        match result {
            Ok(info) if info.stable_id.as_deref().is_none_or(|actual| actual == key) => {
                apply_confirmation(&mut status, &info);
                Ok((status, Some(started)))
            }
            _ => Ok((status, None)),
        }
    }))
    .buffer_unordered(REVIEW_LIMIT);
    while let Some(outcome) = pending.next().await {
        let (status, started) = outcome?;
        if started.is_some() {
            current()?;
            outcomes.push((publish(status, started).await, true));
        } else {
            outcomes.push((status, false));
        }
    }
    current()?;
    Ok(split_confirm_outcomes(outcomes))
}

fn split_confirm_outcomes(outcomes: Vec<(LiveStatus, bool)>) -> ConfirmLiveOutcome {
    let mut result = ConfirmLiveOutcome::default();
    for (status, ok) in outcomes {
        if ok {
            result.reviewed.push(status);
        } else {
            result.unreviewed.push(status);
        }
    }
    result
}

/// 用单房页面信息纠正批量状态：重播/下播判未开播，在播则补人气与开播时间。
fn apply_confirmation(status: &mut LiveStatus, info: &RoomInfo) {
    status.is_live = info.is_live;
    if info.is_live {
        // 单房已确认的本场标题（J_roomTitle / introduction / roomName）与列表复核保持一致；
        // 空值、缺失、占位和历史回填不覆盖列表已知标题。
        if let Some(title) = crate::scene::usable_title(info) {
            status.title = title;
        }
        status.started_at = info.started_at.or(status.started_at);
        if info.online.is_some() {
            status.online = info.online;
        }
    } else {
        status.started_at = None;
        status.online = None;
    }
}

fn page_count(total: u64, page_size: u32) -> u32 {
    if total == 0 || page_size == 0 {
        return 1;
    }
    let pages = total.div_ceil(u64::from(page_size));
    u32::try_from(pages).unwrap_or(u32::MAX)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// 从 Cookie 串里取一个值；同名只取第一个，值两端的空白去掉。
fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    for part in cookie.split(';') {
        let mut pair = part.trim().splitn(2, '=');
        let key = pair.next()?.trim();
        if key != name {
            continue;
        }
        let value = pair.next()?.trim();
        if value.is_empty() {
            return None;
        }
        return Some(value.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// 请求编码
// ---------------------------------------------------------------------------

fn build_request(
    uid: i64,
    guid: &str,
    cookie: &str,
    page_index: u32,
) -> Result<Vec<u8>, PlatformError> {
    let page_index_i32 =
        i32::try_from(page_index).map_err(|_| protocol_error("page_index 超出 i32 范围"))?;
    let request_id = 9000i32
        .checked_add(page_index_i32)
        .ok_or_else(|| protocol_error("page_index 过大导致请求号溢出"))?;
    // GetUserSubscribeToInfoListReq：tId tag0、iPageIndex tag1。
    let mut req = Writer::default();
    req.struct_begin(0);
    req.struct_begin(0); // UserId
    req.int64(0, uid);
    req.string(1, guid)?;
    req.string(2, "")?;
    req.string(3, http::USER_AGENT)?;
    req.string(4, cookie)?;
    req.int32(5, 0);
    req.string(6, "")?;
    req.string(7, "")?;
    req.end_struct();
    req.int32(1, page_index_i32);
    req.end_struct();

    // WUP newdata：map<string, BinBuffer>{"tReq": req}。
    let mut sbuf = Writer::default();
    sbuf.map(0, 1);
    sbuf.string(0, "tReq")?;
    sbuf.bytes(1, &req.out)?;
    encode_wup(&sbuf.out, request_id)
}

fn encode_wup(sbuffer: &[u8], request_id: i32) -> Result<Vec<u8>, PlatformError> {
    let mut header = Writer::default();
    header.int16(1, 3); // iVersion：v3 的 sBuffer 是 map<string, BinBuffer>
    header.int8(2, 0); // cPacketType
    header.int32(3, 0); // iMessageType
    header.int32(4, request_id);
    header.string(5, SERVANT)?;
    header.string(6, FUNC)?;
    header.bytes(7, sbuffer)?;
    header.int32(8, 0); // iTimeout：0 表示用服务端默认
    header.map(9, 0);
    header.map(10, 0);

    let total_len = header
        .out
        .len()
        .checked_add(4)
        .ok_or_else(|| protocol_error("WUP 请求长度溢出"))?;
    let prefix =
        u32::try_from(total_len).map_err(|_| protocol_error("WUP 请求长度超过 u32 上限"))?;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&prefix.to_be_bytes());
    out.extend_from_slice(&header.out);
    Ok(out)
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn head(&mut self, tag: u8, kind: u8) {
        if tag < 15 {
            self.out.push((tag << 4) | kind);
        } else {
            self.out.push(0xF0 | kind);
            self.out.push(tag);
        }
    }

    fn int8(&mut self, tag: u8, value: i8) {
        self.head(tag, T_INT8);
        self.out.push(value as u8);
    }

    fn int16(&mut self, tag: u8, value: i16) {
        self.head(tag, T_INT16);
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn int32(&mut self, tag: u8, value: i32) {
        self.head(tag, T_INT32);
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn int64(&mut self, tag: u8, value: i64) {
        self.head(tag, T_INT64);
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn string(&mut self, tag: u8, value: &str) -> Result<(), PlatformError> {
        // JCE 的字符串长度是裸 u8/u32，不带 tag/type；按长度选 STRING1/STRING4。
        let bytes = value.as_bytes();
        let len =
            u32::try_from(bytes.len()).map_err(|_| protocol_error("字符串长度超过 u32 上限"))?;
        if len < 256 {
            let short =
                u8::try_from(len).map_err(|_| protocol_error("短字符串长度超过 u8 上限"))?;
            self.head(tag, T_STRING1);
            self.out.push(short);
        } else {
            self.head(tag, T_STRING4);
            self.out.extend_from_slice(&len.to_be_bytes());
        }
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn bytes(&mut self, tag: u8, value: &[u8]) -> Result<(), PlatformError> {
        let len =
            i32::try_from(value.len()).map_err(|_| protocol_error("字节数组长度超过 i32 上限"))?;
        self.head(tag, T_SIMPLE_LIST);
        self.head(0, T_INT8); // 元素类型：byte
        self.head(0, T_INT32);
        self.out.extend_from_slice(&len.to_be_bytes());
        self.out.extend_from_slice(value);
        Ok(())
    }

    fn struct_begin(&mut self, tag: u8) {
        self.head(tag, T_STRUCT_BEGIN);
    }

    fn end_struct(&mut self) {
        self.head(0, T_STRUCT_END);
    }

    fn map(&mut self, tag: u8, count: i32) {
        self.head(tag, T_MAP);
        self.head(0, T_INT32);
        self.out.extend_from_slice(&count.to_be_bytes());
    }

    #[cfg(test)]
    fn list(&mut self, tag: u8, count: i32) {
        self.head(tag, T_LIST);
        self.head(0, T_INT32);
        self.out.extend_from_slice(&count.to_be_bytes());
    }
}

// ---------------------------------------------------------------------------
// 响应解码
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ParsedResponse {
    bcode: i64,
    message: String,
    total: i64,
    page_size: i64,
    items: Vec<LiveItem>,
}

#[derive(Default)]
struct LiveItem {
    uid: i64,
    room_id: i64,
    nick: String,
    private_host: String,
    avatar: String,
    is_live: i64,
    game_name: String,
    live_desc: String,
    attendee_count: i64,
    start_time: i64,
}

impl LiveItem {
    fn into_status(self) -> Option<LiveStatus> {
        if self.uid <= 0 {
            return None;
        }
        let is_live = self.is_live == 1;
        Some(LiveStatus {
            uid: self.uid.to_string(),
            room_id: (self.room_id > 0).then(|| self.room_id.to_string()),
            short_id: non_empty(self.private_host),
            uname: self.nick.trim().to_string(),
            title: self.live_desc.trim().to_string(),
            avatar_url: non_empty(self.avatar),
            cover_url: None,
            area_name: non_empty(self.game_name),
            is_live,
            // 虎牙关注列表没有轮播标记；是否重播由单房房间页的 is_replay 判断。
            video_loop: false,
            started_at: (is_live && self.start_time > 0).then_some(self.start_time),
            online: (self.attendee_count > 0)
                .then(|| u64::try_from(self.attendee_count).ok())
                .flatten(),
        })
    }
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn parse_response(body: &[u8]) -> Result<ParsedResponse, PlatformError> {
    if body.len() < 4 {
        return Err(protocol_error("响应短于 4 字节长度前缀"));
    }
    let declared = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    if declared < 4 || declared > body.len() {
        return Err(protocol_error("响应长度前缀与 body 不一致"));
    }
    let mut reader = Reader::new(&body[4..declared]);
    let mut sbuffer: Option<&[u8]> = None;
    while reader.remaining() > 0 {
        let (tag, kind) = reader.head()?;
        if tag == 7 && kind == T_SIMPLE_LIST {
            sbuffer = Some(reader.bytes_value(kind)?);
        } else {
            reader.skip(kind)?;
        }
    }
    let sbuffer = sbuffer.ok_or_else(|| protocol_error("WUP header 缺少 sBuffer"))?;
    parse_sbuffer(sbuffer)
}

fn parse_sbuffer(sbuffer: &[u8]) -> Result<ParsedResponse, PlatformError> {
    let mut reader = Reader::new(sbuffer);
    let (tag, kind) = reader.head()?;
    if tag != 0 || kind != T_MAP {
        return Err(protocol_error("sBuffer 不是 map"));
    }
    let count = reader.read_i32_field()?;
    if !(0..=64).contains(&count) {
        return Err(protocol_error("sBuffer map 大小异常"));
    }

    let mut parsed = ParsedResponse::default();
    let mut rsp: Option<&[u8]> = None;
    for _ in 0..count {
        let (_, key_kind) = reader.head()?;
        let key = reader.string_value(key_kind)?;
        let (_, value_kind) = reader.head()?;
        let value = reader.bytes_value(value_kind)?;
        if key.is_empty() {
            parsed.bcode = read_int_blob(value)?;
        } else if key == "tRsp" || key == "tResp" {
            rsp = Some(value);
        }
    }

    if let Some(rsp) = rsp {
        let (message, total, page_size, items) = parse_rsp(rsp)?;
        parsed.message = message;
        parsed.total = total;
        parsed.page_size = page_size;
        parsed.items = items;
    }
    Ok(parsed)
}

fn read_int_blob(blob: &[u8]) -> Result<i64, PlatformError> {
    let mut reader = Reader::new(blob);
    let (_, kind) = reader.head()?;
    reader.int_value(kind)
}

fn parse_rsp(blob: &[u8]) -> Result<(String, i64, i64, Vec<LiveItem>), PlatformError> {
    let mut reader = Reader::new(blob);
    let (_, kind) = reader.head()?;
    if kind != T_STRUCT_BEGIN {
        return Err(protocol_error("tRsp 不是结构体"));
    }

    let mut message = String::new();
    let mut total = 0i64;
    let mut page_size = 0i64;
    let mut items = Vec::new();
    loop {
        let (tag, kind) = reader.head()?;
        if kind == T_STRUCT_END {
            break;
        }
        match tag {
            0 => message = reader.string_value(kind)?,
            1 => {
                let count = reader.read_i32_field()?;
                if !(0..=500).contains(&count) {
                    return Err(protocol_error("关注列表长度异常"));
                }
                for _ in 0..count {
                    let (item_tag, item_kind) = reader.head()?;
                    if item_tag == 0 && item_kind == T_STRUCT_BEGIN {
                        items.push(parse_item(&mut reader)?);
                    } else {
                        reader.skip(item_kind)?;
                    }
                }
            }
            2 => total = reader.int_value(kind)?,
            3 => page_size = reader.int_value(kind)?,
            _ => reader.skip(kind)?,
        }
    }
    Ok((message, total, page_size, items))
}

fn parse_item(reader: &mut Reader<'_>) -> Result<LiveItem, PlatformError> {
    let mut item = LiveItem::default();
    loop {
        let (tag, kind) = reader.head()?;
        if kind == T_STRUCT_END {
            break;
        }
        match tag {
            0 => item.uid = reader.int_value(kind)?,
            2 => item.nick = reader.string_value(kind)?,
            3 => item.private_host = reader.string_value(kind)?,
            4 => item.avatar = reader.string_value(kind)?,
            5 => item.room_id = reader.int_value(kind)?,
            9 => item.is_live = reader.int_value(kind)?,
            11 => item.game_name = reader.string_value(kind)?,
            12 => item.live_desc = reader.string_value(kind)?,
            14 => item.attendee_count = reader.int_value(kind)?,
            15 => item.start_time = reader.int_value(kind)?,
            _ => reader.skip(kind)?,
        }
    }
    Ok(item)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], PlatformError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| protocol_error("字段长度溢出"))?;
        if end > self.data.len() {
            return Err(protocol_error("字段越过响应末尾"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, PlatformError> {
        Ok(self.take(1)?[0])
    }

    fn head(&mut self) -> Result<(u8, u8), PlatformError> {
        let byte = self.u8()?;
        let mut tag = byte >> 4;
        let kind = byte & 0x0F;
        if tag == 15 {
            tag = self.u8()?;
        }
        Ok((tag, kind))
    }

    fn read_i32_field(&mut self) -> Result<i32, PlatformError> {
        let (_, kind) = self.head()?;
        let value = self.int_value(kind)?;
        i32::try_from(value).map_err(|_| protocol_error("整数字段超出 i32 范围"))
    }

    /// 读取必为非负且不超过剩余缓冲的长度字段。
    ///
    /// 同时支持 JCE 整型长度（T_ZERO/T_INT8/T_INT16/T_INT32/T_INT64）和字符串的
    /// 裸长度前缀（T_STRING1 为 u8、T_STRING4 为 u32）；负数、窄化溢出或越界都
    /// 直接报协议错误，绝不静默 `.max(0)` 截断。
    fn read_len(&mut self, kind: u8) -> Result<usize, PlatformError> {
        let len: i64 = match kind {
            T_STRING1 => i64::from(self.u8()?),
            T_STRING4 => {
                let bytes = self.take(4)?;
                i64::from(u32::from_be_bytes(bytes.try_into().expect("4 字节")))
            }
            _ => self.int_value(kind)?,
        };
        let len = usize::try_from(len).map_err(|_| protocol_error("字段长度为负"))?;
        if len > self.remaining() {
            return Err(protocol_error("字段长度越过响应末尾"));
        }
        Ok(len)
    }

    fn read_len_field(&mut self) -> Result<usize, PlatformError> {
        let (_, kind) = self.head()?;
        self.read_len(kind)
    }

    fn int_value(&mut self, kind: u8) -> Result<i64, PlatformError> {
        Ok(match kind {
            T_ZERO => 0,
            T_INT8 => self.u8()? as i8 as i64,
            T_INT16 => {
                let bytes = self.take(2)?;
                i16::from_be_bytes([bytes[0], bytes[1]]) as i64
            }
            T_INT32 => {
                let bytes = self.take(4)?;
                i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64
            }
            T_INT64 => {
                let bytes = self.take(8)?;
                i64::from_be_bytes(bytes.try_into().expect("8 字节"))
            }
            _ => return Err(protocol_error("期望整数")),
        })
    }

    fn string_value(&mut self, kind: u8) -> Result<String, PlatformError> {
        let len = match kind {
            T_ZERO => 0,
            T_STRING1 | T_STRING4 => self.read_len(kind)?,
            _ => return Err(protocol_error("期望字符串")),
        };
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| protocol_error("字符串不是 UTF-8"))
    }

    fn bytes_value(&mut self, kind: u8) -> Result<&'a [u8], PlatformError> {
        match kind {
            T_SIMPLE_LIST => {
                let (tag, inner) = self.head()?;
                if tag != 0 || inner != T_INT8 {
                    return Err(protocol_error("字节数组元素类型异常"));
                }
                let len = self.read_len_field()?;
                self.take(len)
            }
            _ => Err(protocol_error("期望字节数组")),
        }
    }

    fn skip(&mut self, kind: u8) -> Result<(), PlatformError> {
        self.skip_depth(kind, 0)
    }

    fn skip_depth(&mut self, kind: u8, depth: usize) -> Result<(), PlatformError> {
        const MAX_JCE_DEPTH: usize = 32;
        const MAX_JCE_COLLECTION: i32 = 10_000;
        if depth >= MAX_JCE_DEPTH {
            return Err(protocol_error("JCE 嵌套层数超出安全上限"));
        }
        match kind {
            T_ZERO | T_STRUCT_END => {}
            T_INT8 => {
                self.take(1)?;
            }
            T_INT16 => {
                self.take(2)?;
            }
            T_INT32 | T_FLOAT => {
                self.take(4)?;
            }
            T_INT64 | T_DOUBLE => {
                self.take(8)?;
            }
            T_STRING1 | T_STRING4 => {
                let len = self.read_len(kind)?;
                self.take(len)?;
            }
            T_MAP => {
                let count = self.read_i32_field()?;
                if !(0..=MAX_JCE_COLLECTION).contains(&count) {
                    return Err(protocol_error("JCE Map 元素数量异常"));
                }
                for _ in 0..count {
                    let (_, key_kind) = self.head()?;
                    self.skip_depth(key_kind, depth + 1)?;
                    let (_, value_kind) = self.head()?;
                    self.skip_depth(value_kind, depth + 1)?;
                }
            }
            T_LIST => {
                let count = self.read_i32_field()?;
                if !(0..=MAX_JCE_COLLECTION).contains(&count) {
                    return Err(protocol_error("JCE List 元素数量异常"));
                }
                for _ in 0..count {
                    let (_, item_kind) = self.head()?;
                    self.skip_depth(item_kind, depth + 1)?;
                }
            }
            T_SIMPLE_LIST => {
                let (tag, inner) = self.head()?;
                if tag != 0 || inner != T_INT8 {
                    return Err(protocol_error("简单数组元素类型异常"));
                }
                let len = self.read_len_field()?;
                self.take(len)?;
            }
            T_STRUCT_BEGIN => loop {
                let (_, field_kind) = self.head()?;
                if field_kind == T_STRUCT_END {
                    break;
                }
                self.skip_depth(field_kind, depth + 1)?;
            },
            _ => return Err(protocol_error("未知 JCE 类型")),
        }
        Ok(())
    }
}

fn protocol_error(message: &str) -> PlatformError {
    PlatformError::Parse(format!("虎牙关注列表协议解析失败：{message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rsp() -> Vec<u8> {
        let mut rsp = Writer::default();
        rsp.struct_begin(0);
        rsp.string(0, "").unwrap();
        rsp.list(1, 1);
        rsp.struct_begin(0);
        rsp.int64(0, 1_346_609_715);
        rsp.int64(1, 1_486_578_378);
        rsp.string(2, "虎牙英雄联盟赛事").unwrap();
        rsp.string(3, "lpl").unwrap();
        rsp.string(4, "https://huyaimg.msstatic.com/avatar/1.jpg")
            .unwrap();
        rsp.int32(5, 660_000);
        rsp.int32(9, 1);
        rsp.string(11, "英雄联盟").unwrap();
        rsp.string(12, "恭喜BLG获得2026英雄联盟全球总决赛冠军")
            .unwrap();
        rsp.int32(14, 1_015_322);
        rsp.int32(15, 1_793_092_036);
        rsp.end_struct();
        rsp.int32(2, 11);
        rsp.int32(3, 120);
        rsp.int32(4, 0);
        rsp.end_struct();
        rsp.out
    }

    fn sample_body() -> Vec<u8> {
        let mut sbuf = Writer::default();
        sbuf.map(0, 2);
        sbuf.string(0, "").unwrap();
        let mut bcode = Writer::default();
        bcode.int32(0, 0);
        sbuf.bytes(1, &bcode.out).unwrap();
        sbuf.string(0, "tRsp").unwrap();
        sbuf.bytes(1, &sample_rsp()).unwrap();

        let mut header = Writer::default();
        header.int16(1, 3);
        header.int32(4, 9000);
        header.string(5, SERVANT).unwrap();
        header.string(6, FUNC).unwrap();
        header.bytes(7, &sbuf.out).unwrap();
        header.int32(8, 0);
        header.map(9, 0);
        header.map(10, 0);

        let mut out = Vec::new();
        out.extend_from_slice(&((header.out.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(&header.out);
        out
    }

    #[test]
    fn replay_confirmation_clears_live_state() {
        let mut status = LiveStatus {
            uid: "1346609715".to_string(),
            room_id: Some("660000".to_string()),
            short_id: Some("lpl".to_string()),
            uname: "虎牙英雄联盟赛事".to_string(),
            title: "恭喜BLG".to_string(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: Some(1_793_092_036),
            online: Some(1_015_322),
        };
        let info = RoomInfo {
            host_name: "虎牙英雄联盟赛事".to_string(),
            room_name: "S16".to_string(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: false,
            started_at: Some(0),
            online: Some(1_010_000),
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        apply_confirmation(&mut status, &info);
        assert!(!status.is_live);
        assert_eq!(status.started_at, None);
        assert_eq!(status.online, None);
    }

    #[test]
    fn live_confirmation_keeps_start_time_and_refreshes_online() {
        let mut status = LiveStatus {
            uid: "1".to_string(),
            room_id: Some("2".to_string()),
            short_id: None,
            uname: "主播".to_string(),
            title: "标题".to_string(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: None,
            online: Some(10),
        };
        let info = RoomInfo {
            host_name: "主播".to_string(),
            room_name: "标题".to_string(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1_793_000_000),
            online: Some(20),
            stable_id: None,
            extra: serde_json::Value::Null,
        };
        apply_confirmation(&mut status, &info);
        assert!(status.is_live);
        assert_eq!(status.started_at, Some(1_793_000_000));
        assert_eq!(status.online, Some(20));
    }

    #[test]
    fn parses_follow_page_payload() {
        let parsed = parse_response(&sample_body()).expect("响应应可解析");
        assert_eq!(parsed.bcode, 0);
        assert_eq!(parsed.total, 11);
        assert_eq!(parsed.page_size, 120);
        assert_eq!(parsed.items.len(), 1);
        let status = parsed
            .items
            .into_iter()
            .next()
            .unwrap()
            .into_status()
            .unwrap();
        assert_eq!(status.uid, "1346609715");
        assert_eq!(status.room_id.as_deref(), Some("660000"));
        assert_eq!(status.short_id.as_deref(), Some("lpl"));
        assert_eq!(status.uname, "虎牙英雄联盟赛事");
        assert!(status.is_live);
        assert_eq!(status.started_at, Some(1_793_092_036));
        assert_eq!(status.online, Some(1_015_322));
    }

    #[test]
    fn t10_follow_live_desc_is_list_text_and_blank_stays_unknown() {
        let live = LiveItem {
            uid: 1,
            room_id: 660000,
            is_live: 1,
            live_desc: "  决赛重播  ".into(),
            ..Default::default()
        }
        .into_status()
        .unwrap();
        assert_eq!(live.title, "决赛重播");
        for blank in ["", "   ", "\t"] {
            let status = LiveItem {
                uid: 1,
                room_id: 660000,
                is_live: 1,
                live_desc: blank.into(),
                ..Default::default()
            }
            .into_status()
            .unwrap();
            assert_eq!(status.title, "");
            // 列表结果不产生单房明确空标题标记。
            let info = RoomInfo {
                host_name: status.uname,
                room_name: status.title,
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: None,
                online: None,
                stable_id: None,
                extra: serde_json::json!({}),
            };
            assert!(!crate::scene::explicit_empty_title(&info));
            assert!(crate::scene::usable_title(&info).is_none());
        }
    }

    #[test]
    fn page_count_covers_remainder_and_empty() {
        assert_eq!(page_count(0, 120), 1);
        assert_eq!(page_count(11, 120), 1);
        assert_eq!(page_count(120, 120), 1);
        assert_eq!(page_count(121, 120), 2);
    }

    #[test]
    fn jce_string_uses_raw_length_prefix() {
        let mut short = Writer { out: Vec::new() };
        short.string(3, "abc").unwrap();
        assert_eq!(short.out, vec![0x36, 0x03, b'a', b'b', b'c']);

        let long = "x".repeat(300);
        let mut wide = Writer { out: Vec::new() };
        wide.string(3, &long).unwrap();
        assert_eq!(&wide.out[..7], &[0x37, 0x00, 0x00, 0x01, 0x2c, b'x', b'x']);
        assert_eq!(wide.out.len(), 5 + 300);
    }

    #[test]
    fn item_fields_beyond_i32_are_preserved_without_truncation() {
        let mut rsp = Writer::default();
        rsp.struct_begin(0);
        rsp.string(0, "").unwrap();
        rsp.list(1, 1);
        rsp.struct_begin(0);
        rsp.int64(0, 1);
        rsp.int64(5, 5_000_000_000);
        rsp.int64(9, 1);
        rsp.string(11, "分区").unwrap();
        rsp.string(12, "标题").unwrap();
        rsp.int64(14, 5_000_000_000);
        // 2040 年时间戳，大于 i32::MAX，不能被截断成负数或过去时间。
        rsp.int64(15, 2_209_000_000);
        rsp.end_struct();
        rsp.end_struct();

        let (_, _, _, items) = parse_rsp(&rsp.out).expect("解析应成功");
        let status = items
            .into_iter()
            .next()
            .unwrap()
            .into_status()
            .expect("uid 有效应产出状态");
        assert_eq!(status.room_id.as_deref(), Some("5000000000"));
        assert_eq!(status.online, Some(5_000_000_000));
        assert_eq!(status.started_at, Some(2_209_000_000));
    }

    #[test]
    fn negative_or_oversized_jce_lengths_return_errors() {
        // 字节数组长度为负：旧实现 .max(0) 会静默当成空数组。
        let mut negative = Writer::default();
        negative.head(0, T_INT8);
        negative.head(0, T_INT32);
        negative.out.extend_from_slice(&(-1i32).to_be_bytes());
        let mut reader = Reader::new(&negative.out);
        let err = reader
            .bytes_value(T_SIMPLE_LIST)
            .expect_err("负长度必须报错");
        assert!(
            err.to_string().contains("负") || err.to_string().contains("长度"),
            "{err}"
        );

        // 长度远超剩余缓冲：直接协议错误而不是 panic/OOM。
        let mut oversized = Writer::default();
        oversized.head(0, T_INT8);
        oversized.head(0, T_INT32);
        oversized.out.extend_from_slice(&10_000i32.to_be_bytes());
        oversized.out.extend_from_slice(&[0u8; 4]);
        let mut reader = Reader::new(&oversized.out);
        let err = reader
            .bytes_value(T_SIMPLE_LIST)
            .expect_err("超长字节数组必须报错");
        assert!(
            err.to_string().contains("长度") || err.to_string().contains("末尾"),
            "{err}"
        );

        // 字符串 u32 长度超过剩余缓冲。
        let raw = [0u8, 0, 0, 10];
        let mut reader = Reader::new(&raw);
        let err = reader
            .string_value(T_STRING4)
            .expect_err("超长字符串必须报错");
        assert!(
            err.to_string().contains("长度") || err.to_string().contains("末尾"),
            "{err}"
        );

        // 整型字段超出 i32 范围时不能静默截断。
        let mut wide = Writer::default();
        wide.head(0, T_INT64);
        wide.out.extend_from_slice(&(i64::MAX).to_be_bytes());
        let mut reader = Reader::new(&wide.out);
        let err = reader.read_i32_field().expect_err("超出 i32 范围必须报错");
        assert!(err.to_string().contains("i32"), "{err}");
    }

    #[test]
    fn page_count_and_request_index_are_bounded() {
        assert_eq!(page_count(u64::MAX, 120), u32::MAX);
        assert!(
            build_request(1, "guid", "cookie", u32::MAX).is_err(),
            "超大 page_index 不能静默截断为负数请求号"
        );
        assert!(build_request(1, "guid", "cookie", 0).is_ok());
    }

    #[test]
    fn jce_skip_rejects_excessive_nesting_and_oversized_collections() {
        // 40 层 T_STRUCT_BEGIN 嵌套：超过 MAX_JCE_DEPTH(32) 必须安全报错，不得栈溢出。
        let deep = vec![T_STRUCT_BEGIN; 40];
        let mut reader = Reader::new(&deep);
        let err = reader.skip(T_STRUCT_BEGIN).expect_err("深层嵌套应被拒绝");
        assert!(err.to_string().contains("嵌套"));

        // 超大列表计数（100_000）：超过 MAX_JCE_COLLECTION(10_000) 必须直接拒绝。
        let mut list_buf = Vec::new();
        // tag=0, T_INT32 (2), value = 100_000
        list_buf.push(T_INT32);
        list_buf.extend_from_slice(&100_000i32.to_be_bytes());
        let mut reader = Reader::new(&list_buf);
        let err = reader.skip(T_LIST).expect_err("超大列表应被拒绝");
        assert!(err.to_string().contains("数量异常"));
    }

    #[test]
    fn cookie_value_is_strict_about_names() {
        let cookie = "udb_uid=1199573670219; guid=abc; udb_uid2=1";
        assert_eq!(
            cookie_value(cookie, "udb_uid").as_deref(),
            Some("1199573670219")
        );
        assert_eq!(cookie_value(cookie, "guid").as_deref(), Some("abc"));
        assert_eq!(cookie_value(cookie, "udb_uid2").as_deref(), Some("1"));
        assert_eq!(cookie_value(cookie, "missing"), None);
    }

    fn mock_huya_status(uid: &str, room_id: &str, short_id: Option<&str>) -> LiveStatus {
        LiveStatus {
            uid: uid.to_string(),
            room_id: Some(room_id.to_string()),
            short_id: short_id.map(str::to_string),
            uname: format!("主播-{uid}"),
            title: "标题".to_string(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            video_loop: false,
            started_at: Some(1_793_000_000),
            online: Some(100),
        }
    }

    #[tokio::test]
    async fn simultaneous_huya_review_limits_requests_and_discards_changed_account() {
        use std::cell::Cell;
        for change in [false, true] {
            let statuses = (1..=1000)
                .map(|n| mock_huya_status(&n.to_string(), &n.to_string(), None))
                .collect();
            let started = Cell::new(0);
            let inflight = Cell::new(0);
            let peak = Cell::new(0);
            let changed = Cell::new(false);
            let result = confirm_live_with(
                &ReviewGate::default(),
                statuses,
                || {
                    if changed.get() {
                        Err(PlatformError::AccountChanged)
                    } else {
                        Ok(())
                    }
                },
                |_| async {
                    started.set(started.get() + 1);
                    inflight.set(inflight.get() + 1);
                    peak.set(peak.get().max(inflight.get()));
                    tokio::task::yield_now().await;
                    inflight.set(inflight.get() - 1);
                    if change {
                        changed.set(true);
                    }
                    Err(PlatformError::PageAccessDenied(401))
                },
                async |status, _| status,
            )
            .await;
            assert_eq!(peak.get(), 6);
            if change {
                assert!(matches!(result, Err(PlatformError::AccountChanged)));
                assert_eq!(started.get(), 6);
            } else {
                let result = result.unwrap();
                assert_eq!(result.unreviewed.len(), 1000);
                assert!(result.reviewed.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn simultaneous_huya_fast_rooms_publish_before_slow_review_and_share_cooldown() {
        use std::cell::{Cell, RefCell};
        let gate = ReviewGate::default();
        let release = tokio::sync::Notify::new();
        let published = RefCell::new(Vec::new());
        let statuses = || {
            (1..=1000)
                .map(|n| {
                    let mut s = mock_huya_status(&n.to_string(), &n.to_string(), None);
                    s.is_live = n != 1000;
                    s
                })
                .collect::<Vec<_>>()
        };
        let review = confirm_live_with(
            &gate,
            statuses(),
            || Ok(()),
            |room| {
                let release = &release;
                async move {
                    if room.room_key == "1" {
                        release.notified().await;
                    }
                    let mut info = confirmed_room_info("在播", "roomName", true, false);
                    info.stable_id = Some(room.room_key);
                    Ok(std::sync::Arc::new(info))
                }
            },
            async |status: LiveStatus, at: Option<Instant>| {
                assert_eq!(at.is_some(), status.is_live);
                published.borrow_mut().push(status.uid.clone());
                if published.borrow().len() == 999 {
                    release.notify_one();
                }
                status
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(5), review)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.reviewed.len(), 1000);
        assert_eq!(published.borrow()[0], "1000");
        assert_eq!(published.borrow()[999], "1");
        assert_eq!(
            published.borrow().iter().collect::<HashSet<_>>().len(),
            1000
        );
        gate.observe(&PlatformError::Network("timeout".into()));
        assert!(gate.deadline().is_none());
        let started = Cell::new(0);
        let fetch = |_| async {
            started.set(started.get() + 1);
            tokio::task::yield_now().await;
            let err = PlatformError::Throttled { retry_after: 30 };
            gate.observe(&err);
            Err(err)
        };
        let turn = || confirm_live_with(&gate, statuses(), || Ok(()), fetch, async |s, _| s);
        let (a, b) = tokio::join!(turn(), turn());
        for outcome in [a, b] {
            let outcome = outcome.unwrap();
            assert_eq!(outcome.unreviewed.len(), 999);
            assert_eq!(outcome.reviewed.len(), 1);
        }
        assert_eq!(started.get(), REVIEW_LIMIT);
        assert_eq!(gate.permits.available_permits(), REVIEW_LIMIT);
        let limit = gate.deadline().unwrap();
        gate.observe(&PlatformError::Upstream {
            code: 10011,
            message: "blocked".into(),
        });
        assert!(gate.deadline().unwrap() > limit);
        *gate.until.lock().unwrap() = Some(Instant::now());
        assert!(gate.deadline().is_none());
        let _ = turn().await.unwrap();
        assert_eq!(started.get(), REVIEW_LIMIT * 2);
    }

    fn mock_huya_page(page: u32, page_count: u32, items: Vec<LiveStatus>) -> HuyaFollowingPage {
        HuyaFollowingPage {
            total: u64::from(page_count) * u64::from(PAGE_SIZE),
            page,
            page_size: PAGE_SIZE,
            page_count,
            items,
        }
    }

    fn confirmed_room_info(
        room_name: &str,
        source: &str,
        from_response: bool,
        explicit_empty: bool,
    ) -> RoomInfo {
        let mut extra = serde_json::json!({"titleSource": source});
        crate::scene::mark_title_from_response(&mut extra, from_response);
        crate::scene::mark_title_explicit_empty(&mut extra, explicit_empty);
        RoomInfo {
            host_name: "主播".into(),
            room_name: room_name.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: Some(1_793_000_000),
            online: Some(20),
            stable_id: Some("660000".into()),
            extra,
        }
    }

    #[test]
    fn t10_confirmation_uses_verified_single_room_title_for_follow_review() {
        let mut status = mock_huya_status("101", "660000", None);
        status.title = "列表旧标题".into();

        // 单房优先取到网页 J_roomTitle，复核结果必须与单房一致，覆盖列表里的旧预告 roomName。
        let page_conflict = confirmed_room_info("本场真实标题", "J_roomTitle", true, false);
        apply_confirmation(&mut status, &page_conflict);
        assert_eq!(status.title, "本场真实标题");
        assert_eq!(status.started_at, Some(1_793_000_000));
        assert_eq!(status.online, Some(20));

        let decoded_entities = confirmed_room_info("A&B \"决赛\"", "J_roomTitle", true, false);
        apply_confirmation(&mut status, &decoded_entities);
        assert_eq!(status.title, "A&B \"决赛\"");

        // 页面缺 J_roomTitle 时，已验证的 introduction 同样覆盖列表文字并用于过滤/分割。
        let mut intro_status = mock_huya_status("102", "660001", None);
        intro_status.title = "列表旧预告".into();
        let intro = confirmed_room_info("本场介绍标题", "introduction", true, false);
        apply_confirmation(&mut intro_status, &intro);
        assert_eq!(intro_status.title, "本场介绍标题");

        // 空值、占位、字段缺失和历史回填都不能覆盖列表已知标题。
        let mut kept = mock_huya_status("103", "660002", None);
        kept.title = "列表标题".into();
        let explicit_empty = confirmed_room_info("", "J_roomTitle", false, true);
        apply_confirmation(&mut kept, &explicit_empty);
        assert_eq!(kept.title, "列表标题");
        let placeholder = confirmed_room_info("--", "introduction", true, false);
        apply_confirmation(&mut kept, &placeholder);
        assert_eq!(kept.title, "列表标题");
        let missing = confirmed_room_info("", "missing", false, false);
        apply_confirmation(&mut kept, &missing);
        assert_eq!(kept.title, "列表标题");
        let history = confirmed_room_info("历史标题", "roomName", false, false);
        apply_confirmation(&mut kept, &history);
        assert_eq!(kept.title, "列表标题");
    }

    #[tokio::test]
    async fn changed_uid_matches_required_room_and_does_not_extend_pagination() {
        let batch = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| async move {
                let items = match page {
                    1 => vec![
                        mock_huya_status("303", "660000", None),
                        // 别名碰巧与目标房号相同，不能提前结束翻页。
                        mock_huya_status("404", "990000", Some("770000")),
                    ],
                    2 => vec![mock_huya_status("202", "770000", None)],
                    _ => panic!("两个必查房间都找到后不应继续翻页"),
                };
                Ok(mock_huya_page(page, 4, items))
            },
        )
        .await
        .unwrap();
        assert_eq!(batch.coverage.fetched_pages, 2);
        assert!(!batch.coverage.incomplete);
        let found: HashSet<_> = batch.statuses.iter().map(|s| s.uid.as_str()).collect();
        assert_eq!(found, HashSet::from(["303", "202"]));
    }

    #[tokio::test]
    async fn one_uid_change_cannot_finish_two_required_rooms() {
        let batch = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| async move {
                let item = match page {
                    1 => mock_huya_status("202", "660000", None),
                    2 => mock_huya_status("303", "770000", None),
                    _ => panic!("两个房间已经找齐"),
                };
                Ok(mock_huya_page(page, 3, vec![item]))
            },
        )
        .await
        .unwrap();
        assert_eq!(batch.coverage.fetched_pages, 2);
        assert_eq!(batch.statuses.len(), 2);
    }

    #[tokio::test]
    async fn uid_fallback_survives_a_later_page_failure() {
        let batch = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| async move {
                if page == 1 {
                    Ok(mock_huya_page(
                        1,
                        2,
                        vec![mock_huya_status("303", "660000", None)],
                    ))
                } else {
                    Err(PlatformError::Network("timeout".into()))
                }
            },
        )
        .await
        .unwrap();
        assert!(batch.coverage.incomplete);
        assert_eq!(batch.statuses.len(), 1);
        assert_eq!(batch.statuses[0].uid, "303");
    }

    #[tokio::test]
    async fn probe_only_stops_after_first_page_and_matches_by_room_id_or_alias() {
        let mut fetched_pages = Vec::new();
        let statuses = fetch_live_statuses_with(
            &[],
            &[],
            &["660000".into(), "LPL".into(), "999999".into()],
            Duration::ZERO,
            |page| {
                fetched_pages.push(page);
                let res = match page {
                    1 => Ok(mock_huya_page(
                        1,
                        5,
                        vec![
                            mock_huya_status("101", "660000", None),
                            mock_huya_status("102", "770000", Some("lpl")),
                        ],
                    )),
                    _ => Ok(mock_huya_page(
                        page,
                        5,
                        vec![mock_huya_status("999", "999999", None)],
                    )),
                };
                async move { res }
            },
        )
        .await
        .expect("探测不应失败");
        assert_eq!(
            fetched_pages,
            vec![1],
            "纯手动房探测严格只拉第 1 页，绝不翻第 2..5 页"
        );
        let uids: HashSet<String> = statuses.statuses.into_iter().map(|s| s.uid).collect();
        assert_eq!(uids, HashSet::from(["101".to_string(), "102".to_string()]));
        assert!(!statuses.coverage.incomplete);
    }

    #[tokio::test]
    async fn unfollowed_probe_never_extends_pagination_past_required_uids() {
        let mut fetched_pages = Vec::new();
        let statuses = fetch_live_statuses_with(
            &[("101", "660000")],
            &[],
            &["unfollowed-888".into()],
            Duration::ZERO,
            |page| {
                fetched_pages.push(page);
                let res = Ok(mock_huya_page(
                    page,
                    5,
                    if page == 1 {
                        vec![mock_huya_status("101", "660000", None)]
                    } else {
                        vec![]
                    },
                ));
                async move { res }
            },
        )
        .await
        .expect("查询不应失败");
        assert_eq!(
            fetched_pages,
            vec![1],
            "关注房第 1 页找齐后必须立刻停翻，不能因未关注手动房继续翻页"
        );
        assert_eq!(statuses.statuses.len(), 1);
        assert_eq!(statuses.statuses[0].uid, "101");
        assert!(!statuses.coverage.incomplete);
    }

    #[tokio::test]
    async fn second_page_transient_error_keeps_first_page_results() {
        let statuses = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_huya_page(
                        1,
                        2,
                        vec![mock_huya_status("101", "660000", None)],
                    )),
                    _ => Err(PlatformError::Network("connection reset".into())),
                };
                async move { res }
            },
        )
        .await
        .expect("第 2 页普通网络错误不应丢弃第 1 页结果");
        let uids: HashSet<String> = statuses.statuses.into_iter().map(|s| s.uid).collect();
        assert_eq!(uids, HashSet::from(["101".to_string()]));
        assert!(statuses.coverage.incomplete, "第 2 页失败必须标明未读范围");
        assert_eq!(statuses.coverage.next_page, Some(2));
        assert_eq!(statuses.coverage.fetched_pages, 1);
    }

    #[tokio::test]
    async fn first_page_transient_error_returns_incomplete_coverage_instead_of_full_fallback() {
        let batch = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |_page| async { Err(PlatformError::Network("timeout".into())) },
        )
        .await
        .expect("首屏网络失败也不降级为全量错误");
        assert!(batch.statuses.is_empty());
        assert!(batch.coverage.incomplete);
        assert_eq!(batch.coverage.next_page, Some(1));
        assert_eq!(batch.coverage.fetched_pages, 0);
    }

    #[test]
    fn confirm_outcome_separates_unreviewed_items_for_import_and_monitor() {
        let replay = LiveStatus {
            is_live: false,
            ..mock_huya_status("101", "660000", None)
        };
        let unreviewed = mock_huya_status("202", "770000", None);
        let outcome =
            split_confirm_outcomes(vec![(replay.clone(), true), (unreviewed.clone(), false)]);
        assert_eq!(outcome.reviewed.len(), 1);
        assert!(!outcome.reviewed[0].is_live);
        assert_eq!(outcome.unreviewed.len(), 1);
        assert_eq!(outcome.unreviewed[0].room_id.as_deref(), Some("770000"));
        assert!(
            outcome.unreviewed[0].is_live,
            "未复核项原样带回，由调用方标记待确认"
        );
    }

    #[tokio::test]
    async fn second_page_rate_limit_or_auth_error_still_fails() {
        let throttled = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_huya_page(
                        1,
                        2,
                        vec![mock_huya_status("101", "660000", None)],
                    )),
                    _ => Err(PlatformError::Throttled { retry_after: 45 }),
                };
                async move { res }
            },
        )
        .await;
        assert!(matches!(
            throttled,
            Err(PlatformError::Throttled { retry_after: 45 })
        ));

        let auth = fetch_live_statuses_with(
            &[("101", "660000"), ("202", "770000")],
            &[],
            &[],
            Duration::ZERO,
            |page| {
                let res = match page {
                    1 => Ok(mock_huya_page(
                        1,
                        2,
                        vec![mock_huya_status("101", "660000", None)],
                    )),
                    _ => Err(PlatformError::Upstream {
                        code: 905,
                        message: "登录态失效".into(),
                    }),
                };
                async move { res }
            },
        )
        .await;
        assert!(matches!(auth, Err(err) if err.is_auth_expired()));
    }
}
