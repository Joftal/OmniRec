//! 第 4 节：跨文件续录重复检测。
//!
//! 只读取旧片结尾与新片开头各最多 15 秒：先解码单声道 PCM 和小灰度帧，
//! 再用“多个有区分度的音频锚点找交界 + 连续对齐复核 + 画面动态与唯一性复核”
//! 判断可靠重合。任何单轨、静音、黑屏、静止、循环、多解、超窗、整份重复或
//! 证据不足时保留原内容，读取或工具失败单独上报。并发、排队与缓存由上层负责。

use std::path::Path;
use std::sync::OnceLock;

use super::sample::{DetectError, DetectOutcome};

/// 两端各最多分析的时长（毫秒）。
pub(crate) const WINDOW_MS: i64 = 15_000;
/// 可接受的最小重合时长（毫秒）；1.8s 级重合需通过。
const MIN_OVERLAP_MS: i64 = 1_200;
/// 重合之外两端都必须保留的最小可用内容（毫秒），用于拒绝整份重复与短片误判。
const MIN_REMAINDER_MS: i64 = 500;

// ---------------- 音频特征与锚点参数 ----------------

const AUDIO_SR: usize = 8_000;
/// 分析窗 20ms，帧移 10ms。
const AUDIO_WINDOW: usize = 160;
const AUDIO_HOP: usize = 80;
/// 12 个对数频带，每带聚合 3 个对数间隔子频点，另加 1 维总能量。
const AUDIO_BANDS: usize = 12;
const AUDIO_SUBBINS: usize = 3;
const AUDIO_FREQS: usize = AUDIO_BANDS * AUDIO_SUBBINS;
const AUDIO_DIM: usize = AUDIO_BANDS + 1;
/// 上下文半径 ±30ms，共 7 帧。
const AUDIO_RADIUS: usize = 3;
const AUDIO_CTX: usize = AUDIO_DIM * (2 * AUDIO_RADIUS + 1);
const AUDIO_FREQ_LOW: f32 = 100.0;
const AUDIO_FREQ_HIGH: f32 = 3_600.0;

/// 候选锚点抽样步长（50ms）。
const ANCHOR_STRIDE: usize = 5;
const ANCHOR_MIN_SCORE: f32 = 0.60;
const ANCHOR_MIN_MARGIN: f32 = 0.14;
const ANCHOR_MIN_STRENGTH: f32 = 0.05;
/// 次优位置与最优位置至少间隔 20ms，避免把同一峰值的邻帧当成独立匹配。
const ANCHOR_SEARCH_EXCLUDE: usize = 2;
const ANCHOR_LAG_TOLERANCE: usize = 2;
const MIN_ANCHORS: usize = 5;
const MIN_ANCHOR_SPAN_FRAMES: usize = 20;
const MAX_PEAKS: usize = 8;
const PEAK_SUPPRESS: usize = 4;
const COMPETITOR_GAP: usize = 3;

const AUDIO_MEAN_MIN: f32 = 0.62;
const AUDIO_GOOD_SIM: f32 = 0.45;
const AUDIO_GOOD_FRAC: f32 = 0.75;
const AUDIO_SEG_MIN: f32 = 0.45;
/// 其他位置若也有整段连续对齐，则视为多解；略低但接近的次优解同样否决。
const AUDIO_CANDIDATE_MIN: f32 = 0.45;
const AUDIO_CANDIDATE_GAP: f32 = 0.25;
/// 全范围粗扫步长与进入细化的门槛，防止周期内容因锚点被否决而漏掉竞争位置。
const AUDIO_SCAN_STRIDE: usize = 3;
const AUDIO_SCAN_MIN: f32 = 0.30;

// ---------------- 画面特征参数 ----------------

const VIDEO_W: usize = 32;
const VIDEO_H: usize = 18;
const VIDEO_PIXELS: usize = VIDEO_W * VIDEO_H;
const VIDEO_MAX_FRAMES: usize = 150;
const VIDEO_MIN_FRAMES: usize = 8;
/// 保持比例缩放并居中补黑边，统一为 32x18 灰度、10fps。
pub(crate) const VIDEO_FILTER: &str = "fps=10,scale=32:18:force_original_aspect_ratio=decrease,pad=32:18:(ow-iw)/2:(oh-ih)/2:black,format=gray";

const VIDEO_MEAN_MIN: f32 = 0.80;
const VIDEO_GOOD_CORR: f32 = 0.68;
const VIDEO_GOOD_FRAC: f32 = 0.80;
/// 单帧空间标准差低于 2 视为黑屏/纯色帧。
const VIDEO_MIN_STD: f32 = 2.0;
const VIDEO_MEAN_STD: f32 = 4.0;
const VIDEO_NONBLACK_FRAC: f32 = 0.80;
const VIDEO_MOTION_MIN: f32 = 0.0025;
const VIDEO_MOTION_DIFF: f32 = 0.0025;
const VIDEO_ACTIVE_FRAC: f32 = 0.50;
const VIDEO_SHIFT_TOL: usize = 2;
const VIDEO_TIME_TOL_FRAMES: f32 = 1.6;
// 直播背景常保持不动，比较候选位置相对误差。不能仅因背景都相似就排除真重合。
const VIDEO_COMPETITOR_MAX: f32 = 0.9998;
const VIDEO_UNIQUE_GAP: f32 = 0.001;

/// 双轨短窗口比对的分类结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowVerdict {
    /// 找到唯一、音画一致的重合。`offset_ms` 为新文件开头在旧窗口时间轴上的位置。
    Match { overlap_ms: i64, offset_ms: i64 },
    /// 样本还太短，或新窗口尚未出现重合之外的可用内容。
    Short,
    /// 当前还找不到任何可靠重合（可能是旧尾尚未录到新段开头）。
    NoOverlap,
    /// 硬冲突：静音/黑屏/静止/循环/多解/音画不一致等。
    Rejected(&'static str),
}

