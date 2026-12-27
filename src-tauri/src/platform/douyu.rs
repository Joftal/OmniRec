//! 斗鱼适配器（docs/06）。
//!
//! 关键点：
//! - 房间信息走 betard；show_status=1 且 videoLoop=0 才算真正在播（轮播录像不算）。
//! - 取流必须带动态签名：getEncryption 下发 key/rand_str/enc_time/enc_data，
//!   `auth = md5(f + key + rid + ts)`，其中 f 是 rand_str 迭代 md5(f + key) enc_time 次，
//!   ts 用服务器 Date 头而不是本地时钟（本地偏差几分钟就会签名失败）。
//! - 每次 getH5PlayV1 都要重新取加密参数：enc_data 与时间绑定，缓存会失效。
//! - 一个 CDN 一条线路组，组内是当前清晰度的一个候选；切清晰度由上层带 qn 重新解析。

use std::collections::BTreeMap;

use async_trait::async_trait;
use omnirec_ipc::QualityInfo;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use url::Url;

use crate::proxy::Purpose;

use super::http;
use super::{
    Codec, PlatformAdapter, PlatformError, PlatformId, RoomInfo, RoomRef, StreamCandidate,
    StreamFormat, StreamGroup, StreamPlan,
};

const ROOM_HOST: &str = "https://www.douyu.com";
const REFERER_HOME: &str = "https://www.douyu.com/";
const ENC_API: &str = "https://www.douyu.com/wgapi/livenc/liveweb/websec/getEncryption";
const PLAY_API: &str = "https://www.douyu.com/lapi/live/getH5PlayV1";
/// 斗鱼加密参数里的迭代次数上限：线上通常只有 1~10，异常响应返回超大值
/// 时直接拒绝，避免在 Tokio 工作线程上无上限做 MD5 空转。
const MAX_ENC_TIME: u32 = 128;

pub struct DouyuAdapter {
    /// 设备号：斗鱼按 did 认设备，必须固定（见 docs/06 §5）。
    did: String,
}

impl DouyuAdapter {
    pub fn new() -> Self {
        Self { did: device_id() }
    }

    #[cfg(test)]
    pub fn device_id(&self) -> &str {
        &self.did
    }

    fn referer(room_key: &str) -> String {
        format!("{ROOM_HOST}/{room_key}")
    }
}

impl Default for DouyuAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// 用机器名派生一个稳定的 32 位十六进制 did。
///
/// 斗鱼把 did 当设备指纹：每次重启都换等于换设备，会让登录态与匿名流频繁失效。
/// macOS GUI 启动时常不带 HOSTNAME 环境变量，因此回退到 `libc::gethostname` / `USER`。
fn device_id() -> String {
    let seed = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(system_hostname)
        .or_else(|| std::env::var("USER").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_default();
    let material = format!("omnirec/douyu/{seed}");
    md5::compute(material.as_bytes())
        .0
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn system_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: buffer is valid writable memory of length buf.len().
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn room_info_from_betard(data: BetardRoom, room_key: &str) -> Result<RoomInfo, PlatformError> {
    let title_field_present = data.room_name.is_some();
    let raw_title = data.room_name.unwrap_or_default();
    if data.show_status == 0 && raw_title.is_empty() {
        return Err(PlatformError::RoomNotFound(format!("斗鱼房间 {room_key}")));
    }

    let host_name = if !data.owner_name.is_empty() {
        data.owner_name.clone()
    } else if !data.nickname.is_empty() {
        data.nickname.clone()
    } else {
        format!("主播 {}", data.room_id)
    };
    let room_name = decode_html_entities(&raw_title);
    let title_text = !room_name.trim().is_empty();
    // 明确空只认原始字符串字段存在且为空白；&nbsp; 等转义后为空、占位、
    // 缺失/null 都不是平台明确给出的空标题。
    let explicit_empty = title_field_present && raw_title.trim().is_empty();
    let mut extra = json!({
        "roomId": data.room_id,
        "showStatus": data.show_status,
        "videoLoop": data.video_loop,
    });
    crate::scene::mark_title_from_response(&mut extra, title_field_present && title_text);
    crate::scene::mark_title_explicit_empty(&mut extra, explicit_empty);

    Ok(RoomInfo {
        host_name,
        room_name,
        avatar_url: data
            .owner_avatar
            .or_else(|| data.avatar.and_then(|avatar| avatar.big)),
        cover_url: data.room_pic,
        area_name: data.second_lvl_name,
        // videoLoop=1 是轮播录像，不能当直播，否则会 7×24 一直录。
        is_live: data.show_status == 1 && data.video_loop == 0,
        started_at: None,
        online: None,
        // 别名房间（/xxkk）也要归一到真实数字房间号：监控用别名查状态，
        // 导入关注拿到的却是数字 room_id，没有稳定 ID 会留下两条重复记录。
        stable_id: Some(data.room_id.to_string()),
        extra,
    })
}

/// 取流 did 的纯决策：仅登录态（`is_ok`）才读 Cookie 的 `dy_did`，过期态回落匿名派生值。
fn effective_did_for(fallback: &str, logged_in: bool, cookie: Option<&str>) -> String {
    if !logged_in {
        return fallback.to_string();
    }
    cookie
        .and_then(|cookie| crate::credential::value(cookie, "dy_did").map(str::to_owned))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// 若已登录 Cookie 自带 `dy_did`，取流签名优先对齐 Cookie 中的 `dy_did`，否则回落本机派生值。
/// 过期态绝不能拿旧 Cookie 的 `dy_did`，否则会与匿名降档后的请求身份不一致。
fn effective_did(fallback: &str) -> String {
    if !crate::credential::is_ok("douyu") {
        return effective_did_for(fallback, false, None);
    }
    let cookie = crate::credential::get("douyu");
    effective_did_for(fallback, true, cookie.as_deref())
}

/// 候选流请求头统一使用调用方解析出的 `did`（与签名、加密接口同一份）。
fn candidate_headers(referer: &str, did: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Referer".to_string(), referer.to_string()),
        ("Origin".to_string(), ROOM_HOST.to_string()),
        ("User-Agent".to_string(), http::USER_AGENT.to_string()),
        ("Cookie".to_string(), format!("dy_did={did}")),
    ])
}

/// 斗鱼标题里会出现 &amp;、&nbsp; 等 HTML 实体；单房与关注列表必须共用同一解码规则。
pub(super) fn decode_html_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|dec| dec.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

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

#[derive(Debug, Deserialize)]
struct Betard {
    #[serde(default)]
    room: Option<BetardRoom>,
}

#[derive(Debug, Deserialize)]
struct BetardRoom {
    #[serde(default)]
    room_id: i64,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    room_name: Option<String>,
    #[serde(default)]
    owner_name: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    show_status: i64,
    #[serde(default, rename = "videoLoop")]
    video_loop: i64,
    #[serde(default)]
    second_lvl_name: Option<String>,
    #[serde(default)]
    room_pic: Option<String>,
    #[serde(default)]
    owner_avatar: Option<String>,
    #[serde(default)]
    avatar: Option<Avatar>,
}

#[derive(Debug, Deserialize)]
struct Avatar {
    #[serde(default)]
    big: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EncResponse {
    #[serde(default)]
    error: i64,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    data: Option<EncData>,
}

#[derive(Debug, Deserialize)]
struct EncData {
    #[serde(default)]
    key: String,
    #[serde(default)]
    rand_str: String,
    #[serde(default)]
    enc_time: u32,
    #[serde(default)]
    enc_data: String,
    #[serde(default)]
    is_special: i64,
}

#[derive(Debug, Deserialize)]
struct PlayResponse {
    #[serde(default)]
    error: i64,
    #[serde(default)]
    msg: String,
    #[serde(default, deserialize_with = "deserialize_play_data")]
    data: Option<PlayData>,
}

// 斗鱼在失败时也会返回 data: ""。保留外层错误码和提示供限流、下播判断，
// 不能把空串当成有播放地址的正常响应，也不能忽略其他畸形数据。
fn deserialize_play_data<'de, D>(deserializer: D) -> Result<Option<PlayData>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) if s.is_empty() => Ok(None),
        value @ serde_json::Value::Object(_) => {
            // 区分响应明确给出的空地址和反序列化默认值。缺字段或部分地址不属于未就绪。
            let empty = value.get("videoLoop").and_then(|v| v.as_i64()) == Some(0)
                && ["rtmp_url", "rtmp_live"]
                    .iter()
                    .all(|k| value.get(k).and_then(|v| v.as_str()) == Some(""));
            let mut data: PlayData =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            data.explicitly_empty = empty;
            Ok(Some(data))
        }
        _ => Err(serde::de::Error::custom("invalid Douyu play data")),
    }
}

