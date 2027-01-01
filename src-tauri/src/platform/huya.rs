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

        if is_room_not_found(&body) {
            return Err(PlatformError::RoomNotFound(format!(
                "虎牙房间 {}",
                room.room_key
            )));
        }

        parse_room_info_body(&body, &room.room_key)
    }

    async fn stream_plan(&self, room: &RoomRef, qn: u32) -> Result<StreamPlan, PlatformError> {
        let referer = format!("{ROOM_HOST}/{}", room.room_key);
        let (body, _) =
            http::get_text("huya", Purpose::Stream, &referer, REFERER_HOME, &[]).await?;
        if is_room_not_found(&body) {
            return Err(PlatformError::RoomNotFound(format!(
                "虎牙房间 {}",
                room.room_key
            )));
        }
        // 重播房间的 isOn 也是 true，但它不是直播；不拦住会把回放当成直播录制。
        if !checked_live_state(&body)? {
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
        let probed_state = if wants_high_probe {
            Some(probed_quality_cap_state(&stream).await?)
        } else {
            None
        };
        let probed_cap = probed_state.as_ref().map(|state| state.cap);
        let hdr_probe_uncertain = probed_state.as_ref().map(|state| state.hdr_probe_uncertain);
        let (selection_cap, availability_cap) = quality_caps_for_request(qn, probed_cap);
        let has_stream_options = stream
            .get("vMultiStreamInfo")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty());
        let quality = resolve_plan_quality(
            select_quality_with_policy(&stream, qn, selection_cap, recording),
            has_stream_options,
        )?;
        // 观看最高可用或显式 HEVC 目标选中 HEVC 时，用同一份房间数据附带一条合法
        // H.264 备用候选，供设备不支持/无法解码 HEVC 时在已有候选中回退；
        // 不增加请求、不改录制路径与首选精确命中。
        let backup_quality =
            watch_h264_backup_quality(&stream, qn, selection_cap, &quality, recording);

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
                if let Some(backup) = backup_quality.as_ref() {
                    if let Some(url) = build_stream_url(
                        &base,
                        &stream_name,
                        &suffix,
                        &anti,
                        backup.bitrate,
                        backup.codec,
                    ) {
                        candidates.push(candidate(
                            url,
                            StreamFormat::Flv,
                            1000.0 + priority as f64 - 0.25,
                            &cdn,
                            &stream_name,
                            &referer,
                            backup,
                        ));
                    }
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

        let qualities = quality_options_with_probe_state(
            &stream,
            availability_cap,
            recording,
            hdr_probe_uncertain,
        );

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

/// 判断虎牙房间页是否明确表示「房间不存在」。
///
/// 除旧版明确文案外，虎牙对不存在的数字/字母房间返回 HTTP 200 占位页：
/// `J_roomTitle` 为 `"的直播间"`，且 `TT_ROOM_DATA` 与 `TT_PROFILE_INFO` 的核心身份和
/// 状态字段均为明确空值/零值/OFF；缺元数据、解析失败或含主播档案（如 `lol`）时返回 false。
fn is_room_not_found(body: &str) -> bool {
    if body.contains("虎牙君找不到这个主播") || body.contains("该主播不存在") {
        return true;
    }
    if body.contains("该主播涉嫌违规")
        || parse_is_on(body) == Some(true)
        || parse_is_replay(body)
        || page_room_title_attr(body) != Some(Some("的直播间"))
    {
        return false;
    }
    let (Some(room), Some(profile)) = (
        extract_js_object(body, "TT_ROOM_DATA"),
        extract_js_object(body, "TT_PROFILE_INFO"),
    ) else {
        return false;
    };
    let room_empty = room.get("state").and_then(Value::as_str) == Some("OFF")
        && room.get("isOn").and_then(Value::as_bool) == Some(false)
        && room.get("isReplay").and_then(Value::as_bool) == Some(false)
        && is_zero(&room, "isRedirectHuya")
        && is_zero(&room, "profileRoom")
        && is_empty_str(&room, "privateHost");
    let profile_empty = is_zero(&profile, "profileRoom")
        && is_zero(&profile, "lp")
        && is_zero(&profile, "yyid")
        && is_zero(&profile, "freezeLevel")
        && is_empty_str(&profile, "nick")
        && is_empty_str(&profile, "host");
    if !(room_empty && profile_empty) {
        return false;
    }
    if body.contains("stream: {") {
        let Some(stream) = extract_stream_json(body) else {
            return false;
        };
        if stream
            .pointer("/data/0/gameStreamInfoList")
            .is_some_and(|v| !matches!(v, Value::Array(list) if list.is_empty()))
        {
            return false;
        }
    }
    true
}

fn extract_js_object(body: &str, name: &str) -> Option<Value> {
    let mut rest = body;
    while let Some(pos) = rest.find(name) {
        let before = rest[..pos].chars().next_back();
        let after = &rest[pos + name.len()..];
        if before.is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_') {
            if let Some(text) = after
                .trim_start()
                .strip_prefix('=')
                .and_then(balanced_object)
            {
                return serde_json::from_str(text).ok();
            }
        }
        rest = after;
    }
    None
}

fn is_zero(obj: &Value, key: &str) -> bool {
    matches!(obj.get(key), Some(Value::Number(n)) if n.as_u64() == Some(0))
        || matches!(obj.get(key), Some(Value::String(s)) if s == "0")
}

fn is_empty_str(obj: &Value, key: &str) -> bool {
    matches!(obj.get(key), Some(Value::String(s)) if s.is_empty())
}

/// 从房间页正文解析 RoomInfo；未开播（含封禁、重播）时不能带上一场的旧开播时间与在线人数。
fn parse_room_info_body(body: &str, room_key: &str) -> Result<RoomInfo, PlatformError> {
    let banned = body.contains("该主播涉嫌违规");
    let nick = field(body, "nick")
        .map(unescape)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("主播 {room_key}"));
    let parsed_title = parse_huya_title(body);
    let room_name = parsed_title.text;

    let replay = parse_is_replay(body);
    // 封禁房间返回「未开播」而不是错误，避免监控每轮都重试（docs/07 §5.5）。
    // 重播房间的 `isOn` 仍是 true，但 `is_replay=1`；按未开播处理，
    // 否则会把一段回放当成直播去录制，且回放源不提供 4K。
    let is_live = checked_live_state(body)?;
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

    Ok(RoomInfo {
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
    })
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

struct ProbedQualityCap {
    cap: u32,
    hdr_probe_uncertain: bool,
}

/// 用实际取流结果决定 4K 上限；探测不确定时最多解锁非 HDR 的 4K。
/// 同时保留 4K HDR 探测是否不确定，供菜单区分明确不可用与暂未确认。
async fn probed_quality_cap_state(stream: &Value) -> Result<ProbedQualityCap, PlatformError> {
    let has_4k = stream
        .get("vMultiStreamInfo")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|item| item.get("iBitRate").and_then(Value::as_u64).unwrap_or(0) >= 20_000)
        });
    if !has_4k {
        return Ok(ProbedQualityCap {
            cap: 15_100,
            hdr_probe_uncertain: false,
        });
    }
    let hdr = probe_quality(stream, 30_000).await?;
    if hdr == Some(true) {
        return Ok(ProbedQualityCap {
            cap: 30_000,
            hdr_probe_uncertain: false,
        });
    }
    let uhd = probe_quality(stream, 20_000).await?;
    Ok(ProbedQualityCap {
        cap: quality_cap(hdr, uhd),
        hdr_probe_uncertain: hdr.is_none(),
    })
}

#[cfg(test)]
async fn probed_quality_cap(stream: &Value) -> Result<u32, PlatformError> {
    Ok(probed_quality_cap_state(stream).await?.cap)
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

/// 虎牙档位原始信息：请求码率、编码、档位标识与同场排序依据。
///
/// `bitrate` 是实际传给 ratio 的值：0 始终表示源码率请求，不能替换成平台显示名里的
/// 数字；`rank_kbps` 仅保存能由同场平台证据确认的可比较码率，未知时为 None。
#[derive(Debug, Clone)]
struct HuyaQualityOption {
    bitrate: u32,
    name: String,
    qn: u32,
    codec: Codec,
    special: bool,
    platform_index: usize,
    rank_kbps: Option<u32>,
}

const CUSTOM_QN_BASE: u32 = 100_000;

fn room_source_bitrate(stream: &Value) -> Option<u32> {
    let value = stream
        .pointer("/data/0/gameLiveInfo/bitRate")
        .or_else(|| stream.pointer("/gameLiveInfo/bitRate"))?;
    let bitrate = match value {
        Value::Number(number) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .or_else(|| {
                number.as_f64().and_then(|value| {
                    (value.is_finite() && value > 0.0 && value <= f64::from(u32::MAX))
                        .then_some(value.round() as u32)
                })
            }),
        Value::String(text) => text.trim().parse::<u32>().ok(),
        _ => None,
    }?;
    (bitrate > 0).then_some(bitrate)
}

/// 只用于校验源码率档名与房间标称码率是否一致，不能单独作为档位码率来源。
fn display_name_bitrate_kbps(name: &str) -> Option<u32> {
    let bytes = name.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index < bytes.len()
            && bytes[index] == b'.'
            && index + 1 < bytes.len()
            && bytes[index + 1].is_ascii_digit()
        {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
        }
        let number = &name[start..index];
        let mut unit_start = index;
        while unit_start < bytes.len() && bytes[unit_start].is_ascii_whitespace() {
            unit_start += 1;
        }
        let lower = name[unit_start..].to_ascii_lowercase();
        let megabit = if lower.starts_with("mbps") || lower.starts_with("mbit") {
            true
        } else if let Some(after_m) = lower.strip_prefix('m') {
            after_m
                .as_bytes()
                .first()
                .is_none_or(|byte| !byte.is_ascii_alphabetic())
        } else {
            false
        };
        if megabit {
            if let Ok(value) = number.parse::<f64>() {
                let kbps = (value * 1000.0).round();
                if kbps.is_finite() && kbps > 0.0 && kbps <= f64::from(u32::MAX) {
                    return Some(kbps as u32);
                }
            }
        }
    }
    None
}

