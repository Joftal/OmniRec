//! 本地录像回放（M6 媒体库）：把一条录像的「一段」转成 HLS，复用观看端的播放器。
//!
//! 与观看端的区别只有输入源：这里是磁盘文件，观看端是平台直播流。
//! 允许同时回放多条（上限 MAX_ACTIVE）：媒体库会并排比较不同录像，但每条都要
//! 单独起一个 ffmpeg 转封装、单独占一份分片缓存，所以必须设上限。
//!
//! M13 起不再整段转封装：一小时录像整段转要额外占一份和录像等大的磁盘，
//! 现在只转播放点附近的一个窗口（WINDOW_MS），拖到窗口外就换一个窗口重开。
//! 窗口起点会比播放点提前 LEAD_MS，往回拖一小段不用重开。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures_util::future::join_all;

use omnirec_ipc::Playback;
use tokio::process::Child;
#[cfg(test)]
use tokio::process::Command;

use crate::db::Db;
use crate::error::AppError;
use crate::ffmpeg;
use crate::process::{send_graceful, wait_exit};
use crate::stream::StreamServer;

const READY_TIMEOUT: Duration = Duration::from_secs(12);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
const WINDOW_ORIGIN_TIMEOUT: Duration = Duration::from_secs(3);
/// 同时回放上限：每条占一个 ffmpeg 进程和一整套 HLS 分片。
const MAX_ACTIVE: usize = 3;
/// 一个窗口的时长。
pub const WINDOW_MS: i64 = 180_000;
/// 窗口起点相对播放点的提前量：往回拖一点不必重开窗口。
pub const LEAD_MS: i64 = 45_000;
/// 尾窗给 ffmpeg `-t` 的余量：避免 `-ss` 往前贴齐关键帧或容器尾差把最后几帧截断，
/// 同时仍对损坏文件保持上限约束。
const TAIL_WINDOW_MARGIN_MS: i64 = 10_000;
/// 临时目录删除失败后的有界后台重试次数与间隔（Windows 在途 HTTP 句柄释放需要一点时间）。
const CLEANUP_RETRIES: usize = 8;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(200);

/// 本地回放的三个独立版本：主文件、源封装、烧录派生版。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackVariant {
    Main,
    Source,
    Burn,
}

impl PlaybackVariant {
    pub fn parse(variant: Option<&str>, source: Option<bool>) -> Self {
        match variant.unwrap_or_default() {
            "source" => Self::Source,
            "burn" => Self::Burn,
            "main" => Self::Main,
            // 兼容只传 source 的旧调用；新前端始终显式传 variant。
            _ if source.unwrap_or(false) => Self::Source,
            _ => Self::Main,
        }
    }

    fn slot(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Source => "source",
            Self::Burn => "burn",
        }
    }
}

/// 可提前回收的子进程句柄：窗口转封装（带 `-t`）几秒即可自然退出，
/// 不等到停播就清理，避免 Unix 下长期残留 `<defunct>` 僵尸进程。
struct ManagedChild {
    inner: Arc<tokio::sync::Mutex<Option<Child>>>,
}

impl ManagedChild {
    fn new(child: Child) -> Self {
        let handle = Self {
            inner: Arc::new(tokio::sync::Mutex::new(Some(child))),
        };
        handle.spawn_reaper();
        handle
    }

    /// 轻量轮询回收自然退出的子进程；只短暂持锁，不阻塞 teardown 的停止/等待。
    fn spawn_reaper(&self) {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            loop {
                {
                    let mut guard = inner.lock().await;
                    let Some(child) = guard.as_mut() else {
                        return;
                    };
                    match child.try_wait() {
                        Ok(Some(_status)) => {
                            *guard = None;
                            return;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::debug!(error = %err, "回收本地回放 ffmpeg 退出状态失败");
                            *guard = None;
                            return;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
    }

    /// 取走子进程所有权；若已被后台回收则返回 None，teardown 直接跳过。
    async fn take(&self) -> Option<Child> {
        self.inner.lock().await.take()
    }

    #[cfg(test)]
    async fn is_reaped(&self) -> bool {
        self.inner.lock().await.is_none()
    }
}

struct Active {
    key: String,
    /// 该回放所属会话的媒体锁组（分割录制同组共享同一个读锁）。
    group_id: String,
    dir: PathBuf,
    child: ManagedChild,
    /// 打开时的实际文件；转封装/二次烧录后路径可能变化，命中缓存前必须比对。
    path: PathBuf,
    duration_ms: i64,
    autorotate: bool,
    start_ms: i64,
    window_ms: i64,
    /// 回放期间一直持有的会话读锁。删除/删源要等它释放，避免 Windows 上
    /// 播放器句柄未关就删文件，或删除后又被新回放抢开同一个视频。
    _media: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl Active {
    fn contains(&self, position_ms: i64) -> bool {
        window_contains(self.start_ms, self.window_ms, self.duration_ms, position_ms)
    }
}

struct SlotReservation<'a> {
    in_flight: &'a Mutex<HashSet<String>>,
    slot: String,
}

impl Drop for SlotReservation<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&self.slot);
        }
    }
}

pub struct LocalPlayer {
    root: PathBuf,
    server: Arc<StreamServer>,
    current: Mutex<HashMap<String, Active>>,
    /// 正在启动转封装的槽位集合，用于与 `current` 联合做 `MAX_ACTIVE` 原子配额检查。
    in_flight: Mutex<HashSet<String>>,
    /// 按 session_id 隔离打开/停止串行锁，避免某条录像 12s 起播阻塞其它无关录像的删除/停播。
    session_gates: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// 仅在 `stop_all` 退出阶段拿写锁等待所有在途会话操作收敛；常规 `open`/`stop` 并发持读锁。
    shutdown_gate: tokio::sync::RwLock<()>,
    closed: AtomicBool,
}

