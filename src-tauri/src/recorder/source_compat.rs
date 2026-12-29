//! docs/301 §5.1/§5.2：只换来源格式时，未交付段能否安全合为一份的资格与临时 TS 媒体预检。
//!
//! `eligible` 只判断当前设置与房间生效覆盖是否允许进入延后交付路径；会话归属、实际档位、
//! 编码、来源与两侧设置版本仍由调用方核对。
//!
//! `compatible` 只读两份独立的 MPEG-TS 临时片，不修改媒体、不启动转码。ffprobe 对常见
//! 真实 H.264/AAC TS 可能不输出色彩字段与视频参数集（参数集在带内），因此参数集直接从
//! TS 负载中提取并逐字节比较。探测有时限、输出与读取字节有上限，应用退出时取消；
//! 任何字段缺失、异常或未知组合都保守返回 false，由上层保留独立分段。

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use omnirec_ipc::{RoomRecord, Settings};
use serde_json::Value;
use tokio::io::AsyncReadExt;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const READ_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PROBE_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_PACKETS: usize = 4096;
const AV_OFFSET_TOLERANCE_US: i64 = 50_000;

/// 标准 MPEG-TS 包长与本轮读取上限（对齐整包，约 4 MiB）。
const TS_PACKET_BYTES: usize = 188;
const MAX_TS_HEAD_BYTES: usize = TS_PACKET_BYTES * 22_000;
/// 单个参数集 NAL 与同一文件中不同参数集数量上限。
const MAX_PARAM_NAL_BYTES: usize = 64 * 1024;
const MAX_UNIQUE_PARAM_SETS: usize = 4;

/// 限制同时进行的兼容性探测数量，避免后台预检挤占录制和合并资源。
static PROBE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// 当前设置与房间实际生效配置是否属于允许延后交付的普通源格式保存。
///
/// 房间时长、大小覆盖分别区分“跟随全局（None）”与“明确为 0（关闭）”。标题分割、
/// 有效自动字幕（已启用弹幕并自动导出）、转封装/自定义命令均立即拒绝；手动烧录的
/// 默认参数不影响。两侧设置、应用版本和归属须由调用方另行核对。
pub(super) fn eligible(settings: &Settings, room: &RoomRecord) -> bool {
    if settings.post_mode != crate::settings::POST_MODE_SOURCE {
        return false;
    }
    if settings.split_on_title {
        return false;
    }
    let max_duration = room
        .split_max_duration_sec
        .unwrap_or(i64::from(settings.split_max_duration_sec));
    let max_size = room
        .split_max_size_mb
        .unwrap_or(i64::from(settings.split_max_size_mb));
    if max_duration > 0 || max_size > 0 {
        return false;
    }
    // 自动字幕只有在弹幕录制实际启用时才需要逐段立即导出；不以收到多少消息判断。
    if room.platform != "soop" && settings.record_danmaku && settings.record_danmaku_auto_ass {
        return false;
    }
    // 设置损坏或未知取值不推测兼容性。
    if !matches!(
        settings.record_source_format.as_str(),
        "auto" | "flv" | "hls" | "ts"
    ) {
        return false;
    }
    if !matches!(settings.record_codec.as_str(), "auto" | "h264" | "h265") {
        return false;
    }
    true
}

fn stop_now() -> bool {
    crate::process::shutting_down() || crate::process::probes_stopped()
}

