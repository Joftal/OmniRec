//! 295 §5（尤其 §5.4）在线跨系统音画衔接验证。
//!
//! 旧段与试录段都还在增长：每次只读取两边最新的完整 MPEG-TS 包边界，
//! 用有界临时副本过滤掉未完成的首尾 PES，再交给 FFmpeg 解码完整短窗口。
//! 音频/Fourier 锚点定位、连续对齐、画面动态与唯一性复核复用 277
//! `cross_clip::detect` 的双轨比对；另外要求新段画面与声音都已实质超过
//! 旧段最新有效进度。成功时返回 `Proof`，提交前用 `still_valid` 极快速
//! 复核文件身份、旧片段是否轮转以及旧最新时间戳是否仍在已证明的余量内。

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::{
    cross_clip::detect::{compare_windows, WindowVerdict, VIDEO_FILTER, WINDOW_MS},
    process, segment,
};

/// 旧段最多读入的媒体时长（含片头 GOP 余量）；解码后再裁到最近 15 秒。
const TARGET_OLD_MS: i64 = 20_000;
const OLD_VIDEO_FRAMES: &str = "330";
const OLD_AUDIO_SECS: &str = "32";
/// 新段只需要开头 15 秒。
const NEW_VIDEO_FRAMES: &str = "160";
const NEW_AUDIO_SECS: &str = "16";

const TS_PACKET: u64 = 188;
const MAX_PARTS: usize = 8;
const INITIAL_SLICE_BYTES: u64 = 1024 * 1024;
const MAX_SLICE_BYTES: u64 = 48 * 1024 * 1024;
const MAX_RAW_AUDIO_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RAW_VIDEO_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_SCAN_BYTES: u64 = 4 * 1024 * 1024;

const AUDIO_BYTES_PER_MS: usize = 16;
const VIDEO_BYTES_PER_FRAME: usize = 32 * 18;

const PTS_TICKS_PER_SEC: i64 = 90_000;
const PTS_BACK_TOLERANCE_TICKS: i64 = 2 * PTS_TICKS_PER_SEC;
const PTS_FORWARD_GAP_TICKS: i64 = 5 * PTS_TICKS_PER_SEC;
const MAX_PTS_DELTA_TICKS: i64 = 6 * 3600 * PTS_TICKS_PER_SEC;

/// 新段两轨都要比旧段最新有效进度至少领先这么多毫秒。
const MIN_ADVANCE_MS: i64 = 350;
/// 提交前复查旧段新增长时，为帧/音频尾部取整和包边界预留的安全量。
const COMMIT_GUARD_MS: i64 = 200;

const DEFAULT_POLL_MS: u64 = 120;
const SHORT_POLL_MS: u64 = 80;

static WORK_SEQ: AtomicU64 = AtomicU64::new(0);

/// 只在音画可对齐、实测领先量不足时报告落后。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Lagging,
    Temporary,
    Unsafe,
}

#[derive(Clone, Debug)]
struct AttemptError {
    kind: Failure,
    wait: Duration,
}

impl AttemptError {
    fn temp(ms: u64) -> Self {
        Self {
            kind: Failure::Temporary,
            wait: Duration::from_millis(ms.max(SHORT_POLL_MS)),
        }
    }

    fn hard() -> Self {
        Self {
            kind: Failure::Unsafe,
            wait: Duration::ZERO,
        }
    }
}

type Attempt<T> = Result<T, AttemptError>;

/// 已证明的在线衔接。提交前调用 [`Proof::still_valid`] 做最后快速复查。
pub(super) struct Proof {
    pub(super) overlap_ms: i64,
    old_base: PathBuf,
    old_max_index: u32,
    /// 按片号升序（旧→新）；最后一项是证明时的旧段最新片。
    old_parts: Vec<PartSnapshot>,
    /// 参与新段开头的片，按片号升序；新段允许继续追加或后续分片。
    new_parts: Vec<PartSnapshot>,
    baseline_video_pts: i64,
    baseline_audio_pts: i64,
    video_lead_ms: i64,
    audio_lead_ms: i64,
}

impl Proof {
    /// 在提交前极快速复查：
    /// - 已参与证明的所有旧/新片身份不变、未被截断；
    /// - 新片允许正常追加（长度只增不减）；
    /// - 旧片未发生分片轮转；
    /// - 旧片新增的完整媒体时间戳没有吃掉为新段预留的领先余量。
    pub(super) fn still_valid(&self) -> bool {
        for part in &self.new_parts {
            if !still_same_part(part) {
                return false;
            }
        }
        for part in &self.old_parts {
            if !still_same_part(part) {
                return false;
            }
        }
        let Ok(parts) = segment::try_collect_parts(&self.old_base) else {
            return false;
        };
        let Some(last_index) = parts.last().and_then(|part| segment::part_index(part)) else {
            return false;
        };
        if last_index != self.old_max_index {
            return false;
        }
        let Some(newest) = self.old_parts.last() else {
            return false;
        };
        if newest.index != self.old_max_index {
            return false;
        }
        let Ok((identity, len)) = file_identity_and_len(&newest.path) else {
            return false;
        };
        if identity != newest.identity || len < newest.raw_len {
            return false;
        }
        let complete_len = len - len % TS_PACKET;
        if complete_len < newest.complete_len {
            return false;
        }
        if complete_len == newest.complete_len {
            return true;
        }
        let Some((video, audio)) = latest_pts_in_tail(&newest.path, complete_len) else {
            return false;
        };
        progress_within_lead(self.baseline_video_pts, video, self.video_lead_ms)
            && progress_within_lead(self.baseline_audio_pts, audio, self.audio_lead_ms)
    }
}

/// 轮询验证旧段（source_path 基名）与试录段（source_path 基名）能否安全衔接。
/// 只有拿到且最终复查通过的证据才返回 `Ok`；否则在截止前等待后重试。
pub(super) async fn prove(old: &Path, new: &Path, deadline: Instant) -> Result<Proof, Failure> {
    let mut timeout = Failure::Temporary;
    loop {
        if Instant::now() >= deadline {
            return Err(timeout);
        }
        if process::shutting_down() || process::probes_stopped() {
            return Err(Failure::Temporary);
        }
        let wait = match attempt(old, new, deadline).await {
            Ok(proof) => {
                if proof.still_valid() && Instant::now() < deadline {
                    return Ok(proof);
                }
                timeout = Failure::Temporary;
                Duration::from_millis(DEFAULT_POLL_MS)
            }
            Err(err) => {
                if err.kind == Failure::Unsafe {
                    return Err(Failure::Unsafe);
                }
                if err.kind == Failure::Lagging {
                    timeout = Failure::Lagging;
                }
                err.wait
            }
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout);
        }
        tokio::time::sleep(wait.min(remaining)).await;
        if process::shutting_down() || process::probes_stopped() {
            return Err(Failure::Temporary);
        }
    }
}

