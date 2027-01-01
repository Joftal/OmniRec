use super::*;

use std::cmp::Ordering as CmpOrdering;

mod policy;
pub(super) use policy::PromotionHistory;
use policy::{
    merge_room_work, PromotionKey, PromotionPause, QueuedWork, RestoreReason, RestoreStage,
    SceneIdentity, MAX_TRIAL_FAILURES, QUICK_FALLBACK_WINDOW,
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
    ready_at: Instant,
}

/// 同一次短时退档观察对应的重连身份：同一任务、接管编号与重连编号必须同时匹配。
#[derive(Clone, Debug, PartialEq, Eq)]
struct QuickBinding {
    reconnect_id: u64,
    connection: ConnectionKey,
}

#[derive(Clone, Debug)]
enum QuickPhase {
    /// 接管后尚未确认可能计入的断流；超过 10 分钟窗口即结束观察。
    Observing,
    /// 已在窗口内确认断流，等待本次中断接上的第一路有效媒体。
    AwaitingReconnect {
        reconnect_id: u64,
        disconnected_at: Instant,
        bound: Option<QuickBinding>,
    },
}

/// 当前任务内仍在观察的一次正式主动升档；只随本任务及同场换文件继承，
/// 不写入持久化状态，迟到回调须同时匹配任务、接管与重连身份。
#[derive(Clone, Debug)]
struct QuickObservation {
    id: u64,
    key: PromotionKey,
    takeover_at: Instant,
    takeover_qn: u32,
    target_qn: u32,
    required_qn: u32,
    prefs: StreamPrefs,
    configured_line: Option<String>,
    phase: QuickPhase,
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
    credential_inflight: Option<(ConnectionKey, u64)>,
    /// 当前连接的主动接管观察记录。
    promotion_pending: Option<u64>,
    promotion_paused: bool,
    /// 当前任务主动接管后的短时退档观察（独立于 295 未录稳计数）。
    quick_observation: Option<QuickObservation>,
    /// 当前有效连接刚确认的原始中断时刻，待同场复核后消费。
    quick_exit_at: Option<Instant>,
    quick_reconnect_seq: u64,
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
            quick_observation: None,
            quick_exit_at: None,
            quick_reconnect_seq: 0,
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
            || matches!(
                self.reason,
                Some(RestoreReason::Unstable | RestoreReason::QuickFallback)
            );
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
            quick_observation: self.quick_observation.clone(),
            quick_exit_at: None,
            quick_reconnect_seq: self.quick_reconnect_seq,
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
        self.quick_observation = None;
        self.quick_exit_at = None;
        self.quick_reconnect_seq = 0;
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
            Some(RestoreReason::Unstable | RestoreReason::QuickFallback) => {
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
        self.quick_observation = None;
        self.quick_exit_at = None;
        self.stage = None;
        self.reason = None;
        before != (self.attempts, self.stage, self.reason)
    }

    fn apply_history_pause(&mut self, reason: RestoreReason) -> bool {
        let mut changed = self.set_stage(Some(RestoreStage::Paused), Some(reason));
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
        if self.stage == Some(RestoreStage::Paused)
            && matches!(
                self.reason,
                Some(RestoreReason::Unstable | RestoreReason::QuickFallback)
            )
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
    let now = Instant::now();
    let scene = ensure_scene(active);
    let history_key = PromotionKey::for_instance(scene, target, instance);
    let old = active.restore.promotion_pending.take();
    let (id, pause_reason) = {
        let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        if let Some(old) = old {
            history.abandon(old);
        }
        let pause_reason = history.is_paused(&history_key).then(|| {
            history
                .pause_reason(&history_key)
                .unwrap_or(PromotionPause::Unstable)
        });
        let id = history.start(history_key.clone());
        (id, pause_reason)
    };
    active.restore.promotion_pending = Some(id);
    active.restore.attempts = 0;
    active.restore.attempt_target = Some(target);
    active.restore.credential_pending = None;
    active.restore.credential_inflight = None;
    active.restore.deferred = None;
    active.restore.next_check = None;
    active.restore.promotion_paused = pause_reason.is_some();
    if let Some(pause) = pause_reason {
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(pause.restore_reason()));
    } else {
        active.restore.set_stage(Some(RestoreStage::Restored), None);
    }
    let required_qn = if is_highest_marker(target) {
        active
            .restore
            .highest_seen_qn
            .filter(|qn| *qn > 0 && !is_highest_marker(*qn))
            .unwrap_or(active.qn)
    } else {
        target
    };
    // 295 未录稳与 298 短时退档各自观察；正式接管只在这里登记一次接管身份。
    active.restore.quick_observation = Some(QuickObservation {
        id,
        key: history_key,
        takeover_at: now,
        takeover_qn: active.qn,
        target_qn: target,
        required_qn,
        prefs: active.prefs,
        configured_line: active.line.clone(),
        phase: QuickPhase::Observing,
    });
    active.restore.quick_exit_at = None;
    active.restore.quick_reconnect_seq = 0;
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
        let reason = result
            .pause_reason
            .unwrap_or(PromotionPause::Unstable)
            .restore_reason();
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(reason));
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
        let reason = result
            .pause_reason
            .unwrap_or(PromotionPause::Unstable)
            .restore_reason();
        active
            .restore
            .set_stage(Some(RestoreStage::Paused), Some(reason));
    } else {
        active.restore.set_stage(Some(RestoreStage::Restored), None);
    }
    publish_restore_status(&active.restore, &mut active.recording);
}

/// 当前有效正式连接刚确认中断时记录时刻；待同场复核流程决定是否进入
/// 本次接管的短时退档观察。没有正式接管观察、未录出媒体或已有待定记录时忽略。
pub(super) fn note_interruption(active: &mut Active, at: Instant) {
    if active.stop_reason.is_some() || !active.process_media || !active.confirmed_media {
        return;
    }
    let Some(obs) = active.restore.quick_observation.as_ref() else {
        return;
    };
    if !matches!(obs.phase, QuickPhase::Observing) {
        return;
    }
    if active.restore.quick_exit_at.is_none() {
        active.restore.quick_exit_at = Some(at);
    }
}

/// 明确的排除原因（代理阻断、代理切换、权限拒绝、磁盘故障等）不把本次中断算作退档。
pub(super) fn clear_interruption(active: &mut Active) {
    active.restore.quick_exit_at = None;
}

/// 当前场次/目标不再满足观察条件或任务终止：结束本次观察且不计退档。
pub(super) fn cancel_quick_observation(active: &mut Active) {
    active.restore.quick_observation = None;
    active.restore.quick_exit_at = None;
}

/// 同场复核确认后把窗口内的原始中断登记为待定退档，等待本次中断的第一路有效媒体。
/// 已处于等待重连或重复回调时不重复记账；超出 10 分钟窗口则结束观察。
pub(super) fn quick_fallback_disconnect(active: &mut Active) {
    let Some(disconnect_at) = active.restore.quick_exit_at.take() else {
        return;
    };
    if active.stop_reason.is_some() {
        return;
    }
    let Some(obs) = active.restore.quick_observation.as_ref() else {
        return;
    };
    if matches!(obs.phase, QuickPhase::AwaitingReconnect { .. }) {
        return;
    }
    let current_key = PromotionKey::for_instance(
        capture_scene(active),
        active.target_qn,
        active.restore.task_instance,
    );
    if current_key != obs.key
        || obs.target_qn != active.target_qn
        || obs.prefs != active.prefs
        || obs.configured_line != active.line
    {
        cancel_quick_observation(active);
        return;
    }
    if disconnect_at < obs.takeover_at
        || disconnect_at.saturating_duration_since(obs.takeover_at) > QUICK_FALLBACK_WINDOW
    {
        cancel_quick_observation(active);
        return;
    }
    let reconnect_id = active.restore.quick_reconnect_seq.wrapping_add(1).max(1);
    active.restore.quick_reconnect_seq = reconnect_id;
    if let Some(obs) = active.restore.quick_observation.as_mut() {
        obs.phase = QuickPhase::AwaitingReconnect {
            reconnect_id,
            disconnected_at: disconnect_at,
            bound: None,
        };
    }
}

fn bind_quick_reconnect(active: &mut Active, connection: ConnectionKey) {
    let Some(obs) = active.restore.quick_observation.as_mut() else {
        return;
    };
    if let QuickPhase::AwaitingReconnect {
        reconnect_id,
        bound,
        ..
    } = &mut obs.phase
    {
        *bound = Some(QuickBinding {
            reconnect_id: *reconnect_id,
            connection,
        });
    }
}

/// 兼容续写拉起新进程成功后登记本次重连身份（同一任务/接管/重连编号）。
pub(super) fn bind_reconnect_connection(active: &mut Active) {
    let connection = ConnectionKey::of(active);
    bind_quick_reconnect(active, connection);
}

/// 另存下一段试录创建成功后预绑定新会话的首个连接身份，提交时再核对。
pub(super) fn bind_reconnect_session(active: &mut Active, session_id: &str) {
    bind_quick_reconnect(
        active,
        ConnectionKey {
            session_id: session_id.to_string(),
            process_seq: 1,
        },
    );
}

