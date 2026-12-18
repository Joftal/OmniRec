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
        // 仅在请求 4K 及以上画质（>=20000）时才发 4K 探针，非 4K 请求直接跳过避免多余等待。
        // 未探测时只把探针上限用于本次选流（避免误选 4K HEVC），但不能据此把房间已声明的
        // 4K/4K HDR 标成不可用，否则默认画质或低档位会把 4K 菜单永久置灰。
        let probed_cap = if qn >= 20_000 {
            Some(probed_quality_cap(&stream).await)
        } else {
            None
        };
        let (selection_cap, availability_cap) = quality_caps_for_request(qn, probed_cap);
        let quality = pick_quality(&stream, qn, selection_cap);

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
            match groups.iter_mut().find(|group| group.name == name) {
                Some(group) => group.candidates.extend(candidates),
                None => groups.push(StreamGroup {
                    name,
                    priority: 0,
                    candidates,
                }),
            }
        }

        if groups.is_empty() {
            return Err(PlatformError::NotLive);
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

        let qualities = quality_options(&stream, availability_cap);

        Ok(StreamPlan { groups, qualities })
    }
}

/// 从房间页正文解析 RoomInfo；未开播（含封禁、重播）时不能带上一场的旧开播时间与在线人数。
fn parse_room_info_body(body: &str, room_key: &str) -> RoomInfo {
    let banned = body.contains("该主播涉嫌违规");
    let nick = field(body, "nick")
        .map(unescape)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("主播 {room_key}"));
    let introduction = field(body, "introduction")
        .map(unescape)
        .filter(|text| !text.is_empty());
    let room_name = field(body, "roomName")
        .map(unescape)
        .filter(|text| !text.is_empty())
        .or_else(|| introduction.clone())
        .unwrap_or_default();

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
        extra: serde_json::json!({
            "roomKey": room_key,
            "banned": banned,
            "replay": replay,
        }),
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
async fn probe_quality(stream: &Value, qn: u32) -> Option<bool> {
    let bitrate = hevc_bitrate_for_qn(qn)?;
    let list = stream
        .pointer("/data/0/gameStreamInfoList")
        .and_then(Value::as_array)?;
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
        if response.status().is_success() {
            match tokio::time::timeout(std::time::Duration::from_secs(3), response.chunk()).await {
                Ok(Ok(Some(chunk))) if !chunk.is_empty() => return Some(true),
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
    if inconclusive {
        None
    } else {
        Some(false)
    }
}

/// 用实际取流结果决定 4K 上限；探测不确定时最多解锁非 HDR 的 4K。
async fn probed_quality_cap(stream: &Value) -> u32 {
    let has_4k = stream
        .get("vMultiStreamInfo")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|item| item.get("iBitRate").and_then(Value::as_u64).unwrap_or(0) >= 20_000)
        });
    if !has_4k {
        return 15_100;
    }
    let hdr = probe_quality(stream, 30_000).await;
    if hdr == Some(true) {
        return 30_000;
    }
    let uhd = probe_quality(stream, 20_000).await;
    quality_cap(hdr, uhd)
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
    qn <= cap_qn
}

/// 本次请求对应的 (选流上限, 画质菜单可用上限)。
///
/// 只有显式请求 4K/4K HDR（qn >= 20000）并完成探针时，才把探针结果用于菜单可用性；
/// 默认画质 0 或低于 20000 的档位没有发过 4K 探针，房间声明的 4K/4K HDR 必须保持可选，
/// 与 B 站「未证明不可用就不置灰」的策略一致。
fn quality_caps_for_request(qn: u32, probed_cap: Option<u32>) -> (u32, u32) {
    match probed_cap {
        Some(cap) if qn >= 20_000 => (cap, cap),
        _ => (15_100, 30_000),
    }
}

