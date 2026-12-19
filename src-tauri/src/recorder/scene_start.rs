//! 换场后的待开录调度、标题一次补查与新场地址一次 5 秒补试。
//!
//! 每个房间只保留一项当前场次记录：场次代次/房间代次/观测信息与“已补查标题 /
//! 已用 5 秒补试 / 是否有待执行请求”分开保存，重复观测只更新最新有效信息，
//! 不重置已用掉的一次机会，也不另开第二套录制循环。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};

use super::*;
use crate::broker::StreamBroker;
use crate::monitor::evidence;
use crate::platform::RoomInfo;

const SCENE_STREAM_RETRY_DELAY: Duration = Duration::from_secs(5);
const STREAM_NOT_READY_CODE: &str = "stream_not_ready";
const WAITING_TITLE: &str = "等待确认本场标题";
const WAITING_ADDRESS: &str = "等待生成播放地址";

#[derive(Clone)]
pub(super) struct SceneStartContext {
    pub room_epoch: u64,
    pub request_id: u64,
    pub scene_generation: u64,
    pub title: Option<String>,
    pub scene_started_at: Option<i64>,
    pub scene_started_source: Option<&'static str>,
}

#[derive(Clone)]
pub(super) struct SceneStartRecord {
    pub request_id: u64,
    pub room_epoch: u64,
    pub scene_generation: u64,
    pub platform: String,
    pub old_session: Option<String>,
    pub latest_info: Option<Arc<RoomInfo>>,
    pub title: Option<String>,
    pub title_checked: bool,
    pub retry_used: bool,
    pub retry_at: Option<Instant>,
    pub pending: bool,
    pub scene_started_at: Option<i64>,
    pub scene_started_source: Option<&'static str>,
}

#[derive(Default)]
struct SceneStartsInner {
    next_id: u64,
    records: HashMap<String, SceneStartRecord>,
    active_wakes: HashSet<String>,
    dirty_wakes: HashSet<String>,
}

#[derive(Default)]
pub(super) struct SceneStarts {
    inner: Mutex<SceneStartsInner>,
}

impl SceneStarts {
    fn lock(&self) -> std::sync::MutexGuard<'_, SceneStartsInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn snapshot(&self, room_id: &str) -> Option<SceneStartRecord> {
        self.lock().records.get(room_id).cloned()
    }

    fn next_id(&self, inner: &mut SceneStartsInner) -> u64 {
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        inner.next_id
    }

    fn update_if<F>(&self, room_id: &str, request_id: u64, f: F) -> Option<SceneStartRecord>
    where
        F: FnOnce(&mut SceneStartRecord),
    {
        let mut inner = self.lock();
        let record = inner.records.get_mut(room_id)?;
        if record.request_id != request_id {
            return None;
        }
        f(record);
        Some(record.clone())
    }

    fn arm_retry(&self, room: &str, request: u64, generation: u64, due: Instant) -> bool {
        let mut inner = self.lock();
        let Some(record) = inner.records.get_mut(room) else {
            return false;
        };
        if !record.pending
            || record.request_id != request
            || record.scene_generation != generation
            || record.retry_used
        {
            return false;
        }
        record.retry_used = true;
        record.retry_at = Some(due);
        true
    }

    fn remove_request(&self, room: &str, request_id: u64) {
        let mut inner = self.lock();
        if inner
            .records
            .get(room)
            .is_some_and(|r| r.request_id == request_id)
        {
            inner.records.remove(room);
        }
    }

    pub(super) fn remove_room(&self, room_id: &str) {
        self.lock().records.remove(room_id);
    }

    pub(super) fn cancel_all(&self) -> Vec<String> {
        let mut inner = self.lock();
        let mut cancelled = Vec::new();
        for (id, record) in &mut inner.records {
            if record.pending {
                cancelled.push(id.clone());
            }
            record.pending = false;
            if record.retry_at.take().is_some() {
                record.retry_used = true;
            }
        }
        cancelled
    }

    pub(super) fn clear_all(&self) {
        self.lock().records.clear();
    }

    #[cfg(test)]
    fn insert_record(&self, room_id: &str, mut record: SceneStartRecord) {
        let mut inner = self.lock();
        if record.request_id == 0 {
            record.request_id = self.next_id(&mut inner);
        }
        inner.records.insert(room_id.to_string(), record);
    }
}

/// 监控/复核/手动路径确认待核实场次时的结果。
pub(crate) enum SceneConfirmOutcome {
    NotPending,
    /// 旧录像仍有效增长/采集，等待自然中断或复核后再确认。
    Deferred,
    Confirmed(evidence::SceneConfirmation),
}

