//! 277 跨文件合并预检：媒体特征探测、同参无损拼接判定与安全切点计划。
//!
//! 只读取本地文件并调用 ffprobe；不修改任何媒体，也不启动转码。
//! 无法证明安全时一律返回 `None` / `false`，由上层保留原片。

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const SAFE_CUT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PROBE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOCAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_EXTRADATA_CHARS: usize = 256 * 1024;

/// 首版只处理 15 秒以内的交界重合。
const MAX_OVERLAP_MS: i64 = 15_000;
/// 局部窗口在目标切点前后保留的余量。
const NEW_TAIL_MARGIN_MS: i64 = 2_000;
const OLD_HEAD_MARGIN_MS: i64 = 2_000;
const OLD_END_MARGIN_MS: i64 = 1_000;

/// 整数毫秒与真实时间戳之间允许的取整误差。
const CUT_ALIGN_US: i64 = 1_000;
/// 文件视频时间轴相对封装起点的最大偏移。
const ORIGIN_ALIGN_US: i64 = 2_000;
/// 旧段切点保留最后一帧后最多可多带的重复时长（一帧以内）。
const MAX_VIDEO_GAP_US: i64 = 100_000;
/// 音频切点距音频包边界的容差，覆盖常见 1024/1536 采样帧。
const AUDIO_ALIGN_US: i64 = 50_000;
/// 切点附近相邻音频包允许的最大间隔，超过视为缺音或时间戳断裂。
const MAX_AUDIO_GAP_US: i64 = 80_000;
/// 无重排视频要求 PTS≈DTS。
const DTS_PTS_TOLERANCE_US: i64 = 2_000;
/// 两份文件起始音画偏移差上限。
const AV_OFFSET_TOLERANCE_US: i64 = 50_000;

/// 单份录像的合并兼容特征。
#[derive(Clone, Debug, Serialize)]
pub(super) struct Profile {
    pub(super) duration_ms: i64,
    /// 仅供转码预检核实 FLV 的时长是否为绝对终点。无损拼接沿用源时间轴。
    flv_start_us: Option<i64>,
    /// 已按显示旋转矫正的显示宽高。
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) video: String,
    pub(super) audio: Option<String>,
    /// HDR、杜比、高位深等不适合自动转码的内容。
    pub(super) special: bool,

    pub(super) rotation: i32,
    pub(super) video_streams: u32,
    pub(super) audio_streams: u32,
    pub(super) video_profile: String,
    pub(super) video_level: i64,
    pub(super) pix_fmt: String,
    pub(super) sample_aspect: String,
    pub(super) frame_rate: String,
    /// VFR 转码的帧数估计，不能用于判断是否允许无损拼接。
    pub(super) average_frame_rate: Option<String>,
    pub(super) field_order: String,
    pub(super) color_range: String,
    pub(super) color_space: String,
    pub(super) color_transfer: String,
    pub(super) color_primaries: String,
    pub(super) video_time_base: String,
    pub(super) video_extradata: Option<String>,
    pub(super) video_has_b_frames: u32,
    pub(super) video_start_us: Option<i64>,

    pub(super) audio_profile: String,
    pub(super) audio_sample_rate: u32,
    pub(super) audio_channels: u32,
    pub(super) audio_channel_layout: String,
    pub(super) audio_time_base: Option<String>,
    pub(super) audio_extradata: Option<String>,
    pub(super) audio_start_us: Option<i64>,
    /// 音频起点减视频起点；用于核对音画时间关系。
    pub(super) av_offset_us: Option<i64>,
}

/// 探测单份录像。工具缺失、超时、输出异常或缺少必要轨道时返回 `None`。
pub(super) async fn probe(path: &Path) -> Option<Profile> {
    tokio::time::timeout(PROBE_TIMEOUT + Duration::from_secs(2), async {
        let probe = crate::ffmpeg::probe_binary_async().await?;
        let value = run_ffprobe(
            &probe,
            &["-show_format", "-show_streams", "-show_data", "-of", "json"],
            path,
            PROBE_TIMEOUT,
            MAX_PROBE_BYTES,
        )
        .await?;
        parse_profile(&value)
    })
    .await
    .ok()
    .flatten()
}

/// 部分 FLV 将末包的绝对结束时间写入 duration，转码却从首包归零。
/// 只有尾包确实结束在该值且两轨都可核对时才修正，不能一律减 start_time。
pub(super) async fn transcode_duration_ms(path: &Path, profile: &Profile) -> i64 {
    let declared = profile.duration_ms;
    let Some(start) = profile.flv_start_us else {
        return declared;
    };
    let Some(probe) = crate::ffmpeg::probe_binary_async().await else {
        return declared;
    };
    let seek = declared.saturating_sub(3000).max(0);
    let interval = if seek == 0 {
        "%+#2048".to_owned()
    } else {
        format!("{:.3}%+#2048", seek as f64 / 1000.)
    };
    let tail = run_ffprobe(
        &probe,
        &[
            "-read_intervals",
            &interval,
            "-show_entries",
            "packet=stream_index,pts_time,duration_time",
            "-of",
            "json",
        ],
        path,
        LOCAL_PROBE_TIMEOUT,
        MAX_LOCAL_BYTES,
    )
    .await;
    tail.as_ref()
        .and_then(|v| flv_span(v, start, declared))
        .unwrap_or(declared)
}

