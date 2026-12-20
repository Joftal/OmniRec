//! 虎牙适配器（docs/07 第一部分）。
//!
//! 关键点：
//! - 房间信息与取流参数都在房间页里：`"nick":"…"`、`"isOn":true`、`stream: {...}`。
//! - 画质不是改 streamName，而是靠 antiCode 里的 ratio 参数（vMultiStreamInfo 的 iBitRate）。
//! - 取流地址 = sFlvUrl + "/" + sStreamName + "." + 后缀 + "?" + 重算后的 antiCode。
//! - 签名要点（对齐 streamlink/plugins/huya.py）：fm 先 URL 解码再 base64 解码取 `_` 前缀，
//!   wsSecretHash = md5("{seqid}|{ctype}|100")，wsSecret = md5("{前缀}_{convert_uid}_{streamName}_{hash}_{wsTime}")。
//!   seqid 与时间戳相关，每次请求都要重算，否则 CDN 只给一小段就断流。

use std::collections::BTreeMap;

use async_trait::async_trait;
use base64::Engine;
use omnirec_ipc::QualityInfo;
use serde_json::Value;
use url::Url;

use crate::proxy::Purpose;

use super::douyu::decode_html_entities;
use super::http;
use super::{
    Codec, PlatformAdapter, PlatformError, PlatformId, RoomInfo, RoomRef, StreamCandidate,
    StreamFormat, StreamGroup, StreamPlan,
};

const ROOM_HOST: &str = "https://www.huya.com";
const REFERER_HOME: &str = "https://www.huya.com/";
/// 客户端版本号；过旧可能被拒（docs/07 §3），平台校验失败时优先怀疑这里。
const CLIENT_VERSION: &str = "2401090219";
/// 签名常量 t（streamlink 里固定 100），参与 wsSecretHash 计算。
const SIGN_T: u32 = 100;

pub struct HuyaAdapter;

impl HuyaAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for HuyaAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PlatformAdapter for HuyaAdapter {
    fn id(&self) -> PlatformId {
        "huya"
    }

    fn display_name(&self) -> &'static str {
        "虎牙"
    }

    fn matches(&self, url: &Url) -> bool {
        url.host_str()
            .map(|host| host == "huya.com" || host.ends_with(".huya.com"))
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
        let referer = format!("{ROOM_HOST}/{}", room.room_key);
        let (body, _) = http::get_text("huya", Purpose::Room, &referer, REFERER_HOME, &[]).await?;

        if body.contains("虎牙君找不到这个主播") || body.contains("该主播不存在") {
            return Err(PlatformError::RoomNotFound(format!(
                "虎牙房间 {}",
                room.room_key
            )));
        }

        Ok(parse_room_info_body(&body, &room.room_key))
    }

    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError> {
        let referer = format!("{ROOM_HOST}/{}", room.room_key);
        let (body, _) =
            http::get_text("huya", Purpose::Stream, &referer, REFERER_HOME, &[]).await?;
        if body.contains("虎牙君找不到这个主播") {
            return Err(PlatformError::RoomNotFound(format!(
                "虎牙房间 {}",
                room.room_key
            )));
        }
        // 重播房间的 isOn 也是 true，但它不是直播；不拦住会把回放当成直播录制。
        if !parse_is_on(&body) || parse_is_replay(&body) {
            return Err(PlatformError::NotLive);
        }

        let stream = extract_stream_json(&body)
            .ok_or_else(|| PlatformError::Parse("虎牙页面里没有 stream 数据".into()))?;
        let list = stream
            .pointer("/data/0/gameStreamInfoList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let recording = crate::platform::recording_selection();
        // 仅在请求 4K/最高可用时发 4K 探针；自定义码率 qn（如 106000）不是 4K 请求。
        // 未探测时只把探针上限用于本次选流（避免误选 4K HEVC），但不能据此把房间已声明的
        // 4K/4K HDR 标成不可用，否则默认画质或低档位会把 4K 菜单永久置灰。
        let wants_high_probe = matches!(qn, 20_000 | 30_000 | 40_000) || (recording && qn == 0);
        let probed_cap = if wants_high_probe {
            Some(probed_quality_cap(&stream).await?)
        } else {
            None
        };
        let (selection_cap, availability_cap) = quality_caps_for_request(qn, probed_cap);
        let has_stream_options = stream
            .get("vMultiStreamInfo")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty());
        let quality = match select_quality_with_policy(&stream, qn, selection_cap, recording) {
            Some(quality) => quality,
            None if !has_stream_options || !recording => default_quality(),
            None => {
                return Err(PlatformError::Parse(
                    "当前直播没有符合画质设置的普通画质".into(),
                ));
            }
        };

        let mut groups: Vec<StreamGroup> = Vec::new();
        for entry in &list {
            let Some(stream_name) = text(entry, "sStreamName") else {
                continue;
            };
            let cdn = text(entry, "sCdnType").unwrap_or_else(|| "默认".to_string());
            let priority = entry
                .get("iWebPriorityRate")
                .and_then(Value::as_i64)
                .unwrap_or(-1);

            let mut candidates = Vec::new();
            if let (Some(base), Some(anti)) = (text(entry, "sFlvUrl"), text(entry, "sFlvAntiCode"))
            {
                let suffix = text(entry, "sFlvUrlSuffix").unwrap_or_else(|| "flv".to_string());
                if let Some(url) = build_stream_url(
                    &base,
                    &stream_name,
                    &suffix,
                    &anti,
                    quality.bitrate,
                    quality.codec,
                ) {
                    candidates.push(candidate(
                        url,
                        StreamFormat::Flv,
                        1000.0 + priority as f64,
                        &cdn,
                        &stream_name,
                        &referer,
                        &quality,
                    ));
                }
            }

            if candidates.is_empty() {
                continue;
            }

            let name = cdn_label(&cdn);
            match groups.iter_mut().find(|group| {
                group.name == name
                    && (!recording
                        || group.candidates.first().and_then(|c| c.attrs.get("cdn")) == Some(&cdn))
            }) {
                Some(group) => group.candidates.extend(candidates),
                None => groups.push(StreamGroup {
                    name,
                    priority: 0,
                    candidates,
                }),
            }
        }

        if groups.is_empty() {
            return Err(empty_groups_error(&stream));
        }

        // 组内权重高优先；组间按最佳候选权重降序（iWebPriorityRate 越高线路越好）。
        for group in groups.iter_mut() {
            group.candidates.sort_by(|a, b| {
                b.weight
                    .partial_cmp(&a.weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        groups.sort_by(|a, b| {
            let rank = |group: &StreamGroup| {
                group
                    .candidates
                    .first()
                    .map(|item| item.weight)
                    .unwrap_or(0.0)
            };
            rank(b)
                .partial_cmp(&rank(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for (index, group) in groups.iter_mut().enumerate() {
            group.priority = index as u32;
        }

        let qualities = quality_options(&stream, availability_cap, recording);

        Ok(StreamPlan { groups, qualities })
    }
}

/// 虎牙单房标题来源：网页 `J_roomTitle` 的 `title` 属性优先，页面缺该元素时才回退本场
/// JSON 的 `introduction`，再缺才用 `roomName`。这些实测字段才参与本场过滤与分割。
struct ParsedHuyaTitle {
    text: String,
    source: &'static str,
    from_response: bool,
    explicit_empty: bool,
}

fn parse_huya_title(body: &str) -> ParsedHuyaTitle {
    if let Some(attr) = page_room_title_attr(body) {
        let Some(raw) = attr else {
            return unknown_huya_title("J_roomTitle");
        };
        let text = decode_html_entities(raw);
        return huya_title_from_source(raw, text, "J_roomTitle");
    }
    if let Some(raw) = field(body, "introduction") {
        let decoded = unescape(raw);
        let text = decode_html_entities(&decoded);
        return huya_title_from_source(&decoded, text, "introduction");
    }
    if let Some(raw) = field(body, "roomName") {
        let decoded = unescape(raw);
        let text = decode_html_entities(&decoded);
        return huya_title_from_source(&decoded, text, "roomName");
    }
    unknown_huya_title("missing")
}

fn unknown_huya_title(source: &'static str) -> ParsedHuyaTitle {
    ParsedHuyaTitle {
        text: String::new(),
        source,
        from_response: false,
        explicit_empty: false,
    }
}

fn huya_title_from_source(raw: &str, text: String, source: &'static str) -> ParsedHuyaTitle {
    // 明确空只认原始字段本身为纯空白；HTML 实体解码后才变空白的值不是平台明确空标题。
    ParsedHuyaTitle {
        from_response: !raw.trim().is_empty() && !text.trim().is_empty(),
        explicit_empty: raw.trim().is_empty(),
        text,
        source,
    }
}

/// 返回页面 `J_roomTitle` 元素的 `title` 属性：外层 `Some` 表示元素存在，
/// 内层 `None` 表示元素存在但缺少 `title` 属性，属于字段缺失而非明确空标题。
fn page_room_title_attr(body: &str) -> Option<Option<&str>> {
    let mut rest = body;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let bytes = rest.as_bytes();
        if bytes.len() < 2 || !(bytes[0] == b'h' || bytes[0] == b'H') || bytes[1] != b'2' {
            continue;
        }
        let after = &rest[2..];
        match after.chars().next() {
            Some(ch) if ch.is_whitespace() || ch == '>' || ch == '/' => {}
            _ => continue,
        }
        let end = html_tag_end(after)?;
        let attrs = &after[..end];
        if html_attr(attrs, "id") == Some("J_roomTitle") {
            return Some(html_attr(attrs, "title"));
        }
        rest = &after[end + 1..];
    }
    None
}

fn html_tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in tag.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '>' => return Some(index),
            _ => {}
        }
    }
    None
}

fn html_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('>') {
            return None;
        }
        let name_end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '=' || ch == '/' || ch == '>')
            .unwrap_or(rest.len());
        if name_end == 0 {
            rest = &rest[rest.chars().next()?.len_utf8()..];
            continue;
        }
        let attr_name = &rest[..name_end];
        rest = rest[name_end..].trim_start();
        let value = if let Some(after_eq) = rest.strip_prefix('=') {
            rest = after_eq.trim_start();
            match rest.chars().next() {
                Some(quote) if quote == '"' || quote == '\'' => {
                    let quote_len = quote.len_utf8();
                    rest = &rest[quote_len..];
                    let end = rest.find(quote)?;
                    let value = &rest[..end];
                    rest = &rest[end + quote_len..];
                    value
                }
                Some(_) => {
                    let end = rest
                        .find(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
                        .unwrap_or(rest.len());
                    let value = &rest[..end];
                    rest = &rest[end..];
                    value
                }
                None => "",
            }
        } else {
            ""
        };
        if attr_name.eq_ignore_ascii_case(name) {
            return Some(value);
        }
    }
}

/// 从房间页正文解析 RoomInfo；未开播（含封禁、重播）时不能带上一场的旧开播时间与在线人数。
fn parse_room_info_body(body: &str, room_key: &str) -> RoomInfo {
    let banned = body.contains("该主播涉嫌违规");
    let nick = field(body, "nick")
        .map(unescape)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("主播 {room_key}"));
    let parsed_title = parse_huya_title(body);
    let room_name = parsed_title.text;

    let is_on = parse_is_on(body);
    let replay = parse_is_replay(body);
    // 封禁房间返回「未开播」而不是错误，避免监控每轮都重试（docs/07 §5.5）。
    // 重播房间的 `isOn` 仍是 true，但 `is_replay=1`；按未开播处理，
    // 否则会把一段回放当成直播去录制，且回放源不提供 4K。
    let is_live = is_on && !banned && !replay;
    let started_at = is_live
        .then(|| number_field::<i64>(body, "startTime").filter(|value| *value > 0))
        .flatten();
    let online = if is_live {
        number_field::<u64>(body, "totalCount")
    } else {
        Some(0)
    };
    let mut extra = serde_json::json!({
        "roomKey": room_key,
        "banned": banned,
        "replay": replay,
        "titleSource": parsed_title.source,
    });
    crate::scene::mark_title_from_response(&mut extra, !banned && parsed_title.from_response);
    crate::scene::mark_title_explicit_empty(&mut extra, !banned && parsed_title.explicit_empty);

    RoomInfo {
        host_name: nick,
        room_name: if banned {
            "该主播涉嫌违规，正在整改中".to_string()
        } else {
            room_name
        },
        avatar_url: field(body, "avatar180").map(unescape),
        cover_url: field(body, "screenshot").map(unescape),
        area_name: field(body, "gameFullName").map(unescape),
        is_live,
        started_at,
        online,
        // 用页面里的数字房号做稳定 ID：别名（如 lpl）和数字房号
        // 是同一个直播间，添加/导入时必须归一到同一行。
        stable_id: stable_room_id(body),
        extra,
    }
}