pub(super) fn scene_keywords_active(room: &RoomRecord) -> bool {
    let has_words = |value: Option<&str>| {
        value.is_some_and(|text| {
            text.split([',', '，'])
                .map(str::trim)
                .any(|word| !word.is_empty())
        })
    };
    has_words(room.title_include.as_deref()) || has_words(room.title_exclude.as_deref())
}

fn scene_error_is_stream_not_ready(err: &AppError) -> bool {
    matches!(
        err,
        AppError::Platform { code, .. } if *code == STREAM_NOT_READY_CODE
    )
}

impl Recorder {
    /// 已有 Active（恢复/手动开录）补齐证据基准，供监控在首次观测前调用。
    pub(crate) fn seed_scene_evidence(&self, room_id: &str) {
        let snapshot = {
            let inner = self.inner.lock().expect("录制状态被污染");
            inner.get(room_id).map(|active| {
                (
                    active.platform.clone(),
                    active.live_started_at,
                    active.live_started_source,
                    active.title.clone(),
                )
            })
        };
        if let Some((platform, started_at, source, title)) = snapshot {
            evidence::seed_scene(
                room_id,
                &platform,
                started_at,
                source,
                (!title.trim().is_empty()).then_some(title.as_str()),
            );
        }
    }

    fn on_confirmed_scene_state(&self, room: &RoomRecord, conf: &evidence::SceneConfirmation) {
        self.confirm_rolling_scene(&room.id, &room.platform, conf.started_at, conf.source);
        // 只解除已确认属于旧场的停录抑制、结束静默和采集失败计数；平台退避保留。
        self.resume_auto(&room.id);
        self.offline_stops
            .lock()
            .expect("离线停录标记被污染")
            .remove(&room.id);
        self.offline_seen
            .lock()
            .expect("离线标记被污染")
            .remove(&room.id);
        self.hard_failures
            .lock()
            .expect("失败计数被污染")
            .remove(&room.id);
        self.failures
            .lock()
            .expect("失败状态被污染")
            .remove(&room.id);
        self.start_failures
            .lock()
            .expect("开录失败状态被污染")
            .remove(&room.id);
        self.clear_error(&room.id);
        let starting = self
            .starting
            .lock()
            .expect("开录标记被污染")
            .contains(&room.id);
        if starting {
            self.cancel_start(&room.id);
        }
    }

    fn install_confirmed_scene(
        &self,
        broker: &StreamBroker,
        room: &RoomRecord,
        info: &RoomInfo,
        conf: &evidence::SceneConfirmation,
        queue_start: bool,
    ) {
        self.on_confirmed_scene_state(room, conf);
        let _ = broker.begin_recording_scene(&crate::monitor::room_ref(room));
        if !queue_start {
            return;
        }
        let old_session = self
            .inner
            .lock()
            .expect("录制状态被污染")
            .get(&room.id)
            .map(|active| active.recording.session_id.clone());
        let title = conf
            .title
            .clone()
            .or_else(|| crate::scene::usable_title(info));
        let mut inner = self.scene_starts.lock();
        let request_id = self.scene_starts.next_id(&mut inner);
        inner.records.insert(
            room.id.clone(),
            SceneStartRecord {
                request_id,
                room_epoch: crate::monitor::room_epoch(&room.id),
                scene_generation: conf.generation,
                platform: room.platform.clone(),
                old_session,
                latest_info: Some(Arc::new(info.clone())),
                title,
                title_checked: false,
                retry_used: false,
                retry_at: None,
                pending: true,
                scene_started_at: conf.started_at,
                scene_started_source: conf.source,
            },
        );
    }

    fn confirm_pending_scene_inner(
        &self,
        broker: &StreamBroker,
        room: &RoomRecord,
        info: &RoomInfo,
        respect_active: bool,
        queue_start: bool,
    ) -> SceneConfirmOutcome {
        if !info.is_live || !evidence::has_pending_scene(&room.id) {
            return SceneConfirmOutcome::NotPending;
        }
        if respect_active && !evidence::pending_after_offline(&room.id) {
            // 在途开录还没有确认写出画面，更新场次时可由新请求取消；保护已在录的会话。
            let blocked = self
                .inner
                .lock()
                .expect("录制状态被污染")
                .get(&room.id)
                .is_some_and(|active| active.stop_reason.is_none());
            if blocked {
                return SceneConfirmOutcome::Deferred;
            }
        }
        let platform = room.platform.as_str();
        let started = crate::scene::reliable_info_start(platform, info);
        let source = crate::scene::reliable_source_for(platform, info);
        let title = crate::scene::usable_title(info);
        let conf = evidence::confirm_scene(&room.id, platform, started, source, title.as_deref());
        if !conf.new_scene {
            return SceneConfirmOutcome::NotPending;
        }
        self.install_confirmed_scene(broker, room, info, &conf, queue_start);
        SceneConfirmOutcome::Confirmed(conf)
    }

