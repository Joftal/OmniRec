//! 301 第 3 节：离线音画取样。
//!
//! 常规路径保留旧片 `-sseof -15` / 新片从头的 15 秒读取。旧尾出现参考帧告警、
//! 解码报错或覆盖不足时，仅对旧片做一次有界回退：最多提前 10 秒定位，然后按
//! 时间戳裁回原定交界窗口，不把预读内容算入比对。工具失败、退出/取消、文件
//! 变化与文件损坏分开上报；取样完整但证据不足由纯分析结论决定保留。

use std::path::Path;
use std::time::{Duration, SystemTime};

use super::detect::{WindowVerdict, VIDEO_FILTER, WINDOW_MS};
use crate::process;

/// 预读最多提前的时长；与精查合计的额外预算不超过 15 秒。
pub(crate) const PRE_READ_MS: i64 = 10_000;
const REGULAR_TIMEOUT: Duration = Duration::from_secs(15);
const PRE_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 常规读取比请求窗口短这么多就触发一次预读；可覆盖 200ms 级的尾部少解。
const COVERAGE_TRIGGER_MS: i64 = 150;
/// 预读后实际轨道比窗口短超过此值，视为真实缺片/损坏而不是正常轨道尾差。
const MAX_COVERAGE_GAP_MS: i64 = 1_000;
/// 输出比原定窗口长超过此值，说明时间截取不可信。
const MAX_COVERAGE_EXCESS_MS: i64 = 500;
const AUDIO_BYTES_PER_MS: usize = 16;
const VIDEO_FRAME_BYTES: usize = 32 * 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DetectOutcome {
    /// 匹配证据充分且唯一。
    Confirmed { overlap_ms: i64 },
    /// 取样与分析完成，本次未发现重合。
    NoOverlap,
    /// 取样完成且内容可读，但匹配证据不足/局部无法确认；保留该处全部内容。
    Insufficient,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DetectError {
    Cancelled,
    Tool,
    Timeout,
    Changed,
    Corrupt,
}

pub(crate) struct SampledWindows {
    pub old_audio: Vec<u8>,
    pub old_video: Vec<u8>,
    pub new_audio: Vec<u8>,
    pub new_video: Vec<u8>,
    /// 预读后仍明显不足但文件可连续解码：不据此证明安全切点，保留整处。
    pub old_window_uncertain: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowSpec {
    start_ms: i64,
    duration_ms: i64,
}

fn window_for(ms: i64, tail: bool) -> WindowSpec {
    let ms = ms.max(0);
    if tail {
        let start_ms = ms.saturating_sub(WINDOW_MS).max(0);
        WindowSpec {
            start_ms,
            duration_ms: ms - start_ms,
        }
    } else {
        WindowSpec {
            start_ms: 0,
            duration_ms: ms.min(WINDOW_MS),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreReadPlan {
    pre_start_ms: i64,
    preroll_ms: i64,
    duration_ms: i64,
}

fn pre_read_plan(ms: i64) -> PreReadPlan {
    let target = window_for(ms, true);
    let pre_start_ms = target.start_ms.saturating_sub(PRE_READ_MS).max(0);
    PreReadPlan {
        pre_start_ms,
        preroll_ms: target.start_ms - pre_start_ms,
        duration_ms: target.duration_ms,
    }
}

fn audio_duration_ms(bytes: &[u8]) -> i64 {
    bytes.len() as i64 / AUDIO_BYTES_PER_MS as i64
}

fn video_duration_ms(bytes: &[u8]) -> i64 {
    (bytes.len() / VIDEO_FRAME_BYTES) as i64 * 100
}

fn coverage_duration(bytes: &[u8], audio: bool) -> i64 {
    if audio {
        audio_duration_ms(bytes)
    } else {
        video_duration_ms(bytes)
    }
}

fn coverage_short(actual_ms: i64, expected_ms: i64, tolerance_ms: i64) -> bool {
    actual_ms + tolerance_ms < expected_ms
}

fn coverage_usable(actual_ms: i64, expected_ms: i64) -> bool {
    actual_ms > 0
        && expected_ms - actual_ms <= MAX_COVERAGE_GAP_MS
        && actual_ms - expected_ms <= MAX_COVERAGE_EXCESS_MS
}

fn both_tracks_short(audio_ms: i64, video_ms: i64, expected_ms: i64) -> bool {
    coverage_short(audio_ms, expected_ms, COVERAGE_TRIGGER_MS)
        && coverage_short(video_ms, expected_ms, COVERAGE_TRIGGER_MS)
}

pub(crate) fn classify_verdict(verdict: WindowVerdict) -> DetectOutcome {
    match verdict {
        WindowVerdict::Match { overlap_ms, .. } if overlap_ms > 0 && overlap_ms < WINDOW_MS => {
            DetectOutcome::Confirmed { overlap_ms }
        }
        WindowVerdict::NoOverlap => DetectOutcome::NoOverlap,
        // Short / Rejected / 未知扩展都只能说明证据不足，不能报成无重合。
        _ => DetectOutcome::Insufficient,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &Path) -> Result<FileStamp, DetectError> {
    let meta = std::fs::metadata(path).map_err(|_| DetectError::Changed)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(DetectError::Changed);
    }
    Ok(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn verify_stamp(path: &Path, expected: FileStamp) -> Result<(), DetectError> {
    if file_stamp(path)? == expected {
        Ok(())
    } else {
        Err(DetectError::Changed)
    }
}

struct Decoded {
    bytes: Vec<u8>,
    stderr: Vec<u8>,
    success: bool,
}

impl Decoded {
    fn clean(&self) -> bool {
        self.success && self.stderr.is_empty()
    }
}

fn classify_probe_error_kind(kind: std::io::ErrorKind, cancelled: bool) -> DetectError {
    if cancelled || kind == std::io::ErrorKind::Interrupted {
        DetectError::Cancelled
    } else if kind == std::io::ErrorKind::TimedOut {
        DetectError::Timeout
    } else {
        DetectError::Tool
    }
}

fn probe_error(err: std::io::Error) -> DetectError {
    classify_probe_error_kind(
        err.kind(),
        process::shutting_down() || process::probes_stopped(),
    )
}

async fn run_decode(
    mut command: tokio::process::Command,
    timeout: Duration,
) -> Result<Decoded, DetectError> {
    let output = process::media_probe(&mut command, timeout)
        .await
        .map_err(probe_error)?;
    Ok(Decoded {
        bytes: output.stdout,
        stderr: output.stderr,
        success: output.status.success(),
    })
}

fn seconds(ms: i64) -> String {
    format!("{:.3}", ms.max(0) as f64 / 1000.0)
}

/// 常规读取路径：旧尾从文件结尾前 15 秒定位，新头从文件开头读取。
fn regular_command(binary: &str, input: &Path, tail: bool, audio: bool) -> tokio::process::Command {
    let mut cmd = process::background_async(binary);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-v")
        .arg("error");
    if tail {
        cmd.args(["-sseof", "-15"]);
    }
    cmd.args([
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
    ])
    .arg("-i")
    .arg(input)
    .arg("-t")
    .arg("15");
    if audio {
        cmd.args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-ac",
            "1",
            "-ar",
            "8000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "-fs",
            "260000",
            "pipe:1",
        ]);
    } else {
        cmd.args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            VIDEO_FILTER,
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "-fs",
            "100000",
            "pipe:1",
        ]);
    }
    cmd
}

fn pre_read_filter(audio: bool, preroll_ms: i64, duration_ms: i64) -> String {
    let start = seconds(preroll_ms);
    let duration = seconds(duration_ms);
    if audio {
        format!("atrim=start={start}:duration={duration},asetpts=PTS-STARTPTS")
    } else {
        format!("trim=start={start}:duration={duration},setpts=PTS-STARTPTS,{VIDEO_FILTER}")
    }
}

/// 预读：先解码并跳过预读区，再按时间戳裁回原定窗口；音画共用同一时间边界。
async fn ts_key(input: &Path, plan: PreReadPlan) -> Result<Option<(u64, i64)>, DetectError> {
    // MPEG-TS 按秒定位会从 GOP 中间喂入损坏的参考帧。仅读取窗口内关键包，保留原始 PTS。
    if plan.pre_start_ms == 0
        || !input
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ts"))
    {
        return Ok(None);
    }
    let probe = crate::ffmpeg::probe_binary_async()
        .await
        .ok_or(DetectError::Tool)?;
    let mut cmd = process::background_async(&probe);
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-select_streams",
        "v:0",
        "-read_intervals",
        &format!("{}%+12", seconds(plan.pre_start_ms)),
        "-show_entries",
        "packet=pts_time,flags,pos:format=start_time",
        "-of",
        "json",
    ])
    .arg(input);
    let result = run_decode(cmd, PRE_READ_TIMEOUT).await?;
    if !result.clean() || result.bytes.len() > 2_000_000 {
        return Ok(None);
    }
    let data: serde_json::Value =
        serde_json::from_slice(&result.bytes).map_err(|_| DetectError::Corrupt)?;
    let Some(start) = data["format"]["start_time"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
    else {
        return Ok(None);
    };
    let target = (start * 1000.).round() as i64 + plan.pre_start_ms + plan.preroll_ms;
    let key = data["packets"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|p| {
            if !p["flags"].as_str()?.contains('K') {
                return None;
            }
            let pts = (p["pts_time"].as_str()?.parse::<f64>().ok()? * 1000.).round() as i64;
            let pos = p["pos"].as_str()?.parse::<u64>().ok()?;
            ((100..=PRE_READ_MS).contains(&(target - pts)) && pos.is_multiple_of(188))
                .then_some((pos, target))
        });
    Ok(key)
}

fn pre_read_command(
    binary: &str,
    input: &Path,
    audio: bool,
    plan: PreReadPlan,
    key: Option<(u64, i64)>,
) -> tokio::process::Command {
    let mut cmd = process::background_async(binary);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-v")
        .arg("error");
    if let Some((pos, _)) = key {
        cmd.args(["-skip_initial_bytes", &pos.to_string(), "-copyts"]);
    } else if plan.pre_start_ms > 0 {
        cmd.args(["-ss", &seconds(plan.pre_start_ms)]);
    }
    cmd.args([
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
    ])
    .arg("-i")
    .arg(input);
    let filter = pre_read_filter(
        audio,
        key.map_or(plan.preroll_ms, |(_, t)| t),
        plan.duration_ms,
    );
    if audio {
        cmd.args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-af",
            &filter,
            "-ac",
            "1",
            "-ar",
            "8000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "-fs",
            "260000",
            "pipe:1",
        ]);
    } else {
        cmd.args([
            "-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &filter, "-pix_fmt", "gray", "-f",
            "rawvideo", "-fs", "100000", "pipe:1",
        ]);
    }
    cmd
}

