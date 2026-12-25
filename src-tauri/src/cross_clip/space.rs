//! CRF 编码没有固定码率。按保留片段估算成片，另算同卷临时文件的峰值。
use crate::{error::AppError, i18n::text};
use std::path::Path;

pub(crate) const RESERVE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Space {
    pub min_bytes: u64,
    pub max_bytes: u64,
    pub required_bytes: u64,
    pub available_bytes: Option<u64>,
}

pub(super) struct ClipCost {
    min_per_ms: f64,
    max_per_ms: f64,
}

impl ClipCost {
    pub(super) fn new(
        bytes: u64,
        duration_ms: i64,
        average: Option<&str>,
        nominal: &str,
        canvas: Option<(u32, u32)>,
    ) -> Self {
        let source = bytes as f64 / duration_ms.max(1) as f64;
        let Some((w, h)) = canvas else {
            return Self {
                min_per_ms: source * 0.90,
                max_per_ms: source * 1.10,
            };
        };
        let parse_rate = |fps: &str| {
            fps.split_once('/')
                .and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?))
                .filter(|rate| (1.0..=240.0).contains(rate))
        };
        let fps = average
            .and_then(parse_rate)
            .or_else(|| parse_rate(nominal))
            .unwrap_or(30.0);
        // libx264 veryfast CRF18 无 B 帧，保留 VFR，AAC 192k。覆盖低动态到高运动，
        // 用原片平均码率修正高码率上界。区间是估算，运行时另行监视剩余空间。
        let pixels = f64::from(w) * f64::from(h) * fps;
        let rate = |bpp: f64| (pixels * bpp + 192_000.0) / 8_000.0;
        Self {
            min_per_ms: rate(0.06).min(source).max(192_000.0 / 8_000.0),
            max_per_ms: rate(0.40).max(source * 1.25) * 1.03,
        }
    }
}

pub(super) fn estimate(
    costs: &[ClipCost],
    ranges: &[(i64, i64)],
    staged: bool,
    archive: u64,
    dir: &Path,
) -> Space {
    debug_assert_eq!(costs.len(), ranges.len());
    let mut min_bytes = 0u64;
    let mut max_bytes = 0u64;
    for (cost, &(start, end)) in costs.iter().zip(ranges) {
        let ms = end.saturating_sub(start).max(0) as f64;
        min_bytes = min_bytes.saturating_add((ms * cost.min_per_ms) as u64);
        max_bytes = max_bytes.saturating_add((ms * cost.max_per_ms).ceil() as u64);
    }
    // 转码、裁剪和混合封装的中间分段与最终输出并存。弹幕另留原始和回放副本。
    let required_bytes = max_bytes
        .saturating_mul(if staged { 2 } else { 1 })
        .saturating_add(archive.saturating_mul(2))
        .saturating_add(RESERVE);
    Space {
        min_bytes,
        max_bytes,
        required_bytes,
        available_bytes: fs4::available_space(dir).ok(),
    }
}

pub(crate) fn check(available: Option<u64>, required: u64) -> Result<(), AppError> {
    match available {
        Some(free) if free >= required => Ok(()),
        Some(_) => Err(AppError::User(
            text(
                "合并所需的临时空间不足，原片已保留",
                "Insufficient temporary space for merging. Originals kept.",
            )
            .into(),
        )),
        None => Err(AppError::User(
            text(
                "无法读取合并目标的剩余空间，原片已保留",
                "Cannot check available space for merging. Originals kept.",
            )
            .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_recordings_fit_and_frame_rate_duration_and_staging_change_budget() {
        let dir = tempfile::tempdir().unwrap();
        for (ms, input, actual) in [
            (62_955, 11_954_000, 72_014_982),
            (231_721, 65_851_000, 574_467_221),
        ] {
            let budget = |fps, duration, staged| {
                estimate(
                    &[ClipCost::new(input, ms, None, fps, Some((1920, 1080)))],
                    &[(0, duration)],
                    staged,
                    500,
                    dir.path(),
                )
            };
            let p = budget("30/1", ms, true);
            assert!((p.min_bytes..=p.max_bytes).contains(&actual));
            assert_eq!(p.required_bytes, p.max_bytes * 2 + RESERVE + 1000);
            assert!(budget("60000/1001", ms, true).max_bytes > p.max_bytes * 19 / 10);
            assert_eq!(budget("0/0", ms, true).max_bytes, p.max_bytes);
            assert!(budget("30/1", ms / 2, true).max_bytes <= p.max_bytes / 2 + 1);
            assert!(budget("30/1", ms, false).required_bytes < p.required_bytes);
            assert!(check(Some(p.required_bytes - 1), p.required_bytes).is_err());
            assert!(check(Some(p.required_bytes), p.required_bytes).is_ok());
            assert!(check(None, p.required_bytes).is_err());
        }
    }

    #[test]
    fn vfr_uses_average_then_valid_nominal_rate() {
        let rate =
            |avg, nominal| ClipCost::new(1000, 1000, avg, nominal, Some((1920, 1080))).max_per_ms;
        assert_eq!(rate(Some("60/1"), "1000/1"), rate(None, "60/1"));
        assert_eq!(rate(Some("30/1"), "120/1"), rate(None, "30/1"));
        assert_eq!(rate(Some("1000/1"), "60/1"), rate(None, "60/1"));
    }

    #[test]
    fn copy_and_high_bitrate_sources_use_input_size() {
        let dir = tempfile::tempdir().unwrap();
        let cost = |canvas| ClipCost::new(100_000_000, 10_000, None, "30/1", canvas);
        let p = estimate(
            &[cost(None), cost(None)],
            &[(1000, 9000), (0, 2000)],
            true,
            0,
            dir.path(),
        );
        assert_eq!(p.max_bytes, 110_000_000);
        assert!(cost(Some((640, 360))).max_per_ms > cost(None).max_per_ms);
    }
}