/// 选中的画质档：bitrate 直接进 ratio 参数，qn 用于前端显示实际画质。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Quality {
    bitrate: u32,
    name: String,
    qn: u32,
    codec: Codec,
}

/// 探测某个 HEVC 档位是否真的能出流。返回 None 表示网络超时/状态不明，
/// 调用方不能把它当成「不可用」，否则一次抖动就会把 4K 藏起来。
async fn probe_quality(stream: &Value, qn: u32) -> Result<Option<bool>, PlatformError> {
    let Some(bitrate) = hevc_bitrate_for_qn(qn) else {
        return Ok(None);
    };
    let Some(list) = stream
        .pointer("/data/0/gameStreamInfoList")
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };
    let quality = Quality {
        bitrate,
        name: if qn == 30_000 { "4K HDR" } else { "4K" }.to_string(),
        qn,
        codec: Codec::H265,
    };
    let mut inconclusive = false;
    // 只探前两条线路：4K 权限/回放源是房间级属性，不是某条 CDN 独有；
    // 全部试一遍会让 4K 被禁的房间每次起播多等十几秒。
    for entry in list.iter().take(2) {
        let (Some(base), Some(name), Some(anti)) = (
            text(entry, "sFlvUrl"),
            text(entry, "sStreamName"),
            text(entry, "sFlvAntiCode"),
        ) else {
            continue;
        };
        let suffix = text(entry, "sFlvUrlSuffix").unwrap_or_else(|| "flv".to_string());
        let Some(url) =
            build_stream_url(&base, &name, &suffix, &anti, quality.bitrate, quality.codec)
        else {
            continue;
        };
        let request = http::client()
            .get(&url)
            .header("Referer", ROOM_HOST)
            .header("Range", "bytes=0-65535");
        let mut response = match tokio::time::timeout(
            std::time::Duration::from_secs(4),
            http::execute("huya", Purpose::Stream, request, true, 10),
        )
        .await
        {
            Ok(Ok(response)) => response,
            _ => {
                inconclusive = true;
                continue;
            }
        };
        if crate::platform::recording_selection()
            && matches!(response.status().as_u16(), 401 | 403 | 412 | 429)
        {
            return Err(PlatformError::Upstream {
                code: i64::from(response.status().as_u16()),
                message: "虎牙媒体源拒绝画质探测".into(),
            });
        }
        if response.status().is_success() {
            match tokio::time::timeout(std::time::Duration::from_secs(3), response.chunk()).await {
                Ok(Ok(Some(chunk))) if !chunk.is_empty() => return Ok(Some(true)),
                Ok(Ok(_)) => continue,
                _ => inconclusive = true,
            }
        } else if response.status() == reqwest::StatusCode::FORBIDDEN
            || response.status() == reqwest::StatusCode::NOT_FOUND
        {
            continue;
        } else {
            inconclusive = true;
        }
    }
    Ok(if inconclusive { None } else { Some(false) })
}

/// 用实际取流结果决定 4K 上限；探测不确定时最多解锁非 HDR 的 4K。
async fn probed_quality_cap(stream: &Value) -> Result<u32, PlatformError> {
    let has_4k = stream
        .get("vMultiStreamInfo")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|item| item.get("iBitRate").and_then(Value::as_u64).unwrap_or(0) >= 20_000)
        });
    if !has_4k {
        return Ok(15_100);
    }
    let hdr = probe_quality(stream, 30_000).await?;
    if hdr == Some(true) {
        return Ok(30_000);
    }
    let uhd = probe_quality(stream, 20_000).await?;
    Ok(quality_cap(hdr, uhd))
}

/// Some(true) 已确认可出流，Some(false) 已确认 403/404，None 状态不明。
fn quality_cap(hdr: Option<bool>, uhd: Option<bool>) -> u32 {
    match (hdr, uhd) {
        (Some(true), _) => 30_000,
        (_, Some(true)) => 20_000,
        (Some(false), Some(false)) => 15_100,
        // 4K HDR 不明、4K 已确认不可用时，保留普通 4K 的尝试；
        // 全都探测不到也按普通 4K 处理，避免网络抖动误伤。
        _ => 20_000,
    }
}

fn quality_available(qn: u32, cap_qn: u32) -> bool {
    // 自定义 H.264 qn 是 100000 + 实际码率，不再参与 4K 探针上限比较；
    // 旧档位仍保持 qn <= cap 的判定。
    qn >= CUSTOM_QN_BASE || qn <= cap_qn
}

/// 本次请求对应的 (选流上限, 画质菜单可用上限)。
///
/// 只有显式请求 4K/4K HDR（qn=20000/30000）或最高可用（40000）并完成探针时，
/// 才把探针结果用于菜单可用性；自定义码率 qn（>100000）不是 4K 请求。
fn quality_caps_for_request(qn: u32, probed_cap: Option<u32>) -> (u32, u32) {
    match probed_cap {
        Some(cap) if matches!(qn, 20_000 | 30_000 | 40_000) => (cap, cap),
        _ => (15_100, 30_000),
    }
}

