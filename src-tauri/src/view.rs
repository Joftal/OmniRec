//! 观看端会话（M2）：每个槽位一条独立的「取流 → 转封装 → 本地 HTTP」管道。
//!
//! 关键约束（docs/19 §3.1）：
//! - 槽位之间不共享任何状态：关掉 A 的声音、切 B 的画质都不影响别人；
//! - 观看与录制是两条独立租约：本模块从不触碰 recorder；
//! - 每次（重）启动都用新的 session 目录，前端拿新 URL 重挂 hls，旧目录立刻删除。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omnirec_ipc::{RoomRecord, ViewSlotInfo};
use tauri::{AppHandle, Emitter};
use tokio::process::Child;

use crate::broker::StreamBroker;
use crate::danmaku::DanmakuHub;
use crate::error::AppError;
use crate::ffmpeg;
use crate::platform::{Codec, RoomRef, StreamCandidate, StreamFormat, StreamGroup};
use crate::process::{send_graceful, wait_exit};
use crate::stream::StreamServer;

pub const EVENT_VIEW_CHANGED: &str = "view://changed";
pub const MAX_SLOTS: u8 = 4;

/// 轮询子进程退出的间隔。
const POLL: Duration = Duration::from_millis(500);
/// 从拉起 ffmpeg 到出现第一个分片的上限。
const READY_TIMEOUT: Duration = Duration::from_secs(12);
const RETRY_BASE: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(8);
const MAX_RETRIES: u32 = 10;
/// 停止时等待 ffmpeg flush 的上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// 起播超时的统一错误文案（与子进程提前退出严格区分）。
const READY_TIMEOUT_MESSAGE: &str = "起播超时（12 秒内没有输出分片）";
/// ffmpeg.log 尾行排查上限：最多 20 行 / 2 KiB。
const FFMPEG_LOG_TAIL_LINES: usize = 20;
const FFMPEG_LOG_TAIL_BYTES: usize = 2 * 1024;
/// 临时目录删除失败后的有界后台重试次数与间隔（Windows 在途 HTTP 句柄释放需要一点时间）。
const CLEANUP_RETRIES: usize = 8;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(200);

struct SlotState {
    status: String,
    session_id: Option<String>,
    dir: Option<PathBuf>,
    child: Option<Child>,
    url: Option<String>,
    requested_qn: u32,
    actual_qn: u32,
    quality: Option<String>,
    line: Option<String>,
    /// 用户手选的线路；None 表示自动挑
    preferred_line: Option<String>,
    error: Option<String>,
    /// 重连倒计时的目标时刻（epoch 毫秒）；不在等待重连时为 None。
    retry_at: Option<i64>,
    /// 每次切画质/重试自增；监督循环据此判断该重启了。
    generation: u64,
    closed: bool,
    /// 监督循环是否还在跑；retry 用它判断要不要另起一个。
    alive: bool,
}

impl SlotState {
    fn new(qn: u32) -> Self {
        Self {
            status: "starting".into(),
            session_id: None,
            dir: None,
            child: None,
            url: None,
            requested_qn: qn,
            actual_qn: 0,
            quality: None,
            line: None,
            preferred_line: None,
            error: None,
            retry_at: None,
            generation: 0,
            closed: false,
            alive: false,
        }
    }

    fn claim_supervisor(&mut self) -> bool {
        if self.closed || self.alive {
            return false;
        }
        self.alive = true;
        true
    }

    /// 监督循环已退出且槽位未关闭时，重置为可重新拉起的状态。
    fn revive_dead_slot(&mut self) -> bool {
        if self.alive || self.closed {
            return false;
        }
        self.generation += 1;
        self.status = "starting".into();
        self.error = None;
        self.retry_at = None;
        true
    }

    fn publish_failure(&mut self, generation: u64, attempts: u32, message: &str) -> bool {
        if self.closed || self.generation != generation {
            return false;
        }
        self.error = Some(message.into());
        if attempts > MAX_RETRIES {
            self.status = "error".into();
            self.retry_at = None;
            self.alive = false;
        } else {
            self.status = "reconnecting".into();
            self.retry_at = Some(crate::clock::now_ms() + backoff(attempts).as_millis() as i64);
        }
        true
    }

    fn info(&self, slot: u8, room_id: &str) -> ViewSlotInfo {
        ViewSlotInfo {
            slot,
            room_id: room_id.to_string(),
            status: self.status.clone(),
            url: self.url.clone(),
            requested_qn: self.requested_qn,
            actual_qn: self.actual_qn,
            quality: self.quality.clone(),
            line: self.line.clone(),
            preferred_line: self.preferred_line.clone(),
            error: self.error.clone(),
            retry_at: self.retry_at,
        }
    }
}

/// `replace` 命中同房间时的状态迁移：活槽保持幂等，死槽复活并需要重新拉起监督器。
fn prepare_same_room_replace(state: &mut SlotState) -> bool {
    state.revive_dead_slot()
}

/// `set_line` 的状态迁移：`None` 表示同线路且保持幂等无需重启；
/// `Some(needs_spawn)` 表示参数已变更或死槽已复活，按需拉起监督器。
fn prepare_line_update(state: &mut SlotState, line: Option<String>) -> Option<bool> {
    if state.preferred_line == line {
        return state.revive_dead_slot().then_some(true);
    }
    state.preferred_line = line;
    state.generation += 1;
    state.status = "starting".into();
    state.error = None;
    Some(!state.alive)
}

struct Slot {
    room: RoomRecord,
    state: Mutex<SlotState>,
    changed: tokio::sync::Notify,
    cleanup: tokio::sync::Mutex<()>,
}