    /// 监控/刷新收到有效在播：只有待核实的新场信号才推进代次并挂起待开录记录。
    pub(crate) fn confirm_pending_scene(
        &self,
        broker: &StreamBroker,
        room: &RoomRecord,
        info: &RoomInfo,
    ) -> SceneConfirmOutcome {
        self.confirm_pending_scene_inner(broker, room, info, true, true)
    }

    /// 录像复核已确认换场：与监控共用同一处调度记录，不等待下一轮监控。
    pub(crate) fn confirm_scene_from_query(
        &self,
        broker: &StreamBroker,
        room: &RoomRecord,
        info: &RoomInfo,
    ) -> bool {
        if !info.is_live {
            return false;
        }
        match self.confirm_pending_scene_inner(broker, room, info, false, true) {
            SceneConfirmOutcome::Confirmed(_) => true,
            _ => false,
        }
    }

    /// 手动开录已实时核实房态：只推进证据/清理旧场状态，不创建自动待启动请求。
    pub(crate) fn seed_manual_start_scene(
        &self,
        broker: &StreamBroker,
        room: &RoomRecord,
        info: &RoomInfo,
    ) {
        if !info.is_live {
            return;
        }
        // record_start 已在写库前校验并登记本次观测。
        if evidence::has_pending_scene(&room.id) {
            let _ = self.confirm_pending_scene_inner(broker, room, info, true, false);
        }
        if !evidence::has_pending_scene(&room.id) {
            if let Some(title) = crate::scene::usable_title(info) {
                evidence::note_scene_title(&room.id, &title);
            }
        }
    }

    /// 同一已确认场次的新一轮监测：只更新最新观测/可信标题，不重置已用机会。
    pub(crate) fn note_scene_live_observation(&self, room_id: &str, info: &RoomInfo) -> bool {
        let generation = evidence::scene_generation(room_id);
        let mut inner = self.scene_starts.lock();
        let Some(record) = inner.records.get_mut(room_id) else {
            return false;
        };
        if record.scene_generation != generation {
            inner.records.remove(room_id);
            return false;
        }
        record.latest_info = Some(Arc::new(info.clone()));
        if let Some(title) = crate::scene::usable_title(info) {
            record.title = Some(title);
            record.title_checked = true;
        }
        true
    }

    pub(crate) fn scene_start_tracked(&self, room_id: &str) -> bool {
        let generation = evidence::scene_generation(room_id);
        let mut inner = self.scene_starts.lock();
        match inner.records.get(room_id) {
            Some(record) if record.scene_generation == generation => true,
            Some(_) => {
                inner.records.remove(room_id);
                false
            }
            None => false,
        }
    }

    /// 当前已确认新场的开播时间依据（可能为 None），供手停抑制绑定对应场次。
    pub(crate) fn scene_start_marker(&self, room_id: &str) -> Option<Option<i64>> {
        let generation = evidence::scene_generation(room_id);
        let inner = self.scene_starts.lock();
        inner.records.get(room_id).and_then(|record| {
            (record.scene_generation == generation).then_some(record.scene_started_at)
        })
    }

    /// 当前已确认新场仍在等待可信标题（不能拿库中回填旧标题替代）。
    pub(crate) fn scene_title_missing(&self, room_id: &str) -> bool {
        let generation = evidence::scene_generation(room_id);
        let inner = self.scene_starts.lock();
        inner
            .records
            .get(room_id)
            .is_some_and(|record| record.scene_generation == generation && record.title.is_none())
    }

    /// 同场监控条件满足时重新激活（保留标题补查/5秒补试已用标记）。
    pub(crate) fn reactivate_scene_start(self: &Arc<Self>, app: &AppHandle, room_id: &str) -> bool {
        let generation = evidence::scene_generation(room_id);
        let epoch = crate::monitor::room_epoch(room_id);
        let mut inner = self.scene_starts.lock();
        let Some(record) = inner.records.get_mut(room_id) else {
            return false;
        };
        if record.scene_generation != generation || record.room_epoch != epoch {
            inner.records.remove(room_id);
            return false;
        }
        record.pending = true;
        drop(inner);
        self.wake_scene_start(app, room_id);
        true
    }

    // 只撤销该请求的等待提示，不能抹掉后来出现的磁盘或平台错误。
    fn clear_scene_waiting(&self, room_id: &str) {
        let mut errors = self.errors.lock().expect("错误状态被污染");
        if errors.get(room_id).is_some_and(|msg| {
            [WAITING_TITLE, WAITING_ADDRESS]
                .iter()
                .any(|text| msg == text || *msg == crate::i18n::translate_to_english(text))
        }) {
            errors.remove(room_id);
        }
    }

