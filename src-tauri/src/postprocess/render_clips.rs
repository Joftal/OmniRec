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
            app: p.app,
            task: p.task,
            total_ms,
            offset_ms,
        });
        run_merge_ffmpeg_until(
            &binary,
            cmd,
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
    merge_into_with_cancel(out.to_owned(), &parts, None, None, cancel).await?;
    super::verify_merge_packets(&parts, out).await
}

pub(crate) async fn verify(
    out: &Path,
    ranges: &[(i64, i64)],
    removed: &[i64],
    cancel: Option<Receiver<bool>>,
) -> Result<Option<usize>, AppError> {
    let binary = ffmpeg::binary();
    let mut elapsed = 0;
    for (i, (start, end)) in ranges
        .iter()
        .take(ranges.len().saturating_sub(1))
        .enumerate()
    {
        elapsed += end - start;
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
        if elapsed > 2000 {
            cmd.extend(args(&["-ss", &seconds(elapsed - 2000)]))
        }
        cmd.push("-i".into());
        cmd.push(out.as_os_str().to_owned());
        cmd.extend(args(&[
            "-map",
            "0:V:0",
            "-map",
            "0:a:0?",
            "-t",
            "4",
            "-fps_mode",
            "passthrough",
            "-enc_time_base:v",
            "1:90000",
            "-f",
            "null",
            "-",
        ]));
        run_merge_ffmpeg_until(
            &binary,
            cmd,
            None,
            process::subscribe_shutdown(),
            cancel.clone(),
        )
        .await?;
        // 裁过的交界还要检查两侧的音视频帧，避免能解码却缺帧。输出固定先视频后音频。
        if removed[i + 1] > 0 {
            let probe = ffmpeg::probe_binary_async()
                .await
                .ok_or(AppError::FfmpegMissing)?;
            let window = SeamWindow {
                start_ms: (elapsed - 1500).max(0),
                end_ms: elapsed + 1500,
            };
            let (v, a) = probe_seam_frames(&probe, out, window, 0, 1).await?;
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

async fn probe_seam_frames(
    ffprobe: &str,
    out: &Path,
    window: SeamWindow,
    video_index: usize,
    audio_index: usize,
) -> Result<(Vec<f64>, Vec<f64>), AppError> {
    let interval = format!(
        "{:.6}%{:.6}",
        window.start_ms as f64 / 1000.0,
        window.end_ms as f64 / 1000.0
    );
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
    let output = process::media_probe(&mut command, std::time::Duration::from_secs(30)).await?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(AppError::Ffmpeg("无法核对接缝时间戳".into()));
    }
    let parsed: FrameDump = serde_json::from_slice(&output.stdout)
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
        // seek 可能从更早的关键帧开始，只保留当前接缝窗口内的帧。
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
    }
}
