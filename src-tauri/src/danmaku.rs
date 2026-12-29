//! 弹幕子系统（M3）：每个房间一条 B 站 WS 连接，扇出给「录制落盘」与「观看实时渲染」。
//!
//! 设计要点（docs/09、docs/19 §3）：
//! - 一房间一条连接：录制和最多 4 个观看格共享同一条 WS，避免被平台限流；
//! - 录制侧写 JSONL（与视频同名），时间基准是「写入时的本地单调时钟 - 本文件打开时刻」，
//!   不用平台时间戳（跨时区/休眠必然错位）；
//! - 观看侧每 200ms 合并成一批走 Tauri 事件，前端 Canvas 按批渲染；
//! - 单房间每秒最多处理 200 条，超出丢弃并计数，宁丢不卡。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use omnirec_ipc::{DanmakuBatch, DanmakuEmote, DanmakuMessage, RoomRecord, SuperChatInfo};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::jce;
use crate::platform::http;
use crate::proxy::websocket::{OpenError as WsOpenError, TlsMode};
use crate::proxy::{Blocked, Purpose, Route, Target};

/// 实时弹幕事件名：前端按房间和本次打开的观看标识分发。
pub const EVENT_DANMAKU_BATCH: &str = "danmaku://batch";
/// 弹幕连接状态失效事件：状态变化时广播快照，前端收到后调用
/// `danmaku_connection_status` 刷新单房状态。
pub const EVENT_DANMAKU_CONNECTION: &str = "danmaku://connection";

const API: &str = "https://api.live.bilibili.com";
const REFERER: &str = "https://live.bilibili.com/";
const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
const WWW_REFERER: &str = "https://www.bilibili.com/";
const FALLBACK_HOST: &str = "broadcastlv.chat.bilibili.com";
const HEARTBEAT: Duration = Duration::from_secs(30);
const BATCH_WINDOW: Duration = Duration::from_millis(200);
/// 弹幕批次日志的汇总周期。每 200ms 一批，逐批打印会轻易写满当日日志额度。
const BATCH_LOG_INTERVAL: Duration = Duration::from_secs(60);
const MAX_PER_SECOND: u32 = 200;
/// 读空闲超过 90 秒即判定连接假死：TCP 半开时 ws.next() 可能永远不返回。
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const IDLE_CHECK: Duration = Duration::from_secs(15);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// 弹幕 WebSocket 建连/发包的统一步骤超时（与虎牙、抖音对齐）。
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// 连续失败这么多次就丢弃 token，重新向平台申请。
const TOKEN_FAILURES: u32 = 5;
/// B 站 op=8 鉴权被拒的错误前缀：一旦命中立即作废当前 token，不拿失效 token 傻重试。
const AUTH_REJECTED_PREFIX: &str = "弹幕认证被拒";
/// 解压递归的深度上限，防止坏包把栈打爆。
const MAX_DEPTH: usize = 3;

type WsStream = crate::proxy::websocket::WsStream;

/// 单个房间的弹幕连接状态快照。`state` 取值：
/// `connecting` / `connected` / `reconnecting` / `blocked` / `stopped`。
/// 代理配置错误或目标受限时进入 `blocked`，`code` 携带 proxy_config /
/// proxy_restricted / proxy_unavailable 等原因，不再空转重连。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DanmakuStatus {
    pub room_id: String,
    pub platform: String,
    pub state: String,
    pub code: Option<String>,
    pub message: Option<String>,
    pub refs: u32,
    pub writers: u32,
    pub dropped: u32,
    pub updated_at_ms: i64,
}

/// 房间级弹幕扇出：refs 归零即断开连接。
pub struct DanmakuHub {
    app: AppHandle,
    rooms: Mutex<HashMap<String, Arc<RoomConn>>>,
}

struct RoomConn {
    room: RoomRecord,
    refs: AtomicUsize,
    /// 0 表示仅录制，没有观看者。同一房间最多有一个观看槽位。
    view_generation: AtomicU64,
    closed: AtomicBool,
    writers: Mutex<Vec<Arc<RecordWriter>>>,
    dropped: AtomicU32,
    batch_log: Mutex<BatchMeter>,
    status: Mutex<RoomStatus>,
    /// 手动重试/重检/恢复唤醒同一连接任务；只保存一个许可，避免空转。
    wake: tokio::sync::Notify,
    /// 引用归零或退出时唤醒正在建连/等待的任务。
    closed_notify: tokio::sync::Notify,
    started: Instant,
    /// 本接收实例的随机标识，与递增序号拼成每条收到消息的 `rid`。
    receive_id: String,
    next_seq: AtomicU64,
    /// 建连时刻的 Unix 毫秒基准，加单调经过量得到收到消息的绝对 `rx`。
    started_wall_ms: i64,
    /// 是否已成功建立过连接；首次建连前的失败重试不算断线。
    ever_connected: AtomicBool,
}

struct RoomStatus {
    state: String,
    code: Option<String>,
    message: Option<String>,
    updated_at_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn clip_status_message(raw: &str) -> String {
    let single_line = raw.replace(['\r', '\n'], " ");
    let mut out: String = single_line.chars().take(240).collect();
    if single_line.chars().count() > 240 {
        out.push('…');
    }
    out
}

/// 弹幕批次日志的计数器：按周期汇总，而不是每批打一行。
struct BatchMeter {
    last: Instant,
    batches: u64,
    messages: u64,
}

impl BatchMeter {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            batches: 0,
            messages: 0,
        }
    }

    /// 记一批；到达汇总周期时返回 (批次数, 消息数) 并清零窗口。
    fn record(&mut self, messages: usize, now: Instant) -> Option<(u64, u64)> {
        self.batches += 1;
        self.messages += messages as u64;
        if now.saturating_duration_since(self.last) < BATCH_LOG_INTERVAL {
            return None;
        }
        self.last = now;
        Some((
            std::mem::take(&mut self.batches),
            std::mem::take(&mut self.messages),
        ))
    }
}

impl RoomConn {
    fn new(room: RoomRecord) -> Self {
        let now = Instant::now();
        let started_wall_ms = crate::clock::media_ms();
        Self {
            room,
            refs: AtomicUsize::new(0),
            view_generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            writers: Mutex::new(Vec::new()),
            dropped: AtomicU32::new(0),
            batch_log: Mutex::new(BatchMeter::new(now)),
            status: Mutex::new(RoomStatus {
                state: "connecting".into(),
                code: None,
                message: None,
                updated_at_ms: now_ms(),
            }),
            wake: tokio::sync::Notify::new(),
            closed_notify: tokio::sync::Notify::new(),
            started: now,
            receive_id: uuid::Uuid::new_v4().to_string(),
            next_seq: AtomicU64::new(0),
            started_wall_ms,
            ever_connected: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> DanmakuStatus {
        let (state, code, message, updated_at_ms) = {
            let status = self.status.lock().expect("弹幕状态被污染");
            (
                status.state.clone(),
                status.code.clone(),
                status.message.clone(),
                status.updated_at_ms,
            )
        };
        let writers = self
            .writers
            .lock()
            .expect("弹幕写入器被污染")
            .len()
            .min(u32::MAX as usize) as u32;
        DanmakuStatus {
            room_id: self.room.id.clone(),
            platform: self.room.platform.clone(),
            state,
            code,
            message,
            refs: self.refs.load(Ordering::SeqCst).min(u32::MAX as usize) as u32,
            writers,
            dropped: self.dropped.load(Ordering::Relaxed),
            updated_at_ms,
        }
    }

    /// 状态变化才 emit，避免批次/重试等待期间刷事件；载荷不带任何 URL、Cookie 或签名。
    fn set_status(&self, app: &AppHandle, state: &str, code: Option<&str>, message: Option<&str>) {
        if self.update_status(state, code, message) {
            let _ = app.emit(EVENT_DANMAKU_CONNECTION, self.snapshot());
        }
    }

    /// 更新状态并通知各写入器；状态锁在通知前释放，避免与挂载/写入互锁。
    fn update_status(&self, state: &str, code: Option<&str>, message: Option<&str>) -> bool {
        let changed = {
            let mut status = self.status.lock().expect("弹幕状态被污染");
            let next_message = message.map(clip_status_message);
            let changed = status.state != state
                || status.code.as_deref() != code
                || status.message != next_message;
            if changed {
                status.state = state.to_string();
                status.code = code.map(str::to_string);
                status.message = next_message;
                status.updated_at_ms = now_ms();
            }
            changed
        };
        if changed {
            if state == "connected" {
                self.ever_connected.store(true, Ordering::Release);
            }
            self.notify_writers(state);
        }
        changed
    }

    /// 先拷贝写入器列表再逐个通知，不持 writers 锁调写入器，避免与 fan_out/finish 互锁。
    fn notify_writers(&self, state: &str) {
        let writers = self.writers.lock().expect("弹幕写入器被污染").clone();
        let established = self.ever_connected.load(Ordering::Acquire);
        for writer in writers {
            writer.observe_connection(state, established);
        }
    }

    /// 新挂载的写入器继承当前连接状态；已建过连且此刻离线时从挂载时刻计中断。
    fn track_writer(&self, writer: &RecordWriter) {
        let state = self.status.lock().expect("弹幕状态被污染").state.clone();
        writer.observe_connection(&state, self.ever_connected.load(Ordering::Acquire));
    }

    /// 记录一批弹幕；每 60 秒最多输出一行汇总。
    fn note_batch(&self, messages: usize) {
        let window = {
            let mut meter = self.batch_log.lock().expect("弹幕批次统计被污染");
            meter.record(messages, Instant::now())
        };
        if let Some((batches, messages)) = window {
            tracing::debug!(
                room = %self.room.room_key,
                batches,
                messages,
                dropped_total = self.dropped.load(Ordering::Relaxed),
                "弹幕批量下发汇总（60 秒）"
            );
        }
    }

    /// 每次实际接收分配唯一 rid 和同一 rx，同一事件分给所有写入器时保持一致。
    fn fan_out(&self, message: &DanmakuMessage) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let rid = format!("{}:{seq}", self.receive_id);
        let rx = self.started_wall_ms + self.started.elapsed().as_millis() as i64;
        let writers = self.writers.lock().expect("弹幕写入器被污染");
        // 最多一个正式写入器和一个升档试录。只在短暂交接期记录两边实际保存的交集。
        let mut primary = false;
        for (i, writer) in writers.iter().enumerate() {
            let saved = writer.push(message, &rid, rx);
            if i == 0 {
                primary = saved;
            } else if saved {
                let mut inner = writer.inner.lock().expect("弹幕文件被污染");
                if primary {
                    inner.shared.push((rid.clone(), rx));
                } else {
                    inner.sole.push((rid.clone(), rx, message.clone()));
                }
            }
        }
    }

    fn flush_writers(&self) {
        let writers = self.writers.lock().expect("弹幕写入器被污染");
        for writer in writers.iter() {
            writer.flush_pending();
        }
    }

    /// 交接边界：与 fan_out 共用写入器列表互斥，只按写入器身份停止继续投递；
    /// 不在这里 flush/close，文件收尾由持有该写入器的旧任务完成。
    fn detach_writer(&self, writer: &Arc<RecordWriter>) -> bool {
        let mut writers = self.writers.lock().expect("弹幕写入器被污染");
        let before = writers.len();
        writers.retain(|item| !Arc::ptr_eq(item, writer));
        writers.len() != before
    }
}

/// 按连接身份释放一次引用；只影响 map 中仍是同一个连接的项，晚到的旧写入器
/// 不能释放同号新连接。返回 (连接, 是否已移除)。
fn release_conn_ref(
    rooms: &Mutex<HashMap<String, Arc<RoomConn>>>,
    room_id: &str,
    conn: &Arc<RoomConn>,
) -> Option<(Arc<RoomConn>, bool)> {
    let mut map = rooms.lock().expect("弹幕房间表被污染");
    if !map
        .get(room_id)
        .is_some_and(|current| Arc::ptr_eq(current, conn))
    {
        return None;
    }
    if conn.refs.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let previous = conn.refs.fetch_sub(1, Ordering::SeqCst);
    if previous <= 1 {
        conn.closed.store(true, Ordering::SeqCst);
        conn.wake.notify_one();
        conn.closed_notify.notify_one();
        map.remove(room_id);
        Some((conn.clone(), true))
    } else {
        Some((conn.clone(), false))
    }
}

impl DanmakuHub {
    pub fn new(app: AppHandle) -> Arc<Self> {
        Arc::new(Self {
            app,
            rooms: Mutex::new(HashMap::new()),
        })
    }

    /// 增加一个消费者（录制或观看）；第一个消费者负责拉起连接。
    pub fn retain(&self, room: &RoomRecord, view_generation: Option<u64>) {
        if !supports(room) {
            return;
        }
        let (conn, created) = {
            let mut rooms = self.rooms.lock().expect("弹幕房间表被污染");
            let (conn, created) = if let Some(conn) = rooms.get(&room.id) {
                conn.refs.fetch_add(1, Ordering::SeqCst);
                (conn.clone(), false)
            } else {
                let conn = Arc::new(RoomConn::new(room.clone()));
                conn.refs.store(1, Ordering::SeqCst);
                rooms.insert(room.id.clone(), conn.clone());
                (conn, true)
            };
            if let Some(generation) = view_generation {
                conn.view_generation.store(generation, Ordering::SeqCst);
            }
            (conn, created)
        };
        self.emit_status(&conn);
        if created {
            let app = self.app.clone();
            let handle = conn;
            let room_id = room.id.clone();
            tauri::async_runtime::spawn(crate::proxy::notice::with_rooms(
                vec![room_id],
                async move {
                    run_room(app, handle).await;
                },
            ));
        }
    }

    fn emit_status(&self, conn: &RoomConn) {
        let _ = self.app.emit(EVENT_DANMAKU_CONNECTION, conn.snapshot());
    }

    /// 释放一个消费者；归零时让连接任务自行退出。
    pub fn release(&self, room_id: &str, view_generation: Option<u64>) {
        let (held, removed) = {
            let mut rooms = self.rooms.lock().expect("弹幕房间表被污染");
            let Some(conn) = rooms.get(room_id) else {
                return;
            };
            if let Some(generation) = view_generation {
                if conn
                    .view_generation
                    .compare_exchange(generation, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return;
                }
            }
            let previous = conn.refs.fetch_sub(1, Ordering::SeqCst);
            if previous <= 1 {
                conn.closed.store(true, Ordering::SeqCst);
                conn.wake.notify_one();
                conn.closed_notify.notify_one();
                (rooms.remove(room_id), true)
            } else {
                (Some(conn.clone()), false)
            }
        };
        if let Some(conn) = held {
            if removed {
                conn.set_status(&self.app, "stopped", None, None);
            } else {
                self.emit_status(&conn);
            }
        }
    }

    /// 录制开始时挂一个 JSONL 写入器；同时自动 retain。
    pub fn attach_record(
        &self,
        room: &RoomRecord,
        path: &Path,
        rules: RecordRules,
    ) -> Option<Arc<RecordWriter>> {
        if !supports(room) {
            return None;
        }
        self.retain(room, None);
        let writer = match RecordWriter::new(path, rules) {
            Ok(writer) => writer,
            Err(err) => {
                tracing::warn!(
                    room = %room.room_key,
                    path = %path.display(),
                    %err,
                    "弹幕文件创建失败，本场不记录弹幕"
                );
                // retain 已经加过引用，创建失败必须释放，否则这个房间的 WS 永远不关。
                self.release(&room.id, None);
                return None;
            }
        };
        let conn = {
            let rooms = self.rooms.lock().expect("弹幕房间表被污染");
            let Some(conn) = rooms.get(&room.id) else {
                drop(rooms);
                // 并发 shutdown/release 移除房间时先关闭并清理新建的 0 字节文件，避免媒体目录留空 .jsonl。
                let (finished_path, count) = writer.finish();
                if count == 0 {
                    let _ = std::fs::remove_file(&finished_path);
                }
                self.release(&room.id, None);
                return None;
            };
            {
                let mut writers = conn.writers.lock().expect("弹幕写入器被污染");
                writer.bind_connection(conn);
                conn.track_writer(&writer);
                writers.push(writer.clone());
            }
            conn.clone()
        };
        self.emit_status(&conn);
        Some(writer)
    }

    // 与 fan_out 共用互斥边界，确认归属后立刻停止向旧侧写入，引用计数仍由 detach 释放。
    pub(crate) fn handoff(&self, room_id: &str, new: &Arc<RecordWriter>, start: Option<i64>) {
        let rooms = self.rooms.lock().expect("弹幕房间表被污染");
        let Some(room) = rooms.get(room_id) else {
            return;
        };
        let mut writers = room.writers.lock().expect("弹幕写入器被污染");
        if writers.len() == 2 && Arc::ptr_eq(new, &writers[1]) {
            new.resolve_trial(&writers[0], start);
            writers.remove(if start.is_some() { 0 } else { 1 });
        }
    }
    /// 交接边界：只按写入器身份停止向旧场投递并释放其所属连接引用（恰好一次），
    /// 不执行 flush/close。文件刷新、关闭、校验与归档由旧任务在后台完成。
    pub(crate) fn detach_capture(&self, room_id: &str, writer: &Arc<RecordWriter>) -> bool {
        let Some(conn) = writer.take_connection() else {
            return false;
        };
        let removed = conn.detach_writer(writer);
        self.release_connection(room_id, &conn);
        removed
    }

    fn release_connection(&self, room_id: &str, conn: &Arc<RoomConn>) {
        if let Some((conn, removed)) = release_conn_ref(&self.rooms, room_id, conn) {
            if removed {
                conn.set_status(&self.app, "stopped", None, None);
            } else {
                self.emit_status(&conn);
            }
        }
    }

    /// 录制结束：flush + 关闭文件，返回 (路径, 条数)。
    pub fn detach_record(
        &self,
        room_id: &str,
        writer: &Arc<RecordWriter>,
    ) -> Option<(PathBuf, u64)> {
        let attachment = writer.take_connection();
        if let Some(conn) = attachment.as_ref() {
            conn.detach_writer(writer);
        }
        let result = writer.finish();
        if let Some(conn) = attachment.as_ref() {
            self.release_connection(room_id, conn);
        }
        // 整场没有留下任何一条事件时 finish 已删掉空文件，这里返回 None，
        // 调用方就不会把一条不存在的路径写进数据库。
        if result.1 == 0 {
            None
        } else {
            Some(result)
        }
    }

    /// 查询一个房间当前的弹幕连接状态；未接入或引用归零后返回 None。
    pub fn status(&self, room_id: &str) -> Option<DanmakuStatus> {
        let conn = self
            .rooms
            .lock()
            .expect("弹幕房间表被污染")
            .get(room_id)
            .cloned()?;
        Some(conn.snapshot())
    }

    /// 退出应用：断开所有连接并保证 JSONL 落盘。
    pub fn shutdown_all(&self) {
        let conns: Vec<Arc<RoomConn>> = {
            let mut rooms = self.rooms.lock().expect("弹幕房间表被污染");
            rooms.drain().map(|(_, conn)| conn).collect()
        };
        for conn in conns {
            conn.closed.store(true, Ordering::SeqCst);
            conn.wake.notify_one();
            conn.closed_notify.notify_one();
            conn.set_status(&self.app, "stopped", None, None);
            let writers = conn.writers.lock().expect("弹幕写入器被污染");
            for writer in writers.iter() {
                writer.finish();
            }
        }
    }
}

/// 弹幕连接与平台身份确认分开表示。未确认身份仍是正常的已连接状态。
pub fn danmaku_connection_code(status: Option<&DanmakuStatus>) -> &'static str {
    match status {
        None => "disconnected",
        Some(status) => match status.state.as_str() {
            "connected"
                if status.platform == "huya"
                    && status.code.as_deref() == Some("identity_unconfirmed") =>
            {
                "connected_unverified"
            }
            "connected" => "connected",
            "stopped" => "disconnected",
            "blocked" => match status.code.as_deref() {
                Some("proxy_config") => "proxy_config",
                Some("proxy_restricted") => "proxy_restricted",
                _ => "proxy_unavailable",
            },
            _ => "connecting",
        },
    }
}

/// 查询单房弹幕连接状态。返回：
/// `connected` / `connected_unverified` / `connecting` / `disconnected` /
/// `proxy_config` / `proxy_restricted` / `proxy_unavailable`。
#[tauri::command]
pub fn danmaku_connection_status(
    room_id: String,
    state: tauri::State<'_, crate::state::AppState>,
) -> String {
    if state
        .db
        .get_room(&room_id)
        .ok()
        .flatten()
        .is_some_and(|r| !supports(&r))
    {
        return "unsupported".into();
    }
    danmaku_connection_code(state.danmaku.status(&room_id).as_ref()).to_string()
}

pub(crate) fn unsupported() -> crate::error::AppError {
    crate::error::AppError::Platform {
        code: "capability_unsupported",
        message: "SOOP 不支持弹幕".into(),
    }
}

pub(crate) fn require_session(db: &crate::db::Db, id: &str) -> Result<(), crate::error::AppError> {
    if let Some(session) = db.get_session(id)? {
        if db
            .get_room(&session.room_id)?
            .is_some_and(|r| !supports(&r))
        {
            return Err(unsupported());
        }
    }
    Ok(())
}

/// 是否已有该平台的弹幕接入（M3 B 站；M7.3 起加斗鱼、虎牙）。
pub fn supports(room: &RoomRecord) -> bool {
    matches!(
        room.platform.as_str(),
        "bilibili" | "douyu" | "huya" | "douyin"
    )
}

/// 录像侧的事件过滤规则；聊天弹幕与未知类型永远保留。
#[derive(Debug, Clone, Copy)]
pub struct RecordRules {
    pub gift: bool,
    pub super_chat: bool,
    pub guard: bool,
}

impl RecordRules {
    pub fn new(gift: bool, super_chat: bool, guard: bool) -> Self {
        Self {
            gift,
            super_chat,
            guard,
        }
    }

    fn allows(&self, kind: &str) -> bool {
        match kind {
            "gift" => self.gift,
            "super_chat" => self.super_chat,
            "guard" => self.guard,
            // chat 以及后续新增的事件类型默认保留，避免升级后静默丢数据。
            _ => true,
        }
    }
}

impl Default for RecordRules {
    fn default() -> Self {
        Self::new(true, true, true)
    }
}

/// 单个录制会话的 JSONL 写入器。
///
/// 时间基准取「写入时刻 - 文件打开时刻」，与 ffmpeg 启动基本同刻，
/// 因此偏移可直接当视频时间轴使用。
pub struct RecordWriter {
    rules: RecordRules,
    inner: Mutex<WriterInner>,
    /// 本写入器挂载的连接身份；交接时按身份取走并恰好释放一次引用。
    attachment: Mutex<Option<std::sync::Weak<RoomConn>>>,
}

struct WriterInner {
    file: Option<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
    /// 与本文件第一条时间轴对应的 Unix 毫秒；用于把整场 JSONL 按片段切分。
    started_wall_ms: i64,
    count: u64,
    /// 写失败次数。磁盘满/权限异常时不能静默少行，至少要在日志里留下证据。
    write_errors: u64,
    /// 上次落盘时刻：慢速聊天室可能几分钟都攒不满 50 条，不能只靠条数触发。
    flushed_at: Instant,
    /// 本场录制期间弹幕连接断开的累计时长。
    conn: ConnGap,
    shared: Vec<(String, i64)>,
    sole: Vec<(String, i64, DanmakuMessage)>,
    excluded: std::collections::HashSet<String>,
}

/// 录制期间弹幕连接断开时长；首次建连前的等待/失败重试不算中断。
#[derive(Default)]
struct ConnGap {
    down_since: Option<Instant>,
    total: Duration,
}

impl ConnGap {
    fn observe(&mut self, state: &str, established: bool, now: Instant) {
        match state {
            "connected" | "stopped" => self.settle(now),
            _ if established && self.down_since.is_none() => self.down_since = Some(now),
            _ => {}
        }
    }

    fn settle(&mut self, now: Instant) {
        if let Some(since) = self.down_since.take() {
            self.total += now.saturating_duration_since(since);
        }
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        let running = self
            .down_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        (self.total + running).as_millis() as u64
    }
}