/// 等待应用退出或探测停止；同时以 50ms 粒度轮询 `probes_stopped`，
/// 覆盖只调用 `stop_probes` 的收尾路径。
async fn stop_requested() {
    let mut shutdown = crate::process::subscribe_shutdown();
    loop {
        if stop_now() {
            return;
        }
        tokio::select! {
            _ = shutdown.wait_for(|stopped| *stopped) => return,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

/// 核对两份独立 MPEG-TS 临时片能否不经转码拼为一份。超时、取消、工具/解析失败或
/// 任何未知/特殊参数都返回 false。调用方仍需核对两侧实际档位、来源、编码与设置。
pub(super) async fn compatible(first: &Path, second: &Path) -> bool {
    if stop_now() {
        return false;
    }
    let outcome = tokio::time::timeout(TOTAL_TIMEOUT, async {
        let _permit = tokio::select! {
            _ = stop_requested() => return false,
            permit = PROBE_SLOTS.acquire() => match permit {
                Ok(permit) => permit,
                Err(_) => return false,
            },
        };
        if stop_now() {
            return false;
        }
        let Some(probe) = crate::ffmpeg::probe_binary_async().await else {
            return false;
        };
        if stop_now() {
            return false;
        }
        let (left, right) = tokio::join!(inspect(&probe, first), inspect(&probe, second));
        if stop_now() {
            return false;
        }
        match (left, right) {
            (Some(left), Some(right)) => profiles_compatible(&left, &right),
            _ => false,
        }
    })
    .await;
    matches!(outcome, Ok(true)) && !stop_now()
}

async fn inspect(probe: &str, path: &Path) -> Option<MediaProfile> {
    let (value, raw) = tokio::join!(probe_file(probe, path), read_ts_head(path));
    let value = value?;
    let raw = raw?;
    if stop_now() {
        return None;
    }
    let mut parsed = parse_probe(&value)?;
    let sets = extract_parameter_sets(&raw, parsed.video_pid, &parsed.profile.video_codec)?;
    parsed.profile.param_sets = Some(sets);
    Some(parsed.profile)
}

async fn read_capped(
    reader: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut limited = reader.take((limit as u64).saturating_add(1));
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).await?;
    if buf.len() > limit {
        return Err(std::io::Error::other("ffprobe output exceeds limit"));
    }
    Ok(buf)
}

/// 有界读取并解析 ffprobe JSON；输出、错误输出、运行时间与取消均受约束。
async fn probe_file(probe: &str, path: &Path) -> Option<Value> {
    if stop_now() {
        return None;
    }
    let mut command = crate::process::background_async(probe);
    command
        .args([
            "-v",
            "error",
            "-hide_banner",
            "-protocol_whitelist",
            "file",
            "-probesize",
            "5242880",
            "-analyzeduration",
            "3000000",
            "-read_intervals",
            "%+2.000000",
            "-show_format",
            "-show_streams",
            "-show_packets",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    crate::process::track_child(&child);
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return None;
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return None;
    };
    let outcome = {
        let work = async {
            let out = read_capped(stdout, MAX_PROBE_BYTES);
            let err = read_capped(stderr, MAX_STDERR_BYTES);
            tokio::try_join!(out, err, child.wait()).ok()
        };
        tokio::select! {
            _ = stop_requested() => None,
            _ = tokio::time::sleep(PROBE_TIMEOUT) => None,
            result = work => result,
        }
    };
    let Some((stdout, stderr, status)) = outcome else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return None;
    };
    if stop_now() || !status.success() || !stderr.is_empty() || stdout.len() > MAX_PROBE_BYTES {
        return None;
    }
    serde_json::from_slice(&stdout).ok()
}

async fn read_ts_head(path: &Path) -> Option<Vec<u8>> {
    let work = async {
        let file = tokio::fs::File::open(path).await.ok()?;
        let meta = file.metadata().await.ok()?;
        if !meta.is_file() || meta.len() < (TS_PACKET_BYTES * 2) as u64 {
            return None;
        }
        let cap = meta.len().min(MAX_TS_HEAD_BYTES as u64) as usize;
        let mut buf = Vec::with_capacity(cap);
        let mut limited = file.take(MAX_TS_HEAD_BYTES as u64);
        limited.read_to_end(&mut buf).await.ok()?;
        Some(buf)
    };
    tokio::select! {
        _ = stop_requested() => None,
        _ = tokio::time::sleep(READ_TIMEOUT) => None,
        result = work => result,
    }
}

// ---------------------------- ffprobe JSON 解析 ----------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct ColorInfo {
    range: String,
    space: String,
    transfer: String,
    primaries: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrameRate {
    r: Option<String>,
    avg: Option<String>,
    effective: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParamSets {
    /// HEVC 的 VPS；H.264 为 None。
    vps: Option<Vec<u8>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MediaProfile {
    video_codec: String,
    video_profile: String,
    video_level: i64,
    /// 已按旋转矫正的显示宽高。
    width: u32,
    height: u32,
    coded_width: u32,
    coded_height: u32,
    rotation: i32,
    pix_fmt: String,
    sample_aspect: String,
    frame_rate: FrameRate,
    field_order: String,
    color: ColorInfo,
    video_time_base: String,
    param_sets: Option<ParamSets>,
    audio_codec: String,
    audio_profile: String,
    audio_sample_rate: u32,
    audio_channels: u32,
    audio_layout: String,
    audio_time_base: String,
    /// 首个音频包 PTS 减首个视频包 PTS。
    av_offset_us: i64,
}

struct ParsedProbe {
    profile: MediaProfile,
    video_pid: u16,
}

fn json_text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// 小写规范化；缺失、N/A、unknown 等统一视为空。
fn json_clean(value: &Value, key: &str) -> String {
    let text = json_text(value, key).to_ascii_lowercase();
    match text.as_str() {
        "" | "n/a" | "unknown" | "unspecified" | "reserved" | "none" => String::new(),
        _ => text,
    }
}

fn json_u64(value: &Value, key: &str) -> Option<u64> {
    match value.get(key)? {
        Value::Number(number) => {
            if let Some(raw) = number.as_u64() {
                return Some(raw);
            }
            let raw = number.as_f64()?;
            (raw.is_finite() && raw.fract() == 0.0 && (0.0..=u64::MAX as f64).contains(&raw))
                .then_some(raw as u64)
        }
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn json_i64(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(number) => {
            if let Some(raw) = number.as_i64() {
                return Some(raw);
            }
            let raw = number.as_f64()?;
            (raw.is_finite()
                && raw.fract() == 0.0
                && (i64::MIN as f64..=i64::MAX as f64).contains(&raw))
            .then_some(raw as i64)
        }
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn json_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn seconds_to_us(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() {
        return None;
    }
    let us = (seconds * 1_000_000.0).round();
    if !us.is_finite() || us < i64::MIN as f64 || us > i64::MAX as f64 {
        return None;
    }
    Some(us as i64)
}

fn json_seconds_us(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(number) => seconds_to_us(number.as_f64()?),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() || text.eq_ignore_ascii_case("N/A") {
                return None;
            }
            seconds_to_us(text.parse::<f64>().ok()?)
        }
        _ => None,
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// 将 `n/d` 或 `n:d` 约分为 `n/d`；无效或非正返回 `None`。
fn canonical_ratio(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (num, den) = raw.split_once(['/', ':'])?;
    let num: i64 = num.trim().parse().ok()?;
    let den: i64 = den.trim().parse().ok()?;
    if num <= 0 || den <= 0 {
        return None;
    }
    let (num, den) = (num as u64, den as u64);
    let divisor = gcd(num, den);
    Some(format!("{}/{}", num / divisor, den / divisor))
}

fn sample_aspect(stream: &Value) -> Option<String> {
    let raw = json_text(stream, "sample_aspect_ratio");
    let lower = raw.to_ascii_lowercase();
    if lower.is_empty()
        || lower == "n/a"
        || lower == "unknown"
        || lower.starts_with("0:")
        || lower.starts_with("0/")
    {
        return Some("1/1".to_string());
    }
    canonical_ratio(&raw)
}

fn normalized_rotation(stream: &Value) -> Option<i32> {
    let mut raw: Option<f64> = None;
    if let Some(list) = stream.get("side_data_list").and_then(Value::as_array) {
        for side in list {
            if let Some(rotation) = side.get("rotation").and_then(json_f64) {
                raw = Some(rotation);
                break;
            }
        }
    }
    if raw.is_none() {
        raw = stream
            .get("tags")
            .and_then(Value::as_object)
            .and_then(|tags| {
                tags.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("rotate"))
                    .and_then(|(_, value)| json_f64(value))
            });
    }
    let Some(raw) = raw else { return Some(0) };
    if !raw.is_finite() {
        return None;
    }
    let rounded = raw.round();
    if (raw - rounded).abs() > 0.01 {
        return None;
    }
    let degrees = rounded as i64;
    if degrees % 90 != 0 {
        return None;
    }
    Some(((degrees % 360 + 360) % 360) as i32)
}

fn side_data_mentions(stream: &Value, needles: &[&str]) -> bool {
    stream
        .get("side_data_list")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|side| {
                let kind = json_text(side, "side_data_type").to_ascii_lowercase();
                needles.iter().any(|needle| kind.contains(needle))
            })
        })
}

fn has_dovi_record(stream: &Value) -> bool {
    stream
        .get("side_data_list")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|side| side.get("dv_profile").is_some() || side.get("dv_level").is_some())
        })
}

