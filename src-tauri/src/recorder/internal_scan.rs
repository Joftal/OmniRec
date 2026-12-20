//! 分片内部重复检测（docs/291 §4）。
//!
//! 第一遍只按时间筛查：每个分片用一次本地 ffprobe 顺序输出（stream + packet compact）
//! 流式解析，不请求包哈希，只保留每轨的局部正常间隔、时间挤压簇、回退位置和少量统计。
//! 只有视频轨出现明确的时间异常时，才对该可疑位置涉及的相邻分片重新读取压缩包
//! SHA-256 与关键帧标记，在最多 15 秒、最多两片的范围内核对双轨连续重放。
//!
//! 判定口径：
//! - 只看 DTS 的时间异常（合法 B 帧 PTS 重排不影响）；音频单独异常或时间正常向前的
//!   重复不处理。
//! - 异常点附近必须存在唯一的相邻相同块 A/B（视频与音频分别逐包哈希、关键帧一致），
//!   音频实际帧时长要与视频第一份的正常时长对应。
//! - 周期/纯静音序列、多解、单轨重复、缺少新内容、跨三片及以上或超出 15 秒窗口时
//!   保留原片，诊断原因与无法执行检查的错误分别记录。
//! - 原片只读；任何探测资源、输出字节、行数、包数和运行时间都有上限。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::Semaphore;

/// 第一份、第二份每侧最多查询 15 秒。
const WINDOW_US: i64 = 15_000_000;
/// 计算窗口包数时额外留出的帧粒度余量。
const WINDOW_SLACK_PACKETS: usize = 8;
/// 单轨窗口内绝对包数上限，避免异常帧率导致无界扫描。
const MAX_WINDOW_PACKETS: usize = 4096;
/// 进入深入检查的最小正常应有跨度（微秒）。
const MIN_EXPECTED_SPAN_US: i128 = 100_000;
/// 至少连续 4 个包（3 个间隔）。
const MIN_RUN_INTERVALS: u64 = 3;
/// 视频重复块最少包数。
const MIN_VIDEO_PACKETS: usize = 4;
/// 音频重复块最少包数。
const MIN_AUDIO_PACKETS: usize = 2;
/// FFmpeg 将后退 DTS 压成每包前进一个 tick 时，连续小间隔的绝对上限。
const TINY_DELTA_TICKS: i64 = 2;
/// MPEG-TS 33 位 90kHz 时钟回绕周期。
const TS_WRAP_TICKS: i64 = 1 << 33;
const MAX_STREAMS: usize = 32;
const MAX_RUNS_PER_TRACK: usize = 32;
const MAX_ROLLBACKS_PER_TRACK: usize = 64;
const MAX_DURATION_KEYS: usize = 32;
const NORMAL_DELTA_RING: usize = 64;
const STARTUP_DELTA_CAP: usize = 1024;
const MAX_ANOMALIES_PER_PART: usize = 16;
const MAX_TOTAL_CANDIDATES: usize = 32;
const MAX_SQUARE_COMPARES: usize = 12_000_000;
const MAX_PROBE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PROBE_LINES: usize = 500_000;
const MAX_HASH_BYTES: usize = 96 * 1024 * 1024;
const MAX_HASH_LINES: usize = 700_000;
const MAX_LINE_BYTES: usize = 4096;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_HASH_PACKETS_PER_TRACK: usize = 350_000;
const MAX_HASH_PROBES: usize = 24;
const MAX_CACHE_PARTS: usize = 4;
const MAX_EVENT_PARTS: usize = 2;
const SCREEN_TIMEOUT: Duration = Duration::from_secs(30);
const HASH_TIMEOUT: Duration = Duration::from_secs(45);

const SCREEN_ENTRIES: &str = "stream=index,codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels,channel_layout,time_base:packet=stream_index,pts,dts,duration,flags";
const DEEP_ENTRIES: &str = "packet=stream_index,pts,dts,duration,flags,data_hash";

/// 同时只允许一个低优先级扫描探测子进程，避免后台检查挤占录制与合并预算。
static SCAN_SLOTS: Semaphore = Semaphore::const_new(1);

/// 一处已确认的片内/相邻两片双轨连续重放。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) spans: Vec<Span>,
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) audio_rate: u32,
    pub(crate) audio_samples: u32,
    /// 尾部被压缩的额外副本数。普通命中不写字段，兼容已有任务和回执。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal: Option<TerminalReplay>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TerminalReplay {
    pub(crate) copies: u8,
    /// 以分片起点为零，双轨都仍有内容的保守终点。
    pub(crate) retained_ms: i64,
}

impl Hit {
    pub(crate) fn valid_terminal_layout(&self) -> bool {
        let (
            Some(TerminalReplay {
                copies: count @ 1..=2,
                retained_ms,
            }),
            [a, b],
        ) = (self.terminal, self.spans.as_slice())
        else {
            return false;
        };
        retained_ms > self.start_ms
            && retained_ms <= self.end_ms
            && a.first
            && !b.first
            && a.part == b.part
            && [(a.video, b.video), (a.audio, b.audio)]
                .iter()
                .all(|([lo, mid], [start, end])| {
                    *lo > 0
                        && lo < mid
                        && mid == start
                        && start < end
                        && (mid - lo).checked_mul(count.into()) == Some(end - start)
                })
    }
}

/// 单片、单侧（保留 A 或丢弃 B）的双轨原始包区间，0 基左闭右开。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) part: u32,
    pub(crate) video: [u64; 2],
    pub(crate) audio: [u64; 2],
    pub(crate) first: bool,
}

/// 检查同一正式写入进程的连续分片；只读原片，返回确认可安全处理的候选。
#[cfg(test)]
pub(crate) async fn scan(parts: &[(u32, std::path::PathBuf)]) -> Result<Vec<Hit>, String> {
    scan_with_progress(parts, |_| {}).await
}

