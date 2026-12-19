use super::*;

use std::cmp::Ordering as CmpOrdering;

/// 已知降档后的周期检查间隔下限/上限：按房间错开 10～15 分钟。
pub(super) const RESTORE_INTERVAL_MIN_SECS: u64 = 10 * 60;
pub(super) const RESTORE_INTERVAL_SPAN_SECS: u64 = 5 * 60 + 1;

/// 协调器在完成独立试录、接缝校验与真正交接后返回的结果。
///
/// 本模块绝不主动停止旧流：只有协调器确认能够安全接上并完成交接时才返回
/// `Switched`；其他结果继续保留当前录像。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handoff {
    Switched,
    Deferred,
    RetryLater,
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

/// 单个活动录像的恢复状态。随 `Active` 重建由协调器在兼容换段时克隆，
/// 因此本场内已确认的最高档会随同场继承；目标改变时在 `on_media` 中重置。
#[derive(Clone, Debug, Default)]
pub(super) struct Restoration {
    scene_target: Option<u32>,
    scene_platform: Option<String>,
    highest_seen_qn: Option<u32>,
    next_check: Option<Instant>,
    paused: bool,
    pause_epoch: u32,
    deferred: Option<ConnectionKey>,
    last_tick: Option<Instant>,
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

    fn reset_scene(&mut self, target_qn: u32, platform: &str) {
        self.scene_target = Some(target_qn);
        self.scene_platform = Some(platform.to_string());
        self.highest_seen_qn = None;
        self.next_check = None;
        self.deferred = None;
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
    _session_id: &str,
    _process_seq: u64,
    target_qn: u32,
    current_qn: u32,
    quality_state: Option<&str>,
    ranks: &[omnirec_ipc::QualityInfo],
    now: Instant,
) {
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
}

fn pending_settings_change(
    current_target: u32,
    connection_line: Option<&str>,
    saved_target: u32,
    saved_line: Option<&str>,
) -> bool {
    current_target != saved_target || connection_line != saved_line
}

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
        }
        Handoff::Deferred => {
            restore.deferred = Some(key);
            restore.next_check = None;
        }
        Handoff::RetryLater => {
            if degraded {
                restore.next_check = Some(now + restore_delay(room_id, restore.pause_epoch));
            } else {
                restore.next_check = None;
            }
        }
    }
}

impl Recorder {
    /// watcher 只为已降档的任务检查到期时间。暂停、待生效和唤醒均重新错峰。
    pub(super) fn schedule_restore(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &Arc<StreamBroker>,
        room_id: &str,
    ) {
        let now = Instant::now();
        let key = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(a) = inner.get_mut(room_id) else {
                return;
            };
            if a.recording.quality_state.as_deref() != Some("lower")
                || a.stop_reason.is_some()
                || a.wait.is_some()
                || !a.process_media
                || a.pending_settings.is_some()
            {
                return;
            }
            if a.restore
                .last_tick
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(10))
            {
                return;
            }
            if a.restore
                .last_tick
                .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_secs(60))
            {
                a.restore.next_check = Some(now + restore_delay(room_id, a.restore.pause_epoch));
            }
            a.restore.last_tick = Some(now);
            ConnectionKey::of(a)
        };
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
                        && q.hint.as_deref().is_some_and(|s| {
                            s.contains("登录") || s.contains("权限") || s.contains("会员")
                        })
                });
            if a.restore.set_periodic_paused(pause) {
                a.restore.next_check = Some(now + restore_delay(room_id, a.restore.pause_epoch));
            }
            if pause || !a.retry.is_stable() || a.restore.next_check.is_none_or(|t| t > now) {
                return;
            }
        }
        let rec = Arc::clone(self);
        let app = app.clone();
        let broker = Arc::clone(broker);
        let id = room_id.to_owned();
        tauri::async_runtime::spawn(async move {
            rec.attempt_restore(&app, &broker, &id, Trigger::Periodic, Some(key))
                .await;
        });
    }

    pub async fn recheck_quality(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        id: &str,
    ) -> bool {
        self.attempt_restore(app, broker, id, Trigger::Credential, None)
            .await
    }

    async fn attempt_restore(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: &StreamBroker,
        id: &str,
        trigger: Trigger,
        expected: Option<ConnectionKey>,
    ) -> bool {
        if self.is_shutting_down()
            || self.room_removed(id)
            || broker.recording_backoff(id).is_some()
        {
            return false;
        }
        let Ok(_slot) = self.restore_slot.try_acquire() else {
            return false;
        };
        let Ok(Some(room)) = self.db.get_room(id) else {
            return false;
        };
        let (settings, _, prefs, _, _) = self.effective_start_settings(&room);
        let periodic = trigger == Trigger::Periodic;
        if periodic && (room.monitor_paused || settings.monitor_interval_sec == 0) {
            return false;
        }
        if crate::monitor::evidence::has_pending_scene(id) || self.scene_start_tracked(id) {
            return false;
        }
        let (key, request) = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(a) = inner.get_mut(id) else {
                return false;
            };
            let key = ConnectionKey::of(a);
            if expected.as_ref().is_some_and(|k| k != &key)
                || a.restore.is_deferred_for(&key)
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
                || (periodic
                    && (!a.retry.is_stable()
                        || a.restore.next_check.is_none_or(|t| t > Instant::now())))
            {
                return false;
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
                return false;
            };
            finish_outcome(
                &mut a.restore,
                Handoff::RetryLater,
                key.clone(),
                id,
                Instant::now(),
                request.degraded,
            );
            (key, request)
        };
        let reference = crate::monitor::room_ref(&room);
        let AcquireOutcome::Ready(a) = acquisition::acquire_restore(
            broker,
            id,
            &reference,
            room.record_line.as_deref(),
            prefs,
        )
        .await
        else {
            return false;
        };
        if !candidate_allowed_with(
            &PlatformRules,
            &room.platform,
            &a.routed.qualities,
            &request,
            candidate_qn(&a.candidate),
        ) {
            return false;
        }
        let outcome = self
            .try_quality_handoff(broker, id, &key.session_id, key.process_seq, *a)
            .await;
        {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            if let Some(a) = inner
                .get_mut(id)
                .filter(|a| ConnectionKey::of(a) == key && a.stop_reason.is_none())
            {
                finish_outcome(
                    &mut a.restore,
                    outcome,
                    key,
                    id,
                    Instant::now(),
                    request.degraded,
                );
                if outcome == Handoff::Deferred {
                    a.recording.quality_state = Some("deferred".into());
                }
            }
        }
        if outcome != Handoff::RetryLater {
            self.broadcast_room(app, id);
        }
        outcome == Handoff::Switched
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
            2,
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
            2,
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
        finish_outcome(&mut restore, Handoff::Switched, key, "r1", now, true);
        assert!(!restore.is_deferred());
        assert!(restore.pending_check_at().is_none());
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
    fn one_trial_per_app_and_slot_released_on_drop() {
        let rec = super::super::tests::test_recorder("restore");
        let permit = rec.restore_slot.try_acquire().unwrap();
        assert!(rec.restore_slot.try_acquire().is_err());
        drop(permit);
        assert!(rec.restore_slot.try_acquire().is_ok());
    }
}