fn special_video(stream: &Value) -> bool {
    let transfer = json_clean(stream, "color_transfer");
    let primaries = json_clean(stream, "color_primaries");
    let space = json_clean(stream, "color_space");
    let tag = json_clean(stream, "codec_tag_string");
    matches!(
        transfer.as_str(),
        "smpte2084" | "arib-std-b67" | "smpte428" | "bt2020-10" | "bt2020-12"
    ) || primaries == "bt2020"
        || matches!(space.as_str(), "bt2020nc" | "bt2020c")
        || matches!(tag.as_str(), "dvh1" | "dvhe" | "dvav" | "dva1" | "dav1")
        || has_dovi_record(stream)
        || side_data_mentions(
            stream,
            &[
                "dovi",
                "dolby vision",
                "hdr10",
                "hdr dynamic",
                "mastering display",
                "content light level",
            ],
        )
}

fn parse_color(stream: &Value) -> Option<ColorInfo> {
    if special_video(stream) {
        return None;
    }
    let range = json_clean(stream, "color_range");
    // 首版只接受未声明或标准 limited；full/pc 等特殊范围留给独立分段。
    if !range.is_empty() && range != "tv" {
        return None;
    }
    let space = json_clean(stream, "color_space");
    let transfer = json_clean(stream, "color_transfer");
    let primaries = json_clean(stream, "color_primaries");
    if matches!(
        transfer.as_str(),
        "smpte2084" | "arib-std-b67" | "smpte428" | "bt2020-10" | "bt2020-12"
    ) || primaries == "bt2020"
        || matches!(space.as_str(), "bt2020nc" | "bt2020c")
    {
        return None;
    }
    Some(ColorInfo {
        range,
        space,
        transfer,
        primaries,
    })
}

fn parse_frame_rate(stream: &Value) -> Option<FrameRate> {
    let r = canonical_ratio(&json_text(stream, "r_frame_rate"));
    let avg = canonical_ratio(&json_text(stream, "avg_frame_rate"));
    let effective = avg.clone().or_else(|| r.clone())?;
    Some(FrameRate { r, avg, effective })
}

fn parse_ts_pid(stream: &Value) -> Option<u16> {
    let raw = json_text(stream, "id");
    let raw = raw.trim();
    let (digits, radix) = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None => (raw, 10),
    };
    u16::from_str_radix(digits, radix)
        .ok()
        .filter(|pid| *pid > 0 && *pid <= 0x1FFF)
}

fn packet_start_us(packet: &Value, require_key: bool) -> Option<i64> {
    let flags = json_text(packet, "flags");
    if flags.contains('C') || flags.contains('D') {
        return None;
    }
    if require_key && !flags.contains('K') {
        return None;
    }
    json_seconds_us(packet, "pts_time")
}

