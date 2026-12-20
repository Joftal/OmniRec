use super::*;

use std::cmp::Ordering as CmpOrdering;

mod policy;
pub(super) use policy::PromotionHistory;
use policy::{
    head_of_queue, merge_room_work, PromotionKey, QueuedWork, RestoreReason, RestoreStage,
    SceneIdentity, MAX_TRIAL_FAILURES,
};

static NEXT_RESTORATION_INSTANCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// 已知降档后的周期检查间隔下限/上限：按房间错开 10～15 分钟。
pub(super) const RESTORE_INTERVAL_MIN_SECS: u64 = 10 * 60;
pub(super) const RESTORE_INTERVAL_SPAN_SECS: u64 = 5 * 60 + 1;

/// 协调器在完成独立试录、接缝校验与真正交接后返回的结果。
///
/// 本模块绝不主动停止旧流：只有协调器确认能够安全接上并完成交接时才返回
/// `Switched`；其他结果继续保留当前录像。`Temporary` 和 `Lagging` 表示已经真正发起过试录并
/// 因可重试原因失败；`RetryLater` 表示查询/取流等尚未真正试录，不扣试录次数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handoff {
    Switched,
    Deferred,
    RetryLater,
    Lagging,
    Temporary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    Periodic,
    Credential,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConnectionKey {
    session_id: String,
    process_seq: u64,
}

impl ConnectionKey {
    fn of(active: &Active) -> Self {
        Self {
            session_id: active.recording.session_id.clone(),
            process_seq: active.process_seq as u64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCredential {
    key: ConnectionKey,
    since: Instant,
}

/// 单个活动录像的恢复状态。随 `Active` 重建由协调器在兼容换段时克隆，
/// 因此本场内已确认的最高档会随同场继承；目标改变时在 `on_media` 中重置。
/// 试录失败次数、凭据单次检查与待办等属于当前正式连接，换连接后重新计算。
#[derive(Debug)]
pub(super) struct Restoration {
    scene_target: Option<u32>,
    scene_platform: Option<String>,
    highest_seen_qn: Option<u32>,
    next_check: Option<Instant>,
    paused: bool,
    pause_epoch: u32,
    deferred: Option<ConnectionKey>,
    last_tick: Option<Instant>,

    connection: Option<ConnectionKey>,
    /// 试录失败次数所归属的有效目标；目标真正变化后重新计数。
    attempt_target: Option<u32>,
    attempts: u32,
    /// 未确认降档的凭据恢复是否已经用掉唯一一次检查机会。
    credential_once_checked: bool,
    credential_fingerprint: Option<u64>,
    credential_pending: Option<PendingCredential>,
    credential_inflight: Option<ConnectionKey>,
    /// 当前连接的拿手主动接管待观察记录。
    promotion_pending: Option<u64>,
    promotion_paused: bool,
    /// 本连接的场次身份（跨任务暂停继承只在有确认依据时使用）。
    scene: Option<SceneIdentity>,
    stage: Option<RestoreStage>,
    reason: Option<RestoreReason>,
    /// 同任务内的连接实例标识：无法确认同场的独立任务不共用暂停记录。
    task_instance: u64,
}

impl Default for Restoration {
    fn default() -> Self {
        Self {
            scene_target: None,
            scene_platform: None,
            highest_seen_qn: None,
            next_check: None,
            paused: false,
            pause_epoch: 0,
            deferred: None,
            last_tick: None,
            connection: None,
            attempt_target: None,
            attempts: 0,
            credential_once_checked: false,
            credential_fingerprint: None,
            credential_pending: None,
            credential_inflight: None,
            promotion_pending: None,
            promotion_paused: false,
            scene: None,
            stage: None,
            reason: None,
            task_instance: NEXT_RESTORATION_INSTANCE
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
}

impl Clone for Restoration {
    fn clone(&self) -> Self {
        // 同场另存继承最高档依据与场次身份；新连接重新计算试录次数、
        // 凭据待办和未结算的短时状态，但保留同场暂停与已恢复提示。
        let keep_status = matches!(self.stage, Some(RestoreStage::Restored))
            || self.reason == Some(RestoreReason::Unstable);
        Self {
            scene_target: self.scene_target,
            scene_platform: self.scene_platform.clone(),
            highest_seen_qn: self.highest_seen_qn,
            next_check: None,
            paused: self.paused,
            pause_epoch: self.pause_epoch,
            deferred: None,
            last_tick: None,
            connection: None,
            attempt_target: None,
            attempts: 0,
            credential_once_checked: self.credential_once_checked,
            credential_fingerprint: self.credential_fingerprint,
            credential_pending: None,
            credential_inflight: None,
            promotion_pending: self.promotion_pending,
            promotion_paused: self.promotion_paused,
            scene: self.scene.clone(),
            stage: if keep_status { self.stage } else { None },
            reason: if keep_status { self.reason } else { None },
            task_instance: self.task_instance,
        }
    }
}

impl Restoration {
    fn is_deferred_for(&self, key: &ConnectionKey) -> bool {
        self.deferred.as_ref() == Some(key)
    }

    /// 标记暂停状态；返回是否从暂停恢复（恢复时需要重新错开，不能补跑积压检查）。
    fn set_periodic_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused {
            if paused {
                self.next_check = None;
            }
            return false;
        }
        self.paused = paused;
        self.next_check = None;
        if paused {
            false
        } else {
            self.pause_epoch = self.pause_epoch.wrapping_add(1);
            true
        }
    }

    fn set_stage(&mut self, stage: Option<RestoreStage>, reason: Option<RestoreReason>) -> bool {
        let changed = self.stage != stage || self.reason != reason;
        self.stage = stage;
        self.reason = reason;
        changed
    }

    fn reset_scene(&mut self, target_qn: u32, platform: &str) {
        self.scene_target = Some(target_qn);
        self.scene_platform = Some(platform.to_string());
        self.highest_seen_qn = None;
        self.next_check = None;
        self.deferred = None;
        self.attempts = 0;
        self.attempt_target = Some(target_qn);
        self.credential_once_checked = false;
        self.credential_fingerprint = None;
        self.credential_pending = None;
        self.credential_inflight = None;
        self.promotion_pending = None;
        self.promotion_paused = false;
        self.stage = None;
        self.reason = None;
    }

    /// 新正式连接：重置单连接试录次数、待办与连接级状态；同任务暂停与最高档保持。
    fn sync_connection(&mut self, key: ConnectionKey) -> bool {
        if self.connection.as_ref() == Some(&key) {
            return false;
        }
        let had_connection = self.connection.is_some();
        self.connection = Some(key);
        if !had_connection {
            return false;
        }
        let before = (self.attempts, self.stage, self.reason);
        self.attempts = 0;
        self.attempt_target = None;
        self.credential_pending = None;
        self.credential_inflight = None;
        self.deferred = None;
        self.next_check = None;
        self.last_tick = None;
        match self.reason {
            Some(
                RestoreReason::Limit
                | RestoreReason::Unavailable
                | RestoreReason::Lag
                | RestoreReason::Temporary
                | RestoreReason::Unsafe
                | RestoreReason::Credential,
            ) => {
                self.stage = None;
                self.reason = None;
            }
            Some(RestoreReason::Unstable) => {
                if self.stage == Some(RestoreStage::Checking) {
                    self.stage = None;
                    self.reason = None;
                }
            }
            None => {
                if matches!(
                    self.stage,
                    Some(RestoreStage::Checking | RestoreStage::CheckedOnce)
                ) {
                    self.stage = None;
                    self.reason = None;
                }
            }
        }
        before != (self.attempts, self.stage, self.reason)
    }

    /// 有效目标变化：试录次数与凭据单次机会按目标重新计算，同场历史限制仍在
    /// `PromotionHistory` 中按目标单独保留。
    fn sync_target(&mut self, target_qn: u32) -> bool {
        if self.attempt_target == Some(target_qn) {
            return false;
        }
        let had_target = self.attempt_target.is_some();
        self.attempt_target = Some(target_qn);
        if !had_target {
            return false;
        }
        let before = (self.attempts, self.stage, self.reason);
        self.attempts = 0;
        self.credential_once_checked = false;
        self.credential_fingerprint = None;
        self.credential_pending = None;
        self.credential_inflight = None;
        self.deferred = None;
        self.next_check = None;
        self.promotion_pending = None;
        self.promotion_paused = false;
        self.stage = None;
        self.reason = None;
        before != (self.attempts, self.stage, self.reason)
    }

    fn apply_history_pause(&mut self) -> bool {
        let mut changed = self.set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Unstable));
        if self.next_check.take().is_some() {
            changed = true;
        }
        if self.credential_pending.take().is_some() {
            changed = true;
        }
        self.promotion_paused = true;
        changed
    }

    fn clear_history_pause(&mut self) -> bool {
        let mut changed = false;
        if self.promotion_paused {
            self.promotion_paused = false;
            changed = true;
        }
        if self.stage == Some(RestoreStage::Paused) && self.reason == Some(RestoreReason::Unstable)
        {
            self.stage = None;
            self.reason = None;
            changed = true;
        }
        changed
    }

    fn set_paused_limit(&mut self) -> bool {
        let changed = self.set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Limit));
        self.next_check = None;
        self.credential_pending = None;
        changed
    }

