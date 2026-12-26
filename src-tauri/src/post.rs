//! 录制后处理 v1：源封装母带 + 三种互斥模式（source / convert / custom）。
//!
//! 设计约束（docs/77）：
//! - 录制阶段只产出「源封装母带」，后处理产物是派生文件；
//! - 派生文件先写临时文件，ffprobe 校验通过后才改名；
//! - 只有 convert 模式允许把源移进系统回收站，且必须在数据库提交之后；
//! - custom 只执行 ffmpeg，不经过 shell，模板必须含 {input}/{output}，源永不自动删。

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use omnirec_ipc::{BurnOptions, PostProgress, Settings, TrashInfo};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
#[cfg(test)]
use tokio::process::Command;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::AppError;
use crate::ffmpeg;
use crate::platform::{Codec, StreamFormat};
use crate::settings;

pub const STATE_RECORDING: &str = "recording";
pub const STATE_DONE: &str = "done";
pub const STATE_FAILED: &str = "failed";
pub const STATE_CANCELLED: &str = "cancelled";

pub const EVENT_POST_PROGRESS: &str = "post://progress";

const DEFAULT_TIMEOUT_SEC: u32 = 600;
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(120);
/// 转换前预留：源体积的 15% + 256 MiB。容器转换基本等大，
/// 自定义编码可能更小，但预留宁多勿少，磁盘满时 ffmpeg 留下的半成品最难收拾。
const DISK_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;
const DISK_HEADROOM_PERCENT: u64 = 15;

/// 正在排队/执行的后处理任务。取消标志与任务一起登记，
/// 进程退出或用户点「取消」时只需要翻标志，具体清理由执行线程完成。
struct TaskSlot {
    session_id: String,
    cancelled: Arc<AtomicBool>,
}

fn tasks() -> &'static Mutex<HashMap<String, TaskSlot>> {
    static TASKS: OnceLock<Mutex<HashMap<String, TaskSlot>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 进程退出时置位：之后才创建的恢复任务也必须立刻取消，不能继续起新 ffmpeg。
fn shutting_down() -> &'static AtomicBool {
    static FLAG: OnceLock<AtomicBool> = OnceLock::new();
    FLAG.get_or_init(|| AtomicBool::new(false))
}

/// 一场收尾会按片段连续跑多个后处理任务；取消要覆盖整场，
/// 而不能只停掉当前正在跑的那一个。收尾开始时登记，结束时自动移除。
fn sessions() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub struct SessionGuard {
    session_id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        sessions()
            .lock()
            .expect("后处理会话表被污染")
            .remove(&self.session_id);
    }
}

/// 标记一场录像进入收尾；期间收到的取消会传递给之后创建的每个任务。
pub fn begin_session(session_id: &str) -> SessionGuard {
    sessions()
        .lock()
        .expect("后处理会话表被污染")
        .insert(session_id.to_string(), Arc::new(AtomicBool::new(false)));
    SessionGuard {
        session_id: session_id.to_string(),
    }
}

fn auto_slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(1))
}

fn manual_slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(1))
}

fn global_slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(2))
}

/// 任务中心只取消确认过的在途作业。相邻自动片段共用会话，旧作业已经结束
/// 时不能回退到会话级取消，也不能给尚未入队的片段留下取消标志。
pub(crate) fn cancel_task(session_id: &str, id: &str) -> usize {
    let guard = tasks().lock().expect("后处理任务表被污染");
    if let Some(slot) = guard.get(id).filter(|slot| slot.session_id == session_id) {
        slot.cancelled.store(true, Ordering::SeqCst);
        1
    } else {
        0
    }
}

/// 取消某个会话名下所有后处理（自动收尾与手动转封装都可能各有任务）。
pub fn cancel_session(session_id: &str) -> usize {
    // 先单独处理会话级标志再锁任务表，避免与 run 的加锁顺序相反造成死锁。
    let scoped = {
        let guard = sessions().lock().expect("后处理会话表被污染");
        guard.get(session_id).map(|flag| {
            flag.store(true, Ordering::SeqCst);
            1
        })
    };
    let guard = tasks().lock().expect("后处理任务表被污染");
    let mut count = 0;
    for slot in guard.values() {
        if slot.session_id == session_id {
            slot.cancelled.store(true, Ordering::SeqCst);
            count += 1;
        }
    }
    count.max(scoped.unwrap_or(0))
}

/// 退出前取消全部后处理：执行方收到标志后会杀 ffmpeg 并删临时文件。
pub fn cancel_all() -> usize {
    shutting_down().store(true, Ordering::SeqCst);
    let scoped = {
        let guard = sessions().lock().expect("后处理会话表被污染");
        for flag in guard.values() {
            flag.store(true, Ordering::SeqCst);
        }
        guard.len()
    };
    let guard = tasks().lock().expect("后处理任务表被污染");
    let mut count = 0;
    for slot in guard.values() {
        slot.cancelled.store(true, Ordering::SeqCst);
        count += 1;
    }
    count.max(scoped)
}

/// 当前还在登记表里的后处理任务数（退出前等待清理用）。
pub fn active_count() -> usize {
    tasks().lock().expect("后处理任务表被污染").len()
}

/// 这个场次是否有排队/执行中的后处理或烧录任务。
pub fn session_active(session_id: &str) -> bool {
    tasks()
        .lock()
        .expect("后处理任务表被污染")
        .values()
        .any(|slot| slot.session_id == session_id)
}

/// 同步广播退出取消（不等待执行方收尾）。退出流程必须在等待录制 watcher
/// 之前先调用它，否则 watcher 持有的最终 post::run 会阻塞 drain_watchers，
/// 而后面的 post::shutdown 永远轮不到——形成环形死锁。
pub fn begin_shutdown() -> usize {
    let cancelled = cancel_all();
    crate::process::stop_probes();
    cancelled
}

/// 退出前取消全部后处理，最多等 6 秒让执行方杀掉 ffmpeg、删掉临时文件。
pub async fn shutdown() {
    let cancelled = begin_shutdown();
    if cancelled == 0 {
        return;
    }
    tracing::info!(cancelled, "退出前取消后处理");
    let deadline = Instant::now() + std::time::Duration::from_secs(6);
    while active_count() > 0 && Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // run() 先移出 TASKS，调用方随后才写 burn_state=cancelled。
    // 给命令层一个很短的收尾窗口，避免退出后下次启动误报“上次烧录被中断”。
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
}

#[derive(Clone)]
struct Ctx {
    id: String,
    session_id: String,
    cancelled: Arc<AtomicBool>,
    app: Option<AppHandle>,
    jobs: Option<Arc<crate::jobs::Jobs>>,
    db: Option<Arc<crate::db::Db>>,
    manual: Option<ManualPost>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum ManualPost {
    Remux,
    Retry,
}

impl Ctx {
    fn emit(&self, percent: i64, stage: &str, state: &str, message: Option<&str>) {
        if let Some(jobs) = self.jobs.as_ref() {
            // 历史保留原始中文，读取时再按当前语言本地化，避免切换语言后
            // 旧任务一会儿中文一会儿英文。
            jobs.progress(&self.id, percent, stage, state, message);
        }
        let Some(app) = self.app.as_ref() else { return };
        // 任务中心所有任务都按当前语言本地化进度/错误文案，不再只限 burn（F-57）。
        let event_message = message.map(localized_progress_message);
        let _ = app.emit(
            EVENT_POST_PROGRESS,
            PostProgress {
                task: self.id.clone(),
                session_id: self.session_id.clone(),
                percent: percent.clamp(0, 100),
                stage: stage.to_string(),
                state: state.to_string(),
                message: event_message,
            },
        );
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

async fn acquire(
    sem: &'static Semaphore,
    flag: &AtomicBool,
    pending_cancel: Option<&AtomicBool>,
) -> Option<SemaphorePermit<'static>> {
    loop {
        if flag.load(Ordering::SeqCst) || pending_cancel_requested(pending_cancel) {
            return None;
        }
        tokio::select! {
            permit = sem.acquire() => return permit.ok(),
            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
    }
}

fn pending_cancel_requested(pending: Option<&AtomicBool>) -> bool {
    pending.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

#[cfg(test)]
mod test_hooks {
    use super::*;
    use tokio::sync::Notify;

    pub(super) struct Gate {
        entered: Notify,
        release: Notify,
    }

    impl Gate {
        pub(super) async fn wait_entered(&self) {
            self.entered.notified().await;
        }

        pub(super) fn release(&self) {
            self.release.notify_one();
        }
    }

    type Gates = Mutex<HashMap<(String, u8), Arc<Gate>>>;
    static GATES: OnceLock<Gates> = OnceLock::new();

    fn gates() -> &'static Gates {
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn install(id: &str, point: u8) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        gates()
            .lock()
            .expect("后处理测试闸门被污染")
            .insert((id.to_string(), point), Arc::clone(&gate));
        gate
    }

    pub(super) async fn wait(id: &str, point: u8) {
        let gate = gates()
            .lock()
            .expect("后处理测试闸门被污染")
            .remove(&(id.to_string(), point));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }
}

/// 执行后处理。失败不抛错：返回源文件 + failed 状态，调用方照常写历史。
///
/// 自动收尾任务 id 以 "auto:" 开头，串行执行（同一时刻最多一个自动任务），
/// 手动任务走 "manual:" 通道；两者合计最多两个，给录制与手动操作都留出余量。
/// "session_id" 只用于取消与进度事件，必须是被处理录像的会话 id。
pub async fn run(
    id: &str,
    session_id: &str,
    src: &Path,
    cfg: &PostConfig,
    app: Option<&AppHandle>,
) -> PostOutcome {
    run_inner(id, session_id, src, cfg, app, None, None).await
}

pub(crate) async fn run_manual(
    id: &str,
    session_id: &str,
    src: &Path,
    cfg: &PostConfig,
    app: &AppHandle,
    action: ManualPost,
) -> PostOutcome {
    run_inner(id, session_id, src, cfg, Some(app), Some(action), None).await
}

/// 自动收尾专用入口：`pending_cancel` 共享自原录制任务的误录标记。
/// 只在入队前和排队取得名额后、真正开工前撤销任务，已经开始的工作不受影响。
pub(crate) async fn run_with_pending_cancel(
    id: &str,
    session_id: &str,
    src: &Path,
    cfg: &PostConfig,
    app: Option<&AppHandle>,
    pending_cancel: Option<Arc<AtomicBool>>,
) -> PostOutcome {
    run_inner(id, session_id, src, cfg, app, None, pending_cancel).await
}

async fn run_inner(
    id: &str,
    session_id: &str,
    src: &Path,
    cfg: &PostConfig,
    app: Option<&AppHandle>,
    manual: Option<ManualPost>,
    pending_cancel: Option<Arc<AtomicBool>>,
) -> PostOutcome {
    if pending_cancel_requested(pending_cancel.as_deref()) {
        return PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()));
    }
    let app_state = app.and_then(|handle| handle.try_state::<crate::state::AppState>());
    let jobs = app_state.as_ref().map(|state| state.jobs.clone());
    let title = src
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "后处理".to_string());
    let existing_session = app_state
        .as_ref()
        .and_then(|state| state.db.get_session(session_id).ok().flatten());
    let room_id = existing_session
        .as_ref()
        .map(|session| session.room_id.clone());
    // 已完成录像上的手动转封装是「可选派生操作」：取消或失败不能把原成功后处理
    // 状态改写为 convert/cancelled 污染任务中心；只有真正成功才更新主文件与状态。
    let preserve_done_manual_remux = matches!(manual, Some(ManualPost::Remux))
        && existing_session
            .as_ref()
            .is_some_and(|session| session.post_state == STATE_DONE);
    let (kind, detail) = task_identity(id, session_id, cfg, manual);
    // 手动任务可以只补登记已发布的成品。源文件缺失时仍应检查已有回执。
    if !src.is_file()
        && !(manual.is_some()
            && app_state.as_ref().is_some_and(|state| {
                !matches!(state.db.has_pending_post_output(session_id), Ok(false))
            }))
    {
        if let Some(jobs) = jobs.as_ref() {
            jobs.start_external(
                id,
                kind,
                title,
                Some(detail),
                Some(session_id.to_string()),
                room_id,
            );
            jobs.finish_external(id, STATE_FAILED, Some("源文件不存在"));
        }
        emit_one(
            app,
            id,
            session_id,
            0,
            "failed",
            STATE_FAILED,
            Some("源文件不存在"),
        );
        return PostOutcome::source_only(src, STATE_FAILED, Some("源文件不存在".into()));
    }
    let initially_cancelled = shutting_down().load(Ordering::SeqCst)
        || sessions()
            .lock()
            .expect("后处理会话表被污染")
            .get(session_id)
            .map(|flag| flag.load(Ordering::SeqCst))
            .unwrap_or(false);
    let cancelled = Arc::new(AtomicBool::new(initially_cancelled));
    {
        let mut guard = tasks().lock().expect("后处理任务表被污染");
        if shutting_down().load(Ordering::SeqCst) {
            return PostOutcome::source_only(src, STATE_CANCELLED, Some("应用正在退出".into()));
        }
        // 同一 task id 只能有一个执行者。之前直接 insert 会在并发调用时覆盖
        // 先到者的取消标志，导致旧 ffmpeg 失联、退出守卫也看不到它。
        if guard.contains_key(id) {
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some("同一后处理任务正在运行".into()),
            );
        }
        guard.insert(
            id.to_string(),
            TaskSlot {
                session_id: session_id.to_string(),
                cancelled: cancelled.clone(),
            },
        );
    }
    if let Some(jobs) = jobs.as_ref() {
        jobs.start_external(
            id,
            kind,
            title,
            Some(detail),
            Some(session_id.to_string()),
            room_id,
        );
    }
    let ctx = Ctx {
        id: id.to_string(),
        session_id: session_id.to_string(),
        cancelled: cancelled.clone(),
        app: app.cloned(),
        jobs: jobs.clone(),
        db: app_state.as_ref().map(|state| state.db.clone()),
        manual,
    };
    ctx.emit(0, "queued", "queued", None);

    let auto = id.starts_with("auto:");
    // 自动任务先拿专用槽，再拿全局槽：手动任务最多只能占一个全局槽，
    // 另一个始终留给录制收尾，避免用户连点转封装把收尾饿死。
    let _exclusive = if auto {
        acquire(auto_slots(), &cancelled, pending_cancel.as_deref()).await
    } else {
        acquire(manual_slots(), &cancelled, pending_cancel.as_deref()).await
    };
    let _global = acquire(global_slots(), &cancelled, pending_cancel.as_deref()).await;
    #[cfg(test)]
    test_hooks::wait(id, 0).await;

    let outcome = execute_and_sync(
        src,
        cfg,
        &ctx,
        pending_cancel.as_deref(),
        preserve_done_manual_remux,
    )
    .await;
    if outcome.state == STATE_DONE {
        ctx.emit(100, "done", "done", None);
    } else if outcome.state == STATE_CANCELLED {
        ctx.emit(0, "cancelled", "cancelled", outcome.error.as_deref());
    } else {
        ctx.emit(0, "failed", "failed", outcome.error.as_deref());
    }
    tasks().lock().expect("后处理任务表被污染").remove(id);
    if let Some(jobs) = jobs.as_ref() {
        jobs.finish_external(id, &outcome.state, outcome.error.as_deref());
    }
    outcome
}

async fn execute_and_sync(
    src: &Path,
    cfg: &PostConfig,
    ctx: &Ctx,
    pending_cancel: Option<&AtomicBool>,
    preserve_done_manual_remux: bool,
) -> PostOutcome {
    let outcome = if ctx.cancelled() || pending_cancel_requested(pending_cancel) {
        PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()))
    } else {
        ctx.emit(2, "preparing", "running", None);
        #[cfg(test)]
        test_hooks::wait(&ctx.id, 1).await;
        execute_with_recovery(src, cfg, ctx).await
    };

    let mut outcome = settle_outcome(outcome, ctx.cancelled());
    if ctx.manual.is_some() && !outcome.published && outcome.path == src {
        // 派生文件在发布阶段登记。未产出新文件的分支也要在任务完成前写回；
        // 已完成录像的手动 remux 取消/失败不写回原 post_mode/post_state。
        if let Some(db) = &ctx.db {
            let update = sync_manual_session_state(
                db,
                &ctx.session_id,
                src,
                &cfg.mode,
                &outcome,
                preserve_done_manual_remux,
            );
            if let Err(err) = update {
                tracing::warn!(%err, "同步手动后处理状态失败");
                outcome =
                    PostOutcome::source_only(src, STATE_FAILED, Some(err.localized_message()));
            }
        }
    }
    // 重试和常规转封装都可能补齐最后一个片段，无论是新文件、回执补登记或源文件校验。
    if ctx.manual.is_some() && outcome.state == STATE_DONE {
        if let Some(db) = &ctx.db {
            match crate::recorder::reconcile_recovered_finalize(db, &ctx.session_id).await {
                Ok(count) => outcome.recovered_finalize = count > 0,
                Err(err) => {
                    tracing::warn!(%err, session = %ctx.session_id, "后处理已完成，修正收尾记录失败，留待启动恢复")
                }
            }
        }
    }
    outcome
}

#[cfg(test)]
pub(crate) async fn run_manual_for_test(
    db: Arc<crate::db::Db>,
    session_id: &str,
    src: &Path,
    cfg: &PostConfig,
    action: ManualPost,
) -> PostOutcome {
    let ctx = Ctx {
        id: format!("manual:{session_id}:retry:{}", uuid::Uuid::new_v4()),
        session_id: session_id.to_owned(),
        cancelled: Arc::new(AtomicBool::new(false)),
        app: None,
        jobs: None,
        db: Some(db),
        manual: Some(action),
    };
    execute_and_sync(src, cfg, &ctx, None, false).await
}

fn sync_manual_session_state(
    db: &crate::db::Db,
    session_id: &str,
    src: &Path,
    mode: &str,
    outcome: &PostOutcome,
    preserve_done_manual_remux: bool,
) -> Result<(), AppError> {
    if preserve_done_manual_remux && outcome.state != STATE_DONE {
        return Ok(());
    }
    let session = db
        .get_session(session_id)?
        .ok_or_else(|| AppError::User("录像不存在".into()))?;
    let main = if outcome.state == STATE_DONE {
        src.to_string_lossy()
    } else {
        session
            .file_path
            .as_deref()
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| src.to_string_lossy())
    };
    let size = if outcome.state == STATE_DONE {
        outcome.size
    } else {
        session.file_size
    };
    db.update_session_post_file_with_size(
        session_id,
        &main,
        size,
        session.source_path.as_deref(),
        mode,
        &outcome.state,
        session.source_deleted,
        outcome.error.as_deref(),
        outcome.video_width.zip(outcome.video_height),
        outcome.state == STATE_DONE
            && outcome.path != src
            && (mode == settings::POST_MODE_CUSTOM
                || (outcome.video_width.is_some() && outcome.video_height.is_some())),
    )
}

async fn execute_with_recovery(src: &Path, cfg: &PostConfig, ctx: &Ctx) -> PostOutcome {
    if let Some(db) = ctx.db.clone().filter(|_| ctx.manual.is_some()) {
        let session_id = ctx.session_id.clone();
        let recover_db = db.clone();
        match tokio::task::spawn_blocking(move || recover_db.recover_post_output(&session_id))
            .await
            .map_err(|err| AppError::Internal(err.to_string()))
            .and_then(|result| result)
        {
            Ok(Some(path)) => {
                let mut outcome = PostOutcome::source_only(src, STATE_DONE, None);
                outcome.size = file_size(&path);
                outcome.path = path;
                outcome.published = true;
                if let Ok(Some(saved)) = db.get_session(&ctx.session_id) {
                    outcome.video_width = saved.video_width;
                    outcome.video_height = saved.video_height;
                }
                return outcome;
            }
            Ok(None) => {}
            Err(AppError::Published { path, message }) => {
                return published_post_failure(src, path, message, false)
            }
            Err(err) => {
                tracing::warn!(%err, "恢复后处理成品失败");
                let mut outcome =
                    PostOutcome::source_only(src, STATE_FAILED, Some(err.localized_message()));
                outcome.published = true;
                return outcome;
            }
        }
    }
    if ctx.manual.is_some() && (!src.is_absolute() || !src.is_file()) {
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some("源封装文件已不存在，无法重试".into()),
        );
    }
    execute(src, cfg, ctx).await
}