async fn attempt(old_base: &Path, new_base: &Path, deadline: Instant) -> Attempt<Proof> {
    let old_base_owned = old_base.to_owned();
    let new_base_owned = new_base.to_owned();
    let (old_snap, new_snap) = tokio::task::spawn_blocking(move || {
        (
            snapshot_side(&old_base_owned, true),
            snapshot_side(&new_base_owned, false),
        )
    })
    .await
    .map_err(|_| AttemptError::temp(DEFAULT_POLL_MS))?;
    let old_snap = match old_snap {
        Ok(snapshot) => snapshot,
        Err(err) => {
            if new_snap
                .as_ref()
                .is_err_and(|other| other.kind == Failure::Unsafe)
            {
                return Err(AttemptError::hard());
            }
            return Err(err);
        }
    };
    let new_snap = new_snap?;

    let workdir = tempfile::Builder::new()
        .prefix("omnirec-align-")
        .tempdir()
        .map_err(|_| AttemptError::temp(DEFAULT_POLL_MS))?;
    let binary = crate::ffmpeg::binary();
    let (old_res, new_res) = tokio::join!(
        load_old_window(&old_snap, workdir.path(), &binary, deadline),
        load_new_window(&new_snap, workdir.path(), &binary, deadline),
    );
    let (old_win, new_win) = match (old_res, new_res) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(old), Err(new)) => {
            if old.kind == Failure::Unsafe || new.kind == Failure::Unsafe {
                return Err(AttemptError::hard());
            }
            return Err(if old.wait >= new.wait { old } else { new });
        }
        (Err(err), _) | (_, Err(err)) => return Err(err),
    };

    let old_ms = old_win.audio_ms.min(WINDOW_MS);
    let new_ms = new_win.audio_ms.min(new_win.video_ms).min(WINDOW_MS);
    let oa = old_win.audio.clone();
    let ov = old_win.video.clone();
    let na = new_win.audio.clone();
    let nv = new_win.video.clone();
    let verdict =
        tokio::task::spawn_blocking(move || compare_windows(&oa, &ov, &na, &nv, old_ms, new_ms))
            .await
            .map_err(|_| AttemptError::temp(DEFAULT_POLL_MS))?;
    let (overlap_ms, offset_ms) = match verdict {
        WindowVerdict::Match {
            overlap_ms,
            offset_ms,
        } => (overlap_ms, offset_ms),
        WindowVerdict::Short | WindowVerdict::NoOverlap => {
            return Err(AttemptError::temp(180));
        }
        WindowVerdict::Rejected(_) => return Err(AttemptError::hard()),
    };
    if overlap_ms <= 0 || offset_ms < 0 {
        return Err(AttemptError::hard());
    }

    // 对照窗口内的音画已按 PTS 对齐；最新有效进度 = 窗口末尾 + 最新片裁掉的各轨余量。
    let old_latest_audio = old_win.audio_ms + old_win.newest_audio_excess_ms;
    let old_latest_video = old_win.video_ms + old_win.newest_video_excess_ms;
    let new_latest_audio = new_win.total_target_ms + new_win.last_audio_excess_ms;
    let new_latest_video = new_win.total_target_ms + new_win.last_video_excess_ms;
    let lead_audio = offset_ms + new_latest_audio - old_latest_audio;
    let lead_video = offset_ms + new_latest_video - old_latest_video;
    if lead_audio < MIN_ADVANCE_MS || lead_video < MIN_ADVANCE_MS {
        let deficit = (MIN_ADVANCE_MS - lead_audio.min(lead_video)).max(1);
        return Err(AttemptError {
            kind: Failure::Lagging,
            wait: Duration::from_millis(deficit.clamp(100, 1200) as u64),
        });
    }

    let Some(baseline_video_pts) = old_win.newest_scan.latest_video_pts else {
        return Err(AttemptError::hard());
    };
    let Some(baseline_audio_pts) = old_win.newest_scan.latest_audio_pts else {
        return Err(AttemptError::hard());
    };
    let old_parts: Vec<_> = old_win.captured.iter().map(|c| c.part.clone()).collect();
    let new_parts: Vec<_> = new_win.captured.iter().map(|c| c.part.clone()).collect();
    let old_slices: Vec<_> = old_win.captured.clone();
    let new_slices: Vec<_> = new_win.captured.clone();
    validate_captured(
        old_base.to_owned(),
        old_snap.max_index,
        old_slices,
        new_slices,
        deadline,
    )
    .await?;

    let proof = Proof {
        overlap_ms,
        old_base: old_base.to_owned(),
        old_max_index: old_snap.max_index,
        old_parts,
        new_parts,
        baseline_video_pts,
        baseline_audio_pts,
        video_lead_ms: lead_video,
        audio_lead_ms: lead_audio,
    };
    if !proof.still_valid() {
        return Err(AttemptError::temp(DEFAULT_POLL_MS));
    }
    Ok(proof)
}

// ---------------- 文件身份与分片快照 ----------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    a: u64,
    b: u64,
}

#[cfg(unix)]
fn file_identity_and_len(path: &Path) -> io::Result<(FileIdentity, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((
        FileIdentity {
            a: meta.dev(),
            b: meta.ino(),
        },
        meta.len(),
    ))
}

#[cfg(windows)]
fn file_identity_and_len(path: &Path) -> io::Result<(FileIdentity, u64)> {
    let (a, b, len) = crate::filename::windows_file_identity(path)?;
    Ok((FileIdentity { a, b }, len))
}

#[cfg(not(any(unix, windows)))]
fn file_identity_and_len(path: &Path) -> io::Result<(FileIdentity, u64)> {
    use std::time::UNIX_EPOCH;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let created = meta
        .created()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos() as u64);
    Ok((FileIdentity { a: created, b: 0 }, meta.len()))
}

#[derive(Clone, Debug)]
struct PartSnapshot {
    path: PathBuf,
    index: u32,
    identity: FileIdentity,
    raw_len: u64,
    complete_len: u64,
}

#[derive(Debug)]
struct SideSnapshot {
    selected: Vec<PartSnapshot>,
    max_index: u32,
}

fn snapshot_side(base: &Path, old: bool) -> Attempt<SideSnapshot> {
    let parts = segment::try_collect_parts(base).map_err(|_| AttemptError::temp(100))?;
    if parts.is_empty() {
        return Err(AttemptError::temp(100));
    }
    let mut listed = Vec::with_capacity(parts.len());
    for path in parts {
        let Some(index) = segment::part_index(&path) else {
            return Err(AttemptError::hard());
        };
        listed.push((index, path));
    }
    if listed.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err(AttemptError::hard());
    }
    let max_index = listed.last().ok_or_else(|| AttemptError::temp(80))?.0;
    let selected_list: Vec<_> = if old {
        listed
            .iter()
            .skip(listed.len().saturating_sub(MAX_PARTS))
            .cloned()
            .collect()
    } else {
        listed.iter().take(MAX_PARTS).cloned().collect()
    };
    if selected_list
        .windows(2)
        .any(|pair| pair[1].0 != pair[0].0.saturating_add(1))
    {
        return Err(AttemptError::hard());
    }
    let mut selected = Vec::with_capacity(selected_list.len());
    for (index, path) in selected_list {
        let (identity, raw_len) =
            file_identity_and_len(&path).map_err(|_| AttemptError::temp(80))?;
        let complete_len = raw_len - raw_len % TS_PACKET;
        if complete_len < TS_PACKET {
            return Err(AttemptError::temp(SHORT_POLL_MS));
        }
        selected.push(PartSnapshot {
            path,
            index,
            identity,
            raw_len,
            complete_len,
        });
    }
    if old {
        let newest = selected.last().ok_or_else(|| AttemptError::temp(80))?;
        if newest.index != max_index || newest.complete_len < 2 * TS_PACKET {
            return Err(AttemptError::temp(SHORT_POLL_MS));
        }
    }
    Ok(SideSnapshot {
        selected,
        max_index,
    })
}

fn still_same_part(part: &PartSnapshot) -> bool {
    match file_identity_and_len(&part.path) {
        Ok((identity, len)) => identity == part.identity && len >= part.raw_len && len > 0,
        Err(_) => false,
    }
}

// ---------------- MPEG-TS 包解析与有界窗口截取 ----------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackKind {
    Video,
    Audio,
}

#[derive(Clone, Debug)]
struct PidSpan {
    kind: TrackKind,
    last: u64,
    keep_from: Option<u64>,
    keep_from_pts: Option<i64>,
}

#[derive(Clone, Debug, Default)]
struct ScanInfo {
    sync_bad: bool,
    ambiguous_pid: bool,
    discontinuity: bool,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    pids: HashMap<u16, PidSpan>,
    video_pes: usize,
    audio_pes: usize,
    latest_video_pts: Option<i64>,
    latest_audio_pts: Option<i64>,
    last_video_pts: Option<i64>,
    last_audio_pts: Option<i64>,
    /// 切片内第一个视频关键帧（带 SPS）的 PUSI 字节偏移。
    keyframe_offset: Option<u64>,
    video_pes_start: Option<u64>,
    video_pes_start_pts: Option<i64>,
    video_sps: SpsScanner,
    /// 切片从某片开头读取时，保留起始处音频 PES，后续再用 PTS 对齐裁剪。
    leading_audio: bool,
    /// 分片已写完整（非当前仍增长的最新片）时保留最后一个 PES。
    keep_last: bool,
    /// 切片内关键帧 PES 的 (字节偏移, PTS ticks)，用于旧尾选择近 20 秒的起点。
    keyframes: Vec<(u64, i64)>,
    video_pes_keyframe_marked: bool,
}