pub(crate) async fn scan_with_progress(
    parts: &[(u32, std::path::PathBuf)],
    mut progress: impl FnMut(usize),
) -> Result<Vec<Hit>, String> {
    if parts.is_empty() {
        return Ok(Vec::new());
    }
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err("cancelled: 应用正在退出，已取消录像内部重复检查".into());
    }
    let probe = crate::ffmpeg::probe_binary_async()
        .await
        .ok_or_else(|| "tool_failed: 未找到 ffprobe，无法检查录像内部重复".to_string())?;
    let mut entries = parts.to_vec();
    entries.sort_by_key(|(part, _)| *part);
    for pair in entries.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err("invalid_parts: 分片号重复，无法确认相邻关系".into());
        }
    }

    let mut infos = Vec::with_capacity(entries.len());
    for (index, (part, path)) in entries.iter().enumerate() {
        progress(index + 1);
        let state = screen_part(&probe, *part, path).await?;
        infos.push(state.finish(*part, path.clone())?);
    }

    let mut candidates = Vec::new();
    for (info_idx, info) in infos.iter().enumerate() {
        for anomaly in &info.anomalies {
            candidates.push(CandidateRef {
                info_idx,
                anomaly: anomaly.clone(),
            });
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if candidates.len() > MAX_TOTAL_CANDIDATES {
        return Err(format!(
            "too_many_suspicious: 可疑时间异常 {} 处，超过单次检查上限 {MAX_TOTAL_CANDIDATES}，保留原样",
            candidates.len()
        ));
    }

    let mut cache = HashCache::new(&probe, &infos);
    let mut found: Vec<Hit> = Vec::new();
    for candidate in &candidates {
        match analyze_candidate(candidate, &infos, &mut cache).await {
            Ok(Some(hit)) => found.push(hit),
            Ok(None) => {}
            // 单轨重复、静音和证据不唯一均是已完成的检查，不能连累其他位置。
            Err(err)
                if matches!(
                    err.split(':').next(),
                    Some(
                        "audio_not_duplicated"
                            | "periodic_or_silence"
                            | "multiple_matches"
                            | "insufficient_match"
                            | "unstable_first_copy"
                            | "no_new_content"
                            | "cross_parts"
                            | "codec_mismatch"
                            | "range_limit"
                    )
                ) =>
            {
                tracing::debug!(%err,"保留未证实的重复范围");
            }
            Err(err) => return Err(err),
        }
    }

    let mut hits: Vec<Hit> = Vec::new();
    for hit in found {
        if hits.iter().any(|existing| existing.spans == hit.spans) {
            continue;
        }
        if hits
            .iter()
            .any(|existing| spans_conflict(&existing.spans, &hit.spans))
        {
            return Err("ambiguous_overlap: 检测到重叠且不一致的重复范围，保留原样".into());
        }
        hits.push(hit);
    }
    Ok(hits)
}

// ---------------------------------------------------------------------------
// 第一遍：流式时间筛查
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct StreamMeta {
    index: u32,
    codec_type: String,
    codec: String,
    profile: String,
    width: u64,
    height: u64,
    pix_fmt: String,
    sample_rate: u32,
    channels: u64,
    channel_layout: String,
    tb_num: i64,
    tb_den: i64,
}

#[derive(Clone, Debug)]
struct TrackSummary {
    count: u64,
    first_dts: Option<i64>,
    last_dts: Option<i64>,
    last_duration: Option<i64>,
    median_duration_ticks: Option<i64>,
    median_duration_us: Option<i64>,
    normal_step_ticks: Option<i64>,
    normal_step_us: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnomalyKind {
    Dense,
    Rollback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VideoAnomaly {
    /// 当前分片视频轨 0 基包号，左闭右开。
    start: u64,
    end: u64,
    kind: AnomalyKind,
}

#[derive(Clone, Debug)]
struct PartInfo {
    part: u32,
    path: PathBuf,
    video_meta: StreamMeta,
    audio_meta: StreamMeta,
    video: TrackSummary,
    audio: TrackSummary,
    anomalies: Vec<VideoAnomaly>,
    /// 全片最早有效 DTS（视频/音频统一换算为微秒）。
    origin_us: i64,
    /// 从 origin_us 到两轨最晚包结束的实测时长。
    duration_us: i64,
}

#[derive(Clone, Debug)]
struct CandidateRef {
    info_idx: usize,
    anomaly: VideoAnomaly,
}

#[derive(Clone, Debug)]
struct RunState {
    start_idx: u64,
    end_idx: u64,
    intervals: u64,
    span_ticks: i64,
    step_ref: Option<i64>,
}

#[derive(Clone, Debug)]
struct DeltaRun {
    start_idx: u64,
    end_idx: u64,
    intervals: u64,
    span_ticks: i64,
    step_ref: Option<i64>,
}

struct ScanTrack {
    count: u64,
    first_key: bool,
    first_dts: Option<i64>,
    last_dts: Option<i64>,
    last_duration: Option<i64>,
    missing_dts: u64,
    prev_dts: Option<i64>,
    durations: BTreeMap<i64, u64>,
    duration_keys_overflow: bool,
    normal_deltas: VecDeque<i64>,
    normal_updates: u64,
    step_cache: Option<i64>,
    startup_deltas: Vec<(u64, i64)>,
    current_run: Option<RunState>,
    runs: Vec<DeltaRun>,
    runs_overflow: bool,
    rollbacks: Vec<u64>,
    rollback_overflow: bool,
}

impl ScanTrack {
    fn new() -> Self {
        Self {
            count: 0,
            first_key: false,
            first_dts: None,
            last_dts: None,
            last_duration: None,
            missing_dts: 0,
            prev_dts: None,
            durations: BTreeMap::new(),
            duration_keys_overflow: false,
            normal_deltas: VecDeque::with_capacity(NORMAL_DELTA_RING),
            normal_updates: 0,
            step_cache: None,
            startup_deltas: Vec::new(),
            current_run: None,
            runs: Vec::new(),
            runs_overflow: false,
            rollbacks: Vec::new(),
            rollback_overflow: false,
        }
    }

    fn push(&mut self, packet_idx: u64, dts: Option<i64>, duration: Option<i64>, key: bool) {
        if self.count == 0 {
            self.first_key = key;
        }
        self.count = self.count.saturating_add(1);
        if let Some(d) = duration.filter(|d| *d > 0) {
            if let Some(count) = self.durations.get_mut(&d) {
                *count = count.saturating_add(1);
            } else if self.durations.len() < MAX_DURATION_KEYS {
                self.durations.insert(d, 1);
            } else {
                self.duration_keys_overflow = true;
            }
        }
        let prev_duration = self.last_duration;
        self.last_duration = duration.filter(|d| *d > 0);

        let Some(d) = dts else {
            self.missing_dts = self.missing_dts.saturating_add(1);
            self.finish_run();
            self.prev_dts = None;
            return;
        };
        if self.first_dts.is_none() {
            self.first_dts = Some(d);
        }
        if let Some(prev) = self.prev_dts {
            let mut delta_i = d as i128 - prev as i128;
            if delta_i < -((TS_WRAP_TICKS as i128) / 2) {
                delta_i += TS_WRAP_TICKS as i128;
            }
            let delta = delta_i.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            if self.startup_deltas.len() < STARTUP_DELTA_CAP {
                self.startup_deltas.push((packet_idx, delta));
            }
            let step_ref = self
                .step_cache
                .filter(|step| *step > 0)
                .or(prev_duration.filter(|step| *step > 0));
            let tiny = (0..=TINY_DELTA_TICKS).contains(&delta);
            let fractional =
                delta >= 0 && step_ref.is_some_and(|step| (delta as i128) * 4 < step as i128);
            if tiny || fractional {
                if let Some(run) = self.current_run.as_mut() {
                    run.end_idx = packet_idx;
                    run.intervals = run.intervals.saturating_add(1);
                    run.span_ticks = run.span_ticks.saturating_add(delta.max(0));
                } else {
                    self.current_run = Some(RunState {
                        start_idx: packet_idx.saturating_sub(1),
                        end_idx: packet_idx,
                        intervals: 1,
                        span_ticks: delta.max(0),
                        step_ref,
                    });
                }
            } else {
                self.finish_run();
                if delta < 0 {
                    if self.rollbacks.len() < MAX_ROLLBACKS_PER_TRACK {
                        self.rollbacks.push(packet_idx);
                    } else {
                        self.rollback_overflow = true;
                    }
                } else if delta > 0 {
                    self.push_normal_delta(delta);
                }
            }
        }
        self.prev_dts = Some(d);
        self.last_dts = Some(d);
    }

    fn push_normal_delta(&mut self, delta: i64) {
        if self.normal_deltas.len() >= NORMAL_DELTA_RING {
            self.normal_deltas.pop_front();
        }
        self.normal_deltas.push_back(delta);
        self.normal_updates = self.normal_updates.saturating_add(1);
        if self.normal_updates <= 8 || self.normal_updates.is_multiple_of(16) {
            self.step_cache = median_copied(self.normal_deltas.iter().copied());
        }
    }

    fn finish_run(&mut self) {
        let Some(run) = self.current_run.take() else {
            return;
        };
        if run.intervals < MIN_RUN_INTERVALS {
            return;
        }
        if self.runs.len() < MAX_RUNS_PER_TRACK {
            self.runs.push(DeltaRun {
                start_idx: run.start_idx,
                end_idx: run.end_idx,
                intervals: run.intervals,
                span_ticks: run.span_ticks,
                step_ref: run.step_ref,
            });
        } else {
            self.runs_overflow = true;
        }
    }

    fn final_median_duration(&self) -> Option<i64> {
        histogram_median(&self.durations)
    }

    fn final_normal_step(&self) -> Option<i64> {
        median_copied(self.normal_deltas.iter().copied()).or(self.step_cache)
    }
}

#[derive(Default)]
struct ScreenState {
    tracks: BTreeMap<u32, ScanTrack>,
    streams: BTreeMap<u32, StreamMeta>,
}

impl ScreenState {
    fn new() -> Self {
        Self::default()
    }

    fn feed_line(&mut self, line: &str) -> Result<(), String> {
        let mut stream_index: Option<&str> = None;
        let mut index: Option<&str> = None;
        let mut codec_type: Option<&str> = None;
        let mut codec_name: Option<&str> = None;
        let mut profile: Option<&str> = None;
        let mut width: Option<&str> = None;
        let mut height: Option<&str> = None;
        let mut pix_fmt: Option<&str> = None;
        let mut sample_rate: Option<&str> = None;
        let mut channels: Option<&str> = None;
        let mut channel_layout: Option<&str> = None;
        let mut time_base: Option<&str> = None;
        let mut dts_raw: Option<&str> = None;
        let mut duration_raw: Option<&str> = None;
        let mut flags: Option<&str> = None;

        for segment in line.split('|') {
            let Some((key, value)) = segment.split_once('=') else {
                continue;
            };
            match key.trim() {
                "stream_index" => stream_index = Some(value),
                "index" => index = Some(value),
                "codec_type" => codec_type = Some(value),
                "codec_name" => codec_name = Some(value),
                "profile" => profile = Some(value),
                "width" => width = Some(value),
                "height" => height = Some(value),
                "pix_fmt" => pix_fmt = Some(value),
                "sample_rate" => sample_rate = Some(value),
                "channels" => channels = Some(value),
                "channel_layout" => channel_layout = Some(value),
                "time_base" => time_base = Some(value),
                "dts" => dts_raw = Some(value),
                "duration" => duration_raw = Some(value),
                "flags" => flags = Some(value),
                _ => {}
            }
        }

        if let Some(raw) = stream_index {
            let track_idx = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| "corrupt_probe_output: 无法解析压缩包流序号".to_string())?;
            if !self.tracks.contains_key(&track_idx) && self.tracks.len() >= MAX_STREAMS {
                return Err("limit_exceeded: 分片流数量超过上限".into());
            }
            let dts = parse_optional_i64(dts_raw.unwrap_or(""))?;
            let duration = parse_optional_i64(duration_raw.unwrap_or(""))?;
            let key = flags.unwrap_or("").contains('K');
            let track = self.tracks.entry(track_idx).or_insert_with(ScanTrack::new);
            let packet_idx = track.count;
            track.push(packet_idx, dts, duration, key);
            return Ok(());
        }

        let Some(raw_index) = index else {
            return Ok(());
        };
        let Some(raw_type) = codec_type else {
            return Ok(());
        };
        let idx = raw_index
            .trim()
            .parse::<u32>()
            .map_err(|_| "corrupt_probe_output: 无法解析流序号".to_string())?;
        let (tb_num, tb_den) = match time_base.and_then(parse_time_base) {
            Some((num, den)) => (num, den),
            None => (0, 0),
        };
        let meta = StreamMeta {
            index: idx,
            codec_type: raw_type.trim().to_ascii_lowercase(),
            codec: codec_name.unwrap_or("").trim().to_ascii_lowercase(),
            profile: profile.unwrap_or("").trim().to_ascii_lowercase(),
            width: parse_optional_u64(width.unwrap_or("")).unwrap_or(0),
            height: parse_optional_u64(height.unwrap_or("")).unwrap_or(0),
            pix_fmt: pix_fmt.unwrap_or("").trim().to_ascii_lowercase(),
            sample_rate: parse_optional_u64(sample_rate.unwrap_or(""))
                .unwrap_or(0)
                .min(u32::MAX as u64) as u32,
            channels: parse_optional_u64(channels.unwrap_or("")).unwrap_or(0),
            channel_layout: channel_layout.unwrap_or("").trim().to_ascii_lowercase(),
            tb_num,
            tb_den,
        };
        self.streams.insert(idx, meta);
        Ok(())
    }

    fn finish(mut self, part: u32, path: PathBuf) -> Result<PartInfo, String> {
        let video_meta = self
            .streams
            .values()
            .find(|meta| meta.codec_type == "video")
            .cloned()
            .ok_or_else(|| format!("missing_track: 分片 {part} 缺少视频轨"))?;
        let audio_meta = self
            .streams
            .values()
            .find(|meta| meta.codec_type == "audio")
            .cloned()
            .ok_or_else(|| format!("missing_track: 分片 {part} 缺少音频轨"))?;

        validate_required_meta(part, &video_meta, "视频")?;
        validate_required_meta(part, &audio_meta, "音频")?;
        if audio_meta.sample_rate == 0 {
            return Err(format!(
                "invalid_stream: 分片 {part} 音频缺少有效采样率，保留原样"
            ));
        }

        let mut video_track = self
            .tracks
            .remove(&video_meta.index)
            .ok_or_else(|| format!("missing_track: 分片 {part} 视频轨没有压缩包"))?;
        let mut audio_track = self
            .tracks
            .remove(&audio_meta.index)
            .ok_or_else(|| format!("missing_track: 分片 {part} 音频轨没有压缩包"))?;
        if video_track.count == 0 || audio_track.count == 0 {
            return Err(format!(
                "missing_track: 分片 {part} 音视频轨不完整，保留原样"
            ));
        }
        video_track.finish_run();
        audio_track.finish_run();

        let anomalies = video_anomalies(&video_track, &video_meta, part)?;
        let video = summarize_track(&video_track, &video_meta);
        let audio = summarize_track(&audio_track, &audio_meta);

        let video_first = video
            .first_dts
            .and_then(|d| ticks_to_us_lossy(d, video_meta.tb_num, video_meta.tb_den))
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 视频缺少有效起始 DTS"))?;
        let audio_first = audio
            .first_dts
            .and_then(|d| ticks_to_us_lossy(d, audio_meta.tb_num, audio_meta.tb_den))
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 音频缺少有效起始 DTS"))?;
        let origin_us = video_first.min(audio_first);

        let video_end_ticks = normalized_track_end_ticks(&video, &video_meta)
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 视频缺少结束时间戳"))?;
        let audio_end_ticks = normalized_track_end_ticks(&audio, &audio_meta)
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 音频缺少结束时间戳"))?;
        let video_end = ticks_to_us_lossy(video_end_ticks, video_meta.tb_num, video_meta.tb_den)
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 视频结束时间无效"))?;
        let audio_end = ticks_to_us_lossy(audio_end_ticks, audio_meta.tb_num, audio_meta.tb_den)
            .ok_or_else(|| format!("corrupt_timestamp: 分片 {part} 音频结束时间无效"))?;
        let duration_us = video_end.max(audio_end).saturating_sub(origin_us);
        if duration_us <= 0 {
            return Err(format!(
                "corrupt_timestamp: 分片 {part} 无法确定有效时长，保留原样"
            ));
        }

        Ok(PartInfo {
            part,
            path,
            video_meta,
            audio_meta,
            video,
            audio,
            anomalies,
            origin_us,
            duration_us,
        })
    }
}

fn validate_required_meta(part: u32, meta: &StreamMeta, label: &str) -> Result<(), String> {
    if meta.codec.is_empty() {
        return Err(format!(
            "invalid_stream: 分片 {part} 无法确认{label}编码，保留原样"
        ));
    }
    if meta.tb_num <= 0 || meta.tb_den <= 0 {
        return Err(format!(
            "invalid_stream: 分片 {part} {label}时基无效，保留原样"
        ));
    }
    Ok(())
}

fn summarize_track(track: &ScanTrack, meta: &StreamMeta) -> TrackSummary {
    let median_ticks = track.final_median_duration();
    let normal_ticks = track.final_normal_step();
    TrackSummary {
        count: track.count,
        first_dts: track.first_dts,
        last_dts: track.last_dts,
        last_duration: track.last_duration,
        median_duration_ticks: median_ticks,
        median_duration_us: median_ticks
            .and_then(|d| ticks_to_us_lossy(d, meta.tb_num, meta.tb_den)),
        normal_step_ticks: normal_ticks,
        normal_step_us: normal_ticks.and_then(|d| ticks_to_us_lossy(d, meta.tb_num, meta.tb_den)),
    }
}

fn track_end_ticks(track: &TrackSummary) -> Option<i64> {
    let last = track.last_dts?;
    let tail = track
        .last_duration
        .filter(|d| *d > 0)
        .or(track.median_duration_ticks)
        .or(track.normal_step_ticks)
        .unwrap_or(0);
    Some(last.saturating_add(tail))
}

fn video_anomalies(
    track: &ScanTrack,
    meta: &StreamMeta,
    part: u32,
) -> Result<Vec<VideoAnomaly>, String> {
    if track.runs_overflow {
        return Err(format!(
            "too_many_suspicious: 分片 {part} 视频局部密集段超过上限，保留原样"
        ));
    }
    if track.rollback_overflow {
        return Err(format!(
            "too_many_suspicious: 分片 {part} 视频时间回退次数超过上限，保留原样"
        ));
    }
    let step_ticks = track
        .final_normal_step()
        .filter(|s| *s > 0)
        .or(track.final_median_duration().filter(|s| *s > 0));

    let mut raw: Vec<VideoAnomaly> = Vec::new();
    for run in &track.runs {
        let Some(step) = step_ticks.or(run.step_ref.filter(|s| *s > 0)) else {
            continue;
        };
        if run_is_suspicious(
            run.intervals,
            run.span_ticks,
            step,
            meta.tb_num,
            meta.tb_den,
        ) {
            raw.push(VideoAnomaly {
                start: run.start_idx,
                end: run.end_idx.saturating_add(1),
                kind: AnomalyKind::Dense,
            });
        }
    }

    // 分片开头若没有可用的前置正常间隔，流式阈值可能不准；用整片稳定间隔补扫开头增量。
    if let Some(step) = step_ticks {
        for (start, end) in
            startup_dense_ranges(&track.startup_deltas, step, meta.tb_num, meta.tb_den)
        {
            raw.push(VideoAnomaly {
                start,
                end,
                kind: AnomalyKind::Dense,
            });
        }
    }

    if !track.rollbacks.is_empty() {
        let mut indices = track.rollbacks.clone();
        indices.sort_unstable();
        indices.dedup();
        let mut iter = indices.into_iter();
        if let Some(mut start) = iter.next() {
            let mut prev = start;
            for idx in iter {
                if idx <= prev.saturating_add(1) {
                    prev = idx;
                } else {
                    raw.push(VideoAnomaly {
                        start,
                        end: prev.saturating_add(1),
                        kind: AnomalyKind::Rollback,
                    });
                    start = idx;
                    prev = idx;
                }
            }
            raw.push(VideoAnomaly {
                start,
                end: prev.saturating_add(1),
                kind: AnomalyKind::Rollback,
            });
        }
    }

    raw.sort_by_key(|anomaly| (anomaly.start, anomaly.end));
    let mut merged: Vec<VideoAnomaly> = Vec::new();
    for anomaly in raw {
        if let Some(last) = merged.last_mut() {
            if anomaly.start <= last.end {
                if anomaly.end > last.end {
                    last.end = anomaly.end;
                }
                if anomaly.kind == AnomalyKind::Dense {
                    last.kind = AnomalyKind::Dense;
                }
                continue;
            }
        }
        merged.push(anomaly);
    }
    if merged.len() > MAX_ANOMALIES_PER_PART {
        return Err(format!(
            "too_many_suspicious: 分片 {part} 可疑时间异常超过上限 {MAX_ANOMALIES_PER_PART}，保留原样"
        ));
    }
    Ok(merged)
}

fn startup_dense_ranges(
    deltas: &[(u64, i64)],
    step_ticks: i64,
    tb_num: i64,
    tb_den: i64,
) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut run_start = 0u64;
    let mut prev_edge = 0u64;
    let mut intervals = 0u64;
    let mut span = 0i64;
    let mut active = false;

    let flush = |out: &mut Vec<(u64, u64)>,
                 active: &mut bool,
                 start: u64,
                 prev_edge: u64,
                 intervals: u64,
                 span: i64| {
        if *active
            && run_is_suspicious(intervals, span, step_ticks, tb_num, tb_den)
            && prev_edge >= start
        {
            out.push((start, prev_edge.saturating_add(1)));
        }
        *active = false;
    };

    for &(edge_idx, delta) in deltas {
        let small =
            delta >= 0 && (delta <= TINY_DELTA_TICKS || (delta as i128) * 4 < step_ticks as i128);
        if small && (!active || edge_idx == prev_edge.saturating_add(1)) {
            if !active {
                run_start = edge_idx.saturating_sub(1);
                prev_edge = edge_idx;
                intervals = 1;
                span = delta.max(0);
                active = true;
            } else {
                prev_edge = edge_idx;
                intervals = intervals.saturating_add(1);
                span = span.saturating_add(delta.max(0));
            }
        } else {
            flush(&mut out, &mut active, run_start, prev_edge, intervals, span);
            if small {
                run_start = edge_idx.saturating_sub(1);
                prev_edge = edge_idx;
                intervals = 1;
                span = delta.max(0);
                active = true;
            }
        }
    }
    flush(&mut out, &mut active, run_start, prev_edge, intervals, span);
    out
}

fn run_is_suspicious(
    intervals: u64,
    span_ticks: i64,
    step_ticks: i64,
    tb_num: i64,
    tb_den: i64,
) -> bool {
    if intervals < MIN_RUN_INTERVALS || step_ticks <= 0 || span_ticks < 0 {
        return false;
    }
    if tb_num <= 0 || tb_den <= 0 {
        return false;
    }
    let expected = step_ticks as i128 * intervals as i128;
    let long_enough =
        expected * 1_000_000i128 * tb_num as i128 >= MIN_EXPECTED_SPAN_US * tb_den as i128;
    long_enough && (span_ticks as i128) * 4 < expected
}

// ---------------------------------------------------------------------------
// 有界 ffprobe 流式读取
// ---------------------------------------------------------------------------

pub(crate) async fn run_probe_stream(
    probe: &str,
    extra_args: &[&str],
    path: &Path,
    timeout: Duration,
    limits: (usize, usize),
    action: &str,
    mut on_line: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(format!("cancelled: 应用正在退出，已取消{action}"));
    }
    let (max_bytes, max_lines) = limits;
    let deadline = tokio::time::Instant::now() + timeout;
    let permit = tokio::time::timeout_at(deadline, SCAN_SLOTS.acquire())
        .await
        .map_err(|_| format!("timeout: 等待{action}许可超时"))?
        .map_err(|_| format!("cancelled: 应用正在退出，已取消{action}"))?;
    let _permit = permit;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(format!("timeout: {action}超时"));
    }

    let mut command = crate::process::background_async(probe);
    command
        .arg("-v")
        .arg("error")
        .arg("-hide_banner")
        .args(["-protocol_whitelist", "file"])
        .args(extra_args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("tool_failed: 未找到 ffprobe".into());
        }
        Err(err) => return Err(format!("tool_failed: 启动 ffprobe 失败：{err}")),
    };
    crate::process::track_child(&child);
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("tool_failed: ffprobe 缺少标准输出管道".into());
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("tool_failed: ffprobe 缺少错误输出管道".into());
    };

    let mut reader = BufReader::with_capacity(16 * 1024, stdout);
    let mut err_limited = stderr.take(MAX_STDERR_BYTES as u64);
    let work = async {
        let read_stdout = async {
            let mut buf = Vec::with_capacity(512);
            let mut total_bytes = 0usize;
            let mut lines = 0usize;
            loop {
                buf.clear();
                let n = reader
                    .read_until(b'\n', &mut buf)
                    .await
                    .map_err(|err| format!("tool_failed: 读取 ffprobe 输出失败：{err}"))?;
                if n == 0 {
                    break;
                }
                total_bytes = total_bytes.saturating_add(n);
                lines = lines.saturating_add(1);
                if total_bytes > max_bytes || lines > max_lines || n > MAX_LINE_BYTES {
                    return Err(format!(
                        "limit_exceeded: {action}输出超过上限（{max_bytes} 字节 / {max_lines} 行）"
                    ));
                }
                if lines.is_multiple_of(64)
                    && (crate::process::shutting_down() || crate::process::probes_stopped())
                {
                    return Err(format!("cancelled: 应用正在退出，已取消{action}"));
                }
                let text = String::from_utf8_lossy(&buf[..n]);
                let line = text.trim_end_matches(['\r', '\n']).trim();
                if !line.is_empty() {
                    on_line(line)?;
                }
            }
            Ok::<(), String>(())
        };
        let read_stderr = async {
            let mut err = Vec::new();
            err_limited
                .read_to_end(&mut err)
                .await
                .map_err(|err| format!("tool_failed: 读取 ffprobe 错误输出失败：{err}"))?;
            Ok::<Vec<u8>, String>(err)
        };
        let wait_child = async {
            child
                .wait()
                .await
                .map_err(|err| format!("tool_failed: 等待 ffprobe 失败：{err}"))
        };
        let (_, stderr, status) = tokio::try_join!(read_stdout, read_stderr, wait_child)?;
        if !status.success() {
            return Err(format!(
                "tool_failed: {action}失败：{}",
                tail_text(&stderr, 240)
            ));
        }
        Ok::<(), String>(())
    };

    match tokio::time::timeout(remaining, work).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(err)
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(format!("timeout: {action}超时"))
        }
    }
}