fn published_post_failure(src: &Path, path: String, message: String, burn: bool) -> PostOutcome {
    let file = PathBuf::from(&path);
    let error = if burn {
        format!("烧录成品已保存到 {path}，重试或重启可补登记：{message}")
    } else {
        format!("后处理成品已保存到 {path}，可重试登记：{message}")
    };
    PostOutcome {
        size: file_size(&file),
        path: file,
        source_path: src.to_path_buf(),
        state: STATE_FAILED.into(),
        error: Some(error),
        delete_source: None,
        published: true,
        recovered_finalize: false,
        video_width: None,
        video_height: None,
    }
}

/// 退出/取消只能覆盖真正失败且没有发布成品的任务。
///
/// 烧录可能已经把成品 rename 到最终路径、只在写库时失败；此时若因为同时
/// 收到退出信号就改成“后处理已取消”，用户会丢失“成品已保存、重启可补登记”
/// 的提示，并留下 cancelled + burn_receipt 的矛盾状态。
fn settle_outcome(outcome: PostOutcome, cancelled: bool) -> PostOutcome {
    if outcome.state == STATE_FAILED && cancelled && !outcome.published {
        PostOutcome::source_only(
            &outcome.source_path,
            STATE_CANCELLED,
            Some("后处理已取消".into()),
        )
    } else {
        outcome
    }
}

/// 任务中心显示用的分类：自动收尾、手动转封装、合并。
fn task_kind(id: &str) -> &'static str {
    if id.starts_with("manual:burn:") {
        "burn"
    } else if id.starts_with("manual:") {
        "remux"
    } else if id.starts_with("merge:") {
        "merge"
    } else {
        "post"
    }
}

/// 单条任务自身的 kind/detail 归属：结合 ManualPost 与本次 cfg.mode，
/// 不从整组、其他 session 或历史记录反推。
fn task_identity(
    id: &str,
    session_id: &str,
    cfg: &PostConfig,
    manual: Option<ManualPost>,
) -> (&'static str, String) {
    if cfg.mode == settings::POST_MODE_BURN {
        return ("burn", cfg.burn.sanitized().summary());
    }
    match manual {
        Some(ManualPost::Remux) => ("remux", cfg.mode.clone()),
        Some(ManualPost::Retry) => {
            let kind = if cfg.mode == settings::POST_MODE_CONVERT {
                "remux"
            } else {
                "post"
            };
            (kind, cfg.mode.clone())
        }
        None => {
            let kind = task_kind(id);
            let detail = if kind == "post" {
                cfg.mode.clone()
            } else {
                session_id.to_string()
            };
            (kind, detail)
        }
    }
}

/// 任务中心进度/错误文案统一本地化；所有任务类型都走同一套规则（F-57）。
fn localized_progress_message(value: &str) -> String {
    localized_progress_message_for(value, crate::i18n::is_english())
}

fn localized_progress_message_for(value: &str, english: bool) -> String {
    if english {
        crate::i18n::translate_to_english(value)
    } else {
        value.to_string()
    }
}

fn emit_one(
    app: Option<&AppHandle>,
    id: &str,
    session_id: &str,
    percent: i64,
    stage: &str,
    state: &str,
    message: Option<&str>,
) {
    let Some(app) = app else { return };
    let _ = app.emit(
        EVENT_POST_PROGRESS,
        PostProgress {
            task: id.to_string(),
            session_id: session_id.to_string(),
            percent,
            stage: stage.to_string(),
            state: state.to_string(),
            message: message.map(localized_progress_message),
        },
    );
}

async fn execute(src: &Path, cfg: &PostConfig, ctx: &Ctx) -> PostOutcome {
    match cfg.mode.as_str() {
        settings::POST_MODE_CONVERT => run_convert(src, cfg, ctx).await,
        settings::POST_MODE_CUSTOM => run_custom(src, cfg, ctx).await,
        settings::POST_MODE_BURN => run_burn(src, cfg, ctx).await,
        _ => {
            // 源封装就是母带，仍然要确认容器可读：合并命令退出码为 0 不等于文件完整。
            match validate_media(src).await {
                Ok(()) => PostOutcome::source_only(src, STATE_DONE, None),
                Err(err) => PostOutcome::source_only(
                    src,
                    STATE_FAILED,
                    Some(format!("源封装校验失败：{err}")),
                ),
            }
        }
    }
}

/// 一场录制在开录时快照下来的后处理配置；中途改设置只影响新会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostConfig {
    pub mode: String,
    pub convert_format: String,
    pub delete_source: bool,
    pub custom_command: String,
    pub custom_output_ext: String,
    pub custom_timeout_sec: u32,
    /// 手动烧录参数；旧 manifest 没有该字段时回落到默认值。
    #[serde(default)]
    pub burn: BurnOptions,
}

impl Default for PostConfig {
    fn default() -> Self {
        Self {
            mode: settings::POST_MODE_SOURCE.to_string(),
            convert_format: "mp4".into(),
            delete_source: false,
            custom_command: "-i {input} -c copy {output}".into(),
            custom_output_ext: "mp4".into(),
            custom_timeout_sec: DEFAULT_TIMEOUT_SEC,
            burn: BurnOptions::default(),
        }
    }
}

impl PostConfig {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            mode: settings.post_mode.clone(),
            convert_format: settings.post_convert_format.clone(),
            delete_source: settings.post_delete_source,
            custom_command: settings.post_custom_command.clone(),
            custom_output_ext: settings::sanitize_output_ext(&settings.post_custom_output_ext),
            custom_timeout_sec: settings.post_custom_timeout_sec.clamp(
                settings::POST_CUSTOM_TIMEOUT_MIN,
                settings::POST_CUSTOM_TIMEOUT_MAX,
            ),
            burn: settings::burn_options(settings),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(
            self.custom_timeout_sec
                .max(settings::POST_CUSTOM_TIMEOUT_MIN),
        ))
    }
}

/// 转封装与自定义命令超时完全解耦：默认 600 秒，大文件按每 10 MiB 增加 1 秒动态放宽，上限 24 小时。
pub(crate) fn convert_timeout_secs(file_bytes: u64) -> u32 {
    const BYTES_PER_SEC_BUDGET: u64 = 10 * 1024 * 1024;
    let scaled = file_bytes / BYTES_PER_SEC_BUDGET;
    scaled
        .max(u64::from(DEFAULT_TIMEOUT_SEC))
        .min(u64::from(settings::POST_CUSTOM_TIMEOUT_MAX)) as u32
}

fn convert_timeout_for(src: &Path) -> Duration {
    let bytes = std::fs::metadata(src).map(|meta| meta.len()).unwrap_or(0);
    Duration::from_secs(u64::from(convert_timeout_secs(bytes)))
}

/// 后处理结果。source_path 保留源封装路径，补登记时源文件可能已移走。
#[derive(Debug, Clone)]
pub struct PostOutcome {
    pub path: PathBuf,
    pub size: i64,
    pub source_path: PathBuf,
    pub state: String,
    pub error: Option<String>,
    /// 调用方在数据库提交之后才执行删除；失败时始终为 None。
    pub delete_source: Option<PathBuf>,
    /// 成品已发布，或还有回执要处理。普通收尾和退出取消不能覆盖登记结果。
    pub published: bool,
    /// 本次手动操作修正了收尾失败。由命令层在释放媒体写锁后唤醒交界检查与自动合并。
    pub(crate) recovered_finalize: bool,
    /// 已确认的输出视频显示宽度（像素）；未探测或无视频时为 None。
    pub video_width: Option<u32>,
    /// 已确认的输出视频显示高度（像素）；未探测或无视频时为 None。
    pub video_height: Option<u32>,
}

impl PostOutcome {
    fn source_only(src: &Path, state: &str, error: Option<String>) -> Self {
        let size = file_size(src);
        Self {
            path: src.to_path_buf(),
            size,
            source_path: src.to_path_buf(),
            state: state.to_string(),
            error,
            delete_source: None,
            published: false,
            recovered_finalize: false,
            video_width: None,
            video_height: None,
        }
    }
}

/// 源封装扩展名：FLV + HEVC/AV1 不能装进 FLV，统一用 MKV。
pub fn source_extension(format: StreamFormat, codec: Option<Codec>) -> &'static str {
    match format {
        // 音频流只有 AAC 能直接装进 m4a；其它编码用 Matroska 音频容器。
        StreamFormat::AudioOnly => match codec {
            Some(Codec::Aac) => "m4a",
            _ => "mka",
        },
        StreamFormat::Flv => match codec {
            Some(Codec::H265) | Some(Codec::Av1) => "mkv",
            _ => "flv",
        },
        // DASH 本身就是 fMP4 分片，直接落 mp4 最稳；HLS/HTTP-TS 保留 ts。
        StreamFormat::Dash => "mp4",
        StreamFormat::Hls | StreamFormat::HttpTs => "ts",
    }
}

async fn run_convert(src: &Path, cfg: &PostConfig, ctx: &Ctx) -> PostOutcome {
    let format = if settings::POST_CONVERT_FORMATS.contains(&cfg.convert_format.as_str()) {
        cfg.convert_format.as_str()
    } else {
        "mp4"
    };
    if src.extension().and_then(|ext| ext.to_str()) == Some(format) {
        return match validate_media(src).await {
            Ok(()) => PostOutcome::source_only(src, STATE_DONE, None),
            Err(err) => PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("源文件已经是 {format}，但校验失败：{err}")),
            ),
        };
    }
    let target = src.with_extension(format);
    if let Err(reason) = ensure_disk_headroom(src) {
        return PostOutcome::source_only(src, STATE_FAILED, Some(reason));
    }
    let temp = temp_path(src, format);
    let mut args = vec![
        OsString::from("-hide_banner"),
        OsString::from("-nostdin"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-y"),
        OsString::from("-i"),
        src.as_os_str().to_os_string(),
        OsString::from("-map"),
        OsString::from("0"),
        OsString::from("-c"),
        OsString::from("copy"),
        OsString::from("-avoid_negative_ts"),
        OsString::from("make_zero"),
    ];
    if matches!(format, "mp4" | "mov" | "m4v") {
        args.push(OsString::from("-movflags"));
        args.push(OsString::from("+faststart"));
    }
    // -progress 输出到 stderr，不占 stdout；加在这里而不是命令尾部，
    // 保证输出路径仍然是最后一个参数。
    args.push(OsString::from("-progress"));
    args.push(OsString::from("pipe:2"));
    args.push(OsString::from("-nostats"));
    args.push(temp.as_os_str().to_os_string());
    finish_command(
        src,
        cfg,
        FinishPlan {
            target: &target,
            temp: &temp,
            workdir: None,
            binary: None,
            timeout: convert_timeout_for(src),
        },
        args,
        "转封装",
        ctx,
    )
    .await
}

async fn run_custom(src: &Path, cfg: &PostConfig, ctx: &Ctx) -> PostOutcome {
    let ext = settings::sanitize_output_ext(&cfg.custom_output_ext);
    let target = src.with_extension(&ext);
    if let Err(reason) = ensure_disk_headroom(src) {
        return PostOutcome::source_only(src, STATE_FAILED, Some(reason));
    }
    let temp = temp_path(src, &ext);
    let tokens = match parse_command(&cfg.custom_command) {
        Ok(tokens) => tokens,
        Err(err) => return PostOutcome::source_only(src, STATE_FAILED, Some(err)),
    };
    let mut args = Vec::new();
    for token in tokens {
        if args.is_empty() && is_ffmpeg_token(&token) {
            continue;
        }
        // 先替换 output 再替换 input：即使源文件名里恰好含有 "{output}"，
        // 也不会在第二步被再次替换。
        args.push(expand_custom_token(&token, src, &temp));
    }
    if args.is_empty() {
        return PostOutcome::source_only(src, STATE_FAILED, Some("自定义命令没有有效参数".into()));
    }
    inject_progress_args(&mut args, &temp);
    finish_command(
        src,
        cfg,
        FinishPlan {
            target: &target,
            temp: &temp,
            workdir: None,
            binary: None,
            timeout: cfg.timeout(),
        },
        args,
        "自定义后处理",
        ctx,
    )
    .await
}

/// 自定义命令也要能显示百分比；把 -progress 插到输出参数之前，
/// 保证输出路径仍然是 ffmpeg 的最后一个参数。用户自己写了 -progress 就不重复加。
fn inject_progress_args(args: &mut Vec<OsString>, output: &Path) {
    if args
        .iter()
        .any(|arg| arg == "-progress" || arg == "-nostats")
    {
        return;
    }
    // 没有输出参数的命令交给 ffmpeg 自己报错；不能猜位置，否则会把 -progress
    // 插到 -i 的输入位置，错误信息会变成“输入文件无法打开”。
    let Some(at) = args.iter().rposition(|arg| arg == output.as_os_str()) else {
        return;
    };
    args.insert(at, OsString::from("-nostats"));
    args.insert(at, OsString::from("pipe:2"));
    args.insert(at, OsString::from("-progress"));
}

/// 烧录输出：`foo.danmaku.mp4`；已存在则顺延 `.danmaku.1.mp4`，绝不覆盖。
pub(crate) fn burn_target(src: &Path) -> std::io::Result<PathBuf> {
    next_available_output(
        src,
        &mut output_candidates(src.with_extension("danmaku.mp4")),
    )
}

/// 烧录要重新编码，产物可能比源封装大；按 2 倍体积 + 512 MiB 预留。
pub(crate) fn burn_required_bytes(source_size: u64) -> u64 {
    source_size
        .saturating_mul(2)
        .saturating_add(512 * 1024 * 1024)
}

fn ensure_burn_headroom(src: &Path) -> Result<(), String> {
    let size = std::fs::metadata(src)
        .map(|meta| meta.len())
        .map_err(|err| format!("读取源文件大小失败：{err}"))?;
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let free =
        fs4::available_space(parent).map_err(|err| format!("读取磁盘剩余空间失败：{err}"))?;
    let need = burn_required_bytes(size);
    if free < need {
        return Err(format!(
            "磁盘剩余空间不足：烧录约需 {}，当前可用 {}",
            human_bytes(need),
            human_bytes(free)
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BurnSourceInfo {
    pub duration_ms: u64,
    /// 显示宽高：已按 SAR 展开，并在 90°/270° 时交换。
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sar: Option<f64>,
    pub rotation: Option<f64>,
    pub has_video: bool,
    pub audio_codec: Option<String>,
}

impl BurnSourceInfo {
    /// 已确认的显示宽高；无视频流或任一边为 0 时返回 None。
    pub(crate) fn display_size(&self) -> Option<(u32, u32)> {
        if !self.has_video {
            return None;
        }
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        }
    }
}

/// 预检与烧录共用一次 ffprobe：读时长、首路视频尺寸、首路音频编码。
/// 读取 ffprobe 的旋转角。现代 ffprobe 常输出浮点字符串/数字，
/// 旧实现只认 `as_i64`，`-90.0` 会被漏判成横屏。
fn parse_sample_aspect_ratio(stream: &serde_json::Value) -> f64 {
    let Some(raw) = stream["sample_aspect_ratio"].as_str() else {
        return 1.0;
    };
    let Some((num, den)) = raw.split_once(':') else {
        return 1.0;
    };
    let (Ok(num), Ok(den)) = (num.trim().parse::<f64>(), den.trim().parse::<f64>()) else {
        return 1.0;
    };
    if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
        1.0
    } else {
        (num / den).clamp(0.1, 10.0)
    }
}

fn probe_rotation(stream: &serde_json::Value) -> Option<f64> {
    stream["side_data_list"]
        .as_array()
        .and_then(|entries| {
            entries.iter().find_map(|entry| {
                entry["rotation"]
                    .as_f64()
                    .or_else(|| entry["rotation"].as_i64().map(|value| value as f64))
                    .or_else(|| entry["rotation"].as_str()?.parse::<f64>().ok())
            })
        })
        .or_else(|| stream["tags"]["rotate"].as_str()?.parse::<f64>().ok())
        .or_else(|| {
            stream["tags"]["rotate"]
                .as_f64()
                .or_else(|| stream["tags"]["rotate"].as_i64().map(|value| value as f64))
        })
}

pub(crate) async fn probe_burn_source(path: &Path) -> Result<BurnSourceInfo, String> {
    probe_burn_source_with_timeout(path, Duration::from_secs(20)).await
}

pub(crate) async fn probe_burn_source_with_timeout(
    path: &Path,
    timeout: Duration,
) -> Result<BurnSourceInfo, String> {
    let probe = ffmpeg::probe_binary_async()
        .await
        .ok_or_else(|| "未找到 ffprobe，无法预检烧录源".to_string())?;
    let output = crate::process::media_probe(
        crate::process::background_async(probe)
            .arg("-v")
            .arg("error")
            .arg("-show_entries")
            .arg("format=duration:stream=codec_type,codec_name,width,height,sample_aspect_ratio:stream_disposition=attached_pic:stream_side_data=rotation:stream_tags=rotate")
            .arg("-of")
            .arg("json")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        timeout,
    )
    .await
    .map_err(|err| match err.kind() {
        std::io::ErrorKind::TimedOut => "读取源文件媒体信息超时".to_string(),
        std::io::ErrorKind::Interrupted => "应用正在退出".to_string(),
        _ => format!("启动 ffprobe 失败：{err}"),
    })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr)
            .lines()
            .last()
            .unwrap_or("无法读取媒体信息")
            .trim()
            .to_string();
        return Err(detail);
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("解析 ffprobe 输出失败：{err}"))?;
    Ok(burn_source_info_from_ffprobe(&value))
}

/// 一次 ffprobe 同时读取媒体时长（毫秒）与显示宽高；探测失败均返回 None。
pub(crate) async fn probe_media_duration_and_size(
    path: &Path,
) -> (Option<i64>, Option<(u32, u32)>) {
    match probe_burn_source(path).await {
        Ok(info) => {
            let duration = (info.duration_ms > 0).then_some(info.duration_ms as i64);
            (duration, info.display_size())
        }
        Err(_) => (None, None),
    }
}

fn burn_source_info_from_ffprobe(value: &serde_json::Value) -> BurnSourceInfo {
    let mut info = BurnSourceInfo::default();
    let duration_secs = value["format"]["duration"]
        .as_str()
        .and_then(|duration| duration.parse::<f64>().ok())
        .or_else(|| value["format"]["duration"].as_f64());
    if let Some(seconds) = duration_secs {
        if seconds.is_finite() && seconds > 0.0 {
            info.duration_ms = (seconds * 1000.0) as u64;
        }
    }
    if let Some(streams) = value["streams"].as_array() {
        for stream in streams {
            match stream["codec_type"].as_str() {
                Some("video")
                    if !info.has_video
                        && stream["disposition"]["attached_pic"].as_u64().unwrap_or(0) == 0 =>
                {
                    info.has_video = true;
                    if let (Some(coded_w), Some(coded_h)) = (
                        stream["width"].as_u64().map(|v| v as u32),
                        stream["height"].as_u64().map(|v| v as u32),
                    ) {
                        if coded_w == 0 || coded_h == 0 {
                            continue;
                        }
                        // ffprobe 报的是编码宽高；ASS/libass 和播放器按显示宽高工作。
                        // SAR 4:3 的 1440×1080 必须按 1920×1080 处理，否则烧录字幕会横向拉伸。
                        let sar = parse_sample_aspect_ratio(stream);
                        info.sar = Some(sar);
                        let mut width = (coded_w as f64 * sar).round().max(1.0) as u32;
                        let mut height = coded_h;
                        // ffmpeg autorotates before applying the burn filter (approx ±90°/±270°).
                        let rotation = probe_rotation(stream);
                        info.rotation = rotation;
                        if rotation.is_some_and(|angle| {
                            angle.is_finite() && (angle.rem_euclid(180.0) - 90.0).abs() < 1.0
                        }) {
                            std::mem::swap(&mut width, &mut height);
                        }
                        info.width = Some(width);
                        info.height = Some(height);
                    }
                }
                Some("audio") if info.audio_codec.is_none() => {
                    info.audio_codec = stream["codec_name"].as_str().map(str::to_string);
                }
                _ => {}
            }
        }
    }
    info
}