impl ScanInfo {
    fn observe_packet(&mut self, offset: u64, packet: &[u8]) {
        if packet.len() != TS_PACKET as usize || packet[0] != 0x47 {
            self.sync_bad = true;
            return;
        }
        let b1 = packet[1];
        let pid = (((b1 & 0x1f) as u16) << 8) | packet[2] as u16;
        let afc = (packet[3] >> 4) & 3;
        let mut payload_start = 4usize;
        if afc == 2 || afc == 3 {
            let length = packet[4] as usize;
            payload_start = 5 + length;
        }
        let payload = if (afc == 1 || afc == 3) && payload_start < packet.len() {
            Some(&packet[payload_start..])
        } else {
            None
        };
        let pusi = b1 & 0x40 != 0;
        let Some(payload) = payload else {
            return;
        };
        if !pusi {
            if let Some(video_pid) = self.video_pid {
                if video_pid == pid && !self.ambiguous_pid && !self.video_sps.found {
                    self.video_sps.feed(payload);
                    if self.video_sps.found && !self.video_pes_keyframe_marked {
                        self.video_pes_keyframe_marked = true;
                        let Some(start) = self.video_pes_start else {
                            return;
                        };
                        if let Some(pts) = self.video_pes_start_pts {
                            if self.keyframes.len() < 8192 {
                                self.keyframes.push((start, pts));
                            }
                        }
                        if self.keyframe_offset.is_none() {
                            self.keyframe_offset = Some(start);
                            if let Some(span) = self.pids.get_mut(&video_pid) {
                                if span.keep_from.is_none() {
                                    span.keep_from = Some(start);
                                    span.keep_from_pts = self.video_pes_start_pts;
                                }
                            }
                        }
                    }
                }
            }
            return;
        }
        if payload.len() < 6 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
            return;
        }
        let stream_id = payload[3];
        let kind = match stream_id {
            0xE0..=0xEF => TrackKind::Video,
            0xBD..=0xDF => TrackKind::Audio,
            _ => return,
        };
        let pts = parse_pes_pts(payload);
        if kind == TrackKind::Video {
            self.video_pes_start = Some(offset);
            self.video_pes_start_pts = pts;
            self.video_pes_keyframe_marked = false;
            self.video_sps.reset();
            if !self.ambiguous_pid {
                if let Some(es) = pes_elementary(payload) {
                    self.video_sps.feed(es);
                }
                if self.video_sps.found {
                    self.video_pes_keyframe_marked = true;
                    if let Some(pts) = pts {
                        if self.keyframes.len() < 8192 {
                            self.keyframes.push((offset, pts));
                        }
                    }
                    if self.keyframe_offset.is_none() {
                        self.keyframe_offset = Some(offset);
                    }
                }
            }
        }
        let media_start = self.keyframe_offset;
        let keep_this_pes = match kind {
            TrackKind::Video => offset >= media_start.unwrap_or(u64::MAX),
            TrackKind::Audio => self.leading_audio || offset >= media_start.unwrap_or(u64::MAX),
        };
        match self.pids.entry(pid) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().kind != kind {
                    self.ambiguous_pid = true;
                }
                let span = entry.get_mut();
                span.last = offset;
                if keep_this_pes && span.keep_from.is_none() {
                    span.keep_from = Some(offset);
                    span.keep_from_pts = pts;
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(PidSpan {
                    kind,
                    last: offset,
                    keep_from: keep_this_pes.then_some(offset),
                    keep_from_pts: if keep_this_pes { pts } else { None },
                });
            }
        }
        if kind == TrackKind::Video && self.keyframe_offset == Some(offset) {
            if let Some(span) = self.pids.get_mut(&pid) {
                if span.keep_from.is_none() {
                    span.keep_from = Some(offset);
                    span.keep_from_pts = pts;
                }
            }
        }
        match kind {
            TrackKind::Video => {
                self.video_pes += 1;
                if self.video_pid.is_some_and(|existing| existing != pid) {
                    self.ambiguous_pid = true;
                } else {
                    self.video_pid = Some(pid);
                }
                if let Some(pts) = pts {
                    if let Some(prev) = self.last_video_pts {
                        if pts < prev - PTS_BACK_TOLERANCE_TICKS
                            || pts > prev + PTS_FORWARD_GAP_TICKS
                        {
                            self.discontinuity = true;
                        }
                    }
                    self.last_video_pts = Some(pts);
                    self.latest_video_pts =
                        Some(self.latest_video_pts.map_or(pts, |max| max.max(pts)));
                }
            }
            TrackKind::Audio => {
                self.audio_pes += 1;
                if self.audio_pid.is_some_and(|existing| existing != pid) {
                    self.ambiguous_pid = true;
                } else {
                    self.audio_pid = Some(pid);
                }
                if let Some(pts) = pts {
                    if let Some(prev) = self.last_audio_pts {
                        if pts < prev - PTS_BACK_TOLERANCE_TICKS
                            || pts > prev + PTS_FORWARD_GAP_TICKS
                        {
                            self.discontinuity = true;
                        }
                    }
                    self.last_audio_pts = Some(pts);
                    self.latest_audio_pts =
                        Some(self.latest_audio_pts.map_or(pts, |max| max.max(pts)));
                }
            }
        }
    }

    #[cfg(test)]
    fn keeps_packet(&self, pid: u16, offset: u64) -> bool {
        match self.pids.get(&pid) {
            Some(span) => span
                .keep_from
                .is_some_and(|from| offset >= from && (self.keep_last || offset < span.last)),
            None => true,
        }
    }

    fn has_complete_video(&self) -> bool {
        self.video_pid
            .and_then(|pid| self.pids.get(&pid))
            .is_some_and(|span| {
                span.keep_from
                    .is_some_and(|from| self.keep_last || from < span.last)
            })
    }

    fn has_complete_audio(&self) -> bool {
        self.audio_pid
            .and_then(|pid| self.pids.get(&pid))
            .is_some_and(|span| {
                span.keep_from
                    .is_some_and(|from| self.keep_last || from < span.last)
            })
    }

    fn audio_start_pts(&self) -> Option<i64> {
        self.audio_pid
            .and_then(|pid| self.pids.get(&pid))
            .and_then(|span| span.keep_from_pts)
    }

    fn video_start_pts(&self) -> Option<i64> {
        self.video_pid
            .and_then(|pid| self.pids.get(&pid))
            .and_then(|span| span.keep_from_pts)
    }
}

#[derive(Clone, Debug, Default)]
struct SpsScanner {
    zeros: u8,
    expect_header: bool,
    found: bool,
}

impl SpsScanner {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.found || (!self.expect_header && self.zeros == 0 && !bytes.contains(&0)) {
            return;
        }
        // Annex B 的三、四字节起始码都以 00 00 01 结束，可以跨 TS 包。
        // 只保留前缀状态，避免为高码率帧中的每个字节搬移滑窗。
        for &byte in bytes {
            if self.expect_header && (byte & 0x1f == 7 || ((byte >> 1) & 0x3f) == 33) {
                self.found = true;
                return;
            }
            self.expect_header = self.zeros >= 2 && byte == 1;
            self.zeros = if byte == 0 {
                self.zeros.saturating_add(1)
            } else {
                0
            };
        }
    }
}

fn ts_payload(packet: &[u8]) -> Option<&[u8]> {
    if packet.len() != TS_PACKET as usize || packet[0] != 0x47 {
        return None;
    }
    let afc = (packet[3] >> 4) & 3;
    if afc != 1 && afc != 3 {
        return None;
    }
    let mut start = 4usize;
    if afc == 3 {
        start = 5 + packet[4] as usize;
    }
    (start < packet.len()).then_some(&packet[start..])
}

fn pes_elementary(payload: &[u8]) -> Option<&[u8]> {
    if payload.len() < 10 || (payload[6] & 0xC0) != 0x80 {
        return None;
    }
    let header_len = 9usize.saturating_add(payload[8] as usize);
    payload.get(header_len..)
}

fn parse_pes_pts(payload: &[u8]) -> Option<i64> {
    if payload.len() < 14 || (payload[6] & 0xC0) != 0x80 {
        return None;
    }
    let flags = (payload[7] >> 6) & 3;
    if flags != 2 && flags != 3 {
        return None;
    }
    parse_pts(&payload[9..14])
}

fn parse_pts(bytes: &[u8]) -> Option<i64> {
    if bytes.len() < 5 {
        return None;
    }
    let b0 = bytes[0];
    if (b0 & 0xE1) != 0x21 || bytes[2] & 1 != 1 || bytes[4] & 1 != 1 {
        return None;
    }
    let pts = ((b0 as i64 >> 1) & 0x07) << 30
        | (bytes[1] as i64) << 22
        | ((bytes[2] as i64 >> 1) & 0x7f) << 15
        | (bytes[3] as i64) << 7
        | ((bytes[4] as i64 >> 1) & 0x7f);
    Some(pts)
}