fn quality_order(active: &Active, actual_qn: u32, reference_qn: u32) -> Option<CmpOrdering> {
    if actual_qn == 0
        || is_highest_marker(actual_qn)
        || reference_qn == 0
        || is_highest_marker(reference_qn)
    {
        return None;
    }
    crate::platform::compare_quality(
        &active.platform,
        &active.quality_ranks,
        actual_qn,
        reference_qn,
    )
}

/// 本次断流接上的第一路有效媒体正式生效时调用。仅当同一任务、接管与重连身份匹配，
/// 且实际档位按平台顺序同时低于接管档和恢复目标时记一次短时退档；同档接回在
/// 原窗口内继续观察，其余情况结束观察。迟到/重复回调不修改当前场次状态。
pub(super) fn quick_formal_media(rec: &Recorder, active: &mut Active, now: Instant) {
    if active.stop_reason.is_some() {
        return;
    }
    let Some(obs) = active.restore.quick_observation.take() else {
        return;
    };
    let current_key = PromotionKey::for_instance(
        capture_scene(active),
        active.target_qn,
        active.restore.task_instance,
    );
    if current_key != obs.key
        || obs.target_qn != active.target_qn
        || obs.prefs != active.prefs
        || obs.configured_line != active.line
    {
        active.restore.quick_exit_at = None;
        return;
    }
    let compare_takeover = quality_order(active, active.qn, obs.takeover_qn);
    let compare_required = quality_order(active, active.qn, obs.required_qn);
    let lower_both = matches!(compare_takeover, Some(CmpOrdering::Less))
        && matches!(compare_required, Some(CmpOrdering::Less));
    let within_window = now.saturating_duration_since(obs.takeover_at) <= QUICK_FALLBACK_WINDOW;
    match &obs.phase {
        QuickPhase::Observing => {
            // 没有可计入的待定断流（排除原因/等待/凭据恢复等）：不记退档；
            // 同档且仍在原窗口内保持观察，降档或窗口过期则结束。
            if within_window && matches!(compare_takeover, Some(CmpOrdering::Equal)) {
                active.restore.quick_observation = Some(obs);
            } else {
                active.restore.quick_exit_at = None;
            }
        }
        QuickPhase::AwaitingReconnect {
            reconnect_id,
            disconnected_at,
            bound,
        } => {
            let connection = ConnectionKey::of(active);
            let bound_ok = bound.as_ref().is_some_and(|binding| {
                binding.reconnect_id == *reconnect_id && binding.connection == connection
            });
            if !bound_ok {
                active.restore.quick_observation = Some(obs);
                return;
            }
            if lower_both {
                active.restore.quick_exit_at = None;
                let outcome = {
                    let mut history = rec.promotion_history.lock().expect("恢复历史状态被污染");
                    history.record_quick_fallback(obs.key.clone(), *disconnected_at)
                };
                if outcome.recorded {
                    tracing::info!(
                        platform = %active.platform,
                        room_id = %active.recording.room_id,
                        session_id = %active.recording.session_id,
                        takeover_id = obs.id,
                        reconnect_id,
                        takeover_qn = obs.takeover_qn,
                        actual_qn = active.qn,
                        paused = outcome.paused,
                        "主动升档后短时退档已结算"
                    );
                }
                if outcome.recorded && outcome.paused {
                    let reason = outcome
                        .pause_reason
                        .unwrap_or(PromotionPause::QuickFallback)
                        .restore_reason();
                    active.restore.apply_history_pause(reason);
                    publish_restore_status(&active.restore, &mut active.recording);
                }
            } else if matches!(compare_takeover, Some(CmpOrdering::Equal)) && within_window {
                // 同档接回且仍在原观察窗口内：保留原截止时间，等待后续真实退档。
                active.restore.quick_observation = Some(QuickObservation {
                    phase: QuickPhase::Observing,
                    ..obs
                });
            }
            // 其余情况（更高/无法比较/窗口已过）：结束观察，不记退档。
        }
    }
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
    let pause_reason = {
        let history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        history.is_paused(&key).then(|| {
            history
                .pause_reason(&key)
                .unwrap_or(PromotionPause::Unstable)
        })
    };
    if let Some(pause) = pause_reason {
        if active.restore.apply_history_pause(pause.restore_reason()) {
            publish_restore_status(&active.restore, &mut active.recording);
        }
    }
}

// 在持有录制表锁、接管首段或续录时调用。恢复事件若先于 Active 登记，
// 由新连接补登记一次；否则事件扫描会看到该连接。由 watcher 统一按队列派发。
pub(super) fn catch_up_credential(a: &mut Active, planned: u64) {
    let current = crate::credential::generation(&a.platform);
    if planned != current && crate::credential::is_ok(&a.platform) {
        enqueue_credential(a, credential_fingerprint(&a.platform), Instant::now());
    }
}

fn enqueue_credential(a: &mut Active, fingerprint: u64, now: Instant) -> (bool, bool) {
    let key = ConnectionKey::of(a);
    let mut changed = a.restore.sync_connection(key.clone());
    changed |= a.restore.sync_target(a.target_qn);
    let broadcast = changed && publish_restore_status(&a.restore, &mut a.recording);
    // 同一连接在途时只合并同代事件。新代次会令旧试切失效，即使 Cookie 内容相同也要补查。
    let inflight = a
        .restore
        .credential_inflight
        .as_ref()
        .filter(|(k, _)| *k == key);
    if a.stop_reason.is_some()
        || inflight
            .is_some_and(|(_, version)| *version == crate::credential::generation(&a.platform))
        || (inflight.is_none() && credential_checked_for(&a.restore, fingerprint))
        || a.restore
            .credential_pending
            .as_ref()
            .is_some_and(|pending| pending.key == key)
        || a.restore.attempts >= MAX_TRIAL_FAILURES
        || (a.restore.attempts > 0 && a.restore.next_check.is_some_and(|due| due > now))
    {
        return (false, broadcast);
    }
    a.restore.credential_once_checked = false;
    a.restore.credential_fingerprint = None;
    a.restore.credential_pending = Some(PendingCredential { key, ready_at: now });
    (true, broadcast)
}

fn dequeue_credential(
    active: &mut Active,
    key: &ConnectionKey,
    now: Instant,
    cooldown: Option<u64>,
) -> bool {
    let Some(pending) = active
        .restore
        .credential_pending
        .as_mut()
        .filter(|p| p.key == *key && p.ready_at <= now)
    else {
        return false;
    };
    if let Some(seconds) = cooldown {
        // Keep the one-shot request, but let the other rooms go first.
        pending.ready_at = now + Duration::from_secs(seconds.max(1));
        return false;
    }
    active.restore.credential_pending = None;
    true
}

fn credential_ready_at(active: &Active, key: &ConnectionKey, now: Instant) -> Option<Instant> {
    if active.stop_reason.is_some()
        || active.restore.promotion_paused
        || active.restore.stage == Some(RestoreStage::Paused)
        || active
            .restore
            .credential_inflight
            .as_ref()
            .is_some_and(|(k, _)| k == key)
    {
        return None;
    }
    active
        .restore
        .credential_pending
        .as_ref()
        .filter(|pending| pending.key == *key && pending.ready_at <= now)
        .map(|pending| pending.ready_at)
}

fn media_busy(active: &Active) -> bool {
    active.wait.is_some()
        || !active.process_media
        || active.upgrading
        || active.pending_settings.is_some()
        || active.pending_respawn.is_some()
        || active.child.is_none()
        || !active.confirmed_media
}

fn periodic_ready_at(active: &Active, key: &ConnectionKey, now: Instant) -> Option<Instant> {
    if active.stop_reason.is_some()
        || active.restore.credential_inflight.is_some()
        || media_busy(active)
        || !active.retry.is_stable()
        || active.restore.paused
        || active
            .restore
            .credential_pending
            .as_ref()
            .is_some_and(|p| p.key == *key && p.ready_at > now)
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
                if active
                    .restore
                    .credential_inflight
                    .as_ref()
                    .is_some_and(|(k, _)| k == &self.key)
                {
                    active.restore.credential_inflight = None;
                    self.rec.restore_queue.lock().expect("恢复队列被污染").sync(
                        self.room_id,
                        active,
                        &self.key,
                        Instant::now(),
                    );
                }
            }
        }
    }
}

/// 仅索引到期时间，待办的所有权和连接身份仍在 Active 中。始终先锁 inner 再锁队列。
#[derive(Default)]
pub(super) struct RestoreQueue {
    ordered: std::collections::BTreeSet<QueuedWork>,
    by_room: HashMap<String, Instant>,
}

impl RestoreQueue {
    fn update(&mut self, id: &str, at: Option<Instant>) {
        if self.by_room.get(id).copied() == at {
            return;
        }
        if let Some(old) = self.by_room.remove(id) {
            self.ordered.remove(&QueuedWork {
                at: old,
                room_id: id.into(),
            });
        }
        if let Some(at) = at {
            self.by_room.insert(id.into(), at);
            self.ordered.insert(QueuedWork {
                at,
                room_id: id.into(),
            });
        }
    }

    fn pop_due(&mut self, now: Instant) -> Option<QueuedWork> {
        if self.ordered.first()?.at > now {
            return None;
        }
        let head = self.ordered.pop_first()?;
        self.by_room.remove(&head.room_id);
        Some(head)
    }