/// 同步读取显示宽高，供收尾阶段自动导出 ASS 使用。
/// 对旁挂 JSONL 找到同 stem 的视频文件，返回显示宽高。
/// 录制主文件可能是 FLV/MP4/TS；取第一个存在且能被 ffprobe 读取的。
pub(crate) fn probe_track_display_size(jsonl: &Path) -> Option<(u32, u32)> {
    for ext in ["flv", "mp4", "ts", "mkv", "mov", "webm"] {
        let video = jsonl.with_extension(ext);
        if video.is_file() {
            if let Some(size) = probe_display_size_sync(&video) {
                return Some(size);
            }
        }
    }
    None
}

pub(crate) fn probe_display_size_sync(path: &Path) -> Option<(u32, u32)> {
    let probe = ffmpeg::probe_binary()?;
    let mut command = crate::process::background(&probe);
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name,width,height,sample_aspect_ratio:stream_disposition=attached_pic:stream_side_data=rotation:stream_tags=rotate",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null());
    let output = crate::process::tool_probe(&mut command, Duration::from_secs(5)).ok()?;
    if !output.status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let info = burn_source_info_from_ffprobe(&value);
    if info.has_video {
        Some((info.width?, info.height?))
    } else {
        None
    }
}

fn burn_speed_factor(preset: &str) -> u64 {
    match preset {
        "veryfast" => 3,
        "fast" => 4,
        "slow" => 10,
        _ => 6,
    }
}

fn burn_resolution_factor(resolution: &str) -> f64 {
    match resolution {
        "2160p" => 3.0,
        "1440p" => 1.8,
        "1080p" => 1.0,
        "720p" => 0.5,
        "480p" => 0.3,
        // 跟随源：没有探测高度时按 1080p 基准，不夸大也不低估太多。
        _ => 1.0,
    }
}

fn burn_resolution_size(resolution: &str) -> Option<(u32, u32)> {
    match resolution {
        "2160p" => Some((3840, 2160)),
        "1440p" => Some((2560, 1440)),
        "1080p" => Some((1920, 1080)),
        "720p" => Some((1280, 720)),
        "480p" => Some((854, 480)),
        _ => None,
    }
}

/// 按实际输出像素估算编码系数。只按分辨率名字会把 4K 跟随源、
/// 720p 源选 1080p（不放大）都算错，最终表现为超时被强杀。
fn burn_output_factor(resolution: &str, width: Option<u32>, height: Option<u32>) -> f64 {
    let (Some(width), Some(height)) = (width, height) else {
        return burn_resolution_factor(resolution);
    };
    if width == 0 || height == 0 {
        return burn_resolution_factor(resolution);
    }
    let source_pixels = width as f64 * height as f64;
    let output_pixels = match burn_resolution_size(resolution) {
        Some((tw, th)) => {
            // 竖屏按短边对齐：1080×1920 选 1080p 应得到 1080×1920，
            // 而不是横屏框 1920×1080 压出来的 608×1080。
            let (box_w, box_h) = if height > width {
                (th as f64, tw as f64)
            } else {
                (tw as f64, th as f64)
            };
            let scale = (box_w / width as f64).min(box_h / height as f64).min(1.0);
            source_pixels * scale * scale
        }
        None => source_pixels,
    };
    let ratio = output_pixels / (1920.0 * 1080.0);
    if ratio >= 3.0 {
        3.0
    } else if ratio >= 1.5 {
        1.8
    } else if ratio >= 0.8 {
        1.0
    } else if ratio >= 0.35 {
        0.5
    } else {
        0.3
    }
}

/// 预估耗时（无源尺寸的兼容入口，测试与旧调用用）。
#[cfg(test)]
fn burn_estimated_ms(duration_ms: u64, preset: &str, resolution: &str) -> u64 {
    burn_estimated_ms_for(duration_ms, preset, resolution, None, None)
}

/// 带源尺寸的估算：跟随源/不放大时按实际输出像素计算。
pub(crate) fn burn_estimated_ms_for(
    duration_ms: u64,
    preset: &str,
    resolution: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> u64 {
    (duration_ms as f64
        * burn_speed_factor(preset) as f64
        * burn_output_factor(resolution, width, height))
    .round() as u64
}

/// 预设越慢/分辨率越高，编码耗时越长；单位是源时长的倍数。
#[cfg(test)]
fn burn_timeout_secs(duration_ms: u64, preset: &str, resolution: &str) -> u32 {
    burn_timeout_secs_for(duration_ms, preset, resolution, None, None)
}

fn burn_timeout_secs_for(
    duration_ms: u64,
    preset: &str,
    resolution: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> u32 {
    (burn_estimated_ms_for(duration_ms, preset, resolution, width, height) / 1000)
        .clamp(600, 86_400) as u32
}

fn even_dimension(value: f64) -> u32 {
    let rounded = value.round().max(1.0) as u32;
    rounded.max(2) & !1
}

/// 计算烧录后的最终显示尺寸（方形像素、已应用旋转和 SAR）。
///
/// `width/height` 是 `probe_burn_source` 返回的显示尺寸。固定档位按目标框
/// 等比缩小但不放大；跟随源保留显示尺寸。返回值同时用于滤镜和 ASS 画布，
/// 保证字幕坐标与实际输出完全一致。
fn burn_output_size(
    resolution: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> Option<(u32, u32)> {
    let (width, height) = (width?, height?);
    if width == 0 || height == 0 {
        return None;
    }
    let (scale_w, scale_h) = match burn_resolution_size(resolution) {
        Some((target_w, target_h)) => {
            let (box_w, box_h) = if height > width {
                (target_h, target_w)
            } else {
                (target_w, target_h)
            };
            let scale = (box_w as f64 / width as f64)
                .min(box_h as f64 / height as f64)
                .min(1.0);
            (width as f64 * scale, height as f64 * scale)
        }
        None => (width as f64, height as f64),
    };
    Some((even_dimension(scale_w), even_dimension(scale_h)))
}

fn burn_video_filter(width: u32, height: u32, ass_name: &str) -> String {
    // 固定到最终显示尺寸再 setsar=1：既把 anamorphic 源转成方形像素，
    // 也让 libass 只面对一个确定的画布，不再需要按 iw/ih 动态推算。
    format!("scale={width}:{height},setsar=1,ass={ass_name}")
}

fn burn_audio_args(burn: &BurnOptions, args: &mut Vec<OsString>) {
    match burn.audio.as_str() {
        "none" => {}
        "copy" => {
            // 预检会挡住非 AAC；这里仍再确认一次，避免直接调用命令时 mux 失败。
            args.push(OsString::from("-c:a"));
            args.push(OsString::from("copy"));
        }
        "aac128" => {
            args.push(OsString::from("-c:a"));
            args.push(OsString::from("aac"));
            args.push(OsString::from("-b:a"));
            args.push(OsString::from("128k"));
        }
        _ => {
            args.push(OsString::from("-c:a"));
            args.push(OsString::from("aac"));
            args.push(OsString::from("-b:a"));
            args.push(OsString::from("192k"));
        }
    }
}

/// 手动烧录：JSONL + 旁挂 Profile → 临时 ASS → libx264 重编码 → mp4。
///
/// 分辨率默认跟随源；4K/2K/1080p/720p/480p 只缩小不放大。
async fn run_burn(src: &Path, cfg: &PostConfig, ctx: &Ctx) -> PostOutcome {
    let Some(burn_ffmpeg) = ffmpeg::resolve_for_ass_async().await else {
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some(
                "当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录；请安装 ffmpeg-full 或在设置→存储里指定带 libass 的 ffmpeg"
                    .into(),
            ),
        );
    };
    let jsonl = ctx
        .db
        .as_ref()
        .and_then(|db| db.get_session(&ctx.session_id).ok().flatten())
        .and_then(|session| session.danmaku_path.map(PathBuf::from))
        .filter(|path| path.is_file() && file_size(path) > 0)
        .or_else(|| {
            let fallback = src.with_extension("jsonl");
            (fallback.is_file() && file_size(&fallback) > 0).then_some(fallback)
        });
    let Some(jsonl) = jsonl else {
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some("这段录像没有弹幕文件，无法烧录".into()),
        );
    };
    if let Err(reason) = ensure_burn_headroom(src) {
        return PostOutcome::source_only(src, STATE_FAILED, Some(reason));
    }
    let burn = cfg.burn.sanitized();
    let info = match probe_burn_source(src).await {
        Ok(info) => info,
        Err(err) => {
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("读取源文件媒体信息失败：{err}")),
            )
        }
    };
    if !info.has_video {
        return PostOutcome::source_only(src, STATE_FAILED, Some("源文件没有视频流".into()));
    }
    let Some((output_w, output_h)) = burn_output_size(&burn.resolution, info.width, info.height)
    else {
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some("无法确定烧录输出尺寸，请检查源视频分辨率".into()),
        );
    };
    if burn.audio == "copy"
        && info
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec != "aac")
    {
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some("源音频不是 AAC，不能直接复制；请改用 AAC 192k/128k 或移除音频".into()),
        );
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let ass = src.with_file_name(format!(".omnirec-burn-{}.ass", &nonce[..8]));
    let jsonl_for_ass = jsonl.clone();
    let ass_for_write = ass.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        crate::postprocess::write_danmaku_ass_for_burn(
            &jsonl_for_ass,
            &ass_for_write,
            crate::postprocess::AssCanvas::new(output_w, output_h),
        )
    })
    .await;
    match rendered {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = std::fs::remove_file(&ass);
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("生成烧录字幕失败：{err}")),
            );
        }
        Err(err) => {
            let _ = std::fs::remove_file(&ass);
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("生成烧录字幕任务失败：{err}")),
            );
        }
    }
    let ass_name = ass
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let target = match burn_target(src) {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_file(&ass);
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("烧录输出目录不可用：{err}")),
            );
        }
    };
    let temp = temp_path(src, "mp4");
    let duration = info.duration_ms;
    let burn_timeout = Duration::from_secs(u64::from(burn_timeout_secs_for(
        duration,
        &burn.preset,
        &burn.resolution,
        info.width,
        info.height,
    )));
    let filter = burn_video_filter(output_w, output_h, &ass_name);
    let mut args = vec![
        OsString::from("-hide_banner"),
        OsString::from("-nostdin"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-y"),
        OsString::from("-i"),
        src.as_os_str().to_os_string(),
        OsString::from("-map"),
        OsString::from("0:V:0"),
    ];
    if burn.audio != "none" {
        args.push(OsString::from("-map"));
        // 只取首条音轨：多音轨里后续轨道不是 AAC 时，copy 会在封装期失败。
        args.push(OsString::from("0:a:0?"));
    }
    args.extend([
        OsString::from("-sn"),
        OsString::from("-dn"),
        OsString::from("-vf"),
        OsString::from(filter),
        OsString::from("-c:v"),
        OsString::from("libx264"),
        OsString::from("-preset"),
        OsString::from(burn.preset.clone()),
        OsString::from("-crf"),
        OsString::from(burn.crf.to_string()),
        OsString::from("-pix_fmt"),
        OsString::from("yuv420p"),
    ]);
    burn_audio_args(&burn, &mut args);
    args.extend([
        OsString::from("-movflags"),
        OsString::from("+faststart"),
        OsString::from("-progress"),
        OsString::from("pipe:2"),
        OsString::from("-nostats"),
        temp.as_os_str().to_os_string(),
    ]);
    let outcome = finish_command(
        src,
        cfg,
        FinishPlan {
            target: &target,
            temp: &temp,
            workdir: src.parent(),
            binary: Some(&burn_ffmpeg),
            timeout: burn_timeout,
        },
        args,
        "弹幕烧录",
        ctx,
    )
    .await;
    let _ = std::fs::remove_file(&ass);
    outcome
}

struct FinishPlan<'a> {
    target: &'a Path,
    temp: &'a Path,
    /// 烧录需要把临时 ASS 放在源目录；普通后处理用进程当前目录。
    workdir: Option<&'a Path>,
    /// 烧录专用的 libass ffmpeg；普通后处理走全局解析。
    binary: Option<&'a Path>,
    /// 本次执行的独立超时上限：转封装/烧录与自定义命令超时互不干扰。
    timeout: Duration,
}

async fn finish_command(
    src: &Path,
    cfg: &PostConfig,
    plan: FinishPlan<'_>,
    args: Vec<OsString>,
    label: &str,
    ctx: &Ctx,
) -> PostOutcome {
    let target = plan.target;
    let temp = plan.temp;
    let _ = tokio::fs::remove_file(temp).await;
    let duration = media_duration_ms(src).await;
    let mut command = crate::process::background_async(
        plan.binary
            .map(|path| path.display().to_string())
            .unwrap_or_else(ffmpeg::binary),
    );
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = plan.workdir {
        command.current_dir(dir);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = tokio::fs::remove_file(temp).await;
            let message = if err.kind() == std::io::ErrorKind::NotFound {
                "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。".to_string()
            } else {
                format!("启动 ffmpeg 失败：{err}")
            };
            return PostOutcome::source_only(src, STATE_FAILED, Some(message));
        }
    };
    crate::process::track_child(&child);
    let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let reader = child
        .stderr
        .take()
        .map(|stderr| spawn_progress_reader(stderr, duration, true, ctx.clone(), tail.clone()));

    let started = Instant::now();
    let timeout = plan.timeout;
    let mut cancelled = false;
    let mut timed_out = false;
    let status = loop {
        if ctx.cancelled() {
            cancelled = true;
            terminate(&mut child).await;
            break None;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            terminate(&mut child).await;
            break None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => tokio::time::sleep(Duration::from_millis(150)).await,
            Err(err) => {
                terminate(&mut child).await;
                let _ = tokio::fs::remove_file(temp).await;
                return PostOutcome::source_only(
                    src,
                    STATE_FAILED,
                    Some(format!("等待 ffmpeg 退出失败：{err}")),
                );
            }
        }
    };
    if let Some(reader) = reader {
        let _ = tokio::time::timeout(Duration::from_secs(3), reader).await;
    }

    if cancelled {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()));
    }
    if timed_out {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some(format!("{label}超时（{} 秒）", timeout.as_secs())),
        );
    }
    let Some(status) = status else {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_FAILED, Some(format!("{label}意外结束")));
    };
    if !status.success() {
        let stderr = tail_text(&tail);
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some(explain_failure(label, &stderr, status.code())),
        );
    }
    if ctx.cancelled() {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()));
    }
    if !temp.is_file() || file_size(temp) <= 0 {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(
            src,
            STATE_FAILED,
            Some(format!("{label}失败：未生成输出文件")),
        );
    }
    ctx.emit(93, "validating", "running", None);
    if let Err(err) = validate_media(temp).await {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_FAILED, Some(format!("产物校验失败：{err}")));
    }
    // Windows 上只读句柄不能 FlushFileBuffers；必须以写权限打开才能 sync_all，
    // 否则校验通过的成品会被当成落盘失败删掉。
    let sync = match tokio::fs::OpenOptions::new().write(true).open(temp).await {
        Ok(file) => file.sync_all().await,
        Err(err) => Err(err),
    };
    if let Err(err) = sync {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_FAILED, Some(format!("产物落盘失败：{err}")));
    }
    if ctx.cancelled() {
        let _ = tokio::fs::remove_file(temp).await;
        return PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()));
    }
    // 仅手动后处理和烧录需要立即把输出规格写入回执与 PostResult；
    // 自动收尾后续会统一探测成片时长与分辨率，避免重复调用 ffprobe。
    let video_size = if ctx.manual.is_some() || cfg.mode == settings::POST_MODE_BURN {
        let size = probe_burn_source_with_timeout(temp, Duration::from_secs(10))
            .await
            .ok()
            .and_then(|info| info.display_size());
        if ctx.cancelled() {
            let _ = tokio::fs::remove_file(temp).await;
            return PostOutcome::source_only(src, STATE_CANCELLED, Some("后处理已取消".into()));
        }
        size
    } else {
        None
    };
    // 发布时才确定最终文件名，避免编码期间另一场录制占用同名文件或旁挂。
    let committed = if let Some(db) = ctx
        .db
        .as_ref()
        .filter(|_| cfg.mode == settings::POST_MODE_BURN)
    {
        let db = db.clone();
        let session = ctx.session_id.clone();
        let task = ctx.id.clone();
        let source = src.to_owned();
        let staged = temp.to_owned();
        tokio::task::spawn_blocking(move || {
            db.publish_burn_output(&session, &task, &source, &staged)
        })
        .await
        .map_err(|e| AppError::Internal(e.to_string()))
        .and_then(|r| r)
    } else if let Some((db, action)) = ctx.db.clone().zip(ctx.manual) {
        let session = ctx.session_id.clone();
        let mode = cfg.mode.clone();
        let source = src.to_owned();
        let staged = temp.to_owned();
        let target = target.to_owned();
        tokio::task::spawn_blocking(move || {
            db.publish_post_output_with_size(
                &session, action, &mode, &source, &staged, &target, video_size,
            )
        })
        .await
        .map_err(|err| AppError::Internal(err.to_string()))
        .and_then(|r| r)
    } else {
        commit_output(src, temp, target)
            .await
            .map_err(AppError::User)
    };
    let target = match committed {
        Ok(path) => path,
        Err(AppError::Published { path, message }) => {
            return published_post_failure(
                src,
                path,
                message,
                cfg.mode == settings::POST_MODE_BURN,
            );
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(temp).await;
            return PostOutcome::source_only(
                src,
                STATE_FAILED,
                Some(format!("产物落盘失败：{err}")),
            );
        }
    };
    let delete_source =
        (cfg.mode == settings::POST_MODE_CONVERT && cfg.delete_source && target != src)
            .then(|| src.to_path_buf());
    PostOutcome {
        path: target.clone(),
        size: file_size(&target),
        source_path: src.to_path_buf(),
        state: STATE_DONE.to_string(),
        error: None,
        delete_source,
        published: false,
        recovered_finalize: false,
        video_width: video_size.map(|(w, _)| w),
        video_height: video_size.map(|(_, h)| h),
    }
}

/// 读取 ffmpeg stderr：一边保留最后几行给失败文案，一边把进度上报给界面。
fn spawn_progress_reader(
    stderr: tokio::process::ChildStderr,
    duration_ms: Option<u64>,
    report: bool,
    ctx: Ctx,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut last: Option<Instant> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() && !is_progress_line(&line) {
                let mut guard = tail.lock().expect("后处理 stderr 缓存被污染");
                guard.push_back(line.clone());
                while guard.len() > 8 {
                    guard.pop_front();
                }
            }
            if !report {
                continue;
            }
            let Some(percent) = parse_progress(&line, duration_ms) else {
                continue;
            };
            let ready = last.is_none_or(|at| at.elapsed() >= Duration::from_millis(250));
            if ready {
                ctx.emit(percent, "converting", "running", None);
                last = Some(Instant::now());
            }
        }
    })
}