fn scan_range(
    path: &Path,
    start: u64,
    end: u64,
    mut hasher: Option<&mut Sha256>,
    leading_audio: bool,
    keep_last: bool,
) -> io::Result<ScanInfo> {
    if !start.is_multiple_of(TS_PACKET) || !end.is_multiple_of(TS_PACKET) || start >= end {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut info = ScanInfo {
        leading_audio,
        keep_last,
        ..Default::default()
    };
    let mut remaining = end - start;
    let mut offset = start;
    let mut buf = vec![0u8; TS_PACKET as usize * 256];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..want])?;
        if let Some(hash) = hasher.as_deref_mut() {
            hash.update(&buf[..want]);
        }
        if !info.sync_bad {
            for (i, packet) in buf[..want].as_chunks::<188>().0.iter().enumerate() {
                info.observe_packet(offset + (i as u64) * TS_PACKET, packet);
                if info.sync_bad {
                    break;
                }
            }
        }
        remaining -= want as u64;
        offset += want as u64;
    }
    Ok(info)
}

fn hash_range(path: &Path, start: u64, end: u64) -> io::Result<[u8; 32]> {
    if start >= end {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = Sha256::new();
    let mut remaining = end - start;
    let mut buf = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..want])?;
        hasher.update(&buf[..want]);
        remaining -= want as u64;
    }
    Ok(hasher.finalize().into())
}

struct PreparedSlice {
    digest: [u8; 32],
    scan: ScanInfo,
    output: Option<PathBuf>,
}

fn prepare_filtered_slice(
    src: &Path,
    start: u64,
    end: u64,
    out_path: &Path,
    keep_last: bool,
    tail_select: bool,
) -> io::Result<PreparedSlice> {
    let mut first_hasher = Sha256::new();
    let mut scan = scan_range(
        src,
        start,
        end,
        Some(&mut first_hasher),
        start == 0,
        keep_last,
    )?;
    let first_digest: [u8; 32] = first_hasher.finalize().into();
    if scan.sync_bad || scan.ambiguous_pid || scan.discontinuity {
        return Ok(PreparedSlice {
            digest: first_digest,
            output: None,
            scan,
        });
    }
    if scan.video_pid.is_none() || scan.audio_pid.is_none() {
        return Ok(PreparedSlice {
            digest: first_digest,
            output: None,
            scan,
        });
    }
    let last_video = scan
        .video_pid
        .and_then(|pid| scan.pids.get(&pid))
        .map(|span| span.last);
    let usable: Vec<(u64, i64)> = scan
        .keyframes
        .iter()
        .copied()
        .filter(|(offset, _)| scan.keep_last || last_video.is_some_and(|last| *offset < last))
        .collect();
    let media_start = if tail_select {
        let latest = scan.latest_video_pts.unwrap_or(0);
        let span_ticks = TARGET_OLD_MS.saturating_mul(PTS_TICKS_PER_SEC / 1000);
        let threshold = latest.saturating_sub(span_ticks);
        usable
            .iter()
            .find(|(_, pts)| *pts >= threshold)
            .map(|(offset, _)| *offset)
            .or_else(|| usable.last().map(|(offset, _)| *offset))
    } else {
        usable.first().map(|(offset, _)| *offset)
    };
    let Some(media_start) = media_start else {
        return Ok(PreparedSlice {
            digest: first_digest,
            output: None,
            scan,
        });
    };

    let mut source = File::open(src)?;
    source.seek(SeekFrom::Start(start))?;
    let mut dest = File::create(out_path)?;
    let mut second_hasher = Sha256::new();
    let mut remaining = end - start;
    let mut offset = start;
    let mut buf = vec![0u8; TS_PACKET as usize * 256];
    let mut out_buf = Vec::with_capacity(buf.len());
    let mut started: HashMap<u16, (u64, Option<i64>)> = HashMap::new();
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        source.read_exact(&mut buf[..want])?;
        second_hasher.update(&buf[..want]);
        out_buf.clear();
        for (i, packet) in buf[..want].as_chunks::<188>().0.iter().enumerate() {
            let pid = (((packet[1] & 0x1f) as u16) << 8) | packet[2] as u16;
            let packet_offset = offset + (i as u64) * TS_PACKET;
            let keep = match scan.pids.get(&pid) {
                Some(span) => {
                    let pusi = packet[1] & 0x40 != 0;
                    if pusi && !started.contains_key(&pid) {
                        let required = match span.kind {
                            TrackKind::Video => media_start,
                            TrackKind::Audio => {
                                if scan.leading_audio {
                                    0
                                } else {
                                    media_start
                                }
                            }
                        };
                        if packet_offset >= required {
                            let pts = ts_payload(packet).and_then(parse_pes_pts);
                            started.insert(pid, (packet_offset, pts));
                        }
                    }
                    started.get(&pid).is_some_and(|(from, _)| {
                        packet_offset >= *from && (scan.keep_last || packet_offset < span.last)
                    })
                }
                None => true,
            };
            if keep {
                out_buf.extend_from_slice(packet);
            }
        }
        if !out_buf.is_empty() {
            dest.write_all(&out_buf)?;
        }
        remaining -= want as u64;
        offset += want as u64;
    }
    dest.flush()?;
    drop(dest);
    let second_digest: [u8; 32] = second_hasher.finalize().into();
    if second_digest != first_digest {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for (pid, (from, pts)) in started {
        if let Some(span) = scan.pids.get_mut(&pid) {
            span.keep_from = Some(from);
            span.keep_from_pts = pts;
        }
    }
    scan.keyframe_offset = Some(media_start);
    if !scan.has_complete_video() || !scan.has_complete_audio() {
        return Ok(PreparedSlice {
            digest: first_digest,
            output: None,
            scan,
        });
    }
    Ok(PreparedSlice {
        digest: first_digest,
        scan,
        output: Some(out_path.to_owned()),
    })
}

fn slice_bounds_tail(complete_len: u64, budget: u64) -> (u64, u64) {
    if budget >= complete_len {
        return (0, complete_len);
    }
    (complete_len - budget / TS_PACKET * TS_PACKET, complete_len)
}

fn slice_bounds_head(complete_len: u64, budget: u64) -> (u64, u64) {
    let mut end = budget.min(complete_len);
    end = (end / TS_PACKET) * TS_PACKET;
    if end == 0 && complete_len >= TS_PACKET {
        end = TS_PACKET;
    }
    (0, end)
}

fn next_slice_budget(used_bytes: u64, need_ms: i64, got_ms: i64, total_bytes: u64) -> Option<u64> {
    let cap = MAX_SLICE_BYTES.min(total_bytes);
    if used_bytes >= cap || used_bytes == 0 {
        return None;
    }
    let mut next = if got_ms <= 0 {
        used_bytes.saturating_mul(2)
    } else {
        let need = (used_bytes as u128 * need_ms.max(1) as u128).div_ceil(got_ms as u128);
        let padded = need + need / 4 + 256 * 1024;
        (padded.min(u64::MAX as u128) as u64).max(used_bytes.saturating_add(8 * TS_PACKET))
    };
    if next <= used_bytes {
        next = used_bytes.saturating_add(8 * TS_PACKET);
    }
    next = next.min(cap);
    (next > used_bytes).then_some(next)
}

struct RawTracks {
    audio: Vec<u8>,
    video: Vec<u8>,
}

#[derive(Clone)]
struct CapturedSlice {
    part: PartSnapshot,
    start: u64,
    end: u64,
    digest: [u8; 32],
}

struct DecodedPart {
    audio: Vec<u8>,
    video: Vec<u8>,
    captured: CapturedSlice,
    scan: ScanInfo,
    /// 对齐音画起点后、裁掉尾部不齐前，两轨各自相对共同起点的时长。
    audio_end_ms: i64,
    video_end_ms: i64,
    /// 两轨共同保留的等长窗口时长，必为 100ms 的整数倍。
    target_ms: i64,
}

struct AlignedTracks {
    audio: Vec<u8>,
    video: Vec<u8>,
    audio_end_ms: i64,
    video_end_ms: i64,
    target_ms: i64,
}

struct OldWindow {
    audio: Vec<u8>,
    video: Vec<u8>,
    audio_ms: i64,
    video_ms: i64,
    /// 最新片在共同窗口末尾之外仍有的各轨实际解码进度。
    newest_audio_excess_ms: i64,
    newest_video_excess_ms: i64,
    captured: Vec<CapturedSlice>,
    newest_scan: ScanInfo,
}

struct NewWindow {
    audio: Vec<u8>,
    video: Vec<u8>,
    audio_ms: i64,
    video_ms: i64,
    /// 所有参与片的共同等长窗口总长，以及末片超出其等长裁剪的实际进度。
    total_target_ms: i64,
    last_audio_excess_ms: i64,
    last_video_excess_ms: i64,
    captured: Vec<CapturedSlice>,
}