impl Slot {
    fn new(room: RoomRecord) -> Self {
        Self {
            state: Mutex::new(SlotState::new(room.view_qn)),
            changed: tokio::sync::Notify::new(),
            cleanup: tokio::sync::Mutex::new(()),
            room,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().expect("观看状态被污染")
    }

    fn info(&self, slot: u8) -> ViewSlotInfo {
        self.lock().info(slot, &self.room.id)
    }
}

/// 一条管道走完之后的结果，决定监督循环的下一步。
/// 槽位放弃重连时播报一次：前端据此弹系统通知（观看失败）。
fn notify_failure(app: &AppHandle, room: &RoomRecord, detail: &str) {
    let notice = omnirec_ipc::AppNotice {
        kind: "view_failed".into(),
        room_id: room.id.clone(),
        host_name: room.host_name.clone(),
        detail: Some(detail.to_string()),
        suppress: false,
    };
    tracing::warn!(room_id = %room.id, room = %room.host_name, detail, "观看失败，通知前端");
    if let Err(err) = app.emit(crate::recorder::EVENT_APP_NOTICE, notice) {
        tracing::warn!(room_id = %room.id, error = %err, "观看失败通知发送失败");
    }
}

enum Cycle {
    /// 用户关掉了槽位
    Closed,
    /// 画质/线路变了，立刻用新参数重启
    Restart,
    /// ffmpeg 自己退出了，需要重连
    Exited,
}

pub struct ViewManager {
    root: PathBuf,
    server: Arc<StreamServer>,
    slots: Mutex<HashMap<u8, Arc<Slot>>>,
    /// 已摘除槽位的后台收尾任务；退出时要等它们把 FFmpeg/缓存目录收干净。
    teardowns: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// 串行化 open：StrictMode 下同一个 effect 会跑两遍，并发 open 会占掉两个格子。
    closed: tokio::sync::Mutex<bool>,
    /// 弹幕扇出：槽位存在期间持有引用，关掉最后一个消费者才断 WS。
    danmaku: Arc<DanmakuHub>,
}

/// 有界重试删除：按 `attempts` 次、间隔 `delay` 调用 `attempt`，NotFound 视为已删净。
async fn retry_remove_dir<F, Fut>(
    dir: &Path,
    attempts: usize,
    delay: Duration,
    mut attempt: F,
) -> std::io::Result<()>
where
    F: FnMut(&Path) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    let mut last_error = None;
    for _ in 0..attempts {
        tokio::time::sleep(delay).await;
        match attempt(dir).await {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("没有执行目录清理重试")))
}

/// 立即尝试删除一次目录；成功返回。失败时在后台做有界重试，不阻塞切窗响应。
async fn cleanup_dir(dir: PathBuf, context: &'static str) {
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::debug!(
                context,
                dir = %dir.display(),
                error = %err,
                "删除临时目录失败，转后台有限重试"
            );
            tokio::spawn(async move {
                let target = dir.clone();
                let result =
                    retry_remove_dir(&target, CLEANUP_RETRIES, CLEANUP_RETRY_DELAY, |path| {
                        let path = path.to_path_buf();
                        async move { tokio::fs::remove_dir_all(path).await }
                    })
                    .await;
                if let Err(err) = result {
                    tracing::debug!(
                        context,
                        dir = %dir.display(),
                        error = %err,
                        "重试删除临时目录仍失败"
                    );
                }
            });
        }
    }
}

impl ViewManager {
    pub fn new(root: PathBuf, server: Arc<StreamServer>, danmaku: Arc<DanmakuHub>) -> Arc<Self> {
        Arc::new(Self {
            root,
            server,
            slots: Mutex::new(HashMap::new()),
            teardowns: Mutex::new(Vec::new()),
            closed: tokio::sync::Mutex::new(false),
            danmaku,
        })
    }

    pub fn snapshot(&self) -> Vec<ViewSlotInfo> {
        let slots = self.slots.lock().expect("观看槽位被污染");
        let mut list: Vec<(u8, ViewSlotInfo)> = slots
            .iter()
            .map(|(slot, handle)| (*slot, handle.info(*slot)))
            .collect();
        list.sort_by_key(|(slot, _)| *slot);
        list.into_iter().map(|(_, info)| info).collect()
    }

    /// 打开一个房间到空闲槽位；同一房间已开时只返回现有槽位，不重复建会话。
    pub async fn open(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        room: &RoomRecord,
    ) -> Result<ViewSlotInfo, AppError> {
        let _gate = self.admit_open().await?;
        if let Some((slot, handle)) = self.find_by_room(&room.id) {
            if handle.lock().alive {
                tracing::debug!(room_id = %room.id, slot, "观看已在运行，复用现有槽位");
                return Ok(handle.info(slot));
            }
            tracing::info!(room_id = %room.id, slot, "观看槽位已退出，重新拉起监督循环");
            // 上次失败的槽位：重新拉起，而不是再占一个格子。
            self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
            return Ok(handle.info(slot));
        }

        let (slot, handle) = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            let slot = (0..MAX_SLOTS)
                .find(|index| !slots.contains_key(index))
                .ok_or_else(|| {
                    tracing::warn!(room_id = %room.id, "观看被拒绝：槽位已满");
                    AppError::User("观看槽位已满（最多同时看 4 路）".into())
                })?;
            let handle = Arc::new(Slot::new(room.clone()));
            slots.insert(slot, handle.clone());
            (slot, handle)
        };