/// `-progress pipe:2` 的元数据行不是错误。把它们一起塞进 8 行 tail，
/// 真正失败时错误行会被几十条 progress=continue 挤出缓冲区。
fn is_progress_line(line: &str) -> bool {
    const KEYS: &[&str] = &[
        "out_time_us=",
        "out_time_ms=",
        "out_time=",
        "frame=",
        "fps=",
        "stream_0_0_q=",
        "bitrate=",
        "total_size=",
        "dup_frames=",
        "drop_frames=",
        "speed=",
        "progress=",
        "packet=",
        "size=",
    ];
    KEYS.iter().any(|key| line.starts_with(key))
}

fn parse_progress(line: &str, duration_ms: Option<u64>) -> Option<i64> {
    let duration_ms = duration_ms?;
    if duration_ms == 0 {
        return None;
    }
    let micros = if let Some(raw) = line.strip_prefix("out_time_us=") {
        raw.trim().parse::<i64>().ok()?
    } else if let Some(raw) = line.strip_prefix("out_time_ms=") {
        // ffmpeg 的 out_time_ms 实际也是微秒，历史命名遗留。
        raw.trim().parse::<i64>().ok()?
    } else {
        let raw = line.split("time=").nth(1)?;
        let stamp = raw.split_whitespace().next()?.trim();
        parse_timestamp_ms(stamp)? * 1000
    };
    if micros <= 0 {
        return None;
    }
    let produced_ms = micros as f64 / 1000.0;
    let percent = 5.0 + produced_ms / duration_ms as f64 * 85.0;
    Some(percent.clamp(5.0, 90.0) as i64)
}

fn parse_timestamp_ms(raw: &str) -> Option<i64> {
    let mut parts = raw.split(':');
    let hours = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<f64>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    let ms = (hours * 3600.0 + minutes * 60.0 + seconds) * 1000.0;
    ms.is_finite().then_some(ms as i64)
}

pub(crate) async fn media_duration_ms(path: &Path) -> Option<u64> {
    let probe = ffmpeg::probe_binary_async().await?;
    let output = crate::process::media_probe(
        crate::process::background_async(probe)
            .arg("-v")
            .arg("error")
            .arg("-show_entries")
            .arg("format=duration")
            .arg("-of")
            .arg("default=noprint_wrappers=1:nokey=1")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        Duration::from_secs(20),
    )
    .await
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let seconds = text.trim().parse::<f64>().ok()?;
    (seconds.is_finite() && seconds > 0.0).then_some((seconds * 1000.0) as u64)
}

fn tail_text(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let guard = tail.lock().expect("后处理 stderr 缓存被污染");
    let joined = guard
        .iter()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    crate::logging::redact_url_secrets(&joined)
}

/// 失败原因先归类成用户能看懂的一句话，再附上 ffmpeg 的最后几行用于排查。
pub fn explain_failure(label: &str, stderr: &str, code: Option<i32>) -> String {
    let lower = stderr.to_ascii_lowercase();
    let reason = if lower.contains("no space left on device") {
        "磁盘空间不足"
    } else if lower.contains("unknown encoder") || lower.contains("encoder not found") {
        "编码器不可用"
    } else if lower.contains("invalid data found")
        || lower.contains("could not find codec parameters")
        || lower.contains("moov atom not found")
    {
        "输入容器或编码无法识别"
    } else if lower.contains("no such file or directory") || lower.contains("error opening input") {
        "输入文件无法打开"
    } else if lower.contains("permission denied") {
        "没有写入权限"
    } else if lower.contains("at least one output file")
        || lower.contains("no output file")
        || lower.contains("output file #0 does not exist")
    {
        "没有生成输出文件"
    } else if lower.contains("does not contain any stream")
        || lower.contains("output file is empty")
    {
        "没有生成有效的音视频流"
    } else {
        "ffmpeg 执行失败"
    };
    let mut message = format!("{label}失败：{reason}");
    if let Some(code) = code {
        message.push_str(&format!("（退出码 {code}）"));
    }
    let detail: String = stderr
        .lines()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if !detail.is_empty() {
        message.push('；');
        message.push_str(&detail.chars().take(300).collect::<String>());
    }
    message
}

async fn terminate(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

fn ensure_disk_headroom(src: &Path) -> Result<(), String> {
    let size = std::fs::metadata(src)
        .map(|meta| meta.len())
        .map_err(|err| format!("读取源文件大小失败：{err}"))?;
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let free =
        fs4::available_space(parent).map_err(|err| format!("读取磁盘剩余空间失败：{err}"))?;
    let need = size + size * DISK_HEADROOM_PERCENT / 100 + DISK_HEADROOM_BYTES;
    if free < need {
        return Err(format!(
            "磁盘剩余空间不足：需要约 {}，当前可用 {}",
            human_bytes(need),
            human_bytes(free)
        ));
    }
    Ok(())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn file_size(path: &Path) -> i64 {
    std::fs::metadata(path)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0)
}

pub(crate) fn output_candidates(base: PathBuf) -> impl Iterator<Item = PathBuf> {
    (0..1000).map(move |index| output_candidate(&base, index))
}

pub(crate) fn next_available_output(
    source: &Path,
    candidates: &mut impl Iterator<Item = PathBuf>,
) -> std::io::Result<PathBuf> {
    for candidate in candidates {
        if candidate == source || crate::filename::path_entry_exists(&candidate)? {
            continue;
        }
        // A different extension can share the original recording's stem. A numbered
        // derivative must respect every file already reserved under its new stem.
        if candidate.with_extension("") != source.with_extension("")
            && crate::filename::recording_stem_in_use(&candidate)?
        {
            continue;
        }
        return Ok(candidate);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "没有可用的输出文件名",
    ))
}

/// 选下一个不存在的同名候选；不覆盖任何已有文件。
fn output_candidate(target: &Path, index: u32) -> PathBuf {
    if index == 0 {
        return target.to_path_buf();
    }
    let stem = target
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    let ext = target.extension().map(|value| value.to_string_lossy());
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = match &ext {
        Some(ext) => format!("{stem}.{index}.{ext}"),
        None => format!("{stem}.{index}"),
    };
    parent.join(name)
}

/// 临时文件与成品在同一目录；在命名锁内独占发布，不覆盖并发创建的目录项。
async fn commit_output(src: &Path, temp: &Path, target: &Path) -> Result<PathBuf, String> {
    let source = src.to_owned();
    let temp = temp.to_owned();
    let base = target.to_owned();
    tokio::task::spawn_blocking(move || {
        publish_staged_output(
            &source,
            tempfile::TempPath::try_from_path(temp)?,
            output_candidates(base),
        )
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())
}

pub(crate) fn publish_staged_output(
    source: &Path,
    mut staged: tempfile::TempPath,
    mut candidates: impl Iterator<Item = PathBuf>,
) -> std::io::Result<PathBuf> {
    let _names = crate::filename::lock_recording_names();
    loop {
        let candidate = next_available_output(source, &mut candidates)?;
        match crate::fsutil::persist_noclobber(staged, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => staged = err.path,
            Err(err) => return Err(err.error),
        }
    }
}

/// A crash while copying must never expose the final name. Stage on the destination
/// volume, sync, then publish exclusively. If the volume cannot do that, leave the
/// source and destination alone so recovery can retry.
pub(crate) fn copy_no_clobber(source: &Path, destination: &Path) -> std::io::Result<()> {
    publish_copy(std::fs::File::open(source)?, destination)?;
    let _ = std::fs::remove_file(source);
    Ok(())
}

pub(crate) fn publish_copy(
    mut input: impl std::io::Read,
    destination: &Path,
) -> std::io::Result<()> {
    let mut staged = tempfile::Builder::new()
        .prefix(".omnirec-copy-")
        .tempfile_in(destination.parent().unwrap_or(Path::new(".")))?;
    std::io::copy(&mut input, staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    crate::fsutil::persist_named_noclobber(staged, destination).map_err(|e| e.error)?;
    Ok(())
}

fn temp_path(src: &Path, ext: &str) -> PathBuf {
    let name = src
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    src.with_file_name(format!(".{name}.post-{}.{}", &nonce[..8], ext))
}

/// 后处理/烧录崩溃遗留的孤立隐藏临时文件命名判断。
fn is_post_temp_file_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let Some((prefix, _)) = rest.split_once(".post-") else {
        return false;
    };
    !prefix.is_empty() && !rest.starts_with('.')
}

fn is_orphan_burn_ass_name(name: &str) -> bool {
    name.starts_with(".omnirec-burn-") && name.ends_with(".ass")
}

fn is_merge_work_dir_name(name: &str) -> bool {
    name.starts_with(".omnirec-merge-") && name.len() > ".omnirec-merge-".len()
}

fn referenced_merge_work_dir_names(
    pending_merges: Option<&Path>,
) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let Some(dir) = pending_merges else {
        return names;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if let Some(work) = value.get("work").and_then(serde_json::Value::as_str) {
            names.insert(format!(".omnirec-merge-{work}"));
        }
        if let Some(id) = value
            .get("session")
            .and_then(|session| session.get("id"))
            .and_then(serde_json::Value::as_str)
        {
            names.insert(format!(".omnirec-merge-{id}"));
        }
    }
    names
}

/// 仅当显式提供启动时间截止点时，才要求目录项修改时间严格早于该时刻；
/// 读取失败或新于/等于截止点的一律保守跳过，防止误删当前进程新建的活跃产物。
fn older_than_cutoff(meta: &std::fs::Metadata, cutoff: Option<std::time::SystemTime>) -> bool {
    match cutoff {
        None => true,
        Some(cutoff) => meta
            .modified()
            .map(|modified| modified < cutoff)
            .unwrap_or(false),
    }
}

fn cleanup_orphan_temp_dir(
    dir: &Path,
    referenced_merge_dirs: &std::collections::HashSet<String>,
    modified_before: Option<std::time::SystemTime>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if is_merge_work_dir_name(name) {
                if !referenced_merge_dirs.contains(name) {
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if !older_than_cutoff(&meta, modified_before) {
                        continue;
                    }
                    if let Err(err) = std::fs::remove_dir_all(&path) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            tracing::warn!(
                                path = %path.display(),
                                error = %err,
                                "清理孤立合并临时目录失败"
                            );
                        }
                    }
                }
                continue;
            }
            cleanup_orphan_temp_dir(&path, referenced_merge_dirs, modified_before);
        } else if file_type.is_file()
            && (is_post_temp_file_name(name) || is_orphan_burn_ass_name(name))
        {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !older_than_cutoff(&meta, modified_before) {
                continue;
            }
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "清理孤立后处理临时文件失败"
                    );
                }
            }
        }
    }
}

/// 启动恢复完成后清理已知媒体目录里崩溃遗留的隐藏临时产物。
#[cfg(test)]
pub(crate) fn cleanup_orphan_temp_files(dirs: &[PathBuf]) {
    cleanup_orphan_temp_files_with_pending_dir(dirs, None, None);
}

/// 带 `pending-merges` 目录版本：仍被有效合并登记单引用的工作目录必须保留。
/// `modified_before` 为启动时间截止点时，仅清理启动前遗留产物。
pub(crate) fn cleanup_orphan_temp_files_with_pending_dir(
    dirs: &[PathBuf],
    pending_merges: Option<&Path>,
    modified_before: Option<std::time::SystemTime>,
) {
    let referenced_merge_dirs = referenced_merge_work_dir_names(pending_merges);
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let key = crate::paths::path_key(dir);
        if !seen.insert(key) || !dir.is_dir() {
            continue;
        }
        cleanup_orphan_temp_dir(dir, &referenced_merge_dirs, modified_before);
    }
}

/// 自定义命令模板只做分词，不经过 shell。支持单/双引号与反斜杠转义。
fn expand_custom_token(mut token: &str, input: &Path, output: &Path) -> OsString {
    let mut arg = OsString::new();
    while let Some(index) = token.find('{') {
        arg.push(&token[..index]);
        token = &token[index..];
        if let Some(rest) = token.strip_prefix("{input}") {
            arg.push(input);
            token = rest;
        } else if let Some(rest) = token.strip_prefix("{output}") {
            arg.push(output);
            token = rest;
        } else {
            arg.push("{");
            token = &token[1..];
        }
    }
    arg.push(token);
    arg
}

pub fn parse_command(template: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match quote {
            // 单引号内完全按字面量保留，不吃反斜杠（保护 Windows 路径与 FFmpeg 滤镜转义）。
            Some('\'') if ch == '\'' => {
                quote = None;
                started = true;
            }
            Some('\'') => {
                current.push(ch);
                started = true;
            }
            // 双引号内仅将 \" 与 \\ 视为转义，其余 \x 原样保留（如 "C:\Users\name"、"\:"）。
            Some('"') if ch == '"' => {
                quote = None;
                started = true;
            }
            Some('"') if ch == '\\' => {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\') {
                        chars.next();
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push('\\');
                }
                started = true;
            }
            Some('"') => {
                current.push(ch);
                started = true;
            }
            Some(_) => unreachable!(),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                started = true;
            }
            None if ch == '\\' => {
                escaped = true;
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("引号没有闭合".into());
    }
    if escaped {
        return Err("结尾的反斜杠没有转义对象".into());
    }
    if started {
        tokens.push(current);
    }
    Ok(tokens)
}

pub fn validate_custom_command(template: &str) -> Result<(), String> {
    let template = template.trim();
    if template.is_empty() {
        return Err("命令不能为空".into());
    }
    if !template.contains("{input}") || !template.contains("{output}") {
        return Err("命令必须同时包含 {input} 与 {output}".into());
    }
    let tokens = parse_command(template)?;
    if tokens.is_empty() {
        return Err("命令不能为空".into());
    }
    for token in &tokens {
        if matches!(token.as_str(), "|" | "||" | "&&" | ";" | ">" | ">>" | "<") {
            return Err("不支持 shell 管道/重定向，请只写 ffmpeg 参数".into());
        }
        if token.contains('$') && !token.contains("{input}") && !token.contains("{output}") {
            return Err("不支持 shell 变量".into());
        }
    }
    Ok(())
}

fn is_ffmpeg_token(token: &str) -> bool {
    let name = Path::new(token)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(token);
    name.eq_ignore_ascii_case("ffmpeg") || name.eq_ignore_ascii_case("ffmpeg.exe")
}

/// ffprobe 校验：至少有一个音/视频流，且容器能读出时长或流信息。
pub async fn validate_media(path: &Path) -> Result<(), String> {
    let probe = ffmpeg::probe_binary_async().await;
    if probe.is_some() {
        return validate_with_ffprobe(path, probe.as_deref().unwrap()).await;
    }
    // 没有 ffprobe 时用 ffmpeg 只读前 1 秒，至少能确认容器头和第一条流可用。
    let mut command = crate::process::background_async(ffmpeg::binary());
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(path)
        .arg("-t")
        .arg("1")
        .arg("-map")
        .arg("0")
        .arg("-c")
        .arg("copy")
        .arg("-f")
        .arg("null")
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = crate::process::media_probe(&mut command, VALIDATE_TIMEOUT)
        .await
        .map_err(validation_probe_error)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr)
            .lines()
            .last()
            .unwrap_or("容器无法读取")
            .to_string())
    }
}

fn validation_probe_error(err: std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::TimedOut => "校验超时".into(),
        std::io::ErrorKind::Interrupted => "应用正在退出".into(),
        _ => err.to_string(),
    }
}

async fn validate_with_ffprobe(path: &Path, probe: &str) -> Result<(), String> {
    let mut command = crate::process::background_async(probe);
    command
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("format=duration:stream=index")
        .arg("-of")
        .arg("default=noprint_wrappers=1")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = crate::process::media_probe(&mut command, VALIDATE_TIMEOUT)
        .await
        .map_err(validation_probe_error)?;
    let text = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && text.lines().any(|line| line.starts_with("index=")) {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(stderr
        .lines()
        .last()
        .unwrap_or("没有可用的音视频流")
        .to_string())
}

/// 当前平台的回收站能力与位置。前端删除确认、设置页都用这份文案，避免三端说法不一。
pub fn trash_info() -> TrashInfo {
    #[cfg(target_os = "macos")]
    {
        TrashInfo {
            platform: "macos".into(),
            mode: "system".into(),
            can_restore: true,
            location: "~/.Trash".into(),
            note: "删除后可在「访达 → 废纸篓」中还原；清空废纸篓后不可恢复。".into(),
        }
    }
    #[cfg(target_os = "windows")]
    {
        TrashInfo {
            platform: "windows".into(),
            mode: "system".into(),
            can_restore: true,
            location: "回收站".into(),
            note: "删除后可在系统「回收站」中还原；清空回收站后不可恢复。".into(),
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let location = trash_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "~/.local/share/Trash".into());
        TrashInfo {
            platform: "linux".into(),
            mode: "freedesktop".into(),
            can_restore: true,
            location,
            note: "按 FreeDesktop 规范移入回收站，文件管理器可还原；删除 info 目录下的 .trashinfo 会失去还原信息。".into(),
        }
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        TrashInfo {
            platform: std::env::consts::OS.to_string(),
            mode: "plain".into(),
            can_restore: false,
            location: String::new(),
            note: "当前系统没有可用的回收站实现，删除后不可恢复。".into(),
        }
    }
}

/// 回收站根目录；Linux 用于写 .trashinfo，设置页用于「打开」。
///
/// Windows 的回收站没有可直接打开的目录，`trash_open` 走 explorer 的
/// `shell:RecycleBinFolder`，因此这里只在 Unix 上存在。
#[cfg(unix)]
pub fn trash_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| Path::new(&home).join(".Trash"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
            .map(|data| data.join("Trash"))
    }
}

/// 跨卷移入回收站允许回退复制的最大文件体积（64 MiB）：
/// 避免把外置盘上数 GB 的直播录像复制塞爆系统盘 `~/.Trash`。
#[cfg(unix)]
const CROSS_VOLUME_TRASH_COPY_LIMIT: u64 = 64 * 1024 * 1024;
/// 移入系统回收站的异步超时上限，防止异常卷/Shell 无限阻塞调用方。
const TRASH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrashOutcome {
    Moved,
    AlreadyMissing,
}

/// 缺失只代表当前找不到文件。只有确认移入回收站才能放弃源文件的登记。
pub(crate) async fn trash_source(
    db: &crate::db::Db,
    id: &str,
    path: &Path,
) -> Result<TrashOutcome, AppError> {
    let outcome = trash_with_outcome(path.to_owned())
        .await
        .map_err(AppError::Internal)?;
    if outcome == TrashOutcome::Moved {
        db.set_source_deleted(id, true)?;
    }
    Ok(outcome)
}

/// 旧调用方只关心文件是否已不在原处。
pub async fn trash_async(path: PathBuf) -> Result<(), String> {
    trash_with_outcome(path).await.map(|_| ())
}

/// 异步把文件移入系统回收站（在阻塞线程池执行并带超时保护）。
///
/// `spawn_blocking` 无法被真正取消：超时后只是调用方不再等待，阻塞线程仍可能
/// 完成或继续操作系统调用。因此超时分支标记取消，让后台任务在完成时补日志，
/// 并返回「结果未确认」而不是谎称原文件一定还在。
pub async fn trash_with_outcome(path: PathBuf) -> Result<TrashOutcome, String> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let worker_path = path.clone();
    let handle = tokio::task::spawn_blocking(move || {
        if worker_cancelled.load(Ordering::SeqCst) {
            return Err("移入回收站已取消".to_string());
        }
        let result = trash(&worker_path);
        if worker_cancelled.load(Ordering::SeqCst) {
            tracing::warn!(
                path = %worker_path.display(),
                result = ?result,
                "移入回收站超时后后台操作才结束，请核对源文件状态"
            );
        }
        result
    });
    match tokio::time::timeout(TRASH_TIMEOUT, handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(format!("移入回收站任务异常：{err}")),
        Err(_) => {
            cancelled.store(true, Ordering::SeqCst);
            Err("移入回收站超时，操作结果未确认；请检查原文件是否仍在原处".into())
        }
    }
}

