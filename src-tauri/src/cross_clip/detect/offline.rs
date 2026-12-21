//! 301 §2.2 离线跨文件重复分析（纯函数，不读写文件）。
//!
//! 与共用 `compare_windows` 分开：
//! - 只用实际解码出的样本/帧时长，不把请求的 15 秒当真实结尾；
//! - 音画两轨分别得出安全边界，取较短者并向保留内容取整；
//! - 低动态画面只在音画唯一对齐后做第二次精细验证，拒绝静止、台标、
//!   字幕/滚动条、静音、冲突和多解。

use super::*;

const OFFLINE_VIDEO_FRAME_MS: i64 = 100;
const OFFLINE_AUDIO_FRAME_MS: i64 = 10;

/// 精细验证时，单像素跨帧变化 RMS 至少达到该灰度值才计入有效变化。
const FINE_ACTIVE_RMS: f32 = 0.60;
/// 精细验证的三段时间里，每段变化 RMS 至少要高于该值才算连续变化。
const FINE_SEGMENT_RMS: f32 = 0.25;
/// 音画按同一全局偏移对齐后，有效时间残差相关的最低均值。
const FINE_MIN_CORR: f32 = 0.50;
/// 至少需要多少对帧才能做低动态画面精细验证。
const FINE_MIN_FRAMES: usize = VIDEO_MIN_FRAMES;
/// 有效变化像素数与占比下限，过滤单点压缩噪声。
const FINE_MIN_ACTIVE_PIXELS: usize = 10;
const FINE_ACTIVE_PERCENT: usize = 1;
/// 画面分块：要求变化跨越多个块，且同时具备横向、纵向跨度。
const FINE_TILE_COLS: usize = 4;
const FINE_TILE_ROWS: usize = 3;
const FINE_MIN_TILES: usize = 3;
const FINE_MIN_SPAN_PERCENT: usize = 18;
/// 竞争位置粗筛时最多取用的时间采样数。
const FINE_MAX_TAPS: usize = 32;

