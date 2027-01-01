//! 295 §6 主动画质交接：旧连接继续录制，独立路径试录候选；只有音画证明、
//! 最新进度与提交前复核全部通过，才由原 watcher 串行完成同进程接管。
//!
//! 安全边界：
//! - 候选在启动前由 `Db::reserve_quality_trial` 独占预留空 `source_path`，试录期间不登记正式会话；
//! - 试录始终写自己的路径和分片，不改旧进程标记、不换目录链接、不依赖 Unix 特性；
//! - 撤回或失败时先确认候选进程退出，再按预留路径清理并幂等清除临时登记；
//! - 接管在旧 watcher 循环头串行执行：短事务登记正式会话、同组与交接关系，随后才切换
//!   `Active`、移交弹幕归属并正常停止旧进程；旧段收尾完全在后台，不阻塞新段录制。

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::*;

/// 试录与提交总时限：从启动本次试录前开始，到提交交接决定为止。
const TRIAL_DEADLINE: Duration = Duration::from_secs(10);
/// 试录期间的进程/状态检查间隔。
const STATE_POLL: Duration = Duration::from_millis(100);
/// 对齐暂未通过时的重试间隔（受总时限约束）。
const PROVE_RETRY: Duration = Duration::from_millis(120);
/// 撤回候选时等待确认退出的上限；未确认退出时保留文件与预留归属。
const CHILD_REAP_TIMEOUT: Duration = Duration::from_secs(2);

static NEXT_HANDOFF_ATTEMPT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
struct SplitSignature {
    on_title: bool,
    max_duration_ms: Option<u128>,
    max_size: Option<u64>,
    segment_secs: u32,
}

impl From<&SplitPolicy> for SplitSignature {
    fn from(policy: &SplitPolicy) -> Self {
        Self {
            on_title: policy.on_title,
            max_duration_ms: policy.max_duration.map(|value| value.as_millis()),
            max_size: policy.max_size,
            segment_secs: policy.segment_secs,
        }
    }
}

fn post_digest(post: &crate::post::PostConfig) -> String {
    serde_json::to_string(post).unwrap_or_default()
}

fn effective_digest(
    settings: &omnirec_ipc::Settings,
    prefs: StreamPrefs,
    split: &SplitPolicy,
    post: &crate::post::PostConfig,
) -> String {
    serde_json::json!({
        "record_source_format": settings.record_source_format,
        "record_codec": settings.record_codec,
        "prefs": {
            "qn": prefs.qn,
            "codec": prefs.codec.map(Codec::as_str),
            "format": prefs.format.map(StreamFormat::as_str),
        },
        "split": {
            "on_title": split.on_title,
            "max_duration_ms": split.max_duration.map(|value| value.as_millis()),
            "max_size": split.max_size,
            "segment_secs": split.segment_secs,
        },
        "post": post_digest(post),
        "record_danmaku": settings.record_danmaku,
        "record_danmaku_gift": settings.record_danmaku_gift,
        "record_danmaku_super_chat": settings.record_danmaku_super_chat,
        "record_danmaku_guard": settings.record_danmaku_guard,
        "record_danmaku_auto_ass": settings.record_danmaku_auto_ass,
        "split_max_duration_sec": settings.split_max_duration_sec,
        "split_max_size_mb": settings.split_max_size_mb,
    })
    .to_string()
}

struct EffectiveParts {
    prefs: StreamPrefs,
    settings_digest: String,
    split: SplitSignature,
    post_digest: String,
    auto_ass: bool,
}

fn effective_parts(rec: &Recorder, room: &RoomRecord) -> EffectiveParts {
    let (settings, _, prefs, split, post) = rec.effective_start_settings(room);
    EffectiveParts {
        prefs,
        settings_digest: effective_digest(&settings, prefs, &split, &post),
        split: SplitSignature::from(&split),
        post_digest: post_digest(&post),
        auto_ass: settings.record_danmaku_auto_ass,
    }
}

/// 只比较影响本次主动交接的字段，不保留整份设置或凭据。
#[derive(Clone, Debug, PartialEq, Eq)]
struct HandoffFingerprint {
    platform: String,
    started_at: Option<i64>,
    generation: u64,
    monitor_paused: bool,
    auto_record: bool,
    prefs: StreamPrefs,
    line: Option<String>,
    settings_digest: String,
    split: SplitSignature,
    post_digest: String,
    auto_ass: bool,
    live_started_at: Option<i64>,
}

impl HandoffFingerprint {
    fn capture(rec: &Recorder, id: &str, platform: &str, acquired: &AcquiredMedia) -> Option<Self> {
        let room = rec.db.get_room(id).ok()??;
        if room.removed_at.is_some()
            || !room.is_live
            || room.platform != platform
            || !acquired.routed.current()
            || !acquired.media.current()
        {
            return None;
        }
        let parts = effective_parts(rec, &room);
        if room.record_line != acquired.preferred_line || parts.prefs != acquired.prefs {
            return None;
        }
        Some(Self {
            platform: room.platform.clone(),
            started_at: room.started_at,
            generation: rec
                .room_start_gate(id)
                .removed_generation
                .load(Ordering::SeqCst),
            monitor_paused: room.monitor_paused,
            auto_record: room.auto_record,
            prefs: parts.prefs,
            line: room.record_line.clone(),
            settings_digest: parts.settings_digest,
            split: parts.split,
            post_digest: parts.post_digest,
            auto_ass: parts.auto_ass,
            live_started_at: room.started_at,
        })
    }

    fn matches_snapshot(&self, snap: &ActiveSnapshot) -> bool {
        self.platform == snap.platform
            && self.prefs == snap.prefs
            && self.prefs.qn == snap.target_qn
            && self.line == snap.preferred_line
            && self.live_started_at == snap.live_started_at
            && self.split == snap.split
            && self.post_digest == snap.post_digest
            && self.auto_ass == snap.auto_ass
    }

    fn matches_trial(&self, trial: &SegmentTrial) -> bool {
        trial.platform == self.platform
            && trial.prefs == self.prefs
            && trial.preferred_line == self.line
            && SplitSignature::from(&trial.split) == self.split
            && post_digest(&trial.post) == self.post_digest
            && trial.auto_ass == self.auto_ass
    }