async fn decode_pair(
    binary: &str,
    old: &Path,
    new: &Path,
) -> Result<(Decoded, Decoded, Decoded, Decoded), DetectError> {
    tokio::try_join!(
        run_decode(regular_command(binary, old, true, true), REGULAR_TIMEOUT),
        run_decode(regular_command(binary, old, true, false), REGULAR_TIMEOUT),
        run_decode(regular_command(binary, new, false, true), REGULAR_TIMEOUT),
        run_decode(regular_command(binary, new, false, false), REGULAR_TIMEOUT),
    )
}

pub(crate) async fn sample_windows(
    binary: &str,
    old: &Path,
    new: &Path,
    old_ms: i64,
    new_ms: i64,
) -> Result<SampledWindows, DetectError> {
    if process::shutting_down() {
        return Err(DetectError::Cancelled);
    }
    let old_stamp = file_stamp(old)?;
    let new_stamp = file_stamp(new)?;
    let (old_audio, old_video, new_audio, new_video) = decode_pair(binary, old, new).await?;
    if process::shutting_down() || process::probes_stopped() {
        return Err(DetectError::Cancelled);
    }
    verify_stamp(old, old_stamp)?;
    verify_stamp(new, new_stamp)?;

    let old_expected = window_for(old_ms, true).duration_ms;
    let new_expected = window_for(new_ms, false).duration_ms;
    for (decoded, audio) in [(&new_audio, true), (&new_video, false)] {
        if !decoded.clean() {
            return Err(DetectError::Corrupt);
        }
        let actual = coverage_duration(&decoded.bytes, audio);
        if !coverage_usable(actual, new_expected) {
            return Err(DetectError::Corrupt);
        }
    }

    let old_audio_actual = coverage_duration(&old_audio.bytes, true);
    let old_video_actual = coverage_duration(&old_video.bytes, false);
    let old_suspicious = !old_audio.clean()
        || !old_video.clean()
        || coverage_short(old_audio_actual, old_expected, COVERAGE_TRIGGER_MS)
        || coverage_short(old_video_actual, old_expected, COVERAGE_TRIGGER_MS)
        || !coverage_usable(old_audio_actual, old_expected)
        || !coverage_usable(old_video_actual, old_expected);

    let (old_audio_bytes, old_video_bytes, old_window_uncertain) = if old_suspicious {
        // 预读前再核实文件未变、工具仍可用且没有退出/取消。
        if process::shutting_down() || process::probes_stopped() {
            return Err(DetectError::Cancelled);
        }
        verify_stamp(old, old_stamp)?;
        verify_stamp(new, new_stamp)?;
        let plan = pre_read_plan(old_ms);
        let (audio, video) = tokio::time::timeout(PRE_READ_TIMEOUT, async {
            let key = ts_key(old, plan).await?;
            tokio::try_join!(
                run_decode(
                    pre_read_command(binary, old, true, plan, None),
                    PRE_READ_TIMEOUT
                ),
                run_decode(
                    pre_read_command(binary, old, false, plan, key),
                    PRE_READ_TIMEOUT
                ),
            )
        })
        .await
        .map_err(|_| DetectError::Timeout)??;
        if process::shutting_down() || process::probes_stopped() {
            return Err(DetectError::Cancelled);
        }
        verify_stamp(old, old_stamp)?;
        verify_stamp(new, new_stamp)?;
        if !audio.clean() || !video.clean() {
            return Err(DetectError::Corrupt);
        }
        let audio_ms = coverage_duration(&audio.bytes, true);
        let video_ms = coverage_duration(&video.bytes, false);
        if !coverage_usable(audio_ms, plan.duration_ms)
            || !coverage_usable(video_ms, plan.duration_ms)
        {
            return Err(DetectError::Corrupt);
        }
        // 两轨同时比目标窗口短一截更像定位/截取偏移，而不是单轨正常尾差。
        let uncertain = both_tracks_short(audio_ms, video_ms, plan.duration_ms);
        (audio.bytes, video.bytes, uncertain)
    } else {
        (old_audio.bytes, old_video.bytes, false)
    };

    if process::shutting_down() {
        return Err(DetectError::Cancelled);
    }
    Ok(SampledWindows {
        old_audio: old_audio_bytes,
        old_video: old_video_bytes,
        new_audio: new_audio.bytes,
        new_video: new_video.bytes,
        old_window_uncertain,
    })
}