fn parse_probe(value: &Value) -> Option<ParsedProbe> {
    let format = value.get("format")?;
    let format_name = json_text(format, "format_name").to_ascii_lowercase();
    if !format_name.split(',').any(|name| name.trim() == "mpegts") {
        return None;
    }
    let streams = value.get("streams")?.as_array()?;
    let mut video: Option<(&Value, u64)> = None;
    let mut audio: Option<(&Value, u64)> = None;
    let mut video_count: u32 = 0;
    let mut audio_count: u32 = 0;
    for stream in streams {
        match json_text(stream, "codec_type")
            .to_ascii_lowercase()
            .as_str()
        {
            "video" => {
                let attached = stream
                    .pointer("/disposition/attached_pic")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    == 1;
                if attached {
                    continue;
                }
                video_count = video_count.checked_add(1)?;
                if video_count != 1 {
                    return None;
                }
                let index = json_u64(stream, "index")?;
                video = Some((stream, index));
            }
            "audio" => {
                audio_count = audio_count.checked_add(1)?;
                if audio_count != 1 {
                    return None;
                }
                let index = json_u64(stream, "index")?;
                audio = Some((stream, index));
            }
            // 额外字幕/数据轨无法保证无损进入最终源容器，保守拒绝。
            _ => return None,
        }
    }
    let (video_stream, video_index) = video?;
    let (audio_stream, audio_index) = audio?;

    let video_codec = json_clean(video_stream, "codec_name");
    if !matches!(video_codec.as_str(), "h264" | "hevc") {
        return None;
    }
    let video_profile = json_clean(video_stream, "profile");
    if video_profile.is_empty() {
        return None;
    }
    let video_level = json_i64(video_stream, "level").filter(|level| *level > 0)?;
    let width = u32::try_from(json_u64(video_stream, "width")?)
        .ok()
        .filter(|value| *value > 0)?;
    let height = u32::try_from(json_u64(video_stream, "height")?)
        .ok()
        .filter(|value| *value > 0)?;
    let coded_width = json_u64(video_stream, "coded_width")
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(width);
    let coded_height = json_u64(video_stream, "coded_height")
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(height);
    let rotation = normalized_rotation(video_stream)?;
    if !matches!(rotation, 0 | 90 | 180 | 270) {
        return None;
    }
    let (width, height) = if matches!(rotation, 90 | 270) {
        (height, width)
    } else {
        (width, height)
    };
    let pix_fmt = json_clean(video_stream, "pix_fmt");
    // 首版只接受常见的 8-bit 4:2:0；高位深、4:2:2/4:4:4、全范围等保留分段。
    if pix_fmt != "yuv420p" {
        return None;
    }
    let sample_aspect = sample_aspect(video_stream)?;
    let frame_rate = parse_frame_rate(video_stream)?;
    let field_order = json_clean(video_stream, "field_order");
    if field_order.is_empty() {
        return None;
    }
    let color = parse_color(video_stream)?;
    let video_time_base = canonical_ratio(&json_text(video_stream, "time_base"))?;
    let video_pid = parse_ts_pid(video_stream)?;

    let audio_codec = json_clean(audio_stream, "codec_name");
    if audio_codec != "aac" || side_data_mentions(audio_stream, &["dolby", "atmos"]) {
        return None;
    }
    let audio_profile = json_clean(audio_stream, "profile");
    if audio_profile.is_empty() {
        return None;
    }
    let audio_sample_rate = u32::try_from(json_u64(audio_stream, "sample_rate")?)
        .ok()
        .filter(|value| *value > 0)?;
    let audio_channels = u32::try_from(json_u64(audio_stream, "channels")?)
        .ok()
        .filter(|value| *value > 0)?;
    let mut audio_layout = json_clean(audio_stream, "channel_layout");
    if audio_layout.is_empty() {
        audio_layout = match audio_channels {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            _ => return None,
        };
    }
    let audio_time_base = canonical_ratio(&json_text(audio_stream, "time_base"))?;

    let packets = value.get("packets")?.as_array()?;
    if packets.is_empty() || packets.len() > MAX_PACKETS {
        return None;
    }
    let mut first_video: Option<&Value> = None;
    let mut first_audio: Option<&Value> = None;
    for packet in packets {
        let index = json_u64(packet, "stream_index")?;
        if index == video_index {
            if first_video.is_none() {
                first_video = Some(packet);
            }
        } else if index == audio_index {
            if first_audio.is_none() {
                first_audio = Some(packet);
            }
        } else {
            return None;
        }
    }
    // 独立起播能力：视频必须从关键帧开始，首包不得残缺/丢弃，音频首包必须可用。
    let video_pts = packet_start_us(first_video?, true)?;
    let audio_pts = packet_start_us(first_audio?, false)?;
    let av_offset_us = audio_pts.saturating_sub(video_pts);

    Some(ParsedProbe {
        video_pid,
        profile: MediaProfile {
            video_codec,
            video_profile,
            video_level,
            width,
            height,
            coded_width,
            coded_height,
            rotation,
            pix_fmt,
            sample_aspect,
            frame_rate,
            field_order,
            color,
            video_time_base,
            param_sets: None,
            audio_codec,
            audio_profile,
            audio_sample_rate,
            audio_channels,
            audio_layout,
            audio_time_base,
            av_offset_us,
        },
    })
}

fn profiles_compatible(a: &MediaProfile, b: &MediaProfile) -> bool {
    let av_ok = (i128::from(a.av_offset_us) - i128::from(b.av_offset_us)).abs()
        <= i128::from(AV_OFFSET_TOLERANCE_US);
    let same = a.param_sets.is_some()
        && a.param_sets == b.param_sets
        && a.video_codec == b.video_codec
        && a.video_profile == b.video_profile
        && a.video_level == b.video_level
        && a.width == b.width
        && a.height == b.height
        && a.coded_width == b.coded_width
        && a.coded_height == b.coded_height
        && a.rotation == b.rotation
        && a.pix_fmt == b.pix_fmt
        && a.sample_aspect == b.sample_aspect
        && a.frame_rate == b.frame_rate
        && a.field_order == b.field_order
        && a.color == b.color
        && a.video_time_base == b.video_time_base
        && a.audio_codec == b.audio_codec
        && a.audio_profile == b.audio_profile
        && a.audio_sample_rate == b.audio_sample_rate
        && a.audio_channels == b.audio_channels
        && a.audio_layout == b.audio_layout
        && a.audio_time_base == b.audio_time_base;
    same && av_ok
}