/// 从房间 vMultiStreamInfo 生成画质菜单；当前兼容路径只列 H.264 与高码率 HEVC。
fn quality_options(stream: &Value, availability_cap: u32) -> Vec<QualityInfo> {
    let mut quality_map: BTreeMap<u32, (bool, u32, QualityInfo)> = BTreeMap::new();
    if let Some(list) = stream.get("vMultiStreamInfo").and_then(Value::as_array) {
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
            let qn = if h264 {
                qn_for_bitrate(bitrate)
            } else if bitrate >= 20_100 {
                30_000 // 4K HDR
            } else if bitrate >= 20_000 {
                20_000 // 4K
            } else if bitrate >= 14_100 {
                15_100 // 2K HDR
            } else if bitrate >= 14_000 {
                15_000 // 2K
            } else {
                continue;
            };
            if qn == 0 {
                continue;
            }
            let rank = if bitrate == 0 { u32::MAX } else { bitrate };
            let hint = if !h264 {
                format!(
                    "HEVC · {}",
                    if bitrate == 0 {
                        "源码率".to_string()
                    } else {
                        format!("{bitrate} kbps")
                    }
                )
            } else if bitrate == 0 {
                "源码率".to_string()
            } else {
                format!("{bitrate} kbps")
            };
            let available = quality_available(qn, availability_cap);
            let hint = if !available && qn >= 20_000 {
                format!("{hint} · 当前不可用")
            } else {
                hint
            };
            let info = QualityInfo {
                qn,
                label: name,
                hint: Some(hint),
                available,
                codec: Some(if h264 { "h264" } else { "h265" }.into()),
            };
            match quality_map.get(&qn) {
                Some((current_available, current_rank, _))
                    if (*current_available, *current_rank) >= (h264, rank) => {}
                _ => {
                    quality_map.insert(qn, (h264, rank, info));
                }
            }
        }
    }
    let mut qualities: Vec<QualityInfo> = quality_map
        .into_values()
        .map(|(_, _, quality)| quality)
        .collect();
    qualities.sort_by_key(|quality| std::cmp::Reverse(quality.qn));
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

/// 按期望 qn 从 vMultiStreamInfo 里挑最接近的一档。
/// HEVC 专用 qn 精确取对应码率；其余 qn 只取 H.264，保证兼容性。
fn hevc_qn(bitrate: u32) -> u32 {
    match bitrate {
        20_100.. => 30_000,
        20_000.. => 20_000,
        14_100.. => 15_100,
        14_000.. => 15_000,
        _ => qn_for_bitrate(bitrate),
    }
}

fn pick_quality(stream: &Value, qn: u32, cap_qn: u32) -> Quality {
    // 已保存的 4K 偏好在账号/房间不满足时自动回落，不能让录制继续撞 4K。
    let qn = if qn == 0 { qn } else { qn.min(cap_qn) };
    let options: Vec<(u32, String, i64)> = stream
        .get("vMultiStreamInfo")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let bitrate = item.get("iBitRate").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let name = item
                        .get("sDisplayName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let codec_type = item.get("iCodecType").and_then(Value::as_i64).unwrap_or(0);
                    let allowed = codec_type == 0 || hevc_qn(bitrate) <= cap_qn;
                    (allowed && !name.is_empty()).then_some((bitrate, name, codec_type))
                })
                .collect()
        })
        .unwrap_or_default();

    if options.is_empty() {
        return Quality {
            bitrate: 0,
            name: "原画".to_string(),
            qn: 10000,
            codec: Codec::H264,
        };
    }

    // 0 表示源码率（最高档），排序时当作最大值。
    let rank = |bitrate: u32| if bitrate == 0 { u32::MAX } else { bitrate };

    if let Some(target) = hevc_bitrate_for_qn(qn) {
        // 仅在房间确有 2K/4K 级高码率 HEVC（>=14000 或源码率 0）时走 HEVC；
        // 无高码率 HEVC 时回落 H.264 最高蓝光档，避免误选低码率 HEVC。
        let high_hevc = options
            .iter()
            .filter(|(bitrate, _, codec)| *codec != 0 && (*bitrate == 0 || *bitrate >= 14_000));
        let chosen = high_hevc
            .clone()
            .find(|(bitrate, _, _)| *bitrate == target)
            .or_else(|| high_hevc.max_by_key(|(bitrate, _, _)| rank(*bitrate)));
        if let Some((bitrate, name, _)) = chosen {
            return Quality {
                bitrate: *bitrate,
                name: name.clone(),
                qn: hevc_qn(*bitrate),
                codec: Codec::H265,
            };
        }
    }

    let h264 = options.iter().filter(|(_, _, codec)| *codec == 0);
    let target = target_bitrate(qn);
    let chosen = if target == 0 {
        h264.clone()
            .find(|(bitrate, _, _)| *bitrate == 0)
            .or_else(|| h264.max_by_key(|(bitrate, _, _)| rank(*bitrate)))
    } else {
        h264.clone()
            .filter(|(bitrate, _, _)| *bitrate != 0 && *bitrate <= target)
            .max_by_key(|(bitrate, _, _)| *bitrate)
            .or_else(|| h264.min_by_key(|(bitrate, _, _)| rank(*bitrate)))
    };
    // 没有 H.264 档时接受 HEVC，避免整路无法起播。
    let chosen = chosen.or_else(|| options.iter().max_by_key(|(bitrate, _, _)| rank(*bitrate)));

    match chosen {
        Some((bitrate, name, codec_type)) => Quality {
            bitrate: *bitrate,
            name: name.clone(),
            qn: if *codec_type == 0 {
                qn_for_bitrate(*bitrate)
            } else {
                hevc_qn(*bitrate)
            },
            codec: if *codec_type == 0 {
                Codec::H264
            } else {
                Codec::H265
            },
        },
        None => Quality {
            bitrate: 0,
            name: "原画".to_string(),
            qn: 10000,
            codec: Codec::H264,
        },
    }
}