        // 先占住弹幕引用再起管道：这样弹幕能覆盖到第一帧，而不是等 ffmpeg 就绪。
        self.danmaku.retain(room);
        self.emit(app);
        tracing::info!(room_id = %room.id, room = %room.host_name, slot, "打开观看");
        self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
        Ok(handle.info(slot))
    }

    /// 原子替换某个槽位的房间：停旧起新只广播一次，不出现「关掉再打开」的中间态。
    pub async fn replace(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        room: &RoomRecord,
    ) -> Result<ViewSlotInfo, AppError> {
        if slot >= MAX_SLOTS {
            return Err(AppError::User(format!(
                "观看槽位超出范围（最多同时看 {MAX_SLOTS} 路）"
            )));
        }
        let _gate = self.admit_open().await?;
        // 同一房间已经在别的槽位：先摘掉旧的，避免一个房间起两条管道。
        if let Some((other, handle)) = self.find_by_room(&room.id) {
            if other != slot {
                self.detach(app, other, &handle);
            }
        }
        let old = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.remove(&slot)
        };
        if let Some(old) = old {
            if old.room.id == room.id {
                self.slots
                    .lock()
                    .expect("观看槽位被污染")
                    .insert(slot, old.clone());
                let needs_spawn = {
                    let mut state = old.lock();
                    if !prepare_same_room_replace(&mut state) {
                        tracing::debug!(room_id = %room.id, slot, "观看替换目标与当前一致，保持原槽位");
                        return Ok(state.info(slot, &old.room.id));
                    }
                    old.changed.notify_one();
                    tracing::info!(room_id = %room.id, slot, "观看槽位已退出，替换时重新拉起监督循环");
                    true
                };
                self.emit(app);
                if needs_spawn {
                    self.restart_supervisor(app, broker, slot, old.clone(), room.clone());
                }
                return Ok(old.info(slot));
            }
            tracing::info!(room_id = %old.room.id, slot, "观看替换：摘掉旧房间");
            self.detach(app, slot, &old);
        }

        let handle = Arc::new(Slot::new(room.clone()));
        self.slots
            .lock()
            .expect("观看槽位被污染")
            .insert(slot, handle.clone());
        self.danmaku.retain(room);
        self.emit(app);
        tracing::info!(room_id = %room.id, room = %room.host_name, slot, "替换观看槽位");
        self.restart_supervisor(app, broker, slot, handle.clone(), room.clone());
        Ok(handle.info(slot))
    }

    /// 停掉一个槽位：从表里摘除、释放弹幕、通知监督循环退出，收尾放到后台。
    fn detach(
        self: &Arc<Self>,
        _app: &AppHandle,
        slot: u8,
        handle: &Arc<Slot>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        tracing::debug!(room_id = %handle.room.id, slot, "摘除观看槽位并排后台收尾");
        self.slots.lock().expect("观看槽位被污染").remove(&slot);
        self.danmaku.release(&handle.room.id);
        {
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        let manager = self.clone();
        let handle = handle.clone();
        let (done, completion) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            manager.teardown(&handle).await;
            let _ = done.send(());
        });
        let mut tasks = self.teardowns.lock().expect("观看收尾任务表被污染");
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
        completion
    }

    pub async fn close(self: &Arc<Self>, app: &AppHandle, slot: u8) -> Result<(), AppError> {
        let _gate = self.closed.lock().await;
        let handle = self.slots.lock().expect("观看槽位被污染").remove(&slot);
        if let Some(handle) = handle {
            let completion = self.detach(app, slot, &handle);
            self.emit(app);
            drop(_gate);
            completion
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    /// 切换某槽位的画质。只影响这个槽位的租约，录制侧完全不受影响。
    pub fn set_quality(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        qn: u32,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        let needs_spawn = {
            let mut state = handle.lock();
            if state.requested_qn == qn {
                // 监督循环已经退出时允许用同一个档位重新拉起，不再静默返回错误态。
                if state.alive || state.closed {
                    return Ok(state.info(slot, &handle.room.id));
                }
                state.generation += 1;
                handle.changed.notify_one();
                state.status = "starting".into();
                state.error = None;
                true
            } else {
                tracing::info!(slot, room_id = %handle.room.id, from = state.requested_qn, to = qn, "切换观看画质");
                state.requested_qn = qn;
                state.generation += 1;
                handle.changed.notify_one();
                state.status = "starting".into();
                state.error = None;
                !state.alive
            }
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 切换某槽位使用的线路。None 表示回到自动挑线路。
    pub fn set_line(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        line: Option<String>,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        let needs_spawn = {
            let mut state = handle.lock();
            let changed = state.preferred_line != line;
            match prepare_line_update(&mut state, line) {
                None => return Ok(state.info(slot, &handle.room.id)),
                Some(needs_spawn) => {
                    if changed {
                        tracing::info!(slot, room_id = %handle.room.id, line = ?state.preferred_line, "切换观看线路");
                    } else {
                        tracing::info!(slot, room_id = %handle.room.id, "观看槽位已退出，重新拉起监督循环");
                    }
                    handle.changed.notify_one();
                    needs_spawn
                }
            }
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 失败后手动重试：监督循环已经退出就重新拉起，否则只让它按新参数重启。
    pub async fn retry(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
    ) -> Result<ViewSlotInfo, AppError> {
        let handle = self.handle(slot)?;
        tracing::info!(slot, room_id = %handle.room.id, "手动重试观看");
        let needs_spawn = {
            let mut state = handle.lock();
            state.generation += 1;
            handle.changed.notify_one();
            state.error = None;
            state.status = "starting".into();
            !state.alive
        };
        self.emit(app);
        if needs_spawn {
            self.restart_supervisor(app, broker, slot, handle.clone(), handle.room.clone());
        }
        Ok(handle.info(slot))
    }

    /// 房间被删除时，把占用它的槽位一起关掉。
    /// 持 `closed` 锁核对 `handle.room.id == room_id` 后再摘除，避免并发替换关错新房间。
    pub async fn close_room(self: &Arc<Self>, app: &AppHandle, room_id: &str) {
        let _gate = self.closed.lock().await;
        let matched: Vec<(u8, Arc<Slot>)> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            let keys: Vec<u8> = slots
                .iter()
                .filter(|(_, handle)| handle.room.id == room_id)
                .map(|(slot, _)| *slot)
                .collect();
            keys.into_iter()
                .filter_map(|slot| slots.remove(&slot).map(|handle| (slot, handle)))
                .collect()
        };
        if matched.is_empty() {
            return;
        }
        tracing::info!(room_id, slots = matched.len(), "房间已删除，关闭其观看槽位");
        let completions: Vec<_> = matched
            .into_iter()
            .map(|(slot, handle)| self.detach(app, slot, &handle))
            .collect();
        self.emit(app);
        drop(_gate);
        for completion in completions {
            let _ = completion.await;
        }
    }

    /// 切走观看页：停掉所有转封装与分片缓存，但不动房间与布局（前端持久化）。
    /// 与 open/replace 共用锁，快速来回切 Tab 也不会把新旧会话搅在一起。
    pub async fn suspend_all(self: &Arc<Self>, app: &AppHandle) {
        let _gate = self.closed.lock().await;
        let handles: Vec<Arc<Slot>> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.drain().map(|(_, handle)| handle).collect()
        };
        if handles.is_empty() {
            tracing::debug!("离开观看页：没有需要收尾的槽位");
            return;
        }
        tracing::info!(count = handles.len(), "离开观看页，收尾全部槽位");
        for handle in &handles {
            self.danmaku.release(&handle.room.id);
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        self.emit(app);
        // 四路并行收尾：每路最多等 4 秒，串行会让「离开观看页」卡十几秒。
        futures_util::future::join_all(handles.iter().map(|handle| self.teardown(handle))).await;
    }

    /// 退出应用：收掉所有槽位的 ffmpeg 与缓存目录。
    pub async fn shutdown_all(&self, app: &AppHandle) {
        let mut closed = self.closed.lock().await;
        *closed = true;
        let handles: Vec<Arc<Slot>> = {
            let mut slots = self.slots.lock().expect("观看槽位被污染");
            slots.drain().map(|(_, handle)| handle).collect()
        };
        if !handles.is_empty() {
            tracing::info!(count = handles.len(), "退出前收尾全部观看槽位");
        }

        for handle in &handles {
            self.danmaku.release(&handle.room.id);
            let mut state = handle.lock();
            state.closed = true;
            state.generation += 1;
            handle.changed.notify_one();
            if let Some(child) = state.child.as_mut() {
                send_graceful(child);
            }
        }
        // 四路并行收尾，避免退出被单个 4 秒超时串行拖到十几秒。
        futures_util::future::join_all(handles.iter().map(|handle| self.teardown(handle))).await;
        // detach() 摘除的槽位不在 slots 里，但它们同样持有 FFmpeg/缓存目录。
        loop {
            let pending: Vec<_> = {
                let mut tasks = self.teardowns.lock().expect("观看收尾任务表被污染");
                std::mem::take(&mut *tasks)
            };
            if pending.is_empty() {
                break;
            }
            futures_util::future::join_all(pending).await;
        }
        self.emit(app);
    }

    async fn admit_open(&self) -> Result<tokio::sync::MutexGuard<'_, bool>, AppError> {
        let closed = self.closed.lock().await;
        if *closed {
            return Err(AppError::User("应用正在退出".into()));
        }
        Ok(closed)
    }

    /// 启动时清掉上次异常退出留下的分片目录。
    pub async fn clean_cache(&self) {
        let root = self.root.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            std::fs::create_dir_all(&root)?;
            crate::session_cache::clean(&root)
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!(dir = %self.root.display(), ?result, "清理观看缓存失败");
        }
    }

    fn handle(&self, slot: u8) -> Result<Arc<Slot>, AppError> {
        self.slots
            .lock()
            .expect("观看槽位被污染")
            .get(&slot)
            .cloned()
            .ok_or_else(|| AppError::User(format!("槽位 {slot} 没有在观看")))
    }

    fn find_by_room(&self, room_id: &str) -> Option<(u8, Arc<Slot>)> {
        let slots = self.slots.lock().expect("观看槽位被污染");
        slots
            .iter()
            .find(|(_, handle)| handle.room.id == room_id)
            .map(|(slot, handle)| (*slot, handle.clone()))
    }

    fn emit(&self, app: &AppHandle) {
        if let Err(err) = app.emit(EVENT_VIEW_CHANGED, self.snapshot()) {
            tracing::debug!(error = %err, "广播观看状态失败");
        }
    }

    fn restart_supervisor(
        self: &Arc<Self>,
        app: &AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        handle: Arc<Slot>,
        room: RoomRecord,
    ) {
        {
            let mut state = handle.lock();
            if !state.claim_supervisor() {
                return;
            }
        }
        let manager = self.clone();
        let app = app.clone();
        tokio::spawn(async move {
            manager.supervise(app, broker, slot, handle, room).await;
        });
    }

    async fn supervise(
        self: Arc<Self>,
        app: AppHandle,
        broker: Arc<StreamBroker>,
        slot: u8,
        handle: Arc<Slot>,
        room: RoomRecord,
    ) {
        let mut attempts = 0;
        let mut last_generation = None;
        loop {
            let (generation, qn, preferred) = {
                let mut state = handle.lock();
                if state.closed {
                    state.alive = false;
                    return;
                }
                (
                    state.generation,
                    state.requested_qn,
                    state.preferred_line.clone(),
                )
            };
            if last_generation != Some(generation) {
                attempts = 0;
                last_generation = Some(generation);
            }
            let outcome = self
                .start_once(&app, &broker, &handle, &room, qn, preferred, generation)
                .await;
            let failure = match outcome {
                Ok(()) => {
                    attempts = 0;
                    match self.wait_cycle(&handle, generation).await {
                        Cycle::Closed | Cycle::Restart => None,
                        Cycle::Exited => Some(
                            crate::i18n::text("观看转封装中断", "Stream remuxing was interrupted.")
                                .to_owned(),
                        ),
                    }
                }
                Err(err) => Some(err.localized_message()),
            };
            self.teardown(&handle).await;
            let Some(message) = failure else { continue };
            attempts += 1;
            if !handle
                .lock()
                .publish_failure(generation, attempts, &message)
            {
                continue;
            }
            self.emit(&app);
            if attempts > MAX_RETRIES {
                notify_failure(&app, &room, &message);
                return;
            }
            tracing::warn!(slot, attempts, error = %message, "观看起播失败，准备重连");
            broker.invalidate_address(&room_ref(&room));
            let timer = tokio::time::sleep(backoff(attempts));
            tokio::pin!(timer);
            loop {
                let changed = {
                    let state = handle.lock();
                    state.closed || state.generation != generation
                };
                if changed {
                    break;
                }
                tokio::select! {
                    _ = &mut timer => break,
                    _ = handle.changed.notified() => {}
                }
            }
        }
    }

    // 启动参数来自槽位与房间快照，显式传参比临时结构体更清楚。
    #[allow(clippy::too_many_arguments)]
    async fn start_once(
        &self,
        app: &AppHandle,
        broker: &StreamBroker,
        handle: &Arc<Slot>,
        room: &RoomRecord,
        qn: u32,
        preferred: Option<String>,
        generation: u64,
    ) -> Result<(), AppError> {
        handle.lock().retry_at = None;
        if ffmpeg::resolve().is_none() {
            tracing::warn!(room_id = %room.id, "观看起播失败：找不到 ffmpeg");
            return Err(AppError::FfmpegMissing);
        }

        let plan = broker.plan(&room_ref(room), qn).await.map_err(|err| {
            tracing::warn!(room_id = %room.id, qn, error = %err, "观看解析线路失败");
            AppError::from(err)
        })?;
        let (candidate, group) =
            pick_view_candidate(&plan.groups, preferred.as_deref()).ok_or_else(|| {
                tracing::warn!(room_id = %room.id, qn, groups = plan.groups.len(), "观看没有可用线路");
                AppError::User("没有可用的线路".into())
            })?;

        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = self.root.join(&session_id);
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            tracing::warn!(room_id = %room.id, dir = %dir.display(), error = %err, "创建观看缓存目录失败");
            AppError::from_io(err, &dir)
        })?;

        let mut command = crate::process::background_async(ffmpeg::binary());
        // 让 init.mp4 / 分片 / m3u8 都以会话目录为工作目录：
        // ffmpeg 的 -hls_fmp4_init_filename 是相对 cwd 的，之前会写到应用目录，
        // 播放器按 m3u8 请求播放会话目录里的 init.mp4 就会 404。
        command
            .current_dir(&dir)
            .arg("-hide_banner")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("warning")
            .arg("-y")
            .arg("-rw_timeout")
            .arg("10000000");

        for arg in view_ffmpeg_args(&candidate) {
            command.arg(arg);
        }
        command.stdin(Stdio::null()).stdout(Stdio::null());

        {
            // The broker request above may return after shutdown removed this slot.
            // Spawn and register under the same lock that marks it closed.
            let mut state = handle.lock();
            if state.closed || state.generation != generation {
                drop(command);
                let _ = std::fs::remove_dir_all(&dir);
                return Err(AppError::User("会话已取消".into()));
            }
            command.stderr(ffmpeg_log(&dir));
            let child = match command.spawn() {
                Ok(child) => child,
                Err(err) => {
                    tracing::warn!(
                        room_id = %handle.room.id,
                        quality = %candidate.name,
                        line = %group.name,
                        %err,
                        "启动观看转封装失败"
                    );
                    drop(command);
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(if err.kind() == std::io::ErrorKind::NotFound {
                        AppError::FfmpegMissing
                    } else {
                        AppError::Ffmpeg(format!("启动转封装失败：{err}"))
                    });
                }
            };
            crate::process::track_child(&child);
            self.server.register(&session_id, dir.clone());
            state.child = Some(child);
            state.session_id = Some(session_id.clone());
            state.dir = Some(dir.clone());
            state.status = "starting".into();
            state.error = None;
            state.actual_qn = actual_qn(&candidate);
            state.quality = Some(candidate.name.clone());
            state.line = Some(group.name.clone());
            state.url = None;
        }
        self.emit(app);

        // 等第一个分片落盘再交给播放器，否则前端会拿到 404 的 m3u8 直接报错。
        match self.wait_ready(handle, &dir, generation).await {
            Ready::Ok => {
                let url = self.server.playlist_url(&session_id);
                {
                    let mut state = handle.lock();
                    if state.closed || state.generation != generation {
                        return Err(AppError::User("会话已取消".into()));
                    }
                    state.url = Some(url);
                    state.status = "playing".into();
                }
                self.emit(app);
                tracing::info!(
                    room_id = handle.room.id,
                    quality = %candidate.name,
                    line = %group.name,
                    "观看起播"
                );
                Ok(())
            }
            Ready::Closed => Err(AppError::User("会话已取消".into())),
            Ready::Timeout => {
                tracing::warn!(
                    room_id = %handle.room.id,
                    quality = %candidate.name,
                    line = %group.name,
                    message = READY_TIMEOUT_MESSAGE,
                    "观看起播超时（12 秒内没有输出分片）"
                );
                let mut state = handle.lock();
                if let Some(child) = state.child.as_mut() {
                    send_graceful(child);
                }
                Err(AppError::Ffmpeg(READY_TIMEOUT_MESSAGE.into()))
            }
            Ready::Exited { code } => {
                let detail = read_sanitized_ffmpeg_tail(&dir.join("ffmpeg.log")).await;
                if let Some(detail) = detail.as_deref() {
                    tracing::warn!(
                        room_id = %handle.room.id,
                        quality = %candidate.name,
                        line = %group.name,
                        tail = detail,
                        "观看转封装 FFmpeg 提前退出，读取 ffmpeg.log 尾行"
                    );
                }
                tracing::warn!(
                    room_id = %handle.room.id,
                    quality = %candidate.name,
                    line = %group.name,
                    exit_code = ?code,
                    "观看起播失败：拉流进程提前退出"
                );
                let message = early_exit_message(code);
                Err(AppError::Ffmpeg(message))
            }
        }
    }

    async fn wait_ready(&self, handle: &Arc<Slot>, dir: &Path, generation: u64) -> Ready {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            {
                let mut state = handle.lock();
                if state.closed || state.generation != generation {
                    if let Some(child) = state.child.as_mut() {
                        send_graceful(child);
                    }
                    return Ready::Closed;
                }
                if let Some(child) = state.child.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Ready::Exited {
                            code: status.code(),
                        };
                    }
                }
            }
            if playlist_ready(dir).await {
                return Ready::Ok;
            }
            if Instant::now() >= deadline {
                return Ready::Timeout;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait_cycle(&self, handle: &Arc<Slot>, generation: u64) -> Cycle {
        loop {
            tokio::time::sleep(POLL).await;
            let (closed, restart, exited) = {
                let mut state = handle.lock();
                let exited = match state.child.as_mut() {
                    Some(child) => matches!(child.try_wait(), Ok(Some(_))),
                    None => true,
                };
                (state.closed, state.generation != generation, exited)
            };
            if closed {
                return Cycle::Closed;
            }
            if restart {
                return Cycle::Restart;
            }
            if exited {
                return Cycle::Exited;
            }
        }
    }

    /// 收掉当前子进程、注销会话、删缓存目录。
    async fn teardown(&self, handle: &Arc<Slot>) {
        Self::clean_slot(&self.server, handle).await;
    }

    async fn clean_slot(server: &StreamServer, handle: &Slot) {
        let _cleanup = handle.cleanup.lock().await;
        let (session, dir, mut child) = {
            let mut state = handle.lock();
            (
                state.session_id.take(),
                state.dir.take(),
                state.child.take(),
            )
        };

        if let Some(child) = child.as_mut() {
            send_graceful(child);
            if wait_exit(child, STOP_TIMEOUT).await.is_none() {
                tracing::warn!(room_id = handle.room.id, "转封装进程未在超时内退出，已强杀");
            }
        }
        if let Some(session) = session.as_deref() {
            server.unregister(session);
        }
        if let Some(dir) = dir {
            // 目录删除后 ffmpeg.log 就没了：删前把最后几行脱敏后记入应用日志。
            // 异常退出已在 Ready::Exited 记过 warn，正常关闭这里只记 debug，避免刷告警。
            if let Some(tail) = read_sanitized_ffmpeg_tail(&dir.join("ffmpeg.log")).await {
                tracing::debug!(
                    room_id = %handle.room.id,
                    dir = %dir.display(),
                    tail = %tail,
                    "观看转封装 ffmpeg.log 尾行"
                );
            }
            cleanup_dir(dir, "观看分片目录").await;
        }

        let mut state = handle.lock();
        state.url = None;
        state.session_id = None;
        state.dir = None;
    }
}