/// 检测旧片结尾与新片开头的可靠重合；不可靠时区分无重合、证据不足和读取失败。
///
/// `old_ms`、`new_ms` 为调用方探测到的实际媒体时长。函数自身不缓存、不排队。
pub(crate) async fn detect(
    old: &Path,
    new: &Path,
    old_ms: i64,
    new_ms: i64,
) -> Result<DetectOutcome, DetectError> {
    if crate::process::shutting_down() {
        return Err(DetectError::Cancelled);
    }
    if !precheck(old_ms, new_ms) {
        // 最短重合与余量规则无法满足，不能据此宣称已可靠确认无重合。
        return Ok(DetectOutcome::Insufficient);
    }
    let binary: String = crate::ffmpeg::binary();
    let sampled = super::sample::sample_windows(&binary, old, new, old_ms, new_ms).await?;
    if crate::process::shutting_down() {
        return Err(DetectError::Cancelled);
    }
    if sampled.old_window_uncertain {
        return Ok(DetectOutcome::Insufficient);
    }
    // 相关性分析只在本机 CPU 上做，放到阻塞线程池；输入保持原始 Vec<u8>。
    let (verdict, sampled) = tokio::task::spawn_blocking(move || {
        let verdict = analyze_offline(
            &sampled.old_audio,
            &sampled.old_video,
            &sampled.new_audio,
            &sampled.new_video,
            old_ms,
            new_ms,
        );
        (verdict, sampled)
    })
    .await
    .map_err(|_| DetectError::Tool)?;
    // 仅声音已唯一对齐而低分辨率画面近乎静止时提高分辨率。
    let verdict = if matches!(verdict, WindowVerdict::Rejected("video-static")) {
        static FINE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let _permit = FINE.acquire().await.map_err(|_| DetectError::Cancelled)?;
        let (tail, head) = tokio::try_join!(
            super::sample::fine(&binary, old, old_ms, true),
            super::sample::fine(&binary, new, new_ms, false)
        )?;
        tokio::task::spawn_blocking(move || {
            analyze_offline_with_fine(
                &sampled.old_audio,
                &sampled.old_video,
                &sampled.new_audio,
                &sampled.new_video,
                &tail,
                &head,
                FineVideo::standard(),
                old_ms,
                new_ms,
            )
        })
        .await
        .map_err(|_| DetectError::Tool)?
    } else {
        verdict
    };
    let outcome = super::sample::classify_verdict(verdict);
    let DetectOutcome::Confirmed { overlap_ms } = outcome else {
        return Ok(outcome);
    };
    // PCM 和灰度帧都从本轨首样本开始。新片起点早到的单轨（包括 AAC 编码延迟）
    // 不能当作两轨都有证据的时长。按实际偏移向上取整扣除，拒绝超出定位精度的错位。
    let head = super::profile::probe(new).await.ok_or(DetectError::Tool)?;
    let Some(offset) = head.av_offset_us else {
        return Ok(DetectOutcome::Insufficient);
    };
    let lead = offset.unsigned_abs().div_ceil(1000);
    if lead > (VIDEO_TIME_TOL_FRAMES * 100.) as u64 || overlap_ms - (lead as i64) < MIN_OVERLAP_MS {
        return Ok(DetectOutcome::Insufficient);
    }
    Ok(DetectOutcome::Confirmed {
        overlap_ms: overlap_ms - lead as i64,
    })
}

/// 在线衔接使用的双轨短窗口比对。与 277 共用音频特征、锚点、连续对齐与画面复核，
/// 额外把“样本不足/尚无重合”和硬冲突分开，供调用方决定等待还是放弃。
pub(crate) fn compare_windows(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
) -> WindowVerdict {
    analyze_core(
        old_audio, old_video, new_audio, new_video, old_ms, new_ms, true,
    )
}

/// 两端时长都必须放得下“最小重合 + 重合外最小内容”，短片直接不判。
fn precheck(old_ms: i64, new_ms: i64) -> bool {
    let min_len = MIN_OVERLAP_MS + MIN_REMAINDER_MS;
    old_ms >= min_len && new_ms >= min_len
}

// ================= 纯分析部分（可单测） =================

#[cfg(test)]
fn analyze(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
) -> Option<i64> {
    match analyze_core(
        old_audio, old_video, new_audio, new_video, old_ms, new_ms, false,
    ) {
        WindowVerdict::Match { overlap_ms, .. } => Some(overlap_ms),
        _ => None,
    }
}

const MIN_AUDIO_SAMPLES: usize = AUDIO_WINDOW + (2 * AUDIO_RADIUS + 8) * AUDIO_HOP;

fn audio_bytes_available(bytes: &[u8]) -> bool {
    bytes.len() / 2 >= MIN_AUDIO_SAMPLES
}

fn video_bytes_available(bytes: &[u8]) -> bool {
    bytes.len() / VIDEO_PIXELS >= VIDEO_MIN_FRAMES
}

/// 整窗声音是否有足够的时频变化（排除静音与恒定单音）。
fn audio_window_active(feat: &AudioFeat) -> bool {
    if feat.frames <= 2 * AUDIO_RADIUS {
        return false;
    }
    let span = &feat.strength[AUDIO_RADIUS..feat.frames - AUDIO_RADIUS];
    let active = span.iter().filter(|value| **value >= 0.015).count();
    active * 5 >= span.len().max(1)
}

/// 整窗画面是否非黑且持续运动（排除黑屏、纯色与静止画面）。
fn video_window_active(frames: &VideoFrames) -> bool {
    let stats = segment_stats(frames, 0, frames.frames);
    stats.mean_std >= VIDEO_MEAN_STD
        && stats.nonblack >= VIDEO_NONBLACK_FRAC
        && stats.motion >= VIDEO_MOTION_MIN
        && stats.active >= VIDEO_ACTIVE_FRAC
}