impl LocalPlayer {
    pub fn new(root: PathBuf, server: Arc<StreamServer>) -> Arc<Self> {
        Arc::new(Self {
            root,
            server,
            current: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashSet::new()),
            session_gates: Mutex::new(HashMap::new()),
            shutdown_gate: tokio::sync::RwLock::new(()),
            closed: AtomicBool::new(false),
        })
    }

    fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.session_gates.lock().expect("本地回放锁表被污染");
        gates.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = gates.get(session_id).and_then(Weak::upgrade) {
            return existing;
        }
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        gates.insert(session_id.to_string(), Arc::downgrade(&gate));
        gate
    }

    /// 当前是否有本地录像在回放或正在起播；防休眠轮询据此判断是否需要保持唤醒。
    pub fn is_active(&self) -> bool {
        self.active_count() > 0
    }

    /// 弹幕跟随实际在播版本。数据库里的 duration_ms 只校准主文件。
    pub(crate) fn playback_duration(&self, id: &str, variant: PlaybackVariant) -> Option<i64> {
        self.current
            .lock()
            .expect("本地回放状态被污染")
            .get(&format!("{id}:{}", variant.slot()))
            .map(|active| active.duration_ms)
            .filter(|duration| *duration > 0)
    }

    /// 活跃回放数：已就绪的在放槽位 + 正在启动转封装的槽位。
    pub fn active_count(&self) -> usize {
        let current = self.current.lock().expect("本地回放状态被污染").len();
        let in_flight = self.in_flight.lock().expect("本地回放在途槽位被污染").len();
        current + in_flight
    }

    /// 打开一条录像的某个位置；已在放且位置落在当前窗口里就直接复用。
    pub async fn open(
        &self,
        db: &Db,
        session_id: &str,
        position_ms: Option<i64>,
        variant: PlaybackVariant,
        resume_variant: bool,
    ) -> Result<Playback, AppError> {
        let _shutdown = self.shutdown_gate.read().await;
        let session_gate = self.session_gate(session_id);
        let _gate = session_gate.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(AppError::User("应用正在退出".into()));
        }

        // 从打开到停止回放一直持有；命中缓存时新守卫会立即释放，旧 Active
        // 里的守卫继续保护正在播放的文件。
        let media = db.use_media(session_id)?;
        let session = db.get_session(session_id)?.ok_or_else(|| {
            tracing::warn!(session_id, "本地回放：录像记录不存在");
            AppError::User("录像不存在".into())
        })?;
        if session.status == "recording" {
            tracing::info!(session_id, "本地回放被拒绝：录像仍在录制");
            return Err(AppError::User("这段还在录制，先停下再回放".into()));
        }
        // 主文件、源封装、烧录版是三个独立变体：各自一个 HLS 会话，互不覆盖。
        // 同一会话里切换版本时前端会先停旧变体。
        let slot = format!("{session_id}:{}", variant.slot());
        let path = match variant {
            PlaybackVariant::Main => session.file_path.clone(),
            PlaybackVariant::Source if !session.source_deleted => session.source_path.clone(),
            PlaybackVariant::Source => None,
            PlaybackVariant::Burn => session.burn_path.clone(),
        }
        .filter(|p| Path::new(p).is_absolute() && Path::new(p).is_file())
        .ok_or_else(|| {
            tracing::warn!(
                session_id,
                variant = variant.slot(),
                "本地回放：录像文件已丢失"
            );
            AppError::User(
                match variant {
                    PlaybackVariant::Main => "录像文件已不存在",
                    PlaybackVariant::Source => "源封装文件已不存在",
                    PlaybackVariant::Burn => "烧录版已不存在",
                }
                .into(),
            )
        })?;

        let wanted_path = PathBuf::from(&path);
        // 若同一槽位已在播放同一文件，直接沿用已探测时长，避免窗口内跳转或换窗重复 ffprobe。
        let cached_media = {
            let guard = self.current.lock().expect("本地回放状态被污染");
            guard
                .get(&slot)
                .filter(|active| active.path == wanted_path)
                .map(|active| (active.duration_ms, active.autorotate))
        };
        let (duration_ms, autorotate) = match cached_media {
            Some(media) => media,
            None => {
                let mut duration_ms = session.duration_ms.max(0);
                let media = crate::post::probe_burn_source(&wanted_path).await.ok();
                let autorotate = media.as_ref().is_some_and(|media| {
                    media.rotation.is_some_and(|angle| {
                        let normalized = angle.rem_euclid(360.0);
                        angle.is_finite() && normalized.min(360.0 - normalized) >= 0.01
                    })
                });
                // 旧库或墙钟收尾可能留下 duration_ms=0 或偏小值（P0-02 / R-01），
                // 首次打开时按文件实际容器时长校准，避免片尾被 HLS 窗口截断。
                if let Some(measured) = media.map(|media| media.duration_ms) {
                    if measured > 0 {
                        let measured = i64::try_from(measured).unwrap_or(i64::MAX);
                        let should_persist = variant == PlaybackVariant::Main
                            && (session.duration_ms <= 0
                                || (measured - session.duration_ms).abs() >= 500);
                        if measured != duration_ms {
                            tracing::info!(
                                session_id,
                                variant = variant.slot(),
                                stored_duration_ms = duration_ms,
                                actual_duration_ms = measured,
                                "本地回放：已按文件实际时长校准 duration_ms"
                            );
                            duration_ms = measured;
                        }
                        if should_persist {
                            if let Err(err) = db.update_session_duration(session_id, duration_ms) {
                                tracing::debug!(
                                    session_id,
                                    duration_ms,
                                    error = %err,
                                    "回写校准后的 duration_ms 失败"
                                );
                            }
                        }
                    }
                }
                if self.closed.load(Ordering::SeqCst) {
                    return Err(AppError::User("应用正在退出".into()));
                }
                (duration_ms, autorotate)
            }
        };
        let wanted = playback_start_ms(position_ms, duration_ms, resume_variant);
        let title = db
            .get_room(&session.room_id)?
            .map(|room| room.title)
            .unwrap_or_default();

        // 已经在放同一条、且目标位置在窗口内：复用现成的 HLS，别重复转封装。
        let stale = {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            match guard.get(&slot) {
                Some(active) if active.path == wanted_path && active.contains(wanted) => {
                    tracing::debug!(
                        session_id,
                        variant = variant.slot(),
                        position_ms = wanted,
                        window_start_ms = active.start_ms,
                        "本地回放命中当前窗口，复用现有转封装"
                    );
                    return Ok(playback(
                        self.server.playlist_url(&active.key),
                        session_id,
                        &title,
                        active.duration_ms,
                        active.start_ms,
                        active.window_ms,
                        wanted - active.start_ms,
                    ));
                }
                Some(_) => guard.remove(&slot),
                None => None,
            }
        };
        if let Some(active) = stale {
            tracing::debug!(
                session_id,
                window_start_ms = active.start_ms,
                "本地回放换窗口，先收掉旧转封装"
            );
            teardown(self.server.as_ref(), active).await;
            if self.closed.load(Ordering::SeqCst) {
                return Err(AppError::User("应用正在退出".into()));
            }
        }

        let _reservation = {
            let guard = self.current.lock().expect("本地回放状态被污染");
            let mut in_flight = self.in_flight.lock().expect("本地回放在途槽位被污染");
            let active_count = guard.len() + in_flight.len();
            if active_count >= MAX_ACTIVE {
                tracing::warn!(
                    session_id,
                    active = active_count,
                    limit = MAX_ACTIVE,
                    "本地回放被拒绝：并发已达上限"
                );
                return Err(AppError::User(format!(
                    "最多同时回放 {MAX_ACTIVE} 条，先停掉一条再开"
                )));
            }
            in_flight.insert(slot.clone());
            SlotReservation {
                in_flight: &self.in_flight,
                slot: slot.clone(),
            }
        };

        let (seek_ms, nominal_window_ms) = window_for(wanted, duration_ms);
        let ffmpeg = ffmpeg::binary();
        // 流拷贝会保留关键帧前卷。窗口的媒体时间零点要和原片首包对齐，
        // ffmpeg 的裁剪终点则仍按原来请求的范围计算。
        let start_ms = if seek_ms > 0 && !autorotate {
            probe_window_origin(&ffmpeg, &wanted_path, seek_ms)
                .await
                .filter(|origin| origin.abs_diff(seek_ms) < WINDOW_MS as u64 && *origin <= wanted)
                .unwrap_or(seek_ms)
                .max(0)
        } else {
            seek_ms
        };
        let window_ms = (seek_ms + nominal_window_ms - start_ms).max(1);
        let dir = self.root.join(format!("{}-{}", session_id, now_ms()));
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            tracing::warn!(session_id, dir = %dir.display(), error = %err, "本地回放：创建分片目录失败");
            AppError::from_io(err, &dir)
        })?;

        let mut child = match spawn_window(
            &ffmpeg,
            &wanted_path,
            &dir,
            seek_ms,
            nominal_window_ms,
            duration_ms,
            autorotate,
        ) {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(session_id, file = %path, error = %err, "本地回放：启动 ffmpeg 失败");
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(err);
            }
        };

        // 等第一个分片落盘再交给播放器，否则 hls.js 会拿到 404 的 m3u8。
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                tracing::info!(session_id, "本地回放：应用退出，取消在途启动");
                send_graceful(&mut child);
                let _ = wait_exit(&mut child, STOP_TIMEOUT).await;
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(AppError::User("应用正在退出".into()));
            }
            if crate::stream::playlist_has_media(&dir).await {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                tracing::warn!(session_id, code = ?status.code(), "本地回放：ffmpeg 在出片前退出");
                if let Err(err) = tokio::fs::remove_dir_all(&dir).await {
                    tracing::debug!(dir = %dir.display(), error = %err, "清理本地回放临时目录失败");
                }
                return Err(AppError::Ffmpeg(format!(
                    "本地回放启动失败（ffmpeg 退出码 {:?}）",
                    status.code()
                )));
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    session_id,
                    timeout_secs = READY_TIMEOUT.as_secs(),
                    "本地回放：等待首个分片超时"
                );
                send_graceful(&mut child);
                if wait_exit(&mut child, STOP_TIMEOUT).await.is_none() {
                    tracing::debug!(
                        session_id,
                        timeout_secs = STOP_TIMEOUT.as_secs(),
                        "等待本地回放 ffmpeg 退出超时"
                    );
                }
                if let Err(err) = tokio::fs::remove_dir_all(&dir).await {
                    tracing::debug!(dir = %dir.display(), error = %err, "清理本地回放临时目录失败");
                }
                return Err(AppError::User("本地回放启动超时".into()));
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        if self.closed.load(Ordering::SeqCst) {
            tracing::info!(session_id, "本地回放：分片就绪时应用已开始退出");
            send_graceful(&mut child);
            let _ = wait_exit(&mut child, STOP_TIMEOUT).await;
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(AppError::User("应用正在退出".into()));
        }

        let key = format!("play-{}-{}", session_id, now_ms());
        self.server.register(&key, dir.clone());
        tracing::info!(
            session_id,
            file = %path,
            seek_ms,
            start_ms,
            window_ms,
            dir = %dir.display(),
            "本地回放已就绪"
        );
        let group_id = session
            .group_id
            .clone()
            .unwrap_or_else(|| session.id.clone());
        let child = ManagedChild::new(child);
        {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            guard.insert(
                slot.clone(),
                Active {
                    key: key.clone(),
                    group_id,
                    dir,
                    child,
                    path: wanted_path,
                    duration_ms,
                    autorotate,
                    start_ms,
                    window_ms,
                    _media: media,
                },
            );
        }

        Ok(playback(
            self.server.playlist_url(&key),
            session_id,
            &title,
            duration_ms,
            start_ms,
            window_ms,
            wanted - start_ms,
        ))
    }

    /// 只停指定版本（删源时只停 source，不牵连正在播的 main/burn）。
    pub async fn stop_variant(&self, session_id: &str, variant: PlaybackVariant) {
        let _shutdown = self.shutdown_gate.read().await;
        let session_gate = self.session_gate(session_id);
        let _gate = session_gate.lock().await;
        let key = format!("{session_id}:{}", variant.slot());
        let removed = {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            guard.remove(&key)
        };
        if let Some(active) = removed {
            tracing::info!(session_id, variant = variant.slot(), "停止本地回放版本");
            teardown(self.server.as_ref(), active).await;
        }
    }

    /// 停止同一场录制（group）的所有本地回放；分割片段的回放共用一场媒体读锁。
    pub async fn stop_group(&self, group_id: &str) {
        let _shutdown = self.shutdown_gate.read().await;
        let removed = {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, active)| active.group_id == group_id)
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect::<Vec<_>>()
        };
        if removed.is_empty() {
            tracing::debug!(group_id, "停止同组本地回放：当前没有在放");
        } else {
            tracing::info!(group_id, count = removed.len(), "停止同组本地回放");
            join_all(
                removed
                    .into_iter()
                    .map(|active| teardown(self.server.as_ref(), active)),
            )
            .await;
        }
    }

    pub async fn stop(&self, session_id: &str) {
        let _shutdown = self.shutdown_gate.read().await;
        let session_gate = self.session_gate(session_id);
        let _gate = session_gate.lock().await;
        let removed = {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            let prefix = format!("{session_id}:");
            let keys: Vec<String> = guard
                .keys()
                .filter(|key| key.as_str() == session_id || key.starts_with(&prefix))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect::<Vec<_>>()
        };
        if removed.is_empty() {
            tracing::debug!(session_id, "停止本地回放：当前没有在放");
        } else {
            tracing::info!(session_id, count = removed.len(), "停止本地回放");
            join_all(
                removed
                    .into_iter()
                    .map(|active| teardown(self.server.as_ref(), active)),
            )
            .await;
        }
    }

    /// 退出前并行停掉全部回放，避免多路顺序收尾耗尽 15s 退出预算。
    pub async fn stop_all(&self) {
        // 先置退出标志，让正在等待首个分片的 open 在 120ms 内自行退出；
        // 再拿 shutdown_gate 写锁等待所有在途会话收敛，最后并行 teardown。
        self.closed.store(true, Ordering::SeqCst);
        let _gate = self.shutdown_gate.write().await;
        let all = {
            let mut guard = self.current.lock().expect("本地回放状态被污染");
            std::mem::take(&mut *guard)
        };
        if !all.is_empty() {
            tracing::info!(count = all.len(), "退出前停止全部本地回放");
        }
        join_all(
            all.into_values()
                .map(|active| teardown(self.server.as_ref(), active)),
        )
        .await;
    }
}