/// 把文件移入系统回收站。失败时返回错误，调用方保留源文件。
fn trash(path: &Path) -> Result<TrashOutcome, String> {
    // 校验主文件期间源文件也可能被移走，不要把缺失误报为已进回收站。
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TrashOutcome::AlreadyMissing)
        }
        Err(err) => return Err(format!("无法检查源文件：{err}")),
        Ok(meta) if !meta.is_file() => return Err("源路径不是普通文件，未移入回收站".into()),
        Ok(_) => {}
    }
    move_existing_to_trash(path)?;
    Ok(TrashOutcome::Moved)
}

fn move_existing_to_trash(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let dir = trash_dir().ok_or_else(|| "找不到 HOME".to_string())?;
        move_into(&dir, path)
    }
    #[cfg(target_os = "windows")]
    {
        trash_windows_silent(path)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let root = trash_dir().ok_or_else(|| "找不到回收站目录".to_string())?;
        let files = root.join("files");
        let info = root.join("info");
        std::fs::create_dir_all(&files).map_err(|err| format!("创建回收站失败：{err}"))?;
        std::fs::create_dir_all(&info).map_err(|err| format!("创建回收站失败：{err}"))?;
        let target = unique_target(&files, path);
        let name = target
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "recording".into());
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let body = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            url_encode_path(&absolute),
            crate::clock::format_now_local("%Y-%m-%dT%H:%M:%S")
        );
        let info_path = info.join(format!("{name}.trashinfo"));
        std::fs::write(&info_path, body).map_err(|err| format!("写回收站信息失败：{err}"))?;
        match move_to_target(path, &target) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = std::fs::remove_file(&info_path);
                Err(err)
            }
        }
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        Err("当前系统不支持回收站".into())
    }
}

#[cfg(any(target_os = "windows", test))]
const DRIVE_FIXED: u32 = 3;
#[cfg(any(target_os = "windows", test))]
const TSF_DELETE_RECYCLE_IF_POSSIBLE: u32 = 0x0080;

#[cfg(any(target_os = "windows", test))]
fn pre_delete_allows_recycle(dw_flags: u32) -> bool {
    (dw_flags & TSF_DELETE_RECYCLE_IF_POSSIBLE) != 0
}

/// 确定性回收站策略预检：在调用 IFileOperation 之前拦下不可回收的卷/文件，
/// 避免 Windows 在回收站不可用或配额不足时静默永久删除源文件。
#[cfg(any(target_os = "windows", test))]
fn check_windows_recycle_policy(
    drive_type: u32,
    recycle_bin_hr: i32,
    nuke_on_delete: Option<u32>,
    max_capacity_mb: Option<u32>,
    file_len: u64,
) -> Result<(), String> {
    if drive_type != DRIVE_FIXED {
        return Err("回收站仅支持本地固定磁盘卷，已保留原文件".into());
    }
    if recycle_bin_hr < 0 {
        return Err("该卷不支持回收站，已保留原文件".into());
    }
    if nuke_on_delete.is_some_and(|value| value != 0) {
        return Err("该卷已设置为跳过回收站直接永久删除，已保留原文件".into());
    }
    if let Some(max_capacity_mb) = max_capacity_mb {
        let capacity_bytes = u64::from(max_capacity_mb).saturating_mul(1024 * 1024);
        if max_capacity_mb == 0 || file_len >= capacity_bytes {
            return Err("文件体积超过该卷回收站容量上限，已保留原文件".into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_SILENT: u32 = 0x0000_0004;
#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_NOCONFIRMATION: u32 = 0x0000_0010;
#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_ALLOWUNDO: u32 = 0x0000_0040;
#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_NOERRORUI: u32 = 0x0000_0400;
#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_RECYCLEONDELETE: u32 = 0x0008_0000;
#[cfg(any(target_os = "windows", test))]
const TRASH_FLAG_EARLYFAILURE: u32 = 0x0010_0000;

#[cfg(any(target_os = "windows", test))]
fn trash_operation_flags() -> u32 {
    // FOFX_RECYCLEONDELETE makes IFileOperation fail instead of silently
    // permanently deleting when the volume has no Recycle Bin or quota is
    // exceeded; FOFX_EARLYFAILURE aborts on the first failed delete.
    TRASH_FLAG_ALLOWUNDO
        | TRASH_FLAG_NOCONFIRMATION
        | TRASH_FLAG_NOERRORUI
        | TRASH_FLAG_SILENT
        | TRASH_FLAG_RECYCLEONDELETE
        | TRASH_FLAG_EARLYFAILURE
}

#[cfg(any(target_os = "windows", test))]
fn classify_trash_result(
    hr: i32,
    aborted: bool,
    source_exists: bool,
    refused_non_recycle: bool,
    recycled: bool,
) -> Result<(), String> {
    if refused_non_recycle {
        return Err("该卷或文件无法移入回收站，已保留原文件".into());
    }
    if hr < 0 {
        return Err(format!("移入回收站失败（HRESULT {hr:#x}）"));
    }
    if aborted {
        return Err("移入回收站被取消".into());
    }
    if source_exists {
        return Err("移入回收站未完成：源文件仍存在".into());
    }
    if !recycled {
        return Err("文件未放入系统回收站，无法确认可恢复性".into());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod windows_trash_com {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, E_ABORT, E_NOINTERFACE};
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_VALUE_TYPE,
    };

    pub(super) const IID_IFILE_OPERATION: GUID =
        GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
    pub(super) const IID_ISHELL_ITEM: GUID =
        GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
    const IID_IFILE_OPERATION_PROGRESS_SINK: GUID =
        GUID::from_u128(0x04b0f1a7_9490_44bc_96e1_4296a31252e2);

    pub(super) fn guid_eq(left: &GUID, right: &GUID) -> bool {
        left.data1 == right.data1
            && left.data2 == right.data2
            && left.data3 == right.data3
            && left.data4 == right.data4
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub(super) struct IUnknownVtbl {
        pub(super) query_interface: usize,
        pub(super) add_ref: usize,
        pub(super) release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub(super) struct IFileOperationVtbl {
        // IUnknown
        pub(super) query_interface: usize,
        pub(super) add_ref: usize,
        pub(super) release: unsafe extern "system" fn(*mut c_void) -> u32,
        // IFileOperation (vtable order from shobjidl_core.h / windows metadata)
        pub(super) advise: usize,
        pub(super) unadvise: usize,
        pub(super) set_operation_flags: unsafe extern "system" fn(*mut c_void, u32) -> i32,
        pub(super) set_progress_message: usize,
        pub(super) set_progress_dialog: usize,
        pub(super) set_properties: usize,
        pub(super) set_owner_window: usize,
        pub(super) apply_properties_to_item: usize,
        pub(super) apply_properties_to_items: usize,
        pub(super) rename_item: usize,
        pub(super) rename_items: usize,
        pub(super) move_item: usize,
        pub(super) move_items: usize,
        pub(super) copy_item: usize,
        pub(super) copy_items: usize,
        pub(super) delete_item:
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
        pub(super) delete_items: usize,
        pub(super) new_item: usize,
        pub(super) perform_operations: unsafe extern "system" fn(*mut c_void) -> i32,
        pub(super) get_any_operations_aborted:
            unsafe extern "system" fn(*mut c_void, *mut i32) -> i32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub(super) struct IFileOperationProgressSinkVtbl {
        // IUnknown
        pub(super) query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
        pub(super) add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        pub(super) release: unsafe extern "system" fn(*mut c_void) -> u32,
        // IFileOperationProgressSink (19 slots total including IUnknown)
        pub(super) start_operations: unsafe extern "system" fn(*mut c_void) -> i32,
        pub(super) finish_operations: unsafe extern "system" fn(*mut c_void, i32) -> i32,
        pub(super) pre_rename_item:
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *const u16) -> i32,
        pub(super) post_rename_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *const u16,
            i32,
            *mut c_void,
        ) -> i32,
        pub(super) pre_move_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *mut c_void,
            *const u16,
        ) -> i32,
        pub(super) post_move_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *mut c_void,
            *const u16,
            i32,
            *mut c_void,
        ) -> i32,
        pub(super) pre_copy_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *mut c_void,
            *const u16,
        ) -> i32,
        pub(super) post_copy_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *mut c_void,
            *const u16,
            i32,
            *mut c_void,
        ) -> i32,
        pub(super) pre_delete_item: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32,
        pub(super) post_delete_item:
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, i32, *mut c_void) -> i32,
        pub(super) pre_new_item:
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *const u16) -> i32,
        pub(super) post_new_item: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut c_void,
            *const u16,
            *const u16,
            u32,
            i32,
            *mut c_void,
        ) -> i32,
        pub(super) update_progress: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
        pub(super) reset_timer: unsafe extern "system" fn(*mut c_void) -> i32,
        pub(super) pause_timer: unsafe extern "system" fn(*mut c_void) -> i32,
        pub(super) resume_timer: unsafe extern "system" fn(*mut c_void) -> i32,
    }

    #[repr(C)]
    pub(super) struct TrashProgressSink {
        vtbl: *const IFileOperationProgressSinkVtbl,
        refs: AtomicU32,
        refused_non_recycle: AtomicBool,
        post_delete_called: AtomicBool,
        recycled: AtomicBool,
        post_delete_hr: AtomicI32,
    }

    impl TrashProgressSink {
        pub(super) fn boxed() -> Box<Self> {
            Box::new(Self {
                vtbl: &SINK_VTBL,
                refs: AtomicU32::new(1),
                refused_non_recycle: AtomicBool::new(false),
                post_delete_called: AtomicBool::new(false),
                recycled: AtomicBool::new(false),
                post_delete_hr: AtomicI32::new(0),
            })
        }

        pub(super) fn as_com_ptr(&mut self) -> *mut c_void {
            self as *mut Self as *mut c_void
        }

        pub(super) fn refused_non_recycle(&self) -> bool {
            self.refused_non_recycle.load(Ordering::SeqCst)
        }

        pub(super) fn recycled(&self) -> bool {
            self.recycled.load(Ordering::SeqCst)
        }

        pub(super) fn post_delete_hr(&self) -> Option<i32> {
            self.post_delete_called
                .load(Ordering::SeqCst)
                .then(|| self.post_delete_hr.load(Ordering::SeqCst))
        }
    }

    unsafe extern "system" fn sink_query_interface(
        this: *mut c_void,
        iid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32 {
        if ppv.is_null() {
            return E_NOINTERFACE;
        }
        let matches = if iid.is_null() {
            false
        } else {
            let iid = unsafe { &*iid };
            guid_eq(iid, &windows_sys::core::IID_IUnknown)
                || guid_eq(iid, &IID_IFILE_OPERATION_PROGRESS_SINK)
        };
        if matches && !this.is_null() {
            let sink = unsafe { &*(this as *const TrashProgressSink) };
            sink.refs.fetch_add(1, Ordering::SeqCst);
            unsafe {
                *ppv = this;
            }
            0
        } else {
            unsafe {
                *ppv = std::ptr::null_mut();
            }
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn sink_add_ref(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        let sink = unsafe { &*(this as *const TrashProgressSink) };
        sink.refs.fetch_add(1, Ordering::SeqCst).saturating_add(1)
    }

    unsafe extern "system" fn sink_release(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        let sink = unsafe { &*(this as *const TrashProgressSink) };
        let mut current = sink.refs.load(Ordering::SeqCst);
        while current > 0 {
            match sink.refs.compare_exchange_weak(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return current - 1,
                Err(actual) => current = actual,
            }
        }
        0
    }

    unsafe extern "system" fn sink_start_operations(_this: *mut c_void) -> i32 {
        0
    }
    unsafe extern "system" fn sink_finish_operations(_this: *mut c_void, _hr: i32) -> i32 {
        0
    }
    unsafe extern "system" fn sink_pre_rename_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _new_name: *const u16,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_post_rename_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _new_name: *const u16,
        _hr: i32,
        _new_item: *mut c_void,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_pre_move_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _destination: *mut c_void,
        _new_name: *const u16,
    ) -> i32 {
        0
    }
    #[allow(clippy::too_many_arguments)]
    unsafe extern "system" fn sink_post_move_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _destination: *mut c_void,
        _new_name: *const u16,
        _hr: i32,
        _new_item: *mut c_void,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_pre_copy_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _destination: *mut c_void,
        _new_name: *const u16,
    ) -> i32 {
        0
    }
    #[allow(clippy::too_many_arguments)]
    unsafe extern "system" fn sink_post_copy_item(
        _this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        _destination: *mut c_void,
        _new_name: *const u16,
        _hr: i32,
        _new_item: *mut c_void,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_pre_delete_item(
        this: *mut c_void,
        flags: u32,
        _item: *mut c_void,
    ) -> i32 {
        if !super::pre_delete_allows_recycle(flags) {
            if !this.is_null() {
                let sink = unsafe { &*(this as *const TrashProgressSink) };
                sink.refused_non_recycle.store(true, Ordering::SeqCst);
            }
            return E_ABORT;
        }
        0
    }
    unsafe extern "system" fn sink_post_delete_item(
        this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        hr_delete: i32,
        psi_newly_created: *mut c_void,
    ) -> i32 {
        if !this.is_null() {
            let sink = unsafe { &*(this as *const TrashProgressSink) };
            sink.post_delete_hr.store(hr_delete, Ordering::SeqCst);
            sink.post_delete_called.store(true, Ordering::SeqCst);
            sink.recycled
                .store(!psi_newly_created.is_null(), Ordering::SeqCst);
        }
        0
    }
    unsafe extern "system" fn sink_pre_new_item(
        _this: *mut c_void,
        _flags: u32,
        _destination: *mut c_void,
        _new_name: *const u16,
    ) -> i32 {
        0
    }
    #[allow(clippy::too_many_arguments)]
    unsafe extern "system" fn sink_post_new_item(
        _this: *mut c_void,
        _flags: u32,
        _destination: *mut c_void,
        _new_name: *const u16,
        _template_name: *const u16,
        _attributes: u32,
        _hr: i32,
        _new_item: *mut c_void,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_update_progress(
        _this: *mut c_void,
        _total: u32,
        _done: u32,
    ) -> i32 {
        0
    }
    unsafe extern "system" fn sink_reset_timer(_this: *mut c_void) -> i32 {
        0
    }
    unsafe extern "system" fn sink_pause_timer(_this: *mut c_void) -> i32 {
        0
    }
    unsafe extern "system" fn sink_resume_timer(_this: *mut c_void) -> i32 {
        0
    }

    static SINK_VTBL: IFileOperationProgressSinkVtbl = IFileOperationProgressSinkVtbl {
        query_interface: sink_query_interface,
        add_ref: sink_add_ref,
        release: sink_release,
        start_operations: sink_start_operations,
        finish_operations: sink_finish_operations,
        pre_rename_item: sink_pre_rename_item,
        post_rename_item: sink_post_rename_item,
        pre_move_item: sink_pre_move_item,
        post_move_item: sink_post_move_item,
        pre_copy_item: sink_pre_copy_item,
        post_copy_item: sink_post_copy_item,
        pre_delete_item: sink_pre_delete_item,
        post_delete_item: sink_post_delete_item,
        pre_new_item: sink_pre_new_item,
        post_new_item: sink_post_new_item,
        update_progress: sink_update_progress,
        reset_timer: sink_reset_timer,
        pause_timer: sink_pause_timer,
        resume_timer: sink_resume_timer,
    };

    fn query_registry_dword(hkey: HKEY, value_name: &str) -> Option<u32> {
        let wide: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
        let mut value_type: REG_VALUE_TYPE = 0;
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                wide.as_ptr(),
                std::ptr::null(),
                &mut value_type,
                (&mut data as *mut u32).cast::<u8>(),
                &mut size,
            )
        };
        if status == ERROR_SUCCESS && value_type == REG_DWORD && size >= 4 {
            Some(data)
        } else {
            None
        }
    }

    /// Reads HKCU\...\Explorer\BitBucket\Volume\{GUID} NukeOnDelete / MaxCapacity.
    /// Returns (None, None) when the volume GUID or registry key cannot be read.
    pub(super) fn read_bitbucket_policy(volume_root_wide: &[u16]) -> (Option<u32>, Option<u32>) {
        let mut volume_name = vec![0u16; 1024];
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(
                volume_root_wide.as_ptr(),
                volume_name.as_mut_ptr(),
                volume_name.len() as u32,
            )
        };
        if ok == 0 {
            return (None, None);
        }
        let len = volume_name
            .iter()
            .position(|&value| value == 0)
            .unwrap_or(volume_name.len());
        let name = String::from_utf16_lossy(&volume_name[..len]);
        let Some(start) = name.find('{') else {
            return (None, None);
        };
        let Some(relative_end) = name[start..].find('}') else {
            return (None, None);
        };
        let guid = &name[start..start + relative_end + 1];
        let subkey =
            format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
        let subkey_wide: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_wide.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return (None, None);
        }
        let nuke_on_delete = query_registry_dword(hkey, "NukeOnDelete");
        let max_capacity = query_registry_dword(hkey, "MaxCapacity");
        unsafe {
            RegCloseKey(hkey);
        }
        (nuke_on_delete, max_capacity)
    }

    pub(super) struct ComInit(pub(super) bool);

    impl Drop for ComInit {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub(super) fn init_com() -> Result<ComInit, String> {
        use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        let hr = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr >= 0 {
            Ok(ComInit(true))
        } else if hr == RPC_E_CHANGED_MODE {
            // RPC_E_CHANGED_MODE: COM already initialized on this thread with
            // another apartment model. It remains usable; we must not uninit.
            Ok(ComInit(false))
        } else {
            Err(format!("初始化 COM 失败（HRESULT {hr:#x}）"))
        }
    }

    pub(super) struct ComPtr(pub(super) *mut c_void);

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let vtbl = *(self.0 as *const *const IUnknownVtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn trash_windows_silent(path: &Path) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    use windows_sys::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    use windows_sys::Win32::UI::Shell::{
        FileOperation, SHCreateItemFromParsingName, SHQueryRecycleBinW, SHQUERYRBINFO,
    };
    use windows_trash_com::{
        init_com, read_bitbucket_policy, ComPtr, IFileOperationVtbl, TrashProgressSink,
        IID_IFILE_OPERATION, IID_ISHELL_ITEM,
    };

    let absolute = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let raw = absolute.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.into_owned()
    }
    .replace('/', "\\");
    let wide: Vec<u16> = OsStr::new(&normalized)
        .encode_wide()
        .chain(Some(0))
        .collect();

    // Layer 1: preflight the volume and recycle-bin policy before touching COM.
    let file_len = std::fs::metadata(path)
        .map_err(|err| format!("读取源文件体积失败：{err}"))?
        .len();
    let mut volume_buffer = vec![0u16; 1024];
    let ok = unsafe {
        GetVolumePathNameW(
            wide.as_ptr(),
            volume_buffer.as_mut_ptr(),
            volume_buffer.len() as u32,
        )
    };
    if ok == 0 {
        return Err("无法解析源文件所在卷，已保留原文件".into());
    }
    let volume_len = volume_buffer
        .iter()
        .position(|&value| value == 0)
        .unwrap_or(volume_buffer.len());
    let volume_root = String::from_utf16_lossy(&volume_buffer[..volume_len]);
    let volume_wide: Vec<u16> = OsStr::new(&volume_root)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let drive_type = unsafe { GetDriveTypeW(volume_wide.as_ptr()) };
    let mut recycle_info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };
    let recycle_hr = unsafe { SHQueryRecycleBinW(volume_wide.as_ptr(), &mut recycle_info) };
    let (nuke_on_delete, max_capacity_mb) = read_bitbucket_policy(&volume_wide);
    check_windows_recycle_policy(
        drive_type,
        recycle_hr,
        nuke_on_delete,
        max_capacity_mb,
        file_len,
    )?;

    let _com = init_com()?;
    let mut operation: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: FileOperation & IID are valid static GUIDs, and operation receives
    // an AddRef'd COM interface pointer owned by ComPtr below.
    let hr = unsafe {
        CoCreateInstance(
            &FileOperation,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IFILE_OPERATION,
            &mut operation,
        )
    };
    if hr < 0 || operation.is_null() {
        return Err(format!("创建 IFileOperation 失败（HRESULT {hr:#x}）"));
    }
    let operation = ComPtr(operation);

    let mut item: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: wide is NUL-terminated and alive for the call; item receives an
    // owned IShellItem pointer wrapped by ComPtr.
    let hr = unsafe {
        SHCreateItemFromParsingName(
            wide.as_ptr(),
            std::ptr::null_mut(),
            &IID_ISHELL_ITEM,
            &mut item,
        )
    };
    if hr < 0 || item.is_null() {
        return Err(format!("解析源文件 Shell 项失败（HRESULT {hr:#x}）"));
    }
    let item = ComPtr(item);

    // Layer 2/3: progress sink aborts non-recyclable deletes and records
    // whether the item really created a Recycle Bin entry.
    let mut sink = TrashProgressSink::boxed();
    let sink_ptr = sink.as_com_ptr();

    let mut aborted = false;
    // SAFETY: both COM pointers and the pinned sink are valid and outlive the
    // calls; the vtable layout matches IFileOperation from Windows metadata.
    let result_hr = unsafe {
        let vtbl = *(operation.0 as *const *const IFileOperationVtbl);
        let vtbl = &*vtbl;
        let hr = (vtbl.set_operation_flags)(operation.0, trash_operation_flags());
        if hr < 0 {
            hr
        } else {
            let hr = (vtbl.delete_item)(operation.0, item.0, sink_ptr);
            if hr < 0 {
                hr
            } else {
                let hr = (vtbl.perform_operations)(operation.0);
                let mut aborted_flag: i32 = 0;
                let get_hr = (vtbl.get_any_operations_aborted)(operation.0, &mut aborted_flag);
                if get_hr < 0 {
                    get_hr
                } else {
                    aborted = aborted_flag != 0;
                    hr
                }
            }
        }
    };
    // `drop` the COM objects (and release any sink references) before checking
    // the filesystem; the Box sink stays alive until after operation drop.
    drop(item);
    drop(operation);
    let refused_non_recycle = sink.refused_non_recycle();
    let recycled = sink.recycled();
    if let Some(post_hr) = sink.post_delete_hr() {
        if post_hr < 0 {
            tracing::warn!(hr = %format!("{post_hr:#x}"), "IFileOperation PostDeleteItem 报告失败");
        }
    }
    let source_exists = path.exists();
    classify_trash_result(
        result_hr,
        aborted,
        source_exists,
        refused_non_recycle,
        recycled,
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn url_encode_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(unix)]
fn move_into(dir: &Path, path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("创建回收站失败：{err}"))?;
    move_to_target(path, &unique_target(dir, path))
}

