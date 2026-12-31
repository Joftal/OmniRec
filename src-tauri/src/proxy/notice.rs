//! 代理双路故障的通知归并与原子领取。
//!
//! 只有仍然阻断实际业务的双路失败才进入这里。核心状态保存在进程内，
//! 用可控毫秒时钟驱动“固定 3 秒汇总 + 全员解除后 60 秒稳定期”，
//! 不把通知状态写进数据库。

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use omnirec_ipc::AppNotice;
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

use super::config::ProxyConfig;
use super::Purpose;
use crate::db::Db;

/// 首个合格阻断后的固定汇总窗口；晚到的成员只更新详情，不顺延。
const AGGREGATE_MS: i64 = 3_000;
/// 全部解除后保持同一通知周期的稳定期，期间反复抖动不重复提醒。
const STABLE_MS: i64 = 60_000;
/// 持久偏好暂时不可读时的重试间隔（不是业务等待时间）。
const PREFS_RETRY_MS: i64 = 1_000;
const PROXY_UNAVAILABLE: &str = "proxy_unavailable";
const EVENT_APP_NOTICE: &str = "app://notice";

tokio::task_local! {
    /// 当前业务操作关联的房间；批量请求可携带多个，静默房间在入组前过滤。
    static CURRENT_ROOMS: Vec<String>;
}

fn purpose_code(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Account => "account",
        Purpose::Follow => "follow",
        Purpose::Room => "room",
        Purpose::Stream => "stream",
        Purpose::Media => "media",
        Purpose::Danmaku => "danmaku",
        Purpose::Image => "image",
    }
}

/// 仅暴露读取偏好的最小接口，测试用内存实现，生产用 SQLite。
trait PreferenceStore: Send + Sync {
    fn notify_error(&self) -> Result<bool, ()>;
    fn room_allows_error(&self, room_id: &str) -> Result<bool, ()>;
}

struct DbPreferenceStore(Arc<Db>);

impl PreferenceStore for DbPreferenceStore {
    fn notify_error(&self) -> Result<bool, ()> {
        let raw = self
            .0
            .get_setting(crate::settings::KEY_NOTIFY_ERROR)
            .map_err(|_| ())?;
        Ok(match raw.as_deref().map(str::trim) {
            Some("false") | Some("0") => false,
            Some("true") | Some("1") => true,
            _ => true,
        })
    }