/// 结合房间标称码率、同编码同类型的档名与平台清单顺序确认源码率档排名。
///
/// 三项一致才给出可比码率；字段缺失时返回 None，由平台清单顺序兜底；证据冲突时同样
/// 返回 None，保留档位可精确回选，不靠档名数字或内部编号判断高低。
fn resolve_source_rank(
    option: &HuyaQualityOption,
    options: &[HuyaQualityOption],
    nominal_kbps: Option<u32>,
) -> Option<u32> {
    let nominal = nominal_kbps?;
    if display_name_bitrate_kbps(&option.name).is_some_and(|name| name != nominal) {
        return None;
    }
    let mut peers: Vec<&HuyaQualityOption> = options
        .iter()
        .filter(|peer| {
            peer.platform_index != option.platform_index
                && peer.bitrate > 0
                && peer.codec == option.codec
                && peer.special == option.special
        })
        .collect();
    peers.sort_by_key(|peer| peer.platform_index);
    let order_reliable = peers
        .windows(2)
        .all(|pair| pair[0].bitrate >= pair[1].bitrate);
    let order_conflicts = order_reliable
        && peers.iter().any(|peer| {
            if option.platform_index < peer.platform_index {
                nominal < peer.bitrate
            } else if option.platform_index > peer.platform_index {
                nominal > peer.bitrate
            } else {
                false
            }
        });
    (!order_conflicts).then_some(nominal)
}

/// 平台原始顺序是否可供跨编码特殊版本/源码流参照：同一编码的显式码率档
/// 必须按平台顺序保持不升序；乱序或冲突时退回明确码率排序。
fn platform_order_reliable(options: &[HuyaQualityOption]) -> bool {
    for codec in [Codec::H264, Codec::H265] {
        let mut explicit: Vec<&HuyaQualityOption> = options
            .iter()
            .filter(|option| option.codec == codec && option.bitrate > 0)
            .collect();
        explicit.sort_by_key(|option| option.platform_index);
        if explicit
            .windows(2)
            .any(|pair| pair[0].bitrate < pair[1].bitrate)
        {
            return false;
        }
    }
    true
}

fn fallback_rank_quality_options(options: &[HuyaQualityOption]) -> Vec<HuyaQualityOption> {
    let mut known: Vec<HuyaQualityOption> = options
        .iter()
        .filter(|option| option.rank_kbps.is_some())
        .cloned()
        .collect();
    let mut unknown: Vec<HuyaQualityOption> = options
        .iter()
        .filter(|option| option.rank_kbps.is_none())
        .cloned()
        .collect();
    known.sort_by(|left, right| {
        right
            .rank_kbps
            .cmp(&left.rank_kbps)
            .then_with(|| (right.codec == Codec::H264).cmp(&(left.codec == Codec::H264)))
            .then_with(|| left.platform_index.cmp(&right.platform_index))
            .then_with(|| right.qn.cmp(&left.qn))
    });
    unknown.sort_by(|left, right| {
        left.platform_index
            .cmp(&right.platform_index)
            .then_with(|| right.qn.cmp(&left.qn))
    });
    let mut ordered = known;
    for option in unknown {
        let position = ordered
            .iter()
            .position(|known| known.platform_index > option.platform_index)
            .unwrap_or(ordered.len());
        ordered.insert(position, option);
    }
    ordered
}

fn rank_quality_options(options: &[HuyaQualityOption]) -> Vec<HuyaQualityOption> {
    if !platform_order_reliable(options) {
        return fallback_rank_quality_options(options);
    }
    let mut raw: Vec<HuyaQualityOption> = options.to_vec();
    raw.sort_by_key(|option| option.platform_index);
    // 普通显式档（非特殊版本、非源流）跨编码按可靠明确码率排序，两个方向都纠正
    // 平台乱序；同码率等价时 H.264 优先。特殊版本与源流继续按可信平台顺序。
    let mut kept: Vec<HuyaQualityOption> = Vec::new();
    let mut ordinary: Vec<HuyaQualityOption> = Vec::new();
    for option in raw {
        if option.codec != Codec::H264 && option.codec != Codec::H265 {
            kept.push(option);
        } else if !option.special && option.bitrate > 0 && option.rank_kbps.is_some() {
            ordinary.push(option);
        } else {
            kept.push(option);
        }
    }
    ordinary.sort_by(|left, right| {
        right
            .rank_kbps
            .cmp(&left.rank_kbps)
            .then_with(|| (right.codec == Codec::H264).cmp(&(left.codec == Codec::H264)))
            .then_with(|| left.platform_index.cmp(&right.platform_index))
            .then_with(|| right.qn.cmp(&left.qn))
    });
    for option in ordinary {
        let by_rank = kept
            .iter()
            .rposition(|existing| match (existing.rank_kbps, option.rank_kbps) {
                (Some(existing_rank), Some(rank)) if existing_rank > rank => true,
                (Some(existing_rank), Some(rank)) if existing_rank == rank => {
                    if existing.codec != option.codec {
                        existing.codec == Codec::H264
                    } else {
                        existing.platform_index < option.platform_index
                    }
                }
                _ => false,
            })
            .map(|index| index + 1)
            .unwrap_or(0);
        let by_platform = kept
            .iter()
            .rposition(|existing| existing.platform_index < option.platform_index)
            .map(|index| index + 1)
            .unwrap_or(0);
        kept.insert(by_rank.max(by_platform), option);
    }
    kept
}

fn parse_quality_options(stream: &Value, recording: bool) -> Vec<HuyaQualityOption> {
    let mut options = Vec::new();
    let Some(list) = stream.get("vMultiStreamInfo").and_then(Value::as_array) else {
        return options;
    };
    for (platform_index, item) in list.iter().enumerate() {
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
            platform_index,
            rank_kbps: (bitrate > 0).then_some(bitrate),
        });
    }
    let nominal_kbps = room_source_bitrate(stream);
    let ranks: Vec<Option<u32>> = options
        .iter()
        .map(|option| {
            if option.bitrate > 0 {
                Some(option.bitrate)
            } else {
                resolve_source_rank(option, &options, nominal_kbps)
            }
        })
        .collect();
    for (option, rank) in options.iter_mut().zip(ranks) {
        option.rank_kbps = rank;
    }
    rank_quality_options(&options)
}

fn is_special_quality(name: &str, codec: Codec, bitrate: u32) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("HDR")
        || upper.contains("DOLBY")
        || name.contains("杜比")
        || (codec != Codec::H264 && matches!(bitrate, 14_100 | 20_100))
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
    text.to_string()
}

/// 从房间 vMultiStreamInfo 生成画质菜单：保留 H.264 与高码率 HEVC 的真实档位。
fn quality_options(stream: &Value, availability_cap: u32, recording: bool) -> Vec<QualityInfo> {
    quality_options_with_probe_state(stream, availability_cap, recording, None)
}

