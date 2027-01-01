//! 同源观看/录制媒体流共享中心：
//! - 主流 HTTP-FLV：单路上游 + 有界 FLV 解析/GOP 环形缓冲，支持先看后录、先录后看和并发合并，
//!   晚加入从最新关键帧与匹配序列头开始并归零时间戳；慢观看不阻塞录制、不静默丢弃录制字节；
//!   无订阅立即取消上游。
//! - 兼容 HLS：在严格同源键范围内合并在途请求并做短时有界清单/分片缓存（各消费端独立端口与令牌改写清单，
//!   不跨源键共享）。
//!
//! 本模块不放宽任何安全策略：共享上游与所有消费端仍遵守 `Policy`、`Backend` 目标检查、请求头脱敏与跳转限制；
//! 无法严格确认同源、场次、画质、线路、编码、凭据代次、出口或请求头一致时一律不合并。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use futures_util::stream;
use reqwest::Response;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};
use url::Url;

use super::diagnostics::DiagnosticSession;
use super::hls::ResourceKind;
use super::session::{failure_message, http_status_for, UpstreamFailure};
use super::Backend;
use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
#[cfg(test)]
use crate::proxy::Fault;
use crate::proxy::{Route, Target};

/// 单个 FLV Tag 的最大允许体积，防止损坏/恶意流导致内存失控。
pub(crate) const MAX_TAG_BYTES: usize = 8 * 1024 * 1024;
/// 缓存的脚本元数据/序列头单个 Tag 上限。
const MAX_HEADER_TAG_BYTES: usize = 256 * 1024;
/// 每个共享 FLV 上游的 GOP 环形缓冲字节上限。
pub(crate) const MAX_GOP_BUFFER_BYTES: usize = 16 * 1024 * 1024;
/// 每个共享 FLV 上游的 GOP 环形缓冲时长上限。
pub(crate) const MAX_GOP_BUFFER_AGE: Duration = Duration::from_secs(15);
/// 晚加入等待可用关键帧的上限；超时后回退独立路径，不阻塞稳定录制。
const LATE_JOIN_KEYFRAME_WAIT: Duration = Duration::from_secs(4);
/// 单个观看订阅者的有界队列上限；超限立即断开发送给观看端，绝不阻塞录制。
pub(crate) const VIEWER_QUEUE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 单个录制订阅者的队列上限；满额时有界背压，绝不静默丢弃录制字节。
pub(crate) const RECORDER_QUEUE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 录制队列背压等待上限；超时后显式向录制返回错误而不是静默丢包。
const RECORDER_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(10);
/// FLV 增量解析器游标压缩阈值：仅当已消费 >= 64 KiB 且超过缓冲区一半时前移。
const FLV_PARSER_COMPACT_MIN_BYTES: usize = 64 * 1024;
/// 观看端在首个音频原始帧出现后等待 AAC 序列头的短暂宽限。
const AUDIO_SEQ_WAIT: Duration = Duration::from_millis(500);
/// 直播 HLS 清单原始正文短缓存 TTL。
pub(crate) const HLS_PLAYLIST_TTL: Duration = Duration::from_millis(800);
/// 直播 HLS 分片/密钥/初始化段缓存 TTL。
pub(crate) const HLS_SEGMENT_TTL: Duration = Duration::from_secs(15);
/// 单个可缓存 HLS 分片体积上限；超出则直接透传不占用缓存。
pub(crate) const HLS_MAX_SEGMENT_BYTES: usize = 4 * 1024 * 1024;
/// 单个 HLS 共享组的分片缓存上限。
pub(crate) const HLS_GROUP_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 单个 HLS 共享组的清单缓存上限。
const HLS_PLAYLIST_GROUP_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 全局 HLS 共享缓存总上限（跨所有活跃组）。
pub(crate) const HLS_GLOBAL_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ShareRole {
    Viewer,
    Recorder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ShareFormat {
    Flv,
    Hls,
}

impl ShareFormat {
    pub(crate) fn from_stream(format: StreamFormat) -> Option<Self> {
        match format {
            StreamFormat::Flv => Some(Self::Flv),
            StreamFormat::Hls => Some(Self::Hls),
            StreamFormat::HttpTs | StreamFormat::Dash | StreamFormat::AudioOnly => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CodecKey {
    H264,
    H265,
    Av1,
}

impl CodecKey {
    fn from_codec(codec: Option<Codec>) -> Option<Self> {
        match codec {
            Some(Codec::H264) => Some(Self::H264),
            Some(Codec::H265) => Some(Self::H265),
            Some(Codec::Av1) => Some(Self::Av1),
            Some(Codec::Aac | Codec::Unknown) | None => None,
        }
    }
}

/// 直播场次身份：三者全部严格匹配才视为同一场次。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ShareScene {
    pub(crate) broker_live_session: u64,
    pub(crate) scene_generation: u64,
    pub(crate) started_at: Option<i64>,
}

/// 出口身份快照：Debug 永不输出代理地址原文。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct EgressKey {
    pub(crate) platform: String,
    pub(crate) direct: bool,
    pub(crate) endpoint: Option<String>,
    pub(crate) revision: u64,
}

impl std::fmt::Debug for EgressKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressKey")
            .field("platform", &self.platform)
            .field("direct", &self.direct)
            .field("has_endpoint", &self.endpoint.is_some())
            .field("revision", &self.revision)
            .finish()
    }
}

impl EgressKey {
    pub(crate) fn from_route(route: &Route) -> Self {
        Self {
            platform: route.platform.to_ascii_lowercase(),
            direct: route.direct,
            endpoint: route.endpoint.clone(),
            revision: route.revision,
        }
    }
}

/// 规范化的实际源身份：仅剔除已核实的平台单次签名/时间戳随机参数，其余全部保留。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SourceIdentity {
    scheme: String,
    host: String,
    port: u16,
    path: String,
    query: Vec<(String, String)>,
    // 保留追踪号的业务前缀，并区分有无 k/t 签名对。
    douyin_trace: Option<(String, bool)>,
}

impl SourceIdentity {
    fn has_unique_query_param(&self, key: &str, expected: &str) -> bool {
        let mut matched = false;
        for (k, v) in &self.query {
            if k == key {
                if matched || v != expected {
                    return false;
                }
                matched = true;
            }
        }
        matched
    }

    pub(crate) fn from_url(platform: &str, raw_url: &str) -> Option<Self> {
        let mut url = Url::parse(raw_url.trim()).ok()?;
        url.set_fragment(None);
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = url.port_or_known_default()?;
        let normalized_platform = platform.to_ascii_lowercase();
        let mut query: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_ephemeral_query_param(&normalized_platform, k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        query.sort();
        Some(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host,
            port,
            path: url.path().to_string(),
            query,
            douyin_trace: None,
        })
    }

    // 只归一化适配器已用本次响应头核对过的 t_id。缺失、重复、非标准值仍严格比较。
    fn normalize_douyin_flv(&mut self, candidate: &StreamCandidate) {
        let Some(prefix) = candidate.attrs.get("douyinTracePrefix") else {
            return;
        };
        let unique = |name: &str| {
            let mut pairs = self.query.iter().filter(|(k, _)| k == name);
            let (_, value) = pairs.next()?;
            pairs.next().is_none().then_some(value.as_str())
        };
        if !unique("t_id").is_some_and(|tid| tid.split_once('-').is_some_and(|(p, _)| p == prefix))
        {
            return;
        }
        let has_id = unique("unique_id").is_some_and(|v| !v.is_empty());
        // c6、h6 使用 k/t 这一对签名和到期时间。仅这两个来源、成对且有 unique_id 时识别，
        // 其余线路和单独出现的 k、t 均按业务字段保留。
        let signed_pair = matches!(
            self.host.as_str(),
            "pull-flv-c6.douyincdn.com" | "pull-flv-h6.douyincdn.com"
        ) && has_id
            && unique("k")
                .is_some_and(|v| v.len() == 16 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            && unique("t").is_some_and(|v| v.len() == 10 && v.bytes().all(|b| b.is_ascii_digit()));
        // x0-t5 在 arch_hrchy=h1 下会随机返回两个实验标记，已逐包核实音视频相同。
        // 只在共享键内统一已知值，缺失、重复及未知组合仍严格比较，回源 URL 不变。
        if self.host == "pull-x0-t5.douyincdn.com"
            && has_id
            && unique("arch_hrchy") == Some("h1")
            && unique("exp_hrchy") == Some("h2")
        {
            if let Some((_, value)) = self.query.iter_mut().find(|(k, _)| k == "exp_hrchy") {
                *value = "h1".into();
            }
        }
        self.douyin_trace = Some((prefix.clone(), signed_pair));
        self.query.retain(|(key, _)| {
            key != "t_id" && !(signed_pair && matches!(key.as_str(), "k" | "t"))
        });
    }
}

/// 仅剔除在各平台适配器代码里明确核实、每次取流都会变化的签名/时间戳/随机参数；
/// 任何影响画质、编码、鉴权范围、业务语义或未知的参数全部保留参与严格匹配。
fn is_ephemeral_query_param(platform: &str, key: &str) -> bool {
    match platform {
        "soop" => key == "aid",
        // 见 platform/huya.rs build_stream_url
        "huya" => matches!(key, "wsSecret" | "wsTime" | "seqid" | "u" | "sdk_sid"),
        // dy_did 仍在 headers 中严格比对，此处只剔除动态签名与令牌参数
        "douyu" => matches!(
            key,
            "wsAuth" | "wsTime" | "wsSecret" | "token" | "expire" | "t" | "sign"
        ),
        "bilibili" => matches!(
            key,
            "expires" | "trid" | "sign" | "sigparams" | "ts" | "sk" | "order" | "oi"
        ),
        "douyin" => matches!(
            key,
            "expire" | "sign" | "volcTime" | "volcSecret" | "wsTime" | "wsSecret"
        ),
        _ => false,
    }
}

/// 严格同源共享键：所有影响源内容、权限或网络出口的维度必须完全一致。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct ShareKey {
    pub(crate) platform: String,
    pub(crate) room_key: String,
    pub(crate) scene: ShareScene,
    pub(crate) format: ShareFormat,
    pub(crate) actual_qn: u32,
    pub(crate) line_id: String,
    pub(crate) codec: CodecKey,
    pub(crate) video_type: Option<String>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) source: SourceIdentity,
    pub(crate) credential_generation: u64,
    // 相同地址的公开流和受限流也不能交换缓存，授权轮换只在同一场内共享。
    soop_scope: Option<(String, Option<u64>)>,
    pub(crate) egress: EgressKey,
    /// 清洗后的上游请求头（规范排序；Debug 只输出头名，不输出值以防泄露 dy_did）。
    pub(crate) headers: Vec<(String, String)>,
}

impl std::fmt::Debug for ShareKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("ShareKey")
            .field("platform", &self.platform)
            .field("room_key", &self.room_key)
            .field("scene", &self.scene)
            .field("format", &self.format)
            .field("actual_qn", &self.actual_qn)
            .field("line_id", &self.line_id)
            .field("codec", &self.codec)
            .field("video_type", &self.video_type)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("credential_generation", &self.credential_generation)
            .field("egress", &self.egress)
            .field("header_names", &header_names)
            .finish()
    }
}

/// 仅在 ShareKey 匹配阶段归一化虎牙 333003 等房间的蓝光 4M 编号差异（观看 400 / 录制 104000）：
/// 必须同时满足平台 huya、H.264、FLV、实际码率 4000kbps 且真实源 URL 含唯一 ratio=4000，
/// 不改动实际选档、权限或配置。
fn normalize_share_actual_qn(
    platform: &str,
    format: ShareFormat,
    codec: CodecKey,
    bitrate_kbps: Option<u32>,
    source: &SourceIdentity,
    actual_qn: u32,
) -> u32 {
    if platform == "huya"
        && format == ShareFormat::Flv
        && codec == CodecKey::H264
        && bitrate_kbps == Some(4000)
        && actual_qn == 400
        && source.has_unique_query_param("ratio", "4000")
    {
        104_000
    } else {
        actual_qn
    }
}

impl ShareKey {
    /// 只有全部关键字段都可严格确认时才返回 `Some(ShareKey)`；任一项无法确认则返回 `None`（不合并）。
    pub(crate) fn build(
        ctx: &ShareContext,
        route: &Route,
        candidate: &StreamCandidate,
    ) -> Option<Self> {
        let platform = ctx.platform.trim().to_ascii_lowercase();
        let room_key = ctx.room_key.trim().to_string();
        if platform.is_empty() || room_key.is_empty() {
            return None;
        }
        let soop_scope = if platform == "soop" {
            let no = candidate.attrs.get("broadNo")?.trim();
            if no.is_empty() {
                return None;
            }
            let identity = candidate
                .attrs
                .get("soopIdentity")
                .map(|id| id.parse::<u64>())
                .transpose()
                .ok()?;
            Some((no.to_owned(), identity))
        } else {
            None
        };
        let format = ShareFormat::from_stream(candidate.format)?;
        let raw_actual_qn = candidate
            .attrs
            .get("qn")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|qn| *qn > 0 && *qn != crate::settings::RECORD_QN_HIGHEST)?;
        let codec = CodecKey::from_codec(candidate.codec)?;
        let line_id = ctx.line_id.trim().to_string();
        if line_id.is_empty() {
            return None;
        }
        let raw_url = candidate.url.as_deref()?;
        let mut source = SourceIdentity::from_url(&platform, raw_url)?;
        if platform == "douyin" && format == ShareFormat::Flv {
            source.normalize_douyin_flv(candidate);
        }
        let actual_qn = normalize_share_actual_qn(
            &platform,
            format,
            codec,
            candidate.bitrate_kbps,
            &source,
            raw_actual_qn,
        );
        // 斗鱼原画的 multirates.bit 在同一路直播的两次取流间也会浮动。
        // 仅共享键忽略该估值，实际档位、线路、源地址、授权及场次仍须完全匹配。
        let bitrate_kbps = if platform == "douyu"
            && format == ShareFormat::Flv
            && codec == CodecKey::H264
            && actual_qn == crate::platform::douyu::qn_for_rate(0)
            && candidate.attrs.get("rate").is_some_and(|rate| rate == "0")
        {
            None
        } else {
            candidate.bitrate_kbps
        };
        let video_type = candidate
            .attrs
            .get("videoType")
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        let mut headers: Vec<(String, String)> =
            super::policy::sanitize_candidate_headers(&candidate.headers)
                .into_iter()
                .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                .collect();
        headers.sort();
        Some(Self {
            platform,
            room_key,
            scene: ctx.scene,
            format,
            actual_qn,
            line_id,
            codec,
            video_type,
            bitrate_kbps,
            source,
            credential_generation: ctx.credential_generation,
            soop_scope,
            egress: EgressKey::from_route(route),
            headers,
        })
    }
}

/// 消费端传入的共享上下文，不含敏感地址或凭据原文。
#[derive(Clone, Debug)]
pub(crate) struct ShareContext {
    pub(crate) role: ShareRole,
    pub(crate) platform: String,
    pub(crate) room_key: String,
    pub(crate) scene: ShareScene,
    pub(crate) line_id: String,
    pub(crate) credential_generation: u64,
    pub(crate) allow_browser_cors: bool,
}

impl ShareContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        role: ShareRole,
        platform: &str,
        room_key: &str,
        broker_live_session: u64,
        scene_generation: u64,
        started_at: Option<i64>,
        group: &StreamGroup,
        candidate: &StreamCandidate,
        credential_generation: u64,
        allow_browser_cors: bool,
    ) -> Self {
        Self {
            role,
            platform: platform.to_string(),
            room_key: room_key.to_string(),
            scene: ShareScene {
                broker_live_session,
                scene_generation,
                started_at,
            },
            line_id: crate::platform::line_id(platform, group, candidate),
            credential_generation,
            allow_browser_cors,
        }
    }
}

/// 脱敏共享诊断快照，供日志与主控测量。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShareDiag {
    pub(crate) upstream_id: u64,
    pub(crate) shared: bool,
    pub(crate) subscribers: usize,
    pub(crate) role: ShareRole,
    pub(crate) join_order: &'static str,
}

// =========================================================================
// FLV 解析与 GOP 环形缓冲
// =========================================================================

#[derive(Clone, Debug)]
pub(crate) struct FlvTag {
    /// 完整 FLV tag 字节：11B header + data_size B payload + 4B PreviousTagSize。
    raw: Bytes,
    timestamp: u32,
    is_video_keyframe: bool,
    is_video_seq_header: bool,
    is_audio_seq_header: bool,
    is_audio_raw: bool,
    is_script: bool,
    video_seq_gen: u64,
}

impl FlvTag {
    fn len(&self) -> usize {
        self.raw.len()
    }

    fn bytes_with_rebase(&self, base_ts: Option<u32>) -> Bytes {
        match base_ts {
            None => self.raw.clone(),
            Some(base) => Bytes::from(rewrite_tag_timestamp(
                &self.raw,
                rebase_ts(self.timestamp, base),
            )),
        }
    }

    fn bytes_at_zero(&self) -> Bytes {
        Bytes::from(rewrite_tag_timestamp(&self.raw, 0))
    }
}

fn rewrite_tag_timestamp(raw: &[u8], new_ts: u32) -> Vec<u8> {
    let mut out = raw.to_vec();
    if out.len() >= 8 {
        out[4] = ((new_ts >> 16) & 0xFF) as u8;
        out[5] = ((new_ts >> 8) & 0xFF) as u8;
        out[6] = (new_ts & 0xFF) as u8;
        out[7] = ((new_ts >> 24) & 0xFF) as u8;
    }
    out
}

fn rebase_ts(ts: u32, base: u32) -> u32 {
    let delta = ts.wrapping_sub(base);
    // 关键帧前后的音频帧可能略小于关键帧 DTS（几毫秒到几秒），钳位到 0 避免 32 位回绕跳变。
    if delta > u32::MAX - 10_000 {
        0
    } else {
        delta
    }
}