    fn room_allows_error(&self, room_id: &str) -> Result<bool, ()> {
        let room = self.0.get_room(room_id).map_err(|_| ())?;
        Ok(room.and_then(|room| room.notify_error).unwrap_or(true))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Member {
    platform: String,
    purpose: Purpose,
    room_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WaitingEntry {
    platform: String,
    room_id: String,
    session_id: String,
}

#[derive(Clone, Debug)]
struct Incident {
    id: String,
    due_ms: i64,
    /// 已领取（交付或按偏好静默记为不发送）。一轮周期内只能消费一次。
    handled: bool,
    /// 已向后端事件通道发出“有待领摘要”提示。
    signaled: bool,
    /// 已无合格成员且摘要已消费后，开始计算 60 秒稳定期。
    resolved_since_ms: Option<i64>,
}

type EmitFn = Arc<dyn Fn(&AppNotice) + Send + Sync>;

struct Hub {
    emit: Option<EmitFn>,
    image_tunnel_warned: bool,
    store: Option<Arc<dyn PreferenceStore>>,
    prefs_ready: bool,
    notify_error: bool,
    enabled: bool,
    endpoint: String,
    platforms: Vec<String>,
    members: Vec<Member>,
    waiting: Vec<WaitingEntry>,
    incident: Option<Incident>,
    next_incident_seq: u64,
}

impl Hub {
    fn detached() -> Self {
        Self {
            emit: None,
            image_tunnel_warned: false,
            store: None,
            prefs_ready: false,
            notify_error: true,
            enabled: false,
            endpoint: String::new(),
            platforms: Vec::new(),
            members: Vec::new(),
            waiting: Vec::new(),
            incident: None,
            next_incident_seq: 0,
        }
    }

    #[cfg(test)]
    fn with_parts(store: Option<Arc<dyn PreferenceStore>>, emit: Option<EmitFn>) -> Self {
        let mut hub = Self::detached();
        hub.store = store;
        hub.emit = emit;
        hub.refresh_prefs();
        hub
    }

    fn refresh_prefs(&mut self) -> bool {
        let Some(store) = self.store.clone() else {
            return false;
        };
        match store.notify_error() {
            Ok(value) => {
                self.prefs_ready = true;
                self.notify_error = value;
                true
            }
            Err(()) => {
                self.prefs_ready = false;
                false
            }
        }
    }

    fn take_image_warning(&mut self) -> Option<EmitFn> {
        if self.image_tunnel_warned || !self.prefs_ready || !self.notify_error {
            return None;
        }
        let emit = self.emit.clone()?;
        self.image_tunnel_warned = true;
        Some(emit)
    }

    fn room_allowed(&self, room_id: &str) -> bool {
        match &self.store {
            Some(store) => store.room_allows_error(room_id).unwrap_or(false),
            // 偏好源尚未接入时无从判断单房开关，成员先保留，领取前会要求偏好就绪。
            None => true,
        }
    }

    fn eligible_members(&self) -> Vec<Member> {
        if !self.enabled || self.endpoint.is_empty() {
            return Vec::new();
        }
        self.members
            .iter()
            .filter(|member| {
                self.platforms.contains(&member.platform)
                    && member
                        .room_id
                        .as_deref()
                        .is_none_or(|room_id| self.room_allowed(room_id))
            })
            .cloned()
            .collect()
    }

    fn push_member(&mut self, member: Member) -> bool {
        if self.members.contains(&member) {
            return false;
        }
        self.members.push(member);
        true
    }

    fn eligible_waiting_count(&self, eligible: &[Member]) -> u32 {
        let mut platforms: Vec<&str> = Vec::new();
        for member in eligible {
            if !platforms.contains(&member.platform.as_str()) {
                platforms.push(&member.platform);
            }
        }
        let mut sessions: Vec<&str> = Vec::new();
        for entry in &self.waiting {
            if !platforms.contains(&entry.platform.as_str()) {
                continue;
            }
            if !self.room_allowed(&entry.room_id) {
                continue;
            }
            if !sessions.contains(&entry.session_id.as_str()) {
                sessions.push(&entry.session_id);
            }
        }
        sessions.len().min(u32::MAX as usize) as u32
    }

    fn active_platform(&self, platform: &str) -> bool {
        self.enabled
            && !self.endpoint.is_empty()
            && self.platforms.iter().any(|item| item == platform)
    }

    fn start_incident(&mut self, now_ms: i64) {
        let seq = self.next_incident_seq;
        self.next_incident_seq = self.next_incident_seq.saturating_add(1);
        self.incident = Some(Incident {
            id: format!("proxy-{now_ms}-{seq}"),
            due_ms: now_ms.saturating_add(AGGREGATE_MS),
            handled: false,
            signaled: false,
            resolved_since_ms: None,
        });
    }

    /// 只有至少一个合格成员时才开启或延续汇总；静默成员不能消耗提醒机会。
    fn after_member_added(&mut self, now_ms: i64) {
        if self.eligible_members().is_empty() {
            return;
        }
        match &mut self.incident {
            Some(incident) => {
                // 已发送后的晚到成员只更新详情；未发送时的晚到成员不顺延原到期时间。
                incident.resolved_since_ms = None;
            }
            None => self.start_incident(now_ms),
        }
    }

    fn blocked_at(&mut self, now_ms: i64, platform: &str, purpose: Purpose, rooms: &[String]) {
        // 单张图片的双路失败不进入全局汇总；完整图片服务由 image_service_blocked 单独登记。
        if purpose == Purpose::Image || !self.active_platform(platform) {
            return;
        }
        // 账号等平台级业务按全局偏好，不随单房静默；其余业务保留房间归属。
        let rooms: &[String] = if purpose == Purpose::Account {
            &[]
        } else {
            rooms
        };
        let mut added = false;
        if rooms.is_empty() {
            added = self.push_member(Member {
                platform: platform.to_string(),
                purpose,
                room_id: None,
            });
        } else {
            let mut seen_rooms: Vec<&str> = Vec::new();
            for room in rooms {
                if room.is_empty() || seen_rooms.contains(&room.as_str()) {
                    continue;
                }
                seen_rooms.push(room.as_str());
                // 先按房间偏好过滤：仅静默项不建立成员，解除静默也不补发旧阻断。
                if !self.room_allowed(room) {
                    continue;
                }
                added |= self.push_member(Member {
                    platform: platform.to_string(),
                    purpose,
                    room_id: Some(room.clone()),
                });
            }
        }
        if added {
            self.after_member_added(now_ms);
        }
    }

    /// 完整图片服务经验证双路不可用后才登记；成员为平台级 image 用途。
    fn image_service_blocked_at(&mut self, now_ms: i64, platform: &str) {
        if !self.active_platform(platform) {
            return;
        }
        let added = self.push_member(Member {
            platform: platform.to_string(),
            purpose: Purpose::Image,
            room_id: None,
        });
        if added {
            self.after_member_added(now_ms);
        }
    }

    fn image_service_resolved_at(&mut self, now_ms: i64, platform: &str) {
        let before = self.members.len();
        self.members.retain(|member| {
            !(member.platform == platform
                && member.purpose == Purpose::Image
                && member.room_id.is_none())
        });
        if self.members.len() != before {
            self.reconcile(now_ms);
        }
    }

    fn reconcile(&mut self, now_ms: i64) {
        if !self.eligible_members().is_empty() {
            if let Some(incident) = &mut self.incident {
                incident.resolved_since_ms = None;
            }
            return;
        }
        match self.incident.take() {
            // 未发摘要期间全部解除：直接取消，不消耗本次提醒机会。
            Some(incident) if !incident.handled => {}
            Some(incident) => {
                let since = incident.resolved_since_ms.unwrap_or(now_ms);
                self.incident = Some(Incident {
                    resolved_since_ms: Some(since),
                    ..incident
                });
            }
            None => {}
        }
    }

    #[cfg(test)]
    fn resolved_at(&mut self, now_ms: i64, platform: &str, purpose: Purpose) {
        self.resolved_in_rooms_at(now_ms, platform, purpose, &[]);
    }

    /// 带房间归属的解除只移除本次作用域内的房间成员；作用域为空表示整个平台用途恢复。
    fn resolved_in_rooms_at(
        &mut self,
        now_ms: i64,
        platform: &str,
        purpose: Purpose,
        rooms: &[String],
    ) {
        // 单图失败/恢复都不影响完整图片服务成员。
        if purpose == Purpose::Image {
            return;
        }
        let before = self.members.len();
        let rooms: &[String] = if purpose == Purpose::Account {
            &[]
        } else {
            rooms
        };
        if rooms.is_empty() {
            self.members
                .retain(|member| !(member.platform == platform && member.purpose == purpose));
        } else {
            let mut scoped: Vec<&str> = Vec::new();
            for room in rooms {
                if !room.is_empty() && !scoped.contains(&room.as_str()) {
                    scoped.push(room.as_str());
                }
            }
            self.members.retain(|member| {
                !(member.platform == platform
                    && member.purpose == purpose
                    && member
                        .room_id
                        .as_deref()
                        .is_some_and(|room| scoped.contains(&room)))
            });
        }
        if self.members.len() != before {
            self.reconcile(now_ms);
        }
    }

    fn waiting_at(&mut self, platform: &str, room_id: &str, session_id: &str, enabled: bool) {
        if enabled {
            let entry = WaitingEntry {
                platform: platform.to_string(),
                room_id: room_id.to_string(),
                session_id: session_id.to_string(),
            };
            if !self.waiting.contains(&entry) {
                self.waiting.push(entry);
            }
        } else {
            self.waiting.retain(|entry| {
                !(entry.platform == platform
                    && entry.room_id == room_id
                    && entry.session_id == session_id)
            });
        }
    }

    fn remove_room_at(&mut self, now_ms: i64, room_id: &str) {
        let before = self.members.len();
        self.members
            .retain(|member| member.room_id.as_deref() != Some(room_id));
        self.waiting.retain(|entry| entry.room_id != room_id);
        if self.members.len() != before {
            self.reconcile(now_ms);
        }
    }

    fn configure_at(&mut self, now_ms: i64, config: &ProxyConfig) {
        let mut platforms: Vec<String> = config
            .platforms
            .iter()
            .filter(|platform| !platform.is_empty())
            .cloned()
            .collect();
        platforms.sort();
        platforms.dedup();
        self.refresh_prefs();
        if !config.enabled {
            // 关闭：取消未发摘要并结束旧周期；等待会话仍由 watcher 自行离开。
            self.enabled = false;
            self.endpoint = config.url.clone();
            self.platforms = platforms;
            self.members.clear();
            self.incident = None;
            return;
        }
        let endpoint_changed = !self.enabled || self.endpoint != config.url;
        if endpoint_changed {
            // 换地址让旧端点成员与未发提示失效，新端点从干净周期开始。
            self.members.clear();
            self.incident = None;
        }
        self.enabled = true;
        self.endpoint = config.url.clone();
        self.platforms = platforms;
        let platforms = self.platforms.clone();
        self.members
            .retain(|member| platforms.contains(&member.platform));
        self.reconcile(now_ms);
    }

    fn emit_signal(&mut self, incident_id: &str) {
        let signal = AppNotice {
            kind: PROXY_UNAVAILABLE.to_string(),
            room_id: String::new(),
            host_name: String::new(),
            detail: None,
            suppress: false,
            incident_id: Some(incident_id.to_string()),
            platforms: None,
            purposes: None,
            waiting_count: None,
            code: None,
        };
        if let Some(emit) = &self.emit {
            emit(&signal);
        }
    }

    /// 定时器推进：到期发提示或按全局偏好记静默；已消费周期在稳定期后结束。
    fn tick_at(&mut self, now_ms: i64) {
        self.refresh_prefs();
        self.reconcile(now_ms);
        enum Action {
            None,
            Suppress,
            Signal(String),
            EndCycle,
        }
        let action = match &self.incident {
            None => Action::None,
            Some(incident) if incident.handled => match incident.resolved_since_ms {
                Some(since) if now_ms.saturating_sub(since) >= STABLE_MS => Action::EndCycle,
                _ => Action::None,
            },
            Some(incident) => {
                if now_ms < incident.due_ms
                    || !self.prefs_ready
                    || self.eligible_members().is_empty()
                    || (incident.signaled && self.notify_error)
                {
                    Action::None
                } else if !self.notify_error {
                    Action::Suppress
                } else {
                    Action::Signal(incident.id.clone())
                }
            }
        };
        match action {
            Action::None => {}
            Action::Suppress => {
                if let Some(incident) = &mut self.incident {
                    incident.handled = true;
                }
            }
            Action::Signal(id) => {
                if let Some(incident) = &mut self.incident {
                    incident.signaled = true;
                }
                self.emit_signal(&id);
            }
            Action::EndCycle => {
                self.incident = None;
            }
        }
    }

    fn next_delay_ms(&self, now_ms: i64) -> Option<u64> {
        let incident = self.incident.as_ref()?;
        let due_ms = if incident.handled {
            incident
                .resolved_since_ms
                .map(|since| since.saturating_add(STABLE_MS))?
        } else if now_ms < incident.due_ms {
            incident.due_ms
        } else if !self.prefs_ready {
            now_ms.saturating_add(PREFS_RETRY_MS)
        } else if incident.signaled {
            // 提示已发出，等待前端原子领取；不再空转定时器。
            return None;
        } else {
            now_ms.saturating_add(PREFS_RETRY_MS)
        };
        Some((due_ms - now_ms).max(1) as u64)
    }

    /// 原子领取：只有当前端点、汇总到期、偏好就绪且仍有合格成员时返回一次。
    fn claim_at(&mut self, now_ms: i64) -> Option<AppNotice> {
        self.refresh_prefs();
        self.reconcile(now_ms);
        let (incident_id, due_ms, handled) = {
            let incident = self.incident.as_ref()?;
            (incident.id.clone(), incident.due_ms, incident.handled)
        };
        if !self.prefs_ready {
            // 偏好暂时不可读时不能消耗已发出的提示；撤销已发标记，
            // 让定时器在偏好恢复后重发同一事件的待领提示，前端才会再次领取。
            if let Some(incident) = &mut self.incident {
                if !incident.handled {
                    incident.signaled = false;
                }
            }
            return None;
        }
        if handled || now_ms < due_ms {
            return None;
        }
        let eligible = self.eligible_members();
        if eligible.is_empty() {
            self.reconcile(now_ms);
            return None;
        }
        if !self.notify_error {
            // 全局异常通知已关：记为本轮不发送，重新开启也不补发。
            if let Some(incident) = &mut self.incident {
                incident.handled = true;
            }
            return None;
        }
        // 现场重算，避免使用汇总期间过期的平台、用途或等待数。
        let waiting_count = self.eligible_waiting_count(&eligible);
        let mut platforms: Vec<String> = Vec::new();
        let mut purposes: Vec<String> = Vec::new();
        for member in &eligible {
            if !platforms.contains(&member.platform) {
                platforms.push(member.platform.clone());
            }
            let purpose = purpose_code(member.purpose).to_string();
            if !purposes.contains(&purpose) {
                purposes.push(purpose);
            }
        }
        if let Some(incident) = &mut self.incident {
            incident.handled = true;
        }
        Some(AppNotice {
            kind: PROXY_UNAVAILABLE.to_string(),
            room_id: String::new(),
            host_name: String::new(),
            detail: None,
            suppress: false,
            incident_id: Some(incident_id),
            platforms: Some(platforms),
            purposes: Some(purposes),
            waiting_count: Some(waiting_count),
            code: Some(PROXY_UNAVAILABLE.to_string()),
        })
    }
}

static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();

fn hub() -> &'static Mutex<Hub> {
    HUB.get_or_init(|| Mutex::new(Hub::detached()))
}

fn lock_hub() -> std::sync::MutexGuard<'static, Hub> {
    hub()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wake_notify() -> &'static Notify {
    static WAKE: OnceLock<Notify> = OnceLock::new();
    WAKE.get_or_init(Notify::new)
}

fn notify_timer() {
    wake_notify().notify_one();
}

/// 使用进程启动后的单调毫秒，避免系统时钟回拨延长汇总窗口或稳定期。
fn now_ms() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    elapsed.min(i64::MAX as u128) as i64
}

