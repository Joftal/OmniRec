//! B 站适配器（M1 只做「监控 + 取流」所需的最小面）。
//!
//! 关键取舍：
//! - 走 room/v1/Room/get_info，而不是 getInfoByRoom：后者不带 buvid 会返回 -352。
//! - 走 getRoomPlayInfo 拿全部档位；登录态缺失时最高只能到 250（超清），
//!   所以请求里带 qn=10000 也只是「期望值」，实际档位以返回的 current_qn 为准。
//! - 候选按 CDN 主机分组（B 站一条流通常给 2 个 host），组内按 qn 排序。

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use omnirec_ipc::{FollowingPage, FollowingUser, LiveStatus, QualityInfo};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use url::Url;

use crate::proxy::Purpose;

use super::http;
use super::{
    Codec, PlatformAdapter, PlatformError, PlatformId, RoomInfo, RoomRef, StreamCandidate,
    StreamFormat, StreamGroup, StreamPlan,
};

const API: &str = "https://api.live.bilibili.com";
const REFERER: &str = "https://live.bilibili.com/";

/// 清晰度权重（数字与 B 站 qn 一致，越大越好）。
#[allow(dead_code)] // 供 M1.5 的画质协商使用
pub const QN_ORIGIN: u32 = 10000;
/// B 站接口能接受的最大 qn（杜比 30000）；应用层的 40000 只是“最高可用”哨兵。
const QN_MAX: u32 = 30_000;

pub struct BilibiliAdapter;

impl BilibiliAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BilibiliAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    code: i64,
    message: Option<String>,
    data: Option<T>,
}

fn unwrap_envelope<T>(response: Envelope<T>, what: &str) -> Result<T, PlatformError> {
    match (response.code, response.data) {
        (0, Some(data)) => Ok(data),
        (0, None) => Err(PlatformError::Parse(format!("{what} 返回空数据"))),
        (-400, _) | (-404, _) => Err(PlatformError::RoomNotFound(what.to_string())),
        (code, _) => Err(PlatformError::Upstream {
            code,
            message: response.message.unwrap_or_default(),
        }),
    }
}

/// get_info 在房间不存在时返回 HTTP 200 + { code: 1, data: [] }，
/// data 不是对象。用宽松的 Value 接住再判断，否则会在反序列化阶段
/// 变成「响应解析失败」，既掩盖了真实原因，也把内部 URL 暴露给用户。
#[derive(Debug, Deserialize)]
struct RoomInfoEnvelope {
    code: i64,
    message: Option<String>,
    data: Option<serde_json::Value>,
}

fn parse_room_info(
    envelope: RoomInfoEnvelope,
    room_key: &str,
) -> Result<RoomInfoData, PlatformError> {
    let message = envelope.message.unwrap_or_default();
    if envelope.code != 0 {
        let missing = matches!(envelope.code, -400 | -404)
            || message.contains("未找到")
            || message.contains("不存在");
        return if missing {
            Err(PlatformError::RoomNotFound(room_key.to_string()))
        } else {
            Err(PlatformError::Upstream {
                code: envelope.code,
                message,
            })
        };
    }
    let Some(value) = envelope.data else {
        return Err(PlatformError::Parse(format!("房间 {room_key} 返回空数据")));
    };
    if value.is_null() || value.as_array().is_some_and(|items| items.is_empty()) {
        return Err(PlatformError::RoomNotFound(room_key.to_string()));
    }
    serde_json::from_value(value)
        .map_err(|err| PlatformError::Parse(format!("房间信息格式异常：{err}")))
}

fn room_info_from_data(
    data: RoomInfoData,
    host_name: String,
    avatar_url: Option<String>,
) -> RoomInfo {
    let title_field_present = data.title.is_some();
    let room_name = data.title.unwrap_or_default();
    let title_text = !room_name.trim().is_empty();
    let mut extra = json!({
        "roomId": data.room_id,
        "shortId": data.short_id,
        "uid": data.uid,
        "liveStatus": data.live_status,
        "description": data.description,
    });
    // 单房 title 字段缺失/null 与非字符串值按未知处理，只有字符串纯空白才算明确查空。
    crate::scene::mark_title_from_response(&mut extra, title_field_present && title_text);
    crate::scene::mark_title_explicit_empty(&mut extra, title_field_present && !title_text);
    RoomInfo {
        host_name,
        room_name,
        avatar_url,
        cover_url: data.user_cover.or(data.keyframe),
        area_name: data.area_name.or(data.parent_area_name),
        is_live: data.live_status == 1,
        started_at: if data.live_status == 1 {
            data.live_time.as_ref().and_then(LiveTime::unix)
        } else {
            None
        },
        online: Some(data.online.max(0) as u64),
        stable_id: Some(data.room_id.to_string()),
        extra,
    }
}

/// 只把字符串字段当作标题值；缺失、null 或非字符串值按未知处理。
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

/// 列表标题缺失、null 或非字符串时保留为空串，由调用方按未知标题处理。
fn deserialize_string_or_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(text) => text,
        _ => String::new(),
    })
}

#[derive(Debug, Deserialize)]
struct RoomInfoData {
    room_id: i64,
    #[serde(default)]
    short_id: i64,
    #[serde(default)]
    uid: i64,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    title: Option<String>,
    #[serde(default)]
    live_status: i64,
    #[serde(default)]
    online: i64,
    #[serde(default)]
    area_name: Option<String>,
    #[serde(default)]
    parent_area_name: Option<String>,
    #[serde(default)]
    user_cover: Option<String>,
    #[serde(default)]
    keyframe: Option<String>,
    #[serde(default)]
    live_time: Option<LiveTime>,
    #[serde(default)]
    description: String,
}

/// B 站的 live_time 有时是「2026-11-05 11:59:14」（北京时间），有时是 0/数字。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LiveTime {
    Number(i64),
    Text(String),
}

impl LiveTime {
    fn unix(&self) -> Option<i64> {
        match self {
            LiveTime::Number(value) => (*value > 0).then_some(*value),
            LiveTime::Text(text) => crate::clock::parse_cn_naive(text),
        }
    }
}

#[derive(Debug, Deserialize)]
struct AnchorData {
    #[serde(default)]
    info: Option<AnchorInfo>,
}

#[derive(Debug, Deserialize)]
struct AnchorInfo {
    #[serde(default)]
    uname: String,
    #[serde(default)]
    face: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlayInfoData {
    #[serde(default)]
    live_status: i64,
    #[serde(default)]
    playurl_info: Option<PlayUrlInfo>,
}

#[derive(Debug, Deserialize)]
struct PlayUrlInfo {
    playurl: PlayUrl,
}

#[derive(Debug, Deserialize, Clone)]
struct PlayUrl {
    #[serde(default)]
    stream: Option<Vec<StreamDef>>,
    #[serde(default)]
    g_qn_desc: Vec<QnDesc>,
}

impl PlayUrl {
    fn streams(&self) -> &[StreamDef] {
        self.stream.as_deref().unwrap_or(&[])
    }
}

#[derive(Debug, Deserialize, Clone)]
struct StreamDef {
    #[serde(default)]
    protocol_name: String,
    #[serde(default)]
    format: Vec<FormatDef>,
    #[serde(default)]
    hdr_desc: Option<Value>,
    #[serde(default)]
    attr_desc: Option<Value>,
}

#[derive(Debug, Deserialize, Clone)]
struct FormatDef {
    #[serde(default)]
    format_name: String,
    #[serde(default)]
    codec: Vec<CodecDef>,
    #[serde(default)]
    hdr_desc: Option<Value>,
    #[serde(default)]
    attr_desc: Option<Value>,
}

#[derive(Debug, Deserialize, Clone)]
struct CodecDef {
    #[serde(default)]
    codec_name: String,
    #[serde(default)]
    current_qn: i64,
    #[serde(default)]
    accept_qn: Vec<i64>,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    url_info: Option<Vec<UrlInfo>>,
    #[serde(default)]
    media_info: Option<MediaInfo>,
    #[serde(default)]
    hdr_desc: Option<Value>,
    #[serde(default)]
    attr_desc: Option<Value>,
}

impl CodecDef {
    fn url_infos(&self) -> &[UrlInfo] {
        self.url_info.as_deref().unwrap_or(&[])
    }
}

/// 只有在播响应里的原始地址列表被平台显式给出且为空时，才归入暂未就绪。
/// 字段缺失（反序列化默认成空）、结构异常、有地址但拼不出候选都仍走原解析失败。
fn playurl_has_explicit_empty_addresses(playurl: &PlayUrl) -> bool {
    match &playurl.stream {
        None => false,
        Some(streams) if streams.is_empty() => true,
        Some(streams) => {
            let mut saw_codec = false;
            for stream in streams {
                for format in &stream.format {
                    for codec in &format.codec {
                        saw_codec = true;
                        if !matches!(&codec.url_info, Some(urls) if urls.is_empty()) {
                            return false;
                        }
                    }
                }
            }
            saw_codec
        }
    }
}

fn empty_stream_plan_error(live_status: i64, playurl: &PlayUrl) -> PlatformError {
    if live_status != 1 {
        PlatformError::NotLive
    } else if playurl_has_explicit_empty_addresses(playurl) {
        PlatformError::StreamNotReady("B 站本场暂未生成播放地址".into())
    } else {
        PlatformError::Parse("没有可用线路".into())
    }
}

#[derive(Debug, Deserialize, Clone)]
struct MediaInfo {
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    /// 平台给的实时带宽，单位 byte/s
    #[serde(default)]
    realtime_avg_bw: u64,
}

#[derive(Debug, Deserialize, Clone)]
struct UrlInfo {
    #[serde(default)]
    host: String,
    #[serde(default)]
    extra: String,
}

#[derive(Debug, Deserialize, Clone)]
struct QnDesc {
    qn: i64,
    #[serde(default, deserialize_with = "deserialize_string_or_empty")]
    desc: String,
    #[serde(default)]
    hdr_desc: Option<Value>,
    #[serde(default)]
    attr_desc: Option<Value>,
    #[serde(default)]
    media_base_desc: Option<Value>,
    #[serde(default)]
    extra: Option<Value>,
}

#[async_trait]
impl PlatformAdapter for BilibiliAdapter {
    fn id(&self) -> PlatformId {
        "bilibili"
    }

    fn matches(&self, url: &Url) -> bool {
        matches!(
            url.host_str(),
            Some("live.bilibili.com")
                | Some("m.live.bilibili.com")
                | Some("www.bilibili.com")
                | Some("b23.tv")
        )
    }

    fn resolve(&self, input: &str) -> Option<RoomRef> {
        let digits = extract_room_number(input)?;
        Some(RoomRef {
            platform: self.id().to_string(),
            canonical_url: format!("https://live.bilibili.com/{digits}"),
            room_key: digits,
            input: input.to_string(),
        })
    }