async fn screen_part(probe: &str, part: u32, path: &Path) -> Result<ScreenState, String> {
    let mut state = ScreenState::new();
    let args = [
        "-f",
        "mpegts",
        "-show_entries",
        SCREEN_ENTRIES,
        "-of",
        "compact=p=0",
    ];
    run_probe_stream(
        probe,
        &args,
        path,
        SCREEN_TIMEOUT,
        (MAX_PROBE_BYTES, MAX_PROBE_LINES),
        &format!("读取分片 {part} 时间"),
        |line| state.feed_line(line),
    )
    .await?;
    Ok(state)
}

fn tail_text(bytes: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_string()
    } else {
        trimmed.chars().skip(count - max_chars).collect()
    }
}

fn parse_optional_i64(raw: &str) -> Result<Option<i64>, String> {
    let value = raw.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("N/A") {
        return Ok(None);
    }
    value
        .parse::<i64>()
        .map(Some)
        .map_err(|_| "corrupt_probe_output: 无法解析时间戳".to_string())
}

fn parse_optional_u64(raw: &str) -> Option<u64> {
    let value = raw.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("N/A") {
        return None;
    }
    value.parse::<u64>().ok()
}

fn parse_time_base(raw: &str) -> Option<(i64, i64)> {
    let (num, den) = raw.trim().split_once('/')?;
    let num = num.trim().parse::<i64>().ok()?;
    let den = den.trim().parse::<i64>().ok()?;
    (num > 0 && den > 0).then_some((num, den))
}