// ---------------------------- MPEG-TS 参数集提取 ----------------------------

/// 提取视频 PID 的 PES 负载（Annex B 基本流），只处理标准 188 字节 TS 包。
fn extract_video_es(raw: &[u8], pid: u16) -> Option<Vec<u8>> {
    if raw.len() < TS_PACKET_BYTES * 2 || pid == 0 || pid > 0x1FFF {
        return None;
    }
    let packets = raw.len() / TS_PACKET_BYTES;
    if packets < 2 {
        return None;
    }
    let mut es = Vec::with_capacity(raw.len());
    let mut skip = 0usize;
    let mut saw_payload = false;
    let mut saw_pes = false;
    for index in 0..packets {
        let packet = &raw[index * TS_PACKET_BYTES..(index + 1) * TS_PACKET_BYTES];
        if packet[0] != 0x47 || packet[3] & 0xC0 != 0 {
            return None;
        }
        let packet_pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
        let afc = (packet[3] >> 4) & 0x03;
        if afc == 0 {
            return None;
        }
        let mut pos = 4usize;
        if afc & 0x02 != 0 {
            if pos >= packet.len() {
                return None;
            }
            let adaptation_len = packet[4] as usize;
            pos = 5usize.checked_add(adaptation_len)?;
            if pos > TS_PACKET_BYTES {
                return None;
            }
        }
        if packet_pid != pid || afc & 0x01 == 0 || pos >= TS_PACKET_BYTES {
            continue;
        }
        let payload = &packet[pos..];
        if payload.is_empty() {
            continue;
        }
        let pusi = packet[1] & 0x40 != 0;
        if pusi {
            if payload.len() < 9 || payload[0..3] != [0, 0, 1] {
                return None;
            }
            let stream_id = payload[3];
            if !(0xE0..=0xEF).contains(&stream_id) || payload[6] & 0x30 != 0 {
                return None;
            }
            saw_pes = true;
            let header_len = payload[8] as usize;
            let data_start = 9usize.checked_add(header_len)?;
            if data_start <= payload.len() {
                es.extend_from_slice(&payload[data_start..]);
                skip = 0;
            } else {
                // 极少数 PES 头跨越 TS 包边界：记录剩余待跳过字节。
                skip = data_start - payload.len();
            }
        } else if skip > 0 {
            let take = skip.min(payload.len());
            skip -= take;
            if take < payload.len() {
                es.extend_from_slice(&payload[take..]);
            }
        } else {
            es.extend_from_slice(payload);
        }
        if !es.is_empty() {
            saw_payload = true;
        }
        if es.len() > MAX_TS_HEAD_BYTES {
            return None;
        }
    }
    if !saw_payload || !saw_pes || es.is_empty() {
        return None;
    }
    Some(es)
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index + 3 <= data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            return Some((index, index + 3));
        }
        index += 1;
    }
    None
}

fn insert_param(set: &mut BTreeSet<Vec<u8>>, bytes: &[u8]) -> Option<()> {
    if bytes.len() < 2 || bytes.len() > MAX_PARAM_NAL_BYTES {
        return None;
    }
    set.insert(bytes.to_vec());
    (set.len() <= MAX_UNIQUE_PARAM_SETS).then_some(())
}

fn single_param(set: BTreeSet<Vec<u8>>) -> Option<Vec<u8>> {
    if set.len() != 1 {
        return None;
    }
    set.into_iter().next()
}