fn analyze_core(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
    classify: bool,
) -> WindowVerdict {
    if !precheck(old_ms, new_ms) {
        return WindowVerdict::Short;
    }
    let old_win_ms = old_ms.min(WINDOW_MS);
    let new_win_ms = new_ms.min(WINDOW_MS);
    // 重合上限：两端在重合之外都必须保留可用内容（拒绝整份重复）。
    let max_overlap_ms = old_win_ms
        .min(old_ms - MIN_REMAINDER_MS)
        .min(new_ms - MIN_REMAINDER_MS);
    if max_overlap_ms < MIN_OVERLAP_MS {
        return WindowVerdict::Short;
    }

    let oa = match extract_audio(old_audio) {
        Some(feat) => feat,
        None if audio_bytes_available(old_audio) => {
            return if classify {
                WindowVerdict::Rejected("old-audio")
            } else {
                WindowVerdict::NoOverlap
            }
        }
        None => return WindowVerdict::Short,
    };
    let na = match extract_audio(new_audio) {
        Some(feat) => feat,
        None if audio_bytes_available(new_audio) => {
            return if classify {
                WindowVerdict::Rejected("new-audio")
            } else {
                WindowVerdict::NoOverlap
            }
        }
        None => return WindowVerdict::Short,
    };
    let ov = match extract_video(old_video) {
        Some(frames) => frames,
        None if video_bytes_available(old_video) => {
            return if classify {
                WindowVerdict::Rejected("old-video")
            } else {
                WindowVerdict::NoOverlap
            }
        }
        None => return WindowVerdict::Short,
    };
    let nv = match extract_video(new_video) {
        Some(frames) => frames,
        None if video_bytes_available(new_video) => {
            return if classify {
                WindowVerdict::Rejected("new-video")
            } else {
                WindowVerdict::NoOverlap
            }
        }
        None => return WindowVerdict::Short,
    };

    if classify {
        if !audio_window_active(&oa) || !audio_window_active(&na) {
            return WindowVerdict::Rejected("audio-silence");
        }
        if !video_window_active(&ov) || !video_window_active(&nv) {
            return WindowVerdict::Rejected("video-static");
        }
    }

    // 新片 0 时刻在旧窗口内的位置（音频帧，10ms/帧）的允许范围。
    let mut lag_lo = ((old_win_ms - max_overlap_ms).max(0) / 10) as usize;
    let mut lag_hi = ((old_win_ms - MIN_OVERLAP_MS) / 10).max(0) as usize;
    lag_hi = lag_hi.min(oa.frames.saturating_sub(2 * AUDIO_RADIUS + 3));
    lag_lo = lag_lo.max(oa.frames.saturating_sub(na.frames));
    if lag_lo > lag_hi {
        return WindowVerdict::Short;
    }

    let exact = waveform_lag(old_audio, new_audio, lag_lo, lag_hi);
    let off_ms = match exact {
        Some(value) => value,
        None => match find_best_lag_detail(&oa, &na, lag_lo, lag_hi) {
            Ok(lag) => lag as i64 * 10,
            Err(LagFailure::Ambiguous) if classify => {
                return WindowVerdict::Rejected("audio-ambiguous")
            }
            Err(_) => return WindowVerdict::NoOverlap,
        },
    };
    let overlap_ms = old_win_ms - off_ms;
    // 边界复核：不超窗、不整份重复、新片重合外确有内容。
    if overlap_ms < MIN_OVERLAP_MS {
        return WindowVerdict::Short;
    }
    if overlap_ms > max_overlap_ms || new_win_ms <= overlap_ms {
        return if classify {
            WindowVerdict::Short
        } else {
            WindowVerdict::NoOverlap
        };
    }
    match verify_video_detail(&ov, &nv, off_ms, overlap_ms, classify) {
        Ok(()) => WindowVerdict::Match {
            overlap_ms,
            offset_ms: off_ms,
        },
        Err(VideoFailure::Short | VideoFailure::NoRemainder) => {
            if classify {
                WindowVerdict::Short
            } else {
                WindowVerdict::NoOverlap
            }
        }
        Err(VideoFailure::Static) if classify => WindowVerdict::Rejected("video-static"),
        Err(VideoFailure::Conflict | VideoFailure::TimeConflict) if classify => {
            WindowVerdict::Rejected("av-conflict")
        }
        Err(VideoFailure::Ambiguous) if classify => WindowVerdict::Rejected("video-ambiguous"),
        Err(_) => WindowVerdict::NoOverlap,
    }
}

// 两次 AAC 编码的帧起点可能相差数毫秒。先用 1 kHz 波形找多个唯一位置，
// 再在原采样率细化；各处不同步、周期配乐、弱信号均不作为裁剪依据。
fn waveform_lag(old: &[u8], new: &[u8], lo: usize, hi: usize) -> Option<i64> {
    fn pcm(x: &[u8]) -> Vec<f32> {
        x.as_chunks::<2>()
            .0
            .iter()
            .map(|s| f32::from(i16::from_le_bytes(*s)))
            .collect()
    }
    fn down(x: &[f32]) -> Vec<f32> {
        x.as_chunks::<8>()
            .0
            .iter()
            .map(|block| block.iter().sum::<f32>() / 8.)
            .collect()
    }
    fn corr(a: &[f32], b: &[f32]) -> f32 {
        let (mut aa, mut bb, mut ab) = (0., 0., 0.);
        for (&x, &y) in a.iter().zip(b) {
            aa += x * x;
            bb += y * y;
            ab += x * y
        }
        if aa.min(bb) < (a.len() * 2) as f32 {
            0.
        } else {
            ab / (aa * bb).sqrt()
        }
    }
    let (a, b) = (pcm(old), pcm(new));
    let (x, y) = (down(&a), down(&b));
    let mut matches = vec![];
    for start in [60, 420, 810] {
        let end = start + 240;
        let ref_block = y.get(start..end)?;
        let upper = (hi * 10).min(x.len().checked_sub(end)?);
        let scores: Vec<_> = (lo * 10..=upper)
            .map(|d| (d, corr(&x[d + start..d + end], ref_block)))
            .collect();
        let &(pos, peak) = scores.iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
        if peak < 0.63
            || scores
                .iter()
                .any(|(i, v)| i.abs_diff(pos) > 24 && *v > peak - 0.12)
        {
            return None;
        }
        let (lag, quality) = ((pos * 8).saturating_sub(10)..=pos * 8 + 10)
            .filter_map(|k| {
                Some((
                    k,
                    corr(a.get(k + start * 8..k + end * 8)?, &b[start * 8..end * 8]),
                ))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        if quality < 0.68 {
            return None;
        }
        matches.push(lag);
    }
    matches.sort_unstable();
    if matches[2] - matches[0] > 8 {
        return None;
    }
    let lag = matches[1];
    let len = a.len().checked_sub(lag)?.min(b.len());
    if len < 8000 {
        return None;
    }
    for i in 0..5 {
        let start = len * i / 5;
        let end = len * (i + 1) / 5;
        if corr(&a[lag + start..lag + end], &b[start..end]) < 0.58 {
            return None;
        }
    }
    Some(((lag + 4) / 8) as i64)
}

// ---------------- 音频 ----------------

struct DftTables {
    cos: Vec<f32>,
    sin: Vec<f32>,
    sum_hann: f32,
}

fn dft_tables() -> &'static DftTables {
    static TABLES: OnceLock<DftTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let hann: Vec<f32> = (0..AUDIO_WINDOW)
            .map(|n| {
                let phase = std::f32::consts::TAU * n as f32 / (AUDIO_WINDOW - 1) as f32;
                0.5 - 0.5 * phase.cos()
            })
            .collect();
        let sum_hann: f32 = hann.iter().sum();
        let mut cos = vec![0.0f32; AUDIO_FREQS * AUDIO_WINDOW];
        let mut sin = vec![0.0f32; AUDIO_FREQS * AUDIO_WINDOW];
        for k in 0..AUDIO_FREQS {
            let ratio =
                (AUDIO_FREQ_HIGH / AUDIO_FREQ_LOW).powf(k as f32 / (AUDIO_FREQS - 1) as f32);
            let omega = std::f32::consts::TAU * AUDIO_FREQ_LOW * ratio / AUDIO_SR as f32;
            for n in 0..AUDIO_WINDOW {
                let angle = omega * n as f32;
                cos[k * AUDIO_WINDOW + n] = hann[n] * angle.cos();
                sin[k * AUDIO_WINDOW + n] = hann[n] * angle.sin();
            }
        }
        DftTables { cos, sin, sum_hann }
    })
}