    /// 取消待启动/延迟补试；保留标题门禁状态直到本场标题确认或换场。
    pub(crate) fn cancel_scene_start(&self, room_id: &str) {
        let mut inner = self.scene_starts.lock();
        let Some(record) = inner.records.get_mut(room_id) else {
            return;
        };
        record.pending = false;
        if record.retry_at.take().is_some() {
            record.retry_used = true;
        }
        drop(inner);
        self.clear_scene_waiting(room_id);
    }

    /// 有更新离线信号时冻结自动开录，待复核后再决定；取消正在等待的补试。
    pub(crate) fn freeze_scene_start_for_offline(&self, room_id: &str) {
        self.cancel_scene_start(room_id);
        let starting = self
            .starting
            .lock()
            .expect("开录标记被污染")
            .contains(room_id);
        if starting {
            self.cancel_start(room_id);
        }
    }

    pub(crate) fn cancel_all_scene_starts(&self) {
        let rooms = self.scene_starts.cancel_all();
        for room_id in rooms {
            self.clear_scene_waiting(&room_id);
        }
    }

    pub(crate) fn clear_all_scene_starts(&self) {
        self.scene_starts.clear_all();
    }

    #[cfg(test)]
    pub(super) fn clear_scene_state(&self, room_id: &str) {
        self.scene_starts.remove_room(room_id);
    }

    pub(super) fn resolve_scene_start_success(&self, room_id: &str) {
        self.scene_starts.remove_room(room_id);
    }

    pub(super) fn resolve_scene_start_success_generation(
        &self,
        room_id: &str,
        scene_generation: u64,
    ) {
        let mut inner = self.scene_starts.lock();
        if inner
            .records
            .get(room_id)
            .is_some_and(|record| record.scene_generation == scene_generation)
        {
            inner.records.remove(room_id);
        }
    }

    pub(super) fn scene_context_valid(&self, room_id: &str, ctx: &SceneStartContext) -> bool {
        if self.is_shutting_down()
            || self.room_removed(room_id)
            || crate::monitor::room_epoch(room_id) != ctx.room_epoch
            || evidence::scene_generation(room_id) != ctx.scene_generation
        {
            return false;
        }
        let inner = self.scene_starts.lock();
        inner.records.get(room_id).is_some_and(|record| {
            record.request_id == ctx.request_id
                && record.room_epoch == ctx.room_epoch
                && record.scene_generation == ctx.scene_generation
                && record.pending
        })
    }

    fn report_scene_waiting(&self, app: &AppHandle, room: &RoomRecord, message: &str) {
        let message = crate::i18n::translate(message);
        if self.last_error(&room.id).as_deref() == Some(message.as_str()) {
            return;
        }
        tracing::info!(platform = %room.platform, message, "新场自动开录等待");
        self.set_error(&room.id, message);
        self.broadcast_room(app, &room.id);
    }

    fn report_scene_start_error(&self, app: &AppHandle, room: &RoomRecord, err: &AppError) {
        if auto_start_stopped(err) {
            tracing::debug!(room_id = %room.id, room = %room.host_name, %err, "新场自动开录按用户操作取消");
            return;
        }
        let message = err.localized_message();
        if self.last_error(&room.id).as_deref() == Some(message.as_str()) {
            tracing::debug!(room_id = %room.id, room = %room.host_name, %err, "新场自动开录仍失败");
            return;
        }
        tracing::warn!(room_id = %room.id, room = %room.host_name, %err, "新场自动开录失败");
        self.set_error(&room.id, message);
        self.broadcast_room(app, &room.id);
    }