/// 从 TS 视频基本流中不重复地提取 VPS/SPS/PPS 并逐字节比较。
/// 忽略末尾可能因限量读取而不完整的 NAL；常见流在首个 IDR 前都有完整参数集。
fn extract_parameter_sets(raw: &[u8], pid: u16, codec: &str) -> Option<ParamSets> {
    if !matches!(codec, "h264" | "hevc") {
        return None;
    }
    let es = extract_video_es(raw, pid)?;
    let mut vps = BTreeSet::new();
    let mut sps = BTreeSet::new();
    let mut pps = BTreeSet::new();
    let (_, mut nal_start) = find_start_code(&es, 0)?;
    while let Some((next_pattern, next_start)) = find_start_code(&es, nal_start) {
        let mut nal = &es[nal_start..next_pattern];
        while nal.last() == Some(&0) {
            nal = &nal[..nal.len() - 1];
        }
        if !nal.is_empty() {
            if nal[0] & 0x80 != 0 {
                return None;
            }
            match codec {
                "h264" => match nal[0] & 0x1F {
                    7 => insert_param(&mut sps, nal)?,
                    8 => insert_param(&mut pps, nal)?,
                    _ => {}
                },
                "hevc" => {
                    if nal.len() < 2 {
                        return None;
                    }
                    match (nal[0] >> 1) & 0x3F {
                        32 => insert_param(&mut vps, nal)?,
                        33 => insert_param(&mut sps, nal)?,
                        34 => insert_param(&mut pps, nal)?,
                        _ => {}
                    }
                }
                _ => return None,
            }
        }
        nal_start = next_start;
    }
    match codec {
        "h264" => Some(ParamSets {
            vps: None,
            sps: single_param(sps)?,
            pps: single_param(pps)?,
        }),
        "hevc" => Some(ParamSets {
            vps: Some(single_param(vps)?),
            sps: single_param(sps)?,
            pps: single_param(pps)?,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn room() -> RoomRecord {
        RoomRecord {
            soop_start_source: None,
            id: "r1".into(),
            platform: "bilibili".into(),
            room_key: "1".into(),
            canonical_url: "https://live.bilibili.com/1".into(),
            title: String::new(),
            host_name: String::new(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            auto_record: true,
            monitor_paused: false,
            record_qn: 0,
            view_qn: 0,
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
            note: String::new(),
            tags: String::new(),
            title_include: None,
            title_exclude: None,
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: 0,
            updated_at: 0,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: None,
            removed_at: None,
        }
    }

    #[test]
    fn eligible_respects_immediate_processing_and_split_settings() {
        let room = room();
        let base = crate::settings::defaults();
        assert!(eligible(&base, &room), "默认弹幕、普通源保存应允许");

        let mut settings = base.clone();
        settings.split_on_title = true;
        assert!(!eligible(&settings, &room));

        let mut settings = base.clone();
        settings.split_max_duration_sec = 60;
        assert!(!eligible(&settings, &room));
        let mut overridden = room.clone();
        overridden.split_max_duration_sec = Some(0);
        assert!(eligible(&settings, &overridden), "房间明确为 0 应覆盖全局");

        let mut settings = base.clone();
        settings.split_max_size_mb = 128;
        assert!(!eligible(&settings, &room));
        let mut overridden = room.clone();
        overridden.split_max_size_mb = Some(0);
        assert!(eligible(&settings, &overridden));

        let mut limited_room = room.clone();
        limited_room.split_max_duration_sec = Some(60);
        assert!(!eligible(&base, &limited_room));
        limited_room.split_max_duration_sec = Some(0);
        limited_room.split_max_size_mb = Some(64);
        assert!(!eligible(&base, &limited_room));

        let mut settings = base.clone();
        settings.post_mode = crate::settings::POST_MODE_CONVERT.into();
        assert!(!eligible(&settings, &room));
        settings.post_mode = crate::settings::POST_MODE_CUSTOM.into();
        assert!(!eligible(&settings, &room));

        let mut settings = base.clone();
        settings.record_danmaku_auto_ass = true;
        assert!(!eligible(&settings, &room), "启用弹幕并自动导出 ASS 应阻止");
        settings.record_danmaku = false;
        assert!(eligible(&settings, &room), "未启用弹幕时自动导出开关不生效");
        settings.record_danmaku_auto_ass = false;
        settings.record_codec = "av1".into();
        assert!(!eligible(&settings, &room));
        settings.record_codec = "h265".into();
        settings.record_source_format = "ts".into();
        assert!(eligible(&settings, &room));
        settings.record_source_format = "dash".into();
        assert!(!eligible(&settings, &room));
    }

    fn sample_sets(sps: &[u8], pps: &[u8]) -> ParamSets {
        ParamSets {
            vps: None,
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        }
    }

    /// 常见真实 H.264/AAC TS 的 ffprobe 输出：未声明色彩字段，也不依赖 extradata。
    fn base_probe() -> Value {
        json!({
            "format": {
                "format_name": "mpegts",
                "start_time": "1.400000",
                "duration": "2.000000"
            },
            "streams": [
                {
                    "index": 0,
                    "id": "0x100",
                    "codec_type": "video",
                    "codec_name": "h264",
                    "profile": "High",
                    "level": 41,
                    "width": 1920,
                    "height": 1080,
                    "coded_width": 1920,
                    "coded_height": 1080,
                    "pix_fmt": "yuv420p",
                    "sample_aspect_ratio": "1:1",
                    "r_frame_rate": "25/1",
                    "avg_frame_rate": "25/1",
                    "field_order": "progressive",
                    "time_base": "1/90000",
                    "has_b_frames": 2
                },
                {
                    "index": 1,
                    "id": "0x101",
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "profile": "LC",
                    "sample_rate": "48000",
                    "channels": 2,
                    "channel_layout": "stereo",
                    "time_base": "1/90000"
                }
            ],
            "packets": [
                {"stream_index": 1, "pts_time": "1.420000", "dts_time": "1.420000", "flags": "K__"},
                {"stream_index": 0, "pts_time": "1.400000", "dts_time": "1.400000", "flags": "K__"},
                {"stream_index": 0, "pts_time": "1.440000", "dts_time": "1.440000", "flags": "___"}
            ]
        })
    }

    fn profile(value: Value, sets: ParamSets) -> MediaProfile {
        let mut parsed = parse_probe(&value).expect("fixture 应可解析");
        assert_eq!(parsed.video_pid, 0x100);
        parsed.profile.param_sets = Some(sets);
        parsed.profile
    }

    fn shifted_probe(start_sec: f64, audio_offset: f64) -> Value {
        let mut value = base_probe();
        let video = format!("{start_sec:.6}");
        let audio = format!("{:.6}", start_sec + audio_offset);
        let video_next = format!("{:.6}", start_sec + 0.040);
        value["format"]["start_time"] = json!(video);
        value["streams"][0]["time_base"] = json!("1/90000");
        value["packets"][0]["pts_time"] = json!(audio);
        value["packets"][0]["dts_time"] = json!(audio);
        value["packets"][1]["pts_time"] = json!(video);
        value["packets"][1]["dts_time"] = json!(video);
        value["packets"][2]["pts_time"] = json!(video_next);
        value["packets"][2]["dts_time"] = json!(video_next);
        value
    }

    fn assert_changed_rejected(mutate: impl FnOnce(&mut Value)) {
        let sets = sample_sets(&[0x64, 0x00, 0x1F, 0xAC], &[0xCE, 0x3C, 0x80]);
        let left = profile(base_probe(), sets.clone());
        let mut value = base_probe();
        mutate(&mut value);
        let right = parse_probe(&value).map(|mut parsed| {
            parsed.profile.param_sets = Some(sets);
            parsed.profile
        });
        let accepted = right.is_some_and(|right| profiles_compatible(&left, &right));
        assert!(!accepted, "变化必须拒绝");
    }

    #[test]
    fn common_h264_aac_ts_without_color_or_extradata_is_compatible() {
        let sps: &[u8] = &[0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9];
        let pps: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
        let raw = ts_with_video(0x100, 0xE0, &nal_stream(&[sps, pps, idr]));
        let sets = extract_parameter_sets(&raw, 0x100, "h264").expect("应提取到参数集");
        let first = profile(base_probe(), sets.clone());
        assert_eq!(
            first.color,
            ColorInfo {
                range: String::new(),
                space: String::new(),
                transfer: String::new(),
                primaries: String::new(),
            }
        );
        let second = profile(shifted_probe(9.0, 0.020), sets.clone());
        assert!(profiles_compatible(&first, &second));

        // 音画偏移允许 50ms 内差异，边界外拒绝。
        let boundary = profile(shifted_probe(9.0, 0.070), sets.clone());
        assert!(profiles_compatible(&first, &boundary));
        let too_far = profile(shifted_probe(9.0, 0.070001), sets);
        assert!(!profiles_compatible(&first, &too_far));
    }

    #[test]
    fn missing_color_or_layout_defaults_do_not_blindly_accept_other_values() {
        let sets = sample_sets(&[0x64, 0x00, 0x1F, 0xAC], &[0xCE, 0x3C, 0x80]);
        let left = profile(base_probe(), sets.clone());

        // 一侧明确 bt709、另一侧未声明：不能证明一致，拒绝。
        let mut explicit = base_probe();
        explicit["streams"][0]["color_space"] = json!("bt709");
        let right = parse_probe(&explicit).unwrap();
        let mut right = right.profile;
        right.param_sets = Some(sets.clone());
        assert!(!profiles_compatible(&left, &right));

        // 两侧都明确同值则接受，但 HDR/全范围/深色仍拒绝。
        let mut both_explicit = base_probe();
        for key in [
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ] {
            both_explicit["streams"][0][key] = match key {
                "color_range" => json!("tv"),
                _ => json!("bt709"),
            };
        }
        let right = profile(both_explicit, sets.clone());
        assert!(
            !profiles_compatible(&left, &right),
            "空色彩与明确 bt709 不可直接等同"
        );
        let mut both_tv = base_probe();
        for key in [
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ] {
            both_tv["streams"][0][key] = match key {
                "color_range" => json!("tv"),
                _ => json!("bt709"),
            };
        }
        let a = profile(both_tv.clone(), sets.clone());
        let b = profile(both_tv, sets.clone());
        assert!(profiles_compatible(&a, &b));

        // channel_layout 缺失时只按 1/2 声道推导标准布局。
        let mut no_layout = base_probe();
        no_layout["streams"][1]
            .as_object_mut()
            .unwrap()
            .remove("channel_layout");
        let right = profile(no_layout, sets.clone());
        assert!(profiles_compatible(&left, &right));

        assert_changed_rejected(|v| v["streams"][0]["color_range"] = json!("pc"));
        assert_changed_rejected(|v| v["streams"][0]["color_transfer"] = json!("smpte2084"));
        assert_changed_rejected(|v| v["streams"][0]["color_primaries"] = json!("bt2020"));
        assert_changed_rejected(|v| v["streams"][0]["color_space"] = json!("bt2020nc"));
        assert_changed_rejected(|v| v["streams"][0]["color_space"] = json!("bt709"));
    }

    #[test]
    fn mismatched_audio_video_parameters_and_tracks_are_rejected() {
        assert_changed_rejected(|v| v["format"]["format_name"] = json!("mp4"));
        assert_changed_rejected(|v| v["streams"][0]["width"] = json!(1280));
        assert_changed_rejected(|v| v["streams"][0]["height"] = json!(720));
        assert_changed_rejected(|v| v["streams"][0]["coded_width"] = json!(1280));
        assert_changed_rejected(|v| v["streams"][0]["pix_fmt"] = json!("yuv420p10le"));
        assert_changed_rejected(|v| v["streams"][0]["pix_fmt"] = json!("yuv422p"));
        assert_changed_rejected(|v| v["streams"][0]["profile"] = json!("Main"));
        assert_changed_rejected(|v| v["streams"][0]["level"] = json!(40));
        assert_changed_rejected(|v| v["streams"][0]["sample_aspect_ratio"] = json!("4:3"));
        assert_changed_rejected(|v| v["streams"][0]["avg_frame_rate"] = json!("30000/1001"));
        assert_changed_rejected(|v| v["streams"][0]["field_order"] = json!("tt"));
        assert_changed_rejected(|v| v["streams"][0]["time_base"] = json!("1/1000"));
        assert_changed_rejected(|v| {
            v["streams"][0]["side_data_list"] =
                json!([{"side_data_type": "Display Matrix", "rotation": -90}])
        });
        assert_changed_rejected(|v| v["streams"][0]["codec_name"] = json!("hevc"));
        assert_changed_rejected(|v| v["streams"][1]["profile"] = json!("HE-AAC"));
        assert_changed_rejected(|v| v["streams"][1]["sample_rate"] = json!("44100"));
        assert_changed_rejected(|v| v["streams"][1]["channels"] = json!(1));
        assert_changed_rejected(|v| v["streams"][1]["channel_layout"] = json!("5.1"));
        assert_changed_rejected(|v| v["streams"][1]["time_base"] = json!("1/48000"));
        assert_changed_rejected(|v| {
            v["streams"].as_array_mut().unwrap().remove(1);
        });
        assert_changed_rejected(|v| {
            let mut second = v["streams"][1].clone();
            second["index"] = json!(2);
            second["id"] = json!("0x102");
            v["streams"].as_array_mut().unwrap().push(second);
        });
        assert_changed_rejected(|v| {
            let mut second = v["streams"][0].clone();
            second["index"] = json!(2);
            second["id"] = json!("0x102");
            v["streams"].as_array_mut().unwrap().push(second);
        });
        assert_changed_rejected(|v| {
            v["streams"].as_array_mut().unwrap().push(json!({
                "index": 2,
                "id": "0x102",
                "codec_type": "subtitle"
            }));
        });
        assert_changed_rejected(|v| {
            v["packets"].as_array_mut().unwrap().remove(0);
        });
        assert_changed_rejected(|v| v["packets"][1]["flags"] = json!("___"));
        assert_changed_rejected(|v| v["packets"][1]["flags"] = json!("KC_"));
        assert_changed_rejected(|v| v["packets"][0]["flags"] = json!("KD_"));
        assert_changed_rejected(|v| v["packets"][0]["pts_time"] = json!("1.480000"));
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> [u8; TS_PACKET_BYTES] {
        assert!(payload.len() <= 184);
        let mut packet = [0xFFu8; TS_PACKET_BYTES];
        packet[0] = 0x47;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = (pid & 0xFF) as u8;
        if payload.len() == 184 {
            packet[3] = 0x10;
            packet[4..].copy_from_slice(payload);
        } else {
            packet[3] = 0x30;
            let adaptation_len = 183 - payload.len();
            packet[4] = adaptation_len as u8;
            if adaptation_len >= 1 {
                packet[5] = 0;
                for byte in &mut packet[6..5 + adaptation_len] {
                    *byte = 0xFF;
                }
            }
            let start = 5 + adaptation_len;
            packet[start..start + payload.len()].copy_from_slice(payload);
        }
        packet
    }

    fn ts_with_video(pid: u16, stream_id: u8, es: &[u8]) -> Vec<u8> {
        let mut pes = vec![0, 0, 1, stream_id, 0, 0, 0x80, 0, 0];
        pes.extend_from_slice(es);
        let mut out = ts_packet(0x1fff, false, &[0xff; 184]).to_vec();
        for (index, chunk) in pes.chunks(184).enumerate() {
            out.extend_from_slice(&ts_packet(pid, index == 0, chunk));
        }
        out
    }

    fn nal_stream(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    #[test]
    fn extracts_h264_parameter_sets_from_ts_and_requires_exact_match() {
        let sps = &[0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9];
        let pps = &[0x68, 0xCE, 0x3C, 0x80];
        let idr = &[0x65, 0x88, 0x84, 0x21];
        let raw = ts_with_video(0x100, 0xE0, &nal_stream(&[sps, pps, idr]));
        let sets = extract_parameter_sets(&raw, 0x100, "h264").expect("应提取到参数集");
        assert_eq!(sets, sample_sets(sps, pps));
        assert!(extract_parameter_sets(&raw, 0x101, "h264").is_none());
        assert!(extract_parameter_sets(&raw, 0x100, "h264").is_some());

        let other_sps = &[0x67, 0x64, 0x00, 0x1F, 0xAC, 0xDA];
        let other = ts_with_video(0x100, 0xE0, &nal_stream(&[other_sps, pps, idr]));
        let other_sets = extract_parameter_sets(&other, 0x100, "h264").unwrap();
        assert_ne!(sets, other_sets);
        let left = profile(base_probe(), sets);
        let right = profile(base_probe(), other_sets);
        assert!(!profiles_compatible(&left, &right));

        // 缺少 SPS/PPS、存在多组不同参数集或非标准 TS 均拒绝。
        let no_params = ts_with_video(0x100, 0xE0, &nal_stream(&[idr]));
        assert!(extract_parameter_sets(&no_params, 0x100, "h264").is_none());
        let multi = ts_with_video(0x100, 0xE0, &nal_stream(&[sps, pps, other_sps, pps, idr]));
        assert!(extract_parameter_sets(&multi, 0x100, "h264").is_none());
        let mut bad_sync = raw;
        bad_sync[0] = 0;
        assert!(extract_parameter_sets(&bad_sync, 0x100, "h264").is_none());
    }

    #[test]
    fn extracts_hevc_parameter_sets_and_rejects_incomplete_sets() {
        let vps = &[0x40, 0x01, 0x0C, 0x01];
        let sps = &[0x42, 0x01, 0x01, 0x01, 0x60];
        let pps = &[0x44, 0x01, 0xC1];
        let idr = &[0x26, 0x01, 0xAF];
        let raw = ts_with_video(0x100, 0xE0, &nal_stream(&[vps, sps, pps, idr]));
        let sets = extract_parameter_sets(&raw, 0x100, "hevc").expect("应提取 HEVC 参数集");
        assert_eq!(
            sets,
            ParamSets {
                vps: Some(vps.to_vec()),
                sps: sps.to_vec(),
                pps: pps.to_vec(),
            }
        );
        let missing_vps = ts_with_video(0x100, 0xE0, &nal_stream(&[sps, pps, idr]));
        assert!(extract_parameter_sets(&missing_vps, 0x100, "hevc").is_none());
    }
}