/// 左闭右开的窗口判定。
#[cfg(test)]
pub fn contains(start_ms: i64, window_ms: i64, position_ms: i64) -> bool {
    position_ms >= start_ms && position_ms < start_ms + window_ms
}

/// 播放器窗口命中判定：普通窗口保持左闭右开 `[start, start+window)`；
/// 已覆盖到片尾的尾窗右端闭合，允许精准 seek 到 `duration_ms` 时复用现有转封装。
pub fn window_contains(start_ms: i64, window_ms: i64, duration_ms: i64, position_ms: i64) -> bool {
    if position_ms < start_ms {
        return false;
    }
    let end_ms = start_ms.saturating_add(window_ms);
    if end_ms >= duration_ms {
        position_ms <= end_ms
    } else {
        position_ms < end_ms
    }
}

/// 算出窗口：比播放点提前 LEAD_MS，窗口长度 WINDOW_MS，末尾贴住录像结尾。
pub fn window_for(position_ms: i64, duration_ms: i64) -> (i64, i64) {
    let duration = duration_ms.max(0);
    let window_ms = if duration > 0 {
        WINDOW_MS.min(duration.max(1_000))
    } else {
        WINDOW_MS
    };
    let max_start = (duration - window_ms).max(0);
    let start = (position_ms.max(0) - LEAD_MS).clamp(0, max_start);
    (start, window_ms)
}