fn flv_span(tail: &Value, start_us: i64, declared_ms: i64) -> Option<i64> {
    let packets = tail.get("packets")?.as_array()?;
    if packets.len() >= 2048 {
        return None; // 达到读取上限不能证明已到文件尾。
    }
    let mut ends = [None, None];
    for packet in packets {
        let index = usize::try_from(json_u64(packet, "stream_index")?).ok()?;
        let end = ends.get_mut(index)?;
        let pts = json_seconds_us(packet, "pts_time")?;
        let duration = json_seconds_us(packet, "duration_time").filter(|d| *d > 0)?;
        *end = (*end).max(Some(pts.checked_add(duration)?));
    }
    let actual_end = ends[0]?.max(ends[1]?);
    if actual_end.abs_diff(declared_ms.checked_mul(1000)?) > 1_000 {
        return None;
    }
    let span = actual_end.checked_sub(start_us)?;
    (span > 0).then_some(span.checked_add(999)? / 1000)
}

/// 严格判断两份录像能否不经转码直接拼接。
pub(super) fn compatible(a: &Profile, b: &Profile) -> bool {
    let video_ok = a.video_streams == 1
        && b.video_streams == 1
        && !a.video.is_empty()
        && a.video == b.video
        && a.video_profile == b.video_profile
        && a.video_level == b.video_level
        && a.width == b.width
        && a.height == b.height
        && a.rotation == b.rotation
        && matches!(a.rotation, 0 | 90 | 180 | 270)
        && !a.pix_fmt.is_empty()
        && a.pix_fmt == b.pix_fmt
        && !a.sample_aspect.is_empty()
        && a.sample_aspect == b.sample_aspect
        && !a.frame_rate.is_empty()
        && a.frame_rate == b.frame_rate
        && a.field_order == b.field_order
        && a.color_range == b.color_range
        && a.color_space == b.color_space
        && a.color_transfer == b.color_transfer
        && a.color_primaries == b.color_primaries
        && !a.video_time_base.is_empty()
        && a.video_time_base == b.video_time_base
        && a.video_extradata == b.video_extradata;
    let tracks_ok = a.audio_streams == b.audio_streams && a.audio_streams <= 1;
    let audio_ok = match (a.audio.as_deref(), b.audio.as_deref()) {
        (None, None) => {
            a.audio_streams == 0
                && b.audio_streams == 0
                && a.audio_time_base.is_none()
                && b.audio_time_base.is_none()
        }
        (Some(ac), Some(bc)) => {
            a.audio_streams == 1
                && b.audio_streams == 1
                && !ac.is_empty()
                && ac == bc
                && a.audio_profile == b.audio_profile
                && a.audio_sample_rate > 0
                && a.audio_sample_rate == b.audio_sample_rate
                && a.audio_channels > 0
                && a.audio_channels == b.audio_channels
                && a.audio_channel_layout == b.audio_channel_layout
                && a.audio_time_base.is_some()
                && a.audio_time_base == b.audio_time_base
                && a.audio_extradata == b.audio_extradata
                && match (a.av_offset_us, b.av_offset_us) {
                    (Some(x), Some(y)) => {
                        (i128::from(x) - i128::from(y)).abs() <= i128::from(AV_OFFSET_TOLERANCE_US)
                    }
                    _ => false,
                }
        }
        _ => false,
    };
    video_ok && tracks_ok && audio_ok
}

/// 规划一次无损去重。返回 `(旧段末尾去掉的毫秒, 新段开头去掉的毫秒)`。
///
/// 优先保留新段开头（新段头本身是独立关键帧），仅裁旧段尾部；
/// 旧段尾在该位置不能安全结束时，才在重合范围内寻找新段后续关键帧，
/// 将旧尾少裁、新头多裁相同毫秒，二者之和恒为重合并保持只扣一次。
pub(crate) async fn safe_cut(
    old: &Path,
    new: &Path,
    old_ms: i64,
    new_ms: i64,
    overlap_ms: i64,
) -> Option<(i64, i64)> {
    tokio::time::timeout(SAFE_CUT_TIMEOUT, async {
        if !cut_args_valid(old_ms, new_ms, overlap_ms) {
            return None;
        }
        let probe = crate::ffmpeg::probe_binary_async().await?;
        let new_end = overlap_ms.checked_add(NEW_TAIL_MARGIN_MS)?;
        let old_start = old_ms
            .saturating_sub(overlap_ms)
            .saturating_sub(OLD_HEAD_MARGIN_MS)
            .max(0);
        let old_end = old_ms.checked_add(OLD_END_MARGIN_MS)?;
        let old_range = read_intervals(old_start, old_end);
        let new_range = read_intervals(0, new_end);
        let (old_media, new_media) = tokio::join!(
            probe_local(&probe, old, &old_range),
            probe_local(&probe, new, &new_range),
        );
        plan_cut(&old_media?, &new_media?, old_ms, new_ms, overlap_ms)
    })
    .await
    .ok()
    .flatten()
}

// ---------------------------- 通用探测与 JSON 工具 ----------------------------