impl RecordWriter {
    fn new(path: &Path, rules: RecordRules) -> std::io::Result<Arc<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::File::create_new(path)?;
        let started_wall_ms = crate::clock::media_ms();
        Ok(Arc::new(Self {
            rules,
            inner: Mutex::new(WriterInner {
                file: Some(std::io::BufWriter::new(file)),
                path: path.to_path_buf(),
                started_wall_ms,
                count: 0,
                write_errors: 0,
                flushed_at: Instant::now(),
                conn: ConnGap::default(),
                shared: Vec::new(),
                sole: Vec::new(),
                excluded: Default::default(),
            }),
            attachment: Mutex::new(None),
        }))
    }

    fn bind_connection(&self, conn: &Arc<RoomConn>) {
        *self.attachment.lock().expect("弹幕连接归属被污染") = Some(Arc::downgrade(conn));
    }

    fn take_connection(&self) -> Option<Arc<RoomConn>> {
        self.attachment
            .lock()
            .expect("弹幕连接归属被污染")
            .take()
            .and_then(|weak| weak.upgrade())
    }

    fn push(&self, message: &DanmakuMessage, rid: &str, rx: i64) -> bool {
        if !self.rules.allows(&message.kind) {
            return false;
        }
        let mut inner = self.inner.lock().expect("弹幕文件被污染");
        let offset = (rx - inner.started_wall_ms).max(0);
        // 先把文件取出再写：BufWriter 借用整个 inner 时无法同时改 count。
        let Some(mut file) = inner.file.take() else {
            return false;
        };
        let mut line = json!({
            "t": offset,
            "rid": rid,
            "rx": rx,
            "k": message.kind,
            "c": message.content,
            "col": message.color,
        });
        // user 为空时不写 u 字段；普通聊天在 accept 里已清空，礼物/SC/上舰保留发送者。
        if let Some(user) = message
            .user
            .as_deref()
            .filter(|user| !user.trim().is_empty())
        {
            line["u"] = json!(user);
        }
        // 只给顶部/底部固定弹幕写 p，滚动弹幕不增加体积；回放默认 scroll。
        if message.position != "scroll" {
            line["p"] = json!(message.position);
        }
        // 表情弹幕仍保留 c 作为回退文字；e 让录像回放也能还原图片。
        // 新格式写数组，以支持一条弹幕里的多个内联小表情；旧录像的单个对象仍可读。
        if !message.emotes.is_empty() {
            if let Ok(value) = serde_json::to_value(&message.emotes) {
                line["e"] = value;
            }
        }
        // SC 卡片样式也写入录像，回放时才能按 B 站原版配色/头像/背景还原。
        if let Some(super_chat) = &message.super_chat {
            if let Ok(value) = serde_json::to_value(super_chat) {
                line["sc"] = value;
            }
        }
        let before = inner.count;
        match writeln!(file, "{line}") {
            Ok(()) => {
                inner.count += 1;
                if inner.count.is_multiple_of(50)
                    || inner.flushed_at.elapsed() >= Duration::from_secs(1)
                {
                    if let Err(err) = file.flush() {
                        inner.write_errors += 1;
                        tracing::warn!(
                            file = %inner.path.display(),
                            %err,
                            errors = inner.write_errors,
                            "弹幕文件落盘失败，可能有弹幕未写入"
                        );
                    }
                    inner.flushed_at = Instant::now();
                }
            }
            Err(err) => {
                let first = inner.write_errors == 0;
                inner.write_errors += 1;
                if first || inner.write_errors.is_multiple_of(100) {
                    tracing::warn!(
                        file = %inner.path.display(),
                        %err,
                        errors = inner.write_errors,
                        "弹幕写入失败，可能有弹幕未写入"
                    );
                }
            }
        }
        inner.file = Some(file);
        inner.count > before
    }

    /// 本文件 t=0 对应的 Unix 毫秒，供分割录制按时间切片。
    pub(crate) fn excluded(&self) -> std::collections::HashSet<String> {
        self.inner.lock().expect("弹幕文件被污染").excluded.clone()
    }
    fn resolve_trial(&self, old: &Self, start: Option<i64>) {
        self.flush_pending();
        old.flush_pending();
        let mut trial = self.inner.lock().expect("弹幕文件被污染");
        if let Some(start) = start {
            let mut previous = old.inner.lock().expect("弹幕文件被污染");
            for (rid, rx) in std::mem::take(&mut trial.shared) {
                if rx >= start && trial.write_errors == 0 {
                    previous.excluded.insert(rid);
                } else {
                    trial.excluded.insert(rid);
                }
            }
            trial.sole.clear();
        } else {
            for (rid, rx, msg) in std::mem::take(&mut trial.sole) {
                old.push(&msg, &rid, rx);
            }
        }
    }
    pub fn started_epoch_ms(&self) -> i64 {
        self.inner
            .lock()
            .map(|inner| inner.started_wall_ms)
            .unwrap_or(0)
    }

    /// 由连接状态变化调用：只有建立过连接后离开 connected 才累计中断。
    fn observe_connection(&self, state: &str, established: bool) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.file.is_some() {
            inner.conn.observe(state, established, Instant::now());
        }
    }

    /// 本场写入失败次数；finish/detach 后仍可查询。
    pub(crate) fn write_errors(&self) -> u64 {
        self.inner
            .lock()
            .map(|inner| inner.write_errors)
            .unwrap_or(0)
    }

    /// 本场弹幕连接累计中断毫秒；finish 后冻结。
    pub(crate) fn interrupted_ms(&self) -> u64 {
        self.inner
            .lock()
            .map(|inner| inner.conn.elapsed_ms(Instant::now()))
            .unwrap_or(0)
    }

    /// 把 BufWriter 里的残余行立刻落盘；批次 flush 每 200ms 调一次。
    pub fn flush_pending(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(file) = inner.file.as_mut() {
                if let Err(err) = file.flush() {
                    inner.write_errors += 1;
                    tracing::warn!(
                        file = %inner.path.display(),
                        %err,
                        errors = inner.write_errors,
                        "弹幕文件 flush 失败"
                    );
                }
            }
        }
    }

    pub fn finish(&self) -> (PathBuf, u64) {
        let mut inner = self.inner.lock().expect("弹幕文件被污染");
        // 收尾即冻结仍在进行的断线计时，detach 后 interrupted_ms 不再增长。
        inner.conn.settle(Instant::now());
        if let Some(mut file) = inner.file.take() {
            if let Err(err) = file.flush() {
                inner.write_errors += 1;
                tracing::warn!(
                    file = %inner.path.display(),
                    %err,
                    errors = inner.write_errors,
                    "弹幕文件收尾 flush 失败"
                );
            }
        }
        if inner.write_errors > 0 {
            tracing::warn!(
                file = %inner.path.display(),
                errors = inner.write_errors,
                lines = inner.count,
                "本场弹幕存在写入失败，文件可能不完整"
            );
        }
        // 没有事件就不要在媒体目录里留一个 0 字节的 .jsonl。
        if inner.count == 0 {
            let _ = std::fs::remove_file(&inner.path);
            let _ = std::fs::remove_file(crate::postprocess::danmaku_profile_path(&inner.path));
        }
        (inner.path.clone(), inner.count)
    }
}

impl Drop for RecordWriter {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(mut file) = inner.file.take() {
                let _ = file.flush();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 统一路由建连、暂停恢复与状态
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum DanmakuError {
    /// 配置错误、目标受限或双路不可用：等待恢复事件，不空转。
    Blocked(Blocked),
    /// 网络/隧道/超时错误：退避重试，不消耗鉴权预算，不触发匿名降级。
    Transport(String),
    /// 目标 TLS、WebSocket 协议或平台业务错误。
    Protocol(String),
    /// 仅平台明确鉴权失败时产生。
    AuthRejected(String),
    /// WebSocket 握手返回非 101；由平台决定是否属于实证鉴权失败。
    Handshake {
        status: Option<u16>,
        message: String,
    },
    /// 引用归零或应用退出。
    Closed,
}

impl DanmakuError {
    fn code(&self) -> &str {
        match self {
            DanmakuError::Blocked(blocked) => blocked.code.as_str(),
            DanmakuError::Transport(_) => "danmaku_network",
            DanmakuError::Protocol(_) => "danmaku_protocol",
            DanmakuError::AuthRejected(_) => "danmaku_auth_rejected",
            DanmakuError::Handshake { .. } => "danmaku_handshake",
            DanmakuError::Closed => "danmaku_closed",
        }
    }

    fn with_context(self, prefix: &str) -> Self {
        match self {
            DanmakuError::Blocked(blocked) => DanmakuError::Blocked(blocked),
            DanmakuError::Transport(message) => {
                DanmakuError::Transport(format!("{prefix}：{message}"))
            }
            DanmakuError::Protocol(message) => {
                DanmakuError::Protocol(format!("{prefix}：{message}"))
            }
            DanmakuError::AuthRejected(message) => {
                DanmakuError::AuthRejected(format!("{prefix}：{message}"))
            }
            DanmakuError::Handshake { status, message } => DanmakuError::Handshake {
                status,
                message: format!("{prefix}：{message}"),
            },
            DanmakuError::Closed => DanmakuError::Closed,
        }
    }

    fn combine_with_fallback(primary: Self, fallback: Self) -> Self {
        match fallback {
            DanmakuError::Blocked(_) | DanmakuError::Transport(_) => fallback,
            _ => match primary {
                DanmakuError::Blocked(_)
                | DanmakuError::Transport(_)
                | DanmakuError::AuthRejected(_) => primary,
                _ => DanmakuError::Protocol(format!("{primary}；备用接口：{fallback}")),
            },
        }
    }
}

impl std::fmt::Display for DanmakuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DanmakuError::Blocked(blocked) => write!(f, "弹幕代理不可用：{}", blocked.code),
            DanmakuError::Transport(message)
            | DanmakuError::Protocol(message)
            | DanmakuError::AuthRejected(message) => write!(f, "{message}"),
            DanmakuError::Handshake { message, .. } => write!(f, "{message}"),
            DanmakuError::Closed => write!(f, "弹幕连接已关闭"),
        }
    }
}

impl From<crate::platform::PlatformError> for DanmakuError {
    fn from(err: crate::platform::PlatformError) -> Self {
        let err = match err {
            crate::platform::PlatformError::Proxy(blocked) => {
                return DanmakuError::Blocked(blocked);
            }
            other => other,
        };
        let auth = err.is_auth_expired();
        let transport = matches!(
            &err,
            crate::platform::PlatformError::Network(_)
                | crate::platform::PlatformError::Throttled { .. }
        );
        let message = err.to_string();
        if auth {
            DanmakuError::AuthRejected(message)
        } else if transport {
            DanmakuError::Transport(message)
        } else {
            DanmakuError::Protocol(message)
        }
    }
}

enum AttemptFailure {
    Blocked(Blocked),
    Switch(Route),
    Stale,
    Failed(DanmakuError),
}

type AttemptFuture<T> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(Target, T), AttemptFailure>> + Send>,
>;

struct Established<T> {
    meta: T,
    _lease: crate::proxy::ActiveLease,
}

fn attempt_failure_from_ws(err: WsOpenError) -> AttemptFailure {
    match err {
        WsOpenError::TargetRestricted(blocked) | WsOpenError::Blocked(blocked) => {
            AttemptFailure::Blocked(blocked)
        }
        WsOpenError::Switch(route) => AttemptFailure::Switch(route),
        WsOpenError::Stale => AttemptFailure::Stale,
        other => AttemptFailure::Failed(ws_error_to_danmaku(other)),
    }
}

fn ws_error_to_danmaku(err: WsOpenError) -> DanmakuError {
    match err {
        WsOpenError::TargetTls(message) => DanmakuError::Protocol(message),
        WsOpenError::Handshake { status, message } => DanmakuError::Handshake { status, message },
        WsOpenError::Timeout(message) => DanmakuError::Transport(message),
        WsOpenError::InvalidTarget(message) => DanmakuError::Protocol(message),
        WsOpenError::TargetRestricted(blocked) | WsOpenError::Blocked(blocked) => {
            DanmakuError::Blocked(blocked)
        }
        WsOpenError::Switch(_) => DanmakuError::Transport("弹幕代理线路已切换".into()),
        WsOpenError::Stale => DanmakuError::Transport("弹幕代理路由已更新".into()),
    }
}

/// 固定一条路由完成一次弹幕建连：前置 HTTP 与 WSS 握手都包在 `http::pinned`
/// 中；需要换线时丢弃整次结果并重新获取前置数据。一次建连最多安全换线一次。
async fn establish_routed<T: Send + 'static>(
    conn: &Arc<RoomConn>,
    platform: &str,
    mut attempt: impl FnMut(Route) -> AttemptFuture<T>,
) -> Result<Established<T>, DanmakuError> {
    let manager = crate::proxy::manager();
    let mut route: Option<Route> = None;
    let mut safe_switches = 0u8;
    let mut stale_refreshes = 0u8;
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            return Err(DanmakuError::Closed);
        }
        let route_now = match route.take() {
            Some(current) if manager.current(&current) => current,
            _ => match manager.route(platform, Purpose::Danmaku, None) {
                Ok(next) => next,
                Err(blocked) => return Err(DanmakuError::Blocked(blocked)),
            },
        };
        let lease = manager.active(&route_now);
        let attempt_fut = attempt(route_now.clone());
        let pinned_fut = http::pinned(route_now.clone(), attempt_fut);
        tokio::pin!(pinned_fut);
        let closed = closed_signal(conn);
        tokio::pin!(closed);
        let (outcome, pinned_next) = tokio::select! {
            biased;
            _ = &mut closed => {
                drop(lease);
                return Err(DanmakuError::Closed);
            }
            out = &mut pinned_fut => out,
        };
        if let Some(next) = pinned_next {
            drop(lease);
            if safe_switches >= 1 {
                return Err(DanmakuError::Transport("弹幕换线后仍未建立连接".into()));
            }
            safe_switches += 1;
            route = Some(next);
            continue;
        }
        match outcome {
            Ok((target, meta)) => {
                if !manager.current(&route_now) {
                    drop(lease);
                    if stale_refreshes >= 1 {
                        return Err(DanmakuError::Transport("代理路由频繁变化，稍后重试".into()));
                    }
                    stale_refreshes += 1;
                    route = None;
                    continue;
                }
                manager.success(&route_now, &target);
                return Ok(Established {
                    meta,
                    _lease: lease,
                });
            }
            Err(AttemptFailure::Switch(next)) => {
                drop(lease);
                if safe_switches >= 1 {
                    return Err(DanmakuError::Transport("弹幕换线后仍未建立连接".into()));
                }
                safe_switches += 1;
                route = Some(next);
                continue;
            }
            Err(AttemptFailure::Blocked(blocked)) => {
                drop(lease);
                if blocked.code == "proxy_stale" {
                    if stale_refreshes >= 1 {
                        return Err(DanmakuError::Blocked(blocked));
                    }
                    stale_refreshes += 1;
                    route = None;
                    continue;
                }
                return Err(DanmakuError::Blocked(blocked));
            }
            Err(AttemptFailure::Stale) => {
                drop(lease);
                if stale_refreshes >= 1 {
                    return Err(DanmakuError::Transport("代理路由已更新，稍后重试".into()));
                }
                stale_refreshes += 1;
                route = None;
                continue;
            }
            Err(AttemptFailure::Failed(err)) => {
                drop(lease);
                return Err(err);
            }
        }
    }
}

async fn closed_signal(conn: &RoomConn) {
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        let notified = conn.closed_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// 退避等待，可被手动重试、平台相关代理恢复事件或引用归零提前唤醒。
async fn sleep_or_wake(conn: &RoomConn, proxy_rx: &mut watch::Receiver<u64>, duration: Duration) {
    let deadline = tokio::time::Instant::now() + duration;
    let manager = crate::proxy::manager();
    let mut seen_rev = manager.wait_revision(&conn.room.platform, Purpose::Danmaku);
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        let closed = closed_signal(conn);
        tokio::pin!(closed);
        let wake = conn.wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            biased;
            _ = &mut closed => return,
            _ = &mut wake => return,
            _ = tokio::time::sleep_until(deadline) => return,
            changed = proxy_rx.changed() => {
                if changed.is_err() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    return;
                }
                // 其他房间的连接租约也会推进全局 watch；只有本平台/用途版本
                // 真正变化才提前结束退避，避免破坏原有重试退避。
                let now_rev = manager.wait_revision(&conn.room.platform, Purpose::Danmaku);
                if now_rev != seen_rev {
                    return;
                }
                seen_rev = now_rev;
                if tokio::time::Instant::now() >= deadline {
                    return;
                }
            }
        }
    }
}

/// 配置错误/受限等待：只响应本平台/用途代理版本变化、手动唤醒或引用归零，不发请求。
async fn wait_blocked(conn: &RoomConn, proxy_rx: &mut watch::Receiver<u64>, seen_rev: u64) {
    let manager = crate::proxy::manager();
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        let closed = closed_signal(conn);
        tokio::pin!(closed);
        let wake = conn.wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            biased;
            _ = &mut closed => return,
            _ = &mut wake => return,
            changed = proxy_rx.changed() => {
                if changed.is_err() {
                    let closed = closed_signal(conn);
                    tokio::pin!(closed);
                    tokio::select! {
                        _ = &mut closed => {}
                        _ = conn.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                    return;
                }
                let now_rev = manager.wait_revision(&conn.room.platform, Purpose::Danmaku);
                if now_rev != seen_rev {
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

fn blocked_message(code: &str) -> &'static str {
    match code {
        "proxy_config" => "代理配置错误，弹幕连接已暂停，等待修正配置",
        "proxy_restricted" => "代理拒绝访问该弹幕目标，已暂停该目标",
        "proxy_unavailable" => "代理与直连均不可用，等待网络恢复",
        "proxy_unknown" => "代理线路暂不可用，等待复核",
        _ => "弹幕连接因代理策略暂停",
    }
}

async fn park_blocked(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    proxy_rx: &mut watch::Receiver<u64>,
    blocked: &Blocked,
    seen_rev: u64,
) -> bool {
    let message = blocked_message(&blocked.code);
    tracing::warn!(
        room = %conn.room.room_key,
        platform = %conn.room.platform,
        code = %blocked.code,
        "弹幕连接暂停，等待代理恢复或用户重检"
    );
    conn.set_status(app, "blocked", Some(&blocked.code), Some(message));
    wait_blocked(conn, proxy_rx, seen_rev).await;
    !conn.closed.load(Ordering::SeqCst)
}

async fn schedule_retry(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    proxy_rx: &mut watch::Receiver<u64>,
    backoff: &mut Duration,
    max_backoff: Duration,
    error: &DanmakuError,
    jitter: bool,
) -> bool {
    if conn.closed.load(Ordering::SeqCst) {
        return false;
    }
    let message = error.to_string();
    tracing::warn!(
        room = %conn.room.room_key,
        platform = %conn.room.platform,
        code = error.code(),
        %message,
        "弹幕连接中断"
    );
    conn.set_status(app, "reconnecting", Some(error.code()), Some(&message));
    let delay = if jitter {
        retry_delay(*backoff, &conn.room.room_key)
    } else {
        *backoff
    };
    sleep_or_wake(conn, proxy_rx, delay).await;
    *backoff = (*backoff * 2).min(max_backoff);
    !conn.closed.load(Ordering::SeqCst)
}

fn mark_connected(app: &AppHandle, conn: &RoomConn) {
    conn.set_status(app, "connected", None, None);
}

// ---------------------------------------------------------------------------
// 连接循环
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ConfInfo {
    #[serde(default)]
    token: String,
    #[serde(default)]
    host_server_list: Vec<HostEntry>,
}

#[derive(Clone, Deserialize)]
struct HostEntry {
    #[serde(default)]
    host: String,
    #[serde(default)]
    wss_port: u16,
}

#[derive(Clone, Deserialize)]
struct DanmuInfo {
    #[serde(default)]
    token: String,
    #[serde(default)]
    host_list: Vec<HostEntry>,
}

#[derive(Clone)]
struct DanmuSession {
    token: String,
    hosts: Vec<HostEntry>,
    room_id: i64,
    /// 登录态弹幕必须同时带 uid 与 buvid；匿名连接两者为空。
    uid: u64,
    buvid: String,
}

/// B 站弹幕连接状态机：记录缓存会话、失败计数、认证拒绝次数与凭据指纹。
///
/// 连续 op=8 认证被拒时临时回退匿名，避免 Cookie 已在外部失效但巡检尚未
/// 标成 expired 的空窗期里反复撞墙；凭据变化后自动恢复登录态。
struct BiliSessionState {
    session: Option<DanmuSession>,
    failures: u32,
    auth_rejections: u32,
    cred_fingerprint: Option<String>,
}

impl BiliSessionState {
    fn new() -> Self {
        Self {
            session: None,
            failures: 0,
            auth_rejections: 0,
            cred_fingerprint: None,
        }
    }

    fn sync_credential(&mut self, next_fp: Option<String>) -> bool {
        if self.cred_fingerprint != next_fp {
            self.session = None;
            self.failures = 0;
            self.auth_rejections = 0;
            self.cred_fingerprint = next_fp;
            return true;
        }
        false
    }

    /// 连续被拒 2 次后临时跳过登录态，改走匿名弹幕连接。
    fn prefer_authed(&self) -> bool {
        self.auth_rejections < 2
    }

    /// op=8 返回 code=0 时调用；匿名兜底连接成功不能清零认证拒绝计数，
    /// 否则下一次普通断流又会切回同一个已失效的旧 Cookie 反复撞墙。
    fn note_auth_ok(&mut self, authed_session: bool) {
        self.failures = 0;
        if authed_session {
            self.auth_rejections = 0;
        }
    }

    fn note_failure(&mut self, err: &str) {
        if should_invalidate_token(err) {
            self.session = None;
            self.failures = 0;
            self.auth_rejections = self.auth_rejections.saturating_add(1);
            return;
        }
        self.failures += 1;
        if self.failures >= TOKEN_FAILURES {
            self.session = None;
            self.failures = 0;
        }
    }
}

/// 计算 B 站 Cookie 的 SHA-256 指纹；未登录、已过期或 Cookie 为空时返回 None。
/// 指纹只用于检测凭据变化，绝不包含或记录原始 Cookie。
fn bilibili_cred_fingerprint() -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    if !crate::credential::is_ok("bilibili") {
        return None;
    }
    let cookie = crate::credential::get("bilibili")?;
    if cookie.trim().is_empty() {
        return None;
    }
    let digest = Sha256::digest(cookie.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

#[derive(Deserialize)]
struct Envelope<T> {
    code: i64,
    #[serde(default)]
    message: Option<String>,
    data: Option<T>,
}

#[derive(Deserialize)]
struct RoomInitData {
    #[serde(default)]
    room_id: i64,
}

// ---------------------------------------------------------------------------
// WBI 签名
//
// getDanmuInfo 从 2023 年起要求 WBI 签名，裸请求会返回 -352（风控校验失败）。
// 算法：取 nav 接口下发的 img_key/sub_key，按固定 64 元素混淆表取前 32 位得到
// mixin key；把 query 按 key 排序（值里去掉 !'()* ），拼上 mixin key 求 md5 即 w_rid。
// ---------------------------------------------------------------------------

const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

/// mixin key 一小时有效，缓存一份即可。
static WBI_KEY: tokio::sync::Mutex<Option<(String, Instant)>> = tokio::sync::Mutex::const_new(None);

#[derive(Deserialize)]
struct NavData {
    #[serde(default)]
    wbi_img: Option<WbiImg>,
}

#[derive(Deserialize)]
struct WbiImg {
    #[serde(default)]
    img_url: String,
    #[serde(default)]
    sub_url: String,
}

/// 从 ".../7cd084941338484aae1ad9425b84077c.png" 里取文件名主干。
fn key_from_url(raw: &str) -> String {
    let name = raw.rsplit('/').next().unwrap_or_default();
    match name.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => name.to_string(),
    }
}

async fn wbi_mixin_key() -> Result<String, DanmakuError> {
    {
        let cached = WBI_KEY.lock().await;
        if let Some((key, at)) = cached.as_ref() {
            if at.elapsed() < Duration::from_secs(3600) {
                return Ok(key.clone());
            }
        }
    }

    let envelope: Envelope<NavData> =
        http::get_json_anon("bilibili", Purpose::Danmaku, NAV_URL, WWW_REFERER, &[])
            .await
            .map_err(|err| DanmakuError::from(err).with_context("取 WBI 密钥失败"))?;
    let img = envelope.data.and_then(|data| data.wbi_img).ok_or_else(|| {
        DanmakuError::Protocol(format!("nav 未下发 WBI 密钥（code={}）", envelope.code))
    })?;
    let raw = format!(
        "{}{}",
        key_from_url(&img.img_url),
        key_from_url(&img.sub_url)
    );
    if raw.len() < 64 {
        return Err(DanmakuError::Protocol("WBI 密钥长度异常".into()));
    }
    // 混入密钥只取前 32 位；取满 64 位会算出错误的 w_rid，接口固定返回 -352。
    let mixin: String = MIXIN_KEY_ENC_TAB
        .iter()
        .map(|idx| raw.as_bytes()[*idx] as char)
        .take(32)
        .collect();
    *WBI_KEY.lock().await = Some((mixin.clone(), Instant::now()));
    Ok(mixin)
}

/// 给 URL 追加 wts 与 w_rid，参数顺序按 key 升序（与 B 站前端一致）。
async fn sign_url(raw: &str) -> Result<String, DanmakuError> {
    let mixin = wbi_mixin_key().await?;
    let parsed =
        url::Url::parse(raw).map_err(|_| DanmakuError::Protocol("WBI 签名 URL 非法".into()))?;

    let mut pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(key, _)| key != "wts" && key != "w_rid")
        .map(|(key, value)| {
            let cleaned = value
                .chars()
                .filter(|ch| !matches!(ch, '!' | '\'' | '(' | ')' | '*'))
                .collect::<String>();
            (key.into_owned(), cleaned)
        })
        .collect();
    pairs.push(("wts".into(), crate::clock::now_secs().to_string()));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let query = pairs
        .iter()
        .fold(
            url::form_urlencoded::Serializer::new(String::new()),
            |acc, (key, value)| {
                let mut acc = acc;
                acc.append_pair(key, value);
                acc
            },
        )
        .finish();
    let signature = format!("{:x}", md5::compute(format!("{query}{mixin}")));

    let mut signed = parsed.clone();
    signed.set_query(None);
    Ok(format!("{signed}?{query}&w_rid={signature}"))
}

async fn fetch_session(room_key: &str, prefer_authed: bool) -> Result<DanmuSession, DanmakuError> {
    let init_url = format!("{API}/room/v1/Room/room_init?id={room_key}");
    let init: Envelope<RoomInitData> =
        http::get_json_anon("bilibili", Purpose::Danmaku, &init_url, REFERER, &[])
            .await
            .map_err(|err| DanmakuError::from(err).with_context("获取真实房间号失败"))?;
    let real_id = init
        .data
        .map(|data| data.room_id)
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            let detail = init.message.unwrap_or_default();
            DanmakuError::Protocol(format!("房间不存在或已失效（code={} {detail}）", init.code))
        })?;

    // B 站对匿名 WS 做明显降采样：同一个高人气房间，登录态 60 秒能收到
    // 60+ 条聊天，匿名只有个位数。token 必须用带 Cookie 的请求换取，认证包
    // 再带上同一个 uid/buvid；WS 握手本身不需要 Cookie。
    // 过期 Cookie 仍能被 getDanmuInfo 换到 token，但 WS 认证后会被服务端
    // 立刻重置，形成每 30 秒重连一次的循环。状态为 expired 时直接走匿名。
    if prefer_authed && crate::credential::is_ok("bilibili") {
        if let Some(cookie) = crate::credential::get("bilibili") {
            if let Some(uid) = uid_from_cookie(&cookie) {
                // 扫码登录写回的 Cookie 不一定带 buvid3；没有就向 B 站申请一个
                // 设备指纹。token 由 Cookie 绑定 uid，buvid 只用于 auth 包。
                let buvid = match crate::credential::value(&cookie, "buvid3")
                    .or_else(|| crate::credential::value(&cookie, "buvid4"))
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                {
                    Some(value) => Some(value),
                    // 网络/代理阻断不能悄悄降级成匿名请求：交给外层按退避重试。
                    None => fetch_buvid().await?,
                };
                if let Some(buvid) = buvid {
                    match fetch_danmu_info_authed(real_id, &buvid).await {
                        Ok(mut session) => {
                            session.uid = uid;
                            session.buvid = buvid;
                            tracing::debug!(room = real_id, uid, "使用登录态获取弹幕 token");
                            return Ok(session);
                        }
                        Err(err) => {
                            if matches!(err, DanmakuError::Blocked(_) | DanmakuError::Transport(_))
                            {
                                return Err(err);
                            }
                            tracing::warn!(room = real_id, uid, %err, "登录态弹幕 token 获取失败，回退匿名");
                        }
                    }
                } else {
                    tracing::warn!(room = real_id, uid, "无法取得 buvid，弹幕回退匿名");
                }
            }
        }
    } else if crate::credential::get("bilibili").is_some() {
        if prefer_authed {
            tracing::debug!("B 站登录态已过期，弹幕使用匿名连接");
        } else {
            tracing::debug!("B 站连续认证被拒，临时使用匿名弹幕连接");
        }
    }

    // 匿名主接口：网页版 getDanmuInfo（需要 WBI 签名）。风控命中时会返回 -352，
    // 此时退到老的 getConf（无需签名，字段名不同但内容等价）。
    let primary = fetch_danmu_info(real_id).await;
    match primary {
        Ok(session) => Ok(session),
        Err(primary_err)
            if matches!(
                primary_err,
                DanmakuError::Blocked(_) | DanmakuError::Transport(_)
            ) =>
        {
            Err(primary_err)
        }
        Err(primary_err) => match fetch_conf(real_id).await {
            Ok(session) => {
                tracing::debug!(%primary_err, "getDanmuInfo 不可用，已退回 getConf");
                Ok(session)
            }
            Err(conf_err) => Err(DanmakuError::combine_with_fallback(primary_err, conf_err)),
        },
    }
}