fn start_timer() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        timer_loop().await;
    });
}

async fn timer_loop() {
    loop {
        let delay = {
            let mut guard = lock_hub();
            let now = now_ms();
            guard.tick_at(now);
            guard.next_delay_ms(now)
        };
        match delay {
            Some(ms) => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    _ = wake_notify().notified() => {}
                }
            }
            None => {
                wake_notify().notified().await;
            }
        }
    }
}

/// 接入应用事件句柄与持久设置来源；由代理管理器初始化时调用一次。
pub fn init(app: AppHandle, db: Arc<Db>) {
    {
        let mut guard = lock_hub();
        guard.store = Some(Arc::new(DbPreferenceStore(db)));
        let handle = app.clone();
        guard.emit = Some(Arc::new(move |notice: &AppNotice| {
            let _ = handle.emit(EVENT_APP_NOTICE, notice.clone());
        }));
        guard.refresh_prefs();
    }
    start_timer();
    notify_timer();
}

/// 配置发布：关闭/换地址取消旧待发项，取消勾选只移除对应成员，无关保存不改周期。
pub fn configure(config: &ProxyConfig) {
    lock_hub().configure_at(now_ms(), config);
    notify_timer();
}

fn current_rooms() -> Vec<String> {
    CURRENT_ROOMS
        .try_with(|rooms| rooms.clone())
        .unwrap_or_default()
}