async fn run_ffprobe(
    probe: &str,
    args: &[&str],
    path: &Path,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Value> {
    let mut command = crate::process::background_async(probe);
    // 兼容旧录像末尾的 FLV PreviousTagSize 错误，实际合并仍逐轨核对包数。
    if path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("flv"))
    {
        command.args(["-flv_ignore_prevtag", "1"]);
    }
    command
        .args(["-v", "error", "-hide_banner", "-protocol_whitelist", "file"])
        .args(args)
        .arg(path);
    let output = crate::process::media_probe(&mut command, timeout)
        .await
        .ok()?;
    if !output.status.success() || !output.stderr.is_empty() || output.stdout.len() > max_bytes {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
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

/// 读取流 extradata 的规范化十六进制文本；声明了长度却读不到数据时失败。
fn normalize_extradata(stream: &Value) -> Option<Option<String>> {
    let size = json_u64(stream, "extradata_size");
    let raw = stream
        .get("extradata")
        .and_then(Value::as_str)
        .unwrap_or("");
    let compact: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact.is_empty() {
        if size.unwrap_or(0) > 0 {
            return None;
        }
        return Some(None);
    }
    if size == Some(0) || compact.len() > MAX_EXTRADATA_CHARS {
        return None;
    }
    Some(Some(compact))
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

fn is_deep_color(pix_fmt: &str) -> bool {
    [
        "10le", "10be", "12le", "12be", "14le", "14be", "16le", "16be", "p010", "p016", "p212",
        "p216", "p410", "p416", "xv30", "xv36", "y210", "y212", "y216",
    ]
    .iter()
    .any(|marker| pix_fmt.contains(marker))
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

fn detect_special(video: &Value, audio: Option<&Value>) -> bool {
    let transfer = json_clean(video, "color_transfer");
    let primaries = json_clean(video, "color_primaries");
    let space = json_clean(video, "color_space");
    let pix_fmt = json_clean(video, "pix_fmt");
    let tag = json_clean(video, "codec_tag_string");
    let video_special = matches!(transfer.as_str(), "smpte2084" | "arib-std-b67" | "smpte428")
        || primaries == "bt2020"
        || matches!(space.as_str(), "bt2020nc" | "bt2020c")
        || is_deep_color(&pix_fmt)
        || matches!(tag.as_str(), "dvh1" | "dvhe" | "dvav" | "dva1" | "dav1")
        || has_dovi_record(video)
        || side_data_mentions(
            video,
            &[
                "dovi",
                "dolby vision",
                "hdr10",
                "hdr dynamic",
                "mastering display",
                "content light level",
            ],
        );
    let audio_special = audio.is_some_and(|stream| {
        let codec = json_clean(stream, "codec_name");
        matches!(codec.as_str(), "ac3" | "eac3" | "truehd" | "mlp" | "dts")
            || side_data_mentions(stream, &["dolby", "atmos"])
    });
    video_special || audio_special
}

struct AudioCompat {
    codec: String,
    profile: String,
    sample_rate: u32,
    channels: u32,
    layout: String,
    time_base: String,
    extradata: Option<String>,
    start_us: Option<i64>,
}

fn parse_audio(stream: Option<&Value>, origin_us: i64) -> Option<Option<AudioCompat>> {
    let Some(stream) = stream else {
        return Some(None);
    };
    let codec = json_clean(stream, "codec_name");
    if codec.is_empty() {
        return None;
    }
    let sample_rate = u32::try_from(json_u64(stream, "sample_rate")?)
        .ok()
        .filter(|value| *value > 0)?;
    let channels = u32::try_from(json_u64(stream, "channels")?)
        .ok()
        .filter(|value| *value > 0)?;
    let mut layout = json_clean(stream, "channel_layout");
    if layout.is_empty() {
        layout = match channels {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            other => format!("{other}ch"),
        };
    }
    Some(Some(AudioCompat {
        codec,
        profile: json_clean(stream, "profile"),
        sample_rate,
        channels,
        layout,
        time_base: canonical_ratio(&json_text(stream, "time_base"))?,
        extradata: normalize_extradata(stream)?,
        start_us: json_seconds_us(stream, "start_time").map(|t| t.saturating_sub(origin_us)),
    }))
}

fn parse_profile(value: &Value) -> Option<Profile> {
    let streams = value.get("streams")?.as_array()?;
    let format = value.get("format")?;
    let mut video_streams: u32 = 0;
    let mut video: Option<&Value> = None;
    let mut audio_streams: u32 = 0;
    let mut audio: Option<&Value> = None;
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
                video_streams = video_streams.checked_add(1)?;
                if video.is_none() {
                    video = Some(stream);
                }
            }
            "audio" => {
                audio_streams = audio_streams.checked_add(1)?;
                if audio.is_none() {
                    audio = Some(stream);
                }
            }
            _ => {}
        }
    }
    let video = video?;

    let video_codec = json_clean(video, "codec_name");
    if video_codec.is_empty() {
        return None;
    }
    let coded_width = u32::try_from(json_u64(video, "width")?)
        .ok()
        .filter(|value| *value > 0)?;
    let coded_height = u32::try_from(json_u64(video, "height")?)
        .ok()
        .filter(|value| *value > 0)?;
    let rotation = normalized_rotation(video)?;
    let (width, height) = if matches!(rotation, 90 | 270) {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };
    let pix_fmt = json_clean(video, "pix_fmt");
    if pix_fmt.is_empty() {
        return None;
    }
    let average_frame_rate = canonical_ratio(&json_text(video, "avg_frame_rate"));
    let frame_rate = canonical_ratio(&json_text(video, "r_frame_rate"))
        .or_else(|| average_frame_rate.clone())
        .unwrap_or_default();
    let format_start = json_seconds_us(format, "start_time");
    let raw_video_start = json_seconds_us(video, "start_time");
    let origin_us = format_start.or(raw_video_start).unwrap_or(0);
    let video_start_us = raw_video_start.map(|t| t.saturating_sub(origin_us));
    let video_profile = json_clean(video, "profile");
    let video_level = json_i64(video, "level").unwrap_or(0);
    let field_order = json_clean(video, "field_order");
    let video_time_base = canonical_ratio(&json_text(video, "time_base"))?;
    let video_extradata = normalize_extradata(video)?;
    let video_has_b_frames =
        u32::try_from(json_u64(video, "has_b_frames").unwrap_or(0)).unwrap_or(0);
    let audio_info = parse_audio(audio, origin_us)?;
    let audio_start_us = audio_info.as_ref().and_then(|a| a.start_us);

    let format_duration = json_seconds_us(format, "duration").filter(|value| *value > 0);
    let max_stream_duration = json_seconds_us(video, "duration")
        .filter(|value| *value > 0)
        .max(
            audio
                .and_then(|stream| json_seconds_us(stream, "duration"))
                .filter(|value| *value > 0),
        );
    let duration_us = format_duration.or(max_stream_duration)?;
    let duration_ms = duration_us / 1000 + i64::from(duration_us % 1000 >= 500);
    if duration_ms <= 0 {
        return None;
    }

    let av_offset_us = match (audio_start_us, video_start_us) {
        (Some(a), Some(v)) => Some(a.saturating_sub(v)),
        _ => None,
    };
    Some(Profile {
        duration_ms,
        flv_start_us: format_start.filter(|t| {
            (10_000..=2_000_000).contains(t)
                && json_clean(format, "format_name") == "flv"
                && streams.len() == 2
                && audio.is_some()
                && video_start_us
                    .zip(audio_start_us)
                    .is_some_and(|(v, a)| v.min(a) == 0)
        }),
        width,
        height,
        video: video_codec,
        audio: audio_info.as_ref().map(|info| info.codec.clone()),
        special: detect_special(video, audio),
        rotation,
        video_streams,
        audio_streams,
        video_profile,
        video_level,
        pix_fmt,
        sample_aspect: sample_aspect(video)?,
        frame_rate,
        average_frame_rate,
        field_order,
        color_range: json_clean(video, "color_range"),
        color_space: json_clean(video, "color_space"),
        color_transfer: json_clean(video, "color_transfer"),
        color_primaries: json_clean(video, "color_primaries"),
        video_time_base,
        video_extradata,
        video_has_b_frames,
        video_start_us,
        audio_profile: audio_info
            .as_ref()
            .map_or(String::new(), |info| info.profile.clone()),
        audio_sample_rate: audio_info.as_ref().map_or(0, |info| info.sample_rate),
        audio_channels: audio_info.as_ref().map_or(0, |info| info.channels),
        audio_channel_layout: audio_info
            .as_ref()
            .map_or(String::new(), |info| info.layout.clone()),
        audio_time_base: audio_info.as_ref().map(|info| info.time_base.clone()),
        audio_extradata: audio_info.and_then(|info| info.extradata),
        audio_start_us,
        av_offset_us,
    })
}

// ---------------------------- 安全切点：局部探测与规则 ----------------------------

#[derive(Clone, Debug)]
struct LocalPacket {
    pts_us: Option<i64>,
    dts_us: Option<i64>,
    key: bool,
    pict: Option<String>,
    corrupt: bool,
    discard: bool,
}

struct LocalMedia {
    video: Vec<LocalPacket>,
    audio: Vec<LocalPacket>,
    has_audio: bool,
    has_b_frames: Option<u32>,
    video_start_rel: Option<i64>,
    audio_start_rel: Option<i64>,
    av_start_offset: Option<i64>,
}

fn cut_args_valid(old_ms: i64, new_ms: i64, overlap_ms: i64) -> bool {
    old_ms > 0
        && new_ms > 0
        && overlap_ms > 0
        && overlap_ms <= MAX_OVERLAP_MS
        && overlap_ms <= old_ms
        && overlap_ms <= new_ms
}

fn read_intervals(start_ms: i64, end_ms: i64) -> String {
    let start = start_ms.max(0) as f64 / 1000.0;
    let end = end_ms.max(0) as f64 / 1000.0;
    if start <= 0.0 {
        format!("%+{end:.6}")
    } else {
        format!("{start:.6}%{end:.6}")
    }
}

async fn probe_local(probe: &str, path: &Path, intervals: &str) -> Option<LocalMedia> {
    let entries = concat!(
        "format=start_time:",
        "stream=index,codec_type,time_base,start_time,has_b_frames:",
        "stream_disposition=attached_pic:",
        "packet=stream_index,pts_time,dts_time,flags,pict_type"
    );
    let value = run_ffprobe(
        probe,
        &[
            "-read_intervals",
            intervals,
            "-show_entries",
            entries,
            "-of",
            "json",
        ],
        path,
        LOCAL_PROBE_TIMEOUT,
        MAX_LOCAL_BYTES,
    )
    .await?;
    parse_local_media(&value)
}

fn parse_local_media(value: &Value) -> Option<LocalMedia> {
    let streams = value.get("streams")?.as_array()?;
    let mut video_meta: Option<(u64, &Value)> = None;
    let mut audio_meta: Option<(u64, &Value)> = None;
    let mut video_count: u32 = 0;
    let mut audio_count: u32 = 0;
    for stream in streams {
        let index = json_u64(stream, "index")?;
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
                if video_meta.is_none() {
                    video_meta = Some((index, stream));
                }
            }
            "audio" => {
                audio_count = audio_count.checked_add(1)?;
                if audio_meta.is_none() {
                    audio_meta = Some((index, stream));
                }
            }
            _ => {}
        }
    }
    // 多视频/多音频轨或缺少视频轨时无法保证无损对应，直接拒绝。
    if video_count != 1 || audio_count > 1 {
        return None;
    }
    let (video_index, video_stream) = video_meta?;
    let audio_index = audio_meta.map(|(index, _)| index);
    let format_start = value
        .get("format")
        .and_then(|format| json_seconds_us(format, "start_time"));
    let raw_video_start = json_seconds_us(video_stream, "start_time");
    let origin_us = format_start.or(raw_video_start).unwrap_or(0);

    let mut video = Vec::new();
    let mut audio = Vec::new();
    if let Some(packets) = value.get("packets").and_then(Value::as_array) {
        for packet in packets {
            let Some(stream_index) = json_u64(packet, "stream_index") else {
                continue;
            };
            let is_video = stream_index == video_index;
            let is_audio = audio_index.is_some_and(|index| index == stream_index);
            if !is_video && !is_audio {
                continue;
            }
            let flags = json_text(packet, "flags");
            let pict = packet
                .get("pict_type")
                .and_then(Value::as_str)
                .map(|text| text.trim().to_ascii_uppercase())
                .filter(|text| !text.is_empty() && text != "N/A" && text != "?");
            let item = LocalPacket {
                pts_us: json_seconds_us(packet, "pts_time").map(|t| t.saturating_sub(origin_us)),
                dts_us: json_seconds_us(packet, "dts_time").map(|t| t.saturating_sub(origin_us)),
                key: flags.contains('K'),
                pict,
                corrupt: flags.contains('C'),
                discard: flags.contains('D'),
            };
            if is_video {
                video.push(item);
            } else {
                audio.push(item);
            }
        }
    }
    let has_b_frames =
        json_u64(video_stream, "has_b_frames").and_then(|value| u32::try_from(value).ok());
    let raw_audio_start = audio_meta.and_then(|(_, stream)| json_seconds_us(stream, "start_time"));
    let video_start_rel = raw_video_start.map(|t| t.saturating_sub(origin_us));
    let audio_start_rel = raw_audio_start.map(|t| t.saturating_sub(origin_us));
    let av_start_offset = match (raw_audio_start, raw_video_start) {
        (Some(a), Some(v)) => Some(a.saturating_sub(v)),
        _ => None,
    };
    Some(LocalMedia {
        video,
        audio,
        has_audio: audio_index.is_some(),
        has_b_frames,
        video_start_rel,
        audio_start_rel,
        av_start_offset,
    })
}

