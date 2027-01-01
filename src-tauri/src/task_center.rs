//! 任务中心的聚合层：把「正在录制的一路」「后处理任务」「历史场次」拼成一条条 Run。
//!
//! 前端不直接面对三张互不相干的数据源（recorder 内存、jobs 内存/任务历史、record_session），
//! 这里统一成同一条链路：录制 → 收尾 → 后处理 → 入库。这样做的好处是任务页不需要知道
//! post::run 的 id 规则，也不会出现「录制在跑、转封装在跑，但页面只有两行互不相关的任务」。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use omnirec_ipc::{
    CredentialInfo, Incident, MediaKind, MonitorStatus, PlatformHealth, PlatformRoomState,
    RecordSession, RoomRecord, RunClipSpec, RunRoom, RunView, StageView, SystemHealth, TaskCenter,
    TaskSummary, TaskView,
};

use crate::db::Db;
use crate::error::AppError;
use crate::jobs::Jobs;
use crate::monitor::MonitorStatusMap;
use crate::recorder::Recorder;

/// 已有任务页的平台展示顺序；新增但未列出的已注册平台按注册表顺序附后。
const PLATFORM_ORDER: [&str; 5] = ["bilibili", "douyu", "douyin", "huya", "soop"];
const DAY_SECS: i64 = 24 * 60 * 60;

/// 本次快照的监控上下文：开关与当前间隔。读取失败时均保持未知，不伪装关闭。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MonitorContext {
    enabled: Option<bool>,
    interval_secs: Option<i64>,
}

impl MonitorContext {
    fn load(db: &Db) -> Self {
        match crate::settings::load_strict(db) {
            Ok(settings) => Self {
                enabled: Some(settings.monitor_interval_sec > 0),
                interval_secs: Some(i64::from(settings.monitor_interval_sec)),
            },
            Err(_) => Self {
                enabled: None,
                interval_secs: None,
            },
        }
    }
}

/// 正式平台只取适配器注册表，同时保持既有任务页顺序。
fn registered_platforms() -> Vec<String> {
    let mut ids = crate::platform::registered_ids();
    ids.sort_by_key(|id| {
        PLATFORM_ORDER
            .iter()
            .position(|known| known == id)
            .unwrap_or(PLATFORM_ORDER.len())
    });
    ids
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveConfirmation {
    ConfirmedLive,
    ConfirmedOffline,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug)]
struct RoomMonitorView {
    outcome: Option<&'static str>,
    live: LiveConfirmation,
    /// 房态未知时的原因；已确认直播/离线为 None。
    reason: Option<&'static str>,
    backoff: bool,
    checking: bool,
    next_check_in_secs: Option<i64>,
}

impl RoomMonitorView {
    fn live_state(self) -> &'static str {
        match self.live {
            LiveConfirmation::ConfirmedLive => "live",
            LiveConfirmation::ConfirmedOffline => "offline",
            LiveConfirmation::Unconfirmed => "unknown",
        }
    }
}

fn check_is_fresh(last_checked_at: Option<i64>, monitor: MonitorContext, now: i64) -> bool {
    if monitor.enabled != Some(true) {
        return false;
    }
    let Some(interval) = monitor.interval_secs.filter(|secs| *secs > 0) else {
        return false;
    };
    let Some(checked_at) = last_checked_at else {
        return false;
    };
    if checked_at > now {
        return false;
    }
    // 正常一次 Ok 后下一拍约在 interval + 最多 10% 抖动；额外留 5 秒调度/快照余量。
    let max_age = (interval.saturating_mul(11) / 10).saturating_add(5);
    now.saturating_sub(checked_at) <= max_age
}

/// 平台请求总超时 10 秒；仅在调度器确有在途检查时，把旧结果的新鲜窗口
/// 顺延一个受限请求余量。结算后（inflight=false）仍严格使用 check_is_fresh。
const INFLIGHT_REQUEST_GRACE_SECS: i64 = 10;

fn check_is_fresh_with_inflight(
    last_checked_at: Option<i64>,
    monitor: MonitorContext,
    now: i64,
    inflight: bool,
) -> bool {
    if check_is_fresh(last_checked_at, monitor, now) {
        return true;
    }
    if !inflight || monitor.enabled != Some(true) {
        return false;
    }
    let Some(interval) = monitor.interval_secs.filter(|secs| *secs > 0) else {
        return false;
    };
    let Some(checked_at) = last_checked_at else {
        return false;
    };
    if checked_at > now {
        return false;
    }
    let max_age = (interval.saturating_mul(11) / 10)
        .saturating_add(5)
        .saturating_add(INFLIGHT_REQUEST_GRACE_SECS);
    now.saturating_sub(checked_at) <= max_age
}

fn effective_monitor_outcome(
    status: Option<&MonitorStatus>,
    room_last_checked_at: Option<i64>,
    room_is_live: bool,
    monitor: MonitorContext,
    now: i64,
) -> Option<&'static str> {
    // 检测关闭或设置未知时不能沿用旧结果（包括失败/限流）；房态未知原因由调用方区分。
    if monitor.enabled != Some(true) {
        return None;
    }
    let status = status?;
    match status.last_outcome.as_deref()? {
        "ok" => {
            // 调度器可能因过期回包/身份不匹配返回 Discarded/Unknown；真正的 Ok 必须调度时间新鲜。
            // 缓存 is_live=true 还须核对房间表最近一次有效房态时间；持续已确认离线不写库，
            // 旧 DB 时间不能把健康离线误判成过期。
            let mut monitor = monitor;
            if let (Some(base), Some(plan)) = (monitor.interval_secs, status.planned_interval_secs)
            {
                if base > 0 {
                    monitor.interval_secs = Some(base.max(plan));
                }
            }
            let scheduler_fresh =
                check_is_fresh_with_inflight(status.last_checked_at, monitor, now, status.inflight);
            let room_fresh = !room_is_live
                || check_is_fresh_with_inflight(
                    room_last_checked_at,
                    monitor,
                    now,
                    status.inflight,
                );
            Some(if scheduler_fresh && room_fresh {
                "ok"
            } else {
                "stale"
            })
        }
        "throttled" => Some("throttled"),
        "failed" => Some("failed"),
        "retry" => Some("retry"),
        "paused" => Some("paused"),
        "unknown" => Some("unknown"),
        _ => Some("unknown"),
    }
}

fn room_monitor_view(
    room: &RoomRecord,
    status: Option<&MonitorStatus>,
    monitor: MonitorContext,
    now: i64,
) -> RoomMonitorView {
    let paused = room.monitor_paused;
    let outcome = if paused {
        None
    } else {
        effective_monitor_outcome(status, room.last_checked_at, room.is_live, monitor, now)
    };
    let live = if paused {
        LiveConfirmation::Unconfirmed
    } else {
        match outcome {
            Some("ok") if room.is_live => LiveConfirmation::ConfirmedLive,
            Some("ok") => LiveConfirmation::ConfirmedOffline,
            _ => LiveConfirmation::Unconfirmed,
        }
    };
    // 仅确认监控开启且房间未暂停时才沿用排期里的退避/检查中/下次检查；
    // 检测关闭/未知或暂停时去掉旧排期痕迹。
    let monitoring_active = !paused && monitor.enabled == Some(true);
    let backoff =
        monitoring_active && status.is_some_and(|status| status.backoff) && outcome != Some("ok");
    let checking = monitoring_active && status.is_some_and(|status| status.inflight);
    let next_check_in_secs = if monitoring_active {
        status
            .and_then(|status| (status.next_check_in_secs > 0).then_some(status.next_check_in_secs))
    } else {
        None
    };
    let reason = match live {
        LiveConfirmation::Unconfirmed => {
            Some(unknown_live_reason(paused, monitor.enabled, outcome))
        }
        _ => None,
    };
    RoomMonitorView {
        outcome,
        live,
        reason,
        backoff,
        checking,
        next_check_in_secs,
    }
}

/// 房态未知原因按「房间暂停 → 全局检测关闭 → 设置不可用 → 具体结果/首检」归类；
/// 消息里的网络暂停对应监控排期的 paused 结果。
fn unknown_live_reason(
    paused: bool,
    enabled: Option<bool>,
    outcome: Option<&'static str>,
) -> &'static str {
    if paused {
        return "paused";
    }
    match enabled {
        Some(false) => return "disabled",
        None => return "unavailable",
        Some(true) => {}
    }
    match outcome {
        Some("stale") => "stale",
        Some("throttled") => "throttled",
        Some("failed") => "failed",
        Some("retry") => "retry",
        Some("paused") => "network",
        Some("unknown") => "unknown",
        None => "pending",
        Some(_) => "unknown",
    }
}

fn monitor_outcome_rank(outcome: &str) -> u8 {
    match outcome {
        "ok" => 0,
        "stale" => 1,
        "unknown" => 2,
        "paused" => 3,
        "retry" => 4,
        "throttled" => 5,
        "failed" => 6,
        _ => 2,
    }
}