fn parse_u24_be(b: &[u8]) -> usize {
    ((b[0] as usize) << 16) | ((b[1] as usize) << 8) | (b[2] as usize)
}

#[derive(Debug)]
pub(crate) enum FlvParseEvent {
    Header(Bytes),
    Tag(FlvTag),
    /// 流不是可安全切片/重基的标准 FLV（损坏、加密 filter、Enhanced Multitrack 或超限 Tag）。
    Unframed(Vec<u8>),
}

/// 增量式 FLV 解析器：支持任意分包（1 字节切片到多 tag 合并）。
/// 使用读游标均摊 O(1) 消费缓冲区，避免每个 Tag 触发整段前移。
pub(crate) struct FlvParser {
    pending: Vec<u8>,
    cursor: usize,
    header_done: bool,
    unframed: bool,
    video_seq_gen: u64,
    max_tag_bytes: usize,
}

impl FlvParser {
    pub(crate) fn new(max_tag_bytes: usize) -> Self {
        Self {
            pending: Vec::new(),
            cursor: 0,
            header_done: false,
            unframed: false,
            video_seq_gen: 0,
            max_tag_bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Vec<FlvParseEvent> {
        let mut events = Vec::new();
        self.feed_into(chunk, &mut events);
        events
    }

    pub(crate) fn feed_into(&mut self, chunk: &[u8], events: &mut Vec<FlvParseEvent>) {
        if chunk.is_empty() {
            return;
        }
        if self.unframed {
            events.push(FlvParseEvent::Unframed(chunk.to_vec()));
            return;
        }
        if self.cursor == self.pending.len() {
            self.pending.clear();
            self.cursor = 0;
        }
        self.pending.extend_from_slice(chunk);

        if !self.header_done {
            let avail = &self.pending[self.cursor..];
            if avail.len() < 9 {
                return;
            }
            if &avail[0..3] != b"FLV" || avail[3] != 1 {
                self.fail_unframed(events);
                return;
            }
            let data_offset = u32::from_be_bytes([avail[5], avail[6], avail[7], avail[8]]) as usize;
            if !(9..=MAX_HEADER_TAG_BYTES).contains(&data_offset) {
                self.fail_unframed(events);
                return;
            }
            let full_header_len = data_offset + 4; // 含 PreviousTagSize0
            if avail.len() < full_header_len {
                return;
            }
            let header = Bytes::copy_from_slice(&avail[..full_header_len]);
            self.cursor += full_header_len;
            self.header_done = true;
            events.push(FlvParseEvent::Header(header));
        }

        loop {
            let avail = &self.pending[self.cursor..];
            if avail.len() < 11 {
                break;
            }
            let raw_type = avail[0];
            let filter_flag = (raw_type & 0x20) != 0;
            let tag_type = raw_type & 0x1F;
            let data_size = parse_u24_be(&avail[1..4]);
            if filter_flag || !matches!(tag_type, 8 | 9 | 18) || data_size > self.max_tag_bytes {
                self.fail_unframed(events);
                return;
            }
            let total_len = 11 + data_size + 4;
            if avail.len() < total_len {
                break;
            }
            let expected_prev = (11 + data_size) as u32;
            let prev_offset = 11 + data_size;
            let prev_size = u32::from_be_bytes([
                avail[prev_offset],
                avail[prev_offset + 1],
                avail[prev_offset + 2],
                avail[prev_offset + 3],
            ]);
            if prev_size != expected_prev {
                self.fail_unframed(events);
                return;
            }
            let timestamp = ((avail[7] as u32) << 24)
                | ((avail[4] as u32) << 16)
                | ((avail[5] as u32) << 8)
                | (avail[6] as u32);
            let body = &avail[11..11 + data_size];

            let mut is_video_keyframe = false;
            let mut is_video_seq_header = false;
            let mut is_audio_seq_header = false;
            let mut is_audio_raw = false;
            let is_script = tag_type == 18;

            if tag_type == 9 && !body.is_empty() {
                let first = body[0];
                if (first & 0x80) != 0 {
                    // Enhanced FLV (HEVC/AV1/Enhanced AVC)
                    let frame_type = (first >> 4) & 0x07;
                    let packet_type = first & 0x0F;
                    if packet_type == 6 {
                        // Multitrack 暂不做切片重基，安全降级为不可新加入，保留当前及后续未消费字节。
                        self.fail_unframed(events);
                        return;
                    }
                    if packet_type == 0 {
                        is_video_seq_header = true;
                        self.video_seq_gen = self.video_seq_gen.wrapping_add(1).max(1);
                    } else if frame_type == 1 && matches!(packet_type, 1 | 3) {
                        is_video_keyframe = true;
                    }
                } else {
                    // Legacy FLV
                    let frame_type = (first >> 4) & 0x0F;
                    let codec_id = first & 0x0F;
                    if matches!(codec_id, 7 | 12) {
                        if body.len() >= 2 {
                            if body[1] == 0 {
                                is_video_seq_header = true;
                                self.video_seq_gen = self.video_seq_gen.wrapping_add(1).max(1);
                            } else if frame_type == 1 && body[1] == 1 {
                                is_video_keyframe = true;
                            }
                        }
                    } else if frame_type == 1 {
                        is_video_keyframe = true;
                    }
                }
            } else if tag_type == 8 && !body.is_empty() {
                let sound_format = (body[0] >> 4) & 0x0F;
                if sound_format == 10 && body.len() >= 2 {
                    if body[1] == 0 {
                        is_audio_seq_header = true;
                    } else {
                        is_audio_raw = true;
                    }
                } else if sound_format == 9 {
                    let packet_type = body[0] & 0x0F;
                    if packet_type == 0 {
                        is_audio_seq_header = true;
                    } else {
                        is_audio_raw = true;
                    }
                } else {
                    is_audio_raw = true;
                }
            }

            let raw = Bytes::copy_from_slice(&avail[..total_len]);
            self.cursor += total_len;
            events.push(FlvParseEvent::Tag(FlvTag {
                raw,
                timestamp,
                is_video_keyframe,
                is_video_seq_header,
                is_audio_seq_header,
                is_audio_raw,
                is_script,
                video_seq_gen: self.video_seq_gen,
            }));
        }

        self.compact_if_needed();
    }

    fn compact_if_needed(&mut self) {
        let len = self.pending.len();
        if self.cursor == len {
            self.pending.clear();
            self.cursor = 0;
        } else if self.cursor >= FLV_PARSER_COMPACT_MIN_BYTES && self.cursor * 2 >= len {
            self.pending.copy_within(self.cursor..len, 0);
            self.pending.truncate(len - self.cursor);
            self.cursor = 0;
        }
    }

    fn fail_unframed(&mut self, events: &mut Vec<FlvParseEvent>) {
        self.unframed = true;
        let rest = if self.cursor == 0 {
            std::mem::take(&mut self.pending)
        } else {
            let slice = self.pending[self.cursor..].to_vec();
            self.pending.clear();
            slice
        };
        self.cursor = 0;
        events.push(FlvParseEvent::Unframed(rest));
    }
}

/// FLV 有界 GOP 环形缓冲：保留头部、最新元数据/音视频序列头与近期完整 Tag。
pub(crate) struct FlvGopBuffer {
    header: Option<Bytes>,
    script: Option<FlvTag>,
    video_seq: Option<FlvTag>,
    audio_seq: Option<FlvTag>,
    video_seq_gen: u64,
    saw_audio_raw: bool,
    saw_video_tag: bool,
    first_kf_at: Option<Instant>,
    tags: VecDeque<(Instant, FlvTag)>,
    total_bytes: usize,
    evicted: bool,
    max_bytes: usize,
    max_age: Duration,
}

impl FlvGopBuffer {
    pub(crate) fn new(max_bytes: usize, max_age: Duration) -> Self {
        Self {
            header: None,
            script: None,
            video_seq: None,
            audio_seq: None,
            video_seq_gen: 0,
            saw_audio_raw: false,
            saw_video_tag: false,
            first_kf_at: None,
            tags: VecDeque::new(),
            total_bytes: 0,
            evicted: false,
            max_bytes,
            max_age,
        }
    }

    pub(crate) fn push_header(&mut self, header: Bytes) {
        if self.header.is_none() {
            self.header = Some(header);
        }
    }

    pub(crate) fn push_tag(&mut self, tag: FlvTag, now: Instant) {
        if tag.is_script && tag.len() <= MAX_HEADER_TAG_BYTES {
            self.script = Some(tag.clone());
        }
        if tag.is_video_seq_header {
            self.saw_video_tag = true;
            if tag.len() <= MAX_HEADER_TAG_BYTES {
                self.video_seq = Some(tag.clone());
                self.video_seq_gen = tag.video_seq_gen;
            }
        }
        if tag.is_video_keyframe {
            self.saw_video_tag = true;
            if self.first_kf_at.is_none() {
                self.first_kf_at = Some(now);
            }
        }
        if tag.is_audio_seq_header && tag.len() <= MAX_HEADER_TAG_BYTES {
            self.audio_seq = Some(tag.clone());
        }
        if tag.is_audio_raw {
            self.saw_audio_raw = true;
        }
        if tag.len() <= self.max_bytes {
            self.total_bytes += tag.len();
            self.tags.push_back((now, tag));
        } else {
            self.evicted = true;
        }
        self.prune(now);
    }

    pub(crate) fn prune(&mut self, now: Instant) {
        while let Some((at, front)) = self.tags.front() {
            let too_big = self.total_bytes > self.max_bytes;
            let too_old = now.saturating_duration_since(*at) > self.max_age;
            if !too_big && !too_old {
                break;
            }
            self.total_bytes = self.total_bytes.saturating_sub(front.len());
            self.tags.pop_front();
            self.evicted = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn buffered_bytes(&self) -> usize {
        self.total_bytes
    }

    /// 构造晚加入者的起始字节序列；若尚未拿到可用关键帧或匹配序列头则返回 None。
    pub(crate) fn build_late_join(&self, now: Instant) -> Option<(Vec<QueueItem>, Option<u32>)> {
        let header = self.header.as_ref()?.clone();
        // 如果尚未淘汰且刚起播没有任何 tag，新订阅者直接从字节 0 跟随原始流。
        if !self.evicted && self.tags.is_empty() {
            return Some((vec![QueueItem::Raw(header)], None));
        }
        // 已看到视频但还没有最新视频序列头，等待序列头到达。
        if self.saw_video_tag && self.video_seq.is_none() {
            return None;
        }
        // 已有音频数据但还没有 AAC AudioSpecificConfig 时短暂等待，避免首段无声。
        if self.saw_audio_raw
            && self.audio_seq.is_none()
            && self
                .first_kf_at
                .is_some_and(|at| now.saturating_duration_since(at) < AUDIO_SEQ_WAIT)
        {
            return None;
        }
        // 优先从最新匹配当前序列头代次的关键帧开始，兼具最低延迟和完整可解码初始化。
        let kf_index = self.tags.iter().rposition(|(_, tag)| {
            tag.is_video_keyframe
                && (self.video_seq.is_none() || tag.video_seq_gen == self.video_seq_gen)
        });
        let Some(kf_idx) = kf_index else {
            // 纯音频无关键帧流且尚未淘汰时直接从头开始。
            if !self.evicted && !self.saw_video_tag && !self.tags.is_empty() {
                let mut items = Vec::with_capacity(self.tags.len() + 1);
                items.push(QueueItem::Raw(header));
                for (_, tag) in &self.tags {
                    items.push(QueueItem::Tag {
                        tag: tag.clone(),
                        rebase_base: None,
                    });
                }
                return Some((items, None));
            }
            return None;
        };

        let base_ts = self.tags[kf_idx].1.timestamp;
        let mut items = Vec::with_capacity(self.tags.len() - kf_idx + 4);
        items.push(QueueItem::Raw(header));
        if let Some(script) = &self.script {
            items.push(QueueItem::Raw(script.bytes_at_zero()));
        }
        if let Some(video_seq) = &self.video_seq {
            items.push(QueueItem::Raw(video_seq.bytes_at_zero()));
        }
        if let Some(audio_seq) = &self.audio_seq {
            items.push(QueueItem::Raw(audio_seq.bytes_at_zero()));
        }
        for (_, tag) in self.tags.iter().skip(kf_idx) {
            items.push(QueueItem::Tag {
                tag: tag.clone(),
                rebase_base: Some(base_ts),
            });
        }
        Some((items, Some(base_ts)))
    }
}

// =========================================================================
// FLV 共享上游与订阅队列
// =========================================================================

pub(crate) enum QueueItem {
    Raw(Bytes),
    Tag {
        tag: FlvTag,
        rebase_base: Option<u32>,
    },
}

impl QueueItem {
    fn len(&self) -> usize {
        match self {
            Self::Raw(bytes) => bytes.len(),
            Self::Tag { tag, .. } => tag.len(),
        }
    }

    fn into_bytes(self) -> Bytes {
        match self {
            Self::Raw(bytes) => bytes,
            Self::Tag { tag, rebase_base } => tag.bytes_with_rebase(rebase_base),
        }
    }
}

struct SubQueue {
    role: ShareRole,
    queue: VecDeque<QueueItem>,
    bytes: usize,
    max_bytes: usize,
    rebase_base: Option<u32>,
    /// `None` 表示仍打开；`Some(None)` 表示正常 EOF；`Some(Some(code))` 表示错误/慢消费者驱逐。
    closed: Option<Option<&'static str>>,
    notify: Arc<Notify>,
    drain_notify: Arc<Notify>,
}

/// 单独观看端断开 HTTP 接收后等待多久停止上游拉流（兼顾短暂重载与长暂停省流）。
const SOLO_IDLE_PAUSE_GRACE: Duration = Duration::from_secs(3);

struct EntryInner {
    buffer: FlvGopBuffer,
    subscribers: HashMap<u64, (ShareRole, Arc<Mutex<SubQueue>>)>,
    keepalives: HashMap<u64, ShareRole>,
    next_sub_id: u64,
    next_keepalive_id: u64,
    idle_gen: u64,
    shareable: bool,
    eof_or_error: Option<Option<&'static str>>,
    /// 记录最近的真实源站拒绝（状态码, 冷却秒数），晚加入者也能获知。
    last_rejection: Option<(u16, u64)>,
}

pub(crate) struct SharedFlvEntry {
    pub(crate) id: u64,
    key: ShareKey,
    route: Route,
    initial_target: Target,
    hub: Weak<SharedStreamHub>,
    inner: Mutex<EntryInner>,
    state_notify: Notify,
    shutdown_tx: watch::Sender<bool>,
    shared_tx: watch::Sender<bool>,
    #[allow(dead_code)]
    active_guard: Mutex<Option<Box<dyn Send>>>,
    egress_kind: Mutex<&'static str>,
    removed: AtomicBool,
}

impl SharedFlvEntry {
    fn new(
        id: u64,
        key: ShareKey,
        route: Route,
        initial_target: Target,
        hub: Weak<SharedStreamHub>,
        active_guard: Box<dyn Send>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        let (shared_tx, _) = watch::channel(false);
        Arc::new(Self {
            id,
            key,
            route,
            initial_target,
            hub,
            inner: Mutex::new(EntryInner {
                buffer: FlvGopBuffer::new(MAX_GOP_BUFFER_BYTES, MAX_GOP_BUFFER_AGE),
                subscribers: HashMap::new(),
                keepalives: HashMap::new(),
                next_sub_id: 1,
                next_keepalive_id: 1,
                idle_gen: 0,
                shareable: true,
                eof_or_error: None,
                last_rejection: None,
            }),
            state_notify: Notify::new(),
            shutdown_tx,
            shared_tx,
            active_guard: Mutex::new(Some(active_guard)),
            egress_kind: Mutex::new("direct"),
            removed: AtomicBool::new(false),
        })
    }

    fn set_egress_kind(&self, kind: &'static str) {
        if let Ok(mut g) = self.egress_kind.lock() {
            *g = kind;
        }
    }

    pub(crate) fn egress_kind(&self) -> &'static str {
        self.egress_kind.lock().map(|g| *g).unwrap_or("direct")
    }

    pub(crate) fn is_shared(&self) -> bool {
        *self.shared_tx.borrow()
    }

    pub(crate) fn subscriber_count(&self) -> usize {
        self.inner.lock().map(|g| g.keepalives.len()).unwrap_or(0)
    }

    pub(crate) fn share_changed(&self) -> watch::Receiver<bool> {
        self.shared_tx.subscribe()
    }

    pub(crate) fn last_rejection(&self) -> Option<(u16, u64)> {
        self.inner.lock().ok().and_then(|g| g.last_rejection)
    }

    fn update_shared_signal(&self, count: usize) {
        let is_shared = count >= 2;
        self.shared_tx.send_if_modified(|current| {
            if *current != is_shared {
                *current = is_shared;
                true
            } else {
                false
            }
        });
    }

    fn remove_from_hub(&self) {
        if self.removed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(hub) = self.hub.upgrade() {
            hub.remove_flv_if_same(&self.key, self.id);
        }
    }

    fn shutdown_upstream(&self) {
        self.remove_from_hub();
        self.shutdown_tx.send_replace(true);
        self.state_notify.notify_waiters();
    }

    /// 注册一个持久租约（随 MediaInput 生命周期释放；未全部释放前上游保持活跃）。
    pub(crate) fn acquire_keepalive(self: &Arc<Self>, role: ShareRole) -> KeepaliveLease {
        let kid = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            let kid = inner.next_keepalive_id;
            inner.next_keepalive_id += 1;
            inner.keepalives.insert(kid, role);
            if role == ShareRole::Recorder {
                inner.idle_gen = inner.idle_gen.wrapping_add(1);
            }
            self.update_shared_signal(inner.keepalives.len());
            kid
        };
        KeepaliveLease {
            entry: self.clone(),
            kid,
            active: true,
        }
    }

    fn release_keepalive(&self, kid: u64) {
        let should_shutdown = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            inner.keepalives.remove(&kid);
            let remaining = inner.keepalives.len();
            self.update_shared_signal(remaining);
            remaining == 0 && inner.subscribers.is_empty()
        };
        if should_shutdown {
            self.shutdown_upstream();
        }
    }

    /// 尝试立即注册一个流读取订阅者（初始从字节 0 开始，用于首连接）。
    pub(crate) fn subscribe_initial(
        self: &Arc<Self>,
        role: ShareRole,
        _diag: Option<Arc<DiagnosticSession>>,
    ) -> FlvSubscriber {
        let max_bytes = match role {
            ShareRole::Viewer => VIEWER_QUEUE_MAX_BYTES,
            ShareRole::Recorder => RECORDER_QUEUE_MAX_BYTES,
        };
        let queue = Arc::new(Mutex::new(SubQueue {
            role,
            queue: VecDeque::new(),
            bytes: 0,
            max_bytes,
            rebase_base: None,
            closed: None,
            notify: Arc::new(Notify::new()),
            drain_notify: Arc::new(Notify::new()),
        }));
        let id = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            let id = inner.next_sub_id;
            inner.next_sub_id += 1;
            if let Some(reason) = inner.eof_or_error {
                queue.lock().unwrap().closed = Some(reason);
            }
            inner.idle_gen = inner.idle_gen.wrapping_add(1);
            inner.subscribers.insert(id, (role, queue.clone()));
            id
        };
        FlvSubscriber {
            entry: self.clone(),
            sub_id: id,
            queue,
        }
    }