/// 虎牙档位原始信息：码率、编码与是否 HDR/杜比特殊版本。
#[derive(Debug, Clone)]
struct HuyaQualityOption {
    bitrate: u32,
    name: String,
    qn: u32,
    codec: Codec,
    special: bool,
}

const CUSTOM_QN_BASE: u32 = 100_000;

fn parse_quality_options(stream: &Value, recording: bool) -> Vec<HuyaQualityOption> {
    let mut options = Vec::new();
    let Some(list) = stream.get("vMultiStreamInfo").and_then(Value::as_array) else {
        return options;
    };
    for item in list {
        let codec_type = item.get("iCodecType").and_then(Value::as_i64).unwrap_or(0);
        let bitrate = item.get("iBitRate").and_then(Value::as_u64).unwrap_or(0) as u32;
        let name = item
            .get("sDisplayName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let h264 = codec_type == 0;
        // 低码率 HEVC 档不是虎牙的 2K/4K 档；旧实现也只在 >=14000 或源码率 0 时识别。
        if !h264 && bitrate != 0 && bitrate < 14_000 {
            continue;
        }
        let codec = if h264 { Codec::H264 } else { Codec::H265 };
        // 400 在旧库中代表一组蓝光偏好。新录制选择必须能精确区分 4M，观看保留原编号。
        let qn = if recording && h264 && bitrate == 4000 {
            CUSTOM_QN_BASE + bitrate
        } else if h264 {
            qn_for_bitrate(bitrate)
        } else {
            hevc_qn(bitrate)
        };
        if qn == 0 {
            continue;
        }
        let special = is_special_quality(&name, codec, bitrate);
        options.push(HuyaQualityOption {
            bitrate,
            name,
            qn,
            codec,
            special,
        });
    }
    options
}

fn is_special_quality(name: &str, codec: Codec, bitrate: u32) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("HDR")
        || upper.contains("DOLBY")
        || name.contains("杜比")
        || (codec != Codec::H264 && matches!(bitrate, 14_100 | 20_100))
}

/// 实际码率用于跨档排序；源码率 0 视为蓝光 10M 档，单独标记为 source。
fn effective_bitrate(bitrate: u32) -> u32 {
    if bitrate == 0 {
        10_000
    } else {
        bitrate
    }
}

fn rank_key_for_bitrate(bitrate: u32) -> (u32, bool) {
    (effective_bitrate(bitrate), bitrate == 0)
}

fn option_rank_key(option: &HuyaQualityOption) -> (u32, bool) {
    rank_key_for_bitrate(option.bitrate)
}

fn option_to_quality(option: &HuyaQualityOption) -> Quality {
    Quality {
        bitrate: option.bitrate,
        name: option.name.clone(),
        qn: option.qn,
        codec: option.codec,
    }
}

fn default_quality() -> Quality {
    Quality {
        bitrate: 0,
        name: "原画".to_string(),
        qn: 10_000,
        codec: Codec::H264,
    }
}

/// 从房间 vMultiStreamInfo 生成画质菜单：保留 H.264 与高码率 HEVC 的真实档位。
fn quality_options(stream: &Value, availability_cap: u32, recording: bool) -> Vec<QualityInfo> {
    let mut quality_map: BTreeMap<u32, (bool, (u32, bool), QualityInfo)> = BTreeMap::new();
    for option in parse_quality_options(stream, recording) {
        let h264 = option.codec == Codec::H264;
        let hint = if !h264 {
            format!(
                "HEVC · {}",
                if option.bitrate == 0 {
                    "源码率".to_string()
                } else {
                    format!("{} kbps", option.bitrate)
                }
            )
        } else if option.bitrate == 0 {
            "源码率".to_string()
        } else {
            format!("{} kbps", option.bitrate)
        };
        let available = h264 || quality_available(option.qn, availability_cap);
        let hint = if !available && option.qn >= 20_000 {
            format!("{hint} · 当前不可用")
        } else {
            hint
        };
        let info = QualityInfo {
            qn: option.qn,
            label: option.name.clone(),
            hint: Some(hint),
            available,
            codec: Some(if h264 { "h264" } else { "h265" }.into()),
        };
        let rank = option_rank_key(&option);
        match quality_map.get(&option.qn) {
            Some((current_h264, current_rank, _))
                if (*current_h264, *current_rank) >= (h264, rank) => {}
            _ => {
                quality_map.insert(option.qn, (h264, rank, info));
            }
        }
    }
    let mut ranked: Vec<((u32, bool), QualityInfo)> = quality_map
        .into_values()
        .map(|(_, rank, quality)| (rank, quality))
        .collect();
    ranked.sort_by(|(left_rank, left), (right_rank, right)| {
        right_rank
            .cmp(left_rank)
            .then_with(|| right.qn.cmp(&left.qn))
    });
    ranked.into_iter().map(|(_, quality)| quality).collect()
}

/// HEVC 专用档位的 qn → 精确码率；普通 qn 仍走 H.264 档位表。
fn hevc_bitrate_for_qn(qn: u32) -> Option<u32> {
    match qn {
        15_000 => Some(14_000), // 2K
        15_100 => Some(14_100), // 2K HDR
        20_000 => Some(20_000), // 4K
        30_000 => Some(20_100), // 4K HDR
        _ => None,
    }
}

/// 按实际码率给 HEVC 档位分配 qn；普通 H.264 档位继续使用统一表。
fn hevc_qn(bitrate: u32) -> u32 {
    match bitrate {
        0 => 10_000,
        20_100.. => 30_000,
        20_000.. => 20_000,
        14_100.. => 15_100,
        14_000.. => 15_000,
        _ => qn_for_bitrate(bitrate),
    }
}

fn allowed_by_cap(option: &HuyaQualityOption, cap_qn: u32) -> bool {
    option.codec == Codec::H264 || option.qn <= cap_qn
}

fn target_rank_key(qn: u32) -> (u32, bool) {
    match qn {
        0 | 40_000 => rank_key_for_bitrate(0),
        10_000 => (10_000, true),
        400 => (4_000, false),
        250 => (2_000, false),
        150 => (1_000, false),
        80 => (500, false),
        15_000 => (14_000, false),
        15_100 => (14_100, false),
        20_000 => (20_000, false),
        30_000 => (20_100, false),
        value if value >= CUSTOM_QN_BASE => rank_key_for_bitrate(value - CUSTOM_QN_BASE),
        _ => {
            let bitrate = target_bitrate(qn);
            rank_key_for_bitrate(bitrate)
        }
    }
}

fn is_special_target_qn(qn: u32) -> bool {
    matches!(qn, 15_100 | 30_000)
}