enum Ready {
    Ok,
    Closed,
    Timeout,
    Exited { code: Option<i32> },
}

/// 子进程提前退出与 12 秒超时的文案必须可区分，方便日志/界面定位真实原因。
fn early_exit_message(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("拉流进程异常退出（退出码 {code}）"),
        None => "拉流进程异常退出（被信号终止）".to_string(),
    }
}

/// 从日志文本中把 URL 查询参数里的 token/sign 等敏感值统一替换成 `***`。
fn redact_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = find_url_start(rest) {
        out.push_str(&rest[..pos]);
        let candidate = &rest[pos..];
        let end = candidate
            .char_indices()
            .find(|(_, ch)| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ')' | '(' | '<' | '>' | ',')
            })
            .map(|(index, _)| index)
            .unwrap_or(candidate.len());
        out.push_str(&crate::platform::http::redact_url(&candidate[..end]));
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

fn find_url_start(text: &str) -> Option<usize> {
    ["https://", "http://", "wss://", "ws://"]
        .into_iter()
        .filter_map(|scheme| text.find(scheme))
        .min()
}

fn redact_ffmpeg_tail(text: &str) -> String {
    text.lines()
        .map(redact_log_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 读取 ffmpeg.log 最后最多 20 行 / 2 KiB，并对其中 URL 参数做脱敏。
fn read_ffmpeg_log_tail(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let start = bytes.len().saturating_sub(FFMPEG_LOG_TAIL_BYTES);
    let mut text = String::from_utf8_lossy(&bytes[start..]).into_owned();
    if start > 0 {
        // 从 2 KiB 窗口中间切进来时丢掉可能残缺的首行，避免把半个 token 当排障信息。
        let newline = text.find('\n')?;
        text = text[newline + 1..].to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let first = lines.len().saturating_sub(FFMPEG_LOG_TAIL_LINES);
    let tail = redact_ffmpeg_tail(&lines[first..].join("\n"));
    (!tail.trim().is_empty()).then_some(tail)
}

async fn read_sanitized_ffmpeg_tail(path: &Path) -> Option<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_ffmpeg_log_tail(&path))
        .await
        .ok()
        .flatten()
}

async fn playlist_ready(dir: &Path) -> bool {
    if !crate::stream::playlist_has_media(dir).await {
        return false;
    }
    // fMP4 的 init.mp4 可能比 m3u8 晚一拍落盘；先交给播放器会让 hls.js
    // 立刻请求 init.mp4 并拿到 404。等它真正可读再起播。
    tokio::fs::metadata(dir.join("init.mp4"))
        .await
        .map(|meta| meta.len() > 0)
        .unwrap_or(false)
}

/// 转封装失败时唯一的现场：把 stderr 落到 每个会话的 ffmpeg.log，随会话清理。
fn ffmpeg_log(root: &std::path::Path) -> Stdio {
    let path = root.join("ffmpeg.log");
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(file) => Stdio::from(file),
        Err(_) => Stdio::null(),
    }
}