#[cfg(unix)]
fn unique_target(dir: &Path, path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "recording".into());
    let mut target = dir.join(&name);
    let mut index = 1;
    while target.exists() {
        target = dir.join(format!("{name}.{index}"));
        index += 1;
    }
    target
}

#[cfg(target_os = "macos")]
fn macos_volume_trash_dir(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let target_dev = std::fs::metadata(path).ok()?.dev();
    let mut cur = path.parent()?.to_path_buf();
    while let Some(parent) = cur.parent() {
        let Ok(meta) = std::fs::metadata(parent) else {
            break;
        };
        if meta.dev() != target_dev {
            // `cur` 是该文件所在卷的挂载点根目录。
            break;
        }
        cur = parent.to_path_buf();
    }
    // 系统根卷使用 ~/.Trash，只有独立外置卷才使用 <mount>/.Trashes/<uid>。
    if cur == Path::new("/") {
        return None;
    }
    // SAFETY: geteuid is always safe and side-effect free.
    let uid = unsafe { libc::geteuid() };
    Some(cur.join(".Trashes").join(uid.to_string()))
}

#[cfg(unix)]
fn fallback_cross_volume_trash(
    path: &Path,
    target: &Path,
    copy_limit: u64,
    rename_err: &std::io::Error,
) -> Result<(), String> {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
    if size > copy_limit {
        return Err(
            "源文件与系统回收站不在同一磁盘，为避免占满系统盘已保留原文件，请手动删除".into(),
        );
    }
    if let Err(err) = std::fs::copy(path, target) {
        let _ = std::fs::remove_file(target);
        return Err(format!("复制到回收站失败：{err}"));
    }
    std::fs::remove_file(path)
        .map_err(|err| format!("移入回收站后删除源失败：{err}（{rename_err}）"))
}