fn in_range(value: Option<i64>, lo: i64, hi: i64) -> bool {
    match value {
        Some(value) => (lo..=hi).contains(&value),
        None => true,
    }
}

fn origins_compatible(old: &LocalMedia, new: &LocalMedia) -> bool {
    if old.has_audio != new.has_audio {
        return false;
    }
    if !in_range(old.video_start_rel, -ORIGIN_ALIGN_US, ORIGIN_ALIGN_US)
        || !in_range(new.video_start_rel, -ORIGIN_ALIGN_US, ORIGIN_ALIGN_US)
    {
        return false;
    }
    if !new.has_audio {
        return true;
    }
    if !in_range(old.audio_start_rel, -ORIGIN_ALIGN_US, AUDIO_ALIGN_US)
        || !in_range(new.audio_start_rel, -ORIGIN_ALIGN_US, AUDIO_ALIGN_US)
    {
        return false;
    }
    match (old.av_start_offset, new.av_start_offset) {
        (Some(a), Some(b)) => {
            (i128::from(a) - i128::from(b)).abs() <= i128::from(AV_OFFSET_TOLERANCE_US)
        }
        _ => false,
    }
}

fn video_window_valid(video: &[LocalPacket]) -> bool {
    if video.is_empty() {
        return false;
    }
    let mut prev_dts: Option<i64> = None;
    for packet in video {
        let (Some(_), Some(dts)) = (packet.pts_us, packet.dts_us) else {
            return false;
        };
        if packet.corrupt {
            return false;
        }
        if prev_dts.is_some_and(|prev| dts <= prev) {
            return false;
        }
        prev_dts = Some(dts);
    }
    true
}

