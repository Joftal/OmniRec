//! 裁剪和转码只处理私有发布目录内的中间文件，保留所有原片。
use super::{merge_into_with_cancel, run_merge_ffmpeg_until, Progress};
use crate::{error::AppError, ffmpeg, process};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use tokio::sync::watch::Receiver;

fn seconds(ms: i64) -> String {
    format!("{:.3}", ms as f64 / 1000.)
}
fn args(options: &[&str]) -> Vec<OsString> {
    options.iter().map(OsString::from).collect()
}

pub(crate) async fn render(
    inputs: &[PathBuf],
    ranges: &[(i64, i64)],
    canvas: Option<(u32, u32)>,
    out: &Path,
    progress: Option<&Progress<'_>>,
    cancel: Option<Receiver<bool>>,
) -> Result<(), AppError> {
    let dir = tempfile::Builder::new().prefix(".edit-").tempdir_in(
        out.parent()
            .ok_or_else(|| AppError::Internal("缺少合并目录".into()))?,
    )?;
    let mut parts = Vec::new();
    let mut offset_ms = 0;
    let total_ms = ranges.iter().map(|(start, end)| end - start).sum::<i64>();
    let binary = ffmpeg::binary();
    for (i, (input, &(start, end))) in inputs.iter().zip(ranges).enumerate() {
        let mut cmd = args(&[
            "-hide_banner",
            "-nostdin",
            "-protocol_whitelist",
            "file",
            "-v",
            "error",
            "-xerror",
            "-threads",
            "4",
            "-filter_threads",
            "2",
        ]);
        if start > 0 {
            cmd.extend(args(&["-ss", &seconds(start)]))
        }
        cmd.push("-i".into());
        cmd.push(input.as_os_str().to_owned());
        cmd.extend(args(&[
            "-map",
            "0:V:0",
            "-map",
            "0:a:0?",
            "-t",
            &seconds(end - start),
        ]));
        if let Some((w, h)) = canvas {
            let vf=format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:reset_sar=1,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black,setsar=1");
            cmd.extend(args(&[
                "-vf",
                &vf,
                "-fps_mode",
                "vfr",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-threads",
                "4",
                "-bf",
                "0",
                "-video_track_timescale",
                "90000",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-b:a",
                "192k",
            ]));
        } else {
            cmd.extend(args(&["-c", "copy"]))
        }
        let tmp = dir.path().join(format!("{i}.mp4"));
        cmd.push(tmp.as_os_str().to_owned());
        let current = progress.map(|p| Progress {
            total_ms,
            offset_ms,
            stage: if canvas.is_some() {
                "converting"
            } else {
                "merging"
            },
            part: Some((i + 1, inputs.len())),
            ..*p
        });
        if let Some(p) = current {
            p.report(super::percent_for(offset_ms * 1000, total_ms));
        }
        run_merge_ffmpeg_until(
            &binary,
            cmd,
            Some(&tmp),
            current.as_ref(),
            process::subscribe_shutdown(),
            cancel.clone(),
        )
        .await?;
        let duration = crate::post::media_duration_ms(&tmp)
            .await
            .ok_or_else(|| AppError::Ffmpeg("无法核对临时分段".into()))?;
        if duration.abs_diff((end - start) as u64) > 100 {
            return Err(AppError::Ffmpeg("分段时长与合并计划不符".into()));
        }
        offset_ms += end - start;
        parts.push(tmp);
    }
    if let Some(p) = progress {
        p.job.progress(99, "merging", None);
    }
    merge_into_with_cancel(out.to_owned(), &parts, None, None, cancel).await?;
    super::verify_merge_packets(&parts, out).await
}