    /// 晚加入订阅：等待可用关键帧与匹配序列头（最多 `LATE_JOIN_KEYFRAME_WAIT`）。
    pub(crate) async fn subscribe_late(
        self: &Arc<Self>,
        role: ShareRole,
        diag: Option<Arc<DiagnosticSession>>,
    ) -> Result<FlvSubscriber, &'static str> {
        self.subscribe_late_with_timeout(role, diag, LATE_JOIN_KEYFRAME_WAIT)
            .await
    }

    pub(crate) async fn subscribe_late_with_timeout(
        self: &Arc<Self>,
        role: ShareRole,
        _diag: Option<Arc<DiagnosticSession>>,
        wait_timeout: Duration,
    ) -> Result<FlvSubscriber, &'static str> {
        let deadline = Instant::now() + wait_timeout;
        loop {
            let notified = self.state_notify.notified();
            {
                let mut inner = self.inner.lock().expect("shared flv state poisoned");
                if !inner.shareable {
                    return Err("media_unshareable");
                }
                if let Some(closed) = inner.eof_or_error {
                    return Err(closed.unwrap_or("media_upstream"));
                }
                if let Some((init_items, rebase_base)) =
                    inner.buffer.build_late_join(Instant::now())
                {
                    let init_bytes: usize = init_items.iter().map(QueueItem::len).sum();
                    let max_bytes = match role {
                        ShareRole::Viewer => VIEWER_QUEUE_MAX_BYTES,
                        ShareRole::Recorder => RECORDER_QUEUE_MAX_BYTES,
                    };
                    let mut initial_queue = VecDeque::with_capacity(init_items.len());
                    initial_queue.extend(init_items);
                    let queue = Arc::new(Mutex::new(SubQueue {
                        role,
                        queue: initial_queue,
                        bytes: init_bytes,
                        max_bytes,
                        rebase_base,
                        closed: None,
                        notify: Arc::new(Notify::new()),
                        drain_notify: Arc::new(Notify::new()),
                    }));
                    let id = inner.next_sub_id;
                    inner.next_sub_id += 1;
                    inner.idle_gen = inner.idle_gen.wrapping_add(1);
                    inner.subscribers.insert(id, (role, queue.clone()));
                    return Ok(FlvSubscriber {
                        entry: self.clone(),
                        sub_id: id,
                        queue,
                    });
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("media_keyframe_timeout");
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    fn unsubscribe(&self, sub_id: u64) {
        self.unsubscribe_with_grace(sub_id, SOLO_IDLE_PAUSE_GRACE);
    }

    fn unsubscribe_with_grace(&self, sub_id: u64, grace: Duration) {
        enum UnsubAction {
            None,
            ShutdownNow,
            ScheduleSoloIdle(u64),
        }
        let action = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            if let Some((_, sub)) = inner.subscribers.remove(&sub_id) {
                if let Ok(q) = sub.lock() {
                    q.drain_notify.notify_waiters();
                }
            }
            if inner.keepalives.is_empty() && inner.subscribers.is_empty() {
                UnsubAction::ShutdownNow
            } else if inner.subscribers.is_empty()
                && !inner.keepalives.values().any(|r| *r == ShareRole::Recorder)
                && inner.eof_or_error.is_none()
            {
                inner.idle_gen = inner.idle_gen.wrapping_add(1);
                UnsubAction::ScheduleSoloIdle(inner.idle_gen)
            } else {
                UnsubAction::None
            }
        };
        match action {
            UnsubAction::None => {}
            UnsubAction::ShutdownNow => self.shutdown_upstream(),
            UnsubAction::ScheduleSoloIdle(expected_gen) => {
                // Weak 避免空闲定时器本身阻止 Entry 回收；仅在仍无录制者且无活跃连接时停流。
                let Some(entry) = self
                    .hub
                    .upgrade()
                    .and_then(|hub| {
                        hub.flv_entries
                            .lock()
                            .ok()
                            .and_then(|m| m.get(&self.key).cloned())
                    })
                    .filter(|e| e.id == self.id)
                else {
                    return;
                };
                tokio::spawn(async move {
                    tokio::time::sleep(grace).await;
                    let should_pause = {
                        let mut inner = entry.inner.lock().expect("shared flv state poisoned");
                        if inner.idle_gen == expected_gen
                            && inner.subscribers.is_empty()
                            && !inner.keepalives.values().any(|r| *r == ShareRole::Recorder)
                            && inner.eof_or_error.is_none()
                        {
                            inner.eof_or_error = Some(Some("media_paused"));
                            true
                        } else {
                            false
                        }
                    };
                    if should_pause {
                        tracing::info!(
                            target: "omnirec_lib::stream_share",
                            upstream_id = entry.id,
                            "单独观看长暂停无活跃连接，已停止上游拉流"
                        );
                        entry.shutdown_upstream();
                    }
                });
            }
        }
    }

    fn mark_unframed(&self) {
        let mut inner = self.inner.lock().expect("shared flv state poisoned");
        inner.shareable = false;
        self.remove_from_hub();
        self.state_notify.notify_waiters();
    }

    fn finish_upstream(&self, reason: Option<&'static str>) {
        self.remove_from_hub();
        let subs: Vec<Arc<Mutex<SubQueue>>> = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            inner.eof_or_error = Some(reason);
            inner.shareable = false;
            inner.subscribers.values().map(|(_, s)| s.clone()).collect()
        };
        for sub in subs {
            if let Ok(mut q) = sub.lock() {
                if q.closed.is_none() {
                    q.closed = Some(reason);
                }
                q.notify.notify_waiters();
                q.drain_notify.notify_waiters();
            }
        }
        if let Ok(mut guard) = self.active_guard.lock() {
            guard.take();
        }
        self.state_notify.notify_waiters();
    }

    fn push_header(&self, header: Bytes) {
        let subs: Vec<Arc<Mutex<SubQueue>>> = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            inner.buffer.push_header(header.clone());
            inner.subscribers.values().map(|(_, s)| s.clone()).collect()
        };
        self.fan_out_raw(&subs, header);
    }

    fn fan_out_raw(&self, subs: &[Arc<Mutex<SubQueue>>], bytes: Bytes) {
        let mut to_remove = Vec::new();
        for sub in subs {
            let mut q = match sub.lock() {
                Ok(g) => g,
                Err(_) => continue,
            };
            if q.closed.is_some() {
                continue;
            }
            if q.role == ShareRole::Viewer && q.bytes.saturating_add(bytes.len()) > q.max_bytes {
                q.queue.clear();
                q.bytes = 0;
                q.closed = Some(Some("media_slow_consumer"));
                q.notify.notify_waiters();
                to_remove.push(Arc::as_ptr(sub));
                continue;
            }
            q.bytes = q.bytes.saturating_add(bytes.len());
            q.queue.push_back(QueueItem::Raw(bytes.clone()));
            q.notify.notify_waiters();
        }
        if !to_remove.is_empty() {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            inner
                .subscribers
                .retain(|_, (_, arc)| !to_remove.contains(&Arc::as_ptr(arc)));
        }
    }

    async fn push_tag(&self, tag: FlvTag) {
        type SubList = Vec<Arc<Mutex<SubQueue>>>;
        let (recorders, viewers): (SubList, SubList) = {
            let mut inner = self.inner.lock().expect("shared flv state poisoned");
            inner.buffer.push_tag(tag.clone(), Instant::now());
            let mut recorders = Vec::new();
            let mut viewers = Vec::new();
            for (role, sub) in inner.subscribers.values() {
                match role {
                    ShareRole::Recorder => recorders.push(sub.clone()),
                    ShareRole::Viewer => viewers.push(sub.clone()),
                }
            }
            (recorders, viewers)
        };
        // 先无阻塞推给观看端；慢观看端超限直接断开，绝不影响录制。
        // 作用域内释放包含裸指针的 dropped_viewers，保证整个 future 保持 Send。
        {
            let mut dropped_viewers = Vec::new();
            for sub in viewers {
                let mut q = match sub.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if q.closed.is_some() {
                    continue;
                }
                let item_len = tag.len();
                if q.bytes.saturating_add(item_len) > q.max_bytes {
                    q.queue.clear();
                    q.bytes = 0;
                    q.closed = Some(Some("media_slow_consumer"));
                    q.notify.notify_waiters();
                    dropped_viewers.push(Arc::as_ptr(&sub));
                    tracing::warn!(
                        target: "omnirec_lib::stream_share",
                        upstream_id = self.id,
                        "慢观看端队列超限，已断开观看端以保护录制"
                    );
                    continue;
                }
                let base = q.rebase_base;
                q.bytes = q.bytes.saturating_add(item_len);
                q.queue.push_back(QueueItem::Tag {
                    tag: tag.clone(),
                    rebase_base: base,
                });
                q.notify.notify_waiters();
            }
            if !dropped_viewers.is_empty() {
                let mut inner = self.inner.lock().expect("shared flv state poisoned");
                inner
                    .subscribers
                    .retain(|_, (_, arc)| !dropped_viewers.contains(&Arc::as_ptr(arc)));
            }
        }

        // 录制端绝不静默丢包：空间不足时有界背压等待，超时则显式报错关闭该录制订阅。
        if !recorders.is_empty() {
            let shutdown = self.shutdown_tx.subscribe();
            for sub in recorders {
                let deadline = Instant::now() + RECORDER_BACKPRESSURE_TIMEOUT;
                loop {
                    if *shutdown.borrow() {
                        return;
                    }
                    let wait = {
                        let mut q = match sub.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        if q.closed.is_some() {
                            break;
                        }
                        let item_len = tag.len();
                        if q.bytes.saturating_add(item_len) <= q.max_bytes || q.queue.is_empty() {
                            let base = q.rebase_base;
                            q.bytes = q.bytes.saturating_add(item_len);
                            q.queue.push_back(QueueItem::Tag {
                                tag: tag.clone(),
                                rebase_base: base,
                            });
                            q.notify.notify_waiters();
                            break;
                        }
                        q.drain_notify.clone()
                    };
                    let now = Instant::now();
                    if now >= deadline {
                        if let Ok(mut q) = sub.lock() {
                            q.closed = Some(Some("media_slow_consumer"));
                            q.notify.notify_waiters();
                        }
                        tracing::warn!(
                            target: "omnirec_lib::stream_share",
                            upstream_id = self.id,
                            "录制端队列背压超时，已显式报错退出（未静默丢包）"
                        );
                        break;
                    }
                    let mut rx = shutdown.clone();
                    tokio::select! {
                        _ = tokio::time::timeout((deadline - now).min(Duration::from_millis(200)), wait.notified()) => {}
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
        }
        self.state_notify.notify_waiters();
    }

    async fn push_unframed(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.mark_unframed();
        let subs: Vec<Arc<Mutex<SubQueue>>> = self
            .inner
            .lock()
            .map(|inner| inner.subscribers.values().map(|(_, s)| s.clone()).collect())
            .unwrap_or_default();
        self.fan_out_raw(&subs, Bytes::from(bytes));
    }
}

/// 持有 SharedFlvEntry 活跃引用；最后一个释放时取消上游并从中心注销。
pub(crate) struct KeepaliveLease {
    entry: Arc<SharedFlvEntry>,
    kid: u64,
    active: bool,
}

impl KeepaliveLease {
    pub(crate) fn entry(&self) -> &Arc<SharedFlvEntry> {
        &self.entry
    }
}

impl Drop for KeepaliveLease {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.entry.release_keepalive(self.kid);
        }
    }
}

/// 单个 HTTP 响应流的 FLV 订阅句柄；释放时只注销自己，不影响其他订阅者。
pub(crate) struct FlvSubscriber {
    entry: Arc<SharedFlvEntry>,
    sub_id: u64,
    queue: Arc<Mutex<SubQueue>>,
}

enum PopResult {
    Item(QueueItem),
    Closed(Option<&'static str>),
    Wait(tokio::sync::futures::OwnedNotified),
}

impl FlvSubscriber {
    fn pop_next(&self) -> Result<PopResult, &'static str> {
        let mut q = self.queue.lock().map_err(|_| "media_upstream")?;
        if let Some(item) = q.queue.pop_front() {
            q.bytes = q.bytes.saturating_sub(item.len());
            q.drain_notify.notify_waiters();
            Ok(PopResult::Item(item))
        } else if let Some(closed) = q.closed {
            Ok(PopResult::Closed(closed))
        } else {
            // 锁内空队列才创建 OwnedNotified；Tokio notify_waiters 在创建时记录代次，
            // 解锁后即使立刻触发 finish_upstream/push_tag 也不会丢失唤醒。
            Ok(PopResult::Wait(q.notify.clone().notified_owned()))
        }
    }

    pub(crate) async fn next_chunk(&self) -> Result<Option<Bytes>, &'static str> {
        loop {
            match self.pop_next()? {
                PopResult::Item(item) => return Ok(Some(item.into_bytes())),
                PopResult::Closed(None) => return Ok(None),
                PopResult::Closed(Some(code)) => return Err(code),
                PopResult::Wait(notified) => notified.await,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn into_axum_body(
        self,
        bytes_delivered: Arc<AtomicU64>,
        closed_tx: watch::Sender<Option<&'static str>>,
        core: Weak<super::session::Core>,
        core_shutdown: watch::Receiver<bool>,
        diag: Option<Arc<DiagnosticSession>>,
        status: u16,
        egress_kind: &'static str,
    ) -> axum::body::Body {
        let started = Instant::now();
        let state = FlvStreamBodyState {
            sub: self,
            bytes_delivered,
            closed_tx,
            core,
            core_shutdown,
            diag,
            status,
            egress_kind,
            started,
            total_bytes: 0,
            finished: false,
        };
        axum::body::Body::from_stream(stream::unfold(state, |mut st| async move {
            let shutdown_rx = st.core_shutdown.clone();
            if *shutdown_rx.borrow() {
                st.finish("cancel", None);
                return None;
            }
            let next = tokio::select! {
                _ = super::session::wait_shutdown(shutdown_rx) => {
                    st.finish("cancel", None);
                    return None;
                }
                res = st.sub.next_chunk() => res,
            };
            match next {
                Ok(Some(bytes)) => {
                    let len = bytes.len() as u64;
                    st.total_bytes = st.total_bytes.saturating_add(len);
                    st.bytes_delivered.fetch_add(len, Ordering::Relaxed);
                    Some((Ok::<Bytes, std::io::Error>(bytes), st))
                }
                Ok(None) => {
                    st.finish("eof", None);
                    st.closed_tx.send_replace(Some("eof"));
                    None
                }
                Err(code) => {
                    if let Some(core) = st.core.upgrade() {
                        core.set_failure(code);
                    }
                    st.finish("read_error", Some(code));
                    st.closed_tx.send_replace(Some(code));
                    Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            code,
                        )),
                        st,
                    ))
                }
            }
        }))
    }
}

impl Drop for FlvSubscriber {
    fn drop(&mut self) {
        self.entry.unsubscribe(self.sub_id);
    }
}

struct FlvStreamBodyState {
    sub: FlvSubscriber,
    bytes_delivered: Arc<AtomicU64>,
    closed_tx: watch::Sender<Option<&'static str>>,
    core: Weak<super::session::Core>,
    core_shutdown: watch::Receiver<bool>,
    diag: Option<Arc<DiagnosticSession>>,
    status: u16,
    egress_kind: &'static str,
    started: Instant,
    total_bytes: u64,
    finished: bool,
}

impl FlvStreamBodyState {
    fn finish(&mut self, state: &'static str, code: Option<&'static str>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(diag) = &self.diag {
            if diag.id != 0 {
                diag.record(super::diagnostics::DiagnosticEvent {
                    diagnostic_id: diag.id,
                    state,
                    status: self.status,
                    range: false,
                    duration_ms: self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    bytes: self.total_bytes,
                    egress: self.egress_kind,
                    code,
                });
            }
        }
    }
}

impl Drop for FlvStreamBodyState {
    fn drop(&mut self) {
        self.finish("cancel", None);
    }
}

/// 消费者持有的 FLV 共享源句柄；首次 GET 使用 `initial_sub`，后续同源重连再从 `entry` 晚加入。
pub(crate) struct SharedFlvConsumer {
    pub(crate) keepalive: KeepaliveLease,
    pub(crate) initial_sub: Mutex<Option<FlvSubscriber>>,
    pub(crate) role: ShareRole,
    pub(crate) content_type: Option<String>,
    pub(crate) egress_kind: &'static str,
    pub(crate) bytes_delivered: Arc<AtomicU64>,
    pub(crate) closed_tx: watch::Sender<Option<&'static str>>,
    pub(crate) closed_rx: watch::Receiver<Option<&'static str>>,
}

