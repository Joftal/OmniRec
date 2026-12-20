//! D7 主动画质交接：在不中断健康旧流的前提下独立试录一次，证明双轨接缝后才切换。
//!
//! 安全边界：
//! - 只允许同编码、同源流格式的交接；证据不足或旧流在比对期间仍在增长时一律放弃；
//! - 试录写入 `TrialOutput` 独立目录，旧进程继续写正式分片，watcher 保持运行；
//! - 仅在完整证明 `Partial` 双轨切点、音视频均越过重叠区且新子进程仍存活后，
//!   才发布并接管新进程、回收旧进程；任何失败都回收试录子进程，旧录像保持原样。

use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant, SystemTime};

use super::*;

/// 试录与证明总时限；试录超过该时间仍未得到可靠切点就放弃。
const TRIAL_DEADLINE: Duration = Duration::from_secs(10);
const TRIAL_POLL: Duration = Duration::from_millis(100);
/// 试录至少需要写出的音视频时间，避免只拿到文件头/单帧就进入接缝证明。
const MIN_TRACK_PRELIM_US: i64 = 200_000;
/// 连续两次采样间两轨至少前进的时长。
const MIN_TRACK_STEP_US: i64 = 10_000;
/// 切点之外两轨都必须有可靠的新内容，不能只有视频前进而音频仍停在旧尾。
const MIN_TRACK_AFTER_OVERLAP_US: i64 = 20_000;
const MAX_AUDIO_SHIFT_US: i64 = 500_000;
const TRACK_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CHILD_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// 旧录像分片目录的轻量快照：片号清单 + 最后一片元数据。
/// 任一字段变化都说明证明期间旧流仍在写，先前比较结果不可复用。
#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordingStamp {
    parts: Vec<u32>,
    last_len: u64,
    last_modified: Option<SystemTime>,
}

impl RecordingStamp {
    fn capture(path: &Path) -> io::Result<Self> {
        let mut parts: Vec<u32> = segment::try_collect_parts(path)?
            .iter()
            .filter_map(|part| segment::part_index(part))
            .collect();
        parts.sort_unstable();
        parts.dedup();
        let Some(&last) = parts.last() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "旧录像没有可比较的分片",
            ));
        };
        let last_path = PathBuf::from(segment::part_name(path, last));
        let meta = std::fs::metadata(&last_path)?;
        if meta.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "旧录像最后分片为空",
            ));
        }
        Ok(Self {
            parts,
            last_len: meta.len(),
            last_modified: meta.modified().ok(),
        })
    }

    fn last_index(&self) -> Option<u32> {
        self.parts.last().copied()
    }
}

async fn capture_stamp(path: PathBuf) -> io::Result<RecordingStamp> {
    tokio::task::spawn_blocking(move || RecordingStamp::capture(&path))
        .await
        .map_err(io::Error::other)?
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    ma.dev() == mb.dev()
        && ma.ino() == mb.ino()
        && ma.len() == mb.len()
        && ma.modified().ok() == mb.modified().ok()
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    ma.len() == mb.len() && ma.modified().ok() == mb.modified().ok()
}

fn same_file_stamp(path: &Path, stamp: &RecordingStamp) -> bool {
    let Some(last) = stamp.last_index() else {
        return false;
    };
    let last_path = PathBuf::from(segment::part_name(path, last));
    std::fs::metadata(last_path).is_ok_and(|meta| {
        meta.len() == stamp.last_len
            && meta.modified().ok() == stamp.last_modified
            && meta.len() > 0
    })
}