/// 聚合任务中心首屏。history 只影响历史场次与任务历史的读取量。
pub fn build(
    db: &Db,
    recorder: &Recorder,
    jobs: &Jobs,
    statuses: &MonitorStatusMap,
    ffmpeg_path: Option<&str>,
    history: usize,
) -> Result<TaskCenter, AppError> {
    let root = recorder.media_root();
    let media_root = root.as_path();
    let now = now_ts();
    let history = history.clamp(1, 1_000);
    let monitor = MonitorContext::load(db);
    let registered = registered_platforms();

    // 房间缓存：主列表只含未移除的房间；历史场次所属房间可能已经移除，需要按 id 补查。
    let mut room_cache: HashMap<String, RoomRecord> = db
        .list_rooms()?
        .into_iter()
        .map(|room| (room.id.clone(), room))
        .collect();

    let mut running_tasks = jobs.running_records();
    // 先完成数据库分页，再读取录制侧快照：试录会话建行/清理与 active 接管交错时，
    // 由下面的尝试会话关联与丢弃标记决定是否展示，避免快照分步读到两条。
    let page = {
        let active_before = recorder.active_session_ids();
        let active_ids: Vec<&str> = running_tasks
            .iter()
            .filter_map(|task| task.session_id.as_deref())
            .chain(active_before.iter().map(String::as_str))
            .collect();
        db.task_center_page_with_attention(history, &active_ids, now.saturating_sub(DAY_SECS))?
    };
    let recording_state = recorder.task_center_recording_state();
    let recordings = recording_state.recordings;
    let starting_attempts = recording_state.starting;
    let discarded_start_sessions = recording_state.discarded_start_sessions;
    let active_sessions: HashSet<&str> = recordings.iter().map(|r| r.session_id.as_str()).collect();
    // 开录在途尝试已登记/已清理的试录会话：仅隐藏未被 active 确认的精确会话 ID，
    // 不按房间号吞并同房旧场或独立收尾场次。
    let mut hidden_start_sessions: HashSet<String> = HashSet::new();
    for attempt in &starting_attempts {
        for session_id in &attempt.session_ids {
            if !active_sessions.contains(session_id.as_str()) {
                hidden_start_sessions.insert(session_id.clone());
            }
        }
    }
    for session_id in &discarded_start_sessions {
        if !active_sessions.contains(session_id.as_str()) {
            hidden_start_sessions.insert(session_id.clone());
        }
    }
    let pending_post_outputs: HashSet<String> = match db.pending_post_output_ids() {
        Ok(ids) => ids.into_iter().collect(),
        Err(err) => {
            tracing::warn!(%err, "读取待登记后处理成品失败，任务可恢复性暂按无回执判断");
            HashSet::new()
        }
    };
    let mut page = page;
    if !hidden_start_sessions.is_empty() {
        page.sessions
            .retain(|session| !hidden_start_sessions.contains(&session.id));
        page.tasks.retain(|task| {
            task.session_id
                .as_deref()
                .is_none_or(|id| !hidden_start_sessions.contains(id))
        });
        page.attention_sessions
            .retain(|session| !hidden_start_sessions.contains(&session.id));
        page.attention_tasks.retain(|task| {
            task.session_id
                .as_deref()
                .is_none_or(|id| !hidden_start_sessions.contains(id))
        });
        running_tasks.retain(|task| {
            task.session_id
                .as_deref()
                .is_none_or(|id| !hidden_start_sessions.contains(id))
        });
    }
    let normal_sessions = page.sessions;
    let mut history_tasks = page.tasks;
    let attention_sessions = page.attention_sessions;
    let attention_tasks = page.attention_tasks;
    let normal_group_keys: HashSet<String> =
        normal_sessions.iter().map(session_group_key).collect();
    let normal_task_ids: HashSet<String> =
        history_tasks.iter().map(|task| task.id.clone()).collect();
    let attention_group_keys: HashSet<String> = attention_sessions
        .iter()
        .map(session_group_key)
        .filter(|key| !normal_group_keys.contains(key))
        .collect();
    let attention_task_ids: HashSet<String> = attention_tasks
        .iter()
        .filter(|task| !normal_task_ids.contains(&task.id))
        .map(|task| task.id.clone())
        .collect();
    let mut sessions = normal_sessions;
    sessions.extend(attention_sessions);
    let mut seen_task_ids: HashSet<String> = history_tasks.iter().map(|t| t.id.clone()).collect();
    for task in attention_tasks {
        if seen_task_ids.insert(task.id.clone()) {
            history_tasks.push(task);
        }
    }
    let finished_ids: HashSet<&str> = history_tasks.iter().map(|task| task.id.as_str()).collect();
    running_tasks.retain(|task| !finished_ids.contains(task.id.as_str()));
    for task in running_tasks.iter_mut().chain(&mut history_tasks) {
        crate::i18n::localize_task_message(&mut task.message);
    }
    let startup_recovery_running = running_tasks
        .iter()
        .any(|task| is_finalize(task) && task.state == "running" && task.session_id.is_none());
    let mut session_cache: HashMap<&str, &RecordSession> = HashMap::new();
    // 分割录制的一场直播会写成多条 record_session；任务中心必须按 group_id
    // 聚成一条 Run，否则三个片段会出现三张卡、三个「最近完成」。
    let mut group_cache: HashMap<String, Vec<RecordSession>> = HashMap::new();
    for session in &sessions {
        session_cache.insert(session.id.as_str(), session);
        group_cache
            .entry(session_group_key(session))
            .or_default()
            .push(session.clone());
    }

    // 只有没有真实采集快照的 recording 行才需要区分「仍可能写入」与「采集已安全关闭、
    // 只是收尾登记失败」。按行按需查询，正常录制不增加每秒查询；查询失败时保留旧保护。
    let mut capture_closed: HashMap<String, i64> = HashMap::new();
    for session in &sessions {
        if session.status == "recording" && !active_sessions.contains(session.id.as_str()) {
            if let Some(ts) = db.capture_closed_at(&session.id)? {
                capture_closed.insert(session.id.clone(), ts);
            }
        }
    }

    let credentials_result = crate::account::list(db);
    let accounts_unknown = credentials_result.is_err();
    if accounts_unknown {
        tracing::warn!("读取账号列表失败，平台登录态标记为未知");
    }
    let credentials = credentials_result.unwrap_or_default();
    let manifest_groups = db.split_manifest_groups().unwrap_or_default();
    let mut manifest_ready_cache: HashMap<String, bool> = HashMap::new();

    let mut drafts: HashMap<String, RunDraft> = HashMap::new();

    // 1. 正在录制 / 开录中的房间先建 Run。开录中还没有 session，用 room id 做临时键。
    for recording in &recordings {
        let room = room_of(db, &mut room_cache, &recording.room_id);
        let group_key = session_cache
            .get(recording.session_id.as_str())
            .copied()
            .map(session_group_key)
            .unwrap_or_else(|| recording.session_id.clone());
        let key = format!("session:{group_key}");
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        draft.room = room;
        draft.session = session_cache
            .get(recording.session_id.as_str())
            .copied()
            .cloned();
        draft.sessions = group_cache.get(&group_key).cloned().unwrap_or_default();
        draft.live_session_id = Some(recording.session_id.clone());
        draft.capture_closed =
            closed_capture_members(&draft.sessions, &active_sessions, &capture_closed);
        draft.finalize_manifest_ready =
            manifest_ready_for_group(&manifest_groups, &mut manifest_ready_cache, &group_key);
        let title = draft
            .room
            .as_ref()
            .map(|room| room.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| recording.room_id.clone());
        draft.record_task = Some(TaskView {
            id: format!("record:{}", recording.session_id),
            kind: "record".into(),
            title,
            detail: Some(recording.quality.clone()),
            state: "running".into(),
            stage: Some("recording".into()),
            percent: 0,
            message: None,
            session_id: Some(recording.session_id.clone()),
            room_id: Some(recording.room_id.clone()),
            started_at: recording.started_at,
            finished_at: None,
            clip_index: None,
            clip_count: 0,
            queue: "record".into(),
            queued_at: None,
            post_retry_eligible: None,
        });
        draft.started_at = recording.started_at;
        // 在录时长与监控行共用同一份有效媒体进度：等待/断流时它保持冻结，不随墙钟增长。
        draft.live_duration_ms = Some(recording.media_duration_ms);
        draft.live_quality = Some(recording.quality.clone());
        draft.live_video_width = recording.video_width;
        draft.live_video_height = recording.video_height;
    }

    for attempt in &starting_attempts {
        // 同一尝试的会话已被 recorder 正式接管：由 active 的 session Run 展示，不再另立占位。
        if attempt
            .session_ids
            .iter()
            .any(|session_id| active_sessions.contains(session_id.as_str()))
        {
            continue;
        }
        let room_id = &attempt.room_id;
        let room = room_of(db, &mut room_cache, room_id);
        let key = format!("starting:{room_id}");
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        draft.room = room;
        let title = draft
            .room
            .as_ref()
            .map(|room| room.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| room_id.clone());
        draft.record_task = Some(TaskView {
            id: format!("record:starting:{room_id}"),
            kind: "record".into(),
            title,
            detail: None,
            state: "running".into(),
            stage: Some("starting".into()),
            percent: 0,
            message: None,
            session_id: None,
            room_id: Some(room_id.clone()),
            started_at: now,
            finished_at: None,
            clip_index: None,
            clip_count: 0,
            queue: "record".into(),
            queued_at: None,
            post_retry_eligible: None,
        });
        draft.started_at = now;
    }

    // 2. 所有处于 recording 的 session 都要有 Run：录制进程刚退出、正在收尾时
    //    recorder 的 active 已经摘掉，但 session 仍然是 recording，不能让它从页面消失。
    let mut seen_groups: HashSet<String> = HashSet::new();
    for session in &sessions {
        if session.status != "recording" {
            continue;
        }
        let group_key = session_group_key(session);
        if !seen_groups.insert(group_key.clone()) {
            continue;
        }
        let members = group_cache.get(&group_key).cloned().unwrap_or_default();
        let key = format!("session:{group_key}");
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        draft.room = room_of(db, &mut room_cache, &session.room_id);
        // 真实采集快照已经确定了这一组的当前会话，不能被同秒开始的旧收尾行或 DB 随机 id 顺序覆盖。
        if draft.live_session_id.is_none() {
            draft.session = pick_primary_recording_session(&members, &capture_closed);
        } else if draft.session.is_none() {
            draft.session = draft
                .live_session_id
                .as_deref()
                .and_then(|id| members.iter().find(|member| member.id == id))
                .cloned();
        }
        draft.sessions = members;
        draft.capture_closed =
            closed_capture_members(&draft.sessions, &active_sessions, &capture_closed);
        draft.finalize_manifest_ready =
            manifest_ready_for_group(&manifest_groups, &mut manifest_ready_cache, &group_key);
        draft.started_at = draft
            .sessions
            .iter()
            .map(|member| member.started_at)
            .min()
            .unwrap_or(session.started_at);
    }

    // 3. 历史场次：按场（group）倒序取满 history 条。最新的失败/中断也在这批里。
    let mut seen_history_groups: HashSet<String> = HashSet::new();
    for session in &sessions {
        if session.status == "recording" {
            continue;
        }
        let group_key = session_group_key(session);
        if !seen_history_groups.insert(group_key.clone()) {
            continue;
        }
        let members = group_cache.get(&group_key).cloned().unwrap_or_default();
        if members.iter().any(|member| member.status == "recording") {
            continue;
        }
        let key = format!("session:{group_key}");
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        if attention_group_keys.contains(&group_key) {
            draft.attention_only = true;
        }
        let representative = group_representative(&members).unwrap_or_else(|| session.clone());
        draft.registered_stopped_group = page.registered_stopped_groups.contains(&group_key);
        draft.load_group(
            db,
            &mut room_cache,
            &representative,
            members,
            manifest_ready_for_group(&manifest_groups, &mut manifest_ready_cache, &group_key),
        );
    }

    // 4. 挂任务：转封装、重试和已登记的合并任务归到对应 Run。未登记的合并与独立导出
    //    各自成一条独立 Run。finalize 不是独立任务，只用于把阶段推进到「收尾」。
    for task in running_tasks.iter().chain(&history_tasks) {
        let is_finalize = is_finalize(task);
        let session_key = task.session_id.as_deref().and_then(|id| {
            let group_key = session_cache
                .get(id)
                .copied()
                .map(session_group_key)
                .unwrap_or_else(|| id.to_string());
            let key = format!("session:{group_key}");
            drafts.contains_key(&key).then_some(key)
        });

        if is_finalize {
            if let Some(key) = session_key {
                if let Some(draft) = drafts.get_mut(&key) {
                    // 同一 session 可能留下多条收尾记录（崩溃恢复、手动重试），
                    // 状态由最新一条决定，见 finish_run。
                    draft.attention_only |= attention_task_ids.contains(&task.id);
                    draft.finalize_tasks.push(task_view(task));
                }
            }
            continue;
        }

        if let Some(key) = session_key {
            let draft = drafts.get_mut(&key).expect("session run 已存在");
            draft.attention_only |= attention_task_ids.contains(&task.id);
            draft.tasks.push(task_view(task));
            continue;
        }

        // 没有 session 的运行任务：合并、单独导出弹幕，或历史被清理过的手动任务。
        let key = format!("task:{}", task.id);
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        if attention_task_ids.contains(&task.id) {
            draft.attention_only = true;
        }
        if task.kind == "merge" {
            let stage = match task.stage.as_deref() {
                Some(s @ ("preparing" | "converting" | "validating" | "committing"))
                    if task.state == "running" =>
                {
                    s
                }
                _ => "merging",
            };
            draft.standalone_stage = Some(stage.into());
        } else if task.kind == "danmaku" {
            draft.standalone_stage = Some("exporting".into());
        } else {
            draft.standalone_stage = Some("postprocessing".into());
        }
        if draft.room.is_none() {
            if let Some(room_id) = task.room_id.as_deref() {
                draft.room = room_of(db, &mut room_cache, room_id);
            }
        }
        if task.state == "running" || task.state == "queued" {
            draft.started_at = task.started_at;
        } else {
            draft.ended_at = task.finished_at;
            draft.started_at = task.started_at;
        }
        draft.tasks.push(task_view(task));
    }
    if startup_recovery_running {
        for draft in drafts.values_mut() {
            draft.retry_blocked = true;
        }
    }

    // 5. 把 RunDraft 变成前端契约。任务列表按「录制 → 片段序号 → 开始时间」排，
    //    详情里就不会先看到第二段再看到第一段。
    for draft in drafts.values_mut() {
        draft.pending_post_outputs = pending_post_outputs.clone();
    }
    let mut running = Vec::new();
    let mut history_with_sort: Vec<(RunView, CaptureSort)> = Vec::new();
    let mut queued = Vec::new();
    let mut queued_runs = 0i64;
    let mut normal_runs: Vec<(RunView, CaptureSort)> = Vec::new();
    let mut attention_candidates: Vec<(RunView, CaptureSort)> = Vec::new();
    for draft in drafts.into_values() {
        let sort = draft.capture_sort(now);
        let attention_only = draft.attention_only;
        let run = finish_run(draft, now);
        if attention_only {
            attention_candidates.push((run, sort));
        } else {
            normal_runs.push((run, sort));
        }
    }

    // 同秒开始时由真实采集/采集结束顺序决定先后，不能落回 HashMap 或随机 UUID 顺序。
    normal_runs.sort_by(|(a, sa), (b, sb)| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| sb.live.cmp(&sa.live))
            .then_with(|| sb.ended_at.cmp(&sa.ended_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    // 时间线不再随首屏一次性读取：1000 场历史会把 task_event 全部拉进内存，
    // 还会让一个超长任务挤掉其它 Run 的事件。详情抽屉打开时用
    // task_run_events 只读当前 Run，首屏只保留状态与四段链路。

    for (run, sort) in normal_runs {
        if matches!(
            run.state.as_str(),
            "recording" | "finalizing" | "running" | "queued"
        ) {
            if run.state == "queued" {
                queued_runs += 1;
            }
            for task in &run.tasks {
                if task.state == "queued" {
                    queued.push(task.clone());
                }
            }
            running.push(run);
        } else {
            history_with_sort.push((run, sort));
        }
    }
    queued.sort_by_key(|task| task.queued_at.unwrap_or(task.started_at));

    let platforms = build_platforms(
        &room_cache,
        &sessions,
        &recordings,
        statuses,
        &credentials,
        accounts_unknown,
        &registered,
        monitor,
        now,
    );

    // 历史名额要优先给真实录像场次，不能被没有 session 的合并/导出任务挤掉。
    // 同时先截断再算异常，避免「需要处理」引用一个列表里已经不存在的 Run。
    history_with_sort.sort_by(|(a, sa), (b, sb)| {
        b.ended_at
            .unwrap_or(b.started_at)
            .cmp(&a.ended_at.unwrap_or(a.started_at))
            .then_with(|| sb.ended_at.cmp(&sa.ended_at))
            .then_with(|| sb.started_at.cmp(&sa.started_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut history_runs: Vec<RunView> =
        history_with_sort.into_iter().map(|(run, _)| run).collect();
    let closed_group_count = history_runs
        .iter()
        .filter(|run| run.id.starts_with("session:"))
        .count();
    let standalone_count = history_runs.len() - closed_group_count;
    let available_history = closed_group_count + standalone_count;
    let (kept_sessions, dropped_history_runs) =
        cap_history_runs_collect(&mut history_runs, history);

    // 额外近 24 小时失败/待处理场次：包含正常页被截断的候选与分页外补充查询的候选，
    // 排除已恢复（状态不再失败/待处理）和不属于近 24 小时的场次。
    let history_ids: HashSet<String> = history_runs.iter().map(|run| run.id.clone()).collect();
    let mut extra_runs = dropped_history_runs;
    attention_candidates.sort_by(|(a, sa), (b, sb)| {
        b.ended_at
            .unwrap_or(b.started_at)
            .cmp(&a.ended_at.unwrap_or(a.started_at))
            .then_with(|| sb.ended_at.cmp(&sa.ended_at))
            .then_with(|| sb.started_at.cmp(&sa.started_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    extra_runs.extend(attention_candidates.into_iter().map(|(run, _)| run));
    extra_runs.sort_by(|a, b| {
        b.ended_at
            .unwrap_or(b.started_at)
            .cmp(&a.ended_at.unwrap_or(a.started_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut seen_attention = HashSet::new();
    let attention_runs: Vec<RunView> = extra_runs
        .into_iter()
        .filter(|run| {
            !history_ids.contains(&run.id)
                && seen_attention.insert(run.id.clone())
                && run_needs_attention(run, now)
        })
        .collect();
    let failed_24h = history_runs
        .iter()
        .chain(&attention_runs)
        .filter(|run| run.failed_recently)
        .count() as i64;

    let kept_groups: HashSet<&str> = history_runs
        .iter()
        .filter_map(|run| run.id.strip_prefix("session:"))
        .collect();
    let attention_groups: HashSet<String> = attention_runs
        .iter()
        .filter_map(|run| run.id.strip_prefix("session:").map(str::to_string))
        .collect();
    // 异常生成需要组内全部成员：空片段门禁、跨 24h 选择与同组去重都不能只看代表片段。
    let incident_groups: HashSet<&str> = kept_groups
        .iter()
        .copied()
        .chain(attention_groups.iter().map(String::as_str))
        .collect();
    let incident_sessions: Vec<RecordSession> = sessions
        .iter()
        .filter(|session| incident_groups.contains(session_group_key(session).as_str()))
        .cloned()
        .collect();
    let disk_free = crate::disk::free_bytes(media_root);
    let incidents = build_incidents_for_runs(
        history_runs.iter().chain(attention_runs.iter()),
        &incident_sessions,
        &room_cache,
        statuses,
        &credentials,
        ffmpeg_path,
        media_root,
        disk_free,
        now,
        monitor,
        &registered,
    );

    let system = SystemHealth {
        ffmpeg_ok: ffmpeg_path.is_some(),
        disk_free_bytes: disk_free.map(|free| free.min(i64::MAX as u64) as i64),
        disk_low: disk_free.is_some_and(|free| free < 1024 * 1024 * 1024),
        media_root: media_root.display().to_string(),
    };

    let history_has_more = history_has_more(
        available_history,
        history_runs.len(),
        closed_group_count,
        kept_sessions,
    );

    let summary = TaskSummary {
        rooms: platforms.iter().map(|platform| platform.rooms).sum(),
        live: platforms.iter().map(|platform| platform.live).sum(),
        // 与监控页按有活动快照的房间计数。启动中的 Run 仍在进行中列表里。
        recording: platforms.iter().map(|platform| platform.recording).sum(),
        // 与页面的「排队」筛选一致：按 Run 计数，而不是按片段任务计数。
        queued: queued_runs,
        running: running.len() as i64,
        failed: failed_24h,
        incidents: incidents.len() as i64,
    };

    Ok(TaskCenter {
        generated_at: now,
        summary,
        platforms,
        system,
        running,
        queued,
        history: history_runs,
        attention_runs,
        // 不能只比较 session 数：合并/孤立任务被截断时同样要显示“加载更多”。
        history_has_more,
        incidents,
    })
}

/// 同一轮快照内同一分组只读一次收尾清单文件，避免活跃录制/历史重复读盘。
fn manifest_ready_for_group(
    manifest_groups: &HashMap<String, String>,
    cache: &mut HashMap<String, bool>,
    group_key: &str,
) -> bool {
    if let Some(ready) = cache.get(group_key) {
        return *ready;
    }
    let ready = manifest_groups
        .get(group_key)
        .is_some_and(|path| crate::recorder::split_manifest_needs_recovery(Path::new(path)));
    cache.insert(group_key.to_string(), ready);
    ready
}

/// 一条 Run 的中间形态；所有数据源先往这里塞，最后统一算状态。
struct RunDraft {
    id: String,
    room: Option<RoomRecord>,
    session: Option<RecordSession>,
    /// 同一场直播的所有片段；普通录制只有一条。
    sessions: Vec<RecordSession>,
    record_task: Option<TaskView>,
    tasks: Vec<TaskView>,
    /// 收尾任务单独收集：它们不参与后处理成功/失败的聚合，但要在详情里可见、可重试。
    finalize_tasks: Vec<TaskView>,
    standalone_stage: Option<String>,
    finalizing: bool,
    finalize_finished: bool,
    finalize_failed: bool,
    finalize_message: Option<String>,
    /// 这一组是否还有可恢复的收尾清单；没有清单时不能给出点了只会报错的重试入口。
    finalize_manifest_ready: bool,
    /// `Some(ms)` 表示该组有活动录制快照，值为有效媒体进度（尚未写入时内层为 None 即 0）；
    /// `None` 表示没有活动快照（例如收尾中或崩溃遗留的 recording 行）。
    live_duration_ms: Option<Option<i64>>,
    /// 活动录制的最新实际画质与显示宽高；优先于尚未刷新的数据库行。
    live_quality: Option<String>,
    live_video_width: Option<u32>,
    live_video_height: Option<u32>,
    /// 真实正在采集的会话（来自 recorder.active_all），优先于同组旧段的收尾状态。
    live_session_id: Option<String>,
    /// 该组内已经写入 capture_closed_at 的 recording 行：采集已安全结束，只差收尾登记。
    capture_closed: HashMap<String, i64>,
    /// 启动恢复正在运行期间不提供并发的手动「重试收尾」。
    retry_blocked: bool,
    /// 仅由分页外近 24 小时失败/中断候选补充出的场次，不进入普通 history 分页。
    attention_only: bool,
    /// 本轮快照中已登记待发布后处理输出的 session；来自一次批量查询，不按片段查库。
    pending_post_outputs: HashSet<String>,
    /// 本页同一数据库快照已核验全组非空片段保留的主文件。
    registered_stopped_group: bool,
    started_at: i64,
    ended_at: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
struct CaptureSort {
    started_at: i64,
    ended_at: i64,
    live: bool,
}

fn closed_capture_members(
    members: &[RecordSession],
    active_sessions: &HashSet<&str>,
    capture_closed: &HashMap<String, i64>,
) -> HashMap<String, i64> {
    members
        .iter()
        .filter(|member| {
            member.status == "recording"
                && !active_sessions.contains(member.id.as_str())
                && capture_closed.contains_key(&member.id)
        })
        .map(|member| (member.id.clone(), capture_closed[&member.id]))
        .collect()
}

/// 一组内没有真实采集快照时选代表行：优先仍可能写入的旧格式未关闭行，其次按真实采集时间选
/// 待恢复的已关闭行，不依赖同秒开始时随机生成的 id。
fn pick_primary_recording_session(
    members: &[RecordSession],
    capture_closed: &HashMap<String, i64>,
) -> Option<RecordSession> {
    let recorders: Vec<&RecordSession> = members
        .iter()
        .filter(|member| member.status == "recording")
        .collect();
    let open: Vec<&RecordSession> = recorders
        .iter()
        .copied()
        .filter(|member| !capture_closed.contains_key(&member.id))
        .collect();
    let pool = if open.is_empty() { recorders } else { open };
    pool.into_iter()
        .max_by(|a, b| {
            let key = |m: &RecordSession| {
                let closed = capture_closed.get(&m.id).copied();
                (
                    m.started_at,
                    m.ended_at.or(closed).unwrap_or(i64::MIN),
                    m.clip_index,
                    !capture_closed.contains_key(&m.id),
                )
            };
            key(a).cmp(&key(b))
        })
        .cloned()
        .or_else(|| {
            members
                .iter()
                .filter(|member| member.status == "recording")
                .max_by_key(|member| {
                    (
                        member.started_at,
                        member.ended_at.unwrap_or(i64::MIN),
                        member.clip_index,
                    )
                })
                .cloned()
        })
}

impl RunDraft {
    fn load_group(
        &mut self,
        db: &Db,
        rooms: &mut HashMap<String, RoomRecord>,
        representative: &RecordSession,
        members: Vec<RecordSession>,
        finalize_manifest_ready: bool,
    ) {
        self.room = room_of(db, rooms, &representative.room_id);
        self.finalize_manifest_ready = finalize_manifest_ready;
        self.started_at = members
            .iter()
            .map(|member| member.started_at)
            .min()
            .unwrap_or(representative.started_at);
        self.ended_at = members.iter().filter_map(|member| member.ended_at).max();
        self.session = Some(representative.clone());
        self.sessions = members;
    }

    fn new(id: String) -> Self {
        Self {
            id,
            room: None,
            session: None,
            sessions: Vec::new(),
            record_task: None,
            tasks: Vec::new(),
            finalize_tasks: Vec::new(),
            standalone_stage: None,
            finalizing: false,
            finalize_finished: false,
            finalize_failed: false,
            finalize_message: None,
            finalize_manifest_ready: false,
            live_duration_ms: None,
            live_quality: None,
            live_video_width: None,
            live_video_height: None,
            live_session_id: None,
            capture_closed: HashMap::new(),
            retry_blocked: false,
            attention_only: false,
            pending_post_outputs: HashSet::new(),
            registered_stopped_group: false,
            started_at: 0,
            ended_at: None,
        }
    }

    fn capture_sort(&self, now: i64) -> CaptureSort {
        let members = if self.sessions.is_empty() {
            self.session.as_slice()
        } else {
            &self.sessions
        };
        let live = self.live_session_id.is_some()
            || self
                .record_task
                .as_ref()
                .is_some_and(|task| is_active(task) && task.stage.as_deref() != Some("starting"));
        let mut ended_at = self.ended_at.unwrap_or(0);
        for member in members {
            if member.status == "recording" {
                if Some(member.id.as_str()) == self.live_session_id.as_deref() {
                    ended_at = ended_at.max(now);
                } else if let Some(closed) = self.capture_closed.get(&member.id) {
                    ended_at = ended_at.max(*closed);
                } else if !live {
                    ended_at = ended_at.max(member.ended_at.unwrap_or(i64::MIN));
                }
            } else {
                ended_at = ended_at.max(member.ended_at.unwrap_or(member.started_at));
            }
        }
        if let Some(closed) = self.capture_closed.values().copied().max() {
            ended_at = ended_at.max(closed);
        }
        CaptureSort {
            started_at: self.started_at,
            ended_at,
            live,
        }
    }
}

/// 与 `commands::post_retry` 的实际门禁保持一致：只按目标 session 的库内事实判断，
/// 不在轮询时逐段 stat 源文件；点击重试时命令仍会校验路径存在性与媒体锁。
fn post_retry_eligible(session: &RecordSession, pending_output: bool) -> bool {
    if session.status == "recording" {
        return false;
    }
    let source = session
        .source_path
        .as_deref()
        .or(session.file_path.as_deref())
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let Some(source) = source else {
        return false;
    };
    if !Path::new(source).is_absolute() {
        return false;
    }
    if pending_output {
        // 已登记待发布输出可凭回执恢复，即使源文件已缺失/尺寸未回写。
        return true;
    }
    if session.source_deleted && session.source_path.is_some() {
        // 独立源封装已由应用移入回收站，post_retry 会因源文件缺失失败。
        return false;
    }
    if !matches!(session.post_state.as_str(), "failed" | "cancelled") {
        return false;
    }
    session.reason.as_deref() != Some("empty") && session.file_size > 0
}

/// 任务中心的确认快照。媒体库按片段直接操作，不依赖任务历史。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostRetryTarget {
    run_id: String,
    task_id: String,
    task_kind: String,
    clip_index: Option<u32>,
    clip_count: u32,
}

impl PostRetryTarget {
    /// 在媒体写锁内按同一聚合规则重建当前场次，拒绝确认期间的换片、顺延或新尝试。
    pub(crate) fn verify(&self, db: &Db, session: &RecordSession) -> Result<(), AppError> {
        let stale = || {
            AppError::User(
                crate::i18n::text(
                    "任务状态已变化，请刷新任务中心后重试",
                    "The task has changed. Refresh the task center and try again.",
                )
                .into(),
            )
        };
        let group = session_group_key(session);
        if self.run_id != format!("session:{group}") {
            return Err(stale());
        }
        let mut draft = RunDraft::new(self.run_id.clone());
        draft.sessions = db.group_sessions(&group)?;
        for task in db.group_task_records(&group)? {
            if matches!(task.state.as_str(), "running" | "queued") {
                return Err(stale());
            }
            if !is_finalize(&task) {
                draft.tasks.push(task_view(&task));
            }
        }
        if db.has_pending_post_output(&session.id)? {
            draft.pending_post_outputs.insert(session.id.clone());
        }
        let run = finish_run(draft, now_ts());
        if run.state == "recording"
            || !run.tasks.iter().any(|task| {
                task.id == self.task_id
                    && task.kind == self.task_kind
                    && task.session_id.as_deref() == Some(session.id.as_str())
                    && task.clip_index == self.clip_index
                    && task.clip_count == self.clip_count
                    && matches!(task.state.as_str(), "failed" | "interrupted")
                    && task.post_retry_eligible == Some(true)
            })
        {
            return Err(stale());
        }
        Ok(())
    }
}

fn closed_capture_pending_message(manifest_ready: bool) -> String {
    if manifest_ready {
        crate::i18n::text(
            "待恢复：采集已安全停止，收尾尚未登记，请重试收尾",
            "Pending recovery: capture stopped safely, but finalization was not registered. Retry finalization.",
        )
        .to_string()
    } else {
        crate::i18n::text(
            "待恢复：采集已安全停止，收尾尚未登记，请检查收尾清单",
            "Pending recovery: capture stopped safely, but finalization was not registered. Check the finalize manifest.",
        )
        .to_string()
    }
}

fn group_clip_number(member: &RecordSession) -> u32 {
    u32::try_from(member.clip_index.max(0).saturating_add(1)).unwrap_or(u32::MAX)
}

/// 自动任务 ID 记录取消域和局部序号。不能只解析尾部数字，否则未知格式也会
/// 被当作可取源的旧分片任务。
fn auto_post_id(id: &str) -> Option<(&str, u32)> {
    let mut parts = id.strip_prefix("auto:")?.split(':');
    let head = parts.next().filter(|id| !id.is_empty())?;
    let index = match parts.next()? {
        "manifest" => {
            parts.next().filter(|id| !id.is_empty())?;
            parts.next()?
        }
        index => index,
    };
    let local = index.parse::<u32>().ok()?;
    (parts.next().is_none() && local.to_string() == index).then_some((head, local))
}

/// 新历史已在登记时绑定片段 ID。旧历史共享头会话，要在按尝试去重之前还原。
/// 组内序号可以稀疏，也会被更早采集的延迟分片顺延，不能按数组下标取下一行。
fn resolve_auto_post_owners(
    tasks: &mut [TaskView],
    by_id: &HashMap<&str, &RecordSession>,
    by_number: &HashMap<u32, Option<&RecordSession>>,
) {
    let heads: BTreeSet<_> = tasks
        .iter()
        .filter_map(|task| auto_post_id(&task.id))
        .filter_map(|(head, _)| by_id.get(head).map(|member| group_clip_number(member)))
        .collect();
    for task in tasks {
        if !matches!(task.kind.as_str(), "post" | "remux")
            || !task.id.starts_with("auto:")
            || matches!(task.state.as_str(), "running" | "queued")
        {
            continue;
        }
        let Some(owner) = task
            .session_id
            .as_deref()
            .and_then(|id| by_id.get(id).copied())
        else {
            continue;
        };
        let target = auto_post_id(&task.id).and_then(|(head, local)| {
            // 局部序号 0 就是头段。非头段登记后已有独立 ID，不再叠加局部偏移。
            if local == 0 || head != owner.id {
                return Some(owner);
            }
            let first = group_clip_number(owner);
            if by_number.get(&first)?.is_none() {
                return None;
            }
            let number = first.checked_add(local)?;
            let candidate = by_number.get(&number).copied().flatten();
            // 老库也有以组内序号命名、没有任何媒体路径的独立记录。仅保留其
            // 原会话下的诊断和时间，不会得到可重试资格。
            if candidate.is_none()
                && owner.clip_index == i64::from(local)
                && owner.source_path.is_none()
                && owner.file_path.is_none()
            {
                return Some(owner);
            }
            let candidate = candidate?;
            if candidate.room_id != owner.room_id
                || candidate.status == "recording"
                || heads.range(first + 1..=number).next().is_some()
            {
                return None;
            }
            // 旧 Jobs 标题是输入文件名。候选文件不符时不能把缺片错绑给后来的
            // 升档会话。没有路径的行仅用于历史展示，不能作为重试源。
            if let Some(source) = candidate
                .source_path
                .as_deref()
                .or(candidate.file_path.as_deref())
            {
                if Path::new(source).file_name()?.to_string_lossy() != task.title {
                    return None;
                }
            }
            Some(candidate)
        });
        task.session_id = target.map(|member| member.id.clone());
        task.clip_index = target.map(group_clip_number);
    }
}

fn finish_run(mut draft: RunDraft, now: i64) -> RunView {
    let latest_task_finished = draft
        .tasks
        .iter()
        .chain(&draft.finalize_tasks)
        .filter_map(|task| task.finished_at)
        .max();
    let group_members = if draft.sessions.is_empty() {
        draft.session.as_slice()
    } else {
        &draft.sessions
    };
    let live_session_id = draft.live_session_id.clone();
    let capture_closed = draft.capture_closed.clone();
    let live_capture = live_session_id.is_some()
        || draft
            .record_task
            .as_ref()
            .is_some_and(|task| is_active(task) && task.stage.as_deref() != Some("starting"));
    let live_member_id = if live_capture {
        live_session_id
            .clone()
            .or_else(|| draft.session.as_ref().map(|session| session.id.clone()))
    } else {
        None
    };
    let is_closed_member =
        |id: &str| capture_closed.contains_key(id) && live_member_id.as_deref() != Some(id);

    let sessions_by_id: HashMap<&str, &RecordSession> = group_members
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect();
    let mut by_number = HashMap::new();
    for member in group_members {
        by_number
            .entry(group_clip_number(member))
            .and_modify(|slot| *slot = None)
            .or_insert(Some(member));
    }
    resolve_auto_post_owners(&mut draft.tasks, &sessions_by_id, &by_number);

    // 后处理重试成功后，session.post_state 会回到 done；烧录是独立派生任务，
    // 成功后只回到 burn_state=done。两类旧失败任务分别按各自状态清理，不能互相遮挡。
    let post_done: HashSet<&str> = group_members
        .iter()
        .filter(|session| session.post_state == "done")
        .map(|session| session.id.as_str())
        .collect();
    let burn_done: HashSet<&str> = group_members
        .iter()
        .filter(|session| session.burn_state == "done")
        .map(|session| session.id.as_str())
        .collect();
    let all_members_post_done = !group_members.is_empty() && post_done.len() == group_members.len();
    let all_members_burn_done = !group_members.is_empty() && burn_done.len() == group_members.len();
    // A fresh attempt owns the current result per clip. Keep the audit events and
    // successful outputs, but do not count superseded errors against the run.
    fn attempt_kind(kind: &str) -> &str {
        match kind {
            "post" | "remux" => "post",
            other => other,
        }
    }
    let mut attempts: Vec<_> = draft
        .tasks
        .iter()
        .filter(|task| {
            task.session_id.is_some()
                // 在途尾片仍以头会话取消，不能以这个临时归属覆盖头片的结果。
                && !(matches!(task.state.as_str(), "running" | "queued")
                    && auto_post_id(&task.id).is_some_and(|(_, local)| local > 0))
                && matches!(task.kind.as_str(), "post" | "remux" | "danmaku" | "burn")
        })
        .collect();
    attempts.sort_by_key(|task| {
        std::cmp::Reverse((
            task.started_at,
            is_active(task),
            task.finished_at.unwrap_or(0),
        ))
    });
    let mut newest_by_key: HashMap<(String, String), String> = HashMap::new();
    let mut superseded = HashSet::new();
    let mut superseded_done = HashSet::new();
    for task in attempts {
        let key = (
            task.session_id.clone().unwrap_or_default(),
            attempt_kind(&task.kind).to_string(),
        );
        if let Some(newest) = newest_by_key.get(&key) {
            if matches!(task.state.as_str(), "failed" | "interrupted" | "cancelled") {
                superseded.insert(task.id.clone());
            } else if task.state == "done"
                && matches!(newest.as_str(), "failed" | "interrupted" | "cancelled")
            {
                // 保留旧 done 作为审计记录，但计算 Run 状态时不能让它把
                // 最新一次失败稀释成“部分失败”。
                superseded_done.insert(task.id.clone());
            }
        } else {
            newest_by_key.insert(key, task.state.clone());
        }
    }
    draft.tasks.retain(|task| {
        // 同一片段/同一类任务只清退被最新尝试取代的失败/中断/取消记录；
        // 旧 done 留在详情里供审计，是否参与状态聚合由 superseded_done 决定。
        if superseded.contains(&task.id) {
            return false;
        }
        if !matches!(task.state.as_str(), "failed" | "interrupted" | "cancelled") {
            return true;
        }
        let (kind_done, all_done) = match task.kind.as_str() {
            "post" | "remux" => {
                // 进程可能在更新单片状态之后、记录新尝试之前退出。取消与失败
                // 不能互相替代；不一致时由下方按库内终态补齐，保留真实中断记录。
                if let Some(session) = task
                    .session_id
                    .as_deref()
                    .and_then(|id| sessions_by_id.get(id))
                {
                    if matches!(
                        (session.post_state.as_str(), task.state.as_str()),
                        ("cancelled", "failed") | ("failed", "cancelled")
                    ) {
                        return false;
                    }
                }
                (&post_done, all_members_post_done)
            }
            "burn" => (&burn_done, all_members_burn_done),
            _ => return true,
        };
        match task.session_id.as_deref() {
            Some(session_id) => !kind_done.contains(session_id),
            // 没有场次归属的旧任务无法逐段判断，退回原来的保守行为。
            None => !all_done,
        }
    });

    // 仅在缺少对应片段的真实历史时才补终态，避免用停录时间替换实际失败时间。
    let mut synthetic_tasks = Vec::new();
    let recorded_results: HashSet<_> = draft
        .tasks
        .iter()
        .filter_map(|task| {
            if !matches!(task.state.as_str(), "failed" | "interrupted" | "cancelled") {
                return None;
            }
            let kind = match task.kind.as_str() {
                "post" | "remux" => "post",
                "burn" if task.state != "cancelled" => "burn",
                _ => return None,
            };
            Some((task.session_id.as_deref()?, kind))
        })
        .collect();
    for member in group_members {
        if !matches!(member.post_state.as_str(), "failed" | "cancelled")
            || member.reason.as_deref() == Some("empty")
            || member.file_size <= 0
        {
            continue;
        }
        if recorded_results.contains(&(member.id.as_str(), "post")) {
            continue;
        }
        synthetic_tasks.push(TaskView {
            id: format!("post:{}", member.id),
            kind: "post".into(),
            title: crate::i18n::text("后处理", "Post-processing").into(),
            detail: Some(member.post_mode.clone()).filter(|mode| !mode.is_empty()),
            state: member.post_state.clone(),
            stage: Some("post".into()),
            percent: 0,
            message: member.post_error.clone(),
            session_id: Some(member.id.clone()),
            room_id: Some(member.room_id.clone()),
            started_at: member.ended_at.unwrap_or(member.started_at),
            finished_at: member.ended_at,
            clip_index: None,
            clip_count: 0,
            queue: "auto".into(),
            queued_at: None,
            post_retry_eligible: None,
        });
    }

    // 烧录是独立派生任务：进程在写库前退出时 burn_state 会由启动恢复标成 failed，
    // 但任务历史可能没有对应行。补一条合成失败任务，保留异常卡与重试入口。
    for member in group_members {
        if member.burn_state != "failed" {
            continue;
        }
        if recorded_results.contains(&(member.id.as_str(), "burn")) {
            continue;
        }
        synthetic_tasks.push(TaskView {
            id: format!("burn:{}", member.id),
            kind: "burn".into(),
            title: crate::i18n::text("烧录弹幕", "Danmaku burn-in").into(),
            detail: None,
            state: "failed".into(),
            stage: Some("burn".into()),
            percent: 0,
            message: member.burn_error.clone(),
            session_id: Some(member.id.clone()),
            room_id: Some(member.room_id.clone()),
            started_at: member.ended_at.unwrap_or(member.started_at),
            finished_at: member.ended_at,
            clip_index: None,
            clip_count: 0,
            queue: "manual".into(),
            queued_at: None,
            post_retry_eligible: None,
        });
    }

    for task in &mut synthetic_tasks {
        crate::i18n::localize_task_message(&mut task.message);
    }
    draft.tasks.extend(synthetic_tasks);

    // 收尾可能失败后重试：只认最新一条收尾任务。若用「或」合并，重试成功后
    // 旧的 failed 会永远把收尾阶段钉在失败。
    draft.finalize_tasks.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.finished_at.cmp(&b.finished_at))
    });
    // 详情只保留最新一次收尾尝试：旧的 failed 记录留在 task_history 里，
    // 若继续放进 Run.tasks，重试成功后详情仍会出现「收尾失败」和重试按钮。
    if draft.finalize_tasks.len() > 1 {
        let latest = draft
            .finalize_tasks
            .pop()
            .expect("finalize_tasks 刚检查过长度");
        draft.finalize_tasks.clear();
        draft.finalize_tasks.push(latest);
    }
    // 场次全部 finished 或 app_exit 中断已由恢复流程补成完整成品（后处理完成、
    // 主文件非空且无待处理清单）说明收尾产物与历史已经落库。此时仍挂着 failed/interrupted
    // 的收尾任务只剩一种可能：进程在写库之后、post_job.finish 之前退出（或旧版本
    // 留下的重试残留）。它不是当前状态，继续把 Run 标成失败会让用户看到一条永远
    // 无法重试的「收尾失败」。保留历史记录在 task_history，Run 本身按已完成/中断处理。
    let all_members_settled = !group_members.is_empty()
        && group_members
            .iter()
            .all(|session| session.status == "finished" || recovered_app_exit_settled(session));
    if let Some(task) = draft.finalize_tasks.last() {
        let stale_failure = all_members_settled
            && !draft.finalize_manifest_ready
            && matches!(task.state.as_str(), "failed" | "interrupted");
        if stale_failure {
            // 忽略旧收尾失败不等于本次取消之后有成功收尾的证据。
            draft.registered_stopped_group = false;
            draft.finalize_tasks.clear();
            draft.finalizing = false;
            draft.finalize_finished = true;
            draft.finalize_failed = false;
            draft.finalize_message = None;
        } else {
            draft.finalizing = task.state == "running" || task.state == "queued";
            draft.finalize_finished = task.state == "done";
            draft.finalize_failed = matches!(task.state.as_str(), "failed" | "interrupted");
            draft.finalize_message = if draft.finalize_failed {
                task.message.clone()
            } else {
                None
            };
        }
    }

    // 只有在途的自动作业仍带局部序号和原始取消会话；所有终态取真实片段号。
    let group_clips = group_members
        .iter()
        .map(group_clip_number)
        .max()
        .unwrap_or(0)
        .max(group_members.len() as u32);
    if group_clips > 1 {
        for task in &mut draft.tasks {
            if let Some(member) = task
                .session_id
                .as_deref()
                .and_then(|id| sessions_by_id.get(id))
            {
                let first = group_clip_number(member);
                let local = if matches!(task.state.as_str(), "running" | "queued") {
                    task.clip_index.unwrap_or(1)
                } else {
                    1
                };
                task.clip_index = Some(first.saturating_add(local.saturating_sub(1)));
            }
        }
    }
    draft.tasks.sort_by(|a, b| {
        a.clip_index
            .unwrap_or(u32::MAX)
            .cmp(&b.clip_index.unwrap_or(u32::MAX))
            .then_with(|| a.started_at.cmp(&b.started_at))
    });

    // 分母也包含尚未生成任务的片段。
    let clip_count = draft
        .tasks
        .iter()
        .filter_map(|task| task.clip_index)
        .max()
        .unwrap_or(0)
        .max(group_clips)
        .max(if draft.tasks.is_empty() { 0 } else { 1 });
    for task in &mut draft.tasks {
        task.clip_count = clip_count;
    }
    // post/remux 按各自 session 标记可重试性；merge/burn/finalize/record 不返回该字段。
    let pending_post_outputs = &draft.pending_post_outputs;
    for task in &mut draft.tasks {
        if !matches!(task.kind.as_str(), "post" | "remux") {
            continue;
        }
        let eligible = task
            .session_id
            .as_deref()
            .and_then(|session_id| {
                sessions_by_id.get(session_id).map(|session| {
                    session.clip_index >= 0
                        && session.clip_index < i64::from(u32::MAX)
                        && by_number
                            .get(&group_clip_number(session))
                            .is_some_and(Option::is_some)
                        && !matches!(task.state.as_str(), "running" | "queued")
                        && post_retry_eligible(session, pending_post_outputs.contains(session_id))
                })
            })
            .unwrap_or(false);
        task.post_retry_eligible = Some(eligible);
    }

    // 同场旧段在后台收尾时，组里仍有真实采集快照：它优先于旧 finalize 任务。
    // 没有真实采集时，旧格式 recording 行有收尾任务才视为采集结束；已写
    // capture_closed_at 的行则无论有没有 finalize 任务都不再算活动采集。
    let has_finalize_attempt = !draft.finalize_tasks.is_empty();
    let any_open_recording = group_members
        .iter()
        .any(|session| session.status == "recording" && !is_closed_member(&session.id));
    let any_closed_recording = group_members
        .iter()
        .any(|session| session.status == "recording" && is_closed_member(&session.id));
    let session_active = if live_capture {
        true
    } else if any_open_recording {
        // 同组已有安全关闭的旧段时，尚未关闭的成员属于正在采集的新段；
        // 只有旧格式的单行收尾（没有关闭依据）才沿用 finalize 任务压过 recording 的原判断。
        any_closed_recording || !has_finalize_attempt
    } else {
        false
    };
    // aborted 只表示「没有正常收尾」，磁盘满/掉盘要算失败；app_exit 单独算中断。
    let session_failure_at = group_members
        .iter()
        .filter(|session| {
            session.status == "failed"
                || (session.status == "aborted" && session.reason.as_deref() != Some("app_exit"))
        })
        .map(|session| session.ended_at.unwrap_or(session.started_at))
        .max();
    let session_failed = session_failure_at.is_some();
    let session_interrupted = group_members
        .iter()
        .any(|session| session.reason.as_deref() == Some("app_exit"));
    let session_cancelled = group_members
        .iter()
        .any(|session| session.status == "cancelled");
    let starting_active = draft
        .record_task
        .as_ref()
        .is_some_and(|task| is_active(task) && task.stage.as_deref() == Some("starting"));
    let record_active = draft
        .record_task
        .as_ref()
        .is_some_and(|task| is_active(task) && task.stage.as_deref() != Some("starting"));
    // capture_closed_at 已落库、但最终状态登记还没成功：采集已安全停止，不能继续画成
    // 录制中或已完成；显示待恢复，有可用清单时提供重试收尾。
    let closed_capture_pending = !live_capture
        && !draft.finalizing
        && !session_active
        && !starting_active
        && !record_active
        && group_members.iter().any(|session| {
            session.status == "recording" && capture_closed.contains_key(&session.id)
        });
    let manifest_pending = draft.finalize_manifest_ready
        && !draft.finalizing
        && !session_active
        && !starting_active
        && !record_active;
    if closed_capture_pending || manifest_pending {
        draft.finalize_failed = true;
        draft.finalize_finished = false;
        if closed_capture_pending {
            draft.finalize_message = Some(closed_capture_pending_message(
                draft.finalize_manifest_ready,
            ));
            if let Some(task) = draft.finalize_tasks.last_mut() {
                if matches!(task.state.as_str(), "failed" | "interrupted") {
                    task.message = draft.finalize_message.clone();
                }
            }
        } else if draft.finalize_message.is_none() {
            draft.finalize_message = Some(
                crate::i18n::text(
                    "还有分段未完成收尾，请检查源文件后重试",
                    "Some segments still need finalization. Check the source files and retry.",
                )
                .into(),
            );
        }
        if !draft
            .finalize_tasks
            .iter()
            .any(|task| matches!(task.state.as_str(), "failed" | "interrupted"))
        {
            let pending_session = if closed_capture_pending {
                group_members
                    .iter()
                    .filter(|session| {
                        session.status == "recording" && capture_closed.contains_key(&session.id)
                    })
                    .max_by(|a, b| {
                        let key = |m: &RecordSession| {
                            (
                                m.started_at,
                                capture_closed.get(&m.id).copied().unwrap_or(i64::MIN),
                                m.clip_index,
                            )
                        };
                        key(a).cmp(&key(b))
                    })
                    .cloned()
            } else {
                draft.session.clone()
            };
            if let Some(session) = pending_session {
                let closed_at = capture_closed.get(&session.id).copied();
                let at = session.ended_at.or(closed_at).unwrap_or(session.started_at);
                draft.finalize_tasks.clear();
                draft.finalize_tasks.push(TaskView {
                    id: format!("pending-finalize:{}", session.id),
                    kind: "finalize".into(),
                    title: crate::i18n::text("录制收尾", "Finalize recording").into(),
                    detail: None,
                    state: "failed".into(),
                    stage: Some("finalize".into()),
                    percent: 0,
                    message: draft.finalize_message.clone(),
                    session_id: Some(session.id.clone()),
                    room_id: Some(session.room_id.clone()),
                    started_at: at,
                    finished_at: Some(at),
                    clip_index: None,
                    clip_count: 0,
                    queue: "auto".into(),
                    queued_at: None,
                    post_retry_eligible: None,
                });
            }
        }
    }
    // 收尾任务也是一种 running，但它只是挂在后台等所有片段后处理完成；
    // 真正的处理活动看 post/remux 片段任务，否则「收尾中 + post 排队」会被吞成运行中。
    let processing_active = draft
        .tasks
        .iter()
        .any(|task| is_active(task) && task.kind != "finalize");
    let has_queued = draft.tasks.iter().any(|task| task.state == "queued");
    let has_failed = draft.tasks.iter().any(|task| task.state == "failed");
    let has_done = draft
        .tasks
        .iter()
        .any(|task| task.state == "done" && !superseded_done.contains(&task.id));
    let has_cancelled = draft.tasks.iter().any(|task| task.state == "cancelled");
    let has_interrupted = draft.tasks.iter().any(|task| task.state == "interrupted");
    // 缺失的后处理终态已按片补齐。重试中断时，不能再用该片上次的失败覆盖中断。
    let failed = has_failed || session_failed || draft.finalize_failed;

    // 录制、收尾、后处理是三种不同的活动态：任务页要能一眼看出「在录」还是「在转」。
    // 收尾任务会一直挂到本场所有片段的后处理结束，所以「收尾中 + 有 post 排队」时必须先报排队，
    // 否则用户只看到「收尾中」，队列里的任务永远不可见。
    let state = if record_active || session_active || starting_active {
        "recording"
    } else if processing_active {
        "running"
    } else if has_queued {
        "queued"
    } else if draft.finalizing {
        "finalizing"
    } else if failed {
        // 有成功也有失败片段时是「部分失败」，不能整条 Run 记成成功或全失败。
        if has_failed && has_done && !session_failed && !draft.finalize_failed {
            "partial"
        } else {
            "failed"
        }
    } else if has_interrupted || session_interrupted {
        "interrupted"
    } else if has_cancelled || session_cancelled {
        "cancelled"
    } else {
        "done"
    };

    let stage = if state == "recording" {
        if starting_active && !record_active && !session_active {
            "starting".into()
        } else {
            "recording".into()
        }
    } else if state == "finalizing" {
        "finalizing".into()
    } else if state == "running" {
        if draft
            .record_task
            .as_ref()
            .is_some_and(|task| is_active(task) && task.stage.as_deref() != Some("starting"))
        {
            if draft.finalizing || !draft.tasks.is_empty() {
                current_processing_stage(&draft)
            } else {
                "recording".into()
            }
        } else if draft
            .record_task
            .as_ref()
            .is_some_and(|task| task.stage.as_deref() == Some("starting"))
        {
            "starting".into()
        } else if draft.finalizing {
            "finalizing".into()
        } else if draft.standalone_stage.is_some() {
            draft.standalone_stage.clone().unwrap()
        } else {
            current_processing_stage(&draft)
        }
    } else if state == "queued" {
        "queued".into()
    } else {
        state.into()
    };

    let merged_output =
        group_members.len() == 1 && group_members[0].reason.as_deref() == Some("merge");
    let media_specs = resolve_run_media_specs(
        &draft,
        group_members,
        merged_output,
        live_member_id.as_deref(),
    );
    let bytes: u64 = group_members
        .iter()
        .map(|member| {
            if member.status == "recording" {
                member
                    .file_path
                    .as_deref()
                    .map(|path| {
                        let path = Path::new(path);
                        let master = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
                        master.max(crate::segment::parts_total(path))
                    })
                    .unwrap_or_else(|| member.file_size.max(0) as u64)
            } else {
                member.file_size.max(0) as u64
            }
        })
        .sum();
    let duration_ms: i64 = group_members
        .iter()
        .map(|member| {
            if member.status == "recording" {
                if live_member_id.as_deref() == Some(member.id.as_str()) {
                    // 活动录制：只算实际写入的有效媒体进度（文件头、等待、缺口都不累计）。
                    match draft.live_duration_ms {
                        Some(media_ms) => media_ms.unwrap_or(0).max(0),
                        None => (now - member.started_at).max(0) * 1000,
                    }
                } else if let Some(closed) = capture_closed.get(&member.id) {
                    if live_capture {
                        // 同组还有真实采集在跑：旧段还没登记完，不与新段叠加同一份实时进度。
                        0
                    } else {
                        // 采集已安全关闭但最终时长未登记：显示到安全关闭时刻的时长，不随墙钟增长。
                        (closed - member.started_at).max(0) * 1000
                    }
                } else if live_capture {
                    // 同组旧格式遗留行不能复用新会话的媒体进度。
                    0
                } else {
                    match draft.live_duration_ms {
                        // 活跃快照已摘掉但库行还没提交（收尾/后处理中）：沿用原墙钟展示，
                        // 提交时会被有效时长覆盖；已录时长不会凭空归零。
                        Some(media_ms) => media_ms.unwrap_or(0).max(0),
                        None => (now - member.started_at).max(0) * 1000,
                    }
                }
            } else {
                member.duration_ms.max(0)
            }
        })
        .sum();

    let room = draft.room.as_ref().map(|room| RunRoom {
        id: room.id.clone(),
        platform: room.platform.clone(),
        room_key: room.room_key.clone(),
        host_name: room.host_name.clone(),
        title: room.title.clone(),
        avatar_url: room.avatar_url.clone(),
        is_live: room.is_live,
    });

    // 成片的媒体起点由时长推算，不是用户实际开始合并的时刻。
    let merge_task = draft
        .tasks
        .iter()
        .find(|t| t.kind == "merge" && t.state == "done");
    let started_at = if merged_output {
        merge_task.map(|t| t.started_at).unwrap_or(draft.started_at)
    } else {
        draft.started_at
    };
    let stages = if draft.standalone_stage.is_some() {
        vec![StageView {
            key: draft.standalone_stage.clone().unwrap(),
            state: state.to_string(),
            detail: None,
            percent: draft
                .tasks
                .first()
                .map(|task| task.percent)
                .filter(|percent| *percent > 0),
        }]
    } else {
        let mut stages = build_stages(&draft, state, session_active, starting_active);
        if merged_output {
            // 旧成片即使没有关联任务也有确切来源。保留后续转封装和烧录阶段。
            stages.retain(|s| !matches!(s.key.as_str(), "record" | "finalize"));
            stages.insert(
                0,
                StageView {
                    key: "merging".into(),
                    state: "done".into(),
                    detail: merge_task.and_then(|t| t.message.clone()),
                    percent: Some(100),
                },
            );
        }
        stages
    };

    // 任务列表顺序与链路一致：录制 → 收尾 → 后处理。
    let mut tasks = Vec::with_capacity(
        draft.tasks.len() + draft.finalize_tasks.len() + usize::from(draft.record_task.is_some()),
    );
    if let Some(record_task) = draft.record_task {
        tasks.push(record_task);
    }
    tasks.extend(draft.finalize_tasks);
    tasks.extend(draft.tasks);

    // 已登记首段可能是 finished，仍需以未完成的清单判断整场能否重试。
    // 启动恢复或旧任务仍在处理收尾时不能并发提供手动重试。
    let finalize_retry_ready = draft.finalize_manifest_ready
        && !draft.retry_blocked
        && !processing_active
        && !has_queued
        && stages
            .iter()
            .any(|stage| stage.key == "finalize" && stage.state == "failed");

    // 采集仍可能在写时不能将旧段的停录时间当作整场结束。已安全关闭、尚待恢复的
    // recording 行只认 capture_closed_at，不用收尾或导出时间推算停录时间。
    let (ended_at, capture_ended_at) = if live_capture || any_open_recording {
        (None, None)
    } else {
        let member_end = group_members
            .iter()
            .filter_map(|member| {
                if member.status == "recording" {
                    capture_closed.get(&member.id).copied()
                } else {
                    member.ended_at
                }
            })
            .max();
        let capture_end = member_end.filter(|&end| !merged_output && end > 0 && end >= started_at);
        // 保留历史分页的最后活动口径；失败汇总仍只看失败任务或失败场次的时间。
        let last_activity = draft
            .ended_at
            .or(member_end)
            .into_iter()
            .chain(latest_task_finished)
            .max();
        (last_activity, capture_end)
    };

    let failed_recently = matches!(state, "failed" | "partial")
        && tasks
            .iter()
            .filter(|task| {
                task.state == "failed" || (task.kind == "finalize" && task.state == "interrupted")
            })
            .map(|task| task.finished_at.unwrap_or(task.started_at))
            .chain(session_failure_at)
            .max()
            .is_some_and(|at| now - at <= DAY_SECS);

    RunView {
        id: draft.id,
        room,
        media_kind: media_specs.media_kind,
        state: state.into(),
        stage,
        started_at,
        ended_at,
        capture_ended_at,
        failed_recently,
        duration_ms,
        bytes: bytes.min(i64::MAX as u64) as i64,
        quality: media_specs.quality,
        video_width: media_specs.video_width,
        video_height: media_specs.video_height,
        specs_mixed: media_specs.specs_mixed,
        output_mixed_dimensions: media_specs.output_mixed_dimensions,
        clips: media_specs.clips,
        tasks,
        stages,
        finalize_retry_ready,
    }
}

struct ResolvedRunSpecs {
    media_kind: Option<MediaKind>,
    quality: Option<String>,
    video_width: Option<u32>,
    video_height: Option<u32>,
    specs_mixed: bool,
    output_mixed_dimensions: Option<bool>,
    clips: Vec<RunClipSpec>,
}

fn normalized_quality(quality: Option<&str>) -> Option<String> {
    quality
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn resolve_run_media_specs(
    draft: &RunDraft,
    group_members: &[RecordSession],
    merged_output: bool,
    live_member_id: Option<&str>,
) -> ResolvedRunSpecs {
    if merged_output {
        let member = &group_members[0];
        let (video_width, video_height) = member
            .video_width
            .zip(member.video_height)
            .filter(|&(w, h)| w > 0 && h > 0)
            .unzip();
        return ResolvedRunSpecs {
            media_kind: Some(MediaKind::Merge),
            quality: None,
            video_width,
            video_height,
            specs_mixed: false,
            output_mixed_dimensions: member.output_mixed_dimensions,
            clips: Vec::new(),
        };
    }
    if group_members.is_empty() {
        let is_recording = draft.id.starts_with("session:")
            || draft.id.starts_with("starting:")
            || draft.record_task.is_some();
        if is_recording {
            let (video_width, video_height) = draft
                .live_video_width
                .zip(draft.live_video_height)
                .filter(|&(w, h)| w > 0 && h > 0)
                .unzip();
            let quality = normalized_quality(draft.live_quality.as_deref()).or_else(|| {
                draft
                    .record_task
                    .as_ref()
                    .and_then(|task| normalized_quality(task.detail.as_deref()))
            });
            return ResolvedRunSpecs {
                media_kind: Some(MediaKind::Recording),
                quality,
                video_width,
                video_height,
                specs_mixed: false,
                output_mixed_dimensions: None,
                clips: Vec::new(),
            };
        }
        return ResolvedRunSpecs {
            media_kind: None,
            quality: None,
            video_width: None,
            video_height: None,
            specs_mixed: false,
            output_mixed_dimensions: None,
            clips: Vec::new(),
        };
    }
    let mut ordered: Vec<&RecordSession> = group_members.iter().collect();
    ordered.sort_by(|a, b| {
        a.clip_index
            .cmp(&b.clip_index)
            .then_with(|| a.started_at.cmp(&b.started_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut clips = Vec::with_capacity(ordered.len());
    let mut clip_identities = Vec::with_capacity(ordered.len());
    for member in ordered {
        let active = live_member_id == Some(member.id.as_str());
        let quality = if active {
            normalized_quality(draft.live_quality.as_deref())
                .or_else(|| normalized_quality(member.quality.as_deref()))
        } else {
            normalized_quality(member.quality.as_deref())
        };
        let (video_width, video_height) = if active {
            draft
                .live_video_width
                .zip(draft.live_video_height)
                .filter(|&(w, h)| w > 0 && h > 0)
                .unzip()
        } else {
            member
                .video_width
                .zip(member.video_height)
                .filter(|&(w, h)| w > 0 && h > 0)
                .unzip()
        };
        clip_identities.push(crate::db::clip_quality_identity(
            member.started_at,
            member.ended_at,
            quality.as_deref(),
            &member.quality_history,
            video_width,
            video_height,
        ));
        clips.push(RunClipSpec {
            session_id: member.id.clone(),
            clip_index: group_clip_number(member),
            quality,
            video_width,
            video_height,
            status: member.status.clone(),
            active,
        });
    }
    let first = &clips[0];
    let first_tier = crate::db::quality_tier_key(first.quality.as_deref());
    let specs_mixed = crate::db::quality_specs_mixed(&clip_identities);
    let (quality, video_width, video_height) =
        if let Some(active_clip) = clips.iter().find(|clip| clip.active) {
            // 进行中 RunView 始终展示当前活动片段的实际规格，同时保留整组 specsMixed 与 clips。
            (
                active_clip.quality.clone(),
                active_clip.video_width,
                active_clip.video_height,
            )
        } else if specs_mixed {
            (None, None, None)
        } else {
            let uniform_quality = if clips.iter().all(|clip| clip.quality == first.quality) {
                first.quality.clone()
            } else if !first_tier.is_empty() {
                Some(first_tier.to_owned())
            } else {
                first.quality.clone()
            };
            (uniform_quality, first.video_width, first.video_height)
        };
    ResolvedRunSpecs {
        media_kind: Some(MediaKind::Recording),
        quality,
        video_width,
        video_height,
        specs_mixed,
        output_mixed_dimensions: None,
        clips,
    }
}

fn current_processing_stage(draft: &RunDraft) -> String {
    if let Some(stage) = draft
        .tasks
        .iter()
        .find(|task| is_active(task))
        .and_then(|task| task.stage.clone())
    {
        return stage;
    }
    if draft.tasks.iter().any(|task| task.state == "queued") {
        return "queued".into();
    }
    if draft.finalizing {
        return "finalizing".into();
    }
    draft
        .standalone_stage
        .clone()
        .unwrap_or_else(|| "postprocessing".into())
}

fn build_stages(
    draft: &RunDraft,
    run_state: &str,
    session_active: bool,
    starting_active: bool,
) -> Vec<StageView> {
    let members: Vec<&RecordSession> = if draft.sessions.is_empty() {
        draft.session.iter().collect()
    } else {
        draft.sessions.iter().collect()
    };
    let any_failed = members.iter().any(|session| {
        session.status == "failed"
            || (session.status == "aborted" && session.reason.as_deref() != Some("app_exit"))
    });
    let all_ended = !members.is_empty()
        && members.iter().all(|session| {
            (session.status != "recording" && session.ended_at.is_some())
                || (session.status == "recording"
                    && draft.capture_closed.contains_key(&session.id)
                    && draft.live_session_id.as_deref() != Some(session.id.as_str()))
        });
    let abnormal_abort = members.iter().any(|session| {
        session.status == "aborted" && session.reason.as_deref() != Some("app_exit")
    });
    let interrupted_abort = members.iter().any(|session| {
        session.status == "aborted" && session.reason.as_deref() == Some("app_exit")
    });
    let record_state = if session_active || draft.record_task.as_ref().is_some_and(is_active) {
        // recorder 可能已经把 active 摘掉，但 session 仍是 recording（正在收尾）；
        // 同场真实采集优先于旧段失败，录制阶段仍显示活动。
        "active"
    } else if any_failed {
        "failed"
    } else if all_ended || draft.ended_at.is_some() {
        "done"
    } else if draft.record_task.is_some() {
        "active"
    } else {
        "skipped"
    };

    let finalize_state = if draft.finalizing {
        "active"
    } else if draft.finalize_failed {
        "failed"
    } else if draft.finalize_finished {
        "done"
    } else if abnormal_abort {
        // 磁盘满/掉盘等异常中断没有正常收尾，不能因为 session 已有结束时间就报「完成」。
        "failed"
    } else if interrupted_abort {
        "skipped"
    } else if all_ended {
        "done"
    } else if session_active || starting_active {
        "pending"
    } else {
        "skipped"
    };

    let post_tasks: Vec<&TaskView> = draft
        .tasks
        .iter()
        .filter(|task| task.kind == "post" || task.kind == "remux")
        .collect();
    let burn_tasks: Vec<&TaskView> = draft
        .tasks
        .iter()
        .filter(|task| task.kind == "burn")
        .collect();
    let member_post_done =
        !members.is_empty() && members.iter().all(|session| session.post_state == "done");
    let all_source =
        !members.is_empty() && members.iter().all(|session| session.post_mode == "source");
    // 空片段没有可交付的文件。只有其余片段已经处理完，才能结束整组的入库等待。
    let empty: HashSet<_> = members
        .iter()
        .filter(|s| {
            s.status == "failed" && s.reason.as_deref() == Some("empty") && s.file_size == 0
        })
        .map(|s| s.id.as_str())
        .collect();
    let empty_terminal = !empty.is_empty()
        && all_ended
        && !draft.finalizing
        && !draft.finalize_manifest_ready
        && !starting_active
        && !session_active
        && members.iter().all(|s| {
            (empty.contains(s.id.as_str()) || s.post_state == "done")
                && !draft.pending_post_outputs.contains(&s.id)
        })
        && post_tasks.iter().all(|t| {
            t.state == "done"
                || (t.state == "failed"
                    && t.session_id.as_deref().is_some_and(|id| empty.contains(id)))
        });
    let all_empty = empty_terminal && empty.len() == members.len();
    let post_state = if post_tasks.iter().any(|task| is_active(task)) {
        "active"
    } else if post_tasks.iter().any(|task| task.state == "failed") {
        "failed"
    } else if post_tasks.iter().any(|task| task.state == "interrupted") {
        "interrupted"
    } else if post_tasks.iter().any(|task| task.state == "cancelled") {
        "cancelled"
    } else if !post_tasks.is_empty() && post_tasks.iter().all(|task| task.state == "done") {
        "done"
    } else if all_empty {
        "skipped"
    } else if member_post_done {
        if all_source {
            "skipped"
        } else {
            "done"
        }
    } else if session_active || starting_active {
        "pending"
    } else if interrupted_abort && all_ended {
        // 上次退出时被强行打断的录制不会有后处理接力，不能永远停在「等待中」。
        "skipped"
    } else if members.is_empty() {
        "skipped"
    } else {
        "pending"
    };

    // 异常中断（磁盘满/掉盘）时文件可能已经部分落库，入库只能算「部分完成」；
    // 完全没有产物才算失败。正常结束仍然走 done。
    let normal_commit = if abnormal_abort || interrupted_abort {
        if members.iter().any(|session| {
            session.file_size > 0
                || session
                    .file_path
                    .as_deref()
                    .is_some_and(|path| Path::new(path).is_file())
        }) {
            "partial"
        } else {
            "failed"
        }
    } else {
        "done"
    };
    let commit_state = if all_empty {
        "skipped"
    } else if empty_terminal && draft.registered_stopped_group {
        "partial"
    } else if post_tasks.iter().any(|task| task.state == "failed") {
        "pending"
    } else if member_post_done {
        normal_commit
    } else if (run_state == "cancelled" && post_state == "cancelled")
        || (post_state == "interrupted"
            && !matches!(run_state, "running" | "queued" | "recording" | "finalizing"))
    {
        // 上次的原片可能已入库。缺少整组登记凭证时沿用终态，不能暗示后台仍在等待。
        if draft.registered_stopped_group
            && empty.is_empty()
            && finalize_state == "done"
            && !draft.finalize_manifest_ready
            && draft.finalize_tasks.iter().all(|task| task.state == "done")
            && members.iter().all(|member| {
                member.media_kind == MediaKind::Recording
                    && (post_state == "interrupted" || member.post_state != "failed")
                    && member
                        .file_path
                        .as_deref()
                        .is_some_and(|path| Path::new(path).is_absolute())
                    && !draft.pending_post_outputs.contains(&member.id)
            })
        {
            "done"
        } else {
            post_state
        }
    } else if all_ended && (post_state == "skipped" || abnormal_abort || interrupted_abort) {
        // 跳过后处理或异常中断的场次不会再有正常入库，直接给它最终态。
        normal_commit
    } else if post_state == "active"
        && post_tasks.iter().any(|task| {
            matches!(
                task.stage.as_deref(),
                Some("validating") | Some("committing")
            )
        })
    {
        "active"
    } else {
        "pending"
    };

    let session = draft.session.as_ref().or_else(|| members.first().copied());
    let record_detail = session
        .and_then(|session| session.quality.clone())
        .or_else(|| {
            draft
                .record_task
                .as_ref()
                .and_then(|task| task.detail.clone())
        });
    let post_detail = if post_state == "interrupted" {
        // 组内最后一段可能采用其他处理方式，不能用它说明被中断的重试。
        let mut interrupted = post_tasks.iter().filter(|task| task.state == "interrupted");
        interrupted
            .next()
            .filter(|_| interrupted.next().is_none())
            .and_then(|task| {
                task.detail.clone().or_else(|| {
                    let id = task.session_id.as_deref()?;
                    members
                        .iter()
                        .find(|member| member.id == id)
                        .map(|member| member.post_mode.clone())
                })
            })
    } else {
        session.map(|session| session.post_mode.clone())
    };
    let commit_detail = session
        .filter(|s| {
            !matches!(commit_state, "cancelled" | "interrupted")
                && !empty.contains(s.id.as_str())
                && (!empty_terminal || commit_state == "partial")
        })
        .and_then(|session| session.file_path.clone());
    let burn_active = burn_tasks.iter().any(|task| is_active(task))
        || members
            .iter()
            .any(|session| session.burn_state == "running");
    let burn_failed = burn_tasks.iter().any(|task| task.state == "failed")
        || members.iter().any(|session| session.burn_state == "failed");
    let burn_cancelled = burn_tasks.iter().any(|task| task.state == "cancelled")
        || members
            .iter()
            .any(|session| session.burn_state == "cancelled");
    let burn_done = burn_tasks.iter().any(|task| task.state == "done")
        || members.iter().any(|session| session.burn_state == "done");
    let burn_state = if burn_active {
        "active"
    } else if burn_failed {
        "failed"
    } else if burn_cancelled {
        "cancelled"
    } else if burn_done {
        "done"
    } else {
        "skipped"
    };
    let burn_detail = match burn_state {
        "failed" | "cancelled" => {
            let mut detail = members
                .iter()
                .filter(|member| member.burn_state == burn_state)
                .find_map(|member| member.burn_error.clone())
                .or_else(|| {
                    burn_tasks
                        .iter()
                        .filter(|task| task.state == burn_state)
                        .find_map(|task| task.message.clone())
                });
            crate::i18n::localize_task_message(&mut detail);
            detail
        }
        "done" => members
            .iter()
            .filter(|member| member.burn_state == "done")
            .find_map(|member| member.burn_path.clone()),
        _ => None,
    };

    let mut stages = vec![
        StageView {
            key: "record".into(),
            state: record_state.into(),
            detail: record_detail,
            percent: None,
        },
        StageView {
            key: "finalize".into(),
            state: finalize_state.into(),
            detail: draft.finalize_message.clone(),
            percent: None,
        },
        StageView {
            key: "post".into(),
            state: post_state.into(),
            detail: post_detail,
            percent: None,
        },
        StageView {
            key: "commit".into(),
            state: commit_state.into(),
            detail: commit_detail,
            percent: None,
        },
    ];
    // 烧录是可选派生任务，只在确实发生过烧录时单独展示，避免每条录像都多一个「跳过」阶段。
    if burn_state != "skipped" {
        stages.insert(
            3,
            StageView {
                key: "burn".into(),
                state: burn_state.into(),
                detail: burn_detail,
                percent: None,
            },
        );
    }
    stages
}

/// 真实活动录制只包含采集及网络等待/重连；启动/收尾/后处理由其他数据源表达。
fn active_recording_phase(phase: &str) -> bool {
    !matches!(
        phase,
        "starting" | "finalizing" | "postprocessing" | "merging" | "exporting"
    )
}

#[allow(clippy::too_many_arguments)]
fn build_platforms(
    rooms: &HashMap<String, RoomRecord>,
    _sessions: &[RecordSession],
    recordings: &[omnirec_ipc::RecordingInfo],
    statuses: &MonitorStatusMap,
    credentials: &[CredentialInfo],
    accounts_unknown: bool,
    platform_ids: &[String],
    monitor: MonitorContext,
    now: i64,
) -> Vec<PlatformHealth> {
    let statuses = statuses
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    // 活动录制快照按房间去重：启动/收尾/后处理阶段不计入，网络等待/重连仍算活动录制。
    let recording_rooms: HashSet<&str> = recordings
        .iter()
        .filter(|rec| active_recording_phase(&rec.phase))
        .map(|rec| rec.room_id.as_str())
        .collect();

    platform_ids
        .iter()
        .map(|platform| {
            let mut list: Vec<&RoomRecord> = rooms
                .values()
                .filter(|room| room.removed_at.is_none() && room.platform == *platform)
                .collect();
            list.sort_by(|a, b| a.id.cmp(&b.id));
            let mut last_checked_at: Option<i64> = None;
            let mut monitor_outcome: Option<&'static str> = None;
            let mut backoff = false;
            let mut checking = false;
            let mut next_check_in_secs: Option<i64> = None;
            let mut live = 0i64;
            let mut unconfirmed_room_ids = Vec::new();
            let mut room_states = Vec::with_capacity(list.len());
            for room in &list {
                let status = statuses.get(&room.id);
                // 暂停、检测关闭或设置不可读的房间不贡献平台最近检查时间，
                // 避免旧检查冒充当前状态。
                if !room.monitor_paused && monitor.enabled == Some(true) {
                    if let Some(checked_at) = status.and_then(|status| status.last_checked_at) {
                        last_checked_at = Some(
                            last_checked_at.map_or(checked_at, |current| current.max(checked_at)),
                        );
                    }
                }
                let view = room_monitor_view(room, status, monitor, now);
                if let Some(outcome) = view.outcome {
                    if monitor_outcome.is_none_or(|current| {
                        monitor_outcome_rank(outcome) > monitor_outcome_rank(current)
                    }) {
                        monitor_outcome = Some(outcome);
                    }
                }
                match view.live {
                    LiveConfirmation::ConfirmedLive => live += 1,
                    LiveConfirmation::ConfirmedOffline => {}
                    LiveConfirmation::Unconfirmed => unconfirmed_room_ids.push(room.id.clone()),
                }
                backoff |= view.backoff;
                checking |= view.checking;
                if let Some(next) = view.next_check_in_secs {
                    next_check_in_secs =
                        Some(next_check_in_secs.map_or(next, |current| current.min(next)));
                }
                room_states.push(PlatformRoomState {
                    soop_monitor: status
                        .filter(|_| {
                            room.platform == "soop"
                                && !room.monitor_paused
                                && monitor.enabled == Some(true)
                        })
                        .cloned(),
                    room_id: room.id.clone(),
                    live_state: view.live_state().to_string(),
                    reason: view.reason.map(str::to_string),
                    // 实际路径由监控 stats 派发记录在 apply_monitor_stats 中填入；
                    // 没有可证记录时保持 unknown。
                    route: "unknown".to_string(),
                    recording: recording_rooms.contains(room.id.as_str()),
                    checking: view.checking,
                    backoff: view.backoff,
                });
            }
            unconfirmed_room_ids.sort();
            let recording = room_states.iter().filter(|state| state.recording).count() as i64;
            let auth = if accounts_unknown {
                "unknown".to_string()
            } else {
                credentials
                    .iter()
                    .find(|credential| credential.platform == *platform)
                    .map(|credential| match credential.status.as_str() {
                        "ok" if credential.refresh_status.outcome == "suspended" => "suspended",
                        "ok" => "ok",
                        "expired" => "expired",
                        _ => "unknown",
                    })
                    .unwrap_or("none")
                    .to_string()
            };
            let outcome_abnormal = monitor.enabled != Some(false)
                && monitor_outcome.is_some_and(|outcome| outcome != "ok");
            let level = if auth == "expired" {
                "error"
            } else if matches!(auth.as_str(), "unknown" | "suspended")
                || backoff
                || outcome_abnormal
            {
                "warn"
            } else if list.is_empty() {
                "idle"
            } else {
                "ok"
            };
            PlatformHealth {
                platform: platform.to_string(),
                auth,
                rooms: list.len() as i64,
                live,
                recording,
                paused: list.iter().filter(|room| room.monitor_paused).count() as i64,
                batch_rooms: list.iter().filter(|room| room.batch_follow).count() as i64,
                checking,
                backoff,
                last_checked_at,
                next_check_in_secs,
                level: level.into(),
                message: None,
                monitor_enabled: monitor.enabled,
                check_count_24h: 0,
                check_ok_24h: 0,
                check_latency_ms: None,
                check_alerts_24h: 0,
                metrics_since: None,
                monitor_outcome: monitor_outcome.map(str::to_string),
                unconfirmed_room_ids,
                room_states,
                check_throttled_24h: 0,
                check_failed_24h: 0,
                check_retry_24h: 0,
                check_unknown_24h: 0,
            }
        })
        .collect()
}

/// 用真实监控统计填充平台概览；监控开关/间隔已在 build 中读取一次并写入平台状态。
pub fn apply_monitor_stats(center: &mut TaskCenter, stats: &crate::monitor::MonitorStats) {
    let snapshot = stats.snapshot(center.generated_at);
    for platform in &mut center.platforms {
        platform.metrics_since = snapshot.metrics_since;
        for room in &mut platform.room_states {
            // 暂停/关闭检测/设置不可读时旧检查不得继续作为当前路径展示；恢复后需重新检查才有记录。
            if matches!(
                room.reason.as_deref(),
                Some("paused" | "disabled" | "unavailable")
            ) {
                room.route = "unknown".to_string();
            } else {
                let epoch = crate::monitor::room_epoch(&room.room_id);
                room.route = stats
                    .room_route(&platform.platform, &room.room_id, epoch)
                    .to_string();
            }
        }
        match snapshot.platforms.get(&platform.platform) {
            Some(metrics) => {
                platform.check_count_24h = metrics.check_count_24h;
                platform.check_ok_24h = metrics.check_ok_24h;
                platform.check_latency_ms = metrics.check_latency_ms;
                platform.check_alerts_24h = metrics.check_alerts_24h;
                platform.check_throttled_24h = metrics.check_throttled_24h;
                platform.check_failed_24h = metrics.check_failed_24h;
                platform.check_retry_24h = metrics.check_retry_24h;
                platform.check_unknown_24h = metrics.check_unknown_24h;
            }
            None => {
                platform.check_count_24h = 0;
                platform.check_ok_24h = 0;
                platform.check_latency_ms = None;
                platform.check_alerts_24h = 0;
                platform.check_throttled_24h = 0;
                platform.check_failed_24h = 0;
                platform.check_retry_24h = 0;
                platform.check_unknown_24h = 0;
            }
        }
    }
}

/// 历史是否被截断。独立任务（合并/导出）与录像场次都要计入，
/// 不能只看 `closed_group_count`，否则 100 场录像后的合并历史不可达。
fn history_has_more(
    available_history: usize,
    kept: usize,
    closed_group_count: usize,
    kept_sessions: usize,
) -> bool {
    available_history > kept || closed_group_count > kept_sessions
}

/// 历史截断：录像场次优先占名额，剩余名额再按时间给独立任务（合并/导出）。
/// 返回保留的 session Run 数，用于判断是否还有真实场次没展示。
#[cfg(test)]
fn cap_history_runs(history_runs: &mut Vec<RunView>, history: usize) -> usize {
    cap_history_runs_collect(history_runs, history).0
}

/// 与 `cap_history_runs` 相同的名额规则，同时保留被截断的 Run 供额外关注列表复用。
fn cap_history_runs_collect(
    history_runs: &mut Vec<RunView>,
    history: usize,
) -> (usize, Vec<RunView>) {
    let session_count = history_runs
        .iter()
        .filter(|run| run.id.starts_with("session:"))
        .count();
    let session_quota = session_count.min(history);
    let standalone_quota = history.saturating_sub(session_quota);
    let mut kept_sessions = 0usize;
    let mut kept_standalone = 0usize;
    let mut dropped = Vec::new();
    history_runs.retain(|run| {
        let keep = if run.id.starts_with("session:") {
            if kept_sessions < session_quota {
                kept_sessions += 1;
                true
            } else {
                false
            }
        } else if kept_standalone < standalone_quota {
            kept_standalone += 1;
            true
        } else {
            false
        };
        if !keep {
            dropped.push(run.clone());
        }
        keep
    });
    (kept_sessions, dropped)
}

fn incident_task_state_broken(task: &TaskView) -> bool {
    task.state == "failed"
        || (task.state == "interrupted"
            && matches!(task.kind.as_str(), "post" | "remux" | "burn" | "finalize"))
}

/// 选择待处理代表时优先可实际重试的任务，避免排在前面的空片段/失联任务
/// 把同组真正可恢复的失败任务永久遮住；没有可重试项时仍保留失败任务详情入口。
fn incident_task_retryable(run: &RunView, task: &TaskView) -> bool {
    match task.kind.as_str() {
        "post" | "remux" => task.session_id.is_some() && task.post_retry_eligible == Some(true),
        "burn" => task.session_id.is_some(),
        "finalize" => task.session_id.is_some() && run.finalize_retry_ready,
        _ => false,
    }
}

fn pick_incident_task(run: &RunView, within: impl Fn(&TaskView) -> bool) -> Option<&TaskView> {
    let post_or_burn = |task: &TaskView| matches!(task.kind.as_str(), "post" | "remux" | "burn");
    run.tasks
        .iter()
        .find(|task| {
            post_or_burn(task)
                && incident_task_state_broken(task)
                && within(task)
                && incident_task_retryable(run, task)
        })
        .or_else(|| {
            run.tasks.iter().find(|task| {
                task.kind == "finalize"
                    && incident_task_state_broken(task)
                    && within(task)
                    && incident_task_retryable(run, task)
            })
        })
        .or_else(|| {
            run.tasks
                .iter()
                .find(|task| post_or_burn(task) && incident_task_state_broken(task) && within(task))
        })
        .or_else(|| {
            run.tasks
                .iter()
                .find(|task| task.kind == "merge" && task.state == "failed" && within(task))
        })
        .or_else(|| {
            run.tasks.iter().find(|task| {
                task.kind == "finalize" && incident_task_state_broken(task) && within(task)
            })
        })
}

/// 同一 Run 里可能同时有收尾失败和后处理失败。后处理失败通常更可操作
/// （可以直接重试），先选它；只有没有后处理失败时才回落到收尾任务。
#[cfg(test)]
fn incident_task(run: &RunView) -> Option<&TaskView> {
    pick_incident_task(run, |_| true)
}

/// 先限定 24 小时窗口与有效失败状态，再按场次挑代表，避免旧片段失败遮住同场近期失败。
fn incident_task_recent(run: &RunView, now: i64) -> Option<&TaskView> {
    let cutoff = now.saturating_sub(DAY_SECS);
    pick_incident_task(run, |task| {
        task.finished_at.unwrap_or(task.started_at) >= cutoff
    })
}

/// 额外关注 Run 判据：近 24 小时失败场次（failed_recently），或仍有近 24 小时任务失败/中断入口。
fn run_needs_attention(run: &RunView, now: i64) -> bool {
    if run.failed_recently {
        return true;
    }
    if !matches!(run.state.as_str(), "failed" | "partial" | "interrupted") {
        return false;
    }
    incident_task_recent(run, now).is_some()
}

// 聚合入口需要同时拿到历史、会话、房间、监控状态与凭据。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_incidents(
    history: &[RunView],
    sessions: &[RecordSession],
    rooms: &HashMap<String, RoomRecord>,
    statuses: &MonitorStatusMap,
    credentials: &[CredentialInfo],
    ffmpeg_path: Option<&str>,
    media_root: &Path,
    now: i64,
) -> Vec<Incident> {
    let monitor = MonitorContext {
        enabled: Some(true),
        interval_secs: Some(30),
    };
    let registered = registered_platforms();
    build_incidents_for_runs(
        history.iter(),
        sessions,
        rooms,
        statuses,
        credentials,
        ffmpeg_path,
        media_root,
        crate::disk::free_bytes(media_root),
        now,
        monitor,
        &registered,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_incidents_for_runs<'a>(
    runs: impl IntoIterator<Item = &'a RunView>,
    sessions: &[RecordSession],
    rooms: &HashMap<String, RoomRecord>,
    statuses: &MonitorStatusMap,
    credentials: &[CredentialInfo],
    ffmpeg_path: Option<&str>,
    media_root: &Path,
    disk_free: Option<u64>,
    now: i64,
    monitor: MonitorContext,
    registered_platforms: &[String],
) -> Vec<Incident> {
    let mut incidents: Vec<Incident> = Vec::new();
    let mut failed_task_sessions: HashSet<String> = HashSet::new();
    let statuses = statuses
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();

    for run in runs {
        if !matches!(run.state.as_str(), "failed" | "partial" | "interrupted") {
            continue;
        }
        // 后处理/收尾任务被上次退出打断时，工作确实没有完成，也要给出重试入口。
        // 录制任务的中断由 session 自身表达，不能当成后处理失败去重试。
        if let Some(task) = incident_task_recent(run, now) {
            let at = task.finished_at.unwrap_or(task.started_at);
            // 以失败任务自身的时间过滤，而不是 Run 的最后活动时间：后来一次
            // 成功导出不能把几天前的失败重新算进“24 小时异常”。
            if at < now - DAY_SECS {
                continue;
            }
            if let Some(session_id) = task.session_id.as_deref() {
                failed_task_sessions.insert(session_id.to_string());
            }
            let mut detail = task.message.clone();
            crate::i18n::localize_task_message(&mut detail);
            let post_retry_allowed = matches!(task.kind.as_str(), "post" | "remux")
                && task.session_id.is_some()
                && task.post_retry_eligible.unwrap_or_else(|| {
                    task.session_id.as_deref().is_some_and(|sid| {
                        sessions
                            .iter()
                            .find(|session| session.id == sid)
                            .is_some_and(|session| post_retry_eligible(session, false))
                    })
                });
            let action =
                if task.kind == "finalize" && task.session_id.is_some() && run.finalize_retry_ready
                {
                    "retry_finalize"
                } else if task.kind == "finalize" {
                    // 清单已消费，没有可重试的收尾工作，只看详情即可。
                    "open_task"
                } else if task.kind == "burn" && task.session_id.is_some() {
                    "retry_burn"
                } else if post_retry_allowed {
                    "retry_post"
                } else {
                    "open_task"
                };
            incidents.push(Incident {
                id: format!("task:{}", task.id),
                code: "task_failed".into(),
                severity: "error".into(),
                scope: "task".into(),
                platform: run.room.as_ref().map(|room| room.platform.clone()),
                room_id: task.room_id.clone(),
                task_id: Some(task.id.clone()),
                title: task.title.clone(),
                detail,
                at,
                action: action.into(),
            });
        }
    }

    // 录制失败按组去重：先筛选真实失败、近 24 小时且未被同场任务异常覆盖的成员，
    // 再选结束时间最新的片段。长录制可能超过 24 小时，是否「最近」看结束时间。
    let cutoff = now.saturating_sub(DAY_SECS);
    let mut latest_record_failures: HashMap<String, (&RecordSession, i64)> = HashMap::new();
    for session in sessions {
        let record_failed = session.status == "failed"
            || (session.status == "aborted" && session.reason.as_deref() != Some("app_exit"));
        if !record_failed || failed_task_sessions.contains(&session.id) {
            continue;
        }
        let failed_at = session.ended_at.unwrap_or(session.started_at);
        if failed_at < cutoff {
            continue;
        }
        let group_key = session_group_key(session);
        let replace = latest_record_failures
            .get(&group_key)
            .is_none_or(|(current, current_at)| {
                (failed_at, session.started_at, session.id.as_str())
                    > (*current_at, current.started_at, current.id.as_str())
            });
        if replace {
            latest_record_failures.insert(group_key, (session, failed_at));
        }
    }
    let mut record_failures: Vec<(&RecordSession, i64)> =
        latest_record_failures.into_values().collect();
    record_failures.sort_by(|(a, at_a), (b, at_b)| at_b.cmp(at_a).then_with(|| a.id.cmp(&b.id)));
    for (session, failed_at) in record_failures {
        let mut detail = session.error.clone();
        crate::i18n::localize_task_message(&mut detail);
        incidents.push(Incident {
            id: format!("record:{}", session.id),
            code: "record_failed".into(),
            severity: "error".into(),
            scope: "record".into(),
            platform: rooms
                .get(&session.room_id)
                .map(|room| room.platform.clone()),
            room_id: Some(session.room_id.clone()),
            task_id: None,
            title: session
                .quality
                .clone()
                .unwrap_or_else(|| session.id.clone()),
            detail,
            at: failed_at,
            // 已移除（或已不存在）的房间无法被监控页打开，转向所在 Run 的任务详情。
            action: if rooms
                .get(&session.room_id)
                .is_none_or(|room| room.removed_at.is_some())
            {
                "open_task".into()
            } else {
                "open_room".into()
            },
        });
    }

    if monitor.enabled == Some(true) {
        for status in statuses.values().filter(|status| status.backoff) {
            // 已移除 / 暂停监控的房间不应该继续占着「需要处理」；旧退避也不再提示。
            let Some(room) = rooms.get(&status.room_id) else {
                continue;
            };
            if room.removed_at.is_some()
                || room.monitor_paused
                || !registered_platforms.contains(&room.platform)
            {
                continue;
            }
            let at = status.last_checked_at.unwrap_or(now);
            if now - at > DAY_SECS {
                continue;
            }
            let mut detail = status.last_outcome.clone();
            crate::i18n::localize_task_message(&mut detail);
            incidents.push(Incident {
                id: format!("backoff:{}", status.room_id),
                code: "monitor_backoff".into(),
                severity: "warn".into(),
                scope: "monitor".into(),
                platform: Some(room.platform.clone()),
                room_id: Some(status.room_id.clone()),
                task_id: None,
                title: String::new(),
                detail,
                at,
                action: "open_room".into(),
            });
        }
    }

    for credential in credentials.iter().filter(|credential| {
        credential.status == "expired" && registered_platforms.contains(&credential.platform)
    }) {
        incidents.push(Incident {
            id: format!("auth:{}", credential.platform),
            code: "login_expired".into(),
            severity: "error".into(),
            scope: "platform".into(),
            platform: Some(credential.platform.clone()),
            room_id: None,
            task_id: None,
            title: credential.platform.clone(),
            detail: None,
            at: credential.updated_at,
            action: "open_account".into(),
        });
    }

    if ffmpeg_path.is_none() {
        incidents.push(Incident {
            id: "system:ffmpeg".into(),
            code: "ffmpeg_missing".into(),
            severity: "error".into(),
            scope: "system".into(),
            platform: None,
            room_id: None,
            task_id: None,
            title: "ffmpeg".into(),
            detail: None,
            at: now,
            action: "open_storage".into(),
        });
    }

    if let Some(free) = disk_free {
        if free < 1024 * 1024 * 1024 {
            incidents.push(Incident {
                id: "system:disk".into(),
                code: "disk_low".into(),
                severity: "warn".into(),
                scope: "system".into(),
                platform: None,
                room_id: None,
                task_id: None,
                title: media_root.display().to_string(),
                detail: Some(free.to_string()),
                at: now,
                action: "open_storage".into(),
            });
        }
    }

    // 同一个 id 只留一条：tasks 与 history 可能把同一次失败投影到两个来源。
    let mut seen = HashSet::new();
    incidents.retain(|incident| seen.insert(incident.id.clone()));
    incidents.sort_by(|a, b| {
        severity_rank(&a.severity)
            .cmp(&severity_rank(&b.severity))
            .then_with(|| b.at.cmp(&a.at))
    });
    // 不要把「需要处理」硬截断成 8 条：计数和列表必须一致，否则用户会以为
    // 已经处理完，实际仍有被隐藏的失败/中断任务。
    incidents
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "error" => 0,
        "warn" => 1,
        _ => 2,
    }
}

fn task_view(task: &omnirec_ipc::TaskRecord) -> TaskView {
    let (clip_index, queue) = parse_task_id(&task.id, &task.kind);
    // 旧版本把收尾任务记成 kind=post + `job:` 前缀。前端按 kind 区分
    // 「重试收尾」和「重试后处理」，不归一化会把旧收尾失败显示成后处理失败，
    // 点下去只会报「没有可处理的源文件」。
    let kind = if is_finalize(task) {
        "finalize"
    } else {
        task.kind.as_str()
    };
    let mut message = task.message.clone();
    crate::i18n::localize_task_message(&mut message);
    TaskView {
        id: task.id.clone(),
        kind: kind.into(),
        title: task.title.clone(),
        detail: task.detail.clone(),
        state: task.state.clone(),
        stage: task.stage.clone(),
        percent: task.percent,
        message,
        session_id: task.session_id.clone(),
        room_id: task.room_id.clone(),
        started_at: task.started_at,
        finished_at: task.finished_at,
        clip_index,
        clip_count: 0,
        queue,
        queued_at: task.queued_at,
        post_retry_eligible: None,
    }
}

/// 从 post::run 的 id 恢复会话内的局部片号与队列。普通自动任务和清单恢复任务
/// 分别是 auto:{session}:{index}、auto:{session}:manifest:{uuid}:{index}。
fn parse_task_id(id: &str, kind: &str) -> (Option<u32>, String) {
    if id.starts_with("auto:") {
        return (
            auto_post_id(id).and_then(|(_, index)| index.checked_add(1)),
            "auto".into(),
        );
    }
    if id.starts_with("manual:") {
        return (None, "manual".into());
    }
    if kind == "merge" {
        return (None, "merge".into());
    }
    if kind == "record" {
        return (None, "record".into());
    }
    (None, "manual".into())
}

/// app_exit 中断场次在收尾清单已消费且成品/后处理完整落库后的状态：
/// 保留中断语义，但不再把历史收尾失败当作当前失败。
fn recovered_app_exit_settled(session: &RecordSession) -> bool {
    session.status == "aborted"
        && session.reason.as_deref() == Some("app_exit")
        && session.post_state == "done"
        && session.post_error.is_none()
        && session.file_size > 0
        && session
            .file_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
}

/// 分割录制的片段共享 group_id（首片段 id）；普通录制回退到自己的 id。
fn session_group_key(session: &RecordSession) -> String {
    session
        .group_id
        .clone()
        .unwrap_or_else(|| session.id.clone())
}

/// 一场直播里优先拿失败/异常片段做代表，否则取最后一个结束的片段。
fn group_representative(members: &[RecordSession]) -> Option<RecordSession> {
    members
        .iter()
        .find(|session| {
            session.status == "failed"
                || (session.status == "aborted" && session.reason.as_deref() != Some("app_exit"))
        })
        .cloned()
        .or_else(|| {
            members
                .iter()
                .max_by_key(|session| session.ended_at.unwrap_or(session.started_at))
                .cloned()
        })
}

fn is_finalize(task: &omnirec_ipc::TaskRecord) -> bool {
    task.kind == "finalize" || (task.kind == "post" && task.id.starts_with("job:"))
}

/// 只有真正在占用槽位/进程的任务才算 active；排队中的任务由 has_queued 单独表达。
fn is_active(task: &TaskView) -> bool {
    task.state == "running"
}

fn room_of(db: &Db, cache: &mut HashMap<String, RoomRecord>, room_id: &str) -> Option<RoomRecord> {
    if let Some(room) = cache.get(room_id) {
        return Some(room.clone());
    }
    match db.get_room(room_id) {
        Ok(Some(room)) => {
            cache.insert(room_id.to_string(), room.clone());
            Some(room)
        }
        _ => None,
    }
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|dur| dur.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod segment_post_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, kind: &str, state: &str, clip: Option<u32>) -> TaskView {
        TaskView {
            id: id.into(),
            kind: kind.into(),
            title: id.into(),
            detail: None,
            state: state.into(),
            stage: Some(state.into()),
            percent: if state == "running" { 40 } else { 0 },
            message: None,
            session_id: Some("session-1".into()),
            room_id: Some("room-1".into()),
            started_at: 100,
            finished_at: None,
            clip_index: clip,
            clip_count: 0,
            queue: "auto".into(),
            queued_at: if state == "queued" { Some(100) } else { None },
            post_retry_eligible: None,
        }
    }

    fn draft(tasks: Vec<TaskView>) -> RunDraft {
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.tasks = tasks;
        draft
    }

    #[test]
    #[ignore = "P2-05 性能模拟，按需运行"]
    fn p2_05_task_center_page_with_two_thousand_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "omnirec-task-center-bench-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("bench.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('room','bilibili','1','test','host','title',0,0);
             WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM seq WHERE n < 1999)
             INSERT INTO record_session (id,room_id,started_at,ended_at,status,file_path,file_size,duration_ms)
             SELECT printf('s%04d',n),'room',100000+n,100100+n,'finished',printf('/tmp/s%04d.mp4',n),1000,30000 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM seq WHERE n < 49999)
             INSERT INTO task_history (id,kind,title,state,session_id,room_id,started_at,finished_at)
             SELECT printf('t%05d',n),'post','task','done',printf('s%04d',n % 2000),'room',100000+n,100100+n FROM seq;",
        )
        .unwrap();
        let since = crate::db::now_ts() - DAY_SECS;
        for round in 0..3 {
            let started = std::time::Instant::now();
            let page = db.task_center_page_with_attention(100, &[], since).unwrap();
            eprintln!(
                "round {round}: task_center_page_with_attention {:?}, sessions={}, tasks={}, attention_sessions={}, attention_tasks={}",
                started.elapsed(),
                page.sessions.len(),
                page.tasks.len(),
                page.attention_sessions.len(),
                page.attention_tasks.len()
            );
        }
        let started = std::time::Instant::now();
        let manifests = db.split_manifest_groups().unwrap();
        eprintln!(
            "split_manifest_groups {:?}, groups={}",
            started.elapsed(),
            manifests.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_has_more_counts_truncated_standalone_tasks() {
        assert!(!history_has_more(100, 100, 100, 100));
        assert!(
            history_has_more(105, 100, 100, 100),
            "独立合并任务被截断时也要显示加载更多"
        );
        assert!(
            history_has_more(150, 100, 100, 100),
            "录像场次本身被截断时仍要保持原判断"
        );
    }

    #[test]
    fn newer_failed_attempt_is_not_downgraded_to_partial_by_old_done() {
        let mut older = task("manual:session-1:1", "remux", "done", None);
        older.started_at = 100;
        older.finished_at = Some(150);
        let mut newer = task("manual:session-1:2", "remux", "failed", None);
        newer.started_at = 200;
        newer.finished_at = Some(250);
        let run = finish_run(draft(vec![older, newer]), 300);
        assert_eq!(run.state, "failed");
        assert_eq!(
            run.tasks.len(),
            2,
            "旧 done 保留作审计，但不能把最新失败稀释成 partial"
        );
    }

    #[test]
    fn old_failure_time_is_not_replaced_by_recent_success() {
        let mut failed = task("manual:session-1:1", "burn", "failed", None);
        failed.started_at = 100;
        failed.finished_at = Some(150);
        let mut done = task("manual:session-1:2", "danmaku", "done", None);
        done.started_at = 200;
        done.finished_at = Some(250);
        let now = 150 + DAY_SECS + 1;
        assert!(finish_run(draft(vec![failed.clone(), done.clone()]), now - 1).failed_recently);
        let run = finish_run(draft(vec![failed, done]), now);
        assert_eq!(run.ended_at, Some(250));
        assert!(!run.failed_recently);
    }

    #[test]
    fn parses_clip_index_and_queue_from_task_id() {
        assert_eq!(
            parse_task_id("auto:sess:0", "post"),
            (Some(1), "auto".into())
        );
        assert_eq!(
            parse_task_id("auto:sess:2", "post"),
            (Some(3), "auto".into())
        );
        assert_eq!(
            parse_task_id("auto:sess:recover", "post"),
            (None, "auto".into())
        );
        assert_eq!(
            parse_task_id("manual:sess", "remux"),
            (None, "manual".into())
        );
        assert_eq!(parse_task_id("merge:room", "merge"), (None, "merge".into()));
    }

    #[test]
    fn queued_post_wins_over_a_still_running_finalize_holder() {
        // 收尾父任务会一直挂到本场所有片段的后处理结束；第二个自动后处理在排队时，
        // 不能因为 finalizing 还亮着就把它吞掉。
        let mut d = draft(vec![task("auto:sess:0", "post", "queued", Some(1))]);
        d.finalizing = true;
        let run = finish_run(d, 200);
        assert_eq!(run.state, "queued");
        assert_eq!(run.stage, "queued");
    }

    #[test]
    fn recording_session_with_a_finalize_task_is_not_reported_as_recording() {
        // 收尾父任务存在时，DB 里的 session.status 仍是 recording（直到后处理结束），
        // 任务页不能因此把整条 Run 继续画成录制中，否则排队任务永远不可见。
        let mut session = recorded_session("pending");
        session.status = "recording".into();
        let finalize = task("finalize:sess", "finalize", "running", None);
        let mut d = draft(vec![
            finalize.clone(),
            task("auto:sess:0", "post", "queued", Some(1)),
        ]);
        d.finalize_tasks = vec![finalize];
        d.session = Some(session);
        d.finalizing = true;
        let run = finish_run(d, 200);
        assert_eq!(run.state, "queued");
        assert_eq!(run.stage, "queued");
    }

    #[test]
    fn queued_task_states_a_queued_run() {
        let run = finish_run(
            draft(vec![task("auto:sess:0", "post", "queued", Some(1))]),
            200,
        );
        assert_eq!(run.state, "queued");
        assert_eq!(run.stage, "queued");
        // 排队不是「运行中」，否则任务页会把它画成有进度的活动 Run。
        assert!(run.tasks.iter().all(|task| !is_active(task)));
    }

    fn record(id: &str, kind: &str) -> omnirec_ipc::TaskRecord {
        omnirec_ipc::TaskRecord {
            id: id.into(),
            kind: kind.into(),
            title: id.into(),
            detail: None,
            state: "running".into(),
            percent: 0,
            stage: Some("finalizing".into()),
            message: None,
            session_id: Some("session-1".into()),
            room_id: Some("room-1".into()),
            started_at: 100,
            queued_at: Some(100),
            started_running_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn finalize_tasks_are_recognized_and_never_listed_as_post_work() {
        assert!(is_finalize(&record("finalize:session-1", "finalize")));
        assert_eq!(task_view(&record("job:legacy", "post")).kind, "finalize");
        assert_eq!(task_view(&record("auto:sess:0", "post")).kind, "post");
        // 旧版本把收尾父任务写成 post + job: 前缀，升级后仍要识别。
        assert!(is_finalize(&record("job:legacy", "post")));
        // 片段后处理必须继续作为独立任务显示。
        assert!(!is_finalize(&record("auto:sess:0", "post")));
    }

    #[test]
    fn clip_count_uses_the_highest_clip_index() {
        let run = finish_run(
            draft(vec![
                task("auto:sess:0", "post", "done", Some(1)),
                task("auto:sess:2", "post", "running", Some(3)),
            ]),
            200,
        );
        assert_eq!(run.state, "running");
        assert!(run.tasks.iter().all(|task| task.clip_count == 3));
        // 任务按片段序号排，详情里不会先看到第三段。
        let clips: Vec<_> = run
            .tasks
            .iter()
            .filter_map(|task| task.clip_index)
            .collect();
        assert_eq!(clips, vec![1, 3]);
    }

    #[test]
    fn automatic_clip_numbers_follow_the_current_session_base_after_upgrade_and_split() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let snapshot = || {
            build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                10,
            )
            .unwrap()
            .history
            .remove(0)
        };
        let clips = |run: &RunView| {
            run.tasks
                .iter()
                .map(|task| (task.id.clone(), task.clip_index, task.clip_count))
                .collect::<Vec<_>>()
        };
        let source = test_media_path("upgraded.flv").replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','host','title',0,0);
             INSERT INTO record_session(id,room_id,group_id,clip_index,started_at,ended_at,status,file_size,source_path,post_state)
             VALUES ('a','r','a',0,10,20,'finished',100,NULL,'done'),
                    ('b','r','a',1,30,40,'finished',100,'{source}','failed');
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES ('auto:a:0','post','A','done','a','r',31,32),
                    ('auto:b:0','post','B','failed','b','r',41,42);"
        )).unwrap();
        let run = snapshot();
        assert_eq!(
            clips(&run),
            [
                ("auto:a:0".into(), Some(1), 2),
                ("auto:b:0".into(), Some(2), 2)
            ]
        );
        let failure = &run.tasks[1];
        assert_eq!(failure.session_id.as_deref(), Some("b"));
        assert_eq!(failure.post_retry_eligible, Some(true));
        assert_eq!(failure.clip_index, Some(run.clips[1].clip_index));

        // A 的后续分段延迟登记，B 的首段和其后分段都要随之顺延。
        db.shift_group_clip_indices_if_needed("a", 0, 1, &[])
            .unwrap();
        assert_eq!(clips(&snapshot())[1], ("auto:b:0".into(), Some(3), 3));
        db.exec_batch_for_test(
            "INSERT INTO record_session(id,room_id,group_id,clip_index,started_at,ended_at,status,file_size,post_state)
             VALUES ('a1','r','a',1,20,30,'finished',100,'done'),
                    ('b1','r','a',3,40,50,'finished',100,'done'),
                    ('b2','r','a',4,50,60,'finished',100,'failed');
             UPDATE record_session SET post_state='done' WHERE id='b';
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES ('auto:a:1','post','A1','done','a','r',51,52),
                    ('auto:b:manifest:uuid:1','post','B1','done','b','r',61,62),
                    ('manual:b:retry:uuid','post','B','done','b','r',71,72);"
        ).unwrap();
        let run = snapshot();
        assert_eq!(
            clips(&run),
            [
                ("auto:a:0".into(), Some(1), 5),
                ("auto:a:1".into(), Some(2), 5),
                ("manual:b:retry:uuid".into(), Some(3), 5),
                ("auto:b:manifest:uuid:1".into(), Some(4), 5),
                ("post:b2".into(), Some(5), 5),
            ]
        );
        assert_eq!(run.tasks[2].session_id.as_deref(), Some("b"));
        assert_eq!(run.tasks[4].session_id.as_deref(), Some("b2"));

        // 逐片段删除可能只移除前段，剩余行不重排，分母仍需容纳原来最大的片号。
        db.delete_session("a").unwrap();
        let remaining = snapshot();
        assert_eq!(remaining.clips.len(), 4);
        assert_eq!(remaining.clips[0].clip_index, 2);
        assert!(remaining.tasks.iter().all(|task| task.clip_count == 5));
        assert_eq!(remaining.tasks.last().unwrap().clip_index, Some(5));
    }

    #[test]
    fn queued_split_preserves_cancel_session_and_offset_with_missing_earlier_members() {
        let mut head = recorded_session("pending");
        head.group_id = Some("group".into());
        head.clip_index = 2;
        let mut queued = record("auto:session-1:1", "post");
        queued.state = "queued".into();
        let mut draft = draft(vec![task_view(&queued)]);
        draft.sessions = vec![head];
        let run = finish_run(draft, 300);
        assert_eq!(run.clips[0].clip_index, 3);
        let task = &run.tasks[0];
        assert_eq!((task.clip_index, task.clip_count), (Some(4), 4));
        assert_eq!(task.session_id, queued.session_id);
        assert_eq!(task.id, queued.id);
    }

    #[test]
    fn recording_session_without_active_task_keeps_record_stage_active() {
        let mut session = recorded_session("source");
        session.status = "recording".into();
        session.ended_at = None;
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.session = Some(session);
        let run = finish_run(draft, 200);

        assert_eq!(run.state, "recording");
        assert_eq!(run.stages[0].state, "active");
        assert_eq!(run.stages[1].state, "pending");
    }

    #[test]
    fn recording_duration_uses_media_progress_and_does_not_grow_while_waiting() {
        let mut session = recorded_session("source");
        session.status = "recording".into();
        session.ended_at = None;
        // 实际墙钟走了 600 秒，但断流等待后有效媒体只有 180 秒。
        let mut live = RunDraft::new("session:session-1".into());
        live.started_at = 100;
        live.session = Some(session.clone());
        live.live_duration_ms = Some(Some(180_000));
        let waiting = finish_run(live, 700);
        assert_eq!(waiting.state, "recording");
        assert_eq!(waiting.duration_ms, 180_000);

        // 刚起播还没有有效写入：显示 0，不累计文件头/建连时间。
        let mut starting = RunDraft::new("session:session-1".into());
        starting.started_at = 100;
        starting.session = Some(session.clone());
        starting.live_duration_ms = Some(None);
        assert_eq!(finish_run(starting, 160).duration_ms, 0);

        // 活动快照已摘掉、库行仍为 recording（收尾中）：保持旧展示，入库后由实际时长覆盖。
        let mut finalizing = RunDraft::new("session:session-1".into());
        finalizing.started_at = 100;
        finalizing.session = Some(session);
        assert_eq!(finish_run(finalizing, 200).duration_ms, 100_000);
    }

    #[test]
    fn timeout_finished_sessions_are_done_with_effective_duration_and_not_failed() {
        for reason in ["network_wait_timeout", "proxy_repair_timeout"] {
            let mut session = recorded_session("source");
            session.status = "finished".into();
            session.reason = Some(reason.into());
            session.started_at = 100;
            session.ended_at = Some(700);
            session.duration_ms = 180_000;
            session.file_size = 2_000_000;
            let mut d = RunDraft::new("session:session-1".into());
            d.started_at = 100;
            d.ended_at = Some(700);
            d.session = Some(session);
            let run = finish_run(d, 900);
            assert_eq!(run.state, "done", "{reason} 必须按正常收尾处理");
            assert_eq!(run.duration_ms, 180_000);
            assert_eq!(run.stages[0].state, "done");
            assert_eq!(run.stages[1].state, "done");
            assert!(!run.failed_recently, "等待超时不算失败任务");
        }
    }

    #[test]
    fn interrupted_finished_sessions_are_done_and_not_failed() {
        // 未确认下播但文件可用：历史/清单是 finished/stream_interrupted，任务中心按正常完成展示。
        let mut session = recorded_session("source");
        session.status = "finished".into();
        session.reason = Some("stream_interrupted".into());
        session.started_at = 100;
        session.ended_at = Some(700);
        session.duration_ms = 180_000;
        session.file_size = 2_000_000;
        let mut d = RunDraft::new("session:session-1".into());
        d.started_at = 100;
        d.ended_at = Some(700);
        d.session = Some(session);
        let run = finish_run(d, 900);
        assert_eq!(run.state, "done");
        assert_eq!(run.duration_ms, 180_000);
        assert_eq!(run.bytes, 2_000_000);
        assert_eq!(run.stages[0].state, "done");
        assert_eq!(run.stages[1].state, "done");
        assert!(!run.failed_recently, "未确认中断不是失败任务");
        assert!(!run.finalize_retry_ready);
    }

    #[test]
    fn grouped_clips_aggregate_bytes_duration_and_end() {
        let mut first = recorded_session("done");
        first.group_id = Some("group-1".into());
        first.file_size = 1_000_000;
        first.duration_ms = 600_000;
        first.started_at = 100;
        first.ended_at = Some(700);
        let mut second = first.clone();
        second.id = "session-2".into();
        second.clip_index = 1;
        second.file_size = 2_000_000;
        second.duration_ms = 700_000;
        second.started_at = 700;
        second.ended_at = Some(1_400);

        let mut draft = RunDraft::new("session:group-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(1_400);
        draft.session = Some(second.clone());
        draft.sessions = vec![first, second];
        let run = finish_run(draft, 1_500);

        assert_eq!(run.state, "done");
        assert_eq!(run.bytes, 3_000_000);
        assert_eq!(run.duration_ms, 1_300_000);
        assert_eq!(run.ended_at, Some(1_400));
    }

    #[test]
    fn aborted_disk_full_is_a_failed_run_and_record_stage() {
        let mut session = recorded_session("source");
        session.status = "aborted".into();
        session.reason = Some("disk_full".into());
        session.file_size = 3_000_000;
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "failed");
        assert_eq!(run.stages[0].state, "failed");
        assert_eq!(run.stages[1].state, "failed");
        // 已经写进库的字节还在，入库只能算部分完成，不能显示成完成。
        assert_eq!(run.stages[3].state, "partial");
    }

    #[test]
    fn latest_finalize_task_wins_over_an_older_failure() {
        let mut failed = task("finalize:session-1", "finalize", "failed", None);
        failed.started_at = 100;
        failed.finished_at = Some(150);
        failed.message = Some("合并失败".into());
        let mut retried = task("finalize:session-1:retry", "finalize", "done", None);
        retried.started_at = 200;
        retried.finished_at = Some(250);

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(recorded_session("done"));
        draft.finalize_tasks = vec![failed, retried];
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "done");
        assert_eq!(run.stages[1].state, "done");
        // 只把最新一次收尾尝试放进详情，旧失败仍留在 task_history。
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].kind, "finalize");
        assert_eq!(run.tasks[0].state, "done");
    }

    #[test]
    fn stale_finalize_failure_on_finished_session_is_not_retryable() {
        let mut failed = task("finalize:session-1", "finalize", "interrupted", None);
        failed.session_id = Some("session-1".into());
        failed.started_at = 100;
        failed.finished_at = Some(150);

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(recorded_session("done"));
        draft.finalize_tasks = vec![failed.clone()];
        let run = finish_run(draft, 300);

        // 场次已 finished：产物和历史都落库了，收尾任务的残留失败不能污染 Run。
        assert_eq!(run.state, "done");
        assert_eq!(run.stages[1].state, "done");
        assert!(run.tasks.is_empty());
        assert!(!run.finalize_retry_ready);

        // 同一条收尾任务落在未完成的场次上时，才是真的可以恢复。
        let mut broken = recorded_session("pending");
        broken.status = "failed".into();
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(broken);
        draft.finalize_tasks = vec![failed];
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 300);
        assert!(run.finalize_retry_ready);
        assert_eq!(incident_task(&run).unwrap().kind, "finalize");
    }

    #[test]
    fn stale_finalize_failure_is_cleared_only_when_every_group_member_finished() {
        let mut failed = task("finalize:session-1", "finalize", "failed", None);
        failed.session_id = Some("session-1".into());
        failed.finished_at = Some(150);

        let mut first = recorded_session("done");
        first.id = "session-1".into();
        let mut second = recorded_session("done");
        second.id = "session-2".into();
        second.group_id = Some("session-1".into());
        second.clip_index = 1;

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(first.clone());
        draft.sessions = vec![first.clone(), second.clone()];
        draft.finalize_tasks = vec![failed.clone()];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "done");
        assert!(run.tasks.is_empty());
        assert!(!run.finalize_retry_ready);

        // 分组里还有片段没 finished：收尾确实没完成，必须保留失败与重试入口。
        second.status = "failed".into();
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(first);
        draft.sessions = vec![recorded_session("done"), second];
        draft.finalize_tasks = vec![failed];
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "failed");
        assert_eq!(run.stages[1].state, "failed");
        assert!(run.finalize_retry_ready);
    }

    #[test]
    fn recovered_app_exit_and_converted_finalize_hide_stale_finalize_failure_only_with_evidence() {
        let mut settled = recorded_session("done");
        settled.status = "aborted".into();
        settled.reason = Some("app_exit".into());
        settled.file_size = 1234;
        let mut finalize = task("finalize:session-1", "finalize", "failed", None);
        finalize.session_id = Some("session-1".into());
        finalize.finished_at = Some(150);
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(settled.clone());
        draft.sessions = vec![settled.clone()];
        draft.finalize_tasks = vec![finalize.clone()];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "interrupted");
        assert_eq!(run.stages[1].state, "done");
        assert!(run.tasks.is_empty());
        assert!(!run.failed_recently);
        assert!(!run.finalize_retry_ready);

        // 未完成的 app_exit 场次（例如仅留下空/失败后处理或待处理清单）不能被清掉。
        let mut incomplete = settled.clone();
        incomplete.post_state = "failed".into();
        incomplete.post_error = Some("后处理失败".into());
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(incomplete.clone());
        draft.sessions = vec![incomplete];
        draft.finalize_tasks = vec![finalize.clone()];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "failed");
        assert!(run
            .tasks
            .iter()
            .any(|task| task.kind == "finalize" && task.state == "failed"));
        assert!(run.failed_recently);

        // 待处理清单仍存在时也不能隐藏真实失败与重试入口。
        let mut pending = RunDraft::new("session:session-1".into());
        pending.started_at = 100;
        pending.ended_at = Some(200);
        pending.session = Some(settled.clone());
        pending.sessions = vec![settled.clone()];
        pending.finalize_tasks = vec![finalize.clone()];
        pending.finalize_manifest_ready = true;
        let run = finish_run(pending, 300);
        assert_eq!(run.state, "failed");
        assert!(run
            .tasks
            .iter()
            .any(|task| task.kind == "finalize" && task.state == "failed"));
        assert!(run.finalize_retry_ready);

        // 分组内所有片段都满足恢复证据才清退旧收尾失败；同组其他失败仍保留。
        let mut first = settled.clone();
        first.id = "session-1".into();
        first.group_id = Some("session-1".into());
        let mut second = settled.clone();
        second.id = "session-2".into();
        second.group_id = Some("session-1".into());
        second.clip_index = 1;
        let mut group_finalize = task("finalize:session-1", "finalize", "failed", None);
        group_finalize.session_id = Some("session-1".into());
        group_finalize.finished_at = Some(150);
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(second.clone());
        draft.sessions = vec![first.clone(), second.clone()];
        draft.finalize_tasks = vec![group_finalize.clone()];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "interrupted");
        assert!(run.tasks.is_empty());
        second.post_state = "failed".into();
        second.post_error = Some("第二段后处理失败".into());
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(second.clone());
        draft.sessions = vec![first, second];
        draft.finalize_tasks = vec![group_finalize];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "failed");
        assert!(run
            .tasks
            .iter()
            .any(|task| task.kind == "finalize" && task.state == "failed"));

        // 旧版恢复后的 finished/stream_interrupted 场次保留中断原因，旧收尾失败不再展示。
        let mut legacy = recorded_session("done");
        legacy.reason = Some("stream_interrupted".into());
        legacy.file_size = 4321;
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(legacy.clone());
        draft.sessions = vec![legacy];
        draft.finalize_tasks = vec![finalize];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "done");
        assert!(run.tasks.is_empty());
        assert!(!run.failed_recently);
        assert!(!run.finalize_retry_ready);

        // 掉盘/磁盘满或采集失败保持失败与旧收尾任务可见。
        for (status, reason) in [
            ("aborted", "disk_full"),
            ("aborted", "disk_lost"),
            ("failed", "error"),
        ] {
            let mut negative = recorded_session("done");
            negative.status = status.into();
            negative.reason = Some(reason.into());
            negative.file_size = 4321;
            let mut finalize = task("finalize:session-1", "finalize", "failed", None);
            finalize.session_id = Some("session-1".into());
            finalize.finished_at = Some(150);
            let mut draft = RunDraft::new("session:session-1".into());
            draft.started_at = 100;
            draft.ended_at = Some(200);
            draft.session = Some(negative.clone());
            draft.sessions = vec![negative];
            draft.finalize_tasks = vec![finalize];
            let run = finish_run(draft, 300);
            assert_eq!(run.state, "failed", "{status}/{reason}");
            assert!(
                run.tasks
                    .iter()
                    .any(|task| task.kind == "finalize" && task.state == "failed"),
                "{status}/{reason}"
            );
        }
    }

    #[test]
    fn task_center_pending_and_24h_failure_clear_after_finalize_recovery_and_preserve_negatives() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session
               (id,room_id,started_at,ended_at,status,reason,file_path,file_size,post_mode,post_state,error)
             VALUES
               ('app','r',{0},{1},'aborted','app_exit','/tmp/app.flv',100,'source','done',NULL),
               ('legacy','r',{0},{1},'finished','stream_interrupted','/tmp/legacy.flv',200,'source','done',NULL),
               ('disk','r',{0},{1},'aborted','disk_full','/tmp/disk.flv',300,'source','done','磁盘不足'),
               ('postfail','r',{0},{1},'finished','stopped','/tmp/post.flv',400,'convert','failed',NULL);
             INSERT INTO task_history
               (id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
               ('finalize:app','finalize','app','failed',0,'finalize','检查中止','app','r',{2},{3}),
               ('finalize:legacy','finalize','legacy','failed',0,'finalize','收尾中止','legacy','r',{2},{3}),
               ('finalize:disk','finalize','disk','failed',0,'finalize','磁盘已满','disk','r',{2},{3}),
               ('auto:postfail:0','post','转封装','failed',40,'post','后处理失败','postfail','r',{2},{3});",
            now - 500,
            now - 100,
            now - 300,
            now - 200,
        ))
        .unwrap();
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert_eq!(
            center.summary.failed, 2,
            "仅磁盘满与独立后处理失败进入近24h失败"
        );
        assert!(center.attention_runs.is_empty());
        let find = |id: &str| center.history.iter().find(|run| run.id == id).unwrap();
        let app = find("session:app");
        assert_eq!(app.state, "interrupted");
        assert!(
            app.tasks.is_empty(),
            "恢复后的 app_exit 不应保留旧收尾失败任务"
        );
        assert!(!app.failed_recently && !app.finalize_retry_ready);
        let legacy = find("session:legacy");
        assert_eq!(legacy.state, "done");
        assert!(legacy.tasks.is_empty());
        assert!(!legacy.failed_recently && !legacy.finalize_retry_ready);
        let disk = find("session:disk");
        assert_eq!(disk.state, "failed");
        assert!(disk
            .tasks
            .iter()
            .any(|task| task.kind == "finalize" && task.state == "failed"));
        assert!(disk.failed_recently);
        let postfail = find("session:postfail");
        assert_eq!(postfail.state, "failed");
        assert!(postfail
            .tasks
            .iter()
            .any(|task| task.kind == "post" && task.state == "failed"));
        assert!(postfail.failed_recently);

        let incident_ids: Vec<&str> = center
            .incidents
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert!(incident_ids
            .iter()
            .all(|id| !id.contains("app") && !id.contains("legacy")));
        assert!(incident_ids.contains(&"task:finalize:disk"));
        assert!(incident_ids.contains(&"task:auto:postfail:0"));
        // 同场 finalize 任务已承载磁盘失败说明，record_failed 按组去重不重复计数。
        assert!(center
            .incidents
            .iter()
            .all(|item| item.code != "record_failed"));
        assert!(center
            .incidents
            .iter()
            .any(|item| item.code == "task_failed" && item.id == "task:finalize:disk"));

        // 分页外时，已恢复场次即便仍留有旧的失败任务历史，也不能重新进入待处理。
        db.exec_batch_for_test(&format!(
            "INSERT INTO record_session
               (id,room_id,started_at,ended_at,status,reason,file_path,file_size,post_mode,post_state)
             VALUES ('newer','r',{0},{1},'finished','stopped','/tmp/newer.flv',10,'source','done');",
            now - 20,
            now - 10,
        ))
        .unwrap();
        let paged = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            1,
        )
        .unwrap();
        assert_eq!(paged.history[0].id, "session:newer");
        assert!(paged
            .attention_runs
            .iter()
            .all(|run| run.id != "session:app" && run.id != "session:legacy"));
        assert!(paged
            .attention_runs
            .iter()
            .any(|run| run.id == "session:disk" && run.failed_recently));
        assert!(paged
            .attention_runs
            .iter()
            .any(|run| run.id == "session:postfail" && run.failed_recently));
        assert_eq!(paged.summary.failed, 2);
    }

    #[test]
    fn finalize_retry_requires_a_live_manifest() {
        let mut failed = task("finalize:session-1", "finalize", "failed", None);
        failed.session_id = Some("session-1".into());
        failed.finished_at = Some(150);

        let mut broken = recorded_session("pending");
        broken.status = "failed".into();
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(broken.clone());
        draft.finalize_tasks = vec![failed.clone()];
        // 清单已被清理：即使收尾阶段失败，也不该出现一个点了只会报错的重试入口。
        let run = finish_run(draft, 300);
        assert_eq!(run.stages[1].state, "failed");
        assert!(!run.finalize_retry_ready);

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(broken);
        draft.finalize_tasks = vec![failed];
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 300);
        assert!(run.finalize_retry_ready);
    }

    #[test]
    fn finished_first_clip_with_pending_manifest_still_needs_finalize_retry() {
        let mut draft = RunDraft::new("session:session-1".into());
        draft.session = Some(recorded_session("done"));
        draft.ended_at = Some(200);
        draft.finalize_manifest_ready = true;
        draft
            .finalize_tasks
            .push(task("finalize:session-1", "finalize", "done", None));
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "failed");
        assert_eq!(run.stages[1].state, "failed");
        assert!(run.finalize_retry_ready);
    }

    #[test]
    fn aborted_on_app_exit_is_interrupted_not_failed() {
        let mut session = recorded_session("source");
        session.status = "aborted".into();
        session.reason = Some("app_exit".into());
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "interrupted");
        assert_eq!(run.stages[0].state, "done");
        assert_eq!(run.stages[1].state, "skipped");
        assert_eq!(run.stages[2].state, "skipped");
        assert_eq!(run.stages[3].state, "partial");
    }

    #[test]
    fn interrupted_without_product_fails_commit_instead_of_waiting() {
        let mut session = recorded_session("pending");
        session.status = "aborted".into();
        session.reason = Some("app_exit".into());
        session.file_path = None;
        session.file_size = 0;
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "interrupted");
        assert_eq!(run.stages[2].state, "skipped");
        assert_eq!(run.stages[3].state, "failed");
    }

    #[test]
    fn interrupted_postprocessing_becomes_a_retryable_incident() {
        let mut post = task("auto:sess:0", "post", "interrupted", Some(1));
        post.finished_at = Some(200);
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        // 只有 session 仍处于可重试的后处理状态（failed/cancelled）时，
        // post_retry 才能真正接手被中断的任务；cancelled 不会把 Run 标成 failed。
        draft.session = Some(recorded_session("cancelled"));
        draft.tasks = vec![post];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "interrupted");

        let incidents = build_incidents(
            &[run],
            &[recorded_session("cancelled")],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            300,
        );
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].code, "task_failed");
        assert_eq!(incidents[0].action, "retry_post");
    }

    #[test]
    fn failed_session_post_state_is_not_reported_as_done_without_task_history() {
        let mut session = recorded_session("failed");
        session.post_error = Some("ffmpeg exited 1".into());
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "failed");
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].id, "post:session-1");
        assert_eq!(run.tasks[0].message.as_deref(), Some("ffmpeg exited 1"));
        assert_eq!(run.stages[2].state, "failed");
    }

    #[test]
    fn grouped_missing_post_history_still_reports_failure() {
        let mut failed_clip = recorded_session("failed");
        failed_clip.id = "s1".into();
        failed_clip.group_id = Some("g1".into());
        let mut done_clip = recorded_session("done");
        done_clip.id = "s2".into();
        done_clip.group_id = Some("g1".into());
        done_clip.clip_index = 1;

        let mut draft = RunDraft::new("session:g1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(done_clip.clone());
        draft.sessions = vec![failed_clip, done_clip];
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "failed");
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].session_id.as_deref(), Some("s1"));
        assert_eq!(run.tasks[0].clip_index, Some(1));
    }

    #[test]
    fn failed_finalize_task_is_a_failed_run_and_stage() {
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(recorded_session("source"));
        draft.finalize_failed = true;
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "failed");
        assert_eq!(run.stages[1].state, "failed");
    }

    #[test]
    fn interrupted_finalize_counts_as_recent_failure_when_run_is_failed() {
        let mut session = recorded_session("source");
        session.status = "aborted".into();
        session.reason = Some("app_exit".into());
        let mut draft = draft(Vec::new());
        draft.session = Some(session);
        let mut finalize = task("finalize:session-1", "finalize", "interrupted", None);
        finalize.finished_at = Some(250);
        draft.finalize_tasks.push(finalize);

        let run = finish_run(draft, 250 + DAY_SECS);
        assert_eq!(run.state, "failed");
        assert!(run.failed_recently);
    }

    fn test_media_path(file: &str) -> String {
        std::env::temp_dir()
            .join(file)
            .to_string_lossy()
            .into_owned()
    }

    fn recorded_session(post_state: &str) -> RecordSession {
        RecordSession {
            id: "session-1".into(),
            room_id: "room-1".into(),
            started_at: 100,
            ended_at: Some(200),
            status: "finished".into(),
            reason: Some("stopped".into()),
            media_kind: MediaKind::Recording,
            file_path: Some(test_media_path("a.mp4")),
            file_size: 1,
            duration_ms: 100,
            quality: None,
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: None,
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: Some(test_media_path("a.flv")),
            post_mode: "convert".into(),
            post_state: post_state.into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        }
    }

    #[test]
    fn burn_failure_is_reported_without_marking_post_stage_failed() {
        let mut draft = draft(vec![task("manual:burn:session-1", "burn", "failed", None)]);
        draft.session = Some(recorded_session("done"));
        let run = finish_run(draft, 300);

        // Run 仍能看到失败的烧录任务，但「后处理」阶段保持 done。
        assert_eq!(run.state, "failed");
        assert!(run.tasks.iter().any(|task| task.kind == "burn"));
        assert_eq!(run.stages[2].key, "post");
        assert_eq!(run.stages[2].state, "done");
    }

    #[test]
    fn successful_ass_export_only_supersedes_errors_for_its_own_clip() {
        let mut previous = task("old", "danmaku", "failed", None);
        previous.started_at = 90;
        let latest = task("new", "danmaku", "done", None);
        let mut other = task("other", "danmaku", "failed", None);
        other.session_id = Some("another-clip".into());
        let run = finish_run(draft(vec![latest, previous, other]), 300);
        assert!(!run.tasks.iter().any(|task| task.id == "old"));
        assert!(run.tasks.iter().any(|task| task.id == "other"));
    }

    #[test]
    fn failed_burn_stage_uses_the_failed_clips_reason() {
        let mut first = recorded_session("done");
        first.burn_state = "done".into();
        first.burn_path = Some("/test/first.mp4".into());
        let mut second = first.clone();
        second.id = "second".into();
        second.burn_state = "failed".into();
        second.burn_error = Some("disk full".into());
        let mut draft = draft(vec![]);
        draft.sessions = vec![first, second];
        let run = finish_run(draft, 300);
        let burn = run.stages.iter().find(|stage| stage.key == "burn").unwrap();
        assert_eq!(burn.state, "failed");
        assert_eq!(burn.detail.as_deref(), Some("disk full"));
    }

    #[test]
    fn successful_burn_retry_hides_the_previous_burn_failure() {
        let mut session = recorded_session("done");
        session.burn_state = "done".into();
        session.burn_path = Some("/tmp/a.danmaku.mp4".into());
        let mut draft = draft(vec![
            task("manual:burn:session-1", "burn", "failed", None),
            task("manual:burn:session-1:retry", "burn", "done", None),
        ]);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "done");
        assert!(run.tasks.iter().all(|task| task.state != "failed"));
    }

    #[test]
    fn failed_burn_without_task_history_is_still_actionable() {
        let mut session = recorded_session("done");
        session.burn_state = "failed".into();
        session.burn_error = Some("上次烧录被中断".into());
        let mut draft = draft(Vec::new());
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        let burn = run
            .tasks
            .iter()
            .find(|task| task.kind == "burn")
            .expect("应补一条烧录失败任务");
        assert_eq!(burn.session_id.as_deref(), Some("session-1"));
        assert!(matches!(
            burn.message.as_deref(),
            Some("上次烧录被中断" | "The previous burn-in was interrupted.")
        ));
        assert_eq!(run.state, "failed");
    }

    #[test]
    fn successful_burn_retry_removes_old_cancelled_task() {
        let mut session = recorded_session("done");
        session.burn_state = "done".into();
        session.burn_path = Some("/tmp/a.danmaku.mp4".into());
        let mut draft = draft(vec![
            task("manual:burn:session-1", "burn", "cancelled", None),
            task("manual:burn:session-1:retry", "burn", "done", None),
        ]);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "done");
        assert!(run.tasks.iter().all(|task| task.state != "cancelled"));
    }

    #[test]
    fn active_burn_retry_beats_old_failure_stage() {
        let mut session = recorded_session("done");
        session.burn_state = "running".into();
        let mut draft = draft(vec![
            task("manual:burn:session-1", "burn", "failed", None),
            task("manual:burn:session-1:retry", "burn", "running", None),
        ]);
        draft.session = Some(session);
        let run = finish_run(draft, 300);

        let burn = run
            .stages
            .iter()
            .find(|stage| stage.key == "burn")
            .expect("应有烧录阶段");
        assert_eq!(burn.state, "active");
        assert_eq!(run.state, "running");
    }

    #[test]
    fn burn_task_extends_old_run_ended_at() {
        let mut session = recorded_session("done");
        session.ended_at = Some(100);
        let mut burn = task("manual:burn:session-1", "burn", "failed", None);
        burn.finished_at = Some(10_000);
        let mut draft = draft(vec![burn]);
        draft.session = Some(session);
        draft.ended_at = Some(100);
        let run = finish_run(draft, 20_000);

        assert_eq!(run.ended_at, Some(10_000));
        assert_eq!(run.capture_ended_at, Some(100));
    }

    #[test]
    fn capture_end_is_independent_of_next_day_remux_export_and_post_retry() {
        let mut first = recorded_session("done");
        first.group_id = Some("g".into());
        let mut last = first.clone();
        last.id = "last".into();
        last.clip_index = 1;
        last.started_at = 200;
        last.ended_at = Some(280);
        let mut tasks = Vec::new();
        for (i, (id, kind)) in [
            ("manual:session-1", "remux"),
            ("manual:session-1:retry:uuid", "post"),
            ("job:ass", "danmaku"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut next = task(id, kind, "done", None);
            next.started_at = DAY_SECS + 100 + i as i64 * 10;
            let activity = next.started_at + 5;
            next.finished_at = Some(activity);
            tasks.push(next);
            let mut draft = draft(tasks.clone());
            draft.sessions = vec![last.clone(), first.clone()];
            let run = finish_run(draft, activity);
            assert_eq!(run.ended_at, Some(activity));
            assert_eq!(run.capture_ended_at, Some(280));
            assert_eq!(serde_json::to_value(&run).unwrap()["captureEndedAt"], 280);
            assert_eq!(run.duration_ms, first.duration_ms + last.duration_ms);
        }

        let mut standalone = RunDraft::new("task:job:ass".into());
        let mut export = tasks.pop().unwrap();
        export.session_id = None;
        let finished = export.finished_at;
        standalone.tasks.push(export);
        let run = finish_run(standalone, DAY_SECS + 500);
        assert_eq!(run.ended_at, finished);
        assert_eq!(run.capture_ended_at, None);

        // 旧库没有停录时间时，后处理活动仍参与排序，不能冒充停录时间。
        first.ended_at = None;
        let mut missing = draft(tasks);
        missing.session = Some(first);
        let run = finish_run(missing, DAY_SECS + 500);
        assert_eq!(run.ended_at, Some(DAY_SECS + 115));
        assert_eq!(run.capture_ended_at, None);
    }

    #[test]
    fn task_center_fills_monitor_metrics_and_keeps_missing_values() {
        use crate::monitor::{MonitorStats, Outcome};
        use std::time::{Duration, Instant};

        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        let stats = MonitorStats::new_at(now - 60);
        let dispatched = Instant::now();
        stats.dispatch("bilibili", "r1", dispatched);
        stats.record_result(
            "r1",
            Outcome::Ok,
            dispatched + Duration::from_millis(420),
            now,
        );
        let mut center = build(&db, &recorder, &jobs, &Default::default(), None, 100).unwrap();
        apply_monitor_stats(&mut center, &stats);
        let bili = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_enabled, Some(true));
        assert_eq!(bili.check_count_24h, 1);
        assert_eq!(bili.check_ok_24h, 1);
        assert_eq!(bili.check_latency_ms, Some(420));
        assert_eq!(bili.check_alerts_24h, 0);
        assert_eq!(bili.check_throttled_24h, 0);
        assert_eq!(bili.check_failed_24h, 0);
        assert_eq!(bili.check_retry_24h, 0);
        assert_eq!(bili.check_unknown_24h, 0);
        assert_eq!(bili.metrics_since, Some(now - 60));
        // 没有房间/样本的平台仍有全局监控开关，成功率与耗时保持缺值。
        let huya = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "huya")
            .unwrap();
        assert_eq!(huya.monitor_enabled, Some(true));
        assert_eq!(huya.check_count_24h, 0);
        assert_eq!(huya.check_ok_24h, 0);
        assert_eq!(huya.check_latency_ms, None);
        assert_eq!(huya.check_alerts_24h, 0);
        assert_eq!(huya.check_throttled_24h, 0);
        assert_eq!(huya.check_failed_24h, 0);
        assert_eq!(huya.check_retry_24h, 0);
        assert_eq!(huya.check_unknown_24h, 0);
        assert_eq!(huya.metrics_since, Some(now - 60));
    }

    fn monitor_status(
        room_id: &str,
        outcome: Option<&str>,
        checked_at: Option<i64>,
        inflight: bool,
        backoff: bool,
        next_check_in_secs: i64,
    ) -> MonitorStatus {
        MonitorStatus {
            soop_base_secs: None,
            room_id: room_id.into(),
            next_check_in_secs,
            queue_position: None,
            planned_interval_secs: None,
            inflight,
            backoff,
            throttle_streak: 0,
            error_count: 0,
            last_checked_at: checked_at,
            last_outcome: outcome.map(str::to_string),
        }
    }

    fn monitor_status_map(items: Vec<MonitorStatus>) -> MonitorStatusMap {
        std::sync::Arc::new(std::sync::Mutex::new(
            items
                .into_iter()
                .map(|status| (status.room_id.clone(), status))
                .collect(),
        ))
    }

    #[test]
    fn platform_health_uses_fresh_actual_outcomes_for_live_and_unconfirmed() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        let fresh_at = now - 5;
        let stale_at = now - 3600;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,monitor_paused,last_checked_at,created_at,updated_at) VALUES
             ('r-live','bilibili','1','https://example.org/1','h','t',1,0,{fresh_at},1,1),
             ('r-offline','bilibili','2','https://example.org/2','h','t',0,0,{fresh_at},1,1),
             ('r-failed','bilibili','3','https://example.org/3','h','t',1,0,{fresh_at},1,1),
             ('r-stale','bilibili','4','https://example.org/4','h','t',1,0,{stale_at},1,1),
             ('r-paused','bilibili','5','https://example.org/5','h','t',1,1,{fresh_at},1,1),
             ('r-unchecked','bilibili','6','https://example.org/6','h','t',1,0,NULL,1,1),
             ('r-no-outcome','bilibili','7','https://example.org/7','h','t',1,0,{now},1,1),
             ('d-paused','douyu','1','https://example.org/d1','h','t',1,1,{fresh_at},1,1),
             ('h-stale','huya','1','https://example.org/h1','h','t',1,0,{fresh_at},1,1),
             ('y-unknown','douyin','1','https://example.org/y1','h','t',1,0,{fresh_at},1,1);"
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![
            monitor_status("r-live", Some("ok"), Some(now - 5), false, false, 25),
            monitor_status("r-offline", Some("ok"), Some(now - 5), false, false, 25),
            monitor_status("r-failed", Some("failed"), Some(now - 5), true, true, 20),
            monitor_status("r-stale", Some("ok"), Some(now - 3600), false, false, 60),
            monitor_status("r-paused", Some("throttled"), Some(now - 5), true, true, 1),
            monitor_status("r-no-outcome", None, Some(now), false, false, 15),
            monitor_status("d-paused", Some("throttled"), Some(now - 5), true, true, 3),
            monitor_status("h-stale", Some("ok"), Some(now - 3600), false, false, 30),
            monitor_status(
                "y-unknown",
                Some("unknown"),
                Some(now - 5),
                false,
                false,
                30,
            ),
        ]);
        let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let bili = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_enabled, Some(true));
        assert_eq!(bili.rooms, 7);
        assert_eq!(bili.paused, 1);
        assert_eq!(bili.live, 1, "只有新鲜真实 Ok 的在播房计入确认在播");
        assert_eq!(
            bili.unconfirmed_room_ids,
            vec![
                "r-failed",
                "r-no-outcome",
                "r-paused",
                "r-stale",
                "r-unchecked"
            ]
        );
        assert_eq!(bili.monitor_outcome.as_deref(), Some("failed"));
        assert!(bili.checking, "进行中检查是真实状态");
        assert!(bili.backoff);
        assert_eq!(bili.next_check_in_secs, Some(15));
        assert_eq!(center.summary.rooms, 10);
        assert_eq!(center.summary.live, 1);

        let douyu = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "douyu")
            .unwrap();
        assert_eq!(douyu.monitor_outcome, None, "暂停房间不贡献监控结果");
        assert!(!douyu.backoff, "暂停房间的旧退避必须去掉");
        assert!(!douyu.checking);
        assert_eq!(douyu.next_check_in_secs, None);
        assert_eq!(douyu.live, 0);
        assert_eq!(douyu.unconfirmed_room_ids, vec!["d-paused"]);

        let huya = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "huya")
            .unwrap();
        assert_eq!(huya.monitor_outcome.as_deref(), Some("stale"));
        assert_eq!(huya.live, 0);
        assert_eq!(huya.unconfirmed_room_ids, vec!["h-stale"]);

        let douyin = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "douyin")
            .unwrap();
        assert_eq!(douyin.monitor_outcome.as_deref(), Some("unknown"));
        assert_eq!(douyin.live, 0);
        assert_eq!(douyin.unconfirmed_room_ids, vec!["y-unknown"]);

        // 检测关闭：所有房间未确认，旧退避/检查中/下次检查全部撤下。
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "0")
            .unwrap();
        let disabled = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let bili = disabled
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_enabled, Some(false));
        assert_eq!(bili.live, 0);
        assert_eq!(bili.unconfirmed_room_ids.len(), 7);
        assert!(!bili.backoff);
        assert!(!bili.checking);
        assert_eq!(bili.next_check_in_secs, None);
        assert!(disabled
            .incidents
            .iter()
            .all(|incident| incident.code != "monitor_backoff"));
    }

    #[test]
    fn platform_health_abnormal_outcomes_map_to_monitor_outcome() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        let checked_at = now - 2;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,last_checked_at,created_at,updated_at) VALUES
             ('b-retry','bilibili','1','https://example.org/1','h','t',1,{checked_at},1,1),
             ('d-throttle','douyu','1','https://example.org/d1','h','t',1,{checked_at},1,1),
             ('h-failed','huya','1','https://example.org/h1','h','t',1,{checked_at},1,1),
             ('y-ok-offline','douyin','1','https://example.org/y1','h','t',0,{checked_at},1,1);"
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![
            monitor_status("b-retry", Some("retry"), Some(now - 2), false, true, 10),
            monitor_status(
                "d-throttle",
                Some("throttled"),
                Some(now - 2),
                false,
                true,
                10,
            ),
            monitor_status("h-failed", Some("failed"), Some(now - 2), true, false, 10),
            monitor_status("y-ok-offline", Some("ok"), Some(now - 2), false, false, 10),
        ]);
        let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let outcome = |id: &str| {
            center
                .platforms
                .iter()
                .find(|platform| platform.platform == id)
                .and_then(|platform| platform.monitor_outcome.clone())
        };
        assert_eq!(outcome("bilibili").as_deref(), Some("retry"));
        assert_eq!(outcome("douyu").as_deref(), Some("throttled"));
        assert_eq!(outcome("huya").as_deref(), Some("failed"));
        assert_eq!(outcome("douyin").as_deref(), Some("ok"));
        let douyin = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "douyin")
            .unwrap();
        assert_eq!(douyin.live, 0, "确认离线不算确认在播，也不算未确认");
        assert!(douyin.unconfirmed_room_ids.is_empty());
        let huya = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "huya")
            .unwrap();
        assert!(huya.checking, "检查中不能覆盖失败结果字段");
        assert_eq!(huya.monitor_outcome.as_deref(), Some("failed"));
    }

    #[test]
    fn soop_overview_shares_the_monitor_snapshot_and_drops_disabled_schedule() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let fresh = crate::db::now_ts() - 39;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,monitor_paused,last_checked_at,created_at,updated_at) VALUES
            ('soop-test','soop','test','https://www.sooplive.com/station/test','h','t',1,0,{fresh},1,1);"
        )).unwrap();
        let mut status = monitor_status("soop-test", Some("ok"), Some(fresh), false, false, 28);
        status.planned_interval_secs = Some(67);
        status.soop_base_secs = Some(30);
        let statuses = monitor_status_map(vec![status.clone()]);
        for enabled in [true, false] {
            db.set_setting(
                crate::settings::KEY_MONITOR_INTERVAL,
                if enabled { "30" } else { "0" },
            )
            .unwrap();
            let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
            let platform = center
                .platforms
                .iter()
                .find(|p| p.platform == "soop")
                .unwrap();
            let detail = &platform.room_states[0];
            assert_eq!(detail.soop_monitor.as_ref(), enabled.then_some(&status));
            assert_eq!(platform.live, i64::from(enabled));
        }
    }

    #[test]
    fn soop_freshness_uses_bounded_snapshot_for_both_scheduler_and_room() {
        let m = MonitorContext {
            enabled: Some(true),
            interval_secs: Some(30),
        };
        let mut s = monitor_status("soop", Some("ok"), Some(100), false, false, 28);
        let outcome = |s: &MonitorStatus, t, room_at| {
            effective_monitor_outcome(Some(s), Some(room_at), true, m, t)
        };
        assert_eq!(outcome(&s, 139, 100), Some("stale"));
        s.planned_interval_secs = Some(67);
        assert_eq!(outcome(&s, 139, 100), Some("ok"));
        assert_eq!(outcome(&s, 178, 100), Some("ok"));
        assert_eq!(outcome(&s, 179, 100), Some("stale"));
        assert_eq!(outcome(&s, 139, 60), Some("stale"));
        s.last_outcome = Some("failed".into());
        assert_eq!(outcome(&s, 139, 100), Some("failed"));
    }

    #[test]
    fn monitor_freshness_keeps_1_1x_interval_plus_5_boundary() {
        let monitor = MonitorContext {
            enabled: Some(true),
            interval_secs: Some(60),
        };
        let now = 100_000;
        // 60 × 1.1 + 5 = 71 秒：边界内新鲜，越过 1 秒即过期。
        assert!(check_is_fresh(Some(now - 71), monitor, now));
        assert!(!check_is_fresh(Some(now - 72), monitor, now));
        let fast = MonitorContext {
            enabled: Some(true),
            interval_secs: Some(30),
        };
        // 30 × 1.1 + 5 = 38 秒。
        assert!(check_is_fresh(Some(now - 38), fast, now));
        assert!(!check_is_fresh(Some(now - 39), fast, now));
        assert!(!check_is_fresh(Some(now + 1), fast, now));
        assert!(!check_is_fresh(
            Some(now - 1),
            MonitorContext {
                enabled: Some(false),
                interval_secs: Some(30),
            },
            now
        ));
    }

    #[test]
    fn monitor_freshness_inflight_grace_is_bounded_for_30_and_60_seconds() {
        let now = 200_000;
        for (interval, normal_max_age) in [(30i64, 38i64), (60i64, 71i64)] {
            let monitor = MonitorContext {
                enabled: Some(true),
                interval_secs: Some(interval),
            };
            // 结算后仍严格使用 1.1x + 5s：在途窗口不能放宽真实陈旧边界。
            let settled_ok = monitor_status(
                "r-settled",
                Some("ok"),
                Some(now - normal_max_age),
                false,
                false,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(
                    Some(&settled_ok),
                    Some(now - normal_max_age),
                    true,
                    monitor,
                    now
                ),
                Some("ok")
            );
            let settled_stale = monitor_status(
                "r-settled-stale",
                Some("ok"),
                Some(now - normal_max_age - 1),
                false,
                false,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(
                    Some(&settled_stale),
                    Some(now - normal_max_age - 1),
                    true,
                    monitor,
                    now
                ),
                Some("stale"),
                "interval={interval}: settled result just past normal max age must be stale"
            );

            // 确有在途请求时只顺延一个受限请求余量（10s）；超过仍判过期。
            let grace = normal_max_age + INFLIGHT_REQUEST_GRACE_SECS;
            let inflight_ok = monitor_status(
                "r-inflight-ok",
                Some("ok"),
                Some(now - grace),
                true,
                false,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(
                    Some(&inflight_ok),
                    Some(now - grace),
                    true,
                    monitor,
                    now
                ),
                Some("ok"),
                "interval={interval}: inflight request within bounded grace keeps previous ok"
            );
            let inflight_stale = monitor_status(
                "r-inflight-stale",
                Some("ok"),
                Some(now - grace - 1),
                true,
                false,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(
                    Some(&inflight_stale),
                    Some(now - grace - 1),
                    true,
                    monitor,
                    now
                ),
                Some("stale"),
                "interval={interval}: stuck inflight request cannot mask stale forever"
            );
            // 房间表的有效房态时间同样受边界约束。
            assert_eq!(
                effective_monitor_outcome(
                    Some(&inflight_ok),
                    Some(now - grace - 1),
                    true,
                    monitor,
                    now
                ),
                Some("stale"),
                "interval={interval}: old room snapshot must not rely on scheduler grace"
            );
            // 失败/限流结果不受在途余量影响。
            let failed = monitor_status(
                "r-inflight-failed",
                Some("failed"),
                Some(now - 1),
                true,
                true,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(Some(&failed), Some(now - 1), true, monitor, now),
                Some("failed")
            );
            let throttled = monitor_status(
                "r-inflight-throttled",
                Some("throttled"),
                Some(now - 1),
                true,
                true,
                10,
            );
            assert_eq!(
                effective_monitor_outcome(Some(&throttled), Some(now - 1), true, monitor, now),
                Some("throttled")
            );
        }
    }

    #[test]
    fn public_info_and_non_monitor_preferences_keep_healthy_room_state() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = "rm-p13-public-refresh";
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,auto_record,monitor_paused,last_checked_at,created_at,updated_at)
             VALUES ('{id}','bilibili','1','https://example.org/1','host','title',1,1,0,{},1,1);",
            now - 5
        ))
        .unwrap();
        let monitor = MonitorContext {
            enabled: Some(true),
            interval_secs: Some(30),
        };
        let fresh = monitor_status(id, Some("ok"), Some(now - 5), false, false, 25);
        let room = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_monitor_view(&room, Some(&fresh), monitor, now).live_state(),
            "live"
        );

        // 备注/标签、观看画质与录制线路都不让健康房态过期或丢路径。
        db.set_room_rules(id, "备注", "标签", None, None, None, None, None, None)
            .unwrap();
        db.set_quality(id, Some(150), Some(400)).unwrap();
        db.set_record_line(id, Some("B")).unwrap();
        let room = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_monitor_view(&room, Some(&fresh), monitor, now).outcome,
            Some("ok")
        );

        // 手动刷新公开资料成功：room.updated_at/last_checked_at 更新到更晚，但不应反向标 stale。
        let info = crate::platform::RoomInfo {
            host_name: "host".into(),
            room_name: "title".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: Some(10),
            stable_id: Some("1".into()),
            extra: serde_json::json!({}),
        };
        db.update_room_info(id, &info).unwrap();
        let refreshed = db.get_room(id).unwrap().unwrap();
        assert!(refreshed.updated_at > fresh.last_checked_at.unwrap());
        assert_eq!(
            room_monitor_view(&refreshed, Some(&fresh), monitor, now).outcome,
            Some("ok")
        );
        // 手动刷新失败只记录尝试时间，也不让健康房态过期。
        db.touch_room(id).unwrap();
        let touched = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_monitor_view(&touched, Some(&fresh), monitor, now).outcome,
            Some("ok")
        );

        // 已过期或失败的调度结果不能被上述普通编辑/刷新复活。
        let stale = monitor_status(id, Some("ok"), Some(now - 3600), false, false, 25);
        let failed = monitor_status(id, Some("failed"), Some(now - 5), false, true, 25);
        assert_eq!(
            room_monitor_view(&touched, Some(&stale), monitor, now).outcome,
            Some("stale")
        );
        assert_eq!(
            room_monitor_view(&touched, Some(&failed), monitor, now).outcome,
            Some("failed")
        );
        db.set_room_rules(id, "新备注", "新标签", None, None, None, None, None, None)
            .unwrap();
        db.set_quality(id, None, Some(500)).unwrap();
        let edited = db.get_room(id).unwrap().unwrap();
        assert_eq!(
            room_monitor_view(&edited, Some(&stale), monitor, now).outcome,
            Some("stale")
        );
        assert_eq!(
            room_monitor_view(&edited, Some(&failed), monitor, now).outcome,
            Some("failed")
        );
    }

    #[test]
    fn removed_room_record_failure_prefers_open_task_while_active_room_opens_room() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at,removed_at) VALUES
             ('r-active','bilibili','1','https://example.org/1','h','t',1,1,NULL),
             ('r-removed','bilibili','2','https://example.org/2','h','t',1,1,{removed});
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_size,error,post_mode,post_state)
             VALUES
             ('s-active','r-active',{started},{ended},'failed','error',100,'boom','source','done'),
             ('s-removed','r-removed',{started},{ended},'failed','error',100,'boom','source','done');",
            removed = now - 100,
            started = now - 200,
            ended = now - 100,
        ))
        .unwrap();
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        let action = |session_id: &str| {
            center
                .incidents
                .iter()
                .find(|incident| incident.id == format!("record:{session_id}"))
                .map(|incident| incident.action.as_str())
        };
        assert_eq!(action("s-active"), Some("open_room"));
        assert_eq!(action("s-removed"), Some("open_task"));
    }

    #[test]
    fn platform_live_requires_fresh_room_and_scheduler_timestamps() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        let fresh = now - 5;
        let old = now - 3600;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,last_checked_at,created_at,updated_at) VALUES
             ('ok','bilibili','1','https://example.org/1','h','t',1,{fresh},1,1),
             ('old-room','bilibili','2','https://example.org/2','h','t',1,{old},1,1),
             ('null-room','bilibili','3','https://example.org/3','h','t',1,NULL,1,1),
             ('future-room','bilibili','4','https://example.org/4','h','t',1,{},1,1),
             ('old-status','bilibili','5','https://example.org/5','h','t',1,{fresh},1,1);",
            now + 1000
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![
            monitor_status("ok", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("old-room", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("null-room", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("future-room", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("old-status", Some("ok"), Some(old), false, false, 25),
        ]);
        let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let bili = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(
            bili.live, 1,
            "只有房间表与调度器时间都新鲜且 Ok 才能确认在播"
        );
        assert_eq!(bili.monitor_outcome.as_deref(), Some("stale"));
        assert_eq!(
            bili.unconfirmed_room_ids,
            vec!["future-room", "null-room", "old-room", "old-status"]
        );
        assert_eq!(center.summary.live, 1);
    }

    #[test]
    fn platform_healthy_sustained_offline_keeps_ok_with_old_db_timestamp() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,last_checked_at,created_at,updated_at)
             VALUES ('offline-old','bilibili','1','https://example.org/1','h','t',0,{},1,1);",
            now - 600
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![monitor_status(
            "offline-old",
            Some("ok"),
            Some(now - 2),
            false,
            false,
            25,
        )]);
        let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let bili = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_outcome.as_deref(), Some("ok"));
        assert_eq!(bili.live, 0);
        assert!(bili.unconfirmed_room_ids.is_empty());
        assert_eq!(bili.level, "ok");
    }

    #[test]
    fn monitor_freshness_rejects_missing_or_future_timestamps() {
        let now = 10_000;
        let monitor = MonitorContext {
            enabled: Some(true),
            interval_secs: Some(30),
        };
        let missing = monitor_status("r", Some("ok"), None, false, false, 20);
        assert_eq!(
            effective_monitor_outcome(Some(&missing), Some(now - 5), true, monitor, now),
            Some("stale")
        );
        let future = monitor_status("r", Some("ok"), Some(now + 1), false, false, 20);
        assert_eq!(
            effective_monitor_outcome(Some(&future), Some(now - 5), true, monitor, now),
            Some("stale")
        );
        let fresh = monitor_status("r", Some("ok"), Some(now - 5), false, false, 20);
        assert_eq!(
            effective_monitor_outcome(Some(&fresh), Some(now - 5), true, monitor, now),
            Some("ok")
        );
        // 房间表真实成功时间缺失、过旧或位于未来时，不能把缓存 is_live 当确认值。
        for room_checked in [None, Some(now - 3600), Some(now + 1)] {
            assert_eq!(
                effective_monitor_outcome(Some(&fresh), room_checked, true, monitor, now),
                Some("stale"),
                "room.last_checked_at={room_checked:?}"
            );
            // 已确认离线不写库，旧/空 DB 时间不应误判过期。
            assert_eq!(
                effective_monitor_outcome(Some(&fresh), room_checked, false, monitor, now),
                Some("ok"),
                "offline room.last_checked_at={room_checked:?}"
            );
        }
        let paused_outcome = monitor_status("r", Some("paused"), Some(now), false, true, 10);
        assert_eq!(
            effective_monitor_outcome(Some(&paused_outcome), Some(now), true, monitor, now),
            Some("paused")
        );
        let no_outcome = monitor_status("r", None, Some(now), false, false, 10);
        assert_eq!(
            effective_monitor_outcome(Some(&no_outcome), Some(now), true, monitor, now),
            None,
            "没有 last_outcome 时不能仅凭检查时间伪造成功"
        );
    }

    #[test]
    fn platform_auth_distinguishes_none_expired_unknown_and_filters_unregistered() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        let empty = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert_eq!(
            empty
                .platforms
                .iter()
                .map(|platform| platform.platform.as_str())
                .collect::<Vec<_>>(),
            vec!["bilibili", "douyu", "douyin", "huya", "soop"]
        );
        assert!(empty
            .platforms
            .iter()
            .all(|platform| platform.auth == "none"));

        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,created_at,updated_at) VALUES
             ('r-real','bilibili','1','https://example.org/1','h','t',0,1,1),
             ('r-old','legacy','1','https://example.org/old','h','t',1,1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size)
             VALUES ('s-old','r-old',{}, {}, 'finished', 10);",
            now - 20,
            now - 10
        ))
        .unwrap();
        let save = |platform: &str, status: &str| {
            db.save_credential(&crate::db::CredentialRow {
                platform: platform.into(),
                account_id: String::new(),
                cookie: format!("cookie-{platform}"),
                uid: String::new(),
                account_name: platform.into(),
                avatar: None,
                status: status.into(),
                updated_at: now,
            })
            .unwrap();
        };
        save("bilibili", "ok");
        save("legacy", "expired");
        let ok = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert_eq!(
            ok.platforms
                .iter()
                .find(|platform| platform.platform == "bilibili")
                .unwrap()
                .auth,
            "ok"
        );
        let mut credential = crate::account::list(&db)
            .unwrap()
            .into_iter()
            .find(|c| c.platform == "bilibili")
            .unwrap();
        credential.platform = "douyu".into();
        credential.refresh_status.outcome = "suspended".into();
        let pending = build_platforms(
            &HashMap::new(),
            &[],
            &[],
            &Default::default(),
            &[credential],
            false,
            &["douyu".into()],
            MonitorContext::load(&db),
            now,
        );
        assert_eq!(pending[0].auth, "suspended");
        assert_eq!(pending[0].level, "warn");
        assert_eq!(ok.summary.rooms, 1, "未注册平台不进入正式总量");
        assert!(ok.history.iter().any(|run| run.id == "session:s-old"));
        assert!(!ok
            .platforms
            .iter()
            .any(|platform| platform.platform == "legacy"));

        db.exec_batch_for_test("UPDATE credential SET status='expired' WHERE platform='bilibili';")
            .unwrap();
        let expired = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert_eq!(
            expired
                .platforms
                .iter()
                .find(|platform| platform.platform == "bilibili")
                .unwrap()
                .auth,
            "expired"
        );
        let expired_incidents: Vec<_> = expired
            .incidents
            .iter()
            .filter(|incident| incident.code == "login_expired")
            .map(|incident| incident.platform.as_deref())
            .collect();
        assert_eq!(expired_incidents, vec![Some("bilibili")]);

        // 凭据读取失败与未登录必须区分。
        db.exec_batch_for_test("DROP TABLE credential;").unwrap();
        let unknown = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert!(unknown
            .platforms
            .iter()
            .all(|platform| platform.auth == "unknown"));
        assert!(unknown
            .incidents
            .iter()
            .all(|incident| incident.code != "login_expired"));
    }

    #[tokio::test]
    async fn platform_auth_transition_preserves_other_state_and_ignores_late_expiry() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,last_checked_at,created_at,updated_at)
             VALUES ('r-bili','bilibili','1','https://example.org/1','h','t',0,{},1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state)
             VALUES ('s-keep','r-bili',{},{},'finished',100,'done');
             INSERT INTO task_history(id,kind,title,state,percent,stage,session_id,room_id,started_at,finished_at)
             VALUES ('auto:s-keep:0','post','转封装','done',100,'done','s-keep','r-bili',{},{});",
            now - 2,
            now - 30,
            now - 20,
            now - 25,
            now - 15
        ))
        .unwrap();
        db.save_credential(&crate::db::CredentialRow {
            platform: "douyu".into(),
            account_id: String::new(),
            cookie: "douyu-stored-cookie".into(),
            uid: String::new(),
            account_name: "douyu-account".into(),
            avatar: None,
            status: "expired".into(),
            updated_at: now,
        })
        .unwrap();
        let statuses = monitor_status_map(vec![monitor_status(
            "r-bili",
            Some("failed"),
            Some(now - 2),
            false,
            true,
            20,
        )]);
        let snapshot = || build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let auth = |center: &TaskCenter, platform: &str| {
            center
                .platforms
                .iter()
                .find(|item| item.platform == platform)
                .unwrap()
                .auth
                .clone()
        };
        let incident_ids = |center: &TaskCenter, code: &str, platform: Option<&str>| {
            let mut ids: Vec<String> = center
                .incidents
                .iter()
                .filter(|incident| {
                    incident.code == code
                        && platform
                            .is_none_or(|expected| incident.platform.as_deref() == Some(expected))
                })
                .map(|incident| incident.id.clone())
                .collect();
            ids.sort();
            ids
        };
        let assert_preserved = |center: &TaskCenter| {
            assert_eq!(center.summary.rooms, 1, "房间总量不能被账号状态变化清掉");
            assert_eq!(
                center
                    .platforms
                    .iter()
                    .find(|item| item.platform == "bilibili")
                    .unwrap()
                    .rooms,
                1
            );
            let kept = center
                .history
                .iter()
                .find(|run| run.id == "session:s-keep")
                .expect("既有任务场次必须保留");
            assert_eq!(kept.state, "done");
            assert!(kept.tasks.iter().any(|task| task.id == "auto:s-keep:0"));
            assert_eq!(
                incident_ids(center, "monitor_backoff", Some("bilibili")),
                vec!["backoff:r-bili".to_string()],
                "监控退避告警不能被账号刷新清掉或重复"
            );
            assert_eq!(
                incident_ids(center, "login_expired", Some("douyu")),
                vec!["auth:douyu".to_string()],
                "其他平台登录过期告警必须保留"
            );
        };

        // 1. 未登录：没有登录过期告警，其他平台异常与任务/退避保留。
        let unsigned = snapshot();
        assert_eq!(auth(&unsigned, "bilibili"), "none");
        assert!(incident_ids(&unsigned, "login_expired", Some("bilibili")).is_empty());
        assert_preserved(&unsigned);

        // 2. 正常登录：通过实际账号保存接口写入，刷新显示正常且无告警。
        let old_row = {
            let _guard = crate::account::credential_write_guard();
            crate::account::store_account_locked(
                &db,
                "bilibili",
                "SESSDATA=old-cookie",
                &crate::account::Account {
                    uid: "42".into(),
                    name: "old-account".into(),
                    avatar: None,
                },
                None,
            )
            .unwrap()
        };
        let signed_in = snapshot();
        assert_eq!(auth(&signed_in, "bilibili"), "ok");
        assert!(incident_ids(&signed_in, "login_expired", Some("bilibili")).is_empty());
        assert_preserved(&signed_in);

        // 3. 过期：通过实际过期标记接口翻转状态，只产生一条登录过期告警。
        {
            let _guard = crate::account::credential_write_guard();
            assert!(crate::account::mark_expired_once_locked(
                &db, "bilibili", &old_row
            ));
        }
        let expired = snapshot();
        assert_eq!(auth(&expired, "bilibili"), "expired");
        assert_eq!(
            incident_ids(&expired, "login_expired", Some("bilibili")),
            vec!["auth:bilibili".to_string()]
        );
        assert_preserved(&expired);
        let expired_ids: Vec<String> = {
            let mut ids: Vec<String> = expired
                .incidents
                .iter()
                .map(|incident| incident.id.clone())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(
            expired_ids.len(),
            expired.incidents.len(),
            "刷新不得重复告警"
        );
        let expired_again = snapshot();
        let expanded_ids: Vec<String> = {
            let mut ids: Vec<String> = expired_again
                .incidents
                .iter()
                .map(|incident| incident.id.clone())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(expired_ids, expanded_ids, "重复刷新计数与告警稳定");

        // 4. 重复过期结果、取消重登、失败重登都不能改变过期状态或重复告警。
        {
            let _guard = crate::account::credential_write_guard();
            assert!(
                !crate::account::mark_expired_once_locked(&db, "bilibili", &old_row),
                "重复过期结果必须被忽略"
            );
            let expired_row = db
                .credentials()
                .unwrap()
                .into_iter()
                .find(|row| row.platform == "bilibili")
                .unwrap();
            assert_eq!(expired_row.status, "expired");
            assert!(!crate::account::mark_expired_once_locked(
                &db,
                "bilibili",
                &expired_row
            ));
            assert!(crate::account::begin_login_operation_locked("bilibili") > 0);
        }
        assert!(matches!(
            crate::account::save_cookie(&db, "bilibili", "").await,
            Err(AppError::User(_))
        ));
        let after_failed_relogin = snapshot();
        assert_eq!(auth(&after_failed_relogin, "bilibili"), "expired");
        assert_eq!(
            incident_ids(&after_failed_relogin, "login_expired", Some("bilibili")),
            vec!["auth:bilibili".to_string()]
        );
        assert_preserved(&after_failed_relogin);

        // 5. 同平台成功重新授权：新凭据生效，刷新无该平台告警、无重复告警。
        let new_row = {
            let _guard = crate::account::credential_write_guard();
            crate::account::store_account_locked(
                &db,
                "bilibili",
                "SESSDATA=new-cookie",
                &crate::account::Account {
                    uid: "42".into(),
                    name: "new-account".into(),
                    avatar: None,
                },
                None,
            )
            .unwrap()
        };
        assert_eq!(new_row.status, "ok");
        let reauthorized = snapshot();
        assert_eq!(auth(&reauthorized, "bilibili"), "ok");
        assert!(incident_ids(&reauthorized, "login_expired", Some("bilibili")).is_empty());
        assert_preserved(&reauthorized);
        let reauthorized_again = snapshot();
        assert_eq!(
            incident_ids(&reauthorized_again, "login_expired", Some("bilibili")),
            Vec::<String>::new()
        );
        assert_preserved(&reauthorized_again);
        let unique_incident_ids: HashSet<&str> = reauthorized_again
            .incidents
            .iter()
            .map(|incident| incident.id.as_str())
            .collect();
        assert_eq!(
            unique_incident_ids.len(),
            reauthorized_again.incidents.len()
        );

        // 6. 晚到的旧 Cookie 过期结果不得覆盖新授权状态。
        {
            let _guard = crate::account::credential_write_guard();
            assert!(
                !crate::account::mark_expired_once_locked(&db, "bilibili", &old_row),
                "旧 Cookie 的晚到过期结果必须被拒绝"
            );
        }
        let after_late_expiry = snapshot();
        assert_eq!(auth(&after_late_expiry, "bilibili"), "ok");
        assert!(incident_ids(&after_late_expiry, "login_expired", Some("bilibili")).is_empty());
        assert_preserved(&after_late_expiry);
        let saved = db
            .credentials()
            .unwrap()
            .into_iter()
            .find(|row| row.platform == "bilibili")
            .unwrap();
        assert_eq!(saved.status, "ok");
        assert_eq!(saved.cookie, "SESSDATA=new-cookie");
        assert_eq!(saved.account_name, "new-account");
        assert_eq!(
            crate::credential::get("bilibili").as_deref(),
            Some("SESSDATA=new-cookie")
        );
        assert!(crate::credential::is_ok("bilibili"));
        crate::credential::remove("bilibili");
    }

    #[test]
    fn attention_runs_cover_failures_outside_history_and_disappear_after_retry() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_mode,post_state,post_error)
             VALUES
             ('s_fail','r',{0},{1},'finished',100,'convert','failed','boom'),
             ('s_new1','r',{2},{3},'finished',10,'convert','done',NULL),
             ('s_new2','r',{4},{5},'finished',10,'convert','done',NULL),
             ('s_new3','r',{6},{7},'finished',10,'convert','done',NULL);
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES ('auto:s_fail:0','post','转封装','failed',40,'post','boom','s_fail','r',{8},{1});",
            now - 1000,
            now - 500,
            now - 700,
            now - 100,
            now - 800,
            now - 200,
            now - 900,
            now - 300,
            now - 600,
        ))
        .unwrap();
        let snapshot = |limit| {
            build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                limit,
            )
            .unwrap()
        };
        for limit in [1, 2] {
            let center = snapshot(limit);
            assert_eq!(center.history.len(), limit);
            assert!(center.history.iter().all(|run| run.id != "session:s_fail"));
            assert!(center
                .attention_runs
                .iter()
                .any(|run| run.id == "session:s_fail" && run.failed_recently));
            assert_eq!(center.summary.failed, 1);
            assert_eq!(
                center
                    .incidents
                    .iter()
                    .filter(|incident| incident.code == "task_failed")
                    .count(),
                1
            );
            let mut union: HashMap<&str, &RunView> = center
                .history
                .iter()
                .chain(&center.attention_runs)
                .map(|run| (run.id.as_str(), run))
                .collect();
            assert!(union.remove("session:s_fail").is_some());
            assert!(!center.history.iter().any(|run| run.id == "session:s_fail"));
        }
        let full = snapshot(4);
        assert_eq!(full.history.len(), 4);
        assert!(full.attention_runs.is_empty());
        assert_eq!(full.summary.failed, 1);
        assert_eq!(
            full.incidents
                .iter()
                .filter(|incident| incident.code == "task_failed")
                .count(),
            1
        );
        assert!(full.history.iter().any(|run| run.id == "session:s_fail"));

        // 重试成功后旧失败被覆盖，不再出现在待处理、异常或 attentionRuns。
        db.exec_batch_for_test(&format!(
            "UPDATE record_session SET post_state='done', post_error=NULL WHERE id='s_fail';
             INSERT INTO task_history(id,kind,title,state,percent,stage,session_id,room_id,started_at,finished_at)
             VALUES ('manual:s_fail:retry','post','转封装','done',100,'done','s_fail','r',{0},{1});",
            now - 30,
            now - 10
        ))
        .unwrap();
        let recovered = snapshot(2);
        assert!(recovered.history.iter().any(|run| {
            run.id == "session:s_fail"
                && run.state == "done"
                && run.tasks.iter().all(|task| task.state != "failed")
        }));
        assert!(recovered
            .attention_runs
            .iter()
            .all(|run| run.id != "session:s_fail"));
        assert_eq!(recovered.summary.failed, 0);
        assert!(recovered
            .incidents
            .iter()
            .all(|incident| incident.task_id.as_deref() != Some("auto:s_fail:0")));
    }

    #[test]
    fn attention_runs_include_split_groups_and_standalone_tasks_outside_page() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,group_id,clip_index,post_mode,post_state,post_error)
             VALUES
             ('g0','r',{0},{1},'finished',10,'g',0,'convert','failed','split fail'),
             ('g1','r',{0},{1},'finished',10,'g',1,'convert','done',NULL),
             ('new1','r',{2},{3},'finished',10,NULL,0,'convert','done',NULL),
             ('new2','r',{4},{5},'finished',10,NULL,0,'convert','done',NULL);
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES ('auto:g0:0','post','转封装','failed',40,'post','split fail','g0','r',{6},{1});",
            now - 900,
            now - 500,
            now - 700,
            now - 100,
            now - 800,
            now - 200,
            now - 600,
        ))
        .unwrap();
        let split = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            1,
        )
        .unwrap();
        assert_eq!(split.history[0].id, "session:new1");
        let failed_group = split
            .attention_runs
            .iter()
            .find(|run| run.id == "session:g")
            .expect("分片失败场次必须进入 attentionRuns");
        assert_eq!(failed_group.clips.len(), 2);
        assert_eq!(failed_group.state, "failed");
        assert_eq!(split.summary.failed, 1);

        let root2 = tempfile::tempdir().unwrap();
        let db2 = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs2 = Jobs::new();
        jobs2.attach_db(db2.clone());
        let recorder2 = Recorder::new(db2.clone(), root2.path().to_owned(), None);
        db2.exec_batch_for_test(&format!(
            "INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
             ('job:done1','merge','合并','done',100,'done',NULL,'merge:done1',NULL,{0},{1}),
             ('job:done2','merge','合并','done',100,'done',NULL,'merge:done2',NULL,{2},{3}),
             ('job:done3','merge','合并','done',100,'done',NULL,'merge:done3',NULL,{4},{5}),
             ('job:old-fail','merge','合并','failed',30,'merge','merge fail','merge:old',NULL,{6},{7});",
            now - 25,
            now - 10,
            now - 35,
            now - 20,
            now - 45,
            now - 30,
            now - 55,
            now - 40,
        ))
        .unwrap();
        let standalone = build(
            &db2,
            &recorder2,
            &jobs2,
            &Default::default(),
            Some("ffmpeg"),
            1,
        )
        .unwrap();
        assert_eq!(standalone.history.len(), 1);
        assert!(standalone
            .attention_runs
            .iter()
            .any(|run| run.id == "task:job:old-fail" && run.failed_recently));
        assert_eq!(standalone.summary.failed, 1);
        assert!(standalone
            .incidents
            .iter()
            .any(|incident| incident.task_id.as_deref() == Some("job:old-fail")));
        let full = build(
            &db2,
            &recorder2,
            &jobs2,
            &Default::default(),
            Some("ffmpeg"),
            4,
        )
        .unwrap();
        assert_eq!(full.history.len(), 4);
        assert!(full.attention_runs.is_empty());
        assert_eq!(full.summary.failed, 1);
    }

    #[test]
    fn recent_failed_clip_is_not_hidden_by_older_failure_in_same_session() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        let old_end = now - 25 * 3600;
        let old_start = old_end - 600;
        let recent_end = now - 3600;
        let recent_start = recent_end - 600;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,group_id,clip_index,post_mode,post_state,post_error)
             VALUES
               ('g0','r',{old_start},{old_end},'finished',100,'g',0,'convert','failed','old clip'),
               ('g1','r',{recent_start},{recent_end},'finished',100,'g',1,'convert','failed','new clip');
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
               ('auto:g0:0','post','转封装','failed',40,'post','old clip','g0','r',{old_start},{old_end}),
               ('auto:g1:1','post','转封装','failed',40,'post','new clip','g1','r',{recent_start},{recent_end});"
        ))
        .unwrap();
        let snapshot = |limit| {
            build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                limit,
            )
            .unwrap()
        };
        let in_page = snapshot(100);
        let task_incident = in_page
            .incidents
            .iter()
            .find(|incident| incident.code == "task_failed")
            .expect("同场近期失败必须生成待处理事项");
        assert_eq!(
            task_incident.task_id.as_deref(),
            Some("auto:g1:1"),
            "应先按 24 小时窗口筛选再挑场次代表，旧片段不得遮住新失败"
        );
        assert_eq!(in_page.summary.failed, 1);

        // 分页外场次与页内使用同一规则。
        db.exec_batch_for_test(&format!(
            "INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_mode,post_state)
             VALUES ('new1','r',{0},{1},'finished',10,'convert','done');",
            now - 30,
            now - 10
        ))
        .unwrap();
        let out_of_page = snapshot(1);
        assert_eq!(out_of_page.history.len(), 1);
        assert!(out_of_page
            .attention_runs
            .iter()
            .any(|run| run.id == "session:g"));
        let attention_incident = out_of_page
            .incidents
            .iter()
            .find(|incident| incident.code == "task_failed")
            .expect("分页外近期失败也必须生成待处理事项");
        assert_eq!(attention_incident.task_id.as_deref(), Some("auto:g1:1"));

        // 重试成功后旧失败被取代，不再保留近期失败待办。
        db.exec_batch_for_test(&format!(
            "UPDATE record_session SET post_state='done', post_error=NULL WHERE id='g1';
             INSERT INTO task_history(id,kind,title,state,percent,stage,session_id,room_id,started_at,finished_at)
             VALUES ('manual:g1:retry','post','转封装','done',100,'done','g1','r',{0},{1});",
            now - 200,
            now - 100
        ))
        .unwrap();
        let retried = snapshot(100);
        assert!(retried
            .incidents
            .iter()
            .all(|incident| incident.task_id.as_deref() != Some("auto:g1:1")));
        assert_eq!(retried.summary.failed, 0);

        // 两段都过期时不再进入待处理；仅中断（app_exit）也不产生失败事项。
        let root2 = tempfile::tempdir().unwrap();
        let db2 = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs2 = Jobs::new();
        jobs2.attach_db(db2.clone());
        let recorder2 = Recorder::new(db2.clone(), root2.path().to_owned(), None);
        let old_a = now - 27 * 3600;
        let old_b = now - 26 * 3600;
        db2.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r2','bilibili','2','https://example.org/2','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,group_id,clip_index,post_mode,post_state,post_error)
             VALUES
               ('og0','r2',{a0},{a1},'finished',100,'og',0,'convert','failed','old a'),
               ('og1','r2',{b0},{b1},'finished',100,'og',1,'convert','failed','old b');
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
               ('auto:og0:0','post','转封装','failed',40,'post','old a','og0','r2',{a0},{a1}),
               ('auto:og1:1','post','转封装','failed',40,'post','old b','og1','r2',{b0},{b1});",
            a0 = old_a - 60,
            a1 = old_a,
            b0 = old_b - 60,
            b1 = old_b,
        ))
        .unwrap();
        let expired = build(
            &db2,
            &recorder2,
            &jobs2,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert!(expired
            .incidents
            .iter()
            .all(|incident| incident.code != "task_failed"));
        assert_eq!(expired.summary.failed, 0);

        db2.exec_batch_for_test(&format!(
            "INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_size,post_mode,post_state)
             VALUES ('s-int','r2',{0},{1},'aborted','app_exit',10,'source','done');",
            now - 200,
            now - 100
        ))
        .unwrap();
        let interrupted = build(
            &db2,
            &recorder2,
            &jobs2,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert!(interrupted
            .incidents
            .iter()
            .all(|incident| incident.id != "record:s-int" && incident.code != "task_failed"));
    }

    #[test]
    fn recent_burn_of_an_old_clip_is_visible_with_full_history() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<120)
             INSERT INTO record_session(id,room_id,started_at,ended_at,status)
             SELECT 's'||n,'r',n,n+1,'finished' FROM seq;
             UPDATE record_session SET burn_state='failed', burn_error='disk full' WHERE id='s1';
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES ('burn-now','burn','clip','failed','s1','r',unixepoch(),unixepoch());"
        ).unwrap();
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        assert_eq!(center.history.len(), 100);
        assert_eq!(center.history[0].id, "session:s1");
        assert!(center
            .incidents
            .iter()
            .any(|incident| incident.action == "retry_burn"
                && incident.task_id.as_deref() == Some("burn-now")));
        assert!(center.history_has_more);
    }

    #[test]
    fn successful_post_retry_hides_the_previous_failure() {
        let mut draft = draft(vec![
            task("auto:sess:0", "post", "failed", Some(1)),
            task("manual:sess:retry", "post", "done", Some(1)),
        ]);
        draft.session = Some(recorded_session("done"));
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "done");
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].id, "manual:sess:retry");
    }

    #[test]
    fn custom_manual_retry_keeps_post_kind_and_deduplicates_legacy_remux_attempts() {
        let mut legacy = task("manual:session-1:retry", "remux", "failed", None);
        legacy.started_at = 100;
        legacy.finished_at = Some(150);
        let mut custom = task("manual:session-1:retry:uuid", "post", "failed", None);
        custom.detail = Some("custom".into());
        custom.started_at = 200;
        custom.finished_at = Some(210);
        let mut draft = draft(vec![legacy, custom]);
        draft.session = Some(recorded_session("failed"));
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "failed");
        assert_eq!(
            run.tasks.len(),
            1,
            "旧 remux 与新 post 同一重试类别只保留最新"
        );
        assert_eq!(run.tasks[0].kind, "post");
        assert_eq!(run.tasks[0].detail.as_deref(), Some("custom"));
        assert_eq!(
            incident_task(&run).and_then(|task| task.detail.as_deref()),
            Some("custom")
        );
    }

    #[test]
    fn cancelled_manual_remux_on_completed_session_keeps_run_done() {
        let mut cancelled = task("manual:session-1:remux", "remux", "cancelled", None);
        cancelled.finished_at = Some(200);
        let mut draft = draft(vec![cancelled]);
        draft.ended_at = Some(200);
        draft.session = Some(recorded_session("done"));
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "done");
        assert!(
            run.tasks.iter().all(|task| task.state != "cancelled"),
            "已完成录像的手动转封装取消不能把 Run 翻成取消/失败"
        );
        assert!(
            incident_task(&run).is_none(),
            "取消的手动转封装不应挂出持久异常"
        );
    }

    #[test]
    fn grouped_post_retry_hides_failure_only_after_every_clip_is_done() {
        let mut failed_clip = recorded_session("failed");
        failed_clip.id = "s1".into();
        failed_clip.group_id = Some("g1".into());
        let mut done_clip = recorded_session("done");
        done_clip.id = "s2".into();
        done_clip.group_id = Some("g1".into());

        let mut failed_task = task("auto:s1:0", "post", "failed", Some(1));
        failed_task.session_id = Some("s1".into());

        let mut draft = RunDraft::new("session:g1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(done_clip.clone());
        draft.sessions = vec![failed_clip.clone(), done_clip.clone()];
        draft.tasks = vec![failed_task];
        let run = finish_run(draft, 300);
        // 另一个片段成功了，不能把这一段的失败藏掉。
        assert_eq!(run.state, "failed");
        assert!(run.tasks.iter().any(|task| task.state == "failed"));

        failed_clip.post_state = "done".into();
        let mut draft = RunDraft::new("session:g1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(done_clip.clone());
        draft.sessions = vec![failed_clip, done_clip];
        let mut failed_task = task("auto:s1:0", "post", "failed", Some(1));
        failed_task.session_id = Some("s1".into());
        draft.tasks = vec![failed_task];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "done");
        assert!(run.tasks.iter().all(|task| task.state != "failed"));
    }

    #[test]
    fn retrying_one_failed_clip_keeps_the_other_clip_actionable() {
        let mut first = recorded_session("done");
        first.id = "s1".into();
        first.group_id = Some("g1".into());
        let mut second = recorded_session("failed");
        second.id = "s2".into();
        second.group_id = Some("g1".into());

        let mut first_task = task("auto:s1:0", "post", "failed", Some(1));
        first_task.session_id = Some("s1".into());
        let mut second_task = task("auto:s2:0", "post", "failed", Some(2));
        second_task.session_id = Some("s2".into());

        let mut draft = RunDraft::new("session:g1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(second.clone());
        draft.sessions = vec![first, second];
        draft.tasks = vec![first_task, second_task];
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "failed");
        assert!(
            run.tasks
                .iter()
                .all(|task| task.session_id.as_deref() != Some("s1")),
            "已经重试成功的片段不应继续占用异常入口"
        );
        assert!(
            run.tasks
                .iter()
                .any(|task| task.session_id.as_deref() == Some("s2") && task.state == "failed"),
            "真正失败的片段必须保留可重试任务"
        );
    }

    #[test]
    fn retrying_an_interrupted_post_hides_the_old_task_when_session_is_done() {
        let mut session = recorded_session("done");
        session.id = "s1".into();
        session.group_id = Some("g1".into());
        let mut task = task("auto:s1:0", "post", "interrupted", Some(1));
        task.session_id = Some("s1".into());

        let mut draft = RunDraft::new("session:g1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(session.clone());
        draft.sessions = vec![session];
        draft.tasks = vec![task];
        let run = finish_run(draft, 300);

        assert_eq!(run.state, "done");
        assert!(
            run.tasks.is_empty(),
            "已恢复完成的中断后处理任务不应继续提供重试入口"
        );
    }

    #[test]
    fn post_retry_eligibility_uses_exact_session_and_does_not_mask_another_clip() {
        let mut empty = recorded_session("failed");
        empty.id = "s1".into();
        empty.group_id = Some("g".into());
        empty.clip_index = 0;
        empty.reason = Some("empty".into());
        empty.file_size = 0;
        let mut valid = recorded_session("failed");
        valid.id = "s2".into();
        valid.group_id = Some("g".into());
        valid.clip_index = 1;
        valid.post_state = "failed".into();
        valid.file_size = 1024;
        valid.source_path = Some(test_media_path("s2.flv"));

        let mut empty_task = task("auto:s1:0", "post", "failed", Some(1));
        empty_task.session_id = Some("s1".into());
        empty_task.finished_at = Some(210);
        let mut valid_task = task("auto:s2:0", "post", "failed", Some(2));
        valid_task.session_id = Some("s2".into());
        valid_task.finished_at = Some(220);
        let mut lost_task = task("auto:ghost:0", "post", "failed", Some(3));
        lost_task.session_id = Some("ghost".into());
        lost_task.finished_at = Some(230);
        let mut merge_task = task("merge:g", "merge", "failed", None);
        merge_task.session_id = Some("s2".into());
        let mut burn_task = task("manual:burn:s2", "burn", "failed", Some(4));
        burn_task.session_id = Some("s2".into());

        let mut draft = RunDraft::new("session:g".into());
        draft.started_at = 100;
        draft.ended_at = Some(220);
        draft.session = Some(valid.clone());
        draft.sessions = vec![empty.clone(), valid.clone()];
        draft.tasks = vec![
            empty_task.clone(),
            valid_task.clone(),
            lost_task,
            merge_task,
            burn_task,
        ];
        let run = finish_run(draft, 500);
        let by_id = |id: &str| run.tasks.iter().find(|item| item.id == id).unwrap();
        assert_eq!(by_id("auto:s1:0").post_retry_eligible, Some(false));
        assert_eq!(by_id("auto:s2:0").post_retry_eligible, Some(true));
        assert_eq!(by_id("auto:ghost:0").post_retry_eligible, Some(false));
        assert_eq!(by_id("merge:g").post_retry_eligible, None);
        assert_eq!(by_id("manual:burn:s2").post_retry_eligible, None);

        // 源封装已被移入回收站时不能把必败重试当成可恢复。
        let mut deleted_source = valid.clone();
        deleted_source.source_deleted = true;
        let mut deleted_task = valid_task.clone();
        deleted_task.id = "auto:s2:deleted".into();
        let mut deleted_draft = RunDraft::new("session:g-deleted".into());
        deleted_draft.session = Some(deleted_source.clone());
        deleted_draft.sessions = vec![deleted_source];
        deleted_draft.tasks = vec![deleted_task];
        let deleted_run = finish_run(deleted_draft, 500);
        assert_eq!(deleted_run.tasks[0].post_retry_eligible, Some(false));

        let incidents = build_incidents(
            &[run],
            &[empty.clone(), valid.clone()],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            500,
        );
        let task_incidents: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.code == "task_failed")
            .collect();
        assert_eq!(task_incidents.len(), 1);
        assert_eq!(
            task_incidents[0].task_id.as_deref(),
            Some("auto:s2:0"),
            "空片段/失联任务不能遮挡同组可恢复的失败任务"
        );
        assert_eq!(task_incidents[0].action, "retry_post");

        // 只有空片段失败时仍报告事项，但不给必败的 retry_post 动作。
        let mut empty_only = empty.clone();
        empty_only.group_id = None;
        let mut empty_only_task = empty_task;
        empty_only_task.session_id = Some(empty_only.id.clone());
        let mut draft = RunDraft::new(format!("session:{}", empty_only.id));
        draft.started_at = 100;
        draft.ended_at = Some(210);
        draft.session = Some(empty_only.clone());
        draft.sessions = vec![empty_only.clone()];
        draft.tasks = vec![empty_only_task];
        let run = finish_run(draft, 500);
        assert_eq!(run.tasks[0].post_retry_eligible, Some(false));
        let incidents = build_incidents(
            &[run],
            &[empty_only],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            500,
        );
        let incident = incidents
            .iter()
            .find(|incident| incident.code == "task_failed")
            .expect("空片段失败仍应保留任务事项");
        assert_eq!(incident.action, "open_task");
    }

    #[test]
    fn merge_failure_is_not_routed_to_post_retry_and_optional_field_is_omitted() {
        let mut merge = task("merge:g", "merge", "failed", None);
        merge.session_id = Some("s2".into());
        merge.finished_at = Some(220);
        let mut draft = RunDraft::new("task:merge:g".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.tasks = vec![merge];
        let run = finish_run(draft, 500);
        let merge_task = &run.tasks[0];
        assert_eq!(merge_task.post_retry_eligible, None);
        let value = serde_json::to_value(merge_task).unwrap();
        assert!(
            value.get("postRetryEligible").is_none(),
            "非 post/remux 任务不序列化可选可重试字段"
        );
        let incidents = build_incidents(
            &[run],
            &[],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            500,
        );
        let incident = incidents
            .iter()
            .find(|incident| incident.code == "task_failed")
            .expect("合并失败异常可见");
        assert_eq!(incident.action, "open_task");

        let mut post = task("auto:s2:0", "post", "failed", Some(1));
        post.post_retry_eligible = Some(false);
        let value = serde_json::to_value(&post).unwrap();
        assert_eq!(
            value.get("postRetryEligible"),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn pending_post_output_receipt_keeps_recovery_eligible_without_disk_probe() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_path,file_size,duration_ms,source_path,post_mode,post_state)
             VALUES
               ('s-pending','r',{0},{1},'finished','stopped','{6}',0,1000,'{6}','convert','failed'),
               ('s-no','r',{2},{3},'finished','stopped','{7}',0,1000,'{7}','convert','failed');
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
               ('auto:s-pending:0','post','转封装','failed',40,'post','boom','s-pending','r',{4},{1}),
               ('auto:s-no:0','post','转封装','failed',40,'post','boom','s-no','r',{5},{3});
             INSERT INTO post_output_receipt(session_id,receipt) VALUES ('s-pending','{}');",
            now - 300,
            now - 200,
            now - 100,
            now - 50,
            now - 250,
            now - 80,
            root.path().join("pending.flv").to_string_lossy().replace('\'', "''"),
            root.path().join("no.flv").to_string_lossy().replace('\'', "''"),
        ))
        .unwrap();
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        let pending_run = center
            .history
            .iter()
            .chain(&center.attention_runs)
            .find(|run| run.id == "session:s-pending")
            .expect("待登记场次可见");
        let pending_task = pending_run
            .tasks
            .iter()
            .find(|task| task.id == "auto:s-pending:0")
            .unwrap();
        assert_eq!(
            pending_task.post_retry_eligible,
            Some(true),
            "已登记待发布回执应保留恢复入口，源文件不在盘上也不在轮询时 stat"
        );
        let no_run = center
            .history
            .iter()
            .chain(&center.attention_runs)
            .find(|run| run.id == "session:s-no")
            .expect("无回执场次可见");
        let no_task = no_run
            .tasks
            .iter()
            .find(|task| task.id == "auto:s-no:0")
            .unwrap();
        assert_eq!(no_task.post_retry_eligible, Some(false));
        let pending_incident = center
            .incidents
            .iter()
            .find(|incident| incident.task_id.as_deref() == Some("auto:s-pending:0"))
            .unwrap();
        assert_eq!(pending_incident.action, "retry_post");
        let no_incident = center
            .incidents
            .iter()
            .find(|incident| incident.task_id.as_deref() == Some("auto:s-no:0"))
            .unwrap();
        assert_eq!(no_incident.action, "open_task");
    }

    #[test]
    fn empty_and_normal_clip_mixed_failures_keep_retry_on_normal_clip() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_path,file_size,duration_ms,source_path,post_mode,post_state,group_id,clip_index,error)
             VALUES
               ('s-empty','r',{0},{1},'failed','empty','{6}',0,1000,'{6}','convert','failed','h',0,'空录制'),
               ('s-normal','r',{2},{3},'finished','stopped','{7}',1024,1000,'{7}','convert','failed','h',1,NULL);
             INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,finished_at)
             VALUES
               ('auto:s-empty:0','post','转封装','failed',40,'post','空段失败','s-empty','r',{4},{1}),
               ('auto:s-normal:0','post','转封装','failed',40,'post','磁盘满','s-normal','r',{5},{3});",
            now - 300,
            now - 200,
            now - 150,
            now - 50,
            now - 250,
            now - 100,
            root.path().join("s-empty.flv").to_string_lossy().replace('\'', "''"),
            root.path().join("s-normal.flv").to_string_lossy().replace('\'', "''"),
        ))
        .unwrap();
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            100,
        )
        .unwrap();
        let run = center
            .history
            .iter()
            .chain(&center.attention_runs)
            .find(|run| run.id == "session:h")
            .expect("多片段混合失败场次可见");
        assert!(
            run.bytes > 0,
            "组代表字节数来自正常段，不能据此给空片段重试"
        );
        let empty = run
            .tasks
            .iter()
            .find(|task| task.id == "auto:s-empty:0")
            .unwrap();
        let normal = run
            .tasks
            .iter()
            .find(|task| task.id == "auto:s-normal:0")
            .unwrap();
        assert_eq!(empty.post_retry_eligible, Some(false));
        assert_eq!(normal.post_retry_eligible, Some(true));
        let retry_incident = center
            .incidents
            .iter()
            .find(|incident| incident.action == "retry_post")
            .expect("正常片段应保留可重试入口");
        assert_eq!(retry_incident.task_id.as_deref(), Some("auto:s-normal:0"));
        assert!(center
            .incidents
            .iter()
            .any(|incident| incident.id == "record:s-empty"));
        assert_eq!(
            center.summary.failed, 1,
            "同场多个事项仍按场次计一次近 24h 失败"
        );
    }

    #[test]
    fn record_failed_selects_latest_recent_member_and_filters_real_failures() {
        let now = 1_000_000;
        let cutoff = now - DAY_SECS;
        let mut old = recorded_session("done");
        old.id = "g-old".into();
        old.group_id = Some("g".into());
        old.clip_index = 1;
        old.status = "failed".into();
        old.reason = Some("error".into());
        old.file_size = 100;
        old.started_at = now - 31 * 3600;
        old.ended_at = Some(now - 26 * 3600);
        old.error = Some("旧片段失败".into());
        let mut recent = recorded_session("done");
        recent.id = "g-recent".into();
        recent.group_id = Some("g".into());
        recent.clip_index = 0;
        recent.status = "failed".into();
        recent.reason = Some("error".into());
        recent.file_size = 100;
        recent.started_at = now - 46 * 3600;
        recent.ended_at = Some(now - 3 * 3600);
        recent.error = Some("近期片段失败".into());

        // 旧失败成员排在前面（开始时间更晚），仍必须按结束时间选中近期成员。
        let incidents = build_incidents(
            &[],
            &[old.clone(), recent.clone()],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            now,
        );
        let records: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.code == "record_failed")
            .collect();
        assert_eq!(records.len(), 1, "同组录制失败只保留一条");
        assert_eq!(records[0].id, "record:g-recent");
        assert_eq!(records[0].at, now - 3 * 3600);

        // 同组再加一条更晚失败的成员，仍按组去重并选中最新结束时间。
        let mut latest = recent.clone();
        latest.id = "g-latest".into();
        latest.started_at = now - 35 * 3600;
        latest.ended_at = Some(now - 3600);
        latest.error = Some("最新片段失败".into());
        let incidents = build_incidents(
            &[],
            &[old, recent, latest],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            now,
        );
        let records: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.code == "record_failed")
            .collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "record:g-latest");
        assert_eq!(records[0].at, now - 3600);

        // 边界：结束时间恰好等于 cutoff 纳入，早 1 秒排除；app_exit 中断、
        // 已吸收行与正常 0 字节段都不是失败录制。
        let mut edge_in = recorded_session("done");
        edge_in.id = "edge-in".into();
        edge_in.status = "failed".into();
        edge_in.reason = Some("error".into());
        edge_in.started_at = cutoff - 60;
        edge_in.ended_at = Some(cutoff);
        let mut edge_out = edge_in.clone();
        edge_out.id = "edge-out".into();
        edge_out.started_at = cutoff - 61;
        edge_out.ended_at = Some(cutoff - 1);
        let mut aborted = edge_in.clone();
        aborted.id = "aborted-disk".into();
        aborted.status = "aborted".into();
        aborted.reason = Some("disk_lost".into());
        aborted.started_at = now - 1000;
        aborted.ended_at = Some(now - 500);
        let mut app_exit = edge_in.clone();
        app_exit.id = "aborted-exit".into();
        app_exit.status = "aborted".into();
        app_exit.reason = Some("app_exit".into());
        app_exit.started_at = now - 1000;
        app_exit.ended_at = Some(now - 400);
        let mut absorbed = edge_in.clone();
        absorbed.id = "absorbed".into();
        absorbed.status = "absorbed".into();
        absorbed.reason = Some("error".into());
        absorbed.started_at = now - 900;
        absorbed.ended_at = Some(now - 300);
        let mut normal_empty = edge_in.clone();
        normal_empty.id = "normal-empty".into();
        normal_empty.status = "finished".into();
        normal_empty.reason = Some("empty".into());
        normal_empty.file_size = 0;
        normal_empty.started_at = now - 800;
        normal_empty.ended_at = Some(now - 200);
        let incidents = build_incidents(
            &[],
            &[edge_in, edge_out, aborted, app_exit, absorbed, normal_empty],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            now,
        );
        let ids: HashSet<&str> = incidents
            .iter()
            .filter(|incident| incident.code == "record_failed")
            .map(|incident| incident.id.as_str())
            .collect();
        assert!(ids.contains("record:edge-in"), "边界时刻应纳入");
        assert!(ids.contains("record:aborted-disk"));
        assert!(!ids.contains("record:edge-out"));
        assert!(!ids.contains("record:aborted-exit"));
        assert!(!ids.contains("record:absorbed"));
        assert!(!ids.contains("record:normal-empty"));
    }

    #[test]
    fn record_failed_dedupes_same_session_task_fault_but_keeps_other_clip_failure() {
        let now = 1_000_000;
        let mut s1 = recorded_session("done");
        s1.id = "s1".into();
        s1.group_id = Some("g".into());
        s1.clip_index = 0;
        s1.status = "failed".into();
        s1.reason = Some("error".into());
        s1.file_size = 100;
        s1.started_at = now - 300;
        s1.ended_at = Some(now - 100);
        s1.error = Some("录制失败".into());
        let mut s2 = s1.clone();
        s2.id = "s2".into();
        s2.clip_index = 1;
        s2.started_at = now - 280;
        s2.ended_at = Some(now - 50);
        s2.error = Some("另一片段录制失败".into());

        for (kind, task_id) in [
            ("post", "auto:s1:0"),
            ("finalize", "finalize:s1"),
            ("burn", "burn:s1"),
        ] {
            let mut s1 = s1.clone();
            if kind == "post" {
                // 保留失败的 post 任务记录；其余类型不让 session 的 post_state 参与合成失败任务。
                s1.post_state = "failed".into();
            }
            let mut broken = task(task_id, kind, "failed", Some(1));
            broken.session_id = Some("s1".into());
            broken.finished_at = Some(now - 90);
            let mut draft = RunDraft::new("session:g".into());
            draft.started_at = now - 300;
            draft.ended_at = Some(now - 50);
            draft.session = Some(s2.clone());
            draft.sessions = vec![s1.clone(), s2.clone()];
            if kind == "finalize" {
                draft.finalize_tasks.push(broken);
            } else {
                draft.tasks.push(broken);
            }
            let run = finish_run(draft, now);
            let incidents = build_incidents(
                &[run],
                &[s1, s2.clone()],
                &HashMap::new(),
                &Default::default(),
                &[],
                Some("/opt/ffmpeg"),
                Path::new("/tmp"),
                now,
            );
            let task_incidents: Vec<_> = incidents
                .iter()
                .filter(|incident| incident.code == "task_failed")
                .collect();
            assert_eq!(task_incidents.len(), 1, "{kind}");
            assert_eq!(task_incidents[0].task_id.as_deref(), Some(task_id));
            let record_ids: Vec<_> = incidents
                .iter()
                .filter(|incident| incident.code == "record_failed")
                .map(|incident| incident.id.as_str())
                .collect();
            assert_eq!(
                record_ids,
                vec!["record:s2"],
                "{kind}: 同场同 session 的任务失败去重，另一片段录制失败独立保留"
            );
        }
    }

    #[test]
    fn mixed_finalize_record_post_and_burn_failures_stay_independent() {
        let now = 1_000_000;
        let mut s1 = recorded_session("failed");
        s1.id = "s1".into();
        s1.group_id = Some("g".into());
        s1.clip_index = 0;
        s1.status = "failed".into();
        s1.reason = Some("error".into());
        s1.file_size = 1024;
        s1.started_at = now - 500;
        s1.ended_at = Some(now - 400);
        s1.error = Some("录制失败".into());
        let mut s2 = recorded_session("done");
        s2.id = "s2".into();
        s2.group_id = Some("g".into());
        s2.clip_index = 1;
        s2.file_size = 2048;
        s2.started_at = now - 480;
        s2.ended_at = Some(now - 300);
        s2.burn_state = "failed".into();
        s2.burn_error = Some("烧录失败".into());
        let mut s3 = s2.clone();
        s3.id = "s3".into();
        s3.clip_index = 2;
        s3.status = "failed".into();
        s3.reason = Some("error".into());
        s3.burn_state = "none".into();
        s3.burn_error = None;
        s3.error = Some("另一片段录制失败".into());
        s3.ended_at = Some(now - 200);

        let mut finalize = task("finalize:s1", "finalize", "failed", None);
        finalize.session_id = Some("s1".into());
        finalize.finished_at = Some(now - 390);
        let mut post = task("auto:s1:0", "post", "failed", Some(1));
        post.session_id = Some("s1".into());
        post.finished_at = Some(now - 380);
        let mut burn = task("burn:s2", "burn", "failed", Some(2));
        burn.session_id = Some("s2".into());
        burn.finished_at = Some(now - 370);

        let mut draft = RunDraft::new("session:g".into());
        draft.started_at = now - 500;
        draft.ended_at = Some(now - 200);
        draft.session = Some(s2.clone());
        draft.sessions = vec![s1.clone(), s2.clone(), s3.clone()];
        draft.finalize_tasks.push(finalize);
        draft.tasks = vec![post, burn];
        let run = finish_run(draft, now);
        let post_task = run.tasks.iter().find(|item| item.kind == "post").unwrap();
        let burn_task = run.tasks.iter().find(|item| item.kind == "burn").unwrap();
        let finalize_task = run
            .tasks
            .iter()
            .find(|item| item.kind == "finalize")
            .unwrap();
        assert_eq!(post_task.post_retry_eligible, Some(true));
        assert_eq!(burn_task.post_retry_eligible, None);
        assert_eq!(finalize_task.post_retry_eligible, None);

        let incidents = build_incidents(
            &[run],
            &[s1, s2, s3],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            now,
        );
        let task_ids: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.code == "task_failed")
            .map(|incident| incident.task_id.as_deref())
            .collect();
        assert_eq!(task_ids, vec![Some("auto:s1:0")]);
        let record_ids: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.code == "record_failed")
            .map(|incident| incident.id.as_str())
            .collect();
        assert_eq!(
            record_ids,
            vec!["record:s3"],
            "s1 的同场任务/录制失败去重，s3 的独立录制失败仍保留"
        );
    }

    #[test]
    fn record_failed_out_of_page_matches_summary_and_recovers() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://example.org/1','h','t',1,1);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,reason,file_size,group_id,clip_index,post_mode,post_state,error)
             VALUES
               ('g-old','r',{0},{1},'failed','error',100,'g',1,'source','done','旧片段'),
               ('g-recent','r',{2},{3},'failed','error',100,'g',0,'source','done','近期片段'),
               ('new1','r',{4},{5},'finished','stopped',100,NULL,0,'source','done',NULL);",
            now - 31 * 3600,
            now - 26 * 3600,
            now - 46 * 3600,
            now - 3 * 3600,
            now - 20,
            now - 10,
        ))
        .unwrap();
        let snapshot = |limit| {
            build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                limit,
            )
            .unwrap()
        };
        let center = snapshot(1);
        assert_eq!(center.history[0].id, "session:new1");
        assert!(center
            .attention_runs
            .iter()
            .any(|run| run.id == "session:g"));
        assert_eq!(center.summary.failed, 1);
        let records: Vec<_> = center
            .incidents
            .iter()
            .filter(|incident| incident.code == "record_failed")
            .collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "record:g-recent");
        assert_eq!(records[0].at, now - 3 * 3600);

        // 失败状态恢复后，分页外场次与汇总一致消失。
        db.exec_batch_for_test(
            "UPDATE record_session SET status='finished', reason='stopped', error=NULL WHERE group_id='g';",
        )
        .unwrap();
        let recovered = snapshot(1);
        assert_eq!(recovered.summary.failed, 0);
        assert!(recovered
            .incidents
            .iter()
            .all(|incident| incident.code != "record_failed"));
        assert!(recovered
            .attention_runs
            .iter()
            .all(|run| run.id != "session:g"));
    }

    #[test]
    fn group_history_uses_latest_activity_and_all_interleaved_clips() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<215)
             INSERT INTO record_session(id,room_id,started_at,ended_at,status)
             SELECT 's'||n,'r',10+n,11+n,'finished' FROM seq;
             INSERT INTO record_session(id,room_id,group_id,clip_index,started_at,ended_at,status)
             VALUES ('a','r','g',0,2,3,'finished'), ('b','r','g',1,4,5,'finished'),
                    ('c','r','g',2,220,221,'finished');
             UPDATE record_session SET file_size=10 WHERE group_id='g';
             UPDATE record_session SET burn_state='failed',burn_error='disk full' WHERE id='b';
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at,finished_at)
             VALUES ('burn-b','burn','clip','failed','b','r',unixepoch()-90001,unixepoch()-90000);"
        ).unwrap();
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        for limit in [100, 300] {
            let center = build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                limit,
            )
            .unwrap();
            let run = &center.history[0];
            assert_eq!(run.id, "session:g");
            assert_eq!(run.bytes, 30);
            assert_eq!(run.capture_ended_at, Some(221));
            assert!(run.ended_at > run.capture_ended_at);
            assert_eq!(run.state, "failed");
            let burned = run.tasks.iter().find(|t| t.id == "burn-b").unwrap();
            assert_eq!(burned.session_id.as_deref(), Some("b"));
            assert_eq!((burned.clip_index, burned.clip_count), (Some(2), 3));
            assert!(!center
                .incidents
                .iter()
                .any(|incident| incident.task_id.as_deref() == Some("burn-b")));
            assert_eq!(center.history.len(), limit.min(216));
            assert_eq!(center.history_has_more, limit == 100);
        }
    }

    #[test]
    fn empty_history_and_large_group_with_recovered_and_live_jobs() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let snapshot = |limit| {
            build(
                &db,
                &recorder,
                &jobs,
                &Default::default(),
                Some("ffmpeg"),
                limit,
            )
            .unwrap()
        };
        let changed = tempfile::tempdir().unwrap();
        recorder.set_media_root(changed.path().into());
        let empty = snapshot(1);
        assert_eq!(
            empty.system.media_root,
            changed.path().display().to_string()
        );
        assert!(empty.history.is_empty() && empty.running.is_empty() && !empty.history_has_more);
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('room','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<6001)
             INSERT INTO record_session(id,room_id,group_id,clip_index,started_at,ended_at,status,file_size,post_state)
             SELECT 's'||n,'room','long',n-1,n,n+1,'finished',7,'failed' FROM seq;
             INSERT INTO record_session(id,room_id,started_at,ended_at,status)
             VALUES ('a','room',10001,10002,'finished'),('b','room',10001,10002,'finished'),
                    ('working','room',3,4,'finished');
             INSERT INTO task_history(id,kind,title,state,session_id,room_id,started_at)
             VALUES ('left-queued','burn','burn','queued','s3001','room',10);"
        ).unwrap();
        jobs.mark_interrupted();
        jobs.start_external(
            "live-queued",
            "burn",
            "burn",
            None,
            Some("working".into()),
            Some("room".into()),
        );
        for limit in [1, 2, 3] {
            let center = snapshot(limit);
            assert_eq!(center.running.len(), 1);
            assert_eq!(center.running[0].id, "session:working");
            assert_eq!(center.history.len(), limit);
            assert_eq!(center.history_has_more, limit < 3);
            let big = &center.history[0];
            assert_eq!(big.id, "session:long");
            assert_eq!(big.bytes, 6001 * 7);
            assert_eq!(big.tasks.len(), 6002);
            let recovered = big.tasks.iter().find(|t| t.id == "left-queued").unwrap();
            assert_eq!(recovered.state, "interrupted");
            assert_eq!(
                (recovered.clip_index, recovered.clip_count),
                (Some(3001), 6001)
            );
            if limit >= 2 {
                assert_eq!(center.history[1].id, "session:a");
            }
            if limit == 3 {
                assert_eq!(center.history[2].id, "session:b");
            }
        }
    }

    #[test]
    fn active_burn_of_only_finished_group_has_no_more_history() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status)
             VALUES ('s','r',1,2,'finished');"
        ).unwrap();
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let _guard = jobs.begin_for("burn", "clip", None, Some("s".into()), Some("r".into()));
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            1,
        )
        .unwrap();
        assert_eq!(center.running.len(), 1);
        assert!(center.history.is_empty());
        assert!(!center.history_has_more);
    }

    #[test]
    fn starting_record_is_running_not_done() {
        let mut record = task("record:room-1", "record", "running", None);
        record.stage = Some("starting".into());
        record.session_id = None;
        let mut draft = RunDraft::new("task:record:room-1".into());
        draft.started_at = 100;
        draft.record_task = Some(record);

        let run = finish_run(draft, 150);
        assert_eq!(run.state, "recording");
        assert_eq!(run.stage, "starting");
        // 还没拿到 session，收尾/后处理/入库都应等待，而不是提前标成 skipped。
        assert_eq!(
            run.stages
                .iter()
                .map(|stage| (stage.key.as_str(), stage.state.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("record", "active"),
                ("finalize", "pending"),
                ("post", "pending"),
                ("commit", "pending"),
            ]
        );
    }

    #[test]
    fn failed_task_marks_the_run_failed() {
        let run = finish_run(
            draft(vec![task("auto:sess:0", "post", "failed", Some(1))]),
            200,
        );
        assert_eq!(run.state, "failed");
        assert_eq!(run.stage, "failed");
    }

    #[test]
    fn history_cap_keeps_sessions_before_standalone_tasks() {
        let mut runs = vec![
            history_run("task:merge", 400),
            history_run("session:s1", 300),
            history_run("session:s2", 200),
            history_run("task:export", 100),
        ];
        let kept = cap_history_runs(&mut runs, 2);
        assert_eq!(kept, 2);
        assert_eq!(
            runs.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(),
            vec!["session:s1", "session:s2"]
        );
    }

    #[test]
    fn history_cap_reserves_spare_slots_for_standalone_tasks() {
        let mut runs = vec![
            history_run("session:s1", 300),
            history_run("task:merge", 200),
            history_run("task:export", 100),
        ];
        let kept = cap_history_runs(&mut runs, 3);
        assert_eq!(kept, 1);
        assert_eq!(runs.len(), 3);
    }

    #[test]
    fn failed_post_wins_over_failed_finalize_in_incident() {
        let mut post = task("auto:sess:0", "post", "failed", Some(1));
        post.finished_at = Some(200);
        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(200);
        draft.session = Some(recorded_session("failed"));
        draft.tasks = vec![post];
        draft.finalize_failed = true;
        let run = finish_run(draft, 300);
        assert_eq!(
            incident_task(&run).map(|task| task.kind.as_str()),
            Some("post")
        );

        let incidents = build_incidents(
            &[run],
            &[recorded_session("failed")],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            300,
        );
        assert_eq!(incidents[0].action, "retry_post");
    }

    #[test]
    fn empty_recording_failure_does_not_expose_retry_post() {
        let mut empty = recorded_session("failed");
        empty.status = "failed".into();
        empty.reason = Some("empty".into());
        empty.file_size = 0;
        empty.error = Some("录制没有产生任何数据".into());
        empty.post_error = Some("没有生成任何片段".into());

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.ended_at = Some(101);
        draft.session = Some(empty.clone());
        let run = finish_run(draft, 300);

        assert!(
            !run.tasks.iter().any(|t| t.kind == "post"),
            "0 字节空录制失败不应合成可重试的后处理任务"
        );
        let incidents = build_incidents(
            &[run],
            &[empty],
            &HashMap::new(),
            &Default::default(),
            &[],
            Some("/opt/ffmpeg"),
            Path::new("/tmp"),
            300,
        );
        assert!(
            incidents.iter().all(|inc| inc.action != "retry_post"),
            "空录制异常卡不应暴露重试后处理按钮"
        );
    }

    #[test]
    fn closed_capture_recording_row_shows_pending_recovery_and_manifest_retry() {
        let mut session = recorded_session("pending");
        session.status = "recording".into();
        session.ended_at = None;
        session.post_state = "recording".into();
        session.started_at = 100;
        session.file_path = Some("/tmp/missing-old.flv".into());
        session.file_size = 0;
        session.duration_ms = 0;

        let mut draft = RunDraft::new("session:session-1".into());
        draft.started_at = 100;
        draft.session = Some(session.clone());
        draft.sessions = vec![session];
        draft.capture_closed.insert("session-1".into(), 250);
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 1_000);

        assert_eq!(run.state, "failed");
        assert_eq!(run.stages[0].state, "done");
        assert_eq!(run.stages[1].state, "failed");
        assert!(run.finalize_retry_ready);
        assert_eq!(run.ended_at, Some(250));
        assert_eq!(run.capture_ended_at, Some(250));
        assert_eq!(run.duration_ms, 150_000);
        let pending = run
            .tasks
            .iter()
            .find(|task| task.kind == "finalize")
            .expect("应有待恢复的收尾任务");
        assert_eq!(pending.state, "failed");
        let message = pending.message.as_deref().unwrap_or_default();
        assert!(
            message.contains("待恢复") || message.contains("Pending recovery"),
            "待恢复说明缺失: {message}"
        );

        // 没有清单时仍显示待恢复，但不能给出点了必报错的重试入口。
        let mut no_manifest = RunDraft::new("session:session-1".into());
        let mut session = recorded_session("pending");
        session.status = "recording".into();
        session.ended_at = None;
        no_manifest.started_at = 100;
        no_manifest.session = Some(session.clone());
        no_manifest.sessions = vec![session];
        no_manifest.capture_closed.insert("session-1".into(), 250);
        let run = finish_run(no_manifest, 1_000);
        assert_eq!(run.state, "failed");
        assert!(!run.finalize_retry_ready);

        // 启动恢复期间隐藏并发重试入口。
        let mut blocked = RunDraft::new("session:session-1".into());
        let mut session = recorded_session("pending");
        session.status = "recording".into();
        session.ended_at = None;
        blocked.started_at = 100;
        blocked.session = Some(session.clone());
        blocked.sessions = vec![session];
        blocked.capture_closed.insert("session-1".into(), 250);
        blocked.finalize_manifest_ready = true;
        blocked.retry_blocked = true;
        let run = finish_run(blocked, 1_000);
        assert!(!run.finalize_retry_ready);
    }

    #[test]
    fn same_scene_live_capture_wins_over_old_segment_finalize() {
        let mut old = recorded_session("pending");
        old.id = "old".into();
        old.group_id = Some("group-live".into());
        old.status = "recording".into();
        old.ended_at = None;
        old.post_state = "recording".into();
        old.started_at = 100;
        let mut live = recorded_session("pending");
        live.id = "live".into();
        live.group_id = Some("group-live".into());
        live.status = "recording".into();
        live.ended_at = None;
        live.post_state = "recording".into();
        live.quality = Some("超清".into());
        // 同秒开始，且旧段 id 排序更靠前，仍必须由真实采集快照决定主会话。
        live.started_at = 200;

        let mut record_task = task("record:live", "record", "running", None);
        record_task.session_id = Some("live".into());
        record_task.stage = Some("recording".into());
        let mut finalize = task("finalize:old", "finalize", "failed", None);
        finalize.session_id = Some("old".into());
        finalize.finished_at = Some(180);

        let mut draft = RunDraft::new("session:group-live".into());
        draft.started_at = 100;
        draft.session = Some(live.clone());
        draft.sessions = vec![old, live];
        draft.record_task = Some(record_task);
        draft.live_session_id = Some("live".into());
        draft.live_duration_ms = Some(Some(30_000));
        draft.capture_closed.insert("old".into(), 150);
        draft.finalize_tasks = vec![finalize];
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 400);

        assert_eq!(run.state, "recording");
        assert_eq!(run.stage, "recording");
        assert_eq!(run.stages[0].state, "active");
        assert_eq!(run.duration_ms, 30_000, "旧段不能复用新段的实时进度或叠加");
        assert_eq!(run.ended_at, None);
        assert_eq!(run.capture_ended_at, None);
        assert_eq!(run.quality.as_deref(), Some("超清"));
        assert!(run
            .tasks
            .iter()
            .any(|task| task.id == "record:live" && task.state == "running"));

        // 旧段正在收尾时，真实采集仍优先显示录制中，且不提供并发的收尾重试。
        let mut old = recorded_session("pending");
        old.id = "old".into();
        old.group_id = Some("group-live".into());
        old.status = "recording".into();
        old.ended_at = None;
        old.started_at = 100;
        let mut live = recorded_session("pending");
        live.id = "live".into();
        live.group_id = Some("group-live".into());
        live.status = "recording".into();
        live.ended_at = None;
        live.started_at = 200;
        let mut record_task = task("record:live", "record", "running", None);
        record_task.session_id = Some("live".into());
        record_task.stage = Some("recording".into());
        let mut finalize = task("finalize:old", "finalize", "running", None);
        finalize.session_id = Some("old".into());
        let mut draft = RunDraft::new("session:group-live".into());
        draft.started_at = 100;
        draft.session = Some(live.clone());
        draft.sessions = vec![old, live];
        draft.record_task = Some(record_task);
        draft.live_session_id = Some("live".into());
        draft.live_duration_ms = Some(Some(30_000));
        draft.capture_closed.insert("old".into(), 150);
        draft.finalize_tasks = vec![finalize];
        draft.finalize_manifest_ready = true;
        let run = finish_run(draft, 400);
        assert_eq!(run.state, "recording");
        assert_eq!(run.stage, "recording");
        assert_eq!(
            run.stages
                .iter()
                .find(|stage| stage.key == "finalize")
                .unwrap()
                .state,
            "active"
        );
        assert!(!run.finalize_retry_ready);
    }

    #[test]
    fn build_keeps_closed_capture_pending_recovery_separate_from_new_scene() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state,capture_closed_at)
             VALUES ('old','r',100,NULL,'recording',0,'recording',150);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_size,post_state,capture_closed_at)
             VALUES ('new','r',200,NULL,'recording',0,'recording',NULL);",
        )
        .unwrap();
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            10,
        )
        .unwrap();

        let running = center
            .running
            .iter()
            .find(|run| run.id == "session:new")
            .expect("新场应保持真实录制任务");
        assert_eq!(running.state, "recording");
        let pending = center
            .history
            .iter()
            .find(|run| run.id == "session:old")
            .expect("安全关闭但未登记的旧行应单独显示待恢复");
        assert_eq!(pending.state, "failed");
        assert_eq!(pending.stages[1].state, "failed");
        assert!(!pending.finalize_retry_ready);
        assert!(center.running.iter().all(|run| run.id != "session:old"));
    }

    #[test]
    fn successful_merge_task_joins_merged_session_run_after_restart_and_pagination() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("task-center.db");
        {
            let db = Db::open(&db_path).unwrap();
            db.exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
                 VALUES ('r','bilibili','1','https://live.bilibili.com/1','host','room',0,0);
                 INSERT INTO record_session(id,room_id,group_id,clip_index,started_at,ended_at,status,reason,file_path,file_size,duration_ms,post_mode,post_state)
                 VALUES ('orig-a','r','orig-a',0,1,10,'finished','stopped','/tmp/a.mp4',100,1000,'source','done'),
                        ('orig-b','r','orig-a',1,2,20,'finished','stopped','/tmp/b.mp4',200,2000,'source','done'),
                        ('merged','r',NULL,0,35,40,'finished','merge','/tmp/merged.mp4',1234,5000,'source','done');
                 INSERT INTO task_history(id,kind,title,state,percent,stage,message,session_id,room_id,started_at,queued_at,finished_at)
                 VALUES ('job:merge','merge','合并','done',100,'done','合并 2 段','merged','r',30,30,40),
                        ('job:old-merge','merge','旧合并','done',100,'done',NULL,'merge:old-key','r',5,5,6);
                 INSERT INTO task_event(task_id,run_id,kind,stage,state,percent,message,at)
                 VALUES ('job:merge','session:merged','merge','queued','queued',0,NULL,30),
                        ('job:merge','session:merged','merge','done','done',100,'合并 2 段',40),
                        ('job:old-merge','session:merge:old-key','merge','done','done',100,NULL,6);",
            )
            .unwrap();
        }

        // 重新打开同一个 SQLite 文件模拟重启：归属已持久化，不靠内存 jobs。
        let db = std::sync::Arc::new(Db::open(&db_path).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let center = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            10,
        )
        .unwrap();

        let merged = center
            .history
            .iter()
            .find(|run| run.id == "session:merged")
            .expect("合并成片应有自己的 Run");
        assert_eq!(merged.started_at, 30);
        assert_eq!(merged.ended_at, Some(40));
        assert_eq!(merged.capture_ended_at, None);
        assert_eq!(merged.stages[0].key, "merging");
        assert_eq!(merged.duration_ms, 5000);
        assert_eq!(merged.bytes, 1234);
        assert_eq!(merged.tasks.len(), 1);
        let task = &merged.tasks[0];
        assert_eq!(task.id, "job:merge");
        assert_eq!(task.state, "done");
        assert_eq!(task.message.as_deref(), Some("合并 2 段"));
        assert_eq!(task.session_id.as_deref(), Some("merged"));
        assert_eq!(
            center
                .history
                .iter()
                .filter(|run| run.tasks.iter().any(|task| task.id == "job:merge"))
                .map(|run| run.id.as_str())
                .collect::<Vec<_>>(),
            vec!["session:merged"],
            "成功合并任务只能出现在成片 Run 里，不能再有独立任务卡"
        );
        assert!(center.history.iter().all(|run| run.id != "task:job:merge"));
        let original = center
            .history
            .iter()
            .find(|run| run.id == "session:orig-a")
            .expect("原录制组单列");
        assert!(original.tasks.is_empty());
        assert_eq!(original.duration_ms, 3000);
        assert_eq!(original.bytes, 300);
        assert!(center.history.iter().all(|run| run.id != "session:orig-b"));
        let legacy = center
            .history
            .iter()
            .find(|run| run.id == "task:job:old-merge")
            .expect("旧无可靠关联的成功合并任务保留为独立历史，不删除");
        assert_eq!(legacy.tasks.len(), 1);

        let events = db
            .task_event_page(&["session:merged".into()], None, 10)
            .unwrap()
            .events;
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|event| event.run_id.as_deref() == Some("session:merged")));
        assert_eq!(
            db.task_event_page(&["session:merge:old-key".into()], None, 10)
                .unwrap()
                .events
                .len(),
            1
        );

        // 分页只剩一个历史名额时，合并成片仍与任务一起出现且不重复。
        let page = build(
            &db,
            &recorder,
            &jobs,
            &Default::default(),
            Some("ffmpeg"),
            1,
        )
        .unwrap();
        assert_eq!(page.history.len(), 1);
        assert_eq!(page.history[0].id, "session:merged");
        assert!(page.history[0]
            .tasks
            .iter()
            .any(|task| task.id == "job:merge"));
    }

    fn history_run(id: &str, ended_at: i64) -> RunView {
        RunView {
            id: id.into(),
            room: None,
            media_kind: Some(MediaKind::Recording),
            state: "done".into(),
            stage: "done".into(),
            started_at: ended_at - 10,
            ended_at: Some(ended_at),
            capture_ended_at: Some(ended_at),
            failed_recently: false,
            duration_ms: 1_000,
            bytes: 1,
            quality: None,
            video_width: None,
            video_height: None,
            specs_mixed: false,
            output_mixed_dimensions: None,
            clips: Vec::new(),
            tasks: Vec::new(),
            stages: Vec::new(),
            finalize_retry_ready: false,
        }
    }

    #[test]
    fn run_media_specs_handle_live_mixed_groups_and_merged_outputs() {
        let make_session = |id: &str| {
            let mut s = recorded_session("done");
            s.id = id.into();
            s
        };
        let mut c0 = make_session("c0");
        c0.clip_index = 0;
        c0.quality = Some("蓝光".into());
        c0.video_width = Some(1920);
        c0.video_height = Some(1080);

        let mut c1 = make_session("c1");
        c1.clip_index = 1;
        c1.quality = Some("超清".into());
        c1.video_width = Some(1280);
        c1.video_height = Some(720);

        let d = RunDraft::new("session:c0".into());
        let mixed = resolve_run_media_specs(&d, &[c1.clone(), c0.clone()], false, None);
        assert_eq!(mixed.media_kind, Some(MediaKind::Recording));
        assert!(mixed.specs_mixed);
        assert_eq!(mixed.quality, None);
        assert_eq!(mixed.video_width, None);
        assert_eq!(mixed.video_height, None);
        assert_eq!(mixed.clips.len(), 2);
        assert_eq!(mixed.clips[0].session_id, "c0");
        assert_eq!(mixed.clips[0].clip_index, 1);
        assert_eq!(mixed.clips[0].video_width, Some(1920));
        assert_eq!(mixed.clips[1].session_id, "c1");
        assert_eq!(mixed.clips[1].clip_index, 2);
        assert_eq!(mixed.clips[1].video_width, Some(1280));

        // 同规格一致组返回统一实际画质与像素。
        let mut same1 = c0.clone();
        same1.id = "c1".into();
        same1.clip_index = 1;
        let consistent = resolve_run_media_specs(&d, &[c0.clone(), same1], false, None);
        assert!(!consistent.specs_mixed);
        assert_eq!(consistent.quality.as_deref(), Some("蓝光"));
        assert_eq!(consistent.video_width, Some(1920));
        assert_eq!(consistent.video_height, Some(1080));

        // 同档位仅 FLV/HLS/编码尾缀不同时视为一致组，返回去尾缀的档位名。
        let mut suffix_a = make_session("sa");
        suffix_a.clip_index = 0;
        suffix_a.quality = Some("原画 · FLV · H.264".into());
        suffix_a.video_width = Some(1920);
        suffix_a.video_height = Some(1080);
        let mut suffix_b = make_session("sb");
        suffix_b.clip_index = 1;
        suffix_b.quality = Some("原画 · HLS · H.265".into());
        suffix_b.video_width = Some(1920);
        suffix_b.video_height = Some(1080);
        let suffix_same = resolve_run_media_specs(&d, &[suffix_a, suffix_b], false, None);
        assert!(!suffix_same.specs_mixed);
        assert_eq!(suffix_same.quality.as_deref(), Some("原画"));
        assert_eq!(suffix_same.video_width, Some(1920));
        assert_eq!(suffix_same.video_height, Some(1080));

        // 进行中采集覆盖数据库旧值并返回当前活动段的实际值，同时保留 specsMixed 与 clips。
        let mut live_draft = RunDraft::new("session:c0".into());
        live_draft.live_quality = Some("原画".into());
        live_draft.live_video_width = Some(2560);
        live_draft.live_video_height = Some(1440);
        let mut unknown = c0.clone();
        unknown.id = "c1".into();
        unknown.clip_index = 1;
        unknown.video_width = None;
        unknown.video_height = None;
        let live_mixed =
            resolve_run_media_specs(&live_draft, &[c0.clone(), unknown], false, Some("c0"));
        assert!(live_mixed.specs_mixed);
        assert_eq!(live_mixed.quality.as_deref(), Some("原画"));
        assert_eq!(live_mixed.video_width, Some(2560));
        assert_eq!(live_mixed.video_height, Some(1440));
        assert_eq!(live_mixed.clips.len(), 2);
        assert_eq!(live_mixed.clips[0].quality.as_deref(), Some("原画"));
        assert_eq!(live_mixed.clips[0].video_width, Some(2560));
        assert!(live_mixed.clips[0].active);

        // 合并成片返回可辨类型和输出规格，不冒充录制档位。
        let mut merged = make_session("merged");
        merged.reason = Some("merge".into());
        merged.media_kind = MediaKind::Merge;
        merged.video_width = Some(1920);
        merged.video_height = Some(1080);
        merged.output_mixed_dimensions = Some(true);
        let out = resolve_run_media_specs(&d, &[merged], true, None);
        assert_eq!(out.media_kind, Some(MediaKind::Merge));
        assert_eq!(out.quality, None);
        assert_eq!(out.video_width, Some(1920));
        assert_eq!(out.video_height, Some(1080));
        assert_eq!(out.output_mixed_dimensions, Some(true));
        assert!(!out.specs_mixed);
        assert!(out.clips.is_empty());

        // 独立任务不标注媒体来源类型。
        let standalone = RunDraft::new("task:export-1".into());
        let task_specs = resolve_run_media_specs(&standalone, &[], false, None);
        assert_eq!(task_specs.media_kind, None);
    }

    #[test]
    fn run_media_specs_use_history_qn_identity_for_mixed_detection() {
        use omnirec_ipc::QualitySegment;

        let seg = |at: i64, qn: u32, quality: &str| QualitySegment {
            at,
            qn,
            quality: quality.into(),
            line: "l1".into(),
        };
        let make_clip = |id: &str,
                         clip_index: i64,
                         started_at: i64,
                         ended_at: i64,
                         quality: &str,
                         history: Vec<QualitySegment>,
                         size: (u32, u32)| {
            let mut clip = recorded_session("done");
            clip.id = id.into();
            clip.clip_index = clip_index;
            clip.started_at = started_at;
            clip.ended_at = Some(ended_at);
            clip.quality = Some(quality.into());
            clip.quality_history = history;
            clip.video_width = Some(size.0);
            clip.video_height = Some(size.1);
            clip
        };
        let draft = RunDraft::new("session:group".into());

        for (qns, mixed) in [
            ([40_000, 0, 10_000], false),
            ([10_000, 0, 25_000], true),
            ([10_000, 40_000, 25_000], true),
        ] {
            let history = vec![
                seg(100, qns[0], "原画"),
                seg(150, qns[1], "原画"),
                seg(200, qns[2], "原画"),
            ];
            let clips = [
                make_clip("a", 0, 100, 250, "原画", history.clone(), (1920, 1080)),
                make_clip("b", 1, 250, 300, "原画", history, (1920, 1080)),
            ];
            let specs = resolve_run_media_specs(&draft, &clips, false, None);
            assert_eq!(specs.specs_mixed, mixed, "{qns:?}");
            assert_eq!(specs.quality.as_deref(), (!mixed).then_some("原画"));
        }

        // 同 qn 改名、换格式和标签不制造混合。
        let rename_history = vec![
            seg(100, 10_000, "原画 · FLV"),
            seg(160, 10_000, "2K 原画（高帧率） · HLS"),
        ];
        let rename_0 = make_clip(
            "r0",
            0,
            100,
            150,
            "原画 · FLV · H.264",
            rename_history.clone(),
            (1920, 1080),
        );
        let rename_1 = make_clip(
            "r1",
            1,
            150,
            200,
            "2K 原画（高帧率） · HLS · H.265",
            rename_history,
            (1920, 1080),
        );
        let renamed = resolve_run_media_specs(&draft, &[rename_1, rename_0], false, None);
        assert!(!renamed.specs_mixed);
        assert_eq!(renamed.quality.as_deref(), Some("原画"));

        // 复用整场 history；按当前片段窗口取到不同 qn，同名同尺寸也必须判混合。
        let qn_diff_history = vec![seg(100, 10_000, "原画"), seg(150, 25_000, "原画")];
        let qn_0 = make_clip(
            "q0",
            0,
            100,
            150,
            "原画 · FLV",
            qn_diff_history.clone(),
            (1920, 1080),
        );
        let qn_1 = make_clip(
            "q1",
            1,
            150,
            200,
            "原画 · HLS",
            qn_diff_history,
            (1920, 1080),
        );
        let qn_mixed = resolve_run_media_specs(&draft, &[qn_0, qn_1], false, None);
        assert!(qn_mixed.specs_mixed);
        assert_eq!(qn_mixed.quality, None);
        assert_eq!(qn_mixed.video_width, None);
        assert_eq!(qn_mixed.video_height, None);

        // 部分片段有 qn、部分为空或 qn=0：展示档位相同则不算混合；档位不一致才保守判混合。
        let present_history = vec![seg(100, 10_000, "原画")];
        let zero_history = vec![seg(150, 0, "原画")];
        let partial_0 = make_clip(
            "p0",
            0,
            100,
            150,
            "原画 · FLV",
            present_history.clone(),
            (1920, 1080),
        );
        let partial_1 = make_clip("p1", 1, 150, 200, "原画 · HLS", zero_history, (1920, 1080));
        let partial_2 = make_clip("p2", 2, 200, 250, "原画", Vec::new(), (1920, 1080));
        let partial =
            resolve_run_media_specs(&draft, &[partial_0, partial_1, partial_2], false, None);
        assert!(!partial.specs_mixed);

        let partial_other = make_clip("p3", 1, 150, 200, "超清", Vec::new(), (1920, 1080));
        let partial_mismatch = resolve_run_media_specs(
            &draft,
            &[
                make_clip(
                    "p4",
                    0,
                    100,
                    150,
                    "原画",
                    present_history.clone(),
                    (1920, 1080),
                ),
                partial_other,
            ],
            false,
            None,
        );
        assert!(partial_mismatch.specs_mixed);

        // 即使 qn 相同，实测尺寸不同仍算混合。
        let dims_a = make_clip(
            "d0",
            0,
            100,
            150,
            "原画",
            present_history.clone(),
            (1920, 1080),
        );
        let dims_b = make_clip("d1", 1, 150, 200, "原画", present_history, (1280, 720));
        let dims_mixed = resolve_run_media_specs(&draft, &[dims_a, dims_b], false, None);
        assert!(dims_mixed.specs_mixed);

        // 单文件内部多档不做“多段规格不一致”，实际档名与分辨率照常展示。
        let single = make_clip(
            "single",
            0,
            100,
            200,
            "原画 · FLV",
            vec![seg(100, 10_000, "原画"), seg(150, 25_000, "2K 原画")],
            (2560, 1440),
        );
        let single_specs = resolve_run_media_specs(&draft, &[single], false, None);
        assert!(!single_specs.specs_mixed);
        assert_eq!(single_specs.quality.as_deref(), Some("原画 · FLV"));
        assert_eq!(single_specs.video_width, Some(2560));
        assert_eq!(single_specs.video_height, Some(1440));

        // 多片段组内某段自身跨档仍保留跨档判断；40000 哨兵不作为真实 qn。
        let conflict_0 = make_clip(
            "c0",
            0,
            100,
            200,
            "原画 · FLV",
            vec![seg(100, 10_000, "原画"), seg(150, 25_000, "2K 原画")],
            (2560, 1440),
        );
        let conflict_1 = make_clip(
            "c1",
            1,
            200,
            250,
            "原画 · FLV",
            vec![seg(100, 10_000, "原画")],
            (2560, 1440),
        );
        let conflict_mixed =
            resolve_run_media_specs(&draft, &[conflict_0, conflict_1], false, None);
        assert!(conflict_mixed.specs_mixed);

        let sentinel = make_clip(
            "s0",
            0,
            100,
            150,
            "原画",
            vec![seg(100, 40_000, "原画")],
            (1920, 1080),
        );
        let real_qn = make_clip(
            "s1",
            1,
            150,
            200,
            "原画",
            vec![seg(150, 10_000, "原画")],
            (1920, 1080),
        );
        let sentinel_specs = resolve_run_media_specs(&draft, &[sentinel, real_qn], false, None);
        assert!(!sentinel_specs.specs_mixed);
    }

    #[test]
    fn paused_or_disabled_rooms_do_not_contribute_last_checked() {
        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        let fresh = now - 5;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,monitor_paused,last_checked_at,created_at,updated_at) VALUES
             ('p-douyu','douyu','1','https://example.org/d1','h','t',1,1,{fresh},1,1),
             ('p-huya','huya','1','https://example.org/h1','h','t',1,1,{fresh},1,1);"
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![
            monitor_status("p-douyu", Some("ok"), Some(fresh), false, false, 10),
            monitor_status("p-huya", Some("failed"), Some(fresh), true, true, 10),
        ]);
        let center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        for platform in ["douyu", "huya"] {
            let health = center
                .platforms
                .iter()
                .find(|item| item.platform == platform)
                .unwrap();
            assert_eq!(
                health.last_checked_at, None,
                "{platform} 暂停房不得贡献最近检查"
            );
            assert_eq!(
                health.next_check_in_secs, None,
                "{platform} 暂停房不得贡献倒计时"
            );
            assert!(!health.checking && !health.backoff);
            assert_eq!(health.room_states[0].reason.as_deref(), Some("paused"));
        }
        // 关闭检测后同样不显示旧最近检查与旧状态。
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "0")
            .unwrap();
        db.exec_batch_for_test("UPDATE room SET monitor_paused = 0;")
            .unwrap();
        let disabled = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        let douyu = disabled
            .platforms
            .iter()
            .find(|platform| platform.platform == "douyu")
            .unwrap();
        assert_eq!(douyu.monitor_enabled, Some(false));
        assert_eq!(douyu.last_checked_at, None);
        assert_eq!(douyu.monitor_outcome, None);
    }

    #[test]
    fn unknown_live_reason_table_covers_all_reasons_and_precedence() {
        let cases: &[(bool, Option<bool>, Option<&str>, &str)] = &[
            (true, Some(true), Some("ok"), "paused"),
            (true, Some(false), Some("failed"), "paused"),
            (false, Some(false), Some("failed"), "disabled"),
            (false, None, Some("failed"), "unavailable"),
            (false, Some(true), Some("stale"), "stale"),
            (false, Some(true), Some("throttled"), "throttled"),
            (false, Some(true), Some("failed"), "failed"),
            (false, Some(true), Some("retry"), "retry"),
            (false, Some(true), Some("paused"), "network"),
            (false, Some(true), Some("unknown"), "unknown"),
            (false, Some(true), None, "pending"),
            (false, Some(true), Some("weird"), "unknown"),
        ];
        for (paused, enabled, outcome, expected) in cases {
            assert_eq!(
                unknown_live_reason(*paused, *enabled, *outcome),
                *expected,
                "paused={paused} enabled={enabled:?} outcome={outcome:?}"
            );
        }
        // 检测关闭/设置未知不能沿用旧失败/限流结果。
        let status = monitor_status("r", Some("failed"), Some(100), true, true, 10);
        let disabled = MonitorContext {
            enabled: Some(false),
            interval_secs: Some(30),
        };
        let unavailable = MonitorContext {
            enabled: None,
            interval_secs: None,
        };
        assert_eq!(
            effective_monitor_outcome(Some(&status), Some(100), true, disabled, 100),
            None
        );
        assert_eq!(
            effective_monitor_outcome(Some(&status), Some(100), true, unavailable, 100),
            None
        );
    }

    #[test]
    fn platform_room_states_map_reasons_routes_recording_and_disabled_states() {
        use crate::monitor::{CheckRoute, MonitorStats};
        use std::time::Instant;

        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        let fresh = now - 5;
        let stale = now - 3600;
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,monitor_paused,last_checked_at,created_at,updated_at) VALUES
             ('rs-live','bilibili','1','https://example.org/1','h','t',1,0,{fresh},1,1),
             ('rs-offline','bilibili','2','https://example.org/2','h','t',0,0,{fresh},1,1),
             ('rs-failed','bilibili','3','https://example.org/3','h','t',1,0,{fresh},1,1),
             ('rs-stale','bilibili','4','https://example.org/4','h','t',1,0,{stale},1,1),
             ('rs-paused','bilibili','5','https://example.org/5','h','t',1,1,{fresh},1,1),
             ('rs-pending','bilibili','6','https://example.org/6','h','t',1,0,NULL,1,1),
             ('rs-throttled','bilibili','7','https://example.org/7','h','t',1,0,{fresh},1,1),
             ('rs-retry','bilibili','8','https://example.org/8','h','t',1,0,{fresh},1,1),
             ('rs-network','bilibili','9','https://example.org/9','h','t',1,0,{fresh},1,1),
             ('rs-unknown','bilibili','10','https://example.org/10','h','t',1,0,{fresh},1,1),
             ('rs-no-outcome','bilibili','11','https://example.org/11','h','t',1,0,{fresh},1,1);"
        ))
        .unwrap();
        let statuses = monitor_status_map(vec![
            monitor_status("rs-live", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("rs-offline", Some("ok"), Some(fresh), false, false, 25),
            monitor_status("rs-failed", Some("failed"), Some(fresh), true, true, 20),
            monitor_status("rs-stale", Some("ok"), Some(stale), false, false, 30),
            monitor_status("rs-paused", Some("throttled"), Some(fresh), true, true, 3),
            monitor_status(
                "rs-throttled",
                Some("throttled"),
                Some(fresh),
                false,
                true,
                10,
            ),
            monitor_status("rs-retry", Some("retry"), Some(fresh), false, true, 10),
            monitor_status("rs-network", Some("paused"), Some(fresh), false, true, 10),
            monitor_status("rs-unknown", Some("unknown"), Some(fresh), false, false, 30),
            monitor_status("rs-no-outcome", None, Some(fresh), false, false, 15),
        ]);
        let stats = MonitorStats::new_at(now - 60);
        let dispatched = Instant::now();
        let routes = [
            ("rs-live", CheckRoute::Batch),
            ("rs-offline", CheckRoute::Single),
            ("rs-failed", CheckRoute::Fallback),
            ("rs-stale", CheckRoute::Snapshot),
            ("rs-paused", CheckRoute::Batch),
            ("rs-pending", CheckRoute::Single),
            ("rs-throttled", CheckRoute::Batch),
            ("rs-retry", CheckRoute::Single),
            ("rs-network", CheckRoute::Fallback),
            ("rs-unknown", CheckRoute::Snapshot),
            ("rs-no-outcome", CheckRoute::Single),
        ];
        for (room_id, route) in routes {
            stats.dispatch_tracked(
                "bilibili",
                room_id,
                crate::monitor::room_epoch(room_id),
                dispatched,
                route,
            );
        }
        let mut center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        apply_monitor_stats(&mut center, &stats);
        let bili = center
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.rooms, 11);
        assert_eq!(bili.live, 1);
        assert_eq!(bili.recording, 0);
        assert_eq!(bili.room_states.len(), 11);
        assert_eq!(
            bili.recording,
            bili.room_states
                .iter()
                .filter(|state| state.recording)
                .count() as i64
        );
        let state = |id: &str| {
            bili.room_states
                .iter()
                .find(|state| state.room_id == id)
                .unwrap_or_else(|| panic!("missing room state {id}"))
        };
        let expected = [
            ("rs-live", "live", None, "batch", false, false),
            ("rs-offline", "offline", None, "single", false, false),
            (
                "rs-failed",
                "unknown",
                Some("failed"),
                "fallback",
                true,
                true,
            ),
            (
                "rs-stale",
                "unknown",
                Some("stale"),
                "snapshot",
                false,
                false,
            ),
            (
                "rs-paused",
                "unknown",
                Some("paused"),
                "unknown",
                false,
                false,
            ),
            (
                "rs-pending",
                "unknown",
                Some("pending"),
                "single",
                false,
                false,
            ),
            (
                "rs-throttled",
                "unknown",
                Some("throttled"),
                "batch",
                false,
                true,
            ),
            ("rs-retry", "unknown", Some("retry"), "single", false, true),
            (
                "rs-network",
                "unknown",
                Some("network"),
                "fallback",
                false,
                true,
            ),
            (
                "rs-unknown",
                "unknown",
                Some("unknown"),
                "snapshot",
                false,
                false,
            ),
            (
                "rs-no-outcome",
                "unknown",
                Some("pending"),
                "single",
                false,
                false,
            ),
        ];
        for (id, live_state, reason, route, checking, backoff) in expected {
            let item = state(id);
            assert_eq!(item.live_state, live_state, "{id} live_state");
            assert_eq!(item.reason.as_deref(), reason, "{id} reason");
            assert_eq!(item.route, route, "{id} route");
            assert_eq!(item.checking, checking, "{id} checking");
            assert_eq!(item.backoff, backoff, "{id} backoff");
            assert!(!item.recording, "{id} recording independent");
        }
        let unconfirmed: Vec<String> = bili
            .room_states
            .iter()
            .filter(|state| state.live_state == "unknown")
            .map(|state| state.room_id.clone())
            .collect();
        assert_eq!(bili.unconfirmed_room_ids, unconfirmed);
        assert_eq!(bili.monitor_outcome.as_deref(), Some("failed"));

        // 全局关闭检测：除暂停房间外均为 disabled，旧路径/退避/检查中全部作废。
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "0")
            .unwrap();
        let mut disabled = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        apply_monitor_stats(&mut disabled, &stats);
        let bili = disabled
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_enabled, Some(false));
        assert_eq!(bili.monitor_outcome, None);
        assert_eq!(bili.live, 0);
        assert!(bili
            .room_states
            .iter()
            .all(|state| !state.checking && !state.backoff));
        for item in &bili.room_states {
            assert_eq!(item.live_state, "unknown");
            if item.room_id == "rs-paused" {
                assert_eq!(item.reason.as_deref(), Some("paused"));
            } else {
                assert_eq!(item.reason.as_deref(), Some("disabled"), "{}", item.room_id);
            }
            assert_eq!(item.route, "unknown", "{}", item.room_id);
        }

        // 设置读取失败：不伪装关闭，原因用 unavailable；真实已发生的派发路径仍保留。
        db.exec_batch_for_test("DROP TABLE app_setting;").unwrap();
        let mut unavailable = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        apply_monitor_stats(&mut unavailable, &stats);
        let bili = unavailable
            .platforms
            .iter()
            .find(|platform| platform.platform == "bilibili")
            .unwrap();
        assert_eq!(bili.monitor_enabled, None);
        assert_eq!(bili.monitor_outcome, None);
        assert_eq!(bili.live, 0);
        assert_eq!(
            bili.last_checked_at, None,
            "设置不可读时不得继续展示旧检查时间"
        );
        assert_eq!(
            bili.room_states
                .iter()
                .find(|state| state.room_id == "rs-live")
                .unwrap()
                .reason
                .as_deref(),
            Some("unavailable")
        );
        assert_eq!(
            bili.room_states
                .iter()
                .find(|state| state.room_id == "rs-live")
                .unwrap()
                .route,
            "unknown",
            "设置不可读时不得继续展示旧检查路径"
        );
        assert_eq!(
            bili.room_states
                .iter()
                .find(|state| state.room_id == "rs-paused")
                .unwrap()
                .reason
                .as_deref(),
            Some("paused")
        );
    }

    fn recording_info_for(room_id: &str, phase: &str) -> omnirec_ipc::RecordingInfo {
        omnirec_ipc::RecordingInfo {
            room_id: room_id.into(),
            session_id: format!("session-{room_id}"),
            file_path: format!("/tmp/{room_id}.ts"),
            started_at: 100,
            quality: "原画".into(),
            line: "自动".into(),
            codec: None,
            source_format: None,
            video_width: None,
            video_height: None,
            target_qn: 10_000,
            target_quality: "原画".into(),
            saved_line: None,
            saved_codec: None,
            saved_source_format: None,
            quality_state: None,
            phase: phase.into(),
            waiting_reason: None,
            waiting_since_ms: None,
            deadline_ms: None,
            media_duration_ms: None,
            restore_stage: None,
            restore_reason: None,
            restore_attempts: 0,
            task_elapsed_base_ms: 0,
            task_id: None,
        }
    }

    #[test]
    fn platform_recording_snapshot_dedupes_and_excludes_non_capture_phases() {
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES
             ('rec-a','bilibili','1','https://example.org/1','h','t',1,1),
             ('rec-b','bilibili','2','https://example.org/2','h','t',1,1),
             ('rec-c','bilibili','3','https://example.org/3','h','t',1,1),
             ('rec-d','bilibili','4','https://example.org/4','h','t',1,1),
             ('rec-e','bilibili','5','https://example.org/5','h','t',1,1),
             ('rec-f','bilibili','6','https://example.org/6','h','t',1,1);",
        )
        .unwrap();
        let rooms: HashMap<String, RoomRecord> = db
            .list_rooms()
            .unwrap()
            .into_iter()
            .map(|room| (room.id.clone(), room))
            .collect();
        let recordings = vec![
            recording_info_for("rec-a", "recording"),
            recording_info_for("rec-a", "recording"), // 同房间重复快照只计一次
            recording_info_for("rec-b", "waiting_network"),
            recording_info_for("rec-c", "reconnecting"),
            recording_info_for("rec-d", "starting"),
            recording_info_for("rec-e", "finalizing"),
            recording_info_for("rec-f", "postprocessing"),
        ];
        let platforms = build_platforms(
            &rooms,
            &[],
            &recordings,
            &Default::default(),
            &[],
            false,
            &["bilibili".to_string()],
            MonitorContext {
                enabled: Some(true),
                interval_secs: Some(30),
            },
            1_000,
        );
        let bili = &platforms[0];
        assert_eq!(bili.rooms, 6);
        assert_eq!(
            bili.recording, 3,
            "去重且排除启动/收尾/后处理，保留等待/重连"
        );
        assert_eq!(bili.live, 0, "录制不能反推已确认直播");
        assert_eq!(
            bili.recording,
            bili.room_states
                .iter()
                .filter(|state| state.recording)
                .count() as i64
        );
        for state in &bili.room_states {
            let expected = matches!(state.room_id.as_str(), "rec-a" | "rec-b" | "rec-c");
            assert_eq!(state.recording, expected, "{}", state.room_id);
            assert_eq!(state.live_state, "unknown", "{}", state.room_id);
            assert_eq!(
                state.reason.as_deref(),
                Some("pending"),
                "{}",
                state.room_id
            );
            assert_eq!(state.route, "unknown", "{}", state.room_id);
        }
    }

    #[test]
    fn large_sample_room_states_stay_consistent_per_platform() {
        use crate::monitor::{CheckRoute, MonitorStats};
        use std::time::Instant;

        let root = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let recorder = Recorder::new(db.clone(), root.path().to_owned(), None);
        let now = crate::db::now_ts();
        db.set_setting(crate::settings::KEY_MONITOR_INTERVAL, "30")
            .unwrap();
        let per_platform = 100usize;
        let fresh = now - 5;
        for platform in ["bilibili", "douyu", "douyin", "huya", "soop"] {
            let mut values = Vec::with_capacity(per_platform);
            for index in 0..per_platform {
                let id = format!("{platform}-{index:03}");
                let is_live = if index % 2 == 0 { 1 } else { 0 };
                let paused = if index % 10 == 9 { 1 } else { 0 };
                values.push(format!(
                    "('{id}','{platform}','{index}','https://example.org/{platform}/{index}','h','t',{is_live},{paused},{fresh},1,1)"
                ));
            }
            db.exec_batch_for_test(&format!(
                "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,is_live,monitor_paused,last_checked_at,created_at,updated_at) VALUES {};",
                values.join(",")
            ))
            .unwrap();
        }
        let mut statuses = HashMap::new();
        let stats = MonitorStats::new_at(now - 60);
        let dispatched = Instant::now();
        let routes = [
            CheckRoute::Batch,
            CheckRoute::Single,
            CheckRoute::Fallback,
            CheckRoute::Snapshot,
        ];
        for platform in ["bilibili", "douyu", "douyin", "huya", "soop"] {
            for index in 0..per_platform {
                let id = format!("{platform}-{index:03}");
                let outcome = match index % 5 {
                    0 => Some("ok"),
                    1 => Some("failed"),
                    2 => Some("throttled"),
                    3 => Some("retry"),
                    _ => Some("unknown"),
                };
                statuses.insert(
                    id.clone(),
                    monitor_status(&id, outcome, Some(fresh), index % 7 == 0, index % 5 > 0, 20),
                );
                if index % 10 != 9 {
                    stats.dispatch_tracked(
                        platform,
                        &id,
                        crate::monitor::room_epoch(&id),
                        dispatched,
                        routes[(index + platform.len()) % routes.len()],
                    );
                }
            }
        }
        let statuses: MonitorStatusMap = std::sync::Arc::new(std::sync::Mutex::new(statuses));
        let mut center = build(&db, &recorder, &jobs, &statuses, Some("ffmpeg"), 100).unwrap();
        apply_monitor_stats(&mut center, &stats);
        assert_eq!(center.platforms.len(), 5);
        let mut total_rooms = 0i64;
        let mut total_live = 0i64;
        for platform in &center.platforms {
            assert_eq!(platform.rooms, per_platform as i64);
            assert_eq!(platform.room_states.len(), per_platform);
            assert_eq!(platform.recording, 0);
            let live = platform
                .room_states
                .iter()
                .filter(|state| state.live_state == "live")
                .count() as i64;
            let offline = platform
                .room_states
                .iter()
                .filter(|state| state.live_state == "offline")
                .count() as i64;
            let paused = platform
                .room_states
                .iter()
                .filter(|state| state.reason.as_deref() == Some("paused"))
                .count() as i64;
            let unknown_pending = platform
                .room_states
                .iter()
                .filter(|state| {
                    state.live_state == "unknown" && state.reason.as_deref() != Some("paused")
                })
                .count() as i64;
            assert_eq!(live, platform.live);
            assert_eq!(
                live + offline + paused + unknown_pending,
                per_platform as i64
            );
            assert_eq!(paused, 10, "每平台每 10 个房间暂停 1 个");
            assert!(platform.room_states.iter().all(|state| {
                state.live_state == "live"
                    || state.live_state == "offline"
                    || state.live_state == "unknown"
            }));
            let unknown_ids: Vec<String> = platform
                .room_states
                .iter()
                .filter(|state| state.live_state == "unknown")
                .map(|state| state.room_id.clone())
                .collect();
            assert_eq!(platform.unconfirmed_room_ids, unknown_ids);
            let route_counts: i64 = platform
                .room_states
                .iter()
                .map(|state| match state.route.as_str() {
                    "batch" | "single" | "fallback" | "snapshot" | "unknown" => 1,
                    other => panic!("unexpected route {other}"),
                })
                .sum();
            assert_eq!(route_counts, per_platform as i64);
            total_rooms += platform.rooms;
            total_live += platform.live;
        }
        assert_eq!(center.summary.rooms, total_rooms);
        assert_eq!(center.summary.live, total_live);
        assert_eq!(center.summary.recording, 0);
    }
}