/// 选档核心：recording=true 为录制策略（D1 低档优先、D2 普通档排除 HDR/杜比），
/// recording=false 保持旧观看策略（优先原码率/HEVC 精确回选，允许特殊档回退）。
fn select_quality_with_policy(
    stream: &Value,
    qn: u32,
    cap_qn: u32,
    recording: bool,
) -> Option<Quality> {
    let options = parse_quality_options(stream, recording);
    if options.is_empty() {
        return None;
    }
    let allowed: Vec<&HuyaQualityOption> = options
        .iter()
        .filter(|option| allowed_by_cap(option, cap_qn))
        .collect();
    if allowed.is_empty() {
        return None;
    }

    let choose_highest = |pool: &[&HuyaQualityOption], prefer_h264_only: bool| -> Option<Quality> {
        let filtered: Vec<&HuyaQualityOption> = pool
            .iter()
            .copied()
            .filter(|option| !prefer_h264_only || option.codec == Codec::H264)
            .collect();
        let source: &[&HuyaQualityOption] = if filtered.is_empty() {
            pool
        } else {
            filtered.as_slice()
        };
        source
            .iter()
            .copied()
            .max_by_key(|option| (option_rank_key(option), option.codec == Codec::H264))
            .map(option_to_quality)
    };

    if qn == 0 || qn == 40_000 {
        if recording {
            return choose_highest(&allowed, false);
        }
        if qn == 0 {
            return choose_highest(&allowed, true).or_else(|| choose_highest(&allowed, false));
        }
        return choose_highest(&allowed, false);
    }

    // 旧 10000 表示源码率。若只有 H.264 源码率，使用其精确标识，不误选 4M。
    if qn == 10_000 && !allowed.iter().any(|option| option.qn == qn) {
        if let Some(source) = allowed.iter().find(|o| o.bitrate == 0 && !o.special) {
            return Some(option_to_quality(source));
        }
    }
    if let Some(exact) = allowed.iter().find(|option| {
        option.qn == qn && (!recording || !option.special || is_special_target_qn(qn))
    }) {
        return Some(option_to_quality(exact));
    }

    // 旧版蓝光 400：4M 不在时选最低的普通蓝光档（如 6M），而不是降回 2M。
    if qn == 400 {
        let blue = allowed
            .iter()
            .copied()
            .filter(|option| {
                option.codec == Codec::H264
                    && !option.special
                    && (4_000..10_000).contains(&option.bitrate)
            })
            .min_by_key(|option| option_rank_key(option));
        if let Some(option) = blue {
            return Some(option_to_quality(option));
        }
    }

    if !recording {
        if let Some(target_bitrate) = hevc_bitrate_for_qn(qn) {
            let high_hevc: Vec<&HuyaQualityOption> = allowed
                .iter()
                .copied()
                .filter(|option| {
                    option.codec != Codec::H264 && (option.bitrate == 0 || option.bitrate >= 14_000)
                })
                .collect();
            if let Some(option) = high_hevc
                .iter()
                .copied()
                .find(|option| option.bitrate == target_bitrate)
            {
                return Some(option_to_quality(option));
            }
            if let Some(option) = high_hevc
                .iter()
                .copied()
                .max_by_key(|option| option_rank_key(option))
            {
                return Some(option_to_quality(option));
            }
        }
    }

    let candidates: Vec<&HuyaQualityOption> = if recording {
        if is_special_target_qn(qn) {
            // 明确选 HDR/杜比：先找同清晰度普通版，再做低档/高档回退；不换另一种特殊版本。
            let counterpart = match qn {
                15_100 => Some(15_000),
                30_000 => Some(20_000),
                _ => None,
            };
            if let Some(option) = counterpart.and_then(|q| {
                allowed
                    .iter()
                    .find(|option| option.qn == q && !option.special)
            }) {
                return Some(option_to_quality(option));
            }
            // 普通同分辨率不存在时，允许同为 HDR 的较低档，禁止跨入杜比。
            let catalog = quality_options(stream, cap_qn, true);
            allowed
                .iter()
                .copied()
                .filter(|option| crate::platform::allowed_quality("huya", &catalog, qn, option.qn))
                .collect()
        } else {
            // D2：明确普通档不回退到 HDR/杜比；只有最高可用允许特殊版本。
            allowed
                .iter()
                .copied()
                .filter(|option| !option.special)
                .collect()
        }
    } else {
        allowed.clone()
    };
    if candidates.is_empty() {
        return None;
    }

    let target = target_rank_key(qn);
    let lower: Vec<&HuyaQualityOption> = candidates
        .iter()
        .copied()
        .filter(|option| option_rank_key(option) < target)
        .collect();
    if let Some(option) = lower
        .into_iter()
        .max_by_key(|option| (option_rank_key(option), option.codec == Codec::H264))
    {
        return Some(option_to_quality(option));
    }
    let higher: Vec<&HuyaQualityOption> = candidates
        .iter()
        .copied()
        .filter(|option| option_rank_key(option) > target)
        .collect();
    if let Some(option) = higher
        .into_iter()
        .min_by_key(|option| (option_rank_key(option), option.codec != Codec::H264))
    {
        return Some(option_to_quality(option));
    }
    if let Some(option) = candidates
        .iter()
        .copied()
        .filter(|option| option_rank_key(option) == target)
        .min_by_key(|option| (option.codec != Codec::H264, option.qn))
    {
        return Some(option_to_quality(option));
    }
    candidates.first().copied().map(option_to_quality)
}

#[cfg(test)]
fn pick_quality_with_policy(stream: &Value, qn: u32, cap_qn: u32, recording: bool) -> Quality {
    select_quality_with_policy(stream, qn, cap_qn, recording).unwrap_or_else(default_quality)
}

#[cfg(test)]
fn pick_quality(stream: &Value, qn: u32, cap_qn: u32) -> Quality {
    pick_quality_with_policy(stream, qn, cap_qn, crate::platform::recording_selection())
}

/// qn → 期望码率（kbps）：10000 原画、400 蓝光 4M、250 超清 2M、150 高清、80 流畅。
/// 非标准 H.264 档位用 100000 + 实际码率，例如 6M=106000、8M=108000。
fn target_bitrate(qn: u32) -> u32 {
    match qn {
        0 | 10000 | 20000 | 30000 | 40000 => 0,
        400 => 4000,
        250 => 2000,
        150 => 1000,
        80 => 500,
        value if value >= CUSTOM_QN_BASE => value - CUSTOM_QN_BASE,
        _ => 0,
    }
}

/// 实际码率 → qn。标准 4000/2000/1000/900/500 保持旧编号，
/// 其它真实码率（包括 0 源码率）使用 100000 + kbps，保证 4M/6M/8M 同场时逐项回选。
fn qn_for_bitrate(bitrate: u32) -> u32 {
    match bitrate {
        4_000 => 400,
        2_000 => 250,
        1_000 | 900 => 150,
        500 => 80,
        other => CUSTOM_QN_BASE.saturating_add(other),
    }
}

fn candidate(
    url: String,
    format: StreamFormat,
    weight: f64,
    cdn: &str,
    stream_name: &str,
    referer: &str,
    quality: &Quality,
) -> StreamCandidate {
    let mut headers = BTreeMap::new();
    headers.insert("Referer".to_string(), referer.to_string());
    headers.insert("Origin".to_string(), ROOM_HOST.to_string());
    headers.insert("User-Agent".to_string(), http::USER_AGENT.to_string());

    let mut attrs = BTreeMap::new();
    attrs.insert("cdn".to_string(), cdn.to_string());
    attrs.insert("streamName".to_string(), stream_name.to_string());
    attrs.insert("bitrateKbps".to_string(), quality.bitrate.to_string());
    attrs.insert("qn".to_string(), quality.qn.to_string());
    attrs.insert("label".to_string(), quality.name.clone());
    attrs.insert("codec".to_string(), quality.codec.as_str().to_string());

    StreamCandidate {
        id: format!(
            "{cdn}-{stream_name}-{}-{}",
            quality.bitrate,
            quality.codec.as_str()
        ),
        name: if crate::platform::recording_selection() {
            format!(
                "{} · FLV · {}",
                quality.name,
                if quality.codec == Codec::H265 {
                    "HEVC"
                } else {
                    "H.264"
                }
            )
        } else {
            format!("{} · FLV", quality.name)
        },
        weight,
        format,
        codec: Some(quality.codec),
        width: None,
        height: None,
        fps: None,
        bitrate_kbps: (quality.bitrate > 0).then_some(quality.bitrate),
        url: Some(url),
        headers,
        attrs,
    }
}