    fn matches(&self, rec: &Recorder, id: &str, snap: &ActiveSnapshot) -> bool {
        let Ok(Some(room)) = rec.db.get_room(id) else {
            return false;
        };
        if room.removed_at.is_some()
            || !room.is_live
            || room.platform != self.platform
            || room.started_at != self.started_at
            || room.monitor_paused != self.monitor_paused
            || room.auto_record != self.auto_record
            || room.record_line != self.line
            || rec
                .room_start_gate(id)
                .removed_generation
                .load(Ordering::SeqCst)
                != self.generation
        {
            return false;
        }
        let parts = effective_parts(rec, &room);
        parts.prefs == self.prefs
            && parts.prefs == snap.prefs
            && parts.settings_digest == self.settings_digest
            && parts.split == self.split
            && parts.post_digest == self.post_digest
            && parts.auto_ass == self.auto_ass
            && self.matches_snapshot(snap)
    }
}

/// 旧正式连接在试录开始时的身份与健康快照；提交前必须逐项保持不变。
#[derive(Clone, Debug)]
struct ActiveSnapshot {
    session_id: String,
    process_seq: u32,
    path: PathBuf,
    platform: String,
    target_qn: u32,
    qn: u32,
    prefs: StreamPrefs,
    preferred_line: Option<String>,
    split: SplitSignature,
    post_digest: String,
    auto_ass: bool,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    progress_ms: i64,
}

fn trial_child_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn old_child_alive(active: &mut Active) -> bool {
    active.child.as_mut().is_some_and(trial_child_alive)
}

fn active_matches_snapshot(active: &mut Active, snap: &ActiveSnapshot) -> bool {
    active.recording.session_id == snap.session_id
        && active.process_seq == snap.process_seq
        && active.stop_reason.is_none()
        && !active.upgrading
        && active.wait.is_none()
        && active.pending_respawn.is_none()
        && active.pending_settings.is_none()
        && active.confirmed_media
        && active.process_media
        && Path::new(&active.recording.file_path) == snap.path.as_path()
        && active.platform == snap.platform
        && active.target_qn == snap.target_qn
        && active.qn == snap.qn
        && active.prefs == snap.prefs
        && active.line == snap.preferred_line
        && active.live_started_at == snap.live_started_at
        && active.live_started_source == snap.live_started_source
        && active
            .media_input
            .as_ref()
            .is_none_or(|input| input.current() && input.failure().is_none())
        && old_child_alive(active)
}

fn classify_media_failure(code: Option<&str>) -> restoration::Handoff {
    use restoration::Handoff;
    match code {
        Some("proxy_config" | "proxy_restricted" | "media_incompatible" | "media_upstream") => {
            Handoff::Deferred
        }
        Some("proxy_retry" | "proxy_stale") => Handoff::RetryLater,
        Some("proxy_unavailable") => Handoff::Temporary,
        _ => Handoff::Temporary,
    }
}

async fn confirm_trial_child_stopped(child: &mut Child) -> bool {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return true;
    }
    let _ = child.start_kill();
    let deadline = Instant::now() + CHILD_REAP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return matches!(child.try_wait(), Ok(Some(_)));
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(40))).await;
    }
}

pub(super) enum PendingQualityHandled {
    None,
    Stayed,
    Switched(String),
}

enum QualityHandoffReply {
    Switched,
    RetryProof {
        trial: Box<SegmentTrial>,
    },
    Rejected {
        trial: Box<SegmentTrial>,
        outcome: restoration::Handoff,
    },
}

pub(super) struct PendingQualityHandoff {
    attempt_id: u64,
    old_session_id: String,
    snap: ActiveSnapshot,
    fingerprint: HandoffFingerprint,
    deadline: Instant,
    trial: SegmentTrial,
    proof: live_alignment::Proof,
    routed: crate::broker::RoutedPlan,
    reply: oneshot::Sender<QualityHandoffReply>,
}

/// 接管成功后交给 watcher 发送通知/安排旧段后台收尾所需的信息。
struct CommittedQualityHandoff {
    new_session_id: String,
    previous: Active,
    actual_qn: u32,
    target_qn: u32,
    notify_live: bool,
    new_quality: String,
    new_snapshot: continuity_report::SourceSnapshot,
}

fn trial_record_session(trial: &SegmentTrial, room_id: &str) -> RecordSession {
    let danmaku_path = trial
        .danmaku
        .as_ref()
        .map(|_| trial.danmaku_path.display().to_string());
    RecordSession {
        id: trial.session_id.clone(),
        room_id: room_id.to_string(),
        started_at: trial.started_at,
        ended_at: None,
        status: "recording".into(),
        media_kind: omnirec_ipc::MediaKind::Recording,
        reason: None,
        file_path: Some(trial.path.display().to_string()),
        file_size: 0,
        duration_ms: 0,
        quality: Some(trial.candidate.name.clone()),
        video_width: None,
        video_height: None,
        output_mixed_dimensions: None,
        quality_history: trial.quality_history.clone(),
        line: Some(trial.line.clone()),
        error: None,
        danmaku_path,
        danmaku_count: 0,
        source_path: Some(trial.path.display().to_string()),
        post_mode: trial.post.mode.clone(),
        post_state: crate::post::STATE_RECORDING.to_string(),
        source_deleted: false,
        post_error: None,
        burn_path: None,
        burn_state: "none".into(),
        burn_error: None,
        group_id: None,
        clip_index: 0,
    }
}

impl Recorder {
    /// 主动试录前的旧连接快照。调用方不得在持锁期间 await。
    fn handoff_precheck(
        &self,
        room_id: &str,
        session_id: &str,
        process_seq: u64,
        _candidate: &StreamCandidate,
    ) -> Option<ActiveSnapshot> {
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
            || !active.process_media
            || active
                .media_input
                .as_ref()
                .is_some_and(|input| !input.current() || input.failure().is_some())
            || !old_child_alive(active)
        {
            return None;
        }
        Some(ActiveSnapshot {
            session_id: active.recording.session_id.clone(),
            process_seq: active.process_seq,
            path: PathBuf::from(&active.recording.file_path),
            platform: active.platform.clone(),
            target_qn: active.target_qn,
            qn: active.qn,
            prefs: active.prefs,
            preferred_line: active.line.clone(),
            split: SplitSignature::from(&active.split),
            post_digest: post_digest(&active.post),
            auto_ass: active.auto_ass,
            live_started_at: active.live_started_at,
            live_started_source: active.live_started_source,
            progress_ms: active.progress.elapsed_ms().max(0),
        })
    }