fn work_path(dir: &Path, tag: &str) -> PathBuf {
    let id = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{tag}-{id}"))
}

fn check_scan_errors(scan: &ScanInfo, whole: bool, capped: bool) -> Attempt<()> {
    if scan.sync_bad || scan.ambiguous_pid || scan.discontinuity {
        return Err(AttemptError::hard());
    }
    // 一个大视频 PES 可能覆盖整个取样窗口。缺轨时先扩读，正在写的最新片
    // 即使读到当前末尾仍可能补齐。已封片或用尽字节预算才确定无法取证。
    if scan.video_pes == 0 || scan.audio_pes == 0 {
        if capped || (whole && scan.keep_last) {
            return Err(AttemptError::hard());
        }
        if whole {
            return Err(AttemptError::temp(SHORT_POLL_MS));
        }
    }
    Ok(())
}

/// 只用于预估扩读量。短窗口提前扩读，避免对同一段高码率视频反复解码。
/// 真正的覆盖时长、重合及领先量仍按 FFmpeg 解码结果核对。
fn estimated_coverage_ms(scan: &ScanInfo) -> Option<i64> {
    let audio = scan.latest_audio_pts? - scan.audio_start_pts()?;
    let video = scan.latest_video_pts? - scan.video_start_pts()?;
    Some(pts_ticks_to_ms(audio.max(video)))
}

fn classify_prep_io(err: io::Error) -> AttemptError {
    let _ = err.kind();
    AttemptError::temp(DEFAULT_POLL_MS)
}