    fn cancel_checking(&mut self) -> bool {
        if self.stage == Some(RestoreStage::Checking) {
            self.stage = None;
            self.reason = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(super) fn pending_check_at(&self) -> Option<Instant> {
        self.next_check
    }

    #[cfg(test)]
    pub(super) fn highest_seen(&self) -> Option<u32> {
        self.highest_seen_qn
    }

    #[cfg(test)]
    pub(super) fn is_deferred(&self) -> bool {
        self.deferred.is_some()
    }

    #[cfg(test)]
    fn attempts(&self) -> u32 {
        self.attempts
    }
}

fn publish_restore_status(restore: &Restoration, recording: &mut RecordingInfo) -> bool {
    let stage = restore.stage.map(RestoreStage::as_str);
    let reason = restore.reason.map(RestoreReason::as_str);
    let changed = recording.restore_stage.as_deref() != stage
        || recording.restore_reason.as_deref() != reason
        || recording.restore_attempts != restore.attempts;
    if changed {
        recording.restore_stage = stage.map(str::to_owned);
        recording.restore_reason = reason.map(str::to_owned);
        recording.restore_attempts = restore.attempts;
    }
    changed
}

fn capture_scene(active: &Active) -> SceneIdentity {
    let platform = active.platform.as_str();
    let reliable_live = crate::scene::reliable_start_seconds(
        platform,
        active.live_started_at,
        active.live_started_source,
        true,
    );
    let room_id = active.recording.room_id.clone();
    let generation = crate::monitor::evidence::scene_generation(&room_id);
    let room_epoch = crate::monitor::evidence::epoch(&room_id);
    SceneIdentity::new(platform, room_id, reliable_live, generation, room_epoch)
}

fn ensure_scene(active: &mut Active) -> SceneIdentity {
    if let Some(scene) = active.restore.scene.as_ref() {
        return scene.clone();
    }
    let scene = capture_scene(active);
    active.restore.scene = Some(scene.clone());
    scene
}

fn credential_fingerprint(platform: &str) -> u64 {
    // 只保存摘要用于识别“相同凭据重复保存/刷新”，不记录 Cookie 原文。
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    if let Some(cookie) = crate::credential::get(platform) {
        for byte in cookie.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash ^= u64::from(crate::credential::is_ok(platform));
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    hash
}

fn credential_checked_for(restore: &Restoration, fingerprint: u64) -> bool {
    restore.credential_once_checked
        && restore
            .credential_fingerprint
            .is_none_or(|seen| seen == fingerprint)
}

fn is_highest_marker(qn: u32) -> bool {
    qn == 0 || qn == crate::settings::RECORD_QN_HIGHEST
}

/// 房间级错峰延迟：同一房间同一 epoch 稳定落在 600..=900 秒，不同房间尽量散开。
fn restore_delay(room_id: &str, epoch: u32) -> Duration {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in room_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= u64::from(epoch).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 32;
    let offset = hash % RESTORE_INTERVAL_SPAN_SECS;
    Duration::from_secs(RESTORE_INTERVAL_MIN_SECS + offset)
}

trait QualityRules {
    fn compare(
        &self,
        platform: &str,
        list: &[omnirec_ipc::QualityInfo],
        a: u32,
        b: u32,
    ) -> Option<CmpOrdering>;
    fn allowed(
        &self,
        platform: &str,
        list: &[omnirec_ipc::QualityInfo],
        target: u32,
        actual: u32,
    ) -> bool;
}

struct PlatformRules;

impl QualityRules for PlatformRules {
    fn compare(
        &self,
        platform: &str,
        list: &[omnirec_ipc::QualityInfo],
        a: u32,
        b: u32,
    ) -> Option<CmpOrdering> {
        crate::platform::compare_quality(platform, list, a, b)
    }

    fn allowed(
        &self,
        platform: &str,
        list: &[omnirec_ipc::QualityInfo],
        target: u32,
        actual: u32,
    ) -> bool {
        crate::platform::allowed_quality(platform, list, target, actual)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryMode {
    Explicit,
    Highest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecoveryRequest {
    mode: RecoveryMode,
    /// 传给取流选择的期望目标（显式目标或「最高可用」哨兵）。
    request_qn: u32,
    /// 主动恢复要求完整达到的档位；最高可用为全场已确认最高档。
    required_qn: u32,
    current_qn: u32,
    /// 是否已知降档；凭据恢复在最高可用上即使暂时健康也允许单次发现新档。
    degraded: bool,
}

#[allow(clippy::too_many_arguments)]
fn plan_restore_with<R: QualityRules>(
    rules: &R,
    platform: &str,
    ranks: &[omnirec_ipc::QualityInfo],
    target_qn: u32,
    current_qn: u32,
    highest_seen: Option<u32>,
    quality_state: Option<&str>,
    trigger: Trigger,
) -> Option<RecoveryRequest> {
    if current_qn == 0 || is_highest_marker(current_qn) {
        return None;
    }
    let state = quality_state.unwrap_or("");
    // D5：临时超档不主动降回；同档换线不为了线路/码率切换。
    if matches!(state, "higher" | "alternate") {
        return None;
    }
    // 明确 deferred（例如权限缺失/目标暂缓）不做周期请求，等凭据恢复再查。
    if trigger == Trigger::Periodic && state == "deferred" {
        return None;
    }

    if is_highest_marker(target_qn) {
        let floor = highest_seen
            .filter(|qn| *qn > 0 && !is_highest_marker(*qn))
            .unwrap_or(current_qn);
        let floor_cmp = rules.compare(platform, ranks, floor, current_qn)?;
        let (required_qn, degraded) = match floor_cmp {
            CmpOrdering::Greater => (floor, true),
            CmpOrdering::Equal => {
                if trigger == Trigger::Periodic {
                    return None;
                }
                (floor, false)
            }
            CmpOrdering::Less => {
                if trigger == Trigger::Periodic {
                    return None;
                }
                (current_qn, false)
            }
        };
        return Some(RecoveryRequest {
            mode: RecoveryMode::Highest,
            // 不把 40000 当真实档位比较；它只作为「最高可用」请求哨兵。
            request_qn: crate::settings::RECORD_QN_HIGHEST,
            required_qn,
            current_qn,
            degraded,
        });
    }

    let target_cmp = rules.compare(platform, ranks, target_qn, current_qn)?;
    if target_cmp != CmpOrdering::Greater {
        // 已达到目标、临时超档或关系无法确认都不发起主动恢复。
        return None;
    }
    Some(RecoveryRequest {
        mode: RecoveryMode::Explicit,
        request_qn: target_qn,
        required_qn: target_qn,
        current_qn,
        degraded: true,
    })
}

fn candidate_allowed_with<R: QualityRules>(
    rules: &R,
    platform: &str,
    ranks: &[omnirec_ipc::QualityInfo],
    request: &RecoveryRequest,
    actual_qn: u32,
) -> bool {
    if actual_qn == 0 || is_highest_marker(actual_qn) {
        return false;
    }
    if !rules.allowed(platform, ranks, request.request_qn, actual_qn) {
        return false;
    }
    let Some(upgrade) = rules.compare(platform, ranks, actual_qn, request.current_qn) else {
        return false;
    };
    if upgrade != CmpOrdering::Greater {
        return false;
    }
    match request.mode {
        // D6：显式目标只接受完整目标档，不能拿中间档凑数。
        RecoveryMode::Explicit => actual_qn == request.required_qn,
        // 最高可用：完整达到本场已确认最高档（或更高），中间档保持当前。
        RecoveryMode::Highest => matches!(
            rules.compare(platform, ranks, actual_qn, request.required_qn),
            Some(CmpOrdering::Greater | CmpOrdering::Equal)
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn observe_media_with<R: QualityRules>(
    restore: &mut Restoration,
    rules: &R,
    platform: &str,
    room_id: &str,
    session_id: &str,
    process_seq: u64,
    target_qn: u32,
    current_qn: u32,
    quality_state: Option<&str>,
    ranks: &[omnirec_ipc::QualityInfo],
    now: Instant,
) {
    let key = ConnectionKey {
        session_id: session_id.to_string(),
        process_seq,
    };
    restore.sync_connection(key);
    restore.sync_target(target_qn);
    if restore.scene_target != Some(target_qn)
        || restore.scene_platform.as_deref() != Some(platform)
    {
        restore.reset_scene(target_qn, platform);
    }
    restore.scene_target = Some(target_qn);
    restore.scene_platform = Some(platform.to_string());
    // 新的有效媒体/已提交画质变化结束上一连接的 D7 暂缓，后续自然重连可重新检查。
    restore.deferred = None;

    if current_qn > 0 && !is_highest_marker(current_qn) {
        match restore.highest_seen_qn {
            None => restore.highest_seen_qn = Some(current_qn),
            Some(previous) if previous == current_qn => {}
            Some(previous) => {
                if rules.compare(platform, ranks, current_qn, previous)
                    == Some(CmpOrdering::Greater)
                {
                    restore.highest_seen_qn = Some(current_qn);
                }
            }
        }
    }

    let eligible = plan_restore_with(
        rules,
        platform,
        ranks,
        target_qn,
        current_qn,
        restore.highest_seen_qn,
        quality_state,
        Trigger::Periodic,
    )
    .is_some();
    if eligible {
        if restore.next_check.is_none() && !restore.paused {
            restore.next_check = Some(now + restore_delay(room_id, restore.pause_epoch));
        }
    } else {
        restore.next_check = None;
    }
}

/// 有效媒体确认、兼容换段交接及实际画质提交后调用。
pub(super) fn on_media(active: &mut Active, now: Instant) {
    let platform = active.platform.clone();
    let room_id = active.recording.room_id.clone();
    let session_id = active.recording.session_id.clone();
    let process_seq = active.process_seq as u64;
    let target_qn = active.target_qn;
    let current_qn = active.qn;
    let reference = if is_highest_marker(target_qn) {
        (active.restore.scene_target == Some(target_qn))
            .then_some(active.restore.highest_seen_qn)
            .flatten()
            .unwrap_or(current_qn)
    } else {
        target_qn
    };
    let line_changed = active.line.as_ref().is_some_and(|v| {
        v != &active.recording.line
            && active
                .process_cdn
                .as_ref()
                .is_none_or(|cdn| v != &format!("cdn:{cdn}"))
    });
    active.recording.quality_state = if is_highest_marker(current_qn) {
        None
    } else {
        match crate::platform::compare_quality(
            &platform,
            &active.quality_ranks,
            current_qn,
            reference,
        ) {
            Some(CmpOrdering::Less) => Some("lower".into()),
            Some(CmpOrdering::Greater) if !is_highest_marker(target_qn) => Some("higher".into()),
            _ if line_changed => Some("alternate".into()),
            _ => None,
        }
    };
    active.restore.last_tick = None;
    active.restore.next_check = None;
    if active.restore.scene.is_none() {
        let scene = capture_scene(active);
        active.restore.scene = Some(scene);
    }
    let quality_state = active.recording.quality_state.clone();
    let ranks = active.quality_ranks.clone();
    observe_media_with(
        &mut active.restore,
        &PlatformRules,
        &platform,
        &room_id,
        &session_id,
        process_seq,
        target_qn,
        current_qn,
        quality_state.as_deref(),
        &ranks,
        now,
    );
    if active.recording.quality_state.as_deref() == Some("lower")
        && active.restore.stage == Some(RestoreStage::Restored)
    {
        active.restore.stage = None;
        active.restore.reason = None;
    }
    publish_restore_status(&active.restore, &mut active.recording);
}

fn pending_settings_change(
    current_target: u32,
    connection_line: Option<&str>,
    saved_target: u32,
    saved_line: Option<&str>,
) -> bool {
    current_target != saved_target || connection_line != saved_line
}

/// 结算一次主动恢复尝试的结果；`Temporary` 和 `Lagging` 才增加试录失败次数。
fn finish_outcome(
    restore: &mut Restoration,
    outcome: Handoff,
    key: ConnectionKey,
    room_id: &str,
    now: Instant,
    degraded: bool,
) {
    match outcome {
        Handoff::Switched => {
            restore.next_check = None;
            restore.deferred = None;
            restore.attempts = 0;
            restore.credential_inflight = None;
            restore.set_stage(Some(RestoreStage::Restored), None);
        }
        Handoff::Deferred => {
            restore.deferred = Some(key);
            restore.next_check = None;
            restore.set_stage(Some(RestoreStage::Deferred), Some(RestoreReason::Unsafe));
        }
        Handoff::RetryLater => {
            if degraded {
                restore.next_check = Some(now + restore_delay(room_id, restore.pause_epoch));
                restore.set_stage(
                    Some(RestoreStage::Retrying),
                    Some(RestoreReason::Unavailable),
                );
            } else {
                restore.next_check = None;
                restore.credential_once_checked = true;
                restore.set_stage(
                    Some(RestoreStage::CheckedOnce),
                    Some(RestoreReason::Credential),
                );
            }
        }
        Handoff::Temporary | Handoff::Lagging => {
            restore.attempts = if degraded {
                restore.attempts.saturating_add(1).min(MAX_TRIAL_FAILURES)
            } else {
                1
            };
            if degraded {
                if restore.attempts >= MAX_TRIAL_FAILURES {
                    restore.next_check = None;
                    restore.set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Limit));
                } else {
                    restore.next_check = Some(now + restore_delay(room_id, restore.pause_epoch));
                    let reason = if outcome == Handoff::Lagging {
                        RestoreReason::Lag
                    } else {
                        RestoreReason::Temporary
                    };
                    restore.set_stage(Some(RestoreStage::Retrying), Some(reason));
                }
            } else {
                restore.next_check = None;
                restore.credential_once_checked = true;
                restore.set_stage(
                    Some(RestoreStage::CheckedOnce),
                    Some(RestoreReason::Credential),
                );
            }
        }
    }
}

/// 待观察的正式主动接管在确认同场短连接退出后结算一次。
pub(super) fn promotion_started(rec: &Recorder, active: &mut Active) {
    let key = ConnectionKey::of(active);
    active.restore.sync_connection(key);
    active.restore.sync_target(active.target_qn);
    let instance = active.restore.task_instance;
    let target = active.target_qn;
    let scene = ensure_scene(active);
    let history_key = PromotionKey::for_instance(scene, target, instance);
    let old = active.restore.promotion_pending.take();
    let (id, paused) = {
        let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        if let Some(old) = old {
            history.abandon(old);
        }
        let paused = history.is_paused(&history_key);
        let id = history.start(history_key);
        (id, paused)
    };
    active.restore.promotion_pending = Some(id);
    active.restore.attempts = 0;
    active.restore.attempt_target = Some(target);
    active.restore.credential_pending = None;
    active.restore.credential_inflight = None;
    active.restore.deferred = None;
    active.restore.next_check = None;
    active.restore.promotion_paused = paused;
    if paused {
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Unstable));
    } else {
        active.restore.set_stage(Some(RestoreStage::Restored), None);
    }
    publish_restore_status(&active.restore, &mut active.recording);
}

/// 确认接管后的短连接退出（含正常 EOF、异常断开与卡死）且仍在同一场时调用。
pub(super) fn promotion_failed(rec: &Recorder, active: &mut Active) {
    let Some(id) = active.restore.promotion_pending.take() else {
        return;
    };
    let result = {
        let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        history.fail(id)
    };
    let Some(result) = result else {
        return;
    };
    active.restore.credential_pending = None;
    active.restore.next_check = None;
    active.restore.promotion_paused = result.paused;
    if result.paused {
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Unstable));
    } else {
        active
            .restore
            .set_stage(Some(RestoreStage::Retrying), Some(RestoreReason::Unstable));
    }
    publish_restore_status(&active.restore, &mut active.recording);
}

/// 主动接管后确认录稳时调用：清空连续未稳次数，但不解除已触发的暂停。
pub(super) fn promotion_stable(rec: &Recorder, active: &mut Active) {
    let Some(id) = active.restore.promotion_pending.take() else {
        return;
    };
    let result = {
        let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        history.stable(id)
    };
    let Some(result) = result else {
        return;
    };
    active.restore.promotion_paused = result.paused;
    if result.paused {
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(RestoreReason::Unstable));
    } else {
        active.restore.set_stage(Some(RestoreStage::Restored), None);
    }
    publish_restore_status(&active.restore, &mut active.recording);
}

/// 确认下播或换场：该房间旧场的暂停与待观察记录全部作废。
pub(super) fn scene_ended(rec: &Recorder, id: &str) {
    let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
    history.end_room(id);
}

/// 开录初始化可选调用：同场同目标已有两次未录稳暂停时立即同步到新任务。
#[allow(dead_code)]
pub(super) fn inherit_scene_limits(rec: &Recorder, active: &mut Active) {
    let instance = active.restore.task_instance;
    let target = active.target_qn;
    let scene = ensure_scene(active);
    let key = PromotionKey::for_instance(scene, target, instance);
    let paused = {
        let history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        history.is_paused(&key)
    };
    if paused && active.restore.apply_history_pause() {
        publish_restore_status(&active.restore, &mut active.recording);
    }
}

fn credential_ready_at(active: &Active, key: &ConnectionKey) -> Option<Instant> {
    if active.stop_reason.is_some()
        || active.restore.promotion_paused
        || active.restore.stage == Some(RestoreStage::Paused)
        || active.restore.credential_inflight.as_ref() == Some(key)
    {
        return None;
    }
    active
        .restore
        .credential_pending
        .as_ref()
        .filter(|pending| pending.key == *key)
        .map(|pending| pending.since)
}

fn periodic_ready_at(active: &Active, key: &ConnectionKey, now: Instant) -> Option<Instant> {
    if active.stop_reason.is_some()
        || active.wait.is_some()
        || !active.process_media
        || active.upgrading
        || active.pending_settings.is_some()
        || active.pending_respawn.is_some()
        || active.child.is_none()
        || !active.confirmed_media
        || !active.retry.is_stable()
        || active.restore.paused
        || active.restore.promotion_paused
        || active.restore.stage == Some(RestoreStage::Paused)
        || active.restore.deferred.as_ref() == Some(key)
        || active.recording.quality_state.as_deref() != Some("lower")
    {
        return None;
    }
    active.restore.next_check.filter(|due| *due <= now)
}

#[derive(Clone)]
struct AttemptSnapshot {
    target_qn: u32,
    prefs: StreamPrefs,
    platform: String,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
}

enum AttemptPrep {
    Skip {
        broadcast: bool,
    },
    Ready {
        key: ConnectionKey,
        request: RecoveryRequest,
        snapshot: AttemptSnapshot,
        broadcast: bool,
    },
}

struct CredentialInflightGuard<'a> {
    rec: &'a Recorder,
    room_id: &'a str,
    key: ConnectionKey,
}

impl Drop for CredentialInflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.rec.inner.lock() {
            if let Some(active) = inner.get_mut(self.room_id) {
                if active.restore.credential_inflight.as_ref() == Some(&self.key) {
                    active.restore.credential_inflight = None;
                }
            }
        }
    }
}