fn audio_boundary_ok(audio: &[LocalPacket], target_us: i64, allow_zero_start: bool) -> bool {
    if audio.len() < 2 {
        return false;
    }
    let mut prev_pts: Option<i64> = None;
    let mut prev_dts: Option<i64> = None;
    for packet in audio {
        if packet.corrupt {
            return false;
        }
        let Some(pts) = packet.pts_us else {
            return false;
        };
        if prev_pts.is_some_and(|prev| pts <= prev) {
            return false;
        }
        prev_pts = Some(pts);
        if let Some(dts) = packet.dts_us {
            if prev_dts.is_some_and(|prev| dts < prev) {
                return false;
            }
            prev_dts = Some(dts);
        }
    }
    let Some(pos) = audio
        .iter()
        .position(|packet| matches!(packet.pts_us, Some(pts) if pts >= target_us))
    else {
        return false;
    };
    let Some(next_pts) = audio[pos].pts_us else {
        return false;
    };
    if next_pts - target_us > AUDIO_ALIGN_US {
        return false;
    }
    if pos == 0 {
        // 只有新段起点允许早于窗口首个音频包；旧段窗口必须包含切点之前的参照。
        if !(allow_zero_start && target_us == 0) {
            return false;
        }
    } else {
        let Some(prev) = audio[pos - 1].pts_us else {
            return false;
        };
        if prev >= next_pts || next_pts - prev > MAX_AUDIO_GAP_US {
            return false;
        }
    }
    if let Some(after) = audio.get(pos + 1) {
        let Some(after_pts) = after.pts_us else {
            return false;
        };
        if after_pts - next_pts > MAX_AUDIO_GAP_US {
            return false;
        }
    }
    true
}

fn new_start_ok(new: &LocalMedia) -> bool {
    if !video_window_valid(&new.video) {
        return false;
    }
    let Some(first) = new.video.first() else {
        return false;
    };
    if !first.key || first.discard {
        return false;
    }
    if !matches!(first.pts_us, Some(pts) if pts.abs() <= ORIGIN_ALIGN_US) {
        return false;
    }
    if new.has_audio && !audio_boundary_ok(&new.audio, 0, true) {
        return false;
    }
    true
}