async fn decode_prepared(
    binary: &str,
    slice: &Path,
    old: bool,
    workdir: &Path,
    deadline: Instant,
) -> Attempt<RawTracks> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AttemptError::temp(0));
    }
    let vpath = work_path(workdir, "video.raw");
    let apath = work_path(workdir, "audio.raw");
    let mut cmd = process::background_async(binary);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"]);
    cmd.args([
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-f",
        "mpegts",
        "-i",
    ])
    .arg(slice);
    cmd.args([
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        // 只输出实际解码出的画面。首帧时间差由 align_decoded_tracks 用原始 PTS
        // 核对，不能让输出封装器先填充一遍首帧、再对齐一次。
        &format!("setpts=PTS-STARTPTS,{VIDEO_FILTER}"),
        "-pix_fmt",
        "gray",
        "-fps_mode",
        "passthrough",
        "-frames:v",
        if old {
            OLD_VIDEO_FRAMES
        } else {
            NEW_VIDEO_FRAMES
        },
        "-f",
        "rawvideo",
        "-y",
    ])
    .arg(&vpath);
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
        "-t",
        if old { OLD_AUDIO_SECS } else { NEW_AUDIO_SECS },
        "-f",
        "s16le",
        "-y",
    ])
    .arg(&apath);
    // 两侧并行，共用本次试录的绝对截止时间。高码率窗口单次解码可能超过
    // 5 秒，提前杀掉再从头解码只会用尽剩余时间。
    let output = match process::media_probe(&mut cmd, remaining).await {
        Ok(output) => output,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) =>
        {
            return Err(AttemptError::temp(DEFAULT_POLL_MS));
        }
        Err(_) => return Err(AttemptError::hard()),
    };
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(AttemptError::temp(120));
    }
    let video_meta = tokio::fs::metadata(&vpath)
        .await
        .map_err(|_| AttemptError::temp(SHORT_POLL_MS))?;
    let audio_meta = tokio::fs::metadata(&apath)
        .await
        .map_err(|_| AttemptError::temp(SHORT_POLL_MS))?;
    if video_meta.len() == 0
        || video_meta.len() > MAX_RAW_VIDEO_BYTES
        || audio_meta.len() == 0
        || audio_meta.len() > MAX_RAW_AUDIO_BYTES
    {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    let video = tokio::fs::read(&vpath)
        .await
        .map_err(|_| AttemptError::temp(SHORT_POLL_MS))?;
    let mut audio = tokio::fs::read(&apath)
        .await
        .map_err(|_| AttemptError::temp(SHORT_POLL_MS))?;
    if video.len() % VIDEO_BYTES_PER_FRAME != 0 || audio.len() < 2 {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    if audio.len() % 2 != 0 {
        audio.pop();
    }
    Ok(RawTracks { audio, video })
}

fn pts_ticks_to_ms(ticks: i64) -> i64 {
    (ticks as i128 * 1000 / PTS_TICKS_PER_SEC as i128) as i64
}

/// 用每片内 PTS 对齐音频与视频起点（量化到视频 100ms 帧网格），再把较长轨的
/// 尾部裁到较短轨的整数帧边界，避免 TS 末 PES 未完整或音频 PES 较长时音画错位。
fn align_decoded_tracks(
    mut audio: Vec<u8>,
    mut video: Vec<u8>,
    audio_start_pts: Option<i64>,
    video_start_pts: Option<i64>,
) -> Attempt<AlignedTracks> {
    let (Some(a_pts), Some(v_pts)) = (audio_start_pts, video_start_pts) else {
        return Err(AttemptError::hard());
    };
    let a_start = pts_ticks_to_ms(a_pts);
    let v_start = pts_ticks_to_ms(v_pts);
    let frames = video.len() / VIDEO_BYTES_PER_FRAME;
    let (skip_frames, skip_audio_ms) = if v_start <= a_start {
        let needed = (a_start - v_start + 99) / 100;
        let skip = (needed as usize).min(frames);
        let common_start = v_start + (skip as i64) * 100;
        (skip, (common_start - a_start).max(0))
    } else {
        (0usize, v_start - a_start)
    };
    if skip_frames >= frames {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    if skip_frames > 0 {
        video.drain(..skip_frames * VIDEO_BYTES_PER_FRAME);
    }
    let skip_audio_bytes = skip_audio_ms.max(0) as usize * AUDIO_BYTES_PER_MS;
    if skip_audio_bytes >= audio.len() {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    if skip_audio_bytes > 0 {
        audio.drain(..skip_audio_bytes);
    }
    let audio_end_ms = (audio.len() / AUDIO_BYTES_PER_MS) as i64;
    let video_end_ms = (video.len() / VIDEO_BYTES_PER_FRAME) as i64 * 100;
    let target_ms = (audio_end_ms.min(video_end_ms) / 100) * 100;
    if target_ms < 1_000 {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    audio.truncate(target_ms as usize * AUDIO_BYTES_PER_MS);
    video.truncate((target_ms / 100) as usize * VIDEO_BYTES_PER_FRAME);
    Ok(AlignedTracks {
        audio,
        video,
        audio_end_ms,
        video_end_ms,
        target_ms,
    })
}

#[derive(Clone, Copy)]
enum WindowSide {
    OldTail,
    NewHead,
}

async fn decode_part(
    side: WindowSide,
    part: &PartSnapshot,
    need_ms: i64,
    keep_last: bool,
    workdir: &Path,
    binary: &str,
    deadline: Instant,
) -> Attempt<DecodedPart> {
    let old = matches!(side, WindowSide::OldTail);
    let slack_ms = if old { 1_500 } else { 1_000 };
    let out_path = work_path(
        workdir,
        if old {
            "old-window.ts"
        } else {
            "new-window.ts"
        },
    );
    let mut budget = INITIAL_SLICE_BYTES.min(part.complete_len).max(TS_PACKET);
    loop {
        if Instant::now() >= deadline {
            return Err(AttemptError::temp(0));
        }
        let (start, end) = match side {
            WindowSide::OldTail => slice_bounds_tail(part.complete_len, budget),
            WindowSide::NewHead => slice_bounds_head(part.complete_len, budget),
        };
        if end <= start || end - start < 2 * TS_PACKET {
            return Err(AttemptError::temp(SHORT_POLL_MS));
        }
        let src = part.path.clone();
        let out = out_path.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            prepare_filtered_slice(&src, start, end, &out, keep_last, old)
        })
        .await
        .map_err(|_| AttemptError::temp(DEFAULT_POLL_MS))?
        .map_err(classify_prep_io)?;
        if Instant::now() >= deadline {
            return Err(AttemptError::temp(0));
        }
        let used = end - start;
        let whole = used == part.complete_len;
        let capped = budget >= MAX_SLICE_BYTES;
        check_scan_errors(&prepared.scan, whole, capped)?;
        if !whole && !capped {
            let estimate = estimated_coverage_ms(&prepared.scan);
            if prepared.output.is_none() || estimate.is_some_and(|ms| ms + slack_ms < need_ms) {
                budget = next_slice_budget(used, need_ms, estimate.unwrap_or(0), part.complete_len)
                    .ok_or_else(|| AttemptError::temp(SHORT_POLL_MS))?;
                continue;
            }
        }
        let path = prepared
            .output
            .as_ref()
            .ok_or_else(|| AttemptError::temp(SHORT_POLL_MS))?;
        let raw = decode_prepared(binary, path, old, workdir, deadline).await?;
        let audio_ms = (raw.audio.len() / AUDIO_BYTES_PER_MS) as i64;
        let video_ms = (raw.video.len() / VIDEO_BYTES_PER_FRAME) as i64 * 100;
        let coverage = audio_ms.max(video_ms);
        if whole || coverage + slack_ms >= need_ms {
            let aligned = align_decoded_tracks(
                raw.audio,
                raw.video,
                prepared.scan.audio_start_pts(),
                prepared.scan.video_start_pts(),
            )?;
            return Ok(DecodedPart {
                audio: aligned.audio,
                video: aligned.video,
                captured: CapturedSlice {
                    part: part.clone(),
                    start,
                    end,
                    digest: prepared.digest,
                },
                scan: prepared.scan,
                audio_end_ms: aligned.audio_end_ms,
                video_end_ms: aligned.video_end_ms,
                target_ms: aligned.target_ms,
            });
        }
        if capped {
            return Err(AttemptError::temp(DEFAULT_POLL_MS));
        }
        let Some(next) = next_slice_budget(used, need_ms, coverage, part.complete_len) else {
            return Err(AttemptError::temp(DEFAULT_POLL_MS));
        };
        budget = next;
    }
}

fn trim_old_window(audio: &mut Vec<u8>, video: &mut Vec<u8>) {
    let keep_audio = WINDOW_MS as usize * AUDIO_BYTES_PER_MS;
    if audio.len() > keep_audio {
        let drop = align_audio_start(audio.len() - keep_audio);
        audio.drain(..drop);
    }
    let max_frames = (WINDOW_MS / 100) as usize;
    let frames = video.len() / VIDEO_BYTES_PER_FRAME;
    if frames > max_frames {
        let drop = (frames - max_frames) * VIDEO_BYTES_PER_FRAME;
        video.drain(..drop);
    }
}

fn align_audio_start(drop: usize) -> usize {
    drop + (drop % 2)
}

fn trim_new_window(audio: &mut Vec<u8>, video: &mut Vec<u8>) {
    let keep_audio = WINDOW_MS as usize * AUDIO_BYTES_PER_MS;
    if audio.len() > keep_audio {
        audio.truncate(keep_audio);
    }
    let keep_video = (WINDOW_MS / 100) as usize * VIDEO_BYTES_PER_FRAME;
    if video.len() > keep_video {
        video.truncate(keep_video);
    }
}

async fn load_old_window(
    snap: &SideSnapshot,
    workdir: &Path,
    binary: &str,
    deadline: Instant,
) -> Attempt<OldWindow> {
    let mut segments_rev: Vec<DecodedPart> = Vec::new();
    let mut total_target = 0i64;
    for part in snap.selected.iter().rev() {
        if segments_rev.len() >= MAX_PARTS {
            break;
        }
        let need_ms = (TARGET_OLD_MS - total_target).clamp(1_500, 22_000);
        let keep_last = part.index < snap.max_index;
        let segment = decode_part(
            WindowSide::OldTail,
            part,
            need_ms,
            keep_last,
            workdir,
            binary,
            deadline,
        )
        .await?;
        total_target += segment.target_ms;
        segments_rev.push(segment);
        if total_target >= WINDOW_MS + 500 {
            break;
        }
    }
    let Some(newest) = segments_rev.first() else {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    };
    if newest.scan.latest_video_pts.is_none() || newest.scan.latest_audio_pts.is_none() {
        return Err(AttemptError::hard());
    }
    let newest_scan = newest.scan.clone();
    let newest_audio_excess_ms = (newest.audio_end_ms - newest.target_ms).max(0);
    let newest_video_excess_ms = (newest.video_end_ms - newest.target_ms).max(0);
    let mut audio = Vec::new();
    let mut video = Vec::new();
    let mut captured = Vec::new();
    for segment in segments_rev.into_iter().rev() {
        audio.extend_from_slice(&segment.audio);
        video.extend_from_slice(&segment.video);
        captured.push(segment.captured);
    }
    trim_old_window(&mut audio, &mut video);
    let audio_ms = (audio.len() / AUDIO_BYTES_PER_MS) as i64;
    let video_ms = (video.len() / VIDEO_BYTES_PER_FRAME) as i64 * 100;
    if captured
        .last()
        .is_none_or(|c| c.part.index != snap.max_index)
    {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    }
    Ok(OldWindow {
        audio,
        video,
        audio_ms,
        video_ms,
        newest_audio_excess_ms,
        newest_video_excess_ms,
        captured,
        newest_scan,
    })
}

async fn load_new_window(
    snap: &SideSnapshot,
    workdir: &Path,
    binary: &str,
    deadline: Instant,
) -> Attempt<NewWindow> {
    let mut segments: Vec<DecodedPart> = Vec::new();
    let mut total_target = 0i64;
    for part in &snap.selected {
        if segments.len() >= MAX_PARTS {
            break;
        }
        let need_ms = (WINDOW_MS - total_target).clamp(500, WINDOW_MS);
        let keep_last = part.index < snap.max_index;
        let segment = decode_part(
            WindowSide::NewHead,
            part,
            need_ms,
            keep_last,
            workdir,
            binary,
            deadline,
        )
        .await?;
        total_target += segment.target_ms;
        segments.push(segment);
        if total_target >= WINDOW_MS {
            break;
        }
    }
    let Some(last) = segments.last() else {
        return Err(AttemptError::temp(SHORT_POLL_MS));
    };
    let last_audio_excess_ms = (last.audio_end_ms - last.target_ms).max(0);
    let last_video_excess_ms = (last.video_end_ms - last.target_ms).max(0);
    let mut audio = Vec::new();
    let mut video = Vec::new();
    let mut captured = Vec::new();
    for segment in segments {
        audio.extend_from_slice(&segment.audio);
        video.extend_from_slice(&segment.video);
        captured.push(segment.captured);
    }
    trim_new_window(&mut audio, &mut video);
    let audio_ms = (audio.len() / AUDIO_BYTES_PER_MS) as i64;
    let video_ms = (video.len() / VIDEO_BYTES_PER_FRAME) as i64 * 100;
    Ok(NewWindow {
        audio,
        video,
        audio_ms,
        video_ms,
        total_target_ms: total_target,
        last_audio_excess_ms,
        last_video_excess_ms,
        captured,
    })
}

async fn validate_captured(
    old_base: PathBuf,
    old_max_index: u32,
    old_slices: Vec<CapturedSlice>,
    new_slices: Vec<CapturedSlice>,
    deadline: Instant,
) -> Attempt<()> {
    tokio::task::spawn_blocking(move || {
        if Instant::now() >= deadline {
            return Err(AttemptError::temp(0));
        }
        let parts = segment::try_collect_parts(&old_base).map_err(|_| AttemptError::temp(80))?;
        let last_index = parts.last().and_then(|part| segment::part_index(part));
        if last_index != Some(old_max_index) {
            return Err(AttemptError::temp(80));
        }
        for slice in old_slices.iter().chain(new_slices.iter()) {
            if Instant::now() >= deadline {
                return Err(AttemptError::temp(0));
            }
            let (identity, len) =
                file_identity_and_len(&slice.part.path).map_err(|_| AttemptError::temp(80))?;
            if identity != slice.part.identity || len < slice.part.raw_len {
                return Err(AttemptError::temp(80));
            }
            let digest = hash_range(&slice.part.path, slice.start, slice.end)
                .map_err(|_| AttemptError::temp(80))?;
            if digest != slice.digest {
                return Err(AttemptError::temp(80));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| AttemptError::temp(80))?
}

fn latest_pts_in_tail(path: &Path, complete_len: u64) -> Option<(i64, i64)> {
    if complete_len < 3 * TS_PACKET {
        return None;
    }
    let start = (complete_len.saturating_sub(TAIL_SCAN_BYTES) / TS_PACKET) * TS_PACKET;
    let info = scan_range(path, start, complete_len, None, false, false).ok()?;
    if info.sync_bad || info.ambiguous_pid || info.discontinuity {
        return None;
    }
    Some((info.latest_video_pts?, info.latest_audio_pts?))
}

fn pts_delta_ms(base: i64, current: i64) -> Option<i64> {
    if current < base {
        return None;
    }
    let ticks = current - base;
    if ticks > MAX_PTS_DELTA_TICKS {
        return None;
    }
    let millis = (ticks as i128 * 1000 + PTS_TICKS_PER_SEC as i128 - 1) / PTS_TICKS_PER_SEC as i128;
    Some(millis as i64)
}

fn progress_within_lead(base: i64, current: i64, lead_ms: i64) -> bool {
    let Some(delta_ms) = pts_delta_ms(base, current) else {
        return false;
    };
    delta_ms <= lead_ms - COMMIT_GUARD_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_pts(pts: i64) -> [u8; 5] {
        [
            0x20 | ((((pts >> 30) & 0x07) as u8) << 1) | 1,
            ((pts >> 22) & 0xff) as u8,
            ((((pts >> 15) & 0x7f) as u8) << 1) | 1,
            ((pts >> 7) & 0xff) as u8,
            (((pts & 0x7f) as u8) << 1) | 1,
        ]
    }

    fn ts_pes_packet(pid: u16, stream_id: u8, pts: i64) -> [u8; 188] {
        let mut packet = [0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = 0x40 | ((pid >> 8) & 0x1f) as u8;
        packet[2] = pid as u8;
        packet[3] = 0x10;
        let payload = &mut packet[4..];
        payload[0] = 0;
        payload[1] = 0;
        payload[2] = 1;
        payload[3] = stream_id;
        payload[4] = 0;
        payload[5] = 0;
        payload[6] = 0x80;
        payload[7] = 0x80; // PTS only
        payload[8] = 5;
        payload[9..14].copy_from_slice(&encode_pts(pts));
        if stream_id == 0xE0 {
            payload[14..18].copy_from_slice(&[0, 0, 1, 0x67]);
        }
        packet
    }

    #[test]
    fn parses_pes_pts_and_rejects_bad_markers() {
        let pts = 123_456_789i64;
        let bytes = encode_pts(pts);
        assert_eq!(parse_pts(&bytes), Some(pts));
        let mut bad = bytes;
        bad[2] &= !1;
        assert_eq!(parse_pts(&bad), None);
        assert_eq!(parse_pts(&[0; 4]), None);

        let mut info = ScanInfo::default();
        let video = ts_pes_packet(0x100, 0xE0, 90_000);
        info.observe_packet(0, &video);
        assert_eq!(info.video_pes, 1);
        assert_eq!(info.video_pid, Some(0x100));
        assert_eq!(info.latest_video_pts, Some(90_000));
        assert!(!info.discontinuity);
    }

    #[test]
    fn scan_detects_discontinuity_and_keeps_only_complete_pes_ranges() {
        let mut info = ScanInfo::default();
        // 两个完整 PES：第 1 个 PES 保留，最后一个 PES 单独去掉。
        info.observe_packet(0, &ts_pes_packet(0x100, 0xE0, 900_000));
        info.observe_packet(188, &ts_pes_packet(0x101, 0xC0, 900_000));
        info.observe_packet(376, &ts_pes_packet(0x100, 0xE0, 960_000));
        info.observe_packet(564, &ts_pes_packet(0x101, 0xC0, 960_000));
        assert!(info.has_complete_video());
        assert!(info.has_complete_audio());
        assert!(info.keeps_packet(0x100, 0));
        assert!(!info.keeps_packet(0x100, 376));
        assert!(info.keeps_packet(0x101, 188));
        assert!(!info.keeps_packet(0x101, 564));
        assert!(!info.discontinuity);
        assert_eq!(info.keyframe_offset, Some(0));
        assert_eq!(info.video_start_pts(), Some(900_000));

        // 时间戳向后跳变超过 2 秒必须标记异常。
        info.observe_packet(752, &ts_pes_packet(0x100, 0xE0, 690_000));
        assert!(info.discontinuity);
        assert!(info.keeps_packet(0x100, 0));
        assert!(info.keeps_packet(0x100, 376));
        assert!(!info.keeps_packet(0x100, 752));
    }

    #[test]
    fn partial_single_track_windows_expand_at_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("trial.ts");
        let out = dir.path().join("filtered.ts");
        // 首尾均有超过 1 MiB 的视频，音频 PES 仅在中间，两轨均有完整 PES。
        let mut file = File::create(&src).unwrap();
        let continuation = ts_continuation(0x100, &[0xaa; 184]);
        for i in 0..2 {
            file.write_all(&ts_pes_packet(0x100, 0xe0, i * 90_000))
                .unwrap();
            for _ in 0..5800 {
                file.write_all(&continuation).unwrap();
            }
            if i == 0 {
                for pts in [0, 90_000] {
                    file.write_all(&ts_pes_packet(0x101, 0xc0, pts)).unwrap();
                }
            }
        }
        drop(file);
        let len = src.metadata().unwrap().len();
        for tail in [false, true] {
            let bounds = if tail {
                slice_bounds_tail
            } else {
                slice_bounds_head
            };
            let (start, end) = bounds(len, INITIAL_SLICE_BYTES);
            let first = prepare_filtered_slice(&src, start, end, &out, false, tail).unwrap();
            assert_eq!(first.scan.audio_pes, 0);
            assert!(first.output.is_none());
            check_scan_errors(&first.scan, false, false).unwrap();
            let next = next_slice_budget(end - start, WINDOW_MS, 0, len).unwrap();
            let (start, end) = bounds(len, next);
            let expanded = prepare_filtered_slice(&src, start, end, &out, false, tail).unwrap();
            assert!(expanded.scan.audio_pes > 0);
            check_scan_errors(&expanded.scan, false, false).unwrap();
            let full = prepare_filtered_slice(&src, 0, len, &out, false, tail).unwrap();
            assert!(full.output.is_some());
            assert_eq!(estimated_coverage_ms(&full.scan), Some(1000));
        }
    }

    #[test]
    fn single_track_can_wait_only_while_growing_and_within_budget() {
        for id in [0xe0, 0xc0] {
            let mut scan = ScanInfo::default();
            scan.observe_packet(0, &ts_pes_packet(0x100, id, 90_000));
            assert_eq!(estimated_coverage_ms(&scan), None);
            assert_eq!(
                check_scan_errors(&scan, true, false).unwrap_err().kind,
                Failure::Temporary
            );
            assert_eq!(
                check_scan_errors(&scan, false, true).unwrap_err().kind,
                Failure::Unsafe
            );
            scan.keep_last = true;
            check_scan_errors(&scan, false, false).unwrap();
            assert_eq!(
                check_scan_errors(&scan, true, false).unwrap_err().kind,
                Failure::Unsafe
            );
        }
    }

    #[test]
    fn partial_windows_never_hide_corruption_or_pid_conflicts() {
        for scan in [
            ScanInfo {
                sync_bad: true,
                ..Default::default()
            },
            ScanInfo {
                ambiguous_pid: true,
                ..Default::default()
            },
            ScanInfo {
                discontinuity: true,
                ..Default::default()
            },
        ] {
            assert_eq!(
                check_scan_errors(&scan, false, false).unwrap_err().kind,
                Failure::Unsafe
            );
        }
    }

    #[test]
    fn start_codes_survive_all_packet_splits_but_not_a_new_pes() {
        for header in [0x67, 0x42] {
            for zeros in [2, 3, 300] {
                let mut bytes = vec![0; zeros];
                bytes.extend_from_slice(&[1, header]);
                for split in 0..=bytes.len() {
                    let mut scanner = SpsScanner::default();
                    scanner.feed(&bytes[..split]);
                    scanner.feed(&bytes[split..]);
                    assert!(scanner.found);
                    scanner.reset();
                    scanner.feed(&[0, 0, 1]);
                    scanner.reset();
                    scanner.feed(&[header, 0, 0, 3, 1, header, 0, 1, header]);
                    assert!(!scanner.found);
                }
            }
        }
    }

    #[tokio::test]
    async fn expired_deadline_does_not_start_a_probe() {
        let result = prove(Path::new("old"), Path::new("new"), Instant::now()).await;
        assert!(matches!(result, Err(Failure::Temporary)));
    }

    #[test]
    fn slice_budget_is_adaptive_and_bounded() {
        let len = TS_PACKET * 1_000_000;
        for (start, end) in [
            slice_bounds_head(len, MAX_SLICE_BYTES),
            slice_bounds_tail(len, MAX_SLICE_BYTES),
        ] {
            assert!(end - start <= MAX_SLICE_BYTES);
            assert!(end - start > MAX_SLICE_BYTES - TS_PACKET);
            assert_eq!(start % TS_PACKET + end % TS_PACKET, 0);
        }
        assert_eq!(next_slice_budget(0, 20_000, 0, 100), None);
        let next = next_slice_budget(1_000_000, 20_000, 2_000, 100_000_000).expect("should grow");
        assert!(next > 1_000_000);
        assert!(next <= MAX_SLICE_BYTES);
        // 4s 媒体约需 10MB，下一轮至少覆盖 20s，还要有额外余量。
        assert!(next >= 10_000_000);
        assert_eq!(
            next_slice_budget(MAX_SLICE_BYTES, 20_000, 1_000, 100_000_000),
            None
        );
        assert_eq!(next_slice_budget(100, 20_000, 0, 100), None);
    }

    #[test]
    fn window_trimming_keeps_tail_for_old_and_head_for_new() {
        let mut old_audio: Vec<u8> = (0..20_000 * AUDIO_BYTES_PER_MS)
            .map(|v| (v % 251) as u8)
            .collect();
        let old_audio_len = old_audio.len();
        let mut old_video = vec![1u8; 200 * VIDEO_BYTES_PER_FRAME];
        trim_old_window(&mut old_audio, &mut old_video);
        assert_eq!(old_audio.len(), WINDOW_MS as usize * AUDIO_BYTES_PER_MS);
        assert_eq!(
            old_audio,
            (5_000 * AUDIO_BYTES_PER_MS..20_000 * AUDIO_BYTES_PER_MS)
                .map(|v| (v % 251) as u8)
                .collect::<Vec<_>>()
        );
        assert_eq!(old_video.len(), 150 * VIDEO_BYTES_PER_FRAME);
        assert!(old_audio.len() < old_audio_len);

        let mut new_audio: Vec<u8> = (0..20_000 * AUDIO_BYTES_PER_MS)
            .map(|v| (v % 251) as u8)
            .collect();
        let mut new_video: Vec<u8> = (0..200 * VIDEO_BYTES_PER_FRAME)
            .map(|i| (i % 251) as u8)
            .collect();
        let expected_video = new_video[..150 * VIDEO_BYTES_PER_FRAME].to_vec();
        trim_new_window(&mut new_audio, &mut new_video);
        assert_eq!(new_audio.len(), WINDOW_MS as usize * AUDIO_BYTES_PER_MS);
        assert_eq!(
            new_audio,
            (0..15_000 * AUDIO_BYTES_PER_MS)
                .map(|v| (v % 251) as u8)
                .collect::<Vec<_>>()
        );
        assert_eq!(new_video, expected_video);
    }

    #[test]
    fn commit_progress_reserves_guard_and_rejects_rewind() {
        let sec = PTS_TICKS_PER_SEC;
        assert_eq!(pts_delta_ms(sec, sec), Some(0));
        assert_eq!(pts_delta_ms(sec, sec + sec), Some(1_000));
        assert_eq!(pts_delta_ms(sec, sec - 1), None);
        assert!(progress_within_lead(sec, sec, MIN_ADVANCE_MS));
        let allowed = MIN_ADVANCE_MS - COMMIT_GUARD_MS;
        assert!(progress_within_lead(
            sec,
            sec + allowed * 90,
            MIN_ADVANCE_MS
        ));
        assert!(!progress_within_lead(
            sec,
            sec + (allowed + 1) * 90,
            MIN_ADVANCE_MS
        ));
        assert!(!progress_within_lead(sec, sec - 90, 10_000));
    }

    #[test]
    fn piecewise_pts_parse_matches_roundtrip_ranges() {
        for pts in [0i64, 1, 89_999, 90_000, 858_993_459, 8_589_934_591] {
            assert_eq!(parse_pts(&encode_pts(pts)), Some(pts));
        }
    }

    fn ts_continuation(pid: u16, bytes: &[u8]) -> [u8; 188] {
        let mut packet = [0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = ((pid >> 8) & 0x1f) as u8;
        packet[2] = pid as u8;
        packet[3] = 0x10;
        let n = bytes.len().min(184);
        packet[4..4 + n].copy_from_slice(&bytes[..n]);
        packet
    }

    #[test]
    fn sps_scanner_finds_keyframe_across_ts_packets() {
        let mut info = ScanInfo::default();
        let mut first = ts_pes_packet(0x100, 0xE0, 90_000);
        // PES 起始包本身不带 SPS（SPS 在后续 TS 包里），模拟含长 SEI 的首帧。
        first[4 + 14..4 + 18].fill(0xff);
        info.observe_packet(0, &first);
        assert_eq!(info.keyframe_offset, None);
        let mut continuation = vec![0u8; 20];
        continuation[0] = 0;
        continuation[1] = 0;
        continuation[2] = 1;
        continuation[3] = 0x67;
        info.observe_packet(188, &ts_continuation(0x100, &continuation));
        assert_eq!(info.keyframe_offset, Some(0));
        let audio = ts_pes_packet(0x101, 0xC0, 90_000);
        info.observe_packet(376, &audio);
        let next_video = ts_pes_packet(0x100, 0xE0, 96_000);
        info.observe_packet(564, &next_video);
        let next_audio = ts_pes_packet(0x101, 0xC0, 96_000);
        info.observe_packet(752, &next_audio);
        assert!(info.has_complete_video());
        assert!(info.has_complete_audio());
        assert_eq!(info.video_start_pts(), Some(90_000));
        assert_eq!(info.audio_start_pts(), Some(90_000));
    }

    #[test]
    fn track_alignment_uses_pts_and_crops_to_common_frames() {
        // 视频 5s，音频 PTS 早 20ms、解码时长 4.98s；对齐后共同尾长 4.9s。
        let video = vec![7u8; 50 * VIDEO_BYTES_PER_FRAME];
        let mut audio: Vec<u8> = (0..(4_980u16 * 8)).flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(audio.len(), 4_980 * AUDIO_BYTES_PER_MS);
        let aligned = align_decoded_tracks(
            std::mem::take(&mut audio),
            video,
            Some(180_000 - 1_800),
            Some(180_000),
        )
        .expect("应能对齐");
        assert_eq!(aligned.audio_end_ms, 4_960);
        assert_eq!(aligned.video_end_ms, 5_000);
        assert_eq!(aligned.target_ms, 4_900);
        assert_eq!(aligned.audio.len(), 4_900 * AUDIO_BYTES_PER_MS);
        assert_eq!(aligned.video.len(), 49 * VIDEO_BYTES_PER_FRAME);
        // 删掉音频开头 20ms（320 字节 = 160 个采样）。
        assert_eq!(&aligned.audio[..2], &160u16.to_le_bytes());

        // 音频比视频晚 250ms 时不丢内容，只把视频起点对齐到下一 100ms 帧。
        let video = vec![9u8; 50 * VIDEO_BYTES_PER_FRAME];
        let audio = vec![0u8; 5_000 * AUDIO_BYTES_PER_MS];
        let aligned = align_decoded_tracks(audio, video, Some(90_000 + 22_500), Some(90_000))
            .expect("应能对齐");
        assert_eq!(aligned.video_end_ms, 4_700);
        assert_eq!(aligned.target_ms, 4_700);
    }

    /// 显式真实媒体验证入口：必须设置两个环境变量，绝不默认通过。
    #[tokio::test]
    #[ignore = "需要真实录制分片与 FFmpeg；请设置 OMNIREC_ALIGNMENT_OLD 和 OMNIREC_ALIGNMENT_NEW"]
    async fn real_recording_entries_can_take_over() {
        let old = std::env::var_os("OMNIREC_ALIGNMENT_OLD")
            .expect("必须设置 OMNIREC_ALIGNMENT_OLD 为旧录制 source_path 基名");
        let new = std::env::var_os("OMNIREC_ALIGNMENT_NEW")
            .expect("必须设置 OMNIREC_ALIGNMENT_NEW 为试录 source_path 基名");
        let old = PathBuf::from(old);
        let new = PathBuf::from(new);
        assert!(!old.as_os_str().is_empty(), "旧录制基名不能为空");
        assert!(!new.as_os_str().is_empty(), "试录基名不能为空");
        let deadline = Instant::now() + Duration::from_secs(10);
        let proof = prove(&old, &new, deadline)
            .await
            .expect("真实在线窗口应能证明可安全接管");
        assert!(
            proof.overlap_ms >= 1_200,
            "重合时长过短: {}",
            proof.overlap_ms
        );
        assert!(proof.still_valid(), "提交前最后复查应通过");
        eprintln!("overlap_ms={}", proof.overlap_ms);
    }
}