impl Recorder {
    fn restore_queue_head(&self, now: Instant) -> Option<QueuedWork> {
        let inner = self.inner.lock().expect("录制状态被污染");
        let items: Vec<QueuedWork> = inner
            .iter()
            .filter_map(|(room_id, active)| {
                let key = ConnectionKey::of(active);
                let at = merge_room_work(
                    credential_ready_at(active, &key),
                    periodic_ready_at(active, &key, now),
                )?;
                Some(QueuedWork {
                    room_id: room_id.clone(),
                    at,
                })
            })
            .collect();
        head_of_queue(&items).cloned()
    }

    /// watcher 只为已降档的任务检查到期时间，并派发遇忙保留的凭据待办。
    /// 暂停、待生效和唤醒均重新错峰；多房间按唯一队列项公平轮转。
    pub(super) fn schedule_restore(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &Arc<StreamBroker>,
        room_id: &str,
    ) {
        let now = Instant::now();
        let mut broadcast = false;
        let prepared = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(a) = inner.get_mut(room_id) else {
                return;
            };
            let key = ConnectionKey::of(a);
            let mut changed = a.restore.sync_connection(key.clone());
            changed |= a.restore.sync_target(a.target_qn);
            let scene = ensure_scene(a);
            let instance = a.restore.task_instance;
            let promotion_key = PromotionKey::for_instance(scene, a.target_qn, instance);
            let paused = {
                let history = self.promotion_history.lock().expect("恢复历史状态被污染");
                history.is_paused(&promotion_key)
            };
            if paused {
                changed |= a.restore.apply_history_pause();
            } else if a.restore.promotion_paused
                && a.restore.stage == Some(RestoreStage::Paused)
                && a.restore.reason == Some(RestoreReason::Unstable)
            {
                changed |= a.restore.clear_history_pause();
            }
            if changed {
                changed = publish_restore_status(&a.restore, &mut a.recording);
            }
            if changed {
                broadcast = true;
            }
            if paused {
                None
            } else {
                let cred_pending = a
                    .restore
                    .credential_pending
                    .as_ref()
                    .is_some_and(|p| p.key == key && a.stop_reason.is_none());
                let periodic_interest = a.recording.quality_state.as_deref() == Some("lower")
                    && a.stop_reason.is_none()
                    && a.wait.is_none()
                    && a.process_media
                    && a.pending_settings.is_none();
                if !cred_pending && !periodic_interest {
                    None
                } else {
                    let mut periodic_allowed = periodic_interest;
                    if periodic_interest {
                        if a.restore.last_tick.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(10)
                        }) {
                            periodic_allowed = false;
                        } else {
                            if a.restore.last_tick.is_some_and(|t| {
                                now.saturating_duration_since(t) > Duration::from_secs(60)
                            }) {
                                a.restore.next_check =
                                    Some(now + restore_delay(room_id, a.restore.pause_epoch));
                            }
                            a.restore.last_tick = Some(now);
                        }
                    }
                    if cred_pending || periodic_allowed {
                        Some(key)
                    } else {
                        None
                    }
                }
            }
        };
        if broadcast {
            self.broadcast_room(app, room_id);
        }
        let Some(key) = prepared else {
            return;
        };
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return;
        };
        let (settings, qn, prefs, _, _) = self.effective_start_settings(&room);
        let work = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(a) = inner
                .get_mut(room_id)
                .filter(|a| ConnectionKey::of(a) == key)
            else {
                return;
            };
            let pause = room.monitor_paused
                || settings.monitor_interval_sec == 0
                || prefs != a.prefs
                || pending_settings_change(
                    a.target_qn,
                    a.line.as_deref(),
                    qn,
                    room.record_line.as_deref(),
                )
                || a.quality_ranks.iter().any(|q| {
                    q.qn == a.target_qn
                        && !q.available
                        && q.hint.as_deref().is_some_and(|s| {
                            s.contains("登录") || s.contains("权限") || s.contains("会员")
                        })
                });
            if a.restore.set_periodic_paused(pause) {
                a.restore.next_check = Some(now + restore_delay(room_id, a.restore.pause_epoch));
            }
            let cred_at = credential_ready_at(a, &key);
            let periodic_at = if !pause {
                periodic_ready_at(a, &key, now)
            } else {
                None
            };
            let Some(at) = merge_room_work(cred_at, periodic_at) else {
                return;
            };
            let trigger = if cred_at.is_some() {
                Trigger::Credential
            } else {
                Trigger::Periodic
            };
            (key, at, trigger)
        };
        let (key, at, trigger) = work;
        let head = self.restore_queue_head(now);
        if head
            .as_ref()
            .is_none_or(|head| head.room_id != room_id || head.at != at)
        {
            return;
        }
        let rec = Arc::clone(self);
        let app = app.clone();
        let broker = Arc::clone(broker);
        let id = room_id.to_owned();
        tauri::async_runtime::spawn(async move {
            rec.attempt_restore(&app, &broker, &id, trigger, Some(key))
                .await;
        });
    }

    pub async fn recheck_quality(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        id: &str,
    ) -> bool {
        if self.is_shutting_down()
            || self.room_removed(id)
            || broker.recording_backoff(id).is_some()
        {
            return false;
        }
        let now = Instant::now();
        let mut broadcast = false;
        let prepared = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(a) = inner.get_mut(id) else {
                return false;
            };
            let key = ConnectionKey::of(a);
            let mut changed = a.restore.sync_connection(key.clone());
            changed |= a.restore.sync_target(a.target_qn);
            if changed {
                changed = publish_restore_status(&a.restore, &mut a.recording);
            }
            if changed {
                broadcast = true;
            }
            let fingerprint = credential_fingerprint(&a.platform);
            if a.stop_reason.is_some()
                || a.restore.credential_inflight.as_ref() == Some(&key)
                || credential_checked_for(&a.restore, fingerprint)
            {
                None
            } else {
                if a.restore.credential_once_checked {
                    // 新登录或权限真正恢复（凭据摘要变化）才重新获得资格。
                    a.restore.credential_once_checked = false;
                    a.restore.credential_fingerprint = None;
                }
                if a.restore
                    .credential_pending
                    .as_ref()
                    .is_some_and(|pending| pending.key == key)
                {
                    // 同一次登录/凭据保存的重复回调只复用原来那一次待办。
                    Some(key)
                } else if a.restore.attempts >= MAX_TRIAL_FAILURES
                    || (a.restore.attempts > 0 && a.restore.next_check.is_some_and(|due| due > now))
                {
                    // 已发生临时试录失败或达到上限，凭据事件不能提前绕过等待。
                    None
                } else {
                    a.restore.credential_pending = Some(PendingCredential {
                        key: key.clone(),
                        since: now,
                    });
                    Some(key)
                }
            }
        };
        if broadcast {
            self.broadcast_room(app, id);
        }
        let Some(key) = prepared else {
            return false;
        };
        let head = self.restore_queue_head(now);
        if head.as_ref().is_none_or(|head| head.room_id != id) {
            return false;
        }
        self.attempt_restore(app, broker, id, Trigger::Credential, Some(key))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_restore_attempt(
        &self,
        id: &str,
        room: &RoomRecord,
        prefs: StreamPrefs,
        trigger: Trigger,
        expected: Option<&ConnectionKey>,
        now: Instant,
    ) -> AttemptPrep {
        let mut inner = self.inner.lock().expect("录制状态被污染");
        let Some(a) = inner.get_mut(id) else {
            return AttemptPrep::Skip { broadcast: false };
        };
        let key = ConnectionKey::of(a);
        a.restore.sync_connection(key.clone());
        a.restore.sync_target(a.target_qn);
        if expected.is_some_and(|expected| *expected != key) {
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        let invalid = a.restore.is_deferred_for(&key)
            || a.stop_reason.is_some()
            || a.child.is_none()
            || a.wait.is_some()
            || !a.process_media
            || a.upgrading
            || a.pending_settings.is_some()
            || a.pending_respawn.is_some()
            || !a.confirmed_media
            || a.prefs != prefs
            || a.line != room.record_line
            || a.live_started_at
                .zip(room.started_at)
                .is_some_and(|(a, b)| a != b)
            || (trigger == Trigger::Periodic
                && (!a.retry.is_stable() || a.restore.next_check.is_none_or(|t| t > now)));
        if invalid {
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if trigger == Trigger::Credential {
            let fingerprint = credential_fingerprint(&a.platform);
            if a.restore.credential_once_checked {
                if a.restore.credential_fingerprint.is_none()
                    || a.restore.credential_fingerprint == Some(fingerprint)
                {
                    let broadcast = publish_restore_status(&a.restore, &mut a.recording);
                    return AttemptPrep::Skip { broadcast };
                }
                a.restore.credential_once_checked = false;
                a.restore.credential_fingerprint = None;
            }
        }
        let Some(request) = plan_restore_with(
            &PlatformRules,
            &room.platform,
            &a.quality_ranks,
            a.target_qn,
            a.qn,
            a.restore.highest_seen_qn,
            a.recording.quality_state.as_deref(),
            trigger,
        ) else {
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        };
        if trigger == Trigger::Periodic && !request.degraded {
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        let instance = a.restore.task_instance;
        let scene = ensure_scene(a);
        let promotion_key = PromotionKey::for_instance(scene, a.target_qn, instance);
        let paused = {
            let history = self.promotion_history.lock().expect("恢复历史状态被污染");
            history.is_paused(&promotion_key)
        };
        if paused {
            a.restore.apply_history_pause();
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if a.restore.promotion_paused
            && a.restore.stage == Some(RestoreStage::Paused)
            && a.restore.reason == Some(RestoreReason::Unstable)
        {
            a.restore.clear_history_pause();
        }
        if request.degraded && a.restore.attempts >= MAX_TRIAL_FAILURES {
            a.restore.set_paused_limit();
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if trigger == Trigger::Credential
            && request.degraded
            && a.restore.attempts > 0
            && a.restore.next_check.is_some_and(|due| due > now)
        {
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if trigger == Trigger::Credential {
            if !request.degraded {
                a.restore.credential_once_checked = true;
                a.restore.credential_fingerprint = Some(credential_fingerprint(&a.platform));
            }
            a.restore.credential_inflight = Some(key.clone());
        }
        a.restore.set_stage(Some(RestoreStage::Checking), None);
        let broadcast = publish_restore_status(&a.restore, &mut a.recording);
        let snapshot = AttemptSnapshot {
            target_qn: a.target_qn,
            prefs: a.prefs,
            platform: a.platform.clone(),
            live_started_at: a.live_started_at,
            live_started_source: a.live_started_source,
        };
        AttemptPrep::Ready {
            key,
            request,
            snapshot,
            broadcast,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_attempt_outcome(
        &self,
        app: &AppHandle,
        id: &str,
        key: &ConnectionKey,
        outcome: Handoff,
        trigger: Trigger,
        request: &RecoveryRequest,
        snapshot: &AttemptSnapshot,
        now: Instant,
    ) -> bool {
        let mut broadcast = false;
        let mut switched_applied = false;
        let eligible_global = !self.is_shutting_down() && !self.room_removed(id);
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(a) = inner.get_mut(id) {
                let current_key = ConnectionKey::of(a);
                let same_session = a.recording.session_id == key.session_id;
                let connection_ok = if outcome == Handoff::Switched {
                    // 新交接会登记正式下一段会话并写入新连接；以新 Active 上已登记的
                    // 待观察交接或同会话作为本次提交归属，不能误判为已取消。
                    same_session || a.restore.promotion_pending.is_some()
                } else {
                    current_key == *key
                };
                let config_ok = a.target_qn == snapshot.target_qn
                    && a.prefs == snapshot.prefs
                    && a.platform == snapshot.platform
                    && a.live_started_at == snapshot.live_started_at
                    && a.live_started_source == snapshot.live_started_source
                    && a.pending_settings.is_none()
                    && a.pending_respawn.is_none();
                if eligible_global
                    && connection_ok
                    && a.stop_reason.is_none()
                    && (outcome == Handoff::Switched || config_ok)
                {
                    if matches!(
                        outcome,
                        Handoff::Switched
                            | Handoff::Deferred
                            | Handoff::Temporary
                            | Handoff::Lagging
                    ) || trigger == Trigger::Credential
                    {
                        a.restore.credential_pending = None;
                    }
                    if outcome == Handoff::Switched {
                        a.restore.sync_connection(current_key);
                    }
                    finish_outcome(
                        &mut a.restore,
                        outcome,
                        key.clone(),
                        id,
                        now,
                        request.degraded,
                    );
                    if outcome == Handoff::Deferred {
                        a.recording.quality_state = Some("deferred".into());
                        broadcast = true;
                    }
                    let status_changed = publish_restore_status(&a.restore, &mut a.recording);
                    broadcast |= status_changed || outcome != Handoff::RetryLater;
                    if outcome == Handoff::Switched {
                        switched_applied = true;
                    }
                } else {
                    a.restore.credential_pending = None;
                    if a.restore.cancel_checking() {
                        let status_changed = publish_restore_status(&a.restore, &mut a.recording);
                        broadcast |= status_changed;
                    }
                }
            }
        }
        if broadcast {
            self.broadcast_room(app, id);
        }
        switched_applied
    }

    async fn attempt_restore(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        id: &str,
        trigger: Trigger,
        expected: Option<ConnectionKey>,
    ) -> bool {
        if self.is_shutting_down() || self.room_removed(id) {
            return false;
        }
        let Ok(_slot) = self.restore_slot.try_acquire() else {
            // 名额忙时保留凭据待办，周期检查也保留原到期点，等名额释放后按队列轮转。
            return false;
        };
        if self.db.quality_writer_pending() {
            return false;
        }
        let now = Instant::now();
        if trigger == Trigger::Credential {
            let mut sync_published = false;
            let dequeued = {
                let mut inner = self.inner.lock().expect("录制状态被污染");
                let Some(a) = inner.get_mut(id) else {
                    return false;
                };
                let key = ConnectionKey::of(a);
                let mut changed = a.restore.sync_connection(key.clone());
                changed |= a.restore.sync_target(a.target_qn);
                if changed {
                    sync_published = publish_restore_status(&a.restore, &mut a.recording);
                }
                if expected.as_ref().is_some_and(|expected| expected != &key) {
                    false
                } else if a
                    .restore
                    .credential_pending
                    .as_ref()
                    .is_some_and(|pending| pending.key == key)
                {
                    a.restore.credential_pending = None;
                    true
                } else {
                    false
                }
            };
            if sync_published {
                self.broadcast_room(app, id);
            }
            if !dequeued {
                return false;
            }
        }
        if self.is_shutting_down()
            || self.room_removed(id)
            || broker.recording_backoff(id).is_some()
        {
            return false;
        }
        let Ok(Some(room)) = self.db.get_room(id) else {
            return false;
        };
        let (settings, _qn, prefs, _, _) = self.effective_start_settings(&room);
        let periodic = trigger == Trigger::Periodic;
        if periodic && (room.monitor_paused || settings.monitor_interval_sec == 0) {
            return false;
        }
        if crate::monitor::evidence::has_pending_scene(id) || self.scene_start_tracked(id) {
            return false;
        }
        let prep = self.prepare_restore_attempt(id, &room, prefs, trigger, expected.as_ref(), now);
        let (key, request, snapshot, broadcast) = match prep {
            AttemptPrep::Skip { broadcast } => {
                if broadcast {
                    self.broadcast_room(app, id);
                }
                return false;
            }
            AttemptPrep::Ready {
                key,
                request,
                snapshot,
                broadcast,
            } => (key, request, snapshot, broadcast),
        };
        if broadcast {
            self.broadcast_room(app, id);
        }
        let _inflight = CredentialInflightGuard {
            rec: self,
            room_id: id,
            key: key.clone(),
        };
        let reference = crate::monitor::room_ref(&room);
        let AcquireOutcome::Ready(acquired) = acquisition::acquire_restore(
            broker,
            id,
            &reference,
            room.record_line.as_deref(),
            prefs,
            self,
        )
        .await
        else {
            self.settle_attempt_outcome(
                app,
                id,
                &key,
                Handoff::RetryLater,
                trigger,
                &request,
                &snapshot,
                Instant::now(),
            );
            return false;
        };
        if !candidate_allowed_with(
            &PlatformRules,
            &room.platform,
            &acquired.routed.qualities,
            &request,
            candidate_qn(&acquired.candidate),
        ) {
            self.settle_attempt_outcome(
                app,
                id,
                &key,
                Handoff::RetryLater,
                trigger,
                &request,
                &snapshot,
                Instant::now(),
            );
            return false;
        }
        let outcome = self
            .try_quality_handoff(app, broker, id, &key.session_id, key.process_seq, *acquired)
            .await;
        self.settle_attempt_outcome(
            app,
            id,
            &key,
            outcome,
            trigger,
            &request,
            &snapshot,
            Instant::now(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestRules;

    impl QualityRules for TestRules {
        fn compare(
            &self,
            _platform: &str,
            list: &[omnirec_ipc::QualityInfo],
            a: u32,
            b: u32,
        ) -> Option<CmpOrdering> {
            // 验证恢复判定从不对 0/40000 做数值比较。
            if is_highest_marker(a) || is_highest_marker(b) {
                return None;
            }
            if a == b {
                return Some(CmpOrdering::Equal);
            }
            let a_pos = list.iter().position(|quality| quality.qn == a)?;
            let b_pos = list.iter().position(|quality| quality.qn == b)?;
            Some(b_pos.cmp(&a_pos))
        }

        fn allowed(
            &self,
            _platform: &str,
            _list: &[omnirec_ipc::QualityInfo],
            target: u32,
            actual: u32,
        ) -> bool {
            if is_highest_marker(target) {
                true
            } else {
                target == actual
            }
        }
    }

    fn quality(qn: u32, label: &str) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            qn,
            label: label.to_string(),
            hint: None,
            available: true,
            codec: Some("h264".to_string()),
        }
    }

    fn ranks() -> Vec<omnirec_ipc::QualityInfo> {
        vec![
            quality(10_000, "原画"),
            quality(400, "蓝光"),
            quality(250, "超清"),
            quality(150, "高清"),
            quality(80, "标清"),
        ]
    }

    #[test]
    fn stagger_is_ten_to_fifteen_minutes_and_spread_by_room() {
        let mut values = std::collections::HashSet::new();
        for index in 0..64 {
            let room = format!("room-{index}");
            let first = restore_delay(&room, 0).as_secs();
            assert!((600..=900).contains(&first), "delay {first} out of range");
            assert_eq!(first, restore_delay(&room, 0).as_secs());
            values.insert(first);
            let resumed = restore_delay(&room, 1).as_secs();
            assert!((600..=900).contains(&resumed));
        }
        assert!(values.len() > 4, "不同房间应有错峰分布");
    }

    #[test]
    fn explicit_lower_schedules_only_until_target_reached() {
        let mut restore = Restoration::default();
        let now = Instant::now();
        let ranks = ranks();
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            150,
            Some("lower"),
            &ranks,
            now,
        );
        let first = restore.pending_check_at().expect("已知降档应排期");
        assert!(first >= now + Duration::from_secs(600));
        assert!(first <= now + Duration::from_secs(900));
        // 同一连接同档线变更事件不重置已有排期。
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            150,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(10),
        );
        assert_eq!(restore.pending_check_at(), Some(first));
        // 达到完整目标清除排期。
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            10_000,
            None,
            &ranks,
            now + Duration::from_secs(20),
        );
        assert!(restore.pending_check_at().is_none());
    }

    #[test]
    fn overshoot_and_line_alternate_never_schedule_or_probe() {
        let ranks = ranks();
        for state in [Some("higher"), Some("alternate"), None] {
            let mut restore = Restoration::default();
            observe_media_with(
                &mut restore,
                &TestRules,
                "bilibili",
                "r1",
                "s1",
                1,
                250,
                400,
                state,
                &ranks,
                Instant::now(),
            );
            assert!(restore.pending_check_at().is_none(), "D5 不主动降回");
            assert!(plan_restore_with(
                &TestRules,
                "bilibili",
                &ranks,
                250,
                400,
                Some(400),
                state,
                Trigger::Periodic,
            )
            .is_none());
            assert!(plan_restore_with(
                &TestRules,
                "bilibili",
                &ranks,
                250,
                400,
                Some(400),
                state,
                Trigger::Credential,
            )
            .is_none());
        }
    }

    #[test]
    fn highest_available_tracks_scene_high_and_ignores_initial_low() {
        let ranks = ranks();
        let now = Instant::now();
        let mut restore = Restoration::default();
        // 最高可用一直只有高清：没有已确认降档，不排期/不探测。
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            40_000,
            150,
            None,
            &ranks,
            now,
        );
        assert_eq!(restore.highest_seen(), Some(150));
        assert!(restore.pending_check_at().is_none());
        assert!(plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            40_000,
            150,
            Some(150),
            None,
            Trigger::Periodic,
        )
        .is_none());

        // 本场实际录到原画后降档：最高已见随同场继承，并在恢复原画后排期。
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            40_000,
            10_000,
            None,
            &ranks,
            now + Duration::from_secs(5),
        );
        assert_eq!(restore.highest_seen(), Some(10_000));
        let carried = restore.clone();
        let mut replaced = carried;
        observe_media_with(
            &mut replaced,
            &TestRules,
            "bilibili",
            "r1",
            "s2",
            3,
            40_000,
            150,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(10),
        );
        assert_eq!(replaced.highest_seen(), Some(10_000));
        let due = replaced.pending_check_at().expect("已确认降档应排期");
        assert!(due >= now + Duration::from_secs(10 + 600));
        let request = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            40_000,
            150,
            replaced.highest_seen(),
            Some("lower"),
            Trigger::Periodic,
        )
        .expect("最高可用应恢复到本场已录最高档");
        assert_eq!(request.request_qn, crate::settings::RECORD_QN_HIGHEST);
        assert_eq!(request.required_qn, 10_000);
        assert!(request.degraded);
    }

    #[test]
    fn changed_target_resets_scene_highest_basis() {
        let ranks = ranks();
        let mut restore = Restoration::default();
        let now = Instant::now();
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            40_000,
            10_000,
            None,
            &ranks,
            now,
        );
        assert_eq!(restore.highest_seen(), Some(10_000));
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            400,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(1),
        );
        assert_eq!(restore.highest_seen(), Some(400));
        assert_eq!(restore.scene_target, Some(10_000));

        // 有效目标真正变化后，场景最高依据与当前目标试录次数重新计算。
        restore.attempts = 2;
        restore.attempt_target = Some(10_000);
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            40_000,
            150,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(2),
        );
        assert_eq!(restore.highest_seen(), Some(150));
        assert_eq!(restore.scene_target, Some(40_000));
        assert_eq!(restore.attempts(), 0);
    }

    #[test]
    fn deferred_state_skips_periodic_but_allows_credential_retry() {
        let ranks = ranks();
        let periodic = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            10_000,
            150,
            Some(150),
            Some("deferred"),
            Trigger::Periodic,
        );
        assert!(periodic.is_none());
        let credential = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            10_000,
            150,
            Some(150),
            Some("deferred"),
            Trigger::Credential,
        )
        .expect("凭据恢复应可重查暂时不可用的明确目标");
        assert_eq!(credential.mode, RecoveryMode::Explicit);
        assert_eq!(credential.required_qn, 10_000);
    }

    #[test]
    fn d6_only_complete_target_or_full_recovery_floor_is_accepted() {
        let ranks = ranks();
        // 显式原画：恢复蓝光/超清中间档不切，完整原画才切。
        let explicit = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            10_000,
            150,
            Some(150),
            Some("lower"),
            Trigger::Periodic,
        )
        .unwrap();
        assert!(!candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &explicit, 400
        ));
        assert!(candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &explicit, 10_000
        ));
        assert!(!candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &explicit, 150
        ));

        // 最高可用已见原画：蓝光中间档不切，原画与更高档都可恢复。
        let highest = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            40_000,
            150,
            Some(10_000),
            Some("lower"),
            Trigger::Periodic,
        )
        .unwrap();
        assert!(!candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &highest, 400
        ));
        assert!(candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &highest, 10_000
        ));
        assert!(
            !candidate_allowed_with(&TestRules, "bilibili", &ranks, &highest, 40_000),
            "40000 是哨兵不是真实档位"
        );
        // 模拟平台新增更高档
        let mut extended = ranks.clone();
        extended.insert(0, quality(20_000, "4K"));
        assert!(candidate_allowed_with(
            &TestRules, "bilibili", &extended, &highest, 20_000
        ));
    }

    #[test]
    fn credentials_can_discover_new_highest_but_do_not_downgrade() {
        let ranks = ranks();
        let request = plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            40_000,
            10_000,
            Some(10_000),
            None,
            Trigger::Credential,
        )
        .expect("最高可用凭据恢复允许发现新最高档");
        assert!(!request.degraded);
        assert!(!candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &request, 10_000
        ));
        assert!(!candidate_allowed_with(
            &TestRules, "bilibili", &ranks, &request, 400
        ));
        let mut extended = ranks.clone();
        extended.insert(0, quality(20_000, "4K"));
        assert!(candidate_allowed_with(
            &TestRules, "bilibili", &extended, &request, 20_000
        ));
        // 显式目标已达成时不因凭据事件探测。
        assert!(plan_restore_with(
            &TestRules,
            "bilibili",
            &ranks,
            10_000,
            10_000,
            Some(10_000),
            None,
            Trigger::Credential,
        )
        .is_none());
    }

    #[test]
    fn huyas_non_monotonic_qn_uses_platform_order_not_numbers() {
        // 用自定义顺序模拟虎牙裸 qn 非单调：真实更高档位于列表更前。
        let list = vec![quality(15000, "2K"), quality(400, "4M"), quality(250, "2M")];
        let mut restore = Restoration::default();
        observe_media_with(
            &mut restore,
            &TestRules,
            "huya",
            "h1",
            "s1",
            1,
            15_000,
            250,
            None,
            &list,
            Instant::now(),
        );
        assert!(restore.pending_check_at().is_some());
        let request = plan_restore_with(
            &TestRules,
            "huya",
            &list,
            15_000,
            250,
            Some(250),
            None,
            Trigger::Periodic,
        )
        .unwrap();
        assert!(candidate_allowed_with(
            &TestRules, "huya", &list, &request, 15_000
        ));
        assert!(!candidate_allowed_with(
            &TestRules, "huya", &list, &request, 400
        ));
    }

    #[test]
    fn paused_periodic_checks_drop_schedule_and_restagger_on_resume() {
        let ranks = ranks();
        let now = Instant::now();
        let mut restore = Restoration::default();
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            150,
            Some("lower"),
            &ranks,
            now,
        );
        let before = restore.pending_check_at().unwrap();
        assert!(!restore.set_periodic_paused(true));
        assert!(restore.pending_check_at().is_none());
        assert_eq!(restore.pause_epoch, 0);
        assert!(restore.set_periodic_paused(false));
        assert_eq!(restore.pause_epoch, 1);
        assert!(restore.pending_check_at().is_none());
        // 恢复后调用 on_media 使用新 epoch 重新错峰，不保留旧到期点/补跑。
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            10_000,
            150,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(3600),
        );
        let after = restore.pending_check_at().unwrap();
        assert!(after >= now + Duration::from_secs(3600 + 600));
        assert_ne!(after - now - Duration::from_secs(3600), before - now);
    }

    #[test]
    fn outcome_flow_keeps_old_stream_and_defers_per_connection() {
        let mut restore = Restoration::default();
        let now = Instant::now();
        let ranks = ranks();
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            3,
            10_000,
            150,
            Some("lower"),
            &ranks,
            now,
        );
        let key = ConnectionKey {
            session_id: "s1".to_string(),
            process_seq: 3,
        };
        finish_outcome(
            &mut restore,
            Handoff::RetryLater,
            key.clone(),
            "r1",
            now,
            true,
        );
        let rescheduled = restore.pending_check_at().unwrap();
        assert!(rescheduled >= now + Duration::from_secs(600));
        assert_eq!(restore.attempts(), 0);
        assert_eq!(restore.stage, Some(RestoreStage::Retrying));
        assert_eq!(restore.reason, Some(RestoreReason::Unavailable));
        finish_outcome(&mut restore, Handoff::Lagging, key.clone(), "r1", now, true);
        assert_eq!(restore.attempts(), 1);
        assert_eq!(restore.reason, Some(RestoreReason::Lag));
        finish_outcome(
            &mut restore,
            Handoff::Deferred,
            key.clone(),
            "r1",
            now,
            true,
        );
        assert!(restore.pending_check_at().is_none());
        assert!(restore.is_deferred());
        assert!(restore.is_deferred_for(&key));
        assert!(!restore.is_deferred_for(&ConnectionKey {
            session_id: "s1".to_string(),
            process_seq: 4,
        }));
        assert_eq!(restore.stage, Some(RestoreStage::Deferred));
        assert_eq!(restore.reason, Some(RestoreReason::Unsafe));
        finish_outcome(&mut restore, Handoff::Switched, key, "r1", now, true);
        assert!(!restore.is_deferred());
        assert!(restore.pending_check_at().is_none());
        assert_eq!(restore.attempts(), 0);
        assert_eq!(restore.stage, Some(RestoreStage::Restored));
        // 非降档的凭据探测未发现新档时不排周期检查。
        finish_outcome(
            &mut restore,
            Handoff::RetryLater,
            ConnectionKey {
                session_id: "s1".to_string(),
                process_seq: 4,
            },
            "r1",
            now,
            false,
        );
        assert!(restore.pending_check_at().is_none());
        assert_eq!(restore.stage, Some(RestoreStage::CheckedOnce));
        assert_eq!(restore.reason, Some(RestoreReason::Credential));
    }

    #[test]
    fn known_degraded_temporary_failures_share_three_total_attempts() {
        let mut restore = Restoration::default();
        let now = Instant::now();
        let key = ConnectionKey {
            session_id: "s1".to_string(),
            process_seq: 1,
        };
        for expected_attempts in 1..=MAX_TRIAL_FAILURES {
            finish_outcome(
                &mut restore,
                Handoff::Temporary,
                key.clone(),
                "r1",
                now,
                true,
            );
            assert_eq!(restore.attempts(), expected_attempts);
            if expected_attempts < MAX_TRIAL_FAILURES {
                assert_eq!(restore.stage, Some(RestoreStage::Retrying));
                assert_eq!(restore.reason, Some(RestoreReason::Temporary));
                let due = restore
                    .pending_check_at()
                    .expect("临时失败后隔 10~15 分钟再试");
                assert!(due >= now + Duration::from_secs(600));
                assert!(due <= now + Duration::from_secs(900));
            } else {
                assert_eq!(restore.stage, Some(RestoreStage::Paused));
                assert_eq!(restore.reason, Some(RestoreReason::Limit));
                assert!(restore.pending_check_at().is_none());
            }
        }
        // 第四次临时失败不会解除上限。
        finish_outcome(
            &mut restore,
            Handoff::Temporary,
            key.clone(),
            "r1",
            now,
            true,
        );
        assert_eq!(restore.attempts(), MAX_TRIAL_FAILURES);
        assert_eq!(restore.stage, Some(RestoreStage::Paused));
        assert_eq!(restore.reason, Some(RestoreReason::Limit));
        // 凭据/重排不重置已用名额，只有新正式连接或目标变化重新计数。
        assert!(!restore.sync_connection(key.clone()));
        assert_eq!(restore.attempts(), MAX_TRIAL_FAILURES);
        let new_key = ConnectionKey {
            session_id: "s2".to_string(),
            process_seq: 2,
        };
        assert!(restore.sync_connection(new_key));
        assert_eq!(restore.attempts(), 0);
        assert!(restore.stage.is_none());
    }

    #[test]
    fn non_degraded_credential_check_never_retries_or_schedules() {
        let mut restore = Restoration::default();
        let now = Instant::now();
        let key = ConnectionKey {
            session_id: "s1".to_string(),
            process_seq: 1,
        };
        restore.credential_once_checked = true;
        finish_outcome(
            &mut restore,
            Handoff::Temporary,
            key.clone(),
            "r1",
            now,
            false,
        );
        assert_eq!(restore.stage, Some(RestoreStage::CheckedOnce));
        assert_eq!(restore.reason, Some(RestoreReason::Credential));
        assert!(restore.pending_check_at().is_none());
        assert_eq!(restore.attempts(), 1);

        let mut retry_later = Restoration::default();
        finish_outcome(
            &mut retry_later,
            Handoff::RetryLater,
            key.clone(),
            "r1",
            now,
            false,
        );
        assert!(retry_later.pending_check_at().is_none());
        assert_eq!(retry_later.attempts(), 0);
        assert_eq!(retry_later.stage, Some(RestoreStage::CheckedOnce));
        assert_eq!(retry_later.reason, Some(RestoreReason::Credential));
        assert!(retry_later.credential_once_checked);
    }

    #[test]
    fn new_connection_resets_attempts_but_keeps_highest_seen() {
        let ranks = ranks();
        let now = Instant::now();
        let mut restore = Restoration::default();
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s1",
            1,
            40_000,
            10_000,
            None,
            &ranks,
            now,
        );
        restore.attempts = 2;
        restore.set_stage(Some(RestoreStage::Retrying), Some(RestoreReason::Temporary));
        observe_media_with(
            &mut restore,
            &TestRules,
            "bilibili",
            "r1",
            "s2",
            2,
            40_000,
            150,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(5),
        );
        assert_eq!(restore.attempts(), 0);
        assert_eq!(restore.highest_seen(), Some(10_000));
        assert!(restore.stage.is_none());
    }

    #[test]
    fn pending_settings_compare_uses_effective_target_and_configured_line() {
        assert!(!pending_settings_change(
            10_000,
            Some("a"),
            10_000,
            Some("a")
        ));
        assert!(pending_settings_change(10_000, Some("a"), 250, Some("a")));
        assert!(pending_settings_change(
            10_000,
            Some("a"),
            10_000,
            Some("b")
        ));
        assert!(pending_settings_change(10_000, Some("a"), 10_000, None));
        assert!(!pending_settings_change(40_000, None, 40_000, None));
    }

    #[test]
    fn credential_fingerprint_gate_blocks_duplicates_and_allows_new_credential() {
        let mut restore = Restoration {
            credential_once_checked: true,
            credential_fingerprint: Some(7),
            ..Default::default()
        };
        assert!(credential_checked_for(&restore, 7));
        assert!(!credential_checked_for(&restore, 8));
        // 旧状态没有摘要时保守当作已检查，不能凭重复回调再试。
        restore.credential_fingerprint = None;
        assert!(credential_checked_for(&restore, 8));
        restore.credential_once_checked = false;
        assert!(!credential_checked_for(&restore, 7));
    }

    #[test]
    fn one_trial_per_app_and_slot_released_on_drop() {
        let rec = super::super::tests::test_recorder("restore");
        let permit = rec.restore_slot.try_acquire().unwrap();
        assert!(rec.restore_slot.try_acquire().is_err());
        drop(permit);
        assert!(rec.restore_slot.try_acquire().is_ok());
    }
}