pub(super) fn analyze(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
) -> WindowVerdict {
    analyze_impl(
        old_audio, old_video, new_audio, new_video, old_ms, new_ms, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_with_fine(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_fine: &[u8],
    new_fine: &[u8],
    fine: FineVideo,
    old_ms: i64,
    new_ms: i64,
) -> WindowVerdict {
    analyze_impl(
        old_audio,
        old_video,
        new_audio,
        new_video,
        old_ms,
        new_ms,
        Some((old_fine, new_fine, fine)),
    )
}

fn analyze_impl(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
    fine: Option<(&[u8], &[u8], FineVideo)>,
) -> WindowVerdict {
    if !precheck(old_ms, new_ms) {
        return WindowVerdict::Short;
    }
    let oa = match extract_audio(old_audio) {
        Some(feat) => feat,
        None if audio_bytes_available(old_audio) => return WindowVerdict::Rejected("old-audio"),
        None => return WindowVerdict::Short,
    };
    let na = match extract_audio(new_audio) {
        Some(feat) => feat,
        None if audio_bytes_available(new_audio) => return WindowVerdict::Rejected("new-audio"),
        None => return WindowVerdict::Short,
    };
    let ov = match extract_video(old_video) {
        Some(frames) => frames,
        None if video_bytes_available(old_video) => return WindowVerdict::Rejected("old-video"),
        None => return WindowVerdict::Short,
    };
    let nv = match extract_video(new_video) {
        Some(frames) => frames,
        None if video_bytes_available(new_video) => return WindowVerdict::Rejected("new-video"),
        None => return WindowVerdict::Short,
    };

    if !audio_window_active(&oa) || !audio_window_active(&na) {
        return WindowVerdict::Rejected("audio-silence");
    }

    // 实际样本/帧换算出的有效时长；请求的 15 秒只作上限，不替代真实长度。
    let old_audio_ms = audio_track_ms(old_audio, old_ms);
    let new_audio_ms = audio_track_ms(new_audio, new_ms);
    let old_video_ms = video_track_ms(old_video, old_ms);
    let new_video_ms = video_track_ms(new_video, new_ms);
    let Some((max_overlap_ms, lag_lo_ms, lag_hi_ms)) = offline_bounds(
        old_ms,
        new_ms,
        old_audio_ms,
        old_video_ms,
        new_audio_ms,
        new_video_ms,
    ) else {
        return WindowVerdict::Short;
    };

    let off_ms = match offline_audio_lag(old_audio, new_audio, &oa, &na, lag_lo_ms, lag_hi_ms) {
        Ok(value) => value,
        Err(OfflineAudioFailure::NoEvidence) => return WindowVerdict::NoOverlap,
        Err(OfflineAudioFailure::Ambiguous) => return WindowVerdict::Rejected("audio-ambiguous"),
    };
    if off_ms < lag_lo_ms || off_ms > lag_hi_ms {
        return WindowVerdict::NoOverlap;
    }
    let audio_overlap_ms = (old_audio_ms - off_ms).min(new_audio_ms);
    if audio_overlap_ms < MIN_OVERLAP_MS || audio_overlap_ms > max_overlap_ms {
        return WindowVerdict::NoOverlap;
    }

    // 音画时间必须一致；视频支持长度取实际帧覆盖，不按名义窗口估算。
    match verify_video_base(
        &ov,
        &nv,
        old_video_ms,
        new_video_ms,
        off_ms,
        audio_overlap_ms,
    ) {
        BaseVideo::Verified(overlap_ms) => WindowVerdict::Match {
            overlap_ms,
            offset_ms: off_ms,
        },
        BaseVideo::LowMotion(overlap_ms) => {
            let fine_result = verify_fine_with_source(&ov, &nv, fine, off_ms, overlap_ms);
            match fine_result {
                Ok(()) => WindowVerdict::Match {
                    overlap_ms,
                    offset_ms: off_ms,
                },
                Err(FineFailure::Short) => WindowVerdict::Short,
                Err(FineFailure::Static) => WindowVerdict::Rejected("video-static"),
                Err(FineFailure::Conflict) => WindowVerdict::Rejected("av-conflict"),
                Err(FineFailure::Ambiguous) => WindowVerdict::Rejected("video-ambiguous"),
            }
        }
        BaseVideo::Failed(VideoFailure::Short) => WindowVerdict::Short,
        BaseVideo::Failed(VideoFailure::NoRemainder) => WindowVerdict::NoOverlap,
        BaseVideo::Failed(VideoFailure::Static) => WindowVerdict::Rejected("video-static"),
        BaseVideo::Failed(VideoFailure::Conflict | VideoFailure::TimeConflict) => {
            WindowVerdict::Rejected("av-conflict")
        }
        BaseVideo::Failed(VideoFailure::Ambiguous) => WindowVerdict::Rejected("video-ambiguous"),
    }
}

fn audio_track_ms(bytes: &[u8], file_ms: i64) -> i64 {
    let samples = (bytes.len() / 2) as i64;
    let raw_ms = samples * 1000 / AUDIO_SR as i64;
    raw_ms.min(file_ms.clamp(0, WINDOW_MS))
}

fn video_track_ms(bytes: &[u8], file_ms: i64) -> i64 {
    let frames = (bytes.len() / VIDEO_PIXELS).min(VIDEO_MAX_FRAMES) as i64;
    (frames * OFFLINE_VIDEO_FRAME_MS).min(file_ms.clamp(0, WINDOW_MS))
}

/// 所有轨道在当前窗口内能证明的最大重合；新轨至少留 1ms 以确认并非整份重复。
fn offline_bounds(
    old_ms: i64,
    new_ms: i64,
    old_audio_ms: i64,
    old_video_ms: i64,
    new_audio_ms: i64,
    new_video_ms: i64,
) -> Option<(i64, i64, i64)> {
    let max_overlap_ms = old_ms
        .saturating_sub(MIN_REMAINDER_MS)
        .min(new_ms.saturating_sub(MIN_REMAINDER_MS))
        .min(old_audio_ms)
        .min(old_video_ms)
        .min(new_audio_ms.saturating_sub(1))
        .min(new_video_ms.saturating_sub(1))
        .min(WINDOW_MS);
    if max_overlap_ms < MIN_OVERLAP_MS {
        return None;
    }
    let lag_lo_ms = old_audio_ms - max_overlap_ms;
    let lag_hi_ms = old_audio_ms - MIN_OVERLAP_MS;
    if lag_lo_ms < 0 || lag_hi_ms < lag_lo_ms || lag_hi_ms < 0 {
        return None;
    }
    Some((max_overlap_ms, lag_lo_ms, lag_hi_ms))
}

enum OfflineAudioFailure {
    NoEvidence,
    Ambiguous,
}

fn offline_audio_lag(
    old_audio: &[u8],
    new_audio: &[u8],
    oa: &AudioFeat,
    na: &AudioFeat,
    lag_lo_ms: i64,
    lag_hi_ms: i64,
) -> Result<i64, OfflineAudioFailure> {
    // waveform_lag 的入参以 10ms 帧为单位，搜索范围向外取整，结果再按 ms 复核。
    let wave_lo = (lag_lo_ms.max(0) / OFFLINE_AUDIO_FRAME_MS) as usize;
    let wave_hi =
        ((lag_hi_ms.max(0) + OFFLINE_AUDIO_FRAME_MS - 1) / OFFLINE_AUDIO_FRAME_MS) as usize;
    let exact = waveform_lag(old_audio, new_audio, wave_lo, wave_hi)
        .filter(|off| *off >= lag_lo_ms && *off <= lag_hi_ms);

    let (off_ms, from_waveform) = match exact {
        Some(ms) => (ms, true),
        None => {
            if oa.frames <= 2 * AUDIO_RADIUS + 3 || na.frames <= 2 * AUDIO_RADIUS + 3 {
                return Err(OfflineAudioFailure::NoEvidence);
            }
            let frame_lo =
                ((lag_lo_ms.max(0) + OFFLINE_AUDIO_FRAME_MS - 1) / OFFLINE_AUDIO_FRAME_MS) as usize;
            let frame_hi = (lag_hi_ms.max(0) / OFFLINE_AUDIO_FRAME_MS) as usize;
            let frame_hi = frame_hi.min(oa.frames.saturating_sub(2 * AUDIO_RADIUS + 3));
            if frame_lo > frame_hi {
                return Err(OfflineAudioFailure::NoEvidence);
            }
            match find_best_lag_detail(oa, na, frame_lo, frame_hi) {
                Ok(lag) => (lag as i64 * OFFLINE_AUDIO_FRAME_MS, false),
                Err(LagFailure::Ambiguous) => return Err(OfflineAudioFailure::Ambiguous),
                Err(LagFailure::NoEvidence) => return Err(OfflineAudioFailure::NoEvidence),
            }
        }
    };
    if off_ms < lag_lo_ms || off_ms > lag_hi_ms {
        return Err(OfflineAudioFailure::NoEvidence);
    }

    // 波形精确 lag 再用连续特征对齐复核；fallback 已由 find_best_lag_detail 复核。
    if from_waveform {
        let center = ((off_ms + OFFLINE_AUDIO_FRAME_MS / 2) / OFFLINE_AUDIO_FRAME_MS) as usize;
        let mut corroborated = false;
        for delta in -2i64..=2 {
            let lag = center as i64 + delta;
            if lag < 0 {
                continue;
            }
            let Some(stats) = audio_align(oa, na, lag as usize) else {
                continue;
            };
            if passes_audio(&stats) {
                corroborated = true;
                break;
            }
        }
        if !corroborated {
            return Err(OfflineAudioFailure::NoEvidence);
        }
    }
    Ok(off_ms)
}

enum BaseVideo {
    Verified(i64),
    LowMotion(i64),
    Failed(VideoFailure),
}

fn verify_video_base(
    old: &VideoFrames,
    new: &VideoFrames,
    old_video_ms: i64,
    new_video_ms: i64,
    off_ms: i64,
    audio_overlap_ms: i64,
) -> BaseVideo {
    if off_ms < 0 || old.frames < VIDEO_MIN_FRAMES || new.frames < VIDEO_MIN_FRAMES {
        return BaseVideo::Failed(VideoFailure::Short);
    }
    let base = off_ms / OFFLINE_VIDEO_FRAME_MS;
    let search_lo = base.saturating_sub(VIDEO_SHIFT_TOL as i64).max(0);
    let search_hi = base + VIDEO_SHIFT_TOL as i64;
    let mut best: Option<(usize, i64, usize, VideoStats, i64)> = None;
    for shift_i in search_lo..=search_hi {
        let shift = shift_i as usize;
        if shift >= old.frames {
            continue;
        }
        // 10fps 取样只用于验证位置。若处在同一采样格内，按精确的双轨对齐点
        // 计算剩余覆盖，避免把 5.48 秒量化成 5.50 秒，导致后续弹幕整体迟到。
        let sampled_ms = shift as i64 * OFFLINE_VIDEO_FRAME_MS;
        let matched_ms = if (sampled_ms - off_ms).abs() <= OFFLINE_VIDEO_FRAME_MS / 2 {
            off_ms
        } else {
            sampled_ms.max(off_ms)
        };
        let old_remaining_ms = old_video_ms - matched_ms;
        if old_remaining_ms <= 0 {
            continue;
        }
        let overlap_ms = audio_overlap_ms.min(old_remaining_ms).min(new_video_ms);
        if overlap_ms < MIN_OVERLAP_MS {
            continue;
        }
        let need_frames =
            ((overlap_ms + OFFLINE_VIDEO_FRAME_MS - 1) / OFFLINE_VIDEO_FRAME_MS) as usize;
        let common = (old.frames - shift).min(new.frames);
        let count = need_frames.min(common);
        if count < VIDEO_MIN_FRAMES || count >= new.frames {
            continue;
        }
        let stats = video_shift_stats(old, new, shift, count);
        let time_err = (shift as i64 * OFFLINE_VIDEO_FRAME_MS - off_ms).abs();
        let better = match &best {
            None => true,
            Some((_, _, _, current, current_err)) => {
                stats.mean > current.mean + 1e-5
                    || ((stats.mean - current.mean).abs() <= 1e-5 && time_err < *current_err)
            }
        };
        if better {
            best = Some((shift, overlap_ms, count, stats, time_err));
        }
    }
    let Some((shift, overlap_ms, count, stats, time_err)) = best else {
        return BaseVideo::Failed(VideoFailure::Short);
    };
    if time_err as f32 > VIDEO_TIME_TOL_FRAMES * OFFLINE_VIDEO_FRAME_MS as f32 {
        return BaseVideo::Failed(VideoFailure::TimeConflict);
    }
    let spatial_bad = stats.old_seg.mean_std < VIDEO_MEAN_STD
        || stats.new_seg.mean_std < VIDEO_MEAN_STD
        || stats.old_seg.nonblack < VIDEO_NONBLACK_FRAC
        || stats.new_seg.nonblack < VIDEO_NONBLACK_FRAC;
    if spatial_bad {
        return BaseVideo::Failed(VideoFailure::Static);
    }
    if stats.mean < VIDEO_MEAN_MIN || stats.good_frac < VIDEO_GOOD_FRAC {
        return BaseVideo::Failed(VideoFailure::Conflict);
    }
    let dynamic = stats.old_seg.motion >= VIDEO_MOTION_MIN
        && stats.new_seg.motion >= VIDEO_MOTION_MIN
        && stats.old_seg.active >= VIDEO_ACTIVE_FRAC
        && stats.new_seg.active >= VIDEO_ACTIVE_FRAC;
    if !dynamic {
        return BaseVideo::LowMotion(overlap_ms);
    }

    let min_compare = (count / 2).max(6);
    for other_shift in 0..old.frames {
        if other_shift.abs_diff(shift) <= VIDEO_SHIFT_TOL {
            continue;
        }
        let compare_count = new.frames.min(old.frames - other_shift).min(count);
        if compare_count < min_compare
            || (compare_count as i64) * OFFLINE_VIDEO_FRAME_MS * 2 < overlap_ms
        {
            continue;
        }
        let competing = mean_frame_corr(old, new, other_shift, compare_count);
        if competing >= VIDEO_COMPETITOR_MAX
            || stats.mean - competing < VIDEO_UNIQUE_GAP.max((1.0 - stats.mean) * 0.7)
        {
            return BaseVideo::Failed(VideoFailure::Ambiguous);
        }
    }
    BaseVideo::Verified(overlap_ms)
}

// ---------------- 低动态画面精细二次验证 ----------------

fn verify_fine_with_source(
    old_low: &VideoFrames,
    new_low: &VideoFrames,
    fine: Option<(&[u8], &[u8], FineVideo)>,
    off_ms: i64,
    limit_ms: i64,
) -> Result<(), FineFailure> {
    if let Some((old_bytes, new_bytes, spec)) = fine {
        if let Some(result) = verify_fine_from_bytes(old_bytes, new_bytes, spec, off_ms, limit_ms) {
            match result {
                Err(FineFailure::Short) => {
                    // 细帧覆盖不足时退回低清帧验证；其余硬结论不回退。
                }
                other => return other,
            }
        }
    }
    let old = FineFrames {
        width: VIDEO_W,
        height: VIDEO_H,
        frame_ms: OFFLINE_VIDEO_FRAME_MS,
        start_ms: 0,
        frames: old_low.frames,
        data: &old_low.raw,
    };
    let new = FineFrames {
        width: VIDEO_W,
        height: VIDEO_H,
        frame_ms: OFFLINE_VIDEO_FRAME_MS,
        start_ms: 0,
        frames: new_low.frames,
        data: &new_low.raw,
    };
    verify_fine(&old, &new, off_ms, limit_ms)
}

fn verify_fine_from_bytes(
    old_bytes: &[u8],
    new_bytes: &[u8],
    spec: FineVideo,
    off_ms: i64,
    limit_ms: i64,
) -> Option<Result<(), FineFailure>> {
    let old = FineFrames::parse(
        old_bytes,
        spec.width,
        spec.height,
        spec.frame_ms,
        spec.old_start_ms,
    )?;
    let new = FineFrames::parse(
        new_bytes,
        spec.width,
        spec.height,
        spec.frame_ms,
        spec.new_start_ms,
    )?;
    Some(verify_fine(&old, &new, off_ms, limit_ms))
}

struct FineFrames<'a> {
    width: usize,
    height: usize,
    frame_ms: i64,
    start_ms: i64,
    frames: usize,
    data: &'a [u8],
}

impl<'a> FineFrames<'a> {
    fn parse(
        bytes: &'a [u8],
        width: usize,
        height: usize,
        frame_ms: i64,
        start_ms: i64,
    ) -> Option<Self> {
        if width < 4 || height < 4 || frame_ms <= 0 {
            return None;
        }
        let pixels = width.checked_mul(height)?;
        let frames = bytes.len() / pixels;
        if frames < FINE_MIN_FRAMES {
            return None;
        }
        Some(Self {
            width,
            height,
            frame_ms,
            start_ms,
            frames,
            data: bytes,
        })
    }

    fn pixels(&self) -> usize {
        self.width * self.height
    }

    fn frame(&self, index: usize) -> &'a [u8] {
        let pixels = self.pixels();
        let base = index * pixels;
        &self.data[base..base + pixels]
    }
}