    fn schedule_scene_retry(
        self: &Arc<Self>,
        app: &AppHandle,
        room_id: &str,
        request_id: u64,
        scene_generation: u64,
        delay: Duration,
    ) -> bool {
        let due_at = Instant::now() + delay;
        if !self
            .scene_starts
            .arm_retry(room_id, request_id, scene_generation, due_at)
        {
            return false;
        }
        let wall = std::time::SystemTime::now();
        let recorder = Arc::clone(self);
        let app = app.clone();
        let room_id = room_id.to_string();
        tokio::spawn(async move {
            tokio::select! {
                _ = recorder.shutdown_requested() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            // 长时间休眠后等下一次有效在播确认，不能追补过期请求。
            if wall
                .elapsed()
                .is_ok_and(|elapsed| elapsed > delay + Duration::from_secs(5))
            {
                recorder.scene_starts.update_if(&room_id, request_id, |r| {
                    if r.retry_at == Some(due_at) {
                        r.retry_at = None;
                        r.pending = false;
                    }
                });
                return;
            }
            let due_now = {
                let mut inner = recorder.scene_starts.lock();
                inner
                    .records
                    .get_mut(&room_id)
                    .filter(|record| {
                        record.request_id == request_id
                            && record.scene_generation == scene_generation
                            && record.pending
                            && record.retry_at == Some(due_at)
                    })
                    .map(|record| {
                        record.retry_at = None;
                        record.retry_used = true;
                    })
                    .is_some()
            };
            if due_now {
                recorder.wake_scene_start(&app, &room_id);
            }
        });
        true
    }

    fn finish_scene_failure_state(
        &self,
        room_id: &str,
        request_id: u64,
        room: &RoomRecord,
        force_clear: bool,
    ) {
        let keep_for_title = !force_clear
            && scene_keywords_active(room)
            && self
                .scene_starts
                .snapshot(room_id)
                .and_then(|record| record.title)
                .is_none();
        if keep_for_title {
            let _ = self.scene_starts.update_if(room_id, request_id, |record| {
                record.pending = false;
                record.retry_at = None;
                record.title_checked = true;
            });
        } else {
            self.scene_starts.remove_request(room_id, request_id);
        }
    }

    /// 取消手动开录/自动录制关闭/监控暂停/应用退出等入口共用的待启动撤销。
    pub(crate) fn cancel_scene_start_for_start_cancel(&self, room_id: &str) {
        self.cancel_scene_start(room_id);
    }

    /// 正在执行或等补试的任务参与退出检查和防休眠。
    pub(crate) fn scene_work_rooms(&self) -> Vec<String> {
        let inner = self.scene_starts.lock();
        inner
            .records
            .iter()
            .filter(|(id, r)| {
                r.pending && (r.retry_at.is_some() || inner.active_wakes.contains(*id))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) fn wake_scene_start(self: &Arc<Self>, app: &AppHandle, room_id: &str) {
        if self.is_shutting_down() {
            return;
        }
        let spawn = {
            let mut inner = self.scene_starts.lock();
            let Some(record) = inner.records.get(room_id) else {
                return;
            };
            if !record.pending {
                return;
            }
            if inner.active_wakes.contains(room_id) {
                inner.dirty_wakes.insert(room_id.to_string());
                false
            } else {
                inner.active_wakes.insert(room_id.to_string());
                true
            }
        };
        if !spawn {
            return;
        }
        let recorder = Arc::clone(self);
        let app = app.clone();
        let room_id = room_id.to_string();
        tokio::spawn(async move {
            loop {
                recorder.process_scene_start(&app, &room_id).await;
                // 检查脏标记与释放执行权必须原子完成，避免交接唤醒恰好落入空档。
                let mut inner = recorder.scene_starts.lock();
                if !inner.dirty_wakes.remove(&room_id) {
                    inner.active_wakes.remove(&room_id);
                    break;
                }
            }
        });
    }

    async fn process_scene_start(self: &Arc<Self>, app: &AppHandle, room_id: &str) {
        let Some(record) = self.scene_starts.snapshot(room_id) else {
            return;
        };
        if !record.pending || self.is_shutting_down() {
            return;
        }
        let epoch = crate::monitor::room_epoch(room_id);
        let generation = evidence::scene_generation(room_id);
        if record.room_epoch != epoch || record.scene_generation != generation {
            self.scene_starts.remove_request(room_id, record.request_id);
            return;
        }
        if self.room_removed(room_id) {
            self.scene_starts.remove_request(room_id, record.request_id);
            return;
        }
        let room = match self.db.get_room(room_id) {
            Ok(Some(room)) => room,
            Ok(None) => {
                self.scene_starts.remove_request(room_id, record.request_id);
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "新场开录前读取房间失败，保留待启动请求");
                return;
            }
        };
        if room.removed_at.is_some() || room.platform != record.platform {
            self.scene_starts.remove_request(room_id, record.request_id);
            return;
        }
        let settings = crate::settings::load(&self.db);
        if settings.monitor_interval_sec == 0 || !room.auto_record || room.monitor_paused {
            self.cancel_scene_start(room_id);
            return;
        }
        if self.in_failure_cooldown(room_id) || self.in_start_cooldown(room_id) {
            self.cancel_scene_start(room_id);
            return;
        }
        if self
            .starting
            .lock()
            .expect("开录标记被污染")
            .contains(room_id)
        {
            return;
        }
        if let Some(active) = self.active(room_id) {
            if record.old_session.as_deref() != Some(&active.session_id) {
                // 手动或另一入口已成功开录，绝不在该任务结束后重放本请求。
                self.scene_starts.remove_request(room_id, record.request_id);
            }
            return;
        }
        if self.is_finalizing(room_id) {
            return;
        }
        if record.retry_at.is_some() {
            // 5 秒补试窗口尚未到点（或正常检测与窗口重合）：更新观测但不提前取流；
            // 到点由计时任务清除 retry_at 后再唤醒同一入口。
            return;
        }
        let Some(mut record) = self.scene_starts.snapshot(room_id) else {
            return;
        };
        let request_id = record.request_id;
        if record.title.is_none() {
            if let Some(title) = record
                .latest_info
                .as_ref()
                .and_then(|info| crate::scene::usable_title(info))
            {
                if let Some(updated) = self.scene_starts.update_if(room_id, request_id, |record| {
                    if record.title.is_none() {
                        record.title = Some(title);
                    }
                }) {
                    record = updated;
                }
            }
        }
        if scene_keywords_active(&room) && record.title.is_none() {
            if record.title_checked {
                self.report_scene_waiting(app, &room, WAITING_TITLE);
                return;
            }
            if self
                .scene_starts
                .update_if(room_id, request_id, |record| {
                    record.title_checked = true;
                    record.retry_at = None;
                })
                .is_none()
            {
                return;
            }
            let broker = app.state::<crate::state::AppState>().broker.clone();
            let reference = crate::monitor::room_ref(&room);
            let fetched = crate::proxy::notice::with_rooms(
                vec![room_id.to_string()],
                broker.room_info_fresh(&reference),
            )
            .await;
            if self.is_shutting_down()
                || crate::monitor::room_epoch(room_id) != epoch
                || self.room_removed(room_id)
            {
                self.scene_starts.remove_request(room_id, record.request_id);
                return;
            }
            let Some(current_record) = self.scene_starts.snapshot(room_id) else {
                return;
            };
            if current_record.request_id != request_id
                || current_record.scene_generation != generation
                || !current_record.pending
            {
                return;
            }
            match fetched {
                Ok(info) => {
                    if !crate::monitor::evidence::matches_room(&room, &info) {
                        return;
                    }
                    let verdict = evidence::observe(&room, &info);
                    if verdict == evidence::Verdict::Stale {
                        return;
                    }
                    match crate::monitor::commit_refreshed_observation(
                        &room, &info, &self.db, epoch,
                    ) {
                        Ok(Some(current)) => {
                            if !info.is_live {
                                self.freeze_scene_start_for_offline(room_id);
                                return;
                            }
                            if evidence::has_pending_scene(room_id) {
                                match self.confirm_pending_scene_inner(
                                    &broker, &current, &info, false, true,
                                ) {
                                    SceneConfirmOutcome::Confirmed(_) => {
                                        self.wake_scene_start(app, room_id);
                                        return;
                                    }
                                    SceneConfirmOutcome::Deferred => return,
                                    SceneConfirmOutcome::NotPending => {}
                                }
                            }
                            let usable_title = crate::scene::usable_title(&info);
                            if let Some(title) = usable_title.as_deref() {
                                evidence::note_scene_title(room_id, title);
                                if self.last_error(room_id).as_deref()
                                    == Some(crate::i18n::translate(WAITING_TITLE).as_str())
                                {
                                    self.clear_error(room_id);
                                    self.broadcast_room(app, room_id);
                                }
                            }
                            if self
                                .scene_starts
                                .update_if(room_id, request_id, |record| {
                                    record.latest_info = Some(Arc::clone(&info));
                                    if let Some(title) = usable_title {
                                        record.title = Some(title);
                                        record.title_checked = true;
                                    }
                                })
                                .is_none()
                            {
                                return;
                            }
                            if scene_keywords_active(&current)
                                && self
                                    .scene_starts
                                    .snapshot(room_id)
                                    .is_none_or(|record| record.title.is_none())
                            {
                                self.report_scene_waiting(app, &current, WAITING_TITLE);
                                return;
                            }
                        }
                        Ok(None) => {
                            self.scene_starts.remove_request(room_id, record.request_id);
                            return;
                        }
                        Err(err) => {
                            // 写库失败保留待核实证据，下一次有效监控确认可恢复。
                            tracing::warn!(%err, room_id, "新场标题补查结果写库失败，保留待核实状态");
                            return;
                        }
                    }
                }
                Err(crate::platform::PlatformError::NotLive) => {
                    let _ = evidence::observe_parts(room_id, 0, false, None);
                    self.freeze_scene_start_for_offline(room_id);
                    return;
                }
                Err(crate::platform::PlatformError::Throttled { .. }) => {
                    self.cancel_scene_start(room_id);
                    return;
                }
                Err(crate::platform::PlatformError::Proxy(_)) => {
                    self.report_scene_waiting(app, &room, WAITING_TITLE);
                    return;
                }
                Err(err) => {
                    tracing::warn!(%err, room_id, "新场标题补查失败，等待后续监控");
                    self.report_scene_waiting(app, &room, WAITING_TITLE);
                    return;
                }
            }
        }
        if self.is_shutting_down()
            || crate::monitor::room_epoch(room_id) != epoch
            || self.room_removed(room_id)
        {
            self.scene_starts.remove_request(room_id, record.request_id);
            return;
        }
        let room = match self.db.get_room(room_id) {
            Ok(Some(room)) => room,
            Ok(None) => {
                self.scene_starts.remove_request(room_id, record.request_id);
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "新场开录前读取房间失败，保留待启动请求");
                return;
            }
        };
        if room.removed_at.is_some() || room.platform != record.platform {
            self.scene_starts.remove_request(room_id, record.request_id);
            return;
        }
        let settings = crate::settings::load(&self.db);
        if settings.monitor_interval_sec == 0 || !room.auto_record || room.monitor_paused {
            self.cancel_scene_start(room_id);
            return;
        }
        if self.is_recording(room_id)
            || self.is_finalizing(room_id)
            || self
                .starting
                .lock()
                .expect("开录标记被污染")
                .contains(room_id)
        {
            return;
        }
        if self.in_failure_cooldown(room_id) || self.in_start_cooldown(room_id) {
            self.cancel_scene_start(room_id);
            return;
        }
        let Some(record) = self.scene_starts.snapshot(room_id) else {
            return;
        };
        if record.request_id != request_id
            || record.scene_generation != generation
            || !record.pending
        {
            return;
        }
        let title_for_rules = record.title.clone().unwrap_or_default();
        if !crate::monitor::auto_record_allowed(&room, &title_for_rules) {
            self.clear_scene_waiting(room_id);
            self.finish_scene_failure_state(room_id, request_id, &room, true);
            self.broadcast_room(app, room_id);
            return;
        }
        let ctx = SceneStartContext {
            room_epoch: record.room_epoch,
            request_id: record.request_id,
            scene_generation: record.scene_generation,
            title: record.title.clone(),
            scene_started_at: record.scene_started_at,
            scene_started_source: record.scene_started_source,
        };
        let broker = app.state::<crate::state::AppState>().broker.clone();
        let outcome = self
            .start_inner(app, &broker, &room, true, true, None, Some(ctx))
            .await;
        match outcome {
            Ok(_) => {
                self.clear_start_failure(room_id);
                self.scene_starts.remove_request(room_id, record.request_id);
            }
            Err(err) => {
                let still_same = self.scene_starts.snapshot(room_id).is_some_and(|current| {
                    current.request_id == request_id
                        && current.scene_generation == generation
                        && current.pending
                });
                if !still_same {
                    return;
                }
                if scene_error_is_stream_not_ready(&err) {
                    if !record.retry_used {
                        let scheduled = self.schedule_scene_retry(
                            app,
                            room_id,
                            request_id,
                            generation,
                            SCENE_STREAM_RETRY_DELAY,
                        );
                        if scheduled {
                            self.report_scene_waiting(app, &room, WAITING_ADDRESS);
                            return;
                        }
                    }
                    if start_failure_is_counted(&err) {
                        self.note_start_failure(room_id);
                    }
                    self.report_scene_start_error(app, &room, &err);
                    self.finish_scene_failure_state(room_id, request_id, &room, false);
                    return;
                }
                if matches!(err, AppError::StartDeferred(_)) {
                    // 在不影响计数的同时保留具体原因（例如旧进程未确认退出）。
                    self.report_scene_start_error(app, &room, &err);
                    return;
                }
                if auto_start_stopped(&err) {
                    self.finish_scene_failure_state(room_id, request_id, &room, false);
                    return;
                }
                if start_failure_is_counted(&err) {
                    self.note_start_failure(room_id);
                }
                self.report_scene_start_error(app, &room, &err);
                self.finish_scene_failure_state(room_id, request_id, &room, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_recorder;
    use super::*;

    #[test]
    fn retry_is_single_use_and_does_not_survive_cancellation_or_replacement() {
        let requests = SceneStarts::default();
        let due = Instant::now() + SCENE_STREAM_RETRY_DELAY;
        let record = SceneStartRecord {
            room_epoch: 5,
            request_id: 1,
            scene_generation: 3,
            platform: "douyu".into(),
            old_session: Some("before".into()),
            latest_info: None,
            title: None,
            title_checked: false,
            retry_used: false,
            retry_at: None,
            pending: true,
            scene_started_at: None,
            scene_started_source: None,
        };
        requests.insert_record("room", record.clone());
        assert!(!requests.arm_retry("room", 1, 2, due));
        assert!(requests.arm_retry("room", 1, 3, due));
        requests.update_if("room", 1, |r| r.title = Some("updated".into()));
        assert!(!requests.arm_retry("room", 1, 3, due));
        assert_eq!(requests.snapshot("room").unwrap().retry_at, Some(due));
        requests.cancel_all();
        assert!(!requests.arm_retry("room", 1, 3, due));
        assert_eq!(requests.snapshot("room").unwrap().retry_at, None);
        requests.insert_record(
            "room",
            SceneStartRecord {
                request_id: 2,
                scene_generation: 4,
                ..record
            },
        );
        assert!(!requests.arm_retry("room", 1, 3, due));
        requests.remove_request("room", 1);
        assert!(requests.arm_retry("room", 2, 4, due));
    }

    fn live_info(title: &str, started_at: Option<i64>) -> RoomInfo {
        RoomInfo {
            host_name: "主播".into(),
            room_name: title.into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at,
            online: None,
            stable_id: None,
            extra: serde_json::json!({}),
        }
    }

    #[test]
    fn new_observation_updates_title_without_resetting_retry_or_title_once() {
        let rec = test_recorder("scene-start-state");
        let due = Instant::now() + Duration::from_secs(5);
        rec.scene_starts.insert_record(
            "scene-room",
            SceneStartRecord {
                request_id: 7,
                room_epoch: crate::monitor::room_epoch("scene-room"),
                scene_generation: 0,
                platform: "bilibili".into(),
                old_session: Some("old-session".into()),
                latest_info: None,
                title: Some("决赛下半场".into()),
                title_checked: true,
                retry_used: true,
                retry_at: Some(due),
                pending: true,
                scene_started_at: Some(200),
                scene_started_source: None,
            },
        );
        assert!(rec.note_scene_live_observation("scene-room", &live_info("决赛下半场", Some(200))));
        let snapshot = rec.scene_starts.snapshot("scene-room").expect("记录");
        assert_eq!(snapshot.title.as_deref(), Some("决赛下半场"));
        assert!(snapshot.title_checked, "同场观测不能重开标题补查");
        assert!(snapshot.retry_used, "同场观测不能重置一次 5 秒补试");
        assert_eq!(snapshot.retry_at, Some(due), "新观测不重置补试定时器");
        rec.set_error("scene-room", WAITING_ADDRESS);
        rec.freeze_scene_start_for_offline("scene-room");
        assert_eq!(rec.last_error("scene-room"), None);
        rec.set_error("scene-room", "磁盘空间不足");
        rec.cancel_scene_start("scene-room");
        assert_eq!(
            rec.last_error("scene-room").as_deref(),
            Some("磁盘空间不足")
        );
        let frozen = rec.scene_starts.snapshot("scene-room").expect("记录");
        assert!(!frozen.pending);
        assert!(frozen.retry_at.is_none());
        assert!(frozen.retry_used);
        rec.clear_scene_state("scene-room");
    }

    #[test]
    fn confirmed_scene_advances_generation_and_installs_one_pending_request() {
        use crate::monitor::evidence;
        let rec = test_recorder("scene-confirm");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,started_at,auto_record,created_at,updated_at)
                 VALUES('sr','bilibili','1','https://live.bilibili.com/1','旧标题','主播',1,100,1,1,1);",
            )
            .unwrap();
        let room = rec.db.get_room("sr").unwrap().unwrap();
        evidence::forget("sr");
        evidence::seed_scene("sr", "bilibili", Some(100), None, Some("旧标题"));
        let info = live_info("新场标题", Some(200));
        assert_eq!(evidence::observe(&room, &info), evidence::Verdict::Live);
        assert!(evidence::has_pending_scene("sr"));
        let broker = StreamBroker::new();
        let first = rec.confirm_pending_scene(&broker, &room, &info);
        let SceneConfirmOutcome::Confirmed(conf) = first else {
            panic!("待核实新场应被确认");
        };
        assert!(!start_failure_is_counted(&AppError::StartDeferred(
            "unknown language".into()
        )));
        assert!(conf.new_scene);
        assert_eq!(conf.generation, 1);
        assert_eq!(conf.started_at, Some(200));
        assert_eq!(evidence::scene_generation("sr"), 1);
        assert!(!evidence::has_pending_scene("sr"));
        assert!(rec.scene_start_tracked("sr"));
        let record = rec.scene_starts.snapshot("sr").expect("待开录记录");
        assert!(record.pending);
        assert_eq!(record.scene_generation, 1);
        assert_eq!(record.title.as_deref(), Some("新场标题"));
        assert!(!record.retry_used);
        // 重复同场/旧观测不能重建第二项或重置已用机会。
        let again = rec.confirm_pending_scene(&broker, &room, &info);
        assert!(matches!(again, SceneConfirmOutcome::NotPending));
        rec.finish_scene_failure_state("sr", record.request_id, &room, false);
        assert!(rec.scene_starts.snapshot("sr").is_none());
        evidence::forget("sr");
    }
}
