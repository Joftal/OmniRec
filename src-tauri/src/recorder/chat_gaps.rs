//! 同一连接内平台时间戳可能直接跳过数秒。只核实进度突增附近的本地成片。
//! 两轨都能证明没有内容才排除弹幕，不缩短视频，也不平移跳跃后的消息。
use super::{timeline::Timeline, SplitManifest};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

pub(super) const MIN_GAP: i64 = 3000;
const PADDING: i64 = 3500;
const MAX_WINDOW: i64 = 60_000;
type Range = (i64, i64);

fn millis(s: &str) -> Option<i64> {
    let n = s.parse::<f64>().ok()?;
    (n.is_finite() && n.abs() < 1e9).then(|| (n * 1000.).round() as i64)
}

fn holes(packets: &mut [Range]) -> Vec<Range> {
    packets.sort_unstable();
    let mut end = i64::MIN;
    let mut result = vec![];
    for &(start, len) in packets.iter() {
        if end != i64::MIN && start - end >= MIN_GAP {
            result.push((end, start));
        }
        end = end.max(start + len);
    }
    result
}

// 仅接受单视频、单音频且时间完整的结果。使用显示时间排序，避免帧重排造成误判。
fn confirmed(text: &str) -> Option<Vec<Range>> {
    let mut packets: BTreeMap<u32, Vec<Range>> = BTreeMap::new();
    let mut video = None;
    let mut audio = None;
    let mut origin = None;
    for line in text.lines() {
        let mut fields = line.split('|');
        match fields.next()? {
            "packet" => {
                let i = fields.next()?.parse().ok()?;
                let t = millis(fields.next()?)?;
                let len = millis(fields.next()?)?;
                if len <= 0 {
                    return None;
                }
                packets.entry(i).or_default().push((t, len));
            }
            "stream" => {
                let i = fields.next()?.parse::<u32>().ok()?;
                let kind = match fields.next()? {
                    "video" => &mut video,
                    "audio" => &mut audio,
                    _ => continue,
                };
                if kind.replace(i).is_some_and(|old| old != i) {
                    return None;
                }
            }
            "format" => origin = millis(fields.next()?),
            _ => {}
        }
    }
    let origin = origin?;
    let v = holes(packets.get_mut(&video?)?);
    let a = holes(packets.get_mut(&audio?)?);
    let mut result = vec![];
    for (v0, v1) in v {
        for &(a0, a1) in &a {
            let start = v0.max(a0) - origin;
            let end = v1.min(a1) - origin;
            if end - start >= MIN_GAP {
                result.push((start, end));
            }
        }
    }
    Some(result)
}

fn inspect(file: &Path, window: Range, timeout: Duration) -> Option<Vec<Range>> {
    if !file.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut cmd = crate::process::background(crate::ffmpeg::probe_binary()?);
    let (from, to) = window;
    let interval = if from <= 0 {
        format!("%+{:.3}", to as f64 / 1000.)
    } else {
        format!("{:.3}%{:.3}", from as f64 / 1000., to as f64 / 1000.)
    };
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-read_intervals",
        &interval,
        "-show_entries",
        "packet=stream_index,pts_time,duration_time:stream=index,codec_type:format=start_time",
        "-of",
        "compact=p=1:nk=1",
        "-i",
    ])
    .arg(file);
    let out = crate::process::tool_probe(&mut cmd, timeout).ok()?;
    if !out.status.success() || !out.stderr.is_empty() {
        return None;
    }
    confirmed(std::str::from_utf8(&out.stdout).ok()?)
}

pub(super) fn find(manifest: &SplitManifest, tl: &Timeline, windows: &[Range]) -> Vec<Range> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut budget = 12;
    let mut result = vec![];
    let candidates = tl.progress_jumps();
    for (clip, &(base, end)) in manifest.clips.iter().zip(windows) {
        let Some(file) = clip.final_path.as_deref() else {
            continue;
        };
        let mut last = 0;
        for &(lo, hi) in &candidates {
            if hi <= base || lo >= end {
                continue;
            }
            let mut start = (lo - base - PADDING).max(0).max(last - PADDING);
            let stop = (hi - base + PADDING).min(end - base);
            while start < stop && last < stop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || budget == 0 {
                    return result;
                }
                budget -= 1;
                let until = stop.min(start + MAX_WINDOW);
                if let Some(holes) = inspect(
                    Path::new(file),
                    (start, until),
                    remaining.min(Duration::from_secs(2)),
                ) {
                    for (a, b) in holes {
                        if a >= 0
                            && b <= end - base
                            && result.last().is_none_or(|&(_, e)| e <= base + a)
                        {
                            result.push((base + a, base + b));
                        }
                    }
                }
                last = until;
                start = until - 2 * PADDING;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_both_tracks_and_complete_timing() {
        let text="packet|0|1.400|0.040\npacket|1|1.400|0.021\npacket|1|5.400|0.021\npacket|0|5.450|0.040\nstream|0|video\nstream|1|audio\nformat|1.400";
        assert_eq!(confirmed(text), Some(vec![(40, 4000)]));
        assert_eq!(
            confirmed(&format!("{text}\npacket|1|3.1|0.02")),
            Some(vec![])
        );
        assert_eq!(
            confirmed(&format!("{text}\npacket|0|3.1|0.04")),
            Some(vec![])
        );
        assert_eq!(confirmed(&text.replace("0.040", "N/A")), None);
        assert_eq!(confirmed(&text.replace("1|audio", "1|video")), None);
    }
}