pub(super) async fn fine(
    binary: &str,
    input: &Path,
    ms: i64,
    tail: bool,
) -> Result<Vec<u8>, DetectError> {
    let stamp = file_stamp(input)?;
    let plan = pre_read_plan(if tail { ms } else { ms.min(WINDOW_MS) });
    let mut cmd = process::background_async(binary);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
    ]);
    let key = ts_key(input, plan).await?;
    if let Some((pos, _)) = key {
        cmd.args(["-skip_initial_bytes", &pos.to_string(), "-copyts"]);
    } else if plan.pre_start_ms > 0 {
        cmd.args(["-ss", &seconds(plan.pre_start_ms)]);
    }
    let filter = pre_read_filter(
        false,
        key.map_or(plan.preroll_ms, |(_, t)| t),
        plan.duration_ms,
    )
    .replace(VIDEO_FILTER, super::detect::FINE_VIDEO_FILTER);
    cmd.arg("-i").arg(input).args([
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        &filter,
        "-frames:v",
        "150",
        "-pix_fmt",
        "gray",
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    let out = run_decode(cmd, PRE_READ_TIMEOUT).await?;
    verify_stamp(input, stamp)?;
    if !out.clean() {
        return Ok(Vec::new());
    }
    Ok(out.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_read_is_bounded_and_trims_back_to_the_original_window() {
        let long = pre_read_plan(44_300);
        assert_eq!(
            long,
            PreReadPlan {
                pre_start_ms: 19_300,
                preroll_ms: 10_000,
                duration_ms: 15_000,
            }
        );
        assert_eq!(long.preroll_ms, PRE_READ_MS);
        assert!(long.pre_start_ms >= window_for(44_300, true).start_ms - PRE_READ_MS);

        let medium = pre_read_plan(16_000);
        assert_eq!(
            medium,
            PreReadPlan {
                pre_start_ms: 0,
                preroll_ms: 1_000,
                duration_ms: 15_000,
            }
        );

        let short = pre_read_plan(8_000);
        assert_eq!(
            short,
            PreReadPlan {
                pre_start_ms: 0,
                preroll_ms: 0,
                duration_ms: 8_000,
            }
        );
        assert_eq!(window_for(8_000, false).duration_ms, 8_000);
        assert_eq!(window_for(44_300, true).start_ms, 29_300);
    }

    #[test]
    fn coverage_distinguishes_short_actual_track_from_unusable_window() {
        assert!(coverage_short(14_800, 15_000, COVERAGE_TRIGGER_MS));
        assert!(!coverage_short(14_900, 15_000, COVERAGE_TRIGGER_MS));
        assert!(coverage_usable(14_800, 15_000));
        assert!(coverage_usable(15_000, 15_000));
        assert!(!coverage_usable(0, 15_000));
        assert!(!coverage_usable(13_900, 15_000));
        assert!(!coverage_usable(15_600, 15_000));
        // 单轨正常尾差可继续按实际样本分析；两轨同时明显偏短按定位不确定保留。
        assert!(!both_tracks_short(14_800, 15_000, 15_000));
        assert!(both_tracks_short(14_800, 14_800, 15_000));
        assert!(!both_tracks_short(14_900, 15_000, 15_000));
        assert_eq!(audio_duration_ms(&vec![0u8; 240_000]), 15_000);
        assert_eq!(
            video_duration_ms(&vec![0u8; 150 * VIDEO_FRAME_BYTES]),
            15_000
        );
    }

    #[test]
    fn pre_read_filter_uses_shared_timeline_and_excludes_preroll() {
        let audio = pre_read_filter(true, 10_000, 15_000);
        assert!(audio.contains("atrim=start=10.000:duration=15.000"));
        assert!(audio.contains("asetpts=PTS-STARTPTS"));
        let video = pre_read_filter(false, 0, 8_000);
        assert!(video.contains("trim=start=0.000:duration=8.000"));
        assert!(video.contains("setpts=PTS-STARTPTS"));
        assert!(video.contains("fps=10"));
    }

    #[test]
    fn verdict_classification_never_reports_insufficient_evidence_as_no_overlap() {
        assert_eq!(
            classify_verdict(WindowVerdict::Match {
                overlap_ms: 4_520,
                offset_ms: 5_480,
            }),
            DetectOutcome::Confirmed { overlap_ms: 4_520 }
        );
        assert_eq!(
            classify_verdict(WindowVerdict::Match {
                overlap_ms: 0,
                offset_ms: 0,
            }),
            DetectOutcome::Insufficient
        );
        assert_eq!(
            classify_verdict(WindowVerdict::Match {
                overlap_ms: WINDOW_MS,
                offset_ms: 0,
            }),
            DetectOutcome::Insufficient
        );
        assert_eq!(
            classify_verdict(WindowVerdict::NoOverlap),
            DetectOutcome::NoOverlap
        );
        assert_eq!(
            classify_verdict(WindowVerdict::Short),
            DetectOutcome::Insufficient
        );
        assert_eq!(
            classify_verdict(WindowVerdict::Rejected("video-static")),
            DetectOutcome::Insufficient
        );
    }

    #[test]
    fn probe_error_kinds_map_to_tool_timeout_cancel() {
        use std::io::ErrorKind;
        assert_eq!(
            classify_probe_error_kind(ErrorKind::NotFound, false),
            DetectError::Tool
        );
        assert_eq!(
            classify_probe_error_kind(ErrorKind::PermissionDenied, false),
            DetectError::Tool
        );
        assert_eq!(
            classify_probe_error_kind(ErrorKind::TimedOut, false),
            DetectError::Timeout
        );
        assert_eq!(
            classify_probe_error_kind(ErrorKind::Interrupted, false),
            DetectError::Cancelled
        );
        assert_eq!(
            classify_probe_error_kind(ErrorKind::Other, true),
            DetectError::Cancelled
        );
    }
}