    async fn room_info(&self, room: &RoomRef) -> Result<RoomInfo, PlatformError> {
        let url = format!("{API}/room/v1/Room/get_info?room_id={}", room.room_key);
        let envelope: RoomInfoEnvelope =
            http::get_json("bilibili", Purpose::Room, &url, REFERER, &[]).await?;
        let data = parse_room_info(envelope, &room.room_key)?;

        // 主播名单独取；失败不影响房间信息，降级成 UID。
        let anchor_url = format!(
            "{API}/live_user/v1/UserInfo/get_anchor_in_room?roomid={}",
            data.room_id
        );
        let anchor = match http::get_json::<Envelope<AnchorData>>(
            "bilibili",
            Purpose::Room,
            &anchor_url,
            REFERER,
            &[],
        )
        .await
        {
            Ok(envelope) => unwrap_envelope(envelope, "anchor")
                .ok()
                .and_then(|d| d.info),
            Err(_) => None,
        };

        let host_name = anchor
            .as_ref()
            .map(|info| info.uname.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("主播 {}", data.uid));

        Ok(room_info_from_data(
            data,
            host_name,
            anchor.and_then(|info| info.face),
        ))
    }

    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError> {
        let requested_qn = request_qn_for(qn, crate::platform::recording_selection());
        let data = fetch_playinfo(Purpose::Stream, &room.room_key, requested_qn).await?;
        let live_status = data.live_status;
        if live_status != 1 {
            return Err(PlatformError::NotLive);
        }
        let base = data
            .playurl_info
            .ok_or_else(|| PlatformError::Parse("缺少 playurl_info".into()))?
            .playurl;

        // 线路按用户请求的档位取；能力清单另用 qn=30000 探测一次。
        // 不能拿“当前目标 10000”的响应去判断 2K/4K/杜比是否可用：
        // 登录账号请求 10000 时，平台会把 granted 封在 10000，菜单就会永远把高档标灰。
        let (quality_playurl, probed_high) = if requested_qn < QN_MAX {
            match fetch_playinfo(Purpose::Stream, &room.room_key, QN_MAX).await {
                Ok(high) if high.live_status == 1 => match high.playurl_info {
                    Some(info) => (info.playurl, true),
                    None => (base.clone(), false),
                },
                Ok(_) => (base.clone(), false),
                Err(err) if crate::platform::recording_selection() && err.prevents_alternate() => {
                    return Err(err)
                }
                Err(err) => {
                    tracing::debug!(
                        room = %room.room_key,
                        %err,
                        "B 站高档画质探测失败，回退到请求档位的能力清单"
                    );
                    (base.clone(), false)
                }
            }
        } else {
            // 请求已经是最高档，一次响应同时是线路与能力清单。
            (base.clone(), true)
        };

        // 0 自动/跟随和 40000 最高可用是哨兵，不当作已保存的具体档位保留。
        let requested_retain = (qn != 0 && qn != 40_000).then_some(qn);
        build_stream_plan(
            &base,
            &quality_playurl,
            probed_high,
            requested_retain,
            live_status,
        )
    }
}

fn build_stream_plan(
    base: &PlayUrl,
    quality_playurl: &PlayUrl,
    probed_high: bool,
    requested_retain: Option<u32>,
    live_status: i64,
) -> Result<StreamPlan, PlatformError> {
    let mut catalog = QualityCatalog::default();
    // 高档与基础响应合并本场档名：同编号同类型优先详细描述，不能用另一版本的名字。
    catalog.add_from_playurl(quality_playurl);
    catalog.add_from_playurl(base);

    let mut caps = StreamCapabilities::default();
    caps.collect_playurl(base);
    caps.collect_playurl(quality_playurl);

    // 只有带可用地址的 current_qn 才能作为实授上限；未登录会回 250。
    // 探测响应有档位但缺少可用地址时仍按探测成功处理，避免把无地址高档当作实授；
    // 只有探测响应完全没有档位时才退回基础响应，不能抹掉已经取得的普通档。
    let high_has_current = has_current_qn(quality_playurl);
    let high_granted = max_current_qn(quality_playurl);
    let base_granted = max_current_qn(base);
    let (granted_qn, probed_high) = if probed_high && high_has_current {
        (high_granted.max(base_granted), true)
    } else {
        (base_granted, false)
    };

    // key = CDN 主机；保持首次出现顺序作为线路优先级。
    let mut grouped: Vec<(String, Vec<StreamCandidate>)> = Vec::new();
    for stream in base.streams() {
        for format in &stream.format {
            for codec in &format.codec {
                let format_kind = map_format(&format.format_name);
                let codec_kind = map_codec(&codec.codec_name);
                let stream_type = stream_video_type(stream, format, codec);
                let resolved_name = catalog.resolve(codec.current_qn, stream_type);
                let candidate_video_type = stream_type.unwrap_or(resolved_name.video_type);
                let qn_name = resolved_name.label;

                for (host_index, info) in codec.url_infos().iter().enumerate() {
                    let Some(url) = build_url(&info.host, &codec.base_url, &info.extra) else {
                        continue;
                    };

                    let mut attrs = BTreeMap::new();
                    attrs.insert("qn".to_string(), codec.current_qn.to_string());
                    attrs.insert("qnDesc".to_string(), qn_name.clone());
                    attrs.insert("protocol".to_string(), stream.protocol_name.clone());
                    attrs.insert("format".to_string(), format.format_name.clone());
                    attrs.insert("codec".to_string(), codec.codec_name.clone());
                    attrs.insert(
                        "acceptQn".to_string(),
                        codec
                            .accept_qn
                            .iter()
                            .map(|value| value.to_string())
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                    attrs.insert("label".to_string(), qn_name.clone());
                    attrs.insert(
                        "videoType".to_string(),
                        candidate_video_type.as_str().to_string(),
                    );
                    if let Some(info) = codec.media_info.as_ref() {
                        let kbps = info.realtime_avg_bw * 8 / 1000;
                        if kbps > 0 {
                            attrs.insert("bitrateKbps".to_string(), kbps.to_string());
                        }
                    }

                    let mut headers = BTreeMap::new();
                    headers.insert("Referer".to_string(), REFERER.to_string());
                    headers.insert(
                        "Origin".to_string(),
                        "https://live.bilibili.com".to_string(),
                    );
                    headers.insert("User-Agent".to_string(), http::USER_AGENT.to_string());

                    let candidate = StreamCandidate {
                        id: format!(
                            "{}-{}-{}-{}",
                            codec.current_qn, format.format_name, codec.codec_name, host_index
                        ),
                        name: format!(
                            "{} · {} · {}",
                            qn_name,
                            display_format(format_kind, &format.format_name),
                            codec_label(codec_kind)
                        ),
                        weight: codec.current_qn as f64,
                        format: format_kind,
                        codec: Some(codec_kind),
                        width: codec
                            .media_info
                            .as_ref()
                            .map(|info| info.width)
                            .filter(|w| *w > 0),
                        height: codec
                            .media_info
                            .as_ref()
                            .map(|info| info.height)
                            .filter(|h| *h > 0),
                        fps: None,
                        bitrate_kbps: codec
                            .media_info
                            .as_ref()
                            .map(|info| (info.realtime_avg_bw * 8 / 1000) as u32)
                            .filter(|kbps| *kbps > 0),
                        url: Some(url),
                        headers,
                        attrs,
                    };

                    let host_key = host_label(&info.host);
                    match grouped.iter_mut().find(|(name, _)| name == &host_key) {
                        Some((_, list)) => list.push(candidate),
                        None => grouped.push((host_key, vec![candidate])),
                    }
                }
            }
        }
    }

    let mut groups: Vec<StreamGroup> = grouped
        .into_iter()
        .enumerate()
        .map(|(index, (name, mut candidates))| {
            // 组内：先按清晰度降序，同清晰度优先 H.264（兼容性最好，录制可直接 copy）。
            candidates.sort_by(|a, b| {
                b.weight
                    .partial_cmp(&a.weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| codec_rank(a.codec).cmp(&codec_rank(b.codec)))
            });
            StreamGroup {
                name,
                priority: index as u32,
                candidates,
            }
        })
        .collect();

    if groups.is_empty() {
        return Err(empty_stream_plan_error(live_status, base));
    }
    // 组间：FLV 线路优先（录制最稳），其次按平台给的顺序。
    groups.sort_by(|a, b| {
        group_rank(a)
            .cmp(&group_rank(b))
            .then_with(|| a.priority.cmp(&b.priority))
    });
    for (index, group) in groups.iter_mut().enumerate() {
        group.priority = index as u32;
    }

    let qualities = build_qualities(&catalog, &caps, granted_qn, probed_high, requested_retain);

    Ok(StreamPlan { groups, qualities })
}

async fn fetch_playinfo(
    purpose: Purpose,
    room_key: &str,
    qn: u32,
) -> Result<PlayInfoData, PlatformError> {
    let url = format!(
        "{API}/xlive/web-room/v2/index/getRoomPlayInfo?room_id={room_key}&protocol=0,1&format=0,1,2&codec=0,1,2&qn={qn}&platform=web&ptype=8&dolby=5&panorama=1"
    );
    let envelope: Envelope<PlayInfoData> =
        http::get_json("bilibili", purpose, &url, REFERER, &[]).await?;
    unwrap_envelope(envelope, room_key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoType {
    Regular,
    Hdr,
    Dolby,
}

impl VideoType {
    fn as_str(self) -> &'static str {
        match self {
            VideoType::Regular => "regular",
            VideoType::Hdr => "hdr",
            VideoType::Dolby => "dolby",
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedQualityName {
    label: String,
    short_label: Option<String>,
    video_type: VideoType,
    /// 名称来源等级：0 占位，1 平台简名，2 详细描述。
    source_rank: u8,
}

impl ParsedQualityName {
    fn placeholder() -> Self {
        Self {
            label: "画质待确认".to_string(),
            short_label: None,
            video_type: VideoType::Regular,
            source_rank: 0,
        }
    }
}

#[derive(Debug, Default)]
struct QualityCatalog {
    variants: BTreeMap<i64, Vec<ParsedQualityName>>,
}

impl QualityCatalog {
    fn add_from_playurl(&mut self, playurl: &PlayUrl) {
        for item in &playurl.g_qn_desc {
            self.add_qn_desc(item);
        }
    }

    fn add_qn_desc(&mut self, item: &QnDesc) {
        if item.qn <= 0 {
            return;
        }
        let parsed = parse_quality_name(item);
        let variants = self.variants.entry(item.qn).or_default();
        if let Some(existing) = variants
            .iter_mut()
            .find(|variant| variant.video_type == parsed.video_type)
        {
            // 同编号同视频类型只允许更详细的名称替换简名；同等详细程度保留先出现项，
            // 不用另一版本的名字覆盖。
            if parsed.source_rank > existing.source_rank {
                *existing = parsed;
            }
            return;
        }
        variants.push(parsed);
    }

    /// 按实际流的视频类型解析候选名称；没有类型信号时优先普通版本。
    fn resolve(&self, qn: i64, actual_type: Option<VideoType>) -> ParsedQualityName {
        let Some(variants) = self.variants.get(&qn) else {
            return ParsedQualityName::placeholder();
        };
        if let Some(actual_type) = actual_type {
            if let Some(found) = variants
                .iter()
                .find(|variant| variant.video_type == actual_type)
            {
                return found.clone();
            }
        }
        if let Some(found) = variants
            .iter()
            .find(|variant| variant.video_type == VideoType::Regular)
        {
            return found.clone();
        }
        variants
            .first()
            .cloned()
            .unwrap_or_else(ParsedQualityName::placeholder)
    }

    /// 菜单只能回选平台编号，同编号同时有普通和特殊版本时优先展示普通档，
    /// 不能因为某条实际 HDR 流把整档标成 HDR。
    fn resolve_for_menu(&self, qn: i64) -> ParsedQualityName {
        let Some(variants) = self.variants.get(&qn) else {
            return ParsedQualityName::placeholder();
        };
        if let Some(found) = variants
            .iter()
            .find(|variant| variant.video_type == VideoType::Regular)
        {
            return found.clone();
        }
        variants
            .first()
            .cloned()
            .unwrap_or_else(ParsedQualityName::placeholder)
    }
}

fn media_base_desc_for(item: &QnDesc) -> Option<Value> {
    if let Some(value) = item.media_base_desc.as_ref() {
        return Some(value.clone());
    }
    match item.extra.as_ref()? {
        Value::Object(map) => map.get("media_base_desc").cloned(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|parsed| parsed.get("media_base_desc").cloned())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn detail_desc_for(media: &Value) -> Option<Value> {
    match media {
        Value::Object(map) => map
            .get("detail_desc")
            .or_else(|| map.get("detailDesc"))
            .cloned(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|parsed| {
                        parsed
                            .get("detail_desc")
                            .or_else(|| parsed.get("detailDesc"))
                            .cloned()
                    })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_quality_name(item: &QnDesc) -> ParsedQualityName {
    let media = media_base_desc_for(item);
    let detail = media.as_ref().and_then(detail_desc_for);

    let mut detail_descs = Vec::new();
    let mut raw_tags = Vec::new();
    if let Some(detail) = detail.as_ref() {
        collect_detail_descs(detail, &mut detail_descs, &mut raw_tags);
    }
    let detail_desc = detail_descs.into_iter().find(|text| !text.is_empty());
    let has_detail_desc = detail_desc.is_some();
    let simple_desc = item.desc.trim();
    let base = detail_desc
        .or_else(|| (!simple_desc.is_empty()).then(|| simple_desc.to_string()))
        .unwrap_or_default();

    let mut dolby = false;
    let mut hdr = false;
    scan_video_type_text(&base, &mut dolby, &mut hdr);
    scan_video_type_text(&item.desc, &mut dolby, &mut hdr);
    for tag in &raw_tags {
        scan_video_type_text(tag, &mut dolby, &mut hdr);
    }
    apply_explicit_video_type(
        item.hdr_desc.as_ref(),
        item.attr_desc.as_ref(),
        &mut dolby,
        &mut hdr,
    );
    let video_type = if dolby {
        VideoType::Dolby
    } else if hdr {
        VideoType::Hdr
    } else {
        VideoType::Regular
    };

    if base.is_empty() {
        return ParsedQualityName {
            label: "画质待确认".to_string(),
            short_label: None,
            video_type,
            source_rank: 0,
        };
    }
    let tags = if has_detail_desc {
        dedup_tags(&base, raw_tags)
    } else {
        Vec::new()
    };
    let label = if tags.is_empty() {
        base.clone()
    } else {
        format!("{base}（{}）", tags.join(" · "))
    };
    ParsedQualityName {
        label,
        short_label: Some(base),
        video_type,
        source_rank: if has_detail_desc { 2 } else { 1 },
    }
}

fn collect_detail_descs(value: &Value, descs: &mut Vec<String>, tags: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(desc) = map.get("desc").and_then(Value::as_str) {
                let desc = desc.trim();
                if !desc.is_empty() {
                    descs.push(desc.to_string());
                }
            }
            if let Some(tag) = map.get("tag").or_else(|| map.get("tags")) {
                collect_tags(tag, tags);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_detail_descs(item, descs, tags);
            }
        }
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                descs.push(trimmed.to_string());
            }
        }
        _ => {}
    }
}

fn collect_tags(value: &Value, tags: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            for part in text.split(['，', ',', '、', ';', '；', '|', '/']) {
                let part = part.trim();
                if !part.is_empty() {
                    tags.push(part.to_string());
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_tags(item, tags);
            }
        }
        _ => {}
    }
}

fn dedup_tags(base: &str, raw_tags: Vec<String>) -> Vec<String> {
    let base_lower = base.to_lowercase();
    let mut tags: Vec<String> = Vec::new();
    for tag in raw_tags {
        let tag = tag.trim();
        if tag.is_empty() {
            continue;
        }
        let lower = tag.to_lowercase();
        if base_lower.contains(lower.as_str()) {
            continue;
        }
        if tags
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(tag))
        {
            continue;
        }
        tags.push(tag.to_string());
    }
    tags
}

fn scan_video_type_text(text: &str, dolby: &mut bool, hdr: &mut bool) {
    let lower = text.to_ascii_lowercase();
    if text.contains("杜比") || lower.contains("dolby") {
        *dolby = true;
    }
    if lower.contains("hdr") || text.contains("高动态") {
        *hdr = true;
    }
}

fn truthy_flag(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => {
            let trimmed = text.trim();
            !trimmed.is_empty()
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "0" | "false" | "null" | "none"
                )
        }
        _ => false,
    }
}

fn apply_explicit_video_type(
    hdr_desc: Option<&Value>,
    attr_desc: Option<&Value>,
    dolby: &mut bool,
    hdr: &mut bool,
) {
    if let Some(value) = hdr_desc {
        if truthy_flag(value) {
            *hdr = true;
        }
        if let Some(text) = value.as_str() {
            scan_video_type_text(text, dolby, hdr);
        }
    }
    if let Some(text) = attr_desc.and_then(Value::as_str) {
        scan_video_type_text(text, dolby, hdr);
    }
}

fn stream_video_type(
    stream: &StreamDef,
    format: &FormatDef,
    codec: &CodecDef,
) -> Option<VideoType> {
    let mut dolby = false;
    let mut hdr = false;
    scan_video_type_text(&stream.protocol_name, &mut dolby, &mut hdr);
    scan_video_type_text(&format.format_name, &mut dolby, &mut hdr);
    scan_video_type_text(&codec.codec_name, &mut dolby, &mut hdr);
    apply_explicit_video_type(
        stream.hdr_desc.as_ref(),
        stream.attr_desc.as_ref(),
        &mut dolby,
        &mut hdr,
    );
    apply_explicit_video_type(
        format.hdr_desc.as_ref(),
        format.attr_desc.as_ref(),
        &mut dolby,
        &mut hdr,
    );
    apply_explicit_video_type(
        codec.hdr_desc.as_ref(),
        codec.attr_desc.as_ref(),
        &mut dolby,
        &mut hdr,
    );
    if dolby {
        Some(VideoType::Dolby)
    } else if hdr {
        Some(VideoType::Hdr)
    } else {
        None
    }
}

fn codec_has_usable_address(codec: &CodecDef) -> bool {
    codec
        .url_infos()
        .iter()
        .any(|info| build_url(&info.host, &codec.base_url, &info.extra).is_some())
}

#[derive(Debug, Default)]
struct StreamCapabilities {
    accepted: BTreeSet<i64>,
    actual: BTreeSet<i64>,
    qn_codecs: BTreeMap<i64, BTreeSet<&'static str>>,
}

impl StreamCapabilities {
    fn collect_playurl(&mut self, playurl: &PlayUrl) {
        for stream in playurl.streams() {
            for format in &stream.format {
                for codec in &format.codec {
                    let codec_kind = map_codec(&codec.codec_name).as_str();
                    // 只有确实带可用地址的 current_qn 才算本轮实授证据。
                    if codec.current_qn > 0 && codec_has_usable_address(codec) {
                        let qn = codec.current_qn;
                        self.actual.insert(qn);
                        self.qn_codecs.entry(qn).or_default().insert(codec_kind);
                    }
                    for qn in &codec.accept_qn {
                        if *qn > 0 {
                            self.accepted.insert(*qn);
                            self.qn_codecs.entry(*qn).or_default().insert(codec_kind);
                        }
                    }
                }
            }
        }
    }
}

fn has_current_qn(playurl: &PlayUrl) -> bool {
    playurl
        .streams()
        .iter()
        .flat_map(|stream| stream.format.iter())
        .flat_map(|format| format.codec.iter())
        .any(|codec| codec.current_qn > 0)
}

fn max_current_qn(playurl: &PlayUrl) -> i64 {
    playurl
        .streams()
        .iter()
        .flat_map(|stream| stream.format.iter())
        .flat_map(|format| format.codec.iter())
        .filter(|codec| codec.current_qn > 0 && codec_has_usable_address(codec))
        .map(|codec| codec.current_qn)
        .max()
        .unwrap_or(0)
}

fn codec_names(codecs: Option<&BTreeSet<&'static str>>) -> Vec<String> {
    let Some(codecs) = codecs else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for name in ["h264", "h265", "av1", "unknown"] {
        if codecs.iter().any(|codec| *codec == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// 从能力清单构造房间级画质列表。
///
/// 默认只展示本房间提供的档位；明确请求的缺失档保留为禁用项。
/// `probed_high` 为 true 时，`granted_qn` 来自 qn=30000 的探测响应，
/// 可以直接用 `qn <= granted` 判断；探测失败或证据不足时退回旧规则。
fn build_qualities(
    catalog: &QualityCatalog,
    caps: &StreamCapabilities,
    granted_qn: i64,
    probed_high: bool,
    requested_qn: Option<u32>,
) -> Vec<QualityInfo> {
    let mut qns: BTreeSet<i64> = BTreeSet::new();
    qns.extend(caps.accepted.iter().copied().filter(|qn| *qn > 0));
    qns.extend(caps.actual.iter().copied().filter(|qn| *qn > 0));
    if granted_qn > 0 {
        qns.insert(granted_qn);
    }
    if let Some(requested) = requested_qn {
        if requested > 0 {
            qns.insert(requested as i64);
        }
    }

    let mut qualities: Vec<QualityInfo> = qns
        .into_iter()
        .map(|qn| {
            let codecs = codec_names(caps.qn_codecs.get(&qn));
            let codec = codecs.first().cloned();
            let name = catalog.resolve_for_menu(qn);
            let available =
                quality_available(qn, &caps.accepted, &caps.actual, granted_qn, probed_high);
            let unavailable_reason =
                unavailable_reason(qn, available, &caps.accepted, &caps.actual, probed_high);
            let hint = quality_hint(&name, &codecs);
            QualityInfo {
                qn: qn as u32,
                label: name.label,
                hint,
                available,
                codec,
                short_label: name.short_label,
                codecs,
                unavailable_reason,
                rank_kbps: None,
            }
        })
        .collect();
    qualities.sort_by_key(|quality| std::cmp::Reverse(quality.qn));
    qualities
}

fn quality_hint(name: &ParsedQualityName, codecs: &[String]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let label_lower = name.label.to_lowercase();
    if name.video_type == VideoType::Dolby
        && !label_lower.contains("杜比")
        && !label_lower.contains("dolby")
    {
        parts.push("杜比".to_string());
    }
    for codec in codecs {
        let (display, needles): (&str, &[&str]) = match codec.as_str() {
            "h265" => ("HEVC", &["hevc", "h.265", "h265"]),
            "av1" => ("AV1", &["av1"]),
            // H.264 是默认兼容编码，沿用原有提示不重复；未知编码不提供错误暗示。
            "h264" | "unknown" => continue,
            _ => continue,
        };
        if needles.iter().any(|needle| label_lower.contains(*needle)) {
            continue;
        }
        if parts.iter().any(|part| part.eq_ignore_ascii_case(display)) {
            continue;
        }
        parts.push(display.to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// 画质是否真的可选。
///
/// 本轮实际返回且带可用地址的档位一定有依据；`accept_qn` 是平台给的编码能力清单，
/// 未登录时也会列出 4K/原画；高档探测中带地址的 `current_qn` 才作为实授上限，
/// 但探测只返回较低档不一定是账号权限问题。
fn quality_available(
    qn: i64,
    accepted: &BTreeSet<i64>,
    actual: &BTreeSet<i64>,
    granted: i64,
    probed_high: bool,
) -> bool {
    if actual.contains(&qn) {
        return true;
    }
    if !accepted.contains(&qn) {
        return false;
    }
    if probed_high {
        qn <= granted
    } else {
        granted >= QN_ORIGIN as i64 || qn <= granted
    }
}

fn unavailable_reason(
    qn: i64,
    available: bool,
    accepted: &BTreeSet<i64>,
    actual: &BTreeSet<i64>,
    probed_high: bool,
) -> Option<String> {
    if available {
        return None;
    }
    if !accepted.contains(&qn) && !actual.contains(&qn) {
        return Some("unavailable".to_string());
    }
    if probed_high {
        // 高档探测只返回较低档可能来自账号、房间或平台限制，不能直接断言权限问题。
        return Some("unavailable".to_string());
    }
    // 探测失败或证据不足时保持未知原因，交由上层中性提示。
    None
}

/// b23.tv 分享短链需要先跟随 302 才能拿到真实房间号。
/// 只接受 b23 入口，且最终必须仍落在 B 站域名，避免把任意 URL 当直播链接。
///
/// 返回 `Ok(None)` 表示输入不是 b23 短链（或解析后不是合法 B 站链接）；
/// 网络/代理失败通过 `Err` 交给调用方区分，不能伪装成「房间不存在」。
pub async fn expand_short_link(input: &str) -> Result<Option<String>, PlatformError> {
    let Ok(url) = Url::parse(input.trim()) else {
        return Ok(None);
    };
    if !is_short_link(&url) {
        return Ok(None);
    }
    let request = crate::platform::http::client()
        .get(url)
        .header("User-Agent", http::USER_AGENT);
    let response = http::execute("bilibili", Purpose::Room, request, true, 10).await?;
    let final_url = response.url().clone();
    let Some(host) = final_url.host_str() else {
        return Ok(None);
    };
    if !matches!(
        host,
        "live.bilibili.com" | "m.live.bilibili.com" | "www.bilibili.com" | "bilibili.com"
    ) {
        return Ok(None);
    }
    Ok(Some(final_url.to_string()))
}

fn is_short_link(url: &Url) -> bool {
    url.host_str() == Some("b23.tv")
}

const FOLLOW_API: &str = "https://api.bilibili.com";
const CENTER_REFERER: &str = "https://space.bilibili.com/";
const FOLLOW_PAGE_SIZE: u32 = 50;
const STATUS_CHUNK: usize = 200;

#[derive(Debug, Deserialize)]
struct FollowingData {
    #[serde(default)]
    total: u64,
    #[serde(default)]
    list: Vec<FollowingItem>,
}

#[derive(Debug, Deserialize)]
struct FollowingItem {
    #[serde(default)]
    mid: i64,
    #[serde(default)]
    uname: String,
    #[serde(default)]
    face: String,
}

#[derive(Debug, Deserialize)]
struct StatusItem {
    #[serde(default)]
    uid: i64,
    #[serde(default)]
    room_id: i64,
    #[serde(default)]
    short_id: i64,
    #[serde(default)]
    uname: String,
    #[serde(default, deserialize_with = "deserialize_string_or_empty")]
    title: String,
    #[serde(default)]
    face: String,
    #[serde(default)]
    cover_from_user: String,
    #[serde(default)]
    keyframe: String,
    #[serde(default)]
    area_name: String,
    #[serde(default)]
    live_status: i64,
    #[serde(default)]
    live_time: Option<LiveTime>,
    #[serde(default)]
    online: i64,
}

fn non_empty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

fn positive_id(value: i64) -> Option<String> {
    (value > 0).then(|| value.to_string())
}

/// 批量接口返回的是以 UID 为键的对象；个别条目缺 uid 时才用键兜底。
///
/// live_time 在状态接口里是 Unix 秒（实测与 get_info 一致），0 表示没有开播时间；
/// 这里保留为 started_at，快速下播重开时监控才能识别出新一场。
fn status_from_item(key: String, item: StatusItem) -> LiveStatus {
    let uid = if item.uid > 0 {
        item.uid.to_string()
    } else {
        key
    };
    LiveStatus {
        uid,
        room_id: positive_id(item.room_id),
        short_id: positive_id(item.short_id),
        uname: item.uname,
        title: item.title,
        avatar_url: non_empty(item.face),
        cover_url: non_empty(item.cover_from_user).or_else(|| non_empty(item.keyframe)),
        area_name: non_empty(item.area_name),
        is_live: item.live_status == 1,
        video_loop: false,
        // 只有本场正在直播时，live_time 才是本场开播时间；离线房间即使
        // 返回了上一次的开播时间，也不能把它当成当前场次。
        started_at: if item.live_status == 1 {
            item.live_time.as_ref().and_then(LiveTime::unix)
        } else {
            None
        },
        online: (item.online >= 0).then_some(item.online as u64),
    }
}

/// 拉取一页关注列表。B 站每页最多 50 条，调用方负责翻页。
pub async fn fetch_followings(uid: &str, page: u32) -> Result<FollowingPage, PlatformError> {
    let page = page.max(1);
    let url = format!(
        "{FOLLOW_API}/x/relation/followings?vmid={uid}&pn={page}&ps={FOLLOW_PAGE_SIZE}&order=desc&order_type=attention"
    );
    let envelope: Envelope<FollowingData> =
        http::get_json("bilibili", Purpose::Follow, &url, CENTER_REFERER, &[]).await?;
    let data = unwrap_envelope(envelope, "关注列表")?;
    Ok(FollowingPage {
        total: data.total,
        page,
        page_size: FOLLOW_PAGE_SIZE,
        items: data
            .list
            .into_iter()
            .filter(|item| item.mid > 0)
            .map(|item| FollowingUser {
                uid: item.mid.to_string(),
                uname: item.uname,
                avatar_url: non_empty(item.face),
            })
            .collect(),
    })
}

async fn fetch_status_chunk(uids: &[String]) -> Result<Vec<LiveStatus>, PlatformError> {
    let url = format!("{API}/room/v1/Room/get_status_info_by_uids");
    let body = json!({ "uids": uids });
    let envelope: Envelope<BTreeMap<String, StatusItem>> = http::post_json(
        "bilibili",
        Purpose::Follow,
        &url,
        REFERER,
        "https://live.bilibili.com",
        &body,
        &[],
    )
    .await?
    .data;
    let data = unwrap_envelope(envelope, "直播状态")?;
    Ok(data
        .into_iter()
        .map(|(key, item)| status_from_item(key, item))
        .collect())
}

/// 按 UID 批量查询直播状态；每次最多 200 个 UID、每波最多 6 片。
///
/// 请求成功但响应里缺失某个 UID 只表示「没有可用的直播间信息」，不能当成离线，
/// 走原缺项规则；`failed_uids` 是请求失败的 UID，`unrequested_uids` 是因限流冷却
/// 未请求（或触发冷却）的 UID，调用方只补查未完成部分。
#[derive(Debug, Default, Clone)]
pub struct StatusBatch {
    pub statuses: Vec<LiveStatus>,
    pub failed_uids: Vec<String>,
    pub unrequested_uids: Vec<String>,
    pub cooldown: Option<u64>,
    // 仅供当前批次恢复，不能并入网络失败一起重发。
    pub(crate) rejected: Vec<String>,
}

type StatusChunkResult = (Vec<String>, Result<Vec<LiveStatus>, PlatformError>);

impl StatusBatch {
    fn collect_wave(&mut self, results: Vec<StatusChunkResult>) {
        for (chunk, result) in results {
            match result {
                Ok(mut items) => self.statuses.append(&mut items),
                Err(err) if err.is_rate_limited() || err.is_risk_blocked() => {
                    let wait = err
                        .retry_after()
                        .unwrap_or(if err.is_risk_blocked() { 120 } else { 30 })
                        .max(5);
                    self.cooldown = Some(self.cooldown.unwrap_or(0).max(wait));
                    // 触发冷却的这一片不能立刻补查，归入未完成范围等待冷却结束。
                    self.unrequested_uids.extend(chunk);
                }
                Err(err) if crate::account::recovery::signal("bilibili", &err, true) => {
                    self.rejected.extend(chunk);
                }
                Err(_) => self.failed_uids.extend(chunk),
            }
        }
    }
}

// 关注弹窗和监控共用同一状态接口。只保留限流截止，不存 Cookie、列表或跨次查询结果。
// 同账号的一轮批查结束后再放行下一轮，避免并发重开时再次命中限流。
type StatusGate = tokio::sync::Mutex<Option<std::time::Instant>>;

fn status_gate(uid: &str) -> std::sync::Arc<StatusGate> {
    use std::sync::{Arc, Mutex, OnceLock};
    static GATES: OnceLock<Mutex<BTreeMap<String, Arc<StatusGate>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    gates.retain(|_, gate| {
        Arc::strong_count(gate) > 1
            || gate
                .try_lock()
                .is_ok_and(|deadline| deadline.is_some_and(|end| end > std::time::Instant::now()))
    });
    gates.entry(uid.to_owned()).or_default().clone()
}

pub async fn fetch_live_statuses(uids: &[String]) -> Result<StatusBatch, PlatformError> {
    use crate::account::recovery;
    let session = recovery::Session::capture("bilibili");
    let gate = {
        let cookie = crate::credential::get("bilibili").unwrap_or_default();
        status_gate(crate::credential::value(&cookie, "DedeUserID").unwrap_or_default())
    };
    let batch = fetch_statuses_recovering(
        &gate,
        uids,
        |chunk| async move {
            session.check_identity("bilibili")?;
            fetch_status_chunk(&chunk).await
        },
        || async {
            let permit = recovery::recover("bilibili", session).await;
            session.check_identity("bilibili")?;
            Ok(permit)
        },
    )
    .await?;
    session.check_identity("bilibili")?;
    Ok(batch)
}

// 先释放同账号批查锁，再等待共享复验。已成功的分片不重发，第二次拒绝不递归。
async fn fetch_statuses_recovering<F, Fut, R, P>(
    gate: &StatusGate,
    uids: &[String],
    mut fetch: F,
    recover: impl FnOnce() -> R,
) -> Result<StatusBatch, PlatformError>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<LiveStatus>, PlatformError>>,
    R: std::future::Future<Output = Result<Option<P>, PlatformError>>,
{
    let now = std::time::Instant::now;
    let mut batch = fetch_statuses_guarded(gate, uids, now, &mut fetch).await?;
    if batch.rejected.is_empty() {
        return Ok(batch);
    }
    if batch.cooldown.is_none() {
        if let Some(_permit) = recover().await? {
            let rejected = std::mem::take(&mut batch.rejected);
            let mut retry = fetch_statuses_guarded(gate, &rejected, now, fetch).await?;
            batch.statuses.append(&mut retry.statuses);
            batch.failed_uids.append(&mut retry.failed_uids);
            batch.unrequested_uids.append(&mut retry.unrequested_uids);
            batch.cooldown = retry.cooldown;
            batch.rejected = retry.rejected;
        }
    }
    if !batch.rejected.is_empty()
        && batch.failed_uids.is_empty()
        && batch.statuses.is_empty()
        && batch.cooldown.is_none()
    {
        return Err(PlatformError::Upstream {
            code: -101,
            message: "登录态失效".into(),
        });
    }
    batch.failed_uids.extend(batch.rejected.iter().cloned());
    Ok(batch)
}

async fn fetch_statuses_guarded<F, Fut>(
    gate: &StatusGate,
    uids: &[String],
    now: impl Fn() -> std::time::Instant,
    fetch_chunk: F,
) -> Result<StatusBatch, PlatformError>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<LiveStatus>, PlatformError>>,
{
    let mut deadline = gate.lock().await;
    if let Some(left) = deadline
        .and_then(|until| until.checked_duration_since(now()))
        .filter(|left| !left.is_zero())
    {
        return Ok(StatusBatch {
            cooldown: Some(left.as_secs() + u64::from(left.subsec_nanos() > 0)),
            unrequested_uids: normalize_uids(uids),
            ..Default::default()
        });
    }
    let batch = fetch_live_statuses_with(uids, fetch_chunk).await?;
    *deadline = batch
        .cooldown
        .map(|seconds| now() + std::time::Duration::from_secs(seconds));
    Ok(batch)
}

fn normalize_uids(uids: &[String]) -> Vec<String> {
    uids.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// 底层 http 已对只读 POST 做一次安全换线重试；直连重试占用原本的预算，
/// 这里不再追加 400ms 二次重试，失败片原样记入 `failed_uids` 交回调用方。
async fn fetch_live_statuses_with<F, Fut>(
    uids: &[String],
    mut fetch_chunk: F,
) -> Result<StatusBatch, PlatformError>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<LiveStatus>, PlatformError>>,
{
    let unique = normalize_uids(uids);

    // 每波最多并发六片，每片最多 200 个 UID；冷却后剩余波次整段记为未请求。
    let mut out = StatusBatch::default();
    let mut cursor = 0usize;
    while cursor < unique.len() {
        if out.cooldown.is_some() {
            out.unrequested_uids
                .extend(unique[cursor..].iter().cloned());
            break;
        }
        if !out.rejected.is_empty() {
            out.rejected.extend(unique[cursor..].iter().cloned());
            break;
        }
        let wave_end = (cursor + STATUS_CHUNK * 6).min(unique.len());
        let chunks: Vec<Vec<String>> = unique[cursor..wave_end]
            .chunks(STATUS_CHUNK)
            .map(|chunk| chunk.to_vec())
            .collect();
        cursor = wave_end;
        let results = futures_util::future::join_all(chunks.into_iter().map(|chunk| {
            let fut = fetch_chunk(chunk.clone());
            async move { (chunk, fut.await) }
        }))
        .await;
        out.collect_wave(results);
    }
    Ok(out)
}

fn extract_room_number(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let Some(id) = trimmed.strip_prefix("bilibili:") {
        return (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_owned());
    }
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }

    // 只处理 B 站域名；URL 里取最后一个纯数字路径段（兼容 /blanc/123、/123?x=1）
    let url = Url::parse(trimmed).ok()?;
    if !matches!(
        url.host_str(),
        Some("live.bilibili.com")
            | Some("m.live.bilibili.com")
            | Some("www.bilibili.com")
            | Some("b23.tv")
    ) {
        return None;
    }
    url.path_segments()?
        .filter(|segment| !segment.is_empty())
        .rfind(|segment| segment.chars().all(|ch| ch.is_ascii_digit()))
        .map(|segment| segment.to_string())
}

fn build_url(host: &str, base_url: &str, extra: &str) -> Option<String> {
    if host.is_empty() || base_url.is_empty() {
        return None;
    }
    Some(format!("{host}{base_url}{extra}"))
}

/// 把 "https://d1--cn-gotcha09.bilivideo.com" 收敛成可读线路名。
fn host_label(host: &str) -> String {
    Url::parse(host)
        .ok()
        .and_then(|url| url.host_str().map(|value| value.to_string()))
        .unwrap_or_else(|| host.to_string())
}

/// 应用层用 40000 表示「最高可用」；B 站接口最高接受 30000（杜比）。
/// 实测 qn=30000 会按账号/房间权限回退到 15000 或 25000，是安全的最高探测值。
#[cfg(test)]
fn request_qn(qn: u32) -> u32 {
    request_qn_for(qn, false)
}

/// 观看保持原有 0=平台自动请求；录制时 0=跟随全局（按最高可用处理）。
/// 自定义/未知 qn（>40000 且不是 40000）不得被当成最高可用。
fn request_qn_for(qn: u32, recording: bool) -> u32 {
    if qn == 40_000 || (recording && qn == 0) {
        QN_MAX
    } else {
        qn
    }
}

fn map_format(format: &str) -> StreamFormat {
    match format {
        "flv" => StreamFormat::Flv,
        "fmp4" => StreamFormat::Hls,
        // B 站的 HLS/TS 也是 MPEG-TS 源流：既算 HLS，也要能命中「TS」偏好。
        // 之前把它归成 Hls，用户选 TS 时永远匹配不上，最后会回退到 FLV。
        "ts" => StreamFormat::HttpTs,
        _ => StreamFormat::Hls,
    }
}

fn display_format(kind: StreamFormat, raw: &str) -> String {
    match kind {
        StreamFormat::Flv => "FLV".to_string(),
        StreamFormat::Hls if raw == "fmp4" => "HLS/fMP4".to_string(),
        StreamFormat::Hls => "HLS/TS".to_string(),
        _ => raw.to_uppercase(),
    }
}

fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::H265 => "HEVC",
        Codec::Av1 => "AV1",
        Codec::Aac => "AAC",
        Codec::Unknown => "未知编码",
    }
}

fn codec_rank(codec: Option<Codec>) -> u8 {
    match codec {
        Some(Codec::H264) => 0,
        Some(Codec::H265) => 1,
        Some(Codec::Av1) => 2,
        _ => 3,
    }
}

fn group_rank(group: &StreamGroup) -> u8 {
    if group
        .candidates
        .iter()
        .any(|candidate| candidate.format == StreamFormat::Flv)
    {
        0
    } else {
        1
    }
}

fn map_codec(name: &str) -> Codec {
    match name {
        "avc" => Codec::H264,
        "hevc" => Codec::H265,
        "av1" => Codec::Av1,
        _ => Codec::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_ts_is_a_ts_source_not_a_plain_hls_source() {
        assert_eq!(map_format("flv"), StreamFormat::Flv);
        assert_eq!(map_format("fmp4"), StreamFormat::Hls);
        assert_eq!(map_format("ts"), StreamFormat::HttpTs);
    }

    #[test]
    fn missing_room_maps_to_room_not_found() {
        // 真实接口：房间不存在时 HTTP 200，code=1，data=[]。
        let envelope: RoomInfoEnvelope =
            serde_json::from_str(r#"{"code":1,"message":"未找到该房间","data":[]}"#)
                .expect("应能反序列化");
        let err = parse_room_info(envelope, "999999999").expect_err("应判定房间不存在");
        assert!(matches!(err, PlatformError::RoomNotFound(_)));
        assert_eq!(err.code(), "room_not_found");
        assert!(
            !err.to_string().contains("http"),
            "用户错误文案不应带内部接口 URL"
        );
    }

    #[test]
    fn room_info_accepts_object_payload() {
        let envelope: RoomInfoEnvelope = serde_json::from_str(
            r#"{"code":0,"message":"0","data":{"room_id":7734200,"uid":1794315001,"title":"测试"}}"#,
        )
        .expect("应能反序列化");
        let info = parse_room_info(envelope, "6").expect("正常房间应解析成功");
        assert_eq!(info.room_id, 7734200);
        assert_eq!(info.uid, 1794315001);
    }

    fn parsed_single_room(data: serde_json::Value) -> crate::platform::RoomInfo {
        let envelope: RoomInfoEnvelope =
            serde_json::from_value(serde_json::json!({"code": 0, "data": data})).unwrap();
        let parsed = parse_room_info(envelope, "6").expect("单房应解析成功");
        room_info_from_data(parsed, "主播".into(), None)
    }

    #[test]
    fn t02_single_room_title_source_distinguishes_explicit_empty_from_unknown() {
        let text = parsed_single_room(serde_json::json!({
            "room_id": 6, "live_status": 1, "title": "今晚决赛"
        }));
        assert_eq!(
            crate::scene::usable_title(&text).as_deref(),
            Some("今晚决赛")
        );
        assert!(!crate::scene::explicit_empty_title(&text));
        assert!(crate::scene::title_from_response(&text));

        for blank in ["", "   ", "\t\n"] {
            let info = parsed_single_room(serde_json::json!({
                "room_id": 6, "live_status": 1, "title": blank
            }));
            assert!(
                crate::scene::explicit_empty_title(&info),
                "存在且为纯空白的单房 title 才是明确空: {blank:?}"
            );
            assert!(crate::scene::usable_title(&info).is_none());
        }

        let offline = parsed_single_room(serde_json::json!({
            "room_id": 6, "live_status": 0, "title": ""
        }));
        assert!(!crate::scene::explicit_empty_title(&offline));
        assert!(crate::scene::usable_title(&offline).is_none());

        for data in [
            serde_json::json!({"room_id": 6, "live_status": 1}),
            serde_json::json!({"room_id": 6, "live_status": 1, "title": null}),
            serde_json::json!({"room_id": 6, "live_status": 1, "title": 123}),
            serde_json::json!({"room_id": 6, "live_status": 1, "title": "-"}),
        ] {
            let info = parsed_single_room(data);
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "缺失、null、非字符串和占位都不是明确空: {info:?}"
            );
            assert!(crate::scene::usable_title(&info).is_none());
        }
    }

    #[test]
    fn t02_batch_title_missing_null_or_placeholder_stays_unknown() {
        for (raw, expected, usable) in [
            (serde_json::json!({}), "", false),
            (serde_json::json!({"title": null}), "", false),
            (serde_json::json!({"title": 123}), "", false),
            (serde_json::json!({"title": "   "}), "   ", false),
            (serde_json::json!({"title": "-"}), "-", false),
            (serde_json::json!({"title": "今晚决赛"}), "今晚决赛", true),
        ] {
            let item: StatusItem = serde_json::from_value(raw).expect("列表缺标签不应解析失败");
            let status = status_from_item("6".into(), item);
            assert_eq!(status.title, expected);
            let mut extra = serde_json::json!({});
            crate::scene::mark_title_from_response(&mut extra, !status.title.trim().is_empty());
            let info = crate::platform::RoomInfo {
                host_name: status.uname.clone(),
                room_name: status.title.clone(),
                avatar_url: None,
                cover_url: None,
                area_name: None,
                is_live: true,
                started_at: None,
                online: None,
                stable_id: None,
                extra,
            };
            assert_eq!(crate::scene::usable_title(&info).is_some(), usable);
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "列表空白不能当成单房明确空标题"
            );
        }
    }

    #[test]
    fn maps_highest_sentinel_to_dolby_probe() {
        assert_eq!(request_qn(40_000), QN_MAX);
        assert_eq!(request_qn(QN_MAX), QN_MAX);
        assert_eq!(request_qn(20_000), 20_000);
        assert_eq!(request_qn(QN_ORIGIN), QN_ORIGIN);
        assert_eq!(request_qn(0), 0);
    }

    #[test]
    fn recording_follow_global_requests_high_but_watching_keeps_auto() {
        assert_eq!(request_qn_for(0, true), QN_MAX);
        assert_eq!(request_qn_for(0, false), 0);
        assert_eq!(request_qn_for(40_000, true), QN_MAX);
        assert_eq!(request_qn_for(25_000, true), 25_000);
        assert_eq!(request_qn_for(106_000, true), 106_000);
        assert_eq!(request_qn(40_000), QN_MAX);
    }

    fn qn_desc_item(value: serde_json::Value) -> QnDesc {
        serde_json::from_value(value).expect("qn desc fixture")
    }

    #[test]
    fn av1_only_tier_keeps_av1_codec_and_reason() {
        let mut catalog = QualityCatalog::default();
        catalog.add_qn_desc(&qn_desc_item(
            serde_json::json!({"qn": 15000, "desc": "2K"}),
        ));
        let mut caps = StreamCapabilities::default();
        caps.accepted.insert(15_000);
        caps.qn_codecs.insert(15_000, BTreeSet::from(["av1"]));
        let qualities = build_qualities(&catalog, &caps, 15_000, true, None);
        let tier = qualities
            .iter()
            .find(|quality| quality.qn == 15_000)
            .expect("2K 档应保留");
        assert_eq!(tier.codec.as_deref(), Some("av1"));
        assert_eq!(tier.codecs, vec!["av1".to_string()]);
        assert_eq!(tier.short_label.as_deref(), Some("2K"));
        assert_eq!(tier.hint.as_deref(), Some("AV1"));
        assert!(tier.available);
        assert_eq!(tier.unavailable_reason, None);
        assert_eq!(tier.rank_kbps, None);
    }

    #[test]
    fn failed_high_probe_fallback_keeps_known_quality_menu_and_grant() {
        let accepted = BTreeSet::from([10_000, 400, 250]);
        let actual = BTreeSet::new();
        assert!(!quality_available(400, &accepted, &actual, 250, true));
        assert!(quality_available(400, &accepted, &actual, 10_000, false));
        assert!(quality_available(10_000, &accepted, &actual, 10_000, false));
        // 探测失败时不能断言权限限制，原因保持未知。
        assert_eq!(
            unavailable_reason(400, false, &accepted, &actual, false),
            None
        );
    }

    #[test]
    fn caps_quality_availability_to_high_probe_grant() {
        let accepted = BTreeSet::from([25_000, 15_000, 10_000, 400, 250, 150]);
        let actual = BTreeSet::new();
        assert!(quality_available(25_000, &accepted, &actual, 25_000, true));
        assert!(quality_available(15_000, &accepted, &actual, 25_000, true));
        assert!(quality_available(10_000, &accepted, &actual, 10_000, true));
        assert!(!quality_available(15_000, &accepted, &actual, 10_000, true));
        assert!(!quality_available(15_000, &accepted, &actual, 250, true));
        assert!(!quality_available(400, &accepted, &actual, 250, true));
        assert!(quality_available(250, &accepted, &actual, 250, true));
        // 实际返回的档位有地址依据，即使 accept_qn 未列出也应可选。
        let actual_returned = BTreeSet::from([10_000]);
        assert!(quality_available(
            10_000,
            &accepted,
            &actual_returned,
            250,
            true
        ));
        assert_eq!(
            unavailable_reason(15_000, false, &accepted, &actual, true),
            Some("unavailable".to_string())
        );
        // 高档探测失败时退回旧规则，不能把未知的高档直接标灰。
        assert!(quality_available(15_000, &accepted, &actual, 10_000, false));
        assert!(!quality_available(15_000, &accepted, &actual, 250, false));
        assert_eq!(
            unavailable_reason(15_000, false, &accepted, &actual, false),
            None
        );
    }

    fn playinfo(raw: &str) -> (i64, PlayUrl) {
        let data: PlayInfoData = serde_json::from_str(raw).expect("playinfo fixture");
        let live_status = data.live_status;
        let playurl = data
            .playurl_info
            .expect("fixture 应带 playurl_info")
            .playurl;
        (live_status, playurl)
    }

    fn playurl_from_value(value: serde_json::Value) -> (i64, PlayUrl) {
        let data: PlayInfoData = serde_json::from_value(value).expect("playinfo fixture");
        let live_status = data.live_status;
        let playurl = data
            .playurl_info
            .expect("fixture 应带 playurl_info")
            .playurl;
        (live_status, playurl)
    }

    #[test]
    fn explicit_empty_raw_stream_is_stream_not_ready_only_when_live() {
        let (live, base) =
            playinfo(r#"{"live_status":1,"playurl_info":{"playurl":{"stream":[]}}}"#);
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::StreamNotReady(_)
        ));

        let (live, base) = playinfo(
            r#"{"live_status":1,"playurl_info":{"playurl":{"stream":[{"format":[{"codec":[{"base_url":"https://cdn.example/live","url_info":[]}]}]}]}}}"#,
        );
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::StreamNotReady(_)
        ));

        // 非在播响应即使地址列表为空，也仍是未开播。
        let (live, base) =
            playinfo(r#"{"live_status":0,"playurl_info":{"playurl":{"stream":[]}}}"#);
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::NotLive
        ));
    }

    #[test]
    fn missing_or_malformed_or_nonempty_stream_fields_are_not_stream_not_ready() {
        let (live, base) = playinfo(r#"{"live_status":1,"playurl_info":{"playurl":{}}}"#);
        assert!(!playurl_has_explicit_empty_addresses(&base));
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::Parse(_)
        ));

        let (live, base) = playinfo(
            r#"{"live_status":1,"playurl_info":{"playurl":{"stream":[{"format":[{"codec":[{"base_url":"https://cdn.example/live"}]}]}]}}}"#,
        );
        assert!(!playurl_has_explicit_empty_addresses(&base));
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::Parse(_)
        ));