/// qn → 期望码率（kbps）：10000 原画、400 蓝光 4M、250 超清 2M、150 高清 ~1M、80 流畅 500K。
fn target_bitrate(qn: u32) -> u32 {
    match qn {
        0 | 10000 | 20000 | 30000 | 40000 => 0,
        400 => 4000,
        250 => 2000,
        150 => 1000,
        80 => 500,
        _ => 0,
    }
}

/// 实际码率 → 反推 qn，供 UI 显示「请求 4M，实际 2M」这类降级提示。
///
/// 只把 0 / ≥10M 当原画；4M 是蓝光、2M 是超清、约 1M 是高清。
fn qn_for_bitrate(bitrate: u32) -> u32 {
    if bitrate == 0 || bitrate >= 10_000 {
        10000
    } else if bitrate >= 4000 {
        400
    } else if bitrate >= 2000 {
        250
    } else if bitrate >= 900 {
        150
    } else {
        80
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
    attrs.insert("codec".to_string(), quality.codec.as_str().to_string());

    StreamCandidate {
        id: format!(
            "{cdn}-{stream_name}-{}-{}",
            quality.bitrate,
            quality.codec.as_str()
        ),
        name: format!("{} · FLV", quality.name),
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
        assert_eq!(pick_quality(&stream, 10000, 30_000).qn, 10000);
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
        quality_options(stream, cap)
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
        let unavailable_hint = quality_options(&stream, availability_cap)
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
    fn bitrate_maps_8m_to_bluray_not_origin() {
        assert_eq!(qn_for_bitrate(0), 10000, "0 表示最高档，仍按原画记");
        assert_eq!(qn_for_bitrate(10_000), 10000);
        assert_eq!(qn_for_bitrate(20_100), 10000);
        assert_eq!(qn_for_bitrate(8_000), 400, "8M 是蓝光档，不是原画");
        assert_eq!(qn_for_bitrate(4_000), 400);
        assert_eq!(qn_for_bitrate(2_000), 250);
        assert_eq!(qn_for_bitrate(900), 150);
        assert_eq!(qn_for_bitrate(500), 80);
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
    fn offline_and_replay_rooms_drop_stale_start_time_and_online() {
        let offline = r#"{"nick":"主播","roomName":"标题","isOn":false,"startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(offline, "660000");
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "离线房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "离线房间在线人数应归零");

        let replay = r#"{"nick":"主播","roomName":"重播","isOn":true,"is_replay":"1","startTime":1793092036,"totalCount":12345,"profileRoom":660000}"#;
        let info = parse_room_info_body(replay, "660000");
        assert!(!info.is_live);
        assert_eq!(info.started_at, None, "重播房间不能带上一场的旧开播时间");
        assert_eq!(info.online, Some(0), "重播房间在线人数应归零");

        let banned = r#"该主播涉嫌违规 {"nick":"主播","roomName":"标题","isOn":true,"startTime":1793092036,"totalCount":12345}"#;
        let info = parse_room_info_body(banned, "660000");
        assert!(!info.is_live);
        assert_eq!(info.started_at, None);
        assert_eq!(info.online, Some(0));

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
            println!("probed cap_qn={}", probed_quality_cap(&stream).await);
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
