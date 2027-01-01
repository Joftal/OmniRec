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

    /// 暂停后即便马上重开，也不复用旧请求。保留本场已用的标题补查和补试次数。
    pub(super) fn invalidate_request(&self, room_id: &str) {
        let mut inner = self.lock();
        let request_id = self.next_id(&mut inner);
        if let Some(record) = inner.records.get_mut(room_id) {
            record.request_id = request_id;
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

/// 统一自动开录标题门禁结果。
pub(crate) enum AutoTitleResolution {
    /// 可使用可信本场标题；None 表示无关键词或仅排除且已查空，按安全默认名开录。
    Ready(Option<String>),
    /// 关键词生效但本场标题仍未知，已补查或等待后续监控。
    Waiting,
    /// 房间/场次已变化、离线或已转交新场调度，本入口不再继续开录。
    Aborted,
}

/// 标题补查凭据守卫：无论请求返回、提前退出还是任务被取消，都解除本场在途标记；
/// 只有显式完成（有效标题/仍未知/普通失败）才登记为已结束。
struct TitleRefetchGuard {
    room_id: String,
    permit: evidence::TitleRefetchPermit,
    finished: bool,
}

impl TitleRefetchGuard {
    fn new(room_id: &str, permit: evidence::TitleRefetchPermit) -> Self {
        Self {
            room_id: room_id.to_string(),
            permit,
            finished: false,
        }
    }

    fn complete(mut self) {
        evidence::complete_title_refetch(&self.room_id, self.permit);
        self.finished = true;
    }

    fn abandon(mut self) {
        evidence::block_title_refetch(&self.room_id, self.permit);
        self.finished = true;
    }
}

impl Drop for TitleRefetchGuard {
    fn drop(&mut self) {
        if !self.finished {
            evidence::block_title_refetch(&self.room_id, self.permit);
        }
    }
}

enum TitleFetch {
    Info(Arc<RoomInfo>, TitleRefetchGuard),
    NotLive(TitleRefetchGuard),
    Blocked(TitleRefetchGuard),
    Failed(TitleRefetchGuard),
    AlreadyChecked,
}

enum TitleRefreshOutcome {
    Title { title: String, info: Arc<RoomInfo> },
    Missing { info: Arc<RoomInfo> },
    Offline,
    NewScene,
    Deferred,
    Blocked,
    Failed,
    WriteFailed,
    Stale,
    AlreadyChecked,
}

fn title_words_present(value: Option<&str>) -> bool {
    !crate::monitor::normalized_keywords(value).is_empty()
}

pub(crate) fn scene_keywords_active(room: &RoomRecord) -> bool {
    title_words_present(room.title_include.as_deref())
        || title_words_present(room.title_exclude.as_deref())
}

/// 无可信本场标题时是否允许自动尝试开录：
/// 无关键词直接允许；只设排除词须等本场一次补查结束（明确单房查空也算结束）；
/// 设了有效包含词时缺失标题一律不允许。
pub(crate) fn title_allows_missing(room: &RoomRecord) -> bool {
    let include_active = title_words_present(room.title_include.as_deref());
    let exclude_active = title_words_present(room.title_exclude.as_deref());
    if !include_active && !exclude_active {
        return true;
    }
    if include_active {
        return false;
    }
    evidence::title_refetch_completed(&room.id)
}

fn title_fetch_blocked(err: &crate::platform::PlatformError) -> bool {
    err.is_proxy_blocked()
        || err.prevents_alternate()
        || matches!(
            err,
            crate::platform::PlatformError::Unsupported(_)
                | crate::platform::PlatformError::RoomNotFound(_)
                | crate::platform::PlatformError::StreamNotReady(_)
        )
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
        restoration::scene_ended(self, &room.id);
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
            .attempts
            .contains_key(&room.id);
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
        matches!(
            self.confirm_pending_scene_inner(broker, room, info, false, true),
            SceneConfirmOutcome::Confirmed(_)
        )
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
        }
        true
    }

    fn auto_title_aborted(&self, room_id: &str, epoch: u64, scene_generation: u64) -> bool {
        self.is_shutting_down()
            || crate::monitor::room_epoch(room_id) != epoch
            || self.room_removed(room_id)
            || evidence::scene_generation(room_id) != scene_generation
    }

    /// 统一的一次标题补查：先占用当前房间场次的唯一名额，再走同房新鲜单查。
    /// 占用来回由守卫收尾，取消/提前返回也不会留下永久在途。
    async fn fetch_scene_title_once(&self, broker: &StreamBroker, room: &RoomRecord) -> TitleFetch {
        let Some(permit) = evidence::begin_title_refetch(&room.id) else {
            return TitleFetch::AlreadyChecked;
        };
        let guard = TitleRefetchGuard::new(&room.id, permit);
        #[cfg(test)]
        {
            let injected = {
                let mut guard = self
                    .title_fetch_override
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.as_mut().map(|queue| {
                    queue.pop_front().unwrap_or_else(|| {
                        Err(crate::platform::PlatformError::Network(
                            "unexpected title refresh".into(),
                        ))
                    })
                })
            };
            if let Some(result) = injected {
                self.title_fetch_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return self.map_title_fetch(&room.id, guard, result);
            }
        }
        let reference = crate::monitor::room_ref(room);
        let result = crate::proxy::notice::with_rooms(
            vec![room.id.clone()],
            broker.room_info_fresh(&reference),
        )
        .await;
        self.map_title_fetch(&room.id, guard, result)
    }

    fn map_title_fetch(
        &self,
        room_id: &str,
        guard: TitleRefetchGuard,
        result: Result<Arc<RoomInfo>, crate::platform::PlatformError>,
    ) -> TitleFetch {
        match result {
            Ok(info) => TitleFetch::Info(info, guard),
            Err(crate::platform::PlatformError::NotLive) => TitleFetch::NotLive(guard),
            Err(err) if title_fetch_blocked(&err) => {
                tracing::warn!(%err, room_id, "标题补查受访问限制，保留原有限制等待恢复");
                TitleFetch::Blocked(guard)
            }
            Err(err) => {
                tracing::warn!(%err, room_id, "标题补查普通失败，等待后续监控");
                TitleFetch::Failed(guard)
            }
        }
    }

    fn apply_scene_title_fetch(
        self: &Arc<Self>,
        app: Option<&AppHandle>,
        broker: &StreamBroker,
        room: &RoomRecord,
        epoch: u64,
        scene_generation: u64,
        fetched: TitleFetch,
    ) -> TitleRefreshOutcome {
        if self.auto_title_aborted(&room.id, epoch, scene_generation) {
            return TitleRefreshOutcome::Stale;
        }
        let (info, guard) = match fetched {
            TitleFetch::AlreadyChecked => return TitleRefreshOutcome::AlreadyChecked,
            TitleFetch::NotLive(guard) => {
                guard.abandon();
                let _ = evidence::observe_parts(&room.id, 0, false, None);
                return TitleRefreshOutcome::Offline;
            }
            TitleFetch::Blocked(guard) => {
                guard.abandon();
                return TitleRefreshOutcome::Blocked;
            }
            TitleFetch::Failed(guard) => {
                if evidence::has_pending_scene(&room.id) {
                    guard.abandon();
                    return TitleRefreshOutcome::Deferred;
                }
                if !evidence::live_judgment_usable(&room.id) {
                    guard.abandon();
                    return TitleRefreshOutcome::Offline;
                }
                match self.db.get_room(&room.id) {
                    Ok(Some(current)) if current.removed_at.is_some() => {
                        guard.abandon();
                        return TitleRefreshOutcome::Stale;
                    }
                    Ok(Some(current)) if current.is_live => {
                        guard.complete();
                        return TitleRefreshOutcome::Failed;
                    }
                    Ok(Some(_)) => {
                        guard.abandon();
                        return TitleRefreshOutcome::Offline;
                    }
                    Ok(None) => {
                        guard.abandon();
                        return TitleRefreshOutcome::Stale;
                    }
                    Err(err) => {
                        tracing::warn!(%err, room_id = %room.id, "标题补查失败后读取房间失败，保留待核实状态");
                        guard.abandon();
                        return TitleRefreshOutcome::WriteFailed;
                    }
                }
            }
            TitleFetch::Info(info, guard) => (info, guard),
        };
        if !evidence::matches_room(room, &info) {
            guard.abandon();
            return TitleRefreshOutcome::Stale;
        }
        let before = crate::monitor::TitleVisibility::capture(self, room);
        let verdict = evidence::observe(room, &info);
        if verdict == evidence::Verdict::Stale {
            guard.abandon();
            return TitleRefreshOutcome::Stale;
        }
        let current = match crate::monitor::commit_refreshed_observation(
            room, &info, &self.db, epoch,
        ) {
            Ok(Some(current)) => current,
            Ok(None) => {
                evidence::block_title_refetch_for_generation(&room.id, guard.permit.generation());
                guard.abandon();
                return TitleRefreshOutcome::Stale;
            }
            Err(err) => {
                tracing::warn!(%err, room_id = %room.id, "标题补查结果写库失败，保留待核实状态");
                evidence::block_title_refetch_for_generation(&room.id, guard.permit.generation());
                guard.abandon();
                return TitleRefreshOutcome::WriteFailed;
            }
        };
        if !info.is_live {
            guard.abandon();
            return TitleRefreshOutcome::Offline;
        }
        if evidence::has_pending_scene(&room.id) {
            match self.confirm_pending_scene(broker, &current, &info) {
                SceneConfirmOutcome::Confirmed(_) => {
                    if let Some(app) = app {
                        self.wake_scene_start(app, &room.id);
                    }
                    guard.abandon();
                    return TitleRefreshOutcome::NewScene;
                }
                SceneConfirmOutcome::Deferred => {
                    guard.abandon();
                    return TitleRefreshOutcome::Deferred;
                }
                SceneConfirmOutcome::NotPending => {}
            }
        }
        match crate::scene::usable_title(&info) {
            Some(title) => {
                self.clear_scene_title_waiting(None, &room.id);
                guard.complete();
                if let Some(app) = app {
                    before.notify_if_changed(app, self, &current, false);
                }
                TitleRefreshOutcome::Title { title, info }
            }
            None => {
                guard.complete();
                TitleRefreshOutcome::Missing { info }
            }
        }
    }

    /// 自动开录前的统一标题门禁：只用已确认本场的可信标题；关键词生效且缺失时
    /// 每房间场次最多主动补查一次，仍未得到则等待后续正常监控；仅排除且补查已结束
    /// （含明确单查空、普通失败）可按缺失放行，访问受限/在途不得抢跑。
    pub(crate) async fn resolve_auto_start_title(
        self: &Arc<Self>,
        app: Option<&AppHandle>,
        broker: &StreamBroker,
        room: &RoomRecord,
        epoch: u64,
        scene_generation: u64,
    ) -> AutoTitleResolution {
        if self.auto_title_aborted(&room.id, epoch, scene_generation)
            || evidence::has_pending_scene(&room.id)
        {
            return AutoTitleResolution::Aborted;
        }
        let current = match self.db.get_room(&room.id) {
            Ok(Some(current)) if current.removed_at.is_none() => current,
            _ => return AutoTitleResolution::Aborted,
        };
        if let Some(title) = evidence::committed_title(&room.id) {
            self.clear_scene_title_waiting(app, &room.id);
            return AutoTitleResolution::Ready(Some(title));
        }
        if !scene_keywords_active(&current) {
            return AutoTitleResolution::Ready(None);
        }
        if title_allows_missing(&current) {
            self.clear_scene_title_waiting(app, &room.id);
            return AutoTitleResolution::Ready(None);
        }
        if evidence::title_refetch_in_flight(&room.id) || evidence::title_refetch_claimed(&room.id)
        {
            self.report_scene_title_waiting(app, &current);
            return AutoTitleResolution::Waiting;
        }
        let fetched = self.fetch_scene_title_once(broker, &current).await;
        if self.auto_title_aborted(&room.id, epoch, scene_generation) {
            return AutoTitleResolution::Aborted;
        }
        let _commit = self.room_commit(&room.id).await;
        match self.apply_scene_title_fetch(app, broker, &current, epoch, scene_generation, fetched)
        {
            TitleRefreshOutcome::Title { title, .. } => {
                if self.auto_title_aborted(&room.id, epoch, scene_generation)
                    || evidence::has_pending_scene(&room.id)
                {
                    return AutoTitleResolution::Aborted;
                }
                AutoTitleResolution::Ready(Some(title))
            }
            TitleRefreshOutcome::Missing { .. } | TitleRefreshOutcome::Failed => {
                if self.auto_title_aborted(&room.id, epoch, scene_generation)
                    || evidence::has_pending_scene(&room.id)
                {
                    return AutoTitleResolution::Aborted;
                }
                let latest = match self.db.get_room(&room.id) {
                    Ok(Some(latest)) if latest.removed_at.is_none() => latest,
                    _ => return AutoTitleResolution::Aborted,
                };
                if title_allows_missing(&latest) {
                    if !evidence::live_judgment_usable(&room.id) {
                        self.freeze_scene_start_for_offline(&room.id);
                        return AutoTitleResolution::Aborted;
                    }
                    self.clear_scene_title_waiting(app, &room.id);
                    AutoTitleResolution::Ready(None)
                } else {
                    self.report_scene_title_waiting(app, &latest);
                    AutoTitleResolution::Waiting
                }
            }
            TitleRefreshOutcome::Blocked => AutoTitleResolution::Waiting,
            TitleRefreshOutcome::WriteFailed => {
                self.report_scene_title_waiting(app, &current);
                AutoTitleResolution::Waiting
            }
            TitleRefreshOutcome::Offline => {
                self.freeze_scene_start_for_offline(&room.id);
                AutoTitleResolution::Aborted
            }
            TitleRefreshOutcome::AlreadyChecked => {
                if self.auto_title_aborted(&room.id, epoch, scene_generation)
                    || evidence::has_pending_scene(&room.id)
                {
                    return AutoTitleResolution::Aborted;
                }
                let latest = match self.db.get_room(&room.id) {
                    Ok(Some(latest)) if latest.removed_at.is_none() => latest,
                    _ => return AutoTitleResolution::Aborted,
                };
                if let Some(title) = evidence::committed_title(&room.id) {
                    self.clear_scene_title_waiting(app, &room.id);
                    AutoTitleResolution::Ready(Some(title))
                } else if !scene_keywords_active(&latest) || title_allows_missing(&latest) {
                    self.clear_scene_title_waiting(app, &room.id);
                    AutoTitleResolution::Ready(None)
                } else {
                    self.report_scene_title_waiting(app, &latest);
                    AutoTitleResolution::Waiting
                }
            }
            TitleRefreshOutcome::NewScene
            | TitleRefreshOutcome::Deferred
            | TitleRefreshOutcome::Stale => AutoTitleResolution::Aborted,
        }
    }

    /// 同步已确认场次的标题到对应的新场待启动记录。
    pub(crate) fn note_scene_title(&self, room_id: &str, title: &str) {
        let generation = evidence::scene_generation(room_id);
        let mut inner = self.scene_starts.lock();
        if let Some(record) = inner.records.get_mut(room_id) {
            if record.scene_generation == generation {
                record.title = Some(title.to_string());
            }
        }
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

    /// 本场拿到可信标题或不再需要标题后，只清除“等待确认本场标题”提示。
    pub(crate) fn clear_scene_title_waiting(&self, app: Option<&AppHandle>, room_id: &str) {
        let removed = {
            let mut errors = self.errors.lock().expect("错误状态被污染");
            if errors.get(room_id).is_some_and(|msg| {
                msg == WAITING_TITLE
                    || msg == &crate::i18n::translate_to_english(WAITING_TITLE)
                    || msg == &crate::i18n::translate(WAITING_TITLE)
            }) {
                errors.remove(room_id);
                true
            } else {
                false
            }
        };
        if removed {
            if let Some(app) = app {
                self.broadcast_room(app, room_id);
            }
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
            .attempts
            .contains_key(room_id);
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
        self.report_scene_waiting_to(Some(app), room, message);
    }

    fn report_scene_waiting_to(&self, app: Option<&AppHandle>, room: &RoomRecord, message: &str) {
        if message == WAITING_TITLE && self.last_error(&room.id).is_some() {
            // 独立标题状态由 RoomView 显示，不覆盖磁盘、网络、权限等错误。
            return;
        }
        let message = crate::i18n::translate(message);
        if self.last_error(&room.id).as_deref() == Some(message.as_str()) {
            return;
        }
        tracing::info!(platform = %room.platform, message, "新场自动开录等待");
        self.set_error(&room.id, message);
        if let Some(app) = app {
            self.broadcast_room(app, &room.id);
        }
    }

    pub(crate) fn report_scene_title_waiting(&self, app: Option<&AppHandle>, room: &RoomRecord) {
        self.report_scene_waiting_to(app, room, WAITING_TITLE);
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
            && !title_allows_missing(room)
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
            .attempts
            .contains_key(room_id)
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
        let broker = app.state::<crate::state::AppState>().broker.clone();
        if let Some(until) = Self::douyin_probe_deadline(&broker, &room) {
            // 唤醒同一房间的工作任务，重新读取最新场次和规则，不消耗地址补试次数。
            tokio::time::sleep_until(until.into()).await;
            self.wake_scene_start(app, room_id);
            return;
        }
        let Some(mut record) = self.scene_starts.snapshot(room_id) else {
            return;
        };
        let request_id = record.request_id;
        if let Some(title) = evidence::committed_title(room_id) {
            if record.title.as_deref() != Some(title.as_str()) {
                if let Some(updated) = self.scene_starts.update_if(room_id, request_id, |record| {
                    if record.title.as_deref() != Some(title.as_str()) {
                        record.title = Some(title.clone());
                    }
                }) {
                    record = updated;
                }
            }
        } else if record.title.is_none() {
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
        if scene_keywords_active(&room) && record.title.is_none() && !title_allows_missing(&room) {
            if evidence::title_refetch_claimed(room_id) {
                self.report_scene_waiting(app, &room, WAITING_TITLE);
                return;
            }
            let fetched = self.fetch_scene_title_once(&broker, &room).await;
            if self.is_shutting_down()
                || crate::monitor::room_epoch(room_id) != epoch
                || self.room_removed(room_id)
            {
                self.scene_starts.remove_request(room_id, request_id);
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
                TitleFetch::AlreadyChecked => {
                    if let Some(title) = evidence::committed_title(room_id).or(current_record.title)
                    {
                        let _ = self.scene_starts.update_if(room_id, request_id, |record| {
                            record.title = Some(title.clone());
                        });
                    } else {
                        self.report_scene_waiting(app, &room, WAITING_TITLE);
                    }
                    return;
                }
                fetched => {
                    let _commit = self.room_commit(&room.id).await;
                    match self.apply_scene_title_fetch(
                        Some(app),
                        &broker,
                        &room,
                        epoch,
                        generation,
                        fetched,
                    ) {
                        TitleRefreshOutcome::Title { title, info } => {
                            let Some(updated) =
                                self.scene_starts.update_if(room_id, request_id, |record| {
                                    record.latest_info = Some(info);
                                    record.title = Some(title);
                                })
                            else {
                                return;
                            };
                            record = updated;
                        }
                        TitleRefreshOutcome::Missing { info } => {
                            let _ = self.scene_starts.update_if(room_id, request_id, |record| {
                                record.latest_info = Some(info);
                            });
                        }
                        TitleRefreshOutcome::Failed => {}
                        TitleRefreshOutcome::Blocked => {
                            // 只撤销本次请求，不能把并发确认的新场请求一起取消。
                            let cancelled = self
                                .scene_starts
                                .update_if(room_id, request_id, |record| {
                                    record.pending = false;
                                    if record.retry_at.take().is_some() {
                                        record.retry_used = true;
                                    }
                                })
                                .is_some();
                            if cancelled {
                                self.clear_scene_waiting(room_id);
                            }
                            return;
                        }
                        TitleRefreshOutcome::WriteFailed => {
                            self.report_scene_waiting(app, &room, WAITING_TITLE);
                            return;
                        }
                        TitleRefreshOutcome::Offline => {
                            self.freeze_scene_start_for_offline(room_id);
                            return;
                        }
                        TitleRefreshOutcome::NewScene => return,
                        TitleRefreshOutcome::Deferred => return,
                        TitleRefreshOutcome::Stale => {
                            self.scene_starts.remove_request(room_id, request_id);
                            return;
                        }
                        TitleRefreshOutcome::AlreadyChecked => {
                            self.report_scene_waiting(app, &room, WAITING_TITLE);
                            return;
                        }
                    }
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
                .attempts
                .contains_key(room_id)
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
        let trusted_title = evidence::committed_title(room_id).or_else(|| record.title.clone());
        let title_for_rules = match trusted_title {
            Some(title) => title,
            None if title_allows_missing(&room) => {
                self.clear_scene_title_waiting(Some(app), room_id);
                String::new()
            }
            None if scene_keywords_active(&room) => {
                self.report_scene_waiting(app, &room, WAITING_TITLE);
                return;
            }
            None => String::new(),
        };
        if !crate::monitor::auto_record_allowed(&room, &title_for_rules) {
            self.clear_scene_waiting(room_id);
            self.finish_scene_failure_state(room_id, request_id, &room, true);
            self.broadcast_room(app, room_id);
            return;
        }
        if crate::soop_auth::awaiting_view(&room) {
            return;
        }
        if let Some(code) = crate::platform::soop::access::record_block(&room) {
            self.notify_soop_access(app, &room, code);
            self.finish_scene_failure_state(room_id, request_id, &room, false);
            return;
        }
        let ctx = SceneStartContext {
            room_epoch: record.room_epoch,
            request_id: record.request_id,
            scene_generation: record.scene_generation,
            scene_started_at: record.scene_started_at,
            scene_started_source: record.scene_started_source,
        };
        let guard = AutoStartGuard {
            room_epoch: ctx.room_epoch,
            scene_generation: ctx.scene_generation,
        };
        let outcome = self
            .start_inner(app, &broker, &room, Some(&guard), Some(ctx))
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
                if crate::platform::soop::access::is_restriction(err.code()) {
                    self.notify_soop_access(app, &room, err.code());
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
        evidence::forget("scene-room");
        assert!(evidence::claim_title_refetch("scene-room"));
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
        assert!(
            evidence::title_refetch_claimed("scene-room"),
            "同场观测不能重开标题补查"
        );
        assert!(!evidence::claim_title_refetch("scene-room"));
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
        evidence::forget("scene-room");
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

    fn title_room(
        rec: &Recorder,
        id: &str,
        title: &str,
        include: Option<&str>,
        exclude: Option<&str>,
    ) -> RoomRecord {
        let sql = |value: Option<&str>| {
            value
                .map(|text| format!("'{text}'"))
                .unwrap_or_else(|| "NULL".into())
        };
        rec.db
            .exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,\
                 started_at,auto_record,title_include,title_exclude,created_at,updated_at) \
                 VALUES('{id}','bilibili','1','https://live.bilibili.com/1','{title}','主播',1,100,1,\
                 {},{},1,1);",
                sql(include),
                sql(exclude)
            ))
            .unwrap();
        rec.db.get_room(id).unwrap().unwrap()
    }

    fn title_info(title: &str, started_at: Option<i64>, from_response: bool) -> Arc<RoomInfo> {
        let mut info = live_info(title, started_at);
        crate::scene::mark_title_from_response(&mut info.extra, from_response);
        Arc::new(info)
    }

    fn inject_title_fetch(
        rec: &Recorder,
        results: Vec<Result<Arc<RoomInfo>, crate::platform::PlatformError>>,
    ) {
        *rec.title_fetch_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(results.into_iter().collect());
        rec.title_fetch_calls
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    fn title_fetch_calls(rec: &Recorder) -> usize {
        rec.title_fetch_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn auto_title_gate_rejects_old_db_title_for_include_and_exclude() {
        let cases = [
            ("title-backfill-include", "决赛", false, Some("决赛"), None),
            ("title-placeholder-include", "-", true, Some("决赛"), None),
            ("title-empty-include", "", true, Some("决赛"), None),
            ("title-backfill-exclude", "决赛", false, None, Some("重播")),
            ("title-placeholder-exclude", "-", true, None, Some("重播")),
            ("title-empty-exclude", "", true, None, Some("重播")),
        ];
        let broker = StreamBroker::new();
        for (id, incoming, from_response, include, exclude) in cases {
            let rec = Arc::new(test_recorder(id));
            evidence::forget(id);
            let room = title_room(&rec, id, "决赛", include, exclude);
            inject_title_fetch(
                &rec,
                vec![Ok(title_info(incoming, Some(100), from_response))],
            );
            let epoch = crate::monitor::room_epoch(id);
            let generation = evidence::scene_generation(id);
            let first = rec
                .resolve_auto_start_title(None, &broker, &room, epoch, generation)
                .await;
            assert_eq!(title_fetch_calls(&rec), 1, "{id}: 应主动补查一次");
            assert_eq!(evidence::committed_title(id), None);
            assert!(!rec.scene_start_tracked(id), "{id}: 同场补标题不得登记新场");
            assert_eq!(evidence::scene_generation(id), 0);
            assert!(!evidence::title_refetch_in_flight(id));
            assert!(evidence::title_refetch_completed(id));
            assert_eq!(title_allows_missing(&room), include.is_none());
            if include.is_some() {
                assert!(
                    matches!(first, AutoTitleResolution::Waiting),
                    "{id}: 有包含词时缺失/占位/回填旧标题必须等待本场可信标题"
                );
                assert_eq!(rec.last_error(id).as_deref(), Some(WAITING_TITLE));
                let second = rec
                    .resolve_auto_start_title(None, &broker, &room, epoch, generation)
                    .await;
                assert!(matches!(second, AutoTitleResolution::Waiting));
                assert_eq!(title_fetch_calls(&rec), 1, "{id}: 同场不能重复主动补查");
                let gate = rec.room_start_gate(id);
                let removed = gate
                    .removed_generation
                    .load(std::sync::atomic::Ordering::SeqCst);
                let err = rec
                    .check_room_start_with_title(id, &gate, removed, true, Some(""))
                    .expect_err("包含词生效且缺标题必须等待");
                assert!(matches!(
                    err,
                    AppError::StartDeferred(ref message) if message == WAITING_TITLE
                ));
                assert!(!start_failure_is_counted(&err));
            } else {
                assert!(
                    matches!(first, AutoTitleResolution::Ready(None)),
                    "{id}: 仅排除词且补查已结束仍未知时允许尝试开录，不能凭旧标题等待"
                );
                assert!(title_allows_missing(&room));
                assert_ne!(rec.last_error(id).as_deref(), Some(WAITING_TITLE));
                let second = rec
                    .resolve_auto_start_title(None, &broker, &room, epoch, generation)
                    .await;
                assert!(matches!(second, AutoTitleResolution::Ready(None)));
                assert_eq!(title_fetch_calls(&rec), 1, "{id}: 同场不能重复主动补查");
                let gate = rec.room_start_gate(id);
                let removed = gate
                    .removed_generation
                    .load(std::sync::atomic::Ordering::SeqCst);
                assert!(
                    rec.check_room_start_with_title(id, &gate, removed, true, Some(""))
                        .is_ok(),
                    "{id}: 统一门禁按仅排除且已结束放行，不再误拦空标题"
                );
            }
            evidence::forget(id);
        }
    }

    #[tokio::test]
    async fn auto_title_gate_accepts_fresh_title_same_as_db_and_enforces_rules() {
        let broker = StreamBroker::new();
        let id = "title-fresh-same-text";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "决赛", Some("决赛"), None);
        inject_title_fetch(&rec, vec![Ok(title_info("决赛", Some(100), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        match resolution {
            AutoTitleResolution::Ready(Some(title)) => assert_eq!(title, "决赛"),
            _ => panic!("本次响应带回的同名标题应视为可信"),
        }
        assert_eq!(title_fetch_calls(&rec), 1);
        assert_eq!(evidence::committed_title(id).as_deref(), Some("决赛"));
        let gate = rec.room_start_gate(id);
        let removed = gate
            .removed_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(rec
            .check_room_start_with_title(id, &gate, removed, true, Some("决赛"))
            .is_ok());
        assert!(!rec.scene_start_tracked(id));
        evidence::forget(id);

        // 仅排除“重播”：本次真实标题命中排除词时不得开录；包含词命中才放行。
        let id = "title-exclude-fresh";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "决赛重播", None, Some("重播"));
        assert!(rec.view_for_room(room.clone()).title_missing);
        let before = crate::monitor::TitleVisibility::capture(&rec, &room);
        inject_title_fetch(&rec, vec![Ok(title_info("决赛重播", Some(100), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(
            resolution,
            AutoTitleResolution::Ready(Some(ref title)) if title == "决赛重播"
        ));
        assert_eq!(evidence::committed_title(id).as_deref(), Some("决赛重播"));
        let after = rec.room_view(id).unwrap();
        assert!(!after.title_missing);
        assert_eq!(after.title_state.as_deref(), Some("excluded"));
        assert_ne!(
            before,
            crate::monitor::TitleVisibility::capture(&rec, &after.room)
        );
        let gate = rec.room_start_gate(id);
        let removed = gate
            .removed_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let err = rec
            .check_room_start_with_title(id, &gate, removed, true, Some("决赛重播"))
            .expect_err("排除词命中必须跳过");
        assert!(matches!(
            err,
            AppError::User(ref message) if message == "直播标题不符合自动录制规则"
        ));
        assert!(!start_failure_is_counted(&err));
        assert!(rec
            .check_room_start_with_title(id, &gate, removed, true, Some("决赛下半场"))
            .is_ok());
        evidence::forget(id);

        let id = "title-include-fresh";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "决赛", Some("决赛"), None);
        inject_title_fetch(&rec, vec![Ok(title_info("决赛下半场", Some(100), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(
            resolution,
            AutoTitleResolution::Ready(Some(ref title)) if title == "决赛下半场"
        ));
        assert_eq!(evidence::committed_title(id).as_deref(), Some("决赛下半场"));
        evidence::forget(id);
    }

    #[tokio::test]
    async fn auto_title_gate_reuses_trusted_same_scene_title_and_skips_no_keyword_fetch() {
        let broker = StreamBroker::new();
        let id = "title-trusted-reuse";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧库标题", Some("决赛"), None);
        // 同场正常监控已经带回过可信标题。
        assert_eq!(
            evidence::observe(&room, &title_info("决赛", Some(100), true)),
            evidence::Verdict::Live
        );
        inject_title_fetch(&rec, vec![]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(
            resolution,
            AutoTitleResolution::Ready(Some(ref title)) if title == "决赛"
        ));
        assert_eq!(title_fetch_calls(&rec), 0, "已有可信同场标题不应补查");
        evidence::forget(id);

        // 无关键词且缺标题：不补查也不拦，交给 start 使用安全默认标题。
        let id = "title-no-keywords-missing";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧库标题", None, None);
        inject_title_fetch(&rec, vec![]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 0);
        let gate = rec.room_start_gate(id);
        let removed = gate
            .removed_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(rec
            .check_room_start_with_title(id, &gate, removed, true, Some(""))
            .is_ok());
        assert_eq!(evidence::committed_title(id), None);
        evidence::forget(id);
    }

    #[tokio::test]
    async fn title_refetch_that_reveals_new_scene_hands_off_without_starting_old_title() {
        let broker = StreamBroker::new();
        let id = "title-new-scene-handoff";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "决赛", Some("决赛"), None);
        evidence::seed_scene(id, "bilibili", Some(100), None, None);
        inject_title_fetch(&rec, vec![Ok(title_info("新场标题", Some(200), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Aborted));
        assert_eq!(evidence::scene_generation(id), 1);
        assert!(rec.scene_start_tracked(id));
        let record = rec.scene_starts.snapshot(id).expect("新场待启动");
        assert_eq!(record.title.as_deref(), Some("新场标题"));
        assert_eq!(evidence::committed_title(id).as_deref(), Some("新场标题"));
        assert!(!record.retry_used, "新场取流补试尚未使用");
        assert_eq!(title_fetch_calls(&rec), 1);
        evidence::forget(id);
    }

    #[tokio::test]
    async fn same_scene_title_refetch_keeps_stop_rolling_cooldown_and_no_new_scene_retry() {
        let broker = StreamBroker::new();
        let id = "title-preserve-state";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "决赛", Some("决赛"), None);
        rec.record_manual_stop(id);
        for _ in 0..3 {
            rec.note_start_failure(id);
        }
        let now = rec.mono_now_ms();
        for _ in 0..huya_retry::ROLLING_MAX_RESTARTS {
            assert!(rec.try_record_restart(id, Some(100), now));
        }
        assert!(rec.auto_suppressed(id));
        assert!(rec.in_start_cooldown(id));
        assert!(rec.auto_start_rolling_remaining_ms(id).is_some());
        assert_eq!(rec.rolling_restart_count(id, now), 12);

        inject_title_fetch(&rec, vec![Ok(title_info("决赛", Some(100), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(
            resolution,
            AutoTitleResolution::Ready(Some(ref title)) if title == "决赛"
        ));
        assert!(rec.auto_suppressed(id), "补标题不得重置手停");
        assert!(rec.in_start_cooldown(id), "补标题不得清冷却");
        assert!(rec.auto_start_rolling_remaining_ms(id).is_some());
        assert_eq!(rec.rolling_restart_count(id, now), 12, "补标题不得重置滚动");
        assert_eq!(evidence::scene_generation(id), 0);
        assert!(!rec.scene_start_tracked(id), "普通同场开录不得登记为新场");
        assert!(
            rec.scene_starts.snapshot(id).is_none(),
            "不得获得新场 5 秒补试"
        );
        evidence::forget(id);
    }
    #[test]
    fn title_allows_missing_rules_and_refetch_states() {
        let rec = test_recorder("title-missing-matrix");
        let no_rules = title_room(&rec, "tm-no-rules", "旧标题", None, None);
        assert!(title_allows_missing(&no_rules));
        let commas = title_room(
            &test_recorder("tm-commas"),
            "tm-commas",
            "旧标题",
            Some(" ,， "),
            Some("  "),
        );
        assert!(title_allows_missing(&commas));
        let include = title_room(
            &test_recorder("tm-include"),
            "tm-include",
            "旧标题",
            Some("决赛"),
            None,
        );
        evidence::forget("tm-include");
        let permit = evidence::begin_title_refetch("tm-include").unwrap();
        assert!(evidence::complete_title_refetch("tm-include", permit));
        assert!(
            !title_allows_missing(&include),
            "有包含词时补查结束也不能放行缺失标题"
        );
        evidence::forget("tm-include");

        let exclude = title_room(
            &test_recorder("tm-exclude"),
            "tm-exclude",
            "旧标题",
            None,
            Some("重播"),
        );
        evidence::forget("tm-exclude");
        assert!(!title_allows_missing(&exclude), "仅排除且未查不得提前放行");
        let permit = evidence::begin_title_refetch("tm-exclude").unwrap();
        assert!(evidence::title_refetch_in_flight("tm-exclude"));
        assert!(!evidence::title_refetch_completed("tm-exclude"));
        assert!(!title_allows_missing(&exclude), "补查在途不能当成查完仍空");
        evidence::block_title_refetch("tm-exclude", permit);
        assert!(!evidence::title_refetch_in_flight("tm-exclude"));
        assert!(!evidence::title_refetch_completed("tm-exclude"));
        assert!(!title_allows_missing(&exclude), "访问阻断/取消不算已结束");
        evidence::forget("tm-exclude");
        let permit = evidence::begin_title_refetch("tm-exclude").unwrap();
        assert!(evidence::complete_title_refetch("tm-exclude", permit));
        assert!(evidence::title_refetch_completed("tm-exclude"));
        assert!(title_allows_missing(&exclude));
        evidence::forget("tm-exclude");
    }

    #[tokio::test]
    async fn only_exclude_waits_for_refetch_end_and_distinguishes_failure_from_block() {
        let broker = StreamBroker::new();
        // 在途等待：另一入口已占用补查时不重复发请求、不抢跑。
        let id = "title-exclude-inflight";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧标题", None, Some("重播"));
        let permit = evidence::begin_title_refetch(id).unwrap();
        inject_title_fetch(&rec, vec![]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Waiting));
        assert_eq!(title_fetch_calls(&rec), 0, "未发出新请求不得消耗名额");
        assert!(evidence::title_refetch_in_flight(id));
        assert!(evidence::complete_title_refetch(id, permit));
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 0);
        evidence::forget(id);

        // 补查仍未知：结束后仅排除词放行，且同场不再补查。
        let id = "title-exclude-missing";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧标题", None, Some("重播"));
        inject_title_fetch(&rec, vec![Ok(title_info("-", Some(100), true))]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 1);
        assert!(evidence::title_refetch_completed(id));
        assert!(!evidence::title_refetch_in_flight(id));
        let again = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(again, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 1);
        evidence::forget(id);

        // 普通网络失败：在播仍有效且无访问限制时可作为已结束，仅排除放行。
        let id = "title-exclude-network-fail";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧标题", None, Some("重播"));
        inject_title_fetch(
            &rec,
            vec![Err(crate::platform::PlatformError::Network(
                "timeout".into(),
            ))],
        );
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 1);
        assert!(evidence::title_refetch_completed(id));
        assert!(!evidence::title_refetch_in_flight(id));
        evidence::forget(id);

        // 限流/代理阻断：解除在途但不算已结束，不抢跑，恢复后由正常监控重判。
        for (id, err) in [
            (
                "title-exclude-throttled",
                crate::platform::PlatformError::Throttled { retry_after: 30 },
            ),
            (
                "title-exclude-proxy",
                crate::platform::PlatformError::Proxy(crate::proxy::Blocked {
                    code: "proxy_restricted".into(),
                }),
            ),
        ] {
            let rec = Arc::new(test_recorder(id));
            evidence::forget(id);
            let room = title_room(&rec, id, "旧标题", None, Some("重播"));
            inject_title_fetch(&rec, vec![Err(err)]);
            let resolution = rec
                .resolve_auto_start_title(
                    None,
                    &broker,
                    &room,
                    crate::monitor::room_epoch(id),
                    evidence::scene_generation(id),
                )
                .await;
            assert!(matches!(resolution, AutoTitleResolution::Waiting), "{id}");
            assert_eq!(title_fetch_calls(&rec), 1);
            assert!(!evidence::title_refetch_in_flight(id));
            assert!(!evidence::title_refetch_completed(id));
            assert!(
                !title_allows_missing(&room),
                "{id}: 访问阻断不得当作查空放行"
            );
            let again = rec
                .resolve_auto_start_title(
                    None,
                    &broker,
                    &room,
                    crate::monitor::room_epoch(id),
                    evidence::scene_generation(id),
                )
                .await;
            assert!(matches!(again, AutoTitleResolution::Waiting));
            assert_eq!(title_fetch_calls(&rec), 1, "{id}: 阻断后不得反复补查");
            // 限制解除后，新一轮正常在播观测（即使仍缺标题）才重新判断；
            // 仅排除且补查已消费，不再补查。
            let normal_live = live_info("", None);
            assert_eq!(
                evidence::observe(&room, &normal_live),
                evidence::Verdict::Live
            );
            assert!(evidence::title_refetch_completed(id));
            assert!(title_allows_missing(&room));
            let recovered = rec
                .resolve_auto_start_title(
                    None,
                    &broker,
                    &room,
                    crate::monitor::room_epoch(id),
                    evidence::scene_generation(id),
                )
                .await;
            assert!(matches!(recovered, AutoTitleResolution::Ready(None)));
            assert_eq!(title_fetch_calls(&rec), 1, "{id}: 恢复正常后不重复补查");
            evidence::forget(id);
        }
    }

    #[tokio::test]
    async fn explicit_empty_single_query_allows_only_exclude_without_extra_request() {
        let broker = StreamBroker::new();
        let id = "title-exclude-explicit-empty";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧标题", None, Some("重播"));
        let mut empty = live_info("", Some(100));
        crate::scene::mark_title_from_response(&mut empty.extra, true);
        crate::scene::mark_title_explicit_empty(&mut empty.extra, true);
        assert_eq!(
            evidence::observe(&room, &Arc::new(empty)),
            evidence::Verdict::Live
        );
        assert!(evidence::title_refetch_completed(id));
        assert!(!evidence::title_refetch_in_flight(id));
        assert!(title_allows_missing(&room));
        inject_title_fetch(&rec, vec![]);
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 0, "明确单查空不得再额外补查");
        assert_eq!(
            evidence::committed_title(id),
            None,
            "旧库标题不得成为本场可信标题"
        );
        evidence::forget(id);
    }

    #[tokio::test]
    async fn include_rule_waits_after_ordinary_failure_and_only_exclude_allows_after_rule_change() {
        let broker = StreamBroker::new();
        let id = "title-include-ordinary-fail";
        let rec = Arc::new(test_recorder(id));
        evidence::forget(id);
        let room = title_room(&rec, id, "旧标题", Some("决赛"), Some("重播"));
        inject_title_fetch(
            &rec,
            vec![Err(crate::platform::PlatformError::Network(
                "timeout".into(),
            ))],
        );
        let resolution = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(resolution, AutoTitleResolution::Waiting));
        assert!(evidence::title_refetch_completed(id));
        assert!(!title_allows_missing(&room));
        let second = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &room,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(second, AutoTitleResolution::Waiting));
        assert_eq!(title_fetch_calls(&rec), 1);

        // 保存规则改成仅排除后重读最新规则：已结束的补查可立即按缺失放行。
        rec.db
            .exec_batch_for_test(&format!(
                "UPDATE room SET title_include=NULL WHERE id='{id}';"
            ))
            .unwrap();
        let latest = rec.db.get_room(id).unwrap().unwrap();
        assert!(title_allows_missing(&latest));
        let third = rec
            .resolve_auto_start_title(
                None,
                &broker,
                &latest,
                crate::monitor::room_epoch(id),
                evidence::scene_generation(id),
            )
            .await;
        assert!(matches!(third, AutoTitleResolution::Ready(None)));
        assert_eq!(title_fetch_calls(&rec), 1);
        evidence::forget(id);
    }
}