fn actual_qn(candidate: &StreamCandidate) -> u32 {
    candidate
        .attrs
        .get("qn")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn room_ref(room: &RoomRecord) -> RoomRef {
    RoomRef {
        platform: room.platform.clone(),
        room_key: room.room_key.clone(),
        canonical_url: room.canonical_url.clone(),
        input: room.canonical_url.clone(),
    }
}

fn backoff(attempts: u32) -> Duration {
    let factor = 2u32.saturating_pow(attempts.saturating_sub(1).min(3));
    (RETRY_BASE * factor).min(RETRY_MAX)
}

/// 每个线路组内优先 H.264（hls.js 兼容性最好），其次是 FLV（断流最稳）。
fn pick_view_candidate(
    groups: &[StreamGroup],
    preferred: Option<&str>,
) -> Option<(StreamCandidate, StreamGroup)> {
    if let Some(name) = preferred {
        match groups.iter().find(|group| group.name == name) {
            Some(group) if group.candidates.iter().any(|item| item.url.is_some()) => {
                if let Some(candidate) = best_in_group(group) {
                    return Some((candidate, group.clone()));
                }
            }
            Some(_) => {
                tracing::warn!(line = name, "指定线路没有可用地址，改用其它线路")
            }
            None => tracing::warn!(line = name, "指定线路不存在，改用其它线路"),
        }
    }
    for group in groups {
        if let Some(candidate) = best_in_group(group) {
            return Some((candidate, group.clone()));
        }
    }
    None
}

fn best_in_group(group: &StreamGroup) -> Option<StreamCandidate> {
    let mut best: Option<&StreamCandidate> = None;
    for candidate in &group.candidates {
        if candidate.url.is_none() {
            continue;
        }
        match best {
            Some(current) if candidate_rank(current) >= candidate_rank(candidate) => {}
            _ => best = Some(candidate),
        }
    }
    best.cloned()
}

fn view_ffmpeg_args(candidate: &StreamCandidate) -> Vec<String> {
    let mut args = Vec::with_capacity(28);
    let mut headers = String::new();
    for (name, value) in &candidate.headers {
        headers.push_str(name);
        headers.push_str(": ");
        headers.push_str(value);
        headers.push_str("\r\n");
    }
    if !headers.is_empty() {
        args.push("-headers".into());
        args.push(headers);
    }

    args.extend([
        "-i".into(),
        candidate.url.clone().unwrap_or_default(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
    ]);
    // macOS WKWebView MSE 仅认 hvc1 盒标签，FFmpeg 封装 HEVC fMP4 默认写 hev1；
    // 显式指定 -tag:v hvc1 让 Safari/WKWebView 与 Chromium MSE 均能直接解码。
    if candidate.codec == Some(Codec::H265) {
        args.push("-tag:v".into());
        args.push("hvc1".into());
    }
    // B 站 HLS/TS 线路的音频是 AAC-ADTS；直接 copy 进 fMP4 会报
    // "Malformed AAC bitstream detected"，一个分片都写不出来。
    // 对 FLV 的 AAC 源该 bsf 是空操作，统一加上即可。
    args.extend([
        "-bsf:a".into(),
        "aac_adtstoasc".into(),
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        "1".into(),
        "-hls_list_size".into(),
        "6".into(),
        "-hls_flags".into(),
        "delete_segments+append_list+omit_endlist+temp_file".into(),
        "-hls_segment_type".into(),
        "fmp4".into(),
        "-hls_fmp4_init_filename".into(),
        "init.mp4".into(),
        "-hls_segment_filename".into(),
        "seg_%05d.m4s".into(),
        "index.m3u8".into(),
    ]);
    args
}

fn candidate_rank(candidate: &StreamCandidate) -> (u8, u8, u64) {
    let codec = u8::from(candidate.codec == Some(Codec::H264));
    let format = match candidate.format {
        StreamFormat::Flv => 3,
        StreamFormat::Hls => 2,
        StreamFormat::HttpTs => 1,
        _ => 0,
    };
    (codec, format, candidate.weight as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};

    fn candidate(format: StreamFormat, codec: Codec, qn: u32) -> StreamCandidate {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("qn".to_string(), qn.to_string());
        StreamCandidate {
            id: format!("{qn}"),
            name: format!("{qn}"),
            weight: qn as f64,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("http://example.com/live".into()),
            headers: Default::default(),
            attrs,
        }
    }

    #[test]
    fn prefers_h264_flv_over_hevc() {
        let group = StreamGroup {
            name: "line".into(),
            priority: 0,
            candidates: vec![
                candidate(StreamFormat::Flv, Codec::H265, 10000),
                candidate(StreamFormat::Flv, Codec::H264, 250),
            ],
        };
        let (picked, _) = pick_view_candidate(&[group], None).expect("有候选");
        assert_eq!(picked.codec, Some(Codec::H264));
        assert_eq!(actual_qn(&picked), 250);
    }

    #[test]
    fn skips_candidates_without_url() {
        let mut broken = candidate(StreamFormat::Flv, Codec::H264, 10000);
        broken.url = None;
        let group = StreamGroup {
            name: "line".into(),
            priority: 0,
            candidates: vec![broken],
        };
        assert!(pick_view_candidate(&[group], None).is_none());
    }

    #[tokio::test]
    async fn closing_waits_for_in_progress_cleanup_then_removes_session() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&root.path().join("test.db")).unwrap();
        db.exec_batch_for_test("INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,created_at,updated_at) VALUES ('view','test','1','','','',0,0)").unwrap();
        let slot = Slot::new(db.get_room("view").unwrap().unwrap());
        let dir = root.path().join("session");
        std::fs::create_dir(&dir).unwrap();
        slot.lock().dir = Some(dir.clone());
        let server = StreamServer::start().await.unwrap();
        let guard = slot.cleanup.lock().await;
        let close = ViewManager::clean_slot(&server, &slot);
        tokio::pin!(close);
        assert!(futures_util::poll!(close.as_mut()).is_pending());
        drop(guard);
        close.await;
        assert!(!dir.exists() && slot.lock().dir.is_none());
    }

    #[test]
    fn supervisor_claim_and_terminal_handoff_share_one_state() {
        let mut state = SlotState::new(0);
        assert!(state.claim_supervisor());
        assert!(!state.claim_supervisor());
        state.generation += 1;
        assert!(!state.publish_failure(0, MAX_RETRIES + 1, "old"));
        assert!(state.alive && state.retry_at.is_none() && state.error.is_none());
        assert!(state.publish_failure(1, MAX_RETRIES + 1, "current"));
        assert!(!state.alive);
        assert!(state.claim_supervisor());
    }

    #[test]
    fn replace_same_room_revives_dead_slot_and_keeps_live_slot_idempotent() {
        let mut dead = SlotState::new(10000);
        dead.alive = false;
        dead.closed = false;
        dead.generation = 4;
        dead.status = "error".into();
        dead.error = Some("拉流失败".into());
        dead.retry_at = Some(123);
        assert!(
            prepare_same_room_replace(&mut dead),
            "死槽 replace(同房) 应触发复活"
        );
        assert_eq!(dead.generation, 5);
        assert_eq!(dead.status, "starting");
        assert!(dead.error.is_none());
        assert!(dead.retry_at.is_none());
        assert!(dead.claim_supervisor(), "复活后应能重新拉起监督器");

        dead.alive = true;
        dead.status = "playing".into();
        let generation = dead.generation;
        assert!(!prepare_same_room_replace(&mut dead), "活槽应保持幂等");
        assert_eq!(dead.generation, generation);
        assert!(dead.alive);
        assert!(!dead.claim_supervisor(), "活槽不应重复拉起监督器");
    }

    #[test]
    fn set_line_same_line_revives_dead_slot_and_keeps_live_slot_idempotent() {
        let mut dead = SlotState::new(10000);
        dead.preferred_line = Some("line-a".into());
        dead.alive = false;
        dead.closed = false;
        dead.generation = 7;
        dead.status = "error".into();
        dead.error = Some("线路失败".into());
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-a".into())),
            Some(true)
        );
        assert_eq!(dead.generation, 8);
        assert_eq!(dead.status, "starting");
        assert!(dead.error.is_none());
        assert!(dead.claim_supervisor(), "复活后应能重新拉起监督器");

        dead.alive = true;
        dead.status = "playing".into();
        let generation = dead.generation;
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-a".into())),
            None,
            "同线路活槽应保持幂等"
        );
        assert_eq!(dead.generation, generation);
        assert!(dead.alive);
        assert_eq!(
            prepare_line_update(&mut dead, Some("line-b".into())),
            Some(false),
            "活槽切换线路交给现有监督器按新 generation 重启"
        );
        assert_eq!(dead.generation, generation + 1);
        assert_eq!(dead.preferred_line.as_deref(), Some("line-b"));
    }

    #[tokio::test]
    async fn cleanup_retry_recovers_from_transient_failures_and_stays_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("slot-cache");
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(target.join("nested/seg.m4s"), b"x").unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_remove_dir(&target, CLEANUP_RETRIES, Duration::from_millis(1), {
            let attempts = attempts.clone();
            move |path| {
                let path = path.to_path_buf();
                let attempts = attempts.clone();
                async move {
                    let count = attempts.fetch_add(1, Ordering::SeqCst);
                    if count < 3 {
                        return Err(std::io::Error::other("ERROR_DIR_NOT_EMPTY"));
                    }
                    tokio::fs::remove_dir_all(path).await
                }
            }
        })
        .await;
        assert!(result.is_ok(), "临时失败后应在有限重试内删净目录");
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        assert!(!target.exists());

        let attempts = Arc::new(AtomicUsize::new(0));
        let bounded = tokio::time::timeout(
            Duration::from_secs(1),
            retry_remove_dir(&target, CLEANUP_RETRIES, Duration::from_millis(1), {
                let attempts = attempts.clone();
                move |_path| {
                    let attempts = attempts.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        Err(std::io::Error::other("still busy"))
                    }
                }
            }),
        )
        .await
        .expect("重试必须有界，不能无限挂起");
        assert!(bounded.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), CLEANUP_RETRIES);
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(2), Duration::from_secs(2));
        assert_eq!(backoff(4), Duration::from_secs(8));
        assert_eq!(backoff(9), RETRY_MAX);
    }

    fn line_group(name: &str, url: Option<&str>) -> StreamGroup {
        let mut item = candidate(StreamFormat::Flv, Codec::H264, 10000);
        item.url = url.map(str::to_string);
        StreamGroup {
            name: name.into(),
            priority: 0,
            candidates: vec![item],
        }
    }

    #[test]
    fn preferred_line_wins() {
        let groups = vec![
            line_group("A", Some("https://a/1.flv")),
            line_group("B", Some("https://b/1.flv")),
        ];
        let (picked, group) = pick_view_candidate(&groups, Some("B")).expect("应该挑到候选");
        assert_eq!(group.name, "B");
        assert_eq!(picked.url.as_deref(), Some("https://b/1.flv"));
    }

    #[test]
    fn hevc_view_fmp4_sets_hvc1_tag_and_h264_does_not() {
        let hevc_args = view_ffmpeg_args(&candidate(StreamFormat::Flv, Codec::H265, 10000));
        let tag_pos = hevc_args
            .iter()
            .position(|arg| arg == "-tag:v")
            .expect("HEVC 直播 fMP4 必须携带 -tag:v hvc1");
        assert_eq!(hevc_args.get(tag_pos + 1).map(String::as_str), Some("hvc1"));

        let h264_args = view_ffmpeg_args(&candidate(StreamFormat::Flv, Codec::H264, 10000));
        assert!(!h264_args.iter().any(|arg| arg == "-tag:v"));
    }

    #[test]
    fn preferred_line_without_url_falls_back() {
        let groups = vec![
            line_group("A", Some("https://a/1.flv")),
            line_group("C", None),
        ];
        let (_, group) = pick_view_candidate(&groups, Some("C")).expect("应该回退到可用线路");
        assert_eq!(group.name, "A");
    }

    #[test]
    fn unknown_preferred_line_falls_back() {
        let groups = vec![line_group("A", Some("https://a/1.flv"))];
        let (_, group) = pick_view_candidate(&groups, Some("Z")).expect("应该回退到可用线路");
        assert_eq!(group.name, "A");
    }

    #[test]
    fn early_exit_and_timeout_messages_are_distinct() {
        let early = early_exit_message(Some(1));
        assert!(early.contains("拉流进程异常退出（退出码 1）"), "{early}");
        assert!(!early.contains("起播超时"), "提前退出不能误报超时：{early}");
        assert!(READY_TIMEOUT_MESSAGE.contains("起播超时"));
        assert!(!READY_TIMEOUT_MESSAGE.contains("拉流进程异常退出"));
        assert_ne!(early, READY_TIMEOUT_MESSAGE);
        let signal = early_exit_message(None);
        assert!(signal.contains("被信号终止"), "{signal}");
        assert!(!signal.contains("起播超时"));
    }

    #[test]
    fn ffmpeg_log_tail_is_bounded_and_redacts_url_query_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ffmpeg.log");
        let mut body = String::new();
        for index in 0..40 {
            body.push_str(&format!("log line {index}\n"));
        }
        body.push_str(
            "https://cdn.example.com/live/stream.flv?token=SECRET_TOKEN&sign=SECRET_SIGN\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = read_ffmpeg_log_tail(&path).expect("应读到日志尾行");
        let lines: Vec<&str> = tail.lines().collect();
        assert!(lines.len() <= FFMPEG_LOG_TAIL_LINES, "尾行不应超过 20 行");
        assert!(!tail.contains("SECRET_TOKEN"));
        assert!(!tail.contains("SECRET_SIGN"));
        assert!(tail.contains("token=***"), "脱敏后应保留参数键：{tail}");
        assert!(tail.contains("sign=***"));
        assert!(tail.contains("log line 39"), "应包含最后几行诊断");

        let empty = dir.path().join("empty.log");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_ffmpeg_log_tail(&empty).is_none());
        assert!(read_ffmpeg_log_tail(&dir.path().join("missing.log")).is_none());
    }
}
