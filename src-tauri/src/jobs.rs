//! 任务中心：转封装、合并、弹幕导出、自动后处理都是几百毫秒到几分钟的 ffmpeg 调用。
//!
//! 运行中的任务放在内存里给退出拦截和任务页轮询；每次开始/进度/结束同时写 task_history，
//! 进程崩溃或强制退出后，下次启动会把遗留的 running 标成 interrupted，不会凭空消失。

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use omnirec_ipc::TaskBoard;
use omnirec_ipc::{ActiveTask, TaskEvent, TaskRecord};

use crate::db::Db;

#[derive(Debug, Clone)]
struct Job {
    id: String,
    kind: String,
    title: String,
    detail: Option<String>,
    session_id: Option<String>,
    room_id: Option<String>,
    state: String,
    percent: i64,
    stage: Option<String>,
    message: Option<String>,
    started_at: i64,
    queued_at: i64,
    started_running_at: Option<i64>,
    /// 是否写入 task_history；启动恢复这类静默任务不参与时间线。
    persisted: bool,
    last_write_ms: i64,
    /// 上一条事件 (stage,state,进度桶)，用来去重 4 Hz 的进度回调。
    last_event_key: (String, String, i64),
}

impl Job {
    fn record(&self) -> TaskRecord {
        TaskRecord {
            id: self.id.clone(),
            kind: self.kind.clone(),
            title: self.title.clone(),
            detail: self.detail.clone(),
            state: self.state.clone(),
            percent: self.percent,
            stage: self.stage.clone(),
            message: self.message.clone(),
            session_id: self.session_id.clone(),
            room_id: self.room_id.clone(),
            started_at: self.started_at,
            queued_at: Some(self.queued_at),
            started_running_at: self.started_running_at,
            finished_at: None,
        }
    }

    fn run_id(&self) -> String {
        // 合并登记前的 session_id 是取消键。不同尝试即使复用该键，事件仍按任务独立。
        if self.kind == "merge"
            && self
                .session_id
                .as_deref()
                .is_some_and(|id| id.starts_with("merge:"))
        {
            return format!("task:{}", self.id);
        }
        self.session_id
            .as_deref()
            .map(|id| format!("session:{id}"))
            .unwrap_or_else(|| format!("task:{}", self.id))
    }
}

#[derive(Default)]
pub struct Jobs {
    inner: Mutex<Vec<Job>>,
    db: Mutex<Option<Arc<Db>>>,
}