    /// 试录启动前在房间锁内复核旧会话仍健康且未被停录、换场或换配置。
    pub(super) fn quality_launch_state_ok(&self, room_id: &str, old_session: &str) -> bool {
        if self.is_shutting_down()
            || self.room_removed(room_id)
            || crate::monitor::evidence::has_pending_scene(room_id)
            || self.scene_start_tracked(room_id)
        {
            return false;
        }
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(active) = inner.get_mut(room_id) else {
            return false;
        };
        active.recording.session_id == old_session
            && active.stop_reason.is_none()
            && !active.upgrading
            && active.wait.is_none()
            && active.pending_respawn.is_none()
            && active.pending_settings.is_none()
            && active.confirmed_media
            && active.process_media
            && active
                .media_input
                .as_ref()
                .is_none_or(|input| input.current() && input.failure().is_none())
            && old_child_alive(active)
    }

    fn quality_state_ok(
        &self,
        room_id: &str,
        snap: &ActiveSnapshot,
        fingerprint: &HandoffFingerprint,
        routed: &crate::broker::RoutedPlan,
        media: &crate::proxy::media::MediaInput,
    ) -> bool {
        if self.is_shutting_down()
            || self.room_removed(room_id)
            || crate::monitor::evidence::has_pending_scene(room_id)
            || self.scene_start_tracked(room_id)
            || !routed.current()
            || !media.current()
        {
            return false;
        }
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return false;
            };
            if active.soop_identity_expired() || !active_matches_snapshot(active, snap) {
                return false;
            }
        }
        fingerprint.matches(self, room_id, snap)
    }

    /// 撤回未提交试录：只有确认候选进程退出后才清理预留路径/分片/弹幕并清临时行。
    pub(super) async fn cleanup_quality_trial(&self, room_id: &str, trial: SegmentTrial) {
        let SegmentTrial {
            path,
            session_id,
            danmaku,
            danmaku_path,
            mut child,
            media,
            quality_trial,
            writer_pid: child_pid,
            ..
        } = trial;
        if !quality_trial {
            tracing::warn!(
                room_id,
                session_id,
                "非主动试录项拒绝按试录路径清理，保留现场"
            );
            drop(child);
            drop(media);
            return;
        }
        if !confirm_trial_child_stopped(&mut child).await {
            tracing::warn!(
                room_id,
                session_id,
                path = %path.display(),
                "主动试录进程尚未确认退出，保留试片、进程标记和预留归属"
            );
            if let (Some(hub), Some(writer)) = (self.danmaku.as_ref(), danmaku.as_ref()) {
                hub.handoff(room_id, writer, None);
            }
            self.detach_danmaku_writer(room_id, danmaku.as_ref());
            drop(child);
            drop(media);
            return;
        }
        // 旧正式写入器已不在内存时，候选独有弹幕无法安全归并；保留原件与临时登记，
        // 由启动恢复按接收边界补齐或交人工核实，绝不把只存在于候选的消息直接删掉。
        let old_writer_available = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .get(room_id)
            .is_some_and(|active| active.danmaku.is_some());
        if danmaku.is_some() && !old_writer_available {
            tracing::warn!(
                room_id,
                session_id,
                path = %path.display(),
                "旧任务已收尾，候选独有弹幕无法在内存中归并，保留试录现场与预留登记"
            );
            if let (Some(hub), Some(writer)) = (self.danmaku.as_ref(), danmaku.as_ref()) {
                hub.handoff(room_id, writer, None);
            }
            self.detach_danmaku_writer(room_id, danmaku.as_ref());
            drop(child);
            drop(media);
            return;
        }
        let placeholder_intact =
            std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == 0);
        let marker_matches = match std::fs::read_to_string(pid_file(&path)) {
            Ok(raw) => child_pid.is_some_and(|pid| raw.trim() == pid.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if !self.db.owns_quality_reservation(&session_id, &path)
            || !placeholder_intact
            || !marker_matches
        {
            if let (Some(hub), Some(writer)) = (self.danmaku.as_ref(), danmaku.as_ref()) {
                hub.handoff(room_id, writer, None);
            }
            self.detach_danmaku_writer(room_id, danmaku.as_ref());
            tracing::warn!(
                room_id,
                session_id,
                placeholder_intact,
                marker_matches,
                "试录预留文件已变更或进程标记不符，保留现场等待核对"
            );
            return;
        }
        self.cleanup_trial(
            room_id,
            None,
            &path,
            &danmaku_path,
            danmaku.as_ref(),
            &mut child,
        )
        .await;
        drop(media);
        if let Err(err) = self.db.finish_quality_trial(&session_id) {
            tracing::warn!(room_id, session_id, %err, "清理主动试录临时登记失败");
        }
    }

    /// 在同房串行提交临界区内接管：登记正式会话/分组/交接关系后切换 Active 与弹幕归属。
    /// 任一步校验失败时旧 Active 原样保留，并把试录交还调用方安全撤回。
    #[allow(clippy::too_many_arguments)]
    async fn commit_quality_handoff<F>(
        self: &Arc<Self>,
        room_id: &str,
        snap: &ActiveSnapshot,
        fingerprint: &HandoffFingerprint,
        deadline: Instant,
        mut trial: Box<SegmentTrial>,
        overlap_ms: i64,
        broker: Option<&StreamBroker>,
        mut verify: F,
    ) -> Result<CommittedQualityHandoff, (Box<SegmentTrial>, restoration::Handoff, bool)>
    where
        F: FnMut() -> bool,
    {
        use restoration::Handoff;
        if Instant::now() >= deadline {
            return Err((trial, Handoff::Temporary, false));
        }
        let scan_path = trial.path.clone();
        let scan = match tokio::task::spawn_blocking(move || try_scan_parts(&scan_path)).await {
            Ok(Ok(scan)) if scan.bytes > 0 && scan.last_part.is_some() => scan,
            _ => return Err((trial, Handoff::Temporary, false)),
        };
        let timeline = trial.timeline_for(scan.part_or(0));
        let media_duration_ms = timeline.duration_ms();
        if media_duration_ms <= 0 {
            return Err((trial, Handoff::Temporary, true));
        }
        if overlap_ms < 0 {
            return Err((trial, Handoff::Deferred, false));
        }
        let gate = self.room_start_gate(room_id);
        let _serial = gate.serial.lock().await;
        let _launch = self.child_launches.read().await;
        let _commit = gate.commit.lock().await;
        if Instant::now() >= deadline {
            return Err((trial, Handoff::Temporary, false));
        }
        if self.is_shutting_down() || self.room_removed(room_id) {
            return Err((trial, Handoff::RetryLater, false));
        }
        if crate::monitor::evidence::has_pending_scene(room_id) || self.scene_start_tracked(room_id)
        {
            return Err((trial, Handoff::RetryLater, false));
        }
        if broker.is_some_and(|broker| broker.recording_backoff(room_id).is_some()) {
            return Err((trial, Handoff::RetryLater, false));
        }
        if self.session_disk_status(&snap.path).await != crate::disk::DiskStatus::Ready
            || self.session_disk_status(&trial.path).await != crate::disk::DiskStatus::Ready
        {
            return Err((trial, Handoff::RetryLater, false));
        }
        if Instant::now() >= deadline {
            return Err((trial, Handoff::Temporary, false));
        }

        let committed = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if Instant::now() >= deadline {
                return Err((trial, Handoff::Temporary, false));
            }
            if self.is_shutting_down() || self.room_removed(room_id) {
                return Err((trial, Handoff::RetryLater, false));
            }
            let Some(active) = inner.get_mut(room_id) else {
                return Err((trial, Handoff::RetryLater, false));
            };
            if !active_matches_snapshot(active, snap) {
                return Err((trial, Handoff::RetryLater, false));
            }
            if snap.progress_ms > 0 && active.progress.elapsed_ms() <= snap.progress_ms {
                return Err((trial, Handoff::Deferred, false));
            }
            if !fingerprint.matches(self, room_id, snap) || !fingerprint.matches_trial(&trial) {
                return Err((trial, Handoff::RetryLater, false));
            }
            if !trial_child_alive(&mut trial.child) {
                return Err((trial, Handoff::Temporary, false));
            }
            if let Some(code) = trial.media.failure().map(static_proxy_code) {
                return Err((trial, classify_media_failure(Some(code)), false));
            }
            if !trial.media.current() {
                return Err((trial, Handoff::RetryLater, false));
            }
            if !verify() {
                return Err((trial, Handoff::Temporary, true));
            }
            let chat_start_ms = timeline
                .runs()
                .first()
                .map_or(trial.writer_start_ms, |run| run.wall_start_ms);
            let record_session = trial_record_session(&trial, room_id);
            if let Err(err) = self.db.commit_quality_trial(
                &snap.session_id,
                &record_session,
                trial.auto_ass,
                chat_start_ms,
                overlap_ms,
            ) {
                tracing::warn!(
                    room_id,
                    old_session = %snap.session_id,
                    new_session = %trial.session_id,
                    %err,
                    "主动画质交接登记失败，保留旧录像"
                );
                return Err((trial, Handoff::RetryLater, false));
            }

            // 事务已落库：从这里开始只做不可失败的内存/弹幕/进程状态切换。
            let previous = inner.remove(room_id).expect("已复核旧会话仍在录制");
            let new_session_id = trial.session_id.clone();
            let actual_qn = trial.actual_qn;
            let target_qn = trial.target_qn;
            let notify_live = trial.notify_live;
            let new_quality = trial.candidate.name.clone();
            let task_id = previous
                .recording
                .task_id
                .clone()
                .or_else(|| Some(previous.recording.session_id.clone()));
            let task_elapsed_base_ms = previous
                .recording
                .task_elapsed_base_ms
                .saturating_add(previous.timeline.duration_ms().max(0))
                .saturating_sub(overlap_ms.max(0));
            let options = SegmentActiveOptions {
                media_baseline_bytes: scan.bytes,
                promotion_baseline_ms: media_duration_ms.max(0),
            };
            let planned_generation = trial.credential_generation;
            let mut entry = (*trial).into_active(room_id, timeline, options);
            entry.recording.task_id = task_id;
            entry.recording.task_elapsed_base_ms = task_elapsed_base_ms;
            entry.continuity.group_id = if previous.continuity.group_id.trim().is_empty() {
                previous.recording.session_id.clone()
            } else {
                previous.continuity.group_id.clone()
            };
            entry.restore = previous.restore.clone();
            entry.title_review = previous.title_review.clone();
            entry.title = previous.title.clone();
            entry.title_changes = previous.title_changes.clone();
            SegmentTrial::inherit_retry_counts(&mut entry, &previous);
            let new_snapshot = continuity_report::SourceSnapshot::from_active(&entry);
            if let (Some(hub), Some(new_writer)) = (self.danmaku.as_ref(), entry.danmaku.as_ref()) {
                // DB 已正式登记接管决定；与 fan_out 共用同一互斥边界一次性提交弹幕归属。
                hub.handoff(room_id, new_writer, Some(chat_start_ms));
            }
            restoration::on_media(&mut entry, Instant::now());
            restoration::promotion_started(self, &mut entry);
            restoration::catch_up_credential(&mut entry, planned_generation);
            let mut previous = previous;
            previous.stop_reason = Some("quality_upgrade".into());
            previous.request_stop();
            inner.insert(room_id.to_string(), entry);
            CommittedQualityHandoff {
                new_session_id,
                previous,
                actual_qn,
                target_qn,
                notify_live,
                new_quality,
                new_snapshot,
            }
        };
        Ok(committed)
    }

    /// watcher 循环头调用：若有待接管候选，串行验证并完成接管，返回新会话标识。
    async fn apply_pending_quality_handoff(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        current_session: &str,
        pending: PendingQualityHandoff,
    ) -> PendingQualityHandled {
        use restoration::Handoff;
        let PendingQualityHandoff {
            attempt_id: _,
            old_session_id,
            snap,
            fingerprint,
            deadline,
            trial,
            proof,
            routed,
            reply,
        } = pending;
        if old_session_id != current_session {
            let outcome = Handoff::RetryLater;
            let message = QualityHandoffReply::Rejected {
                trial: Box::new(trial),
                outcome,
            };
            return self.reply_quality_handoff(room_id, reply, message).await;
        }
        let broker = app.state::<crate::state::AppState>().broker.clone();
        let overlap_ms = proof.overlap_ms;
        let mut verify = || proof.still_valid() && routed.current();
        let result = self
            .commit_quality_handoff(
                room_id,
                &snap,
                &fingerprint,
                deadline,
                Box::new(trial),
                overlap_ms,
                Some(&broker),
                &mut verify,
            )
            .await;
        match result {
            Ok(committed) => {
                let new_session_id = committed.new_session_id.clone();
                emit_quality_switch_notice(
                    app,
                    room_id,
                    &committed.previous,
                    committed.notify_live,
                    committed.actual_qn,
                    committed.target_qn,
                    &committed.new_quality,
                );
                app.state::<crate::state::AppState>().jobs.emit_session(
                    &new_session_id,
                    "record",
                    "recording",
                    "running",
                    0,
                    Some(&committed.new_quality),
                );
                let previous_session = committed.previous.recording.session_id.clone();
                self.record_recording_handoff(
                    Some(app),
                    &committed.previous,
                    &new_session_id,
                    &committed.new_snapshot,
                );
                self.note_auto_handoff(
                    &committed.previous,
                    &new_session_id,
                    committed.actual_qn,
                    &committed.new_quality,
                    false,
                );
                self.spawn_old_segment_finalize(
                    app,
                    room_id,
                    committed.previous,
                    std::process::ExitStatus::default(),
                    Some("quality_upgrade".into()),
                    true,
                    Some(new_session_id.clone()),
                );
                tracing::info!(
                    room_id,
                    old_session = %previous_session,
                    new_session = %new_session_id,
                    overlap_ms,
                    "主动画质接管完成，旧段转入后台收尾"
                );
                self.broadcast_room(app, room_id);
                let _ = reply.send(QualityHandoffReply::Switched);
                PendingQualityHandled::Switched(new_session_id)
            }
            Err((trial, outcome, retry_proof)) => {
                let message = if retry_proof {
                    QualityHandoffReply::RetryProof { trial }
                } else {
                    QualityHandoffReply::Rejected { trial, outcome }
                };
                self.reply_quality_handoff(room_id, reply, message).await
            }
        }
    }

    async fn reply_quality_handoff(
        &self,
        room_id: &str,
        reply: oneshot::Sender<QualityHandoffReply>,
        message: QualityHandoffReply,
    ) -> PendingQualityHandled {
        if let Err(
            QualityHandoffReply::RetryProof { trial } | QualityHandoffReply::Rejected { trial, .. },
        ) = reply.send(message)
        {
            self.cleanup_quality_trial(room_id, *trial).await;
        }
        PendingQualityHandled::Stayed
    }

    /// 原 watcher 循环头处理待接管消息；无消息时不阻塞、不触碰旧会话。
    pub(super) async fn handle_pending_quality_handoff(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        current_session: &str,
    ) -> PendingQualityHandled {
        let pending = {
            let mut map = self.quality_handoffs.lock().expect("主动试录交接表被污染");
            match map.get(room_id) {
                Some(pending) if pending.old_session_id == current_session => map.remove(room_id),
                Some(_) => map.remove(room_id),
                None => None,
            }
        };
        let Some(pending) = pending else {
            return PendingQualityHandled::None;
        };
        self.apply_pending_quality_handoff(app, room_id, current_session, pending)
            .await
    }

    pub(super) fn has_pending_quality_handoff(&self, room_id: &str) -> bool {
        self.quality_handoffs
            .lock()
            .expect("主动试录交接表被污染")
            .contains_key(room_id)
    }

    fn take_pending_quality_handoff(
        &self,
        room_id: &str,
        attempt_id: u64,
    ) -> Option<PendingQualityHandoff> {
        let mut map = self.quality_handoffs.lock().expect("主动试录交接表被污染");
        if map
            .get(room_id)
            .is_some_and(|pending| pending.attempt_id == attempt_id)
        {
            map.remove(room_id)
        } else {
            None
        }
    }

    /// 接管后原 watcher 继续负责新会话：把挂载登记从旧会话替换为新会话。
    pub(super) fn replace_watcher_session(&self, room_id: &str, old: &str, new: &str) {
        let mut watchers = self.watchers.lock().expect("watcher 表被污染");
        watchers.remove(&(room_id.to_string(), old.to_string()));
        watchers.insert((room_id.to_string(), new.to_string()));
    }

    /// A3 入口：独立试录与证明成功后由原 watcher 串行接管。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_quality_handoff(
        self: &Arc<Self>,
        _app: &AppHandle,
        broker: &StreamBroker,
        room_id: &str,
        session_id: &str,
        process_seq: u64,
        acquired: AcquiredMedia,
    ) -> restoration::Handoff {
        self.try_quality_handoff_inner(broker, room_id, session_id, process_seq, acquired)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_quality_handoff_inner(
        self: &Arc<Self>,
        broker: &StreamBroker,
        room_id: &str,
        session_id: &str,
        process_seq: u64,
        acquired: AcquiredMedia,
    ) -> restoration::Handoff {
        use restoration::Handoff;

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
        if self.is_shutting_down()
            || self.room_removed(room_id)
            || broker.recording_backoff(room_id).is_some()
            || self.db.quality_writer_pending()
        {
            return Handoff::RetryLater;
        }
        let Some(snap) =
            self.handoff_precheck(room_id, session_id, process_seq, &acquired.candidate)
        else {
            return Handoff::RetryLater;
        };
        if !acquired.routed.current() || !acquired.media.current() {
            return Handoff::RetryLater;
        }
        let Some(fingerprint) =
            HandoffFingerprint::capture(self, room_id, &snap.platform, &acquired)
        else {
            return Handoff::RetryLater;
        };
        if !fingerprint.matches_snapshot(&snap) {
            return Handoff::RetryLater;
        }
        if self.session_disk_status(&snap.path).await != crate::disk::DiskStatus::Ready {
            return Handoff::RetryLater;
        }
        let routed = acquired.routed.clone();
        let mut trial: Option<SegmentTrial> = None;

        let outcome = 'run: {
            let started = match self
                .begin_quality_trial(room_id, acquired, &snap.session_id)
                .await
            {
                Ok(trial) => trial,
                Err(err) => {
                    tracing::debug!(room_id, %err, "主动画质试录启动失败");
                    break 'run match err {
                        AppError::FfmpegMissing
                        | AppError::Ffmpeg(_)
                        | AppError::Io(_)
                        | AppError::Path(_) => Handoff::Deferred,
                        _ => Handoff::RetryLater,
                    };
                }
            };
            trial = Some(started);
            if Instant::now() >= deadline {
                break 'run Handoff::Temporary;
            }
            let mut last_state_check = Instant::now();

            loop {
                if Instant::now() >= deadline {
                    tracing::info!(room_id, "主动画质试录达到 10 秒时限，撤回候选");
                    break 'run Handoff::Temporary;
                }
                if self.is_shutting_down()
                    || self.room_removed(room_id)
                    || broker.recording_backoff(room_id).is_some()
                {
                    break 'run Handoff::RetryLater;
                }
                let Some(running) = trial.as_mut() else {
                    break 'run Handoff::RetryLater;
                };
                if !trial_child_alive(&mut running.child) {
                    let denied = note_recording_denial(
                        broker,
                        room_id,
                        &running.media,
                        &running.stderr_tail,
                    );
                    let failure = running.media.failure().map(static_proxy_code);
                    tracing::debug!(room_id, denied, ?failure, "主动画质试录进程已退出");
                    break 'run if denied {
                        Handoff::Deferred
                    } else {
                        classify_media_failure(failure)
                    };
                }
                if let Some(code) = running.media.failure().map(static_proxy_code) {
                    let outcome = classify_media_failure(Some(code));
                    if outcome != Handoff::Temporary {
                        break 'run outcome;
                    }
                }
                if last_state_check.elapsed() >= STATE_POLL {
                    last_state_check = Instant::now();
                    if !self.quality_state_ok(room_id, &snap, &fingerprint, &routed, &running.media)
                    {
                        break 'run Handoff::RetryLater;
                    }
                }

                let old_path = snap.path.clone();
                let new_path = running.path.clone();
                let proof_future = live_alignment::prove(&old_path, &new_path, deadline);
                tokio::pin!(proof_future);
                let proof = loop {
                    tokio::select! {
                        biased;
                        result = &mut proof_future => break result,
                        _ = tokio::time::sleep(STATE_POLL) => {
                            if Instant::now() >= deadline {
                                break Err(live_alignment::Failure::Temporary);
                            }
                            if self.is_shutting_down()
                                || self.room_removed(room_id)
                                || broker.recording_backoff(room_id).is_some()
                                || !self.quality_state_ok(
                                    room_id,
                                    &snap,
                                    &fingerprint,
                                    &routed,
                                    &running.media,
                                )
                            {
                                break 'run Handoff::RetryLater;
                            }
                            if !trial_child_alive(&mut running.child) {
                                let denied = note_recording_denial(
                                    broker,
                                    room_id,
                                    &running.media,
                                    &running.stderr_tail,
                                );
                                let failure = running.media.failure().map(static_proxy_code);
                                break 'run if denied {
                                    Handoff::Deferred
                                } else {
                                    classify_media_failure(failure)
                                };
                            }
                            if let Some(code) = running.media.failure().map(static_proxy_code) {
                                let outcome = classify_media_failure(Some(code));
                                if outcome != Handoff::Temporary {
                                    break 'run outcome;
                                }
                            }
                        }
                    }
                };
                if Instant::now() >= deadline
                    && !matches!(proof, Err(live_alignment::Failure::Lagging))
                {
                    break 'run Handoff::Temporary;
                }
                let Some(running) = trial.as_mut() else {
                    break 'run Handoff::RetryLater;
                };
                if !trial_child_alive(&mut running.child) {
                    let denied = note_recording_denial(
                        broker,
                        room_id,
                        &running.media,
                        &running.stderr_tail,
                    );
                    let failure = running.media.failure().map(static_proxy_code);
                    break 'run if denied {
                        Handoff::Deferred
                    } else {
                        classify_media_failure(failure)
                    };
                }
                if !self.quality_state_ok(room_id, &snap, &fingerprint, &routed, &running.media) {
                    break 'run Handoff::RetryLater;
                }
                let proof = match proof {
                    Ok(proof) => proof,
                    Err(live_alignment::Failure::Unsafe) => {
                        tracing::info!(room_id, "主动画质对齐证据不安全，等自然重连");
                        break 'run Handoff::Deferred;
                    }
                    Err(live_alignment::Failure::Lagging) => break 'run Handoff::Lagging,
                    Err(live_alignment::Failure::Temporary) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break 'run Handoff::Temporary;
                        }
                        tokio::time::sleep(remaining.min(PROVE_RETRY)).await;
                        continue;
                    }
                };
                if proof.overlap_ms < 0 {
                    break 'run Handoff::Deferred;
                }
                if !proof.still_valid() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break 'run Handoff::Temporary;
                    }
                    tokio::time::sleep(remaining.min(PROVE_RETRY)).await;
                    continue;
                }
                if self.has_pending_quality_handoff(room_id) {
                    break 'run Handoff::RetryLater;
                }
                let attempt_id = NEXT_HANDOFF_ATTEMPT.fetch_add(1, AtomicOrdering::Relaxed);
                let (tx, mut rx) = oneshot::channel();
                let media_check = running.media.clone();
                let trial_for_pending = trial.take().expect("试录仍在运行");
                let pending = PendingQualityHandoff {
                    attempt_id,
                    old_session_id: snap.session_id.clone(),
                    snap: snap.clone(),
                    fingerprint: fingerprint.clone(),
                    deadline,
                    trial: trial_for_pending,
                    proof,
                    routed: routed.clone(),
                    reply: tx,
                };
                {
                    let mut map = self.quality_handoffs.lock().expect("主动试录交接表被污染");
                    if map.contains_key(room_id) {
                        trial = Some(pending.trial);
                        break 'run Handoff::RetryLater;
                    }
                    map.insert(room_id.to_string(), pending);
                }
                let revision = *self.quality_handoff_tx.borrow();
                self.quality_handoff_tx
                    .send_replace(revision.wrapping_add(1));

                let replied = loop {
                    tokio::select! {
                        message = &mut rx => break message.ok(),
                        _ = tokio::time::sleep(STATE_POLL) => {
                            let timed_out = Instant::now() >= deadline;
                            let canceled = self.is_shutting_down()
                                || self.room_removed(room_id)
                                || broker.recording_backoff(room_id).is_some()
                                || !self.quality_state_ok(room_id, &snap, &fingerprint, &routed, &media_check);
                            if timed_out || canceled {
                                if let Some(pending) = self.take_pending_quality_handoff(room_id, attempt_id) {
                                    trial = Some(pending.trial);
                                    break None;
                                }
                                // watcher 已取走候选，它会在同一提交临界区复核截止时间与状态并回包。
                            }
                        }
                    }
                };
                match replied {
                    Some(QualityHandoffReply::Switched) => break 'run Handoff::Switched,
                    Some(QualityHandoffReply::RetryProof { trial: returned }) => {
                        trial = Some(*returned);
                        if Instant::now() >= deadline {
                            break 'run Handoff::Temporary;
                        }
                        continue;
                    }
                    Some(QualityHandoffReply::Rejected {
                        trial: returned,
                        outcome,
                    }) => {
                        trial = Some(*returned);
                        break 'run outcome;
                    }
                    None => {
                        if trial.is_some() {
                            break 'run if Instant::now() >= deadline {
                                Handoff::Temporary
                            } else {
                                Handoff::RetryLater
                            };
                        }
                        // 调用方被取消或 watcher 无法回包：候选已由回包方回收/接管。
                        break 'run Handoff::RetryLater;
                    }
                }
            }
        };

        if let Some(done) = trial.take() {
            self.cleanup_quality_trial(room_id, done).await;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_failure_classification_matches_handoff_contract() {
        use restoration::Handoff;
        assert_eq!(
            classify_media_failure(Some("proxy_config")),
            Handoff::Deferred
        );
        assert_eq!(
            classify_media_failure(Some("proxy_restricted")),
            Handoff::Deferred
        );
        assert_eq!(
            classify_media_failure(Some("media_incompatible")),
            Handoff::Deferred
        );
        assert_eq!(
            classify_media_failure(Some("proxy_stale")),
            Handoff::RetryLater
        );
        assert_eq!(
            classify_media_failure(Some("proxy_unavailable")),
            Handoff::Temporary
        );
        assert_eq!(classify_media_failure(None), Handoff::Temporary);
    }

    #[tokio::test]
    async fn confirm_trial_child_stops_dummy_process() {
        let mut child = super::super::tests::dummy_child();
        assert!(trial_child_alive(&mut child));
        assert!(confirm_trial_child_stopped(&mut child).await);
        assert!(!trial_child_alive(&mut child));
    }

    fn trial_signature(policy: &SplitPolicy) -> SplitSignature {
        SplitSignature::from(policy)
    }

    #[test]
    fn split_signature_tracks_effective_split_policy() {
        let a = SplitPolicy {
            soop: false,
            on_title: true,
            max_duration: Some(Duration::from_secs(60)),
            max_size: Some(1024),
            segment_secs: 60,
        };
        let b = SplitPolicy {
            segment_secs: 30,
            ..a.clone()
        };
        assert_ne!(trial_signature(&a), trial_signature(&b));
        assert_eq!(trial_signature(&a), trial_signature(&a.clone()));
    }

    /// 同一个候选进程跨过正式接管点：不重取地址、不重启；旧段另行后台收尾；
    /// 新段继承任务标识/累计时长并正确扣除重合区间。
    #[tokio::test]
    async fn same_process_takeover_swaps_active_and_preserves_task_timing() {
        use super::super::tests::{
            dummy_child, seed_recovery_session_with_id, test_active, test_recorder,
        };
        use crate::platform::{Codec, StreamCandidate, StreamFormat};

        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("old.flv");
        let new_path = dir.path().join("new.flv");
        std::fs::write(segment::part_name(&old_path, 0), vec![1u8; 188]).unwrap();

        let rec = Arc::new(test_recorder("quality-takeover-core"));
        seed_recovery_session_with_id(&rec.db, &old_path, "s-old");
        let room = rec.db.get_room("r1").unwrap().unwrap();
        let (settings, _, prefs, split, post) = rec.effective_start_settings(&room);
        let old_progress =
            timeline::Progress::fixed_at(120_000, None, 1_700_000_000_000, 1_700_000_120_000);
        let mut old_timeline = timeline::Timeline::default();
        old_timeline.set_session("s-old");
        old_timeline.update(&old_path, 1_700_000_000_000, 0, &old_progress);
        assert_eq!(old_timeline.duration_ms(), 120_000);

        let mut old = test_active("r1", "s-old", &old_path, dummy_child(), "标题");
        old.recording.task_id = Some("task-root".into());
        old.recording.task_elapsed_base_ms = 1_000;
        old.recording.quality = "高清".into();
        old.qn = 250;
        old.target_qn = prefs.qn;
        old.plan_qn = prefs.qn;
        old.prefs = prefs;
        old.line = room.record_line.clone();
        old.split = split.clone();
        old.post = post.clone();
        old.auto_ass = settings.record_danmaku_auto_ass;
        old.live_started_at = room.started_at;
        old.live_started_source = None;
        old.timeline = old_timeline;
        old.progress = old_progress;
        old.first_part = 0;
        old.writer_start_ms = 1_700_000_000_000;
        old.process_media = true;
        old.confirmed_media = true;
        let old_pid = old.child.as_ref().unwrap().id();

        let snap = ActiveSnapshot {
            session_id: "s-old".into(),
            process_seq: old.process_seq,
            path: old_path.clone(),
            platform: "bilibili".into(),
            target_qn: old.target_qn,
            qn: old.qn,
            prefs: old.prefs,
            preferred_line: old.line.clone(),
            split: SplitSignature::from(&old.split),
            post_digest: post_digest(&old.post),
            auto_ass: old.auto_ass,
            live_started_at: old.live_started_at,
            live_started_source: old.live_started_source,
            progress_ms: 0,
        };
        let parts = effective_parts(&rec, &room);
        let fingerprint = HandoffFingerprint {
            platform: room.platform.clone(),
            started_at: room.started_at,
            generation: rec
                .room_start_gate("r1")
                .removed_generation
                .load(Ordering::SeqCst),
            monitor_paused: room.monitor_paused,
            auto_record: room.auto_record,
            prefs: parts.prefs,
            line: room.record_line.clone(),
            settings_digest: parts.settings_digest,
            split: parts.split,
            post_digest: parts.post_digest,
            auto_ass: parts.auto_ass,
            live_started_at: room.started_at,
        };
        assert!(fingerprint.matches_snapshot(&snap));

        std::fs::write(&new_path, b"").unwrap();
        rec.db
            .reserve_quality_trial("s-old", "s-new", &new_path)
            .unwrap();
        std::fs::write(segment::part_name(&new_path, 0), vec![2u8; 188]).unwrap();
        let route = crate::proxy::manager()
            .route("bilibili", crate::proxy::Purpose::Media, None)
            .unwrap();
        let candidate = StreamCandidate {
            id: "orig".into(),
            name: "原画".into(),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("http://example.invalid/live.flv".into()),
            headers: Default::default(),
            attrs: [("qn".to_owned(), "10000".to_owned())]
                .into_iter()
                .collect(),
        };
        let media = crate::proxy::media::prepare(&route, &candidate)
            .await
            .unwrap();
        let trial_child = dummy_child();
        let new_pid = trial_child.id();
        let trial = SegmentTrial {
            credential_generation: 0,
            quality_ranks: Vec::new(),
            path: new_path.clone(),
            session_id: "s-new".into(),
            danmaku: None,
            chat_create_failed: false,
            danmaku_path: new_path.with_extension("jsonl"),
            child: trial_child,
            progress: timeline::Progress::fixed_at(
                6_000,
                None,
                1_700_000_000_000,
                1_700_000_006_000,
            ),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            media,
            started_mono: Instant::now(),
            started_at: 1_700_000_000,
            candidate,
            line: "原画线路".into(),
            actual_qn: 10_000,
            quality_history: vec![QualitySegment {
                at: 1_700_000_000,
                qn: 10_000,
                quality: "原画".into(),
                line: "原画线路".into(),
            }],
            host_name: "主播".into(),
            live_started_at: Some(1),
            live_started_source: None,
            target_qn: prefs.qn,
            plan_qn: prefs.qn,
            target_quality: "原画".into(),
            prefs,
            split,
            post,
            auto_ass: settings.record_danmaku_auto_ass,
            notify_live: false,
            notify_error: false,
            title: "标题".into(),
            title_changes: Vec::new(),
            writer_start_ms: 1_700_000_000_000,
            platform: "bilibili".into(),
            preferred_line: room.record_line.clone(),
            egress_key: 0,
            quality_trial: true,
            writer_pid: new_pid,
        };
        rec.inner.lock().unwrap().insert("r1".into(), old);

        let committed = rec
            .commit_quality_handoff(
                "r1",
                &snap,
                &fingerprint,
                Instant::now() + Duration::from_secs(5),
                Box::new(trial),
                4_000,
                None,
                || true,
            )
            .await
            .ok()
            .expect("接管应成功");
        assert_eq!(committed.new_session_id, "s-new");
        assert_eq!(committed.previous.recording.session_id, "s-old");
        assert_eq!(
            committed.previous.stop_reason.as_deref(),
            Some("quality_upgrade")
        );
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").expect("新段已接管");
            assert_eq!(active.recording.session_id, "s-new");
            let pid = active.child.as_ref().unwrap().id();
            assert_eq!(pid, new_pid, "接管必须继续使用同一个试录进程");
            assert_ne!(pid, old_pid);
            assert_eq!(active.recording.task_id.as_deref(), Some("task-root"));
            assert_eq!(
                active.recording.task_elapsed_base_ms,
                1_000 + 120_000 - 4_000
            );
            assert_eq!(active.promotion_baseline_ms, 6_000);
            assert_eq!(active.timeline.duration_ms(), 6_000);
            assert_eq!(active.process_seq, 1);
        }
        let old_row = rec.db.get_session("s-old").unwrap().unwrap();
        let new_row = rec.db.get_session("s-new").unwrap().unwrap();
        assert_eq!(old_row.group_id.as_deref(), Some("s-old"));
        assert_eq!(new_row.group_id.as_deref(), Some("s-old"));
        assert_eq!(new_row.clip_index, 1);
        assert_eq!(new_row.quality.as_deref(), Some("原画"));
        assert!(rec
            .db
            .pending_clip_groups()
            .unwrap()
            .iter()
            .any(|group| group == "s-old"));
        // 临时行保留到旧段收尾完成，崩溃时可按接收边界恢复弹幕归属；
        // 完成后幂等清理，后续同任务再次试录可重新预留。
        let next_path = dir.path().join("next.flv");
        std::fs::write(&next_path, b"").unwrap();
        assert!(rec
            .db
            .reserve_quality_trial("s-new", "s-next", &next_path)
            .is_err());
        rec.db.finish_quality_trial("s-new").unwrap();
        rec.db.finish_quality_trial("s-new").unwrap();
        rec.db
            .reserve_quality_trial("s-new", "s-next", &next_path)
            .unwrap();
        rec.db.finish_quality_trial("s-next").unwrap();

        let mut previous = committed.previous;
        if let Some(mut child) = previous.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let mut entry = rec.inner.lock().unwrap().remove("r1").unwrap();
        if let Some(mut child) = entry.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}