#[derive(Clone, Copy)]
struct PairSpan {
    new_start: usize,
    old_start: usize,
    count: usize,
}

fn pair_span(
    old: &FineFrames<'_>,
    new: &FineFrames<'_>,
    shift: isize,
    limit_ms: i64,
) -> Option<PairSpan> {
    if old.frame_ms != new.frame_ms || old.frame_ms <= 0 || limit_ms <= 0 {
        return None;
    }
    let frame_ms = old.frame_ms;
    let mut j_lo = 0i64;
    let mut j_hi = new.frames as i64 - 1;
    if new.start_ms >= limit_ms {
        return None;
    }
    if new.start_ms < 0 {
        let skip = (-new.start_ms + frame_ms - 1) / frame_ms;
        if skip > j_hi {
            return None;
        }
        j_lo = skip;
    }
    let max_new_time = limit_ms - 1 - new.start_ms.max(0);
    if max_new_time < 0 {
        return None;
    }
    j_hi = j_hi.min(max_new_time.div_euclid(frame_ms));
    let old_limit = old.frames as i64 - 1 - shift as i64;
    if old_limit < 0 {
        return None;
    }
    j_hi = j_hi.min(old_limit);
    let min_old_time = if shift < 0 { (-shift) as i64 } else { 0 };
    j_lo = j_lo.max(min_old_time);
    if j_hi < j_lo {
        return None;
    }
    let j_hi = j_hi as usize;
    let j_lo = j_lo as usize;
    let count = j_hi - j_lo + 1;
    let old_start = (j_lo as i64 + shift as i64) as usize;
    Some(PairSpan {
        new_start: j_lo,
        old_start,
        count,
    })
}