impl Jobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 状态初始化时注入数据库；单测保持不落库。
    pub fn attach_db(&self, db: Arc<Db>) {
        if let Ok(mut guard) = self.db.lock() {
            *guard = Some(db);
        }
    }

    fn db(&self) -> Option<Arc<Db>> {
        self.db.lock().ok().and_then(|guard| guard.clone())
    }

    /// 登记一个任务；guard 在离开作用域时自动注销，命令中途报错也不会漏。
    pub fn begin(
        self: &Arc<Self>,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
    ) -> JobGuard {
        self.begin_for(kind, title, detail, None, None)
    }

    pub fn begin_for(
        self: &Arc<Self>,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
        session_id: Option<String>,
        room_id: Option<String>,
    ) -> JobGuard {
        self.begin_inner(kind, title, detail, session_id, room_id, true)
    }

    /// 只进运行表、不写任务历史；启动恢复这类后台维护任务用。
    pub fn begin_silent(
        self: &Arc<Self>,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
    ) -> JobGuard {
        self.begin_inner(kind, title, detail, None, None, false)
    }

    fn begin_inner(
        self: &Arc<Self>,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
        session_id: Option<String>,
        room_id: Option<String>,
        persist: bool,
    ) -> JobGuard {
        let id = format!("job:{}", uuid::Uuid::new_v4());
        self.insert(
            Job {
                id: id.clone(),
                kind: kind.to_string(),
                title: title.into(),
                detail,
                session_id,
                room_id,
                state: "running".into(),
                percent: 0,
                stage: Some("queued".into()),
                message: None,
                started_at: now_ts(),
                queued_at: now_ts(),
                started_running_at: None,
                persisted: persist,
                last_write_ms: now_ms(),
                last_event_key: ("queued".into(), "queued".into(), 0),
            },
            persist,
        );
        JobGuard {
            jobs: self.clone(),
            id,
            finished: false,
        }
    }

    /// 用一个外部 id 登记任务（post::run 的 task id），重复调用只刷新标题。
    pub fn start_external(
        &self,
        id: &str,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
        session_id: Option<String>,
        room_id: Option<String>,
    ) {
        let title = title.into();
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(job) = guard.iter_mut().find(|job| job.id == id) {
                if job.title != title {
                    tracing::debug!(id, old = %job.title, new = %title, "外部任务重复登记，刷新标题");
                    job.title = title;
                }
                return;
            }
        }
        self.insert(
            Job {
                id: id.to_string(),
                kind: kind.to_string(),
                title,
                detail,
                session_id,
                room_id,
                state: "running".into(),
                percent: 0,
                stage: Some("queued".into()),
                message: None,
                started_at: now_ts(),
                queued_at: now_ts(),
                started_running_at: None,
                persisted: true,
                last_write_ms: 0,
                last_event_key: ("queued".into(), "queued".into(), 0),
            },
            true,
        );
    }

    /// 更新运行中任务；同一任务最多每秒落库一次，进度事件本身是 4 Hz。
    ///
    /// 阶段/状态转换与 25/50/75/100 里程碑才追加 task_event，避免把时间线冲成日志。
    pub fn progress(
        &self,
        id: &str,
        percent: i64,
        stage: &str,
        state: &str,
        message: Option<&str>,
    ) {
        let now_ms = now_ms();
        let now = now_ts();
        let mut to_persist = None;
        let mut event = None;
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(job) = guard.iter_mut().find(|job| job.id == id) {
                // 合并可能在接缝校验后保留重合区重新渲染。仅成功登记才能到 100%。
                let merge = job.kind == "merge" && state == "running";
                let merge_stage_changed = merge && job.stage.as_deref() != Some(stage);
                job.percent = if merge {
                    percent.clamp(0, 99).max(job.percent)
                } else {
                    percent.clamp(0, 100)
                };
                job.stage = Some(stage.to_string());
                job.state = state.to_string();
                job.message = message.map(str::to_string);
                let started_edge =
                    state == "running" && stage != "queued" && job.started_running_at.is_none();
                if started_edge {
                    job.started_running_at = Some(now);
                }
                let bucket = job.percent / 25;
                let key = (stage.to_string(), state.to_string(), bucket);
                if job.persisted {
                    if key != job.last_event_key {
                        job.last_event_key = key;
                        event = Some((job.clone(), now));
                    }
                    if now_ms - job.last_write_ms >= 1_000
                        || job.percent == 100
                        || started_edge
                        || merge_stage_changed
                    {
                        job.last_write_ms = now_ms;
                        to_persist = Some(job.record());
                    }
                }
            }
        }
        if let (Some(db), Some(record)) = (self.db(), to_persist) {
            if let Err(err) = db.task_progress(
                &record.id,
                record.percent,
                record.stage.as_deref(),
                &record.state,
                record.message.as_deref(),
                now,
            ) {
                tracing::warn!(task = %record.id, error = %err, "更新任务进度失败");
            }
        }
        if let (Some(db), Some((job, at))) = (self.db(), event) {
            if let Err(err) = db.task_event(&event_of(&job, &job.stage, &job.state, at)) {
                tracing::warn!(task = %job.id, error = %err, "写入任务事件失败");
            }
        }
    }

    /// 给某个 session 的 Run 追加一条阶段事件；异步子任务（缩略图）用它补时间线。
    /// 不写 task_history，也不会出现在运行中列表里。
    pub fn emit_session(
        &self,
        session_id: &str,
        kind: &str,
        stage: &str,
        state: &str,
        percent: i64,
        message: Option<&str>,
    ) {
        let Some(db) = self.db() else { return };
        let event = TaskEvent {
            id: 0,
            task_id: format!("phase:{kind}:{session_id}"),
            run_id: Some(format!("session:{session_id}")),
            kind: kind.to_string(),
            stage: stage.to_string(),
            state: state.to_string(),
            percent: percent.clamp(0, 100),
            message: message.map(str::to_string),
            at: now_ts(),
        };
        if let Err(err) = db.task_event(&event) {
            tracing::warn!(session = %session_id, stage, error = %err, "写入阶段事件失败");
        }
    }

    /// 结束一个外部任务：先从运行表移除，再落最终状态。
    pub fn finish_external(&self, id: &str, state: &str, message: Option<&str>) {
        self.finish(id, state, message);
    }

    fn finish(&self, id: &str, state: &str, message: Option<&str>) {
        self.finish_with_merge_session(id, state, message, None);
    }

    /// 合并成功专用：任务历史与时间线迁到合并产物 session，注销运行中任务。
    fn finish_merge_success(&self, id: &str, merged_session_id: &str, message: Option<&str>) {
        self.finish_with_merge_session(id, "done", message, Some(merged_session_id));
    }

    fn finish_with_merge_session(
        &self,
        id: &str,
        state: &str,
        message: Option<&str>,
        merged_session_id: Option<&str>,
    ) {
        let mut finished = self.inner.lock().ok().and_then(|mut guard| {
            let job = guard.iter().find(|job| job.id == id).cloned();
            guard.retain(|job| job.id != id);
            tracing::debug!(id, remaining = guard.len(), "注销后台任务");
            job
        });
        let now = now_ts();
        if let (Some(job), Some(session_id)) = (finished.as_mut(), merged_session_id) {
            job.session_id = Some(session_id.to_string());
        }
        let Some(db) = self.db() else { return };
        let mut final_event = None;
        if let Some(job) = finished.as_mut() {
            if !job.persisted {
                return;
            }
            job.started_running_at =
                job.started_running_at
                    .or(if state == "running" { Some(now) } else { None });
            let stage = match state {
                "done" | "failed" | "cancelled" | "interrupted" => state,
                other => job.stage.as_deref().unwrap_or(other),
            };
            if state == "done" {
                job.percent = 100;
            }
            // progress 已经写过同一个终态（100% done / 0% failed 等）时不再追加，
            // 否则时间线尾部会出现两条一模一样的 done。
            let new_detail = message.is_some() && message != job.message.as_deref();
            if let Some(message) = message {
                job.message = Some(message.into());
            }
            let already_emitted =
                !new_detail && job.state == state && job.last_event_key.0 == stage;
            if !already_emitted {
                final_event = Some(event_of(job, &Some(stage.to_string()), state, now));
            }
        }
        if let Some(merged_session_id) = merged_session_id {
            if let Err(err) =
                db.task_finish_merge(id, merged_session_id, message, now, final_event.as_ref())
            {
                tracing::warn!(task = id, error = %err, "写入合并任务结束状态失败");
            }
        } else {
            // 失败/取消可能落在两次节流写入之间，历史和最终事件须显示相同进度。
            let last_percent = finished
                .as_ref()
                .filter(|job| job.kind == "merge")
                .map(|job| job.percent);
            if let Err(err) = db.task_finish(id, state, message, now, last_percent) {
                tracing::warn!(task = id, error = %err, "写入任务结束状态失败");
            }
            if let Some(event) = final_event {
                if let Err(err) = db.task_event(&event) {
                    tracing::warn!(task = id, error = %err, "写入任务结束事件失败");
                }
            }
        }
    }

    pub fn list(&self) -> Vec<ActiveTask> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|job| ActiveTask {
                id: job.id.clone(),
                kind: job.kind.clone(),
                title: job.title.clone(),
                detail: job.detail.clone(),
            })
            .collect()
    }

    pub(crate) fn running_records(&self) -> Vec<TaskRecord> {
        self.inner
            .lock()
            .map(|guard| guard.iter().map(Job::record).collect())
            .unwrap_or_default()
    }

    /// 运行中 + 最近历史。运行中来自内存，历史来自数据库。
    #[cfg(test)]
    pub fn board(&self, history: usize) -> TaskBoard {
        let mut running = self.running_records();
        let mut history = self
            .db()
            .and_then(|db| db.task_history(history).ok())
            .unwrap_or_default();
        for task in running.iter_mut().chain(&mut history) {
            crate::i18n::localize_burn_message(&task.kind, &mut task.message);
        }
        TaskBoard { running, history }
    }

    pub fn mark_interrupted(&self) {
        let Some(db) = self.db() else { return };
        match db.mark_tasks_interrupted() {
            Ok(count) if count > 0 => {
                tracing::info!(count, "任务中心：把上次未完成的任务标记为中断")
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "标记遗留任务失败"),
        }
    }

    fn insert(&self, job: Job, persist: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            tracing::debug!(id = %job.id, kind = %job.kind, title = %job.title, "登记后台任务");
            guard.push(job.clone());
        }
        if persist {
            if let Some(db) = self.db() {
                let mut record = job.record();
                record.state = "running".into();
                if let Err(err) = db.task_start(&record) {
                    tracing::warn!(task = %job.id, error = %err, "写入任务记录失败");
                }
                if let Err(err) = db.task_event(&event_of(
                    &job,
                    &Some("queued".to_string()),
                    "queued",
                    job.queued_at,
                )) {
                    tracing::warn!(task = %job.id, error = %err, "写入任务入队事件失败");
                }
            }
        }
    }
}