struct AudioFeat {
    frames: usize,
    /// 每帧在上下文窗口内逐频带去均值并归一化后的向量，长度 `frames * AUDIO_CTX`。
    ctx: Vec<f32>,
    /// 每帧上下文的平均频带标准差，用于过滤静音/恒定音。
    strength: Vec<f32>,
}

fn extract_audio(bytes: &[u8]) -> Option<AudioFeat> {
    let max_samples = WINDOW_MS as usize * AUDIO_SR / 1000;
    let samples: Vec<f32> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .take(max_samples)
        .map(|p| f32::from(i16::from_le_bytes([p[0], p[1]])) / 32_768.0)
        .collect();
    if samples.len() < AUDIO_WINDOW {
        return None;
    }
    let frames = 1 + (samples.len() - AUDIO_WINDOW) / AUDIO_HOP;
    if frames < 2 * AUDIO_RADIUS + 9 {
        return None;
    }

    let tables = dft_tables();
    let mut feats = vec![[0.0f32; AUDIO_DIM]; frames];
    for (t, feat) in feats.iter_mut().enumerate() {
        let seg = &samples[t * AUDIO_HOP..t * AUDIO_HOP + AUDIO_WINDOW];
        // 总能量与各频带能量都取对数功率，压缩响度差异并保留细节波动。
        let energy = seg.iter().map(|x| x * x).sum::<f32>() / AUDIO_WINDOW as f32;
        feat[AUDIO_BANDS] = (energy + 1e-6).ln();
        for (band, value) in feat.iter_mut().take(AUDIO_BANDS).enumerate() {
            let mut band_energy = 0.0f32;
            for sub in 0..AUDIO_SUBBINS {
                let k = band * AUDIO_SUBBINS + sub;
                let c = &tables.cos[k * AUDIO_WINDOW..(k + 1) * AUDIO_WINDOW];
                let s = &tables.sin[k * AUDIO_WINDOW..(k + 1) * AUDIO_WINDOW];
                let mut re = 0.0f32;
                let mut im = 0.0f32;
                for ((x, c), s) in seg.iter().zip(c).zip(s) {
                    re += x * c;
                    im += x * s;
                }
                let amp = (re * re + im * im).sqrt() * 2.0 / tables.sum_hann;
                band_energy += amp * amp;
            }
            *value = (band_energy + 1e-6).ln();
        }
    }

    // 预计算：每个上下文窗口内，对每个频带去均值、按自身范数归一化，
    // 这样两段上下文相似度等于各频带 Pearson 相关的平均，对编解码增益不敏感。
    let span = 2 * AUDIO_RADIUS + 1;
    let mut ctx = vec![0.0f32; frames * AUDIO_CTX];
    let mut strength = vec![0.0f32; frames];
    let mut vals = [0.0f32; 2 * AUDIO_RADIUS + 1];
    for t in AUDIO_RADIUS..frames - AUDIO_RADIUS {
        let mut active = 0.0f32;
        for (b, _) in feats[t].iter().enumerate() {
            for (k, v) in vals.iter_mut().enumerate() {
                *v = feats[t - AUDIO_RADIUS + k][b];
            }
            let mean = vals.iter().sum::<f32>() / span as f32;
            let sum_sq: f32 = vals.iter().map(|v| (v - mean) * (v - mean)).sum();
            active += (sum_sq / span as f32).sqrt();
            if sum_sq > 1e-9 {
                let inv = 1.0 / sum_sq.sqrt();
                let base = t * AUDIO_CTX + b * span;
                for (k, v) in vals.iter().enumerate() {
                    ctx[base + k] = (v - mean) * inv;
                }
            }
        }
        strength[t] = active / AUDIO_DIM as f32;
    }
    Some(AudioFeat {
        frames,
        ctx,
        strength,
    })
}

/// 旧帧 `ai` 与新帧 `bi` 的上下文相似度（各频带 Pearson 相关的平均）。
fn ctx_sim(a: &AudioFeat, ai: usize, b: &AudioFeat, bi: usize) -> f32 {
    let a0 = ai * AUDIO_CTX;
    let b0 = bi * AUDIO_CTX;
    let dot: f32 = a.ctx[a0..a0 + AUDIO_CTX]
        .iter()
        .zip(&b.ctx[b0..b0 + AUDIO_CTX])
        .map(|(x, y)| x * y)
        .sum();
    dot / AUDIO_DIM as f32
}

struct Anchor {
    old: usize,
    lag: usize,
}

/// 在旧窗口内按步长抽样候选锚点，只保留“明显高于其他位置”的强匹配。
fn find_anchors(old: &AudioFeat, new: &AudioFeat, lag_lo: usize, lag_hi: usize) -> Vec<Anchor> {
    let mut anchors = Vec::new();
    let last_old = old.frames - 1 - AUDIO_RADIUS;
    let last_new = new.frames - 1 - AUDIO_RADIUS;
    for i in (AUDIO_RADIUS..=last_old).step_by(ANCHOR_STRIDE) {
        if old.strength[i] < ANCHOR_MIN_STRENGTH {
            continue;
        }
        // lag = i - j 落在 [lag_lo, lag_hi] 内，且 j 为合法上下文帧。
        let j_lo = i.saturating_sub(lag_hi).max(AUDIO_RADIUS);
        let j_hi = (i as i64) - (lag_lo as i64);
        if j_hi < AUDIO_RADIUS as i64 {
            continue;
        }
        let j_hi = (j_hi as usize).min(last_new);
        if j_lo > j_hi {
            continue;
        }
        let mut best = f32::MIN;
        let mut best_j = j_lo;
        for j in j_lo..=j_hi {
            let score = ctx_sim(old, i, new, j);
            if score > best {
                best = score;
                best_j = j;
            }
        }
        if best < ANCHOR_MIN_SCORE {
            continue;
        }
        // 次优位置必须明显更差，否则是重复/周期内容，不作为锚点。
        let mut second = -1.0f32;
        for j in j_lo..=j_hi {
            if j.abs_diff(best_j) > ANCHOR_SEARCH_EXCLUDE {
                let score = ctx_sim(old, i, new, j);
                if score > second {
                    second = score;
                }
            }
        }
        if best - second >= ANCHOR_MIN_MARGIN {
            anchors.push(Anchor {
                old: i,
                lag: i - best_j,
            });
        }
    }
    anchors
}