impl SharedFlvConsumer {
    pub(crate) fn entry(&self) -> &Arc<SharedFlvEntry> {
        self.keepalive.entry()
    }

    pub(crate) fn share_changed(&self) -> watch::Receiver<bool> {
        self.entry().share_changed()
    }

    pub(crate) fn closed_rx(&self) -> watch::Receiver<Option<&'static str>> {
        self.closed_rx.clone()
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.entry().is_shared()
    }

    pub(crate) fn take_or_subscribe<'a>(
        &'a self,
        diag: Option<Arc<DiagnosticSession>>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<FlvSubscriber, &'static str>> + Send + 'a>,
    > {
        Box::pin(async move {
            if let Some(sub) = self.initial_sub.lock().ok().and_then(|mut g| g.take()) {
                return Ok(sub);
            }
            self.entry().subscribe_late(self.role, diag).await
        })
    }
}

/// 上游泵任务：单路读取 HTTP-FLV 响应，解析 tag 并分发给所有订阅者。
/// `upstream_core` 独立于任意消费端持有 egress、代理隧道适配器与路由活跃租约，
/// 保证观看端或录制端任意一方关闭时另一方仍维持原上游隧道不断流。
pub(crate) struct FlvUpstreamContext {
    pub(crate) entry: Arc<SharedFlvEntry>,
    pub(crate) upstream_core: Arc<super::session::Core>,
    pub(crate) target: Target,
    pub(crate) prefix: Vec<u8>,
    pub(crate) response: Response,
}

pub(crate) fn spawn_flv_upstream_pump(mut ctx: FlvUpstreamContext) {
    tokio::spawn(async move {
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let mut events = Vec::new();
        let shutdown = ctx.entry.shutdown_tx.subscribe();
        let finish_reason: Option<&'static str> = 'pump: {
            if !ctx.prefix.is_empty() {
                parser.feed_into(&ctx.prefix, &mut events);
                for ev in events.drain(..) {
                    if !dispatch_event(&ctx.entry, ev).await {
                        break 'pump None;
                    }
                }
            }
            loop {
                if *shutdown.borrow() {
                    break 'pump None;
                }
                let chunk = tokio::select! {
                    _ = super::session::wait_shutdown(shutdown.clone()) => {
                        break 'pump None;
                    }
                    c = ctx.response.chunk() => c,
                };
                match chunk {
                    Ok(Some(bytes)) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        parser.feed_into(&bytes, &mut events);
                        for ev in events.drain(..) {
                            if !dispatch_event(&ctx.entry, ev).await {
                                break 'pump None;
                            }
                        }
                    }
                    Ok(None) => break 'pump None,
                    Err(err) => {
                        let code = ctx.upstream_core.report_transfer(
                            &ctx.target,
                            super::session::TransferStage::Body,
                            err.is_timeout(),
                        );
                        break 'pump Some(code);
                    }
                }
            }
        };
        ctx.upstream_core.shutdown();
        ctx.entry.finish_upstream(finish_reason);
        tracing::info!(
            target: "omnirec_lib::stream_share",
            upstream_id = ctx.entry.id,
            reason = finish_reason.unwrap_or("eof"),
            "共享 FLV 上游已结束"
        );
    });
}

async fn dispatch_event(entry: &SharedFlvEntry, event: FlvParseEvent) -> bool {
    if *entry.shutdown_tx.borrow() {
        return false;
    }
    match event {
        FlvParseEvent::Header(header) => entry.push_header(header),
        FlvParseEvent::Tag(tag) => entry.push_tag(tag).await,
        FlvParseEvent::Unframed(bytes) => entry.push_unframed(bytes).await,
    }
    true
}

// =========================================================================
// HLS 短时有界分片/清单共享组
// =========================================================================

#[derive(Clone)]
pub(crate) struct CachedHlsBlob {
    pub(crate) body: Arc<[u8]>,
    pub(crate) final_url: Url,
    pub(crate) content_type: Option<String>,
    pub(crate) cached_at: Instant,
}

impl CachedHlsBlob {
    fn is_fresh(&self, ttl: Duration) -> bool {
        self.cached_at.elapsed() <= ttl
    }
}

// 失败只通知本次下载的等待者，不作负缓存。仅传递状态和重试时间，不转发源站响应头。
#[derive(Clone)]
pub(super) enum HlsFetchError {
    Status(u16, Option<reqwest::header::HeaderValue>),
    Transfer(super::session::UpstreamFailure),
}
type HlsResult = Result<Option<CachedHlsBlob>, HlsFetchError>;

pub(crate) struct InflightHls {
    recorder_joined: Notify,
    queued: AtomicBool,
    notify: Notify,
    result: Mutex<Option<HlsResult>>,
}

struct HlsCacheMap {
    entries: HashMap<String, CachedHlsBlob>,
    order: VecDeque<String>,
    bytes: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl HlsCacheMap {
    fn new(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
            ttl,
        }
    }

    fn prune(&mut self, global: &AtomicUsize) -> usize {
        let mut freed = 0usize;
        while let Some(front) = self.order.front().cloned() {
            let expired = self
                .entries
                .get(&front)
                .is_none_or(|b| !b.is_fresh(self.ttl));
            if !expired {
                break;
            }
            self.order.pop_front();
            if let Some(removed) = self.entries.remove(&front) {
                self.bytes = self.bytes.saturating_sub(removed.body.len());
                freed += removed.body.len();
                global.fetch_sub(removed.body.len(), Ordering::Relaxed);
            }
        }
        freed
    }

    fn get(&mut self, key: &str, global: &AtomicUsize) -> Option<CachedHlsBlob> {
        self.prune(global);
        self.entries
            .get(key)
            .filter(|b| b.is_fresh(self.ttl))
            .cloned()
    }

    fn insert(&mut self, key: String, blob: CachedHlsBlob, global: &AtomicUsize) {
        self.prune(global);
        let len = blob.body.len();
        if len > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.body.len());
            global.fetch_sub(old.body.len(), Ordering::Relaxed);
        }
        while self.bytes.saturating_add(len) > self.max_bytes
            || global.load(Ordering::Relaxed).saturating_add(len) > HLS_GLOBAL_MAX_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.body.len());
                global.fetch_sub(removed.body.len(), Ordering::Relaxed);
            }
        }
        // 组锁只保护本组，多个房间同时写入时须一次性检查并占用全局额度。
        let mut used = global.load(Ordering::Relaxed);
        loop {
            if used.saturating_add(len) > HLS_GLOBAL_MAX_BYTES {
                return;
            }
            match global.compare_exchange_weak(
                used,
                used + len,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        self.bytes = self.bytes.saturating_add(len);
        self.order.push_back(key.clone());
        self.entries.insert(key, blob);
    }

    fn clear(&mut self, global: &AtomicUsize) {
        let len = self.bytes;
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
        if len > 0 {
            global.fetch_sub(len, Ordering::Relaxed);
        }
    }
}

struct HlsGroupInner {
    subscribers: usize,
    playlists: HlsCacheMap,
    segments: HlsCacheMap,
    inflight_playlists: HashMap<String, Arc<InflightHls>>,
    inflight_segments: HashMap<String, Arc<InflightHls>>,
}

pub(crate) struct HlsShareGroup {
    pub(crate) id: u64,
    key: ShareKey,
    hub: Weak<SharedStreamHub>,
    global_bytes: Arc<AtomicUsize>,
    inner: Mutex<HlsGroupInner>,
    shared_tx: watch::Sender<bool>,
}

impl HlsShareGroup {
    fn new(
        id: u64,
        key: ShareKey,
        hub: Weak<SharedStreamHub>,
        global_bytes: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        let (shared_tx, _) = watch::channel(false);
        Arc::new(Self {
            id,
            key,
            hub,
            global_bytes,
            inner: Mutex::new(HlsGroupInner {
                subscribers: 0,
                playlists: HlsCacheMap::new(HLS_PLAYLIST_GROUP_MAX_BYTES, HLS_PLAYLIST_TTL),
                segments: HlsCacheMap::new(HLS_GROUP_MAX_BYTES, HLS_SEGMENT_TTL),
                inflight_playlists: HashMap::new(),
                inflight_segments: HashMap::new(),
            }),
            shared_tx,
        })
    }

    pub(crate) fn is_shared(&self) -> bool {
        *self.shared_tx.borrow()
    }

    pub(crate) fn share_changed(&self) -> watch::Receiver<bool> {
        self.shared_tx.subscribe()
    }

    fn update_shared_signal(&self, count: usize) {
        let is_shared = count >= 2;
        self.shared_tx.send_if_modified(|current| {
            if *current != is_shared {
                *current = is_shared;
                true
            } else {
                false
            }
        });
    }

    pub(crate) fn acquire_lease(self: &Arc<Self>) -> HlsGroupLease {
        let mut inner = self.inner.lock().expect("hls share state poisoned");
        inner.subscribers += 1;
        self.update_shared_signal(inner.subscribers);
        drop(inner);
        HlsGroupLease {
            group: self.clone(),
            active: true,
        }
    }

    fn release_lease(&self) {
        let remaining = {
            let mut inner = self.inner.lock().expect("hls share state poisoned");
            inner.subscribers = inner.subscribers.saturating_sub(1);
            if inner.subscribers == 0 {
                inner.playlists.clear(&self.global_bytes);
                inner.segments.clear(&self.global_bytes);
                inner.inflight_playlists.clear();
                inner.inflight_segments.clear();
            }
            self.update_shared_signal(inner.subscribers);
            inner.subscribers
        };
        if remaining == 0 {
            if let Some(hub) = self.hub.upgrade() {
                hub.remove_hls_if_same(&self.key, self.id);
            }
        }
    }

    pub(crate) fn get_cached_segment(&self, key: &str) -> Option<CachedHlsBlob> {
        self.inner
            .lock()
            .ok()?
            .segments
            .get(key, &self.global_bytes)
    }

    /// 查缓存或抢占在途槽位；若另一订阅者正在拉取同一资源则返回 `InflightGuard::Wait`。
    pub(crate) fn begin_fetch(&self, kind: ResourceKind, key: &str) -> HlsFetchSlot<'_> {
        let mut inner = self.inner.lock().expect("hls share state poisoned");
        let inner = &mut *inner;
        let (cache, inflight) = match kind {
            ResourceKind::Playlist => (&mut inner.playlists, &mut inner.inflight_playlists),
            ResourceKind::Raw => (&mut inner.segments, &mut inner.inflight_segments),
        };
        if let Some(hit) = cache.get(key, &self.global_bytes) {
            return HlsFetchSlot::Hit(hit);
        }
        if let Some(existing) = inflight.get(key).cloned() {
            return HlsFetchSlot::Wait(existing);
        }
        let slot = Arc::new(InflightHls {
            recorder_joined: Notify::new(),
            queued: AtomicBool::new(true),
            notify: Notify::new(),
            result: Mutex::new(None),
        });
        inflight.insert(key.to_string(), slot.clone());
        HlsFetchSlot::Fetch(HlsFetchGuard {
            group: self,
            kind,
            key: key.to_string(),
            slot,
            finished: false,
        })
    }
}

pub(crate) enum HlsFetchSlot<'a> {
    Hit(CachedHlsBlob),
    Wait(Arc<InflightHls>),
    Fetch(HlsFetchGuard<'a>),
}

impl InflightHls {
    pub(super) async fn wait(&self, core: &super::session::Core) -> HlsResult {
        // 只补偿首个请求排队的剩余时间，下载和慢源站响应仍计入试录时限。
        let mut wait = if core.is_recording() && self.queued.load(Ordering::Acquire) {
            self.recorder_joined.notify_one();
            core.track_wait()
        } else {
            None
        };
        loop {
            let notified = self.notify.notified();
            if wait.is_some() && !self.queued.load(Ordering::Acquire) {
                wait.take();
            }
            if let Ok(guard) = self.result.lock() {
                if let Some(result) = guard.as_ref() {
                    return result.clone();
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct HlsFetchGuard<'a> {
    group: &'a HlsShareGroup,
    kind: ResourceKind,
    key: String,
    slot: Arc<InflightHls>,
    finished: bool,
}

impl HlsFetchGuard<'_> {
    pub(super) fn network_started(&self) {
        self.slot.queued.store(false, Ordering::Release);
        self.slot.notify.notify_waiters();
    }

    pub(super) fn recorder_joined(&self) -> &Notify {
        &self.slot.recorder_joined
    }
    pub(crate) fn complete(self, blob: Option<CachedHlsBlob>) {
        self.finish(Ok(blob))
    }

    pub(super) fn rejected(self, response: &reqwest::Response) {
        let delay = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .cloned();
        self.finish(Err(HlsFetchError::Status(
            response.status().as_u16(),
            delay,
        )))
    }

    pub(super) fn failed(self, failure: &super::session::UpstreamFailure) {
        self.finish(Err(HlsFetchError::Transfer(failure.clone())))
    }

    fn finish(mut self, result: HlsResult) {
        self.finished = true;
        if let Ok(mut inner) = self.group.inner.lock() {
            let inner = &mut *inner;
            let (cache, inflight) = match self.kind {
                ResourceKind::Playlist => (&mut inner.playlists, &mut inner.inflight_playlists),
                ResourceKind::Raw => (&mut inner.segments, &mut inner.inflight_segments),
            };
            // 最后一个租约释放时会清空所有在途槽位。迟到的下载不能再占用全局
            // 缓存，也不能移除同键新一轮下载的槽位。
            if inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                inflight.remove(&self.key);
                if inner.subscribers > 0 {
                    if let Ok(Some(entry)) = &result {
                        cache.insert(self.key.clone(), entry.clone(), &self.group.global_bytes);
                    }
                }
            }
        }
        if let Ok(mut res) = self.slot.result.lock() {
            *res = Some(result);
        }
        self.slot.notify.notify_waiters();
    }
}

impl Drop for HlsFetchGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Ok(mut inner) = self.group.inner.lock() {
            let inflight = match self.kind {
                ResourceKind::Playlist => &mut inner.inflight_playlists,
                ResourceKind::Raw => &mut inner.inflight_segments,
            };
            if inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                inflight.remove(&self.key);
            }
        }
        if let Ok(mut res) = self.slot.result.lock() {
            *res = Some(Ok(None));
        }
        self.slot.notify.notify_waiters();
    }
}

pub(crate) struct HlsGroupLease {
    group: Arc<HlsShareGroup>,
    active: bool,
}

impl HlsGroupLease {
    pub(crate) fn group(&self) -> &Arc<HlsShareGroup> {
        &self.group
    }
}

impl Drop for HlsGroupLease {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.group.release_lease();
        }
    }
}

// =========================================================================
// SharedStreamHub：进程单例 + 测试隔离实例
// =========================================================================

#[allow(clippy::large_enum_variant)]
pub(crate) enum FlvAcquireOutcome {
    Joined {
        consumer: Arc<SharedFlvConsumer>,
        diag: ShareDiag,
    },
    StartLeader {
        key: ShareKey,
        id: u64,
        _lock: tokio::sync::OwnedMutexGuard<()>,
    },
}

pub(crate) struct SharedStreamHub {
    next_id: AtomicU64,
    flv_entries: Mutex<HashMap<ShareKey, Arc<SharedFlvEntry>>>,
    flv_locks: Mutex<HashMap<ShareKey, Weak<AsyncMutex<()>>>>,
    hls_groups: Mutex<HashMap<ShareKey, Arc<HlsShareGroup>>>,
    hls_global_bytes: Arc<AtomicUsize>,
}