struct FineScore {
    corr: f32,
    active_pixels: usize,
    old_active_pixels: usize,
    new_active_pixels: usize,
    sampled_pixels: usize,
    tiles: usize,
    rows: usize,
    cols: usize,
    bbox_w: usize,
    bbox_h: usize,
    segments: usize,
}

impl FineScore {
    fn distribution_ok(&self, width: usize, height: usize) -> bool {
        self.tiles >= FINE_MIN_TILES
            && self.rows >= 2
            && self.cols >= 2
            && self.bbox_w * 100 >= width * FINE_MIN_SPAN_PERCENT
            && self.bbox_h * 100 >= height * FINE_MIN_SPAN_PERCENT
    }

    fn enough_activity(&self) -> bool {
        self.active_pixels >= FINE_MIN_ACTIVE_PIXELS
            && self.active_pixels * 100 >= self.sampled_pixels * FINE_ACTIVE_PERCENT
    }

    fn old_enough_activity(&self) -> bool {
        self.old_active_pixels >= FINE_MIN_ACTIVE_PIXELS
            && self.old_active_pixels * 100 >= self.sampled_pixels * FINE_ACTIVE_PERCENT
    }

    fn new_enough_activity(&self) -> bool {
        self.new_active_pixels >= FINE_MIN_ACTIVE_PIXELS
            && self.new_active_pixels * 100 >= self.sampled_pixels * FINE_ACTIVE_PERCENT
    }