#[derive(Clone, Copy)]
struct AudioStats {
    mean: f32,
    good_frac: f32,
    seg_min: f32,
}

/// 在给定 `lag` 下把新片整段重合区与旧片尾部逐帧对齐，统计连续相似度。
fn audio_align(old: &AudioFeat, new: &AudioFeat, lag: usize) -> Option<AudioStats> {
    let overlap = old.frames.checked_sub(lag)?;
    if overlap < 2 * AUDIO_RADIUS + 3 || overlap > new.frames {
        return None;
    }
    // 新帧 t 对应旧帧 lag+t；两端各留上下文半径。
    let t_end = (new.frames - AUDIO_RADIUS).min(old.frames - AUDIO_RADIUS - lag);
    if t_end <= AUDIO_RADIUS + 2 {
        return None;
    }
    let pairs = t_end - AUDIO_RADIUS;
    if pairs * 10 < overlap * 8 {
        return None;
    }
    let mut sims = Vec::with_capacity(pairs);
    for t in AUDIO_RADIUS..t_end {
        sims.push(ctx_sim(old, lag + t, new, t));
    }
    let mean = sims.iter().sum::<f32>() / pairs as f32;
    let good = sims.iter().filter(|s| **s >= AUDIO_GOOD_SIM).count() as f32 / pairs as f32;
    // 分三段检查，保证重合首、中、尾都连续一致，而不是局部巧合。
    let seg = (pairs / 3).max(1);
    let tail = pairs - seg;
    let first = &sims[..seg];
    let middle = &sims[seg..tail];
    let last = &sims[tail..];
    let average = |xs: &[f32]| xs.iter().sum::<f32>() / xs.len() as f32;
    let seg_min = average(first).min(average(middle)).min(average(last));
    Some(AudioStats {
        mean,
        good_frac: good,
        seg_min,
    })
}

fn passes_audio(stats: &AudioStats) -> bool {
    stats.mean >= AUDIO_MEAN_MIN
        && stats.good_frac >= AUDIO_GOOD_FRAC
        && stats.seg_min >= AUDIO_SEG_MIN
}

#[derive(Clone, Copy)]
struct LagCandidate {
    lag: usize,
    stats: AudioStats,
    anchors: usize,
    span: usize,
}

fn anchor_summary(anchors: &[Anchor], lag: usize) -> (usize, usize) {
    let mut count = 0usize;
    let mut lo = usize::MAX;
    let mut hi = 0usize;
    for a in anchors {
        if a.lag.abs_diff(lag) <= ANCHOR_LAG_TOLERANCE {
            count += 1;
            lo = lo.min(a.old);
            hi = hi.max(a.old);
        }
    }
    (count, if count == 0 { 0 } else { hi - lo })
}

/// 在 `center ± radius` 内找连续相似度最高的 lag，并统计一致锚点。
fn refine_lag(
    anchors: &[Anchor],
    old: &AudioFeat,
    new: &AudioFeat,
    center: i64,
    radius: i64,
    lag_lo: usize,
    lag_hi: usize,
) -> Option<LagCandidate> {
    let lo = (center - radius).max(lag_lo as i64);
    let hi = (center + radius).min(lag_hi as i64);
    let mut best: Option<LagCandidate> = None;
    for l in lo..=hi {
        let lag = l as usize;
        let Some(stats) = audio_align(old, new, lag) else {
            continue;
        };
        if best.is_none_or(|b| stats.mean > b.stats.mean) {
            let (count, span) = anchor_summary(anchors, lag);
            best = Some(LagCandidate {
                lag,
                stats,
                anchors: count,
                span,
            });
        }
    }
    best
}