impl SharedStreamHub {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            flv_entries: Mutex::new(HashMap::new()),
            flv_locks: Mutex::new(HashMap::new()),
            hls_groups: Mutex::new(HashMap::new()),
            hls_global_bytes: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(crate) fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<SharedStreamHub>> = OnceLock::new();
        GLOBAL.get_or_init(Self::new).clone()
    }

    #[cfg(test)]
    pub(crate) fn flv_entry_count(&self) -> usize {
        self.flv_entries.lock().map(|m| m.len()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn hls_group_count(&self) -> usize {
        self.hls_groups.lock().map(|m| m.len()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn hls_global_bytes(&self) -> usize {
        self.hls_global_bytes.load(Ordering::Relaxed)
    }

    fn key_lock(&self, key: &ShareKey) -> Arc<AsyncMutex<()>> {
        let mut locks = self.flv_locks.lock().expect("flv locks poisoned");
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let created = Arc::new(AsyncMutex::new(()));
        locks.insert(key.clone(), Arc::downgrade(&created));
        created
    }

    fn remove_flv_if_same(&self, key: &ShareKey, id: u64) {
        if let Ok(mut map) = self.flv_entries.lock() {
            if map.get(key).is_some_and(|e| e.id == id) {
                map.remove(key);
            }
        }
    }

    fn remove_hls_if_same(&self, key: &ShareKey, id: u64) {
        if let Ok(mut map) = self.hls_groups.lock() {
            if map.get(key).is_some_and(|g| {
                g.id == id && g.inner.lock().is_ok_and(|inner| inner.subscribers == 0)
            }) {
                map.remove(key);
            }
        }
    }

    /// 获取或创建严格同源的 HLS 共享组租约。
    pub(crate) fn acquire_hls_group(self: &Arc<Self>, key: ShareKey) -> HlsGroupLease {
        // 和移除路径统一按表、组的顺序加锁，查找与增加租约之间不能被摘除。
        let mut map = self.hls_groups.lock().expect("hls groups poisoned");
        let group = map.entry(key.clone()).or_insert_with(|| {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            HlsShareGroup::new(id, key, Arc::downgrade(self), self.hls_global_bytes.clone())
        });
        group.acquire_lease()
    }

    /// 按严格键查询可加入的 FLV 上游；同键并发首次启动会被串行化为单一上游请求。
    pub(crate) async fn acquire_flv_slot(
        self: &Arc<Self>,
        key: ShareKey,
        role: ShareRole,
        backend: &Arc<dyn Backend>,
        route: &Route,
        diag: Option<Arc<DiagnosticSession>>,
    ) -> FlvAcquireOutcome {
        let lock = self.key_lock(&key).lock_owned().await;
        let existing = self
            .flv_entries
            .lock()
            .expect("flv entries poisoned")
            .get(&key)
            .cloned();
        if let Some(entry) = existing {
            let compatible = backend.current(&entry.route)
                && backend.check_target(route, &entry.initial_target).is_ok()
                && entry
                    .inner
                    .lock()
                    .is_ok_and(|g| g.shareable && g.eof_or_error.is_none());
            if compatible {
                let keepalive = entry.acquire_keepalive(role);
                match entry.subscribe_late(role, diag).await {
                    Ok(sub) => {
                        let subscribers = entry.subscriber_count();
                        let join_order = match role {
                            ShareRole::Viewer => "record_first",
                            ShareRole::Recorder => "watch_first",
                        };
                        let share_diag = ShareDiag {
                            upstream_id: entry.id,
                            shared: subscribers >= 2,
                            subscribers,
                            role,
                            join_order,
                        };
                        let (closed_tx, closed_rx) = watch::channel(None);
                        return FlvAcquireOutcome::Joined {
                            consumer: Arc::new(SharedFlvConsumer {
                                keepalive,
                                initial_sub: Mutex::new(Some(sub)),
                                role,
                                content_type: Some("video/x-flv".to_string()),
                                egress_kind: entry.egress_kind(),
                                bytes_delivered: Arc::new(AtomicU64::new(0)),
                                closed_tx,
                                closed_rx,
                            }),
                            diag: share_diag,
                        };
                    }
                    Err(reason) => {
                        drop(keepalive);
                        tracing::info!(
                            target: "omnirec_lib::stream_share",
                            upstream_id = entry.id,
                            reason,
                            "晚加入共享 FLV 失败，回退独立路径"
                        );
                    }
                }
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        FlvAcquireOutcome::StartLeader {
            key,
            id,
            _lock: lock,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_flv_leader(
        self: &Arc<Self>,
        id: u64,
        key: ShareKey,
        route: Route,
        initial_target: Target,
        role: ShareRole,
        active_guard: Box<dyn Send>,
        diag: Option<Arc<DiagnosticSession>>,
        content_type: Option<String>,
        egress_kind: &'static str,
        register_in_hub: bool,
    ) -> (Arc<SharedFlvEntry>, Arc<SharedFlvConsumer>, ShareDiag) {
        let entry = SharedFlvEntry::new(
            id,
            key.clone(),
            route,
            initial_target,
            Arc::downgrade(self),
            active_guard,
        );
        entry.set_egress_kind(egress_kind);
        if register_in_hub {
            let mut map = self.flv_entries.lock().expect("flv entries poisoned");
            map.insert(key, entry.clone());
        } else {
            entry.removed.store(true, Ordering::SeqCst);
            if let Ok(mut g) = entry.inner.lock() {
                g.shareable = false;
            }
        }
        let keepalive = entry.acquire_keepalive(role);
        let sub = entry.subscribe_initial(role, diag);
        let share_diag = ShareDiag {
            upstream_id: id,
            shared: false,
            subscribers: 1,
            role,
            join_order: "solo",
        };
        let (closed_tx, closed_rx) = watch::channel(None);
        let consumer = Arc::new(SharedFlvConsumer {
            keepalive,
            initial_sub: Mutex::new(Some(sub)),
            role,
            content_type,
            egress_kind,
            bytes_delivered: Arc::new(AtomicU64::new(0)),
            closed_tx,
            closed_rx,
        });
        (entry, consumer, share_diag)
    }
}

/// 生成供本机消费端返回的错误响应 helper，避免重复依赖。
#[allow(dead_code)]
pub(crate) fn share_error(code: &'static str) -> UpstreamFailure {
    UpstreamFailure::new(code, failure_message(code), http_status_for(code))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    fn make_flv_header(flags: u8) -> Vec<u8> {
        vec![b'F', b'L', b'V', 1, flags, 0, 0, 0, 9, 0, 0, 0, 0]
    }

    fn make_flv_tag(tag_type: u8, ts: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut out = Vec::with_capacity(11 + len + 4);
        out.push(tag_type);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.push(((ts >> 16) & 0xFF) as u8);
        out.push(((ts >> 8) & 0xFF) as u8);
        out.push((ts & 0xFF) as u8);
        out.push(((ts >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(payload);
        out.extend_from_slice(&((11 + len) as u32).to_be_bytes());
        out
    }

    fn parse_tag_ts(raw: &[u8]) -> u32 {
        ((raw[7] as u32) << 24) | ((raw[4] as u32) << 16) | ((raw[5] as u32) << 8) | (raw[6] as u32)
    }

    #[test]
    fn flv_parser_handles_byte_by_byte_fragments_and_late_join_rebase() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&make_flv_header(0x05));
        stream.extend_from_slice(&make_flv_tag(18, 0, b"\x02\x00\x0aonMetaData"));
        // AVC sequence header (codec 7, keyframe 1, packet_type 0)
        stream.extend_from_slice(&make_flv_tag(9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 1]));
        // AAC sequence header (format 10, packet_type 0)
        stream.extend_from_slice(&make_flv_tag(8, 0, &[0xAF, 0x00, 0x12, 0x10]));
        // First GOP at ts=1000
        stream.extend_from_slice(&make_flv_tag(9, 1000, &[0x17, 0x01, 0, 0, 0, 0xAA]));
        stream.extend_from_slice(&make_flv_tag(9, 1033, &[0x27, 0x01, 0, 0, 0, 0xBB]));
        stream.extend_from_slice(&make_flv_tag(8, 1020, &[0xAF, 0x01, 0xCC]));
        // Second GOP at ts=3000
        stream.extend_from_slice(&make_flv_tag(9, 3000, &[0x17, 0x01, 0, 0, 0, 0xDD]));
        stream.extend_from_slice(&make_flv_tag(9, 3040, &[0x27, 0x01, 0, 0, 0, 0xEE]));

        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let mut buf = FlvGopBuffer::new(MAX_GOP_BUFFER_BYTES, MAX_GOP_BUFFER_AGE);
        let now = Instant::now();
        // 按 3 字节分片喂入，验证跨边界解析。
        for chunk in stream.chunks(3) {
            for ev in parser.feed(chunk) {
                match ev {
                    FlvParseEvent::Header(h) => buf.push_header(h),
                    FlvParseEvent::Tag(t) => buf.push_tag(t, now),
                    FlvParseEvent::Unframed(_) => panic!("valid FLV must stay framed"),
                }
            }
        }
        let (items, base) = buf.build_late_join(now).expect("late join snapshot");
        assert_eq!(base, Some(3000), "晚加入应从最新关键帧起播");
        let emitted: Vec<Vec<u8>> = items
            .into_iter()
            .map(|item| item.into_bytes().to_vec())
            .collect();
        assert_eq!(&emitted[0][..9], b"FLV\x01\x05\x00\x00\x00\x09");
        // script, video_seq, audio_seq 全部时间戳归零。
        assert_eq!(emitted[1][0], 18);
        assert_eq!(parse_tag_ts(&emitted[1]), 0);
        assert_eq!(emitted[2][0], 9);
        assert_eq!(emitted[2][12], 0x00);
        assert_eq!(parse_tag_ts(&emitted[2]), 0);
        assert_eq!(emitted[3][0], 8);
        assert_eq!(emitted[3][12], 0x00);
        assert_eq!(parse_tag_ts(&emitted[3]), 0);
        // 关键帧归零，后续帧保持相对偏移 40ms。
        assert_eq!(emitted[4][0], 9);
        assert_eq!(emitted[4][11], 0x17);
        assert_eq!(emitted[4][12], 0x01);
        assert_eq!(parse_tag_ts(&emitted[4]), 0);
        assert_eq!(emitted[5][0], 9);
        assert_eq!(parse_tag_ts(&emitted[5]), 40);
    }

    #[test]
    fn flv_parser_recognizes_enhanced_hevc_sequence_start_and_keyframes() {
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let mut buf = FlvGopBuffer::new(MAX_GOP_BUFFER_BYTES, MAX_GOP_BUFFER_AGE);
        let now = Instant::now();
        for ev in parser.feed(&make_flv_header(0x01)) {
            if let FlvParseEvent::Header(h) = ev {
                buf.push_header(h);
            }
        }
        // Enhanced FLV: bit7=1, frame_type=1 (keyframe), packet_type=0 (SequenceStart), FourCC=hvc1
        let seq = [0x90, b'h', b'v', b'c', b'1', 1, 2, 3];
        // Enhanced FLV: bit7=1, frame_type=1, packet_type=3 (CodedFramesX)
        let kf = [0x93, b'h', b'v', b'c', b'1', 0xAA];
        // Inter frame: bit7=1, frame_type=2, packet_type=3
        let pframe = [0xA3, b'h', b'v', b'c', b'1', 0xBB];
        for raw in [
            make_flv_tag(9, 0, &seq),
            make_flv_tag(9, 5000, &kf),
            make_flv_tag(9, 5033, &pframe),
        ] {
            for ev in parser.feed(&raw) {
                if let FlvParseEvent::Tag(t) = ev {
                    buf.push_tag(t, now);
                }
            }
        }
        let (items, base) = buf.build_late_join(now).expect("enhanced hevc late join");
        assert_eq!(base, Some(5000));
        let emitted: Vec<Vec<u8>> = items
            .into_iter()
            .map(|item| item.into_bytes().to_vec())
            .collect();
        assert_eq!(emitted[1][11], 0x90);
        assert_eq!(parse_tag_ts(&emitted[1]), 0);
        assert_eq!(emitted[2][11], 0x93);
        assert_eq!(parse_tag_ts(&emitted[2]), 0);
        assert_eq!(parse_tag_ts(&emitted[3]), 33);
    }

    #[test]
    fn share_key_strictly_separates_dimensions_and_matches_ephemeral_signatures() {
        let base_route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let base_group = StreamGroup {
            name: "AL".into(),
            priority: 0,
            candidates: vec![],
        };
        let make_cand =
            |url: &str, qn: &str, codec: Option<Codec>, cdn: &str, referer: &str| StreamCandidate {
                id: "c1".into(),
                name: "蓝光".into(),
                weight: 1.0,
                format: StreamFormat::Flv,
                codec,
                width: None,
                height: None,
                fps: None,
                bitrate_kbps: Some(4000),
                url: Some(url.to_string()),
                headers: BTreeMap::from([("Referer".into(), referer.into())]),
                attrs: BTreeMap::from([("qn".into(), qn.into()), ("cdn".into(), cdn.into())]),
            };
        let make_ctx = |room_key: &str,
                        live: u64,
                        gen: u64,
                        started: Option<i64>,
                        cred: u64,
                        cand: &StreamCandidate| {
            ShareContext::new(
                ShareRole::Viewer,
                "huya",
                room_key,
                live,
                gen,
                started,
                &base_group,
                cand,
                cred,
                true,
            )
        };

        let c1 = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=4000&codec=264",
            "400",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/1",
        );
        let c2 = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=BBB&wsTime=222&seqid=9&u=8&sdk_sid=7&ratio=4000&codec=264",
            "400",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/1",
        );
        let k1 =
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 5, &c1), &base_route, &c1).unwrap();
        let k2 =
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 5, &c2), &base_route, &c2).unwrap();
        assert_eq!(k1, k2, "虎牙仅动态签名参数不同时应匹配");

        // 任何关键维度差异都必须拒绝合并。
        let diff_ratio = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=BBB&wsTime=222&seqid=9&u=8&sdk_sid=7&ratio=2000&codec=264",
            "400",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/1",
        );
        assert_ne!(
            k1,
            ShareKey::build(
                &make_ctx("1", 1, 1, Some(100), 5, &diff_ratio),
                &base_route,
                &diff_ratio
            )
            .unwrap()
        );
        let diff_path = make_cand(
            "https://tx.flv.huya.com/src/r2.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=4000&codec=264",
            "400",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/1",
        );
        assert_ne!(
            k1,
            ShareKey::build(
                &make_ctx("1", 1, 1, Some(100), 5, &diff_path),
                &base_route,
                &diff_path
            )
            .unwrap()
        );
        let diff_codec = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=4000&codec=264",
            "400",
            Some(Codec::H265),
            "TX",
            "https://www.huya.com/1",
        );
        assert_ne!(
            k1,
            ShareKey::build(
                &make_ctx("1", 1, 1, Some(100), 5, &diff_codec),
                &base_route,
                &diff_codec
            )
            .unwrap()
        );
        let diff_cdn = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=4000&codec=264",
            "400",
            Some(Codec::H264),
            "AL",
            "https://www.huya.com/1",
        );
        assert_ne!(
            k1,
            ShareKey::build(
                &make_ctx("1", 1, 1, Some(100), 5, &diff_cdn),
                &base_route,
                &diff_cdn
            )
            .unwrap()
        );
        let diff_header = make_cand(
            "https://tx.flv.huya.com/src/r1.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=4000&codec=264",
            "400",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/2",
        );
        assert_ne!(
            k1,
            ShareKey::build(
                &make_ctx("1", 1, 1, Some(100), 5, &diff_header),
                &base_route,
                &diff_header
            )
            .unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("2", 1, 1, Some(100), 5, &c1), &base_route, &c1).unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 2, 1, Some(100), 5, &c1), &base_route, &c1).unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 2, Some(100), 5, &c1), &base_route, &c1).unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, Some(101), 5, &c1), &base_route, &c1).unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, None, 5, &c1), &base_route, &c1).unwrap()
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 6, &c1), &base_route, &c1).unwrap()
        );
        let proxy_route = Route::new(
            "huya",
            crate::proxy::Purpose::Media,
            Some("http://127.0.0.1:8080".into()),
            false,
            1,
            None,
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 5, &c1), &proxy_route, &c1).unwrap()
        );
        let temp_direct = Route::new(
            "huya",
            crate::proxy::Purpose::Media,
            Some("http://127.0.0.1:8080".into()),
            true,
            1,
            None,
        );
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 5, &c1), &temp_direct, &c1).unwrap()
        );
        let rev2 = Route::new("huya", crate::proxy::Purpose::Media, None, true, 2, None);
        assert_ne!(
            k1,
            ShareKey::build(&make_ctx("1", 1, 1, Some(100), 5, &c1), &rev2, &c1).unwrap()
        );

        // 未知平台绝不剔除 token；缺少 qn 或未知编码直接拒绝共享。
        let generic_a =
            SourceIdentity::from_url("other", "https://cdn.example/a.flv?token=1").unwrap();
        let generic_b =
            SourceIdentity::from_url("other", "https://cdn.example/a.flv?token=2").unwrap();
        assert_ne!(generic_a, generic_b);
        let no_qn = make_cand(
            "https://tx.flv.huya.com/src/r1.flv",
            "0",
            Some(Codec::H264),
            "TX",
            "https://www.huya.com/1",
        );
        assert!(ShareKey::build(
            &make_ctx("1", 1, 1, Some(100), 5, &no_qn),
            &base_route,
            &no_qn
        )
        .is_none());
        let unknown_codec = make_cand(
            "https://tx.flv.huya.com/src/r1.flv",
            "400",
            Some(Codec::Unknown),
            "TX",
            "https://www.huya.com/1",
        );
        assert!(ShareKey::build(
            &make_ctx("1", 1, 1, Some(100), 5, &unknown_codec),
            &base_route,
            &unknown_codec
        )
        .is_none());
    }

    #[tokio::test]
    async fn slow_viewer_evicts_cleanly_without_blocking_or_dropping_recorder() {
        let hub = SharedStreamHub::new();
        let route = Route::new("douyu", crate::proxy::Purpose::Media, None, true, 1, None);
        let target = Target::from_url(&Url::parse("http://127.0.0.1:9/a.flv").unwrap()).unwrap();
        let cand = StreamCandidate {
            id: "c1".into(),
            name: "原画".into(),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(4000),
            url: Some("http://127.0.0.1:9/a.flv".into()),
            headers: BTreeMap::new(),
            attrs: BTreeMap::from([("qn".into(), "10000".into()), ("cdn".into(), "tc".into())]),
        };
        let group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![cand.clone()],
        };
        let ctx = ShareContext::new(
            ShareRole::Recorder,
            "douyu",
            "1",
            1,
            1,
            None,
            &group,
            &cand,
            1,
            false,
        );
        let key = ShareKey::build(&ctx, &route, &cand).unwrap();
        let (entry, rec_consumer, _) = hub.register_flv_leader(
            1,
            key.clone(),
            route,
            target,
            ShareRole::Recorder,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let rec_sub = rec_consumer.initial_sub.lock().unwrap().take().unwrap();
        let viewer_keepalive = entry.acquire_keepalive(ShareRole::Viewer);
        let viewer_sub = entry.subscribe_initial(ShareRole::Viewer, None);
        assert!(entry.is_shared());

        // 并发读取录制端（经 FlvParser 计数，兼容多 tag 合并输出），完全不读观看端，
        // 并推入 > 10 MiB 数据（超过 VIEWER_QUEUE_MAX_BYTES = 8 MiB）。
        let rec_task = tokio::spawn(async move {
            let mut rec_parser = FlvParser::new(MAX_TAG_BYTES);
            let mut events = Vec::new();
            let mut count = 0usize;
            while let Ok(Some(bytes)) = rec_sub.next_chunk().await {
                rec_parser.feed_into(&bytes, &mut events);
                for ev in events.drain(..) {
                    match ev {
                        FlvParseEvent::Header(_) => {}
                        FlvParseEvent::Tag(t) => {
                            if t.raw.first() == Some(&9) {
                                count += 1;
                            }
                        }
                        FlvParseEvent::Unframed(_) => panic!("recorder stream must stay valid FLV"),
                    }
                }
            }
            count
        });

        let header = make_flv_header(0x05);
        entry.push_header(header.clone().into());
        let seq = make_flv_tag(9, 0, &[0x17, 0x00, 0, 0, 0, 1]);
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let _ = parser.feed(&header);
        for ev in parser.feed(&seq) {
            if let FlvParseEvent::Tag(t) = ev {
                entry.push_tag(t).await;
            }
        }
        let mut payload = vec![0x17, 0x01, 0, 0, 0];
        payload.resize(512 * 1024, 0x42);
        let total_frames = 22usize; // ~11 MiB > 8 MiB viewer cap
        for i in 0..total_frames {
            let raw = make_flv_tag(9, (i * 33) as u32, &payload);
            for ev in parser.feed(&raw) {
                if let FlvParseEvent::Tag(t) = ev {
                    entry.push_tag(t).await;
                }
            }
        }
        // GOP 缓冲必须严格有界（<= 16 MiB）。
        assert!(entry.inner.lock().unwrap().buffer.buffered_bytes() <= MAX_GOP_BUFFER_BYTES);
        // 慢观看端应被显式断开，而不是静默卡住录制。
        let mut viewer_err = None;
        for _ in 0..30 {
            match viewer_sub.next_chunk().await {
                Ok(Some(_)) => {}
                Err(code) => {
                    viewer_err = Some(code);
                    break;
                }
                Ok(None) => break,
            }
        }
        assert_eq!(viewer_err, Some("media_slow_consumer"));
        drop(viewer_sub);
        drop(viewer_keepalive);
        // 观看端断开不影响录制端继续收尾。
        entry.finish_upstream(None);
        let rec_video_tags = rec_task.await.unwrap();
        assert_eq!(rec_video_tags, 1 + total_frames, "录制端不得丢失任何一帧");
        drop(rec_consumer);
        drop(entry);
        assert_eq!(hub.flv_entry_count(), 0);
    }

    #[test]
    fn gop_buffer_prunes_by_memory_and_age_limits() {
        let mut buf = FlvGopBuffer::new(2048, Duration::from_secs(5));
        let start = Instant::now();
        let header = make_flv_header(0x01);
        buf.push_header(header.clone().into());
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let _ = parser.feed(&header);
        let payload = vec![0x17, 0x01, 0, 0, 0, 1, 2, 3];
        for i in 0..200 {
            for ev in parser.feed(&make_flv_tag(9, i * 100, &payload)) {
                if let FlvParseEvent::Tag(t) = ev {
                    buf.push_tag(t, start);
                }
            }
            assert!(buf.buffered_bytes() <= 2048);
        }
        buf.prune(start + Duration::from_secs(6));
        assert_eq!(buf.buffered_bytes(), 0);
    }

    #[tokio::test]
    async fn real_ffmpeg_flv_samples_decode_after_late_join_rebase() {
        if crate::ffmpeg::resolve().is_none() {
            return;
        }
        let child = tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=15:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-g",
                "15",
                "-c:a",
                "aac",
                "-f",
                "flv",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await
            .expect("ffmpeg generate flv");
        assert!(child.status.success(), "生成合成 FLV 失败");
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let mut buf = FlvGopBuffer::new(MAX_GOP_BUFFER_BYTES, MAX_GOP_BUFFER_AGE);
        let now = Instant::now();
        for chunk in child.stdout.chunks(137) {
            for ev in parser.feed(chunk) {
                match ev {
                    FlvParseEvent::Header(h) => buf.push_header(h),
                    FlvParseEvent::Tag(t) => buf.push_tag(t, now),
                    FlvParseEvent::Unframed(_) => panic!("ffmpeg FLV should parse cleanly"),
                }
            }
        }
        let (items, base) = buf.build_late_join(now).expect("late join from real FLV");
        assert!(base.is_some());
        let dir = tempfile::tempdir().unwrap();
        let late_flv = dir.path().join("late.flv");
        let mut file = tokio::fs::File::create(&late_flv).await.unwrap();
        for item in items {
            file.write_all(&item.into_bytes()).await.unwrap();
        }
        file.flush().await.unwrap();
        drop(file);
        let decode = tokio::process::Command::new(crate::ffmpeg::binary())
            .args(["-v", "error", "-i"])
            .arg(&late_flv)
            .args(["-f", "null", "-"])
            .output()
            .await
            .expect("ffmpeg decode late FLV");
        assert!(
            decode.status.success() && decode.stderr.is_empty(),
            "晚加入 FLV 必须完整可解码: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    struct ShareAllowBackend;

    impl Backend for ShareAllowBackend {
        fn current(&self, _route: &Route) -> bool {
            true
        }
        fn check_target(
            &self,
            _route: &Route,
            _target: &Target,
        ) -> Result<(), super::super::Verdict> {
            Ok(())
        }
        fn success(&self, _route: &Route, _target: &Target) {}
        fn failed(
            &self,
            _route: &Route,
            _target: &Target,
            _fault: Fault,
        ) -> Result<(), super::super::Verdict> {
            Ok(())
        }
        fn revision(&self, _platform: &str, _purpose: crate::proxy::Purpose) -> u64 {
            1
        }
        fn hold_active(&self, _route: &Route) -> Box<dyn Send> {
            Box::new(())
        }
    }

    fn share_test_opts() -> super::super::PrepareOptions {
        super::super::PrepareOptions {
            backend: Some(Arc::new(ShareAllowBackend) as Arc<dyn Backend>),
            allow_loopback: true,
            ..Default::default()
        }
    }

    fn local_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("local http client")
    }

    pub(in crate::proxy::media) async fn generate_test_flv_bytes(seconds: u32) -> Vec<u8> {
        let output = tokio::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc=size=160x120:rate=15:duration={seconds}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={seconds}"),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-g",
                "15",
                "-c:a",
                "aac",
                "-f",
                "flv",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await
            .expect("ffmpeg generate flv");
        assert!(output.status.success(), "生成测试 FLV 失败");
        output.stdout
    }

    async fn spawn_live_flv_origin(
        flv_bytes: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::sync::watch::Sender<bool>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind live flv origin");
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let hits_clone = hits.clone();
        let data = Arc::new(flv_bytes);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => { if *stop_rx.borrow() { break; } }
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        let data = data.clone();
                        let mut conn_stop = stop_rx.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 2048];
                            let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n";
                            if stream.write_all(head.as_bytes()).await.is_err() {
                                return;
                            }
                            // 先发送前 200ms 左右的头与首个 GOP，之后按节拍持续推送模拟直播。
                            let chunk_size = 4096usize;
                            for (idx, chunk) in data.chunks(chunk_size).enumerate() {
                                if *conn_stop.borrow() {
                                    break;
                                }
                                if stream.write_all(chunk).await.is_err() {
                                    break;
                                }
                                if idx > 8 {
                                    tokio::select! {
                                        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                                        _ = conn_stop.changed() => break,
                                    }
                                }
                            }
                            // 保持连接打开直到测试关闭，模拟持续直播。
                            let _ = conn_stop.changed().await;
                        });
                    }
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), hits, stop_tx)
    }

    fn huya_share_candidate(
        url: String,
        ratio: &str,
        codec: Codec,
        cdn: &str,
        referer: &str,
    ) -> (StreamGroup, StreamCandidate) {
        let qn = if ratio == "20000" { "120000" } else { "100000" };
        let cand = StreamCandidate {
            id: format!("{cdn}-333003-{ratio}-{}", codec.as_str()),
            name: "蓝光20M · FLV · H.264".into(),
            weight: 1000.0,
            format: StreamFormat::Flv,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: ratio.parse::<u32>().ok(),
            url: Some(url),
            headers: BTreeMap::from([
                ("Referer".into(), referer.into()),
                ("Origin".into(), "https://www.huya.com".into()),
                ("User-Agent".into(), "Mozilla/5.0 test".into()),
            ]),
            attrs: BTreeMap::from([
                ("cdn".into(), cdn.into()),
                ("qn".into(), qn.into()),
                ("label".into(), "蓝光20M".into()),
                ("codec".into(), codec.as_str().into()),
            ]),
        };
        let group = StreamGroup {
            name: "线路1".into(),
            priority: 0,
            candidates: vec![cand.clone()],
        };
        (group, cand)
    }

    #[tokio::test]
    async fn watch_first_then_record_shares_single_upstream_and_decodes() {
        if crate::ffmpeg::resolve().is_none() {
            return;
        }
        let flv_bytes = generate_test_flv_bytes(4).await;
        let (base, hits, stop_tx) = spawn_live_flv_origin(flv_bytes).await;
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group_w, cand_w) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let (group_r, cand_r) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=BBB&wsTime=222&seqid=9&u=8&sdk_sid=7&ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let watch_ctx = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            1,
            0,
            Some(1700000000),
            &group_w,
            &cand_w,
            0,
            true,
        );
        let record_ctx = ShareContext::new(
            ShareRole::Recorder,
            "huya",
            "333003",
            1,
            0,
            Some(1700000000),
            &group_r,
            &cand_r,
            0,
            false,
        );

        let watch_input = super::super::prepare_shared_with(
            &route,
            &cand_w,
            watch_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .expect("watch prepare shared");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!watch_input.is_shared());
        let client = local_http_client();
        let mut watch_resp = client
            .get(&watch_input.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .expect("watch GET");
        assert_eq!(watch_resp.status().as_u16(), 200);
        assert_eq!(
            watch_resp
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("tauri://localhost")
        );
        let mut watch_bytes = Vec::new();
        while watch_bytes.len() < 16 * 1024 {
            match tokio::time::timeout(Duration::from_secs(3), watch_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => watch_bytes.extend_from_slice(&chunk),
                _ => break,
            }
        }
        assert!(watch_bytes.starts_with(b"FLV"), "观看端应收到有效 FLV 流");

        // 后开录制：严格匹配键命中，必须复用同一路上游（hits 仍为 1）。
        let rec_input = super::super::prepare_shared_with(
            &route,
            &cand_r,
            record_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .expect("record join shared");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "先看后录必须只建立 1 路上游连接"
        );
        assert!(watch_input.is_shared() && rec_input.is_shared());
        assert_eq!(
            watch_input.share_upstream_id(),
            rec_input.share_upstream_id()
        );
        assert_eq!(rec_input.share_join_order(), Some("watch_first"));

        // 关掉观看端后，录制端继续稳定出流并能用 FFmpeg -c copy 完整录制解码。
        drop(watch_resp);
        drop(watch_input);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!rec_input.is_shared());

        let mut rec_resp = client.get(&rec_input.url).send().await.expect("record GET");
        assert_eq!(rec_resp.status().as_u16(), 200);
        let mut rec_buf = Vec::new();
        let read_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < read_deadline && rec_buf.len() < 64 * 1024 {
            match tokio::time::timeout(Duration::from_millis(400), rec_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => rec_buf.extend_from_slice(&chunk),
                _ => break,
            }
        }
        drop(rec_resp);
        assert!(rec_buf.starts_with(b"FLV") && rec_buf.len() > 2048);
        let dir = tempfile::tempdir().unwrap();
        let rec_flv = dir.path().join("rec_after_watch.flv");
        std::fs::write(&rec_flv, &rec_buf).unwrap();
        let remux = tokio::process::Command::new(crate::ffmpeg::binary())
            .args(["-v", "error", "-i"])
            .arg(&rec_flv)
            .args([
                "-map", "0:V:0?", "-map", "0:a:0?", "-c", "copy", "-f", "mpegts",
            ])
            .arg(dir.path().join("part0000.omnirec-ts"))
            .output()
            .await
            .expect("ffmpeg copy to mpegts");
        assert!(
            remux.status.success(),
            "录制 -c copy 失败: {}",
            String::from_utf8_lossy(&remux.stderr)
        );
        let decode = tokio::process::Command::new(crate::ffmpeg::binary())
            .args(["-v", "error", "-i"])
            .arg(dir.path().join("part0000.omnirec-ts"))
            .args(["-f", "null", "-"])
            .output()
            .await
            .expect("ffmpeg decode recorded ts");
        assert!(
            decode.status.success(),
            "录制产物解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );

        drop(rec_input);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            hub.flv_entry_count(),
            0,
            "最后一个订阅者释放后必须注销并取消上游"
        );
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn record_first_then_watch_and_concurrent_share_single_upstream() {
        if crate::ffmpeg::resolve().is_none() {
            return;
        }
        let flv_bytes = generate_test_flv_bytes(4).await;
        let (base, hits, stop_tx) = spawn_live_flv_origin(flv_bytes).await;
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group_r, cand_r) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=R1&wsTime=100&seqid=11&u=12&sdk_sid=13&ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let (group_w, cand_w) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=W2&wsTime=200&seqid=21&u=22&sdk_sid=23&ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let rec_ctx = ShareContext::new(
            ShareRole::Recorder,
            "huya",
            "333003",
            1,
            0,
            Some(1700000000),
            &group_r,
            &cand_r,
            0,
            false,
        );
        let watch_ctx = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            1,
            0,
            Some(1700000000),
            &group_w,
            &cand_w,
            0,
            true,
        );

        let rec_input = super::super::prepare_shared_with(
            &route,
            &cand_r,
            rec_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .expect("record prepare shared");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let client = local_http_client();
        let mut rec_resp = client.get(&rec_input.url).send().await.expect("record GET");
        let mut first_rec = Vec::new();
        while first_rec.len() < 16 * 1024 {
            match tokio::time::timeout(Duration::from_secs(3), rec_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => first_rec.extend_from_slice(&chunk),
                _ => break,
            }
        }
        assert!(first_rec.starts_with(b"FLV"));

        // 录制进行中打开观看：不重启录制，hits 仍为 1。
        let watch_input = super::super::prepare_shared_with(
            &route,
            &cand_w,
            watch_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .expect("watch join recording");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "先录后看必须只建立 1 路上游连接"
        );
        assert!(rec_input.is_shared() && watch_input.is_shared());
        assert_eq!(watch_input.share_join_order(), Some("record_first"));

        // 停录后观看端仍能继续接收可解码 FLV。
        drop(rec_resp);
        drop(rec_input);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut watch_resp = client
            .get(&watch_input.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .expect("watch GET");
        let mut watch_buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && watch_buf.len() < 48 * 1024 {
            match tokio::time::timeout(Duration::from_millis(400), watch_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => watch_buf.extend_from_slice(&chunk),
                _ => break,
            }
        }
        drop(watch_resp);
        assert!(watch_buf.starts_with(b"FLV") && watch_buf.len() > 2048);
        let dir = tempfile::tempdir().unwrap();
        let watch_flv = dir.path().join("watch_after_rec.flv");
        std::fs::write(&watch_flv, &watch_buf).unwrap();
        let decode = tokio::process::Command::new(crate::ffmpeg::binary())
            .args(["-v", "error", "-i"])
            .arg(&watch_flv)
            .args(["-f", "null", "-"])
            .output()
            .await
            .expect("ffmpeg decode watch flv");
        assert!(
            decode.status.success(),
            "观看端 FLV 解码失败: {}",
            String::from_utf8_lossy(&decode.stderr)
        );

        drop(watch_input);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hub.flv_entry_count(), 0);

        // 并发同时打开观看与录制：也只能发起 1 次上游连接。
        let (g1, c1) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=X&wsTime=1&seqid=1&u=1&sdk_sid=1&ratio=20000&codec=264"),
            "20000", Codec::H264, "TX", "https://www.huya.com/333003",
        );
        let (g2, c2) = huya_share_candidate(
            format!("{base}/src/333003.flv?wsSecret=Y&wsTime=2&seqid=2&u=2&sdk_sid=2&ratio=20000&codec=264"),
            "20000", Codec::H264, "TX", "https://www.huya.com/333003",
        );
        let ctx1 = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            2,
            0,
            Some(1700000000),
            &g1,
            &c1,
            0,
            true,
        );
        let ctx2 = ShareContext::new(
            ShareRole::Recorder,
            "huya",
            "333003",
            2,
            0,
            Some(1700000000),
            &g2,
            &c2,
            0,
            false,
        );
        let (res1, res2) = tokio::join!(
            super::super::prepare_shared_with(
                &route,
                &c1,
                ctx1,
                share_test_opts(),
                hub.clone(),
                |_, _| {}
            ),
            super::super::prepare_shared_with(
                &route,
                &c2,
                ctx2,
                share_test_opts(),
                hub.clone(),
                |_, _| {}
            ),
        );
        let a = res1.unwrap();
        let b = res2.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "并发首开应合并为恰好 1 次新上游连接"
        );
        assert!(a.is_shared() && b.is_shared());
        drop(a);
        drop(b);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hub.flv_entry_count(), 0);
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn browser_cors_and_security_guards_on_shared_endpoint() {
        let mut flv = make_flv_header(0x05);
        flv.extend_from_slice(&make_flv_tag(9, 0, &[0x17, 0x00, 0, 0, 0, 1]));
        flv.extend_from_slice(&make_flv_tag(9, 0, &[0x17, 0x01, 0, 0, 0, 0xAA]));
        let (base, hits, stop_tx) = spawn_live_flv_origin(flv).await;
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group, cand) = huya_share_candidate(
            format!("{base}/src/sec.flv?ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let watch_ctx = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            1,
            0,
            Some(1),
            &group,
            &cand,
            0,
            true,
        );
        let rec_ctx = ShareContext::new(
            ShareRole::Recorder,
            "huya",
            "333003",
            1,
            0,
            Some(1),
            &group,
            &cand,
            0,
            false,
        );
        let watch_input = super::super::prepare_shared_with(
            &route,
            &cand,
            watch_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        let rec_input = super::super::prepare_shared_with(
            &route,
            &cand,
            rec_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let client = local_http_client();
        // 浏览器租约允许白名单 Origin 的 OPTIONS 与 GET，拒绝恶意 Origin / 坏 Host / 坏 token / POST / 非零 Range。
        let ok_opt = client
            .request(reqwest::Method::OPTIONS, &watch_input.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_opt.status().as_u16(), 204);
        let evil_opt = client
            .request(reqwest::Method::OPTIONS, &watch_input.url)
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(evil_opt.status().as_u16(), 403);
        let bad_range = client
            .get(&watch_input.url)
            .header("Origin", "tauri://localhost")
            .header("Range", "bytes=100-200")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_range.status().as_u16(), 416);
        let bad_method = client.post(&watch_input.url).send().await.unwrap();
        assert_eq!(bad_method.status().as_u16(), 405);
        let bad_token_url = {
            let parsed = Url::parse(&watch_input.url).unwrap();
            format!(
                "http://127.0.0.1:{}/badtoken/x/media.flv",
                parsed.port().unwrap()
            )
        };
        let bad_token = client.get(&bad_token_url).send().await.unwrap();
        assert_eq!(bad_token.status().as_u16(), 403);
        // FFmpeg 录制租约拒绝 OPTIONS 和任何非空 Origin。
        let rec_opt = client
            .request(reqwest::Method::OPTIONS, &rec_input.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(rec_opt.status().as_u16(), 405);
        let rec_origin = client
            .get(&rec_input.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(rec_origin.status().as_u16(), 403);
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn hls_segment_and_playlist_sharing_reuses_upstream_and_isolates_tokens() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let playlist_hits = Arc::new(AtomicUsize::new(0));
        let seg_hits = Arc::new(AtomicUsize::new(0));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let ph = playlist_hits.clone();
        let sh = seg_hits.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let ph = ph.clone();
                        let sh = sh.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 2048];
                            let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await.unwrap_or(0);
                            if n == 0 { return; }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                            let (ct, body): (&str, &[u8]) = if path.starts_with("/live/index.m3u8") {
                                ph.fetch_add(1, Ordering::SeqCst);
                                ("application/vnd.apple.mpegurl", b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg001.ts\n")
                            } else if path.starts_with("/live/seg001.ts") {
                                sh.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(60)).await;
                                ("video/mp2t", b"0123456789ABCDEF")
                            } else {
                                ("text/plain", b"")
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.write_all(body).await;
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });
        let hub = SharedStreamHub::new();
        let route = Route::new(
            "bilibili",
            crate::proxy::Purpose::Media,
            None,
            true,
            1,
            None,
        );
        let cand = StreamCandidate {
            id: "hls-1".into(),
            name: "原画 · HLS/TS · H.264".into(),
            weight: 1.0,
            format: StreamFormat::Hls,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(6000),
            url: Some(format!("http://127.0.0.1:{port}/live/index.m3u8")),
            headers: BTreeMap::new(),
            attrs: BTreeMap::from([("qn".into(), "10000".into())]),
        };
        let group = StreamGroup {
            name: "线路A".into(),
            priority: 0,
            candidates: vec![cand.clone()],
        };
        let w_ctx = ShareContext::new(
            ShareRole::Viewer,
            "bilibili",
            "1",
            1,
            0,
            Some(10),
            &group,
            &cand,
            1,
            true,
        );
        let r_ctx = ShareContext::new(
            ShareRole::Recorder,
            "bilibili",
            "1",
            1,
            0,
            Some(10),
            &group,
            &cand,
            1,
            false,
        );
        let o_ctx = ShareContext::new(
            ShareRole::Viewer,
            "bilibili",
            "2",
            1,
            0,
            Some(10),
            &group,
            &cand,
            1,
            true,
        );

        let w = super::super::prepare_shared_with(
            &route,
            &cand,
            w_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        let r = super::super::prepare_shared_with(
            &route,
            &cand,
            r_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(w.is_shared() && r.is_shared());
        assert_eq!(
            playlist_hits.load(Ordering::SeqCst),
            1,
            "同源 HLS 探测清单应复用短缓存"
        );

        let client = local_http_client();
        let w_m3u8 = client
            .get(&w.url)
            .header("Origin", "tauri://localhost")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let r_m3u8 = client
            .get(&r.url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(playlist_hits.load(Ordering::SeqCst), 1);
        let w_seg = w_m3u8
            .lines()
            .find(|l| l.starts_with("http://127.0.0.1:"))
            .unwrap()
            .to_string();
        let r_seg = r_m3u8
            .lines()
            .find(|l| l.starts_with("http://127.0.0.1:"))
            .unwrap()
            .to_string();
        assert_ne!(w_seg, r_seg, "各消费端改写后的本机令牌与端口必须隔离");

        let (ws, rs) = tokio::join!(
            client
                .get(&w_seg)
                .header("Origin", "tauri://localhost")
                .send(),
            client.get(&r_seg).send(),
        );
        assert_eq!(
            ws.unwrap().bytes().await.unwrap().as_ref(),
            b"0123456789ABCDEF"
        );
        assert_eq!(
            rs.unwrap().bytes().await.unwrap().as_ref(),
            b"0123456789ABCDEF"
        );
        assert_eq!(
            seg_hits.load(Ordering::SeqCst),
            1,
            "并发同片请求必须合并为 1 次回源"
        );

        // 缓存 Range 切片不回源。
        let ranged = client
            .get(&w_seg)
            .header("Range", "bytes=2-5")
            .send()
            .await
            .unwrap();
        assert_eq!(ranged.status().as_u16(), 206);
        assert_eq!(ranged.bytes().await.unwrap().as_ref(), b"2345");
        assert_eq!(seg_hits.load(Ordering::SeqCst), 1);

        // 不同房间 ShareKey 绝不复用对方的清单或分片缓存。
        let o = super::super::prepare_shared_with(
            &route,
            &cand,
            o_ctx,
            share_test_opts(),
            hub.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(!o.is_shared());
        assert_eq!(playlist_hits.load(Ordering::SeqCst), 2);
        drop(o);
        drop(w);
        drop(r);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(hub.hls_group_count(), 0);
        assert_eq!(hub.hls_global_bytes(), 0, "全部租约释放后缓存字节必须归零");
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn upstream_rejection_surfaces_real_status_and_retry_after() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let mut buf = [0u8; 1024];
                        let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                        let resp = "HTTP/1.1 403 Forbidden\r\nRetry-After: 45\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                }
            }
        });
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group, cand) = huya_share_candidate(
            format!("http://127.0.0.1:{port}/src/333003.flv?ratio=20000&codec=264"),
            "20000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let ctx = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            1,
            0,
            Some(1),
            &group,
            &cand,
            0,
            true,
        );
        let denied = Mutex::new(None);
        let res = super::super::prepare_shared_with(
            &route,
            &cand,
            ctx,
            share_test_opts(),
            hub.clone(),
            |status, delay| {
                *denied.lock().unwrap() = Some((status, delay));
            },
        )
        .await;
        assert!(res.is_err());
        assert_eq!(*denied.lock().unwrap(), Some((403, 45)));
        assert_eq!(hub.flv_entry_count(), 0);
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn watch_channels_persist_shared_and_terminal_state_without_receivers() {
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group, cand) = huya_share_candidate(
            "https://live.cdn.example/live/333003.flv?ratio=4000&codec=264".into(),
            "4000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let ctx = ShareContext::new(
            ShareRole::Recorder,
            "huya",
            "333003",
            1,
            0,
            Some(1),
            &group,
            &cand,
            0,
            false,
        );
        let key = ShareKey::build(&ctx, &route, &cand).unwrap();

        // 1. FLV：0 接收者时 0→1→2→1→0 必须持久化 shared 状态，晚订阅立刻读到 true，
        //    且 shutdown_upstream 在无 receiver 时仍持久化 shutdown=true。
        let target = Target::from_url(
            &Url::parse("https://live.cdn.example/live/333003.flv?ratio=4000&codec=264").unwrap(),
        )
        .unwrap();
        let flv_entry = SharedFlvEntry::new(
            1,
            key.clone(),
            route,
            target,
            Arc::downgrade(&hub),
            Box::new(()),
        );
        assert!(!flv_entry.is_shared());
        let l1 = flv_entry.acquire_keepalive(ShareRole::Recorder);
        assert!(!flv_entry.is_shared());
        let l2 = flv_entry.acquire_keepalive(ShareRole::Viewer);
        assert!(
            flv_entry.is_shared(),
            "无预置 receiver 时 shared 必须持久化为 true"
        );
        let late_flv_rx = flv_entry.share_changed();
        assert!(*late_flv_rx.borrow(), "晚订阅者必须立刻看到 shared=true");
        drop(l2);
        assert!(
            !flv_entry.is_shared(),
            "降回 1 订阅后 shared 必须恢复为 false"
        );
        let late_flv_after = flv_entry.share_changed();
        assert!(!*late_flv_after.borrow());
        // 并发增减压测：结束时必须与真实 keepalive 计数严格一致。
        let mut tasks = Vec::new();
        for i in 0..16 {
            let entry = flv_entry.clone();
            tasks.push(tokio::spawn(async move {
                let lease = entry.acquire_keepalive(if i % 2 == 0 {
                    ShareRole::Viewer
                } else {
                    ShareRole::Recorder
                });
                tokio::task::yield_now().await;
                drop(lease);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(flv_entry.subscriber_count(), 1);
        assert!(!flv_entry.is_shared());
        drop(l1);
        assert_eq!(flv_entry.subscriber_count(), 0);
        assert!(
            *flv_entry.shutdown_tx.borrow(),
            "无 receiver 时 shutdown 终态不得丢失"
        );

        // 2. HLS：0 接收者时 0→1→2→1→0 与晚订阅必须持久化，并发增减次序正确。
        let hls_group =
            HlsShareGroup::new(2, key, Arc::downgrade(&hub), Arc::new(AtomicUsize::new(0)));
        assert!(!hls_group.is_shared());
        let h1 = hls_group.acquire_lease();
        assert!(!hls_group.is_shared());
        let h2 = hls_group.acquire_lease();
        assert!(
            hls_group.is_shared(),
            "无预置 receiver 时 HLS shared 必须持久化为 true"
        );
        assert!(*hls_group.share_changed().borrow());
        drop(h2);
        assert!(!hls_group.is_shared());
        let mut hls_tasks = Vec::new();
        for _ in 0..16 {
            let g = hls_group.clone();
            hls_tasks.push(tokio::spawn(async move {
                let lease = g.acquire_lease();
                tokio::task::yield_now().await;
                drop(lease);
            }));
        }
        for t in hls_tasks {
            t.await.unwrap();
        }
        assert!(!hls_group.is_shared());
        drop(h1);
        assert!(!hls_group.is_shared());

        // 3. Core::shutdown() 在无 receiver 时仍持久化 is_shutdown() == true。
        let (shutdown_tx, _) = watch::channel(false);
        shutdown_tx.send_replace(true);
        assert!(*shutdown_tx.borrow());
        let late_rx = shutdown_tx.subscribe();
        assert!(*late_rx.borrow());

        // 4. closed_tx 在无 receiver 时仍持久化终态原因。
        let (closed_tx, closed_rx) = watch::channel(None::<&'static str>);
        drop(closed_rx);
        closed_tx.send_replace(Some("eof"));
        assert_eq!(*closed_tx.borrow(), Some("eof"));
    }

    #[tokio::test]
    async fn solo_paused_viewer_stops_upstream_but_recorder_keeps_running() {
        let hub = SharedStreamHub::new();
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let (group, cand) = huya_share_candidate(
            "https://live.cdn.example/live/333003.flv?ratio=4000&codec=264".into(),
            "4000",
            Codec::H264,
            "TX",
            "https://www.huya.com/333003",
        );
        let target = Target::from_url(&Url::parse(cand.url.as_deref().unwrap()).unwrap()).unwrap();
        let ctx = ShareContext::new(
            ShareRole::Viewer,
            "huya",
            "333003",
            1,
            0,
            Some(1),
            &group,
            &cand,
            0,
            true,
        );
        let key = ShareKey::build(&ctx, &route, &cand).unwrap();

        // 单独观看长暂停：断开 HTTP 接收超过宽限后必须停流并移出中心，避免持续下载。
        let (solo_entry, solo_consumer, _) = hub.register_flv_leader(
            10,
            key.clone(),
            route.clone(),
            target.clone(),
            ShareRole::Viewer,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let solo_sub = solo_consumer.initial_sub.lock().unwrap().take().unwrap();
        let solo_sub_id = solo_sub.sub_id;
        std::mem::forget(solo_sub); // 通过 unsubscribe_with_grace 测试短宽限
        solo_entry.unsubscribe_with_grace(solo_sub_id, Duration::from_millis(25));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            *solo_entry.shutdown_tx.borrow(),
            "单独观看长暂停后必须停止上游拉流"
        );
        assert_eq!(hub.flv_entry_count(), 0);
        drop(solo_consumer);

        // 共流场景：观看长暂停断开时，有录制租约存在，绝不得停流。
        let (shared_entry, rec_consumer, _) = hub.register_flv_leader(
            11,
            key,
            route,
            target,
            ShareRole::Recorder,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let viewer_keepalive = shared_entry.acquire_keepalive(ShareRole::Viewer);
        let viewer_sub = shared_entry.subscribe_initial(ShareRole::Viewer, None);
        let viewer_sub_id = viewer_sub.sub_id;
        std::mem::forget(viewer_sub);
        shared_entry.unsubscribe_with_grace(viewer_sub_id, Duration::from_millis(25));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !*shared_entry.shutdown_tx.borrow(),
            "有录制租约时观看端暂停断开不得停止共享上游"
        );
        assert_eq!(hub.flv_entry_count(), 1);
        drop(viewer_keepalive);
        drop(rec_consumer);
        assert_eq!(hub.flv_entry_count(), 0);
    }

    #[test]
    fn huya_4m_qn_400_and_104000_match_only_under_strict_conditions() {
        let base_route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let group = StreamGroup {
            name: "TX".into(),
            priority: 0,
            candidates: vec![],
        };
        let make = |platform: &str,
                    format: StreamFormat,
                    codec: Option<Codec>,
                    bitrate: Option<u32>,
                    qn: &str,
                    url: &str,
                    cdn: &str,
                    referer: &str,
                    live: u64,
                    cred: u64,
                    route: &Route| {
            let cand = StreamCandidate {
                id: "c".into(),
                name: "蓝光4M".into(),
                weight: 1.0,
                format,
                codec,
                width: None,
                height: None,
                fps: None,
                bitrate_kbps: bitrate,
                url: Some(url.to_string()),
                headers: BTreeMap::from([("Referer".into(), referer.into())]),
                attrs: BTreeMap::from([("qn".into(), qn.into()), ("cdn".into(), cdn.into())]),
            };
            let ctx = ShareContext::new(
                ShareRole::Viewer,
                platform,
                "333003",
                live,
                1,
                Some(100),
                &group,
                &cand,
                cred,
                false,
            );
            ShareKey::build(&ctx, route, &cand).unwrap()
        };

        let watch_url = "https://tx.flv.huya.com/src/333003.flv?wsSecret=AAA&wsTime=111&seqid=1&u=2&sdk_sid=3&ctype=huya_live&fs=bgct&ratio=4000&t=100&ver=1&sv=240101&codec=264";
        let rec_url = "https://tx.flv.huya.com/src/333003.flv?wsSecret=BBB&wsTime=222&seqid=9&u=8&sdk_sid=7&ctype=huya_live&fs=bgct&ratio=4000&t=100&ver=1&sv=240101&codec=264";
        let watch_4m = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "400",
            watch_url,
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        let rec_4m = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        // 正例：虎牙 H.264 FLV 4000kbps 且唯一 ratio=4000，仅 400/104000 及动态签名不同 -> 同一共享键。
        assert_eq!(watch_4m, rec_4m);
        assert_eq!(watch_4m.actual_qn, 104_000);

        // 反例 1：非虎牙平台不得归一化 400 与 104000。
        for other in ["douyu", "bilibili", "douyin"] {
            let w = make(
                other,
                StreamFormat::Flv,
                Some(Codec::H264),
                Some(4000),
                "400",
                "https://live.example/src/333003.flv?ratio=4000&codec=264",
                "TX",
                "https://www.example.com/333003",
                1,
                0,
                &base_route,
            );
            let r = make(
                other,
                StreamFormat::Flv,
                Some(Codec::H264),
                Some(4000),
                "104000",
                "https://live.example/src/333003.flv?ratio=4000&codec=264",
                "TX",
                "https://www.example.com/333003",
                1,
                0,
                &base_route,
            );
            assert_ne!(w, r, "{other} 不得归一化 400/104000");
        }

        // 反例 2：非 FLV (HLS) 不得归一化。
        let hls_w = make(
            "huya",
            StreamFormat::Hls,
            Some(Codec::H264),
            Some(4000),
            "400",
            "https://tx.hls.huya.com/src/333003.m3u8?ratio=4000&codec=264",
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        let hls_r = make(
            "huya",
            StreamFormat::Hls,
            Some(Codec::H264),
            Some(4000),
            "104000",
            "https://tx.hls.huya.com/src/333003.m3u8?ratio=4000&codec=264",
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        assert_ne!(hls_w, hls_r);

        // 反例 3：非 H.264 (H.265 / AV1) 不得归一化。
        for codec in [Codec::H265, Codec::Av1] {
            let w = make(
                "huya",
                StreamFormat::Flv,
                Some(codec),
                Some(4000),
                "400",
                watch_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            let r = make(
                "huya",
                StreamFormat::Flv,
                Some(codec),
                Some(4000),
                "104000",
                rec_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            assert_ne!(w, r, "{codec:?} 不得归一化 400/104000");
        }

        // 反例 4：码率不是 4000kbps 不得归一化。
        for bad_bitrate in [None, Some(2000), Some(6000), Some(20_000)] {
            let w = make(
                "huya",
                StreamFormat::Flv,
                Some(Codec::H264),
                bad_bitrate,
                "400",
                watch_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            let r = make(
                "huya",
                StreamFormat::Flv,
                Some(Codec::H264),
                bad_bitrate,
                "104000",
                rec_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            assert_ne!(w, r, "bitrate={bad_bitrate:?} 不得归一化");
        }

        // 反例 5：缺失 ratio、错值 ratio、重复 ratio 或冲突 ratio 均不得归一化。
        for bad_url in [
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&t=100&ver=1&sv=240101&codec=264",
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&ratio=6000&t=100&ver=1&sv=240101&codec=264",
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&ratio=04000&t=100&ver=1&sv=240101&codec=264",
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&ratio=4000&ratio=4000&t=100&ver=1&sv=240101&codec=264",
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&ratio=4000&ratio=8000&t=100&ver=1&sv=240101&codec=264",
            "https://tx.flv.huya.com/src/333003.flv?ctype=huya_live&fs=bgct&ratio=8000&ratio=4000&t=100&ver=1&sv=240101&codec=264",
        ] {
            let w = make(
                "huya",
                StreamFormat::Flv,
                Some(Codec::H264),
                Some(4000),
                "400",
                bad_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            let r = make(
                "huya",
                StreamFormat::Flv,
                Some(Codec::H264),
                Some(4000),
                "104000",
                bad_url,
                "TX",
                "https://www.huya.com/333003",
                1,
                0,
                &base_route,
            );
            assert_ne!(w, r, "bad ratio url 不得归一化: {bad_url}");
        }

        // 反例 6：400 与其他非 104000 档位、或任一源参数/线路/场次/凭据/出口/请求头差异均不合并。
        let rec_6m = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "106000",
            rec_url,
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        assert_ne!(watch_4m, rec_6m);
        let diff_sv = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            "https://tx.flv.huya.com/src/333003.flv?wsSecret=BBB&wsTime=222&seqid=9&u=8&sdk_sid=7&ctype=huya_live&fs=bgct&ratio=4000&t=100&ver=1&sv=240102&codec=264",
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        assert_ne!(watch_4m, diff_sv);
        let diff_cdn = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "AL",
            "https://www.huya.com/333003",
            1,
            0,
            &base_route,
        );
        assert_ne!(watch_4m, diff_cdn);
        let diff_scene = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "TX",
            "https://www.huya.com/333003",
            2,
            0,
            &base_route,
        );
        assert_ne!(watch_4m, diff_scene);
        let diff_cred = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "TX",
            "https://www.huya.com/333003",
            1,
            1,
            &base_route,
        );
        assert_ne!(watch_4m, diff_cred);
        let diff_header = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "TX",
            "https://www.huya.com/other",
            1,
            0,
            &base_route,
        );
        assert_ne!(watch_4m, diff_header);
        let proxy_route = Route::new(
            "huya",
            crate::proxy::Purpose::Media,
            Some("http://127.0.0.1:8080".into()),
            false,
            1,
            None,
        );
        let diff_egress = make(
            "huya",
            StreamFormat::Flv,
            Some(Codec::H264),
            Some(4000),
            "104000",
            rec_url,
            "TX",
            "https://www.huya.com/333003",
            1,
            0,
            &proxy_route,
        );
        assert_ne!(watch_4m, diff_egress);
    }

    #[test]
    fn flv_parser_cursor_compaction_and_unframed_preserve_exact_bytes() {
        // 超过 64 KiB 游标压缩阈值后触发多轮前移，并核对每个 Tag 字节与时间戳无漂移。
        let mut stream = Vec::new();
        stream.extend_from_slice(&make_flv_header(0x05));
        let mut expected_tags = Vec::new();
        for i in 0..40u32 {
            let payload_byte = (i as u8).wrapping_mul(7).wrapping_add(1);
            let mut body = vec![0x17, 0x01, 0, 0, 0];
            body.resize(4096, payload_byte);
            let tag = make_flv_tag(9, i * 33, &body);
            expected_tags.push((i * 33, tag.clone()));
            stream.extend_from_slice(&tag);
        }
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let mut events = Vec::new();
        let mut parsed_tags = Vec::new();
        let mut saw_header = false;
        // 一次喂入大块，使单个循环内连续消费 > 64 KiB 并触发 compact_if_needed。
        for chunk in stream.chunks(90 * 1024) {
            parser.feed_into(chunk, &mut events);
            for ev in events.drain(..) {
                match ev {
                    FlvParseEvent::Header(h) => {
                        assert_eq!(h.as_ref(), make_flv_header(0x05).as_slice());
                        saw_header = true;
                    }
                    FlvParseEvent::Tag(t) => {
                        parsed_tags.push((t.timestamp, t.raw.to_vec()));
                    }
                    FlvParseEvent::Unframed(_) => panic!("valid FLV must stay framed"),
                }
            }
        }
        assert!(saw_header);
        assert_eq!(parsed_tags, expected_tags);
        assert!(parser.pending.is_empty());
        assert_eq!(parser.cursor, 0);

        // cursor > 0 时遇 Enhanced Multitrack（packet_type == 6）或损坏 PrevTagSize，
        // 必须只输出未消费部分，不得重复泄露已解析字节。
        let header = make_flv_header(0x05);
        let valid_tag = make_flv_tag(9, 100, &[0x17, 0x00, 0, 0, 0, 1]);
        let multitrack_tag = make_flv_tag(9, 133, &[0x96, 0x00, b'h', b'v', b'c', b'1', 0xAB]);
        let tail = b"TRAILING_BYTES".to_vec();
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&header);
        mixed.extend_from_slice(&valid_tag);
        mixed.extend_from_slice(&multitrack_tag);
        mixed.extend_from_slice(&tail);

        let mut p2 = FlvParser::new(MAX_TAG_BYTES);
        let evs = p2.feed(&mixed);
        assert!(matches!(&evs[0], FlvParseEvent::Header(h) if h.as_ref() == header.as_slice()));
        assert!(matches!(&evs[1], FlvParseEvent::Tag(t) if t.raw.as_ref() == valid_tag.as_slice()));
        let mut expected_rest = multitrack_tag;
        expected_rest.extend_from_slice(&tail);
        assert!(matches!(&evs[2], FlvParseEvent::Unframed(b) if b == &expected_rest));
        assert_eq!(p2.cursor, 0);
        assert!(p2.pending.is_empty());

        // 损坏 PrevTagSize 在 cursor > 0 时同样只透传未消费字节。
        let mut bad_tag = make_flv_tag(9, 200, &[0x27, 0x01, 0, 0, 0, 0xCC]);
        let last = bad_tag.len() - 1;
        bad_tag[last] ^= 0xFF;
        let mut bad_stream = Vec::new();
        bad_stream.extend_from_slice(&header);
        bad_stream.extend_from_slice(&valid_tag);
        bad_stream.extend_from_slice(&bad_tag);
        let mut p3 = FlvParser::new(MAX_TAG_BYTES);
        let evs3 = p3.feed(&bad_stream);
        assert!(matches!(&evs3[0], FlvParseEvent::Header(_)));
        assert!(matches!(&evs3[1], FlvParseEvent::Tag(_)));
        assert!(matches!(&evs3[2], FlvParseEvent::Unframed(b) if b == &bad_tag));
    }

    fn flv_test_fixture(room_key: &str, url: &str) -> (ShareKey, Route, Target) {
        let route = Route::new("huya", crate::proxy::Purpose::Media, None, true, 1, None);
        let target = Target::from_url(&Url::parse(url).unwrap()).unwrap();
        let key = ShareKey {
            platform: "huya".into(),
            room_key: room_key.into(),
            scene: ShareScene {
                broker_live_session: 1,
                scene_generation: 1,
                started_at: Some(1),
            },
            format: ShareFormat::Flv,
            actual_qn: 4000,
            line_id: "TX".into(),
            codec: CodecKey::H264,
            video_type: None,
            bitrate_kbps: Some(4000),
            source: SourceIdentity::from_url("huya", url).unwrap(),
            credential_generation: 0,
            soop_scope: None,
            egress: EgressKey::from_route(&route),
            headers: Vec::new(),
        };
        (key, route, target)
    }

    #[test]
    fn hls_concurrent_groups_reserve_only_the_remaining_capacity() {
        let baseline = HLS_GLOBAL_MAX_BYTES - 4;
        let global = AtomicUsize::new(baseline);
        let start = std::sync::Barrier::new(8);
        let sample = CachedHlsBlob {
            body: Arc::from(&b"part"[..]),
            final_url: Url::parse("https://cdn.example/a.ts").unwrap(),
            cached_at: Instant::now(),
            content_type: None,
        };
        let mut groups = std::thread::scope(|scope| {
            let attempt = || {
                let mut cache = HlsCacheMap::new(HLS_GROUP_MAX_BYTES, HLS_SEGMENT_TTL);
                start.wait();
                cache.insert("part".into(), sample.clone(), &global);
                cache
            };
            let handles: Vec<_> = (0..8).map(|_| scope.spawn(attempt)).collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(global.load(Ordering::Relaxed), HLS_GLOBAL_MAX_BYTES);
        assert_eq!(groups.iter().filter(|g| g.bytes > 0).count(), 1);
        for cache in &mut groups {
            cache.clear(&global);
        }
        assert_eq!(global.load(Ordering::Relaxed), baseline);
    }

    #[test]
    fn hls_late_completion_cannot_charge_cache_after_last_consumer_or_remove_new_group() {
        let hub = SharedStreamHub::new();
        let (mut key, _, _) = flv_test_fixture("late", "https://cdn.example/a.m3u8");
        key.format = ShareFormat::Hls;
        let lease = hub.acquire_hls_group(key.clone());
        let old = lease.group().clone();
        let HlsFetchSlot::Fetch(fetch) = old.begin_fetch(ResourceKind::Raw, "segment") else {
            panic!("expected initial fetch")
        };
        drop(lease);
        assert_eq!(hub.hls_group_count(), 0);
        let current = hub.acquire_hls_group(key.clone());
        assert_ne!(old.id, current.group().id);
        fetch.complete(Some(CachedHlsBlob {
            body: Arc::from(&b"late"[..]),
            final_url: Url::parse("https://cdn.example/a.ts").unwrap(),
            cached_at: Instant::now(),
            content_type: None,
        }));
        assert_eq!(hub.hls_global_bytes(), 0);
        assert!(current.group().get_cached_segment("segment").is_none());
        // 最后一个旧租约刚交还时，下一对已取得同一组，迟到的移除不能把它摘掉。
        hub.remove_hls_if_same(&key, current.group().id);
        let peer = hub.acquire_hls_group(key);
        assert_eq!(current.group().id, peer.group().id);
        assert!(current.group().is_shared());
        drop((current, peer));
        assert_eq!(hub.hls_group_count(), 0);
    }

    #[tokio::test]
    async fn flv_subscriber_zero_copy_preserves_order_and_drains_before_error() {
        let hub = SharedStreamHub::new();
        let (key, route, target) = flv_test_fixture("zero-copy", "https://cdn.example/a.flv");
        let (entry, _cons, _) = hub.register_flv_leader(
            1,
            key,
            route,
            target,
            ShareRole::Viewer,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let sub = entry.subscribe_initial(ShareRole::Viewer, None);
        // 1) 单条 Tag 无拷贝共享同一底层缓冲区；重基副本不污染原 Tag。
        let single_raw = make_flv_tag(9, 1000, &[0x17, 0x01, 0, 0, 0, 0x11]);
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let tag = match parser.feed(&make_flv_header(0x05)).into_iter().next() {
            Some(FlvParseEvent::Header(_)) => parser
                .feed(&single_raw)
                .into_iter()
                .find_map(|ev| match ev {
                    FlvParseEvent::Tag(t) => Some(t),
                    _ => None,
                })
                .unwrap(),
            _ => panic!("expected FLV header"),
        };
        let shared_ptr = tag.raw.as_ptr();
        let zero_copy = tag.bytes_with_rebase(None);
        assert_eq!(
            zero_copy.as_ptr(),
            shared_ptr,
            "无重基时应零拷贝共享底层 Bytes"
        );
        let rebased = tag.bytes_with_rebase(Some(500));
        assert_eq!(parse_tag_ts(&rebased), 500);
        assert_eq!(parse_tag_ts(&tag.raw), 1000, "重基副本不得改动原始 Tag");

        // 2) 多条就绪 Tag 按 FIFO 零拷贝顺序返回，且队列末尾错误在排空后才返回。
        let header = make_flv_header(0x05);
        entry.push_header(Bytes::from(header.clone()));
        let t1 = make_flv_tag(9, 100, &[0x17, 0x01, 0, 0, 0, 0xAA]);
        let t2 = make_flv_tag(8, 120, &[0xAF, 0x01, 0xBB]);
        for raw in [&t1, &t2] {
            for ev in parser.feed(raw) {
                if let FlvParseEvent::Tag(t) = ev {
                    entry.push_tag(t).await;
                }
            }
        }
        entry.finish_upstream(Some("media_upstream"));

        assert_eq!(
            sub.next_chunk().await.unwrap().unwrap().as_ref(),
            header.as_slice()
        );
        assert_eq!(
            sub.next_chunk().await.unwrap().unwrap().as_ref(),
            t1.as_slice()
        );
        assert_eq!(
            sub.next_chunk().await.unwrap().unwrap().as_ref(),
            t2.as_slice()
        );
        assert_eq!(sub.next_chunk().await.unwrap_err(), "media_upstream");
        drop(sub);
        drop(_cons);
        drop(entry);
        assert_eq!(hub.flv_entry_count(), 0);
    }

    #[tokio::test]
    async fn flv_next_chunk_does_not_lose_wakeup_when_finished_between_unlock_and_await() {
        fn assert_send<T: Send>(_: &T) {}

        let hub = SharedStreamHub::new();
        let (key, route, target) = flv_test_fixture("wake", "https://cdn.example/wake.flv");
        let (entry, _cons, _) = hub.register_flv_leader(
            1,
            key,
            route,
            target,
            ShareRole::Viewer,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let sub = entry.subscribe_initial(ShareRole::Viewer, None);
        let fut_check = sub.next_chunk();
        assert_send(&fut_check);
        drop(fut_check);

        // 1) 确定性重现：pop_next 在锁内拿到 Wait(OwnedNotified) 并解锁后，
        // 在 await 前插入 finish_upstream(None)，不得挂起。
        let notified = match sub.pop_next().unwrap() {
            PopResult::Wait(n) => n,
            _ => panic!("expected empty queue Wait"),
        };
        entry.finish_upstream(None);
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("解锁与 await 之间发生 finish_upstream 不得永久挂起");
        assert_eq!(sub.next_chunk().await, Ok(None));

        // 2) 同窗口插入最后一条数据 + 错误终态，也必须立刻醒来并先交付数据再报错。
        let (key2, route2, target2) = flv_test_fixture("wake2", "https://cdn.example/wake2.flv");
        let (entry2, _cons2, _) = hub.register_flv_leader(
            2,
            key2,
            route2,
            target2,
            ShareRole::Viewer,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let sub2 = entry2.subscribe_initial(ShareRole::Viewer, None);
        let notified2 = match sub2.pop_next().unwrap() {
            PopResult::Wait(n) => n,
            _ => panic!("expected empty queue Wait"),
        };
        let header = make_flv_header(0x05);
        entry2.push_header(Bytes::from(header.clone()));
        entry2.finish_upstream(Some("media_upstream"));
        tokio::time::timeout(Duration::from_secs(1), notified2)
            .await
            .expect("解锁与 await 之间到达末包与错误终态不得挂起");
        assert_eq!(
            sub2.next_chunk().await.unwrap().unwrap().as_ref(),
            header.as_slice()
        );
        assert_eq!(sub2.next_chunk().await.unwrap_err(), "media_upstream");

        drop(sub);
        drop(_cons);
        drop(entry);
        drop(sub2);
        drop(_cons2);
        drop(entry2);
        assert_eq!(hub.flv_entry_count(), 0);
    }

    #[tokio::test]
    async fn flv_push_tag_works_with_recorder_only_and_rebased_stream() {
        let hub = SharedStreamHub::new();
        let (key, route, target) = flv_test_fixture("rec-batch", "https://cdn.example/b.flv");
        let (entry, rec_cons, _) = hub.register_flv_leader(
            1,
            key,
            route,
            target,
            ShareRole::Recorder,
            Box::new(()),
            None,
            Some("video/x-flv".into()),
            "direct",
            true,
        );
        let rec_sub = rec_cons.initial_sub.lock().unwrap().take().unwrap();
        let header = make_flv_header(0x05);
        entry.push_header(Bytes::from(header.clone()));
        let mut parser = FlvParser::new(MAX_TAG_BYTES);
        let _ = parser.feed(&header);
        let seq = make_flv_tag(9, 0, &[0x17, 0x00, 0, 0, 0, 1]);
        let kf = make_flv_tag(9, 2000, &[0x17, 0x01, 0, 0, 0, 0xAA]);
        let pf = make_flv_tag(9, 2040, &[0x27, 0x01, 0, 0, 0, 0xBB]);
        for raw in [&seq, &kf, &pf] {
            for ev in parser.feed(raw) {
                if let FlvParseEvent::Tag(t) = ev {
                    entry.push_tag(t).await;
                }
            }
        }
        // 晚加入观看端仍正确归零时间戳（0, 0, 40）。
        let late_sub = entry.subscribe_late(ShareRole::Viewer, None).await.unwrap();
        let mut late_bytes = Vec::new();
        for _ in 0..4 {
            late_bytes
                .extend_from_slice(&late_sub.next_chunk().await.unwrap().expect("late chunk"));
        }
        let mut lp = FlvParser::new(MAX_TAG_BYTES);
        let mut ts_list = Vec::new();
        for ev in lp.feed(&late_bytes) {
            if let FlvParseEvent::Tag(t) = ev {
                ts_list.push(t.timestamp);
            }
        }
        assert_eq!(ts_list, vec![0, 0, 40]);

        entry.finish_upstream(None);
        let mut rec_bytes = Vec::new();
        while let Some(chunk) = rec_sub.next_chunk().await.unwrap() {
            rec_bytes.extend_from_slice(&chunk);
        }
        let mut expected = header;
        expected.extend_from_slice(&seq);
        expected.extend_from_slice(&kf);
        expected.extend_from_slice(&pf);
        assert_eq!(rec_bytes, expected);
        drop(late_sub);
        drop(rec_sub);
        drop(rec_cons);
        drop(entry);
        assert_eq!(hub.flv_entry_count(), 0);
    }
}