/// 从 B 站 Cookie 里取登录态弹幕需要的 uid。
fn uid_from_cookie(cookie: &str) -> Option<u64> {
    crate::credential::value(cookie, "DedeUserID")?
        .parse::<u64>()
        .ok()
        .filter(|uid| *uid > 0)
}

#[derive(Deserialize)]
struct FingerData {
    #[serde(default)]
    b_3: String,
    #[serde(default)]
    b_4: String,
}

/// 申请一个匿名设备指纹；只在 Cookie 里没有 buvid3/buvid4 时调用。
async fn fetch_buvid() -> Result<Option<String>, DanmakuError> {
    static BUVID: tokio::sync::Mutex<Option<String>> = tokio::sync::Mutex::const_new(None);
    {
        let cached = BUVID.lock().await;
        if let Some(value) = cached.as_ref() {
            return Ok(Some(value.clone()));
        }
    }
    let url = "https://api.bilibili.com/x/frontend/finger/spi";
    let envelope: Envelope<FingerData> =
        http::get_json_anon("bilibili", Purpose::Danmaku, url, WWW_REFERER, &[])
            .await
            .map_err(|err| DanmakuError::from(err).with_context("申请匿名设备指纹失败"))?;
    let Some(data) = envelope.data else {
        return Ok(None);
    };
    let value = if !data.b_3.is_empty() {
        data.b_3
    } else if !data.b_4.is_empty() {
        data.b_4
    } else {
        return Ok(None);
    };
    *BUVID.lock().await = Some(value.clone());
    Ok(Some(value))
}

async fn fetch_danmu_info(real_id: i64) -> Result<DanmuSession, DanmakuError> {
    let info_url = format!("{API}/xlive/web-room/v1/index/getDanmuInfo?id={real_id}&type=0");
    let signed = sign_url(&info_url).await?;
    let envelope: Envelope<DanmuInfo> =
        http::get_json_anon("bilibili", Purpose::Danmaku, &signed, REFERER, &[])
            .await
            .map_err(|err| DanmakuError::from(err).with_context("取弹幕服务器失败"))?;
    let info = envelope.data.ok_or_else(|| {
        let detail = envelope.message.unwrap_or_default();
        DanmakuError::Protocol(format!(
            "getDanmuInfo 返回空数据（code={} {detail}）",
            envelope.code
        ))
    })?;
    if info.token.is_empty() {
        return Err(DanmakuError::Protocol(
            "getDanmuInfo 下发的 token 为空".into(),
        ));
    }
    Ok(DanmuSession {
        token: info.token,
        hosts: info.host_list,
        room_id: real_id,
        uid: 0,
        buvid: String::new(),
    })
}

/// 登录态 getDanmuInfo：WBI 签名不变，但请求要带 Cookie，服务端才会
/// 下发与 uid 绑定的 token。token 拿到后 WS 握手不需要再带 Cookie。
async fn fetch_danmu_info_authed(real_id: i64, buvid: &str) -> Result<DanmuSession, DanmakuError> {
    let info_url = format!("{API}/xlive/web-room/v1/index/getDanmuInfo?id={real_id}&type=0");
    let signed = sign_url(&info_url).await?;
    // 只带 SESSDATA 没有 buvid3 时 B 站风控仍会判成匿名甚至 -352，所以把
    // 设备指纹一起塞进本次请求的 Cookie（不写回凭据）。
    let mut cookie = crate::credential::get("bilibili").unwrap_or_default();
    if crate::credential::value(&cookie, "buvid3").is_none()
        && crate::credential::value(&cookie, "buvid4").is_none()
    {
        cookie.push_str("; buvid3=");
        cookie.push_str(buvid);
    }
    let headers = [("Cookie", cookie.as_str())];
    let envelope: Envelope<DanmuInfo> =
        http::get_json("bilibili", Purpose::Danmaku, &signed, REFERER, &headers)
            .await
            .map_err(|err| DanmakuError::from(err).with_context("取登录态弹幕服务器失败"))?;
    let info = envelope.data.ok_or_else(|| {
        let detail = envelope.message.unwrap_or_default();
        DanmakuError::Protocol(format!(
            "登录态 getDanmuInfo 返回空数据（code={} {detail}）",
            envelope.code
        ))
    })?;
    if info.token.is_empty() {
        return Err(DanmakuError::Protocol(
            "登录态 getDanmuInfo 下发的 token 为空".into(),
        ));
    }
    Ok(DanmuSession {
        token: info.token,
        hosts: info.host_list,
        room_id: real_id,
        uid: 0,
        buvid: String::new(),
    })
}

/// 老接口 room/v1/Danmu/getConf：不需要 WBI 签名，仍能拿到 token 与服务器列表。
async fn fetch_conf(real_id: i64) -> Result<DanmuSession, DanmakuError> {
    let url = format!("{API}/room/v1/Danmu/getConf?room_id={real_id}&platform=pc&player=web");
    let envelope: Envelope<ConfInfo> =
        http::get_json_anon("bilibili", Purpose::Danmaku, &url, REFERER, &[])
            .await
            .map_err(|err| DanmakuError::from(err).with_context("取弹幕配置失败"))?;
    let info = envelope.data.ok_or_else(|| {
        let detail = envelope.message.unwrap_or_default();
        DanmakuError::Protocol(format!(
            "getConf 返回空数据（code={} {detail}）",
            envelope.code
        ))
    })?;
    if info.token.is_empty() {
        return Err(DanmakuError::Protocol("getConf 下发的 token 为空".into()));
    }
    Ok(DanmuSession {
        token: info.token,
        hosts: info.host_server_list,
        room_id: real_id,
        uid: 0,
        buvid: String::new(),
    })
}

/// 普通聊天只保留正文；礼物、SC、上舰才需要发送者身份。
/// 四个平台的聊天弹幕在落盘和实时批次里都不再携带用户名。
fn drop_chat_user(platform: &str, message: &mut DanmakuMessage) {
    if message.kind == "chat" && matches!(platform, "bilibili" | "douyu" | "huya" | "douyin") {
        message.user = None;
    }
}

/// 消息到达时绑定观看者。录制可在离开观看后继续，不向新打开的同房间投递旧批次。
#[derive(Default)]
struct LiveBatch {
    generation: u64,
    messages: Vec<DanmakuMessage>,
}

impl LiveBatch {
    fn take_current(&mut self, conn: &RoomConn) -> Option<DanmakuBatch> {
        if self.messages.is_empty() {
            return None;
        }
        if conn.closed.load(Ordering::SeqCst)
            || self.generation != conn.view_generation.load(Ordering::SeqCst)
        {
            self.messages.clear();
            return None;
        }
        Some(DanmakuBatch {
            room_id: conn.room.id.clone(),
            view_generation: Some(self.generation.to_string()),
            messages: std::mem::take(&mut self.messages),
        })
    }
}

/// 单房间限速 + 打时间戳 + 写盘 + 攒批。
fn accept(
    conn: &RoomConn,
    window_start: &mut Instant,
    count: &mut u32,
    batch: &mut LiveBatch,
    mut message: DanmakuMessage,
) {
    let generation = conn.view_generation.load(Ordering::SeqCst);
    if batch.generation != generation {
        batch.messages.clear();
        batch.generation = generation;
        *count = 0;
        *window_start = Instant::now();
    }
    if window_start.elapsed() >= Duration::from_secs(1) {
        *window_start = Instant::now();
        *count = 0;
    }
    message.offset_ms = conn.started.elapsed().as_millis() as i64;
    drop_chat_user(&conn.room.platform, &mut message);
    // 录制落盘先于限流：爆发房间也要留下完整弹幕文件。
    // 不去重：平台重复下发的帧也原样保留，先保证事件完整。
    conn.fan_out(&message);
    if generation == 0 {
        return;
    }
    if *count >= MAX_PER_SECOND {
        conn.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    *count += 1;
    batch.messages.push(message);
}

fn flush(app: &AppHandle, conn: &RoomConn, batch: &mut LiveBatch) {
    // 即使这一批没有新消息，也把上一条残留在 BufWriter 里的行落盘。
    conn.flush_writers();
    let Some(payload) = batch.take_current(conn) else {
        return;
    };
    conn.note_batch(payload.messages.len());
    let _ = app.emit(EVENT_DANMAKU_BATCH, payload);
}

async fn run_room(app: AppHandle, conn: Arc<RoomConn>) {
    if conn.room.platform == "douyu" {
        run_douyu_room(app, conn).await;
        return;
    }
    if conn.room.platform == "huya" {
        run_huya_room(app, conn).await;
        return;
    }
    if conn.room.platform == "douyin" {
        run_douyin_room(app, conn).await;
        return;
    }

    let mut state = BiliSessionState::new();
    let mut backoff = Duration::from_secs(1);
    let mut proxy_rx = crate::proxy::manager().subscribe();

    loop {
        if conn.closed.load(Ordering::SeqCst) {
            break;
        }
        if state.sync_credential(bilibili_cred_fingerprint()) {
            tracing::debug!(
                room = %conn.room.room_key,
                "检测到 B 站凭据变更，将刷新弹幕会话"
            );
        }
        conn.set_status(&app, "connecting", None, None);

        // 每次重连/换线都在固定路由内重新获取前置数据（room_init/getDanmuInfo），
        // 再在同一路由下完成 WSS 握手；网络错误不写 B 站鉴权失败预算。
        let room_key = conn.room.room_key.clone();
        let prefer_authed = state.prefer_authed();
        let before_connect =
            crate::proxy::manager().wait_revision(&conn.room.platform, Purpose::Danmaku);
        let established = establish_routed(&conn, "bilibili", move |route| {
            let room_key = room_key.clone();
            Box::pin(async move {
                let session = match fetch_session(&room_key, prefer_authed).await {
                    Ok(session) => session,
                    Err(DanmakuError::Blocked(blocked)) => {
                        return Err(AttemptFailure::Blocked(blocked));
                    }
                    Err(err) => return Err(AttemptFailure::Failed(err)),
                };
                let mut last_failed: Option<DanmakuError> = None;
                let mut last_restricted: Option<Blocked> = None;
                for url in bili_ws_candidates(&session) {
                    let request = match bili_ws_request(&url) {
                        Ok(request) => request,
                        Err(err) => {
                            last_failed = Some(DanmakuError::Protocol(err));
                            continue;
                        }
                    };
                    match crate::proxy::websocket::open(
                        &route,
                        &url,
                        request,
                        TlsMode::PlatformDefault,
                        WS_CONNECT_TIMEOUT,
                    )
                    .await
                    {
                        Ok((ws, target)) => return Ok((target, (ws, session))),
                        Err(WsOpenError::TargetRestricted(blocked)) => {
                            last_restricted = Some(blocked);
                        }
                        Err(err) => match attempt_failure_from_ws(err) {
                            AttemptFailure::Failed(err) => last_failed = Some(err),
                            AttemptFailure::Blocked(blocked) => {
                                return Err(AttemptFailure::Blocked(blocked));
                            }
                            AttemptFailure::Switch(next) => {
                                return Err(AttemptFailure::Switch(next));
                            }
                            AttemptFailure::Stale => return Err(AttemptFailure::Stale),
                        },
                    }
                }
                if let Some(err) = last_failed {
                    return Err(AttemptFailure::Failed(err));
                }
                if let Some(blocked) = last_restricted {
                    return Err(AttemptFailure::Blocked(blocked));
                }
                Err(AttemptFailure::Failed(DanmakuError::Protocol(
                    "B 站没有可用的弹幕服务器".into(),
                )))
            })
        })
        .await;

        let established = match established {
            Ok(established) => established,
            Err(DanmakuError::Closed) => break,
            Err(DanmakuError::Blocked(blocked)) => {
                if !park_blocked(&app, &conn, &mut proxy_rx, &blocked, before_connect).await {
                    break;
                }
                backoff = Duration::from_secs(1);
                continue;
            }
            Err(DanmakuError::AuthRejected(err)) => {
                state.note_failure(&err);
                log_bili_auth_rejection(&conn, &state);
                let error = DanmakuError::AuthRejected(err);
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &error,
                    true,
                )
                .await
                {
                    break;
                }
                continue;
            }
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        let Established {
            meta: (mut ws, session),
            _lease,
        } = established;
        state.session = Some(session.clone());
        mark_connected(&app, &conn);
        tracing::debug!(room = %conn.room.room_key, "B 站弹幕连接已建立");

        let result = run_once(&app, &conn, &mut ws, &session, &mut backoff, &mut state).await;
        drop(_lease);
        // 含最后 100ms 批次在内的收尾由 run_once 内 flush；此处只更新状态与退避。
        match result {
            Ok(()) => break,
            Err(DanmakuError::Closed) => break,
            Err(DanmakuError::AuthRejected(err)) => {
                // 只有 op=8 明确鉴权被拒才消耗 token/鉴权失败次数。
                state.note_failure(&err);
                log_bili_auth_rejection(&conn, &state);
                let error = DanmakuError::AuthRejected(err);
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &error,
                    true,
                )
                .await
                {
                    break;
                }
            }
            Err(err) => {
                // 普通断流/网络错误不调用 note_failure，避免消耗 B 站 token 预算。
                tracing::warn!(
                    room = %conn.room.room_key,
                    %err,
                    failures = state.failures,
                    auth_rejections = state.auth_rejections,
                    "B 站弹幕连接中断"
                );
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    let writers = conn.writers.lock().expect("弹幕写入器被污染");
    for writer in writers.iter() {
        writer.finish();
    }
}

fn log_bili_auth_rejection(conn: &RoomConn, state: &BiliSessionState) {
    if state.auth_rejections >= 2 {
        tracing::warn!(
            room = %conn.room.room_key,
            auth_rejections = state.auth_rejections,
            "B 站弹幕连续认证被拒，临时回退匿名连接，待凭据更新后自动恢复登录态"
        );
    } else {
        tracing::info!(
            room = %conn.room.room_key,
            auth_rejections = state.auth_rejections,
            "B 站弹幕认证被拒，立即作废当前 token，下次重连重新申请登录态"
        );
    }
}

/// 只有 B 站 op=8 明确鉴权被拒才立即作废 token；普通断流仍走失败计数。
fn should_invalidate_token(err: &str) -> bool {
    err.starts_with(AUTH_REJECTED_PREFIX)
}

fn auth_code_result(code: i64) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "{AUTH_REJECTED_PREFIX}（code={code}），token 可能已过期"
        ))
    }
}

/// 退避加 0–400ms jitter，避免同一平台所有房间在同一秒重连。
fn retry_delay(base: Duration, room_key: &str) -> Duration {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or(0)
        ^ room_key
            .bytes()
            .fold(0u64, |acc, byte| acc.wrapping_mul(31) + byte as u64);
    base + Duration::from_millis(seed % 400)
}

async fn run_once(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    ws: &mut WsStream,
    session: &DanmuSession,
    backoff: &mut Duration,
    state: &mut BiliSessionState,
) -> Result<(), DanmakuError> {
    let mut batch = LiveBatch::default();
    let result = run_once_inner(app, conn, ws, session, backoff, &mut batch, state).await;
    // 任何退出路径（认证失败、服务端关闭、假死、主动 release）都先把
    // 最后一批已经解析出来的消息发给前端，避免 UI 丢掉最后 200ms 的弹幕。
    flush(app, conn, &mut batch);
    result
}

async fn run_once_inner(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    ws: &mut WsStream,
    session: &DanmuSession,
    backoff: &mut Duration,
    batch: &mut LiveBatch,
    state: &mut BiliSessionState,
) -> Result<(), DanmakuError> {
    send_packet(ws, 7, &auth_body(session))
        .await
        .map_err(DanmakuError::Transport)?;

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_check = tokio::time::interval(IDLE_CHECK);
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut window_start = Instant::now();
    let mut count = 0u32;
    // 固定节拍，不能用 select! 里每轮新建 sleep：消息连续不断时定时器会被
    // 反复取消，flush 永远轮不到，batch 会一直涨到断线才丢。
    let mut batch_tick = tokio::time::interval(BATCH_WINDOW);
    batch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let closed = closed_signal(conn);
    tokio::pin!(closed);

    loop {
        tokio::select! {
            biased;
            _ = &mut closed => return Ok(()),
            _ = heartbeat.tick() => {
                send_packet(ws, 2, b"[object Object]")
                    .await
                    .map_err(DanmakuError::Transport)?;
            }
            _ = idle_check.tick() => {
                if last_rx.elapsed() >= IDLE_TIMEOUT {
                    return Err(DanmakuError::Transport(format!(
                        "弹幕连接 {} 秒无任何数据，判定假死",
                        last_rx.elapsed().as_secs()
                    )));
                }
            }
            incoming = ws.next() => {
                last_rx = Instant::now();
                match incoming {
                    Some(Ok(WsMessage::Binary(data))) => {
                        let outcome = parse_frame(&data);
                        if let Some(code) = outcome.auth {
                            tracing::debug!(code, "弹幕认证回复");
                            if let Err(err) = auth_code_result(code) {
                                if should_invalidate_token(&err) {
                                    return Err(DanmakuError::AuthRejected(err));
                                }
                                return Err(DanmakuError::Protocol(err));
                            }
                            state.note_auth_ok(session.uid > 0);
                            *backoff = Duration::from_secs(1);
                        }
                        for message in outcome.messages {
                            accept(conn, &mut window_start, &mut count, batch, message);
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) => {
                        return Err(DanmakuError::Transport("弹幕连接被服务端关闭".into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return Err(DanmakuError::Transport(format!("弹幕连接异常：{err}")));
                    }
                    None => return Err(DanmakuError::Transport("弹幕连接结束".into())),
                }
            }
            _ = batch_tick.tick() => {
                flush(app, conn, batch);
            }
        }

        if conn.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}

fn bili_ws_candidates(session: &DanmuSession) -> Vec<String> {
    let mut candidates: Vec<String> = session
        .hosts
        .iter()
        .filter(|entry| !entry.host.is_empty())
        .map(|entry| {
            let port = if entry.wss_port == 0 {
                443
            } else {
                entry.wss_port
            };
            format!("wss://{}:{}/sub", entry.host, port)
        })
        .collect();
    candidates.push(format!("wss://{FALLBACK_HOST}/sub"));
    candidates
}

fn bili_ws_request(
    url: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    let mut request = url
        .into_client_request()
        .map_err(|err| format!("构造 WS 请求失败：{err}"))?;
    {
        let headers = request.headers_mut();
        headers.insert(
            "User-Agent",
            http::USER_AGENT
                .parse()
                .map_err(|_| "UA 非法".to_string())?,
        );
        headers.insert(
            "Origin",
            "https://live.bilibili.com"
                .parse()
                .map_err(|_| "Origin 非法".to_string())?,
        );
        headers.insert(
            "Referer",
            REFERER.parse().map_err(|_| "Referer 非法".to_string())?,
        );
    }
    Ok(request)
}

fn auth_body(session: &DanmuSession) -> Vec<u8> {
    json!({
        "uid": session.uid,
        "buvid": session.buvid,
        "roomid": session.room_id,
        "protover": 3,
        "platform": "web",
        "type": 2,
        "key": session.token,
    })
    .to_string()
    .into_bytes()
}

fn ws_binary(data: Vec<u8>) -> WsMessage {
    WsMessage::Binary(data.into())
}

async fn send_packet(ws: &mut WsStream, op: u32, body: &[u8]) -> Result<(), String> {
    tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(ws_binary(packet(op, body))))
        .await
        .map_err(|_| format!("发送弹幕包超时（op={op}）"))?
        .map_err(|err| format!("发送弹幕包失败：{err}"))
}

// ---------------------------------------------------------------------------
// 协议：16 字节头 + 可压缩的多个子包
// ---------------------------------------------------------------------------

fn packet(op: u32, body: &[u8]) -> Vec<u8> {
    let total = (16 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    // 包头里的 protover 固定 1（证书包），压缩协商写在 JSON 体的 protover 里。
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(body);
    out
}

#[derive(Default)]
struct FrameOutcome {
    messages: Vec<DanmakuMessage>,
    auth: Option<i64>,
}

fn parse_frame(data: &[u8]) -> FrameOutcome {
    let mut out = FrameOutcome::default();
    walk_packets(data, 0, &mut out);
    out
}

fn walk_packets(data: &[u8], depth: usize, out: &mut FrameOutcome) {
    if depth > MAX_DEPTH {
        return;
    }
    let mut offset = 0usize;
    while offset + 16 <= data.len() {
        let length = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        let header_len =
            u16::from_be_bytes(data[offset + 4..offset + 6].try_into().unwrap()) as usize;
        let protover = u16::from_be_bytes(data[offset + 6..offset + 8].try_into().unwrap());
        let operation = u32::from_be_bytes(data[offset + 8..offset + 12].try_into().unwrap());
        if length < 16 || offset + length > data.len() || header_len > length {
            break;
        }
        let body = &data[offset + header_len..offset + length];

        match operation {
            5 => match protover {
                2 => {
                    if let Ok(raw) = inflate(body) {
                        walk_packets(&raw, depth + 1, out);
                    }
                }
                3 => {
                    if let Ok(raw) = brotli_decode(body) {
                        walk_packets(&raw, depth + 1, out);
                    }
                }
                _ => {
                    if let Some(message) = parse_message(body) {
                        out.messages.push(message);
                    }
                }
            },
            8 => {
                if let Ok(value) = serde_json::from_slice::<Value>(body) {
                    out.auth = Some(value.get("code").and_then(Value::as_i64).unwrap_or(-1));
                }
            }
            _ => {}
        }

        offset += length;
    }
}

pub(crate) fn read_frame(mut decoder: impl Read) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    (&mut decoder)
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "弹幕帧超过解压上限",
        ));
    }
    Ok(bytes)
}

fn inflate(body: &[u8]) -> std::io::Result<Vec<u8>> {
    read_frame(flate2::read::ZlibDecoder::new(body))
}

fn brotli_decode(body: &[u8]) -> std::io::Result<Vec<u8>> {
    read_frame(brotli::Decompressor::new(body, 4096))
}

/// protobuf 的最小读取器：只处理 varint 与 length-delimited，足够解礼物 pb。
enum PbValue<'a> {
    Num(u64),
    Data(&'a [u8]),
}