/// 重算虎牙防盗链参数并拼出可下载地址。
fn build_stream_url(
    base: &str,
    stream_name: &str,
    suffix: &str,
    anti_code: &str,
    ratio: u32,
    codec: Codec,
) -> Option<String> {
    let params: BTreeMap<String, String> = url::form_urlencoded::parse(anti_code.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let fm = params.get("fm")?;
    let ctype = params
        .get("ctype")
        .map(String::as_str)
        .unwrap_or("huya_live");
    let ws_time = params.get("wsTime")?;
    let fs = params.get("fs").map(String::as_str).unwrap_or("bgct");

    let template = base64::engine::general_purpose::STANDARD
        .decode(fm.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())?;
    // fm 形如 "DWq8BcJ3h6DJt6TY_$0_$1_$2_$3"，只有前缀参与签名。
    let prefix = template.split('_').next().unwrap_or(template.as_str());

    let timestamp = crate::clock::now_ms();
    // 前端 uid 是随机的，这里用时间戳派生，保证每次请求不同即可。
    let uid = 12_340_000u64 + (timestamp % 10_000) as u64;
    let convert_uid = (((uid << 8) | (uid >> 24)) & 0xFFFF_FFFF) as u32;
    let seqid = uid as i64 + timestamp;

    let secret_hash = md5_hex(&format!("{seqid}|{ctype}|{SIGN_T}"));
    let ws_secret = md5_hex(&format!(
        "{prefix}_{convert_uid}_{stream_name}_{secret_hash}_{ws_time}"
    ));

    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("wsSecret", &ws_secret)
        .append_pair("wsTime", ws_time)
        .append_pair("ctype", ctype)
        .append_pair("fs", fs)
        .append_pair("seqid", &seqid.to_string())
        .append_pair("u", &convert_uid.to_string())
        .append_pair("sdk_sid", &timestamp.to_string())
        .append_pair("ratio", &ratio.to_string())
        .append_pair("t", &SIGN_T.to_string())
        .append_pair("ver", "1")
        .append_pair("sv", CLIENT_VERSION)
        .append_pair("codec", if codec == Codec::H265 { "265" } else { "264" })
        .finish();

    // 统一走 https：http 会 302 到 IP，部分节点在 https 下更稳定。
    let base = base.trim_end_matches('/');
    let base = base
        .strip_prefix("http://")
        .map(|rest| format!("https://{rest}"))
        .unwrap_or_else(|| base.to_string());

    Some(format!("{base}/{stream_name}.{suffix}?{query}"))
}

fn md5_hex(value: &str) -> String {
    md5::compute(value.as_bytes())
        .0
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// stream_plan 已确认 isOn 且非重播。只有原始 `gameStreamInfoList` 显式存在且为空数组时，
/// 才归为播放地址暂未就绪；字段缺失、类型异常或列表有元素但无法产出候选仍按原逻辑。
fn empty_groups_error(stream: &Value) -> PlatformError {
    let explicitly_empty = stream
        .pointer("/data/0/gameStreamInfoList")
        .and_then(Value::as_array)
        .is_some_and(|list| list.is_empty());
    if explicitly_empty {
        PlatformError::StreamNotReady("虎牙本场暂未生成播放地址".into())
    } else {
        PlatformError::NotLive
    }
}

/// 从页面里截取 `stream: {...}`，用花括号配对而不是正则，避免嵌套 JSON 截断。
fn extract_stream_json(body: &str) -> Option<Value> {
    let index = body.find("stream: ")? + "stream: ".len();
    let text = balanced_object(&body[index..])?;
    serde_json::from_str(text).ok()
}

fn balanced_object(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if !text.starts_with('{') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        let ch = *byte;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 取 `"key":"value"` 里的 value（页面里是 JSON 片段，值里可能有转义）。
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let mut escaped = false;
    for (index, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(&rest[..index]),
            _ => {}
        }
    }
    None
}

/// 页面里的数字字段是裸数字（`"totalCount":1362495`），不能用只认字符串的
/// [`field`]；这里同时兼容被引号包起来的数字，避免页面格式小幅变化就丢数据。
fn number_field<T: std::str::FromStr>(body: &str, key: &str) -> Option<T> {
    let needle = format!("\"{key}\":");
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let raw = if let Some(inner) = rest.strip_prefix('"') {
        &inner[..inner.find('"')?]
    } else {
        let end = rest.find([',', '}', ']']).unwrap_or(rest.len());
        rest[..end].trim()
    };
    raw.parse().ok()
}

/// 页面里的数字房号（`"profileRoom":660000`），别名也会返回真实房号。
fn stable_room_id(body: &str) -> Option<String> {
    number_field::<u64>(body, "profileRoom")
        .filter(|value| *value > 0)
        .map(|value| value.to_string())
}

fn parse_is_on(body: &str) -> bool {
    let needle = "\"isOn\":";
    let Some(start) = body.find(needle) else {
        return false;
    };
    let rest = body[start + needle.len()..].trim_start();
    rest.starts_with("true") || rest.starts_with("\"true\"")
}

/// 虎牙回放房间仍然返回 isOn=true，但会同时给 is_replay=1（页面文案「重播中」）。
/// 只看 isOn 会把回放当直播，录制到一段 VOD；回放源也不提供 4K。
fn parse_is_replay(body: &str) -> bool {
    let needle = "\"is_replay\":";
    let mut rest = body;
    // 页面里可能先出现一个 false 的开关，再出现房间级的 true；逐个看，任意一个为真即重播。
    while let Some(start) = rest.find(needle) {
        let tail = rest[start + needle.len()..].trim_start();
        if tail.starts_with('1') || tail.starts_with("\"1\"") {
            return true;
        }
        rest = tail;
    }
    body.contains("\"live_status_text\":\"重播中\"")
}

/// 页面里的字符串是 JSON 转义过的，中文会写成 \uXXXX，emoji 为 UTF-16 代理对 \uD8xx\uDCxx。
fn unescape(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u16::from_str_radix(&hex, 16) {
                    Ok(code) if (0xD800..=0xDBFF).contains(&code) => {
                        // 高代理：尝试读取紧随的 \uXXXX 低代理并按 UTF-16 合并为完整标量。
                        let mut decoded = None;
                        let mut clone = chars.clone();
                        if clone.next() == Some('\\') && clone.next() == Some('u') {
                            let low_hex: String = clone.by_ref().take(4).collect();
                            if let Ok(low) = u16::from_str_radix(&low_hex, 16) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    if let Some(Ok(c)) = char::decode_utf16([code, low]).next() {
                                        decoded = Some(c);
                                        chars = clone;
                                    }
                                }
                            }
                        }
                        if let Some(c) = decoded {
                            out.push(c);
                        } else {
                            out.push(char::REPLACEMENT_CHARACTER);
                        }
                    }
                    Ok(code) => match char::from_u32(u32::from(code)) {
                        Some(decoded) => out.push(decoded),
                        None => out.push(char::REPLACEMENT_CHARACTER),
                    },
                    Err(_) => out.push('\\'),
                }
            }
            Some('/') => out.push('/'),
            Some('"') => out.push('"'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// 虎牙的 sCdnType 形如 AL / TX / HS / TX15 / AL13：前缀是厂商，数字是线路编号。
fn cdn_label(cdn: &str) -> String {
    let split = cdn
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_alphabetic())
        .map(|(index, _)| index)
        .unwrap_or(cdn.len());
    let (prefix, suffix) = cdn.split_at(split);
    let vendor = match prefix {
        "AL" => "阿里云",
        "TX" => "腾讯云",
        "HS" => "华为云",
        "WS" => "网宿",
        _ => return cdn.to_string(),
    };
    if suffix.is_empty() {
        vendor.to_string()
    } else {
        format!("{vendor} {suffix}")
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| text.to_string())
}

fn extract_room_key(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("huya:") {
        let rest = rest.trim();
        return is_room_token(rest).then(|| rest.to_string());
    }
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }

    let url = Url::parse(trimmed).ok()?;
    let host = url.host_str()?;
    if !(host == "huya.com" || host.ends_with(".huya.com")) {
        return None;
    }
    let segment = url.path_segments()?.rfind(|part| !part.is_empty())?;
    is_room_token(segment).then(|| segment.to_string())
}