#[derive(Debug, Deserialize, Clone)]
struct PlayData {
    #[serde(skip)]
    explicitly_empty: bool,
    #[serde(default)]
    rtmp_url: String,
    #[serde(default)]
    rtmp_live: String,
    /// 平台实际给的档位（请求原画也可能被降级）
    #[serde(default)]
    rate: i64,
    #[serde(default)]
    rtmp_cdn: String,
    #[serde(default, rename = "videoLoop")]
    video_loop: i64,
    /// 斗鱼推流状态：0 表示房间元数据虽显示在播但实际无推流，CDN 会返回 404。
    #[serde(default, rename = "streamStatus")]
    stream_status: Option<i64>,
    #[serde(default)]
    multirates: Vec<MultiRate>,
    #[serde(default, rename = "cdnsWithName")]
    cdns_with_name: Vec<CdnEntry>,
}

#[derive(Debug, Deserialize, Clone)]
struct MultiRate {
    #[serde(default)]
    name: String,
    #[serde(default)]
    rate: i64,
    #[serde(default)]
    bit: i64,
}

#[derive(Debug, Deserialize, Clone)]
struct CdnEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    cdn: String,
}

#[async_trait]
impl PlatformAdapter for DouyuAdapter {
    fn id(&self) -> PlatformId {
        "douyu"
    }

    fn matches(&self, url: &Url) -> bool {
        url.host_str()
            .map(|host| host == "douyu.com" || host.ends_with(".douyu.com"))
            .unwrap_or(false)
    }

    fn resolve(&self, input: &str) -> Option<RoomRef> {
        let key = extract_room_key(input)?;
        Some(RoomRef {
            platform: self.id().to_string(),
            canonical_url: format!("{ROOM_HOST}/{key}"),
            room_key: key,
            input: input.to_string(),
        })
    }

    async fn room_info(&self, room: &RoomRef) -> Result<RoomInfo, PlatformError> {
        let room_key = self.real_room_key(&room.room_key, Purpose::Room).await?;
        let referer = Self::referer(&room_key);
        let url = format!("{ROOM_HOST}/betard/{room_key}");
        // 不存在的房间返回的是 HTML 错误页，所以先取文本再解析。
        let (body, _) = http::get_text("douyu", Purpose::Room, &url, &referer, &[]).await?;
        let betard: Betard = serde_json::from_str(&body)
            .map_err(|_| PlatformError::RoomNotFound(format!("斗鱼房间 {room_key}")))?;
        let data = betard
            .room
            .ok_or_else(|| PlatformError::RoomNotFound(format!("斗鱼房间 {room_key}")))?;
        room_info_from_betard(data, &room_key)
    }

    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError> {
        let room_key = self.real_room_key(&room.room_key, Purpose::Stream).await?;
        let referer = Self::referer(&room_key);
        let rate = rate_for_qn(qn);
        let recording = crate::platform::recording_selection();
        let did = effective_did(&self.did);

        let enc = fetch_encryption(Purpose::Stream, &did, &referer).await?;
        let ts = enc.date.unwrap_or_else(crate::clock::now_secs);
        let enc_data = enc.data.ok_or_else(|| PlatformError::Upstream {
            code: enc.error,
            message: non_empty(&enc.msg, "拿不到斗鱼加密参数"),
        })?;
        if enc.error != 0 {
            return Err(PlatformError::Upstream {
                code: enc.error,
                message: non_empty(&enc.msg, "斗鱼加密接口报错"),
            });
        }
        let auth = sign_auth(
            &enc_data.rand_str,
            &enc_data.key,
            enc_data.enc_time,
            enc_data.is_special,
            &room_key,
            ts,
        )?;

        let first = request_play(
            Purpose::Stream,
            &room_key,
            &referer,
            &did,
            &enc_data.enc_data,
            ts,
            &auth,
            "",
            rate,
        )
        .await?;

        if first.error != 0 {
            return Err(map_play_error(first.error, &first.msg));
        }
        let data = first.data.ok_or_else(|| PlatformError::Upstream {
            code: first.error,
            message: non_empty(&first.msg, "斗鱼取流返回空数据"),
        })?;
        // 只有上层刚确认真直播的新场才消费这类结果。非零错误与限制提示不加试。
        if data.explicitly_empty && matches!(first.msg.trim(), "" | "ok" | "OK" | "success") {
            return Err(PlatformError::StreamNotReady(
                "斗鱼本场暂未生成播放地址".into(),
            ));
        }
        if data.video_loop != 0 || data.rtmp_url.is_empty() || data.rtmp_live.is_empty() {
            return Err(PlatformError::NotLive);
        }

        // 线路：响应里的 cdnsWithName 就是可用 CDN 列表，首条通常就是刚才拿到的。
        // 按平台 CDN 标识去重；同名不同 CDN 仍保留为独立线路组。
        let mut lines: Vec<(String, String)> = Vec::new();
        for entry in &data.cdns_with_name {
            if entry.cdn.is_empty() || lines.iter().any(|(cdn, _)| cdn == &entry.cdn) {
                continue;
            }
            lines.push((entry.cdn.clone(), label(&entry.name, &entry.cdn)));
        }
        if !lines.iter().any(|(cdn, _)| cdn == &data.rtmp_cdn) && !data.rtmp_cdn.is_empty() {
            lines.insert(0, (data.rtmp_cdn.clone(), label("", &data.rtmp_cdn)));
        }

        // 每条线路实际返回的 rate 决定本轮真实授予。短期的权限上限证据由 broker
        // 按房间场次、权限代次与出口合并，并在计划返回（含缓存命中）时统一应用；
        // 这里保留平台原始的 multirates 清单，不把单次响应固化成菜单状态。
        let line_total = lines.len();
        let mut saw_stream_offline = data.stream_status == Some(0);
        let mut groups: Vec<StreamGroup> = Vec::new();
        for (cdn, line_name) in lines {
            let payload = if cdn == data.rtmp_cdn {
                data.clone()
            } else {
                let fetched = request_play(
                    Purpose::Stream,
                    &room_key,
                    &referer,
                    &did,
                    &enc_data.enc_data,
                    ts,
                    &auth,
                    &cdn,
                    rate,
                )
                .await;
                if recording {
                    match &fetched {
                        Err(err) if err.prevents_alternate() => {
                            return Err(fetched.err().expect("已确认平台拒绝"))
                        }
                        Ok(reply) if reply.error != 0 => {
                            let err = map_play_error(reply.error, &reply.msg);
                            if err.prevents_alternate() {
                                return Err(err);
                            }
                        }
                        _ => {}
                    }
                }
                match alternate_play(fetched) {
                    Some(play) => play,
                    None => continue,
                }
            };
            if !play_line_active(&payload) {
                saw_stream_offline = true;
                continue;
            }

            let Some(url) = join_url(&payload.rtmp_url, &payload.rtmp_live) else {
                continue;
            };
            let rate_name =
                candidate_rate_name(&payload.multirates, &data.multirates, payload.rate);
            let bit = candidate_rate_bit(&payload.multirates, &data.multirates, payload.rate);

            let headers = candidate_headers(&referer, &did);
            let target_rate = select_multirate_for_qn(&data.multirates, qn, recording)
                .map(|item| item.rate)
                .unwrap_or(rate);
            let actual_cdn = if payload.rtmp_cdn.trim().is_empty() {
                cdn.clone()
            } else {
                payload.rtmp_cdn.clone()
            };
            if groups.iter().any(|group| {
                group
                    .candidates
                    .first()
                    .and_then(|candidate| candidate.attrs.get("cdn"))
                    .is_some_and(|existing| existing == &actual_cdn)
            }) {
                continue;
            }

            let mut attrs = BTreeMap::new();
            attrs.insert("rate".to_string(), payload.rate.to_string());
            attrs.insert("requestedRate".to_string(), rate.to_string());
            attrs.insert("targetRate".to_string(), target_rate.to_string());
            attrs.insert("qn".to_string(), qn_for_rate(payload.rate).to_string());
            attrs.insert("cdn".to_string(), actual_cdn.clone());
            attrs.insert("bit".to_string(), bit.to_string());
            attrs.insert("label".to_string(), rate_name.clone());
            attrs.insert("lineTotal".to_string(), line_total.to_string());
            attrs.insert(
                "bitrateKbps".to_string(),
                effective_rate_bit(payload.rate, bit).to_string(),
            );

            let candidate = StreamCandidate {
                id: format!("{}-{}-{}", payload.rate, actual_cdn, "flv"),
                name: format!("{rate_name} · FLV · H.264"),
                weight: rate_rank_key(payload.rate, bit).0 as f64,
                format: StreamFormat::Flv,
                codec: Some(Codec::H264),
                width: None,
                height: None,
                fps: None,
                bitrate_kbps: (bit > 0).then_some(bit as u32),
                url: Some(url),
                headers,
                attrs,
            };

            groups.push(StreamGroup {
                name: line_name,
                priority: groups.len() as u32,
                candidates: vec![candidate],
            });
        }

        if groups.is_empty() {
            return Err(empty_line_error(saw_stream_offline));
        }

        let qualities = quality_infos_from_multirates(&data.multirates);
        Ok(StreamPlan { groups, qualities })
    }
}