/// `hdr_probe_uncertain` 为 None 表示调用方未提供探测状态，此时对无法确认的 4K HDR
/// 档位不声明不可用原因；Some(true) 表示探测超时/异常，Some(false) 表示有明确拒绝证据。
fn quality_options_with_probe_state(
    stream: &Value,
    availability_cap: u32,
    recording: bool,
    hdr_probe_uncertain: Option<bool>,
) -> Vec<QualityInfo> {
    let mut qualities: Vec<QualityInfo> = Vec::new();
    for option in parse_quality_options(stream, recording) {
        let h264 = option.codec == Codec::H264;
        let codec = if h264 { "h264" } else { "h265" };
        if let Some(existing) = qualities.iter_mut().find(|quality| quality.qn == option.qn) {
            if !existing.codecs.iter().any(|item| item == codec) {
                existing.codecs.push(codec.to_string());
            }
            continue;
        }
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
        let hdr_unconfirmed = option.qn == 30_000
            && match hdr_probe_uncertain {
                Some(true) => true,
                Some(false) => false,
                None => availability_cap > 15_100,
            };
        let unavailable_reason = if available || hdr_unconfirmed {
            None
        } else {
            Some("unavailable".to_string())
        };
        qualities.push(QualityInfo {
            qn: option.qn,
            label: option.name.clone(),
            hint: Some(hint),
            available,
            codec: Some(codec.to_string()),
            short_label: Some(short_quality_label(&option.name)),
            codecs: vec![codec.to_string()],
            unavailable_reason,
            rank_kbps: option.rank_kbps,
        });
    }
    qualities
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

fn is_special_target_qn(qn: u32) -> bool {
    matches!(qn, 15_100 | 30_000)
}

/// 选档核心：录制与观看共用普通档排除 HDR/杜比（D2）、特殊档先同清晰度普通版
/// 再按等价档/最近低档/最近高档回退的规则；观看仅自动 `qn=0` 保留 H.264 优先策略。
///
/// options 已按同场证据排成最佳在前；未确认排名的源码率档只按平台清单位置参与排序，
/// 与菜单和录制比较器使用同一档位依据。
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
        source.first().copied().map(option_to_quality)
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
            .min_by_key(|option| (option.rank_kbps, option.platform_index));
        if let Some(option) = blue {
            return Some(option_to_quality(option));
        }
    }

    let catalog = quality_options(stream, cap_qn, recording);
    let candidates: Vec<&HuyaQualityOption> = if is_special_target_qn(qn) {
        // 明确选 HDR/杜比：观看与录制统一先找同清晰度普通版，再做低档/高档回退；
        // 不换另一种特殊版本。原 high_hevc.first() 可能越过同清晰度普通版。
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
        allowed
            .iter()
            .copied()
            .filter(|option| crate::platform::allowed_quality("huya", &catalog, qn, option.qn))
            .collect()
    } else {
        // D2：明确普通档不回退到 HDR/杜比（观看与录制一致）；特殊档的过滤只做一次，
        // 后续按等价档、最近低档、最近高档回退，不能再次筛成空集。
        allowed
            .iter()
            .copied()
            .filter(|option| {
                !option.special && crate::platform::allowed_quality("huya", &catalog, qn, option.qn)
            })
            .collect()
    };
    if candidates.is_empty() {
        return None;
    }

    let equal: Vec<&HuyaQualityOption> = candidates
        .iter()
        .copied()
        .filter(|option| {
            crate::platform::compare_quality("huya", &catalog, qn, option.qn)
                == Some(std::cmp::Ordering::Equal)
        })
        .collect();
    if let Some(option) = equal
        .into_iter()
        .min_by_key(|option| (option.codec != Codec::H264, option.qn))
    {
        return Some(option_to_quality(option));
    }
    let lower: Vec<&HuyaQualityOption> = candidates
        .iter()
        .copied()
        .filter(|option| {
            crate::platform::compare_quality("huya", &catalog, qn, option.qn)
                == Some(std::cmp::Ordering::Greater)
        })
        .collect();
    if let Some(option) = lower.first().copied() {
        return Some(option_to_quality(option));
    }
    let higher: Vec<&HuyaQualityOption> = candidates
        .iter()
        .copied()
        .filter(|option| {
            crate::platform::compare_quality("huya", &catalog, qn, option.qn)
                == Some(std::cmp::Ordering::Less)
        })
        .collect();
    if let Some(option) = higher.into_iter().min_by(|left, right| {
        crate::platform::compare_quality("huya", &catalog, left.qn, right.qn)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (left.codec != Codec::H264).cmp(&(right.codec != Codec::H264)))
            .then_with(|| left.platform_index.cmp(&right.platform_index))
    }) {
        return Some(option_to_quality(option));
    }
    candidates.first().copied().map(option_to_quality)
}

/// 已选档位为空时：无平台清单的旧房间保留原画兜底；已有清单却无合规普通档时
/// 不得凭空生成不存在的普通档。
fn resolve_plan_quality(
    selected: Option<Quality>,
    has_stream_options: bool,
) -> Result<Quality, PlatformError> {
    match selected {
        Some(quality) => Ok(quality),
        None if !has_stream_options => Ok(default_quality()),
        None => Err(PlatformError::Parse(
            "当前直播没有符合画质设置的普通画质".into(),
        )),
    }
}