fn is_room_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANTI: &str = "wsSecret=a7ba9f94876cac87266e27faf1052b1b&wsTime=6aec2a46&fm=RFdxOEJjSjNoNkRKdDZUWV8kMF8kMV8kMl8kMw%3D%3D&ctype=huya_live&txyp=o%3An4%3B&fs=bgct";

    #[test]
    fn resolves_rooms_and_urls() {
        assert_eq!(balanced_object(" }"), None);
        assert_eq!(balanced_object(" { } tail"), Some("{ }"));
        let adapter = HuyaAdapter::new();
        assert_eq!(adapter.resolve("huya:660000").unwrap().room_key, "660000");
        assert_eq!(
            adapter
                .resolve("https://www.huya.com/11342412?x=1")
                .unwrap()
                .room_key,
            "11342412"
        );
        assert_eq!(
            adapter
                .resolve("https://www.huya.com/lpl")
                .unwrap()
                .room_key,
            "lpl"
        );
        assert!(adapter.resolve("https://www.douyu.com/9999").is_none());
    }

    #[test]
    fn builds_signed_stream_url() {
        let url = build_stream_url(
            "http://tx.flv.huya.com/src",
            "78941969-2559461593-10057-A-0-1",
            "flv",
            ANTI,
            4000,
            Codec::H264,
        )
        .expect("签名失败");
        assert!(url.starts_with("https://tx.flv.huya.com/src/78941969-"));
        assert!(url.contains("wsSecret="));
        assert!(url.contains("wsTime=6aec2a46"));
        assert!(url.contains("seqid="));
        assert!(url.contains("ratio=4000"));
        assert!(url.contains("codec=264"));
        assert!(url.contains("sv=2401090219"));
        // 同一输入两次签名必须不同：seqid 与 uid 每次重算。
        let again = build_stream_url(
            "http://tx.flv.huya.com/src",
            "s",
            "flv",
            ANTI,
            4000,
            Codec::H264,
        )
        .unwrap();
        assert_ne!(url, again);
        let h265 = build_stream_url(
            "http://tx.flv.huya.com/src",
            "s",
            "flv",
            ANTI,
            20100,
            Codec::H265,
        )
        .unwrap();
        assert!(h265.contains("codec=265"));
        assert!(h265.contains("ratio=20100"));
    }

    #[test]
    fn picks_quality_close_to_request() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光10M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 },
                { "sDisplayName": "高清", "iBitRate": 900, "iCodecType": 0 },
                { "sDisplayName": "流畅", "iBitRate": 500, "iCodecType": 0 }
            ]
        });
        assert_eq!(pick_quality(&stream, 10000, 30_000).bitrate, 0);
        assert_eq!(pick_quality(&stream, 10000, 30_000).qn, 100_000);
        assert_eq!(pick_quality(&stream, 400, 30_000).bitrate, 4000);
        assert_eq!(pick_quality(&stream, 400, 30_000).qn, 400);
        assert_eq!(pick_quality(&stream, 250, 30_000).bitrate, 2000);
        assert_eq!(pick_quality(&stream, 250, 30_000).qn, 250);
        assert_eq!(pick_quality(&stream, 150, 30_000).bitrate, 900);
        assert_eq!(pick_quality(&stream, 150, 30_000).qn, 150);
        assert_eq!(pick_quality(&stream, 80, 30_000).bitrate, 500);
        assert_eq!(pick_quality(&stream, 80, 30_000).name, "流畅");
        // HEVC 专用档位必须精确回选，不能退到 H.264 或相邻码率。
        let hdr4k = pick_quality(&stream, 30_000, 30_000);
        assert_eq!(
            (hdr4k.bitrate, hdr4k.qn, hdr4k.codec),
            (20_100, 30_000, Codec::H265)
        );
        let uhd4k = pick_quality(&stream, 20_000, 30_000);
        assert_eq!(
            (uhd4k.bitrate, uhd4k.qn, uhd4k.codec),
            (20_000, 20_000, Codec::H265)
        );
        let hdr2k = pick_quality(&stream, 15_100, 30_000);
        assert_eq!(
            (hdr2k.bitrate, hdr2k.qn, hdr2k.codec),
            (14_100, 15_100, Codec::H265)
        );
        let uhd2k = pick_quality(&stream, 15_000, 30_000);
        assert_eq!(
            (uhd2k.bitrate, uhd2k.qn, uhd2k.codec),
            (14_000, 15_000, Codec::H265)
        );
        // 没有 vMultiStreamInfo 时退回原画。
        assert_eq!(pick_quality(&serde_json::json!({}), 250, 30_000).bitrate, 0);
    }

    #[test]
    fn capped_hevc_without_exact_target_uses_allowed_fallback() {
        let stream = serde_json::json!({"vMultiStreamInfo":[
            {"iBitRate": 20000, "iCodecType":1, "sDisplayName":"4K"},
            {"iBitRate": 14000, "iCodecType":1, "sDisplayName":"2K"}]});
        let quality = pick_quality(&stream, 20000, 15100);
        assert_eq!((quality.bitrate, quality.qn), (14000, 15000));
    }

    #[test]
    fn quality_cap_uses_actual_probe_results() {
        assert_eq!(quality_cap(Some(true), None), 30_000);
        assert_eq!(quality_cap(Some(false), Some(true)), 20_000);
        assert_eq!(quality_cap(Some(false), Some(false)), 15_100);
        assert_eq!(quality_cap(None, None), 20_000);
        assert!(quality_available(15_100, 15_100));
        assert!(!quality_available(20_000, 15_100));
        assert!(!quality_available(30_000, 15_100));
    }

    fn four_k_room_stream() -> Value {
        serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "蓝光10M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        })
    }

    fn quality_available_by_qn(stream: &Value, cap: u32, qn: u32) -> bool {
        quality_options(stream, cap, true)
            .into_iter()
            .find(|quality| quality.qn == qn)
            .unwrap_or_else(|| panic!("缺少画质档 {qn}"))
            .available
    }

    #[test]
    fn unprobed_low_or_default_request_keeps_room_4k_available() {
        let stream = four_k_room_stream();
        for qn in [0, 4000, 15_100] {
            let (selection_cap, availability_cap) = quality_caps_for_request(qn, None);
            // 本次选流仍不会误选未探测的 4K HEVC。
            assert_eq!(selection_cap, 15_100);
            assert!(
                quality_available_by_qn(&stream, availability_cap, 20_000),
                "qn={qn} 未做 4K 探针时 4K 必须保持可选"
            );
            assert!(
                quality_available_by_qn(&stream, availability_cap, 30_000),
                "qn={qn} 未做 4K 探针时 4K HDR 必须保持可选"
            );
            assert!(quality_available_by_qn(&stream, availability_cap, 15_100));
        }
    }

    #[test]
    fn explicit_4k_probe_downgrade_marks_only_unavailable_tiers() {
        let stream = four_k_room_stream();
        // 显式请求 4K，但探针确认 4K/4K HDR 都不可用：两档置灰，2K HDR 仍可选。
        let (selection_cap, availability_cap) =
            quality_caps_for_request(20_000, Some(quality_cap(Some(false), Some(false))));
        assert_eq!((selection_cap, availability_cap), (15_100, 15_100));
        assert!(!quality_available_by_qn(&stream, availability_cap, 20_000));
        assert!(!quality_available_by_qn(&stream, availability_cap, 30_000));
        assert!(quality_available_by_qn(&stream, availability_cap, 15_100));

        // 探针确认仅 4K 可用、4K HDR 不可用时，只置灰 4K HDR。
        let (_, availability_cap) =
            quality_caps_for_request(30_000, Some(quality_cap(Some(false), Some(true))));
        assert!(quality_available_by_qn(&stream, availability_cap, 20_000));
        assert!(!quality_available_by_qn(&stream, availability_cap, 30_000));
        let unavailable_hint = quality_options(&stream, availability_cap, true)
            .into_iter()
            .find(|quality| quality.qn == 30_000)
            .unwrap()
            .hint
            .unwrap_or_default();
        assert!(unavailable_hint.contains("当前不可用"));
    }

    #[test]
    fn unavailable_4k_falls_back_to_2k_hdr() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "蓝光10M", "iBitRate": 0, "iCodecType": 0 }
            ]
        });
        // 两种 4K 都探测到 403：用户保存的 4K 偏好必须回落到 2K HDR。
        let cap = quality_cap(Some(false), Some(false));
        assert_eq!(cap, 15_100);
        let chosen = pick_quality(&stream, 20_000, cap);
        assert_eq!(
            (chosen.bitrate, chosen.qn, chosen.codec),
            (14_100, 15_100, Codec::H265)
        );
        // 实际探测确认 4K 可出流时，保留用户选择的 4K。
        let four_k = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 }
            ]
        });
        assert_eq!(pick_quality(&four_k, 20_000, 20_000).bitrate, 20_000);
    }

    #[test]
    fn bitrate_maps_canonical_and_custom_huya_qns() {
        assert_eq!(
            qn_for_bitrate(0),
            100_000,
            "0 源码率单独识别为 100000 自定义档"
        );
        assert_eq!(qn_for_bitrate(4_000), 400);
        assert_eq!(qn_for_bitrate(2_000), 250);
        assert_eq!(qn_for_bitrate(1_000), 150);
        assert_eq!(qn_for_bitrate(900), 150);
        assert_eq!(qn_for_bitrate(500), 80);
        assert_eq!(qn_for_bitrate(6_000), 106_000);
        assert_eq!(qn_for_bitrate(8_000), 108_000);
        assert_eq!(qn_for_bitrate(10_000), 110_000);
        assert_eq!(qn_for_bitrate(20_100), 120_100);
        assert_eq!(target_bitrate(106_000), 6_000);
        assert_eq!(target_bitrate(108_000), 8_000);
        assert_eq!(target_bitrate(100_000), 0);
    }

    #[test]
    fn huya_4m_6m_8m_menu_is_distinct_and_ordered() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光6M", "iBitRate": 6000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 },
                { "sDisplayName": "蓝光8M", "iBitRate": 8000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&stream, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![108_000, 106_000, 104_000, 250]);
        assert_eq!(
            select_quality_with_policy(&stream, 104_000, 30_000, true)
                .unwrap()
                .bitrate,
            4000
        );
        assert_eq!(
            select_quality_with_policy(&stream, 400, 30_000, true)
                .unwrap()
                .qn,
            104_000
        );
        assert_eq!(qualities[0].label, "蓝光8M");
        assert_eq!(qualities[1].label, "蓝光6M");
        assert!(qualities[0].hint.as_deref().unwrap_or("").contains("8000"));
        assert!(qualities[1].hint.as_deref().unwrap_or("").contains("6000"));
    }

    #[test]
    fn recording_picks_exact_custom_bitrates_and_keeps_lower_fallbacks() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光6M", "iBitRate": 6000, "iCodecType": 0 },
                { "sDisplayName": "蓝光8M", "iBitRate": 8000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 }
            ]
        });
        let six = pick_quality_with_policy(&stream, 106_000, 30_000, true);
        assert_eq!((six.bitrate, six.qn), (6000, 106_000));
        let eight = pick_quality_with_policy(&stream, 108_000, 30_000, true);
        assert_eq!((eight.bitrate, eight.qn), (8000, 108_000));
        // 4M 缺失时旧版蓝光 400 取最低可用普通蓝光（6M），不能误降 2M。
        let legacy = pick_quality_with_policy(&stream, 400, 30_000, true);
        assert_eq!((legacy.bitrate, legacy.name.as_str()), (6000, "蓝光6M"));
        let explicit = select_quality_with_policy(&stream, 104_000, 30_000, true).unwrap();
        assert_eq!((explicit.bitrate, explicit.qn), (2000, 250));
        let catalog = quality_options(&stream, 30_000, true);
        assert_eq!(
            crate::platform::compare_quality("huya", &catalog, 400, legacy.qn),
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &catalog, 104_000, legacy.qn),
            Some(std::cmp::Ordering::Less)
        );
    }

    #[test]
    fn recording_ordinary_2k_never_falls_into_2k_hdr() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 }
            ]
        });
        let chosen = pick_quality_with_policy(&stream, 15_000, 30_000, true);
        assert_eq!(chosen.codec, Codec::H264);
        assert_eq!(chosen.bitrate, 4000, "普通 2K 缺失时先退较低普通档");
        // 只剩 2K HDR 时没有合规普通档，不能选入 HDR。
        let hdr_only = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 }
            ]
        });
        assert!(select_quality_with_policy(&hdr_only, 15_000, 30_000, true).is_none());
        assert_eq!(
            select_quality_with_policy(&hdr_only, 30_000, 30_000, true)
                .unwrap()
                .qn,
            15_100
        );
        // 最高可用允许 HDR。
        let highest = pick_quality_with_policy(&hdr_only, 40_000, 30_000, true);
        assert_eq!(
            (highest.bitrate, highest.qn, highest.codec),
            (14100, 15_100, Codec::H265)
        );
    }

    #[test]
    fn four_k_probe_timeout_keeps_ordinary_4k_selectable() {
        let stream = four_k_room_stream();
        let (selection_cap, availability_cap) =
            quality_caps_for_request(20_000, Some(quality_cap(None, None)));
        assert!(quality_available_by_qn(&stream, availability_cap, 20_000));
        let chosen = pick_quality_with_policy(&stream, 20_000, selection_cap, true);
        assert_eq!(chosen.bitrate, 20_000);
    }

    #[test]
    fn profile_room_is_used_as_stable_id() {
        let body = r#"{"profileRoom":660000,"isOn":true}"#;
        assert_eq!(stable_room_id(body).as_deref(), Some("660000"));
        assert_eq!(
            stable_room_id(r#"{"profileRoom":"660000"}"#).as_deref(),
            Some("660000")
        );
        assert_eq!(stable_room_id(r#"{"profileRoom":0}"#), None);
        assert_eq!(stable_room_id("{}"), None);
    }

    #[test]
    fn parses_numeric_room_fields() {
        let body = r#"{"totalCount":1362495,"startTime":1793092036,"zero":0}"#;
        assert_eq!(number_field::<u64>(body, "totalCount"), Some(1_362_495));
        assert_eq!(number_field::<i64>(body, "startTime"), Some(1_793_092_036));
        assert_eq!(number_field::<u64>(body, "zero"), Some(0));
        assert_eq!(
            number_field::<u64>(r#"{"totalCount":"42"}"#, "totalCount"),
            Some(42)
        );
        assert_eq!(number_field::<u64>(body, "missing"), None);
    }

    #[test]
    fn t02_huya_page_room_title_wins_and_decodes_html_entities() {
        let body = r#"<h2 class="title" id="J_roomTitle" title="A&amp;B&nbsp;&quot;决赛&quot; &#20320;&#x597d;">
            旧文本
        </h2>
        {"nick":"主播","introduction":"JSON 介绍","roomName":"旧预告","isOn":true,"startTime":1793092036,"totalCount":12345}"#;
        let live = parse_room_info_body(body, "660000");
        assert_eq!(live.room_name, "A&B \"决赛\" 你好");
        assert_eq!(live.extra["titleSource"], "J_roomTitle");
        assert!(crate::scene::title_from_response(&live));
        assert_eq!(
            crate::scene::usable_title(&live).as_deref(),
            Some("A&B \"决赛\" 你好")
        );
        assert!(!crate::scene::explicit_empty_title(&live));

        let single_quoted = r#"<h2 title='It&#39;s &lt;live&gt;' id='J_roomTitle'></h2>{"nick":"主播","isOn":true}"#;
        let info = parse_room_info_body(single_quoted, "660000");
        assert_eq!(info.room_name, "It's <live>");
        assert_eq!(info.extra["titleSource"], "J_roomTitle");

        let entity_blank =
            r#"<h2 id="J_roomTitle" title="&nbsp;"></h2>{"nick":"主播","isOn":true}"#;
        let blank = parse_room_info_body(entity_blank, "660000");
        assert!(crate::scene::usable_title(&blank).is_none());
        assert!(
            !crate::scene::explicit_empty_title(&blank),
            "实体解码后才变空白不算原始空值"
        );
    }

    #[test]
    fn t02_huya_title_falls_back_from_introduction_to_room_name() {
        // 页面没有 J_roomTitle：优先 introduction，忽略冲突的旧预告 roomName。
        let intro = parse_room_info_body(
            r#"{"nick":"主播","introduction":"本场介绍标题","roomName":"旧预告","isOn":true,"startTime":1793092036,"totalCount":12345}"#,
            "660000",
        );
        assert_eq!(intro.room_name, "本场介绍标题");
        assert_eq!(intro.extra["titleSource"], "introduction");
        assert!(crate::scene::title_from_response(&intro));
        assert_eq!(
            crate::scene::usable_title(&intro).as_deref(),
            Some("本场介绍标题")
        );
        assert!(!crate::scene::explicit_empty_title(&intro));

        // 实测多个在播房完全没有 roomName，只有本场 introduction。
        let missing_room_name = parse_room_info_body(
            r#"{"nick":"主播","introduction":"A\u0026amp;B","isOn":true,"startTime":1793092036,"totalCount":12345}"#,
            "660000",
        );
        assert_eq!(missing_room_name.room_name, "A&B");
        assert_eq!(missing_room_name.extra["titleSource"], "introduction");
        assert_eq!(
            crate::scene::usable_title(&missing_room_name).as_deref(),
            Some("A&B")
        );

        // 页面元素和 introduction 都不存在时才退到 roomName。
        let room_name = parse_room_info_body(
            r#"{"nick":"主播","roomName":"本场 roomName","isOn":true,"startTime":1793092036,"totalCount":12345}"#,
            "660000",
        );
        assert_eq!(room_name.room_name, "本场 roomName");
        assert_eq!(room_name.extra["titleSource"], "roomName");
        assert_eq!(
            crate::scene::usable_title(&room_name).as_deref(),
            Some("本场 roomName")
        );
    }

    #[test]
    fn t02_huya_title_separates_raw_empty_missing_and_placeholder() {
        for blank in ["", "   ", "\t\n"] {
            let page = format!(
                r#"<h2 id="J_roomTitle" title="{blank}"></h2>{{"nick":"主播","introduction":"本场介绍","roomName":"旧预告","isOn":true,"startTime":1793092036,"totalCount":12345}}"#
            );
            let info = parse_room_info_body(&page, "660000");
            assert_eq!(info.extra["titleSource"], "J_roomTitle");
            assert!(
                crate::scene::explicit_empty_title(&info),
                "页面 title 属性存在且纯空白才是明确空: {blank:?}"
            );
            assert!(crate::scene::usable_title(&info).is_none());

            let intro = format!(
                r#"{{"nick":"主播","introduction":"{blank}","roomName":"旧预告","isOn":true,"startTime":1793092036,"totalCount":12345}}"#
            );
            let info = parse_room_info_body(&intro, "660000");
            assert_eq!(info.extra["titleSource"], "introduction");
            assert!(
                crate::scene::explicit_empty_title(&info),
                "introduction 字段存在且纯空白时是明确空，不退回旧 roomName: {blank:?}"
            );
            assert!(crate::scene::usable_title(&info).is_none());
        }

        // 只有 roomName 原始空白才是明确空；缺失/null/非字符串都不是。
        for blank in ["", "   "] {
            let room = format!(
                r#"{{"nick":"主播","roomName":"{blank}","isOn":true,"startTime":1793092036,"totalCount":12345}}"#
            );
            let info = parse_room_info_body(&room, "660000");
            assert_eq!(info.extra["titleSource"], "roomName");
            assert!(crate::scene::explicit_empty_title(&info));
            assert!(crate::scene::usable_title(&info).is_none());
        }

        // J_roomTitle 元素存在但缺少 title 属性属于字段缺失，不等同空串，也不回退冲突字段。
        let missing_attr = parse_room_info_body(
            r#"<h2 id="J_roomTitle"></h2>{"nick":"主播","introduction":"本场介绍","roomName":"旧预告","isOn":true}"#,
            "660000",
        );
        assert_eq!(missing_attr.extra["titleSource"], "J_roomTitle");
        assert!(!crate::scene::explicit_empty_title(&missing_attr));
        assert!(crate::scene::usable_title(&missing_attr).is_none());

        for raw in [
            r#"{"nick":"主播","isOn":true,"startTime":1793092036,"totalCount":12345}"#,
            r#"{"nick":"主播","roomName":null,"introduction":null,"isOn":true}"#,
            r#"{"nick":"主播","roomName":123,"introduction":123,"isOn":true}"#,
            r#"{"nick":"主播","introduction":null,"roomName":null,"isOn":true}"#,
        ] {
            let info = parse_room_info_body(raw, "660000");
            assert_eq!(info.extra["titleSource"], "missing");
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "缺失/null/非字符串都不能当明确空: {raw}"
            );
            assert!(crate::scene::usable_title(&info).is_none(), "{raw}");
        }

        for raw in [
            r#"<h2 id="J_roomTitle" title="--"></h2>{"nick":"主播","isOn":true}"#,
            r#"{"nick":"主播","introduction":"N/A","roomName":"旧预告","isOn":true}"#,
            r#"{"nick":"主播","roomName":"undefined","isOn":true}"#,
            r#"{"nick":"主播","roomName":"-","isOn":true}"#,
        ] {
            let info = parse_room_info_body(raw, "660000");
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "占位词不是明确空: {raw}"
            );
            assert!(crate::scene::usable_title(&info).is_none(), "{raw}");
        }

        let empty_intro_blocks_preview = parse_room_info_body(
            r#"{"nick":"主播","introduction":"","roomName":"-","isOn":true}"#,
            "660000",
        );
        assert_eq!(
            empty_intro_blocks_preview.extra["titleSource"],
            "introduction"
        );
        assert!(crate::scene::explicit_empty_title(
            &empty_intro_blocks_preview
        ));
        assert!(crate::scene::usable_title(&empty_intro_blocks_preview).is_none());

        let offline =
            parse_room_info_body(r#"{"nick":"主播","roomName":"","isOn":false}"#, "660000");
        assert!(!crate::scene::explicit_empty_title(&offline));
    }

    #[test]
    fn offline_and_replay_rooms_drop_stale_start_time_and_online() {
        let offline = r#"{"nick":"主播","roomName":"标题","isOn":false,"startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(offline, "660000");
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "离线房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "离线房间在线人数应归零");

        let replay = r#"<h2 id="J_roomTitle" title="本场回放"></h2>{"nick":"主播","roomName":"重播","isOn":true,"is_replay":"1","startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(replay, "660000");
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "重播房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "重播房间在线人数应归零");
        assert!(crate::scene::usable_title(&info).is_none());
        assert!(!crate::scene::explicit_empty_title(&info));

        let banned = r#"该主播涉嫌违规 <h2 id="J_roomTitle" title="本场标题"></h2>{"nick":"主播","roomName":"标题","isOn":true,"startTime":1793092036,"totalCount":12345}"#;
        let info = parse_room_info_body(banned, "660000");
        assert!(!info.is_live);
        assert_eq!(info.room_name, "该主播涉嫌违规，正在整改中");
        assert_eq!(info.started_at, None);
        assert_eq!(info.online, Some(0));
        assert!(crate::scene::usable_title(&info).is_none());
        assert!(!crate::scene::explicit_empty_title(&info));

        let live = r#"{"nick":"主播","roomName":"标题","isOn":true,"startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(live, "660000");
        assert!(info.is_live);
        assert_eq!(info.started_at, Some(1793092036));
        assert_eq!(info.online, Some(12345));
    }

    #[test]
    fn parses_is_on_and_unescapes() {
        assert!(parse_is_on(r#"{"isOn":true,"x":1}"#));
        assert!(parse_is_on(r#"{"isOn":"true"}"#));
        assert!(!parse_is_on(r#"{"isOn":false}"#));
        assert_eq!(unescape(r#"\u4e2d\u6587"#), "中文");
        assert_eq!(unescape(r#"\uD83D\uDE00\u4e2d"#), "😀中");
        assert_eq!(
            field(r#"{"nick":"\u5c0f\u660e","b":2}"#, "nick"),
            Some(r#"\u5c0f\u660e"#)
        );
    }

    #[test]
    fn replay_is_not_live() {
        assert!(parse_is_replay(r#"{"isOn":true,"is_replay":"1"}"#));
        assert!(parse_is_replay(r#"{"live_status_text":"重播中"}"#));
        assert!(parse_is_replay(
            r#"{"a":{"is_replay":"0"},"b":{"is_replay":"1"}}"#
        ));
        assert!(!parse_is_replay(r#"{"is_replay":"0"}"#));
        assert!(!parse_is_replay(r#"{"isOn":true}"#));
    }

    #[test]
    fn maps_cdn_labels() {
        assert_eq!(cdn_label("AL"), "阿里云");
        assert_eq!(cdn_label("TX15"), "腾讯云 15");
        assert_eq!(cdn_label("AL13"), "阿里云 13");
        assert_eq!(cdn_label("default"), "default");
    }

    #[test]
    fn pick_quality_40000_prefers_high_h264_over_low_hevc() {
        let low_hevc_only = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光10M", "iBitRate": 10000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M-265", "iBitRate": 4000, "iCodecType": 2 }
            ]
        });
        // 全局 4K 档（40000）按虎牙上限 cap_qn=30000 钳制后进入 HEVC 分支，
        // 房间仅有低码率 4M HEVC 时必须回落 10M H.264，不能降级成 4M HEVC。
        let picked = pick_quality(&low_hevc_only, 40_000, 30_000);
        assert_eq!(picked.codec, Codec::H264);
        assert_eq!(picked.bitrate, 10_000);

        let with_hdr_hevc = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光10M", "iBitRate": 10000, "iCodecType": 0 },
                { "sDisplayName": "原画20M-265", "iBitRate": 20000, "iCodecType": 2 }
            ]
        });
        let picked = pick_quality(&with_hdr_hevc, 40_000, 30_000);
        assert_eq!(picked.codec, Codec::H265);
        assert_eq!(picked.bitrate, 20_000);
    }

    #[test]
    fn extracts_balanced_stream_object() {
        let body = r#"var x = 1; stream: {"data":[{"a":{"b":1}}]} ; var y = 2;"#;
        let value = extract_stream_json(body).expect("解析失败");
        assert_eq!(
            value.pointer("/data/0/a/b").and_then(Value::as_i64),
            Some(1)
        );
    }

    #[test]
    fn stream_not_ready_only_for_explicitly_empty_game_stream_list() {
        let explicit: Value =
            serde_json::from_str(r#"{"data":[{"gameStreamInfoList":[]}]}"#).unwrap();
        assert!(matches!(
            empty_groups_error(&explicit),
            PlatformError::StreamNotReady(_)
        ));

        for raw in [
            r#"{"data":[{}]}"#,
            r#"{"data":[{"gameStreamInfoList":null}]}"#,
            r#"{"data":[{"gameStreamInfoList":{}}]}"#,
            r#"{"data":[]}"#,
            r#"{"data":[{"gameStreamInfoList":[{"sStreamName":"x"}]}]}"#,
        ] {
            let stream: Value = serde_json::from_str(raw).unwrap();
            assert!(
                matches!(empty_groups_error(&stream), PlatformError::NotLive),
                "缺失、畸形或非空线路列表必须保持原逻辑: {raw}"
            );
        }
    }

    /// 联网冒烟：cargo test --lib -- --ignored --nocapture huya
    #[tokio::test]
    #[ignore = "需要访问虎牙接口"]
    async fn live_room_probe() {
        let adapter = HuyaAdapter::new();
        let rid = std::env::var("OMNIREC_HUYA_ROOM").unwrap_or_else(|_| "660000".into());
        let room = adapter
            .resolve(&format!("huya:{rid}"))
            .expect("解析房间号失败");
        let info = adapter.room_info(&room).await.expect("取房间信息失败");
        println!(
            "room: {} / {} live={}",
            info.host_name, info.room_name, info.is_live
        );
        let (body, _) = http::get_text(
            "huya",
            Purpose::Stream,
            &format!("{ROOM_HOST}/{}", room.room_key),
            REFERER_HOME,
            &[],
        )
        .await
        .expect("取页面失败");
        if let Some(stream) = extract_stream_json(&body) {
            println!("probed cap_qn={:?}", probed_quality_cap(&stream).await);
        }
        match adapter.stream_groups(&room, 10000).await {
            Ok(groups) => {
                println!("groups={}", groups.len());
                for group in &groups {
                    println!("  line {} priority {}", group.name, group.priority);
                    for candidate in group.candidates.iter().take(2) {
                        println!(
                            "    {} weight={} qn={} ratio={} url={}",
                            candidate.name,
                            candidate.weight,
                            candidate.attrs.get("qn").cloned().unwrap_or_default(),
                            candidate
                                .attrs
                                .get("bitrateKbps")
                                .cloned()
                                .unwrap_or_default(),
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