/// 记录当前仍阻断实际业务的双路失败（可在 `with_rooms` 作用域内带房间归属）。
pub fn blocked(platform: &str, purpose: Purpose) {
    let rooms = current_rooms();
    lock_hub().blocked_at(now_ms(), platform, purpose, &rooms);
    notify_timer();
}

/// 解除某个平台用途的双路阻断；在 `with_rooms` 作用域内只解除对应房间，
/// 作用域外表示该平台用途整体恢复。单图恢复不会影响完整图片服务成员。
pub fn resolved(platform: &str, purpose: Purpose) {
    let rooms = current_rooms();
    lock_hub().resolved_in_rooms_at(now_ms(), platform, purpose, &rooms);
    notify_timer();
}

/// 本机 DNS 与隧道不匹配。仅提示一次，不计作代理故障或影响其他用途的选路。
pub(crate) fn image_tunnel_missing() {
    let emit = lock_hub().take_image_warning();
    if let Some(emit) = emit {
        emit(&AppNotice {
            kind: "image_tunnel_missing".into(),
            ..Default::default()
        });
    }
}

/// 完整图片服务经验证双路不可用：只有该入口可登记 image 用途汇总。
pub fn image_service_blocked(platform: &str) {
    lock_hub().image_service_blocked_at(now_ms(), platform);
    notify_timer();
}

/// 完整图片服务恢复；单张图片恢复不调用此入口。
pub fn image_service_resolved(platform: &str) {
    lock_hub().image_service_resolved_at(now_ms(), platform);
    notify_timer();
}

/// watcher 进入/离开双路等待时登记唯一录制会话，用于领取时重算等待数量。
pub fn waiting(platform: &str, room_id: &str, session_id: &str, enabled: bool) {
    lock_hub().waiting_at(platform, room_id, session_id, enabled);
}

/// 房间移除或取消时清掉其成员与等待会话。
pub fn remove_room(room_id: &str) {
    lock_hub().remove_room_at(now_ms(), room_id);
    notify_timer();
}

/// 原子领取待发摘要；重复调用、未到期、偏好未就绪或已消费时返回 None。
pub fn claim() -> Option<AppNotice> {
    let notice = lock_hub().claim_at(now_ms());
    notify_timer();
    notice
}