fn pb_varint(buf: &[u8], offset: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while *offset < buf.len() {
        let byte = buf[*offset];
        *offset += 1;
        value |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn pb_fields(buf: &[u8]) -> Option<Vec<(u64, PbValue<'_>)>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < buf.len() {
        let key = pb_varint(buf, &mut offset)?;
        let field = key >> 3;
        let wire = key & 7;
        let value = match wire {
            0 => PbValue::Num(pb_varint(buf, &mut offset)?),
            2 => {
                let len = pb_varint(buf, &mut offset)? as usize;
                let end = offset.checked_add(len)?;
                if end > buf.len() {
                    return None;
                }
                let data = &buf[offset..end];
                offset = end;
                PbValue::Data(data)
            }
            1 => {
                let end = offset.checked_add(8)?;
                if end > buf.len() {
                    return None;
                }
                offset = end;
                continue;
            }
            5 => {
                let end = offset.checked_add(4)?;
                if end > buf.len() {
                    return None;
                }
                offset = end;
                continue;
            }
            _ => return None,
        };
        out.push((field, value));
    }
    Some(out)
}

fn pb_string(fields: &[(u64, PbValue<'_>)], field: u64) -> Option<String> {
    fields.iter().find_map(|(id, value)| {
        if *id != field {
            return None;
        }
        match value {
            PbValue::Data(data) => String::from_utf8(data.to_vec()).ok(),
            PbValue::Num(_) => None,
        }
    })
}

fn pb_number(fields: &[(u64, PbValue<'_>)], field: u64) -> Option<u64> {
    fields.iter().find_map(|(id, value)| {
        if *id != field {
            return None;
        }
        match value {
            PbValue::Num(number) => Some(*number),
            PbValue::Data(_) => None,
        }
    })
}

fn parse_gift_v2(data: &Value) -> Option<DanmakuMessage> {
    let mut user = None;
    let mut gift = None;
    let mut num = 1u64;
    if let Some(pb) = data.get("pb").and_then(Value::as_str) {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(pb) {
            if let Some(fields) = pb_fields(&bytes) {
                user = pb_string(&fields, 2);
                if let Some(inner) = fields.iter().find_map(|(id, value)| {
                    if *id != 10 {
                        return None;
                    }
                    match value {
                        PbValue::Data(data) => Some(*data),
                        PbValue::Num(_) => None,
                    }
                }) {
                    if let Some(gift_fields) = pb_fields(inner) {
                        gift = pb_string(&gift_fields, 2);
                        num = pb_number(&gift_fields, 3).unwrap_or(1).max(1);
                    }
                }
            }
        }
    }
    // 兼容未来 pb 缺失但 JSON 仍带旧字段的包。
    let user = user.or_else(|| {
        data.get("uname")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let gift = gift.or_else(|| {
        data.get("giftName")
            .or_else(|| data.get("gift_name"))
            .and_then(Value::as_str)
            .map(str::to_string)
    })?;
    let num = data
        .get("num")
        .and_then(Value::as_u64)
        .unwrap_or(num)
        .max(1);
    Some(DanmakuMessage {
        offset_ms: 0,
        kind: "gift".into(),
        user,
        content: format!("赠送 {gift} × {num}"),
        color: 0xFFB027,
        position: "scroll".into(),
        emotes: Vec::new(),

        super_chat: None,
    })
}

/// B 站表情图只允许 https，且 host 必须是 B 站自己的 CDN。
///
/// 协议里的 url 可能是 `//i0.hdslb.com/...` 或 `http://i0.hdslb.com/...`；
/// 统一升级成 https 后再校验，避免把任意远端地址写进录像或交给 webview 加载。
pub(crate) fn bilibili_asset_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = match raw.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => raw.to_string(),
    };
    let mut parsed = url::Url::parse(&candidate).ok()?;
    // B 站线上会混发 http 的表情地址，加载前统一升级，既不放松 host 白名单，
    // 也避免 webview 因混合内容拦截图片。
    if parsed.scheme() == "http" {
        parsed.set_scheme("https").ok()?;
    }
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "hdslb.com"
        || host.ends_with(".hdslb.com")
        || host == "bilibili.com"
        || host.ends_with(".bilibili.com")
    {
        Some(parsed.into())
    } else {
        None
    }
}

/// 兼容旧调用名；与 `bilibili_asset_url` 规则完全一致。
pub(crate) fn bilibili_emote_url(raw: &str) -> Option<String> {
    bilibili_asset_url(raw)
}

fn emote_dimension(value: Option<&Value>) -> u32 {
    match value {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// 把 info[0][13] / info[0][15] 里可能是对象、也可能是 JSON 字符串的字段统一成对象。
fn json_object(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::Object(_) => value.cloned(),
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object),
        _ => None,
    }
}

/// 从正文/表情 key 里取第一个 [名字] 中的名字。
fn emote_alt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split_once(']').map(|(name, _)| name)
    } else {
        trimmed
            .find('[')
            .and_then(|start| trimmed[start + 1..].split_once(']').map(|(name, _)| name))
    };
    let name = inner.unwrap_or(trimmed).trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn emote_animated(options: &Value) -> bool {
    match options.get("is_dynamic") {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_u64().unwrap_or(0) != 0,
        Some(Value::String(value)) => matches!(value.trim(), "1" | "true"),
        _ => false,
    }
}

/// 解析一份表情元数据；url 必须通过 B 站 CDN 白名单。
fn bilibili_emote_from(
    options: &Value,
    alt_hint: Option<&str>,
    large: bool,
) -> Option<DanmakuEmote> {
    let options = match options {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        Value::Object(_) => options.clone(),
        _ => return None,
    };
    let url = options
        .get("url")
        .and_then(Value::as_str)
        .and_then(bilibili_asset_url)?;
    let unique = options
        .get("emoticon_unique")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let alt = alt_hint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| unique.map(str::to_string))
        .unwrap_or_else(|| "表情".to_string());
    Some(DanmakuEmote {
        url,
        width: emote_dimension(options.get("width")),
        height: emote_dimension(options.get("height")),
        alt,
        animated: emote_animated(&options),
        large,
    })
}

/// 收集一条 B 站 DANMU_MSG 里的全部图片表情。
///
/// 两类来源：
/// - info[0][13]：大表情/表情包，dm_type=1；文字+大表情混排时 dm_type 可能仍是 0。
/// - info[0][15].extra.emots：内联小表情，正文用 [名字] 占位，一条消息可含多个。
///
/// Unicode emoji 不在这里处理，仍作为普通文本留在 content，由 Canvas 字体渲染。
fn bilibili_emotes(content: &str, info: &[Value]) -> Vec<DanmakuEmote> {
    let Some(meta) = info.first() else {
        return Vec::new();
    };
    let dm_type = meta.get(12).and_then(Value::as_u64);
    // 0 文本、1 表情、2 语音。2 及以上（语音等）不带可绘制表情，直接跳过；
    // 0/1 都继续扫描字段，兼容“文字+表情混排仍标 0”的历史行为。
    if dm_type.is_some_and(|kind| kind > 1) {
        return Vec::new();
    }

    let mut emotes = Vec::new();
    if let Some(options) = meta.get(13) {
        if let Some(emote) = bilibili_emote_from(options, emote_alt(content).as_deref(), true) {
            emotes.push(emote);
        }
    }

    // info[0][15] 可能是对象，也可能是 JSON 字符串；extra 里面再套一层 JSON 字符串。
    let roots: Vec<Value> = match meta.get(15) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| json_object(Some(item)))
            .collect(),
        value => json_object(value).into_iter().collect(),
    };
    for root in roots {
        let extra = json_object(root.get("extra")).unwrap_or(root);
        let raw_emots = extra
            .get("emots")
            .or_else(|| extra.get("emoticons"))
            .cloned();
        let parsed = match raw_emots {
            Some(Value::String(text)) => serde_json::from_str::<Value>(&text).ok(),
            Some(value) => Some(value),
            None => None,
        };
        let Some(Value::Object(map)) = parsed else {
            continue;
        };
        for (key, value) in map {
            let alt = emote_alt(&key).unwrap_or_else(|| key.clone());
            let token = format!("[{alt}]");
            // 只收正文里实际出现的表情，避免把整个表情包都渲染出来。
            if !content.contains(&token) && !content.contains(&key) {
                continue;
            }
            if let Some(emote) = bilibili_emote_from(&value, Some(&alt), false) {
                emotes.push(emote);
            }
        }
    }

    // 同一条消息里同一个 alt 只保留第一张图；再按正文占位符的先后排序，
    // 前端按 [alt] 扫描时与后端顺序一致。没有占位符的（纯图片）排在最后。
    let mut unique: Vec<DanmakuEmote> = Vec::new();
    for emote in emotes {
        if !unique.iter().any(|item| item.alt == emote.alt) {
            unique.push(emote);
        }
    }
    unique.sort_by_key(|emote| {
        content
            .find(&format!("[{}]", emote.alt))
            .unwrap_or(usize::MAX)
    });
    unique
}

fn string_at(value: &Value, path: &str) -> String {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn u64_at(value: &Value, path: &str) -> u64 {
    let Some(item) = value.pointer(path) else {
        return 0;
    };
    if let Some(number) = item.as_u64() {
        return number;
    }
    // 平台偶尔把价格下发成 30.0 / "30.0"；按元取整，避免 SC 金额落到 0 元档。
    let number = item
        .as_f64()
        .or_else(|| item.as_str().and_then(|text| text.trim().parse().ok()));
    number
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.round() as u64)
        .unwrap_or(0)
}

/// 读取 B 站 SC 的卡片样式。server 会为不同价格档下发背景图/颜色/头像框，
/// 这里原样透传，前端才能按 B 站原版绘制，而不是自己猜一套配色。
fn bilibili_super_chat(data: &Value, price: u64, message: String) -> SuperChatInfo {
    let string = |path: &str| string_at(data, path);
    let asset = |path: &str| bilibili_asset_url(&string(path)).unwrap_or_default();
    SuperChatInfo {
        price,
        message,
        background_image: asset("/background_image"),
        background_color: string("/background_color"),
        background_color_start: string("/background_color_start"),
        background_color_end: string("/background_color_end"),
        background_bottom_color: string("/background_bottom_color"),
        background_price_color: string("/background_price_color"),
        background_icon: asset("/background_icon"),
        message_font_color: string("/message_font_color"),
        face: {
            let face = string("/uinfo/base/face");
            let raw = if face.is_empty() {
                string("/user_info/face")
            } else {
                face
            };
            bilibili_asset_url(&raw).unwrap_or_default()
        },
        face_frame: {
            let frame = string("/uinfo/uhead_frame/frame_img");
            let raw = if frame.is_empty() {
                string("/user_info/face_frame")
            } else {
                frame
            };
            bilibili_asset_url(&raw).unwrap_or_default()
        },
        name_color: {
            let color = string("/uinfo/base/name_color_str");
            if color.is_empty() {
                string("/user_info/name_color")
            } else {
                color
            }
        },
    }
}

fn parse_message(body: &[u8]) -> Option<DanmakuMessage> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let cmd = value.get("cmd")?.as_str()?;
    let cmd = cmd.split(':').next().unwrap_or(cmd);
    let data = value.get("data").cloned().unwrap_or(Value::Null);

    match cmd {
        "DANMU_MSG" => {
            let info = value.get("info")?.as_array()?;
            let content = info
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let emotes = bilibili_emotes(&content, info);
            if content.trim().is_empty() && emotes.is_empty() {
                return None;
            }
            let user = info
                .get(2)
                .and_then(|item| item.get(1))
                .and_then(Value::as_str)
                .map(str::to_string);
            let color = info
                .first()
                .and_then(|item| item.get(3))
                .and_then(Value::as_u64)
                .unwrap_or(0xFFFFFF) as u32;
            // B 站弹幕模式：4=底部固定，5=顶部固定，其余（1/2/3/6/7）先按滚动处理。
            let mode = info
                .first()
                .and_then(|item| item.get(1))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let position = match mode {
                4 => "bottom",
                5 => "top",
                _ => "scroll",
            };
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "chat".into(),
                position: position.into(),
                user,
                content,
                color,
                emotes,

                super_chat: None,
            })
        }
        "SEND_GIFT_V2" => parse_gift_v2(&data),
        "SEND_GIFT" => {
            let gift = data.get("giftName").and_then(Value::as_str)?;
            let num = data.get("num").and_then(Value::as_u64).unwrap_or(1);
            let user = data
                .get("uname")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "gift".into(),
                user,
                content: format!("赠送 {gift} × {num}"),
                color: 0xFFB027,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        "SUPER_CHAT_MESSAGE" => {
            let text = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let price = u64_at(&data, "/price");
            // 空 SC `{}` 不应落成 `[0 元] ` 的假事件。
            if price == 0 && text.trim().is_empty() {
                return None;
            }
            let user = {
                let name = string_at(&data, "/uinfo/base/name");
                if name.is_empty() {
                    string_at(&data, "/user_info/uname")
                } else {
                    name
                }
            };
            let user = (!user.is_empty()).then_some(user);
            let super_chat = bilibili_super_chat(&data, price, text.clone());
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "super_chat".into(),
                user,
                content: format!("[{price} 元] {text}"),
                color: 0x2EA7E0,
                position: "scroll".into(),
                emotes: Vec::new(),
                super_chat: Some(super_chat),
            })
        }
        "GUARD_BUY" => {
            let gift = data.get("gift_name").and_then(Value::as_str)?;
            let num = data.get("num").and_then(Value::as_u64).unwrap_or(1);
            let user = data
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "guard".into(),
                user,
                content: format!("开通了 {gift} × {num}"),
                color: 0xA06BFF,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_fixture(state: &str, code: Option<&str>) -> DanmakuStatus {
        DanmakuStatus {
            room_id: "1".into(),
            platform: "douyin".into(),
            state: state.into(),
            code: code.map(str::to_string),
            message: None,
            refs: 1,
            writers: 1,
            dropped: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn connection_status_maps_internal_states_to_frontend_codes() {
        let mut huya = status_fixture("connected", Some("identity_unconfirmed"));
        assert_eq!(danmaku_connection_code(Some(&huya)), "connected");
        huya.platform = "huya".into();
        assert_eq!(danmaku_connection_code(Some(&huya)), "connected_unverified");
        huya.state = "reconnecting".into();
        assert_eq!(danmaku_connection_code(Some(&huya)), "connecting");
        huya.state = "connected".into();
        huya.code = None;
        assert_eq!(danmaku_connection_code(Some(&huya)), "connected");
        assert_eq!(danmaku_connection_code(None), "disconnected");
        assert_eq!(
            danmaku_connection_code(Some(&status_fixture("connected", None))),
            "connected"
        );
        assert_eq!(
            danmaku_connection_code(Some(&status_fixture("connecting", None))),
            "connecting"
        );
        assert_eq!(
            danmaku_connection_code(Some(&status_fixture("reconnecting", None))),
            "connecting"
        );
        assert_eq!(
            danmaku_connection_code(Some(&status_fixture("stopped", None))),
            "disconnected"
        );
        for (code, expected) in [
            ("proxy_config", "proxy_config"),
            ("proxy_restricted", "proxy_restricted"),
            ("proxy_unavailable", "proxy_unavailable"),
            ("proxy_unknown", "proxy_unavailable"),
            ("proxy_stale", "proxy_unavailable"),
        ] {
            assert_eq!(
                danmaku_connection_code(Some(&status_fixture("blocked", Some(code)))),
                expected,
                "code={code}"
            );
        }
    }

    #[test]
    fn platform_errors_keep_proxy_and_auth_categories_apart() {
        let blocked = DanmakuError::from(crate::platform::PlatformError::Proxy(
            crate::proxy::Blocked::stale(),
        ));
        assert!(matches!(blocked, DanmakuError::Blocked(ref b) if b.code == "proxy_stale"));

        let network =
            DanmakuError::from(crate::platform::PlatformError::Network("连接超时".into()));
        assert!(matches!(network, DanmakuError::Transport(_)));
        assert_eq!(network.code(), "danmaku_network");

        let auth = DanmakuError::from(crate::platform::PlatformError::Upstream {
            code: -101,
            message: "账号未登录".into(),
        });
        assert!(matches!(auth, DanmakuError::AuthRejected(_)));
        assert_eq!(auth.code(), "danmaku_auth_rejected");
    }

    #[test]
    fn uid_from_cookie_requires_a_positive_numeric_id() {
        assert_eq!(
            uid_from_cookie("SESSDATA=x; DedeUserID=352130563; buvid3=8E1A-test"),
            Some(352130563)
        );
        assert!(uid_from_cookie("DedeUserID=0; buvid3=A").is_none());
        assert!(uid_from_cookie("DedeUserID=abc; buvid3=A").is_none());
        assert!(uid_from_cookie("buvid3=A").is_none());
    }

    #[test]
    fn chat_drops_user_but_special_events_keep_it() {
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let mut chat = record_message("chat");
            drop_chat_user(platform, &mut chat);
            assert!(chat.user.is_none(), "{platform} 普通聊天不应保留用户名");

            let mut gift = record_message("gift");
            drop_chat_user(platform, &mut gift);
            assert_eq!(
                gift.user.as_deref(),
                Some("观众"),
                "{platform} 礼物要保留用户名"
            );
        }
    }

    #[test]
    fn auth_body_carries_login_identity_or_zero() {
        let authed = DanmuSession {
            token: "t".into(),
            hosts: Vec::new(),
            room_id: 732,
            uid: 352130563,
            buvid: "buvid".into(),
        };
        let body: Value = serde_json::from_slice(&auth_body(&authed)).expect("json");
        assert_eq!(body["uid"], 352130563);
        assert_eq!(body["buvid"], "buvid");
        assert_eq!(body["roomid"], 732);

        let anon = DanmuSession {
            token: "t".into(),
            hosts: Vec::new(),
            room_id: 732,
            uid: 0,
            buvid: String::new(),
        };
        let body: Value = serde_json::from_slice(&auth_body(&anon)).expect("json");
        assert_eq!(body["uid"], 0);
        assert_eq!(body["buvid"], "");
    }

    #[test]
    fn auth_rejection_invalidates_bili_session_immediately() {
        let outcome = parse_frame(&packet(8, br#"{"code":-101}"#));
        assert_eq!(outcome.auth, Some(-101));
        let err = auth_code_result(outcome.auth.unwrap()).expect_err("非 0 code 必须报错");
        assert!(should_invalidate_token(&err), "{err}");
        assert!(err.contains("弹幕认证被拒"));
        assert!(err.contains("code=-101"));

        let mut state = BiliSessionState::new();
        state.session = Some(DanmuSession {
            token: "old-token".into(),
            hosts: Vec::new(),
            room_id: 1,
            uid: 0,
            buvid: String::new(),
        });
        state.note_failure(&err);
        assert!(state.session.is_none(), "鉴权被拒后必须立即丢弃失效 token");
        assert_eq!(state.failures, 0, "鉴权失败不应继续累计普通失败次数");
        assert_eq!(state.auth_rejections, 1);

        // code=0 是成功回包，不作废 token。
        let ok = auth_code_result(0);
        assert!(ok.is_ok());
        assert!(!should_invalidate_token("普通断流"));
        let mut state = BiliSessionState::new();
        state.session = Some(DanmuSession {
            token: "token".into(),
            hosts: Vec::new(),
            room_id: 1,
            uid: 0,
            buvid: String::new(),
        });
        state.note_failure("普通断流");
        assert!(state.session.is_some());
        assert_eq!(state.failures, 1);
    }

    fn test_bili_session(uid: u64) -> DanmuSession {
        DanmuSession {
            token: format!("token-{uid}"),
            hosts: Vec::new(),
            room_id: 1,
            uid,
            buvid: String::new(),
        }
    }

    #[test]
    fn bili_consecutive_auth_rejections_fallback_to_anonymous_until_credential_changes() {
        let auth_err = format!("{AUTH_REJECTED_PREFIX}（code=-101），token 可能已过期");
        let mut state = BiliSessionState::new();
        assert!(state.prefer_authed(), "初始应优先申请登录态 token");

        // 第 1 次 op=8 被拒：作废当前 token，但仍再给一次新登录态 token 机会。
        state.session = Some(test_bili_session(42));
        state.note_failure(&auth_err);
        assert!(state.session.is_none());
        assert!(state.prefer_authed());
        assert_eq!(state.auth_rejections, 1);

        // 连续第 2 次被拒：高度疑似 Cookie 外部失效，回退匿名弹幕连接。
        state.session = Some(test_bili_session(42));
        state.note_failure(&auth_err);
        assert!(state.session.is_none());
        assert!(!state.prefer_authed());
        assert_eq!(state.auth_rejections, 2);

        // 匿名连接成功不能清零认证拒绝计数，避免下次普通断流又切回坏 Cookie。
        state.note_auth_ok(false);
        assert!(!state.prefer_authed());
        assert_eq!(state.auth_rejections, 2);

        // 用户重新扫码或换号：指纹变化立即刷新会话并恢复登录态。
        assert!(state.sync_credential(Some("new-fp".into())));
        assert!(state.session.is_none());
        assert_eq!(state.auth_rejections, 0);
        assert_eq!(state.failures, 0);
        assert!(state.prefer_authed());
        assert!(!state.sync_credential(Some("new-fp".into())));

        // 登录态连接成功（uid > 0）才清零认证拒绝计数。
        state.note_failure(&auth_err);
        assert_eq!(state.auth_rejections, 1);
        state.session = Some(test_bili_session(42));
        state.note_auth_ok(true);
        assert_eq!(state.auth_rejections, 0);
        assert_eq!(state.failures, 0);
    }

    #[test]
    fn bili_credential_change_invalidates_cached_session_on_ordinary_reconnect() {
        let mut state = BiliSessionState::new();
        assert!(state.sync_credential(Some("old-fp".into())));
        state.session = Some(test_bili_session(42));

        // 普通断流一次不清缓存会话，仍可复用原 token。
        state.note_failure("弹幕连接被服务端关闭");
        assert!(state.session.is_some());
        assert_eq!(state.failures, 1);

        // 换号（新指纹）或退出/过期（None）都必须立刻刷新会话。
        assert!(state.sync_credential(Some("new-fp".into())));
        assert!(state.session.is_none());
        assert_eq!(state.failures, 0);
        assert_eq!(state.auth_rejections, 0);

        state.session = Some(test_bili_session(7));
        state.note_failure("弹幕连接结束");
        assert!(state.session.is_some());
        assert_eq!(state.failures, 1);
        assert!(state.sync_credential(None));
        assert!(state.session.is_none());
        assert_eq!(state.failures, 0);
        assert_eq!(state.auth_rejections, 0);
    }

    fn record_message(kind: &str) -> DanmakuMessage {
        DanmakuMessage {
            offset_ms: 0,
            kind: kind.into(),
            user: Some("观众".into()),
            content: format!("{kind} 内容"),
            color: 0x00_FF_FF,
            position: "scroll".into(),
            emotes: Vec::new(),
            super_chat: None,
        }
    }

    #[test]
    fn record_rules_keep_chat_and_unknown_kinds() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("record.jsonl");
        let writer =
            RecordWriter::new(&path, RecordRules::new(true, false, false)).expect("writer");
        for kind in ["chat", "gift", "super_chat", "guard", "system"] {
            writer.push(&record_message(kind), "test:1", 1_000);
        }
        let (finished, count) = writer.finish();
        assert_eq!(finished, path);
        assert_eq!(count, 3, "chat、gift、未知事件应保留，SC/舰长应过滤");
        let text = std::fs::read_to_string(&path).expect("jsonl");
        assert!(text.contains("\"k\":\"chat\""));
        assert!(text.contains("\"k\":\"gift\""));
        assert!(text.contains("\"k\":\"system\""));
        assert!(!text.contains("\"k\":\"super_chat\""));
        assert!(!text.contains("\"k\":\"guard\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_omits_user_field_when_absent() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("user.jsonl");
        let writer = RecordWriter::new(&path, RecordRules::new(true, true, true)).expect("writer");
        let mut chat = record_message("chat");
        chat.user = None;
        writer.push(&chat, "test:1", 1_000);
        writer.push(&record_message("gift"), "test:2", 1_100);
        let (_, count) = writer.finish();
        assert_eq!(count, 2);
        let text = std::fs::read_to_string(&path).expect("jsonl");
        let chat_line = text
            .lines()
            .find(|line| line.contains(r#""k":"chat""#))
            .unwrap();
        let gift_line = text
            .lines()
            .find(|line| line.contains(r#""k":"gift""#))
            .unwrap();
        assert!(
            !chat_line.contains(r#""u""#),
            "聊天不应写 u 字段：{chat_line}"
        );
        assert!(
            gift_line.contains(r#""u":"观众""#),
            "礼物应保留发送者：{gift_line}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finished_writer_drops_events_that_arrive_after_stop() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("late.jsonl");
        let writer = RecordWriter::new(&path, RecordRules::new(true, true, true)).expect("writer");
        writer.push(&record_message("chat"), "test:1", 1_000);
        let (_, count) = writer.finish();
        assert_eq!(count, 1);
        // 收尾合并分片期间弹幕连接可能还活着；writer 已 finish，晚到事件必须被丢弃，
        // 否则它们会以超过视频时长的 t 留在 JSONL 里。
        writer.push(&record_message("gift"), "test:2", 1_200);
        let text = std::fs::read_to_string(&path).expect("jsonl");
        assert_eq!(text.lines().count(), 1, "finish 之后不能再写入");
        assert!(text.contains(r#""k":"chat""#));
        assert!(!text.contains(r#""k":"gift""#));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_keeps_duplicate_events() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("duplicate.jsonl");
        let writer = RecordWriter::new(&path, RecordRules::default()).expect("writer");
        let message = record_message("gift");
        // 平台重复下发同一帧时必须原样保留两条，不做去重。
        writer.push(&message, "test:1", 1_000);
        writer.push(&message, "test:2", 1_001);
        let (_, count) = writer.finish();
        assert_eq!(count, 2);
        let text = std::fs::read_to_string(&path).expect("jsonl");
        assert_eq!(text.lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_record_file_is_removed() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("empty.jsonl");
        let writer =
            RecordWriter::new(&path, RecordRules::new(false, false, false)).expect("writer");
        writer.push(&record_message("gift"), "test:1", 1_000);
        let (_, count) = writer.finish();
        assert_eq!(count, 0);
        assert!(!path.exists(), "0 条事件时不能留下空 JSONL");
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn test_room() -> RoomRecord {
        RoomRecord {
            soop_start_source: None,
            id: "room-1".into(),
            platform: "bilibili".into(),
            room_key: "100".into(),
            canonical_url: "https://live.bilibili.com/100".into(),
            title: "测试".into(),
            host_name: "主播".into(),
            avatar_url: None,
            cover_url: None,
            area_name: None,
            is_live: true,
            started_at: None,
            online: None,
            auto_record: false,
            monitor_paused: false,
            record_qn: 0,
            view_qn: 0,
            record_line: None,
            last_checked_at: None,
            last_session_id: None,
            last_session_started_at: None,
            last_session_duration_ms: 0,
            last_session_status: None,
            last_session_reason: None,
            last_session_file_size: 0,
            last_session_quality: None,
            last_session_video_width: None,
            last_session_video_height: None,
            last_session_specs_mixed: false,
            note: String::new(),
            tags: String::new(),
            title_include: None,
            title_exclude: None,
            split_max_duration_sec: None,
            split_max_size_mb: None,
            notify_live: None,
            notify_error: None,
            created_at: 0,
            updated_at: 0,
            platform_uid: None,
            batch_follow: false,
            internal_room_id: None,
            removed_at: None,
        }
    }

    #[test]
    fn rejoining_a_recorded_room_never_delivers_previous_view_messages() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let conn = RoomConn::new(test_room());
        let writer = RecordWriter::new(&dir.join("track.jsonl"), RecordRules::default()).unwrap();
        conn.writers.lock().unwrap().push(writer.clone());
        let mut batch = LiveBatch::default();
        let mut window = Instant::now();
        let mut count = 0;
        let mut send = |generation: u64, content: &str, batch: &mut LiveBatch| {
            conn.view_generation.store(generation, Ordering::SeqCst);
            let mut message = record_message("chat");
            message.content = content.into();
            accept(&conn, &mut window, &mut count, batch, message);
        };
        send(1, "first", &mut batch);
        conn.view_generation.store(0, Ordering::SeqCst);
        assert!(batch.take_current(&conn).is_none());
        send(0, "record only", &mut batch);
        assert!(batch.take_current(&conn).is_none());
        send(2, "previous", &mut batch);
        send(3, "current", &mut batch);
        let payload = batch.take_current(&conn).unwrap();
        assert_eq!(payload.view_generation.as_deref(), Some("3"));
        assert_eq!(payload.messages.len(), 1);
        assert_eq!(payload.messages[0].content, "current");
        assert!(batch.take_current(&conn).is_none());
        assert_eq!(writer.finish().1, 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fan_out_keeps_same_text_and_shares_rid_rx_without_leaking_to_ipc() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let conn = RoomConn::new(test_room());
        let first =
            RecordWriter::new(&dir.join("a.jsonl"), RecordRules::default()).expect("writer");
        let second =
            RecordWriter::new(&dir.join("b.jsonl"), RecordRules::default()).expect("writer");
        {
            let mut writers = conn.writers.lock().expect("writers");
            for writer in [&first, &second] {
                conn.track_writer(writer);
                writers.push(writer.clone());
            }
        }
        let mut window = Instant::now();
        let mut count = 0;
        conn.view_generation.store(1, Ordering::SeqCst);
        let mut batch = LiveBatch::default();
        for user in ["甲", "乙"] {
            let mut chat = record_message("chat");
            chat.content = "666".into();
            chat.user = Some(user.into());
            accept(&conn, &mut window, &mut count, &mut batch, chat);
        }
        let payload = batch.take_current(&conn).unwrap();
        assert_eq!(payload.messages.len(), 2, "同时同文消息必须全部保留");
        assert!(payload
            .messages
            .iter()
            .all(|message| message.user.is_none()));
        let ipc = serde_json::to_string(&payload).expect("ipc json");
        assert!(
            !ipc.contains("rid") && !ipc.contains("rx"),
            "观看 IPC 不携带接收标识: {ipc}"
        );
        assert!(
            !ipc.contains('甲') && !ipc.contains('乙'),
            "观看 IPC 不携带普通聊天用户名: {ipc}"
        );

        second.resolve_trial(&first, Some(0));
        assert_eq!(first.excluded().len(), 2);
        assert!(second.excluded().is_empty());
        let (_, count_a) = first.finish();
        let (_, count_b) = second.finish();
        assert_eq!((count_a, count_b), (2, 2));
        let read_rows = |name: &str| -> Vec<Value> {
            std::fs::read_to_string(dir.join(name))
                .expect("jsonl")
                .lines()
                .map(|line| serde_json::from_str(line).expect("row"))
                .collect()
        };
        let rows_a = read_rows("a.jsonl");
        let rows_b = read_rows("b.jsonl");
        assert_eq!(rows_a.len(), 2);
        assert_eq!(rows_b.len(), 2);
        let mut seqs = Vec::new();
        for (row, twin) in rows_a.iter().zip(&rows_b) {
            assert_eq!(row["c"], "666");
            assert!(row.get("u").is_none(), "普通聊天不写用户名: {row}");
            assert_eq!(row["rid"], twin["rid"], "双写拿到同一接收标识");
            assert_eq!(row["rx"], twin["rx"], "双写拿到同一接收时刻");
            assert!(row["t"].as_i64().expect("t") >= 0);
            let rid = row["rid"].as_str().expect("rid");
            let (prefix, seq) = rid.rsplit_once(':').expect("instance:seq");
            assert_eq!(prefix, conn.receive_id);
            seqs.push(seq.parse::<u64>().expect("seq"));
            let rx = row["rx"].as_i64().expect("rx");
            assert!(
                (conn.started_wall_ms..=now_ms() + 5).contains(&rx),
                "rx={rx}"
            );
        }
        assert!(
            seqs[0] >= 1 && seqs[1] > seqs[0],
            "同实例序号递增: {seqs:?}"
        );
        assert!(rows_a[0]["rx"].as_i64() <= rows_a[1]["rx"].as_i64());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conn_gap_counts_only_disconnects_after_established() {
        let t0 = Instant::now();
        let mut gap = ConnGap::default();
        // 首次建连前的连接中与失败重试不算断线。
        gap.observe("connecting", false, t0);
        gap.observe("reconnecting", false, t0 + Duration::from_secs(5));
        assert_eq!(gap.elapsed_ms(t0 + Duration::from_secs(5)), 0);
        gap.observe("connected", true, t0 + Duration::from_secs(6));
        gap.observe("reconnecting", true, t0 + Duration::from_secs(10));
        assert_eq!(gap.elapsed_ms(t0 + Duration::from_secs(15)), 5_000);
        gap.observe("connected", true, t0 + Duration::from_secs(20));
        assert_eq!(gap.elapsed_ms(t0 + Duration::from_secs(30)), 10_000);
        gap.observe("blocked", true, t0 + Duration::from_secs(31));
        gap.observe("connected", true, t0 + Duration::from_secs(33));
        assert_eq!(gap.elapsed_ms(t0 + Duration::from_secs(40)), 12_000);
        gap.observe("reconnecting", true, t0 + Duration::from_secs(50));
        gap.observe("stopped", true, t0 + Duration::from_secs(54));
        assert_eq!(gap.elapsed_ms(t0 + Duration::from_secs(100)), 16_000);
    }

    #[test]
    fn room_connection_tracks_interruption_for_each_writer_after_establish() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let conn = RoomConn::new(test_room());
        let first =
            RecordWriter::new(&dir.join("a.jsonl"), RecordRules::default()).expect("writer");
        let second =
            RecordWriter::new(&dir.join("b.jsonl"), RecordRules::default()).expect("writer");
        {
            let mut writers = conn.writers.lock().expect("writers");
            for writer in [&first, &second] {
                conn.track_writer(writer);
                writers.push(writer.clone());
            }
        }
        // 首次建连前的失败重试不计断线。
        assert!(conn.update_status("reconnecting", Some("danmaku_network"), None));
        assert_eq!(first.interrupted_ms(), 0);
        assert_eq!(second.interrupted_ms(), 0);
        assert!(conn.update_status("connected", None, None));
        assert!(!conn.update_status("connected", None, None));
        std::thread::sleep(Duration::from_millis(10));
        assert!(conn.update_status("reconnecting", Some("danmaku_network"), None));
        std::thread::sleep(Duration::from_millis(25));
        assert!(first.interrupted_ms() >= 15);
        assert!(second.interrupted_ms() >= 15);
        assert!(conn.update_status("connected", None, None));
        let done_first = first.interrupted_ms();
        let done_second = second.interrupted_ms();
        assert!(done_first >= 15 && done_second >= 15);
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(first.interrupted_ms(), done_first, "恢复后停止计时");
        assert_eq!(second.interrupted_ms(), done_second);

        // 收尾会冻结仍在进行的断线，detach 后查询不再增长；写入失败次数仍可读。
        assert!(conn.update_status("reconnecting", Some("danmaku_network"), None));
        std::thread::sleep(Duration::from_millis(10));
        let (_, count) = first.finish();
        assert_eq!(count, 0);
        let frozen = first.interrupted_ms();
        assert!(frozen > done_first);
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(first.interrupted_ms(), frozen, "finish 后中断时长冻结");
        assert!(conn.update_status("connected", None, None));
        assert_eq!(first.interrupted_ms(), frozen, "finish 后忽略后续状态");
        assert_eq!(first.write_errors(), 0);
        first.inner.lock().expect("inner").write_errors = 3;
        assert_eq!(first.write_errors(), 3, "finish 后仍可读写入失败次数");
        let (_, count_second) = second.finish();
        assert_eq!(count_second, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn danmu_packet(json_body: &str) -> Vec<u8> {
        packet(5, json_body.as_bytes())
    }

    #[test]
    fn batch_meter_aggregates_for_a_minute() {
        let start = Instant::now();
        let mut meter = BatchMeter::new(start);
        assert_eq!(meter.record(3, start + Duration::from_secs(10)), None);
        assert_eq!(meter.record(5, start + Duration::from_secs(59)), None);
        assert_eq!(
            meter.record(2, start + Duration::from_secs(60)),
            Some((3, 10))
        );
        // 汇总后窗口清零，下一分钟重新累计。
        assert_eq!(meter.record(1, start + Duration::from_secs(61)), None);
        assert_eq!(
            meter.record(4, start + Duration::from_secs(120)),
            Some((2, 5))
        );
    }

    #[test]
    fn packet_header_is_big_endian() {
        let bytes = packet(7, b"{}");
        assert_eq!(u32::from_be_bytes(bytes[0..4].try_into().unwrap()), 18);
        assert_eq!(u16::from_be_bytes(bytes[4..6].try_into().unwrap()), 16);
        assert_eq!(u16::from_be_bytes(bytes[6..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(bytes[8..12].try_into().unwrap()), 7);
    }

    #[test]
    fn parses_chat_message() {
        // JSON 不支持 0x 字面量，这里的颜色是 0x123456 的十进制。
        let json = r#"{"cmd":"DANMU_MSG","info":[[0,1,25,1193046,0,0,0,""],"哈哈哈",[42,"小明",0,0,0,10000,1,""]]}"#;
        let outcome = parse_frame(&danmu_packet(json));
        assert_eq!(outcome.messages.len(), 1);
        let message = &outcome.messages[0];
        assert_eq!(message.kind, "chat");
        assert_eq!(message.content, "哈哈哈");
        assert_eq!(message.user.as_deref(), Some("小明"));
        assert_eq!(message.color, 0x123456);
    }

    #[test]
    fn maps_bilibili_danmaku_mode_to_position() {
        // 普通/顶部/底部：B 站 DANMU_MSG 的 info[0][1] 分别是 1/5/4。
        for (mode, expected) in [(1, "scroll"), (5, "top"), (4, "bottom")] {
            let json = format!(
                r#"{{"cmd":"DANMU_MSG","info":[[0,{mode},25,16777215,0,0,0,""],"测试",[42,"小明"]]}}"#
            );
            let outcome = parse_frame(&danmu_packet(&json));
            assert_eq!(outcome.messages.len(), 1);
            assert_eq!(outcome.messages[0].position, expected, "mode={mode}");
        }
    }

    #[test]
    fn parses_bilibili_pure_emote() {
        let json = r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,0,0,0,"",0,0,0,0,1,{"url":"//i0.hdslb.com/bfs/live/emote.png","width":"183","height":60,"is_dynamic":1,"emoticon_unique":"official_13"}],"[空之轨迹1st表情包_对不起]",[42,"小明"]]}"#;
        let outcome = parse_frame(&danmu_packet(json));
        assert_eq!(outcome.messages.len(), 1);
        let message = &outcome.messages[0];
        assert_eq!(message.content, "[空之轨迹1st表情包_对不起]");
        assert_eq!(message.emotes.len(), 1);
        let emote = &message.emotes[0];
        assert_eq!(emote.url, "https://i0.hdslb.com/bfs/live/emote.png");
        assert_eq!(emote.width, 183);
        assert_eq!(emote.height, 60);
        assert_eq!(emote.alt, "空之轨迹1st表情包_对不起");
        assert!(emote.animated);
        assert!(emote.large);
    }

    #[test]
    fn parses_bilibili_mixed_text_emote() {
        // 文字+表情混排：dm_type 可能仍是 0，但 info[0][13] 带表情元数据。
        // alt 必须取正文里的 [名字]，前端才能用它把整段拆成文字/表情片段。
        let json = r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,0,0,0,"",0,0,0,0,0,{"url":"//i0.hdslb.com/bfs/live/emote.png","width":183,"height":60,"is_dynamic":0}],"前方高能[嘻嘻]快跑",[42,"小明"]]}"#;
        let outcome = parse_frame(&danmu_packet(json));
        assert_eq!(outcome.messages.len(), 1);
        let message = &outcome.messages[0];
        assert_eq!(message.content, "前方高能[嘻嘻]快跑");
        assert_eq!(message.emotes.len(), 1);
        assert_eq!(message.emotes[0].alt, "嘻嘻");
        assert!(message.emotes[0].large);
    }

    #[test]
    fn parses_bilibili_multiple_inline_emotes_in_order() {
        // 内联小表情：info[0][15] 可能是 JSON 字符串，extra 里 emots 又是对象映射；
        // 一条消息可带多个不同表情，顺序以正文 [名字] 为准。
        let extra = serde_json::json!({
            "emots": {
                "[狗头]": {
                    "url": "//i0.hdslb.com/bfs/live/dog.png",
                    "width": 162,
                    "height": 162
                },
                "[笑哭]": {
                    "url": "//i0.hdslb.com/bfs/live/laugh.png",
                    "width": 162,
                    "height": 162
                }
            }
        })
        .to_string();
        let json = serde_json::json!({
            "cmd": "DANMU_MSG",
            "info": [
                [0, 1, 25, 16777215, 0, 0, 0, "", 0, 0, 0, 0, 0, "{}", 0, { "extra": extra }],
                "开头[笑哭]中间[狗头]结尾",
                [42, "小明"]
            ]
        })
        .to_string();
        let outcome = parse_frame(&danmu_packet(&json));
        assert_eq!(outcome.messages.len(), 1);
        let message = &outcome.messages[0];
        assert_eq!(message.content, "开头[笑哭]中间[狗头]结尾");
        assert_eq!(message.emotes.len(), 2);
        assert_eq!(message.emotes[0].alt, "笑哭");
        assert_eq!(message.emotes[1].alt, "狗头");
        assert_eq!(
            message.emotes[0].url,
            "https://i0.hdslb.com/bfs/live/laugh.png"
        );
        assert_eq!(message.emotes[0].width, 162);
        assert!(!message.emotes[0].large);
    }

    #[test]
    fn keeps_unicode_emoji_as_text() {
        // Unicode emoji 不进入 emotes，仍由 Canvas 字体绘制；不能因为解析表情把正文丢掉。
        let json =
            r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,0,0,0,""],"太强了😂🎉",[42,"小明"]]}"#;
        let outcome = parse_frame(&danmu_packet(json));
        assert_eq!(outcome.messages.len(), 1);
        assert_eq!(outcome.messages[0].content, "太强了😂🎉");
        assert!(outcome.messages[0].emotes.is_empty());
    }

    #[test]
    fn rejects_emote_urls_outside_bilibili_cdn() {
        assert_eq!(
            bilibili_asset_url("//i0.hdslb.com/bfs/live/emote.png").as_deref(),
            Some("https://i0.hdslb.com/bfs/live/emote.png")
        );
        assert_eq!(
            bilibili_asset_url("http://i0.hdslb.com/bfs/live/emote.png").as_deref(),
            Some("https://i0.hdslb.com/bfs/live/emote.png")
        );
        assert!(bilibili_asset_url("http://evil.example/emote.png").is_none());
        assert!(bilibili_asset_url("http://i0.hdslb.com@evil.example/emote.png").is_none());
        assert!(bilibili_asset_url("https://evil.example/emote.png").is_none());
        assert!(bilibili_asset_url("https://i0.hdslb.com.evil.example/emote.png").is_none());
        assert!(bilibili_asset_url("https://evil.example#@i0.hdslb.com/emote.png").is_none());
        assert!(bilibili_asset_url("https://i0.hdslb.com@evil.example/emote.png").is_none());
        assert!(bilibili_asset_url("https://user@i0.hdslb.com/emote.png").is_none());
        assert!(bilibili_asset_url("javascript:alert(1)").is_none());
        assert!(bilibili_asset_url("data:image/png;base64,AAAA").is_none());
    }

    #[test]
    fn super_chat_asset_urls_are_whitelisted_and_upgraded() {
        let sc = r##"{"cmd":"SUPER_CHAT_MESSAGE","data":{"message":"加油","price":"30","background_image":"http://i0.hdslb.com/bfs/live/bg.png","background_icon":"//i0.hdslb.com/bfs/live/icon.png","uinfo":{"base":{"name":"乙","face":"javascript:alert(1)"}},"uhead_frame":{"frame_img":"https://evil.example/frame.png"}}}"##;
        let outcome = parse_frame(&danmu_packet(sc));
        let card = outcome.messages[0]
            .super_chat
            .as_ref()
            .expect("super chat style");
        assert_eq!(
            card.background_image,
            "https://i0.hdslb.com/bfs/live/bg.png"
        );
        assert_eq!(
            card.background_icon,
            "https://i0.hdslb.com/bfs/live/icon.png"
        );
        assert_eq!(card.face, "", "javascript: 头像地址必须清空");
        assert_eq!(card.face_frame, "", "非白名单头像框地址必须清空");
    }

    #[test]
    fn writer_persists_emote_for_replay() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("emote.jsonl");
        let writer = RecordWriter::new(&path, RecordRules::new(true, true, true)).expect("writer");
        let mut chat = record_message("chat");
        chat.content = "[表情]".into();
        chat.emotes = vec![
            DanmakuEmote {
                url: "https://i0.hdslb.com/bfs/live/emote.png".into(),
                width: 183,
                height: 60,
                alt: "表情".into(),
                animated: false,
                large: true,
            },
            DanmakuEmote {
                url: "https://i0.hdslb.com/bfs/live/second.png".into(),
                width: 40,
                height: 40,
                alt: "第二个".into(),
                animated: true,
                large: false,
            },
        ];
        writer.push(&chat, "test:1", 1_000);
        let (_, count) = writer.finish();
        assert_eq!(count, 1);
        let text = std::fs::read_to_string(&path).expect("jsonl");
        let row: Value = serde_json::from_str(text.trim()).expect("json row");
        assert_eq!(
            row["e"][0]["url"],
            "https://i0.hdslb.com/bfs/live/emote.png"
        );
        assert_eq!(row["e"][0]["width"], 183);
        assert_eq!(row["e"][0]["height"], 60);
        assert_eq!(row["e"][0]["alt"], "表情");
        assert_eq!(row["e"][0]["animated"], false);
        assert_eq!(row["e"][1]["alt"], "第二个");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_gift_and_super_chat() {
        let gift = r#"{"cmd":"SEND_GIFT","data":{"giftName":"辣条","num":3,"uname":"甲"}}"#;
        let outcome = parse_frame(&danmu_packet(gift));
        assert_eq!(outcome.messages[0].kind, "gift");
        assert_eq!(outcome.messages[0].content, "赠送 辣条 × 3");

        let sc = r##"{"cmd":"SUPER_CHAT_MESSAGE","data":{"message":"加油","price":"30","background_color":"#2EA7E0","background_color_start":"#2EA7E0","background_color_end":"#1E88E5","background_bottom_color":"#1565C0","background_price_color":"#FFFFFF","background_image":"https://i0.hdslb.com/bfs/live/bg.png","background_icon":"https://i0.hdslb.com/bfs/live/icon.png","message_font_color":"#FFFFFF","uinfo":{"base":{"name":"乙","face":"https://i0.hdslb.com/bfs/face/avatar.jpg","name_color_str":"#FFD700"},"uhead_frame":{"frame_img":"https://i0.hdslb.com/bfs/live/frame.png"}}}}"##;
        let outcome = parse_frame(&danmu_packet(sc));
        let message = &outcome.messages[0];
        assert_eq!(message.kind, "super_chat");
        assert_eq!(message.content, "[30 元] 加油");
        assert_eq!(message.user.as_deref(), Some("乙"));
        let card = message.super_chat.as_ref().expect("super chat style");
        assert_eq!(card.price, 30);
        assert_eq!(card.message, "加油");
        assert_eq!(card.background_color, "#2EA7E0");
        assert_eq!(card.background_bottom_color, "#1565C0");
        assert_eq!(card.background_price_color, "#FFFFFF");
        assert_eq!(
            card.background_image,
            "https://i0.hdslb.com/bfs/live/bg.png"
        );
        assert_eq!(
            card.background_icon,
            "https://i0.hdslb.com/bfs/live/icon.png"
        );
        assert_eq!(card.face, "https://i0.hdslb.com/bfs/face/avatar.jpg");
        assert_eq!(card.face_frame, "https://i0.hdslb.com/bfs/live/frame.png");
        assert_eq!(card.name_color, "#FFD700");
    }

    #[test]
    fn u64_at_accepts_decimal_sc_price() {
        assert_eq!(u64_at(&json!({"price": 30}), "/price"), 30);
        assert_eq!(u64_at(&json!({"price": 30.0}), "/price"), 30);
        assert_eq!(u64_at(&json!({"price": "30.0"}), "/price"), 30);
        assert_eq!(u64_at(&json!({"price": -1}), "/price"), 0);
    }

    #[test]
    fn writer_persists_super_chat_for_replay() {
        let dir = std::env::temp_dir().join(format!("omnirec-danmaku-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("super-chat.jsonl");
        let writer = RecordWriter::new(&path, RecordRules::new(true, true, true)).expect("writer");
        let mut message = record_message("super_chat");
        message.super_chat = Some(SuperChatInfo {
            price: 30,
            message: "加油".into(),
            background_color: "#2EA7E0".into(),
            face: "https://i0.hdslb.com/bfs/face/avatar.jpg".into(),
            ..SuperChatInfo::default()
        });
        writer.push(&message, "test:1", 1_000);
        let (_, count) = writer.finish();
        assert_eq!(count, 1);
        let text = std::fs::read_to_string(&path).expect("jsonl");
        let row: Value = serde_json::from_str(text.trim()).expect("json row");
        assert_eq!(row["sc"]["price"], 30);
        assert_eq!(row["sc"]["message"], "加油");
        assert_eq!(row["sc"]["backgroundColor"], "#2EA7E0");
        assert_eq!(
            row["sc"]["face"],
            "https://i0.hdslb.com/bfs/face/avatar.jpg"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_gift_v2_protobuf() {
        // 2026-11-12 从房间 545068 抓到的真实 SEND_GIFT_V2：橘子入雨 / 人气票 / 1 个。
        let json = format!(
            r#"{{"cmd":"SEND_GIFT_V2","data":{{"pb":"{}"}}}}"#,
            "CMDhjwMSDOapmOWtkOWFpembqBpJaHR0cDovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS8xYzFmNWVjZDBiYjcwOTBkYTI2NTE1MmIxZGVkZDk0NmM0ZjJlYzRmLmpwZ0IAUtsFCMSJAhIJ5Lq65rCU56WoGAEgAShkMGQ4ZEIEZ29sZEoTNDgzODI2MjY2NjU2NzAzNTM5MlDtkNbXBlgBYjliYXRjaDpnaWZ0OmNvbWJvX2lkOjY1NDk2OTY6ODczOTQ3NzozMzk4ODoxNzk0NDc2MTQxLjMyOThoCnBkeAWFAQAAgD+IAQGSAQbmipXlloLAAcbltK8B6gEcChXogIHlrp7mhqjljprnmoTnrJHnrJEQlbWVBIoCswIIlbWVBBKrAgoV6ICB5a6e5oao5Y6a55qE56yR56yREkpodHRwczovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS81OWRhMzI5YTUzNmIxNDhiMGU4ZDE5MTQzYjY4NmQyZGEwNmRhZDkzLmpwZzJjChXogIHlrp7mhqjljprnmoTnrJHnrJESSmh0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlLzU5ZGEzMjlhNTM2YjE0OGIwZThkMTkxNDNiNjg2ZDJkYTA2ZGFkOTMuanBnOmEIAhJdYmlsaWJpbGkgMjAyMueZvuWkp1VQ5Li744CBMjAyMuebtOaSreW5tOW6puW8ueW5leS6uuawlOWlllVQ5Li744CB6IGM5Lia5ri45oiP6Kej6K+05a2Z5Lqa6b6ZkgIAmgLlAQpKaHR0cHM6Ly9zMS5oZHNsYi5jb20vYmZzL2xpdmUvN2Q3ODY0NmVlNGVjYzkwMGNlYmJlNDZjYjk2M2Y0MjEwNzk1NDhmMC5wbmcSS2h0dHBzOi8vaTAuaGRzbGIuY29tL2Jmcy9saXZlLzRkNTIxNWRhNDdkMjViM2RiNzg3ZDJiYTU0NDkwMTZlZTE0MmRjODAud2VicCpKaHR0cHM6Ly9pMC5oZHNsYi5jb20vYmZzL2xpdmUvNzBkOTJhZjBhODM3YWU2NmUyNWYyMzQ5M2E1NmUxNjkwZjc2ZWJiYS5naWaqAgBYAWoCCBZ6sAIIwOGPAxLBAQoM5qmY5a2Q5YWl6ZuoEklodHRwOi8vaTAuaGRzbGIuY29tL2Jmcy9mYWNlLzFjMWY1ZWNkMGJiNzA5MGRhMjY1MTUyYjFkZWRkOTQ2YzRmMmVjNGYuanBnMlkKDOapmOWtkOWFpembqBJJaHR0cDovL2kwLmhkc2xiLmNvbS9iZnMvZmFjZS8xYzFmNWVjZDBiYjcwOTBkYTI2NTE1MmIxZGVkZDk0NmM0ZjJlYzRmLmpwZzoLIP///////////wEaZQoJ5b635LqR6ImyEB8Y1ZC0ASD/t/YEKNWQtAEw1ZC0AUgBUJW1lQRg1Z8CegkjNEM3REZGOTmCAQkjNEM3REZGOTmKAQkjNEM3REZGOTmSAQcjRkZGRkZGmgEJIzRDN0RGRkU2"
        );
        let outcome = parse_frame(&danmu_packet(&json));
        assert_eq!(outcome.messages.len(), 1);
        let message = &outcome.messages[0];
        assert_eq!(message.kind, "gift");
        assert_eq!(message.user.as_deref(), Some("橘子入雨"));
        assert_eq!(message.content, "赠送 人气票 × 1");
    }

    #[test]
    fn parses_guard_buy() {
        let json = r#"{"cmd":"GUARD_BUY","data":{"gift_name":"舰长","num":1,"username":"丙"}}"#;
        let outcome = parse_frame(&danmu_packet(json));
        assert_eq!(outcome.messages[0].kind, "guard");
        assert_eq!(outcome.messages[0].content, "开通了 舰长 × 1");
        assert_eq!(outcome.messages[0].user.as_deref(), Some("丙"));
    }

    #[test]
    fn parses_zlib_compressed_packet() {
        use std::io::Write as _;
        let json = r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215],"压缩",[7,"丙"]]}"#;
        let inner = danmu_packet(json);
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&inner).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut outer = packet(5, &compressed);
        outer[6..8].copy_from_slice(&2u16.to_be_bytes());

        let outcome = parse_frame(&outer);
        assert_eq!(outcome.messages.len(), 1);
        assert_eq!(outcome.messages[0].content, "压缩");
    }

    #[test]
    fn ignores_unknown_cmd() {
        let outcome = parse_frame(&danmu_packet(r#"{"cmd":"ONLINE_RANK_COUNT","data":{}}"#));
        assert!(outcome.messages.is_empty());
    }

    /// 联网探测：拿真实房间的 token 并读若干帧，用于定位 -352/认证失败。
    /// 运行：cargo test --lib -- --ignored --nocapture probe_live_danmaku
    #[tokio::test]
    #[ignore]
    async fn probe_live_danmaku() {
        let room = std::env::var("BILI_PROBE_ROOM").unwrap_or_else(|_| "545068".to_string());
        let secs: u64 = std::env::var("BILI_PROBE_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(15);
        let manager = crate::proxy::manager();
        let route = manager
            .route("bilibili", Purpose::Danmaku, None)
            .expect("取弹幕路由失败");
        let ((session, mut ws), _) = http::pinned(route.clone(), async {
            let session = fetch_session(&room, true)
                .await
                .unwrap_or_else(|err| panic!("fetch_session 失败：{err}"));
            let mut last = None;
            for url in bili_ws_candidates(&session) {
                let request = bili_ws_request(&url).expect("构造握手请求失败");
                match crate::proxy::websocket::open(
                    &route,
                    &url,
                    request,
                    TlsMode::PlatformDefault,
                    WS_CONNECT_TIMEOUT,
                )
                .await
                {
                    Ok((ws, _)) => return (session, ws),
                    Err(err) => last = Some(err.to_string()),
                }
            }
            panic!("连接失败：{}", last.unwrap_or_default());
        })
        .await;
        println!(
            "token_len={} room_id={} hosts={:?}",
            session.token.len(),
            session.room_id,
            session
                .hosts
                .iter()
                .map(|h| (&h.host, h.wss_port))
                .collect::<Vec<_>>()
        );
        send_packet(&mut ws, 7, &auth_body(&session))
            .await
            .expect("认证包发送失败");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        let mut frames = 0usize;
        let mut messages = 0usize;
        let mut auth = None;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(WsMessage::Binary(data))) => {
                            frames += 1;
                            let outcome = parse_frame(&data);
                            messages += outcome.messages.len();
                            if outcome.auth.is_some() {
                                auth = outcome.auth;
                            }
                            if frames <= 3 {
                                println!(
                                    "frame#{frames} len={} msgs={} auth={:?}",
                                    data.len(),
                                    outcome.messages.len(),
                                    outcome.auth
                                );
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            println!("读包错误：{err}");
                            break;
                        }
                        None => {
                            println!("连接被关闭");
                            break;
                        }
                    }
                }
            }
        }
        println!("frames={frames} messages={messages} auth={auth:?}");
        assert!(messages > 0, "{secs} 秒内没有解析出任何弹幕");
    }
}

// ---------------------------------------------------------------------------
// 斗鱼弹幕（M7.3）
//
// 协议是「自定义二进制帧 + STT 文本」：
//   [len: u32 LE][len: u32 LE][0x02B1: u16 LE][0x00][0x00][payload][0x00]
// len 从帧首算起（含自身 4 字节），payload 是 key@=value/ 串，值里的 "/" 与 "@"
// 分别转义成 @S / @A。登录两步：loginreq 认房间，joingroup 进 -9999 分组
// （-9999 = 不分组，能收到全房间弹幕）；心跳 45 秒发一次 mrkl。
// ---------------------------------------------------------------------------

const DOUYU_HEARTBEAT: Duration = Duration::from_secs(45);
const DOUYU_PORTS: std::ops::Range<u16> = 8501..8507;

fn douyu_frame(payload: &str) -> Vec<u8> {
    // 帧尾补一个 0，payload 之间用 NUL 分隔。
    let body = payload.as_bytes();
    let len = 8 + body.len() + 1;
    let mut out = Vec::with_capacity(len + 4);
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&0x02B1u16.to_le_bytes());
    out.push(0);
    out.push(0);
    out.extend_from_slice(body);
    out.push(0);
    out
}

/// 从累积缓冲里取出所有完整帧的文本部分。
fn douyu_drain(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        if buffer.len() < 4 {
            break;
        }
        let len = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
        if !(9..=1024 * 1024).contains(&len) {
            // 帧头不可信说明流已经错位，交给上层断开重连。
            buffer.clear();
            break;
        }
        if buffer.len() < len + 4 {
            break;
        }
        // 帧头 12 字节之后是 payload，末尾那个 NUL 不计入文本。
        let text = String::from_utf8_lossy(&buffer[12..len + 3]).to_string();
        buffer.drain(0..len + 4);
        out.push(text);
    }
    out
}

fn douyu_unescape(raw: &str) -> String {
    raw.replace("@S", "/").replace("@A", "@")
}

fn douyu_fields(raw: &str) -> HashMap<&str, &str> {
    let mut fields = HashMap::new();
    for part in raw.split('/') {
        if let Some((key, value)) = part.split_once("@=") {
            fields.insert(key, value);
        }
    }
    fields
}

/// 斗鱼的 col 是调色板索引，不是 RGB。网页聊天区把 0..=5 映射成红/蓝/绿/金/紫/粉，
/// 6 在网页聊天区是「正文色」，但视频浮层背景不是白色，深灰几乎不可见，
/// 因此这里统一按白色处理；更大的数值才是历史客户端直接下发的 RGB。
fn douyu_color(raw: &str) -> u32 {
    let Ok(value) = raw.trim().parse::<u32>() else {
        return 0xFF_FF_FF;
    };
    match value {
        0 => 0xFF_31_4E,
        1 => 0x4A_94_EF,
        2 => 0x70_C1_50,
        3 => 0xD4_A1_13,
        4 => 0x8A_5B_E9,
        5 => 0xE0_4A_C0,
        6 => 0xFF_FF_FF,
        7..=0x0F => 0xFF_FF_FF,
        _ => value & 0xFF_FF_FF,
    }
}

fn douyu_message(raw: &str) -> Option<DanmakuMessage> {
    let fields = douyu_fields(raw);
    match fields.get("type").copied() {
        Some("chatmsg") => {
            let content = douyu_unescape(fields.get("txt")?);
            if content.trim().is_empty() {
                return None;
            }
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "chat".into(),
                user: fields.get("nn").map(|name| douyu_unescape(name)),
                content,
                // 没有 col 字段时保持白色（发送端偶尔省略，不能按索引 0 当成红色）。
                color: douyu_color(fields.get("col").copied().unwrap_or("")),
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        Some("dgb") => {
            // 礼物：gfid 是礼物 id，gfcnt 是数量，hits 是连击。
            // 个别客户端只下发 gfid 不下发 gfn，此时用 id 兜底，不能整条丢掉。
            let name = fields
                .get("gfn")
                .map(|name| douyu_unescape(name))
                .or_else(|| fields.get("gfid").map(|id| format!("礼物 {id}")))
                .unwrap_or_else(|| "礼物".to_string());
            let count = fields.get("gfcnt").copied().unwrap_or("1");
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "gift".into(),
                user: fields.get("nn").map(|name| douyu_unescape(name)),
                content: format!("{name} x{count}"),
                color: 0xFF_C8_5C,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        Some("spbc") => {
            // 房间内礼物广播（火箭/飞机等大礼物）。与 dgb 是两条独立事件：
            // dgb 给聊天区小条，spbc 给全房间横幅，两条都要留才不会漏礼物。
            let name = fields
                .get("gn")
                .or_else(|| fields.get("gfn"))
                .map(|name| douyu_unescape(name))
                .or_else(|| fields.get("gfid").map(|id| format!("礼物 {id}")))
                .unwrap_or_else(|| "礼物".to_string());
            let count = fields.get("gc").copied().unwrap_or("1");
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "gift".into(),
                user: fields.get("sn").map(|name| douyu_unescape(name)),
                content: format!("{name} x{count}"),
                color: 0xFF_C8_5C,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        Some("bc_buy_deserve") => {
            // 酬勤（付费粉丝团任务）是独立于 dgb/spbc 的第三条付费事件。
            // 发送者放在嵌套序列化的 sui 字段里，需要先解一层转义再取 nn。
            let nested = fields.get("sui").map(|raw| douyu_unescape(raw));
            let user = nested
                .as_deref()
                .and_then(|raw| douyu_fields(raw).get("nn").copied())
                .map(douyu_unescape);
            let level = fields.get("lev").copied().unwrap_or("0");
            let count = fields.get("cnt").copied().unwrap_or("1");
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "gift".into(),
                user,
                content: format!("酬勤 Lv{level} x{count}"),
                color: 0xFF_C8_5C,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        Some("ssd") => {
            // 超级弹幕（付费置顶弹幕）。协议只保证 content，没有发送者字段。
            let content = douyu_unescape(fields.get("content")?);
            if content.trim().is_empty() {
                return None;
            }
            Some(DanmakuMessage {
                offset_ms: 0,
                kind: "super_chat".into(),
                user: fields
                    .get("sn")
                    .or_else(|| fields.get("nn"))
                    .map(|name| douyu_unescape(name)),
                content,
                color: 0xFF_8A_00,
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            })
        }
        _ => None,
    }
}

async fn run_douyu_room(app: AppHandle, conn: Arc<RoomConn>) {
    let mut backoff = Duration::from_secs(1);
    let mut proxy_rx = crate::proxy::manager().subscribe();
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            break;
        }
        conn.set_status(&app, "connecting", None, None);
        let room_key = conn.room.room_key.clone();
        // 旋钮路由固定前置到握手；每次重连重新读取账号 Cookie 并按目标约束建连。
        let before_connect =
            crate::proxy::manager().wait_revision(&conn.room.platform, Purpose::Danmaku);
        let established = establish_routed(&conn, "douyu", move |route| {
            let room_key = room_key.clone();
            Box::pin(async move {
                let room_id: i64 = room_key.parse().map_err(|_| {
                    AttemptFailure::Failed(DanmakuError::Protocol("斗鱼房间号不是数字".into()))
                })?;
                let cookie = crate::credential::cookie_for_url("https://www.douyu.com/")
                    .filter(|value| !value.trim().is_empty());
                let mut attempt_cookie = cookie.clone();
                loop {
                    let mut last_failed: Option<DanmakuError> = None;
                    let mut last_restricted: Option<Blocked> = None;
                    let mut handshake_rejected = false;
                    let mut non_handshake_failed = false;
                    for port in DOUYU_PORTS {
                        let url = format!("wss://danmuproxy.douyu.com:{port}/");
                        let mut request = match url.clone().into_client_request() {
                            Ok(request) => request,
                            Err(err) => {
                                return Err(AttemptFailure::Failed(DanmakuError::Protocol(
                                    format!("构造斗鱼弹幕请求失败：{err}"),
                                )));
                            }
                        };
                        request
                            .headers_mut()
                            .insert("Origin", HeaderValue::from_static("https://www.douyu.com"));
                        request.headers_mut().insert(
                            "Referer",
                            HeaderValue::from_static("https://www.douyu.com/"),
                        );
                        if let Some(value) = attempt_cookie.as_deref() {
                            let header = HeaderValue::from_str(value).map_err(|_| {
                                AttemptFailure::Failed(DanmakuError::Protocol(
                                    "斗鱼 Cookie 含非法字符".into(),
                                ))
                            })?;
                            request.headers_mut().insert("Cookie", header);
                        }
                        match crate::proxy::websocket::open(
                            &route,
                            &url,
                            request,
                            TlsMode::NativeTls,
                            WS_CONNECT_TIMEOUT,
                        )
                        .await
                        {
                            Ok((ws, target)) => {
                                return Ok((target, (ws, attempt_cookie.is_some(), room_id)));
                            }
                            Err(WsOpenError::TargetRestricted(blocked)) => {
                                last_restricted = Some(blocked);
                            }
                            Err(err) => match attempt_failure_from_ws(err) {
                                AttemptFailure::Failed(failure) => {
                                    if matches!(failure, DanmakuError::Handshake { .. }) {
                                        handshake_rejected = true;
                                    } else {
                                        non_handshake_failed = true;
                                    }
                                    last_failed = Some(failure);
                                }
                                AttemptFailure::Blocked(blocked) => {
                                    return Err(AttemptFailure::Blocked(blocked));
                                }
                                AttemptFailure::Switch(next) => {
                                    return Err(AttemptFailure::Switch(next));
                                }
                                AttemptFailure::Stale => return Err(AttemptFailure::Stale),
                            },
                        }
                    }
                    // 只有服务端明确拒绝带 Cookie 的握手时才匿名重试；网络/隧道
                    // 失败按同一轮重试退避，避免重复发出两套握手。
                    if attempt_cookie.is_some() && handshake_rejected && !non_handshake_failed {
                        tracing::warn!(room = room_id, "斗鱼带 Cookie 握手被拒绝，回退匿名连接");
                        attempt_cookie = None;
                        continue;
                    }
                    if let Some(err) = last_failed {
                        return Err(AttemptFailure::Failed(err));
                    }
                    if let Some(blocked) = last_restricted {
                        return Err(AttemptFailure::Blocked(blocked));
                    }
                    return Err(AttemptFailure::Failed(DanmakuError::Protocol(
                        "斗鱼没有可用的弹幕端口".into(),
                    )));
                }
            })
        })
        .await;

        let established = match established {
            Ok(established) => established,
            Err(DanmakuError::Closed) => break,
            Err(DanmakuError::Blocked(blocked)) => {
                if !park_blocked(&app, &conn, &mut proxy_rx, &blocked, before_connect).await {
                    break;
                }
                backoff = Duration::from_secs(1);
                continue;
            }
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        let Established {
            meta: (mut ws, authed, room_id),
            _lease,
        } = established;
        mark_connected(&app, &conn);
        tracing::debug!(
            room = %conn.room.room_key,
            authed,
            "斗鱼弹幕连接建立"
        );
        let mut batch = LiveBatch::default();
        let result = douyu_run_ws(&app, &conn, &mut ws, room_id, &mut backoff, &mut batch).await;
        flush(&app, &conn, &mut batch);
        drop(_lease);
        match result {
            Ok(()) | Err(DanmakuError::Closed) => break,
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    let writers = conn.writers.lock().expect("弹幕写入器被污染");
    for writer in writers.iter() {
        writer.finish();
    }
}

async fn douyu_run_ws(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    ws: &mut WsStream,
    room_id: i64,
    backoff: &mut Duration,
    batch: &mut LiveBatch,
) -> Result<(), DanmakuError> {
    {
        tokio::time::timeout(
            WS_SEND_TIMEOUT,
            ws.send(ws_binary(douyu_frame(&format!(
                "type@=loginreq/roomid@={room_id}/"
            )))),
        )
        .await
        .map_err(|_| DanmakuError::Transport("发送斗鱼登录包超时".into()))?
        .map_err(|err| DanmakuError::Transport(format!("发送斗鱼登录包失败：{err}")))?;
        tokio::time::timeout(
            WS_SEND_TIMEOUT,
            ws.send(ws_binary(douyu_frame(&format!(
                "type@=joingroup/rid@={room_id}/gid@=-9999/"
            )))),
        )
        .await
        .map_err(|_| DanmakuError::Transport("发送斗鱼入组包超时".into()))?
        .map_err(|err| DanmakuError::Transport(format!("发送斗鱼入组包失败：{err}")))?;
    }
    *backoff = Duration::from_secs(1);

    let mut heartbeat = tokio::time::interval(DOUYU_HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 必须用固定 phase 的 interval。旧实现每轮重建 sleep，刷屏时每来一条消息
    // 都会把 200ms 窗口重置，flush 可能很久不执行（B 站分支已用同样写法）。
    let mut batch_tick = tokio::time::interval(BATCH_WINDOW);
    batch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_check = tokio::time::interval(IDLE_CHECK);
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats_tick = tokio::time::interval(Duration::from_secs(60));
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut window_start = Instant::now();
    let mut count = 0u32;
    let mut buffer: Vec<u8> = Vec::new();
    let mut frames = 0u64;
    let mut parsed = 0u64;
    let mut batches = 0u64;
    let closed = closed_signal(conn);
    tokio::pin!(closed);

    loop {
        tokio::select! {
            biased;
            _ = &mut closed => return Ok(()),
            _ = heartbeat.tick() => {
                tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(ws_binary(douyu_frame("type@=mrkl/"))))
                    .await
                    .map_err(|_| DanmakuError::Transport("斗鱼弹幕心跳发送超时".into()))?
                    .map_err(|err| DanmakuError::Transport(format!("斗鱼弹幕心跳失败：{err}")))?;
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(WsMessage::Binary(data))) => {
                        last_rx = Instant::now();
                        buffer.extend_from_slice(&data);
                        for raw in douyu_drain(&mut buffer) {
                            frames += 1;
                            if raw.starts_with("type@=loginres/") {
                                let fields = douyu_fields(&raw);
                                tracing::debug!(
                                    room = %conn.room.room_key,
                                    userid = fields.get("userid").copied().unwrap_or("0"),
                                    "斗鱼弹幕登录回执"
                                );
                            }
                            if let Some(message) = douyu_message(&raw) {
                                parsed += 1;
                                accept(conn, &mut window_start, &mut count, batch, message);
                            }
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) => {
                        return Err(DanmakuError::Transport("斗鱼弹幕连接被服务端关闭".into()));
                    }
                    Some(Ok(_)) => {
                        last_rx = Instant::now();
                    }
                    Some(Err(err)) => {
                        return Err(DanmakuError::Transport(format!("斗鱼弹幕连接异常：{err}")));
                    }
                    None => return Err(DanmakuError::Transport("斗鱼弹幕连接结束".into())),
                }
            }
            _ = batch_tick.tick() => {
                flush(app, conn, batch);
                batches += 1;
            }
            _ = idle_check.tick() => {
                if last_rx.elapsed() >= IDLE_TIMEOUT {
                    return Err(DanmakuError::Transport(format!(
                        "斗鱼弹幕 {} 秒没有收到任何数据，主动重连",
                        IDLE_TIMEOUT.as_secs()
                    )));
                }
            }
            _ = stats_tick.tick() => {
                tracing::debug!(
                    target: "omnirec_lib::danmaku",
                    room = %conn.room.room_key,
                    frames,
                    parsed,
                    ignored = frames.saturating_sub(parsed),
                    batches,
                    dropped = conn.dropped.load(Ordering::Relaxed),
                    "斗鱼弹幕连接统计"
                );
            }
        }

        if conn.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod douyu_tests {
    use super::*;

    #[test]
    fn frame_round_trips_through_buffer() {
        let mut buffer = douyu_frame("type@=loginreq/roomid@=9999/");
        let frames = douyu_drain(&mut buffer);
        assert_eq!(frames, vec!["type@=loginreq/roomid@=9999/".to_string()]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn drain_keeps_partial_frame() {
        let mut buffer = douyu_frame("type@=mrkl/");
        let cut = buffer.len() - 3;
        let tail = buffer.split_off(cut);
        assert!(douyu_drain(&mut buffer).is_empty());
        buffer.extend_from_slice(&tail);
        assert_eq!(douyu_drain(&mut buffer), vec!["type@=mrkl/".to_string()]);
    }

    #[test]
    fn drain_handles_two_frames_in_one_read() {
        let mut buffer = douyu_frame("type@=mrkl/");
        buffer.extend_from_slice(&douyu_frame("type@=mrkl/"));
        assert_eq!(douyu_drain(&mut buffer).len(), 2);
    }

    #[test]
    fn parses_chat_and_unescapes() {
        let raw = "type@=chatmsg/rid@=9999/nn@=测试@A用户/txt@=哈哈@S真棒/col@=16777215/";
        let message = douyu_message(raw).expect("应该解析出弹幕");
        assert_eq!(message.user.as_deref(), Some("测试@用户"));
        assert_eq!(message.content, "哈哈/真棒");
        assert_eq!(message.color, 0xFF_FF_FF);
        assert_eq!(message.kind, "chat");
    }

    #[test]
    fn ignores_unknown_types_and_blank_text() {
        assert!(douyu_message("type@=uenter/nn@=x/").is_none());
        assert!(douyu_message("type@=chatmsg/nn@=x/txt@=/").is_none());
    }

    #[test]
    fn chat_colour_is_palette_index_not_rgb() {
        // 斗鱼下发的 col 是调色板下标：2 是绿色 #70c150，不是 RGB 0x000002。
        let green = douyu_message("type@=chatmsg/nn@=a/txt@=hi/col@=2/").unwrap();
        assert_eq!(green.color, 0x70_C150);
        let pink = douyu_message("type@=chatmsg/nn@=a/txt@=hi/col@=5/").unwrap();
        assert_eq!(pink.color, 0xE0_4AC0);
        // 缺字段时按默认白，不能当成 col=0 的红色。
        let none = douyu_message("type@=chatmsg/nn@=a/txt@=hi/").unwrap();
        assert_eq!(none.color, 0xFF_FF_FF);
        // col=6 在网页聊天区是正文深灰，叠在视频上不可见，浮层统一改白。
        let plain = douyu_message("type@=chatmsg/nn@=a/txt@=hi/col@=6/").unwrap();
        assert_eq!(plain.color, 0xFF_FF_FF);
    }

    #[test]
    fn parses_gift_broadcast_and_super_danmaku() {
        // spbc 是房间内的礼物广播：赠送者 sn、礼物 gn、数量 gc。
        let gift = douyu_message("type@=spbc/sn@=神秘人/dn@=主播/gn@=时光宝座/gc@=2/gfid@=23716/")
            .expect("应该解析礼物广播");
        assert_eq!(gift.kind, "gift");
        assert_eq!(gift.user.as_deref(), Some("神秘人"));
        assert_eq!(gift.content, "时光宝座 x2");

        // ssd 是超级弹幕，正文只有 content，没有发送者字段。
        let super_chat = douyu_message("type@=ssd/rid@=138243/content@=这是一条超级弹幕/sdid@=1/")
            .expect("应该解析超级弹幕");
        assert_eq!(super_chat.kind, "super_chat");
        assert_eq!(super_chat.content, "这是一条超级弹幕");

        // spbc 个别只给 gfid 不给 gn，仍要保留；ssd 没有 sn 时退回 nn。
        let gift =
            douyu_message("type@=spbc/sn@=神秘人/gfid@=23716/gc@=1/").expect("spbc 缺 gn 也要保留");
        assert_eq!(gift.content, "礼物 23716 x1");
        let super_chat =
            douyu_message("type@=ssd/nn@=观众A/content@=置顶/").expect("ssd 使用 nn 兜底");
        assert_eq!(super_chat.user.as_deref(), Some("观众A"));
    }

    #[test]
    fn gift_without_name_falls_back_to_gift_id() {
        let gift =
            douyu_message("type@=dgb/nn@=观众/gfid@=824/gfcnt@=2/").expect("缺 gfn 也要保留礼物");
        assert_eq!(gift.content, "礼物 824 x2");
    }

    #[test]
    fn parses_deserve_with_nested_user() {
        let message = douyu_message(
            "type@=bc_buy_deserve/rid@=138243/level@=12/cnt@=3/hits@=3/lev@=4/sui@=nn@A=测试观众@S/",
        )
        .expect("应该解析酬勤通知");
        assert_eq!(message.kind, "gift");
        assert_eq!(message.user.as_deref(), Some("测试观众"));
        assert_eq!(message.content, "酬勤 Lv4 x3");
    }

    #[test]
    fn keeps_combo_gift_count_from_server() {
        let gift =
            douyu_message("type@=dgb/nn@=观众/gfn@=粉丝荧光棒/gfcnt@=405/hits@=405/gfid@=824/")
                .expect("应该解析礼物");
        assert_eq!(gift.kind, "gift");
        assert_eq!(gift.content, "粉丝荧光棒 x405");
    }

    #[tokio::test]
    #[ignore = "需要联网与活跃直播间（DOUYU_PROBE_ROOM，默认 9999）"]
    async fn live_probe() {
        let room: i64 = std::env::var("DOUYU_PROBE_ROOM")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(9999);
        let manager = crate::proxy::manager();
        let route = manager
            .route("douyu", Purpose::Danmaku, None)
            .expect("取弹幕路由失败");
        let (mut ws, _) = http::pinned(route.clone(), async {
            let mut last = None;
            for port in DOUYU_PORTS {
                let url = format!("wss://danmuproxy.douyu.com:{port}/");
                let request = url
                    .clone()
                    .into_client_request()
                    .expect("构造斗鱼弹幕请求失败");
                match crate::proxy::websocket::open(
                    &route,
                    &url,
                    request,
                    TlsMode::NativeTls,
                    WS_CONNECT_TIMEOUT,
                )
                .await
                {
                    Ok((ws, _)) => return ws,
                    Err(err) => last = Some(err.to_string()),
                }
            }
            panic!("连不上斗鱼弹幕：{}", last.unwrap_or_default());
        })
        .await;
        {
            ws.send(ws_binary(douyu_frame(&format!(
                "type@=loginreq/roomid@={room}/"
            ))))
            .await
            .expect("登录包发送失败");
            ws.send(ws_binary(douyu_frame(&format!(
                "type@=joingroup/rid@={room}/gid@=-9999/"
            ))))
            .await
            .expect("入组包发送失败");
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let mut buffer: Vec<u8> = Vec::new();
        let mut chats = 0usize;
        let mut samples: Vec<String> = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, ws.next()).await {
                Ok(Some(Ok(WsMessage::Binary(data)))) => {
                    buffer.extend_from_slice(&data);
                    for raw in douyu_drain(&mut buffer) {
                        if let Some(message) = douyu_message(&raw) {
                            chats += 1;
                            if samples.len() < 5 {
                                samples.push(format!(
                                    "{}: {}",
                                    message.user.unwrap_or_default(),
                                    message.content
                                ));
                            }
                        }
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(err))) => panic!("连接异常：{err}"),
                Ok(None) => break,
                Err(_) => break,
            }
            if chats >= 20 && samples.len() >= 5 {
                break;
            }
        }
        println!("收到弹幕 {chats} 条，样例：{samples:#?}");
        assert!(chats > 0, "25 秒内没有收到任何斗鱼弹幕");
    }

    #[test]
    fn parses_gift() {
        let raw = "type@=dgb/nn@=老板/gfn@=火箭/gfcnt@=2/";
        let message = douyu_message(raw).expect("应该解析出礼物");
        assert_eq!(message.kind, "gift");
        assert_eq!(message.content, "火箭 x2");
    }
}

// ---------------------------------------------------------------------------
// 虎牙弹幕（M7.3）
//
// 协议是 JCE/TARS：WS 上每条消息都是一个 WebSocketCommand{iCmdType, vData}。
// - 注册：命令 1，vData = WSUserInfo（房间三元组 + 分组类型 3）
// - 心跳：命令 3，vData = Wup 信封（onlineui / OnUserHeartBeat）
// - 弹幕：命令 7（单条 WSPushMessage）与命令 22（WSPushMessage_V2 批量）；
//   iUri 1400 聊天、6501 礼物。
// 房间三元组（lUid / lChannelId / lSubChannelId）只能从移动版页面里抠。
// ---------------------------------------------------------------------------

// cdnws.api.huya.com 的证书覆盖 *.cdn.huya.com，可以走 TLS；ws.api.huya.com 的证书
// 不匹配，只能明文，不能把账号 Cookie 放进去。
const HUYA_WS: &str = "wss://cdnws.api.huya.com";
const HUYA_HEARTBEAT: Duration = Duration::from_secs(60);
const HUYA_UA: &str = "Mozilla/5.0 (Linux; Android 5.1.1; Nexus 6 Build/LYZ28E) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/63.0.3239.84 Mobile Safari/537.36";
const HUYA_CMD_REGISTER: i64 = 1;
const HUYA_CMD_WUP_REQ: i64 = 3;
const HUYA_CMD_MSG_PUSH: i64 = 7;
const HUYA_CMD_MSG_PUSH_V2: i64 = 22;
const HUYA_CMD_VERIFY_COOKIE: i64 = 10;
const HUYA_URI_CHAT: i64 = 1400;
const HUYA_URI_GIFT: i64 = 6501;
/// 虎牙聊天不做去重：平台重复下发的帧也原样保留，录制优先完整。

#[derive(Debug, Clone, PartialEq, Eq)]
struct HuyaIds {
    uid: i64,
    tid: i64,
    sid: i64,
}

async fn huya_ids(room_key: &str) -> Result<HuyaIds, DanmakuError> {
    let url = format!("https://m.huya.com/{room_key}");
    let (html, _) = http::get_text(
        "huya",
        Purpose::Danmaku,
        &url,
        "https://m.huya.com/",
        &[("User-Agent", HUYA_UA)],
    )
    .await
    .map_err(|err| DanmakuError::from(err).with_context("虎牙房间页请求失败"))?;
    huya_ids_from_html(&html).ok_or_else(|| {
        DanmakuError::Protocol("虎牙房间页里没有 lUid / lChannelId / lSubChannelId".into())
    })
}

fn huya_ids_from_html(html: &str) -> Option<HuyaIds> {
    let uid = huya_number(html, "lUid")?;
    let tid = huya_number(html, "lChannelId").unwrap_or(uid);
    let sid = huya_number(html, "lSubChannelId").unwrap_or(uid);
    Some(HuyaIds {
        uid,
        tid: if tid > 0 { tid } else { uid },
        sid: if sid > 0 { sid } else { uid },
    })
}

/// 抠 \"key\": 123 里的数字，兼容值是空串、或裸数字结尾的情况。
fn huya_number(html: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let start = html.find(&needle)? + needle.len();
    let rest = html[start..].trim_start().strip_prefix(':')?.trim_start();
    if let Some(after) = rest.strip_prefix('"') {
        let end = after.find('"')?;
        return after[..end].trim().parse().ok();
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn huya_command(cmd: i64, data: Vec<u8>) -> Vec<u8> {
    let mut enc = jce::Enc::new();
    enc.int(0, cmd);
    enc.bytes(1, &data);
    enc.into_vec()
}

fn huya_ws_request(
    cookie: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    let mut request = HUYA_WS
        .to_string()
        .into_client_request()
        .map_err(|err| format!("虎牙弹幕握手请求构建失败：{err}"))?;
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://www.huya.com"));
    request
        .headers_mut()
        .insert("User-Agent", HeaderValue::from_static(HUYA_UA));
    if let Some(cookie) = cookie.filter(|value| !value.trim().is_empty()) {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            request.headers_mut().insert("Cookie", value);
        }
    }
    Ok(request)
}

/// 从 Cookie 里取登录 uid；只有拿到 uid 才发 VerifyCookie，匿名连接保持匿名。
fn huya_cookie_uid(cookie: &str) -> Option<i64> {
    for key in ["yyuid", "udb_uid"] {
        for part in cookie.split(';') {
            let Some((name, value)) = part.trim().split_once('=') else {
                continue;
            };
            if name.trim() == key {
                if let Ok(uid) = value.trim().parse::<i64>() {
                    if uid > 0 {
                        return Some(uid);
                    }
                }
            }
        }
    }
    None
}

/// 与 Web 端 sendVerifyCookie 相同的请求：登录态下让服务端把这条 WS 与账号绑定。
fn huya_verify_cookie_packet(cookie: &str, uid: i64) -> Vec<u8> {
    let mut info = jce::Enc::new();
    info.int(0, uid);
    info.string(1, HUYA_UA);
    info.string(2, cookie);
    info.string(3, "");
    info.int(4, 1);
    info.string(5, "webh5");
    huya_command(HUYA_CMD_VERIFY_COOKIE, info.into_vec())
}

fn huya_verify_result(payload: &[u8]) -> Option<i64> {
    let fields = jce::decode(payload).ok()?;
    if jce::get_int(&fields, 0) != Some(11) {
        return None;
    }
    let body = jce::get_bytes(&fields, 1)?;
    let response = jce::decode(body).ok()?;
    jce::get_int(&response, 0)
}

fn huya_register_packet(ids: &HuyaIds) -> Vec<u8> {
    let mut info = jce::Enc::new();
    info.int(0, ids.uid);
    info.boolean(1, ids.uid == 0);
    info.string(2, "");
    info.string(3, "");
    info.int(4, ids.tid);
    info.int(5, ids.sid);
    info.int(6, ids.uid);
    info.int(7, 3);
    huya_command(HUYA_CMD_REGISTER, info.into_vec())
}

fn huya_heartbeat_packet(ids: &HuyaIds) -> Vec<u8> {
    // UserId 的 sHuYaUA 必须带上，否则服务端会把连接当成未知客户端。
    let mut user = jce::Enc::new();
    user.int(0, 0);
    user.string(1, "");
    user.string(2, "");
    user.string(3, "webh5&1.0.0&websocket");
    user.string(4, "");

    let mut req = jce::Enc::new();
    // 外层 UserHeartBeatReq 用 writeStruct(0, ..)，tId 自身也是一个写全的结构体。
    req.begin_struct(0);
    req.begin_struct(0);
    req.raw(user.as_slice());
    req.end_struct();
    req.int(1, ids.tid);
    req.int(2, ids.sid);
    req.int(3, 0);
    req.int(4, ids.uid);
    req.boolean(5, false);
    req.int(6, 1);
    req.int(7, 0);
    req.int(8, 0);
    req.int(9, 0);
    req.int(10, 0);
    req.end_struct();

    let mut data = jce::Enc::new();
    data.map_bytes(0, &[("tReq", req.into_vec())]);
    let newdata = data.into_vec();

    let mut header = jce::Enc::new();
    header.int(1, 3);
    header.int(2, 0);
    header.int(3, 0);
    header.int(4, 0);
    header.string(5, "onlineui");
    header.string(6, "OnUserHeartBeat");
    header.bytes(7, &newdata);
    header.int(8, 0);
    header.empty_map(9);
    header.empty_map(10);
    let header = header.into_vec();

    // 前缀 4 字节是整个 Wup（前缀 + header）的总长度，不是 header 自身的长度。
    let mut wup = Vec::with_capacity(header.len() + 4);
    wup.extend_from_slice(&((header.len() as u32) + 4).to_be_bytes());
    wup.extend_from_slice(&header);
    huya_command(HUYA_CMD_WUP_REQ, wup)
}

/// 虎牙的 iFontColor 按 0xRRGGBB 下发（网页端直接转 #RRGGBB）；
/// <= 0 表示默认白色。
fn huya_color(raw: i64) -> u32 {
    if raw <= 0 {
        return 0xFF_FF_FF;
    }
    (raw as u32) & 0x00FF_FFFF
}

#[derive(Debug, Clone)]
struct HuyaEvent {
    message: DanmakuMessage,
}

/// 解析单条消息体（WSPushMessage 与 WSPushMessage_V2 的 WSMsgItem 共用）。
///
/// 不做任何去重：平台重复下发的帧也原样保留，录制侧才能完整落盘。
fn huya_message(uri: i64, data: &[u8], room_uid: i64) -> Option<HuyaEvent> {
    let notice = jce::decode(data).ok()?;
    match uri {
        HUYA_URI_CHAT => {
            let user = jce::get_struct(&notice, 0)
                .and_then(|fields| jce::get_str(fields, 2))
                .unwrap_or("")
                .to_string();
            let content = jce::get_str(&notice, 3).unwrap_or("").trim().to_string();
            if content.is_empty() {
                return None;
            }
            // 聊天列表优先用 tFormat(5)，弹幕浮层用 tBulletFormat(6)；
            // 两者通常只填一个，取第一个有效值，避免把彩色弹幕写成白色。
            let bullet = jce::get_struct(&notice, 6)
                .and_then(|fields| jce::get_int(fields, 0))
                .unwrap_or(-1);
            let color = if bullet > 0 {
                bullet
            } else {
                jce::get_struct(&notice, 5)
                    .and_then(|fields| jce::get_int(fields, 0))
                    .unwrap_or(-1)
            };
            Some(HuyaEvent {
                message: DanmakuMessage {
                    offset_ms: 0,
                    kind: "chat".into(),
                    user: if user.is_empty() { None } else { Some(user) },
                    content,
                    color: huya_color(color),
                    position: "scroll".into(),
                    emotes: Vec::new(),

                    super_chat: None,
                },
            })
        }
        HUYA_URI_GIFT => {
            // 6501 是「本房间的礼物」广播；同一条 WS 会收到同平台其它房间的礼物，
            // 必须用 lPresenterUid 过滤，否则弹幕文件会混入别的主播收礼记录。
            let presenter = jce::get_int(&notice, 3).unwrap_or(0);
            if presenter > 0 && room_uid > 0 && presenter != room_uid {
                return None;
            }
            let user = jce::get_str(&notice, 6).unwrap_or("").to_string();
            // 20 是道具名（sPropsName），7 是发送文案（sSendContent）；优先用道具名。
            let props = jce::get_str(&notice, 20).unwrap_or("").trim();
            let name = if props.is_empty() {
                jce::get_str(&notice, 7).unwrap_or("").trim()
            } else {
                props
            };
            if name.is_empty() {
                return None;
            }
            let count = jce::get_int(&notice, 2).unwrap_or(1).max(1);
            Some(HuyaEvent {
                message: DanmakuMessage {
                    offset_ms: 0,
                    kind: "gift".into(),
                    user: if user.is_empty() { None } else { Some(user) },
                    content: format!("{name} x{count}"),
                    color: 0xFF_C8_5C,
                    position: "scroll".into(),
                    emotes: Vec::new(),

                    super_chat: None,
                },
            })
        }
        _ => None,
    }
}

/// 遍历命令 7（WSPushMessage）与命令 22（WSPushMessage_V2）里的每条业务消息，
/// 统一处理 URI 与 lMsgId，避免统计探针和正式解析各自维护一套解包逻辑。
fn huya_visit_pushes(payload: &[u8], mut visit: impl FnMut(i64, &[u8], i64)) -> Option<i64> {
    let fields = jce::decode(payload).ok()?;
    let cmd = jce::get_int(&fields, 0)?;
    let body = jce::get_bytes(&fields, 1)?;
    match cmd {
        HUYA_CMD_MSG_PUSH => {
            let push = jce::decode(body).ok()?;
            let uri = jce::get_int(&push, 1).unwrap_or(0);
            let msg_id = jce::get_int(&push, 5).unwrap_or(0);
            if let Some(data) = jce::get_bytes(&push, 2) {
                visit(uri, data, msg_id);
            }
        }
        HUYA_CMD_MSG_PUSH_V2 => {
            // WSPushMessage_V2 { sGroupId(0), vMsgItem(1) }，
            // WSMsgItem { iUri(0), sMsg(1), lMsgId(2) }。
            let push = jce::decode(body).ok()?;
            let items = jce::get_list(&push, 1)?;
            for item in items {
                let jce::Value::Struct(fields) = item else {
                    continue;
                };
                let uri = jce::get_int(fields, 0).unwrap_or(0);
                let msg_id = jce::get_int(fields, 2).unwrap_or(0);
                if let Some(data) = jce::get_bytes(fields, 1) {
                    visit(uri, data, msg_id);
                }
            }
        }
        _ => {}
    }
    Some(cmd)
}

fn huya_events(payload: &[u8], room_uid: i64) -> Vec<HuyaEvent> {
    let mut out = Vec::new();
    let _ = huya_visit_pushes(payload, |uri, data, _msg_id| {
        if let Some(event) = huya_message(uri, data, room_uid) {
            out.push(event);
        }
    });
    out
}

async fn run_huya_room(app: AppHandle, conn: Arc<RoomConn>) {
    let mut backoff = Duration::from_secs(1);
    let mut proxy_rx = crate::proxy::manager().subscribe();
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            break;
        }
        conn.set_status(&app, "connecting", None, None);
        let room_key = conn.room.room_key.clone();
        let before_connect =
            crate::proxy::manager().wait_revision(&conn.room.platform, Purpose::Danmaku);
        let established = establish_routed(&conn, "huya", move |route| {
            let room_key = room_key.clone();
            Box::pin(async move {
                let ids = match huya_ids(&room_key).await {
                    Ok(ids) => ids,
                    Err(DanmakuError::Blocked(blocked)) => {
                        return Err(AttemptFailure::Blocked(blocked));
                    }
                    Err(err) => return Err(AttemptFailure::Failed(err)),
                };
                // 房间页请求走 get_text，共享 HTTP 层会自动注入登录 Cookie；WS 走 WSS 才允许
                // 带 Cookie。ws.api.huya.com 的证书不匹配，若降级回明文就不要再加 Cookie。
                let cookie = crate::credential::cookie_for_url("https://www.huya.com/")
                    .filter(|value| !value.trim().is_empty());
                let request = huya_ws_request(cookie.as_deref())
                    .map_err(|err| AttemptFailure::Failed(DanmakuError::Protocol(err)))?;
                match crate::proxy::websocket::open(
                    &route,
                    HUYA_WS,
                    request,
                    TlsMode::PlatformDefault,
                    WS_CONNECT_TIMEOUT,
                )
                .await
                {
                    Ok((ws, target)) => Ok((target, (ws, ids))),
                    Err(err) => Err(attempt_failure_from_ws(err)),
                }
            })
        })
        .await;

        let established = match established {
            Ok(established) => established,
            Err(DanmakuError::Closed) => break,
            Err(DanmakuError::Blocked(blocked)) => {
                if !park_blocked(&app, &conn, &mut proxy_rx, &blocked, before_connect).await {
                    break;
                }
                backoff = Duration::from_secs(1);
                continue;
            }
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        let Established {
            meta: (mut ws, ids),
            _lease,
        } = established;
        mark_connected(&app, &conn);
        let mut batch = LiveBatch::default();
        let result = huya_run_ws(&app, &conn, &mut ws, &ids, &mut batch, &mut backoff).await;
        // 无论正常退出还是断线重连，先冲刷最后一批，避免丢失断连前 200ms 内的弹幕。
        flush(&app, &conn, &mut batch);
        drop(_lease);
        match result {
            Ok(()) | Err(DanmakuError::Closed) => break,
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    RETRY_MAX,
                    &err,
                    true,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    let writers = conn.writers.lock().expect("弹幕写入器被污染");
    for writer in writers.iter() {
        writer.finish();
    }
}

fn huya_read_timed_out(last: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last) >= IDLE_TIMEOUT
}

async fn huya_run_ws(
    app: &AppHandle,
    conn: &Arc<RoomConn>,
    ws: &mut WsStream,
    ids: &HuyaIds,
    batch: &mut LiveBatch,
    backoff: &mut Duration,
) -> Result<(), DanmakuError> {
    let cookie = crate::credential::cookie_for_url("https://www.huya.com/")
        .filter(|value| !value.trim().is_empty());
    tokio::time::timeout(
        Duration::from_secs(10),
        ws.send(ws_binary(huya_register_packet(ids))),
    )
    .await
    .map_err(|_| DanmakuError::Transport("虎牙弹幕注册包发送超时".into()))?
    .map_err(|err| DanmakuError::Transport(format!("发送虎牙注册包失败：{err}")))?;
    tokio::time::timeout(
        Duration::from_secs(10),
        ws.send(ws_binary(huya_heartbeat_packet(ids))),
    )
    .await
    .map_err(|_| DanmakuError::Transport("虎牙弹幕心跳发送超时".into()))?
    .map_err(|err| DanmakuError::Transport(format!("发送虎牙心跳失败：{err}")))?;
    if let Some(cookie) = cookie.as_deref() {
        if let Some(uid) = huya_cookie_uid(cookie) {
            tokio::time::timeout(
                Duration::from_secs(10),
                ws.send(ws_binary(huya_verify_cookie_packet(cookie, uid))),
            )
            .await
            .map_err(|_| DanmakuError::Transport("虎牙弹幕校验包发送超时".into()))?
            .map_err(|err| DanmakuError::Transport(format!("发送虎牙 Cookie 校验包失败：{err}")))?;
            conn.set_status(app, "connected", Some("identity_unconfirmed"), None);
            tracing::info!(
                room = %conn.room.room_key,
                "虎牙弹幕已发送登录态校验包，等待服务端确认"
            );
        }
    } else {
        tracing::debug!(room = %conn.room.room_key, "虎牙弹幕使用匿名连接");
    }
    *backoff = Duration::from_secs(1);

    let mut heartbeat = tokio::time::interval(HUYA_HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 建连时已经手动发过一次，跳过 interval 的立即触发。
    heartbeat.tick().await;

    let mut window_start = Instant::now();
    let mut count = 0u32;
    // 固定节拍的 200ms 批次定时器。不能在 select! 里每轮新建 sleep：
    // 弹幕连续不断时 sleep 会被反复取消，flush 永远轮不到，整批消息卡到断线。
    let mut batch_tick = tokio::time::interval(BATCH_WINDOW);
    batch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut last_rx = Instant::now();
    let closed = closed_signal(conn);
    tokio::pin!(closed);
    loop {
        tokio::select! {
            biased;
            _ = &mut closed => return Ok(()),
            _ = heartbeat.tick() => {
                tokio::time::timeout(Duration::from_secs(10), ws.send(ws_binary(huya_heartbeat_packet(ids))))
                    .await
                    .map_err(|_| DanmakuError::Transport("虎牙弹幕心跳发送超时".into()))?
                    .map_err(|err| DanmakuError::Transport(format!("虎牙弹幕心跳失败：{err}")))?;
            }
            incoming = ws.next() => {
                last_rx = Instant::now();
                match incoming {
                    Some(Ok(WsMessage::Binary(data))) => {
                        if let Some(valid) = huya_verify_result(&data) {
                            // 虎牙 webh5 端的 WSVerifyCookie 目前会返回 iValidate=0；
                            // 不能据此认定账号失效，也不能保证登录专属消息完整。
                            if valid == 1 {
                                mark_connected(app, conn);
                                tracing::info!(room = %conn.room.room_key, "虎牙弹幕登录态已确认");
                            } else {
                                conn.set_status(app, "connected", Some("identity_unconfirmed"), None);
                                tracing::debug!(
                                    room = %conn.room.room_key,
                                    valid,
                                    "虎牙弹幕身份未确认，继续接收平台下发的消息"
                                );
                            }
                        }
                        for event in huya_events(&data, ids.uid) {
                            // 不去重：平台重复帧也完整保留，录制落盘优先。
                            accept(conn, &mut window_start, &mut count, batch, event.message);
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) => {
                        return Err(DanmakuError::Transport("虎牙弹幕连接被服务端关闭".into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return Err(DanmakuError::Transport(format!("虎牙弹幕连接异常：{err}")));
                    }
                    None => return Err(DanmakuError::Transport("虎牙弹幕连接结束".into())),
                }
            }
            _ = batch_tick.tick() => {
                if huya_read_timed_out(last_rx, Instant::now()) {
                    return Err(DanmakuError::Transport("虎牙弹幕接收超时".into()));
                }
                flush(app, conn, batch);
            }
        }

        if conn.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod huya_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::hash::{Hash, Hasher};

    #[derive(Default)]
    struct HuyaProbeStats {
        frames: u64,
        decode_failures: u64,
        notice_decode_failures: u64,
        cmds: BTreeMap<i64, u64>,
        uris: BTreeMap<i64, u64>,
        colors: BTreeMap<i64, u64>,
        format_colors: BTreeMap<i64, u64>,
        chat_items: u64,
        chats: u64,
        chat_with_id: u64,
        gifts: u64,
        gift_other_room: u64,
        empty: u64,
        events: u64,
        chat_keys: BTreeMap<u64, u64>,
        msg_ids: BTreeMap<i64, u64>,
        verify: Option<i64>,
    }

    impl HuyaProbeStats {
        fn record_frame(&mut self, payload: &[u8], room_uid: i64) {
            self.frames += 1;
            let Ok(fields) = jce::decode(payload) else {
                self.decode_failures += 1;
                return;
            };
            let cmd = jce::get_int(&fields, 0).unwrap_or(-1);
            *self.cmds.entry(cmd).or_default() += 1;
            if let Some(valid) = huya_verify_result(payload) {
                self.verify = Some(valid);
            }
            let _ = huya_visit_pushes(payload, |uri, body, msg_id| {
                *self.uris.entry(uri).or_default() += 1;
                let event = huya_message(uri, body, room_uid);
                match uri {
                    HUYA_URI_CHAT => {
                        self.chat_items += 1;
                        match jce::decode(body) {
                            Ok(notice) => {
                                let content = jce::get_str(&notice, 3).unwrap_or("").trim();
                                if content.is_empty() {
                                    self.empty += 1;
                                } else {
                                    let color = jce::get_struct(&notice, 6)
                                        .and_then(|fields| jce::get_int(fields, 0))
                                        .unwrap_or(-1);
                                    let format_color = jce::get_struct(&notice, 5)
                                        .and_then(|fields| jce::get_int(fields, 0))
                                        .unwrap_or(-1);
                                    *self.colors.entry(color).or_default() += 1;
                                    *self.format_colors.entry(format_color).or_default() += 1;
                                }
                            }
                            Err(_) => self.notice_decode_failures += 1,
                        }
                        if let Some(event) = event {
                            self.events += 1;
                            self.chats += 1;
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            event
                                .message
                                .user
                                .as_deref()
                                .unwrap_or("")
                                .hash(&mut hasher);
                            event.message.content.hash(&mut hasher);
                            *self.chat_keys.entry(hasher.finish()).or_default() += 1;
                            if msg_id > 0 {
                                self.chat_with_id += 1;
                                *self.msg_ids.entry(msg_id).or_default() += 1;
                            }
                        }
                    }
                    HUYA_URI_GIFT => {
                        if let Some(event) = event {
                            self.events += 1;
                            if event.message.kind == "gift" {
                                self.gifts += 1;
                            }
                        }
                        match jce::decode(body) {
                            Ok(notice) => {
                                let presenter = jce::get_int(&notice, 3).unwrap_or(0);
                                if presenter > 0 && room_uid > 0 && presenter != room_uid {
                                    self.gift_other_room += 1;
                                }
                            }
                            Err(_) => self.notice_decode_failures += 1,
                        }
                    }
                    _ => {
                        if event.is_some() {
                            self.events += 1;
                        }
                    }
                }
            });
        }

        fn unique_chat_keys(&self) -> u64 {
            self.chat_keys.len() as u64
        }

        fn duplicate_chat_events(&self) -> u64 {
            self.chats.saturating_sub(self.unique_chat_keys())
        }

        fn unique_msg_ids(&self) -> u64 {
            self.msg_ids.len() as u64
        }

        fn duplicate_msg_id_events(&self) -> u64 {
            self.chat_with_id.saturating_sub(self.unique_msg_ids())
        }

        fn render_summary(
            &self,
            requested_secs: u64,
            elapsed: Duration,
            start_unix_ms: i64,
            end_unix_ms: i64,
            mode: &str,
            end_reason: &str,
        ) -> String {
            format!(
                "huya_probe_stats window_start_ms={start_unix_ms} window_end_ms={end_unix_ms} window_ms={} requested_ms={} mode={mode} end_reason={end_reason} frames={} decode_failures={} notice_decode_failures={} events={} chats={} chat_items={} gifts={} gift_other_room={} empty={} unique_chat_keys={} duplicate_chat_events={} unique_msg_ids={} duplicate_msg_id_events={} verify={:?}\ncmds={:?}\nuris={:?}\ncolors={:?}\nformat_colors={:?}",
                elapsed.as_millis() as u64,
                requested_secs.saturating_mul(1000),
                self.frames,
                self.decode_failures,
                self.notice_decode_failures,
                self.events,
                self.chats,
                self.chat_items,
                self.gifts,
                self.gift_other_room,
                self.empty,
                self.unique_chat_keys(),
                self.duplicate_chat_events(),
                self.unique_msg_ids(),
                self.duplicate_msg_id_events(),
                self.verify,
                self.cmds,
                self.uris,
                self.colors,
                self.format_colors,
            )
        }
    }

    fn ids() -> HuyaIds {
        HuyaIds {
            uid: 1_346_609_715,
            tid: 1_346_609_715,
            sid: 1_346_609_715,
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn silent_huya_connection_expires_at_the_read_deadline() {
        let start = Instant::now();
        assert!(!huya_read_timed_out(start, start));
        assert!(huya_read_timed_out(start, start + IDLE_TIMEOUT));
    }

    #[test]
    fn expanded_frame_is_bounded() {
        assert!(read_frame(std::io::repeat(0)).is_err());
        assert_eq!(read_frame(&b"ok"[..]).unwrap(), b"ok");
    }
    #[test]
    fn register_packet_matches_reference() {
        // 参考值由 biliLive-tools/packages/huya-danmu/lib.js 生成。
        assert_eq!(
            hex(&huya_register_packet(&ids())),
            "00011d00001b025043a2331c26003600425043a233525043a233625043a2337003"
        );
    }

    #[test]
    fn heartbeat_packet_matches_reference() {
        assert_eq!(
            hex(&huya_heartbeat_packet(&ids())),
            "00031d0000730000007310032c3c4c56086f6e6c696e657569660f4f6e557365724865617274426561747d0000460800010604745265711d0000390a0a0c160026003615776562683526312e302e3026776562736f636b657446000b125043a233225043a2333c425043a2335c60017c8c9cac0b8c980ca80c"
        );
    }

    #[test]
    fn reads_ids_from_mobile_page() {
        let html = r#"<script>var cfg = {"lChannelId": 1346609715, "lSubChannelId": 1346609715, "lUid": 1346609715}</script>"#;
        assert_eq!(
            huya_ids_from_html(html),
            Some(HuyaIds {
                uid: 1_346_609_715,
                tid: 1_346_609_715,
                sid: 1_346_609_715
            })
        );
    }

    #[test]
    fn falls_back_to_uid_when_channel_ids_are_blank() {
        let html = r#"{"lChannelId":"","lSubChannelId":"","lUid":42}"#;
        assert_eq!(
            huya_ids_from_html(html),
            Some(HuyaIds {
                uid: 42,
                tid: 42,
                sid: 42
            })
        );
    }

    fn push_packet(uri: i64, body: Vec<u8>) -> Vec<u8> {
        push_packet_with_id(uri, body, 0)
    }

    fn push_packet_with_id(uri: i64, body: Vec<u8>, msg_id: i64) -> Vec<u8> {
        let mut push = jce::Enc::new();
        push.int(0, 0);
        push.int(1, uri);
        push.bytes(2, &body);
        push.int(3, 0);
        push.int(5, msg_id);
        huya_command(HUYA_CMD_MSG_PUSH, push.into_vec())
    }

    fn v2_packet(items: &[(i64, Vec<u8>, i64)]) -> Vec<u8> {
        let mut list = jce::Enc::new();
        list.begin_list(1, items.len());
        for (uri, notice, msg_id) in items {
            list.begin_struct(0);
            list.int(0, *uri);
            list.bytes(1, notice);
            list.int(2, *msg_id);
            list.end_struct();
        }
        let mut v2 = jce::Enc::new();
        v2.string(0, "group");
        v2.raw(list.as_slice());
        huya_command(HUYA_CMD_MSG_PUSH_V2, v2.into_vec())
    }

    fn chat_notice_fixture(user: &str, content: &str, color: i64) -> Vec<u8> {
        let mut sender = jce::Enc::new();
        sender.int(0, 1);
        sender.string(2, user);
        let mut notice = jce::Enc::new();
        notice.begin_struct(0);
        notice.raw(sender.as_slice());
        notice.end_struct();
        notice.string(3, content);
        let mut bullet = jce::Enc::new();
        bullet.int(0, color);
        notice.begin_struct(6);
        notice.raw(bullet.as_slice());
        notice.end_struct();
        notice.into_vec()
    }

    fn gift_notice_fixture(presenter: i64, count: i64, name: &str) -> Vec<u8> {
        let mut notice = jce::Enc::new();
        notice.int(2, count);
        notice.int(3, presenter);
        notice.string(6, "sender");
        notice.string(20, name);
        notice.into_vec()
    }

    fn verify_response_packet(valid: i64) -> Vec<u8> {
        let mut response = jce::Enc::new();
        response.int(0, valid);
        huya_command(11, response.into_vec())
    }

    #[test]
    fn parses_chat_push() {
        let mut sender = jce::Enc::new();
        sender.int(0, 123);
        sender.string(2, "测试用户");
        let mut notice = jce::Enc::new();
        notice.begin_struct(0);
        notice.raw(sender.as_slice());
        notice.end_struct();
        notice.int(1, 1_346_609_715);
        notice.int(2, 1_346_609_715);
        notice.string(3, "这波很强");
        notice.int(4, 0);
        notice.begin_struct(5);
        notice.end_struct();
        let mut bullet = jce::Enc::new();
        bullet.int(0, 0x00_00_FF);
        notice.begin_struct(6);
        notice.raw(bullet.as_slice());
        notice.end_struct();

        let events = huya_events(
            &push_packet(HUYA_URI_CHAT, notice.into_vec()),
            1_346_609_715,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message.kind, "chat");
        assert_eq!(events[0].message.user.as_deref(), Some("测试用户"));
        assert_eq!(events[0].message.content, "这波很强");
        assert_eq!(events[0].message.color, 0x00_00_FF);
    }

    #[test]
    fn parses_v2_batch_push() {
        let mut notices = Vec::new();
        for (user, content) in [("甲", "一"), ("乙", "二")] {
            let mut sender = jce::Enc::new();
            sender.int(0, 1);
            sender.string(2, user);
            let mut notice = jce::Enc::new();
            notice.begin_struct(0);
            notice.raw(sender.as_slice());
            notice.end_struct();
            notice.string(3, content);
            let mut bullet = jce::Enc::new();
            bullet.int(0, 0xFF_CC_00);
            notice.begin_struct(6);
            notice.raw(bullet.as_slice());
            notice.end_struct();
            notices.push(notice.into_vec());
        }

        let mut list = jce::Enc::new();
        list.begin_list(1, notices.len());
        for notice in &notices {
            list.begin_struct(0);
            list.int(0, HUYA_URI_CHAT);
            list.bytes(1, notice);
            list.end_struct();
        }
        let mut v2 = jce::Enc::new();
        v2.string(0, "group");
        v2.raw(list.as_slice());
        let packet = huya_command(HUYA_CMD_MSG_PUSH_V2, v2.into_vec());

        let events = huya_events(&packet, 1_346_609_715);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message.content, "一");
        assert_eq!(events[0].message.color, 0xFF_CC_00);
        assert_eq!(events[1].message.content, "二");
    }

    #[test]
    fn keeps_duplicate_v2_chat_frames() {
        let mut sender = jce::Enc::new();
        sender.string(2, "重复用户");
        let mut notice = jce::Enc::new();
        notice.begin_struct(0);
        notice.raw(sender.as_slice());
        notice.end_struct();
        notice.string(3, "重复弹幕");
        let notice = notice.into_vec();

        let mut list = jce::Enc::new();
        list.begin_list(1, 2);
        for _ in 0..2 {
            list.begin_struct(0);
            list.int(0, HUYA_URI_CHAT);
            list.bytes(1, &notice);
            list.end_struct();
        }
        let mut v2 = jce::Enc::new();
        v2.string(0, "group");
        v2.raw(list.as_slice());
        let packet = huya_command(HUYA_CMD_MSG_PUSH_V2, v2.into_vec());

        // 同一帧里两条完全相同的聊天必须都返回；去重由上层移除后不再丢弃。
        let events = huya_events(&packet, 1_346_609_715);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message.content, "重复弹幕");
        assert_eq!(events[1].message.content, "重复弹幕");
    }

    #[test]
    fn falls_back_to_chat_format_color() {
        let mut sender = jce::Enc::new();
        sender.string(2, "彩色");
        let mut notice = jce::Enc::new();
        notice.begin_struct(0);
        notice.raw(sender.as_slice());
        notice.end_struct();
        notice.string(3, "紫色弹幕");
        let mut format = jce::Enc::new();
        format.int(0, 0x7C_5F_D2);
        notice.begin_struct(5);
        notice.raw(format.as_slice());
        notice.end_struct();
        let events = huya_events(&push_packet(HUYA_URI_CHAT, notice.into_vec()), 0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message.color, 0x7C_5F_D2);
    }

    #[test]
    fn parses_gift_push() {
        let mut notice = jce::Enc::new();
        notice.int(0, 520);
        notice.string(1, "pay-id");
        notice.int(2, 3);
        notice.int(3, 1_346_609_715);
        notice.int(4, 777);
        notice.string(5, "主播");
        notice.string(6, "老板");
        notice.string(7, "荧光棒");
        let events = huya_events(
            &push_packet(HUYA_URI_GIFT, notice.into_vec()),
            1_346_609_715,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message.kind, "gift");
        assert_eq!(events[0].message.user.as_deref(), Some("老板"));
        assert_eq!(events[0].message.content, "荧光棒 x3");
    }

    #[test]
    fn prefers_gift_props_name_over_send_text() {
        let mut notice = jce::Enc::new();
        notice.int(2, 2);
        notice.int(3, 1_346_609_715);
        notice.string(6, "老板");
        notice.string(7, "送出礼物");
        notice.string(20, "荧光棒");
        let events = huya_events(
            &push_packet(HUYA_URI_GIFT, notice.into_vec()),
            1_346_609_715,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message.content, "荧光棒 x2");
    }

    #[test]
    fn drops_gift_from_another_room() {
        let mut notice = jce::Enc::new();
        notice.int(0, 520);
        notice.string(1, "pay-id");
        notice.int(2, 1);
        notice.int(3, 999_999);
        notice.int(4, 777);
        notice.string(5, "别的主播");
        notice.string(6, "老板");
        notice.string(7, "荧光棒");
        let packet = push_packet(HUYA_URI_GIFT, notice.into_vec());
        assert!(huya_events(&packet, 1_346_609_715).is_empty());
        assert_eq!(huya_events(&packet, 999_999).len(), 1);
    }

    #[test]
    fn reads_login_uid_from_cookie() {
        assert_eq!(
            huya_cookie_uid("a=1; yyuid=1199573670219; b=2"),
            Some(1_199_573_670_219)
        );
        assert_eq!(huya_cookie_uid("udb_uid=42"), Some(42));
        assert_eq!(huya_cookie_uid("acf_uid=42"), None);
    }

    #[test]
    fn ignores_non_push_commands() {
        let mut command = jce::Enc::new();
        command.int(0, 2);
        command.bytes(1, &[]);
        assert!(huya_events(command.as_slice(), 1).is_empty());
    }

    #[test]
    fn probe_stats_cover_v2_and_dedup_without_leaking_content() {
        let room_uid = 1_346_609_715;
        let mut stats = HuyaProbeStats::default();
        let first = chat_notice_fixture("secret-user-a", "secret-content-a", 0xFF_CC_00);
        let second = chat_notice_fixture("secret-user-b", "secret-content-b", 0);
        let empty = chat_notice_fixture("secret-user-c", "   ", 0);
        let other_gift = gift_notice_fixture(999_999, 1, "secret-gift");
        let own_gift = gift_notice_fixture(room_uid, 2, "own-gift");

        stats.record_frame(
            &push_packet_with_id(HUYA_URI_CHAT, first.clone(), 100),
            room_uid,
        );
        let batch = v2_packet(&[
            (HUYA_URI_CHAT, first, 100),
            (HUYA_URI_CHAT, second, 200),
            (HUYA_URI_CHAT, empty, 0),
            (HUYA_URI_GIFT, other_gift, 300),
            (HUYA_URI_GIFT, own_gift, 301),
        ]);
        stats.record_frame(&batch, room_uid);
        stats.record_frame(&verify_response_packet(0), room_uid);

        assert_eq!(stats.frames, 3);
        assert_eq!(stats.decode_failures, 0);
        assert_eq!(stats.cmds.get(&HUYA_CMD_MSG_PUSH).copied(), Some(1));
        assert_eq!(stats.cmds.get(&HUYA_CMD_MSG_PUSH_V2).copied(), Some(1));
        assert_eq!(stats.cmds.get(&11).copied(), Some(1));
        assert_eq!(stats.uris.get(&HUYA_URI_CHAT).copied(), Some(4));
        assert_eq!(stats.uris.get(&HUYA_URI_GIFT).copied(), Some(2));
        assert_eq!(stats.chat_items, 4);
        assert_eq!(stats.chats, 3, "空内容聊天必须与正式解析一致地被丢弃");
        assert_eq!(stats.empty, 1);
        assert_eq!(stats.events, 4, "重复聊天保留，仅过滤别房礼物与空聊天");
        assert_eq!(stats.gifts, 1);
        assert_eq!(stats.gift_other_room, 1);
        assert_eq!(stats.unique_chat_keys(), 2);
        assert_eq!(stats.duplicate_chat_events(), 1);
        assert_eq!(stats.unique_msg_ids(), 2);
        assert_eq!(stats.duplicate_msg_id_events(), 1);
        assert_eq!(stats.verify, Some(0));

        let rendered = stats.render_summary(
            30,
            Duration::from_millis(1234),
            1_700_000_000_000,
            1_700_000_001_234,
            "anonymous",
            "deadline",
        );
        for expected in [
            "window_start_ms=1700000000000",
            "window_end_ms=1700000001234",
            "window_ms=1234",
            "requested_ms=30000",
            "mode=anonymous",
            "end_reason=deadline",
            "frames=3",
            "decode_failures=0",
            "events=4",
            "chats=3",
            "chat_items=4",
            "gifts=1",
            "gift_other_room=1",
            "empty=1",
            "unique_chat_keys=2",
            "duplicate_chat_events=1",
            "unique_msg_ids=2",
            "duplicate_msg_id_events=1",
            "verify=Some(0)",
        ] {
            assert!(
                rendered.contains(expected),
                "汇总缺少 {expected}: {rendered}"
            );
        }
        for secret in [
            "secret-user-a",
            "secret-user-b",
            "secret-user-c",
            "secret-content-a",
            "secret-content-b",
            "secret-gift",
            "own-gift",
            "cookie",
            "https://",
            "wss://",
        ] {
            assert!(
                !rendered.contains(secret),
                "探针汇总不得输出账号、弹幕原文、地址或凭据标记 {secret}: {rendered}"
            );
        }
    }

    async fn send_probe_packet(ws: &mut WsStream, packet: Vec<u8>, label: &str) {
        match tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(ws_binary(packet))).await {
            Ok(Ok(())) => {}
            _ => panic!("{label}发送失败"),
        }
    }

    #[tokio::test]
    #[ignore = "需要联网与活跃直播间（HUYA_PROBE_ROOM，默认 660000）"]
    async fn live_probe() {
        let room = std::env::var("HUYA_PROBE_ROOM").unwrap_or_else(|_| "660000".to_string());
        if let Ok(path) = std::env::var("HUYA_PROBE_DB") {
            let db = crate::db::Db::open(std::path::Path::new(&path)).expect("打不开探针数据库");
            crate::credential::load_from_db(&db);
        }
        let cookie = if std::env::var("HUYA_PROBE_ANON").is_ok() {
            None
        } else {
            std::env::var("HUYA_PROBE_COOKIE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| crate::credential::cookie_for_url("https://www.huya.com/"))
        };
        let manager = crate::proxy::manager();
        let route = match manager.route("huya", Purpose::Danmaku, None) {
            Ok(route) => route,
            Err(_) => panic!("取虎牙弹幕路由失败（不输出地址或凭据）"),
        };
        let ((ids, mut ws), _) = http::pinned(route.clone(), async {
            let ids = match huya_ids(&room).await {
                Ok(ids) => ids,
                Err(_) => panic!("抓不到虎牙房间三元组（不输出地址或凭据）"),
            };
            let request = match huya_ws_request(cookie.as_deref()) {
                Ok(request) => request,
                Err(_) => panic!("虎牙握手请求构建失败"),
            };
            let (ws, _) = match crate::proxy::websocket::open(
                &route,
                HUYA_WS,
                request,
                TlsMode::PlatformDefault,
                WS_CONNECT_TIMEOUT,
            )
            .await
            {
                Ok(opened) => opened,
                Err(_) => panic!("连不上虎牙弹幕（不输出地址或凭据）"),
            };
            (ids, ws)
        })
        .await;
        send_probe_packet(&mut ws, huya_register_packet(&ids), "注册包").await;
        send_probe_packet(&mut ws, huya_heartbeat_packet(&ids), "心跳包").await;
        if let Some(cookie) = cookie.as_deref() {
            if let Some(uid) = huya_cookie_uid(cookie) {
                send_probe_packet(
                    &mut ws,
                    huya_verify_cookie_packet(cookie, uid),
                    "Cookie 校验包",
                )
                .await;
            }
        }

        // 赛事房间会有系统公告，平时房间则是观众发言，两者都走 1400。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut chats = 0usize;
        loop {
            if chats > 0 {
                break;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, ws.next()).await {
                Ok(Some(Ok(WsMessage::Binary(data)))) => {
                    chats += huya_events(&data, ids.uid).len();
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) => break,
                Ok(None) => break,
                Err(_) => break,
            }
        }
        println!("收到虎牙弹幕 {chats} 条");
        assert!(chats > 0, "探针窗口内没有收到任何虎牙弹幕");
    }

    /// 统计型探针：输出时间窗口、命令/URI 分布、颜色值及去重汇总，用来核对解析是否漏帧。
    /// 不输出账号、弹幕原文、地址或凭据；命令 7 与 22 共用正式解包路径。
    #[tokio::test]
    #[ignore = "需要联网与活跃直播间（HUYA_PROBE_ROOM / HUYA_PROBE_SECS）"]
    async fn live_probe_stats() {
        let room = std::env::var("HUYA_PROBE_ROOM").unwrap_or_else(|_| "660000".to_string());
        let secs: u64 = std::env::var("HUYA_PROBE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        if let Ok(path) = std::env::var("HUYA_PROBE_DB") {
            let db = crate::db::Db::open(std::path::Path::new(&path)).expect("打不开探针数据库");
            crate::credential::load_from_db(&db);
        }
        let cookie = if std::env::var("HUYA_PROBE_ANON").is_ok() {
            None
        } else {
            std::env::var("HUYA_PROBE_COOKIE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| crate::credential::cookie_for_url("https://www.huya.com/"))
        };
        let mode = if cookie.is_some() {
            "credential"
        } else {
            "anonymous"
        };
        let manager = crate::proxy::manager();
        let route = match manager.route("huya", Purpose::Danmaku, None) {
            Ok(route) => route,
            Err(_) => panic!("取虎牙弹幕路由失败（不输出地址或凭据）"),
        };
        let ((ids, mut ws), _) = http::pinned(route.clone(), async {
            let ids = match huya_ids(&room).await {
                Ok(ids) => ids,
                Err(_) => panic!("抓不到虎牙房间三元组（不输出地址或凭据）"),
            };
            let request = match huya_ws_request(cookie.as_deref()) {
                Ok(request) => request,
                Err(_) => panic!("虎牙握手请求构建失败"),
            };
            let (ws, _) = match crate::proxy::websocket::open(
                &route,
                HUYA_WS,
                request,
                TlsMode::PlatformDefault,
                WS_CONNECT_TIMEOUT,
            )
            .await
            {
                Ok(opened) => opened,
                Err(_) => panic!("连不上虎牙弹幕（不输出地址或凭据）"),
            };
            (ids, ws)
        })
        .await;
        send_probe_packet(&mut ws, huya_register_packet(&ids), "注册包").await;
        send_probe_packet(&mut ws, huya_heartbeat_packet(&ids), "心跳包").await;
        if let Some(cookie) = cookie.as_deref() {
            if let Some(uid) = huya_cookie_uid(cookie) {
                send_probe_packet(
                    &mut ws,
                    huya_verify_cookie_packet(cookie, uid),
                    "Cookie 校验包",
                )
                .await;
            }
        }

        let started = tokio::time::Instant::now();
        let start_unix_ms = now_ms();
        let deadline = started + Duration::from_secs(secs);
        let mut stats = HuyaProbeStats::default();
        let mut end_reason = "deadline";
        let mut heartbeat = tokio::time::interval(HUYA_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        loop {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => break,
                _ = heartbeat.tick() => {
                    match tokio::time::timeout(
                        WS_SEND_TIMEOUT,
                        ws.send(ws_binary(huya_heartbeat_packet(&ids))),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => {
                            end_reason = "heartbeat_send_error";
                            break;
                        }
                        Err(_) => {
                            end_reason = "heartbeat_timeout";
                            break;
                        }
                    }
                }
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(WsMessage::Binary(data))) => {
                            stats.record_frame(&data, ids.uid);
                        }
                        Some(Ok(WsMessage::Close(_))) => {
                            end_reason = "server_close";
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            end_reason = "read_error";
                            break;
                        }
                        None => {
                            end_reason = "stream_end";
                            break;
                        }
                    }
                }
            }
        }
        let elapsed = started.elapsed();
        let end_unix_ms = now_ms();
        println!(
            "{}",
            stats.render_summary(secs, elapsed, start_unix_ms, end_unix_ms, mode, end_reason)
        );
    }
}

/// 抖音：一条 WS，帧里可能一次带回几十条消息；批量窗口与其它平台保持一致。
async fn run_douyin_room(app: AppHandle, conn: Arc<RoomConn>) {
    let mut backoff = Duration::from_secs(3);
    let mut proxy_rx = crate::proxy::manager().subscribe();
    loop {
        if conn.closed.load(Ordering::SeqCst) {
            break;
        }
        conn.set_status(&app, "connecting", None, None);
        let room_key = conn.room.room_key.clone();
        let before_connect =
            crate::proxy::manager().wait_revision(&conn.room.platform, Purpose::Danmaku);
        let established = establish_routed(&conn, "douyin", move |route| {
            let room_key = room_key.clone();
            Box::pin(async move {
                // 前置短链/页面/ttwid/enter 与 WSS 握手都在同一 pinned 路由内；
                // 只有实证鉴权失败才会在 douyin_ws 内部匿名重试一次。
                match crate::douyin_ws::open_on_route(&room_key, &route).await {
                    Ok((target, stream)) => Ok((target, stream)),
                    Err(err) => Err(douyin_failure_to_attempt(err)),
                }
            })
        })
        .await;

        let established = match established {
            Ok(established) => established,
            Err(DanmakuError::Closed) => break,
            Err(DanmakuError::Blocked(blocked)) => {
                if !park_blocked(&app, &conn, &mut proxy_rx, &blocked, before_connect).await {
                    break;
                }
                backoff = Duration::from_secs(3);
                continue;
            }
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    Duration::from_secs(60),
                    &err,
                    false,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        let Established {
            meta: mut stream,
            _lease,
        } = established;
        mark_connected(&app, &conn);
        backoff = Duration::from_secs(3);
        // 与斗鱼同理：任何退出路径都先冲刷最后一批，重连不能吞掉刚收到的弹幕。
        let mut batch = LiveBatch::default();
        let result = douyin_session(&app, &conn, &mut stream, &mut batch).await;
        flush(&app, &conn, &mut batch);
        drop(_lease);
        match result {
            Ok(()) | Err(DanmakuError::Closed) => {
                if conn.closed.load(Ordering::SeqCst) {
                    break;
                }
                let err = DanmakuError::Transport("抖音弹幕连接被关闭".into());
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    Duration::from_secs(60),
                    &err,
                    false,
                )
                .await
                {
                    break;
                }
            }
            Err(err) => {
                if !schedule_retry(
                    &app,
                    &conn,
                    &mut proxy_rx,
                    &mut backoff,
                    Duration::from_secs(60),
                    &err,
                    false,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    let writers = conn.writers.lock().expect("弹幕写入器被污染");
    for writer in writers.iter() {
        writer.finish();
    }
}

fn douyin_failure_to_attempt(err: crate::douyin_ws::OpenFailure) -> AttemptFailure {
    use crate::douyin_ws::OpenFailure;
    match err {
        OpenFailure::TargetRestricted(blocked) | OpenFailure::Blocked(blocked) => {
            AttemptFailure::Blocked(blocked)
        }
        OpenFailure::Switch(route) => AttemptFailure::Switch(route),
        OpenFailure::Stale => AttemptFailure::Stale,
        OpenFailure::AuthRejected(message) => {
            AttemptFailure::Failed(DanmakuError::AuthRejected(message))
        }
        OpenFailure::Failed(message) => AttemptFailure::Failed(DanmakuError::Protocol(message)),
    }
}

async fn douyin_session(
    app: &AppHandle,
    conn: &RoomConn,
    stream: &mut crate::douyin_ws::Stream,
    batch: &mut LiveBatch,
) -> Result<(), DanmakuError> {
    let mut window = Instant::now();
    let mut count = 0u32;
    let mut flush_tick = tokio::time::interval(BATCH_WINDOW);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // 刷弹幕时让当前读取继续等待，避免在收到数据帧、尚未发完 ACK 时丢掉它。
        let read = stream.next_events();
        tokio::pin!(read);
        let events = loop {
            tokio::select! {
                events = &mut read => break events.map_err(DanmakuError::Transport)?,
                _ = flush_tick.tick() => {
                    if conn.closed.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    flush(app, conn, batch);
                }
            }
        };
        for event in events {
            let message = DanmakuMessage {
                offset_ms: 0,
                kind: event.kind.into(),
                user: Some(event.user),
                content: event.content,
                color: if event.kind == "gift" {
                    0xFFB027
                } else {
                    0xFFFFFF
                },
                position: "scroll".into(),
                emotes: Vec::new(),

                super_chat: None,
            };
            accept(conn, &mut window, &mut count, batch, message);
        }
    }
}

#[cfg(test)]
mod capture_handoff_tests {
    use super::tests::test_room;
    use super::*;

    fn message(content: &str) -> DanmakuMessage {
        DanmakuMessage {
            offset_ms: 0,
            kind: "chat".into(),
            user: Some("观众".into()),
            content: content.into(),
            color: 0x00_FF_FF,
            position: "scroll".into(),
            emotes: Vec::new(),
            super_chat: None,
        }
    }

    #[test]
    fn detach_capture_stops_fanout_before_old_task_finishes_file() {
        let dir =
            std::env::temp_dir().join(format!("omnirec-danmaku-handoff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let conn = Arc::new(RoomConn::new(test_room()));
        let old = RecordWriter::new(&dir.join("old.jsonl"), RecordRules::default()).expect("old");
        let new = RecordWriter::new(&dir.join("new.jsonl"), RecordRules::default()).expect("new");
        {
            let mut writers = conn.writers.lock().expect("writers");
            old.bind_connection(&conn);
            new.bind_connection(&conn);
            conn.track_writer(&old);
            conn.track_writer(&new);
            writers.push(old.clone());
        }
        conn.fan_out(&message("same"));
        assert!(conn.detach_writer(&old), "按写入器身份停止向旧场投递");
        assert!(!conn.detach_writer(&old), "重复摘除是幂等的");
        assert!(old.take_connection().is_some());
        assert!(
            old.take_connection().is_none(),
            "连接引用只能按身份取走一次"
        );
        {
            let mut writers = conn.writers.lock().expect("writers");
            writers.push(new.clone());
        }
        conn.fan_out(&message("same"));
        conn.fan_out(&message("after"));
        let (old_path, old_count) = old.finish();
        let (new_path, new_count) = new.finish();
        assert_eq!(old_count, 1);
        assert_eq!(new_count, 2, "新写入器保留同文消息且不继承旧场消息");
        let old_text = std::fs::read_to_string(&old_path).expect("old jsonl");
        let new_text = std::fs::read_to_string(&new_path).expect("new jsonl");
        assert_eq!(old_text.lines().count(), 1);
        assert!(!old_text.contains("after"));
        assert_eq!(new_text.lines().count(), 2);
        assert!(new_text.contains("after"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn late_old_detach_releases_only_its_own_connection_once() {
        let old = Arc::new(RoomConn::new(test_room()));
        old.refs.store(2, Ordering::SeqCst); // 旧写入器 + 一个观看者
        let new = Arc::new(RoomConn::new(test_room()));
        new.refs.store(2, Ordering::SeqCst); // 新写入器 + 新观看者
        let rooms = Mutex::new(HashMap::new());
        rooms
            .lock()
            .expect("rooms")
            .insert("room-1".to_string(), old.clone());

        // 第一次按旧连接身份释放：旧连接还有观看者引用，保留连接。
        let first = release_conn_ref(&rooms, "room-1", &old).expect("旧连接仍在表内");
        assert!(!first.1);
        assert_eq!(old.refs.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            rooms.lock().unwrap().get("room-1").unwrap(),
            &old
        ));

        // 同号新连接接管房间后，旧任务晚到的释放不能碰新连接。
        rooms
            .lock()
            .expect("rooms")
            .insert("room-1".to_string(), new.clone());
        assert!(release_conn_ref(&rooms, "room-1", &old).is_none());
        assert_eq!(new.refs.load(Ordering::SeqCst), 2);
        assert!(Arc::ptr_eq(
            rooms.lock().unwrap().get("room-1").unwrap(),
            &new
        ));

        // 引用归零时只移除匹配的连接，重复释放不产生下溢或误伤。
        let only = Arc::new(RoomConn::new(test_room()));
        only.refs.store(1, Ordering::SeqCst);
        let single = Mutex::new(HashMap::new());
        single
            .lock()
            .expect("rooms")
            .insert("room-1".to_string(), only.clone());
        let removed = release_conn_ref(&single, "room-1", &only).expect("应释放");
        assert!(removed.1);
        assert_eq!(only.refs.load(Ordering::SeqCst), 0);
        assert!(single.lock().unwrap().is_empty());
        assert!(release_conn_ref(&single, "room-1", &only).is_none());
        assert_eq!(only.refs.load(Ordering::SeqCst), 0);
        assert!(release_conn_ref(&rooms, "room-1", &new).is_some());
        assert_eq!(new.refs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn soop_session_rejects_danmaku_with_capability_unsupported() {
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).expect("in-memory db");
        db.exec_batch_for_test(
            "INSERT INTO room (id,platform,room_key,canonical_url,host_name,title,created_at,updated_at) VALUES \
             ('room-soop','soop','twinhayoung','https://play.sooplive.com/twinhayoung','SOOP主播','t',0,0), \
             ('room-bili','bilibili','5055636','https://live.bilibili.com/5055636','B站主播','t',0,0)",
        )
        .expect("insert rooms");

        let soop_room = db.get_room("room-soop").unwrap().unwrap();
        let bili_room = db.get_room("room-bili").unwrap().unwrap();
        assert!(!supports(&soop_room), "SOOP 房间不得支持弹幕");
        assert!(supports(&bili_room), "B 站房间应继续支持弹幕");

        db.exec_batch_for_test(
            "INSERT INTO record_session (id, room_id, started_at, status) VALUES \
             ('sess-soop','room-soop',1,'finished'), \
             ('sess-bili','room-bili',1,'finished')",
        )
        .expect("insert sessions");

        let err = require_session(&db, "sess-soop").expect_err("SOOP 会话必须被弹幕拒止拦截");
        match err {
            crate::error::AppError::Platform { code, .. } => {
                assert_eq!(code, "capability_unsupported");
            }
            other => panic!("expected Platform(capability_unsupported), got {other:?}"),
        }
        assert!(
            require_session(&db, "sess-bili").is_ok(),
            "原平台会话必须放行"
        );
        assert!(
            require_session(&db, "sess-missing").is_ok(),
            "不存在的会话交由下游按缺失处理"
        );
    }
}