fn new_cut_ok(new: &LocalMedia, cut_us: i64) -> bool {
    let video = &new.video;
    if !video_window_valid(video) {
        return false;
    }
    let Some(idx) = video.iter().position(|packet| {
        packet.key
            && !packet.discard
            && matches!(packet.pts_us, Some(pts) if (pts - cut_us).abs() <= CUT_ALIGN_US)
    }) else {
        return false;
    };
    let Some(key_pts) = video[idx].pts_us else {
        return false;
    };
    // 开放 GOP 的前导图在关键帧之后解码、却显示在关键帧之前，起点裁到关键帧时会缺参考帧。
    if video[idx + 1..]
        .iter()
        .any(|packet| matches!(packet.pts_us, Some(pts) if pts < key_pts - CUT_ALIGN_US))
    {
        return false;
    }
    if new.has_audio && !audio_boundary_ok(&new.audio, cut_us, false) {
        return false;
    }
    true
}

fn old_has_b_risk(old: &LocalMedia) -> bool {
    if !matches!(old.has_b_frames, Some(0)) {
        return true;
    }
    old.video.iter().any(|packet| match packet.pict.as_deref() {
        Some("B") => true,
        Some("I" | "P" | "S" | "SI" | "SP") => false,
        // ffprobe 的 packet 无 pict_type，只有明确无 B 帧且呈现与解码时间一致才能放行。
        _ => packet.pts_us.is_none() || packet.pts_us != packet.dts_us,
    })
}

fn old_cut_at_keyframe(video: &[LocalPacket], target_us: i64) -> bool {
    let Some(idx) = video.iter().position(|packet| {
        packet.key
            && !packet.discard
            && matches!(packet.pts_us, Some(pts) if (pts - target_us).abs() <= CUT_ALIGN_US)
    }) else {
        return false;
    };
    if idx == 0 {
        return false;
    }
    let Some(key_pts) = video[idx].pts_us else {
        return false;
    };
    let mut prev_max: Option<i64> = None;
    for packet in &video[..idx] {
        let Some(pts) = packet.pts_us else {
            return false;
        };
        // 关键帧之前解码的帧必须都显示在它之前，裁掉关键帧及其后内容才是闭合边界。
        if pts >= key_pts {
            return false;
        }
        prev_max = Some(match prev_max {
            Some(current) => current.max(pts),
            None => pts,
        });
    }
    let Some(prev_max) = prev_max else {
        return false;
    };
    key_pts - prev_max <= MAX_VIDEO_GAP_US
}

fn old_cut_at_plain_frame(video: &[LocalPacket], target_us: i64) -> bool {
    let mut prev_pts: Option<i64> = None;
    for packet in video {
        if packet.discard {
            return false;
        }
        let (Some(pts), Some(dts)) = (packet.pts_us, packet.dts_us) else {
            return false;
        };
        if (pts - dts).abs() > DTS_PTS_TOLERANCE_US {
            return false;
        }
        if prev_pts.is_some_and(|prev| pts <= prev) {
            return false;
        }
        prev_pts = Some(pts);
    }
    // 保留首个 PTS >= 切点的帧之前的全部帧；最后一帧自然延续到该帧起点，
    // 最多多带一帧以内的重合内容，不丢任何未重复的新内容。
    let Some(pos) = video
        .iter()
        .position(|packet| matches!(packet.pts_us, Some(pts) if pts >= target_us))
    else {
        return false;
    };
    if pos == 0 {
        return false;
    }
    let (Some(prev), Some(next)) = (video[pos - 1].pts_us, video[pos].pts_us) else {
        return false;
    };
    prev < target_us
        && next >= target_us
        && next - prev <= MAX_VIDEO_GAP_US
        && next - target_us <= MAX_VIDEO_GAP_US
}

fn old_cut_ok(old: &LocalMedia, target_us: i64) -> bool {
    let video = &old.video;
    if !video_window_valid(video) {
        return false;
    }
    if old_cut_at_keyframe(video, target_us) {
        return true;
    }
    // 存在 B 帧、重排或无法确认图像类型时，只接受关键帧边界。
    if old_has_b_risk(old) {
        return false;
    }
    old_cut_at_plain_frame(video, target_us)
}