fn median_copied<I: Iterator<Item = i64>>(iter: I) -> Option<i64> {
    let mut values: Vec<i64> = iter.collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[values.len() / 2])
}

fn histogram_median(map: &BTreeMap<i64, u64>) -> Option<i64> {
    let total: u64 = map.values().copied().sum();
    if total == 0 {
        return None;
    }
    let target = total / 2 + 1;
    let mut seen = 0u64;
    for (&value, &count) in map {
        seen = seen.saturating_add(count);
        if seen >= target {
            return Some(value);
        }
    }
    None
}

fn round_div(n: i128, d: i128) -> i128 {
    debug_assert!(d > 0);
    let q = n / d;
    let r = n % d;
    if r == 0 {
        q
    } else if r.abs() * 2 >= d {
        q + n.signum()
    } else {
        q
    }
}

fn ticks_to_us_lossy(ticks: i64, num: i64, den: i64) -> Option<i64> {
    if num <= 0 || den <= 0 {
        return None;
    }
    let us = round_div(ticks as i128 * 1_000_000i128 * num as i128, den as i128);
    i64::try_from(us).ok()
}

// ---------------------------------------------------------------------------
// 第二遍：可疑位置深入哈希核对
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct HashPacket {
    hash: [u8; 32],
    dts: Option<i64>,
    duration: Option<i64>,
    key: bool,
}

#[derive(Clone, Debug)]
struct LoadedPart {
    video: Vec<HashPacket>,
    audio: Vec<HashPacket>,
}

struct HashCache<'a> {
    probe: &'a str,
    infos: &'a [PartInfo],
    loaded: HashMap<usize, Arc<LoadedPart>>,
    order: VecDeque<usize>,
    probes: usize,
}

impl<'a> HashCache<'a> {
    fn new(probe: &'a str, infos: &'a [PartInfo]) -> Self {
        Self {
            probe,
            infos,
            loaded: HashMap::new(),
            order: VecDeque::new(),
            probes: 0,
        }
    }

    async fn get(&mut self, info_idx: usize) -> Result<Arc<LoadedPart>, String> {
        if let Some(part) = self.loaded.get(&info_idx) {
            return Ok(Arc::clone(part));
        }
        if self.probes >= MAX_HASH_PROBES {
            return Err("limit_exceeded: 单次检查深入读取分片次数超过上限，保留原样".into());
        }
        let info = self.infos[info_idx].clone();
        let data = Arc::new(load_part_hashes(self.probe, &info).await?);
        self.probes = self.probes.saturating_add(1);
        if self.order.len() >= MAX_CACHE_PARTS {
            if let Some(old) = self.order.pop_front() {
                self.loaded.remove(&old);
            }
        }
        self.order.push_back(info_idx);
        self.loaded.insert(info_idx, Arc::clone(&data));
        Ok(data)
    }
}

async fn load_part_hashes(probe: &str, info: &PartInfo) -> Result<LoadedPart, String> {
    let video_idx = info.video_meta.index;
    let audio_idx = info.audio_meta.index;
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let args = [
        "-f",
        "mpegts",
        "-show_entries",
        DEEP_ENTRIES,
        "-show_data_hash",
        "sha256",
        "-of",
        "compact=p=0",
    ];
    run_probe_stream(
        probe,
        &args,
        &info.path,
        HASH_TIMEOUT,
        (MAX_HASH_BYTES, MAX_HASH_LINES),
        &format!("核对分片 {} 压缩包摘要", info.part),
        |line| {
            let (stream_index, packet) = parse_hash_line(line)?;
            if stream_index == video_idx {
                if video.len() >= MAX_HASH_PACKETS_PER_TRACK {
                    return Err("limit_exceeded: 视频压缩包数量超过上限，保留原样".into());
                }
                video.push(packet);
            } else if stream_index == audio_idx {
                if audio.len() >= MAX_HASH_PACKETS_PER_TRACK {
                    return Err("limit_exceeded: 音频压缩包数量超过上限，保留原样".into());
                }
                audio.push(packet);
            }
            Ok(())
        },
    )
    .await?;
    if video.len() as u64 != info.video.count || audio.len() as u64 != info.audio.count {
        return Err(format!(
            "input_changed: 分片 {} 深入探测压缩包数与初筛不一致，保留原样",
            info.part
        ));
    }
    Ok(LoadedPart { video, audio })
}

fn parse_hash_line(line: &str) -> Result<(u32, HashPacket), String> {
    let mut stream_index: Option<&str> = None;
    let mut dts_raw: Option<&str> = None;
    let mut duration_raw: Option<&str> = None;
    let mut flags: Option<&str> = None;
    let mut hash_raw: Option<&str> = None;
    for segment in line.split('|') {
        let Some((key, value)) = segment.split_once('=') else {
            continue;
        };
        match key.trim() {
            "stream_index" => stream_index = Some(value),
            "dts" => dts_raw = Some(value),
            "duration" => duration_raw = Some(value),
            "flags" => flags = Some(value),
            "data_hash" => hash_raw = Some(value),
            _ => {}
        }
    }
    let stream_index = stream_index
        .ok_or_else(|| "corrupt_probe_output: 压缩包摘要行缺少流序号".to_string())?
        .trim()
        .parse::<u32>()
        .map_err(|_| "corrupt_probe_output: 压缩包流序号无效".to_string())?;
    let hash = hash_raw
        .and_then(decode_sha256)
        .ok_or_else(|| "corrupt_probe_output: 压缩包缺少有效 SHA-256 摘要".to_string())?;
    let flags = flags.unwrap_or("");
    Ok((
        stream_index,
        HashPacket {
            hash,
            dts: parse_optional_i64(dts_raw.unwrap_or(""))?,
            duration: parse_optional_i64(duration_raw.unwrap_or(""))?,
            key: flags.contains('K'),
        },
    ))
}