pub struct JobGuard {
    jobs: Arc<Jobs>,
    id: String,
    finished: bool,
}

impl JobGuard {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 给包装型任务推进阶段（录制收尾用它把「收尾中」显示出来）。
    pub fn progress(&self, percent: i64, stage: &str, message: Option<&str>) {
        self.jobs
            .progress(&self.id, percent, stage, "running", message);
    }

    pub fn finish(mut self, state: &str, message: Option<&str>) {
        self.jobs.finish(&self.id, state, message);
        self.finished = true;
    }

    /// 合并成功：把任务与已有事件归到合并成片 session，再写最终完成事件并注销。
    pub fn finish_merge_success(mut self, merged_session_id: &str, message: Option<&str>) {
        self.jobs
            .finish_merge_success(&self.id, merged_session_id, message);
        self.finished = true;
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // 未显式调用 finish 就析构意味着提前返回/panic，不能误记为 done。
        self.jobs
            .finish(&self.id, "interrupted", Some("任务未正常结束"));
    }
}

/// 事件统一从 Job 取快照，避免各处漏字段。
fn event_of(job: &Job, stage: &Option<String>, state: &str, at: i64) -> TaskEvent {
    TaskEvent {
        id: 0,
        task_id: job.id.clone(),
        run_id: Some(job.run_id()),
        kind: job.kind.clone(),
        stage: stage.clone().unwrap_or_else(|| "queued".into()),
        state: state.to_string(),
        percent: job.percent,
        message: job.message.clone(),
        at,
    }
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_secs() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separately_initialized_job_boards_keep_both_exports() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        for clip in ["first", "second"] {
            let jobs = Jobs::new();
            jobs.attach_db(db.clone());
            jobs.begin_for("danmaku", clip, None, Some(clip.into()), None)
                .finish("done", None);
        }
        let history = db.task_history(10).unwrap();
        assert_eq!(history.len(), 2);
        assert_ne!(history[0].id, history[1].id);
    }

    #[test]
    fn terminal_event_includes_final_error_detail() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let job = jobs.begin_for("remux", "clip", None, Some("s".into()), None);
        job.progress(10, "converting", Some("old"));
        job.finish("failed", Some("disk full"));
        let page = db.task_event_page(&["session:s".into()], None, 10).unwrap();
        assert!(page
            .events
            .iter()
            .any(|e| e.state == "failed" && e.message.as_deref() == Some("disk full")));
    }
    #[test]
    fn guard_registers_and_unregisters() {
        let jobs = Jobs::new();
        assert_eq!(jobs.list().len(), 0);
        {
            let _first = jobs.begin("remux", "a.flv", None);
            let _second = jobs.begin("merge", "b.flv", Some("3 段".into()));
            assert_eq!(jobs.list().len(), 2);
            let list = jobs.list();
            assert_eq!(list[0].kind, "remux");
            assert_eq!(list[1].detail.as_deref(), Some("3 段"));
            assert!(list[0].id != list[1].id, "任务 id 必须唯一");
        }
        assert!(jobs.list().is_empty(), "guard 离开作用域要自动注销");
    }

    #[test]
    fn kind_is_preserved() {
        let jobs = Jobs::new();
        let guard = jobs.begin("danmaku", "x.jsonl", None);
        assert_eq!(jobs.list()[0].kind, "danmaku");
        drop(guard);
        assert!(jobs.list().is_empty());
    }

    #[test]
    fn external_task_progress_and_finish() {
        let jobs = Jobs::new();
        jobs.start_external("manual:s1", "remux", "a.flv", None, Some("s1".into()), None);
        assert_eq!(jobs.list().len(), 1);
        jobs.progress("manual:s1", 42, "running", "running", None);
        assert_eq!(jobs.board(10).running[0].percent, 42);
        jobs.finish_external("manual:s1", "done", None);
        assert!(jobs.list().is_empty());
    }

    #[test]
    fn repeated_external_start_refreshes_title_without_duplicate_entry() {
        let jobs = Jobs::new();
        jobs.start_external(
            "manual:s1",
            "remux",
            "旧标题",
            None,
            Some("s1".into()),
            None,
        );
        jobs.start_external(
            "manual:s1",
            "remux",
            "新标题",
            None,
            Some("s1".into()),
            None,
        );
        let list = jobs.list();
        assert_eq!(list.len(), 1, "重复调用不能新增重复条目");
        assert_eq!(list[0].title, "新标题");
        let running = jobs.running_records();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].title, "新标题");

        jobs.start_external(
            "manual:s1",
            "remux",
            "新标题",
            None,
            Some("s1".into()),
            None,
        );
        assert_eq!(jobs.list().len(), 1);
        assert_eq!(jobs.list()[0].title, "新标题");
    }

    #[test]
    fn silent_job_writes_no_history_or_events_and_dropped_guard_marks_interrupted() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());

        // 1. begin_silent 仅在内存中可见，不向 task_history / task_event 写脏行。
        {
            let silent = jobs.begin_silent("thumb", "clip.mp4", None);
            silent.progress(50, "running", Some("working"));
            silent.finish("done", None);
        }
        assert!(db.task_history(10).unwrap().is_empty());
        assert!(db
            .task_event_page(&["session:s-silent".into()], None, 10)
            .unwrap()
            .events
            .is_empty());

        // 2. 持久化的 JobGuard 若未显式 finish 直接被丢弃（panic / cancel），必须落盘为 interrupted。
        {
            let guard = jobs.begin_for("remux", "abandoned.mp4", None, Some("s-drop".into()), None);
            guard.progress(30, "converting", None);
            drop(guard);
        }
        let history = db.task_history(10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].state, "interrupted");
    }

    #[test]
    fn concurrent_merge_progress_is_scoped_to_attempt_and_commit() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());
        let start =
            |key: &str| jobs.begin_for("merge", key, None, Some(format!("merge:{key}")), None);
        let a = start("a");
        let b = start("b");
        let old = a.id().to_owned();
        a.progress(34, "converting", Some("1 / 2"));
        b.progress(88, "converting", Some("2 / 2"));
        a.progress(41, "converting", Some("1 / 2"));
        a.finish("cancelled", None);
        let next = start("a");
        jobs.progress(&old, 99, "validating", "running", None);
        b.progress(100, "validating", None);
        b.progress(10, "converting", None);
        let running = jobs.running_records();
        assert_eq!(running.len(), 2);
        assert_eq!(
            running.iter().find(|r| r.id == next.id()).unwrap().percent,
            0
        );
        assert_eq!(running.iter().find(|r| r.id == b.id()).unwrap().percent, 99);
        b.finish_merge_success("output-b", None);
        next.finish("failed", None);
        let history = db.task_history(10).unwrap();
        let cancelled = history.iter().find(|r| r.id == old).unwrap();
        assert_eq!(cancelled.state, "cancelled");
        assert_eq!(cancelled.percent, 41);
        assert!(history
            .iter()
            .filter(|r| r.state != "done")
            .all(|r| r.percent < 100));
        assert_eq!(history.iter().filter(|r| r.percent == 100).count(), 1);
    }

    #[test]
    fn merge_success_finish_moves_task_and_events_but_keeps_failure_and_legacy_rows() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        let jobs = Jobs::new();
        jobs.attach_db(db.clone());

        let failed = jobs.begin_for(
            "merge",
            "bad.mp4",
            None,
            Some("merge:failed".into()),
            Some("room".into()),
        );
        failed.progress(20, "merging", Some("处理中"));
        failed.finish("failed", Some("ffmpeg failed"));

        let cancelled = jobs.begin_for(
            "merge",
            "stop.mp4",
            None,
            Some("merge:cancelled".into()),
            Some("room".into()),
        );
        cancelled.finish("cancelled", Some("合并已取消"));

        let legacy = TaskRecord {
            id: "legacy-merge".into(),
            kind: "merge".into(),
            title: "旧合并".into(),
            detail: None,
            state: "done".into(),
            percent: 100,
            stage: Some("done".into()),
            message: None,
            session_id: Some("merge:legacy".into()),
            room_id: Some("room".into()),
            started_at: 10,
            queued_at: Some(10),
            started_running_at: Some(10),
            finished_at: Some(20),
        };
        db.task_start(&legacy).unwrap();
        db.task_finish("legacy-merge", "done", None, 20, None)
            .unwrap();
        db.task_event(&TaskEvent {
            id: 0,
            task_id: "legacy-merge".into(),
            run_id: Some("session:merge:legacy".into()),
            kind: "merge".into(),
            stage: "done".into(),
            state: "done".into(),
            percent: 100,
            message: None,
            at: 20,
        })
        .unwrap();

        let job = jobs.begin_for(
            "merge",
            "good.mp4",
            None,
            Some("merge:good".into()),
            Some("room".into()),
        );
        let id = jobs
            .running_records()
            .into_iter()
            .find(|task| task.session_id.as_deref() == Some("merge:good"))
            .unwrap()
            .id;
        job.progress(40, "merging", Some("处理中"));
        job.finish_merge_success("merged-ok", Some("合并完成"));

        assert!(jobs.list().is_empty());
        let history = db.task_history(10).unwrap();
        let done = history.iter().find(|task| task.id == id).unwrap();
        assert_eq!(done.session_id.as_deref(), Some("merged-ok"));
        assert_eq!(done.state, "done");
        assert_eq!(done.percent, 100);
        assert_eq!(done.stage.as_deref(), Some("done"));
        assert_eq!(done.message.as_deref(), Some("合并完成"));

        let events = db
            .task_event_page(&["session:merged-ok".into()], None, 10)
            .unwrap()
            .events;
        assert_eq!(events.len(), 3, "queued + 进度 + done 全部迁到成片 Run");
        assert!(events.iter().all(
            |event| event.task_id == id && event.run_id.as_deref() == Some("session:merged-ok")
        ));
        assert_eq!(events.last().unwrap().state, "done");
        assert_eq!(events.last().unwrap().percent, 100);
        assert!(db
            .task_event_page(&[format!("task:{id}")], None, 10)
            .unwrap()
            .events
            .is_empty());

        let failed_row = history
            .iter()
            .find(|task| task.id != id && task.session_id.as_deref() == Some("merge:failed"))
            .unwrap();
        assert_eq!(failed_row.state, "failed");
        let failed_events = db
            .task_event_page(&[format!("task:{}", failed_row.id)], None, 10)
            .unwrap()
            .events;
        assert!(!failed_events.is_empty());
        assert!(failed_events
            .iter()
            .all(|event| event.task_id == failed_row.id));
        assert!(failed_events.iter().any(|event| event.state == "failed"));

        let cancelled_row = history
            .iter()
            .find(|task| task.id != id && task.session_id.as_deref() == Some("merge:cancelled"))
            .unwrap();
        assert_eq!(cancelled_row.state, "cancelled");
        let cancelled_run = format!("task:{}", cancelled_row.id);
        let cancelled_events = db
            .task_event_page(std::slice::from_ref(&cancelled_run), None, 10)
            .unwrap()
            .events;
        assert_eq!(cancelled_events.len(), 2);
        assert!(cancelled_events
            .iter()
            .all(|event| event.task_id == cancelled_row.id
                && event.run_id.as_ref() == Some(&cancelled_run)));
        assert!(cancelled_events
            .iter()
            .any(|event| event.state == "cancelled"));

        let legacy_row = history
            .iter()
            .find(|task| task.id == "legacy-merge")
            .unwrap();
        assert_eq!(legacy_row.session_id.as_deref(), Some("merge:legacy"));
        assert_eq!(
            db.task_event_page(&["session:merge:legacy".into()], None, 10)
                .unwrap()
                .events
                .len(),
            1
        );
    }
}