fn push_candidate(list: &mut Vec<LagCandidate>, candidate: LagCandidate) {
    if let Some(existing) = list
        .iter_mut()
        .find(|c| c.lag.abs_diff(candidate.lag) <= COMPETITOR_GAP)
    {
        if candidate.stats.mean > existing.stats.mean {
            *existing = candidate;
        }
    } else {
        list.push(candidate);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LagFailure {
    NoEvidence,
    Ambiguous,
}

fn find_best_lag_detail(
    old: &AudioFeat,
    new: &AudioFeat,
    lag_lo: usize,
    lag_hi: usize,
) -> Result<usize, LagFailure> {
    let anchors = find_anchors(old, new, lag_lo, lag_hi);
    if anchors.len() < MIN_ANCHORS {
        return Err(LagFailure::NoEvidence);
    }

    // 1) 锚点按 lag 投票，取若干峰值并局部细化。
    let mut votes = vec![0u32; old.frames];
    for a in &anchors {
        votes[a.lag] += 1;
    }
    let mut peaks: Vec<(u32, usize)> = Vec::new();
    for l in lag_lo..=lag_hi {
        let lo = l.saturating_sub(ANCHOR_LAG_TOLERANCE);
        let hi = (l + ANCHOR_LAG_TOLERANCE).min(old.frames - 1);
        let v: u32 = votes[lo..=hi].iter().sum();
        if v >= 2 {
            peaks.push((v, l));
        }
    }
    peaks.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut picked: Vec<usize> = Vec::new();
    for (_, l) in peaks {
        if picked.iter().any(|p| p.abs_diff(l) <= PEAK_SUPPRESS) {
            continue;
        }
        picked.push(l);
        if picked.len() >= MAX_PEAKS {
            break;
        }
    }

    let mut candidates: Vec<LagCandidate> = Vec::new();
    for center in picked {
        if let Some(c) = refine_lag(
            &anchors,
            old,
            new,
            center as i64,
            ANCHOR_LAG_TOLERANCE as i64,
            lag_lo,
            lag_hi,
        ) {
            push_candidate(&mut candidates, c);
        }
    }

    // 2) 全范围粗扫：周期重复音频的锚点常因次优太近被过滤，
    //    但连续对齐会在多个 lag 上同时很高，这里补上这些隐藏竞争位置。
    for l in (lag_lo..=lag_hi).step_by(AUDIO_SCAN_STRIDE) {
        if let Some(stats) = audio_align(old, new, l) {
            if stats.mean >= AUDIO_SCAN_MIN {
                if let Some(c) = refine_lag(
                    &anchors,
                    old,
                    new,
                    l as i64,
                    AUDIO_SCAN_STRIDE as i64 - 1,
                    lag_lo,
                    lag_hi,
                ) {
                    push_candidate(&mut candidates, c);
                }
            }
        }
    }

    // 3) 最佳位置必须同时满足：锚点数量与跨度足够、连续对齐通过。
    let mut best: Option<LagCandidate> = None;
    let mut valid_count = 0usize;
    for c in &candidates {
        if c.anchors < MIN_ANCHORS || c.span < MIN_ANCHOR_SPAN_FRAMES || !passes_audio(&c.stats) {
            continue;
        }
        valid_count += 1;
        if best.is_none_or(|b| c.stats.mean > b.stats.mean) {
            best = Some(*c);
        }
    }
    let Some(best) = best else {
        return Err(LagFailure::NoEvidence);
    };
    if valid_count > 1 {
        return Err(LagFailure::Ambiguous);
    }

    // 4) 唯一性：其他位置不能也存在有效对齐，也不能有明显接近的次优对齐。
    for c in &candidates {
        if c.lag.abs_diff(best.lag) <= COMPETITOR_GAP {
            continue;
        }
        let other_valid =
            c.anchors >= MIN_ANCHORS && c.span >= MIN_ANCHOR_SPAN_FRAMES && passes_audio(&c.stats);
        let close_second = c.stats.mean >= AUDIO_CANDIDATE_MIN
            && best.stats.mean - c.stats.mean < AUDIO_CANDIDATE_GAP;
        if other_valid || close_second {
            return Err(LagFailure::Ambiguous);
        }
    }
    Ok(best.lag)
}

// ---------------- 画面 ----------------

struct VideoFrames {
    frames: usize,
    /// 灰度原始像素，`frames * VIDEO_PIXELS` 字节。
    raw: Vec<u8>,
    /// 每帧去均值并单位化后的向量；黑屏/纯色帧保持全零。
    unit: Vec<f32>,
    stds: Vec<f32>,
}

fn extract_video(bytes: &[u8]) -> Option<VideoFrames> {
    let count = (bytes.len() / VIDEO_PIXELS).min(VIDEO_MAX_FRAMES);
    if count < VIDEO_MIN_FRAMES {
        return None;
    }
    let raw = bytes[..count * VIDEO_PIXELS].to_vec();
    let mut unit = vec![0.0f32; count * VIDEO_PIXELS];
    let mut stds = vec![0.0f32; count];
    for (f, std_dev) in stds.iter_mut().enumerate() {
        let base = f * VIDEO_PIXELS;
        let slice = &raw[base..base + VIDEO_PIXELS];
        let mean = slice.iter().map(|&v| f32::from(v)).sum::<f32>() / VIDEO_PIXELS as f32;
        let mut sum_sq = 0.0f32;
        for (p, &v) in slice.iter().enumerate() {
            let d = f32::from(v) - mean;
            unit[base + p] = d;
            sum_sq += d * d;
        }
        let sd = (sum_sq / VIDEO_PIXELS as f32).sqrt();
        *std_dev = sd;
        if sd < VIDEO_MIN_STD {
            // 黑屏/纯色帧不参与相关，避免压缩噪声凑出相似度。
            unit[base..base + VIDEO_PIXELS].fill(0.0);
        } else {
            let inv = 1.0 / sum_sq.sqrt();
            for v in &mut unit[base..base + VIDEO_PIXELS] {
                *v *= inv;
            }
        }
    }
    Some(VideoFrames {
        frames: count,
        raw,
        unit,
        stds,
    })
}

/// 两帧的零均值归一化互相关（对亮度/对比度线性变化不敏感）。
fn frame_corr(a: &VideoFrames, ai: usize, b: &VideoFrames, bi: usize) -> f32 {
    let a0 = ai * VIDEO_PIXELS;
    let b0 = bi * VIDEO_PIXELS;
    a.unit[a0..a0 + VIDEO_PIXELS]
        .iter()
        .zip(&b.unit[b0..b0 + VIDEO_PIXELS])
        .map(|(x, y)| x * y)
        .sum()
}

fn frame_diff(v: &VideoFrames, a: usize, b: usize) -> f32 {
    let a0 = a * VIDEO_PIXELS;
    let b0 = b * VIDEO_PIXELS;
    let sum: u32 = v.raw[a0..a0 + VIDEO_PIXELS]
        .iter()
        .zip(&v.raw[b0..b0 + VIDEO_PIXELS])
        .map(|(x, y)| u32::from(x.abs_diff(*y)))
        .sum();
    sum as f32 / (255.0 * VIDEO_PIXELS as f32)
}

#[derive(Clone, Copy)]
struct SegmentStats {
    mean_std: f32,
    nonblack: f32,
    motion: f32,
    active: f32,
}

fn segment_stats(v: &VideoFrames, start: usize, count: usize) -> SegmentStats {
    let mut std_sum = 0.0f32;
    let mut nonblack = 0usize;
    for &sd in &v.stds[start..start + count] {
        std_sum += sd;
        if sd >= VIDEO_MIN_STD {
            nonblack += 1;
        }
    }
    let diffs = count - 1;
    let mut motion_sum = 0.0f32;
    let mut active = 0usize;
    for f in start..start + diffs {
        let d = frame_diff(v, f, f + 1);
        motion_sum += d;
        if d > VIDEO_MOTION_DIFF {
            active += 1;
        }
    }
    SegmentStats {
        mean_std: std_sum / count as f32,
        nonblack: nonblack as f32 / count as f32,
        motion: motion_sum / diffs as f32,
        active: active as f32 / diffs as f32,
    }
}

#[derive(Clone, Copy)]
struct VideoStats {
    mean: f32,
    good_frac: f32,
    old_seg: SegmentStats,
    new_seg: SegmentStats,
    count: usize,
}

fn video_shift_stats(
    old: &VideoFrames,
    new: &VideoFrames,
    shift: usize,
    count: usize,
) -> VideoStats {
    let mut sum = 0.0f32;
    let mut good = 0usize;
    for l in 0..count {
        let c = frame_corr(old, shift + l, new, l);
        sum += c;
        if c >= VIDEO_GOOD_CORR {
            good += 1;
        }
    }
    VideoStats {
        mean: sum / count as f32,
        good_frac: good as f32 / count as f32,
        old_seg: segment_stats(old, shift, count),
        new_seg: segment_stats(new, 0, count),
        count,
    }
}

fn mean_frame_corr(old: &VideoFrames, new: &VideoFrames, shift: usize, count: usize) -> f32 {
    let sum: f32 = (0..count).map(|l| frame_corr(old, shift + l, new, l)).sum();
    sum / count as f32
}

fn video_passes(s: &VideoStats) -> bool {
    s.mean >= VIDEO_MEAN_MIN
        && s.good_frac >= VIDEO_GOOD_FRAC
        && s.old_seg.mean_std >= VIDEO_MEAN_STD
        && s.new_seg.mean_std >= VIDEO_MEAN_STD
        && s.old_seg.nonblack >= VIDEO_NONBLACK_FRAC
        && s.new_seg.nonblack >= VIDEO_NONBLACK_FRAC
        && s.old_seg.motion >= VIDEO_MOTION_MIN
        && s.new_seg.motion >= VIDEO_MOTION_MIN
        && s.old_seg.active >= VIDEO_ACTIVE_FRAC
        && s.new_seg.active >= VIDEO_ACTIVE_FRAC
}

#[derive(Clone, Copy)]
struct VerifiedShift {
    shift: usize,
    stats: VideoStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoFailure {
    Short,
    NoRemainder,
    Static,
    Conflict,
    TimeConflict,
    Ambiguous,
}

fn verify_video_detail(
    old: &VideoFrames,
    new: &VideoFrames,
    off_ms: i64,
    overlap_ms: i64,
    classify: bool,
) -> Result<(), VideoFailure> {
    let overlap_frames = ((overlap_ms + 50) / 100).max(1) as usize;
    // 新片在重合之外必须还有已解码的新画面（整份重复或超出 15s 窗口则否决）。
    if off_ms < 0 || new.frames <= overlap_frames {
        return Err(VideoFailure::NoRemainder);
    }
    let center = off_ms as f32 / 100.0;
    let base = (off_ms / 100) as usize;
    let lo = base.saturating_sub(VIDEO_SHIFT_TOL);
    let hi = (base + VIDEO_SHIFT_TOL).min(old.frames - 1);

    // 只在音频给出交界时刻附近 ±2 帧搜索最佳画面位移。
    let mut best: Option<VerifiedShift> = None;
    for shift in lo..=hi {
        let count = new.frames.min(old.frames - shift).min(overlap_frames);
        if count < VIDEO_MIN_FRAMES || (count as i64) * 100 < overlap_ms * 7 / 10 {
            continue;
        }
        let stats = video_shift_stats(old, new, shift, count);
        if best.is_none_or(|b| stats.mean > b.stats.mean) {
            best = Some(VerifiedShift { shift, stats });
        }
    }
    let Some(best) = best else {
        return Err(VideoFailure::Short);
    };
    if !video_passes(&best.stats) {
        let segment_bad = best.stats.old_seg.mean_std < VIDEO_MEAN_STD
            || best.stats.new_seg.mean_std < VIDEO_MEAN_STD
            || best.stats.old_seg.nonblack < VIDEO_NONBLACK_FRAC
            || best.stats.new_seg.nonblack < VIDEO_NONBLACK_FRAC
            || best.stats.old_seg.motion < VIDEO_MOTION_MIN
            || best.stats.new_seg.motion < VIDEO_MOTION_MIN
            || best.stats.old_seg.active < VIDEO_ACTIVE_FRAC
            || best.stats.new_seg.active < VIDEO_ACTIVE_FRAC;
        return if classify && segment_bad {
            Err(VideoFailure::Static)
        } else {
            Err(VideoFailure::Conflict)
        };
    }
    // 音画时间一致：画面最佳位移必须与音频给出的交界时刻吻合。
    if (best.shift as f32 - center).abs() > VIDEO_TIME_TOL_FRAMES {
        return Err(VideoFailure::TimeConflict);
    }

    // 唯一性：其他任一位置（间隔 > 2 帧）都不能出现整段相近匹配。
    let min_compare = (best.stats.count / 2).max(6);
    for shift in 0..old.frames {
        if shift.abs_diff(best.shift) <= VIDEO_SHIFT_TOL {
            continue;
        }
        let count = new.frames.min(old.frames - shift).min(overlap_frames);
        if count < min_compare || (count as i64) * 100 < overlap_ms * 5 / 10 {
            continue;
        }
        let competing = mean_frame_corr(old, new, shift, count);
        if competing >= VIDEO_COMPETITOR_MAX
            || best.stats.mean - competing < VIDEO_UNIQUE_GAP.max((1.0 - best.stats.mean) * 0.7)
        {
            return Err(VideoFailure::Ambiguous);
        }
    }
    Ok(())
}

// ---------------- 301 §2.2 离线分析入口 ----------------

mod offline;

/// 精细二次验证首轮参数：160 × 90 灰度、10fps，与低清快检使用同一时间轴。
pub(super) const FINE_VIDEO_WIDTH: usize = 160;
pub(super) const FINE_VIDEO_HEIGHT: usize = 90;
pub(super) const FINE_VIDEO_FILTER: &str = "fps=10,scale=160:90:force_original_aspect_ratio=decrease,pad=160:90:(ow-iw)/2:(oh-ih)/2:black,format=gray";

/// 精细帧的时间位置。切片帧号 0 对应所属窗口时间轴上的 `*_start_ms`，
/// 每帧间隔 `frame_ms`。主流程只解码候选区时用 offset 保留原始时间位置。
#[derive(Clone, Copy, Debug)]
pub(super) struct FineVideo {
    pub width: usize,
    pub height: usize,
    pub frame_ms: i64,
    pub old_start_ms: i64,
    pub new_start_ms: i64,
}

impl FineVideo {
    pub(super) const fn standard() -> Self {
        Self {
            width: FINE_VIDEO_WIDTH,
            height: FINE_VIDEO_HEIGHT,
            frame_ms: 100,
            old_start_ms: 0,
            new_start_ms: 0,
        }
    }
}

/// 离线低清快检与低动态精细回退（仅使用现有四路解码数据）。
///
/// 使用实际样本/帧时长和双轨最短可证明边界；不改变共用 `compare_windows`。
pub(super) fn analyze_offline(
    old_audio: &[u8],
    old_video: &[u8],
    new_audio: &[u8],
    new_video: &[u8],
    old_ms: i64,
    new_ms: i64,
) -> WindowVerdict {
    offline::analyze(old_audio, old_video, new_audio, new_video, old_ms, new_ms)
}

/// 二次高精度帧验证入口。`old_fine`/`new_fine` 为 `FineVideo` 约定的
/// 灰度 rawvideo（推荐 `FINE_VIDEO_FILTER` 160×90/10fps），由主流程按需取样。
/// 低动态候选在低清路径无法确认时调用，参数与 `analyze_offline` 共用同一时间轴。
#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_offline_with_fine(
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
    offline::analyze_with_fine(
        old_audio, old_video, new_audio, new_video, old_fine, new_fine, fine, old_ms, new_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 确定性伪随机数，避免测试依赖外部数据。
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state >> 33
    }

    /// 每 10ms 跳变音高与响度，生成有区分度且非周期的测试音频（8kHz 单声道）。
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

    /// 模拟另一套编码：低通 + 衰减 + 小幅直流偏移。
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

    /// 每帧由 (seed, 帧号) 唯一决定的动态灰度画面（32x18）。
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
                    // 用 extend 保持与 raw 布局一致
                    let _ = v;
                }
            }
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

    struct SynthCase {
        old_audio: Vec<u8>,
        old_video: Vec<u8>,
        new_audio: Vec<u8>,
        new_video: Vec<u8>,
        old_ms: i64,
        new_ms: i64,
    }

    /// 旧片 = 前缀 + 共享段；新片 = 共享段（模拟转码）+ 后缀。
    fn synth_case(shared_ms: usize, prefix_ms: usize, suffix_ms: usize) -> SynthCase {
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

        SynthCase {
            old_audio: pcm_bytes(&old_a),
            old_video: old_f,
            new_audio: pcm_bytes(&new_a),
            new_video: new_f,
            old_ms: (prefix_ms + shared_ms) as i64,
            new_ms: (shared_ms + suffix_ms) as i64,
        }
    }

    fn run(case: &SynthCase) -> Option<i64> {
        analyze(
            &case.old_audio,
            &case.old_video,
            &case.new_audio,
            &case.new_video,
            case.old_ms,
            case.new_ms,
        )
    }

    #[test]
    fn detects_overlap_with_other_encoding_window() {
        // 1.8s 共享段，音画均经过不同的“编码”处理，仍应落在 ±100ms 内。
        let case = synth_case(1_800, 2_400, 1_800);
        let got = run(&case).expect("应识别出 1.8s 重合");
        assert!((got - 1_800).abs() <= 100, "重合估计偏差过大: {got}");
    }

    #[test]
    fn rejects_disjoint_and_full_duplicate() {
        // 完全无关的两段。
        let mut disjoint = synth_case(1_800, 2_400, 1_800);
        disjoint.new_audio = pcm_bytes(&synth_audio(1234, 3_600));
        disjoint.new_video = synth_frames(1234, 36);
        assert_eq!(run(&disjoint), None);

        // 新片整份都是旧片结尾的重放：即使音画一致，也不能跳过整份文件。
        let mut full = synth_case(1_800, 2_400, 0);
        full.new_ms = 1_800;
        assert_eq!(run(&full), None);
    }

    #[test]
    fn rejects_static_and_looping_video() {
        // 静止画面：声音唯一吻合，但画面没有连续变化。
        let mut still = synth_case(1_800, 2_400, 1_800);
        let one = synth_frames(42, 1);
        still.old_video = one
            .iter()
            .copied()
            .cycle()
            .take(42 * VIDEO_PIXELS)
            .collect();
        still.new_video = one
            .iter()
            .copied()
            .cycle()
            .take(36 * VIDEO_PIXELS)
            .collect();
        assert_eq!(run(&still), None);

        // 循环画面（4 帧一循环）：最佳位置之外还有同样好的整段匹配。
        let mut looping = synth_case(1_800, 2_400, 1_800);
        let cycle = synth_frames(42, 4);
        looping.old_video = cycle
            .iter()
            .copied()
            .cycle()
            .take(42 * VIDEO_PIXELS)
            .collect();
        looping.new_video = cycle
            .iter()
            .copied()
            .cycle()
            .take(36 * VIDEO_PIXELS)
            .collect();
        assert_eq!(run(&looping), None);
    }

    #[test]
    fn precheck_requires_both_remainders() {
        assert!(!precheck(1_699, 5_000));
        assert!(!precheck(5_000, 1_699));
        assert!(precheck(1_700, 1_700));
    }
    #[test]
    fn compare_windows_classifies_match_and_hard_rejections() {
        let case = synth_case(1_800, 2_400, 1_800);
        match compare_windows(
            &case.old_audio,
            &case.old_video,
            &case.new_audio,
            &case.new_video,
            case.old_ms,
            case.new_ms,
        ) {
            WindowVerdict::Match {
                overlap_ms,
                offset_ms,
            } => {
                assert!((overlap_ms - 1_800).abs() <= 100, "overlap={overlap_ms}");
                assert!((offset_ms - 2_400).abs() <= 100, "offset={offset_ms}");
            }
            other => panic!("应识别出重合: {other:?}"),
        }

        let short = compare_windows(&[], &[], &[], &[], 500, 500);
        assert_eq!(short, WindowVerdict::Short);

        let mut silent = synth_case(1_800, 2_400, 1_800);
        silent.new_audio = pcm_bytes(&vec![0i16; 3_600 * AUDIO_SR / 1000]);
        assert_eq!(
            compare_windows(
                &silent.old_audio,
                &silent.old_video,
                &silent.new_audio,
                &silent.new_video,
                silent.old_ms,
                silent.new_ms,
            ),
            WindowVerdict::Rejected("audio-silence")
        );

        let mut still = synth_case(1_800, 2_400, 1_800);
        let one = synth_frames(42, 1);
        still.old_video = one
            .iter()
            .copied()
            .cycle()
            .take(42 * VIDEO_PIXELS)
            .collect();
        still.new_video = one
            .iter()
            .copied()
            .cycle()
            .take(36 * VIDEO_PIXELS)
            .collect();
        assert_eq!(
            compare_windows(
                &still.old_audio,
                &still.old_video,
                &still.new_audio,
                &still.new_video,
                still.old_ms,
                still.new_ms,
            ),
            WindowVerdict::Rejected("video-static")
        );

        let mut looping = synth_case(1_800, 2_400, 1_800);
        let cycle = synth_frames(42, 4);
        looping.old_video = cycle
            .iter()
            .copied()
            .cycle()
            .take(42 * VIDEO_PIXELS)
            .collect();
        looping.new_video = cycle
            .iter()
            .copied()
            .cycle()
            .take(36 * VIDEO_PIXELS)
            .collect();
        match compare_windows(
            &looping.old_audio,
            &looping.old_video,
            &looping.new_audio,
            &looping.new_video,
            looping.old_ms,
            looping.new_ms,
        ) {
            WindowVerdict::Rejected("video-ambiguous") => {}
            other => panic!("循环画面必须被硬拒绝: {other:?}"),
        }
    }
}