fn decode_sha256(raw: &str) -> Option<[u8; 32]> {
    let hex = raw
        .trim()
        .rsplit_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(raw)
        .trim();
    if hex.len() != 64 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 纯算法：相邻相同块与边界
// ---------------------------------------------------------------------------

fn same_packet(a: &HashPacket, b: &HashPacket) -> bool {
    a.key == b.key && a.hash == b.hash
}

fn slices_equal(seq: &[HashPacket], a: usize, b: usize, len: usize) -> bool {
    if a.saturating_add(len) > seq.len() || b.saturating_add(len) > seq.len() {
        return false;
    }
    for i in 0..len {
        if !same_packet(&seq[a + i], &seq[b + i]) {
            return false;
        }
    }
    true
}

fn minimal_period(seq: &[HashPacket]) -> usize {
    let n = seq.len();
    if n == 0 {
        return 0;
    }
    let mut pi = vec![0usize; n];
    for i in 1..n {
        let mut j = pi[i - 1];
        while j > 0 && !same_packet(&seq[i], &seq[j]) {
            j = pi[j - 1];
        }
        if same_packet(&seq[i], &seq[j]) {
            j += 1;
        }
        pi[i] = j;
    }
    let period = n - pi[n - 1];
    if n.is_multiple_of(period) {
        period
    } else {
        n
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SquareOutcome {
    Found { b: usize, len: usize },
    None,
    Ambiguous(String),
}

fn find_video_square(video: &[HashPacket], bs: usize, be: usize, max_len: usize) -> SquareOutcome {
    if video.is_empty() || max_len == 0 || bs >= be || be > video.len() {
        return SquareOutcome::None;
    }
    let tol = 2usize;
    let b_max = bs.saturating_add(tol).min(video.len().saturating_sub(1));
    let b_min = bs.saturating_sub(max_len);
    let mut compares = 0usize;
    let mut found: Option<(usize, usize)> = None;

    for b in b_min..=b_max {
        if b == 0 {
            continue;
        }
        let l_min = be.saturating_sub(b.saturating_add(tol)).max(1);
        let l_max = max_len.min(b).min(video.len() - b);
        if l_min > l_max {
            continue;
        }
        for len in l_min..=l_max {
            compares = compares.saturating_add(1);
            if compares > MAX_SQUARE_COMPARES {
                return SquareOutcome::Ambiguous(
                    "search_limit: 相邻匹配搜索超过上限，保留原样".into(),
                );
            }
            if !same_packet(&video[b - len], &video[b]) {
                continue;
            }
            if !same_packet(&video[b - 1], &video[b + len - 1]) {
                continue;
            }
            let mut equal = true;
            for j in 1..len.saturating_sub(1) {
                compares = compares.saturating_add(1);
                if compares > MAX_SQUARE_COMPARES {
                    return SquareOutcome::Ambiguous(
                        "search_limit: 相邻匹配搜索超过上限，保留原样".into(),
                    );
                }
                if !same_packet(&video[b - len + j], &video[b + j]) {
                    equal = false;
                    break;
                }
            }
            if equal {
                if found.is_some() {
                    return SquareOutcome::Ambiguous(
                        "multiple_matches: 视频异常点附近存在多个相邻重复匹配，保留原样".into(),
                    );
                }
                found = Some((b, len));
            }
        }
    }
    match found {
        Some((b, len)) => SquareOutcome::Found { b, len },
        None => SquareOutcome::None,
    }
}

#[derive(Clone, Debug)]
struct Combined {
    infos: Vec<usize>,
    video: Vec<HashPacket>,
    audio: Vec<HashPacket>,
    /// (info_idx, global start, count)
    video_parts: Vec<(usize, usize, usize)>,
    audio_parts: Vec<(usize, usize, usize)>,
}

async fn build_combined(loaded: &[usize], cache: &mut HashCache<'_>) -> Result<Combined, String> {
    let mut infos = loaded.to_vec();
    infos.sort_unstable();
    let mut combined = Combined {
        infos: Vec::with_capacity(infos.len()),
        video: Vec::new(),
        audio: Vec::new(),
        video_parts: Vec::with_capacity(infos.len()),
        audio_parts: Vec::with_capacity(infos.len()),
    };
    for info_idx in infos {
        let data = cache.get(info_idx).await?;
        let video_start = combined.video.len();
        combined.video.extend_from_slice(&data.video);
        combined
            .video_parts
            .push((info_idx, video_start, data.video.len()));
        let audio_start = combined.audio.len();
        combined.audio.extend_from_slice(&data.audio);
        combined
            .audio_parts
            .push((info_idx, audio_start, data.audio.len()));
        combined.infos.push(info_idx);
    }
    Ok(combined)
}

fn next_contiguous_part(infos: &[PartInfo], combined: &Combined, forward: bool) -> Option<usize> {
    let first = *combined.infos.first()?;
    let last = *combined.infos.last()?;
    let target = if forward {
        last.checked_add(1)?
    } else {
        first.checked_sub(1)?
    };
    if target >= infos.len() {
        return None;
    }
    let adjacent = if forward {
        infos[target].part == infos[last].part.checked_add(1)?
    } else {
        infos[first].part == infos[target].part.checked_add(1)?
    };
    adjacent.then_some(target)
}

enum EvalOutcome {
    Match(Hit),
    NeedPrev,
    NeedNext,
    NoMatch,
}

async fn analyze_candidate(
    candidate: &CandidateRef,
    infos: &[PartInfo],
    cache: &mut HashCache<'_>,
) -> Result<Option<Hit>, String> {
    let mut loaded = vec![candidate.info_idx];
    loop {
        let combined = build_combined(&loaded, cache).await?;
        let outcome = evaluate_combined(&combined, infos, candidate)?;
        let forward = matches!(&outcome, EvalOutcome::NeedNext);
        match outcome {
            EvalOutcome::Match(hit) => return Ok(Some(hit)),
            EvalOutcome::NoMatch => return Ok(None),
            EvalOutcome::NeedPrev | EvalOutcome::NeedNext => {
                let Some(target) = next_contiguous_part(infos, &combined, forward) else {
                    return Err("cross_parts: 重复范围触及分片上限或片号不连续，保留原样".into());
                };
                if loaded.len() >= MAX_EVENT_PARTS {
                    return Err(
                        "cross_parts: 重复范围横跨三片及以上，首版不自动裁，保留原样".into(),
                    );
                }
                if loaded.contains(&target) {
                    return Err("cross_parts: 重复范围无法在两片内确认完整边界，保留原样".into());
                }
                loaded.push(target);
                loaded.sort_unstable();
            }
        }
    }
}

#[derive(Clone, Debug)]
struct VideoTiming {
    a_start_us: i64,
    b_start_us: i64,
    d_v_us: i64,
    audio_frame_us: i64,
    align_us: i64,
    dur_tol_us: i64,
}

enum AudioOutcome {
    Found { a: usize, m: usize },
    NeedPrev,
    NeedNext,
    None { want_prev: bool, want_next: bool },
}

/// 仅处理连续写入最后一片的完整尾部重放。没有后锚点，必须由密集时间段
/// 唯一确定重放起点，两轨同时到达文件末尾，且每份逐包相同。
fn terminal_replay(
    combined: &Combined,
    infos: &[PartInfo],
    b: usize,
    max_len: usize,
) -> Option<Hit> {
    let info = &infos[combined.infos[0]];
    let video = &combined.video;
    let audio = &combined.audio;
    let v_step = info
        .video
        .normal_step_us
        .or(info.video.median_duration_us)?;
    let a_step = info
        .audio
        .median_duration_us
        .or(info.audio.normal_step_us)?;
    if !(1..=250_000).contains(&v_step) || !(1..=100_000).contains(&a_step) {
        return None;
    }
    let tail = video.get(b..)?;
    if tail.is_empty() || tail.len() > max_len * 2 || !tail[0].key {
        return None;
    }
    let len = minimal_period(tail);
    let copies = tail.len() / len;
    let a = b.checked_sub(len)?;
    if !(1..=2).contains(&copies)
        || !(MIN_VIDEO_PACKETS..=max_len).contains(&len)
        || a == 0
        || !slices_equal(video, a, b, len)
        || (a >= len && slices_equal(video, a - len, a, len))
    {
        return None;
    }
    let duration = range_duration_us(combined, infos, true, a, b).ok()?;
    if !(500_000..=WINDOW_US).contains(&duration) {
        return None;
    }
    let time = |v, i| packet_start_content_us(combined, infos, &[0], v, i);
    let start = time(true, a)?;
    let last = time(true, b - 1)?;
    // 第一份必须正常推进。额外副本的总时间跨度不得超过一份的四分之一。
    if last
        .checked_sub(start)?
        .checked_add(v_step)?
        .abs_diff(duration)
        > 2 * v_step as u64
        || video[a..b].windows(2).any(|w| w[0].dts >= w[1].dts)
        || time(true, video.len() - 1)?.abs_diff(last) > duration as u64 / 4
    {
        return None;
    }

    // 由第一份视频时长缩小音频搜索范围。TS 的同一 PES 内可能按采样重建
    // 局部时间，检查整个重复区的界限，而非要求每个 AAC 间隔都密集。
    let tolerance = (v_step + 2 * a_step).clamp(50_000, 150_000);
    let min = MIN_AUDIO_PACKETS.max(((duration - tolerance) / a_step) as usize);
    let max = window_packets_limit(Some(a_step)).min(((duration + tolerance) / a_step) as usize);
    let mut matched = None;
    for n in min..=max {
        let Some(first) = audio.len().checked_sub(n * (copies + 1)) else {
            break;
        };
        let second = first + n;
        if first == 0
            || !(0..copies).all(|i| slices_equal(audio, first, second + i * n, n))
            || minimal_period(&audio[first..second]) != n
            || (first >= n && slices_equal(audio, first - n, first, n))
            || time(false, first)?.abs_diff(start) > tolerance as u64
            || time(false, second - 1)?.abs_diff(last) > tolerance as u64
            || audio[first..second]
                .windows(2)
                .any(|w| w[0].dts >= w[1].dts)
            || !(second..audio.len())
                .all(|i| time(false, i).is_some_and(|ts| ts.abs_diff(last) <= duration as u64 / 4))
        {
            continue;
        }
        if matched.replace((first, second, audio.len())).is_some() {
            return None;
        }
    }
    validate_video_codec_for_range(combined, infos, a, video.len()).ok()?;
    let audio_range = matched?;
    validate_audio_codec_for_range(combined, infos, audio_range.0, audio.len()).ok()?;
    let mut hit = make_hit(
        combined,
        infos,
        &[0],
        (a, b, video.len()),
        audio_range,
        duration,
        v_step,
        a_step,
    )
    .ok()?;
    let retained_end = last
        .checked_add(v_step)?
        .min(time(false, audio_range.1 - 1)?.checked_add(a_step)?);
    hit.terminal = Some(TerminalReplay {
        copies: copies as u8,
        retained_ms: retained_end / 1000,
    });
    if !hit.valid_terminal_layout() {
        return None;
    }
    Some(hit)
}

fn evaluate_combined(
    combined: &Combined,
    infos: &[PartInfo],
    candidate: &CandidateRef,
) -> Result<EvalOutcome, String> {
    let (_, seg_start, _) = combined
        .video_parts
        .iter()
        .find(|(info_idx, _, _)| *info_idx == candidate.info_idx)
        .copied()
        .ok_or_else(|| "corrupt_range: 无法定位异常所在分片".to_string())?;
    let bs = seg_start.saturating_add(candidate.anomaly.start as usize);
    let be = seg_start.saturating_add(candidate.anomaly.end as usize);
    let current = &infos[candidate.info_idx];
    let max_len = window_packets_limit(
        current
            .video
            .normal_step_us
            .or(current.video.median_duration_us),
    );
    let video_len = combined.video.len();

    if combined.infos.len() == 1
        && candidate.info_idx + 1 == infos.len()
        && candidate.anomaly.kind == AnomalyKind::Dense
        && be == video_len
    {
        if let Some(hit) = terminal_replay(combined, infos, bs.saturating_add(1), max_len) {
            return Ok(EvalOutcome::Match(hit));
        }
    }

    let (b, len) = match find_video_square(&combined.video, bs, be, max_len) {
        SquareOutcome::Found { b, len } => (b, len),
        SquareOutcome::Ambiguous(reason) => return Err(reason),
        SquareOutcome::None => {
            let prev_possible = combined.infos[0] > 0 && bs < max_len.saturating_add(4);
            let next_possible = next_contiguous_part(infos, combined, true).is_some()
                && video_len.saturating_sub(bs) < max_len.saturating_add(4);
            if combined.infos.len() >= MAX_EVENT_PARTS && (prev_possible || next_possible) {
                return Err(
                    "cross_parts: 可疑范围可能跨越三片及以上，首版不自动裁，保留原样".into(),
                );
            }
            if prev_possible && next_possible {
                return if bs.saturating_mul(2) <= video_len {
                    Ok(EvalOutcome::NeedPrev)
                } else {
                    Ok(EvalOutcome::NeedNext)
                };
            }
            if prev_possible {
                return Ok(EvalOutcome::NeedPrev);
            }
            if next_possible {
                return Ok(EvalOutcome::NeedNext);
            }
            return Ok(EvalOutcome::NoMatch);
        }
    };

    if len < MIN_VIDEO_PACKETS {
        return Err("insufficient_match: 视频相邻重复包数不足，保留原样".into());
    }
    let a = b - len;
    let end = b + len;
    if minimal_period(&combined.video[a..b]) < len {
        return Err(
            "periodic_or_silence: 视频重复块为周期或静止序列，无法唯一定位，保留原样".into(),
        );
    }

    if a == 0 && combined.infos[0] > 0 {
        if combined.infos.len() >= MAX_EVENT_PARTS {
            return Err("cross_parts: 第一份起点触及两片上限，无法确认完整边界，保留原样".into());
        }
        return Ok(EvalOutcome::NeedPrev);
    }
    if end == video_len {
        if next_contiguous_part(infos, combined, true).is_some() {
            if combined.infos.len() >= MAX_EVENT_PARTS {
                return Err(
                    "cross_parts: 第二份终点触及两片上限，无法确认后续内容，保留原样".into(),
                );
            }
            return Ok(EvalOutcome::NeedNext);
        }
        return Err("no_new_content: 视频第二份之后缺少新内容，保留原样".into());
    }
    if end > video_len {
        return Err("corrupt_range: 视频重复范围越界，保留原样".into());
    }
    if a >= len && slices_equal(&combined.video, a - len, a, len) {
        return Err(
            "multiple_matches: 视频第一份之前还存在相同副本，无法唯一定位，保留原样".into(),
        );
    }
    if end + len <= video_len && slices_equal(&combined.video, end, b, len) {
        return Err(
            "multiple_matches: 视频第二份之后还存在相同副本，无法唯一定位，保留原样".into(),
        );
    }

    // 第一份内不得混入其它时间异常；否则其正常时长不可靠。
    for (info_idx, part_start, part_count) in &combined.video_parts {
        let part_end = part_start.saturating_add(*part_count);
        let overlap_start = a.max(*part_start);
        let overlap_end = b.min(part_end);
        if overlap_start >= overlap_end {
            continue;
        }
        let local_start = (overlap_start - *part_start) as u64;
        let local_end = (overlap_end - *part_start) as u64;
        if infos[*info_idx].anomalies.iter().any(|anomaly| {
            // 密集段记录的是第一个异常间隔的左端点。它可以恰为 A 最后一包。
            let first_affected = anomaly
                .start
                .saturating_add(u64::from(matches!(anomaly.kind, AnomalyKind::Dense)));
            first_affected < local_end && local_start < anomaly.end
        }) {
            return Err("unstable_first_copy: 第一份视频范围内存在时间异常，保留原样".into());
        }
    }

    validate_video_codec_for_range(combined, infos, a, end)?;

    let offsets = part_offsets_us(combined, infos)?;
    let a_start_us = packet_start_content_us(combined, infos, &offsets, true, a)
        .ok_or_else(|| "missing_timestamp: 第一份视频缺少起始时间戳，保留原样".to_string())?;
    let b_start_us = packet_start_content_us(combined, infos, &offsets, true, b)
        .ok_or_else(|| "missing_timestamp: 第二份视频缺少起始时间戳，保留原样".to_string())?;
    let d_v_us = range_duration_us(combined, infos, true, a, b)?;

    let video_frame_us = current
        .video
        .normal_step_us
        .or(current.video.median_duration_us)
        .filter(|v| *v > 0)
        .unwrap_or_else(|| (d_v_us / len.max(1) as i64).max(1));
    let audio_frame_us = combined
        .infos
        .iter()
        .filter_map(|info_idx| {
            let audio = &infos[*info_idx].audio;
            audio.median_duration_us.or(audio.normal_step_us)
        })
        .find(|v| *v > 0)
        .ok_or_else(|| "audio_frame_unknown: 无法确定实际音频帧长，保留原样".to_string())?;
    if d_v_us > WINDOW_US.saturating_add(video_frame_us) {
        return Err("range_limit: 视频重复范围超过 15 秒窗口，无法确认完整边界，保留原样".into());
    }
    let align_us = 500_000i64
        .max(video_frame_us.saturating_mul(4))
        .max(audio_frame_us.saturating_mul(4))
        .min(2_000_000);
    let dur_tol_us = 50_000i64
        .max(video_frame_us.saturating_add(audio_frame_us.saturating_mul(2)))
        .min(align_us);

    let timing = VideoTiming {
        a_start_us,
        b_start_us,
        d_v_us,
        audio_frame_us,
        align_us,
        dur_tol_us,
    };

    match find_audio_match(combined, infos, &offsets, &timing)? {
        AudioOutcome::Found { a: a_a, m } => {
            let a_b_start = a_a + m;
            let a_end = a_b_start + m;
            validate_audio_codec_for_range(combined, infos, a_a, a_end)?;
            if a_a == 0 && combined.infos[0] > 0 {
                if combined.infos.len() >= MAX_EVENT_PARTS {
                    return Err(
                        "cross_parts: 音频第一份起点触及两片上限，无法确认完整边界，保留原样"
                            .into(),
                    );
                }
                return Ok(EvalOutcome::NeedPrev);
            }
            if a_end == combined.audio.len() {
                if next_contiguous_part(infos, combined, true).is_some() {
                    if combined.infos.len() >= MAX_EVENT_PARTS {
                        return Err(
                            "cross_parts: 音频第二份终点触及两片上限，无法确认后续内容，保留原样"
                                .into(),
                        );
                    }
                    return Ok(EvalOutcome::NeedNext);
                }
                return Err("no_new_content: 音频第二份之后缺少新内容，保留原样".into());
            }
            if a_end > combined.audio.len() {
                return Err("corrupt_range: 音频重复范围越界，保留原样".into());
            }
            if a_a >= m && slices_equal(&combined.audio, a_a - m, a_a, m) {
                return Err(
                    "multiple_matches: 音频第一份之前还存在相同副本，无法唯一定位，保留原样".into(),
                );
            }
            if a_end + m <= combined.audio.len()
                && slices_equal(&combined.audio, a_end, a_b_start, m)
            {
                return Err(
                    "multiple_matches: 音频第二份之后还存在相同副本，无法唯一定位，保留原样".into(),
                );
            }
            let hit = make_hit(
                combined,
                infos,
                &offsets,
                (a, b, end),
                (a_a, a_b_start, a_end),
                d_v_us,
                video_frame_us,
                audio_frame_us,
            )?;
            Ok(EvalOutcome::Match(hit))
        }
        AudioOutcome::NeedPrev => {
            if combined.infos.len() >= MAX_EVENT_PARTS {
                return Err("cross_parts: 音频第一份起点需要第三片核对，保留原样".into());
            }
            Ok(EvalOutcome::NeedPrev)
        }
        AudioOutcome::NeedNext => {
            if combined.infos.len() >= MAX_EVENT_PARTS {
                return Err("cross_parts: 音频第二份终点需要第三片核对，保留原样".into());
            }
            Ok(EvalOutcome::NeedNext)
        }
        AudioOutcome::None {
            want_prev,
            want_next,
        } => {
            if want_prev && next_contiguous_part(infos, combined, false).is_some() {
                if combined.infos.len() >= MAX_EVENT_PARTS {
                    return Err("cross_parts: 音频匹配可能跨越三片及以上，保留原样".into());
                }
                return Ok(EvalOutcome::NeedPrev);
            }
            if want_next && next_contiguous_part(infos, combined, true).is_some() {
                if combined.infos.len() >= MAX_EVENT_PARTS {
                    return Err("cross_parts: 音频匹配可能跨越三片及以上，保留原样".into());
                }
                return Ok(EvalOutcome::NeedNext);
            }
            Err(
                "audio_not_duplicated: 仅视频存在时间异常和完整重复，音频时长或连续重放未对应，保留原样"
                    .into(),
            )
        }
    }
}

fn window_packets_limit(frame_us: Option<i64>) -> usize {
    let Some(frame_us) = frame_us.filter(|v| *v > 0) else {
        return MAX_WINDOW_PACKETS;
    };
    let count = round_div(WINDOW_US as i128, frame_us as i128)
        .max(1)
        .min(MAX_WINDOW_PACKETS as i128) as usize;
    count
        .saturating_add(WINDOW_SLACK_PACKETS)
        .clamp(MIN_VIDEO_PACKETS, MAX_WINDOW_PACKETS)
}

fn part_offsets_us(combined: &Combined, infos: &[PartInfo]) -> Result<Vec<i64>, String> {
    let mut offsets = Vec::with_capacity(combined.infos.len());
    let mut acc = 0i64;
    for info_idx in &combined.infos {
        offsets.push(acc);
        let duration = infos[*info_idx].duration_us;
        if duration <= 0 {
            return Err(
                "corrupt_timestamp: 相邻分片缺少有效时长，无法换算累计位置，保留原样".into(),
            );
        }
        acc = acc
            .checked_add(duration)
            .ok_or_else(|| "corrupt_timestamp: 分片累计时长溢出，保留原样".to_string())?;
    }
    Ok(offsets)
}

fn locate_global(
    combined: &Combined,
    is_video: bool,
    global: usize,
) -> Option<(usize, usize, &HashPacket, &[HashPacket])> {
    let (parts, seq) = if is_video {
        (&combined.video_parts, &combined.video)
    } else {
        (&combined.audio_parts, &combined.audio)
    };
    for (info_idx, start, count) in parts {
        let end = start.saturating_add(*count);
        if global >= *start && global < end {
            return Some((*info_idx, *start, &seq[global], seq.as_slice()));
        }
    }
    None
}

fn packet_start_content_us(
    combined: &Combined,
    infos: &[PartInfo],
    offsets: &[i64],
    is_video: bool,
    global: usize,
) -> Option<i64> {
    let (info_idx, _, packet, _) = locate_global(combined, is_video, global)?;
    let dts = packet.dts?;
    let info = &infos[info_idx];
    let (num, den) = if is_video {
        (info.video_meta.tb_num, info.video_meta.tb_den)
    } else {
        (info.audio_meta.tb_num, info.audio_meta.tb_den)
    };
    let abs_us = ticks_to_us_lossy(dts, num, den)?;
    let pos = combined.infos.iter().position(|idx| *idx == info_idx)?;
    let offset = *offsets.get(pos)?;
    let rel = abs_us.checked_sub(info.origin_us)?;
    offset.checked_add(rel)
}

fn packet_duration_us_at(
    combined: &Combined,
    infos: &[PartInfo],
    is_video: bool,
    global: usize,
) -> Option<i64> {
    let (info_idx, _, packet, _) = locate_global(combined, is_video, global)?;
    let info = &infos[info_idx];
    if let Some(duration) = packet.duration.filter(|d| *d > 0) {
        let (num, den) = if is_video {
            (info.video_meta.tb_num, info.video_meta.tb_den)
        } else {
            (info.audio_meta.tb_num, info.audio_meta.tb_den)
        };
        return ticks_to_us_lossy(duration, num, den).filter(|v| *v > 0);
    }
    if is_video {
        info.video
            .normal_step_us
            .or(info.video.median_duration_us)
            .filter(|v| *v > 0)
    } else {
        info.audio
            .median_duration_us
            .or(info.audio.normal_step_us)
            .filter(|v| *v > 0)
    }
}

fn range_duration_us(
    combined: &Combined,
    infos: &[PartInfo],
    is_video: bool,
    start: usize,
    end: usize,
) -> Result<i64, String> {
    if start >= end {
        return Err("invalid_range: 重复包范围为空，保留原样".into());
    }
    let (parts, seq) = if is_video {
        (&combined.video_parts, &combined.video)
    } else {
        (&combined.audio_parts, &combined.audio)
    };
    let mut total: i128 = 0;
    for (info_idx, seg_start, seg_count) in parts {
        let seg_end = seg_start.saturating_add(*seg_count);
        let ps = start.max(*seg_start);
        let pe = end.min(seg_end);
        if ps >= pe {
            continue;
        }
        let info = &infos[*info_idx];
        let (num, den, fallback_us) = if is_video {
            (
                info.video_meta.tb_num,
                info.video_meta.tb_den,
                info.video.normal_step_us.or(info.video.median_duration_us),
            )
        } else {
            (
                info.audio_meta.tb_num,
                info.audio_meta.tb_den,
                info.audio.median_duration_us.or(info.audio.normal_step_us),
            )
        };
        if num <= 0 || den <= 0 {
            return Err(format!(
                "invalid_stream: 分片 {} 时基无效，保留原样",
                info.part
            ));
        }
        let mut ticks_sum: i128 = 0;
        let mut fallback_sum: i128 = 0;
        for packet in &seq[ps..pe] {
            match packet.duration.filter(|d| *d > 0) {
                Some(duration) => ticks_sum += duration as i128,
                None => {
                    let fallback = fallback_us.filter(|v| *v > 0).ok_or_else(|| {
                        format!(
                            "missing_packet_duration: 分片 {} 缺少{}帧实际时长，保留原样",
                            info.part,
                            if is_video { "视频" } else { "音频" }
                        )
                    })?;
                    fallback_sum += fallback as i128;
                }
            }
        }
        if ticks_sum > 0 {
            let us = round_div(ticks_sum * 1_000_000i128 * num as i128, den as i128);
            total = total
                .checked_add(us)
                .ok_or_else(|| "corrupt_timestamp: 重复时长溢出".to_string())?;
        }
        total = total
            .checked_add(fallback_sum)
            .ok_or_else(|| "corrupt_timestamp: 重复时长溢出".to_string())?;
    }
    if total <= 0 {
        return Err("missing_packet_duration: 无法确定重复范围时长，保留原样".into());
    }
    i64::try_from(total).map_err(|_| "corrupt_timestamp: 重复时长溢出".into())
}

fn find_audio_match(
    combined: &Combined,
    infos: &[PartInfo],
    offsets: &[i64],
    timing: &VideoTiming,
) -> Result<AudioOutcome, String> {
    let audio = &combined.audio;
    let audio_len = audio.len();
    if audio_len == 0 || timing.audio_frame_us <= 0 || timing.d_v_us <= 0 {
        return Err("audio_frame_unknown: 无法确定音频帧长或视频重复时长，保留原样".into());
    }
    let max_audio_len = window_packets_limit(Some(timing.audio_frame_us));
    let m_est = round_div(timing.d_v_us as i128, timing.audio_frame_us as i128)
        .clamp(1, max_audio_len as i128) as usize;
    let tol_m = round_div(
        timing.dur_tol_us as i128 + timing.audio_frame_us as i128 - 1,
        timing.audio_frame_us as i128,
    )
    .clamp(2, 64) as usize
        + 2;
    let m_min = m_est.saturating_sub(tol_m).max(1);
    let m_max = m_est.saturating_add(tol_m).min(max_audio_len);
    if m_min > m_max {
        return Err("range_limit: 音频重复长度超出窗口上限，保留原样".into());
    }

    let window_start = timing.a_start_us.saturating_sub(timing.align_us);
    let window_end = timing.a_start_us.saturating_add(timing.align_us);
    let mut candidates: Vec<usize> = Vec::new();
    for idx in 0..audio_len {
        let Some(start_us) = packet_start_content_us(combined, infos, offsets, false, idx) else {
            continue;
        };
        if start_us >= window_start && start_us <= window_end {
            candidates.push(idx);
            if candidates.len() > 256 {
                return Err("multiple_matches: 音频起点候选过多，无法唯一定位，保留原样".into());
            }
        }
    }

    let want_prev = combined.infos[0] > 0
        && timing.a_start_us <= timing.align_us.saturating_add(timing.audio_frame_us);
    let want_next = next_contiguous_part(infos, combined, true).is_some()
        && candidates.iter().any(|&idx| {
            idx < audio_len && idx.saturating_add(2usize.saturating_mul(m_max)) > audio_len
        });

    let mut matched: Option<(usize, usize)> = None;
    for &start in &candidates {
        let max_by_room = (audio_len.saturating_sub(start)) / 2;
        let upper = m_max.min(max_by_room);
        if m_min > upper {
            continue;
        }
        for m in m_min..=upper {
            if m < MIN_AUDIO_PACKETS {
                continue;
            }
            if !same_packet(&audio[start], &audio[start + m]) {
                continue;
            }
            if !same_packet(&audio[start + m - 1], &audio[start + 2 * m - 1]) {
                continue;
            }
            let mut equal = true;
            for j in 1..m.saturating_sub(1) {
                if !same_packet(&audio[start + j], &audio[start + m + j]) {
                    equal = false;
                    break;
                }
            }
            if !equal {
                continue;
            }
            let audio_duration = range_duration_us(combined, infos, false, start, start + m)?;
            if (audio_duration - timing.d_v_us).abs() > timing.dur_tol_us {
                continue;
            }
            let Some(audio_a_start) =
                packet_start_content_us(combined, infos, offsets, false, start)
            else {
                continue;
            };
            if (audio_a_start - timing.a_start_us).abs() > timing.align_us {
                continue;
            }
            let Some(audio_b_start) =
                packet_start_content_us(combined, infos, offsets, false, start + m)
            else {
                continue;
            };
            // 音频有可能保留了第一次的原始时间，也可能被挤在第二次的入口处。
            if audio_b_start.abs_diff(timing.b_start_us) > timing.align_us as u64
                && audio_b_start.abs_diff(timing.a_start_us) > timing.align_us as u64
            {
                continue;
            }
            if minimal_period(&audio[start..start + m]) < m {
                return Err(
                    "periodic_or_silence: 音频重复块为周期或静音序列，无法唯一定位，保留原样"
                        .into(),
                );
            }
            if start >= m && slices_equal(audio, start - m, start, m) {
                return Err(
                    "multiple_matches: 音频第一份之前还存在相同副本，无法唯一定位，保留原样".into(),
                );
            }
            if start + 3 * m <= audio_len && slices_equal(audio, start + m, start + 2 * m, m) {
                return Err(
                    "multiple_matches: 音频第二份之后还存在相同副本，无法唯一定位，保留原样".into(),
                );
            }
            if matched.is_some() {
                return Err(
                    "multiple_matches: 音频存在多个相邻重复匹配，无法唯一定位，保留原样".into(),
                );
            }
            matched = Some((start, m));
        }
    }

    match matched {
        Some((a, m)) => {
            let end = a + 2 * m;
            if a == 0 && combined.infos[0] > 0 {
                Ok(AudioOutcome::NeedPrev)
            } else if end == audio_len {
                if next_contiguous_part(infos, combined, true).is_some() {
                    Ok(AudioOutcome::NeedNext)
                } else {
                    Err("no_new_content: 音频第二份之后缺少新内容，保留原样".into())
                }
            } else {
                Ok(AudioOutcome::Found { a, m })
            }
        }
        None => Ok(AudioOutcome::None {
            want_prev,
            want_next,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_hit(
    combined: &Combined,
    infos: &[PartInfo],
    offsets: &[i64],
    video_ranges: (usize, usize, usize),
    audio_ranges: (usize, usize, usize),
    d_v_us: i64,
    video_frame_us: i64,
    audio_frame_us: i64,
) -> Result<Hit, String> {
    let (v_a, v_b, v_end) = video_ranges;
    let (a_a, a_b_start, a_end) = audio_ranges;

    let mut spans = Vec::new();
    if combined.infos.len() != combined.video_parts.len()
        || combined.infos.len() != combined.audio_parts.len()
    {
        return Err("corrupt_range: 分片映射不一致，保留原样".into());
    }
    for i in 0..combined.infos.len() {
        let (info_idx, v_start, v_count) = combined.video_parts[i];
        let (_, a_start, a_count) = combined.audio_parts[i];
        if combined.infos[i] != info_idx {
            return Err("corrupt_range: 分片映射顺序不一致，保留原样".into());
        }
        for (first, vr, ar) in [
            (true, (v_a, v_b), (a_a, a_b_start)),
            (false, (v_b, v_end), (a_b_start, a_end)),
        ] {
            let (vs, ve) = split_local_range(vr, v_start, v_count);
            let (as_, ae) = split_local_range(ar, a_start, a_count);
            if ve > vs || ae > as_ {
                spans.push(Span {
                    part: infos[info_idx].part,
                    video: [vs as u64, ve as u64],
                    audio: [as_ as u64, ae as u64],
                    first,
                });
            }
        }
    }

    let a_audio_part = locate_global(combined, false, a_a)
        .map(|(info_idx, _, _, _)| info_idx)
        .ok_or_else(|| "corrupt_range: 无法定位音频第一份".to_string())?;
    let audio_rate = infos[a_audio_part].audio_meta.sample_rate;
    if audio_rate == 0 {
        return Err("invalid_stream: 音频采样率无效，保留原样".into());
    }
    let audio_samples = audio_samples_per_frame(combined, infos, (a_a, a_b_start), audio_rate)?;
    if audio_samples == 0 {
        return Err("audio_frame_unknown: 无法确定实际音频帧采样数".into());
    }

    let mut first_pos = combined.infos.len();
    for i in 0..combined.infos.len() {
        let (_, vs, vc) = combined.video_parts[i];
        let (_, as_, ac) = combined.audio_parts[i];
        if ranges_overlap((v_a, v_b), (vs, vs.saturating_add(vc)))
            || ranges_overlap((a_a, a_b_start), (as_, as_.saturating_add(ac)))
        {
            first_pos = i;
            break;
        }
    }
    if first_pos == combined.infos.len() {
        return Err("corrupt_range: 无法定位重复起点所在分片，保留原样".into());
    }
    let base_offset = *offsets
        .get(first_pos)
        .ok_or_else(|| "corrupt_range: 分片累计偏移缺失".to_string())?;

    let mut starts: Vec<i64> = Vec::new();
    if let Some(us) = packet_start_content_us(combined, infos, offsets, true, v_a) {
        starts.push(us.saturating_sub(base_offset));
    }
    if let Some(us) = packet_start_content_us(combined, infos, offsets, false, a_a) {
        starts.push(us.saturating_sub(base_offset));
    }
    let start_rel_us = starts.into_iter().min().unwrap_or(0).max(0);
    let a_end_rel_us = start_rel_us.saturating_add(d_v_us);

    let mut ends: Vec<i64> = Vec::new();
    if let (Some(start_us), Some(duration_us)) = (
        packet_start_content_us(combined, infos, offsets, true, v_end - 1),
        packet_duration_us_at(combined, infos, true, v_end - 1),
    ) {
        ends.push(
            start_us
                .saturating_add(duration_us)
                .saturating_sub(base_offset),
        );
    }
    if let (Some(start_us), Some(duration_us)) = (
        packet_start_content_us(combined, infos, offsets, false, a_end - 1),
        packet_duration_us_at(combined, infos, false, a_end - 1),
    ) {
        ends.push(
            start_us
                .saturating_add(duration_us)
                .saturating_sub(base_offset),
        );
    }
    let frame_slack = video_frame_us
        .max(audio_frame_us)
        .saturating_add(20_000)
        .max(50_000);
    let end_rel_us = if let Some(ts_end) = ends.into_iter().max() {
        if ts_end >= a_end_rel_us.saturating_sub(frame_slack) {
            ts_end.max(a_end_rel_us)
        } else {
            // 第二份时间明显退回到第一份结束前：无法给出单一可靠终点，保守覆盖两遍内容时长。
            a_end_rel_us.saturating_add(d_v_us)
        }
    } else {
        // 缺少可用时间戳时保守覆盖第一份和第二份的完整内容时长。
        a_end_rel_us.saturating_add(d_v_us)
    };

    let start_ms = (start_rel_us.max(0) / 1000).max(0);
    let end_ms = end_rel_us
        .saturating_add(999)
        .max(start_rel_us)
        .div_euclid(1000)
        .max(start_ms);

    Ok(Hit {
        spans,
        start_ms,
        end_ms,
        audio_rate,
        audio_samples,
        terminal: None,
    })
}

fn split_local_range(range: (usize, usize), seg_start: usize, seg_count: usize) -> (usize, usize) {
    let seg_end = seg_start.saturating_add(seg_count);
    if range.1 <= seg_start {
        (0, 0)
    } else if range.0 >= seg_end {
        (seg_count, seg_count)
    } else {
        let start = range.0.max(seg_start) - seg_start;
        let end = range.1.min(seg_end) - seg_start;
        let start = start.min(seg_count);
        let end = end.min(seg_count).max(start);
        (start, end)
    }
}

fn ranges_overlap(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fn audio_samples_per_frame(
    combined: &Combined,
    infos: &[PartInfo],
    range: (usize, usize),
    sample_rate: u32,
) -> Result<u32, String> {
    let mut samples: Vec<u32> = Vec::new();
    for (info_idx, seg_start, seg_count) in &combined.audio_parts {
        let seg_end = seg_start.saturating_add(*seg_count);
        let ps = range.0.max(*seg_start);
        let pe = range.1.min(seg_end);
        if ps >= pe {
            continue;
        }
        let info = &infos[*info_idx];
        if info.audio_meta.sample_rate != sample_rate {
            return Err("codec_mismatch: 相邻分片音频采样率不一致，保留原样".into());
        }
        let num = info.audio_meta.tb_num;
        let den = info.audio_meta.tb_den;
        if num <= 0 || den <= 0 {
            continue;
        }
        for packet in &combined.audio[ps..pe] {
            if let Some(duration) = packet.duration.filter(|d| *d > 0) {
                let value = round_div(
                    duration as i128 * num as i128 * sample_rate as i128,
                    den as i128,
                );
                if value > 0 && value <= u32::MAX as i128 {
                    samples.push(value as u32);
                }
            }
        }
    }
    if !samples.is_empty() {
        samples.sort_unstable();
        return Ok(samples[samples.len() / 2]);
    }
    let frames = range.1.saturating_sub(range.0);
    if frames == 0 {
        return Ok(0);
    }
    let duration_us = range_duration_us(combined, infos, false, range.0, range.1)?;
    let estimated = round_div(
        duration_us as i128 * sample_rate as i128,
        1_000_000i128 * frames as i128,
    );
    Ok(estimated.clamp(0, u32::MAX as i128) as u32)
}

fn ts_wrap_ticks(meta: &StreamMeta) -> i64 {
    if meta.tb_num <= 0 || meta.tb_den <= 0 {
        return 0;
    }
    let ticks = round_div(
        (1i128 << 33) * meta.tb_den as i128,
        90_000i128 * meta.tb_num as i128,
    );
    i64::try_from(ticks).unwrap_or(TS_WRAP_TICKS).max(1)
}

fn normalized_track_end_ticks(track: &TrackSummary, meta: &StreamMeta) -> Option<i64> {
    let first = track.first_dts?;
    let mut end = track_end_ticks(track)?;
    if end < first {
        let wrap = ts_wrap_ticks(meta);
        for _ in 0..4 {
            if end >= first {
                break;
            }
            end = end.saturating_add(wrap);
        }
    }
    Some(end)
}

fn video_params_equal(a: &StreamMeta, b: &StreamMeta) -> bool {
    a.codec == b.codec
        && a.profile == b.profile
        && a.width == b.width
        && a.height == b.height
        && a.pix_fmt == b.pix_fmt
}

fn audio_params_equal(a: &StreamMeta, b: &StreamMeta) -> bool {
    a.codec == b.codec
        && a.profile == b.profile
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.channel_layout == b.channel_layout
}

fn validate_video_codec_for_range(
    combined: &Combined,
    infos: &[PartInfo],
    start: usize,
    end: usize,
) -> Result<(), String> {
    let mut base: Option<&StreamMeta> = None;
    for (info_idx, seg_start, seg_count) in &combined.video_parts {
        let seg_end = seg_start.saturating_add(*seg_count);
        if !ranges_overlap((start, end), (*seg_start, seg_end)) {
            continue;
        }
        let meta = &infos[*info_idx].video_meta;
        if let Some(base) = base {
            if !video_params_equal(base, meta) {
                return Err("codec_mismatch: 相邻分片视频编码参数不一致，保留原样".into());
            }
        } else {
            base = Some(meta);
        }
    }
    Ok(())
}

fn validate_audio_codec_for_range(
    combined: &Combined,
    infos: &[PartInfo],
    start: usize,
    end: usize,
) -> Result<(), String> {
    let mut base: Option<&StreamMeta> = None;
    for (info_idx, seg_start, seg_count) in &combined.audio_parts {
        let seg_end = seg_start.saturating_add(*seg_count);
        if !ranges_overlap((start, end), (*seg_start, seg_end)) {
            continue;
        }
        let meta = &infos[*info_idx].audio_meta;
        if let Some(base) = base {
            if !audio_params_equal(base, meta) {
                return Err("codec_mismatch: 相邻分片音频编码参数不一致，保留原样".into());
            }
        } else {
            base = Some(meta);
        }
    }
    Ok(())
}

fn spans_conflict(a: &[Span], b: &[Span]) -> bool {
    for left in a {
        for right in b {
            if left.part != right.part {
                continue;
            }
            let video_overlap = left.video[0] < right.video[1] && right.video[0] < left.video[1];
            let audio_overlap = left.audio[0] < right.audio[1] && right.audio[0] < left.audio[1];
            if video_overlap || audio_overlap {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
#[path = "internal_scan_tests.rs"]
mod tests;