fn ffmpeg_window_duration_ms(start_ms: i64, window_ms: i64, duration_ms: i64) -> i64 {
    if duration_ms > 0 && start_ms.saturating_add(window_ms) >= duration_ms {
        window_ms.saturating_add(TAIL_WINDOW_MARGIN_MS)
    } else {
        window_ms
    }
}

/// 用与 HLS 转封装相同的输入定位和流选择读取首包的原片 PTS。
async fn probe_window_origin(ffmpeg: &str, path: &Path, seek_ms: i64) -> Option<i64> {
    let output = crate::process::media_probe(
        crate::process::background_async(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-copyts",
                "-start_at_zero",
                "-ss",
            ])
            .arg(format!("{:.3}", seek_ms as f64 / 1000.0))
            .arg("-i")
            .arg(path)
            .args([
                "-map",
                "0:V:0",
                "-map",
                "0:a:0?",
                "-c",
                "copy",
                "-frames:v",
                "1",
                "-frames:a",
                "1024",
                "-avoid_negative_ts",
                "disabled",
                "-f",
                "framecrc",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        WINDOW_ORIGIN_TIMEOUT,
    )
    .await
    .ok()?;
    if !output.status.success() {
        return None;
    }
    first_packet_ms(std::str::from_utf8(&output.stdout).ok()?)
}

fn first_packet_ms(framecrc: &str) -> Option<i64> {
    // framecrc 的包行依次为流编号、DTS、PTS 等，时间基在各流的 #tb 头。
    let mut time_bases = [None; 2];
    let mut first_pts = [None; 2];
    for line in framecrc.lines() {
        if let Some((index, ratio)) = line
            .strip_prefix("#tb ")
            .and_then(|line| line.split_once(':'))
        {
            let stream = index.parse::<usize>().ok()?;
            let (num, den) = ratio.trim().split_once('/')?;
            let scale = num.parse::<f64>().ok()? / den.parse::<f64>().ok()?;
            if !scale.is_finite() || scale <= 0.0 {
                return None;
            }
            *time_bases.get_mut(stream)? = Some(scale);
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            let mut columns = line.split(',').map(str::trim);
            let stream = columns.next()?.parse::<usize>().ok()?;
            let pts = columns.nth(1)?.parse::<i64>().ok()?;
            let scale = (*time_bases.get(stream)?)?;
            first_pts
                .get_mut(stream)?
                .get_or_insert((pts as f64 * scale * 1000.0).round() as i64);
        }
    }
    // 视频必须存在；时间零点取首个视频和音频呈现时间中的较早者。
    let video = first_pts[0]?;
    Some(first_pts[1].map_or(video, |audio| audio.min(video)))
}

fn spawn_window(
    ffmpeg: &str,
    path: &Path,
    dir: &Path,
    start_ms: i64,
    window_ms: i64,
    duration_ms: i64,
    autorotate: bool,
) -> Result<Child, AppError> {
    let mut command = crate::process::background_async(ffmpeg);
    let limit_ms = ffmpeg_window_duration_ms(start_ms, window_ms, duration_ms);
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("warning")
        .arg("-y");
    // -ss 放在 -i 前面：按关键帧快速定位，不用把前面整段解一遍。
    if start_ms > 0 {
        command
            .arg("-ss")
            .arg(format!("{:.3}", start_ms as f64 / 1000.0));
    }
    command
        .arg("-i")
        .arg(path)
        .arg("-t")
        .arg(format!("{:.3}", limit_ms as f64 / 1000.0))
        .arg("-map")
        .arg("0:V:0")
        .arg("-map")
        .arg("0:a:0?");
    if autorotate {
        // MPEG-TS 不携带容器的显示矩阵。仅对带旋转的录像应用 FFmpeg 的
        // 自动旋转，将显示方向编码进像素。逐段发布以便转码时尽快开始播放。
        command.args([
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-force_key_frames",
            "expr:gte(t,n_forced*2)",
            "-c:a",
            "copy",
        ]);
    } else {
        command.args(["-c", "copy"]);
    }
    command
        .arg("-f")
        .arg("hls")
        .arg("-hls_time")
        .arg("2")
        // 窗口内是点播：整套分片保留，播放器可以在窗口里自由拖动。
        // 用 mpegts 而不是 fmp4 —— ffmpeg 9 把 flv 文件转 fmp4 时会写出缺 tfhd
        // 的 moof，hls.js 直接 mediaSourceRequiresReset，实测不可用。
        .arg("-hls_playlist_type")
        .arg(if autorotate { "event" } else { "vod" })
        .arg("-hls_flags")
        .arg("independent_segments+temp_file")
        .arg("-hls_segment_filename")
        .arg(dir.join("seg_%05d.ts"))
        .arg(dir.join("index.m3u8"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AppError::FfmpegMissing
        } else {
            AppError::Ffmpeg(format!("启动本地回放失败：{err}"))
        }
    })?;
    crate::process::track_child(&child);
    Ok(child)
}