/// 只比较影响交接的字段，绝不保留序列化的整份设置或凭据。
#[derive(PartialEq, Eq)]
struct HandoffFingerprint {
    started_at: Option<i64>,
    generation: u64,
    monitor_paused: bool,
    auto_record: bool,
    prefs: StreamPrefs,
    line: Option<String>,
}
impl HandoffFingerprint {
    fn capture(rec: &Recorder, id: &str, _platform: &str, a: &AcquiredMedia) -> Option<Self> {
        let room = rec.db.get_room(id).ok()??;
        if room.removed_at.is_some() || !room.is_live || !a.routed.current() || !a.media.current() {
            return None;
        }
        let prefs = rec.effective_start_settings(&room).2;
        if room.record_line != a.preferred_line || prefs != a.prefs {
            return None;
        }
        Some(Self {
            started_at: room.started_at,
            generation: rec
                .room_start_gate(id)
                .removed_generation
                .load(Ordering::SeqCst),
            monitor_paused: room.monitor_paused,
            auto_record: room.auto_record,
            prefs,
            line: room.record_line,
        })
    }
    fn matches(&self, rec: &Recorder, id: &str, platform: &str, a: &AcquiredMedia) -> bool {
        Self::capture(rec, id, platform, a).as_ref() == Some(self)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TrackProgress {
    video_first_us: Option<i64>,
    video_last_us: Option<i64>,
    audio_first_us: Option<i64>,
    audio_last_us: Option<i64>,
    video_packets: u64,
    audio_packets: u64,
    /// 新分片按时间最早的视频包是否为可独立解码的关键帧。
    video_starts_keyframe: bool,
}

impl TrackProgress {
    fn advanced_from(&self, prev: &Self, min_step_us: i64) -> bool {
        let step = |cur: Option<i64>, old: Option<i64>| match (cur, old) {
            (Some(cur), Some(old)) => cur.saturating_sub(old) >= min_step_us,
            _ => false,
        };
        step(self.video_last_us, prev.video_last_us) && step(self.audio_last_us, prev.audio_last_us)
    }
}

fn parse_time_us(value: &serde_json::Value) -> Option<i64> {
    let seconds = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        serde_json::Value::String(raw) => raw.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !seconds.is_finite() {
        return None;
    }
    Some((seconds * 1_000_000.0).round() as i64)
}

fn parse_trial_tracks(bytes: &[u8]) -> Option<TrackProgress> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let mut kinds = HashMap::new();
    for stream in value.get("streams")?.as_array()? {
        let index = stream.get("index")?.as_u64()?;
        let kind = stream.get("codec_type")?.as_str()?;
        if kind == "video" || kind == "audio" {
            kinds.insert(index, kind == "video");
        }
    }
    let packets = value.get("packets")?.as_array()?;
    let mut out = TrackProgress::default();
    for packet in packets {
        let Some(index) = packet.get("stream_index").and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(&is_video) = kinds.get(&index) else {
            continue;
        };
        let Some(ts) = packet
            .get("dts_time")
            .and_then(parse_time_us)
            .or_else(|| packet.get("pts_time").and_then(parse_time_us))
        else {
            continue;
        };
        let key = packet
            .get("flags")
            .and_then(|v| v.as_str())
            .is_some_and(|flags| flags.contains('K'));
        if is_video {
            if out.video_packets == 0 {
                out.video_first_us = Some(ts);
                out.video_starts_keyframe = key;
            }
            out.video_packets += 1;
            out.video_first_us = Some(out.video_first_us.map_or(ts, |first| first.min(ts)));
            out.video_last_us = Some(out.video_last_us.map_or(ts, |last| last.max(ts)));
        } else {
            if out.audio_packets == 0 {
                out.audio_first_us = Some(ts);
            }
            out.audio_packets += 1;
            out.audio_first_us = Some(out.audio_first_us.map_or(ts, |first| first.min(ts)));
            out.audio_last_us = Some(out.audio_last_us.map_or(ts, |last| last.max(ts)));
        }
    }
    if out.video_packets == 0 || out.audio_packets == 0 {
        return None;
    }
    Some(out)
}

async fn probe_trial_tracks(file: &Path, timeout: Duration) -> Option<TrackProgress> {
    if timeout.is_zero() || !file.is_file() {
        return None;
    }
    let probe = crate::ffmpeg::probe_binary_async().await?;
    let mut command = crate::process::background_async(probe.as_str());
    command.args([
        "-v",
        "error",
        "-f",
        "mpegts",
        "-show_entries",
        "stream=index,codec_type:packet=stream_index,flags,dts_time,pts_time",
        "-of",
        "json",
    ]);
    command.arg(file);
    let output = crate::process::media_probe(&mut command, timeout)
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_trial_tracks(&output.stdout)
}

/// 校验 overlap 的 `Partial` 结论是否给出可独立解码、双轨都已越过重叠区的切点。
fn validate_cut_proof(
    cut: &overlap::Cut,
    old_last: u32,
    new_part: u32,
    tracks: &TrackProgress,
) -> Result<(), &'static str> {
    if cut.old_part != old_last || cut.new_part != new_part {
        return Err("cut_part_mismatch");
    }
    if cut.overlap_ms <= 0 {
        return Err("cut_timing_invalid");
    }
    if cut.audio_shift_us.saturating_abs() > MAX_AUDIO_SHIFT_US {
        return Err("audio_shift_too_large");
    }
    // overlap 已核对新片首包与旧切点关键帧；这里再用独立探测确认新片确实从关键帧起，
    // 且两轨都真实写出重叠区之外的新包，排除只有视频前进、音频仍在旧尾的情况。
    if !tracks.video_starts_keyframe {
        return Err("trial_video_not_keyframe");
    }
    let overlap_us = cut.overlap_ms.saturating_mul(1000);
    let video_last = tracks
        .video_last_us
        .ok_or("missing_trial_video")?
        .saturating_sub(tracks.video_first_us.ok_or("missing_trial_video")?);
    let audio_last = tracks
        .audio_last_us
        .ok_or("missing_trial_audio")?
        .saturating_sub(tracks.audio_first_us.ok_or("missing_trial_audio")?);
    if video_last <= overlap_us.saturating_add(MIN_TRACK_AFTER_OVERLAP_US) {
        return Err("trial_video_not_advanced");
    }
    if audio_last <= overlap_us.saturating_add(MIN_TRACK_AFTER_OVERLAP_US) {
        return Err("trial_audio_not_advanced");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProofFailure {
    OldUnstable,
    ToolOrTimeout,
    NoPartial,
    UnsafeCut(&'static str),
}

/// 尝试基于当前旧尾与新试录分片得到可靠双轨 `Partial` 证明。
/// 仅把旧最后一片以硬链接放进试录目录供 overlap 只读比较；任何结果都会先移除私有旧链。
async fn prove_alignment(
    trial_base: &Path,
    old_source: &Path,
    old_last: u32,
    new_part: u32,
    deadline: Instant,
    tracks: &TrackProgress,
) -> Result<(overlap::Cut, RecordingStamp), ProofFailure> {
    let before = capture_stamp(old_source.to_path_buf())
        .await
        .map_err(|_| ProofFailure::OldUnstable)?;
    if before.last_index() != Some(old_last) || !same_file_stamp(old_source, &before) {
        return Err(ProofFailure::OldUnstable);
    }
    let old_source_part = PathBuf::from(segment::part_name(old_source, old_last));
    let old_link = PathBuf::from(segment::part_name(trial_base, old_last));

    std::fs::hard_link(&old_source_part, &old_link).map_err(|_| ProofFailure::OldUnstable)?;

    let outcome = async {
        let after_link = capture_stamp(old_source.to_path_buf())
            .await
            .map_err(|_| ProofFailure::OldUnstable)?;
        if after_link != before || !same_file(&old_source_part, &old_link) {
            return Err(ProofFailure::OldUnstable);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProofFailure::ToolOrTimeout);
        }
        let report = match tokio::time::timeout(
            remaining,
            overlap::inspect_detailed(trial_base, &[old_last], new_part, false),
        )
        .await
        {
            Ok(report) => report,
            Err(_) => return Err(ProofFailure::ToolOrTimeout),
        };
        let after_proof = capture_stamp(old_source.to_path_buf())
            .await
            .map_err(|_| ProofFailure::OldUnstable)?;
        if after_proof != before || !same_file(&old_source_part, &old_link) {
            return Err(ProofFailure::OldUnstable);
        }
        match report.decision {
            overlap::Decision::Partial(cut) => validate_cut_proof(&cut, old_last, new_part, tracks)
                .map(|_| (cut, before))
                .map_err(ProofFailure::UnsafeCut),
            overlap::Decision::Unknown => Err(ProofFailure::NoPartial),
            _ => Err(ProofFailure::NoPartial),
        }
    }
    .await;

    let removed = std::fs::remove_file(&old_link);
    if removed.is_err() && old_link.exists() {
        return Err(ProofFailure::OldUnstable);
    }
    outcome
}

async fn reap_trial_child(mut child: Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(CHILD_REAP_TIMEOUT, child.wait()).await;
}

fn trial_child_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn old_child_alive(active: &mut Active) -> bool {
    active.child.as_mut().is_some_and(trial_child_alive)
}

struct ActiveSnapshot {
    path: PathBuf,
    codec: Option<Codec>,
    format: StreamFormat,
    platform: String,
    segment_secs: u32,
    restarts: u32,
    plan_qn: u32,
    process_seq: u32,
}

impl Recorder {
    /// 校验旧会话仍可接管并返回快照；调用方不得在持锁期间 await。
    fn handoff_precheck(
        &self,
        room_id: &str,
        session_id: &str,
        process_seq: u64,
        candidate: &StreamCandidate,
    ) -> Option<ActiveSnapshot> {
        // 待核实/已确认换场期间暂缓把新场接进旧片的画质试切。
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            return None;
        }
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let active = inner.get_mut(room_id)?;
        if active.recording.session_id != session_id
            || u64::from(active.process_seq) != process_seq
            || active.stop_reason.is_some()
            || active.upgrading
            || active.wait.is_some()
            || active.pending_respawn.is_some()
            || active.pending_settings.is_some()
            || !active.confirmed_media
            || !old_child_alive(active)
        {
            return None;
        }
        if container_changed(
            active.codec,
            candidate.codec,
            active.format,
            candidate.format,
        ) {
            return None;
        }
        Some(ActiveSnapshot {
            path: PathBuf::from(&active.recording.file_path),
            codec: active.codec,
            format: active.format,
            platform: active.platform.clone(),
            segment_secs: active.split.segment_secs.max(1),
            restarts: active.restarts,
            plan_qn: active.plan_qn,
            process_seq: active.process_seq,
        })
    }

    /// 统计与旧文件状态复查；任何非当前会话/改动都返回 false。
    fn handoff_state_unchanged(
        &self,
        room_id: &str,
        snap: &ActiveSnapshot,
        session_id: &str,
        process_seq: u64,
        fingerprint: &HandoffFingerprint,
        acquired: &AcquiredMedia,
    ) -> bool {
        if self.is_shutting_down() || self.room_removed(room_id) {
            return false;
        }
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            return false;
        }
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return false;
            };
            if active.recording.session_id != session_id
                || u64::from(active.process_seq) != process_seq
                || active.process_seq != snap.process_seq
                || active.stop_reason.is_some()
                || active.upgrading
                || active.wait.is_some()
                || active.pending_respawn.is_some()
                || active.pending_settings.is_some()
                || !old_child_alive(active)
            {
                return false;
            }
        }
        fingerprint.matches(self, room_id, &snap.platform, acquired)
    }

    /// D7 主动画质交接：同编码/同源流格式下独立试录并证明双轨接缝，成功后替换进程。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_quality_handoff(
        self: &Arc<Self>,
        broker: &StreamBroker,
        room_id: &str,
        session_id: &str,
        process_seq: u64,
        acquired: AcquiredMedia,
    ) -> restoration::Handoff {
        use restoration::Handoff;

        // 不具备原子交接能力时不并行拉取。
        if !cfg!(unix) {
            return Handoff::Deferred;
        }
        let deadline = Instant::now() + TRIAL_DEADLINE;
        let upgrade_lock = self
            .upgrade_locks
            .lock()
            .expect("升级锁被污染")
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
        let Ok(_upgrade_guard) = upgrade_lock.try_lock() else {
            return Handoff::RetryLater;
        };

        // 试录期间可能持有子进程/试录目录/旧硬链接，统一在外层回收，确保所有中止路径干净。
        let mut trial_child: Option<Child> = None;
        let mut trial_output: Option<trial_output::TrialOutput> = None;

        let mut marker_rollback: Option<(PathBuf, Option<Vec<u8>>)> = None;

        let outcome: Handoff = 'run: {
            if self.is_shutting_down() || self.room_removed(room_id) {
                break 'run Handoff::Deferred;
            }
            if broker.recording_backoff(room_id).is_some() {
                break 'run Handoff::RetryLater;
            }
            let Some(snap) =
                self.handoff_precheck(room_id, session_id, process_seq, &acquired.candidate)
            else {
                break 'run Handoff::Deferred;
            };
            if !acquired.routed.current() || !acquired.media.current() {
                break 'run Handoff::RetryLater;
            }
            // 平台未提供旧 codec 时用旧分片探测；无法确认同编码/同源流格式就绝不并行试录。
            if !respawn_media_compatible(snap.codec, snap.format, &acquired.candidate, &snap.path)
                .await
            {
                break 'run Handoff::Deferred;
            }
            let Some(fingerprint) =
                HandoffFingerprint::capture(self, room_id, &snap.platform, &acquired)
            else {
                break 'run Handoff::Deferred;
            };
            if self.session_disk_status(&snap.path).await != crate::disk::DiskStatus::Ready {
                break 'run Handoff::Deferred;
            }
            // 先确认旧录像至少有一个可比较分片并确定新片号；试录独立目录绝不复用旧片号。
            let old_stamp = match capture_stamp(snap.path.clone()).await {
                Ok(stamp) => stamp,
                Err(_) => break 'run Handoff::Deferred,
            };
            let Some(old_last) = old_stamp.last_index() else {
                break 'run Handoff::Deferred;
            };
            if old_last == u32::MAX {
                break 'run Handoff::Deferred;
            }
            let start_number = old_last + 1;

            let trial = match trial_output::TrialOutput::new(&snap.path, start_number) {
                Ok(trial) => trial,
                Err(_) => break 'run Handoff::Deferred,
            };
            let trial_base = trial.path().to_path_buf();
            let trial_first = trial.first();
            let (child, progress, stderr_tail) = match spawn_recording_child(
                &trial_base,
                &acquired.media.url,
                &acquired.media.headers,
                Some(&acquired.media),
                start_number,
                snap.segment_secs,
                true,
            ) {
                Ok(spawned) => spawned,
                Err(err) => {
                    tracing::debug!(room_id, %err, "主动画质交接试录启动失败");
                    break 'run if err.kind() == io::ErrorKind::NotFound {
                        Handoff::Deferred
                    } else {
                        Handoff::RetryLater
                    };
                }
            };
            trial_child = Some(child);
            trial_output = Some(trial);

            // 旧流继续写入正式分片；这里只观察试录，不触碰 Active 或 watcher。
            let mut previous_tracks: Option<TrackProgress> = None;
            let mut ready_tracks: Option<TrackProgress> = None;
            let mut last_state_check = Instant::now();
            while ready_tracks.is_none() {
                if Instant::now() >= deadline {
                    break 'run Handoff::Deferred;
                }
                if !trial_child.as_mut().is_some_and(trial_child_alive) {
                    note_recording_denial(broker, room_id, &acquired.media, &stderr_tail);
                    break 'run Handoff::Deferred;
                }
                if last_state_check.elapsed() >= Duration::from_millis(400) {
                    last_state_check = Instant::now();
                    if broker.recording_backoff(room_id).is_some() {
                        break 'run Handoff::RetryLater;
                    }
                    if !self.handoff_state_unchanged(
                        room_id,
                        &snap,
                        session_id,
                        process_seq,
                        &fingerprint,
                        &acquired,
                    ) {
                        break 'run Handoff::Deferred;
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                let probe_timeout = remaining.min(TRACK_PROBE_TIMEOUT);
                if let Some(tracks) = probe_trial_tracks(&trial_first, probe_timeout).await {
                    let long_enough = tracks
                        .video_last_us
                        .is_some_and(|last| last >= MIN_TRACK_PRELIM_US)
                        && tracks
                            .audio_last_us
                            .is_some_and(|last| last >= MIN_TRACK_PRELIM_US);
                    if let Some(prev) = previous_tracks {
                        if progress.elapsed_ms() > 0
                            && long_enough
                            && tracks.advanced_from(&prev, MIN_TRACK_STEP_US)
                        {
                            ready_tracks = Some(tracks);
                            break;
                        }
                        if tracks.video_last_us > prev.video_last_us
                            || tracks.audio_last_us > prev.audio_last_us
                        {
                            previous_tracks = Some(tracks);
                        }
                    } else if long_enough {
                        previous_tracks = Some(tracks);
                    }
                }
                let sleep = deadline
                    .saturating_duration_since(Instant::now())
                    .min(TRIAL_POLL);
                if sleep.is_zero() {
                    break 'run Handoff::Deferred;
                }
                tokio::time::sleep(sleep).await;
            }
            let Some(tracks) = ready_tracks else {
                break 'run Handoff::Deferred;
            };
            if !trial_child.as_mut().is_some_and(trial_child_alive) || progress.elapsed_ms() <= 0 {
                note_recording_denial(broker, room_id, &acquired.media, &stderr_tail);
                break 'run Handoff::Deferred;
            }
            if !self.handoff_state_unchanged(
                room_id,
                &snap,
                session_id,
                process_seq,
                &fingerprint,
                &acquired,
            ) {
                break 'run Handoff::Deferred;
            }

            // 私有旧片硬链接只用于 overlap 只读比较；prove_alignment 内任何结果都会移除它。
            let proof = prove_alignment(
                &trial_base,
                &snap.path,
                old_last,
                start_number,
                deadline,
                &tracks,
            )
            .await;
            let (cut, verified) = match proof {
                Ok(cut) => cut,
                Err(reason) => {
                    tracing::debug!(
                        room_id,
                        old_last,
                        start_number,
                        ?reason,
                        "主动画质交接未能证明可靠接缝，保留旧流"
                    );
                    if reason == ProofFailure::OldUnstable {
                        // 旧尾仍在增长时结果不可信，交由调用方稍后再查。
                        // D7 仍保持旧连接不动。
                        break 'run Handoff::Deferred;
                    }
                    break 'run Handoff::Deferred;
                }
            };
            if !self.handoff_state_unchanged(
                room_id,
                &snap,
                session_id,
                process_seq,
                &fingerprint,
                &acquired,
            ) {
                break 'run Handoff::Deferred;
            }
            tracing::info!(
                room_id,
                old_last,
                new_part = start_number,
                overlap_ms = cut.overlap_ms,
                keep_video = cut.keep_video,
                keep_audio = cut.keep_audio,
                "主动画质交接试录已证明双轨切点，准备接管"
            );

            // 交接失败必须仍能回到原连接。所有可失败的文件操作都在停止旧进程前完成。
            let gate = self.room_start_gate(room_id);
            let Ok(_serial) = gate.serial.try_lock() else {
                break 'run Handoff::RetryLater;
            };
            let Ok(_launch) = self.child_launches.try_read() else {
                break 'run Handoff::RetryLater;
            };
            let Ok(_commit) = gate.commit.try_lock() else {
                break 'run Handoff::RetryLater;
            };
            if Instant::now() >= deadline
                || self.session_disk_status(&snap.path).await != crate::disk::DiskStatus::Ready
                || !self.handoff_state_unchanged(
                    room_id,
                    &snap,
                    session_id,
                    process_seq,
                    &fingerprint,
                    &acquired,
                )
                || broker.recording_backoff(room_id).is_some()
            {
                break 'run Handoff::Deferred;
            }
            let baseline = match try_scan_parts(&snap.path) {
                Ok(scan) if scan.last_part == Some(old_last) => scan.bytes,
                _ => break 'run Handoff::Deferred,
            };
            let marker = std::fs::read(pid_file(&snap.path)).ok();
            if write_pid_file(&snap.path, trial_child.as_ref().and_then(Child::id)).is_err() {
                break 'run Handoff::Deferred;
            }
            marker_rollback = Some((snap.path.clone(), marker));
            if trial_output.as_mut().unwrap().publish().is_err()
                || !same_file_stamp(&snap.path, &verified)
                || !fingerprint.matches(self, room_id, &snap.platform, &acquired)
                || Instant::now() >= deadline
                || self.is_shutting_down()
                || self.room_removed(room_id)
                || acquired.media.failure().is_some()
            {
                break 'run Handoff::Deferred;
            }
            let (mut retired, _previous) = {
                let mut inner = self.inner.lock().expect("录制状态被污染");
                let Some(active) = inner.get_mut(room_id) else {
                    break 'run Handoff::Deferred;
                };
                if active.recording.session_id != session_id
                    || active.process_seq != snap.process_seq
                    || active.stop_reason.is_some()
                    || active.wait.is_some()
                    || !active.process_media
                    || active.pending_respawn.is_some()
                    || active.pending_settings.is_some()
                    || !trial_child.as_mut().is_some_and(trial_child_alive)
                    || !old_child_alive(active)
                {
                    break 'run Handoff::Deferred;
                }
                // 从此处开始无可失败的提交步骤。旧片保留至已证明的切点，由 271 统一处理裁剪。
                let mut old = active.child.take().expect("已确认旧进程仍在");
                if old.start_kill().is_err() {
                    active.child = Some(old);
                    break 'run Handoff::Deferred;
                }
                let req = RespawnSpawn {
                    cdn: acquired.candidate.attrs.get("cdn").map(String::as_str),
                    path: &snap.path,
                    url: &acquired.media.url,
                    headers: &acquired.media.headers,
                    start_number,
                    segment_secs: snap.segment_secs,
                    candidate_name: &acquired.candidate.name,
                    group_name: &acquired.group_name,
                    actual_qn: candidate_qn(&acquired.candidate),
                    count_restart: false,
                    count_upgrade: true,
                    notice_kind: "quality_upgraded",
                    restarts: snap.restarts,
                    requested_qn: snap.plan_qn,
                    media_input: Some(&acquired.media),
                    check_boundary: true,
                    old_parts: &[old_last],
                    egress_key: route_egress_key(&acquired.routed.route),
                };
                self.install_respawn_child(
                    active,
                    trial_child.take().unwrap(),
                    stderr_tail,
                    progress,
                    &req,
                    baseline,
                    Instant::now(),
                );
                active.quality_ranks = acquired.routed.qualities.clone();
                if let Some(boundary) = active.boundary.as_mut() {
                    boundary.accept_handoff(cut);
                }
                trial_output.as_mut().unwrap().commit();
                let previous = std::mem::replace(&mut active.trial_output, trial_output.take());
                (old, previous)
            };
            marker_rollback = None;
            drop(_commit);
            drop(_launch);
            drop(_serial);
            let _ = retired.wait().await;
            #[cfg(unix)]
            drop(_previous);
            Handoff::Switched
        };
        if let Some(child) = trial_child {
            reap_trial_child(child).await;
        }
        #[cfg(unix)]
        drop(trial_output);
        if let Some((path, marker)) = marker_rollback {
            if self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(room_id)
                .is_some_and(|a| {
                    a.recording.session_id == session_id && u64::from(a.process_seq) == process_seq
                })
            {
                restore_respawn_pid_marker(path, marker).await;
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_progress(video_last: i64, audio_last: i64) -> TrackProgress {
        TrackProgress {
            video_first_us: Some(0),
            video_last_us: Some(video_last),
            audio_first_us: Some(0),
            audio_last_us: Some(audio_last),
            video_packets: 10,
            audio_packets: 10,
            video_starts_keyframe: true,
        }
    }

    fn partial(new_part: u32, overlap_ms: i64) -> overlap::Cut {
        overlap::Cut {
            old_part: 4,
            keep_video: 100,
            keep_audio: 120,
            new_part,
            audio_shift_us: 5_000,
            overlap_ms,
            video_offset_us: 10_000,
        }
    }

    #[test]
    fn track_parser_reads_both_tracks_and_keyframe() {
        let json = br#"{
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "audio"}
            ],
            "packets": [
                {"stream_index": 0, "flags": "K__", "dts_time": "0.000000"},
                {"stream_index": 1, "flags": "K__", "dts_time": "0.000000"},
                {"stream_index": 0, "flags": "__", "dts_time": "1.000000"},
                {"stream_index": 1, "flags": "__", "dts_time": "1.500000"}
            ]
        }"#;
        let tracks = parse_trial_tracks(json).expect("双轨应可解析");
        assert!(tracks.video_starts_keyframe);
        assert_eq!(tracks.video_last_us, Some(1_000_000));
        assert_eq!(tracks.audio_last_us, Some(1_500_000));
        assert_eq!(tracks.video_packets, 2);
        assert_eq!(tracks.audio_packets, 2);
    }

    #[test]
    fn track_parser_rejects_missing_audio_or_non_key_start() {
        let audio_missing = br#"{
            "streams": [{"index": 0, "codec_type": "video"}],
            "packets": [{"stream_index": 0, "flags": "K__", "dts_time": "0.0"}]
        }"#;
        assert!(parse_trial_tracks(audio_missing).is_none());

        let non_key = br#"{
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "audio"}
            ],
            "packets": [
                {"stream_index": 0, "flags": "__", "dts_time": "0.0"},
                {"stream_index": 1, "flags": "K__", "dts_time": "0.0"}
            ]
        }"#;
        let tracks = parse_trial_tracks(non_key).unwrap();
        assert!(!tracks.video_starts_keyframe);
    }

    #[test]
    fn advancement_requires_both_tracks_to_move() {
        let prev = key_progress(300_000, 300_000);
        assert!(key_progress(320_000, 320_000).advanced_from(&prev, 10_000));
        assert!(!key_progress(320_000, 300_000).advanced_from(&prev, 10_000));
        assert!(!key_progress(300_000, 320_000).advanced_from(&prev, 10_000));
        assert!(!key_progress(305_000, 305_000).advanced_from(&prev, 10_000));
    }

    #[test]
    fn cut_proof_accepts_both_tracks_past_overlap_keyframe() {
        let cut = partial(5, 500);
        let good = key_progress(1_000_000, 1_100_000);
        assert!(validate_cut_proof(&cut, 4, 5, &good).is_ok());

        // 视频越过切点但音频仍在重叠旧尾内：必须拒绝。
        let audio_stuck = key_progress(1_000_000, 460_000);
        assert_eq!(
            validate_cut_proof(&cut, 4, 5, &audio_stuck),
            Err("trial_audio_not_advanced")
        );
        let video_stuck = key_progress(460_000, 1_000_000);
        assert_eq!(
            validate_cut_proof(&cut, 4, 5, &video_stuck),
            Err("trial_video_not_advanced")
        );
    }

    #[test]
    fn cut_proof_rejects_bad_parts_non_key_and_excess_audio_shift() {
        let tracks = key_progress(2_000_000, 2_000_000);
        assert_eq!(
            validate_cut_proof(&partial(6, 500), 4, 5, &tracks),
            Err("cut_part_mismatch")
        );
        assert_eq!(
            validate_cut_proof(&partial(5, 500), 3, 5, &tracks),
            Err("cut_part_mismatch")
        );
        let mut non_key = tracks;
        non_key.video_starts_keyframe = false;
        assert_eq!(
            validate_cut_proof(&partial(5, 500), 4, 5, &non_key),
            Err("trial_video_not_keyframe")
        );
        let mut bad_shift = partial(5, 500);
        bad_shift.audio_shift_us = MAX_AUDIO_SHIFT_US + 1;
        assert_eq!(
            validate_cut_proof(&bad_shift, 4, 5, &tracks),
            Err("audio_shift_too_large")
        );
        let mut negative_overlap = partial(5, -1);
        negative_overlap.overlap_ms = -1;
        assert_eq!(
            validate_cut_proof(&negative_overlap, 4, 5, &tracks),
            Err("cut_timing_invalid")
        );
    }

    #[test]
    fn recording_stamp_detects_growth_and_new_part_number() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let part0 = PathBuf::from(segment::part_name(&source, 0));
        std::fs::write(&part0, vec![1u8; 188]).unwrap();
        let first = RecordingStamp::capture(&source).unwrap();
        assert_eq!(first.last_index(), Some(0));
        assert_eq!(first.last_len, 188);
        assert!(same_file_stamp(&source, &first));
        std::fs::write(&part0, vec![3u8; 376]).unwrap();
        let grown = RecordingStamp::capture(&source).unwrap();
        assert_ne!(grown, first);
        assert_eq!(grown.last_len, 376);
        let part1 = PathBuf::from(segment::part_name(&source, 1));
        std::fs::write(&part1, vec![4u8; 64]).unwrap();
        let rotated = RecordingStamp::capture(&source).unwrap();
        assert_eq!(rotated.last_index(), Some(1));
        assert_ne!(rotated, grown);
    }

    #[tokio::test]
    async fn stable_stamp_remains_equal_and_hardlink_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let part = PathBuf::from(segment::part_name(&source, 2));
        std::fs::write(&part, vec![9u8; 512]).unwrap();
        let a = capture_stamp(source.clone()).await.unwrap();
        let b = capture_stamp(source.clone()).await.unwrap();
        assert_eq!(a, b);
        assert!(same_file_stamp(&source, &a));
        let link = dir.path().join("private-old-link.ts");
        std::fs::hard_link(&part, &link).unwrap();
        assert!(same_file(&part, &link));
        std::fs::write(&part, vec![9u8; 1024]).unwrap();
        let c = capture_stamp(source.clone()).await.unwrap();
        assert_ne!(a, c);
        assert!(same_file(&part, &link), "硬链接应看到同一增长后的 inode");
    }

    #[test]
    fn media_compatibility_only_allows_same_codec_and_format() {
        use crate::platform::{Codec, StreamCandidate, StreamFormat};
        let candidate = |codec: Option<Codec>, format| StreamCandidate {
            id: "c".into(),
            name: "原画".into(),
            weight: 1.0,
            format,
            codec,
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("http://example.invalid/live".into()),
            headers: Default::default(),
            attrs: Default::default(),
        };
        let h264 = candidate(Some(Codec::H264), StreamFormat::Flv);
        assert!(!container_changed(
            Some(Codec::H264),
            h264.codec,
            StreamFormat::Flv,
            h264.format
        ));
        let h265 = candidate(Some(Codec::H265), StreamFormat::Flv);
        assert!(container_changed(
            Some(Codec::H264),
            h265.codec,
            StreamFormat::Flv,
            h265.format
        ));
        let hls = candidate(Some(Codec::H264), StreamFormat::Hls);
        assert!(container_changed(
            Some(Codec::H264),
            hls.codec,
            StreamFormat::Flv,
            hls.format
        ));
    }

    /// 两个入口发送同一编码源的重叠片段。新连接接管后继续送数据，绝不能重开地址。
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires ffmpeg and ffprobe"]
    async fn trial_handoff_reuses_proven_connection_and_preserves_old_on_failure() {
        use super::super::tests::{dummy_child, test_active, test_recorder};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let made = std::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=sample_rate=48000:seed=275",
                "-t",
                "20",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-bf",
                "0",
                "-g",
                "25",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
            ])
            .arg(root.join("seed.mp4"))
            .status()
            .unwrap();
        assert!(made.success());
        let clip = |name: &str, start: &str, secs: &str| {
            let output = root.join(name);
            assert!(std::process::Command::new(crate::ffmpeg::binary())
                .args(["-nostdin", "-v", "error", "-ss", start, "-i"])
                .arg(root.join("seed.mp4"))
                .args(["-t", secs, "-c", "copy", "-f", "mpegts"])
                .arg(&output)
                .status()
                .unwrap()
                .success());
            std::fs::read(output).unwrap()
        };
        let original = clip("prior.ts", "0", "5");
        for aligned in [false, true] {
            let rec = Arc::new(test_recorder("trial"));
            rec.db.exec_batch_for_test("INSERT INTO room(id,platform,room_key,canonical_url,title,created_at,updated_at,record_qn,is_live) VALUES('r1','bilibili','1','test','test',1,1,10000,1)").unwrap();
            let prefs = rec
                .effective_start_settings(&rec.db.get_room("r1").unwrap().unwrap())
                .2;
            let path = root.join(format!("trial-{aligned}.mp4"));

            std::fs::write(segment::part_name(&path, 0), &original).unwrap();
            let mut a = test_active("r1", "s1", &path, dummy_child(), "test");
            a.prefs = prefs;
            a.line = None;
            a.process_media = true;
            a.qn = 250;
            a.recording.quality = "超清".into();
            a.codec = Some(Codec::H264);
            a.format = StreamFormat::HttpTs;
            let old_pid = a.child.as_ref().unwrap().id();
            rec.inner.lock().unwrap().insert("r1".into(), a);
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/trial.ts", server.local_addr().unwrap());
            let data = clip("input.ts", if aligned { "4" } else { "6" }, "14");
            std::fs::remove_file(root.join("input.ts")).unwrap();
            let chunks: Vec<_> = data.chunks(data.len() / 20).map(|c| c.to_vec()).collect();
            let feed = tokio::spawn(async move {
                let (mut stream, _) = server.accept().await.unwrap();
                let mut req = [0; 4096];
                if stream.read(&mut req).await? == 0 {
                    return Ok::<_, io::Error>(());
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
                for (idx, chunk) in chunks.iter().enumerate() {
                    stream.write_all(chunk).await?;
                    if idx >= 4 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(12)).await;
                Ok::<_, io::Error>(())
            });
            let candidate = StreamCandidate {
                id: "test".into(),
                name: "原画".into(),
                weight: 1.,
                format: StreamFormat::HttpTs,
                codec: Some(Codec::H264),
                width: None,
                height: None,
                fps: None,
                bitrate_kbps: None,
                url: Some(url),
                headers: Default::default(),
                attrs: [("qn".to_owned(), "10000".to_owned())]
                    .into_iter()
                    .collect(),
            };
            let routed = crate::broker::RoutedPlan::test_direct("bilibili");
            let media = crate::proxy::media::prepare(&routed.route, &candidate)
                .await
                .unwrap();
            let acquired = AcquiredMedia {
                prefs,
                preferred_line: None,
                routed,
                media,
                candidate,
                group_name: "B".into(),
                candidates: Default::default(),
            };
            let result = rec
                .try_quality_handoff(&StreamBroker::new(), "r1", "s1", 1, acquired)
                .await;
            let mut a = rec.inner.lock().unwrap().remove("r1").unwrap();
            let mut child = a.child.take().unwrap();
            let pid = child.id();
            let before = segment::parts_total(&path);
            if aligned {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let after = segment::parts_total(&path);
            let _ = child.kill().await;
            feed.abort();
            assert_eq!(
                std::fs::read(segment::part_name(&path, 0)).unwrap(),
                original
            );
            assert_eq!(a.restarts, 0);
            if aligned {
                assert_eq!(result, restoration::Handoff::Switched);
                assert_ne!(old_pid, pid);
                assert!(after > before);
                assert_eq!(a.upgrades, 1);
                let obs = observe_active_media(&mut a, &path, after, 1);
                assert!(obs.respawn_commit.is_some());
                assert_eq!(a.qn, 10_000);
                assert_eq!(a.cuts.len(), 1);
                assert_eq!(a.quality_history.len(), 1);
            } else {
                assert_eq!(result, restoration::Handoff::Deferred);
                assert_eq!(old_pid, pid);
                assert_eq!(segment::collect_parts(&path).len(), 1);
                assert!(a.quality_history.is_empty());
            }
        }
    }
}