#[cfg(unix)]
fn move_to_target(path: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("创建回收站失败：{err}"))?;
    }
    match std::fs::rename(path, target) {
        Ok(()) => Ok(()),
        Err(rename_err) if rename_err.raw_os_error() == Some(libc::EXDEV) => {
            // macOS 外置卷优先原子移入该卷自带的 .Trashes/<uid>，避免跨盘复制 GB 级录像。
            #[cfg(target_os = "macos")]
            if let Some(vol_trash) = macos_volume_trash_dir(path) {
                if std::fs::create_dir_all(&vol_trash).is_ok() {
                    let vol_target = unique_target(&vol_trash, path);
                    if std::fs::rename(path, &vol_target).is_ok() {
                        return Ok(());
                    }
                }
            }
            fallback_cross_volume_trash(path, target, CROSS_VOLUME_TRASH_COPY_LIMIT, &rename_err)
        }
        Err(rename_err) => Err(format!("移入回收站失败：{rename_err}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn substitution_preserves_literal_braces_in_both_paths() {
        let arg = super::expand_custom_token(
            "{output}={input}",
            std::path::Path::new("{output}.ts"),
            std::path::Path::new("{input}.mp4"),
        );
        assert_eq!(arg, "{input}.mp4={output}.ts");
    }

    #[cfg(unix)]
    #[test]
    fn cross_volume_trash_refuses_large_copy_and_preserves_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("huge_recording.mp4");
        let dst = dir.path().join("trash_target.mp4");
        std::fs::write(&src, vec![b'x'; 256]).unwrap();

        let exdev = std::io::Error::from_raw_os_error(libc::EXDEV);
        let err = super::fallback_cross_volume_trash(&src, &dst, 128, &exdev).unwrap_err();
        assert!(err.contains("不在同一磁盘"), "unexpected err: {err}");
        assert!(src.exists(), "超大跨卷源文件必须保留，不得被删除");
        assert!(!dst.exists(), "拒绝复制后不得在回收站留下残留文件");

        // 小文件仍允许安全回退复制并删除原文件
        super::fallback_cross_volume_trash(&src, &dst, 1024, &exdev).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap().len(), 256);
    }

    #[tokio::test]
    async fn trash_async_accepts_already_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.flv");
        let outcome = super::trash_with_outcome(missing.clone()).await.unwrap();
        assert_eq!(outcome, super::TrashOutcome::AlreadyMissing);
        assert_eq!(serde_json::to_value(outcome).unwrap(), "alreadyMissing");
        assert_eq!(
            serde_json::to_value(super::TrashOutcome::Moved).unwrap(),
            "moved"
        );
        super::trash_async(missing).await.unwrap();
    }

    #[test]
    fn windows_trash_operation_flags_refuse_permanent_delete() {
        let flags = super::trash_operation_flags();
        assert_ne!(flags & super::TRASH_FLAG_RECYCLEONDELETE, 0);
        assert_ne!(flags & super::TRASH_FLAG_EARLYFAILURE, 0);
        assert_ne!(flags & super::TRASH_FLAG_ALLOWUNDO, 0);
        assert_ne!(flags & super::TRASH_FLAG_NOCONFIRMATION, 0);
        assert_ne!(flags & super::TRASH_FLAG_NOERRORUI, 0);
        assert_ne!(flags & super::TRASH_FLAG_SILENT, 0);
    }

    #[test]
    fn windows_recycle_policy_rejects_unsupported_and_oversized_files() {
        assert!(super::check_windows_recycle_policy(2, 0, None, None, 1)
            .unwrap_err()
            .contains("固定磁盘"));
        assert!(
            super::check_windows_recycle_policy(3, 0x8007_0003u32 as i32, None, None, 1)
                .unwrap_err()
                .contains("不支持回收站")
        );
        assert!(super::check_windows_recycle_policy(3, 0, Some(1), None, 1)
            .unwrap_err()
            .contains("跳过回收站"));
        assert!(
            super::check_windows_recycle_policy(3, 0, Some(0), Some(10), 9 * 1024 * 1024).is_ok()
        );
        assert!(super::check_windows_recycle_policy(3, 0, None, Some(0), 0)
            .unwrap_err()
            .contains("容量上限"));
        let capacity = 10u64 * 1024 * 1024;
        assert!(
            super::check_windows_recycle_policy(3, 0, None, Some(10), capacity)
                .unwrap_err()
                .contains("容量上限")
        );
        assert!(super::check_windows_recycle_policy(3, 0, None, Some(10), capacity - 1).is_ok());
        assert!(super::check_windows_recycle_policy(3, 0, None, None, u64::MAX).is_ok());
    }

    #[test]
    fn pre_delete_flags_require_recycle_if_possible() {
        assert!(super::pre_delete_allows_recycle(0x282));
        assert!(!super::pre_delete_allows_recycle(0x202));
        assert!(super::pre_delete_allows_recycle(0x0080));
        assert!(!super::pre_delete_allows_recycle(0));
    }

    #[test]
    fn trash_result_classification_maps_hr_abort_and_remaining_source() {
        assert!(
            super::classify_trash_result(0x8000_4005u32 as i32, false, false, false, true)
                .unwrap_err()
                .contains("HRESULT")
        );
        assert!(super::classify_trash_result(0, true, false, false, true)
            .unwrap_err()
            .contains("取消"));
        assert!(super::classify_trash_result(0, false, true, false, true)
            .unwrap_err()
            .contains("仍存在"));
        assert!(super::classify_trash_result(0, false, true, true, false)
            .unwrap_err()
            .contains("无法移入回收站"));
        assert!(super::classify_trash_result(0, false, false, false, false)
            .unwrap_err()
            .contains("回收站"));
        super::classify_trash_result(0, false, false, false, true).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_trash_refuses_oversized_sparse_file_without_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("oversized_sparse.flv");
        std::fs::File::create(&file).unwrap();
        let status = crate::process::background("fsutil")
            .args(["sparse", "setflag"])
            .arg(&file)
            .status()
            .expect("启动 fsutil sparse setflag 失败");
        assert!(status.success(), "fsutil sparse setflag 必须成功");
        {
            let handle = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            handle
                .set_len(200u64 * 1024 * 1024 * 1024)
                .expect("设置稀疏文件长度失败");
        }
        let result = super::trash(&file);
        assert!(
            result.is_err(),
            "超过回收站配额的稀疏文件必须被拒绝: {result:?}"
        );
        assert!(file.exists(), "被拒绝的稀疏源文件必须完整保留");
        let _ = std::fs::remove_file(&file);
    }

    #[cfg(windows)]
    #[test]
    fn windows_trash_roundtrip_removes_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("roundtrip.mp4");
        std::fs::write(&file, b"fixture").unwrap();
        assert_eq!(super::trash(&file).unwrap(), super::TrashOutcome::Moved);
        assert!(!file.exists());
    }

    #[cfg(windows)]
    #[test]
    fn recycle_treats_unicode_and_shell_punctuation_as_filename_data() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("Don’t ‘stop’; ($) # [演示].flv");
        let sibling = root.path().join("keep.txt");
        std::fs::write(&sibling, b"keep").unwrap();
        std::fs::write(&file, b"fixture").unwrap();
        assert_eq!(super::trash(&file).unwrap(), super::TrashOutcome::Moved);
        assert!(!file.exists());
        assert_eq!(std::fs::read(sibling).unwrap(), b"keep");
    }

    use super::*;

    #[test]
    fn interrupted_copy_keeps_final_name_free_for_retry() {
        struct Interrupted<'a> {
            path: &'a Path,
            first_chunk: &'a [u8],
        }
        impl std::io::Read for Interrupted<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.path.exists());
                if self.first_chunk.is_empty() {
                    return Err(std::io::Error::other("copy interrupted"));
                }
                self.first_chunk.read(buffer)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("chat.ass");
        for first_chunk in [&b""[..], b"partial subtitle"] {
            assert!(publish_copy(
                Interrupted {
                    path: &destination,
                    first_chunk
                },
                &destination
            )
            .is_err());
            assert!(dir.path().read_dir().unwrap().next().is_none());
        }
        publish_copy(&b"complete subtitle"[..], &destination).unwrap();
        let err = publish_copy(&b"other content"[..], &destination).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(destination).unwrap(), b"complete subtitle");
    }

    #[test]
    fn extension_mapping_covers_flv_hevc_and_audio() {
        assert_eq!(
            source_extension(StreamFormat::Flv, Some(Codec::H264)),
            "flv"
        );
        assert_eq!(
            source_extension(StreamFormat::Flv, Some(Codec::H265)),
            "mkv"
        );
        assert_eq!(source_extension(StreamFormat::Flv, Some(Codec::Av1)), "mkv");
        assert_eq!(source_extension(StreamFormat::Hls, Some(Codec::H264)), "ts");
        assert_eq!(
            source_extension(StreamFormat::HttpTs, Some(Codec::H265)),
            "ts"
        );
        assert_eq!(
            source_extension(StreamFormat::Dash, Some(Codec::H264)),
            "mp4"
        );
        assert_eq!(
            source_extension(StreamFormat::AudioOnly, Some(Codec::Aac)),
            "m4a"
        );
        assert_eq!(source_extension(StreamFormat::AudioOnly, None), "mka");
    }

    #[test]
    fn custom_template_requires_both_placeholders() {
        assert!(validate_custom_command("-i {input} -c copy {output}").is_ok());
        assert!(validate_custom_command("-i {input} -c copy out.mp4").is_err());
        assert!(validate_custom_command("-i {input} | cat > {output}").is_err());
    }

    #[test]
    fn shell_words_respect_quotes() {
        let tokens = parse_command(r#"-i "{input}" -metadata title="a b" {output}"#).unwrap();
        assert_eq!(tokens[1], "{input}");
        assert_eq!(tokens[3], "title=a b");
        assert_eq!(tokens[4], "{output}");
    }

    #[test]
    fn custom_progress_flags_are_inserted_before_output() {
        let output = Path::new("/tmp/omnirec 直播.mp4");
        let mut args = vec![
            OsString::from("-i"),
            OsString::from("/tmp/in.flv"),
            OsString::from("-c"),
            OsString::from("copy"),
            output.as_os_str().to_os_string(),
        ];
        inject_progress_args(&mut args, output);
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            &text[4..7],
            &["-progress".to_string(), "pipe:2".into(), "-nostats".into()]
        );
        assert_eq!(text.last().unwrap(), "/tmp/omnirec 直播.mp4");

        // 用户模板已经写了 -progress 时不重复插入。
        let mut custom = vec![
            OsString::from("-progress"),
            OsString::from("pipe:1"),
            output.as_os_str().to_os_string(),
        ];
        inject_progress_args(&mut custom, output);
        assert_eq!(custom.len(), 3);
    }

    #[test]
    fn target_never_collides_with_source_when_ext_matches() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("live.flv");
        std::fs::write(&src, b"recording").unwrap();

        let target =
            next_available_output(&src, &mut output_candidates(src.with_extension("flv"))).unwrap();
        assert_eq!(target, dir.join("live.1.flv"));
        assert!(!target.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn burn_target_is_separate_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("omnirec-burn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("live.flv");
        std::fs::write(&src, b"recording").unwrap();

        assert_eq!(burn_target(&src).unwrap(), dir.join("live.danmaku.mp4"));
        std::fs::write(dir.join("live.danmaku.mp4"), b"first burn").unwrap();
        assert_eq!(burn_target(&src).unwrap(), dir.join("live.danmaku.1.mp4"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn supports_display_rotation(ffmpeg: &std::path::Path) -> bool {
        let Ok(output) = crate::process::background(ffmpeg)
            .args(["-hide_banner", "-h", "full"])
            .output()
        else {
            return false;
        };
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        text.contains("display_rotation")
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libass, libx264 and ffprobe"]
    async fn burn_1080p_respects_display_matrix() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg::resolve_for_ass().expect("libass FFmpeg");
        let display_rotation = supports_display_rotation(&ffmpeg);
        let landscape = dir.path().join("landscape.mp4");
        assert!(crate::process::background(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=1920x1080:rate=1:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast"
            ])
            .arg(&landscape)
            .status()
            .unwrap()
            .success());
        let ctx = Ctx {
            id: "synthetic".into(),
            session_id: "synthetic".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            app: None,
            db: None,
            jobs: None,
            manual: None,
        };
        let mut cfg = PostConfig::default();
        cfg.burn.resolution = "1080p".into();
        for angle in ["90", "270"] {
            let phone = dir.path().join(format!("phone-{angle}.mp4"));
            let mut command = crate::process::background(&ffmpeg);
            command.args(["-v", "error"]);
            if display_rotation {
                // FFmpeg 5.0+ 直接写显示矩阵。
                command.args(["-display_rotation:v:0", angle, "-i"]);
            } else {
                // FFmpeg 4.4 没有 -display_rotation；用 rotate metadata
                // 写同等的 MP4 display matrix。
                command.args(["-i"]);
            }
            command.arg(&landscape).args(["-c", "copy"]);
            if !display_rotation {
                command.args(["-metadata:s:v:0", &format!("rotate={angle}")]);
            }
            assert!(command.arg(&phone).status().unwrap().success());
            std::fs::write(phone.with_extension("jsonl"), "{\"t\":0,\"c\":\"test\"}\n").unwrap();
            let input = probe_burn_source(&phone).await.unwrap();
            assert_eq!((input.width, input.height), (Some(1080), Some(1920)));
            let outcome = run_burn(&phone, &cfg, &ctx).await;
            assert_eq!(outcome.state, STATE_DONE, "{:?}", outcome.error);
            let output = probe_burn_source(&outcome.path).await.unwrap();
            assert_eq!((output.width, output.height), (Some(1080), Some(1920)));
        }
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libass, libx264 and ffprobe"]
    async fn burn_resolution_matrix_keeps_display_geometry() {
        let ffmpeg = ffmpeg::resolve_for_ass().expect("libass FFmpeg");
        let cases: &[(u32, u32, &str, (u32, u32))] = &[
            (1920, 1080, "source", (1920, 1080)),
            (1920, 1080, "720p", (1280, 720)),
            (1920, 1080, "480p", (852, 480)),
            (3840, 2160, "1080p", (1920, 1080)),
            (2560, 1440, "1440p", (2560, 1440)),
            (1440, 1080, "1080p", (1440, 1080)),
            (1080, 1920, "1080p", (1080, 1920)),
            (1920, 816, "1080p", (1920, 816)),
        ];
        for (index, &(width, height, resolution, expected)) in cases.iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source.mp4");
            assert!(crate::process::background(&ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=black:size={width}x{height}:rate=1:duration=1"),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                ])
                .arg(&source)
                .status()
                .unwrap()
                .success());
            std::fs::write(
                source.with_extension("jsonl"),
                "{\"t\":0,\"c\":\"矩阵测试\",\"col\":16777215}\n",
            )
            .unwrap();
            let ctx = Ctx {
                id: format!("matrix-{index}"),
                session_id: format!("matrix-{index}"),
                cancelled: Arc::new(AtomicBool::new(false)),
                app: None,
                db: None,
                jobs: None,
                manual: None,
            };
            let mut cfg = PostConfig::default();
            cfg.burn.resolution = resolution.into();
            let outcome = run_burn(&source, &cfg, &ctx).await;
            assert_eq!(
                outcome.state, STATE_DONE,
                "{width}x{height} {resolution}: {:?}",
                outcome.error
            );
            let output = probe_burn_source(&outcome.path).await.unwrap();
            assert_eq!(
                (output.width, output.height),
                (Some(expected.0), Some(expected.1)),
                "{width}x{height} {resolution}"
            );
            assert!((output.sar.unwrap_or(1.0) - 1.0).abs() < 1e-6);
        }
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libass, libx264 and ffprobe"]
    async fn burn_normalizes_anamorphic_sar_to_square_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg::resolve_for_ass().expect("libass FFmpeg");
        let source = dir.path().join("anamorphic.mp4");
        assert!(crate::process::background(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=black:size=1920x1080:rate=1:duration=1",
                "-vf",
                "scale=1440:1080,setsar=4/3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success());
        std::fs::write(
            source.with_extension("jsonl"),
            "{\"t\":0,\"c\":\"SAR 测试\",\"col\":16777215}\n",
        )
        .unwrap();
        let input = probe_burn_source(&source).await.unwrap();
        assert_eq!((input.width, input.height), (Some(1920), Some(1080)));
        assert!((input.sar.unwrap() - 4.0 / 3.0).abs() < 1e-6);
        let ctx = Ctx {
            id: "synthetic-sar".into(),
            session_id: "synthetic-sar".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            app: None,
            db: None,
            jobs: None,
            manual: None,
        };
        let mut cfg = PostConfig::default();
        cfg.burn.resolution = "1080p".into();
        let outcome = run_burn(&source, &cfg, &ctx).await;
        assert_eq!(outcome.state, STATE_DONE, "{:?}", outcome.error);
        let output = probe_burn_source(&outcome.path).await.unwrap();
        assert_eq!((output.width, output.height), (Some(1920), Some(1080)));
        assert!((output.sar.unwrap() - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libass, libx264 and ffprobe"]
    async fn burn_portrait_keeps_display_size_and_subtitle_canvas() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = ffmpeg::resolve_for_ass().expect("libass FFmpeg");
        let landscape = dir.path().join("landscape.mp4");
        assert!(crate::process::background(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=black:size=1920x1080:rate=1:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .arg(&landscape)
            .status()
            .unwrap()
            .success());
        let display_rotation = supports_display_rotation(&ffmpeg);
        let phone = dir.path().join("phone.mp4");
        let mut command = crate::process::background(&ffmpeg);
        command.args(["-v", "error"]);
        if display_rotation {
            command.args(["-display_rotation:v:0", "90", "-i"]);
        } else {
            command.args(["-i"]);
        }
        command.arg(&landscape).args(["-c", "copy"]);
        if !display_rotation {
            command.args(["-metadata:s:v:0", "rotate=90"]);
        }
        assert!(command.arg(&phone).status().unwrap().success());
        std::fs::write(
            phone.with_extension("jsonl"),
            "{\"t\":0,\"c\":\"竖屏测试\",\"col\":16777215}\n",
        )
        .unwrap();
        let input = probe_burn_source(&phone).await.unwrap();
        assert_eq!((input.width, input.height), (Some(1080), Some(1920)));
        let ctx = Ctx {
            id: "synthetic-portrait".into(),
            session_id: "synthetic-portrait".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            app: None,
            db: None,
            jobs: None,
            manual: None,
        };
        let mut cfg = PostConfig::default();
        cfg.burn.resolution = "1080p".into();
        let outcome = run_burn(&phone, &cfg, &ctx).await;
        assert_eq!(outcome.state, STATE_DONE, "{:?}", outcome.error);
        let output = probe_burn_source(&outcome.path).await.unwrap();
        assert_eq!((output.width, output.height), (Some(1080), Some(1920)));
        assert!((output.sar.unwrap() - 1.0).abs() < 1e-6);
        assert!(
            output.rotation.unwrap_or(0.0).rem_euclid(360.0) == 0.0,
            "输出不能残留 rotation：{:?}",
            output.rotation
        );
    }

    #[test]
    fn burn_options_sanitize_and_filters_follow_resolution() {
        let invalid = BurnOptions {
            resolution: "8k".into(),
            crf: 99,
            preset: "ultra".into(),
            audio: "flac".into(),
        };
        assert_eq!(
            invalid.sanitized(),
            BurnOptions {
                crf: 28,
                ..BurnOptions::default()
            }
        );
        assert_eq!(
            burn_output_size("source", Some(1920), Some(1080)),
            Some((1920, 1080))
        );
        assert_eq!(
            burn_video_filter(1920, 1080, "a.ass"),
            "scale=1920:1080,setsar=1,ass=a.ass"
        );
        assert_eq!(
            burn_output_size("2160p", Some(3840), Some(2160)),
            Some((3840, 2160))
        );
        assert_eq!(
            burn_output_size("1440p", Some(3840), Some(2160)),
            Some((2560, 1440))
        );
        assert_eq!(
            burn_output_size("1080p", Some(3840), Some(2160)),
            Some((1920, 1080))
        );
        assert_eq!(
            burn_output_size("720p", Some(3840), Some(2160)),
            Some((1280, 720))
        );
        assert_eq!(
            burn_output_size("480p", Some(1920), Some(1080)),
            Some((852, 480))
        );
        // 1080×1920 竖屏选 1080p：目标框交换，且不放大。
        assert_eq!(
            burn_output_size("1080p", Some(1080), Some(1920)),
            Some((1080, 1920))
        );
        assert_eq!(
            burn_output_size("1080p", Some(720), Some(1280)),
            Some((720, 1280))
        );
        // 奇数尺寸必须落成偶数，否则 yuv420p 编码失败。
        assert_eq!(
            burn_output_size("source", Some(1919), Some(1079)),
            Some((1918, 1078))
        );
        // 4K 跟随源不能被当成 1080p 的 1× 超时。
        assert_eq!(
            burn_estimated_ms_for(1_000, "medium", "source", Some(3840), Some(2160)),
            18_000
        );
        assert_eq!(
            burn_estimated_ms_for(1_000, "medium", "source", Some(1080), Some(1920)),
            6_000
        );
        assert_eq!(
            burn_estimated_ms_for(1_000, "medium", "1080p", Some(3840), Some(2160)),
            6_000
        );
        assert_eq!(burn_estimated_ms(1_000, "slow", "1080p"), 10_000);
        assert_eq!(burn_estimated_ms(1_000, "veryfast", "1080p"), 3_000);
        assert_eq!(burn_estimated_ms(1_000, "medium", "480p"), 1_800);
        assert_eq!(burn_estimated_ms(1_000, "medium", "2160p"), 18_000);
        assert_eq!(burn_timeout_secs(10_000, "veryfast", "1080p"), 600);
        assert_eq!(burn_timeout_secs(10 * 3600 * 1000, "slow", "1080p"), 86_400);
    }

    #[test]
    fn burn_audio_options_map_to_expected_args() {
        let mut args = Vec::new();
        burn_audio_args(
            &BurnOptions {
                audio: "aac128".into(),
                ..BurnOptions::default()
            },
            &mut args,
        );
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(text, ["-c:a", "aac", "-b:a", "128k"]);

        let mut copy = Vec::new();
        burn_audio_args(
            &BurnOptions {
                audio: "copy".into(),
                ..BurnOptions::default()
            },
            &mut copy,
        );
        assert_eq!(
            copy.iter()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            ["-c:a", "copy"]
        );

        let mut none = Vec::new();
        burn_audio_args(
            &BurnOptions {
                audio: "none".into(),
                ..BurnOptions::default()
            },
            &mut none,
        );
        assert!(none.is_empty());
    }

    #[test]
    fn burn_task_kind_is_distinct_from_remux() {
        assert_eq!(task_kind("manual:burn:session-1"), "burn");
        assert_eq!(task_kind("manual:session-1"), "remux");
        assert_eq!(task_kind("auto:session-1"), "post");
        assert_eq!(task_kind("merge:session-1"), "merge");
    }

    #[test]
    fn task_identity_uses_manual_action_and_mode_without_group_inference() {
        let source = PostConfig::default();
        let convert = PostConfig {
            mode: settings::POST_MODE_CONVERT.into(),
            ..PostConfig::default()
        };
        let custom = PostConfig {
            mode: settings::POST_MODE_CUSTOM.into(),
            ..PostConfig::default()
        };
        let burn = PostConfig {
            mode: settings::POST_MODE_BURN.into(),
            ..PostConfig::default()
        };
        // 自动后处理（含录制收尾）按真实模式传 detail；即使 session_id 恰为模式名也不能误判。
        assert_eq!(
            task_identity("auto:sess:0", "sess", &custom, None),
            ("post", "custom".to_string())
        );
        assert_eq!(
            task_identity("auto:sess:0", "custom", &convert, None),
            ("post", "convert".to_string())
        );
        assert_eq!(
            task_identity("auto:sess:recover", "source", &source, None),
            ("post", "source".to_string())
        );
        assert_eq!(
            task_identity("merge:room", "custom", &source, None),
            ("merge", "custom".to_string())
        );
        assert_eq!(
            task_identity("manual:sess", "custom", &convert, None),
            ("remux", "custom".to_string())
        );
        assert_eq!(
            task_identity(
                "manual:sess:uuid",
                "sess",
                &convert,
                Some(ManualPost::Remux)
            ),
            ("remux", "convert".to_string())
        );
        assert_eq!(
            task_identity(
                "manual:sess:retry:uuid",
                "sess",
                &convert,
                Some(ManualPost::Retry)
            ),
            ("remux", "convert".to_string())
        );
        assert_eq!(
            task_identity(
                "manual:sess:retry:uuid",
                "sess",
                &custom,
                Some(ManualPost::Retry)
            ),
            ("post", "custom".to_string())
        );
        assert_eq!(
            task_identity(
                "manual:sess:retry:uuid",
                "sess",
                &source,
                Some(ManualPost::Retry)
            ),
            ("post", "source".to_string())
        );
        let burn_identity = task_identity(
            "manual:burn:sess:uuid",
            "sess",
            &burn,
            Some(ManualPost::Retry),
        );
        assert_eq!(burn_identity.0, "burn");
        assert_eq!(burn_identity.1, burn.burn.sanitized().summary());
    }

    #[test]
    fn progress_and_error_messages_hide_raw_ffmpeg_prefix_for_all_task_kinds() {
        // 非 burn 任务也必须本地化进度文案，不再原样透传。
        assert_eq!(
            localized_progress_message_for("源文件不存在", false),
            "源文件不存在"
        );
        assert_eq!(
            localized_progress_message_for("源文件不存在", true),
            "Source file not found."
        );
        // 写入任务中心/历史的错误统一走 localized_message，中文下不露英文前缀。
        let err = crate::error::AppError::Ffmpeg("启动 ffmpeg 失败：权限不足".into());
        assert_eq!(
            err.localized_message_for(false),
            "启动 ffmpeg 失败：权限不足"
        );
        assert!(!err.localized_message_for(false).contains("ffmpeg failed:"));
        assert!(!err.localized_message_for(true).contains("ffmpeg failed:"));
    }

    #[test]
    fn stale_derived_file_from_previous_recording_is_skipped() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("live.flv");
        let stale = dir.join("live.mp4");
        std::fs::write(&src, b"new recording").unwrap();
        std::fs::write(&stale, b"previous recording").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let target =
            next_available_output(&src, &mut output_candidates(src.with_extension("mp4"))).unwrap();
        assert_eq!(target, dir.join("live.1.mp4"));
        assert!(!target.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_advances_past_dangling_symlink() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let target = root.join("result.mp4");
        let temp = root.join("encoded");
        std::fs::write(&temp, b"encoded").unwrap();
        #[cfg(windows)]
        if let Err(e) = std::os::windows::fs::symlink_file(root.join("missing"), &target) {
            if e.raw_os_error() == Some(1314) {
                std::fs::remove_dir_all(&root).unwrap();
                return;
            }
            panic!("{e}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("missing"), &target).unwrap();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            commit_output(&target.with_extension("flv"), &temp, &target),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out, root.join("result.1.mp4"));
        assert!(target.is_symlink());
        assert_eq!(std::fs::read(out).unwrap(), b"encoded");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn custom_output_and_recording_respect_a_foreign_track_or_custom_container() {
        let dir = tempfile::tempdir().unwrap();
        let source = crate::filename::reserve_unique_path(&dir.path().join("room.ts")).unwrap();
        let other = dir.path().join("room.1.flv");
        let foreign_track = dir.path().join("room.2.jsonl");
        let custom = dir.path().join("room.3.nut");
        for path in [&other, &foreign_track, &custom] {
            std::fs::write(path, b"another session").unwrap();
        }
        let temp = dir.path().join("encoded.ts");
        std::fs::write(&temp, b"our session").unwrap();
        let output = commit_output(&source, &temp, &source).await.unwrap();
        assert_eq!(output, dir.path().join("room.4.ts"));
        let next = crate::filename::reserve_unique_path(&custom.with_extension("flv")).unwrap();
        assert_eq!(next, dir.path().join("room.3 (2).flv"));
        for path in [&other, &foreign_track, &custom] {
            assert_eq!(std::fs::read(path).unwrap(), b"another session");
        }
    }

    #[tokio::test]
    async fn commit_output_does_not_overwrite_a_file_created_during_encoding() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let temp = dir.join(".live.post-1234.mp4");
        let target = dir.join("live.mp4");
        std::fs::write(&temp, b"our output").unwrap();
        std::fs::write(&target, b"someone else").unwrap();

        let committed = commit_output(&target.with_extension("flv"), &temp, &target)
            .await
            .expect("提交应成功");

        assert_eq!(committed, dir.join("live.1.mp4"));
        assert_eq!(std::fs::read(&target).unwrap(), b"someone else");
        assert_eq!(std::fs::read(&committed).unwrap(), b"our output");
        assert!(!temp.exists(), "临时文件应被清理");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_reasons_are_mapped_for_users() {
        let cases = [
            ("No space left on device", "磁盘空间不足"),
            ("Unknown encoder 'libx265'", "编码器不可用"),
            ("moov atom not found", "输入容器或编码无法识别"),
            (
                "Error opening input: No such file or directory",
                "输入文件无法打开",
            ),
            ("Permission denied", "没有写入权限"),
            (
                "At least one output file must be specified",
                "没有生成输出文件",
            ),
            ("Output file is empty", "没有生成有效的音视频流"),
            ("something odd", "ffmpeg 执行失败"),
        ];
        for (stderr, expected) in cases {
            let message = explain_failure("转封装", stderr, Some(2));
            assert!(
                message.contains(expected),
                "{stderr} 应映射为 {expected}，实际 {message}"
            );
            assert!(message.contains("退出码 2"));
        }
    }

    #[tokio::test]
    async fn retention_skips_a_manual_retry_waiting_for_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("retry.flv");
        std::fs::write(&source, b"original bytes").unwrap();
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('retry-room','bilibili','1','https://live.bilibili.com/1','test','test',0,0);
             INSERT INTO record_session(id,room_id,started_at,status,file_path,file_size,post_state)
             VALUES ('queued-retry','retry-room',1,'finished','{}',14,'failed');",
             source.display().to_string().replace('\'', "''")
        )).unwrap();
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .unwrap();
        let held = manual_slots().acquire().await.unwrap();
        let worker_source = source.clone();
        let task = tokio::spawn(async move {
            run(
                "manual:queued-retry:retry",
                "queued-retry",
                &worker_source,
                &PostConfig::default(),
                None,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !session_active("queued-retry") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 0);
        assert_eq!(std::fs::read(&source).unwrap(), b"original bytes");
        assert!(db.get_session("queued-retry").unwrap().is_some());
        assert_eq!(cancel_session("queued-retry"), 1);
        drop(held);
        assert_eq!(task.await.unwrap().state, STATE_CANCELLED);
        assert_eq!(crate::retention::enforce_from_settings(&db).deleted, 1);
    }
    #[test]
    fn cancel_split_task_matches_both_job_and_capture_without_cancelling_next_clip() {
        let session = "split-cancel-task";
        let _scope = begin_session(session);
        let current = "auto:split-cancel-task:1";
        let flag = Arc::new(AtomicBool::new(false));
        tasks().lock().unwrap().insert(
            current.into(),
            TaskSlot {
                session_id: session.into(),
                cancelled: flag.clone(),
            },
        );
        assert_eq!(
            crate::commands::post_cancel(session.into(), Some("auto:split-cancel-task:0".into())),
            0
        );
        assert_eq!(cancel_task("other-session", current), 0);
        assert!(!flag.load(Ordering::SeqCst));
        assert_eq!(
            crate::commands::post_cancel(session.into(), Some(current.into())),
            1
        );
        assert!(flag.load(Ordering::SeqCst));
        assert!(!sessions().lock().unwrap()[session].load(Ordering::SeqCst));
        tasks().lock().unwrap().remove(current);
        assert_eq!(cancel_task(session, current), 0);
    }

    #[test]
    fn cancel_session_flags_only_its_own_tasks() {
        let mine = Arc::new(AtomicBool::new(false));
        let other = Arc::new(AtomicBool::new(false));
        {
            let mut guard = tasks().lock().unwrap();
            guard.insert(
                "test:cancel:mine".into(),
                TaskSlot {
                    session_id: "session-mine".into(),
                    cancelled: mine.clone(),
                },
            );
            guard.insert(
                "test:cancel:other".into(),
                TaskSlot {
                    session_id: "session-other".into(),
                    cancelled: other.clone(),
                },
            );
        }
        assert_eq!(cancel_session("session-mine"), 1);
        assert!(mine.load(Ordering::SeqCst));
        assert!(!other.load(Ordering::SeqCst));
        {
            let mut guard = tasks().lock().unwrap();
            guard.remove("test:cancel:mine");
            guard.remove("test:cancel:other");
        }
    }

    #[test]
    fn begin_shutdown_cancels_active_slot_before_drain() {
        const CHILD_ENV: &str = "OMNIREC_BEGIN_SHUTDOWN_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // 退出标志是进程级 OnceLock；放到子测试进程里验证，避免污染并行测试。
            let status = crate::process::background(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "post::tests::begin_shutdown_cancels_active_slot_before_drain",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .status()
                .expect("启动 begin_shutdown 子测试进程");
            assert!(status.success(), "begin_shutdown 子测试进程失败");
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut guard = tasks().lock().expect("后处理任务表被污染");
            guard.insert(
                "test:begin-shutdown".into(),
                TaskSlot {
                    session_id: "session-begin-shutdown".into(),
                    cancelled: cancelled.clone(),
                },
            );
        }
        let count = begin_shutdown();
        assert!(count >= 1, "begin_shutdown 必须立即取消活跃后处理槽位");
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(shutting_down().load(Ordering::SeqCst));
        assert!(crate::process::probes_stopped());
        tasks()
            .lock()
            .expect("后处理任务表被污染")
            .remove("test:begin-shutdown");
    }

    #[tokio::test]
    async fn session_cancel_stops_tasks_created_after_the_request() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("live.flv");
        std::fs::write(&src, b"not-a-real-video").unwrap();

        let guard = begin_session("session-scope");
        assert_eq!(
            cancel_session("session-scope"),
            1,
            "收尾期间没有任务也应受理取消"
        );
        let outcome = run(
            "auto:session-scope:0",
            "session-scope",
            &src,
            &PostConfig::default(),
            None,
        )
        .await;
        assert_eq!(outcome.state, STATE_CANCELLED);
        assert_eq!(outcome.path, src);
        assert!(outcome.size > 0, "取消不应删掉源封装");
        drop(guard);
        assert!(
            !sessions().lock().unwrap().contains_key("session-scope"),
            "收尾结束后会话级取消标志必须清理"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_ext_is_sanitized() {
        assert_eq!(settings::sanitize_output_ext(".MP4"), "mp4");
        assert_eq!(settings::sanitize_output_ext("m kv"), "mkv");
        assert_eq!(settings::sanitize_output_ext(""), "mp4");
        for ext in ["JSONL", ".ass", "json", ".PID"] {
            assert_eq!(settings::sanitize_output_ext(ext), "mp4");
        }
        for ext in ["nut", "mov", "m4a", "mka", "webm"] {
            assert_eq!(settings::sanitize_output_ext(ext), ext);
        }
        for ext in [
            "omnirec-ts",
            "split-src",
            "split.json",
            "danmaku.profile.json",
            "ffmpeg.pid",
        ] {
            assert_ne!(settings::sanitize_output_ext(ext), ext);
        }
    }

    async fn make_test_flv(path: &Path) {
        let status = Command::new(ffmpeg::binary())
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-f",
                "flv",
            ])
            .arg(path)
            .status()
            .await
            .unwrap();
        assert!(status.success(), "生成测试片失败");
    }

    /// 真跑 ffmpeg 的后处理冒烟：source 校验、convert 转封装、custom 模板都要产出可读文件。
    #[tokio::test]
    #[ignore = "需要本机 ffmpeg"]
    async fn real_ffmpeg_source_convert_and_custom_are_playable() {
        let dir = std::env::temp_dir().join(format!("omnirec-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("live.flv");
        make_test_flv(&src).await;

        let source = run("test:source", "s1", &src, &PostConfig::default(), None).await;
        assert_eq!(source.state, STATE_DONE, "{:?}", source.error);
        assert_eq!(source.path, src);

        let convert = run(
            "test:convert",
            "s1",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CONVERT.into(),
                convert_format: "mp4".into(),
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(convert.state, STATE_DONE, "{:?}", convert.error);
        assert_eq!(convert.path, dir.join("live.mp4"));
        assert!(convert.size > 0);

        let custom = run(
            "test:custom",
            "s1",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CUSTOM.into(),
                custom_command: "-i {input} -map 0 -c copy {output}".into(),
                custom_output_ext: "mkv".into(),
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(custom.state, STATE_DONE, "{:?}", custom.error);
        assert_eq!(custom.path, dir.join("live.mkv"));
        assert!(custom.size > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "需要本机 ffmpeg：真实编码器与超时行为"]
    async fn real_custom_transcode_handles_awkward_paths_and_failures() {
        let dir = std::env::temp_dir().join(format!(
            "omnirec post 验收 空格 🎬 {}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("直播 源 🎥.flv");
        make_test_flv(&src).await;

        // 转码型 custom：不是 -c copy，路径里同时有空格、中文和 emoji。
        let transcode = run(
            "test:custom:transcode",
            "awkward",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CUSTOM.into(),
                custom_command: "-hide_banner -nostdin -y -i {input} -map 0 -c:v libx264 -preset ultrafast -crf 35 -pix_fmt yuv420p -c:a aac -b:a 64k {output}".into(),
                custom_output_ext: "mp4".into(),
                custom_timeout_sec: 120,
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(transcode.state, STATE_DONE, "{:?}", transcode.error);
        assert!(transcode.path.is_file());
        assert!(transcode.size > 0);
        assert!(src.is_file(), "custom 模式永远保留源封装");

        // 只给输入、不给输出：必须映射成“没有生成输出文件”，而不是泛泛的 ffmpeg 失败。
        let no_output = run(
            "test:custom:no-output",
            "awkward",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CUSTOM.into(),
                custom_command: "-hide_banner -nostdin -y -i {input}".into(),
                custom_output_ext: "mkv".into(),
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(no_output.state, STATE_FAILED);
        assert!(
            no_output
                .error
                .as_deref()
                .unwrap_or("")
                .contains("没有生成输出文件"),
            "{:?}",
            no_output.error
        );

        // 不存在的编码器：映射成“编码器不可用”。
        let bad_encoder = run(
            "test:custom:bad-encoder",
            "awkward",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CUSTOM.into(),
                custom_command:
                    "-hide_banner -nostdin -y -i {input} -c:v omnirec_no_such_encoder {output}"
                        .into(),
                custom_output_ext: "mov".into(),
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(bad_encoder.state, STATE_FAILED);
        assert!(
            bad_encoder
                .error
                .as_deref()
                .unwrap_or("")
                .contains("编码器不可用"),
            "{:?}",
            bad_encoder.error
        );

        // 循环输入 + 10 秒超时：验证到点杀 ffmpeg 并删半成品临时文件。
        let started = Instant::now();
        let timeout = run(
            "test:custom:timeout",
            "awkward",
            &src,
            &PostConfig {
                mode: settings::POST_MODE_CUSTOM.into(),
                custom_command: "-hide_banner -nostdin -y -re -stream_loop -1 -i {input} -t 30 -c:v libx264 -preset ultrafast -c:a aac {output}".into(),
                custom_output_ext: "ts".into(),
                custom_timeout_sec: settings::POST_CUSTOM_TIMEOUT_MIN,
                ..PostConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(timeout.state, STATE_FAILED);
        assert!(
            timeout.error.as_deref().unwrap_or("").contains("超时"),
            "{:?}",
            timeout.error
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        assert!(
            !std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .any(|entry| entry.file_name().to_string_lossy().contains(".post-")),
            "失败/超时后不能留下临时文件"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_burn_failure_survives_exit_cancellation() {
        let mut outcome = PostOutcome::source_only(
            Path::new("/tmp/source.flv"),
            STATE_FAILED,
            Some("成品已保存，重启可补登记".into()),
        );
        outcome.published = true;
        let outcome = settle_outcome(outcome, true);
        assert_eq!(outcome.state, STATE_FAILED);
        assert!(outcome
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("补登记"));

        let plain = PostOutcome::source_only(
            Path::new("/tmp/source.flv"),
            STATE_FAILED,
            Some("ffmpeg 失败".into()),
        );
        let plain = settle_outcome(plain, true);
        assert_eq!(plain.state, STATE_CANCELLED);
    }

    #[test]
    fn probe_rotation_accepts_float_side_data_and_rotate_tags() {
        let float_side = serde_json::json!({
            "side_data_list": [{ "rotation": -90.0 }]
        });
        assert_eq!(probe_rotation(&float_side), Some(-90.0));
        let int_side = serde_json::json!({
            "side_data_list": [{ "rotation": "-90.0" }]
        });
        assert_eq!(probe_rotation(&int_side), Some(-90.0));
        let tag = serde_json::json!({ "tags": { "rotate": "90.000000" } });
        assert_eq!(probe_rotation(&tag), Some(90.0));
        let info = BurnSourceInfo {
            has_video: true,
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        };
        assert_eq!(info.display_size(), Some((1920, 1080)));
        assert_eq!(
            BurnSourceInfo {
                has_video: false,
                ..info.clone()
            }
            .display_size(),
            None
        );
        assert_eq!(
            BurnSourceInfo {
                width: Some(0),
                ..info
            }
            .display_size(),
            None
        );
        let numeric_duration = burn_source_info_from_ffprobe(&serde_json::json!({
            "format": { "duration": 12.5 },
            "streams": [{ "codec_type": "video", "width": 1280, "height": 720 }]
        }));
        assert_eq!(numeric_duration.duration_ms, 12_500);
        assert_eq!(numeric_duration.display_size(), Some((1280, 720)));
        let none = serde_json::json!({});
        assert_eq!(probe_rotation(&none), None);

        // P2-08 / P3-04: 0x0 视频流不能钳位成 1x1 绕过校验；非整旋转角与 NaN/inf SAR 正确处理。
        let zero_stream = serde_json::json!({
            "streams": [{ "codec_type": "video", "width": 0, "height": 0 }]
        });
        let zero_info = burn_source_info_from_ffprobe(&zero_stream);
        assert!(zero_info.has_video);
        assert_eq!((zero_info.width, zero_info.height), (None, None));
        assert_eq!(
            burn_output_size("source", zero_info.width, zero_info.height),
            None
        );

        let approx_rot = serde_json::json!({
            "streams": [{
                "codec_type": "video",
                "width": 1920,
                "height": 1080,
                "sample_aspect_ratio": "NaN:1",
                "side_data_list": [{ "rotation": 89.9999 }]
            }]
        });
        let rot_info = burn_source_info_from_ffprobe(&approx_rot);
        assert_eq!((rot_info.width, rot_info.height), (Some(1080), Some(1920)));
        assert_eq!(rot_info.sar, Some(1.0));
    }

    #[test]
    fn ffmpeg_progress_metadata_is_not_kept_as_error() {
        assert!(is_progress_line("out_time_us=1200000"));
        assert!(is_progress_line("progress=continue"));
        assert!(is_progress_line("speed=1.25x"));
        assert!(!is_progress_line(
            "[libx264 @ 0x1] Error while opening encoder"
        ));
    }

    #[test]
    fn convert_timeout_is_independent_of_custom_timeout_and_scales_with_size() {
        assert_eq!(convert_timeout_secs(0), DEFAULT_TIMEOUT_SEC);
        assert_eq!(
            convert_timeout_secs(1024 * 1024 * 1024),
            DEFAULT_TIMEOUT_SEC
        );
        // 10 GiB 文件动态放宽到 1024 秒，不受 post_custom_timeout_sec=10 影响。
        assert_eq!(convert_timeout_secs(10 * 1024 * 1024 * 1024), 1024);
        assert_eq!(
            convert_timeout_secs(u64::MAX),
            settings::POST_CUSTOM_TIMEOUT_MAX
        );
    }

    #[test]
    fn parse_command_preserves_windows_paths_and_filter_escapes() {
        // 单引号内保留全部字面反斜杠。
        let single = parse_command(
            r#"-i '{input}' -vf 'drawtext=fontfile=C\:\Windows\Fonts\a.ttf:text=1\:2' '{output}'"#,
        )
        .unwrap();
        assert_eq!(
            single[3],
            r#"drawtext=fontfile=C\:\Windows\Fonts\a.ttf:text=1\:2"#
        );

        // 双引号内仅转义 \" 与 \\，普通 \x（如 Windows 路径与滤镜冒号）原样保留。
        let double = parse_command(
            r#"-i "C:\Users\name\live.flv" -vf "drawtext=text='1\:2'" -metadata title="a \"b\" \\c" "{output}""#,
        )
        .unwrap();
        assert_eq!(double[1], r#"C:\Users\name\live.flv"#);
        assert_eq!(double[3], r#"drawtext=text='1\:2'"#);
        assert_eq!(double[5], r#"title=a "b" \c"#);
    }
    #[test]
    fn startup_cleanup_cutoff_skips_runtime_temp_files_and_merge_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let room = media.join("room");
        std::fs::create_dir_all(&room).unwrap();
        let old_post = room.join(".old.post-deadbeef.mp4");
        let old_burn = room.join(".omnirec-burn-old.ass");
        let old_merge = room.join(".omnirec-merge-old");
        std::fs::write(&old_post, b"old").unwrap();
        std::fs::write(&old_burn, b"old").unwrap();
        std::fs::create_dir_all(&old_merge).unwrap();
        std::fs::write(old_merge.join("out.mp4"), b"old").unwrap();
        // 等目录 mtime 严格早于 cutoff，再创建模拟当前进程运行期的新产物。
        std::thread::sleep(std::time::Duration::from_millis(30));
        let cutoff = std::time::SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let new_post = room.join(".new.post-cafebabe.mp4");
        let new_burn = room.join(".omnirec-burn-new.ass");
        let new_merge = room.join(".omnirec-merge-new");
        std::fs::write(&new_post, b"new").unwrap();
        std::fs::write(&new_burn, b"new").unwrap();
        std::fs::create_dir_all(&new_merge).unwrap();
        std::fs::write(new_merge.join("out.mp4"), b"new").unwrap();

        cleanup_orphan_temp_files_with_pending_dir(
            std::slice::from_ref(&media),
            None,
            Some(cutoff),
        );

        assert!(!old_post.exists(), "启动前遗留 .post-* 应清理");
        assert!(!old_burn.exists(), "启动前遗留烧录 ASS 应清理");
        assert!(!old_merge.exists(), "启动前遗留孤立合并目录应清理");
        assert!(
            new_post.exists(),
            "修改时间不早于 cutoff 的 .post-* 必须保留"
        );
        assert!(
            new_burn.exists(),
            "修改时间不早于 cutoff 的烧录 ASS 必须保留"
        );
        assert!(
            new_merge.exists(),
            "修改时间不早于 cutoff 的合并目录必须保留"
        );
    }

    #[test]
    fn startup_cleanup_removes_only_orphan_hidden_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let nested = media.join("room");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join(".video.post-123.mp4"), b"temp").unwrap();
        std::fs::write(nested.join(".clip.post-abc"), b"temp").unwrap();
        std::fs::write(nested.join(".omnirec-burn-abc.ass"), b"temp").unwrap();
        let orphan_merge = nested.join(".omnirec-merge-xyz");
        std::fs::create_dir_all(&orphan_merge).unwrap();
        std::fs::write(orphan_merge.join("out.mp4"), b"partial").unwrap();
        std::fs::write(nested.join("keep.mp4"), b"user video").unwrap();
        std::fs::write(nested.join(".hidden-user.txt"), b"user hidden").unwrap();
        // 被有效登记单引用的工作目录不能删。
        let referenced_id = uuid::Uuid::new_v4().to_string();
        let referenced = nested.join(format!(".omnirec-merge-{referenced_id}"));
        std::fs::create_dir_all(&referenced).unwrap();
        std::fs::write(referenced.join("out.mp4"), b"staged").unwrap();
        let pending = dir.path().join("pending-merges");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::write(
            pending.join("receipt.json"),
            serde_json::json!({"work": referenced_id}).to_string(),
        )
        .unwrap();

        cleanup_orphan_temp_files_with_pending_dir(
            std::slice::from_ref(&media),
            Some(&pending),
            None,
        );

        assert!(!nested.join(".video.post-123.mp4").exists());
        assert!(!nested.join(".clip.post-abc").exists());
        assert!(!nested.join(".omnirec-burn-abc.ass").exists());
        assert!(!orphan_merge.exists());
        assert!(
            referenced.join("out.mp4").exists(),
            "登记单引用的合并暂存必须保留"
        );
        assert_eq!(
            std::fs::read(nested.join("keep.mp4")).unwrap(),
            b"user video"
        );
        assert_eq!(
            std::fs::read(nested.join(".hidden-user.txt")).unwrap(),
            b"user hidden"
        );

        // 单参数入口也按孤立产物清理，不碰用户文件。
        cleanup_orphan_temp_files(&[referenced.parent().unwrap().to_path_buf()]);
        assert!(!referenced.exists());
        assert!(nested.join("keep.mp4").exists());
    }

    #[test]
    fn cancelled_or_failed_manual_remux_keeps_completed_session_state() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("done.flv");
        std::fs::write(&source, b"source bytes").unwrap();
        let db = crate::db::Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room(id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES('r','bilibili','1','https://live.bilibili.com/1','t','t',0,0);
             INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_path,file_size,source_path,post_mode,post_state)
             VALUES('s','r',1,2,'finished','{path}',4,'{path}','source','done');",
            path = source.display().to_string().replace('\'', "''")
        ))
        .unwrap();
        for (state, error) in [
            (STATE_CANCELLED, "后处理已取消"),
            (STATE_FAILED, "转封装失败"),
        ] {
            let outcome = PostOutcome::source_only(&source, state, Some(error.into()));
            sync_manual_session_state(&db, "s", &source, "convert", &outcome, true).unwrap();
            let session = db.get_session("s").unwrap().unwrap();
            assert_eq!(session.post_mode, "source");
            assert_eq!(session.post_state, "done");
            assert_eq!(session.file_path.as_deref(), source.to_str());
            assert_eq!(session.post_error, None);
        }
        // 未完成过的失败会话仍照旧记录失败，方便用户重试。
        db.exec_batch_for_test("UPDATE record_session SET post_state='failed' WHERE id='s';")
            .unwrap();
        let failed = PostOutcome::source_only(&source, STATE_FAILED, Some("转封装失败".into()));
        sync_manual_session_state(&db, "s", &source, "convert", &failed, false).unwrap();
        let session = db.get_session("s").unwrap().unwrap();
        assert_eq!(session.post_mode, "convert");
        assert_eq!(session.post_state, STATE_FAILED);
    }

    fn custom_noop_config() -> PostConfig {
        PostConfig {
            mode: settings::POST_MODE_CUSTOM.into(),
            custom_command: "   ".into(),
            ..PostConfig::default()
        }
    }

    #[tokio::test]
    async fn pending_title_marker_cancels_queued_auto_post_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("queued-old.flv");
        std::fs::write(&source, b"original old segment").unwrap();
        let marker = Arc::new(AtomicBool::new(false));
        let held = auto_slots().acquire().await.unwrap();
        let id = "auto:title-queued-guard:0";
        let worker_source = source.clone();
        let worker_marker = Arc::clone(&marker);
        let task = tokio::spawn(async move {
            run_with_pending_cancel(
                id,
                "title-queued-guard",
                &worker_source,
                &custom_noop_config(),
                None,
                Some(worker_marker),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !session_active("title-queued-guard") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("后处理应已进入排队");
        marker.store(true, Ordering::SeqCst);
        let outcome = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("排队取消不应等待名额")
            .unwrap();
        drop(held);
        assert_eq!(outcome.state, STATE_CANCELLED);
        assert_eq!(outcome.path, source);
        assert_eq!(std::fs::read(&source).unwrap(), b"original old segment");
        assert!(!tasks().lock().unwrap().contains_key(id));
        assert!(!session_active("title-queued-guard"));
    }

    #[tokio::test]
    async fn pending_title_marker_is_rechecked_after_slot_before_start() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("before-start.flv");
        std::fs::write(&source, b"sealed source").unwrap();
        let marker = Arc::new(AtomicBool::new(false));
        let id = "auto:title-before-start-guard:0";
        let gate = test_hooks::install(id, 0);
        let worker_source = source.clone();
        let worker_marker = Arc::clone(&marker);
        let task = tokio::spawn(async move {
            run_with_pending_cancel(
                id,
                "title-before-start-guard",
                &worker_source,
                &custom_noop_config(),
                None,
                Some(worker_marker),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .expect("后处理应取得名额到达开工前闸门");
        marker.store(true, Ordering::SeqCst);
        gate.release();
        let outcome = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("取得名额后应复核标记")
            .unwrap();
        assert_eq!(outcome.state, STATE_CANCELLED);
        assert_eq!(outcome.path, source);
        assert_eq!(std::fs::read(&source).unwrap(), b"sealed source");
        assert!(!session_active("title-before-start-guard"));
    }

    #[tokio::test]
    async fn pending_title_marker_does_not_cancel_already_executing_auto_post() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("running-old.flv");
        std::fs::write(&source, b"sealed source").unwrap();
        let marker = Arc::new(AtomicBool::new(false));
        let id = "auto:title-running-guard:0";
        let gate = test_hooks::install(id, 1);
        let worker_source = source.clone();
        let worker_marker = Arc::clone(&marker);
        let task = tokio::spawn(async move {
            run_with_pending_cancel(
                id,
                "title-running-guard",
                &worker_source,
                &custom_noop_config(),
                None,
                Some(worker_marker),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
            .await
            .expect("后处理应进入执行阶段闸门");
        marker.store(true, Ordering::SeqCst);
        gate.release();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("已在执行的后处理不能被排队标记打断")
            .unwrap();
        assert_ne!(outcome.state, STATE_CANCELLED);
        assert_ne!(outcome.error.as_deref(), Some("后处理已取消"));
        assert_eq!(outcome.path, source);
        assert_eq!(std::fs::read(&source).unwrap(), b"sealed source");
        assert!(!session_active("title-running-guard"));
    }
}