        // 一条 codec 显式空、另一条缺 url_info：存在缺字段歧义，不能归为未就绪。
        let (live, base) = playinfo(
            r#"{"live_status":1,"playurl_info":{"playurl":{"stream":[{"format":[{"codec":[{"url_info":[]},{"base_url":"https://cdn.example/live"}]}]}]}}}"#,
        );
        assert!(!playurl_has_explicit_empty_addresses(&base));
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::Parse(_)
        ));

        // 原始地址列表非空但主机不可用：属于原有解析失败，不能当成地址未生成。
        let (live, base) = playinfo(
            r#"{"live_status":1,"playurl_info":{"playurl":{"stream":[{"format":[{"codec":[{"base_url":"","url_info":[{"host":"","extra":"?a=1"}]}]}]}]}}}"#,
        );
        assert!(!playurl_has_explicit_empty_addresses(&base));
        assert!(matches!(
            empty_stream_plan_error(live, &base),
            PlatformError::Parse(_)
        ));
    }

    #[test]
    fn builds_room_catalog_from_high_probe() {
        let mut catalog = QualityCatalog::default();
        for (qn, desc) in [
            (30_000, "杜比"),
            (25_000, "原画真彩"),
            (15_000, "2K"),
            (10_000, "原画"),
            (250, "超清"),
        ] {
            catalog.add_qn_desc(&qn_desc_item(serde_json::json!({"qn": qn, "desc": desc})));
        }
        let caps = StreamCapabilities {
            accepted: BTreeSet::from([30_000, 25_000, 15_000, 10_000, 250]),
            qn_codecs: BTreeMap::from([
                (30_000, BTreeSet::from(["h265"])),
                (25_000, BTreeSet::from(["h265"])),
                (15_000, BTreeSet::from(["h264"])),
                (10_000, BTreeSet::from(["h264", "h265", "av1"])),
                (250, BTreeSet::from(["h264"])),
            ]),
            ..Default::default()
        };
        let qualities = build_qualities(&catalog, &caps, 25_000, true, None);
        assert_eq!(qualities.first().map(|q| q.qn), Some(30_000));
        let by_qn = |qn: u32| qualities.iter().find(|q| q.qn == qn).expect("档位应存在");
        assert_eq!(by_qn(30_000).hint.as_deref(), Some("HEVC"));
        assert!(!by_qn(30_000).hint.as_deref().unwrap_or("").contains("杜比"));
        assert!(!by_qn(30_000).available, "超过探测到的 25000 上限");
        assert_eq!(
            by_qn(30_000).unavailable_reason.as_deref(),
            Some("unavailable")
        );
        assert!(by_qn(25_000).available);
        assert!(by_qn(15_000).available);
        assert_eq!(by_qn(10_000).codec.as_deref(), Some("h264"));
        assert_eq!(
            by_qn(10_000).codecs,
            vec!["h264".to_string(), "h265".to_string(), "av1".to_string()]
        );
        assert_eq!(by_qn(10_000).hint.as_deref(), Some("HEVC · AV1"));
    }

    #[test]
    fn bilibili_27183290_detailed_names_candidates_and_catalog_filter() {
        let fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {
                        "qn": 30000,
                        "desc": "杜比",
                        "media_base_desc": {"detail_desc": {"desc": "杜比全景声", "tag": "杜比"}}
                    },
                    {
                        "qn": 25000,
                        "desc": "原画真彩",
                        "extra": {"media_base_desc": {"detail_desc": {"desc": "2K 原画", "tag": "高帧率"}}}
                    },
                    {"qn": 15000, "desc": "2K"},
                    {
                        "qn": 10000,
                        "desc": "原画",
                        "media_base_desc": {"detail_desc": {"desc": "1080P 高码率", "tag": "高帧率"}}
                    },
                    {
                        "qn": 400,
                        "desc": "蓝光",
                        "media_base_desc": {"detail_desc": {"desc": "1080P 蓝光", "tag": ""}}
                    },
                    {
                        "qn": 250,
                        "desc": "超清",
                        "media_base_desc": {"detail_desc": {"desc": "720P 超清", "tag": ""}}
                    }
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [
                        {
                            "format_name": "flv",
                            "codec": [
                                {
                                    "codec_name": "hevc",
                                    "current_qn": 25000,
                                    "accept_qn": [30000, 25000, 10000, 400, 250],
                                    "base_url": "/live/25000-hevc.flv",
                                    "url_info": [{"host": "https://cdn1.example", "extra": "?a=1"}],
                                    "media_info": {"width": 2560, "height": 1440, "realtime_avg_bw": 1000000}
                                },
                                {
                                    "codec_name": "avc",
                                    "current_qn": 10000,
                                    "accept_qn": [10000, 400, 250],
                                    "base_url": "/live/10000-avc.flv",
                                    "url_info": [{"host": "https://cdn1.example", "extra": "?a=2"}],
                                    "media_info": {"width": 1920, "height": 1080, "realtime_avg_bw": 500000}
                                },
                                {
                                    "codec_name": "av1",
                                    "current_qn": 10000,
                                    "accept_qn": [10000, 400, 250],
                                    "base_url": "/live/10000-av1.flv",
                                    "url_info": [{"host": "https://cdn1.example", "extra": "?a=3"}],
                                    "media_info": {"width": 1920, "height": 1080, "realtime_avg_bw": 450000}
                                }
                            ]
                        },
                        {
                            "format_name": "fmp4",
                            "codec": [{
                                "codec_name": "hevc",
                                "current_qn": 25000,
                                "accept_qn": [30000, 25000, 10000, 400, 250],
                                "base_url": "/live/25000-hevc.m4s",
                                "url_info": [{"host": "https://cdn1.example", "extra": "?a=4"}],
                                "media_info": {"width": 2560, "height": 1440, "realtime_avg_bw": 1000000}
                            }]
                        }
                    ]
                }]
            }}
        });
        let (_, base) = playurl_from_value(fixture.clone());
        let (_, quality) = playurl_from_value(fixture);
        let plan = build_stream_plan(&base, &quality, true, None, 1).expect("27183290 plan");

        let qns: Vec<u32> = plan.qualities.iter().map(|q| q.qn).collect();
        assert_eq!(qns, vec![30_000, 25_000, 10_000, 400, 250]);
        assert!(
            !plan.qualities.iter().any(|q| q.qn == 15_000),
            "房间字典外或未提供的 15000 应默认隐藏"
        );
        let by_qn = |qn: u32| {
            plan.qualities
                .iter()
                .find(|q| q.qn == qn)
                .expect("档位应存在")
        };

        let tier_2k = by_qn(25_000);
        assert_eq!(tier_2k.label, "2K 原画（高帧率）");
        assert_eq!(tier_2k.short_label.as_deref(), Some("2K 原画"));
        assert_eq!(tier_2k.hint.as_deref(), Some("HEVC"));
        assert_eq!(tier_2k.codec.as_deref(), Some("h265"));
        assert_eq!(tier_2k.codecs, vec!["h265".to_string()]);
        assert!(tier_2k.available);
        assert_eq!(tier_2k.unavailable_reason, None);
        assert_eq!(tier_2k.rank_kbps, None);

        let tier_1080 = by_qn(10_000);
        assert_eq!(tier_1080.label, "1080P 高码率（高帧率）");
        assert_eq!(tier_1080.short_label.as_deref(), Some("1080P 高码率"));
        assert_eq!(tier_1080.codec.as_deref(), Some("h264"));
        assert!(tier_1080.codecs.iter().any(|codec| codec == "h264"));
        assert!(tier_1080.codecs.iter().any(|codec| codec == "av1"));
        let hint_1080 = tier_1080.hint.as_deref().unwrap_or("");
        assert!(!hint_1080.contains("高帧率"), "hint 不重复 label 标签");
        assert!(!hint_1080.is_empty());
        assert!(tier_1080.available);

        assert_eq!(by_qn(400).label, "1080P 蓝光");
        assert_eq!(by_qn(400).short_label.as_deref(), Some("1080P 蓝光"));
        assert_eq!(by_qn(250).label, "720P 超清");
        assert_eq!(by_qn(250).short_label.as_deref(), Some("720P 超清"));

        let dolby = by_qn(30_000);
        assert_eq!(dolby.label, "杜比全景声");
        assert!(!dolby.available);
        assert_eq!(dolby.unavailable_reason.as_deref(), Some("unavailable"));
        assert!(!dolby.hint.as_deref().unwrap_or("").contains("杜比"));
        assert!(dolby.hint.as_deref().unwrap_or("").contains("HEVC"));

        let candidates: Vec<_> = plan
            .groups
            .iter()
            .flat_map(|group| group.candidates.iter())
            .collect();
        let hevc_flv = candidates
            .iter()
            .find(|candidate| {
                candidate.attrs.get("qn").map(String::as_str) == Some("25000")
                    && candidate.attrs.get("format").map(String::as_str) == Some("flv")
                    && candidate.attrs.get("codec").map(String::as_str) == Some("hevc")
            })
            .expect("25000 HEVC FLV 候选应存在");
        assert_eq!(hevc_flv.name, "2K 原画（高帧率） · FLV · HEVC");
        assert_eq!(hevc_flv.format, StreamFormat::Flv);
        assert_eq!(hevc_flv.codec, Some(Codec::H265));
        assert_eq!(hevc_flv.weight, 25_000.0);
        assert_eq!(
            hevc_flv.attrs.get("label").map(String::as_str),
            Some("2K 原画（高帧率）")
        );
        assert_eq!(
            hevc_flv.attrs.get("qnDesc").map(String::as_str),
            Some("2K 原画（高帧率）")
        );
        assert_eq!(
            hevc_flv.attrs.get("protocol").map(String::as_str),
            Some("http_stream")
        );
        assert_eq!(
            hevc_flv.attrs.get("videoType").map(String::as_str),
            Some("regular")
        );
        assert!(hevc_flv
            .attrs
            .get("acceptQn")
            .is_some_and(|value| value.contains("25000")));

        let avc_flv = candidates
            .iter()
            .find(|candidate| {
                candidate.attrs.get("qn").map(String::as_str) == Some("10000")
                    && candidate.attrs.get("codec").map(String::as_str) == Some("avc")
            })
            .expect("10000 H.264 候选应存在");
        assert_eq!(avc_flv.name, "1080P 高码率（高帧率） · FLV · H.264");
        assert_eq!(avc_flv.codec, Some(Codec::H264));
        assert_eq!(
            avc_flv.attrs.get("label").map(String::as_str),
            Some("1080P 高码率（高帧率）")
        );
        assert_eq!(
            avc_flv.attrs.get("videoType").map(String::as_str),
            Some("regular")
        );

        let av1_flv = candidates
            .iter()
            .find(|candidate| {
                candidate.attrs.get("qn").map(String::as_str) == Some("10000")
                    && candidate.attrs.get("codec").map(String::as_str) == Some("av1")
            })
            .expect("10000 AV1 候选应存在");
        assert_eq!(av1_flv.name, "1080P 高码率（高帧率） · FLV · AV1");
        assert_eq!(av1_flv.codec, Some(Codec::Av1));

        let hevc_hls = candidates
            .iter()
            .find(|candidate| {
                candidate.attrs.get("qn").map(String::as_str) == Some("25000")
                    && candidate.attrs.get("format").map(String::as_str) == Some("fmp4")
            })
            .expect("25000 HEVC fMP4 候选应存在");
        assert_eq!(hevc_hls.name, "2K 原画（高帧率） · HLS/fMP4 · HEVC");
    }

    #[test]
    fn retains_requested_missing_tier_as_disabled() {
        let fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {"qn": 15000, "desc": "2K"},
                    {"qn": 10000, "desc": "原画"},
                    {"qn": 250, "desc": "超清"}
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "avc",
                            "current_qn": 250,
                            "accept_qn": [10000, 250],
                            "base_url": "/live/250.flv",
                            "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                        }]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(fixture.clone());
        let (_, quality) = playurl_from_value(fixture);
        let default_plan = build_stream_plan(&base, &quality, true, None, 1).unwrap();
        assert!(!default_plan.qualities.iter().any(|q| q.qn == 15_000));

        let plan = build_stream_plan(&base, &quality, true, Some(15_000), 1).unwrap();
        let missing = plan
            .qualities
            .iter()
            .find(|quality| quality.qn == 15_000)
            .expect("请求中的缺失档应保留为禁用项");
        assert_eq!(missing.label, "2K");
        assert_eq!(missing.short_label.as_deref(), Some("2K"));
        assert!(!missing.available);
        assert_eq!(missing.unavailable_reason.as_deref(), Some("unavailable"));
        assert!(missing.codecs.is_empty());
        assert_eq!(missing.codec, None);

        let unknown_plan = build_stream_plan(&base, &quality, true, Some(88_888), 1).unwrap();
        let unknown = unknown_plan
            .qualities
            .iter()
            .find(|quality| quality.qn == 88_888)
            .expect("请求的未知档应保留");
        assert_eq!(unknown.label, "画质待确认");
        assert_eq!(unknown.short_label, None);
        assert!(!unknown.available);
        assert_eq!(unknown.unavailable_reason.as_deref(), Some("unavailable"));
    }

    #[test]
    fn falls_back_to_simple_name_and_placeholder_without_detail_desc() {
        let fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [{"qn": 25000, "desc": "原画真彩"}],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [
                            {
                                "codec_name": "hevc",
                                "current_qn": 25000,
                                "accept_qn": [25000, 20000],
                                "base_url": "/live/25000.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                            },
                            {
                                "codec_name": "hevc",
                                "current_qn": 20000,
                                "accept_qn": [25000, 20000],
                                "base_url": "/live/20000.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                            }
                        ]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(fixture.clone());
        let (_, quality) = playurl_from_value(fixture);
        let plan = build_stream_plan(&base, &quality, true, None, 1).unwrap();
        let named = plan.qualities.iter().find(|q| q.qn == 25_000).unwrap();
        assert_eq!(named.label, "原画真彩");
        assert_eq!(named.short_label.as_deref(), Some("原画真彩"));
        let unnamed = plan.qualities.iter().find(|q| q.qn == 20_000).unwrap();
        assert_eq!(unnamed.label, "画质待确认");
        assert_eq!(unnamed.short_label, None);
        let unknown_candidate = plan
            .groups
            .iter()
            .flat_map(|group| group.candidates.iter())
            .find(|candidate| candidate.attrs.get("qn").map(String::as_str) == Some("20000"))
            .expect("20000 候选应存在");
        assert_eq!(unknown_candidate.name, "画质待确认 · FLV · HEVC");
        assert_eq!(
            unknown_candidate.attrs.get("label").map(String::as_str),
            Some("画质待确认")
        );
        assert_eq!(
            unknown_candidate.attrs.get("qn").map(String::as_str),
            Some("20000"),
            "平台原始 qn 仅保留在内部属性"
        );
    }

    #[test]
    fn deduplicates_tags_and_never_repeats_label_in_hint() {
        let fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [{
                    "qn": 25000,
                    "desc": "原画真彩",
                    "media_base_desc": {
                        "detail_desc": {"desc": "2K 原画", "tag": "高帧率, 高帧率, HEVC"}
                    }
                }],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "hevc",
                            "current_qn": 25000,
                            "accept_qn": [25000],
                            "base_url": "/live/25000.flv",
                            "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                        }]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(fixture.clone());
        let (_, quality) = playurl_from_value(fixture);
        let plan = build_stream_plan(&base, &quality, true, None, 1).unwrap();
        let tier = plan.qualities.iter().find(|q| q.qn == 25_000).unwrap();
        assert_eq!(tier.label, "2K 原画（高帧率 · HEVC）");
        assert_eq!(tier.label.matches("高帧率").count(), 1);
        assert_eq!(tier.short_label.as_deref(), Some("2K 原画"));
        assert_eq!(tier.hint, None, "HEVC 已在 label 中，不再重复");
    }

    #[test]
    fn duplicate_qn_matches_video_type_and_never_overwrites_first_name() {
        let fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {
                        "qn": 10000,
                        "desc": "原画",
                        "support_hdr": true,
                        "media_base_desc": {"detail_desc": {"desc": "1080P 原画", "tag": ""}}
                    },
                    {
                        "qn": 10000,
                        "desc": "HDR 原画",
                        "hdr_desc": "HDR",
                        "media_base_desc": {"detail_desc": {"desc": "1080P HDR", "tag": "HDR"}}
                    },
                    {
                        "qn": 10000,
                        "desc": "同编号覆盖项",
                        "media_base_desc": {"detail_desc": {"desc": "错误覆盖名称", "tag": ""}}
                    }
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [
                            {
                                "codec_name": "avc",
                                "current_qn": 10000,
                                "accept_qn": [10000],
                                "base_url": "/live/sdr.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}],
                                "support_hdr": true
                            },
                            {
                                "codec_name": "hevc",
                                "current_qn": 10000,
                                "accept_qn": [10000],
                                "base_url": "/live/hdr.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}],
                                "hdr_desc": "HDR"
                            }
                        ]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(fixture.clone());
        let (_, quality) = playurl_from_value(fixture.clone());
        let plan = build_stream_plan(&base, &quality, true, None, 1).unwrap();
        assert_eq!(plan.qualities.len(), 1, "同 qn 只展示一个可回选档位");
        let tier = &plan.qualities[0];
        // 同编号不能分别请求两个版本时，菜单优先代表能回选的普通档。
        assert_eq!(tier.label, "1080P 原画");
        assert!(!tier.label.contains("错误覆盖"));
        assert!(!tier.label.contains("HDR"));
        let candidates: Vec<_> = plan
            .groups
            .iter()
            .flat_map(|group| group.candidates.iter())
            .collect();
        let sdr = candidates
            .iter()
            .find(|candidate| candidate.attrs.get("codec").map(String::as_str) == Some("avc"))
            .expect("SDR 候选应存在");
        assert_eq!(sdr.name, "1080P 原画 · FLV · H.264");
        assert_eq!(
            sdr.attrs.get("label").map(String::as_str),
            Some("1080P 原画")
        );
        assert_eq!(
            sdr.attrs.get("videoType").map(String::as_str),
            Some("regular")
        );
        let hdr = candidates
            .iter()
            .find(|candidate| candidate.attrs.get("codec").map(String::as_str) == Some("hevc"))
            .expect("HDR 候选应存在");
        assert_eq!(hdr.name, "1080P HDR · FLV · HEVC");
        assert_eq!(
            hdr.attrs.get("label").map(String::as_str),
            Some("1080P HDR")
        );
        assert_eq!(hdr.attrs.get("videoType").map(String::as_str), Some("hdr"));

        // 没有 HDR 实际流时，菜单稳定保留先出现的普通版本，不被后出现的同编号覆盖。
        let mut regular_fixture = fixture.clone();
        regular_fixture["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"]
            .as_array_mut()
            .unwrap()
            .pop();
        let (_, regular_base) = playurl_from_value(regular_fixture.clone());
        let (_, regular_quality) = playurl_from_value(regular_fixture);
        let regular_plan =
            build_stream_plan(&regular_base, &regular_quality, true, None, 1).unwrap();
        let regular_tier = regular_plan
            .qualities
            .iter()
            .find(|quality| quality.qn == 10_000)
            .unwrap();
        assert_eq!(regular_tier.label, "1080P 原画");
    }

    #[test]
    fn detailed_base_name_wins_over_simple_high_name_and_never_crosses_video_type() {
        let base_fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {
                        "qn": 25000,
                        "desc": "原画真彩",
                        "media_base_desc": {"detail_desc": {"desc": "2K 原画", "tag": "高帧率"}}
                    },
                    {
                        "qn": 10000,
                        "desc": "HDR 原画",
                        "hdr_desc": "HDR",
                        "media_base_desc": {"detail_desc": {"desc": "1080P HDR", "tag": "HDR"}}
                    }
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [
                            {
                                "codec_name": "hevc",
                                "current_qn": 25000,
                                "accept_qn": [25000],
                                "base_url": "/live/25000.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                            },
                            {
                                "codec_name": "avc",
                                "current_qn": 10000,
                                "accept_qn": [25000, 10000],
                                "base_url": "/live/10000.flv",
                                "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                            }
                        ]
                    }]
                }]
            }}
        });
        let high_fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {"qn": 25000, "desc": "原画真彩"},
                    {"qn": 10000, "desc": "原画"}
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "hevc",
                            "current_qn": 25000,
                            "accept_qn": [25000, 10000],
                            "base_url": "/live/25000-high.flv",
                            "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                        }]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(base_fixture);
        let (_, high) = playurl_from_value(high_fixture);
        let plan = build_stream_plan(&base, &high, true, None, 1).unwrap();
        let by_qn = |qn: u32| plan.qualities.iter().find(|q| q.qn == qn).unwrap();
        // 高档响应只有简名时，同类型普通档采用基础响应的详细名。
        assert_eq!(by_qn(25_000).label, "2K 原画（高帧率）");
        assert_eq!(by_qn(25_000).short_label.as_deref(), Some("2K 原画"));
        // 同编号另一版本（HDR）的详细名不能拿来命名普通 10000 档。
        assert_eq!(by_qn(10_000).label, "原画");
        assert_eq!(by_qn(10_000).short_label.as_deref(), Some("原画"));
        let candidates: Vec<_> = plan
            .groups
            .iter()
            .flat_map(|group| group.candidates.iter())
            .collect();
        let two_k = candidates
            .iter()
            .find(|candidate| candidate.attrs.get("qn").map(String::as_str) == Some("25000"))
            .expect("25000 候选应存在");
        assert_eq!(two_k.name, "2K 原画（高帧率） · FLV · HEVC");
        assert_eq!(
            two_k.attrs.get("videoType").map(String::as_str),
            Some("regular")
        );
        let regular_1080 = candidates
            .iter()
            .find(|candidate| candidate.attrs.get("qn").map(String::as_str) == Some("10000"))
            .expect("10000 候选应存在");
        assert_eq!(regular_1080.name, "原画 · FLV · H.264");
        assert_eq!(
            regular_1080.attrs.get("videoType").map(String::as_str),
            Some("regular")
        );
    }

    #[test]
    fn high_probe_current_qn_without_address_is_not_grant_evidence() {
        let base_fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {
                        "qn": 25000,
                        "desc": "原画真彩",
                        "media_base_desc": {"detail_desc": {"desc": "2K 原画", "tag": "高帧率"}}
                    },
                    {
                        "qn": 10000,
                        "desc": "原画",
                        "media_base_desc": {"detail_desc": {"desc": "1080P 原画", "tag": ""}}
                    }
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "avc",
                            "current_qn": 10000,
                            "accept_qn": [25000, 10000],
                            "base_url": "/live/10000.flv",
                            "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                        }]
                    }]
                }]
            }}
        });
        let high_fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {"qn": 25000, "desc": "原画真彩"},
                    {"qn": 10000, "desc": "原画"}
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "hevc",
                            "current_qn": 25000,
                            "accept_qn": [25000, 10000],
                            "base_url": "/live/25000-no-url.flv",
                            "url_info": []
                        }]
                    }]
                }]
            }}
        });
        let (_, base) = playurl_from_value(base_fixture);
        let (_, high) = playurl_from_value(high_fixture);
        let plan = build_stream_plan(&base, &high, true, None, 1).unwrap();
        let by_qn = |qn: u32| plan.qualities.iter().find(|q| q.qn == qn).unwrap();
        assert_eq!(by_qn(25_000).label, "2K 原画（高帧率）");
        assert!(
            !by_qn(25_000).available,
            "无可用地址的 current_qn 不能把实授上限抬到 25000"
        );
        assert_eq!(
            by_qn(25_000).unavailable_reason.as_deref(),
            Some("unavailable")
        );
        assert!(by_qn(10_000).available);
        assert_eq!(by_qn(10_000).unavailable_reason, None);
        assert!(plan.qualities.iter().all(|quality| matches!(
            quality.unavailable_reason.as_deref(),
            None | Some("unavailable")
        )));
    }

    #[test]
    fn failed_or_empty_high_probe_keeps_base_qualities_without_unverified_reason() {
        let base_fixture = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {
                "g_qn_desc": [
                    {"qn": 30000, "desc": "杜比"},
                    {"qn": 25000, "desc": "原画真彩"},
                    {"qn": 10000, "desc": "原画"},
                    {"qn": 400, "desc": "蓝光"},
                    {"qn": 250, "desc": "超清"}
                ],
                "stream": [{
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [{
                            "codec_name": "avc",
                            "current_qn": 250,
                            "accept_qn": [30000, 25000, 10000, 400, 250],
                            "base_url": "/live/250.flv",
                            "url_info": [{"host": "https://cdn1.example", "extra": ""}]
                        }]
                    }]
                }]
            }}
        });
        let empty_high = serde_json::json!({
            "live_status": 1,
            "playurl_info": {"playurl": {"stream": [], "g_qn_desc": []}}
        });
        let (_, base) = playurl_from_value(base_fixture);
        let (_, high) = playurl_from_value(empty_high);
        let plan = build_stream_plan(&base, &high, true, None, 1)
            .expect("高档探测为空时应安全退回基础响应");
        let qns: Vec<u32> = plan.qualities.iter().map(|q| q.qn).collect();
        assert_eq!(qns, vec![30_000, 25_000, 10_000, 400, 250]);
        let by_qn = |qn: u32| plan.qualities.iter().find(|q| q.qn == qn).unwrap();
        assert_eq!(by_qn(250).label, "超清");
        assert!(by_qn(250).available);
        for qn in [30_000, 25_000, 10_000, 400] {
            assert!(!by_qn(qn).available);
            assert_eq!(by_qn(qn).unavailable_reason, None, "探测失败不推断权限限制");
        }
        let candidate = plan
            .groups
            .iter()
            .flat_map(|group| group.candidates.iter())
            .find(|candidate| candidate.attrs.get("qn").map(String::as_str) == Some("250"))
            .expect("基础响应普通档候选应保留");
        assert_eq!(candidate.name, "超清 · FLV · H.264");
    }

    #[test]
    fn mixed_wave_preserves_success_after_throttled_chunk() {
        let mut batch = StatusBatch::default();
        let item = status_from_item(
            "123".into(),
            serde_json::from_value(serde_json::json!({})).unwrap(),
        );
        batch.collect_wave(vec![
            (
                vec!["1".into()],
                Err(PlatformError::Throttled { retry_after: 75 }),
            ),
            (vec!["123".into()], Ok(vec![item])),
        ]);
        assert_eq!(batch.statuses.len(), 1);
        assert_eq!(batch.cooldown, Some(75));
        assert_eq!(batch.unrequested_uids, vec!["1".to_string()]);
        assert!(batch.failed_uids.is_empty());
    }

    fn status_for(uid: &str) -> LiveStatus {
        status_from_item(
            uid.to_string(),
            serde_json::from_value(serde_json::json!({ "uid": uid.parse::<i64>().unwrap_or(0) }))
                .unwrap(),
        )
    }

    fn rejected_chunk() -> PlatformError {
        PlatformError::Upstream {
            code: -101,
            message: String::new(),
        }
    }

    #[tokio::test]
    async fn mixed_auth_wave_only_replays_rejected_and_unsent_chunks() {
        let gate = StatusGate::default();
        let uids: Vec<_> = (1..=2400).map(|id| id.to_string()).collect();
        let ordered = normalize_uids(&uids);
        let mut calls = Vec::new();
        let checked = std::cell::Cell::new(false);
        let result = fetch_statuses_recovering(
            &gate,
            &uids,
            |chunk| {
                let i = calls.len();
                calls.push(chunk.clone());
                assert_eq!(checked.get(), i >= 6);
                async move {
                    match i {
                        1 => Err(PlatformError::Network("reset".into())),
                        2 => Err(rejected_chunk()),
                        _ => Ok(chunk.iter().map(|uid| status_for(uid)).collect()),
                    }
                }
            },
            || async {
                assert!(gate.try_lock().is_ok(), "复验期间应释放批查锁");
                assert!(!checked.replace(true));
                Ok(Some(()))
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.len(), 13);
        assert_eq!(calls[6], ordered[400..600]);
        assert_eq!(calls[7..].concat(), ordered[1200..]);
        assert_eq!(result.failed_uids, ordered[200..400]);
        assert_eq!(result.statuses.len(), 2200);
        assert_eq!(
            result
                .statuses
                .iter()
                .map(|s| &s.uid)
                .collect::<BTreeSet<_>>()
                .len(),
            2200
        );
        assert!(result.unrequested_uids.is_empty());
    }

    #[tokio::test]
    async fn mixed_network_and_auth_failures_only_mark_rejected_chunks() {
        let uids: Vec<_> = (1..=400).map(|id| id.to_string()).collect();
        let mut calls = 0;
        let batch = fetch_statuses_recovering(
            &StatusGate::default(),
            &uids,
            |_| {
                calls += 1;
                let first = calls == 1;
                async move {
                    Err(if first {
                        PlatformError::Network("reset".into())
                    } else {
                        rejected_chunk()
                    })
                }
            },
            || std::future::ready(Ok(None::<()>)),
        )
        .await
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(batch.failed_uids.len(), 400);
        assert_eq!(batch.rejected.len(), 200);
        assert_eq!(batch.rejected, batch.failed_uids[200..]);
    }

    #[tokio::test]
    async fn auth_wave_honors_cooldown_account_change_and_single_retry() {
        let uids: Vec<_> = (1..=1400).map(|id| id.to_string()).collect();
        let mut calls = 0;
        let batch = fetch_statuses_recovering(
            &StatusGate::default(),
            &uids,
            |_| {
                calls += 1;
                let i = calls;
                async move {
                    Err(if i == 1 {
                        PlatformError::Throttled { retry_after: 60 }
                    } else {
                        rejected_chunk()
                    })
                }
            },
            || std::future::ready(Ok(Some(()))),
        )
        .await
        .unwrap();
        assert_eq!(calls, 6);
        assert_eq!(batch.cooldown, Some(60));
        assert_eq!(batch.failed_uids.len(), 1000);
        assert_eq!(batch.unrequested_uids.len(), 400);
        for changed in [true, false] {
            let mut calls = 0;
            let err = fetch_statuses_recovering(
                &StatusGate::default(),
                &uids,
                |_| {
                    calls += 1;
                    async { Err(rejected_chunk()) }
                },
                || async {
                    if changed {
                        Err(PlatformError::AccountChanged)
                    } else {
                        Ok(Some(()))
                    }
                },
            )
            .await
            .unwrap_err();
            assert_eq!(calls, if changed { 6 } else { 12 });
            assert_eq!(err.is_auth_expired(), !changed);
            assert_eq!(matches!(err, PlatformError::AccountChanged), changed);
        }
    }

    #[tokio::test]
    async fn failed_chunk_is_reported_once_and_only_unfinished_range_is_retried() {
        let uids: Vec<String> = (1..=450).map(|uid| uid.to_string()).collect();
        let mut calls = Vec::new();
        let batch = fetch_live_statuses_with(&uids, |chunk| {
            let index = calls.len();
            calls.push(chunk.len());
            async move {
                if index == 0 {
                    Err(PlatformError::Network("reset".into()))
                } else {
                    Ok(Vec::<LiveStatus>::new())
                }
            }
        })
        .await
        .expect("部分片失败仍返回完整批次");
        assert_eq!(calls, vec![200, 200, 50], "失败片不叠加二次 400ms 重试");
        assert_eq!(batch.failed_uids.len(), 200);
        assert!(batch.unrequested_uids.is_empty());
        assert!(batch.statuses.is_empty());

        let retry_uids = batch.failed_uids.clone();
        let mut retried = 0usize;
        let second = fetch_live_statuses_with(&retry_uids, |chunk| {
            retried += 1;
            async move { Ok(chunk.iter().map(|uid| status_for(uid)).collect()) }
        })
        .await
        .unwrap();
        assert_eq!(retried, 1, "只重查失败范围，不重查已成功或完整响应缺项");
        assert_eq!(second.statuses.len(), 200);
        assert!(second.failed_uids.is_empty());
    }

    #[tokio::test]
    async fn failed_middle_status_chunk_preserves_both_sides() {
        let uids: Vec<_> = (1..=450).map(|id| id.to_string()).collect();
        let ordered = normalize_uids(&uids);
        let mut calls = 0;
        let result = fetch_live_statuses_with(&uids, |chunk| {
            calls += 1;
            let middle = calls == 2;
            async move {
                if middle {
                    Err(PlatformError::Network("reset".into()))
                } else {
                    Ok(chunk.iter().map(|uid| status_for(uid)).collect())
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(result.failed_uids, ordered[200..400]);
        assert_eq!(result.statuses.len(), 250);
        assert!(result.unrequested_uids.is_empty());
        assert!(result.cooldown.is_none());
    }

    #[tokio::test]
    async fn cooldown_survives_reopen_and_concurrent_requests_until_original_deadline() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let uids: Vec<_> = (1..=450).map(|uid| uid.to_string()).collect();
        let gate = status_gate("scope-a-test");
        let second = status_gate("scope-a-test");
        let never = |_| async { panic!("冷却中不得再次查询") };
        let (first, concurrent) = tokio::join!(biased;
            fetch_statuses_guarded(&gate,&uids,||start,|_|async{
                tokio::task::yield_now().await;
                Err(PlatformError::Throttled{retry_after:60})
            }),
            fetch_statuses_guarded(&second,&uids,||start+Duration::from_secs(1),never)
        );
        assert_eq!(first.unwrap().cooldown, Some(60));
        assert_eq!(concurrent.unwrap().cooldown, Some(59));
        drop((gate, second));
        let again = status_gate("scope-a-test");
        let late = fetch_statuses_guarded(
            &again,
            &uids,
            || start + Duration::from_millis(59999),
            never,
        )
        .await
        .unwrap();
        assert_eq!(late.cooldown, Some(1));
        assert_eq!(late.unrequested_uids.len(), 450);
        assert!(late.failed_uids.is_empty());
        let success = |_| async { Ok(Vec::new()) };
        let another =
            fetch_statuses_guarded(&status_gate("scope-b-test"), &uids, || start, success)
                .await
                .unwrap();
        assert_eq!(another.cooldown, None);
        let resumed =
            fetch_statuses_guarded(&again, &uids, || start + Duration::from_secs(60), success)
                .await
                .unwrap();
        assert_eq!(resumed.cooldown, None);
        assert!(resumed.unrequested_uids.is_empty());
    }

    #[tokio::test]
    async fn cooldown_stops_later_waves_and_reports_unrequested_uids() {
        let uids: Vec<String> = (1..=1201).map(|uid| uid.to_string()).collect();
        let mut calls = 0usize;
        let batch = fetch_live_statuses_with(&uids, |_chunk| {
            let index = calls;
            calls += 1;
            async move {
                if index == 0 {
                    Err(PlatformError::Throttled { retry_after: 45 })
                } else {
                    Ok(Vec::new())
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls, 6, "冷却后不发后续波次，也不立即补查");
        assert_eq!(batch.cooldown, Some(45));
        // unique 按字符串字典序分片：第一片 200 个触发冷却，第二波剩余 1 个未请求。
        let mut sorted = uids.clone();
        sorted.sort();
        assert_eq!(batch.unrequested_uids.len(), 201);
        assert_eq!(batch.unrequested_uids[0], sorted[0]);
        assert!(batch.unrequested_uids.contains(sorted.last().unwrap()));
        assert!(batch.failed_uids.is_empty());
    }

    #[test]
    fn maps_batch_status_and_falls_back_to_the_uid_key() {
        let status = status_from_item(
            "352130563".into(),
            StatusItem {
                uid: 0,
                room_id: 0,
                short_id: 42,
                uname: "执事只食芝士".into(),
                title: "测试直播".into(),
                face: String::new(),
                cover_from_user: String::new(),
                keyframe: "https://i0.hdslb.com/keyframe.jpg".into(),
                area_name: "虚拟主播".into(),
                live_status: 1,
                online: -1,
                live_time: Some(LiveTime::Number(1_792_050_615)),
            },
        );
        assert_eq!(status.uid, "352130563");
        assert_eq!(status.room_id, None);
        assert_eq!(status.short_id.as_deref(), Some("42"));
        assert_eq!(
            status.cover_url.as_deref(),
            Some("https://i0.hdslb.com/keyframe.jpg")
        );
        assert_eq!(status.avatar_url, None);
        assert_eq!(status.online, None);
        assert_eq!(status.started_at, Some(1_792_050_615));
        assert!(status.is_live);

        let explicit = status_from_item(
            "fallback".into(),
            StatusItem {
                uid: 1794315001,
                room_id: 7734200,
                short_id: 6,
                uname: "LPL".into(),
                title: String::new(),
                face: "https://i0.hdslb.com/face.jpg".into(),
                cover_from_user: "https://i0.hdslb.com/cover.jpg".into(),
                keyframe: "https://i0.hdslb.com/keyframe.jpg".into(),
                area_name: String::new(),
                live_status: 0,
                online: 12345,
                live_time: Some(LiveTime::Number(1_700_000_000)),
            },
        );
        assert_eq!(explicit.uid, "1794315001");
        assert_eq!(explicit.room_id.as_deref(), Some("7734200"));
        assert_eq!(
            explicit.cover_url.as_deref(),
            Some("https://i0.hdslb.com/cover.jpg")
        );
        assert_eq!(explicit.online, Some(12345));
        assert_eq!(
            explicit.started_at, None,
            "离线房间的 live_time 可能是上一场，不能当成本场开播时间"
        );
        assert!(!explicit.is_live);
    }

    #[test]
    fn resolves_plain_room_id_and_url() {
        assert_eq!(
            crate::platform::resolve_input("bilibili:545068")
                .unwrap()
                .canonical_url,
            "https://live.bilibili.com/545068"
        );
        assert!(extract_room_number("bilibili:").is_none());
        assert!(extract_room_number("bilibili:12x").is_none());
        let adapter = BilibiliAdapter::new();
        assert_eq!(adapter.resolve("545068").unwrap().room_key, "545068");
        assert_eq!(adapter.resolve("7777").unwrap().room_key, "7777");
        assert_eq!(
            adapter
                .resolve("https://live.bilibili.com/545068?spm_id_from=333")
                .unwrap()
                .room_key,
            "545068"
        );
        assert_eq!(
            adapter
                .resolve("https://live.bilibili.com/blanc/545068")
                .unwrap()
                .room_key,
            "545068"
        );
        assert!(adapter.resolve("https://www.douyu.com/9999").is_none());
        assert_eq!(
            adapter
                .resolve("https://m.live.bilibili.com/545068?spm_id_from=333")
                .unwrap()
                .room_key,
            "545068"
        );
        assert_eq!(
            adapter
                .resolve("https://m.live.bilibili.com/blanc/545068/abc?x=1")
                .unwrap()
                .room_key,
            "545068"
        );
    }

    #[test]
    fn only_b23_is_treated_as_short_link() {
        assert!(is_short_link(&Url::parse("https://b23.tv/abc123").unwrap()));
        assert!(!is_short_link(
            &Url::parse("https://live.bilibili.com/6").unwrap()
        ));
    }

    /// 联网冒烟测试：cargo test --lib -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "需要访问 B 站接口"]
    async fn live_room_probe() {
        let adapter = BilibiliAdapter::new();
        let room = adapter.resolve("545068").expect("解析房间号失败");
        let info = adapter.room_info(&room).await.expect("取房间信息失败");
        println!(
            "room: {} / {} live={}",
            info.host_name, info.room_name, info.is_live
        );

        match adapter.stream_groups(&room, QN_ORIGIN).await {
            Ok(groups) => {
                println!("groups={}", groups.len());
                for group in groups.iter().take(3) {
                    println!(
                        "  line {} priority {} candidates {}",
                        group.name,
                        group.priority,
                        group.candidates.len()
                    );
                    for candidate in group.candidates.iter().take(3) {
                        println!(
                            "    {} weight={} url={}",
                            candidate.name,
                            candidate.weight,
                            candidate.url.as_deref().unwrap_or("")
                        );
                    }
                }
                assert!(!groups.is_empty());
            }
            Err(PlatformError::NotLive) => println!("房间当前未开播，跳过流候选断言"),
            Err(err) => panic!("取流失败: {err}"),
        }
    }
}