    fn sync(&mut self, id: &str, a: &Active, key: &ConnectionKey, now: Instant) {
        let at = merge_room_work(
            credential_ready_at(a, key, now),
            periodic_ready_at(a, key, now),
        );
        self.update(id, at);
    }
}

impl Recorder {
    fn next_restore(&self, now: Instant) -> Option<(String, ConnectionKey, Trigger)> {
        let inner = self.inner.lock().expect("录制状态被污染");
        let mut queue = self.restore_queue.lock().expect("恢复队列被污染");
        while let Some(head) = queue.pop_due(now) {
            let Some(active) = inner.get(&head.room_id) else {
                continue;
            };
            let key = ConnectionKey::of(active);
            let trigger = if credential_ready_at(active, &key, now).is_some() {
                Trigger::Credential
            } else if periodic_ready_at(active, &key, now).is_some() {
                Trigger::Periodic
            } else {
                continue;
            };
            return Some((head.room_id, key, trigger));
        }
        None
    }

    // 任一 watcher 都能唤醒最早的待办。先占名额再 spawn，避免同一拍派发过多任务。
    fn dispatch_restore(self: &Arc<Self>, app: &AppHandle, broker: &Arc<StreamBroker>) {
        if self.is_shutting_down()
            || self
                .restore_queue
                .lock()
                .expect("恢复队列被污染")
                .ordered
                .is_empty()
        {
            return;
        }
        let Ok(slot) = self.restore_slot.clone().try_acquire_owned() else {
            return;
        };
        let Some((id, key, trigger)) = self.next_restore(Instant::now()) else {
            return;
        };
        let rec = self.clone();
        let app = app.clone();
        let broker = broker.clone();
        tauri::async_runtime::spawn(async move {
            let _slot = slot;
            rec.attempt_restore(&app, &broker, &id, trigger, Some(key))
                .await;
        });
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
            let pause_reason = {
                let history = self.promotion_history.lock().expect("恢复历史状态被污染");
                history.is_paused(&promotion_key).then(|| {
                    history
                        .pause_reason(&promotion_key)
                        .unwrap_or(PromotionPause::Unstable)
                })
            };
            let paused = pause_reason.is_some();
            if let Some(pause) = pause_reason {
                changed |= a.restore.apply_history_pause(pause.restore_reason());
            } else if a.restore.promotion_paused
                && a.restore.stage == Some(RestoreStage::Paused)
                && matches!(
                    a.restore.reason,
                    Some(RestoreReason::Unstable | RestoreReason::QuickFallback)
                )
            {
                changed |= a.restore.clear_history_pause();
            }
            if changed {
                changed = publish_restore_status(&a.restore, &mut a.recording);
            }
            if changed {
                broadcast = true;
            }
            let periodic = !paused
                && a.recording.quality_state.as_deref() == Some("lower")
                && a.stop_reason.is_none()
                && a.wait.is_none()
                && a.process_media
                && a.pending_settings.is_none()
                && a.restore.credential_pending.is_none()
                && a.restore
                    .last_tick
                    .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(10));
            if periodic {
                if a.restore
                    .last_tick
                    .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_secs(60))
                {
                    a.restore.next_check =
                        Some(now + restore_delay(room_id, a.restore.pause_epoch));
                }
                a.restore.last_tick = Some(now);
                Some(key)
            } else {
                let mut queue = self.restore_queue.lock().expect("恢复队列被污染");
                if media_busy(a) {
                    queue.update(room_id, None);
                } else {
                    queue.sync(room_id, a, &key, now);
                }
                None
            }
        };
        if broadcast {
            self.broadcast_room(app, room_id);
        }
        if let Some(key) = prepared {
            self.update_periodic(room_id, key, now);
        }
        self.dispatch_restore(app, broker);
    }

    fn update_periodic(&self, room_id: &str, key: ConnectionKey, now: Instant) {
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return;
        };
        let (settings, qn, prefs, _, _) = self.effective_start_settings(&room);
        {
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
                        && (q.unavailable_reason.as_deref() == Some("permission")
                            || q.hint.as_deref().is_some_and(|s| {
                                s.contains("登录") || s.contains("权限") || s.contains("会员")
                            }))
                });
            if a.restore.set_periodic_paused(pause) {
                a.restore.next_check = Some(now + restore_delay(room_id, a.restore.pause_epoch));
            }
            self.restore_queue
                .lock()
                .expect("恢复队列被污染")
                .sync(room_id, a, &key, now);
        }
    }

    /// 一次遍历登记本平台的恢复请求，不逐房查询数据库或创建异步任务。
    /// watcher 按已有队列轮转，凭据事件仅立即唤醒队首。
    pub fn recheck_all_quality(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        platform: &str,
        reason: &'static str,
    ) {
        if self.is_shutting_down() {
            return;
        }
        let (queued, broadcast) =
            self.enqueue_platform(platform, credential_fingerprint(platform), Instant::now());
        for id in broadcast {
            self.broadcast_room(app, &id);
        }
        if queued == 0 {
            return;
        }
        tracing::info!(platform, reason, queued, "凭据恢复，排队检查录制画质");
        self.dispatch_restore(app, &broker);
    }

    fn enqueue_platform(
        &self,
        platform: &str,
        fingerprint: u64,
        now: Instant,
    ) -> (usize, Vec<String>) {
        let mut broadcast = Vec::new();
        let mut queued = 0;
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let mut queue = self.restore_queue.lock().expect("恢复队列被污染");
            for (id, active) in inner.iter_mut() {
                if active.platform != platform || active.stop_reason.is_some() {
                    continue;
                }
                let (added, changed) = enqueue_credential(active, fingerprint, now);
                if changed {
                    broadcast.push(id.clone());
                }
                queue.sync(id, active, &ConnectionKey::of(active), now);
                if added {
                    queued += 1;
                }
            }
        }
        (queued, broadcast)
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
        if media_busy(a) {
            // 媒体未确认、重连、配置交接期间保留同一连接的凭据待办。
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if trigger == Trigger::Credential && !dequeue_credential(a, &key, now, None) {
            return AttemptPrep::Skip { broadcast: false };
        }
        let invalid = a.restore.is_deferred_for(&key)
            || a.stop_reason.is_some()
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
        let pause_reason = {
            let history = self.promotion_history.lock().expect("恢复历史状态被污染");
            history.is_paused(&promotion_key).then(|| {
                history
                    .pause_reason(&promotion_key)
                    .unwrap_or(PromotionPause::Unstable)
            })
        };
        if let Some(pause) = pause_reason {
            a.restore.apply_history_pause(pause.restore_reason());
            let broadcast = publish_restore_status(&a.restore, &mut a.recording);
            return AttemptPrep::Skip { broadcast };
        }
        if a.restore.promotion_paused
            && a.restore.stage == Some(RestoreStage::Paused)
            && matches!(
                a.restore.reason,
                Some(RestoreReason::Unstable | RestoreReason::QuickFallback)
            )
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
            a.restore.credential_inflight =
                Some((key.clone(), crate::credential::generation(&a.platform)));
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

    fn settle_active(
        a: &mut Active,
        id: &str,
        key: &ConnectionKey,
        outcome: Handoff,
        request: &RecoveryRequest,
        snapshot: &AttemptSnapshot,
        now: Instant,
    ) -> (bool, bool) {
        let mut broadcast = false;
        let mut switched_applied = false;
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
        if connection_ok && a.stop_reason.is_none() && (outcome == Handoff::Switched || config_ok) {
            // 本次凭据请求已在准入时取走。结算不能删除稍后登记的待办。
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
            if a.restore.credential_pending.is_some() {
                a.restore.credential_once_checked = false;
                a.restore.credential_fingerprint = None;
            }
            if outcome == Handoff::Deferred {
                a.recording.quality_state = Some("deferred".into());
                broadcast = true;
            }
            let status_changed = publish_restore_status(&a.restore, &mut a.recording);
            broadcast |= status_changed || outcome != Handoff::RetryLater;
            if outcome == Handoff::Switched {
                switched_applied = true;
            }
        } else if current_key == *key && a.restore.cancel_checking() {
            broadcast |= publish_restore_status(&a.restore, &mut a.recording);
        }

        (broadcast, switched_applied)
    }

    fn settle_attempt_outcome(
        &self,
        app: &AppHandle,
        id: &str,
        key: &ConnectionKey,
        outcome: Handoff,
        request: &RecoveryRequest,
        snapshot: &AttemptSnapshot,
    ) -> bool {
        if self.is_shutting_down() || self.room_removed(id) {
            return false;
        }
        let (broadcast, switched) = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(id) else {
                return false;
            };
            Self::settle_active(active, id, key, outcome, request, snapshot, Instant::now())
        };
        if broadcast {
            self.broadcast_room(app, id);
        }
        switched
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
        if self.db.quality_writer_pending() {
            return false;
        }
        let now = Instant::now();
        let cooldown = broker
            .recording_backoff(id)
            .and_then(|err| err.retry_after());
        let scene_pending =
            crate::monitor::evidence::has_pending_scene(id) || self.scene_start_tracked(id);
        if trigger == Trigger::Credential && (cooldown.is_some() || scene_pending) {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(a) = inner.get_mut(id) {
                let key = ConnectionKey::of(a);
                if expected.as_ref() == Some(&key) {
                    dequeue_credential(a, &key, now, cooldown.or(Some(1)));
                }
            }
        }
        if self.is_shutting_down() || self.room_removed(id) || cooldown.is_some() || scene_pending {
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
            self.settle_attempt_outcome(app, id, &key, Handoff::RetryLater, &request, &snapshot);
            return false;
        };
        if !candidate_allowed_with(
            &PlatformRules,
            &room.platform,
            &acquired.routed.qualities,
            &request,
            candidate_qn(&acquired.candidate),
        ) {
            self.settle_attempt_outcome(app, id, &key, Handoff::RetryLater, &request, &snapshot);
            return false;
        }
        let outcome = self
            .try_quality_handoff(app, broker, id, &key.session_id, key.process_seq, *acquired)
            .await;
        self.settle_attempt_outcome(app, id, &key, outcome, &request, &snapshot)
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
            ..Default::default()
        }
    }

    fn ranked_quality(
        qn: u32,
        label: &str,
        hint: &str,
        rank_kbps: u32,
    ) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            hint: Some(hint.to_string()),
            rank_kbps: Some(rank_kbps),
            ..quality(qn, label)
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
    fn huya_source_30m_recovery_uses_shared_ranker_without_restarting_healthy_recording() {
        let ranks = vec![
            ranked_quality(100_000, "蓝光30M", "源码率", 30_000),
            ranked_quality(120_000, "蓝光20M", "20000 kbps", 20_000),
            ranked_quality(104_000, "蓝光4M", "4000 kbps", 4_000),
            ranked_quality(250, "超清", "2000 kbps", 2_000),
        ];
        let now = Instant::now();
        // 健康录 20M 且目标为最高可用：即使清单能排出更高 30M，也不能仅因排序收紧要主动重启。
        let mut healthy = Restoration::default();
        observe_media_with(
            &mut healthy,
            &PlatformRules,
            "huya",
            "h1",
            "s1",
            1,
            40_000,
            120_000,
            None,
            &ranks,
            now,
        );
        assert_eq!(healthy.highest_seen(), Some(120_000));
        assert!(healthy.pending_check_at().is_none());
        assert!(
            plan_restore_with(
                &PlatformRules,
                "huya",
                &ranks,
                40_000,
                120_000,
                Some(120_000),
                None,
                Trigger::Periodic,
            )
            .is_none(),
            "排序变化本身不产生周期恢复请求"
        );

        // 明确手选 30M 而实际只有 20M：按新比较器排期并只接受完整 30M 恢复。
        let mut explicit = Restoration::default();
        observe_media_with(
            &mut explicit,
            &PlatformRules,
            "huya",
            "h1",
            "s1",
            1,
            100_000,
            120_000,
            Some("lower"),
            &ranks,
            now,
        );
        assert!(explicit.pending_check_at().is_some());
        let request = plan_restore_with(
            &PlatformRules,
            "huya",
            &ranks,
            100_000,
            120_000,
            Some(100_000),
            Some("lower"),
            Trigger::Periodic,
        )
        .unwrap();
        assert_eq!(request.mode, RecoveryMode::Explicit);
        assert_eq!(request.request_qn, 100_000);
        assert_eq!(request.required_qn, 100_000);
        assert!(candidate_allowed_with(
            &PlatformRules,
            "huya",
            &ranks,
            &request,
            100_000
        ));
        assert!(!candidate_allowed_with(
            &PlatformRules,
            "huya",
            &ranks,
            &request,
            104_000
        ));

        // 最高可用曾确认 30M 后掉到 20M：恢复到本场已确认 30M，4M 中间尝试不接受。
        let highest = plan_restore_with(
            &PlatformRules,
            "huya",
            &ranks,
            40_000,
            120_000,
            Some(100_000),
            Some("lower"),
            Trigger::Periodic,
        )
        .unwrap();
        assert_eq!(highest.mode, RecoveryMode::Highest);
        assert_eq!(highest.required_qn, 100_000);
        assert!(highest.degraded);
        assert!(candidate_allowed_with(
            &PlatformRules,
            "huya",
            &ranks,
            &highest,
            100_000
        ));
        assert!(!candidate_allowed_with(
            &PlatformRules,
            "huya",
            &ranks,
            &highest,
            104_000
        ));

        // 从 30M 自然掉到 20M 时保留已确认最高 30M，并产生恢复排期。
        let mut dropped = Restoration::default();
        observe_media_with(
            &mut dropped,
            &PlatformRules,
            "huya",
            "h1",
            "s1",
            1,
            40_000,
            100_000,
            None,
            &ranks,
            now,
        );
        assert!(dropped.pending_check_at().is_none());
        observe_media_with(
            &mut dropped,
            &PlatformRules,
            "huya",
            "h1",
            "s1",
            1,
            40_000,
            120_000,
            Some("lower"),
            &ranks,
            now + Duration::from_secs(1),
        );
        assert_eq!(dropped.highest_seen(), Some(100_000));
        assert!(dropped.pending_check_at().is_some());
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

    #[tokio::test]
    async fn media_cooldown_preserves_one_credential_check_and_releases_queue_head() {
        let now = Instant::now();
        let mut a = quick_active("cooling", "s", 400, 10_000);
        let key = ConnectionKey::of(&a);
        assert!(enqueue_credential(&mut a, 10, now).0);
        assert!(!dequeue_credential(&mut a, &key, now, Some(60)));
        assert!(credential_ready_at(&a, &key, now).is_none());
        assert!(!enqueue_credential(&mut a, 11, now).0);
        assert!(!dequeue_credential(
            &mut a,
            &key,
            now + Duration::from_secs(59),
            None
        ));
        let due = now + Duration::from_secs(60);
        assert_eq!(credential_ready_at(&a, &key, due), Some(due));
        assert!(dequeue_credential(&mut a, &key, due, None));
        assert!(!dequeue_credential(&mut a, &key, due, None));
        super::super::tests::stop_test_active(&mut a).await;
    }

    #[tokio::test]
    async fn recovered_credential_enqueues_each_active_connection_once() {
        let now = Instant::now();
        let mut a = quick_active("renew", "s", 400, 10_000);
        for platform in ["bilibili", "huya", "douyu", "douyin"] {
            a.platform = platform.to_owned();
            a.restore.credential_pending = None;
            assert!(enqueue_credential(&mut a, 10, now).0);
            for _ in 0..1000 {
                assert!(!enqueue_credential(&mut a, 10, now + Duration::from_secs(1)).0);
            }
            let pending = a.restore.credential_pending.take().unwrap();
            assert_eq!(pending.ready_at, now);
            assert_eq!(pending.key, ConnectionKey::of(&a));
        }
        a.stop_reason = Some("manual".into());
        assert!(!enqueue_credential(&mut a, 11, now).0);
        super::super::tests::stop_test_active(&mut a).await;
    }

    #[tokio::test]
    async fn simultaneous_recovery_during_trial_before_active_install() {
        use super::super::tests::{dummy_child, test_active_with_child, test_recorder};
        let rec = test_recorder("late-install");
        let platform = "unit-late-install";
        crate::credential::set(platform, "fixture=old");
        let old = crate::credential::generation(platform);
        crate::credential::set_status(platform, "expired");
        let mut a = test_active_with_child("late", "s", Path::new("late.flv"), None, "");
        a.platform = platform.into();
        catch_up_credential(&mut a, old);
        assert!(a.restore.credential_pending.is_none());
        crate::credential::set(platform, "fixture=new");
        let current = crate::credential::generation(platform);
        assert_eq!(
            rec.enqueue_platform(platform, credential_fingerprint(platform), Instant::now())
                .0,
            0
        );
        catch_up_credential(&mut a, current);
        assert!(a.restore.credential_pending.is_none());
        let mut child = Some(dummy_child());
        {
            let mut inner = rec.inner.lock().unwrap();
            let mut queue = rec.restore_queue.lock().unwrap();
            for n in 0..1000 {
                let id = format!("late-{n}");
                let mut active = test_active_with_child(&id, &id, Path::new("late.flv"), None, "");
                active.platform = platform.into();
                active.target_qn = crate::settings::RECORD_QN_HIGHEST;
                active.qn = 400;
                active.process_media = true;
                active.confirmed_media = true;
                on_media(&mut active, Instant::now());
                assert!(active.restore.next_check.is_none());
                catch_up_credential(&mut active, old);
                assert!(active.restore.credential_pending.is_some());
                // 只模拟 watcher 同步，不再广播第二次账号事件。一条连接只能占一个位置。
                active.child = child.take();
                assert!(!media_busy(&active));
                for _ in 0..2 {
                    queue.sync(&id, &active, &ConnectionKey::of(&active), Instant::now());
                }
                child = active.child.take();
                inner.insert(id, active);
            }
        }
        child.unwrap().kill().await.unwrap();
        for _ in 0..1000 {
            assert!(matches!(
                rec.next_restore(Instant::now()),
                Some((_, _, Trigger::Credential))
            ));
        }
        assert!(rec.next_restore(Instant::now()).is_none());
        a.stop_reason = Some("manual".into());
        catch_up_credential(&mut a, old);
        assert!(a.restore.credential_pending.is_none());
        crate::credential::remove(platform);
    }

    #[tokio::test]
    async fn simultaneous_recovery_during_handoff_preserves_new_generation_and_connection() {
        use super::super::tests::{
            dummy_child, stop_test_active, stop_test_room, test_active_with_child, test_recorder,
        };
        let rec = test_recorder("new-generation");
        let id = "restore-inflight";
        let platform = "unit-credential-handoff";
        let mut room = stop_test_room(&rec, id);
        room.platform = platform.into();
        let mut active =
            test_active_with_child(id, "old", Path::new("queue.flv"), Some(dummy_child()), "");
        active.platform = platform.into();
        active.process_media = true;
        active.line = None;
        active.target_qn = crate::settings::RECORD_QN_HIGHEST;
        active.prefs.qn = active.target_qn;
        active.qn = 400;
        active.quality_ranks = quick_ranks();
        room.started_at = active.live_started_at;
        let prefs = active.prefs;
        rec.inner.lock().unwrap().insert(id.into(), active);
        let enqueue = || {
            rec.enqueue_platform(platform, credential_fingerprint(platform), Instant::now())
                .0
        };
        let start = || {
            let now = Instant::now();
            let (_, key, trigger) = rec.next_restore(now).expect("待办已登记");
            let AttemptPrep::Ready {
                key,
                request,
                snapshot,
                ..
            } = rec.prepare_restore_attempt(id, &room, prefs, trigger, Some(&key), now)
            else {
                panic!("最新凭据应准入一次")
            };
            assert!(!request.degraded);
            (key, request, snapshot)
        };
        crate::credential::set(platform, "fixture=first");
        assert_eq!(enqueue(), 1);
        let (key, request, snapshot) = start();
        let guard = CredentialInflightGuard {
            rec: &rec,
            room_id: id,
            key: key.clone(),
        };
        assert_eq!(enqueue(), 0);
        crate::credential::set(platform, "fixture=second");
        assert_eq!(enqueue(), 1);
        crate::credential::set(platform, "fixture=latest");
        for _ in 0..1000 {
            assert_eq!(enqueue(), 0);
        }
        assert!(rec.next_restore(Instant::now()).is_none());
        {
            let mut inner = rec.inner.lock().unwrap();
            let a = inner.get_mut(id).unwrap();
            Recorder::settle_active(
                a,
                id,
                &key,
                Handoff::RetryLater,
                &request,
                &snapshot,
                Instant::now(),
            );
            assert!(a.restore.credential_pending.is_some());
        }
        drop(guard);
        let (old, request, snapshot) = start();
        assert!(rec.next_restore(Instant::now()).is_none());
        let guard = CredentialInflightGuard {
            rec: &rec,
            room_id: id,
            key: old.clone(),
        };
        let previous = crate::credential::generation(platform);
        crate::credential::set(platform, "fixture=reconnected");
        {
            let mut inner = rec.inner.lock().unwrap();
            let a = inner.get_mut(id).unwrap();
            assert_eq!(a.restore.credential_inflight.as_ref().unwrap().1, previous);
            a.process_seq += 1;
            catch_up_credential(a, previous);
            let registered = a.restore.credential_pending.clone().unwrap();
            Recorder::settle_active(
                a,
                id,
                &old,
                Handoff::RetryLater,
                &request,
                &snapshot,
                Instant::now(),
            );
            assert_eq!(a.restore.credential_pending.as_ref(), Some(&registered));
            rec.restore_queue
                .lock()
                .unwrap()
                .sync(id, a, &ConnectionKey::of(a), Instant::now());
        }
        drop(guard);
        let (new_key, _, _) = start();
        assert_ne!(old, new_key);
        assert!(rec.next_restore(Instant::now()).is_none());
        let mut a = rec.inner.lock().unwrap().remove(id).unwrap();
        stop_test_active(&mut a).await;
        crate::credential::remove(platform);
    }

    #[tokio::test]
    async fn simultaneous_recovery_4000_independent_connections() {
        use super::super::tests::{
            dummy_child, stop_test_room, test_active_with_child, test_recorder,
        };
        let rec = test_recorder("many-restores");
        let mut room = stop_test_room(&rec, "restore-base");
        let now = Instant::now();
        let platforms = ["bilibili", "huya", "douyu", "douyin"];
        // 真实 Active 与连接键，准入时轮换一个占位子进程，避免启动 4000 个编码器。
        {
            let mut inner = rec.inner.lock().unwrap();
            for platform in platforms {
                for n in 0..1000 {
                    let id = format!("{n:04}-{platform}");
                    let mut a = test_active_with_child(&id, &id, Path::new("queue.flv"), None, "");
                    a.platform = platform.into();
                    a.process_media = true;
                    a.line = None;
                    a.target_qn = crate::settings::RECORD_QN_HIGHEST;
                    a.prefs.qn = a.target_qn;
                    a.qn = 400;
                    a.quality_ranks = quick_ranks();
                    inner.insert(id, a);
                }
            }
        }
        std::thread::scope(|scope| {
            for platform in platforms {
                let recorder = &rec;
                scope.spawn(move || {
                    assert_eq!(recorder.enqueue_platform(platform, 7, now).0, 1000);
                    assert_eq!(recorder.enqueue_platform(platform, 7, now).0, 0);
                });
            }
        });
        assert_eq!(rec.restore_queue.lock().unwrap().ordered.len(), 4000);
        let mut child = Some(dummy_child());
        let mut admitted = HashSet::new();
        for _ in 0..4000 {
            let _permit = rec.restore_slot.try_acquire().unwrap();
            assert!(rec.restore_slot.try_acquire().is_err());
            let (id, key, trigger) = rec.next_restore(now).unwrap();
            assert_eq!(trigger, Trigger::Credential);
            assert!(admitted.insert(id.clone()));
            let prefs = {
                let mut inner = rec.inner.lock().unwrap();
                let active = inner.get_mut(&id).unwrap();
                room.id.clone_from(&id);
                room.platform.clone_from(&active.platform);
                room.started_at = active.live_started_at;
                active.child = child.take();
                active.prefs
            };
            assert!(
                matches!(
                    rec.prepare_restore_attempt(&id, &room, prefs, trigger, Some(&key), now),
                    AttemptPrep::Ready { .. }
                ),
                "{id}"
            );
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut(&id).unwrap();
            assert!(active.restore.credential_pending.is_none());
            assert_eq!(
                active.restore.credential_inflight.as_ref().map(|(k, _)| k),
                Some(&key)
            );
            child = active.child.take();
        }
        assert!(rec.next_restore(now).is_none());
        assert!(rec.restore_queue.lock().unwrap().by_room.is_empty());
        for platform in platforms {
            assert_eq!(
                admitted.iter().filter(|id| id.ends_with(platform)).count(),
                1000
            );
        }
        child.unwrap().kill().await.unwrap();
        println!(
            "restore: unique={}, pending=0, concurrent trial limit=1",
            admitted.len()
        );
    }

    #[tokio::test]
    async fn restore_busy_retry_and_stale_connections_do_not_block_next_room() {
        use super::super::tests::{stop_test_active, stop_test_room, test_recorder};
        let rec = test_recorder("busy-restore");
        let now = Instant::now();
        let mut room = stop_test_room(&rec, "busy");
        room.record_line = Some("A".into());
        room.started_at = Some(100);
        for id in ["busy", "cancel", "change", "next"] {
            let a = quick_active(id, id, 400, 10_000);
            rec.inner.lock().unwrap().insert(id.into(), a);
        }
        assert_eq!(rec.enqueue_platform("bilibili", 5, now).0, 4);
        let (id, key, trigger) = rec.next_restore(now).unwrap();
        assert_eq!(id, "busy");
        let prefs = {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut("cancel").unwrap().stop_reason = Some("manual".into());
            inner.get_mut("change").unwrap().process_seq += 1;
            let a = inner.get_mut(&id).unwrap();
            a.confirmed_media = false;
            a.prefs
        };
        assert!(matches!(
            rec.prepare_restore_attempt(&id, &room, prefs, trigger, Some(&key), now),
            AttemptPrep::Skip { .. }
        ));
        assert_eq!(rec.next_restore(now).unwrap().0, "next");
        assert!(rec.next_restore(now).is_none());
        {
            let mut inner = rec.inner.lock().unwrap();
            let a = inner.get_mut(&id).unwrap();
            assert!(a.restore.credential_pending.is_some());
            a.confirmed_media = true;
            rec.restore_queue.lock().unwrap().sync(&id, a, &key, now);
        }
        assert_eq!(rec.next_restore(now).unwrap().0, id);
        assert!(matches!(
            rec.prepare_restore_attempt(&id, &room, prefs, trigger, Some(&key), now),
            AttemptPrep::Ready { .. }
        ));
        let active = std::mem::take(&mut *rec.inner.lock().unwrap());
        for (_, mut a) in active {
            stop_test_active(&mut a).await;
        }
    }

    #[test]
    fn one_trial_per_app_and_slot_released_on_drop() {
        let rec = super::super::tests::test_recorder("restore");
        let permit = rec.restore_slot.try_acquire().unwrap();
        assert!(rec.restore_slot.try_acquire().is_err());
        drop(permit);
        assert!(rec.restore_slot.try_acquire().is_ok());
    }

    fn quick_quality(qn: u32, label: &str) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            qn,
            label: label.to_string(),
            hint: None,
            available: true,
            codec: Some("h264".to_string()),
            ..Default::default()
        }
    }

    fn quick_ranks() -> Vec<omnirec_ipc::QualityInfo> {
        vec![
            quick_quality(10_000, "原画"),
            quick_quality(400, "蓝光"),
            quick_quality(250, "超清"),
            quick_quality(150, "高清"),
            quick_quality(80, "标清"),
        ]
    }

    fn quick_label(qn: u32) -> &'static str {
        match qn {
            10_000 => "原画",
            400 => "蓝光",
            250 => "超清",
            150 => "高清",
            80 => "标清",
            _ => "自定义",
        }
    }

    fn quick_active(room: &str, session: &str, qn: u32, target: u32) -> Active {
        let mut active = super::super::tests::test_active(
            room,
            session,
            std::path::Path::new("quick-fallback-test.flv"),
            super::super::tests::dummy_child(),
            "标题",
        );
        active.platform = "bilibili".into();
        active.quality_ranks = quick_ranks();
        active.qn = qn;
        active.target_qn = target;
        active.plan_qn = target;
        active.prefs = StreamPrefs {
            qn: target,
            codec: None,
            format: None,
        };
        active.line = Some("A".into());
        active.recording.line = "线路A".into();
        active.recording.quality = quick_label(qn).into();
        active.recording.target_qn = target;
        active.live_started_at = Some(100);
        active.process_media = true;
        active.confirmed_media = true;
        active
    }

    fn start_quick_takeover(rec: &Recorder, active: &mut Active) -> (Instant, PromotionKey) {
        let now = Instant::now();
        restoration::on_media(active, now);
        restoration::promotion_started(rec, active);
        let obs = active.restore.quick_observation.as_ref().unwrap();
        (obs.takeover_at, obs.key.clone())
    }

    fn finish_compatible_reconnect(
        rec: &Recorder,
        active: &mut Active,
        actual_qn: u32,
        now: Instant,
    ) {
        active.process_seq = active.process_seq.saturating_add(1);
        active.qn = actual_qn;
        active.recording.quality = quick_label(actual_qn).into();
        restoration::bind_reconnect_connection(active);
        restoration::on_media(active, now);
        restoration::quick_formal_media(rec, active, now);
    }

    fn history_quick_at(rec: &Recorder, key: &PromotionKey) -> Option<Instant> {
        rec.promotion_history
            .lock()
            .expect("恢复历史状态被污染")
            .quick_fallback_at(key)
    }

    fn history_paused(rec: &Recorder, key: &PromotionKey) -> (bool, Option<PromotionPause>) {
        let history = rec.promotion_history.lock().expect("恢复历史状态被污染");
        (history.is_paused(key), history.pause_reason(key))
    }

    #[tokio::test]
    async fn a03_two_twenty_second_exits_pause_unstable_and_do_not_double_count_quick() {
        let rec = super::super::tests::test_recorder("quick-a03-short");
        let mut active = quick_active("quick-a03-short", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut active);

        // 第一次 20 秒即断：295 未录稳计 1 次；低档正式接回只记一次短时退档，不暂停。
        restoration::note_interruption(&mut active, t0 + Duration::from_secs(20));
        restoration::promotion_failed(&rec, &mut active);
        restoration::quick_fallback_disconnect(&mut active);
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 1);
        finish_compatible_reconnect(&rec, &mut active, 400, t0 + Duration::from_secs(25));
        assert_eq!(
            history_quick_at(&rec, &key),
            Some(t0 + Duration::from_secs(20))
        );
        assert!(!history_paused(&rec, &key).0);

        // 第二次主动接管后再次 20 秒即断：两套规则各记一次，295 未录稳触发暂停。
        active.qn = 10_000;
        active.recording.quality = "原画".into();
        let (t1, key2) = start_quick_takeover(&rec, &mut active);
        assert_eq!(key2, key);
        restoration::note_interruption(&mut active, t1 + Duration::from_secs(20));
        restoration::promotion_failed(&rec, &mut active);
        restoration::quick_fallback_disconnect(&mut active);
        assert_eq!(active.restore.stage, Some(RestoreStage::Paused));
        assert_eq!(active.restore.reason, Some(RestoreReason::Unstable));
        assert_eq!(active.recording.restore_reason.as_deref(), Some("unstable"));
        assert!(active.restore.promotion_paused);
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 2);

        // 即使重连低档也再次满足短时退档，只更新记录不覆盖首次暂停原因，也不追加为第 3 次未录稳。
        finish_compatible_reconnect(&rec, &mut active, 400, t1 + Duration::from_secs(25));
        assert_eq!(
            history_quick_at(&rec, &key),
            Some(t1 + Duration::from_secs(20))
        );
        assert_eq!(
            history_paused(&rec, &key),
            (true, Some(PromotionPause::Unstable))
        );
        assert_eq!(active.restore.reason, Some(RestoreReason::Unstable));
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 2);
        super::super::tests::stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn a03_two_three_minute_fallbacks_pause_quick_fallback_even_after_stable_connection() {
        let rec = super::super::tests::test_recorder("quick-a03-three-min");
        let mut active = quick_active("quick-a03-three-min", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut active);

        // 旧连接录稳：295 待观察编号被取走并清零，但 10 分钟观察必须保留。
        restoration::promotion_stable(&rec, &mut active);
        assert!(active.restore.promotion_pending.is_none());
        assert!(matches!(
            active
                .restore
                .quick_observation
                .as_ref()
                .map(|obs| &obs.phase),
            Some(QuickPhase::Observing)
        ));
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 0);

        restoration::note_interruption(&mut active, t0 + Duration::from_secs(180));
        restoration::quick_fallback_disconnect(&mut active);
        assert!(
            history_quick_at(&rec, &key).is_none(),
            "正式媒体接入前不结算"
        );
        finish_compatible_reconnect(&rec, &mut active, 400, t0 + Duration::from_secs(185));
        assert_eq!(
            history_quick_at(&rec, &key),
            Some(t0 + Duration::from_secs(180))
        );
        assert!(!history_paused(&rec, &key).0);
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 0);

        // 第二次主动升档并录稳 3 分钟后再次退回低档：短时退档累计 2 次触发暂停。
        active.qn = 10_000;
        active.recording.quality = "原画".into();
        let (t1, key2) = start_quick_takeover(&rec, &mut active);
        assert_eq!(key2, key);
        restoration::promotion_stable(&rec, &mut active);
        restoration::note_interruption(&mut active, t1 + Duration::from_secs(180));
        restoration::quick_fallback_disconnect(&mut active);
        finish_compatible_reconnect(&rec, &mut active, 400, t1 + Duration::from_secs(185));
        assert_eq!(
            history_paused(&rec, &key),
            (true, Some(PromotionPause::QuickFallback))
        );
        assert_eq!(rec.promotion_history.lock().unwrap().unstable(&key), 0);
        assert_eq!(active.restore.stage, Some(RestoreStage::Paused));
        assert_eq!(active.restore.reason, Some(RestoreReason::QuickFallback));
        assert_eq!(
            active.recording.restore_reason.as_deref(),
            Some("quick_fallback")
        );
        assert!(active.restore.promotion_paused);
        super::super::tests::stop_test_active(&mut active).await;
    }

    #[tokio::test]
    async fn a03_same_quality_line_switch_keeps_original_deadline_and_natural_media_never_starts_observation(
    ) {
        let rec = super::super::tests::test_recorder("quick-a03-line");
        let mut active = quick_active("quick-a03-line", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut active);

        restoration::note_interruption(&mut active, t0 + Duration::from_secs(180));
        restoration::quick_fallback_disconnect(&mut active);
        // 同档换线接回：不记退档，不重置原截止时间，继续等待后续真实退档。
        active.process_seq += 1;
        active.recording.line = "线路B".into();
        restoration::bind_reconnect_connection(&mut active);
        restoration::on_media(&mut active, t0 + Duration::from_secs(185));
        restoration::quick_formal_media(&rec, &mut active, t0 + Duration::from_secs(185));
        assert!(history_quick_at(&rec, &key).is_none());
        let obs = active
            .restore
            .quick_observation
            .as_ref()
            .expect("同档接回仍观察");
        assert_eq!(obs.takeover_at, t0);
        assert!(matches!(obs.phase, QuickPhase::Observing));

        // 换线没有重新给 10 分钟：原窗口 +1ms 的断流结束观察，之后低档接回也不记。
        restoration::note_interruption(
            &mut active,
            t0 + Duration::from_secs(600) + Duration::from_millis(1),
        );
        restoration::quick_fallback_disconnect(&mut active);
        assert!(active.restore.quick_observation.is_none());
        finish_compatible_reconnect(&rec, &mut active, 400, t0 + Duration::from_secs(610));
        assert!(history_quick_at(&rec, &key).is_none());

        // 被动自然重连到高档不启动新的主动观察。
        let mut natural = quick_active("quick-a03-line", "s2", 400, 10_000);
        natural.qn = 10_000;
        restoration::on_media(&mut natural, Instant::now());
        restoration::quick_formal_media(&rec, &mut natural, Instant::now());
        assert!(natural.restore.quick_observation.is_none());
        super::super::tests::stop_test_active(&mut active).await;
        super::super::tests::stop_test_active(&mut natural).await;
    }

    #[tokio::test]
    async fn a04_ten_minute_disconnect_window_is_inclusive_and_late_reconnect_uses_disconnect_time()
    {
        let rec = super::super::tests::test_recorder("quick-a04-window");
        let mut active = quick_active("quick-a04-window", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut active);
        let disconnect = t0 + Duration::from_secs(600);
        restoration::note_interruption(&mut active, disconnect);
        restoration::quick_fallback_disconnect(&mut active);
        let obs = active.restore.quick_observation.as_ref().unwrap();
        match &obs.phase {
            QuickPhase::AwaitingReconnect {
                disconnected_at,
                reconnect_id,
                ..
            } => {
                assert_eq!(*disconnected_at, disconnect);
                assert_eq!(*reconnect_id, 1);
            }
            _ => panic!("恰好 10 分钟断流应进入待定观察"),
        }
        assert!(
            history_quick_at(&rec, &key).is_none(),
            "尚未正式接回有效媒体"
        );
        // 第 11 分钟才接上低档仍按 9:59? 此处断开恰为 10:00，以断流时刻判断并只记一次。
        let formal = t0 + Duration::from_secs(660);
        finish_compatible_reconnect(&rec, &mut active, 400, formal);
        assert_eq!(history_quick_at(&rec, &key), Some(disconnect));
        // 重复正式回调不重复记账。
        restoration::quick_formal_media(&rec, &mut active, formal + Duration::from_secs(1));
        assert_eq!(history_quick_at(&rec, &key), Some(disconnect));

        let rec_late = super::super::tests::test_recorder("quick-a04-window-late");
        let mut late = quick_active("quick-a04-window-late", "s1", 10_000, 10_000);
        let (late_takeover, late_key) = start_quick_takeover(&rec_late, &mut late);
        restoration::note_interruption(
            &mut late,
            late_takeover + Duration::from_secs(600) + Duration::from_millis(1),
        );
        restoration::quick_fallback_disconnect(&mut late);
        assert!(late.restore.quick_observation.is_none());
        finish_compatible_reconnect(
            &rec_late,
            &mut late,
            400,
            late_takeover + Duration::from_secs(610),
        );
        assert!(history_quick_at(&rec_late, &late_key).is_none());
        super::super::tests::stop_test_active(&mut active).await;
        super::super::tests::stop_test_active(&mut late).await;
    }

    #[tokio::test]
    async fn a04_sixty_minute_repeat_window_uses_disconnect_moments() {
        let rec = super::super::tests::test_recorder("quick-a04-repeat");
        let mut active = quick_active("quick-a04-repeat", "s1", 10_000, 10_000);
        let (base, key) = start_quick_takeover(&rec, &mut active);
        let first_disconnect = base + Duration::from_secs(10);
        restoration::note_interruption(&mut active, first_disconnect);
        restoration::quick_fallback_disconnect(&mut active);
        finish_compatible_reconnect(&rec, &mut active, 400, base + Duration::from_secs(15));
        assert_eq!(history_quick_at(&rec, &key), Some(first_disconnect));

        active.qn = 10_000;
        active.recording.quality = "原画".into();
        let (t1, key2) = start_quick_takeover(&rec, &mut active);
        assert_eq!(key2, key);
        // 第二次断流时刻与第一次恰好相差 60 分钟（含边界），且在第二次接管 10 分钟内。
        let second_disconnect = first_disconnect + Duration::from_secs(60 * 60);
        active
            .restore
            .quick_observation
            .as_mut()
            .unwrap()
            .takeover_at = second_disconnect - Duration::from_secs(60);
        let _ = t1;
        restoration::note_interruption(&mut active, second_disconnect);
        restoration::quick_fallback_disconnect(&mut active);
        finish_compatible_reconnect(
            &rec,
            &mut active,
            400,
            second_disconnect + Duration::from_secs(10),
        );
        assert_eq!(
            history_paused(&rec, &key),
            (true, Some(PromotionPause::QuickFallback))
        );

        // 超过 60 分钟 1 毫秒不累计；旧记录由新退档替换。
        let rec_late = super::super::tests::test_recorder("quick-a04-repeat-late");
        let mut late = quick_active("quick-a04-repeat-late", "s1", 10_000, 10_000);
        let (late_base, late_key) = start_quick_takeover(&rec_late, &mut late);
        let first_disconnect = late_base + Duration::from_secs(10);
        restoration::note_interruption(&mut late, first_disconnect);
        restoration::quick_fallback_disconnect(&mut late);
        finish_compatible_reconnect(
            &rec_late,
            &mut late,
            400,
            late_base + Duration::from_secs(15),
        );
        late.qn = 10_000;
        late.recording.quality = "原画".into();
        start_quick_takeover(&rec_late, &mut late);
        let second_disconnect =
            first_disconnect + Duration::from_secs(60 * 60) + Duration::from_millis(1);
        late.restore.quick_observation.as_mut().unwrap().takeover_at =
            second_disconnect - Duration::from_secs(60);
        restoration::note_interruption(&mut late, second_disconnect);
        restoration::quick_fallback_disconnect(&mut late);
        finish_compatible_reconnect(
            &rec_late,
            &mut late,
            400,
            second_disconnect + Duration::from_secs(10),
        );
        assert!(!history_paused(&rec_late, &late_key).0);
        assert_eq!(
            history_quick_at(&rec_late, &late_key),
            Some(second_disconnect)
        );
        super::super::tests::stop_test_active(&mut active).await;
        super::super::tests::stop_test_active(&mut late).await;
    }

    #[tokio::test]
    async fn a04_empty_retry_late_callback_and_segment_commit_record_once_with_matching_identity() {
        let rec = super::super::tests::test_recorder("quick-a04-retry");
        let mut active = quick_active("quick-a04-retry", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut active);
        let disconnect = t0 + Duration::from_secs(50);
        restoration::note_interruption(&mut active, disconnect);
        restoration::quick_fallback_disconnect(&mut active);
        // 重复退出/复核回调与空试片重试不重复登记，也不改变原断流时刻。
        restoration::quick_fallback_disconnect(&mut active);
        let pending = active.restore.quick_observation.as_ref().unwrap();
        match &pending.phase {
            QuickPhase::AwaitingReconnect {
                disconnected_at,
                reconnect_id,
                ..
            } => {
                assert_eq!(*disconnected_at, disconnect);
                assert_eq!(*reconnect_id, 1);
            }
            _ => panic!("应保持第一次待定断流"),
        }
        active.process_seq = 2;
        restoration::bind_reconnect_connection(&mut active);
        // 第一次重连是空试片/失败重试，第二次才成功接管并绑定新连接身份。
        active.process_seq = 3;
        restoration::bind_reconnect_connection(&mut active);
        // 旧连接身份迟到的正式回调不能结算当前观察。
        active.process_seq = 2;
        active.qn = 400;
        active.recording.quality = "蓝光".into();
        restoration::on_media(&mut active, disconnect + Duration::from_secs(30));
        restoration::quick_formal_media(&rec, &mut active, disconnect + Duration::from_secs(30));
        assert!(history_quick_at(&rec, &key).is_none());
        assert!(active.restore.quick_observation.is_some());
        // 当前重连身份的有效媒体正式生效后才记一次。
        active.process_seq = 3;
        restoration::on_media(&mut active, disconnect + Duration::from_secs(35));
        restoration::quick_formal_media(&rec, &mut active, disconnect + Duration::from_secs(35));
        assert_eq!(history_quick_at(&rec, &key), Some(disconnect));
        assert!(active.restore.quick_observation.is_none());
        restoration::quick_formal_media(&rec, &mut active, disconnect + Duration::from_secs(40));
        assert_eq!(history_quick_at(&rec, &key), Some(disconnect));

        // 兼容续写（install_respawn_child 绑定连接）之外的另存段路径：begin_segment_trial_mode
        // 绑定新会话，commit_segment_trial 克隆同任务观察并核对身份后结算一次。
        let rec_seg = super::super::tests::test_recorder("quick-a04-segment");
        let mut old = quick_active("quick-a04-segment", "s1", 10_000, 10_000);
        let (seg_t0, seg_key) = start_quick_takeover(&rec_seg, &mut old);
        let seg_disconnect = seg_t0 + Duration::from_secs(30);
        restoration::note_interruption(&mut old, seg_disconnect);
        restoration::quick_fallback_disconnect(&mut old);
        restoration::bind_reconnect_session(&mut old, "s-new");
        let mut entry = quick_active("quick-a04-segment", "s-new", 400, 10_000);
        entry.recording.quality = "蓝光".into();
        entry.restore = old.restore.clone();
        let commit_now = seg_disconnect + Duration::from_secs(5);
        restoration::on_media(&mut entry, commit_now);
        restoration::quick_formal_media(&rec_seg, &mut entry, commit_now);
        assert_eq!(history_quick_at(&rec_seg, &seg_key), Some(seg_disconnect));
        assert!(entry.restore.quick_observation.is_none());
        assert_eq!(history_paused(&rec_seg, &seg_key), (false, None));
        super::super::tests::stop_test_active(&mut active).await;
        super::super::tests::stop_test_active(&mut old).await;
        super::super::tests::stop_test_active(&mut entry).await;
    }

    #[tokio::test]
    async fn a05_quick_pause_blocks_periodic_and_credential_but_keeps_recording_and_new_scene_clear(
    ) {
        let rec = super::super::tests::test_recorder("quick-a05-pause");
        let room = "quick-a05-room";
        let mut active = quick_active(room, "s1", 400, 10_000);
        let now = Instant::now();
        restoration::on_media(&mut active, now);
        active.retry.begin_connection(0);
        assert!(!active.retry.note_new_growth_with_progress(0, 10_000));
        assert!(!active.retry.note_new_growth_with_progress(30_000, 40_000));
        assert!(active.retry.note_new_growth_with_progress(60_000, 60_000));
        let key = ConnectionKey::of(&active);
        active.restore.credential_pending = Some(PendingCredential {
            key: key.clone(),
            ready_at: now,
        });
        active
            .restore
            .apply_history_pause(RestoreReason::QuickFallback);
        publish_restore_status(&active.restore, &mut active.recording);
        assert_eq!(active.recording.restore_stage.as_deref(), Some("paused"));
        assert_eq!(
            active.recording.restore_reason.as_deref(),
            Some("quick_fallback")
        );
        assert_eq!(credential_ready_at(&active, &key, now), None);
        active.restore.next_check = Some(now);
        assert_eq!(periodic_ready_at(&active, &key, now), None);
        // 暂停只影响主动升档：健康录像、目标与当前线路保持正常。
        assert!(active.stop_reason.is_none());
        assert!(active.child.is_some());
        assert!(active.process_media);
        assert_eq!(active.target_qn, 10_000);
        assert_eq!(active.qn, 400);
        // 重登/新连接和同场任务克隆不解除 quick_fallback 暂停。
        let next_key = ConnectionKey {
            session_id: "s1".into(),
            process_seq: u64::from(active.process_seq) + 1,
        };
        // 返回值只表示需要刷新展示，换线本身不应改变暂停提示。
        assert!(!active.restore.sync_connection(next_key.clone()));
        assert_eq!(active.restore.connection.as_ref(), Some(&next_key));
        assert_eq!(active.restore.stage, Some(RestoreStage::Paused));
        assert_eq!(active.restore.reason, Some(RestoreReason::QuickFallback));
        assert!(active.restore.promotion_paused);
        let cloned = active.restore.clone();
        assert_eq!(cloned.stage, Some(RestoreStage::Paused));
        assert_eq!(cloned.reason, Some(RestoreReason::QuickFallback));

        // 同场同目标历史：可确认同场的新任务继承暂停；无法确认的新任务不误伤；
        // 改目标后按各目标独立；确认换场/下播清空。
        let promotion_key = PromotionKey::for_instance(
            capture_scene(&active),
            10_000,
            active.restore.task_instance,
        );
        {
            let mut history = rec.promotion_history.lock().unwrap();
            history.record_quick_fallback(promotion_key.clone(), now);
            let repeat =
                history.record_quick_fallback(promotion_key.clone(), now + Duration::from_secs(60));
            assert!(repeat.paused);
            assert_eq!(repeat.pause_reason, Some(PromotionPause::QuickFallback));
            let other_target = PromotionKey::for_instance(
                capture_scene(&active),
                400,
                active.restore.task_instance,
            );
            assert!(!history.is_paused(&other_target));
        }
        let mut reopened = quick_active(room, "s-manual", 400, 10_000);
        let reopened_key = PromotionKey::for_instance(
            capture_scene(&reopened),
            10_000,
            reopened.restore.task_instance,
        );
        assert_eq!(reopened_key, promotion_key);
        assert!(history_paused(&rec, &reopened_key).0);
        // 改回原目标仍受原目标历史限制。
        assert_eq!(
            PromotionKey::for_instance(
                capture_scene(&reopened),
                10_000,
                reopened.restore.task_instance,
            ),
            promotion_key
        );

        let mut unconfirmed = quick_active(room, "s-unconfirmed", 400, 10_000);
        unconfirmed.live_started_at = None;
        let unconfirmed_scene = capture_scene(&unconfirmed);
        assert!(!unconfirmed_scene.confirmable());
        let unconfirmed_new_task = PromotionKey::for_instance(
            unconfirmed_scene.clone(),
            10_000,
            unconfirmed.restore.task_instance,
        );
        let unconfirmed_old_task = PromotionKey::for_instance(
            unconfirmed_scene,
            10_000,
            unconfirmed.restore.task_instance.wrapping_add(1),
        );
        assert_ne!(unconfirmed_new_task, unconfirmed_old_task);
        assert!(!history_paused(&rec, &unconfirmed_new_task).0);

        restoration::scene_ended(&rec, room);
        assert!(!history_paused(&rec, &promotion_key).0);
        assert!(!history_paused(&rec, &reopened_key).0);
        super::super::tests::stop_test_active(&mut active).await;
        super::super::tests::stop_test_active(&mut reopened).await;
        super::super::tests::stop_test_active(&mut unconfirmed).await;
    }

    #[tokio::test]
    async fn a05_stop_proxy_and_config_change_do_not_record_quick_fallback() {
        let rec = super::super::tests::test_recorder("quick-a05-exclude");
        let mut stopped = quick_active("quick-a05-stop", "s1", 10_000, 10_000);
        let (t0, key) = start_quick_takeover(&rec, &mut stopped);
        stopped.stop_reason = Some("stopped".into());
        restoration::note_interruption(&mut stopped, t0 + Duration::from_secs(20));
        assert!(stopped.restore.quick_exit_at.is_none());
        restoration::promotion_failed(&rec, &mut stopped);
        restoration::quick_fallback_disconnect(&mut stopped);
        finish_compatible_reconnect(&rec, &mut stopped, 400, t0 + Duration::from_secs(25));
        assert!(history_quick_at(&rec, &key).is_none());

        let mut proxied = quick_active("quick-a05-proxy", "s1", 10_000, 10_000);
        let (t1, key1) = start_quick_takeover(&rec, &mut proxied);
        restoration::note_interruption(&mut proxied, t1 + Duration::from_secs(20));
        restoration::clear_interruption(&mut proxied);
        restoration::quick_fallback_disconnect(&mut proxied);
        assert!(matches!(
            proxied
                .restore
                .quick_observation
                .as_ref()
                .map(|obs| &obs.phase),
            Some(QuickPhase::Observing)
        ));
        finish_compatible_reconnect(&rec, &mut proxied, 400, t1 + Duration::from_secs(25));
        assert!(history_quick_at(&rec, &key1).is_none());

        let mut config = quick_active("quick-a05-config", "s1", 10_000, 10_000);
        let (t2, key2) = start_quick_takeover(&rec, &mut config);
        restoration::note_interruption(&mut config, t2 + Duration::from_secs(20));
        restoration::quick_fallback_disconnect(&mut config);
        config.target_qn = 400;
        config.recording.target_qn = 400;
        config.prefs.qn = 400;
        restoration::on_media(&mut config, t2 + Duration::from_secs(25));
        restoration::quick_formal_media(&rec, &mut config, t2 + Duration::from_secs(25));
        assert!(history_quick_at(&rec, &key2).is_none());
        assert!(config.restore.quick_observation.is_none());
        super::super::tests::stop_test_active(&mut stopped).await;
        super::super::tests::stop_test_active(&mut proxied).await;
        super::super::tests::stop_test_active(&mut config).await;
    }

    #[tokio::test]
    async fn quick_fallback_uses_highest_recorded_target_and_platform_quality_order() {
        let rec = super::super::tests::test_recorder("quick-target-order");
        let mut highest = quick_active("quick-target-highest", "s1", 10_000, 40_000);
        let now = Instant::now();
        restoration::on_media(&mut highest, now);
        restoration::promotion_started(&rec, &mut highest);
        let key = highest
            .restore
            .quick_observation
            .as_ref()
            .unwrap()
            .key
            .clone();
        assert_eq!(
            highest
                .restore
                .quick_observation
                .as_ref()
                .unwrap()
                .required_qn,
            10_000
        );
        let t0 = highest
            .restore
            .quick_observation
            .as_ref()
            .unwrap()
            .takeover_at;
        restoration::note_interruption(&mut highest, t0 + Duration::from_secs(30));
        restoration::quick_fallback_disconnect(&mut highest);
        finish_compatible_reconnect(&rec, &mut highest, 400, t0 + Duration::from_secs(35));
        assert_eq!(
            history_quick_at(&rec, &key),
            Some(t0 + Duration::from_secs(30))
        );

        // 虎牙档位按码率顺序：101500（1.5M）编号大于 250（2M），实际仍是降档。
        let mut huya = quick_active("quick-target-huya", "s1", 250, 250);
        huya.platform = "huya".into();
        huya.quality_ranks = vec![quick_quality(250, "2M"), quick_quality(101500, "1.5M")];
        let now = Instant::now();
        restoration::on_media(&mut huya, now);
        restoration::promotion_started(&rec, &mut huya);
        let huya_key = huya.restore.quick_observation.as_ref().unwrap().key.clone();
        let t0 = huya.restore.quick_observation.as_ref().unwrap().takeover_at;
        restoration::note_interruption(&mut huya, t0 + Duration::from_secs(30));
        restoration::quick_fallback_disconnect(&mut huya);
        finish_compatible_reconnect(&rec, &mut huya, 101500, t0 + Duration::from_secs(35));
        assert_eq!(
            history_quick_at(&rec, &huya_key),
            Some(t0 + Duration::from_secs(30))
        );
        super::super::tests::stop_test_active(&mut highest).await;
        super::super::tests::stop_test_active(&mut huya).await;
    }
}