/// 候选新段头切点：0（保留新段完整），以及重合范围内按时间升序的独立关键帧。
fn candidate_cuts(new: &LocalMedia, new_ms: i64, overlap_ms: i64) -> Vec<i64> {
    let mut cuts = vec![0i64];
    let overlap_us = overlap_ms.saturating_mul(1000);
    for packet in &new.video {
        if !packet.key || packet.corrupt || packet.discard {
            continue;
        }
        let Some(pts) = packet.pts_us else {
            continue;
        };
        // 超过重合范围的关键帧会剪掉新内容；接近 0 的关键帧由 0 候选覆盖。
        if pts <= CUT_ALIGN_US || pts > overlap_us {
            continue;
        }
        let cut_ms = (pts + 500) / 1000;
        if cut_ms <= 0
            || cut_ms > overlap_ms
            || cut_ms >= new_ms
            || (pts - cut_ms * 1000).abs() > CUT_ALIGN_US
        {
            continue;
        }
        cuts.push(cut_ms);
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

fn plan_cut(
    old: &LocalMedia,
    new: &LocalMedia,
    old_ms: i64,
    new_ms: i64,
    overlap_ms: i64,
) -> Option<(i64, i64)> {
    if !cut_args_valid(old_ms, new_ms, overlap_ms) || !origins_compatible(old, new) {
        return None;
    }
    for new_head_ms in candidate_cuts(new, new_ms, overlap_ms) {
        let old_tail_ms = overlap_ms - new_head_ms;
        // 不允许把任一段裁成空段。
        if old_ms - old_tail_ms <= 0 || new_ms - new_head_ms <= 0 {
            continue;
        }
        let new_ok = if new_head_ms == 0 {
            new_start_ok(new)
        } else {
            new_cut_ok(new, new_head_ms.saturating_mul(1000))
        };
        if !new_ok {
            continue;
        }
        if old_tail_ms > 0 {
            let Some(target_old_us) = old_ms
                .checked_sub(old_tail_ms)
                .and_then(|value| value.checked_mul(1000))
            else {
                continue;
            };
            if !old_cut_ok(old, target_old_us) {
                continue;
            }
            if old.has_audio && !audio_boundary_ok(&old.audio, target_old_us, false) {
                continue;
            }
        }
        return Some((old_tail_ms, new_head_ms));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_normalizes_flv_absolute_end_with_complete_tail_evidence() {
        let mut v = profile_fixture();
        v["format"]["start_time"] = json!("0.120");
        v["streams"][0]["start_time"] = json!("0.120");
        v["streams"][1]["start_time"] = json!("0.138");
        assert_eq!(parse_profile(&v).unwrap().flv_start_us, None);
        v["format"]["format_name"] = json!("flv");
        assert_eq!(parse_profile(&v).unwrap().flv_start_us, Some(120000));
        let mut tail = json!({"packets":[
            {"stream_index":0,"pts_time":"41.714","duration_time":"0.040"},
            {"stream_index":1,"pts_time":"41.498","duration_time":"0.021"},
            {"stream_index":0,"pts_time":"41.634","duration_time":"0.040"}
        ]});
        assert_eq!(flv_span(&tail, 120000, 41754), Some(41634));
        assert_eq!(flv_span(&tail, 120000, 41634), None);
        tail["packets"][1]["duration_time"] = Value::Null;
        assert_eq!(flv_span(&tail, 120000, 41754), None);
        tail["packets"].as_array_mut().unwrap().remove(1);
        assert_eq!(flv_span(&tail, 120000, 41754), None);
    }

    fn profile_fixture() -> Value {
        json!({
            "format": {"start_time": "0.000000", "duration": "12.345600"},
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "h264",
                    "profile": "High",
                    "level": 41,
                    "width": 1920,
                    "height": 1080,
                    "pix_fmt": "yuv420p",
                    "sample_aspect_ratio": "1:1",
                    "r_frame_rate": "30000/1001",
                    "avg_frame_rate": "30000/1001",
                    "field_order": "progressive",
                    "color_range": "tv",
                    "color_space": "bt709",
                    "color_transfer": "bt709",
                    "color_primaries": "bt709",
                    "time_base": "1/90000",
                    "start_time": "0.000000",
                    "duration": "12.345000",
                    "has_b_frames": 2,
                    "codec_tag_string": "avc1",
                    "extradata_size": 4,
                    "extradata": "01640028",
                    "side_data_list": [
                        {"side_data_type": "Display Matrix", "rotation": -90}
                    ]
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "profile": "LC",
                    "sample_rate": "48000",
                    "channels": 2,
                    "channel_layout": "stereo",
                    "time_base": "1/48000",
                    "start_time": "0.000000",
                    "duration": "12.345000",
                    "extradata_size": 2,
                    "extradata": "1190"
                }
            ]
        })
    }

    #[test]
    fn vfr_average_is_independent_of_copy_compatibility() {
        let mut input = profile_fixture();
        input["streams"][0]["r_frame_rate"] = json!("1000/1");
        input["streams"][0]["avg_frame_rate"] = json!("60000/1001");
        let p = parse_profile(&input).unwrap();
        assert_eq!(p.average_frame_rate.as_deref(), Some("60000/1001"));
        assert_eq!(p.frame_rate, "1000/1");
        input["streams"][0]["avg_frame_rate"] = json!("0/0");
        let missing = parse_profile(&input).unwrap();
        assert!(missing.average_frame_rate.is_none());
        assert!(compatible(&p, &missing));
    }

    #[test]
    fn profile_parses_rotation_and_rejects_parameter_mismatch() {
        let profile = parse_profile(&profile_fixture()).expect("fixture 应可解析");
        assert_eq!((profile.width, profile.height), (1080, 1920));
        assert_eq!(profile.rotation, 270);
        assert_eq!(profile.duration_ms, 12_346);
        assert_eq!(profile.video, "h264");
        assert_eq!(profile.audio.as_deref(), Some("aac"));
        assert_eq!(profile.sample_aspect, "1/1");
        assert_eq!(profile.frame_rate, "30000/1001");
        assert!(!profile.special);
        assert!(compatible(&profile, &profile.clone()));

        let mut changed = profile.clone();
        changed.video_extradata = Some("deadbeef".into());
        assert!(!compatible(&profile, &changed));

        let mut changed = profile.clone();
        changed.audio_sample_rate = 44_100;
        assert!(!compatible(&profile, &changed));

        let mut changed = profile.clone();
        changed.video_time_base = "1/1000".into();
        assert!(!compatible(&profile, &changed));

        let mut changed = profile.clone();
        changed.audio_time_base = Some("1/1000".into());
        assert!(!compatible(&profile, &changed));

        let mut changed = profile.clone();
        changed.audio = None;
        changed.audio_streams = 0;
        changed.audio_time_base = None;
        changed.audio_extradata = None;
        assert!(!compatible(&profile, &changed));

        let mut missing_extradata = profile_fixture();
        missing_extradata["streams"][0]
            .as_object_mut()
            .expect("对象")
            .remove("extradata");
        assert!(parse_profile(&missing_extradata).is_none());
    }

    #[test]
    fn special_marks_hdr_dovi_and_dolby_audio() {
        let mut hdr = profile_fixture();
        hdr["streams"][0]["color_transfer"] = json!("smpte2084");
        assert!(parse_profile(&hdr).expect("HDR").special);

        let mut dovi = profile_fixture();
        dovi["streams"][0]["side_data_list"] = json!([
            {"side_data_type": "DOVI configuration record", "dv_profile": 8}
        ]);
        assert!(parse_profile(&dovi).expect("DoVi").special);

        let mut dolby = profile_fixture();
        dolby["streams"][1]["codec_name"] = json!("eac3");
        assert!(parse_profile(&dolby).expect("EAC3").special);
    }

    fn video_packet(pts_ms: i64, key: bool, pict: &str) -> LocalPacket {
        LocalPacket {
            pts_us: Some(pts_ms * 1000),
            dts_us: Some(pts_ms * 1000),
            key,
            pict: Some(pict.to_string()),
            corrupt: false,
            discard: false,
        }
    }

    fn audio_packet(pts_ms: i64) -> LocalPacket {
        LocalPacket {
            pts_us: Some(pts_ms * 1000),
            dts_us: Some(pts_ms * 1000),
            key: true,
            pict: None,
            corrupt: false,
            discard: false,
        }
    }

    fn video_frames(until_ms: i64, step_ms: i64, keys: &[i64]) -> Vec<LocalPacket> {
        (0..=until_ms)
            .step_by(step_ms as usize)
            .map(|pts| {
                let key = keys.contains(&pts);
                video_packet(pts, key, if key { "I" } else { "P" })
            })
            .collect()
    }

    fn audio_frames(until_ms: i64, step_ms: i64) -> Vec<LocalPacket> {
        (0..=until_ms)
            .step_by(step_ms as usize)
            .map(audio_packet)
            .collect()
    }

    fn media(
        video: Vec<LocalPacket>,
        audio: Vec<LocalPacket>,
        b_frames: Option<u32>,
    ) -> LocalMedia {
        LocalMedia {
            video,
            audio,
            has_audio: true,
            has_b_frames: b_frames,
            video_start_rel: Some(0),
            audio_start_rel: Some(0),
            av_start_offset: Some(0),
        }
    }

    #[test]
    fn plan_prefers_old_tail_then_falls_back_to_new_keyframe() {
        let old = media(
            video_frames(10_000, 50, &[0, 7_000]),
            audio_frames(10_000, 20),
            Some(2),
        );
        let new = media(
            video_frames(10_000, 50, &[0, 1_000, 2_500]),
            audio_frames(10_000, 20),
            Some(0),
        );
        // x=0 时旧段尾目标 6000ms 不是关键帧；B 帧流只能退到新段 1000ms 关键帧，
        // 对应旧段 7000ms 关键帧，因此返回 (4000-1000, 1000)。
        assert_eq!(
            plan_cut(&old, &new, 10_000, 10_000, 4_000),
            Some((3_000, 1_000))
        );
        // 重叠缩短到 2500ms 时唯一新关键帧在 2500ms 即 D 处：不裁旧段，只裁新段头。
        assert_eq!(
            plan_cut(&old, &new, 10_000, 10_000, 2_500),
            Some((0, 2_500))
        );
    }

    #[test]
    fn plan_rejects_b_frames_without_matching_keyframes() {
        let old = media(
            video_frames(10_000, 50, &[0]),
            audio_frames(10_000, 20),
            Some(2),
        );
        let new = media(
            video_frames(10_000, 50, &[0, 1_000, 2_500]),
            audio_frames(10_000, 20),
            Some(0),
        );
        assert_eq!(plan_cut(&old, &new, 10_000, 10_000, 4_000), None);
    }

    #[test]
    fn plan_allows_plain_frame_tail_cut_and_checks_audio_continuity() {
        let old_video = video_frames(10_000, 50, &[0, 4_000]);
        let new = media(
            video_frames(8_000, 50, &[0]),
            audio_frames(8_000, 20),
            Some(0),
        );
        let old = media(old_video.clone(), audio_frames(10_000, 20), Some(0));
        // 切点 4040ms 不落在帧边界：保留 4000ms 帧、从 4050ms 帧起丢弃，最多多留 10ms。
        assert_eq!(plan_cut(&old, &new, 6_040, 8_000, 2_000), Some((2_000, 0)));

        let mut gapped = audio_frames(10_000, 20);
        gapped
            .retain(|packet| !(3_980_000..=4_100_000).contains(&packet.pts_us.unwrap_or_default()));
        let old_gap = media(old_video, gapped, Some(0));
        assert_eq!(plan_cut(&old_gap, &new, 6_040, 8_000, 2_000), None);

        assert_eq!(plan_cut(&old, &new, 6_040, 8_000, 0), None);
        assert_eq!(plan_cut(&old, &new, 6_040, 8_000, 15_001), None);
        // 4041ms 切点落在 4000ms 关键帧前 1ms 容差内，仍可整段裁旧尾。
        assert_eq!(plan_cut(&old, &new, 6_040, 8_000, 2_041), Some((2_041, 0)));
    }

    #[test]
    fn plan_requires_independent_new_start_when_new_head_is_kept() {
        let old = media(
            video_frames(10_000, 50, &[0, 4_000]),
            audio_frames(10_000, 20),
            Some(0),
        );
        let no_key = media(
            video_frames(8_000, 50, &[]),
            audio_frames(8_000, 20),
            Some(0),
        );
        // 新段头不是关键帧，且重合范围内没有关键帧可切：不能选择任何方案。
        assert_eq!(plan_cut(&old, &no_key, 6_000, 8_000, 1_000), None);

        // 新段 100ms 处有独立关键帧，可退化为裁新头 100ms、旧尾少裁 100ms。
        let later_key = media(
            video_frames(8_000, 50, &[100]),
            audio_frames(8_000, 20),
            Some(0),
        );
        assert_eq!(
            plan_cut(&old, &later_key, 6_000, 8_000, 1_000),
            Some((900, 100))
        );
    }
}