    fn valid(&self, width: usize, height: usize) -> bool {
        self.enough_activity()
            && self.corr >= FINE_MIN_CORR
            && self.distribution_ok(width, height)
            && self.segments >= 2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FineFailure {
    Short,
    Static,
    Conflict,
    Ambiguous,
}

fn verify_fine(
    old: &FineFrames<'_>,
    new: &FineFrames<'_>,
    off_ms: i64,
    limit_ms: i64,
) -> Result<(), FineFailure> {
    if old.width != new.width
        || old.height != new.height
        || old.frame_ms != new.frame_ms
        || old.frame_ms <= 0
    {
        return Err(FineFailure::Short);
    }
    let frame_ms = old.frame_ms;
    let tol_ms = (frame_ms as f32 * 1.6).round() as i64;
    let shift_num = off_ms + new.start_ms - old.start_ms;
    let center = shift_num.div_euclid(frame_ms);
    let mut candidates: Vec<(isize, FineScore)> = Vec::new();
    for delta in -3i64..=3 {
        let shift = center + delta;
        let time_err = old.start_ms + shift * frame_ms - (new.start_ms + off_ms);
        if time_err.abs() > tol_ms {
            continue;
        }
        let Some(span) = pair_span(old, new, shift as isize, limit_ms) else {
            continue;
        };
        if span.count < FINE_MIN_FRAMES {
            continue;
        }
        let Some(score) = score_sequence(
            old,
            new,
            span.new_start,
            span.old_start,
            span.count,
            1,
            usize::MAX,
        ) else {
            continue;
        };
        candidates.push((shift as isize, score));
    }
    let Some((best_shift, best_score)) = candidates
        .iter()
        .max_by(|a, b| {
            a.1.corr
                .total_cmp(&b.1.corr)
                .then(a.1.active_pixels.cmp(&b.1.active_pixels))
                .then(b.0.cmp(&a.0))
        })
        .map(|(shift, score)| (*shift, score))
    else {
        return Err(FineFailure::Short);
    };

    if !best_score.old_enough_activity() || !best_score.new_enough_activity() {
        return Err(FineFailure::Static);
    }
    if !best_score.enough_activity() {
        // 两轨各自有变化但重叠区域几乎不共同变化：画面内容不同步/不同。
        return Err(FineFailure::Conflict);
    }
    if !best_score.distribution_ok(old.width, old.height) {
        return Err(FineFailure::Static);
    }
    if best_score.segments < 2 {
        return Err(FineFailure::Static);
    }
    if best_score.corr < FINE_MIN_CORR {
        return Err(FineFailure::Conflict);
    }

    // 全局竞争位置：低动态画面不能只靠全帧相似度排除循环/多解。
    let coarse_step = if old.width * old.height > 4096 {
        4
    } else if old.width * old.height > 1024 {
        2
    } else {
        1
    };
    let min_shift = -(new.frames as isize - 1);
    let max_shift = old.frames as isize - 1;
    for shift in min_shift..=max_shift {
        if shift.abs_diff(best_shift) <= 1 {
            continue;
        }
        let Some(span) = pair_span(old, new, shift, limit_ms) else {
            continue;
        };
        if span.count < FINE_MIN_FRAMES {
            continue;
        }
        let Some(coarse) = score_sequence(
            old,
            new,
            span.new_start,
            span.old_start,
            span.count,
            coarse_step,
            FINE_MAX_TAPS,
        ) else {
            continue;
        };
        if coarse.corr < FINE_MIN_CORR - 0.10
            || !coarse.old_enough_activity()
            || !coarse.new_enough_activity()
        {
            continue;
        }
        let Some(other) = score_sequence(
            old,
            new,
            span.new_start,
            span.old_start,
            span.count,
            1,
            usize::MAX,
        ) else {
            continue;
        };
        if other.valid(old.width, old.height) {
            return Err(FineFailure::Ambiguous);
        }
        if other.corr >= FINE_MIN_CORR - 0.08
            && best_score.corr - other.corr < 0.08
            && other.old_enough_activity()
            && other.new_enough_activity()
        {
            return Err(FineFailure::Ambiguous);
        }
    }
    Ok(())
}

fn sample_positions(width: usize, height: usize, step: usize) -> Vec<(usize, usize, usize)> {
    let mut positions = Vec::new();
    let mut y = 0usize;
    while y < height {
        let mut x = 0usize;
        while x < width {
            positions.push((x, y, y * width + x));
            x += step;
        }
        y += step;
    }
    positions
}

fn score_sequence(
    old: &FineFrames<'_>,
    new: &FineFrames<'_>,
    new_start: usize,
    old_start: usize,
    count: usize,
    spatial_step: usize,
    max_transitions: usize,
) -> Option<FineScore> {
    if count < 2 || old.width != new.width || old.height != new.height {
        return None;
    }
    if old_start + count > old.frames || new_start + count > new.frames {
        return None;
    }
    let width = old.width;
    let height = old.height;
    let positions = sample_positions(width, height, spatial_step);
    let sampled = positions.len();
    if sampled == 0 {
        return None;
    }
    let transitions = count - 1;
    let tap_stride = if transitions > max_transitions {
        transitions.div_ceil(max_transitions)
    } else {
        1
    };
    let mut eo = vec![0.0f32; sampled];
    let mut en = vec![0.0f32; sampled];
    let mut cross = vec![0.0f32; sampled];
    let mut taps = 0usize;
    for t in (0..transitions).step_by(tap_stride) {
        let old_a = old.frame(old_start + t);
        let old_b = old.frame(old_start + t + 1);
        let new_a = new.frame(new_start + t);
        let new_b = new.frame(new_start + t + 1);
        let mut mean_old = 0.0f32;
        let mut mean_new = 0.0f32;
        for &(_, _, p) in &positions {
            mean_old += f32::from(old_b[p]) - f32::from(old_a[p]);
            mean_new += f32::from(new_b[p]) - f32::from(new_a[p]);
        }
        mean_old /= sampled as f32;
        mean_new /= sampled as f32;
        for (index, &(_, _, p)) in positions.iter().enumerate() {
            let do_ = f32::from(old_b[p]) - f32::from(old_a[p]) - mean_old;
            let dn = f32::from(new_b[p]) - f32::from(new_a[p]) - mean_new;
            eo[index] += do_ * do_;
            en[index] += dn * dn;
            cross[index] += do_ * dn;
        }
        taps += 1;
    }
    if taps == 0 {
        return None;
    }
    let threshold = taps as f32 * FINE_ACTIVE_RMS * FINE_ACTIVE_RMS;

    let mut active = 0usize;
    let mut old_active = 0usize;
    let mut new_active = 0usize;
    let mut active_indices = Vec::new();
    let mut eo_sum = 0.0f32;
    let mut en_sum = 0.0f32;
    let mut cross_sum = 0.0f32;
    let mut tile_counts = [0usize; FINE_TILE_COLS * FINE_TILE_ROWS];
    let mut tile_samples = [0usize; FINE_TILE_COLS * FINE_TILE_ROWS];
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = height;
    let mut max_y = 0usize;
    for (index, &(x, y, _)) in positions.iter().enumerate() {
        let tx = x * FINE_TILE_COLS / width;
        let ty = y * FINE_TILE_ROWS / height;
        let tile = ty * FINE_TILE_COLS + tx;
        tile_samples[tile] += 1;
        let old_on = eo[index] >= threshold;
        let new_on = en[index] >= threshold;
        if old_on {
            old_active += 1;
        }
        if new_on {
            new_active += 1;
        }
        if old_on && new_on {
            active += 1;
            active_indices.push(index);
            eo_sum += eo[index];
            en_sum += en[index];
            cross_sum += cross[index];
            tile_counts[tile] += 1;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    let corr = if eo_sum > 0.0 && en_sum > 0.0 {
        cross_sum / (eo_sum * en_sum).sqrt()
    } else {
        0.0
    };

    let mut active_tiles = 0usize;
    let mut row_mask = 0u32;
    let mut col_mask = 0u32;
    for ty in 0..FINE_TILE_ROWS {
        for tx in 0..FINE_TILE_COLS {
            let index = ty * FINE_TILE_COLS + tx;
            let tile_need = (tile_samples[index] / 100).max(2);
            if tile_counts[index] >= tile_need && tile_counts[index] > 0 {
                active_tiles += 1;
                row_mask |= 1 << ty;
                col_mask |= 1 << tx;
            }
        }
    }

    let mut segments = 0usize;
    if !active_indices.is_empty() {
        let mut seg_old_active = [0.0f32; 3];
        let mut seg_new_active = [0.0f32; 3];
        let mut seg_taps = [0usize; 3];
        for t in (0..transitions).step_by(tap_stride) {
            let old_a = old.frame(old_start + t);
            let old_b = old.frame(old_start + t + 1);
            let new_a = new.frame(new_start + t);
            let new_b = new.frame(new_start + t + 1);
            let mut mean_old = 0.0f32;
            let mut mean_new = 0.0f32;
            for &(_, _, p) in &positions {
                mean_old += f32::from(old_b[p]) - f32::from(old_a[p]);
                mean_new += f32::from(new_b[p]) - f32::from(new_a[p]);
            }
            mean_old /= sampled as f32;
            mean_new /= sampled as f32;
            let seg = (t * 3 / transitions).min(2);
            seg_taps[seg] += 1;
            for &index in &active_indices {
                let p = positions[index].2;
                let do_ = f32::from(old_b[p]) - f32::from(old_a[p]) - mean_old;
                let dn = f32::from(new_b[p]) - f32::from(new_a[p]) - mean_new;
                seg_old_active[seg] += do_ * do_;
                seg_new_active[seg] += dn * dn;
            }
        }
        let segment_threshold = FINE_SEGMENT_RMS * FINE_SEGMENT_RMS * active_indices.len() as f32;
        for seg in 0..3 {
            if seg_taps[seg] > 0
                && seg_old_active[seg] >= segment_threshold * seg_taps[seg] as f32
                && seg_new_active[seg] >= segment_threshold * seg_taps[seg] as f32
            {
                segments += 1;
            }
        }
    }

    let (bbox_w, bbox_h) = if active > 0 {
        (
            (max_x - min_x + spatial_step).min(width),
            (max_y - min_y + spatial_step).min(height),
        )
    } else {
        (0, 0)
    };
    Some(FineScore {
        corr,
        active_pixels: active,
        old_active_pixels: old_active,
        new_active_pixels: new_active,
        sampled_pixels: sampled,
        tiles: active_tiles,
        rows: row_mask.count_ones() as usize,
        cols: col_mask.count_ones() as usize,
        bbox_w,
        bbox_h,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state >> 33
    }

    fn synth_audio(seed: u64, ms: usize) -> Vec<i16> {
        let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
        let mut out = Vec::with_capacity(ms * AUDIO_SR / 1000);
        let mut phase = 0.0f32;
        for _ in 0..ms / 10 {
            let r = lcg(&mut state);
            let freq = 180.0 + (r % 12) as f32 * 240.0;
            let amp = 0.12 + ((r >> 20) % 70) as f32 / 100.0;
            for _ in 0..AUDIO_SR / 100 {
                phase += std::f32::consts::TAU * freq / AUDIO_SR as f32;
                if phase > std::f32::consts::TAU {
                    phase -= std::f32::consts::TAU;
                }
                out.push((phase.sin() * amp * 30_000.0) as i16);
            }
        }
        out
    }

    fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn degrade_audio(samples: &[i16]) -> Vec<i16> {
        let mut prev = 0.0f32;
        samples
            .iter()
            .map(|&s| {
                let x = f32::from(s);
                let y = 0.8 * (0.75 * x + 0.25 * prev) + 20.0;
                prev = x;
                y as i16
            })
            .collect()
    }

    fn synth_frames(seed: u64, count: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(count * VIDEO_PIXELS);
        for idx in 0..count {
            let mut state = seed ^ (idx as u64 + 1).wrapping_mul(0x9e37_79b9);
            let phase = (lcg(&mut state) % 628) as f32 / 100.0;
            let bx = (lcg(&mut state) % (VIDEO_W as u64 - 6)) as usize;
            let by = (lcg(&mut state) % (VIDEO_H as u64 - 4)) as usize;
            for y in 0..VIDEO_H {
                for x in 0..VIDEO_W {
                    let mut v = 120.0
                        + 60.0 * (x as f32 * 0.45 + y as f32 * 0.3 + phase).sin()
                        + 25.0 * (x as f32 * 1.1 - y as f32 * 0.7 - phase * 2.0).cos();
                    if x >= bx && x < bx + 6 && y >= by && y < by + 4 {
                        v = 235.0;
                    }
                    out.push(v.clamp(0.0, 255.0) as u8);
                }
            }
        }
        out
    }

    struct Case {
        old_audio: Vec<u8>,
        old_video: Vec<u8>,
        new_audio: Vec<u8>,
        new_video: Vec<u8>,
        old_ms: i64,
        new_ms: i64,
    }

    fn dynamic_case(shared_ms: usize, prefix_ms: usize, suffix_ms: usize) -> Case {
        let shared_a = synth_audio(42, shared_ms);
        let mut old_a = synth_audio(7, prefix_ms);
        old_a.extend_from_slice(&shared_a);
        let mut new_a = shared_a;
        new_a.extend(synth_audio(99, suffix_ms));
        let new_a = degrade_audio(&new_a);

        let shared_f = synth_frames(42, shared_ms / 100);
        let mut old_f = synth_frames(7, prefix_ms / 100);
        old_f.extend_from_slice(&shared_f);
        let mut new_f: Vec<u8> = shared_f
            .iter()
            .map(|&v| (f32::from(v) * 0.88 + 14.0) as u8)
            .collect();
        new_f.extend(synth_frames(99, suffix_ms / 100));

        Case {
            old_audio: pcm_bytes(&old_a),
            old_video: old_f,
            new_audio: pcm_bytes(&new_a),
            new_video: new_f,
            old_ms: (prefix_ms + shared_ms) as i64,
            new_ms: (shared_ms + suffix_ms) as i64,
        }
    }

    fn static_frame(width: usize, height: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let v = 80.0
                    + 45.0 * ((x as f32 * 0.31 + y as f32 * 0.19 + seed as f32).sin())
                    + 30.0 * (((x * 7 + y * 13) % 23) as f32 / 23.0);
                out.push(v.clamp(8.0, 247.0) as u8);
            }
        }
        out
    }

    /// 低动态画面：背景静止，中间区域每帧有细小、空间分布较广的连续变化。
    fn low_dynamic_frames(
        seed: u64,
        count: usize,
        width: usize,
        height: usize,
        amplitude: f32,
        _phase_step: f32,
    ) -> Vec<u8> {
        let base = static_frame(width, height, seed);
        let x0 = width * 34 / 100;
        let x1 = (width * 66 / 100).max(x0 + 2);
        let y0 = height * 18 / 100;
        let y1 = (height * 78 / 100).max(y0 + 2);
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut basis_a = vec![0.0f32; width * height];
        let mut basis_b = vec![0.0f32; width * height];
        for y in y0..y1 {
            for x in x0..x1 {
                let p = y * width + x;
                basis_a[p] = lcg(&mut state) as f32 / (1u64 << 32) as f32 * 2.0 - 1.0;
                basis_b[p] = lcg(&mut state) as f32 / (1u64 << 32) as f32 * 2.0 - 1.0;
            }
        }
        let mut out = Vec::with_capacity(count * width * height);
        let mut weight_a = 0.0f32;
        let mut weight_b = 0.0f32;
        for _ in 0..count {
            // 带正负方向的连续随机变化，避免被误当成周期或同向漂移。
            weight_a += ((lcg(&mut state) % 201) as f32 - 100.0) / 100.0 * 0.7;
            weight_b += ((lcg(&mut state) % 201) as f32 - 100.0) / 100.0 * 0.7;
            for y in 0..height {
                for x in 0..width {
                    let p = y * width + x;
                    let mut v = f32::from(base[p]);
                    if x >= x0 && x < x1 && y >= y0 && y < y1 {
                        v += amplitude * (basis_a[p] * weight_a + basis_b[p] * weight_b);
                    }
                    out.push(v.clamp(0.0, 255.0) as u8);
                }
            }
        }
        out
    }

    fn slice_frames(
        all: &[u8],
        start: usize,
        count: usize,
        width: usize,
        height: usize,
    ) -> Vec<u8> {
        let px = width * height;
        all[start * px..(start + count) * px].to_vec()
    }

    fn low_dynamic_case(
        shared_ms: usize,
        prefix_ms: usize,
        suffix_ms: usize,
        width: usize,
        height: usize,
    ) -> Case {
        let shared_frames = shared_ms / 100;
        let prefix_frames = prefix_ms / 100;
        let suffix_frames = suffix_ms / 100;
        let total_old = prefix_frames + shared_frames;
        let old_all = low_dynamic_frames(73, total_old, width, height, 2.5, 0.85);
        let mut new_video = slice_frames(&old_all, prefix_frames, shared_frames, width, height);
        new_video.extend(low_dynamic_frames(
            91,
            suffix_frames,
            width,
            height,
            2.5,
            0.85,
        ));
        let old_video = old_all;

        let shared_a = synth_audio(42, shared_ms);
        let mut old_a = synth_audio(7, prefix_ms);
        old_a.extend_from_slice(&shared_a);
        let mut new_a = shared_a;
        new_a.extend(synth_audio(99, suffix_ms));
        let new_a = degrade_audio(&new_a);

        Case {
            old_audio: pcm_bytes(&old_a),
            old_video,
            new_audio: pcm_bytes(&new_a),
            new_video,
            old_ms: (prefix_ms + shared_ms) as i64,
            new_ms: (shared_ms + suffix_ms) as i64,
        }
    }

    fn verdict(case: &Case) -> WindowVerdict {
        analyze_offline(
            &case.old_audio,
            &case.old_video,
            &case.new_audio,
            &case.new_video,
            case.old_ms,
            case.new_ms,
        )
    }

    #[test]
    fn offline_uses_actual_audio_samples_and_never_overjumps() {
        // 旧片探针 30s、旧尾名义 15s，但音频实际只解出 14.8s；新片从旧尾 4.8s 开始重合 10.0s。
        // 旧算法按 15s 会算成 10.2s；离线必须按实际样本取 10.0s。
        let shared_audio = synth_audio(42, 10_000);
        let mut old_audio_samples = synth_audio(7, 4_800);
        old_audio_samples.extend_from_slice(&shared_audio);
        let mut new_audio_samples = shared_audio.clone();
        new_audio_samples.extend(synth_audio(99, 3_000));

        let shared_video = synth_frames(42, 102);
        let mut old_video = synth_frames(7, 48);
        old_video.extend_from_slice(&shared_video);
        let mut new_video = shared_video.clone();
        new_video.extend(synth_frames(99, 30));

        let case = Case {
            old_audio: pcm_bytes(&old_audio_samples),
            old_video,
            new_audio: pcm_bytes(&new_audio_samples),
            new_video,
            old_ms: 30_000,
            new_ms: 13_200,
        };
        match verdict(&case) {
            WindowVerdict::Match {
                overlap_ms,
                offset_ms,
            } => {
                assert_eq!(overlap_ms, 10_000, "不得按名义 15s 算成 10.2s");
                assert_eq!(offset_ms, 4_800);
            }
            other => panic!("应识别保守 10.0s 重合: {other:?}"),
        }
    }

    #[test]
    fn offline_low_dynamic_positive_uses_fine_second_check() {
        let case = low_dynamic_case(2_400, 2_000, 2_000, VIDEO_W, VIDEO_H);
        match verdict(&case) {
            WindowVerdict::Match {
                overlap_ms,
                offset_ms,
            } => {
                assert!((overlap_ms - 2_400).abs() <= 100, "overlap={overlap_ms}");
                assert!((offset_ms - 2_000).abs() <= 100, "offset={offset_ms}");
            }
            other => panic!("低动态新闻画面应通过精细第二次验证: {other:?}"),
        }
        // 共用实时/旧路径不能被放宽。
        let shared = compare_windows(
            &case.old_audio,
            &case.old_video,
            &case.new_audio,
            &case.new_video,
            case.old_ms,
            case.new_ms,
        );
        assert!(
            !matches!(shared, WindowVerdict::Match { .. }),
            "compare_windows 不应接受低动态画面: {shared:?}"
        );
    }

    #[test]
    fn offline_high_resolution_second_pass_can_resolve_lowres_static() {
        let shared_ms = 2_000;
        let prefix_ms = 2_000;
        let suffix_ms = 2_000;
        let width = 160usize;
        let height = 90usize;
        let shared_frames = shared_ms / 100;
        let prefix_frames = prefix_ms / 100;
        let suffix_frames = suffix_ms / 100;

        let old_low_frame = static_frame(VIDEO_W, VIDEO_H, 31);
        let old_low_count = (prefix_ms + shared_ms) / 100;
        let mut old_low = Vec::with_capacity(old_low_count * VIDEO_PIXELS);
        for _ in 0..old_low_count {
            old_low.extend_from_slice(&old_low_frame);
        }
        let mut new_low = Vec::new();
        for _ in 0..(shared_frames + suffix_frames) {
            new_low.extend_from_slice(&old_low_frame);
        }

        let old_fine_all =
            low_dynamic_frames(73, prefix_frames + shared_frames, width, height, 2.5, 0.85);
        let old_fine = old_fine_all.clone();
        let mut new_fine = slice_frames(&old_fine_all, prefix_frames, shared_frames, width, height);
        new_fine.extend(low_dynamic_frames(
            91,
            suffix_frames,
            width,
            height,
            2.5,
            0.85,
        ));

        let shared_a = synth_audio(42, shared_ms);
        let mut old_a = synth_audio(7, prefix_ms);
        old_a.extend_from_slice(&shared_a);
        let mut new_a = shared_a;
        new_a.extend(synth_audio(99, suffix_ms));
        let old_audio = pcm_bytes(&old_a);
        let new_audio = pcm_bytes(&degrade_audio(&new_a));
        let old_ms = (prefix_ms + shared_ms) as i64;
        let new_ms = (shared_ms + suffix_ms) as i64;

        let low = analyze_offline(&old_audio, &old_low, &new_audio, &new_low, old_ms, new_ms);
        assert_eq!(low, WindowVerdict::Rejected("video-static"));
        let fine = analyze_offline_with_fine(
            &old_audio,
            &old_low,
            &new_audio,
            &new_low,
            &old_fine,
            &new_fine,
            FineVideo::standard(),
            old_ms,
            new_ms,
        );
        match fine {
            WindowVerdict::Match {
                overlap_ms,
                offset_ms,
            } => {
                assert!((overlap_ms - 2_000).abs() <= 100, "overlap={overlap_ms}");
                assert!((offset_ms - 2_000).abs() <= 100, "offset={offset_ms}");
            }
            other => panic!("高精度二次验证应识别重合: {other:?}"),
        }
    }

    #[test]
    fn offline_rejects_static_logo_and_silence() {
        let base = low_dynamic_case(2_400, 2_000, 2_000, VIDEO_W, VIDEO_H);
        let old_frames = (base.old_ms / 100) as usize;
        let new_frames = (base.new_ms / 100) as usize;
        let one = static_frame(VIDEO_W, VIDEO_H, 5);
        let still = Case {
            old_audio: base.old_audio.clone(),
            old_video: one.repeat(old_frames),
            new_audio: base.new_audio.clone(),
            new_video: one.repeat(new_frames),
            old_ms: base.old_ms,
            new_ms: base.new_ms,
        };
        assert_eq!(verdict(&still), WindowVerdict::Rejected("video-static"));

        // 仅角落台标在动，背景静止：时间连续但空间局促，必须拒绝。
        let logo_frame = |t: usize| -> Vec<u8> {
            let mut frame = one.clone();
            for y in 0..4 {
                for x in 0..4 {
                    let v = if (t + x + y).is_multiple_of(2) {
                        123
                    } else {
                        117
                    };
                    frame[y * VIDEO_W + x] = v;
                }
            }
            frame
        };
        let mut old_video = Vec::new();
        for t in 0..old_frames {
            old_video.extend_from_slice(&logo_frame(t));
        }
        let mut new_video = Vec::new();
        for t in 0..new_frames {
            new_video.extend_from_slice(&logo_frame(20 + t));
        }
        let logo = Case {
            old_audio: base.old_audio.clone(),
            old_video,
            new_audio: base.new_audio.clone(),
            new_video,
            old_ms: base.old_ms,
            new_ms: base.new_ms,
        };
        assert_eq!(verdict(&logo), WindowVerdict::Rejected("video-static"));

        let silent = Case {
            old_audio: base.old_audio.clone(),
            old_video: base.old_video.clone(),
            new_audio: pcm_bytes(&vec![0i16; (base.new_ms as usize) * AUDIO_SR / 1000]),
            new_video: base.new_video.clone(),
            old_ms: base.old_ms,
            new_ms: base.new_ms,
        };
        assert_eq!(verdict(&silent), WindowVerdict::Rejected("audio-silence"));
    }

    #[test]
    fn offline_rejects_conflict_and_repeated_video() {
        let base = low_dynamic_case(2_400, 2_000, 2_000, VIDEO_W, VIDEO_H);
        // 相同声音、相同静止背景，但新的中心变化完全不同 -> 冲突。
        let old_all = low_dynamic_frames(73, 44, VIDEO_W, VIDEO_H, 2.5, 0.85);
        let mut new_all = low_dynamic_frames(991, 44, VIDEO_W, VIDEO_H, 2.5, 0.85);
        let bg = static_frame(VIDEO_W, VIDEO_H, 73);
        let x0 = VIDEO_W * 34 / 100;
        let x1 = VIDEO_W * 66 / 100;
        let y0 = VIDEO_H * 18 / 100;
        let y1 = VIDEO_H * 78 / 100;
        let mut old_conflict = old_all;
        for frame in 0..44 {
            for y in 0..VIDEO_H {
                for x in 0..VIDEO_W {
                    if x < x0 || x >= x1 || y < y0 || y >= y1 {
                        old_conflict[frame * VIDEO_PIXELS + y * VIDEO_W + x] = bg[y * VIDEO_W + x];
                    }
                }
            }
        }
        for frame in 0..44 {
            for y in 0..VIDEO_H {
                for x in 0..VIDEO_W {
                    if x < x0 || x >= x1 || y < y0 || y >= y1 {
                        new_all[frame * VIDEO_PIXELS + y * VIDEO_W + x] = bg[y * VIDEO_W + x];
                    }
                }
            }
        }
        let conflict = Case {
            old_audio: base.old_audio.clone(),
            old_video: old_conflict,
            new_audio: base.new_audio.clone(),
            new_video: new_all,
            old_ms: base.old_ms,
            new_ms: base.new_ms,
        };
        match verdict(&conflict) {
            WindowVerdict::Rejected("av-conflict") => {}
            other => panic!("音画变化冲突应拒绝: {other:?}"),
        }

        // 低动态循环画面：同一周期画面重复，音轨唯一但画面多解。
        let period = 4usize;
        let old_frames = 44usize;
        let new_frames = 44usize;
        let build = |index: usize| -> Vec<u8> {
            let phase = (index % period) as f32 * 0.85;
            let mut frame = bg.clone();
            for y in y0..y1 {
                for x in x0..x1 {
                    let mut v = f32::from(bg[y * VIDEO_W + x]);
                    let w1 = (x as f32 * 0.87 + y as f32 * 0.53 + phase).sin();
                    let w2 = (y as f32 * 0.71 - x as f32 * 0.37 + phase * 0.63).cos();
                    v += 2.5 * (w1 + 0.45 * w2);
                    frame[y * VIDEO_W + x] = v.clamp(0.0, 255.0) as u8;
                }
            }
            frame
        };
        let mut loop_old = Vec::new();
        for i in 0..old_frames {
            loop_old.extend_from_slice(&build(i));
        }
        let mut loop_new = Vec::new();
        for i in 0..new_frames {
            loop_new.extend_from_slice(&build(i));
        }
        let loop_case = Case {
            old_audio: base.old_audio.clone(),
            old_video: loop_old,
            new_audio: base.new_audio.clone(),
            new_video: loop_new,
            old_ms: base.old_ms,
            new_ms: base.new_ms,
        };
        assert_eq!(
            verdict(&loop_case),
            WindowVerdict::Rejected("video-ambiguous")
        );
    }

    #[test]
    fn offline_rejects_audio_video_time_shift_and_looping_audio() {
        // 声音在旧尾 2.0s 对齐，画面却在旧尾 3.0s 才对齐：音画偏移不同必须拒绝。
        let old_frames = 60usize;
        let old_video = low_dynamic_frames(73, old_frames, VIDEO_W, VIDEO_H, 2.5, 0.85);
        let mut new_video = slice_frames(&old_video, 30, 24, VIDEO_W, VIDEO_H);
        new_video.extend(low_dynamic_frames(91, 20, VIDEO_W, VIDEO_H, 2.5, 0.85));

        let shared_a = synth_audio(42, 2_400);
        let mut old_a = synth_audio(7, 2_000);
        old_a.extend_from_slice(&shared_a);
        let mut new_a = shared_a;
        new_a.extend(synth_audio(99, 2_000));
        let shifted = Case {
            old_audio: pcm_bytes(&old_a),
            old_video,
            new_audio: pcm_bytes(&degrade_audio(&new_a)),
            new_video,
            old_ms: 6_000,
            new_ms: 4_400,
        };
        assert_eq!(verdict(&shifted), WindowVerdict::Rejected("av-conflict"));

        // 背景音乐循环：多个声音位置同样吻合，不能裁。
        let period = synth_audio(123, 1_000);
        let mut old_loop_a = Vec::new();
        for _ in 0..5 {
            old_loop_a.extend_from_slice(&period);
        }
        let mut new_loop_a = Vec::new();
        for _ in 0..4 {
            new_loop_a.extend_from_slice(&period);
        }
        let base = dynamic_case(2_400, 2_000, 2_000);
        let audio_loop = Case {
            old_audio: pcm_bytes(&old_loop_a),
            old_video: base.old_video,
            new_audio: pcm_bytes(&new_loop_a),
            new_video: base.new_video,
            old_ms: 5_000,
            new_ms: 4_000,
        };
        match verdict(&audio_loop) {
            WindowVerdict::Rejected("audio-ambiguous") | WindowVerdict::NoOverlap => {}
            other => panic!("循环音频不能确认重合: {other:?}"),
        }
    }

    #[test]
    fn offline_keeps_short_and_disjoint_guards() {
        let case = dynamic_case(1_800, 2_400, 1_800);
        match verdict(&case) {
            WindowVerdict::Match {
                overlap_ms,
                offset_ms,
            } => {
                assert!((overlap_ms - 1_800).abs() <= 100, "overlap={overlap_ms}");
                assert!((offset_ms - 2_400).abs() <= 100, "offset={offset_ms}");
            }
            other => panic!("正常动态样本仍应识别: {other:?}"),
        }

        // 整份新片都是旧尾重放，保留整份。
        let mut full = dynamic_case(1_800, 2_400, 0);
        full.new_ms = 1_800;
        assert!(matches!(
            verdict(&full),
            WindowVerdict::NoOverlap | WindowVerdict::Short | WindowVerdict::Rejected(_)
        ));
        assert!(!matches!(verdict(&full), WindowVerdict::Match { .. }));

        let short = analyze_offline(&[], &[], &[], &[], 500, 500);
        assert_eq!(short, WindowVerdict::Short);
    }
}