/// 观看选中 HEVC 时，从同一份平台清单挑一条可合法回选的 H.264 备用档。
///
/// 「最高可用」沿用原有最高 H.264 备用；显式 HEVC 目标按 §4.1 手选顺序先等价、
/// 最近低档、最近高档只取一条普通 H.264；自动模式与录制路径不附带备用候选。
fn watch_h264_backup_quality(
    stream: &Value,
    qn: u32,
    cap_qn: u32,
    selected: &Quality,
    recording: bool,
) -> Option<Quality> {
    if recording || selected.codec != Codec::H265 || qn == 0 {
        return None;
    }
    let options = parse_quality_options(stream, false);
    if qn == 40_000 {
        let ordinary = options.iter().find(|option| {
            option.codec == Codec::H264 && !option.special && allowed_by_cap(option, cap_qn)
        });
        let any_h264 = options
            .iter()
            .find(|option| option.codec == Codec::H264 && allowed_by_cap(option, cap_qn));
        return ordinary.or(any_h264).map(option_to_quality);
    }
    let catalog = quality_options(stream, cap_qn, false);
    let target_is_hevc = catalog
        .iter()
        .find(|quality| quality.qn == qn)
        .and_then(|quality| quality.codec.as_deref())
        .is_some_and(|codec| codec.eq_ignore_ascii_case("h265"))
        || hevc_bitrate_for_qn(qn).is_some();
    if !target_is_hevc {
        return None;
    }
    let candidates: Vec<&HuyaQualityOption> = options
        .iter()
        .filter(|option| {
            option.codec == Codec::H264
                && !option.special
                && allowed_by_cap(option, cap_qn)
                && crate::platform::allowed_quality("huya", &catalog, qn, option.qn)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let equal = candidates.iter().copied().find(|option| {
        crate::platform::compare_quality("huya", &catalog, qn, option.qn)
            == Some(std::cmp::Ordering::Equal)
    });
    if let Some(option) = equal {
        return Some(option_to_quality(option));
    }
    let lower = candidates.iter().copied().find(|option| {
        crate::platform::compare_quality("huya", &catalog, qn, option.qn)
            == Some(std::cmp::Ordering::Greater)
    });
    if let Some(option) = lower {
        return Some(option_to_quality(option));
    }
    candidates
        .iter()
        .copied()
        .filter(|option| {
            crate::platform::compare_quality("huya", &catalog, qn, option.qn)
                == Some(std::cmp::Ordering::Less)
        })
        .min_by(|left, right| {
            crate::platform::compare_quality("huya", &catalog, left.qn, right.qn)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.platform_index.cmp(&right.platform_index))
        })
        .map(option_to_quality)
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
#[cfg(test)]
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
        name: format!(
            "{} · FLV · {}",
            quality.name,
            if quality.codec == Codec::H265 {
                "HEVC"
            } else {
                "H.264"
            }
        ),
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

fn parse_is_on(body: &str) -> Option<bool> {
    let (_, rest) = body.split_once(r#""isOn""#)?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let end = rest.find([',', '}'])?;
    match rest[..end].trim() {
        "true" | r#""true""# => Some(true),
        "false" | r#""false""# => Some(false),
        _ => None,
    }
}

/// HTTP 200 也可能是验证页或残缺 HTML。房态和取流都只接受明确证据。
fn checked_live_state(body: &str) -> Result<bool, PlatformError> {
    if body.contains("该主播涉嫌违规") || parse_is_replay(body) {
        return Ok(false);
    }
    parse_is_on(body).ok_or_else(|| PlatformError::Parse("虎牙页面缺少有效的开播状态".into()))
}

/// 虎牙回放房间仍然返回 isOn=true，但会同时给 is_replay=1（页面文案「重播中」）。
/// 只看 isOn 会把回放当直播，录制到一段 VOD；回放源也不提供 4K。
fn parse_is_replay(body: &str) -> bool {
    let needle = r#""is_replay""#;
    // 页面可能有多个标志，只接受完整的 1，避免截断或 10 等非法值触发下播。
    body.split(needle).skip(1).any(|tail| {
        let Some(tail) = tail.trim_start().strip_prefix(':') else {
            return false;
        };
        tail.find([',', '}'])
            .is_some_and(|end| matches!(tail[..end].trim(), "1" | r#""1""#))
    }) || body.contains("\"live_status_text\":\"重播中\"")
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
        let unavailable =
            quality_options_with_probe_state(&stream, availability_cap, true, Some(false))
                .into_iter()
                .find(|quality| quality.qn == 30_000)
                .unwrap();
        assert_eq!(unavailable.hint.as_deref(), Some("HEVC · 20100 kbps"));
        assert_eq!(
            unavailable.unavailable_reason.as_deref(),
            Some("unavailable")
        );
        assert_eq!(unavailable.codecs, vec!["h265".to_string()]);
        let available = quality_options(&stream, availability_cap, true)
            .into_iter()
            .find(|quality| quality.qn == 15_100)
            .unwrap();
        assert_eq!(available.unavailable_reason, None);

        let uncertain =
            quality_options_with_probe_state(&stream, availability_cap, true, Some(true))
                .into_iter()
                .find(|quality| quality.qn == 30_000)
                .unwrap();
        assert!(!uncertain.available);
        assert_eq!(uncertain.unavailable_reason, None);
        let conservative = quality_options(&stream, availability_cap, true)
            .into_iter()
            .find(|quality| quality.qn == 30_000)
            .unwrap();
        assert_eq!(conservative.unavailable_reason, None);

        let confirmed_both = quality_options(&stream, 15_100, true);
        for qn in [20_000, 30_000] {
            let tier = confirmed_both
                .iter()
                .find(|quality| quality.qn == qn)
                .unwrap();
            assert!(!tier.available);
            assert_eq!(tier.unavailable_reason.as_deref(), Some("unavailable"));
        }
    }

    #[test]
    fn unavailable_4k_falls_back_to_ordinary_h264_without_hdr() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "蓝光10M", "iBitRate": 0, "iCodecType": 0 }
            ]
        });
        // 两种 4K 都探测到 403：普通 4K 偏好不能落入 2K HDR，回落到同场普通 H.264。
        let cap = quality_cap(Some(false), Some(false));
        assert_eq!(cap, 15_100);
        let chosen = pick_quality(&stream, 20_000, cap);
        assert_eq!(
            (chosen.bitrate, chosen.qn, chosen.codec),
            (0, 100_000, Codec::H264)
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

    fn huya_mixed_30m_and_hevc_stream() -> Value {
        serde_json::json!({
            "data": [{
                "gameLiveInfo": { "bitRate": 30000 },
                "gameStreamInfoList": [{
                    "sStreamName": "919191-1024",
                    "sFlvUrl": "https://tx.flv.huya.com/src",
                    "sFlvUrlSuffix": "flv",
                    "sFlvAntiCode": ANTI,
                    "sCdnType": "TX",
                    "iWebPriorityRate": 5
                }]
            }],
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        })
    }

    #[test]
    fn huya_cross_codec_special_and_source_follow_trusted_platform_order() {
        let stream = huya_mixed_30m_and_hevc_stream();
        let qualities = quality_options(&stream, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(
            qns,
            vec![
                30_000,  // 4K HDR special
                15_100,  // 2K HDR special
                100_000, // 蓝光30M source
                120_000, // 蓝光20M
                20_000,  // 4K ordinary HEVC
                15_000,  // 2K ordinary HEVC
                104_000, // 蓝光4M
            ]
        );
        let source = qualities
            .iter()
            .find(|quality| quality.qn == 100_000)
            .unwrap();
        assert_eq!(source.rank_kbps, Some(30_000));
        let labels: Vec<&str> = qualities
            .iter()
            .map(|quality| quality.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                "4K HDR",
                "2K HDR",
                "蓝光30M",
                "蓝光20M",
                "4K",
                "2K",
                "蓝光4M"
            ]
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 30_000, 100_000),
            Some(std::cmp::Ordering::Greater),
            "special 4K HDR follows trusted platform order above source 30M"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 15_100, 100_000),
            Some(std::cmp::Ordering::Greater),
            "special 2K HDR follows trusted platform order above source 30M"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 100_000, 120_000),
            Some(std::cmp::Ordering::Greater),
            "919191 source 30M remains above 20M"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 100_000, 20_000),
            Some(std::cmp::Ordering::Greater),
            "ordinary low-bitrate HEVC 4K is not promoted above source 30M"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 120_000, 20_000),
            Some(std::cmp::Ordering::Equal),
            "同码率 H.264 20M 与普通 HEVC 4K 等价，不把普通 HEVC 提升为高档"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 20_000, 15_000),
            Some(std::cmp::Ordering::Greater)
        );
        let highest_watch = select_quality_with_policy(&stream, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest_watch.bitrate, highest_watch.qn, highest_watch.codec),
            (20_100, 30_000, Codec::H265)
        );
        let highest_record = select_quality_with_policy(&stream, 40_000, 30_000, true).unwrap();
        assert_eq!(
            (
                highest_record.bitrate,
                highest_record.qn,
                highest_record.codec
            ),
            (20_100, 30_000, Codec::H265)
        );
        let manual_20m = select_quality_with_policy(&stream, 120_000, 30_000, true).unwrap();
        assert_eq!((manual_20m.bitrate, manual_20m.qn), (20_000, 120_000));
        let manual_4k_ordinary = select_quality_with_policy(&stream, 20_000, 30_000, true).unwrap();
        assert_eq!(
            (
                manual_4k_ordinary.bitrate,
                manual_4k_ordinary.qn,
                manual_4k_ordinary.codec
            ),
            (20_000, 20_000, Codec::H265)
        );
        let manual_source = select_quality_with_policy(&stream, 100_000, 30_000, false).unwrap();
        assert_eq!((manual_source.bitrate, manual_source.qn), (0, 100_000));
    }

    #[test]
    fn huya_low_bitrate_ordinary_hevc_is_not_promoted_by_platform_order() {
        let stream = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 30000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&stream, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![100_000, 120_000, 20_000, 104_000]);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 100_000, 20_000),
            Some(std::cmp::Ordering::Greater),
            "ordinary HEVC 4K cannot be promoted above higher source 30M"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 120_000, 20_000),
            Some(std::cmp::Ordering::Equal),
            "同码率 20M 与普通 HEVC 4K 等价而非提升后者"
        );
        let highest = select_quality_with_policy(&stream, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest.bitrate, highest.qn, highest.name.as_str()),
            (0, 100_000, "蓝光30M")
        );
        let manual_4k = select_quality_with_policy(&stream, 20_000, 30_000, true).unwrap();
        assert_eq!((manual_4k.bitrate, manual_4k.qn), (20_000, 20_000));

        let ordinary_higher = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&ordinary_higher, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![120_000, 15_000, 104_000]);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 120_000, 15_000),
            Some(std::cmp::Ordering::Greater),
            "low-bitrate ordinary HEVC 2K cannot outrank higher-bitrate H.264 20M"
        );
        let highest = select_quality_with_policy(&ordinary_higher, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest.bitrate, highest.qn, highest.codec),
            (20_000, 120_000, Codec::H264)
        );
    }

    #[test]
    fn huya_ordinary_cross_codec_bitrate_order_is_symmetric_and_equivalent() {
        // 反向乱序：较低 H.264 10M 列在前，较高普通 HEVC 20M 列在后，仍按可靠码率选 20M。
        let reverse = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光10M", "iBitRate": 10000, "iCodecType": 0 },
                { "sDisplayName": "原画20M-265", "iBitRate": 20000, "iCodecType": 2 }
            ]
        });
        for recording in [false, true] {
            let qualities = quality_options(&reverse, 30_000, recording);
            let labels: Vec<&str> = qualities
                .iter()
                .map(|quality| quality.label.as_str())
                .collect();
            assert_eq!(labels, vec!["原画20M-265", "蓝光10M"]);
            let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
            assert_eq!(qns, vec![20_000, 110_000]);
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 20_000, 110_000),
                Some(std::cmp::Ordering::Greater)
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 110_000, 20_000),
                Some(std::cmp::Ordering::Less)
            );
        }
        let highest_watch = select_quality_with_policy(&reverse, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest_watch.bitrate, highest_watch.qn, highest_watch.codec),
            (20_000, 20_000, Codec::H265)
        );
        for qn in [0, 40_000] {
            let highest_record = select_quality_with_policy(&reverse, qn, 30_000, true).unwrap();
            assert_eq!(
                (
                    highest_record.bitrate,
                    highest_record.qn,
                    highest_record.codec
                ),
                (20_000, 20_000, Codec::H265),
                "qn={qn}"
            );
        }
        let auto = select_quality_with_policy(&reverse, 0, 30_000, false).unwrap();
        assert_eq!(
            (auto.bitrate, auto.qn, auto.codec),
            (10_000, 110_000, Codec::H264),
            "自动观看仍沿用原有 H.264 优先策略"
        );
        for recording in [false, true] {
            let manual_h264 =
                select_quality_with_policy(&reverse, 110_000, 30_000, recording).unwrap();
            assert_eq!(
                (manual_h264.bitrate, manual_h264.qn, manual_h264.codec),
                (10_000, 110_000, Codec::H264)
            );
            let manual_hevc =
                select_quality_with_policy(&reverse, 20_000, 30_000, recording).unwrap();
            assert_eq!(
                (manual_hevc.bitrate, manual_hevc.qn, manual_hevc.codec),
                (20_000, 20_000, Codec::H265)
            );
        }

        // 正向乱序：普通 HEVC 2K 列在更高码率 H.264 20M 之前，仍排在 20M 与 4M 之间。
        let forward = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&forward, 30_000, true);
        let labels: Vec<&str> = qualities
            .iter()
            .map(|quality| quality.label.as_str())
            .collect();
        assert_eq!(labels, vec!["蓝光20M", "2K", "蓝光4M"]);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![120_000, 15_000, 104_000]);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 120_000, 15_000),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 15_000, 104_000),
            Some(std::cmp::Ordering::Greater)
        );
        let highest_watch = select_quality_with_policy(&forward, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest_watch.bitrate, highest_watch.qn, highest_watch.codec),
            (20_000, 120_000, Codec::H264)
        );
        let highest_record = select_quality_with_policy(&forward, 40_000, 30_000, true).unwrap();
        assert_eq!(
            (
                highest_record.bitrate,
                highest_record.qn,
                highest_record.codec
            ),
            (20_000, 120_000, Codec::H264)
        );

        // 等价：同码率 HEVC 列在 H.264 前，菜单仍 H.264 优先且比较器返回同档。
        let equal = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 }
            ]
        });
        for recording in [false, true] {
            let qualities = quality_options(&equal, 30_000, recording);
            let labels: Vec<&str> = qualities
                .iter()
                .map(|quality| quality.label.as_str())
                .collect();
            assert_eq!(labels, vec!["蓝光20M", "4K"]);
            let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
            assert_eq!(qns, vec![120_000, 20_000]);
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 120_000, 20_000),
                Some(std::cmp::Ordering::Equal)
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 20_000, 120_000),
                Some(std::cmp::Ordering::Equal)
            );
        }
        let highest_watch = select_quality_with_policy(&equal, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest_watch.bitrate, highest_watch.qn, highest_watch.codec),
            (20_000, 120_000, Codec::H264)
        );
        let highest_record = select_quality_with_policy(&equal, 40_000, 30_000, true).unwrap();
        assert_eq!(
            (
                highest_record.bitrate,
                highest_record.qn,
                highest_record.codec
            ),
            (20_000, 120_000, Codec::H264)
        );
        let manual_4k = select_quality_with_policy(&equal, 20_000, 30_000, false).unwrap();
        assert_eq!(
            (manual_4k.bitrate, manual_4k.qn, manual_4k.codec),
            (20_000, 20_000, Codec::H265)
        );
    }

    #[test]
    fn huya_conflicting_platform_order_falls_back_to_bitrate_order() {
        let stream = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 30000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        assert!(!platform_order_reliable(&parse_quality_options(
            &stream, true
        )));
        let qualities = quality_options(&stream, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(
            qns,
            vec![100_000, 120_000, 20_000, 15_000, 104_000],
            "conflicting HEVC order falls back to explicit bitrate order"
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 100_000, 15_000),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 20_000, 15_000),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 120_000, 15_000),
            Some(std::cmp::Ordering::Greater)
        );
    }

    #[test]
    fn watching_ordinary_2k_missing_blocks_hdr_and_prefers_lower_then_higher() {
        let hdr_and_lower = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 }
            ]
        });
        let chosen = select_quality_with_policy(&hdr_and_lower, 15_000, 30_000, false).unwrap();
        assert_eq!(
            (chosen.bitrate, chosen.qn, chosen.codec),
            (4_000, 400, Codec::H264),
            "普通 2K 缺失先取最近低档普通 H.264，不进入 HDR"
        );

        let hdr_only = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 }
            ]
        });
        assert!(
            select_quality_with_policy(&hdr_only, 15_000, 30_000, false).is_none(),
            "只剩 HDR 时普通 2K 不回退到 HDR"
        );

        let no_lower = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 }
            ]
        });
        let higher = select_quality_with_policy(&no_lower, 15_000, 30_000, false).unwrap();
        assert_eq!(
            (higher.bitrate, higher.qn, higher.codec),
            (20_000, 20_000, Codec::H265),
            "没有等价或低档普通档时取最近的普通高档，不取 HDR"
        );
    }

    #[test]
    fn watching_equivalent_tier_precedes_lower_fallback() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&stream, 30_000, false);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 104_000, 400),
            Some(std::cmp::Ordering::Equal)
        );
        let chosen = select_quality_with_policy(&stream, 104_000, 30_000, false).unwrap();
        assert_eq!(
            (
                chosen.bitrate,
                chosen.qn,
                chosen.name.as_str(),
                chosen.codec
            ),
            (4_000, 400, "蓝光4M", Codec::H264),
            "等价档必须先于更低档回退"
        );
    }

    #[test]
    fn watching_highest_hevc_exposes_same_session_h264_backup() {
        let stream = huya_mixed_30m_and_hevc_stream();
        let selected = select_quality_with_policy(&stream, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (selected.bitrate, selected.qn, selected.codec),
            (20_100, 30_000, Codec::H265)
        );
        let backup = watch_h264_backup_quality(&stream, 40_000, 30_000, &selected, false)
            .expect("最高可用选中 HEVC 时必须有同场 H.264 备用");
        assert_eq!(
            (
                backup.bitrate,
                backup.qn,
                backup.name.as_str(),
                backup.codec
            ),
            (0, 100_000, "蓝光30M", Codec::H264)
        );
        let qualities = quality_options(&stream, 30_000, false);
        let backup_quality = qualities
            .iter()
            .find(|quality| quality.qn == backup.qn)
            .expect("备用档必须与能力清单同一档位标识");
        assert!(backup_quality.available);
        assert_eq!(backup_quality.codec.as_deref(), Some("h264"));
        assert_eq!(backup_quality.codecs, vec!["h264".to_string()]);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 30_000, 100_000),
            Some(std::cmp::Ordering::Greater),
            "主选 HEVC 高于同场备用 H.264，供选择器在不可解码时回退"
        );
        let backup_candidate = candidate(
            "https://tx.flv.huya.com/src/stream.flv".into(),
            StreamFormat::Flv,
            1004.75,
            "TX",
            "919191-1024",
            "https://www.huya.com/919191",
            &backup,
        );
        assert_eq!(backup_candidate.name, "蓝光30M · FLV · H.264");
        assert_eq!(
            backup_candidate.attrs.get("label").map(String::as_str),
            Some("蓝光30M")
        );
        assert_eq!(
            backup_candidate.attrs.get("qn").map(String::as_str),
            Some("100000")
        );
        assert_eq!(
            backup_candidate.attrs.get("codec").map(String::as_str),
            Some("h264")
        );
        assert_eq!(backup_candidate.bitrate_kbps, None);
        let backup_url = build_stream_url(
            "https://tx.flv.huya.com/src",
            "919191-1024",
            "flv",
            ANTI,
            backup.bitrate,
            backup.codec,
        )
        .unwrap();
        assert!(backup_url.contains("ratio=0"));
        assert!(backup_url.contains("codec=264"));

        assert!(
            watch_h264_backup_quality(&stream, 40_000, 30_000, &selected, true).is_none(),
            "录制路径不附带观看备用候选"
        );
        let auto = select_quality_with_policy(&stream, 0, 30_000, false).unwrap();
        assert_eq!(
            (auto.bitrate, auto.qn, auto.codec),
            (0, 100_000, Codec::H264),
            "自动策略原本就优先 H.264"
        );
        assert!(watch_h264_backup_quality(&stream, 0, 30_000, &auto, false).is_none());
    }

    #[test]
    fn watching_explicit_hevc_uses_manual_order_for_single_h264_backup() {
        let stream = huya_mixed_30m_and_hevc_stream();
        // 手选 2K 普通 HEVC：同场最高 H.264 是 30M/20M（更高档），必须按最近低档取 4M，
        // 不能一律拿最高 H.264，也不能丢掉当前可解码的 2K 主选。
        let target_2k = select_quality_with_policy(&stream, 15_000, 30_000, false).unwrap();
        assert_eq!(
            (target_2k.bitrate, target_2k.qn, target_2k.codec),
            (14_000, 15_000, Codec::H265)
        );
        let backup_2k = watch_h264_backup_quality(&stream, 15_000, 30_000, &target_2k, false)
            .expect("显式 HEVC 目标应有普通 H.264 备用");
        assert_eq!(
            (
                backup_2k.bitrate,
                backup_2k.qn,
                backup_2k.name.as_str(),
                backup_2k.codec
            ),
            (4_000, 400, "蓝光4M", Codec::H264)
        );
        let qualities = quality_options(&stream, 30_000, false);
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 15_000, backup_2k.qn),
            Some(std::cmp::Ordering::Greater),
            "主选 2K 高于普通 H.264 最近低档"
        );
        let backup_quality = qualities
            .iter()
            .find(|quality| quality.qn == backup_2k.qn)
            .expect("备用档必须在能力清单中");
        assert_eq!(backup_quality.codec.as_deref(), Some("h264"));
        assert_eq!(backup_quality.codecs, vec!["h264".to_string()]);

        // 手选 4K 普通 HEVC：与 H.264 20M 同档等价，优先等价档而非更高的 30M。
        let target_4k = select_quality_with_policy(&stream, 20_000, 30_000, false).unwrap();
        assert_eq!(
            (target_4k.bitrate, target_4k.qn, target_4k.codec),
            (20_000, 20_000, Codec::H265)
        );
        let backup_4k = watch_h264_backup_quality(&stream, 20_000, 30_000, &target_4k, false)
            .expect("显式 4K 普通档应有等价普通 H.264 备用");
        assert_eq!(
            (
                backup_4k.bitrate,
                backup_4k.qn,
                backup_4k.name.as_str(),
                backup_4k.codec
            ),
            (20_000, 120_000, "蓝光20M", Codec::H264)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 20_000, backup_4k.qn),
            Some(std::cmp::Ordering::Equal)
        );

        // 手选特殊 4K HDR 且主选可解码：保留精确主选；备用按手选顺序取最近低档 H.264。
        let target_hdr = select_quality_with_policy(&stream, 30_000, 30_000, false).unwrap();
        assert_eq!(
            (target_hdr.bitrate, target_hdr.qn, target_hdr.codec),
            (20_100, 30_000, Codec::H265)
        );
        let backup_hdr = watch_h264_backup_quality(&stream, 30_000, 30_000, &target_hdr, false)
            .expect("显式 4K HDR 应有普通 H.264 备用");
        assert_eq!(backup_hdr.codec, Codec::H264);
        assert!(backup_hdr.name != "原画");
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 30_000, backup_hdr.qn),
            Some(std::cmp::Ordering::Greater),
            "主选 4K HDR 仍高于备用 H.264"
        );
        assert_eq!(
            watch_h264_backup_quality(&stream, 30_000, 30_000, &target_hdr, true),
            None,
            "录制路径不附带观看备用候选"
        );

        // 手选 2K 普通 HEVC 但同场只有更高 H.264 时，才按最近高档取该备选。
        let higher_only = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 30000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 }
            ]
        });
        let target = select_quality_with_policy(&higher_only, 15_000, 30_000, false).unwrap();
        let backup = watch_h264_backup_quality(&higher_only, 15_000, 30_000, &target, false)
            .expect("无等价或低档时取最近高档普通 H.264");
        assert_eq!(
            (
                backup.bitrate,
                backup.qn,
                backup.name.as_str(),
                backup.codec
            ),
            (0, 100_000, "蓝光30M", Codec::H264)
        );
    }

    #[test]
    fn watching_special_target_missing_prefers_same_resolution_ordinary() {
        let stream = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        // 手选 2K HDR 缺失：先取同清晰度的 2K 普通版，不能被 high_hevc.first() 带到 4K。
        let chosen = select_quality_with_policy(&stream, 15_100, 30_000, false).unwrap();
        assert_eq!(
            (chosen.bitrate, chosen.qn, chosen.codec),
            (14_000, 15_000, Codec::H265),
            "特殊 2K 缺失先回退同清晰度普通 2K"
        );
        let chosen_4k = select_quality_with_policy(&stream, 30_000, 30_000, false).unwrap();
        assert_eq!(
            (chosen_4k.bitrate, chosen_4k.qn, chosen_4k.codec),
            (20_000, 20_000, Codec::H265),
            "特殊 4K 缺失先回退同清晰度普通 4K"
        );

        // 同清晰度普通版也缺失时，按录制规则做动态范围受控的低档/高档回退，不吃 HDR。
        let no_counterpart = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let fallback = select_quality_with_policy(&no_counterpart, 15_100, 30_000, false).unwrap();
        assert_eq!(
            (fallback.bitrate, fallback.qn, fallback.codec),
            (4_000, 400, Codec::H264),
            "特殊 2K 缺档且无普通 2K 时只做合规普通低档回退"
        );
        let hdr_only = serde_json::json!({
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 }
            ]
        });
        assert!(
            select_quality_with_policy(&hdr_only, 15_100, 30_000, false).is_none(),
            "特殊目标缺档时也不自动换入更高特殊版本"
        );
    }

    #[test]
    fn plan_quality_never_fabricates_missing_ordinary_tier_with_catalog() {
        let default = resolve_plan_quality(None, false).expect("无清单旧路径保留原画兜底");
        assert_eq!(
            (
                default.bitrate,
                default.qn,
                default.name.as_str(),
                default.codec
            ),
            (0, 10_000, "原画", Codec::H264)
        );
        let err = resolve_plan_quality(None, true).expect_err("有清单但无合规普通档不能造默认档");
        assert!(matches!(err, PlatformError::Parse(_)));
        let selected = Quality {
            bitrate: 4_000,
            name: "蓝光4M".to_string(),
            qn: 400,
            codec: Codec::H264,
        };
        let kept = resolve_plan_quality(Some(selected.clone()), true).unwrap();
        assert_eq!(
            (kept.bitrate, kept.qn, kept.name.as_str(), kept.codec),
            (4_000, 400, "蓝光4M", Codec::H264)
        );
    }

    fn huya_919191_stream() -> Value {
        serde_json::json!({
            "data": [{
                "gameLiveInfo": { "bitRate": 30000 },
                "gameStreamInfoList": [{
                    "sStreamName": "919191-1024",
                    "sFlvUrl": "https://tx.flv.huya.com/src",
                    "sFlvUrlSuffix": "flv",
                    "sFlvAntiCode": ANTI,
                    "sCdnType": "TX",
                    "iWebPriorityRate": 5
                }]
            }],
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 },
                { "sDisplayName": "超清", "iBitRate": 2000, "iCodecType": 0 },
                { "sDisplayName": "流畅", "iBitRate": 500, "iCodecType": 0 }
            ]
        })
    }

    #[test]
    fn huya_919191_source_rank_drives_menu_watch_recording_and_candidates() {
        let stream = huya_919191_stream();
        let recording = quality_options(&stream, 30_000, true);
        let recording_qns: Vec<u32> = recording.iter().map(|quality| quality.qn).collect();
        assert_eq!(recording_qns, vec![100_000, 120_000, 104_000, 250, 80]);
        let labels: Vec<&str> = recording
            .iter()
            .map(|quality| quality.label.as_str())
            .collect();
        assert_eq!(labels, vec!["蓝光30M", "蓝光20M", "蓝光4M", "超清", "流畅"]);
        let source = &recording[0];
        assert_eq!(source.hint.as_deref(), Some("源码率"));
        assert_eq!(source.rank_kbps, Some(30_000));
        assert_eq!(source.codec.as_deref(), Some("h264"));
        assert_eq!(source.codecs, vec!["h264".to_string()]);
        assert_eq!(source.short_label.as_deref(), Some("蓝光30M"));
        assert_eq!(source.unavailable_reason, None);
        assert!(source.available);
        assert_eq!(recording[1].rank_kbps, Some(20_000));
        let candidate_20m = candidate(
            "https://tx.flv.huya.com/src/stream.flv".into(),
            StreamFormat::Flv,
            1005.0,
            "TX",
            "919191-1024",
            "https://www.huya.com/919191",
            &Quality {
                bitrate: 20_000,
                name: "蓝光20M".to_string(),
                qn: 120_000,
                codec: Codec::H264,
            },
        );
        assert_eq!(candidate_20m.name, "蓝光20M · FLV · H.264");
        assert_eq!(
            candidate_20m.attrs.get("label").map(String::as_str),
            Some("蓝光20M")
        );
        assert_eq!(candidate_20m.bitrate_kbps, Some(20_000));
        assert!(recording[1].hint.as_deref().unwrap_or("").contains("20000"));
        assert_eq!(recording[2].label, "蓝光4M");
        assert_eq!(recording[2].rank_kbps, Some(4_000));

        let watching = quality_options(&stream, 30_000, false);
        let watching_qns: Vec<u32> = watching.iter().map(|quality| quality.qn).collect();
        assert_eq!(watching_qns, vec![100_000, 120_000, 400, 250, 80]);
        assert_eq!(watching[0].rank_kbps, Some(30_000));

        for (qn, recording) in [(0, false), (40_000, false), (0, true), (40_000, true)] {
            let chosen = select_quality_with_policy(&stream, qn, 30_000, recording).unwrap();
            assert_eq!(
                (chosen.bitrate, chosen.qn, chosen.name.as_str()),
                (0, 100_000, "蓝光30M"),
                "qn={qn} recording={recording}"
            );
        }
        let chosen_20m = select_quality_with_policy(&stream, 120_000, 30_000, true).unwrap();
        assert_eq!(
            (chosen_20m.bitrate, chosen_20m.qn, chosen_20m.name.as_str()),
            (20_000, 120_000, "蓝光20M")
        );
        let chosen_20m_watch = select_quality_with_policy(&stream, 120_000, 30_000, false).unwrap();
        assert_eq!(
            (
                chosen_20m_watch.bitrate,
                chosen_20m_watch.qn,
                chosen_20m_watch.name.as_str()
            ),
            (20_000, 120_000, "蓝光20M")
        );
        let chosen_4m_watch = select_quality_with_policy(&stream, 400, 30_000, false).unwrap();
        assert_eq!(
            (
                chosen_4m_watch.bitrate,
                chosen_4m_watch.qn,
                chosen_4m_watch.name.as_str()
            ),
            (4_000, 400, "蓝光4M")
        );
        let chosen_4m_record = select_quality_with_policy(&stream, 104_000, 30_000, true).unwrap();
        assert_eq!(
            (
                chosen_4m_record.bitrate,
                chosen_4m_record.qn,
                chosen_4m_record.name.as_str()
            ),
            (4_000, 104_000, "蓝光4M")
        );
        let legacy_source = select_quality_with_policy(&stream, 10_000, 30_000, false).unwrap();
        assert_eq!((legacy_source.bitrate, legacy_source.qn), (0, 100_000));
        let source = select_quality_with_policy(&stream, 100_000, 30_000, true).unwrap();
        assert_eq!((source.bitrate, source.qn), (0, 100_000));
        let candidate = candidate(
            "https://tx.flv.huya.com/src/stream.flv".into(),
            StreamFormat::Flv,
            1005.0,
            "TX",
            "919191-1024",
            "https://www.huya.com/919191",
            &source,
        );
        assert_eq!(candidate.name, "蓝光30M · FLV · H.264");
        assert_eq!(
            candidate.attrs.get("label").map(String::as_str),
            Some("蓝光30M")
        );
        assert_eq!(
            candidate.attrs.get("qn").map(String::as_str),
            Some("100000")
        );
        assert_eq!(candidate.bitrate_kbps, None);
        let url = build_stream_url(
            "https://tx.flv.huya.com/src",
            "919191-1024",
            "flv",
            ANTI,
            source.bitrate,
            source.codec,
        )
        .unwrap();
        assert!(url.contains("ratio=0"));
        assert!(url.contains("codec=264"));

        let ordered_qns = [100_000, 120_000, 104_000, 250, 80];
        for pair in ordered_qns.windows(2) {
            assert_eq!(
                crate::platform::compare_quality("huya", &recording, pair[0], pair[1]),
                Some(std::cmp::Ordering::Greater)
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &recording, pair[1], pair[0]),
                Some(std::cmp::Ordering::Less)
            );
        }
        let watch_ordered = [100_000, 120_000, 400, 250, 80];
        for pair in watch_ordered.windows(2) {
            assert_eq!(
                crate::platform::compare_quality("huya", &watching, pair[0], pair[1]),
                Some(std::cmp::Ordering::Greater)
            );
        }
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            crate::platform::compare_quality("huya", &empty, 100_000, 120_000),
            None
        );
    }

    #[test]
    fn huya_unknown_source_uses_platform_order_and_does_not_invent_10m() {
        for room in [
            serde_json::json!({
                "data": [{ "gameLiveInfo": { "bitRate": 0 } }],
                "vMultiStreamInfo": [
                    { "sDisplayName": "原画", "iBitRate": 0, "iCodecType": 0 },
                    { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                    { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
                ]
            }),
            serde_json::json!({
                "data": [{}],
                "vMultiStreamInfo": [
                    { "sDisplayName": "原画", "iBitRate": 0, "iCodecType": 0 },
                    { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                    { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
                ]
            }),
        ] {
            let qualities = quality_options(&room, 30_000, true);
            let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
            assert_eq!(qns, vec![100_000, 120_000, 104_000]);
            assert_eq!(qualities[0].label, "原画");
            assert_eq!(qualities[0].hint.as_deref(), Some("源码率"));
            assert_eq!(qualities[0].rank_kbps, None);
            assert!(!qualities[0].hint.as_deref().unwrap_or("").contains("10000"));
            let highest = select_quality_with_policy(&room, 40_000, 30_000, true).unwrap();
            assert_eq!(
                (highest.bitrate, highest.qn, highest.name.as_str()),
                (0, 100_000, "原画")
            );
            let auto = select_quality_with_policy(&room, 0, 30_000, false).unwrap();
            assert_eq!((auto.bitrate, auto.qn), (0, 100_000));
            let manual = select_quality_with_policy(&room, 120_000, 30_000, true).unwrap();
            assert_eq!(
                (manual.bitrate, manual.qn, manual.name.as_str()),
                (20_000, 120_000, "蓝光20M")
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 100_000, 120_000),
                Some(std::cmp::Ordering::Greater)
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 120_000, 100_000),
                Some(std::cmp::Ordering::Less)
            );
            assert_eq!(
                crate::platform::compare_quality("huya", &qualities, 120_000, 104_000),
                Some(std::cmp::Ordering::Greater)
            );
        }
    }

    #[test]
    fn huya_conflicting_source_evidence_keeps_exact_selection() {
        let conflict = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 10000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&conflict, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![100_000, 120_000, 104_000]);
        let source = qualities
            .iter()
            .find(|quality| quality.qn == 100_000)
            .unwrap();
        assert_eq!(source.label, "蓝光30M");
        assert_eq!(source.rank_kbps, None, "nominal 10M conflicts with 蓝光30M");
        let selected_source = select_quality_with_policy(&conflict, 100_000, 30_000, true).unwrap();
        assert_eq!(
            (
                selected_source.bitrate,
                selected_source.qn,
                selected_source.name.as_str()
            ),
            (0, 100_000, "蓝光30M")
        );
        let selected_20m = select_quality_with_policy(&conflict, 120_000, 30_000, true).unwrap();
        assert_eq!(
            (
                selected_20m.bitrate,
                selected_20m.qn,
                selected_20m.name.as_str()
            ),
            (20_000, 120_000, "蓝光20M")
        );
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            crate::platform::compare_quality("huya", &empty, 100_000, 120_000),
            None
        );

        let order_conflict = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 30000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 },
                { "sDisplayName": "蓝光30M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let ordered = quality_options(&order_conflict, 30_000, true);
        let labels: Vec<&str> = ordered
            .iter()
            .map(|quality| quality.label.as_str())
            .collect();
        assert_eq!(labels, vec!["蓝光20M", "蓝光30M", "蓝光4M"]);
        let source = ordered
            .iter()
            .find(|quality| quality.qn == 100_000)
            .unwrap();
        assert_eq!(source.rank_kbps, None, "platform order conflicts with 30M");
        assert_eq!(
            crate::platform::compare_quality("huya", &ordered, 120_000, 100_000),
            Some(std::cmp::Ordering::Greater),
            "conflict falls back to catalog order, not label digits or qn size"
        );
        let selected_source =
            select_quality_with_policy(&order_conflict, 100_000, 30_000, true).unwrap();
        assert_eq!((selected_source.bitrate, selected_source.qn), (0, 100_000));
    }

    #[test]
    fn huya_label_keeps_full_tags_while_short_label_strips_them() {
        let stream = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 30000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "蓝光30M（高帧率）", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光20M", "iBitRate": 20000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&stream, 30_000, true);
        let source = &qualities[0];
        assert_eq!(source.label, "蓝光30M（高帧率）");
        assert_eq!(source.short_label.as_deref(), Some("蓝光30M"));
        assert_eq!(source.hint.as_deref(), Some("源码率"));
        assert!(!source.hint.as_deref().unwrap_or("").contains("高帧率"));
        assert_eq!(source.rank_kbps, Some(30_000));
        assert_eq!(source.qn, 100_000);
        assert_eq!(qualities[1].qn, 120_000);
    }

    #[test]
    fn huya_hevc_tiers_keep_type_and_rank_metadata() {
        let stream = serde_json::json!({
            "data": [{ "gameLiveInfo": { "bitRate": 10000 } }],
            "vMultiStreamInfo": [
                { "sDisplayName": "4K HDR", "iBitRate": 20100, "iCodecType": 1 },
                { "sDisplayName": "4K", "iBitRate": 20000, "iCodecType": 1 },
                { "sDisplayName": "2K HDR", "iBitRate": 14100, "iCodecType": 1 },
                { "sDisplayName": "2K", "iBitRate": 14000, "iCodecType": 1 },
                { "sDisplayName": "蓝光10M", "iBitRate": 0, "iCodecType": 0 },
                { "sDisplayName": "蓝光4M", "iBitRate": 4000, "iCodecType": 0 }
            ]
        });
        let qualities = quality_options(&stream, 30_000, true);
        let qns: Vec<u32> = qualities.iter().map(|quality| quality.qn).collect();
        assert_eq!(qns, vec![30_000, 20_000, 15_100, 15_000, 100_000, 104_000]);
        let labels: Vec<&str> = qualities
            .iter()
            .map(|quality| quality.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["4K HDR", "4K", "2K HDR", "2K", "蓝光10M", "蓝光4M"]
        );
        let hdr = &qualities[0];
        assert_eq!(hdr.codec.as_deref(), Some("h265"));
        assert_eq!(hdr.codecs, vec!["h265".to_string()]);
        assert_eq!(hdr.hint.as_deref(), Some("HEVC · 20100 kbps"));
        assert_eq!(hdr.rank_kbps, Some(20_100));
        let source = qualities
            .iter()
            .find(|quality| quality.qn == 100_000)
            .unwrap();
        assert_eq!(source.label, "蓝光10M");
        assert_eq!(source.hint.as_deref(), Some("源码率"));
        assert_eq!(source.rank_kbps, Some(10_000));
        let highest_watch = select_quality_with_policy(&stream, 40_000, 30_000, false).unwrap();
        assert_eq!(
            (highest_watch.bitrate, highest_watch.qn, highest_watch.codec),
            (20_100, 30_000, Codec::H265)
        );
        let hevc_candidate = candidate(
            "https://tx.flv.huya.com/src/stream.flv".into(),
            StreamFormat::Flv,
            1005.0,
            "TX",
            "stream",
            "https://www.huya.com/919191",
            &highest_watch,
        );
        assert_eq!(hevc_candidate.name, "4K HDR · FLV · HEVC");
        assert_eq!(
            hevc_candidate.attrs.get("label").map(String::as_str),
            Some("4K HDR")
        );
        let auto_watch = select_quality_with_policy(&stream, 0, 30_000, false).unwrap();
        assert_eq!(
            (auto_watch.bitrate, auto_watch.qn, auto_watch.codec),
            (0, 100_000, Codec::H264)
        );
        let highest_record = select_quality_with_policy(&stream, 40_000, 30_000, true).unwrap();
        assert_eq!(
            (
                highest_record.bitrate,
                highest_record.qn,
                highest_record.codec
            ),
            (20_100, 30_000, Codec::H265)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 30_000, 20_000),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 15_100, 100_000),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 100_000, 104_000),
            Some(std::cmp::Ordering::Greater)
        );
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
        let uncertain_hdr = quality_options(&stream, availability_cap, true)
            .into_iter()
            .find(|quality| quality.qn == 30_000)
            .unwrap();
        assert!(!uncertain_hdr.available);
        assert_eq!(
            uncertain_hdr.unavailable_reason, None,
            "探测超时不能声明明确不可用原因"
        );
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
        let live = parse_room_info_body(body, "660000").unwrap();
        assert_eq!(live.room_name, "A&B \"决赛\" 你好");
        assert_eq!(live.extra["titleSource"], "J_roomTitle");
        assert!(crate::scene::title_from_response(&live));
        assert_eq!(
            crate::scene::usable_title(&live).as_deref(),
            Some("A&B \"决赛\" 你好")
        );
        assert!(!crate::scene::explicit_empty_title(&live));

        let single_quoted = r#"<h2 title='It&#39;s &lt;live&gt;' id='J_roomTitle'></h2>{"nick":"主播","isOn":true}"#;
        let info = parse_room_info_body(single_quoted, "660000").unwrap();
        assert_eq!(info.room_name, "It's <live>");
        assert_eq!(info.extra["titleSource"], "J_roomTitle");

        let entity_blank =
            r#"<h2 id="J_roomTitle" title="&nbsp;"></h2>{"nick":"主播","isOn":true}"#;
        let blank = parse_room_info_body(entity_blank, "660000").unwrap();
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
        ).unwrap();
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
        ).unwrap();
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
        ).unwrap();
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
            let info = parse_room_info_body(&page, "660000").unwrap();
            assert_eq!(info.extra["titleSource"], "J_roomTitle");
            assert!(
                crate::scene::explicit_empty_title(&info),
                "页面 title 属性存在且纯空白才是明确空: {blank:?}"
            );
            assert!(crate::scene::usable_title(&info).is_none());

            let intro = format!(
                r#"{{"nick":"主播","introduction":"{blank}","roomName":"旧预告","isOn":true,"startTime":1793092036,"totalCount":12345}}"#
            );
            let info = parse_room_info_body(&intro, "660000").unwrap();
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
            let info = parse_room_info_body(&room, "660000").unwrap();
            assert_eq!(info.extra["titleSource"], "roomName");
            assert!(crate::scene::explicit_empty_title(&info));
            assert!(crate::scene::usable_title(&info).is_none());
        }

        // J_roomTitle 元素存在但缺少 title 属性属于字段缺失，不等同空串，也不回退冲突字段。
        let missing_attr = parse_room_info_body(
            r#"<h2 id="J_roomTitle"></h2>{"nick":"主播","introduction":"本场介绍","roomName":"旧预告","isOn":true}"#,
            "660000",
        ).unwrap();
        assert_eq!(missing_attr.extra["titleSource"], "J_roomTitle");
        assert!(!crate::scene::explicit_empty_title(&missing_attr));
        assert!(crate::scene::usable_title(&missing_attr).is_none());

        for raw in [
            r#"{"nick":"主播","isOn":true,"startTime":1793092036,"totalCount":12345}"#,
            r#"{"nick":"主播","roomName":null,"introduction":null,"isOn":true}"#,
            r#"{"nick":"主播","roomName":123,"introduction":123,"isOn":true}"#,
            r#"{"nick":"主播","introduction":null,"roomName":null,"isOn":true}"#,
        ] {
            let info = parse_room_info_body(raw, "660000").unwrap();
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
            let info = parse_room_info_body(raw, "660000").unwrap();
            assert!(
                !crate::scene::explicit_empty_title(&info),
                "占位词不是明确空: {raw}"
            );
            assert!(crate::scene::usable_title(&info).is_none(), "{raw}");
        }

        let empty_intro_blocks_preview = parse_room_info_body(
            r#"{"nick":"主播","introduction":"","roomName":"-","isOn":true}"#,
            "660000",
        )
        .unwrap();
        assert_eq!(
            empty_intro_blocks_preview.extra["titleSource"],
            "introduction"
        );
        assert!(crate::scene::explicit_empty_title(
            &empty_intro_blocks_preview
        ));
        assert!(crate::scene::usable_title(&empty_intro_blocks_preview).is_none());

        let offline =
            parse_room_info_body(r#"{"nick":"主播","roomName":"","isOn":false}"#, "660000")
                .unwrap();
        assert!(!crate::scene::explicit_empty_title(&offline));
    }

    #[test]
    fn invalid_success_pages_never_become_offline_or_not_live() {
        for page in [
            "",
            "<html>请完成验证</html>",
            r#"{"isOn":null}"#,
            r#"{"isOn":false"#,
            r#"{"isOn":trueish}"#,
            r#"{"isOn":"unknown"}"#,
            r#"{"is_replay":1"#,
            r#"{"is_replay":10}"#,
        ] {
            assert!(matches!(
                parse_room_info_body(page, "660000"),
                Err(PlatformError::Parse(_))
            ));
            assert!(matches!(
                checked_live_state(page),
                Err(PlatformError::Parse(_))
            ));
        }
        for page in [
            r#"{"isOn" : "false"}"#,
            "该主播涉嫌违规",
            r#"{"is_replay":1}"#,
            r#"{"isOn":true,"is_replay" : "1"}"#,
        ] {
            assert!(!parse_room_info_body(page, "660000").unwrap().is_live);
        }
        assert!(checked_live_state(r#"{"isOn" : true}"#).unwrap());
    }

    #[test]
    fn offline_and_replay_rooms_drop_stale_start_time_and_online() {
        let offline = r#"{"nick":"主播","roomName":"标题","isOn":false,"startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(offline, "660000").unwrap();
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "离线房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "离线房间在线人数应归零");

        let replay = r#"<h2 id="J_roomTitle" title="本场回放"></h2>{"nick":"主播","roomName":"重播","isOn":true,"is_replay":"1","startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(replay, "660000").unwrap();
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "重播房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "重播房间在线人数应归零");
        assert!(crate::scene::usable_title(&info).is_none());
        assert!(!crate::scene::explicit_empty_title(&info));

        let banned = r#"该主播涉嫌违规 <h2 id="J_roomTitle" title="本场标题"></h2>{"nick":"主播","roomName":"标题","isOn":true,"startTime":1793092036,"totalCount":12345}"#;
        let info = parse_room_info_body(banned, "660000").unwrap();
        assert!(!info.is_live);
        assert_eq!(info.room_name, "该主播涉嫌违规，正在整改中");
        assert_eq!(info.started_at, None);
        assert_eq!(info.online, Some(0));
        assert!(crate::scene::usable_title(&info).is_none());
        assert!(!crate::scene::explicit_empty_title(&info));

        let live = r#"{"nick":"主播","roomName":"标题","isOn":true,"startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(live, "660000").unwrap();
        assert!(info.is_live);
        assert_eq!(info.started_at, Some(1793092036));
        assert_eq!(info.online, Some(12345));
    }

    #[test]
    fn parses_is_on_and_unescapes() {
        assert_eq!(parse_is_on(r#"{"isOn":true,"x":1}"#), Some(true));
        assert_eq!(parse_is_on(r#"{"isOn":"true"}"#), Some(true));
        assert_eq!(parse_is_on(r#"{"isOn":false}"#), Some(false));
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

    #[test]
    fn not_found_detects_legacy_and_placeholder_pages() {
        assert!(is_room_not_found("<div>虎牙君找不到这个主播</div>"));
        assert!(is_room_not_found("<div>该主播不存在</div>"));

        let placeholder = r#"
            <h2 id="J_roomTitle" title="的直播间"></h2>
            <script>
            var FOO_TT_ROOM_DATA = {"state":"ON"};
            var hint = "TT_ROOM_DATA = nope";
            var TT_ROOM_DATA = {"state":"OFF","isOn":false,"isReplay":false,"isRedirectHuya":0,"profileRoom":0,"privateHost":"","totalCount":123,"startTime":456};
            var TT_PROFILE_INFO = {"profileRoom":"0","lp":"0","yyid":0,"freezeLevel":0,"nick":"","host":""};
            stream: {"data":[{"gameStreamInfoList":[]}]}
            </script>
        "#;
        assert!(is_room_not_found(placeholder));
    }

    #[test]
    fn not_found_preserves_valid_special_and_incomplete_pages() {
        let room = r#"{"state":"OFF","isOn":false,"isReplay":false,"isRedirectHuya":0,"profileRoom":0,"privateHost":""}"#;
        let profile = r#"{"profileRoom":0,"lp":0,"yyid":0,"freezeLevel":0,"nick":"","host":""}"#;
        let page = |title: &str, r: &str, p: &str, tail: &str| {
            format!(
                r#"{title}<script>var TT_ROOM_DATA = {r}; var TT_PROFILE_INFO = {p};{tail}</script>"#
            )
        };
        let t = r#"<h2 id="J_roomTitle" title="的直播间"></h2>"#;

        // 有效离线/重播、仅档案无房号老别名（lol）、在播、重播别名（lpl/660000）、封禁与特殊状态
        let cases = [
            page(
                r#"<h2 id="J_roomTitle" title="离线标题"></h2>"#,
                &room.replace(r#""profileRoom":0"#, r#""profileRoom":333003"#),
                profile,
                "",
            ),
            page(
                t,
                &room.replace(r#""state":"OFF""#, r#""state":"REPLAY""#),
                profile,
                "",
            ),
            page(
                t,
                &room.replace(r#""isReplay":false"#, r#""isReplay":true"#),
                profile,
                "",
            ),
            page(
                t,
                room,
                &profile
                    .replace(r#""lp":0"#, r#""lp":1270325567"#)
                    .replace(r#""nick":"""#, r#""nick":"YSL2015LOL""#)
                    .replace(r#""host":"""#, r#""host":"lol""#),
                "",
            ),
            page(
                t,
                &room.replace(r#""isOn":false"#, r#""isOn":true"#),
                profile,
                "",
            ),
            page(t, room, profile, r#" var x = {"is_replay":"1"};"#),
            format!("该主播涉嫌违规 {}", page(t, room, profile, "")),
            page(
                t,
                &room.replace(r#""isRedirectHuya":0"#, r#""isRedirectHuya":1"#),
                profile,
                "",
            ),
            page(
                t,
                room,
                &profile.replace(r#""freezeLevel":0"#, r#""freezeLevel":1"#),
                "",
            ),
            // 缺元数据、畸形 JSON、截断 stream 或存在线路数据
            "<html><body>Access Denied</body></html>".to_string(),
            format!(r#"{t}<script>var TT_ROOM_DATA = {room};</script>"#),
            page(t, room, &profile.replace(r#""lp":0,"#, ""), ""),
            page(t, "{bad}", profile, ""),
            page(t, room, profile, r#" stream: {"data":[{"#),
            page(
                t,
                room,
                profile,
                r#" stream: {"data":[{"gameStreamInfoList":[{"sStreamName":"live"}]}]}"#,
            ),
            page(
                t,
                room,
                profile,
                r#" stream: {"data":[{"gameStreamInfoList":null}]}"#,
            ),
            page(r#"<h2 id="J_roomTitle"></h2>"#, room, profile, ""),
        ];
        for (idx, body) in cases.iter().enumerate() {
            assert!(
                !is_room_not_found(body),
                "case {idx} 不应判为不存在: {body}"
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