fn playback(
    url: String,
    session_id: &str,
    title: &str,
    duration_ms: i64,
    start_ms: i64,
    window_ms: i64,
    offset_ms: i64,
) -> Playback {
    Playback {
        url,
        session_id: session_id.to_string(),
        title: title.to_string(),
        duration_ms,
        start_ms,
        window_ms,
        lead_ms: LEAD_MS,
        offset_ms,
    }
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

/// 立即尝试删除一次目录；成功返回。失败时在后台做有界重试，不阻塞切窗/停播响应。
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

/// 收尾一个回放：先礼后兵，再注销 URL、删掉分片目录。
async fn teardown(server: &StreamServer, active: Active) {
    let child = active.child.take().await;
    if let Some(mut child) = child {
        send_graceful(&mut child);
        if wait_exit(&mut child, STOP_TIMEOUT).await.is_none() {
            tracing::debug!(session = %active.key, timeout_secs = STOP_TIMEOUT.as_secs(), "等待本地回放 ffmpeg 退出超时，继续清理");
        }
    }
    server.unregister(&active.key);
    cleanup_dir(active.dir, "本地回放分片目录").await;
}

// 换版沿用的是另一个文件的位置。按目标实测时长判断，在查找可复用的窗口前
// 回到片头，避免在短版本的 EOF 起播。普通定位仍可精确停在片尾。
fn playback_start_ms(position_ms: Option<i64>, duration_ms: i64, resume_variant: bool) -> i64 {
    let position = position_ms.unwrap_or(0);
    if resume_variant && position >= duration_ms {
        0
    } else {
        position.clamp(0, duration_ms)
    }
}

fn now_ms() -> i64 {
    crate::clock::now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_resume_requires_a_playable_position_but_seek_can_reach_the_end() {
        for duration in [16_021, 20_021, 210_000] {
            for position in [None, Some(-1), Some(0), Some(duration - 1)] {
                let expected = position.unwrap_or(0).max(0);
                assert_eq!(playback_start_ms(position, duration, true), expected);
                assert_eq!(playback_start_ms(position, duration, false), expected);
            }
            for position in [duration, duration + 1, duration + 6_000] {
                assert_eq!(playback_start_ms(Some(position), duration, false), duration);
                assert_eq!(playback_start_ms(Some(position), duration, true), 0);
            }
        }
        assert_eq!(playback_start_ms(Some(180_000), 210_000, true), 180_000);
        assert_eq!(playback_start_ms(Some(10), 0, true), 0);
    }

    #[tokio::test]
    async fn close_blocks_a_queued_replay_before_it_opens_the_file() {
        let root = tempfile::tempdir().unwrap();
        let player = LocalPlayer::new(root.path().to_owned(), StreamServer::start().await.unwrap());
        let db = Db::open(&root.path().join("test.db")).unwrap();
        let gate = player.shutdown_gate.read().await;
        let closing = player.stop_all();
        tokio::pin!(closing);
        assert!(futures_util::poll!(&mut closing).is_pending());
        let replay = player.open(&db, "missing", None, PlaybackVariant::Main, false);
        tokio::pin!(replay);
        assert!(futures_util::poll!(&mut replay).is_pending());
        drop(gate);
        closing.await;
        assert!(matches!(replay.await, Err(AppError::User(s)) if s == "应用正在退出"));
    }

    #[test]
    fn window_starts_a_bit_before_the_playhead() {
        // 10 分钟录像，从第 5 分钟开始看：窗口 4:15–7:15。
        let (start, len) = window_for(300_000, 600_000);
        assert_eq!(start, 255_000);
        assert_eq!(len, WINDOW_MS);
    }

    #[test]
    fn window_clamps_to_the_tail() {
        // 靠近结尾：窗口末尾贴住录像结尾，不越过。
        let (start, len) = window_for(595_000, 600_000);
        assert_eq!(start + len, 600_000);
        assert_eq!(start, 420_000);
    }

    #[test]
    fn window_starts_at_zero_near_the_head() {
        let (start, len) = window_for(5_000, 600_000);
        assert_eq!(start, 0);
        assert_eq!(len, WINDOW_MS);
    }

    #[test]
    fn short_recording_uses_the_whole_file() {
        let (start, len) = window_for(10_000, 42_000);
        assert_eq!(start, 0);
        assert_eq!(len, 42_000);
    }

    #[test]
    fn unknown_duration_falls_back_to_one_window() {
        let (start, len) = window_for(0, 0);
        assert_eq!(start, 0);
        assert_eq!(len, WINDOW_MS);
    }

    #[test]
    fn window_covers_a_half_open_range() {
        assert!(contains(255_000, WINDOW_MS, 255_000));
        assert!(contains(255_000, WINDOW_MS, 434_999));
        assert!(!contains(255_000, WINDOW_MS, 435_000));
        assert!(!contains(255_000, WINDOW_MS, 254_999));
    }

    #[test]
    fn tail_window_reuses_exact_duration_while_mid_window_keeps_half_open_boundary() {
        // 10 分钟录像：尾窗 [420_000, 600_000] 覆盖到片尾，精准 seek 到 duration_ms 应命中复用。
        assert!(window_contains(420_000, WINDOW_MS, 600_000, 600_000));
        assert!(window_contains(420_000, WINDOW_MS, 600_000, 599_999));
        assert!(!window_contains(420_000, WINDOW_MS, 600_000, 419_999));
        // 中间窗口 [255_000, 435_000) 未到片尾，右边界仍触发切窗重建。
        assert!(window_contains(255_000, WINDOW_MS, 600_000, 434_999));
        assert!(!window_contains(255_000, WINDOW_MS, 600_000, 435_000));
        // 短片整窗覆盖到片尾，同样允许右端闭区间。
        assert!(window_contains(0, 42_000, 42_000, 42_000));
    }

    #[tokio::test]
    async fn managed_child_reaps_natural_exit_without_teardown() {
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(unix)]
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let managed = ManagedChild::new(child);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if managed.is_reaped().await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("自然退出的子进程应在后台被及时回收，无需等待 teardown");
        assert!(managed.take().await.is_none());
    }

    #[tokio::test]
    async fn cleanup_retry_recovers_from_transient_failures_and_stays_bounded() {
        use std::sync::atomic::AtomicUsize;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("fragments");
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::fs::write(target.join("nested/seg.ts"), b"x").unwrap();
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
        assert!(!target.exists(), "重试成功后目录应不存在");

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
    fn tail_window_adds_margin_while_mid_window_stays_exact() {
        assert_eq!(ffmpeg_window_duration_ms(0, WINDOW_MS, 600_000), WINDOW_MS);
        assert_eq!(
            ffmpeg_window_duration_ms(420_000, WINDOW_MS, 600_000),
            WINDOW_MS + TAIL_WINDOW_MARGIN_MS
        );
        assert_eq!(
            ffmpeg_window_duration_ms(0, 76_766, 76_766),
            76_766 + TAIL_WINDOW_MARGIN_MS
        );
        assert_eq!(ffmpeg_window_duration_ms(0, WINDOW_MS, 0), WINDOW_MS);
    }

    #[test]
    fn packet_origin_uses_first_presentation_timestamp_across_streams() {
        let video = "#tb 0: 1/10240\n0, 253952, 256000, 1024, 8672, 0xfe890c15\n";
        let audio = "#tb 1: 1/48000\n1, 1189888, 1189888, 1024, 188, 0x6ddc55aa\n";
        assert_eq!(first_packet_ms(video), Some(25_000));
        assert_eq!(first_packet_ms(&format!("{video}{audio}")), Some(24_789));
        assert_eq!(first_packet_ms(audio), None);
        assert_eq!(first_packet_ms("#tb 0: 1/0\n0, 0, 0\n"), None);
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg"]
    async fn replay_window_uses_the_copied_keyframe_time_as_its_origin() {
        let root = tempfile::tempdir().unwrap();
        let clip = root.path().join("long-gop.mp4");
        let tools = ffmpeg::binary();
        assert!(Command::new(&tools)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-t",
                "210",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "125",
                "-keyint_min",
                "125",
                "-sc_threshold",
                "0",
            ])
            .arg(&clip)
            .status()
            .await
            .unwrap()
            .success());
        let db = Db::open(&root.path().join("playback.sqlite")).unwrap();
        let clip = clip.display().to_string().replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES ('r','bilibili','1','test',0,0);
             INSERT INTO record_session (id,room_id,started_at,status,file_path,duration_ms)
             VALUES ('s','r',1,'finished','{clip}',210000);"
        ))
        .unwrap();
        let player = LocalPlayer::new(
            root.path().join("cache"),
            StreamServer::start().await.unwrap(),
        );
        let first = player
            .open(&db, "s", Some(0), PlaybackVariant::Main, false)
            .await
            .unwrap();
        assert_eq!(first.start_ms + first.window_ms, 180_000);

        let tail = player
            .open(&db, "s", Some(180_000), PlaybackVariant::Main, false)
            .await
            .unwrap();
        assert_ne!(first.url, tail.url);
        assert_eq!(tail.start_ms, 25_000);
        assert_eq!(tail.offset_ms, 155_000);
        assert_eq!(tail.start_ms + tail.window_ms, 210_000);

        let resume = player
            .open(&db, "s", Some(185_000), PlaybackVariant::Main, false)
            .await
            .unwrap();
        assert_eq!(resume.url, tail.url);
        assert_eq!(resume.offset_ms, 160_000);

        let restart = player
            .open(&db, "s", Some(211_000), PlaybackVariant::Main, true)
            .await
            .unwrap();
        assert_ne!(restart.url, tail.url);
        assert_eq!((restart.start_ms, restart.offset_ms), (0, 0));
        player.stop("s").await;
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg"]
    async fn replay_calibrates_short_stored_duration_and_persists_it() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let clip = root.join("video.mp4");
        assert!(Command::new(ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=160x120:duration=5",
                "-c:v",
                "libx264",
            ])
            .arg(&clip)
            .status()
            .await
            .unwrap()
            .success());
        let database = root.join("local.sqlite");
        let db = Db::open(&database).unwrap();
        let clip_sql = clip.display().to_string().replace('\'', "''");
        // 模拟 R-01：库内按墙钟写入了非零但偏小的 2000ms，文件实际为 5000ms。
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('r','bilibili','1','test','a','t',0,0);
             INSERT INTO record_session (id,room_id,started_at,status,file_path,file_size,duration_ms) VALUES ('s','r',1,'finished','{clip_sql}',1000,2000);"
        ))
        .unwrap();
        let player = LocalPlayer::new(root.join("cache"), StreamServer::start().await.unwrap());
        // 登记时长只有 2 秒，3 秒在实测的 5 秒之内，换版不应跳回片头。
        let playback = player
            .open(&db, "s", Some(3_000), PlaybackVariant::Main, true)
            .await
            .unwrap();
        assert!(
            playback.duration_ms >= 4_500,
            "偏小的非零 duration_ms 必须按文件实际时长校准，实际={}",
            playback.duration_ms
        );
        assert_eq!(playback.start_ms + playback.offset_ms, 3_000);
        assert_eq!(playback.window_ms, playback.duration_ms);
        assert_eq!(
            db.get_session("s").unwrap().unwrap().duration_ms,
            playback.duration_ms,
            "主文件校准后的真实时长应持久化回数据库"
        );
        player.stop("s").await;
        std::fs::remove_dir_all(&root).ok();
    }
    #[tokio::test]
    #[ignore = "需要本机 FFmpeg"]
    async fn active_replay_holds_the_session_read_lock() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let clip = root.join("video.mp4");
        assert!(Command::new(ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=160x120",
                "-t",
                "2",
                "-c:v",
                "libx264"
            ])
            .arg(&clip)
            .status()
            .await
            .unwrap()
            .success());
        let database = root.join("local.sqlite");
        let db = Db::open(&database).unwrap();
        let clip_sql = clip.display().to_string().replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('r','bilibili','1','test','a','t',0,0);
             INSERT INTO record_session (id,room_id,started_at,status,file_path,file_size,duration_ms) VALUES ('s','r',1,'finished','{clip_sql}',1000,0);"
        ))
        .unwrap();
        let player = LocalPlayer::new(root.join("cache"), StreamServer::start().await.unwrap());
        let playback = player
            .open(&db, "s", Some(500), PlaybackVariant::Main, false)
            .await
            .unwrap();
        assert!(playback.url.contains("play-"));
        assert!(
            playback.duration_ms > 0,
            "duration_ms=0 时应从文件探测出真实时长"
        );
        assert!(
            db.session_media_lock("s")
                .unwrap()
                .try_write_owned()
                .is_err(),
            "回放期间删除/转封装必须拿不到写锁"
        );
        player.stop("s").await;
        assert!(
            db.session_media_lock("s")
                .unwrap()
                .try_write_owned()
                .is_ok(),
            "停止回放后写锁应立即可用"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    #[ignore = "需要本机 FFmpeg"]
    async fn local_hls_lifecycle() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let clip = root.join("video.mp4");
        assert!(Command::new(ffmpeg::binary())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=160x120",
                "-t",
                "2",
                "-c:v",
                "libx264"
            ])
            .arg(&clip)
            .status()
            .await
            .unwrap()
            .success());
        let database = root.join("local.sqlite");
        let db = Db::open(&database).unwrap();
        let clip_sql = clip.display().to_string().replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES ('r','bilibili','1','test','a','t',0,0);
             INSERT INTO record_session (id,room_id,started_at,status,file_path,file_size,duration_ms) VALUES ('s','r',1,'finished','{clip_sql}',1000,2000);"
        ))
        .unwrap();
        db.set_setting(crate::settings::KEY_MEDIA_ROOT, &root.to_string_lossy())
            .unwrap();
        db.relocate_portable_library(&root).unwrap();
        drop(db);
        let moved = root.with_file_name(uuid::Uuid::new_v4().to_string());
        std::fs::rename(&root, &moved).unwrap();
        let root = moved;
        let db = Db::open(&root.join("local.sqlite")).unwrap();
        db.relocate_portable_library(&root).unwrap();
        assert_eq!(
            Path::new(&crate::settings::load(&db).media_root)
                .canonicalize()
                .unwrap(),
            root.canonicalize().unwrap()
        );
        let settings = crate::settings::load(&db);
        let recorder = crate::recorder::Recorder::new(
            std::sync::Arc::new(db),
            PathBuf::from(&settings.media_root),
            None,
        );
        crate::settings::apply(&settings, &recorder);
        let parts = crate::filename::NameParts {
            platform_id: "test",
            platform: "test",
            host: "fixture",
            title: "moved",
            area: "test",
            room_key: "1",
            qn: 10000,
        };
        let new_clip = crate::recorder::session_path(
            &recorder.media_root(),
            &parts,
            1700000000,
            "mp4",
            &recorder.naming(),
        );
        std::fs::create_dir_all(new_clip.parent().unwrap()).unwrap();
        assert!(Command::new(ffmpeg::binary())
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(root.join("video.mp4"))
            .args(["-t", "1", "-c", "copy"])
            .arg(&new_clip)
            .status()
            .await
            .unwrap()
            .success());
        assert!(new_clip
            .canonicalize()
            .unwrap()
            .starts_with(root.canonicalize().unwrap()));
        assert!(new_clip.metadata().unwrap().len() > 0);
        drop(recorder);
        let db = Db::open(&root.join("local.sqlite")).unwrap();
        let player = LocalPlayer::new(root.join("cache"), StreamServer::start().await.unwrap());
        let opened = player
            .open(&db, "s", None, PlaybackVariant::Main, false)
            .await
            .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let playlist = http
            .get(&opened.url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let segment = playlist.lines().find(|s| s.ends_with(".ts")).unwrap();
        let url = reqwest::Url::parse(&opened.url)
            .unwrap()
            .join(segment)
            .unwrap();
        assert!(!http
            .get(url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            player
                .open(&db, "s", Some(500), PlaybackVariant::Main, false)
                .await
                .unwrap()
                .url,
            opened.url
        );
        player.stop("s").await;
        assert_eq!(
            http.get(&opened.url)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        assert!(std::fs::read_dir(root.join("cache"))
            .unwrap()
            .next()
            .is_none());
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stopping_other_session_does_not_block_on_unrelated_open_gate() {
        let root = tempfile::tempdir().unwrap();
        let player = LocalPlayer::new(
            root.path().join("cache"),
            StreamServer::start().await.unwrap(),
        );
        // 模拟会话 A 正在持锁启动 FFmpeg（最长可达 12 秒）
        let gate_a = player.session_gate("sess-a");
        let _held_a = gate_a.lock().await;

        let started = Instant::now();
        tokio::time::timeout(Duration::from_millis(500), player.stop("sess-b"))
            .await
            .expect("停止无关会话 sess-b 不应被 sess-a 的回放锁阻塞");
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_group_replay_releases_group_media_read_lock() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("test.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','t','t',0,0);
             INSERT INTO record_session(id,room_id,started_at,status,file_path,file_size,group_id)
             VALUES ('first','r',1,'finished','/tmp/a.mp4',1,NULL),
                    ('second','r',2,'finished','/tmp/b.mp4',1,'first');",
        )
        .unwrap();
        let player = LocalPlayer::new(
            root.path().join("cache"),
            StreamServer::start().await.unwrap(),
        );
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .unwrap();
        let play_dir = root.path().join("play");
        std::fs::create_dir_all(&play_dir).unwrap();
        player.current.lock().unwrap().insert(
            "first:main".into(),
            Active {
                key: "play-first".into(),
                group_id: "first".into(),
                dir: play_dir,
                child: ManagedChild::new(child),
                path: PathBuf::from("/tmp/a.mp4"),
                duration_ms: 1,
                autorotate: false,
                start_ms: 0,
                window_ms: 1,
                _media: db.use_media("first").unwrap(),
            },
        );
        assert!(
            db.session_media_lock("second")
                .unwrap()
                .try_write_owned()
                .is_err(),
            "同组任意片段回放都应持有整组媒体读锁"
        );
        player.stop_group("first").await;
        assert!(
            db.session_media_lock("second")
                .unwrap()
                .try_write_owned()
                .is_ok(),
            "停止同组回放后写锁必须立即可获取"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_active_replay_state_for_sleep_inhibit_polling() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::open(&root.path().join("test.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at)
             VALUES ('r','bilibili','1','https://live.bilibili.com/1','t','t',0,0);
             INSERT INTO record_session(id,room_id,started_at,status,file_path,file_size)
             VALUES ('s','r',1,'finished','/tmp/s.mp4',1);",
        )
        .unwrap();
        let player = LocalPlayer::new(
            root.path().join("cache"),
            StreamServer::start().await.unwrap(),
        );
        assert!(!player.is_active());
        assert_eq!(player.active_count(), 0);

        player.in_flight.lock().unwrap().insert("s:main".into());
        assert!(player.is_active(), "有在途转封装也应视为活跃");
        assert_eq!(player.active_count(), 1);
        player.in_flight.lock().unwrap().clear();
        assert!(!player.is_active(), "清空在途槽位后应恢复非活跃");

        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .unwrap();
        let play_dir = root.path().join("play");
        std::fs::create_dir_all(&play_dir).unwrap();
        player.current.lock().unwrap().insert(
            "s:main".into(),
            Active {
                key: "play-s".into(),
                group_id: "s".into(),
                dir: play_dir,
                child: ManagedChild::new(child),
                path: PathBuf::from("/tmp/s.mp4"),
                duration_ms: 1,
                autorotate: false,
                start_ms: 0,
                window_ms: 1,
                _media: db.use_media("s").unwrap(),
            },
        );
        assert!(player.is_active(), "有在放槽位应视为活跃");
        assert_eq!(player.active_count(), 1);
        player.stop("s").await;
        assert!(!player.is_active());
        assert_eq!(player.active_count(), 0);
    }
}