fn play_line_active(payload: &PlayData) -> bool {
    payload.stream_status != Some(0)
}

fn empty_line_error(saw_stream_offline: bool) -> PlatformError {
    if saw_stream_offline {
        PlatformError::StreamNotReady("斗鱼显示在播但暂无推流".into())
    } else {
        PlatformError::Parse("斗鱼没有可用线路".into())
    }
}

struct EncFetched {
    error: i64,
    msg: String,
    data: Option<EncData>,
    date: Option<i64>,
}

async fn fetch_encryption(
    purpose: Purpose,
    did: &str,
    referer: &str,
) -> Result<EncFetched, PlatformError> {
    let url = format!("{ENC_API}?did={did}");
    let fetched: http::Fetched<EncResponse> =
        http::get_json_with_date("douyu", purpose, &url, referer, &[]).await?;
    Ok(EncFetched {
        error: fetched.data.error,
        msg: fetched.data.msg,
        data: fetched.data.data,
        date: fetched.date,
    })
}

struct PlayFetched {
    error: i64,
    msg: String,
    data: Option<PlayData>,
}

fn alternate_play(response: Result<PlayFetched, PlatformError>) -> Option<PlayData> {
    let response = response.ok()?;
    (response.error == 0).then_some(response.data).flatten()
}

#[allow(clippy::too_many_arguments)]
async fn request_play(
    purpose: Purpose,
    room_key: &str,
    referer: &str,
    did: &str,
    enc_data: &str,
    ts: i64,
    auth: &str,
    cdn: &str,
    rate: i64,
) -> Result<PlayFetched, PlatformError> {
    let url = format!("{PLAY_API}/{room_key}");
    let form = vec![
        ("enc_data", enc_data.to_string()),
        ("tt", ts.to_string()),
        ("did", did.to_string()),
        ("auth", auth.to_string()),
        ("cdn", cdn.to_string()),
        ("rate", rate.to_string()),
        ("hevc", "0".to_string()),
        ("fa", "0".to_string()),
        ("ive", "0".to_string()),
    ];
    let fetched: http::Fetched<PlayResponse> =
        http::post_form_json("douyu", purpose, &url, referer, Some(ROOM_HOST), &form, &[]).await?;
    Ok(PlayFetched {
        error: fetched.data.error,
        msg: fetched.data.msg,
        data: fetched.data.data,
    })
}

/// 斗鱼签名：f 迭代 md5(f + key) enc_time 次，再拼 key 与（rid + ts）后缀求 md5。
fn sign_auth(
    rand_str: &str,
    key: &str,
    enc_time: u32,
    is_special: i64,
    room_key: &str,
    ts: i64,
) -> Result<String, PlatformError> {
    if enc_time > MAX_ENC_TIME {
        return Err(PlatformError::Parse(format!(
            "斗鱼加密参数 enc_time={enc_time} 超过安全上限 {MAX_ENC_TIME}"
        )));
    }
    let mut f = rand_str.to_string();
    for _ in 0..enc_time {
        f = md5_hex(&format!("{f}{key}"));
    }
    let suffix = if is_special == 1 {
        String::new()
    } else {
        format!("{room_key}{ts}")
    };
    Ok(md5_hex(&format!("{f}{key}{suffix}")))
}