/// 在作用域内为批量或单房业务保留房间归属，供 `blocked` 过滤静默项。
pub async fn with_rooms<F: std::future::Future>(rooms: Vec<String>, f: F) -> F::Output {
    CURRENT_ROOMS.scope(rooms, f).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn image_tunnel_hint_is_once_per_run_and_independent_of_proxy_incidents() {
        let prefs = MockStore::new(false);
        let mut hub = Hub::with_parts(Some(prefs.clone()), Some(Arc::new(|_| {})));
        assert!(hub.take_image_warning().is_none());
        prefs.set_notify_error(true);
        hub.refresh_prefs();
        assert!(hub.take_image_warning().is_some());
        assert!(hub.take_image_warning().is_none());
        assert!(hub.incident.is_none() && hub.members.is_empty());
    }

    struct MockStore {
        notify_error: Mutex<bool>,
        fail_global: AtomicBool,
        rooms: Mutex<HashMap<String, Option<bool>>>,
        fail_rooms: AtomicBool,
    }

    impl MockStore {
        fn new(notify_error: bool) -> Arc<Self> {
            Arc::new(Self {
                notify_error: Mutex::new(notify_error),
                fail_global: AtomicBool::new(false),
                rooms: Mutex::new(HashMap::new()),
                fail_rooms: AtomicBool::new(false),
            })
        }

        fn set_notify_error(&self, value: bool) {
            *self.notify_error.lock().unwrap() = value;
        }

        fn set_room(&self, room_id: &str, notify_error: Option<bool>) {
            self.rooms
                .lock()
                .unwrap()
                .insert(room_id.to_string(), notify_error);
        }
    }

    impl PreferenceStore for MockStore {
        fn notify_error(&self) -> Result<bool, ()> {
            if self.fail_global.load(Ordering::SeqCst) {
                Err(())
            } else {
                Ok(*self.notify_error.lock().unwrap())
            }
        }

        fn room_allows_error(&self, room_id: &str) -> Result<bool, ()> {
            if self.fail_rooms.load(Ordering::SeqCst) {
                Err(())
            } else {
                Ok(self
                    .rooms
                    .lock()
                    .unwrap()
                    .get(room_id)
                    .cloned()
                    .flatten()
                    .unwrap_or(true))
            }
        }
    }

    fn config(enabled: bool, url: &str, platforms: &[&str]) -> ProxyConfig {
        ProxyConfig {
            enabled,
            url: url.to_string(),
            platforms: platforms.iter().map(|item| item.to_string()).collect(),
            ..ProxyConfig::default()
        }
    }

    fn test_hub(store: Arc<MockStore>) -> (Hub, Arc<AtomicUsize>) {
        let signals = Arc::new(AtomicUsize::new(0));
        let counter = signals.clone();
        let emit: EmitFn = Arc::new(move |notice: &AppNotice| {
            assert_eq!(notice.kind, "proxy_unavailable");
            assert!(notice.platforms.is_none(), "提示事件不能直接携带摘要");
            assert!(notice.incident_id.is_some());
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let mut hub = Hub::with_parts(Some(store), Some(emit));
        hub.configure_at(
            0,
            &config(
                true,
                "http://127.0.0.1:7890",
                &["bilibili", "douyu", "huya", "douyin"],
            ),
        );
        (hub, signals)
    }

    #[test]
    fn summary_is_due_after_three_seconds_without_five_minute_wait() {
        let store = MockStore::new(true);
        let (mut hub, signals) = test_hub(store);

        hub.blocked_at(1_000, "douyu", Purpose::Room, &[]);
        hub.blocked_at(1_200, "douyu", Purpose::Follow, &[]);
        hub.blocked_at(1_500, "douyin", Purpose::Media, &[]);
        hub.waiting_at("douyin", "r1", "s1", true);
        hub.waiting_at("douyin", "r1", "s1", true);
        hub.waiting_at("douyu", "r9", "s1", true);
        hub.waiting_at("douyin", "r2", "s2", true);
        hub.waiting_at("huya", "r3", "s3", true);
        // 没有受阻成员的平台不计入等待录制数。
        hub.waiting_at("bilibili", "r4", "s4", true);

        hub.tick_at(3_999);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(3_999).is_none());

        // 晚到成员不顺延固定窗口：到期仍是 1000 + 3000。
        hub.blocked_at(3_200, "huya", Purpose::Account, &[]);
        hub.tick_at(4_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        hub.tick_at(4_500);
        assert_eq!(signals.load(Ordering::SeqCst), 1);

        let notice = hub.claim_at(4_000).expect("3 秒到期即可领取");
        assert_eq!(notice.kind, "proxy_unavailable");
        assert_eq!(notice.incident_id.as_deref(), Some("proxy-1000-0"));
        assert_eq!(
            notice.platforms,
            Some(vec![
                "douyu".to_string(),
                "douyin".to_string(),
                "huya".to_string()
            ])
        );
        assert_eq!(
            notice.purposes,
            Some(vec![
                "room".to_string(),
                "follow".to_string(),
                "media".to_string(),
                "account".to_string()
            ])
        );
        // 唯一等待会话：bilibili 没有受阻成员、s1 重复都只算一次；s1/s2/s3 共 3 路。
        assert_eq!(notice.waiting_count, Some(3));
        assert_eq!(notice.code.as_deref(), Some("proxy_unavailable"));
        assert!(hub.claim_at(4_000).is_none(), "同一摘要只能领取一次");

        // 已发送后晚到成员只更新详情，不发新提示也不再次领取。
        hub.blocked_at(4_100, "bilibili", Purpose::Account, &[]);
        hub.tick_at(4_200);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(5_000).is_none());
    }

    #[test]
    fn resolving_before_due_cancels_unsent_summary() {
        let (mut hub, signals) = test_hub(MockStore::new(true));
        hub.blocked_at(1_000, "douyu", Purpose::Room, &[]);
        hub.tick_at(2_000);
        hub.resolved_at(2_500, "douyu", Purpose::Room);
        hub.tick_at(5_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(5_000).is_none());
        assert!(hub.incident.is_none());

        hub.blocked_at(6_000, "douyu", Purpose::Room, &[]);
        hub.tick_at(9_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(9_000).unwrap();
        assert_eq!(notice.incident_id.as_deref(), Some("proxy-6000-1"));
    }

    #[test]
    fn silent_rooms_are_excluded_and_do_not_consume_notice() {
        let store = MockStore::new(true);
        store.set_room("quiet", Some(false));
        store.set_room("loud", Some(true));
        store.set_room("default", None);
        let (mut hub, signals) = test_hub(store.clone());

        // 仅静默项的首次阻断不建立汇总，也不消耗提醒机会。
        hub.blocked_at(1_000, "douyu", Purpose::Room, &["quiet".to_string()]);
        hub.waiting_at("douyu", "quiet", "s-quiet", true);
        hub.tick_at(5_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.incident.is_none());
        assert!(hub.claim_at(6_000).is_none());

        // 批量请求保留非静默房间归属；静默房间及其等待数不入摘要。
        hub.blocked_at(
            10_000,
            "douyu",
            Purpose::Room,
            &[
                "quiet".to_string(),
                "loud".to_string(),
                "loud".to_string(),
                "default".to_string(),
            ],
        );
        hub.waiting_at("douyu", "loud", "s-loud", true);
        hub.waiting_at("douyu", "quiet", "s-quiet", true);
        hub.waiting_at("douyu", "default", "s-default", true);
        hub.tick_at(13_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(13_000).unwrap();
        assert_eq!(notice.platforms, Some(vec!["douyu".to_string()]));
        assert_eq!(notice.waiting_count, Some(2));

        // 单房偏好读取失败按静默处理，不冒险打扰被关闭通知的房间。
        let store = MockStore::new(true);
        store.fail_rooms.store(true, Ordering::SeqCst);
        let (mut hub, signals) = test_hub(store);
        hub.blocked_at(0, "douyin", Purpose::Media, &["r1".to_string()]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(3_000).is_none());
    }

    #[test]
    fn single_image_failure_never_joins_and_only_whole_image_service_notifies() {
        let (mut hub, signals) = test_hub(MockStore::new(true));

        // 单张图片双路失败（无论是否带房间归属）都不进入汇总，也不建立事件。
        hub.blocked_at(0, "douyu", Purpose::Image, &[]);
        hub.blocked_at(0, "douyu", Purpose::Image, &["r1".to_string()]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.incident.is_none());
        assert!(hub.members.is_empty());
        assert!(hub.claim_at(4_000).is_none());

        // 只有完整图片服务经验证双路不可用后才登记；重复上报不重复建成员。
        hub.image_service_blocked_at(5_000, "douyu");
        hub.image_service_blocked_at(5_500, "douyu");
        assert_eq!(hub.members.len(), 1);
        hub.tick_at(7_999);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        hub.tick_at(8_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);

        // 单张图片恢复不能解除完整图片服务成员。
        hub.resolved_at(8_100, "douyu", Purpose::Image);
        assert_eq!(hub.members.len(), 1);
        let notice = hub.claim_at(8_000).expect("完整图片服务汇总应可领取");
        assert_eq!(notice.platforms, Some(vec!["douyu".to_string()]));
        assert_eq!(notice.purposes, Some(vec!["image".to_string()]));
        assert_eq!(notice.waiting_count, Some(0));

        // 已提示后重复的单图失败或完整服务事件都不再产生新通知。
        hub.blocked_at(8_600, "douyu", Purpose::Image, &[]);
        hub.image_service_blocked_at(8_700, "douyu");
        hub.tick_at(8_800);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(9_000).is_none());

        // 完整图片服务恢复才移除成员，并进入 60 秒稳定期。
        hub.image_service_resolved_at(10_000, "douyu");
        assert!(hub.eligible_members().is_empty());
        assert!(hub.incident.is_some());
        hub.tick_at(69_999);
        assert!(hub.incident.is_some());
        hub.tick_at(70_000);
        assert!(hub.incident.is_none());
    }

    #[test]
    fn silent_room_first_does_not_block_loud_room_same_purpose_or_clear_it() {
        let store = MockStore::new(true);
        store.set_room("quiet", Some(false));
        store.set_room("loud", Some(true));
        let (mut hub, signals) = test_hub(store);

        // 静默房间先失败：过滤后不保留成员，不建立汇总，也不开始 3 秒窗口。
        hub.blocked_at(0, "douyu", Purpose::Room, &["quiet".to_string()]);
        hub.waiting_at("douyu", "quiet", "s-quiet", true);
        hub.tick_at(5_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.incident.is_none());
        assert!(hub.members.is_empty());
        assert!(hub.eligible_members().is_empty());

        // 同用途非静默房间稍后受阻：必须能正常入组，窗口从此时起算。
        hub.blocked_at(6_000, "douyu", Purpose::Room, &["loud".to_string()]);
        hub.waiting_at("douyu", "loud", "s-loud", true);
        assert_eq!(hub.eligible_members().len(), 1);
        hub.tick_at(8_999);
        assert_eq!(signals.load(Ordering::SeqCst), 0);

        // 静默房间先恢复（带房间归属）不能清掉同用途非静默房间。
        hub.resolved_in_rooms_at(8_999, "douyu", Purpose::Room, &["quiet".to_string()]);
        assert_eq!(hub.eligible_members().len(), 1);
        assert!(hub
            .members
            .iter()
            .all(|member| member.room_id.as_deref() != Some("quiet")));
        hub.tick_at(9_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(9_000).expect("非静默房间仍受阻");
        assert_eq!(notice.platforms, Some(vec!["douyu".to_string()]));
        assert_eq!(notice.purposes, Some(vec!["room".to_string()]));
        assert_eq!(notice.waiting_count, Some(1), "静默房间等待数不计入");

        // 非静默房间恢复后才进入稳定期；期间不重复通知。
        hub.resolved_in_rooms_at(10_000, "douyu", Purpose::Room, &["loud".to_string()]);
        assert!(hub.eligible_members().is_empty());
        hub.tick_at(69_999);
        assert!(hub.incident.is_some());
        hub.tick_at(70_000);
        assert!(hub.incident.is_none());
        assert_eq!(signals.load(Ordering::SeqCst), 1);

        // 无房间作用域的 resolved 表示整个平台用途恢复，清理全部房间成员。
        hub.blocked_at(80_000, "douyu", Purpose::Room, &["quiet".to_string()]);
        hub.blocked_at(80_000, "douyu", Purpose::Room, &["loud".to_string()]);
        assert_eq!(hub.eligible_members().len(), 1);
        hub.resolved_at(81_000, "douyu", Purpose::Room);
        assert!(hub.members.is_empty());
        assert!(hub.incident.is_none());
    }

    #[test]
    fn unsilencing_silent_only_room_does_not_replay_old_event() {
        let store = MockStore::new(true);
        store.set_room("quiet", Some(false));
        let (mut hub, signals) = test_hub(store.clone());

        hub.blocked_at(0, "douyu", Purpose::Room, &["quiet".to_string()]);
        hub.waiting_at("douyu", "quiet", "s-quiet", true);
        assert!(hub.members.is_empty());
        assert!(hub.incident.is_none());

        // 解除静默后的配置发布、定时推进和领取都不能把旧阻断补发成通知。
        store.set_room("quiet", Some(true));
        hub.configure_at(
            1_000,
            &config(
                true,
                "http://127.0.0.1:7890",
                &["bilibili", "douyu", "huya", "douyin"],
            ),
        );
        hub.tick_at(3_000);
        hub.tick_at(5_000);
        assert!(hub.incident.is_none());
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(10_000).is_none());
        assert!(hub.incident.is_none());

        // 解除静默之后再次发生的阻断属于新事件，可以正常入组并提示一次。
        hub.blocked_at(20_000, "douyu", Purpose::Room, &["quiet".to_string()]);
        hub.tick_at(23_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(23_000).expect("解除静默后的新阻断应提示");
        assert_eq!(notice.platforms, Some(vec!["douyu".to_string()]));
        assert_eq!(notice.purposes, Some(vec!["room".to_string()]));
        assert_eq!(notice.waiting_count, Some(1));
    }

    #[test]
    fn account_business_inside_room_scope_uses_global_preference() {
        let store = MockStore::new(true);
        store.set_room("quiet", Some(false));
        let (mut hub, signals) = test_hub(store);
        hub.blocked_at(0, "douyu", Purpose::Account, &["quiet".to_string()]);
        let eligible = hub.eligible_members();
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].room_id, None, "账号业务不按单房静默");
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(3_000).unwrap();
        assert_eq!(notice.purposes, Some(vec!["account".to_string()]));
    }

    #[test]
    fn member_changes_prune_only_matching_entries() {
        let store = MockStore::new(true);
        let (mut hub, signals) = test_hub(store);
        hub.blocked_at(0, "douyu", Purpose::Room, &["r1".to_string()]);
        hub.blocked_at(0, "douyin", Purpose::Media, &["r2".to_string()]);
        hub.waiting_at("douyin", "r2", "s2", true);

        // 相同配置再次发布（例如保存无关设置）不重置周期或到期时间。
        hub.configure_at(
            1_000,
            &config(true, "http://127.0.0.1:7890", &["douyin", "douyu"]),
        );
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let first = hub.claim_at(3_000).unwrap();
        assert_eq!(
            first.platforms,
            Some(vec!["douyu".to_string(), "douyin".to_string()])
        );
        assert_eq!(first.waiting_count, Some(1));

        // 移除房间只清掉该房成员与等待会话，平台其他成员仍保留。
        hub.remove_room_at(3_500, "r2");
        hub.blocked_at(4_000, "douyu", Purpose::Account, &[]);
        assert!(hub.claim_at(7_000).is_none());
        assert_eq!(signals.load(Ordering::SeqCst), 1);

        // 已消费周期内取消勾选再恢复，不重复触发同一故障通知。
        hub.configure_at(4_100, &config(true, "http://127.0.0.1:7890", &["douyin"]));
        hub.configure_at(4_200, &config(true, "http://127.0.0.1:7890", &["douyu"]));
        hub.blocked_at(4_300, "douyu", Purpose::Follow, &[]);
        hub.tick_at(8_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(8_000).is_none());

        // 全部解除并稳定 60 秒后才结束周期（从最后一次解除的 8000 起算）。
        hub.resolved_at(8_000, "douyu", Purpose::Room);
        hub.resolved_at(8_000, "douyu", Purpose::Account);
        hub.resolved_at(8_000, "douyu", Purpose::Follow);
        hub.tick_at(67_999);
        assert!(hub.incident.is_some());
        hub.tick_at(68_000);
        assert!(hub.incident.is_none());

        // 新周期使用新事件 ID，等待数为 0 时仍可提醒。
        hub.blocked_at(70_000, "douyu", Purpose::Follow, &[]);
        hub.tick_at(73_000);
        assert_eq!(signals.load(Ordering::SeqCst), 2);
        let second = hub.claim_at(73_000).unwrap();
        assert_ne!(first.incident_id, second.incident_id);
        assert_eq!(second.platforms, Some(vec!["douyu".to_string()]));
        assert_eq!(second.waiting_count, Some(0));
    }

    #[test]
    fn unchecking_platform_removes_only_its_members() {
        let (mut hub, signals) = test_hub(MockStore::new(true));
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.blocked_at(0, "douyin", Purpose::Room, &[]);
        hub.configure_at(1_000, &config(true, "http://127.0.0.1:7890", &["douyin"]));
        hub.tick_at(3_000);
        let notice = hub.claim_at(3_000).unwrap();
        assert_eq!(notice.platforms, Some(vec!["douyin".to_string()]));
        assert_eq!(signals.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn recovery_jitter_within_stable_window_reuses_incident_without_new_notice() {
        let (mut hub, signals) = test_hub(MockStore::new(true));
        hub.blocked_at(0, "douyin", Purpose::Media, &[]);
        hub.tick_at(3_000);
        let first = hub.claim_at(3_000).unwrap();

        // 恢复 45 秒后（不足 60 秒稳定期）再次失败：沿用原事件 ID，不再提示。
        hub.resolved_at(5_000, "douyin", Purpose::Media);
        hub.blocked_at(50_000, "douyin", Purpose::Media, &[]);
        hub.tick_at(53_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(53_000).is_none());

        // 59 秒处抖动仍算同一轮；满 60 秒才结束周期。
        hub.resolved_at(60_000, "douyin", Purpose::Media);
        hub.blocked_at(119_000, "douyin", Purpose::Media, &[]);
        hub.tick_at(122_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(122_000).is_none());

        hub.resolved_at(130_000, "douyin", Purpose::Media);
        hub.tick_at(189_999);
        assert!(hub.incident.is_some());
        hub.tick_at(190_000);
        assert!(hub.incident.is_none());

        hub.blocked_at(200_000, "douyin", Purpose::Media, &[]);
        hub.tick_at(203_000);
        assert_eq!(signals.load(Ordering::SeqCst), 2);
        let second = hub.claim_at(203_000).unwrap();
        assert_ne!(first.incident_id, second.incident_id);
    }

    #[test]
    fn closing_or_changing_endpoint_cancels_pending_and_resets_cycle() {
        let (mut hub, signals) = test_hub(MockStore::new(true));
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.tick_at(1_000);

        hub.configure_at(1_500, &config(true, "http://127.0.0.1:7891", &["douyu"]));
        hub.tick_at(5_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(5_000).is_none());

        hub.blocked_at(6_000, "douyu", Purpose::Room, &[]);
        hub.tick_at(9_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let first = hub.claim_at(9_000).unwrap();

        hub.configure_at(9_500, &config(false, "http://127.0.0.1:7891", &["douyu"]));
        assert!(hub.incident.is_none());
        hub.configure_at(10_000, &config(true, "http://127.0.0.1:7891", &["douyu"]));
        hub.blocked_at(10_000, "douyu", Purpose::Room, &[]);
        hub.tick_at(13_000);
        assert_eq!(signals.load(Ordering::SeqCst), 2);
        let second = hub.claim_at(13_000).unwrap();
        assert_ne!(first.incident_id, second.incident_id);

        // 关闭状态下不再接收阻断成员。
        hub.configure_at(14_000, &config(false, "http://127.0.0.1:7891", &["douyu"]));
        hub.blocked_at(15_000, "douyu", Purpose::Room, &[]);
        assert!(hub.members.is_empty());
    }

    #[test]
    fn disabled_global_preference_consumes_without_sending_and_reenable_does_not_replay() {
        let store = MockStore::new(false);
        let (mut hub, signals) = test_hub(store.clone());
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.incident.as_ref().unwrap().handled);
        assert!(hub.claim_at(4_000).is_none());

        store.set_notify_error(true);
        hub.tick_at(5_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(5_000).is_none());

        hub.resolved_at(6_000, "douyu", Purpose::Room);
        hub.tick_at(66_000);
        assert!(hub.incident.is_none());

        hub.blocked_at(70_000, "douyu", Purpose::Room, &[]);
        hub.tick_at(73_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.claim_at(73_000).is_some());
    }

    #[test]
    fn preference_must_be_ready_before_claim_or_suppression() {
        let store = MockStore::new(true);
        store.fail_global.store(true, Ordering::SeqCst);
        let (mut hub, signals) = test_hub(store.clone());
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(hub.claim_at(3_000).is_none());
        let incident = hub.incident.as_ref().expect("偏好未就绪不能消耗摘要");
        assert!(!incident.handled);

        store.fail_global.store(false, Ordering::SeqCst);
        hub.tick_at(4_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        let notice = hub.claim_at(4_000).unwrap();
        assert_eq!(notice.platforms, Some(vec!["douyu".to_string()]));
    }

    #[test]
    fn claim_during_preference_outage_resignals_same_incident_after_recovery() {
        let store = MockStore::new(true);
        let (mut hub, signals) = test_hub(store.clone());
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        assert!(hub.incident.as_ref().unwrap().signaled);

        // 提示已发出后偏好暂时读失败：领取保持未处理并撤销已发标记，恢复后重发信号。
        store.fail_global.store(true, Ordering::SeqCst);
        assert!(hub.claim_at(3_500).is_none());
        let incident = hub.incident.as_ref().unwrap();
        assert!(!incident.handled, "读偏好失败不能消耗摘要");
        assert!(!incident.signaled, "需要重发待领提示");
        hub.tick_at(4_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1, "偏好未恢复时不重发");

        store.fail_global.store(false, Ordering::SeqCst);
        hub.tick_at(4_500);
        assert_eq!(signals.load(Ordering::SeqCst), 2);
        assert!(hub.claim_at(4_500).is_some(), "恢复后重发的信号可领取");
        assert!(hub.claim_at(4_500).is_none(), "同一摘要仍只交付一次");
    }

    #[test]
    fn concurrent_claim_returns_summary_exactly_once_and_recomputes_waiting() {
        let (mut hub, signals) = test_hub(MockStore::new(true));
        hub.blocked_at(0, "douyu", Purpose::Room, &[]);
        hub.tick_at(3_000);
        assert_eq!(signals.load(Ordering::SeqCst), 1);
        // 汇总到期后、领取前新增等待会话，领取时必须按现场重算。
        hub.waiting_at("douyu", "r1", "s1", true);

        let hub = Arc::new(Mutex::new(hub));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let hub = hub.clone();
            handles.push(std::thread::spawn(move || {
                hub.lock().unwrap().claim_at(3_500)
            }));
        }
        let results: Vec<Option<AppNotice>> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|item| item.is_some()).count(), 1);
        let notice = results.into_iter().flatten().next().unwrap();
        assert_eq!(notice.incident_id.as_deref(), Some("proxy-0-0"));
        assert_eq!(notice.waiting_count, Some(1));
    }

    #[tokio::test]
    async fn with_rooms_scopes_task_local_rooms_and_does_not_leak() {
        let captured = with_rooms(vec!["room-a".to_string(), "room-b".to_string()], async {
            CURRENT_ROOMS
                .try_with(|rooms| rooms.clone())
                .unwrap_or_default()
        })
        .await;
        assert_eq!(captured, vec!["room-a".to_string(), "room-b".to_string()]);
        assert!(CURRENT_ROOMS.try_with(|rooms| rooms.clone()).is_err());
    }

    #[tokio::test]
    async fn blocked_uses_task_scoped_room_preferences() {
        let store = MockStore::new(true);
        store.set_room("quiet", Some(false));
        let (hub, _signals) = test_hub(store);
        let hub = Arc::new(Mutex::new(hub));

        let quiet_hub = hub.clone();
        with_rooms(vec!["quiet".to_string()], async move {
            let rooms = current_rooms();
            quiet_hub
                .lock()
                .unwrap()
                .blocked_at(1_000, "douyu", Purpose::Room, &rooms);
        })
        .await;
        {
            let hub = hub.lock().unwrap();
            assert!(hub.members.is_empty(), "静默房间不应保留成员");
            assert!(
                hub.eligible_members().is_empty(),
                "静默房间不应成为合格成员"
            );
            assert!(hub.incident.is_none(), "仅有静默房间时不应建立汇总");
        }

        let loud_hub = hub.clone();
        with_rooms(vec!["loud".to_string()], async move {
            let rooms = current_rooms();
            loud_hub
                .lock()
                .unwrap()
                .blocked_at(1_000, "douyu", Purpose::Room, &rooms);
        })
        .await;
        {
            let hub = hub.lock().unwrap();
            let eligible = hub.eligible_members();
            assert_eq!(eligible.len(), 1);
            assert_eq!(eligible[0].room_id.as_deref(), Some("loud"));
            assert!(hub.incident.is_some());
        }
        // 作用域外没有房间归属，blocked 会按平台全局成员处理。
        assert!(current_rooms().is_empty());
    }
}