const SEAM_DECODE_BEFORE_MS: i64 = 2_000;
const SEAM_DECODE_SPAN_MS: i64 = 4_000;
const SEAM_PROBE_HALF_MS: i64 = 1_500;
/// 定位失败时单次最多向前预读的时长；只扩大解码起点，不扩大实际校验窗口。
const SEAM_PREREAD_MAX_MS: i64 = 10_000;
const SEAM_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn ensure_running(cancel: &Option<Receiver<bool>>) -> Result<(), AppError> {
    if crate::process::shutting_down() {
        return Err(AppError::User("应用正在退出，合并已取消".into()));
    }
    if cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::User("合并已取消".into()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeStart {
    AtMs(i64),
    BeforeEndMs(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecodeWindow {
    start: DecodeStart,
    duration_ms: i64,
}

fn seam_decode_window(seam_ms: i64) -> DecodeWindow {
    DecodeWindow {
        start: DecodeStart::AtMs((seam_ms - SEAM_DECODE_BEFORE_MS).max(0)),
        duration_ms: SEAM_DECODE_SPAN_MS,
    }
}

fn head_decode_window() -> DecodeWindow {
    DecodeWindow {
        start: DecodeStart::AtMs(0),
        duration_ms: SEAM_DECODE_SPAN_MS,
    }
}

fn tail_decode_window() -> DecodeWindow {
    DecodeWindow {
        start: DecodeStart::BeforeEndMs(SEAM_DECODE_SPAN_MS),
        duration_ms: SEAM_DECODE_SPAN_MS,
    }
}

fn preread_decode_window(window: DecodeWindow) -> Option<DecodeWindow> {
    match window.start {
        DecodeStart::AtMs(start_ms) => {
            let earlier = (start_ms - SEAM_PREREAD_MAX_MS).max(0);
            let extra = start_ms - earlier;
            (extra > 0).then_some(DecodeWindow {
                start: DecodeStart::AtMs(earlier),
                duration_ms: window.duration_ms.saturating_add(extra),
            })
        }
        DecodeStart::BeforeEndMs(before_end_ms) => Some(DecodeWindow {
            start: DecodeStart::BeforeEndMs(before_end_ms.saturating_add(SEAM_PREREAD_MAX_MS)),
            duration_ms: window.duration_ms.saturating_add(SEAM_PREREAD_MAX_MS),
        }),
    }
}

fn decode_command_args(out: &Path, window: DecodeWindow) -> Vec<OsString> {
    let mut cmd = args(&[
        "-hide_banner",
        "-nostdin",
        "-protocol_whitelist",
        "file",
        "-v",
        "error",
        "-xerror",
        "-err_detect",
        "explode",
        "-threads",
        "3",
    ]);
    match window.start {
        DecodeStart::AtMs(ms) if ms > 0 => {
            cmd.extend(args(&["-ss", &seconds(ms)]));
        }
        DecodeStart::AtMs(_) => {}
        DecodeStart::BeforeEndMs(ms) if ms > 0 => {
            let offset = format!("-{}", seconds(ms));
            cmd.extend(args(&["-sseof", &offset]));
        }
        DecodeStart::BeforeEndMs(_) => {}
    }
    cmd.push("-i".into());
    cmd.push(out.as_os_str().to_owned());
    let duration = seconds(window.duration_ms);
    cmd.extend(args(&[
        "-map",
        "0:V:0",
        "-map",
        "0:a:0?",
        "-t",
        &duration,
        "-fps_mode",
        "passthrough",
        "-enc_time_base:v",
        "1:90000",
        "-f",
        "null",
        "-",
    ]));
    cmd
}

async fn run_decode_window(
    binary: &str,
    out: &Path,
    window: DecodeWindow,
    cancel: Option<Receiver<bool>>,
) -> Result<(), AppError> {
    let cmd = decode_command_args(out, window);
    run_merge_ffmpeg_until(
        binary,
        cmd,
        None,
        None,
        process::subscribe_shutdown(),
        cancel,
    )
    .await?;
    Ok(())
}

/// 严格解码整个窗口；定位产生的参考帧告警或窗口不足最多触发一次不超过 10 秒的向前预读。
/// 预读仍解码原窗口终点，且重新执行完整严格校验；取消、超时或真实损坏都不会被忽略。
async fn verify_decode_window(
    binary: &str,
    out: &Path,
    window: DecodeWindow,
    cancel: Option<Receiver<bool>>,
) -> Result<(), AppError> {
    match run_decode_window(binary, out, window, cancel.clone()).await {
        Ok(()) => Ok(()),
        Err(error @ AppError::Ffmpeg(_)) => {
            let Some(preread) = preread_decode_window(window) else {
                return Err(error);
            };
            ensure_running(&cancel)?;
            run_decode_window(binary, out, preread, cancel).await
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn verify(
    out: &Path,
    ranges: &[(i64, i64)],
    removed: &[i64],
    cancel: Option<Receiver<bool>>,
) -> Result<Option<usize>, AppError> {
    ensure_running(&cancel)?;
    let binary = ffmpeg::binary();
    let total_ms = ranges.iter().fold(0i64, |total, (start, end)| {
        total.saturating_add(end - start)
    });
    if total_ms > 0 {
        verify_decode_window(&binary, out, head_decode_window(), cancel.clone()).await?;
        if total_ms > SEAM_DECODE_SPAN_MS {
            verify_decode_window(&binary, out, tail_decode_window(), cancel.clone()).await?;
        }
    }
    let mut elapsed = 0i64;
    for (i, (start, end)) in ranges
        .iter()
        .take(ranges.len().saturating_sub(1))
        .enumerate()
    {
        elapsed = elapsed.saturating_add(end - start);
        ensure_running(&cancel)?;
        verify_decode_window(&binary, out, seam_decode_window(elapsed), cancel.clone()).await?;
        // 裁过的交界还要检查两侧的音视频帧，避免能解码却缺帧。输出固定先视频后音频。
        if removed.get(i + 1).is_some_and(|removed| *removed > 0) {
            let probe = ffmpeg::probe_binary_async()
                .await
                .ok_or(AppError::FfmpegMissing)?;
            let window = seam_probe_window(elapsed);
            ensure_running(&cancel)?;
            let (v, a) =
                match probe_seam_frames(&probe, out, window, window.start_ms, 0, 1, cancel.clone())
                    .await
                {
                    Ok(frames) => frames,
                    Err(failure) if failure.retryable_read => {
                        let Some(preread) = preread_probe_window(window) else {
                            return Err(failure.error);
                        };
                        ensure_running(&cancel)?;
                        probe_seam_frames(
                            &probe,
                            out,
                            window,
                            preread.start_ms,
                            0,
                            1,
                            cancel.clone(),
                        )
                        .await
                        .map_err(|failure| failure.error)?
                    }
                    Err(failure) => return Err(failure.error),
                };
            // 帧样本不足、未覆盖两侧或间隔异常属于局部证据不足：退回保留该交界并重新校验。
            // 读取失败、超时或取消失败仍直接阻止发布，不在这里降级。
            if check_seam_times(elapsed as f64, &v, &a).is_err() {
                return Ok(Some(i + 1));
            }
        }
    }
    Ok(None)
}

use serde::Deserialize;
#[derive(Deserialize)]
struct FrameDump {
    #[serde(default)]
    frames: Vec<FrameRow>,
}

#[derive(Deserialize)]
struct FrameRow {
    stream_index: Option<usize>,
    best_effort_timestamp_time: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeamWindow {
    start_ms: i64,
    end_ms: i64,
}

fn seam_probe_window(seam_ms: i64) -> SeamWindow {
    SeamWindow {
        start_ms: (seam_ms - SEAM_PROBE_HALF_MS).max(0),
        end_ms: seam_ms.saturating_add(SEAM_PROBE_HALF_MS),
    }
}

fn preread_probe_window(window: SeamWindow) -> Option<SeamWindow> {
    let earlier = (window.start_ms - SEAM_PREREAD_MAX_MS).max(0);
    (earlier < window.start_ms).then_some(SeamWindow {
        start_ms: earlier,
        end_ms: window.end_ms,
    })
}

fn probe_interval_arg(read: SeamWindow) -> String {
    format!(
        "{:.6}%{:.6}",
        read.start_ms as f64 / 1000.0,
        read.end_ms as f64 / 1000.0
    )
}

struct SeamProbeFailure {
    error: AppError,
    /// 读取返回错误或带告警时允许一次预读复核；解析错误、超时和取消不重试。
    retryable_read: bool,
}

impl SeamProbeFailure {
    fn other(error: AppError) -> Self {
        Self {
            error,
            retryable_read: false,
        }
    }
}

async fn run_probe_command(
    command: &mut tokio::process::Command,
    cancel: Option<Receiver<bool>>,
) -> Result<std::process::Output, AppError> {
    let Some(mut cancel) = cancel else {
        return process::media_probe(command, SEAM_PROBE_TIMEOUT)
            .await
            .map_err(AppError::from);
    };
    tokio::select! {
        biased;
        _ = cancel.wait_for(|stopped| *stopped) => Err(AppError::User("合并已取消".into())),
        output = process::media_probe(command, SEAM_PROBE_TIMEOUT) => output.map_err(AppError::from),
    }
}

fn parse_seam_frames(
    stdout: &[u8],
    window: SeamWindow,
    video_index: usize,
    audio_index: usize,
) -> Result<(Vec<f64>, Vec<f64>), AppError> {
    let parsed: FrameDump = serde_json::from_slice(stdout)
        .map_err(|_| AppError::Ffmpeg("接缝帧时间戳数据格式无效".into()))?;
    let invalid = || AppError::Ffmpeg("接缝帧缺少可用的流索引或时间戳".into());
    let mut video = Vec::new();
    let mut audio = Vec::new();
    for frame in parsed.frames {
        let index = frame.stream_index.ok_or_else(invalid)?;
        if index != video_index && index != audio_index {
            continue;
        }
        let milliseconds = frame
            .best_effort_timestamp_time
            .as_deref()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite())
            .map(|seconds| seconds * 1000.0)
            .ok_or_else(invalid)?;
        // 预读可能从更早的关键帧开始，只保留当前接缝窗口内的帧。
        if milliseconds < window.start_ms as f64 - 1.0 || milliseconds > window.end_ms as f64 + 1.0
        {
            continue;
        }
        if index == video_index {
            video.push(milliseconds);
        } else {
            audio.push(milliseconds);
        }
    }
    Ok((video, audio))
}

async fn probe_seam_frames(
    ffprobe: &str,
    out: &Path,
    window: SeamWindow,
    read_start_ms: i64,
    video_index: usize,
    audio_index: usize,
    cancel: Option<Receiver<bool>>,
) -> Result<(Vec<f64>, Vec<f64>), SeamProbeFailure> {
    let read = SeamWindow {
        start_ms: read_start_ms.clamp(0, window.start_ms),
        end_ms: window.end_ms,
    };
    let interval = probe_interval_arg(read);
    let mut command = crate::process::background_async(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "frame=stream_index,best_effort_timestamp_time",
            "-of",
            "json",
            "-read_intervals",
            &interval,
        ])
        .arg(out);
    let output = run_probe_command(&mut command, cancel)
        .await
        .map_err(SeamProbeFailure::other)?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(SeamProbeFailure {
            error: AppError::Ffmpeg("无法核对接缝时间戳".into()),
            retryable_read: true,
        });
    }
    parse_seam_frames(&output.stdout, window, video_index, audio_index)
        .map_err(SeamProbeFailure::other)
}

const SEAM_GAP_MIN_FACTOR: f64 = 0.5;
const SEAM_GAP_MAX_FACTOR: f64 = 1.6;
const SEAM_GAP_SLACK_MS: f64 = 2.0;
fn check_seam_times(seam_ms: f64, video: &[f64], audio: &[f64]) -> Result<(), String> {
    verify_track_cadence("视频", seam_ms, video)?;
    verify_track_cadence("音频", seam_ms, audio)
}

fn verify_track_cadence(track: &str, seam_ms: f64, times: &[f64]) -> Result<(), String> {
    if times.len() < 2 {
        return Err(format!("{track}轨在接缝附近缺少可校验的帧"));
    }
    for pair in times.windows(2) {
        if !pair[0].is_finite() || !pair[1].is_finite() || pair[1] <= pair[0] {
            return Err(format!(
                "{track}轨时间戳未严格递增（{:.3} → {:.3} 毫秒）",
                pair[0], pair[1]
            ));
        }
    }
    let split = times.partition_point(|time| *time < seam_ms);
    if split == 0 || split == times.len() {
        return Err(format!("{track}轨未覆盖接缝两侧"));
    }
    let left_dt = median_delta(&times[..split]);
    let right_dt = median_delta(&times[split..]);
    let (min_dt, max_dt) = match (left_dt, right_dt) {
        (Some(left), Some(right)) => (left.min(right), left.max(right)),
        (Some(only), None) | (None, Some(only)) => (only, only),
        // 帧率极低或片段极短、单侧凑不出相邻间隔时，仍已做覆盖与单调校验。
        (None, None) => return Ok(()),
    };
    let gap = times[split] - times[split - 1];
    let lower = min_dt * SEAM_GAP_MIN_FACTOR;
    let upper = max_dt * SEAM_GAP_MAX_FACTOR + SEAM_GAP_SLACK_MS;
    if gap < lower || gap > upper {
        return Err(format!(
            "{track}轨接缝时间间隔异常：{gap:.3} 毫秒（允许 {lower:.3}–{upper:.3} 毫秒）"
        ));
    }
    Ok(())
}

fn median_delta(times: &[f64]) -> Option<f64> {
    if times.len() < 2 {
        return None;
    }
    let mut deltas: Vec<f64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    if deltas
        .iter()
        .any(|delta| !delta.is_finite() || *delta <= 0.0)
    {
        return None;
    }
    deltas.sort_by(f64::total_cmp);
    let middle = deltas.len() / 2;
    if deltas.len().is_multiple_of(2) {
        Some((deltas[middle - 1] + deltas[middle]) / 2.0)
    } else {
        Some(deltas[middle])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_end(window: DecodeWindow) -> i64 {
        match window.start {
            DecodeStart::AtMs(start_ms) => start_ms + window.duration_ms,
            DecodeStart::BeforeEndMs(_) => panic!("relative tail window has no absolute end"),
        }
    }

    fn arg_value(args: &[String], flag: &str) -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0].as_str() == flag)
            .map(|pair| pair[1].clone())
    }

    fn decode_text_args(window: DecodeWindow) -> Vec<String> {
        decode_command_args(Path::new("merged.mp4"), window)
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn seam_decode_preread_is_bounded_and_keeps_actual_window_end() {
        let exact = seam_decode_window(30_000);
        assert_eq!(
            exact,
            DecodeWindow {
                start: DecodeStart::AtMs(28_000),
                duration_ms: 4_000,
            }
        );
        let preread = preread_decode_window(exact).unwrap();
        assert_eq!(
            preread,
            DecodeWindow {
                start: DecodeStart::AtMs(18_000),
                duration_ms: 14_000,
            }
        );
        assert_eq!(decode_end(preread), decode_end(exact));
        assert_eq!(28_000 - 18_000, SEAM_PREREAD_MAX_MS);

        let medium = seam_decode_window(5_000);
        assert_eq!(
            medium,
            DecodeWindow {
                start: DecodeStart::AtMs(3_000),
                duration_ms: 4_000,
            }
        );
        let preread = preread_decode_window(medium).unwrap();
        assert_eq!(
            preread,
            DecodeWindow {
                start: DecodeStart::AtMs(0),
                duration_ms: 7_000,
            }
        );
        assert_eq!(decode_end(preread), decode_end(medium));

        let short = seam_decode_window(1_000);
        assert_eq!(
            short,
            DecodeWindow {
                start: DecodeStart::AtMs(0),
                duration_ms: 4_000,
            }
        );
        assert_eq!(preread_decode_window(short), None);
        assert_eq!(preread_decode_window(head_decode_window()), None);

        let tail = tail_decode_window();
        assert_eq!(
            tail,
            DecodeWindow {
                start: DecodeStart::BeforeEndMs(4_000),
                duration_ms: 4_000,
            }
        );
        assert_eq!(
            preread_decode_window(tail),
            Some(DecodeWindow {
                start: DecodeStart::BeforeEndMs(14_000),
                duration_ms: 14_000,
            })
        );
    }

    #[test]
    fn decode_args_keep_strict_checks_and_extend_only_the_preread() {
        let window = preread_decode_window(seam_decode_window(30_000)).unwrap();
        let args = decode_text_args(window);
        assert_eq!(arg_value(&args, "-ss").as_deref(), Some("18.000"));
        assert_eq!(arg_value(&args, "-t").as_deref(), Some("14.000"));
        assert_eq!(arg_value(&args, "-v").as_deref(), Some("error"));
        assert_eq!(arg_value(&args, "-err_detect").as_deref(), Some("explode"));
        assert_eq!(
            arg_value(&args, "-protocol_whitelist").as_deref(),
            Some("file")
        );
        assert!(args.iter().any(|arg| arg.as_str() == "-xerror"));
        let maps: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0].as_str() == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, ["0:V:0", "0:a:0?"]);

        let tail = decode_text_args(preread_decode_window(tail_decode_window()).unwrap());
        assert_eq!(arg_value(&tail, "-sseof").as_deref(), Some("-14.000"));
        assert_eq!(arg_value(&tail, "-t").as_deref(), Some("14.000"));
        assert_eq!(arg_value(&tail, "-ss"), None);

        let head = decode_text_args(head_decode_window());
        assert_eq!(arg_value(&head, "-ss"), None);
        assert_eq!(arg_value(&head, "-t").as_deref(), Some("4.000"));
    }

    #[test]
    fn seam_probe_preread_keeps_actual_window_and_drops_preroll_frames() {
        let window = seam_probe_window(30_000);
        assert_eq!(
            window,
            SeamWindow {
                start_ms: 28_500,
                end_ms: 31_500,
            }
        );
        let preread = preread_probe_window(window).unwrap();
        assert_eq!(
            preread,
            SeamWindow {
                start_ms: 18_500,
                end_ms: 31_500,
            }
        );
        assert_eq!(probe_interval_arg(preread), "18.500000%31.500000");

        let limited = seam_probe_window(12_000);
        let preread = preread_probe_window(limited).unwrap();
        assert_eq!(
            preread,
            SeamWindow {
                start_ms: 500,
                end_ms: 13_500,
            }
        );
        assert!(limited.start_ms - preread.start_ms <= SEAM_PREREAD_MAX_MS);

        let short = seam_probe_window(1_000);
        assert_eq!(
            short,
            SeamWindow {
                start_ms: 0,
                end_ms: 2_500,
            }
        );
        assert_eq!(preread_probe_window(short), None);

        let dump = r#"{
            "frames": [
                {"stream_index": 0, "best_effort_timestamp_time": "19.000000"},
                {"stream_index": 1, "best_effort_timestamp_time": "19.000000"},
                {"stream_index": 0, "best_effort_timestamp_time": "28.500000"},
                {"stream_index": 1, "best_effort_timestamp_time": "28.500000"},
                {"stream_index": 0, "best_effort_timestamp_time": "29.000000"},
                {"stream_index": 1, "best_effort_timestamp_time": "29.000000"},
                {"stream_index": 0, "best_effort_timestamp_time": "31.500000"},
                {"stream_index": 1, "best_effort_timestamp_time": "31.500000"},
                {"stream_index": 2, "best_effort_timestamp_time": "29.000000"},
                {"stream_index": 0, "best_effort_timestamp_time": "32.000000"}
            ]
        }"#;
        let (video, audio) = parse_seam_frames(dump.as_bytes(), window, 0, 1).unwrap();
        assert_eq!(video, vec![28_500.0, 29_000.0, 31_500.0]);
        assert_eq!(audio, vec![28_500.0, 29_000.0, 31_500.0]);

        assert!(parse_seam_frames(b"not json", window, 0, 1).is_err());
        let invalid = r#"{"frames":[{"stream_index":0,"best_effort_timestamp_time":"bad"}]}"#;
        assert!(parse_seam_frames(invalid.as_bytes(), window, 0, 1).is_err());
    }

    #[test]
    fn cancelled_runs_return_without_triggering_preread() {
        let (_tx, rx) = tokio::sync::watch::channel(true);
        let error = ensure_running(&Some(rx)).unwrap_err();
        assert!(matches!(error, AppError::User(_)));
    }

    #[test]
    fn seam_timing_detects_missing_frames_and_av_gaps() {
        let video = [933.333, 966.667, 1_000.0, 1_033.333, 1_066.667];
        let audio = [957.333, 978.667, 1_000.0, 1_021.333, 1_042.667];
        assert!(check_seam_times(1_000.0, &video, &audio).is_ok());

        let missing_video = [933.333, 966.667, 1_033.333, 1_066.667];
        let reason = check_seam_times(1_000.0, &missing_video, &audio).unwrap_err();
        assert!(reason.contains("视频轨"));

        let missing_audio = [957.333, 978.667, 1_021.333, 1_042.667];
        let reason = check_seam_times(1_000.0, &video, &missing_audio).unwrap_err();
        assert!(reason.contains("音频轨"));

        let duplicate = [933.333, 966.667, 966.667, 1_000.0, 1_033.333];
        let reason = check_seam_times(1_000.0, &duplicate, &audio).unwrap_err();
        assert!(reason.contains("严格递增"));

        let reason = check_seam_times(1_000.0, &video[..1], &audio).unwrap_err();
        assert!(reason.contains("缺少可校验的帧"));
        let right_only = [1_033.333, 1_066.667];
        let reason = check_seam_times(1_000.0, &right_only, &audio).unwrap_err();
        assert!(reason.contains("未覆盖接缝两侧"));
        let non_finite = [f64::NAN, 1_000.0, 1_033.333];
        let reason = check_seam_times(1_000.0, &non_finite, &audio).unwrap_err();
        assert!(reason.contains("严格递增"));
    }
}