fn md5_hex(value: &str) -> String {
    md5::compute(value.as_bytes())
        .0
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// qn 是跨平台统一的「期望画质」；斗鱼这里映射到 rate。
/// rate2=高清、rate3=超清、rate4=蓝光4M、rate8=蓝光8M。
/// 平台新增的其它 rate 用 1000+rate 作为稳定 qn，保证每个档位都能单独选择。
pub fn rate_for_qn(qn: u32) -> i64 {
    match qn {
        0 | 10000 | 40000 => 0,
        400 => 4,
        401 => 8,
        250 => 3,
        150 => 2,
        80 => 1,
        1000..=9999 => (qn - 1000) as i64,
        _ => 0,
    }
}

/// 平台实际返回的 rate 反推成统一 qn，供 UI 显示「已降级」。
/// rate4/8 分别是蓝光4M/蓝光8M，不能合并。
pub fn qn_for_rate(rate: i64) -> u32 {
    match rate {
        0 => 10000,
        1 => 80,
        2 => 150,
        3 => 250,
        4 => 400,
        8 => 401,
        value if (1..=8999).contains(&value) => 1000 + value as u32,
        _ => 0,
    }
}

/// 已知档位的稳定优先级（仅用于真实码率并列时兜底，避免未知 rate 的 1000+rate 排到蓝光前）。
fn known_rate_priority(rate: i64) -> u8 {
    match rate {
        0 => 6,
        8 => 5,
        4 => 4,
        3 => 3,
        2 => 2,
        1 => 1,
        _ => 0,
    }
}

fn effective_rate_bit(rate: i64, bit: i64) -> i64 {
    if bit > 0 {
        return bit;
    }
    match rate {
        0 => i64::MAX / 2,
        8 => 8000,
        4 => 4000,
        3 => 3000,
        2 => 2000,
        1 => 1000,
        _ => 0,
    }
}

/// 平台真实排档依据：优先有效码率，码率不明时用已知 rate 表；未知 rate 不靠编号冒充高档。
fn rate_rank_key(rate: i64, bit: i64) -> (i64, u8) {
    (effective_rate_bit(rate, bit), known_rate_priority(rate))
}

/// 斗鱼短期权限证据只比较明确档位；原画恒为最高档，其他按有效码率与已知顺序比较。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DouyuTierRank(i64, u8);

fn evidence_tier_rank(rate: i64, bit: i64) -> DouyuTierRank {
    if rate == 0 {
        return DouyuTierRank(i64::MAX, u8::MAX);
    }
    let (bit, priority) = rate_rank_key(rate, bit);
    DouyuTierRank(bit, priority)
}

/// 同一房间、场次、权限状态与出口下观察到的短期上限。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DouyuQualityEvidence {
    cap: DouyuTierRank,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DouyuPlanObservation {
    requested: DouyuTierRank,
    granted: DouyuTierRank,
    returned_lines: usize,
    total_lines: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DouyuEvidenceDecision {
    Keep,
    Update(DouyuQualityEvidence),
    Clear,
}

/// 从计划里的实际线路候选提取本轮请求与授予档位；只认已返回地址的线路。
pub(crate) fn plan_observation(qn: u32, plan: &StreamPlan) -> Option<DouyuPlanObservation> {
    let requested = requested_tier_rank(qn, &plan.qualities)?;
    let mut granted: Option<DouyuTierRank> = None;
    let mut returned_lines = 0usize;
    let mut declared_total = 0usize;
    for group in &plan.groups {
        let mut line_rank: Option<DouyuTierRank> = None;
        for candidate in &group.candidates {
            if let Some(total) = candidate
                .attrs
                .get("lineTotal")
                .and_then(|value| value.parse::<usize>().ok())
            {
                declared_total = declared_total.max(total);
            }
            // 空地址候选不是本轮实际可授予线路，不能参与上限判断。
            if !candidate
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
            {
                continue;
            }
            let Some(rate) = candidate
                .attrs
                .get("rate")
                .and_then(|value| value.parse::<i64>().ok())
            else {
                continue;
            };
            let bit = candidate
                .attrs
                .get("bit")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let rank = evidence_tier_rank(rate, bit);
            line_rank = Some(line_rank.map_or(rank, |current| current.max(rank)));
        }
        if let Some(rank) = line_rank {
            returned_lines += 1;
            granted = Some(granted.map_or(rank, |current| current.max(rank)));
        }
    }
    let granted = granted?;
    Some(DouyuPlanObservation {
        requested,
        granted,
        returned_lines,
        total_lines: declared_total.max(returned_lines),
    })
}

fn requested_tier_rank(qn: u32, qualities: &[QualityInfo]) -> Option<DouyuTierRank> {
    let rate = rate_for_qn(qn);
    if !matches!(qn, 0 | 10_000 | 40_000) && rate == 0 && !(1_000..=9_999).contains(&qn) {
        return None;
    }
    let target_qn = qn_for_rate(rate);
    if let Some(quality) = qualities.iter().find(|quality| quality.qn == target_qn) {
        let bit = quality.rank_kbps.map(i64::from).unwrap_or(0);
        return Some(evidence_tier_rank(rate, bit));
    }
    matches!(rate, 0 | 1 | 2 | 3 | 4 | 8).then(|| evidence_tier_rank(rate, 0))
}

/// 低档成功只保留原上限；只有新鲜的高档成功才提高/解除限制。
pub(crate) fn update_quality_evidence(
    existing: Option<&DouyuQualityEvidence>,
    observation: &DouyuPlanObservation,
) -> DouyuEvidenceDecision {
    if observation.requested > observation.granted {
        // 单条线路回退或部分线路未返回地址，不能证明全线路受限；但实际授予若
        // 已高于旧上限，仍是可立即采信的高档成功证据。
        if observation.returned_lines < 2 || observation.returned_lines != observation.total_lines {
            let Some(old) = existing else {
                return DouyuEvidenceDecision::Keep;
            };
            return if observation.granted > old.cap {
                if observation.granted >= evidence_tier_rank(0, 0) {
                    DouyuEvidenceDecision::Clear
                } else {
                    DouyuEvidenceDecision::Update(DouyuQualityEvidence {
                        cap: observation.granted,
                    })
                }
            } else {
                DouyuEvidenceDecision::Keep
            };
        }
        return DouyuEvidenceDecision::Update(DouyuQualityEvidence {
            cap: observation.granted,
        });
    }
    let Some(old) = existing else {
        return DouyuEvidenceDecision::Keep;
    };
    if observation.granted > old.cap {
        if observation.granted >= evidence_tier_rank(0, 0) {
            return DouyuEvidenceDecision::Clear;
        }
        return DouyuEvidenceDecision::Update(DouyuQualityEvidence {
            cap: observation.granted,
        });
    }
    DouyuEvidenceDecision::Keep
}

/// 菜单可用性始终由当前证据重算；证据过期或清除后恢复平台清单原状。
pub(crate) fn apply_quality_evidence(
    qualities: &mut [QualityInfo],
    evidence: Option<&DouyuQualityEvidence>,
) {
    for quality in qualities {
        let rank = evidence_tier_rank(
            rate_for_qn(quality.qn),
            quality.rank_kbps.map(i64::from).unwrap_or(0),
        );
        let available = evidence.is_none_or(|evidence| rank <= evidence.cap);
        quality.available = available;
        quality.unavailable_reason = if available {
            None
        } else {
            Some("unavailable".to_string())
        };
    }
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

const UNKNOWN_QUALITY_LABEL: &str = "画质待确认";

fn multirate_name(multirates: &[MultiRate], rate: i64) -> Option<&str> {
    multirates
        .iter()
        .filter(|item| item.rate == rate)
        .find_map(|item| {
            let name = item.name.trim();
            (!name.is_empty()).then_some(name)
        })
}

/// 候选优先使用该线路自身 multirates 名称；缺失时回看同场响应清单的同一 rate，
/// 仍缺失则给中性文案，不把内部 rate 编号直接显示给用户。
fn candidate_rate_name(own: &[MultiRate], shared: &[MultiRate], rate: i64) -> String {
    multirate_name(own, rate)
        .or_else(|| multirate_name(shared, rate))
        .unwrap_or(UNKNOWN_QUALITY_LABEL)
        .to_string()
}

fn candidate_rate_bit(own: &[MultiRate], shared: &[MultiRate], rate: i64) -> i64 {
    if let Some(item) = own.iter().find(|item| item.rate == rate) {
        return item.bit;
    }
    shared
        .iter()
        .find(|item| item.rate == rate)
        .map(|item| item.bit)
        .unwrap_or(0)
}

fn quality_hint(label: &str, bit_kbps: Option<u32>) -> Option<String> {
    let lower = label.to_ascii_lowercase();
    let mut parts = Vec::new();
    if !lower.contains("h.264") && !lower.contains("h264") && !lower.contains("avc") {
        parts.push("H.264".to_string());
    }
    if let Some(bit) = bit_kbps {
        let bitrate = format!("{bit} kbps");
        if !lower.contains(&bitrate) {
            parts.push(bitrate);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// 从 multirates 构造原始画质菜单：原画恒置顶，其余按真实码率降序。
/// 可用性由 broker 合并短期证据后重算，避免把单次响应固化进缓存计划。
fn quality_infos_from_multirates(multirates: &[MultiRate]) -> Vec<QualityInfo> {
    let mut quality_map: BTreeMap<u32, (i64, QualityInfo)> = BTreeMap::new();
    for item in multirates {
        let qn = qn_for_rate(item.rate);
        if qn == 0 {
            continue;
        }
        let label = match multirate_name(multirates, item.rate) {
            Some(name) => name.to_string(),
            None => UNKNOWN_QUALITY_LABEL.to_string(),
        };
        let rank_kbps = u32::try_from(item.bit).ok().filter(|bit| *bit > 0);
        let info = QualityInfo {
            qn,
            short_label: Some(short_quality_label(&label)),
            hint: quality_hint(&label, rank_kbps),
            label,
            available: true,
            codec: Some("h264".into()),
            codecs: vec!["h264".into()],
            unavailable_reason: None,
            rank_kbps,
        };
        match quality_map.get(&qn) {
            Some((bit, _)) if *bit >= item.bit => {}
            _ => {
                quality_map.insert(qn, (item.bit, info));
            }
        }
    }
    let mut ranked: Vec<(i64, QualityInfo)> = quality_map.into_values().collect();
    // 展示顺序：原画 (rate=0) 恒置顶，其余按有效码率与平台真实顺序排；
    // 码率不明时使用已知档位表，未知 rate 的 1000+rate 不得冒充高档。
    ranked.sort_by(|(a_bit, a), (b_bit, b)| {
        let a_rate = rate_for_qn(a.qn);
        let b_rate = rate_for_qn(b.qn);
        let a_rank = rate_rank_key(a_rate, *a_bit);
        let b_rank = rate_rank_key(b_rate, *b_bit);
        (b_rate == 0)
            .cmp(&(a_rate == 0))
            .then_with(|| b_rank.cmp(&a_rank))
            .then_with(|| b.qn.cmp(&a.qn))
    });
    ranked.into_iter().map(|(_, quality)| quality).collect()
}

/// 按平台真实顺序选一个档位：最高可用按有效码率/已知顺序，明确目标先精确命中，
/// 录制策略缺失时先低档后最低高档（D1）。平台排档与候选属性共用同一顺序。
fn select_multirate_for_qn(
    multirates: &[MultiRate],
    qn: u32,
    recording: bool,
) -> Option<&MultiRate> {
    let candidates: Vec<&MultiRate> = multirates
        .iter()
        .filter(|item| qn_for_rate(item.rate) != 0)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if qn == 0 || qn == 40_000 {
        return candidates
            .iter()
            .copied()
            .max_by_key(|item| rate_rank_key(item.rate, item.bit));
    }
    if let Some(exact) = candidates
        .iter()
        .copied()
        .find(|item| qn_for_rate(item.rate) == qn)
    {
        return Some(exact);
    }
    if !recording {
        return candidates
            .iter()
            .copied()
            .min_by_key(|item| qn_for_rate(item.rate).abs_diff(qn));
    }
    let target_rate = rate_for_qn(qn);
    let target_bit = if (1000..10_000).contains(&qn) {
        qn - 1000
    } else {
        match target_rate {
            0 => 0,
            8 => 8000,
            4 => 4000,
            3 => 3000,
            2 => 2000,
            1 => 1000,
            _ => 0,
        }
    };
    let target_key = rate_rank_key(target_rate, i64::from(target_bit));
    let lower = candidates
        .iter()
        .copied()
        .filter(|item| rate_rank_key(item.rate, item.bit) < target_key)
        .max_by_key(|item| rate_rank_key(item.rate, item.bit));
    lower.or_else(|| {
        candidates
            .iter()
            .copied()
            .filter(|item| rate_rank_key(item.rate, item.bit) > target_key)
            .min_by_key(|item| rate_rank_key(item.rate, item.bit))
    })
}

fn map_play_error(code: i64, message: &str) -> PlatformError {
    if message.contains("未开播") || message.contains("下播") || message.contains("no live") {
        PlatformError::NotLive
    } else {
        PlatformError::Upstream {
            code,
            message: non_empty(message, "斗鱼取流失败"),
        }
    }
}

fn non_empty(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

fn label(name: &str, cdn: &str) -> String {
    if name.trim().is_empty() {
        if cdn.is_empty() {
            "默认线路".to_string()
        } else {
            cdn.to_string()
        }
    } else {
        name.to_string()
    }
}

fn join_url(base: &str, live: &str) -> Option<String> {
    if base.is_empty() || live.is_empty() {
        return None;
    }
    Some(format!("{}/{live}", base.trim_end_matches('/')))
}

fn extract_room_key(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 显式前缀：douyu:9999
    if let Some(rest) = trimmed.strip_prefix("douyu:") {
        let rest = rest.trim();
        return is_room_token(rest).then(|| rest.to_string());
    }
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }

    let url = Url::parse(trimmed).ok()?;
    if !(url.host_str()? == "douyu.com" || url.host_str()?.ends_with(".douyu.com")) {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    // 赛事专题页：https://www.douyu.com/topic/<name>?rid=<digits>
    if segments.first() == Some(&"topic") {
        let rid = url
            .query_pairs()
            .find_map(|(key, value)| (key == "rid").then(|| value.into_owned()))?;
        let rid = rid.trim();
        return (!rid.is_empty() && rid.chars().all(|ch| ch.is_ascii_digit()))
            .then(|| rid.to_string());
    }
    let segment = *segments.last()?;
    is_room_token(segment).then(|| segment.to_string())
}

fn is_room_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

impl DouyuAdapter {
    /// 别名房间（/xxkk）要先从房间页抠出真实数字 id。
    async fn real_room_key(&self, key: &str, purpose: Purpose) -> Result<String, PlatformError> {
        if key.chars().all(|ch| ch.is_ascii_digit()) {
            return Ok(key.to_string());
        }
        let url = format!("{ROOM_HOST}/{key}");
        let (body, _) = match http::get_text("douyu", purpose, &url, REFERER_HOME, &[]).await {
            Ok(value) => value,
            // 别名不存在时房间页返回 404；如果原样透传，用户会看到内部 URL 和
            // HTTP 状态码。这里收敛成和「页面里抠不到 room_id」一样的房间不存在。
            Err(err) if missing_alias(&err) => {
                return Err(PlatformError::RoomNotFound(format!("斗鱼房间 {key}")));
            }
            Err(err) => return Err(err),
        };
        extract_room_id(&body).ok_or_else(|| PlatformError::RoomNotFound(format!("斗鱼房间 {key}")))
    }
}

/// 别名房间页 404/410 代表房间不存在，而不是网络故障。
fn missing_alias(err: &PlatformError) -> bool {
    match err {
        PlatformError::Network(message) => {
            message.contains("HTTP 404") || message.contains("HTTP 410")
        }
        _ => false,
    }
}

/// 按 docs/06 §2.1 的五条正则顺序从页面里找 room_id。
fn extract_room_id(body: &str) -> Option<String> {
    const PATTERNS: [&str; 5] = [
        "$ROOM.room_id",
        "room_id =",
        "\"room_id\":",
        // 房间页把配置塞进 JS 字符串时，引号会转义成 \"room_id\":。
        "room_id\\\":",
        "data-onlineid=",
    ];
    for pattern in PATTERNS {
        let Some(index) = body.find(pattern) else {
            continue;
        };
        let rest = &body[index + pattern.len()..];
        let digits: String = rest
            .trim_start_matches([' ', '=', ':', '"', '\''])
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.len() >= 3 {
            return Some(digits);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_room(value: serde_json::Value) -> Result<RoomInfo, PlatformError> {
        let betard: Betard = serde_json::from_value(value).expect("betard fixture");
        room_info_from_betard(betard.room.expect("fixture 应带 room"), "9999")
    }

    #[test]
    fn t02_single_room_decodes_html_and_marks_explicit_empty_source() {
        let live = single_room(serde_json::json!({
            "room": {
                "room_id": 9999,
                "show_status": 1,
                "videoLoop": 0,
                "room_name": "崩铁&amp;原神&nbsp;直播"
            }
        }))
        .unwrap();
        assert_eq!(live.room_name, "崩铁&原神 直播");
        assert_eq!(
            crate::scene::usable_title(&live).as_deref(),
            Some("崩铁&原神 直播")
        );
        assert!(!crate::scene::explicit_empty_title(&live));

        for blank in ["", "   ", "\t\n"] {
            let info = single_room(serde_json::json!({
                "room": {"room_id": 9999, "show_status": 1, "videoLoop": 0, "room_name": blank}
            }))
            .unwrap();
            assert!(crate::scene::explicit_empty_title(&info), "{blank:?}");
            assert!(crate::scene::usable_title(&info).is_none());
        }

        for room in [
            serde_json::json!({"room_id": 9999, "show_status": 1, "videoLoop": 0}),
            serde_json::json!({"room_id": 9999, "show_status": 1, "videoLoop": 0, "room_name": null}),
            serde_json::json!({"room_id": 9999, "show_status": 1, "videoLoop": 0, "room_name": 123}),
            serde_json::json!({"room_id": 9999, "show_status": 1, "videoLoop": 0, "room_name": "-"}),
            serde_json::json!({"room_id": 9999, "show_status": 1, "videoLoop": 0, "room_name": "&nbsp;"}),
        ] {
            let info = single_room(serde_json::json!({ "room": room })).unwrap();
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "缺失/null/非字符串/占位/转义空白都不是原始明确空白: {:?}",
                info.room_name
            );
            assert!(crate::scene::usable_title(&info).is_none());
        }

        let offline = single_room(serde_json::json!({
            "room": {"room_id": 9999, "show_status": 0, "videoLoop": 0, "room_name": "   "}
        }))
        .unwrap();
        assert!(!crate::scene::explicit_empty_title(&offline));

        let looped = single_room(serde_json::json!({
            "room": {"room_id": 9999, "show_status": 1, "videoLoop": 1, "room_name": "轮播"}
        }))
        .unwrap();
        assert!(!looped.is_live);
        assert!(crate::scene::usable_title(&looped).is_none());
    }

    #[test]
    fn empty_room_without_status_or_title_is_not_found_like_before() {
        let err = single_room(serde_json::json!({
            "room": {"room_id": 9999, "show_status": 0, "videoLoop": 0, "room_name": ""}
        }))
        .expect_err("空房名且未开播仍应判不存在");
        assert!(matches!(err, PlatformError::RoomNotFound(_)));
    }

    #[test]
    fn address_readiness_requires_both_explicitly_empty_fields_and_non_replay() {
        for (data, expected) in [
            (r#"{"rtmp_url":"","rtmp_live":"","videoLoop":0}"#, true),
            (r#"{"rtmp_url":"","rtmp_live":""}"#, false),
            (r#"{"rtmp_url":"","videoLoop":0}"#, false),
            (
                r#"{"rtmp_url":"https://example.org","rtmp_live":"","videoLoop":0}"#,
                false,
            ),
            (r#"{"rtmp_url":"","rtmp_live":"","videoLoop":1}"#, false),
        ] {
            let parsed: PlayResponse =
                serde_json::from_str(&format!(r#"{{"error":0,"data":{data}}}"#)).unwrap();
            assert_eq!(parsed.data.unwrap().explicitly_empty, expected);
        }
    }

    #[test]
    fn stream_status_skips_only_explicit_zero() {
        for (raw, expected, active) in [
            (r#"{"error":0,"data":{"streamStatus":0}}"#, Some(0), false),
            (r#"{"error":0,"data":{"streamStatus":1}}"#, Some(1), true),
            (r#"{"error":0,"data":{}}"#, None, true),
        ] {
            let data = serde_json::from_str::<PlayResponse>(raw)
                .unwrap()
                .data
                .unwrap();
            assert_eq!(data.stream_status, expected);
            assert_eq!(play_line_active(&data), active);
        }
        assert!(matches!(
            empty_line_error(true),
            PlatformError::StreamNotReady(_)
        ));
        assert!(matches!(empty_line_error(false), PlatformError::Parse(_)));
    }

    #[test]
    fn empty_play_payload_preserves_platform_errors() {
        for (code, msg) in [(429, "请求频繁"), (403, "访问受限"), (1, "已下播")] {
            let response: PlayResponse =
                serde_json::from_value(serde_json::json!({"error":code,"msg":msg,"data":""}))
                    .unwrap();
            assert!(response.data.is_none());
            let err = map_play_error(response.error, &response.msg);
            if code == 1 {
                assert!(matches!(err, PlatformError::NotLive));
            } else {
                assert!(err.prevents_alternate());
                assert!(
                    matches!(err, PlatformError::Upstream {code: c, message} if c == code && message == msg)
                );
            }
        }
    }

    #[test]
    fn play_payload_accepts_only_objects_or_empty_data() {
        for raw in [r#"{}"#, r#"{"data":null}"#, r#"{"data":""}"#] {
            assert!(serde_json::from_str::<PlayResponse>(raw)
                .unwrap()
                .data
                .is_none());
        }
        let response: PlayResponse = serde_json::from_str(r#"{"data":{"rate":4}}"#).unwrap();
        assert_eq!(response.data.unwrap().rate, 4);
        for raw in [
            r#"{"data":"unexpected"}"#,
            r#"{"data":[]}"#,
            r#"{"data":false}"#,
        ] {
            assert!(serde_json::from_str::<PlayResponse>(raw).is_err());
        }
    }

    #[test]
    fn resolves_room_ids_and_urls() {
        let adapter = DouyuAdapter::new();
        assert_eq!(adapter.resolve("9999").unwrap().room_key, "9999");
        assert_eq!(adapter.resolve("douyu:288016").unwrap().room_key, "288016");
        assert_eq!(
            adapter
                .resolve("https://www.douyu.com/9999?dyshid=abc")
                .unwrap()
                .room_key,
            "9999"
        );
        assert_eq!(
            adapter
                .resolve("https://www.douyu.com/xxkk")
                .unwrap()
                .room_key,
            "xxkk"
        );
        assert!(adapter.resolve("https://www.huya.com/660000").is_none());
        assert!(adapter
            .resolve("https://live.bilibili.com/545068")
            .is_none());
        assert_eq!(
            adapter
                .resolve("https://www.douyu.com/topic/lpl?rid=288016&dyshid=x")
                .unwrap()
                .room_key,
            "288016"
        );
        assert!(adapter.resolve("https://www.douyu.com/topic/lpl").is_none());
        assert!(adapter
            .resolve("https://www.douyu.com/topic/lpl?rid=abc")
            .is_none());
    }

    #[test]
    fn effective_did_uses_login_only_and_candidate_headers_reuse_same_did() {
        assert_eq!(
            effective_did_for("fallback", true, Some("dy_did=login-did; acf_uid=1")),
            "login-did"
        );
        assert_eq!(
            effective_did_for("fallback", false, Some("dy_did=login-did")),
            "fallback",
            "过期态不能读取旧 Cookie 的 dy_did"
        );
        assert_eq!(
            effective_did_for("fallback", true, Some("dy_did=  ")),
            "fallback"
        );
        let did = effective_did_for("fallback", true, Some("dy_did=login-did"));
        let headers = candidate_headers("https://www.douyu.com/9999", &did);
        assert_eq!(
            headers.get("Cookie").map(String::as_str),
            Some("dy_did=login-did")
        );
        let expired = effective_did_for("fallback", false, Some("dy_did=login-did"));
        let headers = candidate_headers("https://www.douyu.com/9999", &expired);
        assert_eq!(
            headers.get("Cookie").map(String::as_str),
            Some("dy_did=fallback")
        );
    }

    fn test_plan(
        multirates: &[MultiRate],
        line_rates: &[(i64, i64)],
        total_lines: usize,
    ) -> StreamPlan {
        let qualities = quality_infos_from_multirates(multirates);
        let groups = line_rates
            .iter()
            .enumerate()
            .map(|(index, (rate, bit))| {
                let mut attrs = BTreeMap::new();
                attrs.insert("rate".to_string(), rate.to_string());
                attrs.insert("bit".to_string(), bit.to_string());
                attrs.insert(
                    "lineTotal".to_string(),
                    total_lines.max(line_rates.len()).to_string(),
                );
                attrs.insert("qn".to_string(), qn_for_rate(*rate).to_string());
                StreamGroup {
                    name: format!("line{}", index + 1),
                    priority: index as u32,
                    candidates: vec![StreamCandidate {
                        id: format!("{rate}-{index}"),
                        name: "测试候选".into(),
                        weight: *rate as f64,
                        format: StreamFormat::Flv,
                        codec: Some(Codec::H264),
                        width: None,
                        height: None,
                        fps: None,
                        bitrate_kbps: (*bit > 0).then_some(*bit as u32),
                        url: Some(format!("https://cdn.example/{index}.flv")),
                        headers: BTreeMap::new(),
                        attrs,
                    }],
                }
            })
            .collect();
        StreamPlan { groups, qualities }
    }

    fn sample_multirates() -> Vec<MultiRate> {
        vec![
            MultiRate {
                name: "原画2K60".into(),
                rate: 0,
                bit: 0,
            },
            MultiRate {
                name: "蓝光8M".into(),
                rate: 8,
                bit: 8000,
            },
            MultiRate {
                name: "蓝光4M".into(),
                rate: 4,
                bit: 4000,
            },
            MultiRate {
                name: "超清".into(),
                rate: 3,
                bit: 2000,
            },
            MultiRate {
                name: "未知".into(),
                rate: 5,
                bit: 1500,
            },
        ]
    }

    #[test]
    fn multirate_display_keeps_unknown_low_rate_below_bluray_and_fills_quality_contract() {
        let multirates = sample_multirates();
        let qualities = quality_infos_from_multirates(&multirates);
        let rates: Vec<i64> = qualities
            .iter()
            .map(|quality| rate_for_qn(quality.qn))
            .collect();
        assert_eq!(
            rates,
            vec![0, 8, 4, 3, 5],
            "未知低码率 rate=5 不能靠 qn=1005 排到蓝光 8M/4M 上面"
        );
        assert_eq!(qualities[0].qn, 10000);
        assert_eq!(qualities[0].label, "原画2K60");
        assert_eq!(qualities[0].short_label.as_deref(), Some("原画"));
        assert_eq!(qualities[0].hint.as_deref(), Some("H.264"));
        assert_eq!(qualities[0].codec.as_deref(), Some("h264"));
        assert_eq!(qualities[0].codecs, vec!["h264"]);
        assert!(qualities[0].available);
        assert_eq!(qualities[0].unavailable_reason, None);
        assert_eq!(qualities[0].rank_kbps, None);

        let blue8 = qualities
            .iter()
            .find(|quality| rate_for_qn(quality.qn) == 8)
            .unwrap();
        assert_eq!(blue8.label, "蓝光8M");
        assert_eq!(blue8.short_label.as_deref(), Some("蓝光8M"));
        assert_eq!(blue8.hint.as_deref(), Some("H.264 · 8000 kbps"));
        assert_eq!(blue8.rank_kbps, Some(8000));

        let unknown = qualities
            .iter()
            .find(|quality| rate_for_qn(quality.qn) == 5)
            .unwrap();
        assert_eq!(unknown.label, "未知");
        assert_eq!(unknown.rank_kbps, Some(1500));

        // 证据按真实码率比较，未知低码率 rate=5(1500k) 低于 4M，不能靠 qn 大小冒充高档。
        let observation =
            plan_observation(10_000, &test_plan(&multirates, &[(5, 1500), (5, 1500)], 2))
                .expect("观察记录");
        let DouyuEvidenceDecision::Update(evidence) = update_quality_evidence(None, &observation)
        else {
            panic!("两条线路均回退应记录上限");
        };
        let mut capped = qualities;
        apply_quality_evidence(&mut capped, Some(&evidence));
        let available: Vec<i64> = capped
            .iter()
            .filter(|quality| quality.available)
            .map(|quality| rate_for_qn(quality.qn))
            .collect();
        assert!(available.contains(&5));
        assert!(!available.contains(&3));
        assert!(!available.contains(&4));
        assert!(!available.contains(&8));
        assert!(!available.contains(&0));
        let origin = capped.iter().find(|quality| quality.qn == 10_000).unwrap();
        assert_eq!(origin.unavailable_reason.as_deref(), Some("unavailable"));
    }

    #[test]
    fn short_label_drops_tags_but_keeps_bitrate_keywords() {
        assert_eq!(short_quality_label("原画1080P60"), "原画");
        assert_eq!(short_quality_label("蓝光60帧"), "蓝光");
        assert_eq!(short_quality_label("蓝光4M"), "蓝光4M");
        assert_eq!(short_quality_label("蓝光8M"), "蓝光8M");
        assert_eq!(short_quality_label("2K 原画（高帧率）"), "2K 原画");
        assert_eq!(short_quality_label("超清"), "超清");
        assert_eq!(
            quality_hint("蓝光8M H.264", Some(8000)).as_deref(),
            Some("8000 kbps")
        );
    }

    #[test]
    fn candidate_name_prefers_own_multirates_then_shared_and_never_shows_rate_id() {
        let own = vec![MultiRate {
            name: "蓝光4M".into(),
            rate: 4,
            bit: 4000,
        }];
        let shared = vec![MultiRate {
            name: "同场回看4M".into(),
            rate: 4,
            bit: 4000,
        }];
        assert_eq!(
            candidate_rate_name(&own, &shared, 4),
            "蓝光4M",
            "候选自身 multirates 名称优先"
        );
        let unnamed = vec![MultiRate {
            name: "  ".into(),
            rate: 4,
            bit: 4000,
        }];
        assert_eq!(
            candidate_rate_name(&unnamed, &shared, 4),
            "同场回看4M",
            "自身缺名时回看同场 data.multirates 匹配项"
        );
        assert_eq!(candidate_rate_name(&[], &shared, 4), "同场回看4M");
        assert_eq!(candidate_rate_bit(&[], &shared, 4), 4000);
        let missing = candidate_rate_name(&[], &[], 123);
        assert_eq!(missing, "画质待确认");
        assert!(!missing.contains("rate123"));

        let multirates = vec![MultiRate {
            name: "   ".into(),
            rate: 123,
            bit: 1200,
        }];
        let qualities = quality_infos_from_multirates(&multirates);
        assert_eq!(qualities[0].label, "画质待确认");
        assert!(!qualities[0].label.contains("rate123"));
        assert_eq!(qualities[0].rank_kbps, Some(1200));
    }

    #[test]
    fn plan_observation_ignores_empty_address_candidates() {
        let multirates = sample_multirates();
        let mut plan = test_plan(&multirates, &[(4, 4000), (0, 0)], 2);
        plan.groups[0].candidates[0].url = Some("https://cdn.example/0.flv".into());
        plan.groups[1].candidates[0].url = None;
        let observation = plan_observation(10_000, &plan).expect("仍有有效线路");
        assert_eq!(observation.returned_lines, 1);
        assert_eq!(observation.granted, evidence_tier_rank(4, 4000));
        assert_eq!(
            observation.total_lines, 2,
            "其他线路存在但地址为空，不能算作已授予的有效线路"
        );

        let fallback =
            plan_observation(10_000, &test_plan(&multirates, &[(4, 4000), (4, 4000)], 2))
                .expect("双线路回退");
        let DouyuEvidenceDecision::Update(evidence) = update_quality_evidence(None, &fallback)
        else {
            panic!("应建立上限证据");
        };
        assert_eq!(
            update_quality_evidence(Some(&evidence), &observation),
            DouyuEvidenceDecision::Keep,
            "空地址线路不能解除旧上限，也不能作为高档成功证据"
        );

        let mut empty = test_plan(&multirates, &[(4, 4000), (0, 0)], 2);
        empty.groups[0].candidates[0].url = None;
        empty.groups[1].candidates[0].url = Some("   ".into());
        assert!(
            plan_observation(10_000, &empty).is_none(),
            "全部候选地址为空时不能产生观察结果"
        );
    }

    #[test]
    fn highest_available_picks_8m_over_new_1_5m_by_platform_rank() {
        let multirates = sample_multirates();
        let with_origin = select_multirate_for_qn(&multirates, 40_000, true).expect("最高可用");
        assert_eq!(with_origin.rate, 0, "原画可用时最高可用仍选原画");
        let picked = select_multirate_for_qn(&multirates[1..], 40_000, true).expect("最高可用");
        assert_eq!(picked.rate, 8, "1.5M 与 8M 同时可用时最高可用必须选 8M");
        let qualities = quality_infos_from_multirates(&multirates);
        let rates: Vec<i64> = qualities
            .iter()
            .map(|quality| rate_for_qn(quality.qn))
            .collect();
        assert_eq!(rates, vec![0, 8, 4, 3, 5], "1.5M 新增档不能排到 8M 前");
        // 最高可用不应让自定义编号 1005 盖过 401。
        let highest_without_origin =
            select_multirate_for_qn(&multirates[1..], 0, true).expect("最高可用");
        assert_eq!(highest_without_origin.rate, 8);
    }

    #[test]
    fn origin_fallback_cap_survives_low_tier_success_and_clears_on_high_success() {
        let multirates = sample_multirates();
        let qualities = quality_infos_from_multirates(&multirates);

        let fallback =
            plan_observation(10_000, &test_plan(&multirates, &[(4, 4000), (4, 4000)], 2))
                .expect("原画请求实际只授予 4M");
        let DouyuEvidenceDecision::Update(evidence) = update_quality_evidence(None, &fallback)
        else {
            panic!("请求原画仅得到 4M 应建立上限");
        };
        let mut capped = qualities.clone();
        apply_quality_evidence(&mut capped, Some(&evidence));
        let available: Vec<i64> = capped
            .iter()
            .filter(|quality| quality.available)
            .map(|quality| rate_for_qn(quality.qn))
            .collect();
        assert!(available.contains(&4));
        assert!(!available.contains(&0));
        assert!(!available.contains(&8));

        // 低档成功（4M 请求得到 4M）不能解除之前观察到的原画上限。
        let low_success =
            plan_observation(400, &test_plan(&multirates, &[(4, 4000), (4, 4000)], 2))
                .expect("低档成功");
        assert_eq!(
            update_quality_evidence(Some(&evidence), &low_success),
            DouyuEvidenceDecision::Keep
        );
        let mut after_low = qualities.clone();
        apply_quality_evidence(&mut after_low, Some(&evidence));
        assert!(!after_low.iter().find(|q| q.qn == 10_000).unwrap().available);

        // 同场新的高档成功（8M）可立即解除旧上限到已证实档位。
        let high_success =
            plan_observation(401, &test_plan(&multirates, &[(8, 8000), (8, 8000)], 2))
                .expect("8M 成功");
        let DouyuEvidenceDecision::Update(evidence) =
            update_quality_evidence(Some(&evidence), &high_success)
        else {
            panic!("8M 成功应提升上限");
        };
        let mut unlocked_8m = qualities.clone();
        apply_quality_evidence(&mut unlocked_8m, Some(&evidence));
        assert!(
            unlocked_8m
                .iter()
                .find(|q| rate_for_qn(q.qn) == 8)
                .unwrap()
                .available
        );
        assert!(
            !unlocked_8m
                .iter()
                .find(|q| q.qn == 10_000)
                .unwrap()
                .available
        );

        // 原画真实成功立即清除限制，恢复全部可选。
        let origin_success =
            plan_observation(10_000, &test_plan(&multirates, &[(0, 0), (0, 0)], 2))
                .expect("原画成功");
        assert_eq!(
            update_quality_evidence(Some(&evidence), &origin_success),
            DouyuEvidenceDecision::Clear
        );
        let mut cleared = qualities.clone();
        apply_quality_evidence(&mut cleared, None);
        assert!(cleared.iter().all(|quality| quality.available));
        assert!(cleared
            .iter()
            .all(|quality| quality.unavailable_reason.is_none()));
    }

    #[test]
    fn single_line_or_incomplete_fallback_does_not_cap_all_lines() {
        let multirates = sample_multirates();
        let single = plan_observation(10_000, &test_plan(&multirates, &[(4, 4000)], 1))
            .expect("单线路回退观察");
        assert_eq!(
            update_quality_evidence(None, &single),
            DouyuEvidenceDecision::Keep,
            "仅有单条线路回退不能证明所有线路都受限"
        );

        let incomplete = plan_observation(10_000, &test_plan(&multirates, &[(4, 4000)], 2))
            .expect("另一线路未返回地址");
        assert_eq!(
            update_quality_evidence(None, &incomplete),
            DouyuEvidenceDecision::Keep
        );

        let mixed = plan_observation(10_000, &test_plan(&multirates, &[(4, 4000), (0, 0)], 2))
            .expect("一条线路仍授予原画");
        assert_eq!(
            update_quality_evidence(None, &mixed),
            DouyuEvidenceDecision::Keep,
            "一条线路回退、另一条线路原画成功时不能认为全线路受限"
        );
    }

    #[test]
    fn signature_matches_reference_flow() {
        // 固定输入下的期望值由算法本身推导：先确认 f 的迭代与后缀拼接没有抄错。
        let rand_str = "AXBY1OzrrABZDsPK";
        let key = "8sQ3dR1NfvdZfB5ds4eT465672";
        let auth = sign_auth(rand_str, key, 1, 0, "9999", 1_800_000_000).unwrap();
        let once = md5_hex(&format!("{rand_str}{key}"));
        assert_eq!(auth, md5_hex(&format!("{once}{key}99991800000000")));

        // is_special=1 时没有 rid+ts 后缀
        let special = sign_auth(rand_str, key, 1, 1, "9999", 1_800_000_000).unwrap();
        assert_eq!(special, md5_hex(&format!("{once}{key}")));

        // 上限本身可用，正常范围 1~10 自然通过。
        assert!(sign_auth(rand_str, key, 10, 0, "9999", 1_800_000_000).is_ok());
        assert!(sign_auth(rand_str, key, MAX_ENC_TIME, 0, "9999", 1_800_000_000).is_ok());
    }

    #[test]
    fn oversized_enc_time_is_rejected_before_md5_loop() {
        let err = sign_auth("rand", "key", MAX_ENC_TIME + 1, 0, "9999", 0)
            .expect_err("超过上限的 enc_time 必须拒绝");
        let text = err.to_string();
        assert!(text.contains("enc_time"), "{text}");
        assert!(text.contains("上限"), "{text}");
        assert!(matches!(err, PlatformError::Parse(_)));
    }

    #[test]
    fn maps_qn_and_rate_both_ways() {
        assert_eq!(rate_for_qn(10000), 0);
        assert_eq!(rate_for_qn(400), 4);
        assert_eq!(rate_for_qn(401), 8);
        assert_eq!(rate_for_qn(250), 3);
        assert_eq!(rate_for_qn(150), 2);
        assert_eq!(rate_for_qn(80), 1);
        assert_eq!(rate_for_qn(0), 0);
        assert_eq!(qn_for_rate(8), 401);
        assert_eq!(qn_for_rate(4), 400);
        assert_eq!(qn_for_rate(3), 250);
        assert_eq!(qn_for_rate(2), 150);
        assert_eq!(qn_for_rate(1), 80);
        assert_eq!(qn_for_rate(0), 10000);
        // 平台新增档位：rate5 等仍可用 1000+rate 唯一选择。
        assert_eq!(qn_for_rate(5), 1005);
        assert_eq!(rate_for_qn(1005), 5);
        // 关键不变量：任何平台 rate 都能 qn→rate 回到自己，不能两个档位共用一个 qn。
        for rate in 0..=20 {
            let qn = qn_for_rate(rate);
            assert_eq!(rate_for_qn(qn), rate, "rate {rate} 的 qn {qn} 无法回选");
        }
    }

    #[test]
    fn a_failed_alternate_preserves_the_primary() {
        let first: PlayData =
            serde_json::from_value(serde_json::json!({"rtmp_cdn":"primary"})).unwrap();
        let responses = [
            Ok(PlayFetched {
                error: 0,
                msg: String::new(),
                data: Some(first),
            }),
            Err(PlatformError::Network("offline".into())),
        ];
        let lines: Vec<_> = responses.into_iter().filter_map(alternate_play).collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].rtmp_cdn, "primary");
    }
    #[test]
    fn missing_alias_only_matches_not_found_status() {
        assert!(missing_alias(&PlatformError::Network(
            "https://www.douyu.com/xxkk → HTTP 404 Not Found".into()
        )));
        assert!(missing_alias(&PlatformError::Network(
            "https://www.douyu.com/xxkk → HTTP 410 Gone".into()
        )));
        assert!(!missing_alias(&PlatformError::Network(
            "https://www.douyu.com/xxkk → HTTP 500".into()
        )));
        assert!(!missing_alias(&PlatformError::Parse("bad".into())));
    }

    #[test]
    fn extracts_room_id_from_page() {
        let body = "var $ROOM = {}; $ROOM.room_id = 123456; ";
        assert_eq!(extract_room_id(body).as_deref(), Some("123456"));
        let body2 = "<div data-onlineid=8888888>";
        assert_eq!(extract_room_id(body2).as_deref(), Some("8888888"));
        let escaped = r#"window.__CONFIG__ = "{\"room_id\":45977,\"title\":\"x\"}";"#;
        assert_eq!(extract_room_id(escaped).as_deref(), Some("45977"));
        assert!(extract_room_id("<html>nothing</html>").is_none());
    }

    /// 联网冒烟：cargo test --lib -- --ignored --nocapture douyu
    #[tokio::test]
    #[ignore = "需要访问斗鱼接口"]
    async fn live_room_probe() {
        let adapter = DouyuAdapter::new();
        let room = adapter.resolve("douyu:9999").expect("解析房间号失败");
        let info = adapter.room_info(&room).await.expect("取房间信息失败");
        println!(
            "room: {} / {} live={} did={}",
            info.host_name,
            info.room_name,
            info.is_live,
            adapter.device_id()
        );
        match adapter.stream_groups(&room, 10000).await {
            Ok(groups) => {
                println!("groups={}", groups.len());
                for group in &groups {
                    for candidate in &group.candidates {
                        println!(
                            "  line {} / {} weight={} qn={} url={}",
                            group.name,
                            candidate.name,
                            candidate.weight,
                            candidate.attrs.get("qn").cloned().unwrap_or_default(),
                            candidate.url.as_deref().unwrap_or("")
                        );
                    }
                }
                assert!(!groups.is_empty());
            }
            Err(PlatformError::NotLive) => println!("房间未开播，跳过流候选断言"),
            Err(err) => panic!("取流失败: {err}"),
        }
    }
}
