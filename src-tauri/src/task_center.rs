//! 任务中心的聚合层：把「正在录制的一路」「后处理任务」「历史场次」拼成一条条 Run。
//!
//! 前端不直接面对三张互不相干的数据源（recorder 内存、jobs 内存/任务历史、record_session），
//! 这里统一成同一条链路：录制 → 收尾 → 后处理 → 入库。这样做的好处是任务页不需要知道
//! post::run 的 id 规则，也不会出现「录制在跑、转封装在跑，但页面只有两行互不相关的任务」。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use omnirec_ipc::{
    CredentialInfo, Incident, MediaKind, PlatformHealth, RecordSession, RoomRecord, RunClipSpec,
    RunRoom, RunView, StageView, SystemHealth, TaskCenter, TaskSummary, TaskView,
};

use crate::db::Db;
use crate::error::AppError;
use crate::jobs::Jobs;
use crate::monitor::MonitorStatusMap;
use crate::recorder::Recorder;

const PLATFORMS: [&str; 4] = ["bilibili", "douyu", "douyin", "huya"];
const DAY_SECS: i64 = 24 * 60 * 60;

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

    // 房间缓存：主列表只含未移除的房间；历史场次所属房间可能已经移除，需要按 id 补查。
    let mut room_cache: HashMap<String, RoomRecord> = db
        .list_rooms()?
        .into_iter()
        .map(|room| (room.id.clone(), room))
        .collect();

    let recordings = recorder.active_all();
    let active_sessions: HashSet<&str> = recordings.iter().map(|r| r.session_id.as_str()).collect();
    let mut running_tasks = jobs.running_records();
    let active_ids: Vec<&str> = running_tasks
        .iter()
        .filter_map(|task| task.session_id.as_deref())
        .chain(recordings.iter().map(|r| r.session_id.as_str()))
        .collect();
    let (sessions, mut history_tasks) = db.task_center_page(history, &active_ids)?;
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

    let credentials = crate::account::list(db).unwrap_or_default();
    let manifest_groups = db.split_manifest_groups().unwrap_or_default();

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
        draft.finalize_manifest_ready = manifest_groups
            .get(&group_key)
            .is_some_and(|path| crate::recorder::split_manifest_needs_recovery(Path::new(path)));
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
        });
        draft.started_at = recording.started_at;
        // 在录时长与监控行共用同一份有效媒体进度：等待/断流时它保持冻结，不随墙钟增长。
        draft.live_duration_ms = Some(recording.media_duration_ms);
        draft.live_quality = Some(recording.quality.clone());
        draft.live_video_width = recording.video_width;
        draft.live_video_height = recording.video_height;
    }

    for room_id in recorder.starting_rooms() {
        let room = room_of(db, &mut room_cache, &room_id);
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
        draft.finalize_manifest_ready = manifest_groups
            .get(&group_key)
            .is_some_and(|path| crate::recorder::split_manifest_needs_recovery(Path::new(path)));
        draft.started_at = draft
            .sessions
            .iter()
            .map(|member| member.started_at)
            .min()
            .unwrap_or(session.started_at);
    }

    // 3. 历史场次：按场（group）倒序取满 history 条。最新的失败/中断也在这批里。
    let mut history_sessions: Vec<RecordSession> = Vec::new();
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
        let representative = group_representative(&members).unwrap_or_else(|| session.clone());
        draft.load_group(
            db,
            &mut room_cache,
            &representative,
            members,
            &manifest_groups,
        );
        history_sessions.push(representative);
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
                    draft.finalize_tasks.push(task_view(task));
                }
            }
            continue;
        }

        if let Some(key) = session_key {
            let draft = drafts.get_mut(&key).expect("session run 已存在");
            draft.tasks.push(task_view(task));
            continue;
        }

        // 没有 session 的运行任务：合并、单独导出弹幕，或历史被清理过的手动任务。
        let key = format!("task:{}", task.id);
        let draft = drafts
            .entry(key.clone())
            .or_insert_with(|| RunDraft::new(key));
        if task.kind == "merge" {
            draft.standalone_stage = Some("merging".into());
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
    let mut running = Vec::new();
    let mut history_with_sort: Vec<(RunView, CaptureSort)> = Vec::new();
    let mut queued = Vec::new();
    let mut queued_runs = 0i64;
    let mut finished_runs: Vec<(RunView, CaptureSort)> = drafts
        .into_values()
        .map(|draft| {
            let sort = draft.capture_sort(now);
            (finish_run(draft, now), sort)
        })
        .collect();

    // 同秒开始时由真实采集/采集结束顺序决定先后，不能落回 HashMap 或随机 UUID 顺序。
    finished_runs.sort_by(|(a, sa), (b, sb)| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| sb.live.cmp(&sa.live))
            .then_with(|| sb.ended_at.cmp(&sa.ended_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    // 时间线不再随首屏一次性读取：1000 场历史会把 task_event 全部拉进内存，
    // 还会让一个超长任务挤掉其它 Run 的事件。详情抽屉打开时用
    // task_run_events 只读当前 Run，首屏只保留状态与四段链路。

    for (run, sort) in finished_runs {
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

    let platforms = build_platforms(&room_cache, &sessions, &recordings, statuses, &credentials);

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
    let kept_sessions = cap_history_runs(&mut history_runs, history);
    let available_history = closed_group_count + standalone_count;
    let failed_24h = history_runs
        .iter()
        .filter(|run| run.failed_recently)
        .count() as i64;

    let kept_groups: HashSet<&str> = history_runs
        .iter()
        .filter_map(|run| run.id.strip_prefix("session:"))
        .collect();
    history_sessions.retain(|session| kept_groups.contains(session_group_key(session).as_str()));
    let incidents = build_incidents(
        &history_runs,
        &history_sessions,
        &room_cache,
        statuses,
        &credentials,
        ffmpeg_path,
        media_root,
        now,
    );

    let disk_free = crate::disk::free_bytes(media_root);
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
        rooms: room_cache
            .values()
            .filter(|room| room.removed_at.is_none())
            .count() as i64,
        live: room_cache
            .values()
            .filter(|room| room.removed_at.is_none() && room.is_live)
            .count() as i64,
        // 含「开录中」：recorder.active 还没建立，但页面的 Run 已经显示为录制中。
        recording: running
            .iter()
            .filter(|run| run.state == "recording")
            .count() as i64,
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
        // 不能只比较 session 数：合并/孤立任务被截断时同样要显示“加载更多”。
        history_has_more,
        incidents,
    })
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
        manifest_groups: &HashMap<String, String>,
    ) {
        self.room = room_of(db, rooms, &representative.room_id);
        self.finalize_manifest_ready = manifest_groups
            .get(&session_group_key(representative))
            .is_some_and(|path| crate::recorder::split_manifest_needs_recovery(Path::new(path)));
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
            "post" | "remux" => (&post_done, all_members_post_done),
            "burn" => (&burn_done, all_members_burn_done),
            _ => return true,
        };
        match task.session_id.as_deref() {
            Some(session_id) => !kind_done.contains(session_id),
            // 没有场次归属的旧任务无法逐段判断，退回原来的保守行为。
            None => !all_done,
        }
    });

    // 极端情况下后处理已经失败并写回 session.post_state，但任务历史里没有对应的
    // post/remux 行（例如写库前进程退出）。只凭任务状态聚合会把这条 Run 显示成
    // 已完成，而且异常卡没有可点的重试入口。这里按场次补一条合成失败任务，让
    // 状态与重试链路都和真实失败一致；重新入队时仍使用 session_id 定位源文件。
    let post_failed = group_members.iter().any(|session| {
        session.post_state == "failed"
            && session.reason.as_deref() != Some("empty")
            && session.file_size > 0
    });
    let mut synthetic_tasks = Vec::new();
    let retryable: HashSet<_> = draft
        .tasks
        .iter()
        .filter_map(|task| {
            if !matches!(task.state.as_str(), "failed" | "interrupted") {
                return None;
            }
            let kind = match task.kind.as_str() {
                "post" | "remux" => "post",
                "burn" => "burn",
                _ => return None,
            };
            Some((task.session_id.as_deref()?, kind))
        })
        .collect();
    let group_clip_count = group_members.len();
    for member in group_members {
        if member.post_state != "failed"
            || member.reason.as_deref() == Some("empty")
            || member.file_size <= 0
        {
            continue;
        }
        if retryable.contains(&(member.id.as_str(), "post")) {
            continue;
        }
        synthetic_tasks.push(TaskView {
            id: format!("post:{}", member.id),
            kind: "post".into(),
            title: crate::i18n::text("后处理", "Post-processing").into(),
            detail: Some(member.post_mode.clone()).filter(|mode| !mode.is_empty()),
            state: "failed".into(),
            stage: Some("post".into()),
            percent: 0,
            message: member.post_error.clone(),
            session_id: Some(member.id.clone()),
            room_id: Some(member.room_id.clone()),
            started_at: member.ended_at.unwrap_or(member.started_at),
            finished_at: member.ended_at,
            clip_index: (group_clip_count > 1).then_some(member.clip_index.max(0) as u32 + 1),
            clip_count: 0,
            queue: "auto".into(),
            queued_at: None,
        });
    }

    // 烧录是独立派生任务：进程在写库前退出时 burn_state 会由启动恢复标成 failed，
    // 但任务历史可能没有对应行。补一条合成失败任务，保留异常卡与重试入口。
    for member in group_members {
        if member.burn_state != "failed" {
            continue;
        }
        if retryable.contains(&(member.id.as_str(), "burn")) {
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
            clip_index: (group_clip_count > 1).then_some(member.clip_index.max(0) as u32 + 1),
            clip_count: 0,
            queue: "manual".into(),
            queued_at: None,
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
    // 场次全部 finished 说明收尾产物与历史已经落库。此时仍挂着 failed/interrupted
    // 的收尾任务只剩一种可能：进程在写库之后、post_job.finish 之前退出（或旧版本
    // 留下的重试残留）。它不是当前状态，继续把 Run 标成失败会让用户看到一条永远
    // 无法重试的「收尾失败」。保留历史记录在 task_history，Run 本身按已完成处理。
    let all_members_finished = !group_members.is_empty()
        && group_members
            .iter()
            .all(|session| session.status == "finished");
    if let Some(task) = draft.finalize_tasks.last() {
        let stale_failure = all_members_finished
            && !draft.finalize_manifest_ready
            && matches!(task.state.as_str(), "failed" | "interrupted");
        if stale_failure {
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

    // 手动任务的 ID 不含片号，用真实所属片段补全详情。
    let mut group_clips = 0;
    if group_members.len() > 1 {
        let indices: HashMap<_, _> = group_members
            .iter()
            .map(|member| {
                let index = (member.clip_index.max(0) as u32).saturating_add(1);
                (member.id.as_str(), index)
            })
            .collect();
        group_clips = indices
            .values()
            .copied()
            .max()
            .unwrap_or(0)
            .max(group_members.len() as u32);
        for task in &mut draft.tasks {
            if let Some(index) = task.session_id.as_deref().and_then(|id| indices.get(id)) {
                task.clip_index.get_or_insert(*index);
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
    // 不能只看任务状态：任务历史可能缺失，而 session 已经把后处理失败写回。
    // 只要有一段后处理失败，整条 Run 就不能落到 done。
    let failed = has_failed || session_failed || draft.finalize_failed || post_failed;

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

    // 列表按全组最后活动排序；失败汇总只看失败任务或失败场次的时间。
    // 采集已安全关闭（capture_closed_at）的 recording 行不再让 ended_at 悬空。
    let ended_at = if live_capture || any_open_recording {
        None
    } else {
        draft
            .ended_at
            .or_else(|| {
                group_members
                    .iter()
                    .filter_map(|member| {
                        if member.status == "recording" {
                            capture_closed.get(&member.id).copied()
                        } else {
                            member.ended_at
                        }
                    })
                    .max()
            })
            .into_iter()
            .chain(latest_task_finished)
            .max()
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
            clip_index: member.clip_index.max(0) as u32 + 1,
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
        let _ = run_state;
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
    let member_post_failed = members.iter().any(|session| {
        session.post_state == "failed"
            && session.reason.as_deref() != Some("empty")
            && session.file_size > 0
    });
    let member_post_done =
        !members.is_empty() && members.iter().all(|session| session.post_state == "done");
    let all_source =
        !members.is_empty() && members.iter().all(|session| session.post_mode == "source");
    let post_state = if post_tasks.iter().any(|task| is_active(task)) {
        "active"
    } else if post_tasks.iter().any(|task| task.state == "failed") || member_post_failed {
        "failed"
    } else if post_tasks.iter().any(|task| task.state == "cancelled") {
        "cancelled"
    } else if !post_tasks.is_empty() && post_tasks.iter().all(|task| task.state == "done") {
        "done"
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
    let commit_state = if member_post_failed || post_tasks.iter().any(|task| task.state == "failed")
    {
        "pending"
    } else if member_post_done {
        normal_commit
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
    let post_detail = session.map(|session| session.post_mode.clone());
    let commit_detail = session.and_then(|session| session.file_path.clone());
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

fn build_platforms(
    rooms: &HashMap<String, RoomRecord>,
    _sessions: &[RecordSession],
    recordings: &[omnirec_ipc::RecordingInfo],
    statuses: &MonitorStatusMap,
    credentials: &[CredentialInfo],
) -> Vec<PlatformHealth> {
    let statuses = statuses
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let recording_rooms: HashSet<&str> =
        recordings.iter().map(|rec| rec.room_id.as_str()).collect();

    PLATFORMS
        .iter()
        .map(|platform| {
            let list: Vec<&RoomRecord> = rooms
                .values()
                .filter(|room| room.removed_at.is_none() && room.platform == *platform)
                .collect();
            let room_statuses: Vec<_> = list
                .iter()
                .filter_map(|room| statuses.get(&room.id))
                .collect();
            // 暂停监控的房间可能保留最后一次退避状态；它不应继续把平台卡染成警告。
            let active_statuses: Vec<_> = list
                .iter()
                .filter(|room| !room.monitor_paused)
                .filter_map(|room| statuses.get(&room.id))
                .collect();
            let auth = credentials
                .iter()
                .find(|credential| credential.platform == *platform)
                .map(|credential| credential.status.clone())
                .unwrap_or_else(|| "none".into());
            let backoff = active_statuses.iter().any(|status| status.backoff);
            let checking = active_statuses.iter().any(|status| status.inflight);
            let level = if auth == "expired" {
                "error"
            } else if backoff {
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
                live: list.iter().filter(|room| room.is_live).count() as i64,
                recording: list
                    .iter()
                    .filter(|room| recording_rooms.contains(room.id.as_str()))
                    .count() as i64,
                paused: list.iter().filter(|room| room.monitor_paused).count() as i64,
                batch_rooms: list.iter().filter(|room| room.batch_follow).count() as i64,
                checking,
                backoff,
                last_checked_at: room_statuses
                    .iter()
                    .filter_map(|status| status.last_checked_at)
                    .max(),
                next_check_in_secs: active_statuses
                    .iter()
                    .map(|status| status.next_check_in_secs)
                    .filter(|secs| *secs > 0)
                    .min(),
                level: level.into(),
                message: None,
            }
        })
        .collect()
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
fn cap_history_runs(history_runs: &mut Vec<RunView>, history: usize) -> usize {
    let session_count = history_runs
        .iter()
        .filter(|run| run.id.starts_with("session:"))
        .count();
    let session_quota = session_count.min(history);
    let standalone_quota = history.saturating_sub(session_quota);
    let mut kept_sessions = 0usize;
    let mut kept_standalone = 0usize;
    history_runs.retain(|run| {
        if run.id.starts_with("session:") {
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
        }
    });
    kept_sessions
}

/// 同一 Run 里可能同时有收尾失败和后处理失败。后处理失败通常更可操作
/// （可以直接重试），先选它；只有没有后处理失败时才回落到收尾任务。
fn incident_task(run: &RunView) -> Option<&TaskView> {
    let broken = |task: &TaskView| {
        task.state == "failed"
            || (task.state == "interrupted"
                && matches!(task.kind.as_str(), "post" | "remux" | "burn" | "finalize"))
    };
    run.tasks
        .iter()
        .find(|task| matches!(task.kind.as_str(), "post" | "remux" | "burn") && broken(task))
        .or_else(|| {
            run.tasks
                .iter()
                .find(|task| task.kind == "merge" && task.state == "failed")
        })
        .or_else(|| {
            run.tasks
                .iter()
                .find(|task| task.kind == "finalize" && broken(task))
        })
}

// 聚合入口需要同时拿到历史、会话、房间、监控状态与凭据。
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
    let mut incidents: Vec<Incident> = Vec::new();
    let mut failed_task_sessions: HashSet<String> = HashSet::new();
    let statuses = statuses
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();

    for run in history {
        if !matches!(run.state.as_str(), "failed" | "partial" | "interrupted") {
            continue;
        }
        // 后处理/收尾任务被上次退出打断时，工作确实没有完成，也要给出重试入口。
        // 录制任务的中断由 session 自身表达，不能当成后处理失败去重试。
        if let Some(task) = incident_task(run) {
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
                action: if task.kind == "finalize"
                    && task.session_id.is_some()
                    && run.finalize_retry_ready
                {
                    "retry_finalize".into()
                } else if task.kind == "finalize" {
                    // 清单已消费，没有可重试的收尾工作，只看详情即可。
                    "open_task".into()
                } else if task.kind == "burn" && task.session_id.is_some() {
                    "retry_burn".into()
                } else if task.session_id.as_deref().is_some_and(|sid| {
                    run.bytes > 0
                        && !sessions.iter().any(|s| {
                            s.id == sid
                                && (s.reason.as_deref() == Some("empty") || s.file_size <= 0)
                        })
                }) {
                    "retry_post".into()
                } else {
                    "open_task".into()
                },
            });
        }
    }

    // 录制失败但同一场次没有任何后处理任务时，单独报一条；否则会和上面的
    // task_failed 重复。按 session 去重，不能按房间：同一房间的另一场失败
    // 不应把这一场的录制失败藏掉。
    for session in sessions {
        // 长录制可能超过 24 小时；失败是否「最近」要看结束时间，而不是开始时间。
        let failed_at = session.ended_at.unwrap_or(session.started_at);
        let record_failed = session.status == "failed"
            || (session.status == "aborted" && session.reason.as_deref() != Some("app_exit"));
        if !record_failed
            || failed_at < now - DAY_SECS
            || failed_task_sessions.contains(&session.id)
        {
            continue;
        }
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
            at: session.ended_at.unwrap_or(session.started_at),
            action: "open_room".into(),
        });
    }

    for status in statuses.values().filter(|status| status.backoff) {
        // 已移除 / 暂停监控的房间不应该继续占着「需要处理」；旧退避也不再提示。
        let Some(room) = rooms.get(&status.room_id) else {
            continue;
        };
        if room.removed_at.is_some() || room.monitor_paused {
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

    for credential in credentials
        .iter()
        .filter(|credential| credential.status == "expired")
    {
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

    if let Some(free) = crate::disk::free_bytes(media_root) {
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
    }
}

/// 从 post::run 的 id 里恢复片段序号与进入队列的方式：
/// auto:{session}:{index}、auto:{session}:recover、manual:{session}、manual:{session}:retry。
fn parse_task_id(id: &str, kind: &str) -> (Option<u32>, String) {
    if id.starts_with("auto:") {
        let index = id
            .rsplit(':')
            .next()
            .and_then(|tail| tail.parse::<u32>().ok());
        return (index.map(|index| index + 1), "auto".into());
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
        for round in 0..3 {
            let started = std::time::Instant::now();
            let (sessions, tasks) = db.task_center_page(100, &[]).unwrap();
            eprintln!(
                "round {round}: task_center_page {:?}, sessions={}, tasks={}",
                started.elapsed(),
                sessions.len(),
                tasks.len()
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
        draft.session = Some(recorded_session("pending"));
        draft.tasks = vec![post];
        let run = finish_run(draft, 300);
        assert_eq!(run.state, "interrupted");

        let incidents = build_incidents(
            &[run],
            &[recorded_session("pending")],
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

    fn recorded_session(post_state: &str) -> RecordSession {
        RecordSession {
            id: "session-1".into(),
            room_id: "room-1".into(),
            started_at: 100,
            ended_at: Some(200),
            status: "finished".into(),
            reason: Some("stopped".into()),
            media_kind: MediaKind::Recording,
            file_path: Some("/tmp/a.mp4".into()),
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
            source_path: Some("/tmp/a.flv".into()),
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
}
