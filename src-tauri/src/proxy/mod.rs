//! 分平台代理：统一选路、故障归因、复核与运行快照。
//!
//! 本模块提供统一选路入口；健康状态与持久化记录格式放在 `health` 子模块。
//! 路由只依据显式传入的平台、用途与目标，不从 URL 猜测业务平台。

pub mod config;
pub(crate) mod fake_ip;
mod health;
pub mod media;
pub mod notice;
mod probe;
mod tunnel;
pub mod websocket;

pub use tunnel::{tunnel, TunnelIo};

use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{watch, Notify, Semaphore};

use crate::db::Db;
use config::ProxyConfig;
use health::{BlockSource, Health};

/// 业务用途：同一平台的不同用途分别记录临时故障与验证结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Account,
    Follow,
    Room,
    Stream,
    Media,
    Danmaku,
    Image,
}

impl Purpose {
    pub(crate) const ALL: [Purpose; 7] = [
        Purpose::Account,
        Purpose::Follow,
        Purpose::Room,
        Purpose::Stream,
        Purpose::Media,
        Purpose::Danmaku,
        Purpose::Image,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::Account => "account",
            Purpose::Follow => "follow",
            Purpose::Room => "room",
            Purpose::Stream => "stream",
            Purpose::Media => "media",
            Purpose::Danmaku => "danmaku",
            Purpose::Image => "image",
        }
    }
}

impl std::fmt::Display for Purpose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 规范化后的业务目标：主机、端口以及是否需要 CONNECT 隧道（HTTPS/WSS）。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tunnel: bool,
}

impl Target {
    /// 从已解析 URL 提取目标；只接受 HTTP(S) 与 WS(S)，端口取显式值或协议默认值。
    pub fn from_url(url: &url::Url) -> Option<Self> {
        let tunnel = match url.scheme() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return None,
        };
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = url.port_or_known_default()?;
        Some(Self { host, port, tunnel })
    }

    /// 稳定、无 URL 路径/查询/凭据的目标键；用于限制记录与快照目标标识。
    pub fn id(&self) -> String {
        format!(
            "{}:{}:{}",
            self.host,
            self.port,
            if self.tunnel { "tunnel" } else { "plain" }
        )
    }
}

/// 传输层失败分类；`Config` 携带稳定原因（如 `proxy_auth`、`proxy_cert`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    TemporaryEndpoint,
    TemporaryTarget,
    Config(&'static str),
    Restricted,
    Other,
}

/// 路由层拒绝/阻断；只暴露稳定错误码，不携带地址或原始响应。
#[derive(Clone, Debug, thiserror::Error)]
#[error("{code}")]
pub struct Blocked {
    pub code: String,
}

impl Blocked {
    pub fn stale() -> Self {
        Self {
            code: "proxy_stale".into(),
        }
    }

    /// 配置错误与目标策略拒绝属于需要修复的范围，重试前必须等待修复/复验。
    pub fn is_repair(&self) -> bool {
        matches!(self.code.as_str(), "proxy_config" | "proxy_restricted")
    }

    pub(crate) fn code(code: &str) -> Self {
        Self { code: code.into() }
    }

    pub(crate) fn config() -> Self {
        Self::code("proxy_config")
    }

    pub(crate) fn restricted() -> Self {
        Self::code("proxy_restricted")
    }

    pub(crate) fn unavailable() -> Self {
        Self::code("proxy_unavailable")
    }

    pub(crate) fn unknown() -> Self {
        Self::code("proxy_unknown")
    }
}

/// 一次业务操作取得的实际出口快照。
///
/// `endpoint` 是选中代理时的规范上游地址（临时直连也保留原端点身份）；普通直连为 None。
/// `direct=true` 表示本次实际直连，不再连接该端点。Debug 永不打印端点地址。
#[derive(Clone)]
pub struct Route {
    pub platform: String,
    pub purpose: Purpose,
    pub endpoint: Option<String>,
    pub direct: bool,
    pub revision: u64,
    /// 取路时显式绑定/失败记录的目标键；未指定目标的路由不绑定，供 broker 过滤候选。
    pub(crate) target_id: Option<String>,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("platform", &self.platform)
            .field("purpose", &self.purpose)
            .field("has_endpoint", &self.endpoint.is_some())
            .field("direct", &self.direct)
            .field("revision", &self.revision)
            .field("has_target", &self.target_id.is_some())
            .finish()
    }
}

impl Route {
    pub(crate) fn new(
        platform: &str,
        purpose: Purpose,
        endpoint: Option<String>,
        direct: bool,
        revision: u64,
        target_id: Option<String>,
    ) -> Self {
        Self {
            platform: platform.to_string(),
            purpose,
            endpoint,
            direct,
            revision,
            target_id,
        }
    }
}

/// 管理器的进程内单例；未初始化时返回默认无代理实例，测试可独立 `new`。
static GLOBAL: OnceLock<Mutex<Option<Arc<ProxyManager>>>> = OnceLock::new();

fn global_slot() -> &'static Mutex<Option<Arc<ProxyManager>>> {
    GLOBAL.get_or_init(|| Mutex::new(None))
}

/// 初始化全局实例并接入通知；后台仅启动轻量复核调度。
pub fn init(app: tauri::AppHandle, db: Arc<Db>, config: ProxyConfig) -> Arc<ProxyManager> {
    notice::init(app.clone(), db.clone());
    let source = block_source(&db, &config);
    let manager = ProxyManager::build(Some(db), config, Some(app), source);
    notice::configure(&manager.notice_config());
    {
        let slot = global_slot();
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some(manager.clone());
    }
    manager.wake.notify_one();
    manager
}

/// 无后台/无数据库时的默认无代理实例；与 `init` 共享同一静态入口。
pub fn manager() -> Arc<ProxyManager> {
    let slot = global_slot();
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(manager) = guard.as_ref() {
        return manager.clone();
    }
    let manager = ProxyManager::new(None, ProxyConfig::default());
    *guard = Some(manager.clone());
    manager
}

/// 读取暂停记录原始值；读取失败必须显式保留，不能当作没有记录。
fn block_source(db: &Db, config: &ProxyConfig) -> BlockSource {
    let valid = config.enabled && config.error.is_none() && !config.url.is_empty();
    if !valid {
        return BlockSource::Absent;
    }
    match db.proxy_blocks() {
        Ok(Some(raw)) => BlockSource::Raw(raw),
        Ok(None) => BlockSource::Absent,
        Err(_) => BlockSource::ReadFailed,
    }
}

/// 代理运行时管理器。外部只通过方法交互，所有可变健康在同一把锁内串行。
pub struct ProxyManager {
    health: Mutex<Health>,
    db: Option<Arc<Db>>,
    self_weak: Weak<ProxyManager>,
    app: Option<tauri::AppHandle>,
    watch_tx: watch::Sender<u64>,
    wake: Arc<Notify>,
    probe_sem: Arc<Semaphore>,
    recheck_lock: AsyncMutex<()>,
    scheduler_started: std::sync::atomic::AtomicBool,
    probe_token: std::sync::atomic::AtomicU64,
}

impl Drop for ProxyManager {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

impl ProxyManager {
    /// 独立实例：可注入内存/临时数据库，不依赖 Tauri 后台或全局单例。
    pub fn new(db: Option<Arc<Db>>, config: ProxyConfig) -> Arc<Self> {
        let source = match &db {
            Some(db) => block_source(db, &config),
            None => BlockSource::Absent,
        };
        Self::build(db, config, None, source)
    }

    fn build(
        db: Option<Arc<Db>>,
        config: ProxyConfig,
        app: Option<tauri::AppHandle>,
        source: BlockSource,
    ) -> Arc<Self> {
        let health = Health::new(config, source);
        let (watch_tx, _) = watch::channel(health.revision);
        let manager = Arc::new_cyclic(|weak| Self {
            health: Mutex::new(health),
            db,
            self_weak: weak.clone(),
            app,
            watch_tx,
            wake: Arc::new(Notify::new()),
            probe_sem: Arc::new(Semaphore::new(4)),
            recheck_lock: AsyncMutex::new(()),
            scheduler_started: std::sync::atomic::AtomicBool::new(false),
            probe_token: std::sync::atomic::AtomicU64::new(1),
        });
        manager.ensure_scheduler();
        manager
    }

    pub(crate) fn lock_health(&self) -> std::sync::MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn notice_config(&self) -> ProxyConfig {
        self.lock_health().config.clone()
    }

    fn ensure_scheduler(&self) {
        if self
            .scheduler_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .scheduler_started
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            // 调度任务只持有 Weak，不阻止独立测试实例释放。
            if let Some(strong) = self.self_weak.upgrade() {
                handle.spawn(run_scheduler(Arc::downgrade(&strong)));
            } else {
                self.scheduler_started
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
    }

    fn advance_revision_locked(&self, health: &mut Health) {
        health.revision = health.revision.saturating_add(1);
        let _ = self.watch_tx.send(health.revision);
    }

    fn emit_changed(&self, revision: u64) {
        if let Some(app) = &self.app {
            use tauri::Emitter;
            let _ = app.emit("proxy://changed", revision);
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.watch_tx.subscribe()
    }

    pub fn claim_notice(&self) -> Option<omnirec_ipc::AppNotice> {
        notice::claim()
    }

    // ---- 只读快照 ----

    pub fn runtime(&self) -> omnirec_ipc::ProxyRuntime {
        let health = self.lock_health();
        let config = &health.config;
        let mut keys: Vec<(String, Purpose)> = Vec::new();
        let keys_have_error = config.enabled
            && (config.error.is_some()
                || health.record_error.is_some()
                || health.endpoint_error_active().is_some());
        for (platform, purpose) in health.scopes.keys() {
            keys.push((platform.clone(), *purpose));
        }
        for block in &health.target_blocks {
            if health.selected(&block.platform) && !keys_have_error {
                for purpose in &block.purposes {
                    keys.push((block.platform.clone(), *purpose));
                }
            }
        }
        if keys_have_error {
            let endpoint_error = health.endpoint_error_active().is_some();
            for platform in &config.platforms {
                if endpoint_error || health.config_error_for(platform) {
                    for purpose in Purpose::ALL {
                        keys.push((platform.clone(), purpose));
                    }
                }
            }
        }
        keys.sort();
        keys.dedup();
        let mut entries = Vec::new();
        for (platform, purpose) in keys {
            if let Some(entry) = self.build_entry(&health, &platform, purpose) {
                entries.push(entry);
            }
        }
        // 同一用途存在多个受限目标时，补全未在主运行项中列出的目标（不重复连接数）。
        if !keys_have_error {
            for block in &health.target_blocks {
                if !health.selected(&block.platform) {
                    continue;
                }
                for purpose in &block.purposes {
                    let listed = entries.iter().any(|e| {
                        e.platform == block.platform
                            && e.purpose == purpose.as_str()
                            && e.state == "restricted"
                            && e.target_id.as_deref() == Some(block.id.as_str())
                    });
                    if !listed {
                        entries.push(omnirec_ipc::ProxyEntry {
                            platform: block.platform.clone(),
                            purpose: purpose.as_str().into(),
                            state: "restricted".into(),
                            code: Some("proxy_restricted".into()),
                            target_id: Some(block.id.clone()),
                            host: Some(block.target.host.clone()),
                            port: Some(block.target.port),
                            next_check_ms: None,
                            checked_at_ms: Some(block.checked_at_ms),
                            active_proxy: 0,
                            active_direct: 0,
                            active_old: 0,
                        });
                    }
                }
            }
        }
        // 每个平台公开目标的手动重检结果使用独立的 purpose=probe 条目，不冒充业务用途已验证。
        if config.enabled && config.error.is_none() {
            for (platform, record) in &health.probe_entries {
                if record.endpoint != config.url
                    || record.config_rev != health.config_rev
                    || !config.platforms.iter().any(|p| p == platform)
                {
                    continue;
                }
                let (state, code) = match &record.outcome {
                    health::ProbeOutcome::Ok => ("proxy", None),
                    health::ProbeOutcome::Unknown => ("unknown", Some("proxy_unknown".to_string())),
                    health::ProbeOutcome::Config(cause) => {
                        ("config_error", Some(health::sanitize_cause(cause)))
                    }
                };
                entries.push(omnirec_ipc::ProxyEntry {
                    platform: platform.clone(),
                    purpose: "probe".into(),
                    state: state.into(),
                    code,
                    target_id: None,
                    host: None,
                    port: None,
                    next_check_ms: None,
                    checked_at_ms: Some(record.checked_at_ms),
                    active_proxy: 0,
                    active_direct: 0,
                    active_old: 0,
                });
            }
        }
        entries.retain(|entry| entry.platform != "soop" || entry.purpose != "danmaku");
        entries.sort_by_key(|e| {
            let platform_rank = config
                .platforms
                .iter()
                .position(|p| p == &e.platform)
                .unwrap_or(usize::MAX);
            let purpose_rank = Purpose::ALL
                .iter()
                .position(|p| p.as_str() == e.purpose)
                .unwrap_or(usize::MAX);
            (platform_rank, e.platform.clone(), purpose_rank)
        });
        omnirec_ipc::ProxyRuntime {
            revision: u32::try_from(health.revision).unwrap_or(u32::MAX),
            config_revision: u32::try_from(health.config_rev).unwrap_or(u32::MAX),
            enabled: config.enabled,
            platforms: config.platforms.clone(),
            error: health.runtime_error(),
            entries,
        }
    }

    fn lease_counts(health: &Health, platform: &str, purpose: Purpose) -> (u32, u32, u32) {
        let mut proxy = 0u32;
        let mut direct = 0u32;
        let mut old = 0u32;
        for lease in health.leases.values() {
            if lease.platform != platform || lease.purpose != purpose {
                continue;
            }
            let current = health.route_current(
                platform,
                purpose,
                lease.target_id.as_deref(),
                lease.endpoint.as_deref(),
                lease.direct,
                lease.revision,
            );
            if !current {
                old = old.saturating_add(1);
            } else if lease.direct {
                direct = direct.saturating_add(1);
            } else {
                proxy = proxy.saturating_add(1);
            }
        }
        (proxy, direct, old)
    }

    fn build_entry(
        &self,
        health: &Health,
        platform: &str,
        purpose: Purpose,
    ) -> Option<omnirec_ipc::ProxyEntry> {
        let (active_proxy, active_direct, active_old) =
            Self::lease_counts(health, platform, purpose);
        let selected = health.selected(platform);
        let config_error = health.config_error_for(platform)
            || (selected && health.endpoint_error_active().is_some());
        let scope = health.scope(platform, purpose);
        if config_error {
            let endpoint_error = health.endpoint_error_active();
            let checked = endpoint_error.map(|e| e.checked_at_ms);
            // 运行快照给出细分修复原因（如 proxy_auth / proxy_tls），Blocked.code 仍保持 proxy_config。
            let code = endpoint_error
                .map(|e| health::sanitize_cause(&e.cause))
                .unwrap_or_else(|| "proxy_config".into());
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: "config_error".into(),
                code: Some(code),
                target_id: None,
                host: None,
                port: None,
                next_check_ms: None,
                checked_at_ms: checked,
                active_proxy,
                active_direct,
                active_old,
            });
        }
        if !selected {
            // 未选/停用平台只保留仍有旧连接的展示项，其余不进入快照。
            if active_old == 0 {
                return None;
            }
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: "direct".into(),
                code: None,
                target_id: None,
                host: None,
                port: None,
                next_check_ms: None,
                checked_at_ms: scope.and_then(|s| s.checked_at_ms),
                active_proxy,
                active_direct,
                active_old,
            });
        }
        if let Some(block) = health.blocked_target_for(platform, purpose) {
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: "restricted".into(),
                code: Some("proxy_restricted".into()),
                target_id: Some(block.id.clone()),
                host: Some(block.target.host.clone()),
                port: Some(block.target.port),
                next_check_ms: None,
                checked_at_ms: Some(block.checked_at_ms),
                active_proxy,
                active_direct,
                active_old,
            });
        }
        // 目标限制记录可能没有对应 scope（重启恢复），按目标块直接展示。
        if let Some(block) = health
            .target_blocks
            .iter()
            .find(|b| b.platform == platform && b.purposes.contains(&purpose))
        {
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: "restricted".into(),
                code: Some("proxy_restricted".into()),
                target_id: Some(block.id.clone()),
                host: Some(block.target.host.clone()),
                port: Some(block.target.port),
                next_check_ms: None,
                checked_at_ms: Some(block.checked_at_ms),
                active_proxy,
                active_direct,
                active_old,
            });
        }
        let scope = scope?;
        if !scope.touched {
            return None;
        }
        if let Some(state) = scope.unavailable_target() {
            let target = &state.target;
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: "unavailable".into(),
                code: Some("proxy_unavailable".into()),
                target_id: Some(health::TargetBlock::make_id(platform, target)),
                host: Some(target.host.clone()),
                port: Some(target.port),
                next_check_ms: state.next_due_ms(),
                checked_at_ms: Some(state.checked_at_ms),
                active_proxy,
                active_direct,
                active_old,
            });
        }
        if let Some(endpoint_temp) = &health.endpoint_temp {
            let phase = scope
                .endpoint_phase
                .unwrap_or(health::TempPhase::TryingDirect);
            let state = match phase {
                health::TempPhase::TryingDirect => "trying_direct",
                health::TempPhase::TemporaryDirect => "temporary_direct",
            };
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: state.into(),
                code: None,
                target_id: None,
                host: None,
                port: None,
                next_check_ms: Some(endpoint_temp.next_check_ms),
                checked_at_ms: scope.checked_at_ms,
                active_proxy,
                active_direct,
                active_old,
            });
        }
        if let Some(state) = scope.temp_target() {
            let phase = state.phase.unwrap_or(health::TempPhase::TryingDirect);
            let name = match phase {
                health::TempPhase::TryingDirect => "trying_direct",
                health::TempPhase::TemporaryDirect => "temporary_direct",
            };
            return Some(omnirec_ipc::ProxyEntry {
                platform: platform.into(),
                purpose: purpose.as_str().into(),
                state: name.into(),
                code: None,
                target_id: Some(health::TargetBlock::make_id(platform, &state.target)),
                host: Some(state.target.host.clone()),
                port: Some(state.target.port),
                next_check_ms: state.next_due_ms(),
                checked_at_ms: Some(state.checked_at_ms),
                active_proxy,
                active_direct,
                active_old,
            });
        }
        let (state, code) = if scope.proxy_ok {
            ("proxy", None)
        } else {
            let code = match scope.last_check_ok {
                Some(true) => Some("ok".to_string()),
                Some(false) => Some("proxy_unknown".to_string()),
                None => None,
            };
            ("unknown", code)
        };
        Some(omnirec_ipc::ProxyEntry {
            platform: platform.into(),
            purpose: purpose.as_str().into(),
            state: state.into(),
            code,
            target_id: None,
            host: None,
            port: None,
            next_check_ms: None,
            checked_at_ms: scope.checked_at_ms,
            active_proxy,
            active_direct,
            active_old,
        })
    }

    /// 在持有健康锁与 `WRITE_LOCK` 时写出当前端点的完整记录；无限制时写显式空记录。
    fn persist_locked(&self, health: &mut Health, track_error: bool) -> bool {
        self.persist_inner_locked(health, track_error, false)
    }

    fn persist_inner_locked(
        &self,
        health: &mut Health,
        track_error: bool,
        allow_unknown_repair: bool,
    ) -> bool {
        let Some(db) = &self.db else {
            return true;
        };
        if !allow_unknown_repair && health.has_unknown_record_error() {
            // 范围未知/读取失败的损坏记录不能被自动持久化覆盖，只允许显式禁用或换端点修复。
            return false;
        }
        let raw = health.encode_record();
        match db.set_proxy_blocks(&raw) {
            Ok(()) => {
                health.write_error = false;
                health.reconcile_after_persist();
                true
            }
            Err(_) => {
                if track_error {
                    health.write_error = true;
                }
                false
            }
        }
    }

    // ---- 配置发布 ----

    /// 配置保存逻辑在写锁内同步调用；本方法不重复加 `WRITE_LOCK`，也不 await。
    pub fn apply(&self, config: ProxyConfig) {
        let new = health::normalize_config(config);
        let resolved: Vec<(String, Purpose)>;
        let mut resolved_buf: Vec<(String, Purpose)> = Vec::new();
        let emit_rev: u64;
        {
            let mut health = self.lock_health();
            let old = health.config.clone();
            if health::effective_equal(&old, &new) {
                // 上次保存失败时，允许按同一配置重试。其他偏好保存不触碰暂停记录。
                let mut retry_rev = None;
                if health.write_error && self.persist_inner_locked(&mut health, true, !new.enabled)
                {
                    self.advance_revision_locked(&mut health);
                    retry_rev = Some(health.revision);
                }
                drop(health);
                notice::configure(&new);
                if let Some(rev) = retry_rev {
                    self.emit_changed(rev);
                    self.wake.notify_one();
                }
                return;
            }
            let endpoint_changed = old.url != new.url;
            let enabled_changed = old.enabled != new.enabled;
            let error_changed = old.error != new.error;
            let global_change = endpoint_changed || enabled_changed || error_changed;
            let valid_new = new.enabled && new.error.is_none() && !new.url.is_empty();
            let scope_cleared = valid_new && new.platforms.is_empty();
            let clear_all = !valid_new || endpoint_changed || scope_cleared;
            let had_persisted_state =
                health.has_persisted_facts() || health.record_error.is_some() || health.write_error;
            // 收集旧平台集合，用于决定版本递增与清理范围。
            let mut all_platforms: Vec<String> = Vec::new();
            all_platforms.extend(old.platforms.iter().cloned());
            all_platforms.extend(new.platforms.iter().cloned());
            all_platforms.extend(config::known_platforms());
            for (p, _) in health.scopes.keys() {
                all_platforms.push(p.clone());
            }
            all_platforms.sort();
            all_platforms.dedup();

            if endpoint_changed {
                // 换端点：旧端点的记录不再适用，也不能写入新端点。
                health.target_blocks.clear();
                health.invalid_targets.clear();
                health.endpoint_error = None;
                health.endpoint_temp = None;
                health.record_error = None;
            }
            health.config = new.clone();
            health.config_rev = health.config_rev.saturating_add(1);
            health.probe_entries.clear();

            let bump_platform = |health: &mut Health, raw: &str| {
                for purpose in Purpose::ALL {
                    health.scope_mut(raw, purpose).bump();
                }
            };
            let reset_scope = |health: &mut Health, raw: &str, clear_blocks: bool| {
                for purpose in Purpose::ALL {
                    let scope = health.scope_mut(raw, purpose);
                    scope.endpoint_phase = None;
                    scope.targets.clear();
                    scope.last_target_id = None;
                    scope.proxy_ok = false;
                    scope.checked_at_ms = None;
                    scope.last_check_ok = None;
                    if clear_blocks {
                        scope.blocked_target_id = None;
                    }
                }
            };

            if global_change || clear_all {
                let clear_blocks = clear_all;
                for raw in &all_platforms {
                    for purpose in Purpose::ALL {
                        if health
                            .scope(raw, purpose)
                            .is_some_and(|s| s.unavailable_count() > 0)
                        {
                            resolved_buf.push((raw.clone(), purpose));
                        }
                    }
                    reset_scope(&mut health, raw, clear_blocks);
                    bump_platform(&mut health, raw);
                }
            } else {
                for raw in &all_platforms {
                    let in_old = old.platforms.iter().any(|p| p == raw);
                    let in_new = new.platforms.iter().any(|p| p == raw);
                    if in_old != in_new {
                        for purpose in Purpose::ALL {
                            if health
                                .scope(raw, purpose)
                                .is_some_and(|s| s.unavailable_count() > 0)
                            {
                                resolved_buf.push((raw.clone(), purpose));
                            }
                        }
                        reset_scope(&mut health, raw, true);
                        bump_platform(&mut health, raw);
                    }
                }
            }

            // 配置变化后给出显式当前记录：encode_record 按新勾选与端点过滤，
            // 未修复的无效原目标随记录保留；范围未知/读取失败不得自动空覆盖。
            let repair = !new.enabled || endpoint_changed || scope_cleared;
            if self.db.is_none() {
                health.reconcile_after_persist();
            } else if clear_all || had_persisted_state || (valid_new && global_change) {
                // 只有写入成功才从内存删除旧限制。失败时保留对应阻断范围，允许重试。
                self.persist_inner_locked(&mut health, true, repair);
            }
            health.revision = health.revision.saturating_add(1);
            let _ = self.watch_tx.send(health.revision);
            emit_rev = health.revision;
            resolved = std::mem::take(&mut resolved_buf);
        }
        notice::configure(&new);
        for (platform, purpose) in resolved {
            notice::resolved(&platform, purpose);
        }
        self.emit_changed(emit_rev);
        self.wake.notify_one();
    }

    fn persist_change(&self) {
        let _guard = config::WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut health = self.lock_health();
        let before = health.write_error;
        let _ = self.persist_locked(&mut health, true);
        let changed = health.write_error != before;
        let rev = if changed {
            self.advance_revision_locked(&mut health);
            Some(health.revision)
        } else {
            None
        };
        drop(health);
        if let Some(rev) = rev {
            self.emit_changed(rev);
        }
    }
}

impl ProxyManager {
    fn route_is_current_locked(health: &Health, route: &Route) -> bool {
        health.route_current(
            &route.platform,
            route.purpose,
            route.target_id.as_deref(),
            route.endpoint.as_deref(),
            route.direct,
            route.revision,
        )
    }

    /// 记录一次命中已有目标限制：跨用途加入受影响集合，但只按目标匹配，不抬高范围版本。
    fn hit_restriction_locked(
        &self,
        health: &mut Health,
        platform: &str,
        purpose: Purpose,
        target: &Target,
        now: i64,
        emit_rev: &mut Option<u64>,
    ) -> bool {
        let id = health::TargetBlock::make_id(platform, target);
        let mut added = false;
        if let Some(block) = health
            .target_blocks
            .iter_mut()
            .find(|b| b.id == id && b.platform == platform && b.target == *target)
        {
            added = block.purposes.insert(purpose);
            block.checked_at_ms = now;
            block.generation = block.generation.saturating_add(1);
        }
        let first_block = {
            let scope = health.scope(platform, purpose);
            !scope.is_some_and(|s| s.touched && s.blocked_target_id.as_deref() == Some(id.as_str()))
        };
        {
            let scope = health.scope_mut(platform, purpose);
            scope.touched = true;
            scope.blocked_target_id = Some(id.clone());
            scope.last_target_id = Some(id);
            scope.proxy_ok = false;
            scope.last_check_ok = None;
            scope.checked_at_ms = Some(now);
        }
        if added || first_block {
            self.advance_revision_locked(health);
            *emit_rev = Some(health.revision);
        }
        added
    }

    #[allow(clippy::too_many_arguments)]
    fn route_choice_locked(
        &self,
        health: &mut Health,
        platform: &str,
        purpose: Purpose,
        target_id: Option<&str>,
        endpoint: &str,
        _now: i64,
        emit_rev: &mut Option<u64>,
        wake: &mut bool,
    ) -> Result<Route, Blocked> {
        let scope_snapshot = health.scope(platform, purpose).cloned();
        let was_touched = scope_snapshot.as_ref().is_some_and(|s| s.touched);
        // 目标级状态只影响该目标：其他健康候选继续走代理。
        if let Some((id, state)) = target_id.and_then(|id| {
            scope_snapshot
                .as_ref()
                .and_then(|s| s.targets.get(id))
                .cloned()
                .map(|state| (id, state))
        }) {
            if state.unavailable {
                return Err(Blocked::unavailable());
            }
            if state.phase.is_some() {
                let rev = {
                    let scope = health.touch(platform, purpose);
                    scope.rev
                };
                if !was_touched {
                    self.advance_revision_locked(health);
                    *emit_rev = Some(health.revision);
                }
                *wake = true;
                return Ok(Route::new(
                    platform,
                    purpose,
                    Some(endpoint.to_string()),
                    true,
                    rev,
                    Some(id.to_string()),
                ));
            }
        }
        let endpoint_temp = health.endpoint_temp.is_some();
        if endpoint_temp {
            // 共享端点临时失败：未受限目标都可安全尝试一次直连。
            let needed = scope_snapshot
                .as_ref()
                .and_then(|s| s.endpoint_phase)
                .is_none();
            let rev = {
                let scope = health.touch(platform, purpose);
                if scope.endpoint_phase.is_none() {
                    scope.endpoint_phase = Some(health::TempPhase::TryingDirect);
                }
                if needed || !was_touched {
                    scope.bump()
                } else {
                    scope.rev
                }
            };
            if needed || !was_touched {
                self.advance_revision_locked(health);
                *emit_rev = Some(health.revision);
            }
            *wake = true;
            return Ok(Route::new(
                platform,
                purpose,
                Some(endpoint.to_string()),
                true,
                rev,
                target_id.map(str::to_string),
            ));
        }
        // 普通代理路由：即使用途内某目标临时失败，未指定目标/其他目标仍返回真实代理路线。
        let rev = {
            let scope = health.touch(platform, purpose);
            scope.rev
        };
        if !was_touched {
            self.advance_revision_locked(health);
            *emit_rev = Some(health.revision);
        }
        Ok(Route::new(
            platform,
            purpose,
            Some(endpoint.to_string()),
            false,
            rev,
            target_id.map(str::to_string),
        ))
    }

    pub fn route(
        &self,
        platform: &str,
        purpose: Purpose,
        target: Option<&Target>,
    ) -> Result<Route, Blocked> {
        self.ensure_scheduler();
        let now = health::now_ms();
        let mut emit_rev: Option<u64> = None;
        let mut wake = false;
        let mut persist_needed = false;
        let outcome;
        {
            let mut health = self.lock_health();
            if health.config_error_for(platform)
                || (health.selected(platform) && health.endpoint_error_active().is_some())
            {
                return Err(Blocked::config());
            }
            if !health.selected(platform) {
                let rev = health.rev(platform, purpose);
                return Ok(Route::new(platform, purpose, None, true, rev, None));
            }
            let endpoint = health.config.url.clone();
            let target_id = target.map(|t| health::TargetBlock::make_id(platform, t));
            let blocked = target.is_some_and(|t| {
                let id = target_id.as_deref().unwrap_or_default();
                health
                    .target_blocks
                    .iter()
                    .any(|b| b.id == id && b.platform == platform && b.target == *t)
            });
            if blocked {
                if let Some(t) = target {
                    persist_needed = self.hit_restriction_locked(
                        &mut health,
                        platform,
                        purpose,
                        t,
                        now,
                        &mut emit_rev,
                    );
                }
                outcome = Err(Blocked::restricted());
            } else {
                outcome = self.route_choice_locked(
                    &mut health,
                    platform,
                    purpose,
                    target_id.as_deref(),
                    &endpoint,
                    now,
                    &mut emit_rev,
                    &mut wake,
                );
            }
        }
        if persist_needed {
            self.persist_change();
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        if wake {
            self.wake.notify_one();
        }
        if outcome
            .as_ref()
            .err()
            .is_some_and(|blocked| blocked.code == "proxy_unavailable")
        {
            // 真实业务命中不可用目标时允许把当前房间补充进通知成员（通知层自行去重）。
            notice::blocked(platform, purpose);
        }
        outcome
    }

    /// 新请求的路由是否仍代表当前生效配置、端点、范围版本与绑定目标。
    pub fn current(&self, route: &Route) -> bool {
        let health = self.lock_health();
        Self::route_is_current_locked(&health, route)
    }

    /// 新请求/跳转/新候选的复核：限制优先，其次要求路由仍是当前版本。
    pub fn check_target(&self, route: &Route, target: &Target) -> Result<(), Blocked> {
        let now = health::now_ms();
        let mut emit_rev: Option<u64> = None;
        let mut persist_needed = false;
        let outcome;
        {
            let mut health = self.lock_health();
            if route.endpoint.is_none() {
                return Ok(());
            }
            let endpoint = route.endpoint.as_deref().unwrap_or_default();
            let same_endpoint = health.config.url == endpoint;
            let id = health::TargetBlock::make_id(&route.platform, target);
            let blocked = same_endpoint
                && health
                    .target_blocks
                    .iter()
                    .any(|b| b.id == id && b.platform == route.platform && b.target == *target);
            if blocked {
                persist_needed = self.hit_restriction_locked(
                    &mut health,
                    &route.platform,
                    route.purpose,
                    target,
                    now,
                    &mut emit_rev,
                );
                outcome = Err(Blocked::restricted());
            } else if !Self::route_is_current_locked(&health, route) {
                outcome = Err(Blocked::stale());
            } else {
                outcome = Ok(());
            }
        }
        if persist_needed {
            self.persist_change();
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        outcome
    }

    /// 已开始旧会话的复核：不做 stale 判定，允许原出口继续；
    /// 但匹配该端点、平台、目标的明确策略限制仍然优先阻断。
    pub fn check_session_target(&self, route: &Route, target: &Target) -> Result<(), Blocked> {
        let now = health::now_ms();
        let mut emit_rev: Option<u64> = None;
        let mut persist_needed = false;
        let outcome;
        {
            let mut health = self.lock_health();
            if route.endpoint.is_none() {
                return Ok(());
            }
            let endpoint = route.endpoint.as_deref().unwrap_or_default();
            let same_endpoint = health.config.url == endpoint;
            let id = health::TargetBlock::make_id(&route.platform, target);
            let blocked = same_endpoint
                && health
                    .target_blocks
                    .iter()
                    .any(|b| b.id == id && b.platform == route.platform && b.target == *target);
            if blocked {
                persist_needed = self.hit_restriction_locked(
                    &mut health,
                    &route.platform,
                    route.purpose,
                    target,
                    now,
                    &mut emit_rev,
                );
                outcome = Err(Blocked::restricted());
            } else {
                outcome = Ok(());
            }
        }
        if persist_needed {
            self.persist_change();
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        outcome
    }

    /// 只在当前路由上确认成功；旧配置/旧线路/已失效目标的迟到成功不反写新健康。
    pub fn success(&self, route: &Route, target: &Target) {
        let now = health::now_ms();
        let mut emit_rev: Option<u64> = None;
        let mut resolved: Vec<(String, Purpose)> = Vec::new();
        {
            let mut health = self.lock_health();
            if route.endpoint.is_none() {
                return;
            }
            if !Self::route_is_current_locked(&health, route) {
                return;
            }
            if route.endpoint.as_deref() != Some(health.config.url.as_str()) {
                return;
            }
            let id = health::TargetBlock::make_id(&route.platform, target);
            if health
                .target_blocks
                .iter()
                .any(|b| b.id == id && b.platform == route.platform && b.target == *target)
            {
                return;
            }
            let Some(old) = health.scope(&route.platform, route.purpose).cloned() else {
                return;
            };
            // 实际业务成功即解除该范围先前的等待成员，避免已有可用候选时仍弹窗。
            resolved.push((route.platform.clone(), route.purpose));
            if route.direct {
                let endpoint_temp = health.endpoint_temp.is_some();
                let mut changed = false;
                {
                    let scope = health.touch(&route.platform, route.purpose);
                    scope.last_check_ok = None;
                    if !old.touched {
                        changed = true;
                    }
                    if endpoint_temp
                        && scope.endpoint_phase != Some(health::TempPhase::TemporaryDirect)
                    {
                        scope.endpoint_phase = Some(health::TempPhase::TemporaryDirect);
                        scope.checked_at_ms = Some(now);
                        changed = true;
                    }
                    if let Some(state) = scope.targets.get_mut(&id).filter(|s| {
                        !s.unavailable && s.phase == Some(health::TempPhase::TryingDirect)
                    }) {
                        state.generation = state.generation.saturating_add(1);
                        state.phase = Some(health::TempPhase::TemporaryDirect);
                        state.checked_at_ms = now;
                        changed = true;
                    }
                }
                if changed {
                    self.advance_revision_locked(&mut health);
                    emit_rev = Some(health.revision);
                }
            } else {
                let had_target_state = old.targets.contains_key(&id);
                let changed = !old.touched || !old.proxy_ok || had_target_state;
                if changed {
                    let scope = health.touch(&route.platform, route.purpose);
                    scope.proxy_ok = true;
                    scope.last_check_ok = None;
                    scope.endpoint_phase = None;
                    scope.checked_at_ms = Some(now);
                    if had_target_state {
                        scope.targets.remove(&id);
                        if scope.last_target_id.as_deref() == Some(id.as_str()) {
                            scope.last_target_id = None;
                        }
                    }
                    self.advance_revision_locked(&mut health);
                    emit_rev = Some(health.revision);
                }
            }
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        for (platform, purpose) in resolved {
            notice::resolved(&platform, purpose);
        }
    }

    /// 供已暂停的任务观察路由变动和原出口恢复，租约增减、无关平台和失败重检不推进。
    pub(crate) fn wait_revision(&self, platform: &str, purpose: Purpose) -> u64 {
        self.lock_health()
            .scope(platform, purpose)
            .map_or(0, |scope| scope.rev.saturating_add(scope.recovered))
    }

    pub fn revision(&self, platform: &str, purpose: Purpose) -> u64 {
        self.lock_health().rev(platform, purpose)
    }
}

#[derive(Clone, Debug)]
enum NoticeCall {
    Blocked(String, Purpose),
    Resolved(String, Purpose),
}

/// 活动连接租约：drop 时从计数中移除并发布快照；旧线路计数按当前决策动态归类。
pub struct ActiveLease {
    manager: Option<Arc<ProxyManager>>,
    id: u64,
}

impl std::fmt::Debug for ActiveLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveLease").field("id", &self.id).finish()
    }
}

impl Drop for ActiveLease {
    fn drop(&mut self) {
        if let Some(manager) = self.manager.take() {
            manager.release_lease(self.id);
        }
    }
}

impl ProxyManager {
    pub fn active(&self, route: &Route) -> ActiveLease {
        let emit_rev: u64;
        let id;
        {
            let mut health = self.lock_health();
            id = health.next_lease_id;
            health.next_lease_id = health.next_lease_id.saturating_add(1);
            health.leases.insert(
                id,
                health::LeaseRecord {
                    platform: route.platform.clone(),
                    purpose: route.purpose,
                    endpoint: route.endpoint.clone(),
                    direct: route.direct,
                    revision: route.revision,
                    target_id: route.target_id.clone(),
                },
            );
            self.advance_revision_locked(&mut health);
            emit_rev = health.revision;
        }
        self.emit_changed(emit_rev);
        ActiveLease {
            manager: self.self_weak.upgrade(),
            id,
        }
    }

    fn release_lease(&self, id: u64) {
        let mut emit_rev: Option<u64> = None;
        {
            let mut health = self.lock_health();
            if health.leases.remove(&id).is_some() {
                self.advance_revision_locked(&mut health);
                emit_rev = Some(health.revision);
            }
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
    }

    /// 失败上报：只在当前路由上生效；实际代理失败后首次返回允许尝试的直连路线，
    /// 直连也失败才登记双路阻断。旧配置/旧线路的迟到失败不会反写健康或持久化。
    pub fn failed(&self, route: &Route, target: &Target, fault: Fault) -> Result<Route, Blocked> {
        self.ensure_scheduler();
        let now = health::now_ms();
        let mut notices: Vec<NoticeCall> = Vec::new();
        let mut emit_rev: Option<u64> = None;
        let mut wake = false;
        let outcome;
        {
            // 与配置提交共用写锁，保证检查、健康更新与落库不可被配置切换穿插。
            let _write_guard = config::WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let mut health = self.lock_health();
            outcome = self.failed_locked(
                &mut health,
                route,
                target,
                fault,
                now,
                &mut notices,
                &mut emit_rev,
                &mut wake,
            );
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        if wake {
            self.wake.notify_one();
        }
        for call in notices {
            match call {
                NoticeCall::Blocked(platform, purpose) => notice::blocked(&platform, purpose),
                NoticeCall::Resolved(platform, purpose) => notice::resolved(&platform, purpose),
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn failed_locked(
        &self,
        health: &mut Health,
        route: &Route,
        target: &Target,
        fault: Fault,
        now: i64,
        notices: &mut Vec<NoticeCall>,
        emit_rev: &mut Option<u64>,
        wake: &mut bool,
    ) -> Result<Route, Blocked> {
        if route.endpoint.is_none() {
            // 普通直连（未选/关闭）不参与代理健康，也不产生代理通知。
            return Err(Blocked::unknown());
        }
        let platform = route.platform.clone();
        let purpose = route.purpose;
        let selected = health.selected(&platform);
        let config_blocked = health.config_error_for(&platform)
            || (selected && health.endpoint_error_active().is_some());
        if config_blocked {
            return Err(Blocked::config());
        }
        if !selected {
            return Err(Blocked::stale());
        }
        if route.endpoint.as_deref() != Some(health.config.url.as_str()) {
            return Err(Blocked::stale());
        }
        let endpoint = health.config.url.clone();
        let tid = health::TargetBlock::make_id(&platform, target);
        // 目标限制跨用途且优先于临时直连/临时失败。
        let block_exists = health
            .target_blocks
            .iter()
            .any(|b| b.id == tid && b.platform == platform && b.target == *target);
        if block_exists {
            let added =
                self.hit_restriction_locked(health, &platform, purpose, target, now, emit_rev);
            if added {
                let _ = self.persist_locked(health, true);
            }
            return Err(Blocked::restricted());
        }
        if !Self::route_is_current_locked(health, route) {
            return Err(Blocked::stale());
        }
        let endpoint_temp = health.endpoint_temp.is_some();
        let before_scope = health
            .scope(&platform, purpose)
            .cloned()
            .unwrap_or_default();
        if route.direct && !endpoint_temp {
            let allowed = before_scope
                .targets
                .get(&tid)
                .is_some_and(|s| !s.unavailable && s.phase.is_some());
            if !allowed {
                return Err(Blocked::stale());
            }
        }
        match fault {
            Fault::Other => Err(Blocked::unknown()),
            Fault::Config(cause) => {
                if route.direct {
                    return Err(Blocked::unknown());
                }
                let cause = health::sanitize_cause(cause);
                let selected_platforms = health.config.platforms.clone();
                for raw in &selected_platforms {
                    for pur in Purpose::ALL {
                        if health
                            .scope(raw, pur)
                            .is_some_and(|s| s.unavailable_count() > 0)
                        {
                            notices.push(NoticeCall::Resolved(raw.clone(), pur));
                        }
                    }
                }
                health.endpoint_temp = None;
                health.probe_entries.clear();
                let generation = health
                    .endpoint_error
                    .as_ref()
                    .map(|e| e.generation.saturating_add(1))
                    .unwrap_or(1);
                health.endpoint_error = Some(health::EndpointError {
                    endpoint: endpoint.clone(),
                    cause,
                    checked_at_ms: now,
                    generation,
                });
                for raw in &selected_platforms {
                    for pur in Purpose::ALL {
                        let scope = health.scope_mut(raw, pur);
                        scope.touched = true;
                        scope.endpoint_phase = None;
                        scope.targets.clear();
                        scope.last_target_id = None;
                        scope.proxy_ok = false;
                        scope.last_check_ok = None;
                        scope.checked_at_ms = Some(now);
                        scope.bump();
                    }
                }
                // 写入失败保留内存暂停，并在快照中暴露存储异常。
                let _ = self.persist_locked(health, true);
                self.advance_revision_locked(health);
                *emit_rev = Some(health.revision);
                Err(Blocked::config())
            }
            Fault::Restricted => {
                health.target_blocks.push(health::TargetBlock {
                    id: tid.clone(),
                    platform: platform.clone(),
                    target: target.clone(),
                    purposes: std::iter::once(purpose).collect(),
                    checked_at_ms: now,
                    generation: 1,
                });
                {
                    let scope = health.touch(&platform, purpose);
                    scope.blocked_target_id = Some(tid.clone());
                    scope.last_target_id = Some(tid.clone());
                    scope.proxy_ok = false;
                    scope.last_check_ok = None;
                    scope.checked_at_ms = Some(now);
                }
                let _ = self.persist_locked(health, true);
                self.advance_revision_locked(health);
                *emit_rev = Some(health.revision);
                Err(Blocked::restricted())
            }
            Fault::TemporaryEndpoint | Fault::TemporaryTarget => {
                if route.direct {
                    // 实际代理失败后直连也失败：只登记该目标的双路阻断，不扩散到同用途其他候选。
                    let due = {
                        health.jitter_counter = health.jitter_counter.saturating_add(1);
                        let seed = now as u64 ^ health.jitter_counter;
                        now.saturating_add(health::backoff_ms(0, seed, health.jitter_counter))
                    };
                    {
                        let scope = health.touch(&platform, purpose);
                        if let Some(state) = scope.targets.get_mut(&tid) {
                            state.generation = state.generation.saturating_add(1);
                            state.phase = None;
                            state.unavailable = true;
                            state.checked_at_ms = now;
                            state.proxy_due_ms = Some(due);
                            state.proxy_attempts = 0;
                            state.proxy_inflight = None;
                            state.direct_due_ms = Some(due);
                            state.direct_attempts = 0;
                            state.direct_inflight = None;
                        } else {
                            let reason = if endpoint_temp {
                                health::TempReason::Endpoint
                            } else {
                                health::TempReason::Target
                            };
                            let state = health::TargetTemp::new(
                                target.clone(),
                                reason,
                                None,
                                now,
                                Some(due),
                            );
                            scope.targets.insert(tid.clone(), state);
                        }
                        scope.last_target_id = Some(tid.clone());
                        scope.proxy_ok = false;
                        scope.last_check_ok = None;
                        scope.checked_at_ms = Some(now);
                    }
                    // 每次真实业务失败都补充当前房间上下文，通知层负责按房间偏好过滤与去重。
                    notices.push(NoticeCall::Blocked(platform.clone(), purpose));
                    self.advance_revision_locked(health);
                    *emit_rev = Some(health.revision);
                    *wake = true;
                    return Err(Blocked::unavailable());
                }
                if matches!(fault, Fault::TemporaryEndpoint) {
                    // 仅端点级临时故障跨平台共享：已接触且仍走代理的用途一起尝试安全直连。
                    let first_temp = health.endpoint_temp.is_none();
                    if first_temp {
                        health.probe_entries.clear();
                        let due = now.saturating_add(health::backoff_ms(0, 1, 1));
                        let generation = health
                            .endpoint_temp
                            .as_ref()
                            .map(|e| e.generation.saturating_add(1))
                            .unwrap_or(1);
                        health.endpoint_temp = Some(health::EndpointTemp {
                            endpoint: endpoint.clone(),
                            checked_at_ms: now,
                            next_check_ms: due,
                            attempts: 0,
                            inflight: false,
                            generation,
                        });
                    } else if let Some(temp) = &mut health.endpoint_temp {
                        temp.checked_at_ms = now;
                        temp.generation = temp.generation.saturating_add(1);
                    }
                    let selected_platforms = health.config.platforms.clone();
                    let keys: Vec<(String, Purpose)> = health
                        .scopes
                        .keys()
                        .filter(|(p, _)| selected_platforms.iter().any(|x| x == p))
                        .cloned()
                        .collect();
                    for (raw, pur) in keys {
                        let Some(scope) = health.scopes.get_mut(&(raw, pur)) else {
                            continue;
                        };
                        if !scope.touched || scope.endpoint_phase.is_some() {
                            continue;
                        }
                        scope.endpoint_phase = Some(health::TempPhase::TryingDirect);
                        scope.proxy_ok = false;
                        scope.last_check_ok = None;
                        scope.checked_at_ms = Some(now);
                        scope.bump();
                    }
                    let rev = {
                        let scope = health.touch(&platform, purpose);
                        if scope.endpoint_phase.is_none() {
                            scope.endpoint_phase = Some(health::TempPhase::TryingDirect);
                            scope.proxy_ok = false;
                            scope.last_check_ok = None;
                            scope.checked_at_ms = Some(now);
                            scope.bump()
                        } else {
                            scope.rev
                        }
                    };
                    self.advance_revision_locked(health);
                    *emit_rev = Some(health.revision);
                    *wake = true;
                    return Ok(Route::new(
                        &platform,
                        purpose,
                        Some(endpoint),
                        true,
                        rev,
                        Some(tid),
                    ));
                }
                // 目标级临时失败：仅该目标进入尝试直连，其他健康候选仍走代理。
                let due = {
                    health.jitter_counter = health.jitter_counter.saturating_add(1);
                    let seed = now as u64 ^ health.jitter_counter;
                    now.saturating_add(health::backoff_ms(0, seed, health.jitter_counter))
                };
                {
                    let scope = health.touch(&platform, purpose);
                    if let Some(state) = scope.targets.get_mut(&tid) {
                        state.generation = state.generation.saturating_add(1);
                        state.reason = health::TempReason::Target;
                        state.phase = Some(health::TempPhase::TryingDirect);
                        state.unavailable = false;
                        state.checked_at_ms = now;
                        state.proxy_due_ms = Some(due);
                        state.proxy_attempts = 0;
                        state.proxy_inflight = None;
                        state.direct_due_ms = None;
                        state.direct_inflight = None;
                    } else {
                        let state = health::TargetTemp::new(
                            target.clone(),
                            health::TempReason::Target,
                            Some(health::TempPhase::TryingDirect),
                            now,
                            Some(due),
                        );
                        scope.targets.insert(tid.clone(), state);
                    }
                    scope.last_target_id = Some(tid.clone());
                    scope.proxy_ok = false;
                    scope.last_check_ok = None;
                    scope.checked_at_ms = Some(now);
                }
                let rev = health.rev(&platform, purpose);
                self.advance_revision_locked(health);
                *emit_rev = Some(health.revision);
                *wake = true;
                Ok(Route::new(
                    &platform,
                    purpose,
                    Some(endpoint),
                    true,
                    rev,
                    Some(tid),
                ))
            }
        }
    }
}

// ---- 后台复核调度（probe::check，全局至多 4 路并发，同范围至多 1 个） ----

#[derive(Clone, Debug)]
enum AutoKind {
    /// 共享端点建连失败只复验原 TCP/外层 TLS 层，不额外发 CONNECT。
    Endpoint,
    ScopeProxy {
        platform: String,
        purpose: Purpose,
        target_id: String,
        target: Target,
    },
    ScopeDirect {
        platform: String,
        purpose: Purpose,
        target_id: String,
        target: Target,
    },
}

#[derive(Clone, Debug)]
struct AutoTask {
    config_rev: u64,
    endpoint: String,
    scope_rev: u64,
    token: u64,
    endpoint_generation: u64,
    kind: AutoKind,
}

async fn run_scheduler(weak: Weak<ProxyManager>) {
    loop {
        let Some(manager) = weak.upgrade() else {
            return;
        };
        let wake = manager.wake.clone();
        let delay = manager.schedule_due();
        drop(manager);
        match delay {
            Some(delay) if delay.is_zero() => {
                tokio::task::yield_now().await;
            }
            Some(delay) => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wake.notified() => {}
                }
            }
            None => {
                // 无临时故障时停掉轮询定时器，等状态变化或实例释放再醒来。
                wake.notified().await;
            }
        }
    }
}

impl ProxyManager {
    fn next_probe_token(&self) -> u64 {
        self.probe_token
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn schedule_due(self: &Arc<Self>) -> Option<std::time::Duration> {
        let now = health::now_ms();
        let mut tasks: Vec<AutoTask> = Vec::new();
        let mut next_due: Option<i64> = None;
        let mut emit_rev: Option<u64> = None;
        {
            let mut health = self.lock_health();
            if !health.config.enabled
                || health.config.error.is_some()
                || health.config.url.is_empty()
                || health.record_error.is_some()
                || health.endpoint_error_active().is_some()
            {
                return None;
            }
            let endpoint = health.config.url.clone();
            let config_rev = health.config_rev;
            let valid_platforms = health.config.platforms.clone();
            let consider = |at: i64, next_due: &mut Option<i64>| {
                *next_due = Some(next_due.map_or(at, |cur| cur.min(at)));
            };
            if let Some(et) = health
                .endpoint_temp
                .as_mut()
                .filter(|et| et.endpoint == endpoint && !et.inflight)
            {
                if now >= et.next_check_ms {
                    et.inflight = true;
                    let token = self.next_probe_token();
                    tasks.push(AutoTask {
                        config_rev,
                        endpoint: endpoint.clone(),
                        scope_rev: 0,
                        token,
                        endpoint_generation: et.generation,
                        kind: AutoKind::Endpoint,
                    });
                } else {
                    consider(et.next_check_ms, &mut next_due);
                }
            }
            let keys: Vec<(String, Purpose)> = health
                .scopes
                .iter()
                .filter(|((p, _), s)| valid_platforms.iter().any(|x| x == p) && s.touched)
                .map(|(k, _)| k.clone())
                .collect();
            let mut cleared_due = false;
            for (platform, purpose) in keys {
                let target_ids: Vec<String> = match health.scope(&platform, purpose) {
                    Some(scope) => scope.targets.keys().cloned().collect(),
                    None => continue,
                };
                for target_id in target_ids {
                    if health
                        .target_blocks
                        .iter()
                        .any(|b| b.platform == platform && b.id == target_id)
                    {
                        // 明确目标限制不自动探测，只允许手动复验或改配置/换端点。
                        continue;
                    }
                    let scope_rev = health.rev(&platform, purpose);
                    let state_snapshot = health
                        .scope(&platform, purpose)
                        .and_then(|s| s.targets.get(&target_id))
                        .cloned();
                    let Some(state) = state_snapshot else {
                        continue;
                    };
                    if state.unavailable {
                        if let Some(due) = state
                            .proxy_due_ms
                            .filter(|_| state.proxy_inflight.is_none())
                        {
                            if now >= due {
                                let token = self.next_probe_token();
                                if let Some(st) = health
                                    .scopes
                                    .get_mut(&(platform.clone(), purpose))
                                    .and_then(|scope| scope.targets.get_mut(&target_id))
                                {
                                    st.proxy_inflight = Some(token);
                                }
                                tasks.push(AutoTask {
                                    config_rev,
                                    endpoint: endpoint.clone(),
                                    scope_rev,
                                    token,
                                    endpoint_generation: 0,
                                    kind: AutoKind::ScopeProxy {
                                        platform: platform.clone(),
                                        purpose,
                                        target_id: target_id.clone(),
                                        target: state.target.clone(),
                                    },
                                });
                            } else {
                                consider(due, &mut next_due);
                            }
                        }
                        if let Some(due) = state
                            .direct_due_ms
                            .filter(|_| state.direct_inflight.is_none())
                        {
                            if now >= due {
                                let token = self.next_probe_token();
                                if let Some(st) = health
                                    .scopes
                                    .get_mut(&(platform.clone(), purpose))
                                    .and_then(|scope| scope.targets.get_mut(&target_id))
                                {
                                    st.direct_inflight = Some(token);
                                }
                                tasks.push(AutoTask {
                                    config_rev,
                                    endpoint: endpoint.clone(),
                                    scope_rev,
                                    token,
                                    endpoint_generation: 0,
                                    kind: AutoKind::ScopeDirect {
                                        platform: platform.clone(),
                                        purpose,
                                        target_id: target_id.clone(),
                                        target: state.target.clone(),
                                    },
                                });
                            } else {
                                consider(due, &mut next_due);
                            }
                        }
                    } else if state.phase.is_some()
                        && state.reason == health::TempReason::Target
                        && state.proxy_inflight.is_none()
                    {
                        match state.proxy_due_ms {
                            Some(due) if now >= due => {
                                let token = self.next_probe_token();
                                if let Some(scope) =
                                    health.scopes.get_mut(&(platform.clone(), purpose))
                                {
                                    if let Some(st) = scope.targets.get_mut(&target_id) {
                                        st.proxy_inflight = Some(token);
                                    }
                                }
                                tasks.push(AutoTask {
                                    config_rev,
                                    endpoint: endpoint.clone(),
                                    scope_rev,
                                    token,
                                    endpoint_generation: 0,
                                    kind: AutoKind::ScopeProxy {
                                        platform: platform.clone(),
                                        purpose,
                                        target_id: target_id.clone(),
                                        target: state.target.clone(),
                                    },
                                });
                            }
                            Some(due) => consider(due, &mut next_due),
                            None => {
                                if let Some(scope) =
                                    health.scopes.get_mut(&(platform.clone(), purpose))
                                {
                                    if let Some(st) = scope.targets.get_mut(&target_id) {
                                        st.proxy_due_ms = Some(now);
                                        cleared_due = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if cleared_due {
                self.advance_revision_locked(&mut health);
                emit_rev = Some(health.revision);
            }
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        if !tasks.is_empty() {
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return None;
            };
            for task in tasks {
                let weak = Arc::downgrade(self);
                let sem = self.probe_sem.clone();
                handle.spawn(async move {
                    // 等信号量前后都核对版本/端点/限制，过期任务不发网络请求。
                    {
                        let Some(manager) = weak.upgrade() else {
                            return;
                        };
                        if !manager.task_valid(&task) {
                            manager.cancel_probe(&task);
                            manager.wake.notify_one();
                            return;
                        }
                    }
                    let Ok(permit) = sem.acquire().await else {
                        return;
                    };
                    let Some(manager) = weak.upgrade() else {
                        return;
                    };
                    if !manager.task_valid(&task) {
                        drop(permit);
                        manager.cancel_probe(&task);
                        manager.wake.notify_one();
                        return;
                    }
                    let result = match &task.kind {
                        AutoKind::Endpoint => {
                            probe::check(Some(task.endpoint.as_str()), None).await
                        }
                        AutoKind::ScopeProxy { target, .. } => {
                            probe::check(Some(task.endpoint.as_str()), Some(target)).await
                        }
                        AutoKind::ScopeDirect { target, .. } => {
                            probe::check(None, Some(target)).await
                        }
                    };
                    drop(permit);
                    manager.finish_probe(task, result);
                    manager.wake.notify_one();
                });
            }
        }
        next_due.map(|at| {
            let ms = at.saturating_sub(now).max(0) as u64;
            std::time::Duration::from_millis(ms)
        })
    }

    fn task_valid(&self, task: &AutoTask) -> bool {
        let health = self.lock_health();
        if !health.config.enabled
            || health.config.error.is_some()
            || health.record_error.is_some()
            || health.endpoint_error_active().is_some()
            || health.config_rev != task.config_rev
            || health.config.url != task.endpoint
        {
            return false;
        }
        match &task.kind {
            AutoKind::Endpoint => health.endpoint_temp.as_ref().is_some_and(|et| {
                et.endpoint == task.endpoint
                    && et.inflight
                    && et.generation == task.endpoint_generation
            }),
            AutoKind::ScopeProxy {
                platform,
                purpose,
                target_id,
                target,
            } => {
                if !health.selected(platform)
                    || health.rev(platform, *purpose) != task.scope_rev
                    || health
                        .target_blocks
                        .iter()
                        .any(|b| b.platform == *platform && b.id == *target_id)
                {
                    return false;
                }
                health
                    .scope(platform, *purpose)
                    .and_then(|s| s.targets.get(target_id))
                    .is_some_and(|st| {
                        st.target == *target
                            && st.proxy_inflight == Some(task.token)
                            && (st.unavailable || st.phase.is_some())
                    })
            }
            AutoKind::ScopeDirect {
                platform,
                purpose,
                target_id,
                target,
            } => {
                if !health.selected(platform)
                    || health.rev(platform, *purpose) != task.scope_rev
                    || health
                        .target_blocks
                        .iter()
                        .any(|b| b.platform == *platform && b.id == *target_id)
                {
                    return false;
                }
                health
                    .scope(platform, *purpose)
                    .and_then(|s| s.targets.get(target_id))
                    .is_some_and(|st| {
                        st.target == *target
                            && st.direct_inflight == Some(task.token)
                            && st.unavailable
                    })
            }
        }
    }

    fn cancel_probe(&self, task: &AutoTask) {
        let mut health = self.lock_health();
        match &task.kind {
            AutoKind::Endpoint => {
                if let Some(et) = health
                    .endpoint_temp
                    .as_mut()
                    .filter(|et| et.endpoint == task.endpoint)
                {
                    et.inflight = false;
                }
            }
            AutoKind::ScopeProxy {
                platform,
                purpose,
                target_id,
                ..
            } => {
                if let Some(st) = health
                    .scopes
                    .get_mut(&(platform.clone(), *purpose))
                    .and_then(|scope| scope.targets.get_mut(target_id))
                    .filter(|st| st.proxy_inflight == Some(task.token))
                {
                    st.proxy_inflight = None;
                }
            }
            AutoKind::ScopeDirect {
                platform,
                purpose,
                target_id,
                ..
            } => {
                if let Some(st) = health
                    .scopes
                    .get_mut(&(platform.clone(), *purpose))
                    .and_then(|scope| scope.targets.get_mut(target_id))
                    .filter(|st| st.direct_inflight == Some(task.token))
                {
                    st.direct_inflight = None;
                }
            }
        }
    }
}

impl ProxyManager {
    fn apply_endpoint_error_locked(
        &self,
        health: &mut Health,
        cause: &str,
        now: i64,
        notices: &mut Vec<NoticeCall>,
    ) {
        let cause = health::sanitize_cause(cause);
        let selected_platforms = health.config.platforms.clone();
        for raw in &selected_platforms {
            for pur in Purpose::ALL {
                if health
                    .scope(raw, pur)
                    .is_some_and(|s| s.unavailable_count() > 0)
                {
                    notices.push(NoticeCall::Resolved(raw.clone(), pur));
                }
            }
        }
        health.endpoint_temp = None;
        let generation = health
            .endpoint_error
            .as_ref()
            .map(|e| e.generation.saturating_add(1))
            .unwrap_or(1);
        health.endpoint_error = Some(health::EndpointError {
            endpoint: health.config.url.clone(),
            cause,
            checked_at_ms: now,
            generation,
        });
        for raw in &selected_platforms {
            for pur in Purpose::ALL {
                let scope = health.scope_mut(raw, pur);
                scope.touched = true;
                scope.endpoint_phase = None;
                scope.targets.clear();
                scope.last_target_id = None;
                scope.proxy_ok = false;
                scope.checked_at_ms = Some(now);
                scope.bump();
            }
        }
        let _ = self.persist_locked(health, true);
    }

    fn apply_endpoint_recovery_locked(
        &self,
        health: &mut Health,
        _now: i64,
        _notices: &mut Vec<NoticeCall>,
    ) -> bool {
        let had_temp = health.endpoint_temp.take().is_some();
        let mut changed = had_temp;
        for scope in health.scopes.values_mut() {
            if scope.endpoint_phase.take().is_some() {
                // 只解除共享建连失败并失效基点直连路线；各用途真实状态保留，
                // 未经验证的业务用途保持 unknown，等待实际业务成功再标 proxy。
                scope.bump();
                changed = true;
            }
        }
        changed
    }

    /// 记录目标策略拒绝并把该目标从临时状态转为明确限制；返回是否有持久化变化。
    fn convert_state_to_block_locked(
        &self,
        health: &mut Health,
        platform: &str,
        purpose: Purpose,
        target: &Target,
        now: i64,
        notices: &mut Vec<NoticeCall>,
    ) -> bool {
        let id = health::TargetBlock::make_id(platform, target);
        let added = if let Some(block) = health
            .target_blocks
            .iter_mut()
            .find(|b| b.id == id && b.platform == platform && b.target == *target)
        {
            let added = block.purposes.insert(purpose);
            block.checked_at_ms = now;
            block.generation = block.generation.saturating_add(1);
            added
        } else {
            health.target_blocks.push(health::TargetBlock {
                id: id.clone(),
                platform: platform.to_string(),
                target: target.clone(),
                purposes: std::iter::once(purpose).collect(),
                checked_at_ms: now,
                generation: 1,
            });
            true
        };
        let was_unavailable = health
            .scope(platform, purpose)
            .is_some_and(|s| s.unavailable_count() > 0);
        if let Some(scope) = health.scopes.get_mut(&(platform.to_string(), purpose)) {
            scope.targets.remove(&id);
            scope.blocked_target_id = Some(id.clone());
            scope.last_target_id = Some(id);
            scope.checked_at_ms = Some(now);
            scope.proxy_ok = false;
            scope.last_check_ok = None;
            if was_unavailable && scope.unavailable_count() == 0 {
                notices.push(NoticeCall::Resolved(platform.to_string(), purpose));
            }
        }
        added
    }

    fn finish_probe(&self, task: AutoTask, result: Result<(), Fault>) {
        let now = health::now_ms();
        let mut notices: Vec<NoticeCall> = Vec::new();
        let mut emit_rev: Option<u64> = None;
        {
            let _write_guard = config::WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let mut health = self.lock_health();
            // 清掉本次任务的在途标记；只有仍属于该 token/代次的探测结果才能落地。
            let mut token_matched = false;
            match &task.kind {
                AutoKind::Endpoint => {
                    if let Some(et) = health.endpoint_temp.as_mut().filter(|et| {
                        et.endpoint == task.endpoint && et.generation == task.endpoint_generation
                    }) {
                        et.inflight = false;
                        token_matched = true;
                    }
                }
                AutoKind::ScopeProxy {
                    platform,
                    purpose,
                    target_id,
                    ..
                } => {
                    if let Some(st) = health
                        .scopes
                        .get_mut(&(platform.clone(), *purpose))
                        .and_then(|scope| scope.targets.get_mut(target_id))
                        .filter(|st| st.proxy_inflight == Some(task.token))
                    {
                        st.proxy_inflight = None;
                        token_matched = true;
                    }
                }
                AutoKind::ScopeDirect {
                    platform,
                    purpose,
                    target_id,
                    ..
                } => {
                    if let Some(st) = health
                        .scopes
                        .get_mut(&(platform.clone(), *purpose))
                        .and_then(|scope| scope.targets.get_mut(target_id))
                        .filter(|st| st.direct_inflight == Some(task.token))
                    {
                        st.direct_inflight = None;
                        token_matched = true;
                    }
                }
            }
            if !token_matched {
                return;
            }
            let config_valid = health.config.enabled
                && health.config.error.is_none()
                && health.config.url == task.endpoint
                && health.config_rev == task.config_rev
                && health.record_error.is_none()
                && health.endpoint_error_active().is_none();
            if !config_valid {
                return;
            }
            let mut changed = false;
            match task.kind {
                AutoKind::Endpoint => {
                    let still = health
                        .endpoint_temp
                        .as_ref()
                        .is_some_and(|et| et.endpoint == task.endpoint);
                    if still {
                        match result {
                            Ok(()) => {
                                health.probe_entries.clear();
                                changed = self.apply_endpoint_recovery_locked(
                                    &mut health,
                                    now,
                                    &mut notices,
                                );
                            }
                            Err(Fault::Config(cause)) => {
                                health.probe_entries.clear();
                                self.apply_endpoint_error_locked(
                                    &mut health,
                                    cause,
                                    now,
                                    &mut notices,
                                );
                                changed = true;
                            }
                            Err(_) => {
                                let attempts = health
                                    .endpoint_temp
                                    .as_ref()
                                    .map(|et| et.attempts.saturating_add(1))
                                    .unwrap_or(1);
                                health.jitter_counter = health.jitter_counter.saturating_add(1);
                                let counter = health.jitter_counter;
                                let due = now.saturating_add(health::backoff_ms(
                                    attempts,
                                    now as u64 ^ counter,
                                    counter,
                                ));
                                if let Some(et) = &mut health.endpoint_temp {
                                    et.attempts = attempts;
                                    et.checked_at_ms = now;
                                    et.next_check_ms = due;
                                }
                                changed = true;
                            }
                        }
                    }
                }
                AutoKind::ScopeProxy {
                    platform,
                    purpose,
                    target_id,
                    target,
                } => {
                    let state = health
                        .scope(&platform, purpose)
                        .and_then(|s| s.targets.get(&target_id))
                        .cloned();
                    let valid_scope = health.selected(&platform)
                        && health.rev(&platform, purpose) == task.scope_rev
                        && state.is_some();
                    if let Some(state) = state.filter(|_| valid_scope) {
                        let blocked = health
                            .target_blocks
                            .iter()
                            .any(|b| b.platform == platform && b.id == target_id);
                        if blocked {
                            changed = false;
                        } else {
                            match result {
                                Ok(()) => {
                                    let before = health
                                        .scope(&platform, purpose)
                                        .map(|s| s.unavailable_count())
                                        .unwrap_or(0);
                                    if let Some(scope) =
                                        health.scopes.get_mut(&(platform.clone(), purpose))
                                    {
                                        scope.targets.remove(&target_id);
                                        scope.recovered = scope.recovered.saturating_add(1);
                                        if scope.last_target_id.as_deref()
                                            == Some(target_id.as_str())
                                        {
                                            scope.last_target_id = None;
                                        }
                                        scope.checked_at_ms = Some(now);
                                        scope.proxy_ok = false;
                                        scope.last_check_ok = Some(true);
                                        let after = scope.unavailable_count();
                                        if before > 0 && after == 0 {
                                            notices.push(NoticeCall::Resolved(
                                                platform.clone(),
                                                purpose,
                                            ));
                                        }
                                    }
                                    changed = true;
                                }
                                Err(Fault::Config(cause)) => {
                                    health.probe_entries.clear();
                                    self.apply_endpoint_error_locked(
                                        &mut health,
                                        cause,
                                        now,
                                        &mut notices,
                                    );
                                    changed = true;
                                }
                                Err(Fault::Restricted) => {
                                    let added = self.convert_state_to_block_locked(
                                        &mut health,
                                        &platform,
                                        purpose,
                                        &target,
                                        now,
                                        &mut notices,
                                    );
                                    if added {
                                        let _ = self.persist_locked(&mut health, true);
                                    }
                                    changed = true;
                                }
                                Err(_) => {
                                    let attempts = state.proxy_attempts.saturating_add(1);
                                    health.jitter_counter = health.jitter_counter.saturating_add(1);
                                    let counter = health.jitter_counter;
                                    let due = now.saturating_add(health::backoff_ms(
                                        attempts,
                                        now as u64 ^ counter,
                                        counter,
                                    ));
                                    if let Some(scope) =
                                        health.scopes.get_mut(&(platform.clone(), purpose))
                                    {
                                        if let Some(st) = scope.targets.get_mut(&target_id) {
                                            st.generation = st.generation.saturating_add(1);
                                            st.proxy_attempts = attempts;
                                            st.proxy_due_ms = Some(due);
                                            st.checked_at_ms = now;
                                        }
                                    }
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                AutoKind::ScopeDirect {
                    platform,
                    purpose,
                    target_id,
                    target: _,
                } => {
                    let state = health
                        .scope(&platform, purpose)
                        .and_then(|s| s.targets.get(&target_id))
                        .cloned();
                    let valid_scope = health.selected(&platform)
                        && health.rev(&platform, purpose) == task.scope_rev
                        && state.as_ref().is_some_and(|s| s.unavailable);
                    if let Some(_state) = state.filter(|_| valid_scope) {
                        let blocked = health
                            .target_blocks
                            .iter()
                            .any(|b| b.platform == platform && b.id == target_id);
                        if blocked {
                            changed = false;
                        } else {
                            match result {
                                Ok(()) => {
                                    let before = health
                                        .scope(&platform, purpose)
                                        .map(|s| s.unavailable_count())
                                        .unwrap_or(0);
                                    if let Some(scope) =
                                        health.scopes.get_mut(&(platform.clone(), purpose))
                                    {
                                        if let Some(st) = scope.targets.get_mut(&target_id) {
                                            st.generation = st.generation.saturating_add(1);
                                            st.unavailable = false;
                                            st.phase = Some(health::TempPhase::TemporaryDirect);
                                            st.checked_at_ms = now;
                                            st.direct_due_ms = None;
                                            st.direct_attempts = 0;
                                            st.direct_inflight = None;
                                        }
                                        scope.last_target_id = Some(target_id.clone());
                                        scope.proxy_ok = false;
                                        scope.checked_at_ms = Some(now);
                                        let after = scope.unavailable_count();
                                        if before > 0 && after == 0 {
                                            notices.push(NoticeCall::Resolved(
                                                platform.clone(),
                                                purpose,
                                            ));
                                        }
                                    }
                                    changed = true;
                                }
                                Err(_) => {
                                    let attempts = _state.direct_attempts.saturating_add(1);
                                    health.jitter_counter = health.jitter_counter.saturating_add(1);
                                    let counter = health.jitter_counter;
                                    let due = now.saturating_add(health::backoff_ms(
                                        attempts,
                                        now as u64 ^ counter,
                                        counter,
                                    ));
                                    if let Some(scope) =
                                        health.scopes.get_mut(&(platform.clone(), purpose))
                                    {
                                        if let Some(st) = scope.targets.get_mut(&target_id) {
                                            st.generation = st.generation.saturating_add(1);
                                            st.direct_attempts = attempts;
                                            st.direct_due_ms = Some(due);
                                            st.checked_at_ms = now;
                                            st.direct_inflight = None;
                                        }
                                    }
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            if changed {
                self.advance_revision_locked(&mut health);
                emit_rev = Some(health.revision);
            }
        }
        if let Some(rev) = emit_rev {
            self.emit_changed(rev);
        }
        for call in notices {
            match call {
                NoticeCall::Blocked(platform, purpose) => notice::blocked(&platform, purpose),
                NoticeCall::Resolved(platform, purpose) => notice::resolved(&platform, purpose),
            }
        }
    }
}

// ---- 手动复验（只针对当前生效端点与后端登记的目标，不写草稿/健康以外的状态） ----

#[derive(Clone, Debug)]
struct RecheckTarget {
    platform: String,
    target: Target,
    target_id: String,
    block_generation: Option<u64>,
    block_purposes: Vec<Purpose>,
    state_generations: Vec<(String, Purpose, u64)>,
}

impl ProxyManager {
    /// 仅复验当前生效端点/平台范围内已登记的故障；无效 ID、配置读取错误等直接拒绝。
    pub async fn recheck(
        &self,
        platform: Option<String>,
        target_id: Option<String>,
    ) -> Result<omnirec_ipc::ProxyRuntime, String> {
        let _guard = self.recheck_lock.lock().await;
        let now = health::now_ms();
        let (
            config_rev,
            endpoint,
            config_platforms,
            targets,
            single_target,
            endpoint_error_generation,
            endpoint_temp_generation,
        ) = {
            let health = self.lock_health();
            if health.config.error.is_some() || health.record_error.is_some() || health.write_error
            {
                return Err("代理配置或暂停记录异常，请修复、禁用或更换端点后再试".into());
            }
            if !health.config.enabled || health.config.url.is_empty() {
                return Err("代理未启用，无法重新检测".into());
            }
            if platform
                .as_ref()
                .is_some_and(|p| !health.config.platforms.contains(p))
            {
                return Err("该平台未启用代理或不属于当前生效配置".into());
            }
            let single_target = target_id.is_some();
            let mut list: Vec<RecheckTarget> = Vec::new();
            if let Some(tid) = &target_id {
                let mut found: Option<(String, Target)> = None;
                if let Some(block) = health
                    .target_blocks
                    .iter()
                    .find(|b| b.id == *tid && platform.as_ref().is_none_or(|p| p == &b.platform))
                {
                    found = Some((block.platform.clone(), block.target.clone()));
                }
                if found.is_none() {
                    for ((p, _), scope) in &health.scopes {
                        if platform.as_ref().is_some_and(|want| want != p) {
                            continue;
                        }
                        if let Some(state) = scope.targets.get(tid) {
                            found = Some((p.clone(), state.target.clone()));
                            break;
                        }
                    }
                }
                let Some((p, target)) = found else {
                    return Err("目标标识无效、已解除或不属于当前生效配置".into());
                };
                if health::TargetBlock::make_id(&p, &target) != *tid {
                    return Err("目标标识与当前生效端点不匹配".into());
                }
                list.push(RecheckTarget {
                    platform: p,
                    target,
                    target_id: tid.clone(),
                    block_generation: None,
                    block_purposes: Vec::new(),
                    state_generations: Vec::new(),
                });
            } else {
                let selected: Vec<String> = match &platform {
                    Some(p) => vec![p.clone()],
                    None => health.config.platforms.clone(),
                };
                for block in &health.target_blocks {
                    if selected.iter().any(|p| p == &block.platform) {
                        list.push(RecheckTarget {
                            platform: block.platform.clone(),
                            target: block.target.clone(),
                            target_id: block.id.clone(),
                            block_generation: None,
                            block_purposes: Vec::new(),
                            state_generations: Vec::new(),
                        });
                    }
                }
                for ((p, _), scope) in &health.scopes {
                    if !selected.iter().any(|x| x == p) {
                        continue;
                    }
                    for (tid, state) in &scope.targets {
                        if !list.iter().any(|x| x.platform == *p && x.target_id == *tid) {
                            list.push(RecheckTarget {
                                platform: p.clone(),
                                target: state.target.clone(),
                                target_id: tid.clone(),
                                block_generation: None,
                                block_purposes: Vec::new(),
                                state_generations: Vec::new(),
                            });
                        }
                    }
                }
                list.sort_by(|a, b| {
                    (a.platform.as_str(), a.target_id.as_str())
                        .cmp(&(b.platform.as_str(), b.target_id.as_str()))
                });
                list.dedup_by(|a, b| a.platform == b.platform && a.target_id == b.target_id);
            }
            let mut marked: Vec<RecheckTarget> = Vec::with_capacity(list.len());
            for mut item in list {
                if let Some(block) = health
                    .target_blocks
                    .iter()
                    .find(|b| b.id == item.target_id && b.platform == item.platform)
                {
                    item.block_generation = Some(block.generation);
                    item.block_purposes = block.purposes.iter().copied().collect();
                }
                let platform_name = item.platform.clone();
                item.state_generations = health
                    .scopes
                    .iter()
                    .filter_map(|((p, pur), scope)| {
                        if *p == platform_name {
                            scope
                                .targets
                                .get(&item.target_id)
                                .map(|st| (p.clone(), *pur, st.generation))
                        } else {
                            None
                        }
                    })
                    .collect();
                marked.push(item);
            }
            let endpoint = health.config.url.clone();
            let endpoint_error_generation = health
                .endpoint_error
                .as_ref()
                .filter(|e| e.endpoint == endpoint && health.config.enabled)
                .map(|e| e.generation);
            let endpoint_temp_generation = health
                .endpoint_temp
                .as_ref()
                .filter(|e| e.endpoint == endpoint)
                .map(|e| e.generation);
            (
                health.config_rev,
                endpoint,
                health.config.platforms.clone(),
                marked,
                single_target,
                endpoint_error_generation,
                endpoint_temp_generation,
            )
        };

        let sem = self.probe_sem.clone();
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| "后台运行时不可用，无法重新检测".to_string())?;
        // 端点级复验按平台各自公开无凭据目标执行；结果分别记到各平台 probe 条目，互不代证。
        let mut endpoint_results: Vec<(Option<String>, Result<(), Fault>)> = Vec::new();
        if !single_target {
            let selected: Vec<String> = match &platform {
                Some(p) => vec![p.clone()],
                None => config_platforms.clone(),
            };
            let mut handles = Vec::new();
            for p in selected {
                let target = probe::public_target(&p);
                let sem = sem.clone();
                let ep = endpoint.clone();
                handles.push((
                    p,
                    handle.spawn(async move {
                        let Ok(permit) = sem.acquire().await else {
                            return Err(Fault::Other);
                        };
                        let out = probe::check(Some(ep.as_str()), target.as_ref()).await;
                        drop(permit);
                        out
                    }),
                ));
            }
            for (p, hnd) in handles {
                endpoint_results.push((Some(p), hnd.await.unwrap_or(Err(Fault::Other))));
            }
        }
        let mut target_results: Vec<(RecheckTarget, Result<(), Fault>)> = Vec::new();
        {
            let mut handles = Vec::new();
            for item in targets {
                let sem = sem.clone();
                let ep = endpoint.clone();
                let item_for_task = item.clone();
                handles.push((
                    item,
                    handle.spawn(async move {
                        let Ok(permit) = sem.acquire().await else {
                            return Err(Fault::Other);
                        };
                        let out =
                            probe::check(Some(ep.as_str()), Some(&item_for_task.target)).await;
                        drop(permit);
                        out
                    }),
                ));
            }
            for (item, hnd) in handles {
                target_results.push((item, hnd.await.unwrap_or(Err(Fault::Other))));
            }
        }

        let mut notices: Vec<NoticeCall> = Vec::new();
        let revision: u64;
        {
            let _write_guard = config::WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let mut health = self.lock_health();
            if health.config_rev != config_rev
                || health.config.url != endpoint
                || !health.config.enabled
                || health.config.error.is_some()
                || health.record_error.is_some()
            {
                drop(health);
                return Ok(self.runtime());
            }
            let current_endpoint_error_gen = health
                .endpoint_error
                .as_ref()
                .filter(|e| e.endpoint == endpoint)
                .map(|e| e.generation);
            let current_endpoint_temp_gen = health
                .endpoint_temp
                .as_ref()
                .filter(|e| e.endpoint == endpoint)
                .map(|e| e.generation);
            if current_endpoint_error_gen != endpoint_error_generation
                || current_endpoint_temp_gen != endpoint_temp_generation
            {
                // 复验期间端点级状态被新错误/新故障改变：旧结果全部丢弃，不能解除新暂停。
                drop(health);
                return Ok(self.runtime());
            }
            // 先写入各平台独立的 probe 结果条目，再按需处理端点配置错误/共享恢复。
            if !single_target {
                for (label, result) in &endpoint_results {
                    let Some(p) = label else {
                        continue;
                    };
                    if !config_platforms.iter().any(|x| x == p) {
                        continue;
                    }
                    let outcome = match result {
                        Ok(()) => health::ProbeOutcome::Ok,
                        Err(Fault::Config(cause)) => {
                            health::ProbeOutcome::Config((*cause).to_string())
                        }
                        Err(_) => health::ProbeOutcome::Unknown,
                    };
                    health.probe_entries.insert(
                        p.clone(),
                        health::ProbeRecord {
                            outcome,
                            endpoint: endpoint.clone(),
                            config_rev,
                            checked_at_ms: now,
                        },
                    );
                }
            }
            let endpoint_config_fail: Option<&'static str> =
                endpoint_results.iter().find_map(|(_, r)| match r {
                    Err(Fault::Config(cause)) => Some(*cause),
                    _ => None,
                });
            let target_config_fail: Option<&'static str> =
                target_results.iter().find_map(|(_, r)| match r {
                    Err(Fault::Config(cause)) => Some(*cause),
                    _ => None,
                });
            let any_config_fail = endpoint_config_fail.or(target_config_fail);
            let mut persist_dirty = false;
            if let Some(cause) = any_config_fail {
                // 任一登记项确认配置错误：统一登记端点配置错误，不解除其他暂停。
                self.apply_endpoint_error_locked(&mut health, cause, now, &mut notices);
            } else {
                let endpoint_ok = !single_target && endpoint_results.iter().any(|(_, r)| r.is_ok());
                let endpoint_failed = !single_target
                    && !endpoint_results.is_empty()
                    && !endpoint_results.iter().any(|(_, r)| r.is_ok());
                let mut removed_endpoint_error: Option<health::EndpointError> = None;
                if !single_target {
                    if health.endpoint_error_active().is_some() && endpoint_ok {
                        // 清除端点配置错误只解除暂停政策；业务用途保持 unknown，等待实际成功。
                        removed_endpoint_error = health.endpoint_error.take();
                        for scope in health.scopes.values_mut() {
                            if scope.proxy_ok {
                                scope.proxy_ok = false;
                                scope.last_check_ok = None;
                            }
                        }
                        persist_dirty = true;
                    }
                    if health.endpoint_temp.is_some() && endpoint_ok {
                        let _ = self.apply_endpoint_recovery_locked(&mut health, now, &mut notices);
                    }
                    if let Some(et) = health.endpoint_temp.as_mut().filter(|_| endpoint_failed) {
                        et.checked_at_ms = now;
                        et.generation = et.generation.saturating_add(1);
                    }
                }
                let notices_start = notices.len();
                let mut removed_blocks: Vec<health::TargetBlock> = Vec::new();
                let mut removed_states: Vec<(String, Purpose, String, health::TargetTemp)> =
                    Vec::new();
                let mut cleared_block = false;
                for (item, result) in &target_results {
                    let present_block = health
                        .target_blocks
                        .iter()
                        .any(|b| b.id == item.target_id && b.platform == item.platform);
                    let present_state = health.scopes.iter().any(|((p, _), s)| {
                        *p == item.platform && s.targets.contains_key(&item.target_id)
                    });
                    if !present_block && !present_state {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            let mut cleared_any = false;
                            if let Some(pos) = item.block_generation.and_then(|gen| {
                                health.target_blocks.iter().position(|b| {
                                    b.id == item.target_id
                                        && b.platform == item.platform
                                        && b.generation == gen
                                })
                            }) {
                                removed_blocks.push(health.target_blocks.remove(pos));
                                cleared_block = true;
                                cleared_any = true;
                            }
                            let block_still = health
                                .target_blocks
                                .iter()
                                .any(|b| b.id == item.target_id && b.platform == item.platform);
                            if !block_still {
                                for (p, purpose, gen) in &item.state_generations {
                                    if *p != item.platform {
                                        continue;
                                    }
                                    let key = (p.clone(), *purpose);
                                    let Some(scope) = health.scopes.get_mut(&key) else {
                                        continue;
                                    };
                                    let matches = scope
                                        .targets
                                        .get(&item.target_id)
                                        .is_some_and(|st| st.generation == *gen);
                                    if !matches {
                                        continue;
                                    }
                                    let before = scope.unavailable_count();
                                    if let Some(st) = scope.targets.remove(&item.target_id) {
                                        removed_states.push((
                                            key.0.clone(),
                                            key.1,
                                            item.target_id.clone(),
                                            st,
                                        ));
                                    }
                                    if scope.last_target_id.as_deref()
                                        == Some(item.target_id.as_str())
                                    {
                                        scope.last_target_id = None;
                                    }
                                    if scope.blocked_target_id.as_deref()
                                        == Some(item.target_id.as_str())
                                    {
                                        scope.blocked_target_id = None;
                                    }
                                    scope.checked_at_ms = Some(now);
                                    scope.proxy_ok = false;
                                    if scope.unavailable_count() == 0 {
                                        scope.last_check_ok = Some(true);
                                    }
                                    if before > 0 && scope.unavailable_count() == 0 {
                                        notices.push(NoticeCall::Resolved(
                                            item.platform.clone(),
                                            key.1,
                                        ));
                                    }
                                    cleared_any = true;
                                }
                            }
                            if !cleared_any {
                                // 复验期间该目标出现新错误/新状态：旧结果作废，不清除任何暂停。
                                continue;
                            }
                            for purpose in &item.block_purposes {
                                let key = (item.platform.clone(), *purpose);
                                if let Some(scope) = health.scopes.get_mut(&key) {
                                    scope.touched = true;
                                    scope.checked_at_ms = Some(now);
                                    if scope.unavailable_count() == 0
                                        && scope.temp_target().is_none()
                                    {
                                        scope.proxy_ok = false;
                                        scope.last_check_ok = Some(true);
                                    }
                                }
                            }
                        }
                        Err(Fault::Restricted) => {
                            if let Some(pos) = item.block_generation.and_then(|gen| {
                                health.target_blocks.iter().position(|b| {
                                    b.id == item.target_id
                                        && b.platform == item.platform
                                        && b.generation == gen
                                })
                            }) {
                                let block = &mut health.target_blocks[pos];
                                block.checked_at_ms = now;
                                block.generation = block.generation.saturating_add(1);
                                persist_dirty = true;
                            }
                            let generations = item.state_generations.clone();
                            for (p, purpose, gen) in generations {
                                if p != item.platform {
                                    continue;
                                }
                                let matches = health
                                    .scope(&p, purpose)
                                    .and_then(|s| s.targets.get(&item.target_id))
                                    .is_some_and(|st| st.generation == gen);
                                if matches {
                                    let added = self.convert_state_to_block_locked(
                                        &mut health,
                                        &p,
                                        purpose,
                                        &item.target,
                                        now,
                                        &mut notices,
                                    );
                                    persist_dirty |= added;
                                }
                            }
                        }
                        Err(_) => {
                            // 复验失败保留暂停；只更新仍匹配捕获代次的状态。
                            if let Some(pos) = item.block_generation.and_then(|gen| {
                                health.target_blocks.iter().position(|b| {
                                    b.id == item.target_id
                                        && b.platform == item.platform
                                        && b.generation == gen
                                })
                            }) {
                                health.target_blocks[pos].checked_at_ms = now;
                                persist_dirty = true;
                            }
                            for (p, purpose, gen) in &item.state_generations {
                                let key = (p.clone(), *purpose);
                                if let Some(scope) = health.scopes.get_mut(&key) {
                                    let matched =
                                        scope.targets.get_mut(&item.target_id).is_some_and(|st| {
                                            if st.generation == *gen {
                                                st.checked_at_ms = now;
                                                true
                                            } else {
                                                false
                                            }
                                        });
                                    if matched {
                                        scope.checked_at_ms = Some(now);
                                    }
                                }
                            }
                        }
                    }
                }
                let need_persist = persist_dirty
                    || cleared_block
                    || removed_endpoint_error.is_some()
                    || health.write_error;
                let committed = !need_persist || self.persist_locked(&mut health, true);
                if committed {
                    // 只有解除记录成功落库才允许任务恢复。单个目标恢复不会换出口。
                    if removed_endpoint_error.is_some() {
                        for p in &config_platforms {
                            for purpose in Purpose::ALL {
                                let scope = health.scope_mut(p, purpose);
                                scope.recovered = scope.recovered.saturating_add(1);
                            }
                        }
                    } else {
                        for block in &removed_blocks {
                            for purpose in &block.purposes {
                                let scope = health.scope_mut(&block.platform, *purpose);
                                scope.recovered = scope.recovered.saturating_add(1);
                            }
                        }
                        for (p, purpose, _, _) in &removed_states {
                            let scope = health.scope_mut(p, *purpose);
                            scope.recovered = scope.recovered.saturating_add(1);
                        }
                    }
                } else {
                    // 写入失败停留暂停：恢复本次解除的限制/端点错误，丢弃恢复通知。
                    if let Some(err) = removed_endpoint_error {
                        health.endpoint_error = Some(err);
                    }
                    if cleared_block {
                        health.target_blocks.extend(removed_blocks);
                        for (p, purpose, tid, st) in removed_states {
                            health.scope_mut(&p, purpose).targets.insert(tid, st);
                        }
                        notices.truncate(notices_start);
                    }
                }
            }
            self.advance_revision_locked(&mut health);
            revision = health.revision;
        }
        self.emit_changed(revision);
        for call in notices {
            match call {
                NoticeCall::Blocked(p, purpose) => notice::blocked(&p, purpose),
                NoticeCall::Resolved(p, purpose) => notice::resolved(&p, purpose),
            }
        }
        Ok(self.runtime())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_manager(url: &str) -> Arc<ProxyManager> {
        ProxyManager::new(
            None,
            ProxyConfig {
                enabled: true,
                url: url.to_string(),
                platforms: vec!["bilibili".into()],
                error: None,
            },
        )
    }

    fn target(raw: &str) -> Target {
        Target::from_url(&url::Url::parse(raw).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn recheck_wakes_affected_waiters_only_after_recovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = enabled_manager(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            for response in [
                "403 Forbidden",
                "200 Connection Established",
                "200 Connection Established",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    assert!(header.len() < 4096);
                    header.push(stream.read_u8().await.unwrap());
                }
                assert!(header.starts_with(b"CONNECT "));
                stream
                    .write_all(format!("HTTP/1.1 {response}\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let p = "bilibili";
        let cdn = target("https://example.com/live");
        let other = target("https://other.example.com/live");
        let active = manager.route(p, Purpose::Media, Some(&other)).unwrap();
        let denied = manager.route(p, Purpose::Media, Some(&cdn)).unwrap();
        manager
            .failed(&denied, &cdn, Fault::Restricted)
            .unwrap_err();
        let id = health::TargetBlock::make_id(p, &cdn);
        let media = manager.wait_revision(p, Purpose::Media);
        let danmaku = manager.wait_revision(p, Purpose::Danmaku);
        manager
            .recheck(Some(p.into()), Some(id.clone()))
            .await
            .unwrap();
        assert_eq!(manager.wait_revision(p, Purpose::Media), media);
        assert!(manager.route(p, Purpose::Media, Some(&cdn)).is_err());
        manager.recheck(Some(p.into()), Some(id)).await.unwrap();
        assert!(manager.wait_revision(p, Purpose::Media) > media);
        assert_eq!(manager.wait_revision(p, Purpose::Danmaku), danmaku);
        assert!(manager.current(&active));
        let fixed = manager.route(p, Purpose::Media, Some(&cdn)).unwrap();
        assert!(!fixed.direct);
        manager
            .failed(&fixed, &cdn, Fault::Config("proxy_auth"))
            .unwrap_err();
        let paused = Purpose::ALL.map(|purpose| manager.wait_revision(p, purpose));
        manager.recheck(None, None).await.unwrap();
        for (purpose, rev) in Purpose::ALL.into_iter().zip(paused) {
            assert!(manager.wait_revision(p, purpose) > rev);
            assert!(!manager.route(p, purpose, None).unwrap().direct);
            assert_eq!(manager.wait_revision("huya", purpose), 0);
        }
        server.await.unwrap();
    }

    #[test]
    fn target_temp_failure_keeps_same_purpose_other_candidate_on_proxy() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://a.cdn.example/live.flv");
        let b = target("https://b.cdn.example/live.flv");

        let route_b_before = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(!route_b_before.direct);
        assert!(manager.current(&route_b_before));

        let route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert!(!route_a.direct);
        let direct_a = manager
            .failed(&route_a, &a, Fault::TemporaryTarget)
            .expect("目标级临时失败应允许该目标一次安全直连");
        assert!(direct_a.direct);
        assert_eq!(direct_a.endpoint.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(manager.current(&direct_a));

        // 同一用途下健康的 B 仍走代理，之前取得的 B 路由也保持有效。
        assert!(manager.current(&route_b_before));
        let route_b = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(!route_b.direct);
        assert_eq!(route_b.endpoint.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(manager.current(&route_b));
        assert!(manager.check_target(&route_b, &b).is_ok());

        // broker 未传 target 的取流路线是真实代理路线，可通过 current/check_target。
        let route_none = manager.route("bilibili", Purpose::Stream, None).unwrap();
        assert!(!route_none.direct);
        assert_eq!(
            route_none.endpoint.as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert!(manager.current(&route_none));
        assert!(manager.check_target(&route_none, &b).is_ok());

        // 指定 A 时仍给出该目标的临时直连路线；再次失败才登记该目标双路阻断。
        let route_a_again = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert!(route_a_again.direct);
        let blocked = manager
            .failed(&route_a_again, &a, Fault::TemporaryTarget)
            .unwrap_err();
        assert_eq!(blocked.code, "proxy_unavailable");

        // A 双路阻断不扩散到同用途其他候选或未指定目标的真实路线。
        let route_b_after = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(!route_b_after.direct);
        assert!(manager.current(&route_b_after));
        assert!(manager.check_target(&route_b_after, &b).is_ok());
        let route_none_after = manager.route("bilibili", Purpose::Stream, None).unwrap();
        assert!(!route_none_after.direct);
        assert!(manager.current(&route_none_after));

        let blocked_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap_err();
        assert_eq!(blocked_a.code, "proxy_unavailable");

        let runtime = manager.runtime();
        let entry = runtime
            .entries
            .iter()
            .find(|e| e.platform == "bilibili" && e.purpose == "stream")
            .expect("应按用途展示目标级阻断");
        assert_eq!(entry.state, "unavailable");
        assert_eq!(entry.code.as_deref(), Some("proxy_unavailable"));
        assert_eq!(entry.host.as_deref(), Some(a.host.as_str()));
        assert_eq!(entry.port, Some(a.port));
        assert!(entry.target_id.is_some());
    }

    #[test]
    fn restricted_target_is_blocked_even_on_temporary_direct_route() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://restricted.cdn.example/live.flv");
        let b = target("https://healthy.cdn.example/live.flv");

        let route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        let blocked = manager.failed(&route_a, &a, Fault::Restricted).unwrap_err();
        assert_eq!(blocked.code, "proxy_restricted");

        // 同用途的健康候选在限制后继续走代理并通过新请求检查。
        let route_b_before = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(!route_b_before.direct);
        assert!(manager.current(&route_b_before));
        assert!(manager.check_target(&route_b_before, &b).is_ok());

        // B 进入临时直连；受限目标 A 在直连路线/旧会话复核下仍被优先阻断。
        let direct_b = manager
            .failed(&route_b_before, &b, Fault::TemporaryTarget)
            .unwrap();
        assert!(direct_b.direct);
        assert!(manager.current(&direct_b));
        assert!(manager.check_target(&direct_b, &b).is_ok());
        assert_eq!(
            manager.check_target(&direct_b, &a).unwrap_err().code,
            "proxy_restricted"
        );
        assert_eq!(
            manager
                .check_session_target(&direct_b, &a)
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&a))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        let direct_b_again = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(direct_b_again.direct);

        // 未传目标时仍允许继续过滤候选（broker 取流需要真实路由）。
        let route_none = manager.route("bilibili", Purpose::Stream, None).unwrap();
        assert!(!route_none.direct);
        assert!(manager.current(&route_none));
        assert!(manager.check_target(&route_none, &b).is_ok());
        assert_eq!(
            manager
                .check_session_target(&route_none, &a)
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
    }

    #[test]
    fn old_session_survives_address_change_but_new_route_is_stale() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let b = target("https://healthy.cdn.example/live.flv");
        let old_route = manager.route("bilibili", Purpose::Media, Some(&b)).unwrap();
        assert!(manager.current(&old_route));

        manager.apply(ProxyConfig {
            enabled: true,
            url: "http://127.0.0.1:7891".into(),
            platforms: vec!["bilibili".into()],
            error: None,
        });
        assert!(!manager.current(&old_route));
        assert_eq!(
            manager.check_target(&old_route, &b).unwrap_err().code,
            "proxy_stale"
        );
        // 旧 HLS 会话在下一片仍可继续原出口。
        assert!(manager.check_session_target(&old_route, &b).is_ok());

        // 新端点上的目标限制只阻断匹配该端点的会话，旧端点稳定会话不被切断。
        let a = target("https://restricted.cdn.example/live.flv");
        let new_route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert_eq!(
            manager
                .failed(&new_route_a, &a, Fault::Restricted)
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        assert!(manager.check_session_target(&old_route, &a).is_ok());
        let new_route = manager.route("bilibili", Purpose::Media, Some(&b)).unwrap();
        assert!(manager.current(&new_route));
        assert!(manager.check_target(&new_route, &b).is_ok());
        assert!(manager.check_session_target(&new_route, &a).is_err());
    }

    #[test]
    fn corrupt_or_versionless_block_record_blocks_current_scope_until_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("proxy-blocks.db");
        let db = Arc::new(Db::open(&db_path).unwrap());
        db.set_proxy_blocks("{not-valid-json").unwrap();
        let manager = ProxyManager::new(
            Some(db.clone()),
            ProxyConfig {
                enabled: true,
                url: "http://127.0.0.1:7890".into(),
                platforms: vec!["bilibili".into()],
                error: None,
            },
        );
        let runtime = manager.runtime();
        assert_eq!(runtime.error.as_deref(), Some("unreadable"));
        assert!(runtime
            .entries
            .iter()
            .any(|e| e.state == "config_error" && e.code.as_deref() == Some("proxy_config")));
        let b = target("https://healthy.cdn.example/live.flv");
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&b))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        // 未勾选平台不受影响，仍是普通直连。
        let direct = manager.route("douyu", Purpose::Stream, Some(&b)).unwrap();
        assert!(direct.direct && direct.endpoint.is_none());

        // 禁用或换端点允许修复，并写出有效的显式空记录。
        manager.apply(ProxyConfig {
            enabled: false,
            url: "http://127.0.0.1:7890".into(),
            platforms: vec!["bilibili".into()],
            error: None,
        });
        let runtime = manager.runtime();
        assert!(runtime.error.is_none());
        let rec = manager
            .route("bilibili", Purpose::Stream, Some(&b))
            .unwrap();
        assert!(rec.direct && rec.endpoint.is_none());
        let stored = db.proxy_blocks().unwrap().expect("应写显式空记录");
        let parsed: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(parsed["version"].as_u64(), Some(1));
        assert_eq!(parsed["targets"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["endpoint"].as_str(), Some("http://127.0.0.1:7890"));
    }

    #[test]
    fn valid_record_for_other_endpoint_is_ignored_but_matching_restores_target_block() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("proxy-blocks-restore.db");
        let db = Arc::new(Db::open(&db_path).unwrap());
        let record = serde_json::json!({
            "version": 1,
            "endpoint": "http://127.0.0.1:7890",
            "endpoint_error": null,
            "targets": [{
                "platform": "bilibili",
                "target": {"host": "restricted.cdn.example", "port": 443, "tunnel": true},
                "purposes": ["stream"],
                "checked_at_ms": 1234
            }]
        });
        db.set_proxy_blocks(&record.to_string()).unwrap();
        let manager = ProxyManager::new(
            Some(db.clone()),
            ProxyConfig {
                enabled: true,
                url: "http://127.0.0.1:7891".into(),
                platforms: vec!["bilibili".into()],
                error: None,
            },
        );
        // 不同端点：有效记录安全忽略，不误暂停。
        let a = target("https://restricted.cdn.example/live.flv");
        assert!(manager.runtime().error.is_none());
        assert!(manager.route("bilibili", Purpose::Stream, Some(&a)).is_ok());

        let manager = ProxyManager::new(
            Some(db.clone()),
            ProxyConfig {
                enabled: true,
                url: "http://127.0.0.1:7890".into(),
                platforms: vec!["bilibili".into()],
                error: None,
            },
        );
        let entries = manager.runtime().entries;
        let restricted = entries
            .iter()
            .find(|e| e.purpose == "stream")
            .expect("应恢复目标限制");
        assert_eq!(restricted.state, "restricted");
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&a))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        // 跨用途目标限制：视频用途同样命中同一受限目标，但其他候选仍可代理。
        let b = target("https://healthy.cdn.example/live.flv");
        assert_eq!(
            manager
                .route("bilibili", Purpose::Media, Some(&a))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        let media_b = manager.route("bilibili", Purpose::Media, Some(&b)).unwrap();
        assert!(!media_b.direct && manager.current(&media_b));
    }
    #[test]
    fn recovery_without_business_success_stays_unknown_until_success() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://a.cdn.example/live.flv");
        let route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        let _direct = manager
            .failed(&route_a, &a, Fault::TemporaryEndpoint)
            .unwrap();
        let cfg_rev = manager.lock_health().config_rev;
        let endpoint_gen = manager
            .lock_health()
            .endpoint_temp
            .as_ref()
            .map(|e| e.generation)
            .unwrap();
        manager.finish_probe(
            super::AutoTask {
                config_rev: cfg_rev,
                endpoint: "http://127.0.0.1:7890".into(),
                scope_rev: 0,
                token: 1,
                endpoint_generation: endpoint_gen,
                kind: super::AutoKind::Endpoint,
            },
            Ok(()),
        );
        let runtime = manager.runtime();
        let stream = runtime
            .entries
            .iter()
            .find(|e| e.purpose == "stream")
            .unwrap();
        assert_eq!(stream.state, "unknown", "端点复验成功不等于业务已验证");
        assert!(
            stream.code.is_none(),
            "共享端点恢复不能给业务用途写可用原因"
        );
        assert!(stream.checked_at_ms.is_some());
        assert!(manager.lock_health().endpoint_temp.is_none());

        // 只有真实业务成功才标记该用途代理可用。
        let proxy_route = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert!(!proxy_route.direct);
        manager.success(&proxy_route, &a);
        let stream = manager
            .runtime()
            .entries
            .into_iter()
            .find(|e| e.purpose == "stream")
            .unwrap();
        assert_eq!(stream.state, "proxy");
        assert!(stream.code.is_none());
    }

    #[test]
    fn target_temp_probe_recovery_stays_unknown_until_business_success() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://a.cdn.example/live.flv");
        let route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        let _direct = manager
            .failed(&route_a, &a, Fault::TemporaryTarget)
            .unwrap();
        let (cfg_rev, scope_rev, token) = {
            let mut health = manager.lock_health();
            let target_id = health::TargetBlock::make_id("bilibili", &a);
            let st = health
                .scope_mut("bilibili", Purpose::Stream)
                .targets
                .get_mut(&target_id)
                .unwrap();
            st.proxy_inflight = Some(77);
            (
                health.config_rev,
                health.rev("bilibili", Purpose::Stream),
                77,
            )
        };
        manager.finish_probe(
            super::AutoTask {
                config_rev: cfg_rev,
                endpoint: "http://127.0.0.1:7890".into(),
                scope_rev,
                token,
                endpoint_generation: 0,
                kind: super::AutoKind::ScopeProxy {
                    platform: "bilibili".into(),
                    purpose: Purpose::Stream,
                    target_id: health::TargetBlock::make_id("bilibili", &a),
                    target: a.clone(),
                },
            },
            Ok(()),
        );
        let stream = manager
            .runtime()
            .entries
            .into_iter()
            .find(|e| e.purpose == "stream")
            .unwrap();
        assert_eq!(stream.state, "unknown");
        assert_eq!(stream.code.as_deref(), Some("ok"));
        assert!(manager.route("bilibili", Purpose::Stream, Some(&a)).is_ok());
        let proxy_route = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert!(!proxy_route.direct);
        manager.success(&proxy_route, &a);
        let stream = manager
            .runtime()
            .entries
            .into_iter()
            .find(|e| e.purpose == "stream")
            .unwrap();
        assert_eq!(stream.state, "proxy");
    }

    #[test]
    fn snapshot_config_error_shows_specific_cause_for_unvisited_purposes() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://a.cdn.example/live.flv");
        let route_a = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert_eq!(
            manager
                .failed(&route_a, &a, Fault::Config("proxy_auth"))
                .unwrap_err()
                .code,
            "proxy_config",
            "路由错误码保持稳定"
        );
        let runtime = manager.runtime();
        let errors: Vec<_> = runtime
            .entries
            .iter()
            .filter(|e| e.state == "config_error")
            .collect();
        assert_eq!(errors.len(), Purpose::ALL.len());
        assert!(errors
            .iter()
            .all(|e| e.code.as_deref() == Some("proxy_auth")));
        assert_eq!(
            manager
                .route("bilibili", Purpose::Media, Some(&a))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        // 再次失败保持细分原因；禁用后普通直连不受影响。
        manager.apply(ProxyConfig {
            enabled: false,
            url: "http://127.0.0.1:7890".into(),
            platforms: vec!["bilibili".into()],
            error: None,
        });
        let direct = manager
            .route("bilibili", Purpose::Stream, Some(&a))
            .unwrap();
        assert!(direct.direct && direct.endpoint.is_none());
    }

    #[test]
    fn runtime_lists_every_restricted_target_without_double_counting_connections() {
        let manager = enabled_manager("http://127.0.0.1:7890");
        let a = target("https://a.cdn.example/live.flv");
        let b = target("https://b.cdn.example/live.flv");
        for t in [&a, &b] {
            let route = manager.route("bilibili", Purpose::Stream, Some(t)).unwrap();
            assert_eq!(
                manager
                    .failed(&route, t, Fault::Restricted)
                    .unwrap_err()
                    .code,
                "proxy_restricted"
            );
        }
        let lease_route = manager.route("bilibili", Purpose::Stream, None).unwrap();
        let _lease = manager.active(&lease_route);
        let runtime = manager.runtime();
        let restricted: Vec<_> = runtime
            .entries
            .iter()
            .filter(|e| {
                e.platform == "bilibili" && e.purpose == "stream" && e.state == "restricted"
            })
            .collect();
        assert_eq!(restricted.len(), 2, "同一用途的两个受限目标都应列出");
        let ids: Vec<_> = restricted
            .iter()
            .filter_map(|e| e.target_id.as_deref())
            .collect();
        let id_a = health::TargetBlock::make_id("bilibili", &a);
        let id_b = health::TargetBlock::make_id("bilibili", &b);
        assert!(ids.contains(&id_a.as_str()));
        assert!(ids.contains(&id_b.as_str()));
        let proxy_total: u32 = restricted.iter().map(|e| e.active_proxy).sum();
        let old_total: u32 = restricted.iter().map(|e| e.active_old).sum();
        assert_eq!(proxy_total, 1, "连接数只在主运行项计一次");
        assert_eq!(old_total, 0);
    }

    #[test]
    fn probe_entries_are_per_platform_and_do_not_mark_business_purposes_proxy() {
        let manager = ProxyManager::new(
            None,
            ProxyConfig {
                enabled: true,
                url: "http://127.0.0.1:7890".into(),
                platforms: vec!["bilibili".into(), "douyu".into()],
                error: None,
            },
        );
        {
            let mut health = manager.lock_health();
            let rev = health.config_rev;
            health.probe_entries.insert(
                "bilibili".into(),
                health::ProbeRecord {
                    outcome: health::ProbeOutcome::Ok,
                    endpoint: "http://127.0.0.1:7890".into(),
                    config_rev: rev,
                    checked_at_ms: 1000,
                },
            );
            health.probe_entries.insert(
                "douyu".into(),
                health::ProbeRecord {
                    outcome: health::ProbeOutcome::Unknown,
                    endpoint: "http://127.0.0.1:7890".into(),
                    config_rev: rev,
                    checked_at_ms: 1001,
                },
            );
        }
        let runtime = manager.runtime();
        let probe_bili = runtime
            .entries
            .iter()
            .find(|e| e.platform == "bilibili" && e.purpose == "probe")
            .unwrap();
        assert_eq!(probe_bili.state, "proxy");
        assert!(probe_bili.code.is_none());
        let probe_douyu = runtime
            .entries
            .iter()
            .find(|e| e.platform == "douyu" && e.purpose == "probe")
            .unwrap();
        assert_eq!(probe_douyu.state, "unknown");
        assert_eq!(probe_douyu.code.as_deref(), Some("proxy_unknown"));
        // 公开目标探测结果不生成/冒充任何业务用途的“代理可用”。
        assert!(!runtime
            .entries
            .iter()
            .any(|e| e.purpose != "probe" && e.state == "proxy"));
    }

    fn proxy_config(platforms: &[&str]) -> ProxyConfig {
        ProxyConfig {
            enabled: true,
            url: "http://127.0.0.1:7890".into(),
            platforms: platforms.iter().map(|p| (*p).to_string()).collect(),
            error: None,
        }
    }

    fn proxy_record(endpoint: &str, targets: serde_json::Value) -> String {
        serde_json::json!({
            "version": 1,
            "endpoint": endpoint,
            "endpoint_error": null,
            "targets": targets,
        })
        .to_string()
    }

    #[test]
    fn corrupt_single_platform_target_recovers_after_uncheck_recheck_for_old_and_new_manager() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("f6-single.db")).unwrap());
        let record = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([{
                "platform": "douyu",
                "target": {"host": "stream.douyu.example", "port": 0, "tunnel": true},
                "purposes": ["stream"],
                "checked_at_ms": 1234
            }]),
        );
        db.set_proxy_blocks(&record).unwrap();
        let both = proxy_config(&["bilibili", "douyu"]);
        let manager = ProxyManager::new(Some(db.clone()), both.clone());
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        let douyu = Target {
            host: "stream.douyu.example".into(),
            port: 443,
            tunnel: true,
        };
        let bili = target("https://healthy.cdn.example/live.flv");
        assert_eq!(
            manager
                .route("douyu", Purpose::Stream, Some(&douyu))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        let bili_route = manager
            .route("bilibili", Purpose::Stream, Some(&bili))
            .unwrap();
        assert!(!bili_route.direct && manager.current(&bili_route));

        // 相同配置重复发布（类似无关偏好保存）不能覆盖损坏记录或伪装恢复。
        manager.apply(both.clone());
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some(record.as_str()));
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));

        let bili_only = proxy_config(&["bilibili"]);
        manager.apply(bili_only.clone());
        assert_eq!(manager.runtime().error, None);
        let stored = db
            .proxy_blocks()
            .unwrap()
            .expect("应写出修复后的显式空记录");
        let parsed: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(parsed["version"].as_u64(), Some(1));
        assert_eq!(parsed["endpoint"].as_str(), Some("http://127.0.0.1:7890"));
        assert_eq!(parsed["targets"].as_array().unwrap().len(), 0);
        let bili_route = manager
            .route("bilibili", Purpose::Stream, Some(&bili))
            .unwrap();
        assert!(!bili_route.direct && manager.current(&bili_route));
        let douyu_direct = manager
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(douyu_direct.direct && douyu_direct.endpoint.is_none());

        // 重新勾选斗鱼：当前管理器恢复，不再沿用旧的损坏范围错误。
        manager.apply(both.clone());
        assert_eq!(manager.runtime().error, None);
        let douyu_route = manager
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(!douyu_route.direct && manager.current(&douyu_route));
        assert_eq!(
            douyu_route.endpoint.as_deref(),
            Some("http://127.0.0.1:7890")
        );

        // 从同一已重写数据库新建管理器同样恢复。
        let reloaded = ProxyManager::new(Some(db.clone()), both);
        assert_eq!(reloaded.runtime().error, None);
        let douyu_reloaded = reloaded
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(!douyu_reloaded.direct && reloaded.current(&douyu_reloaded));
        let bili_reloaded = reloaded
            .route("bilibili", Purpose::Stream, Some(&bili))
            .unwrap();
        assert!(!bili_reloaded.direct && reloaded.current(&bili_reloaded));
    }

    #[test]
    fn same_endpoint_uncheck_keeps_other_platform_valid_target_restriction() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("f6-keep-other.db")).unwrap());
        let record = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([
                {
                    "platform": "bilibili",
                    "target": {"host": "restricted.cdn.example", "port": 443, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 1111
                },
                {
                    "platform": "douyu",
                    "target": {"host": "stream.douyu.example", "port": 0, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 2222
                }
            ]),
        );
        db.set_proxy_blocks(&record).unwrap();
        let manager = ProxyManager::new(Some(db.clone()), proxy_config(&["bilibili", "douyu"]));
        let restricted = target("https://restricted.cdn.example/live.flv");
        let healthy = target("https://healthy.cdn.example/live.flv");
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );

        let bili_only = proxy_config(&["bilibili"]);
        manager.apply(bili_only.clone());
        assert_eq!(manager.runtime().error, None);
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted",
            "取消勾选斗鱼不得清除 B 站仍有效的限制"
        );
        let healthy_route = manager
            .route("bilibili", Purpose::Stream, Some(&healthy))
            .unwrap();
        assert!(!healthy_route.direct && manager.current(&healthy_route));
        let stored = db.proxy_blocks().unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let targets = parsed["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["platform"].as_str(), Some("bilibili"));

        let reloaded = ProxyManager::new(Some(db.clone()), bili_only);
        assert_eq!(reloaded.runtime().error, None);
        assert_eq!(
            reloaded
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
    }

    #[test]
    fn unreadable_unknown_scope_and_read_failure_are_not_overwritten_by_selection_apply() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt_db = Arc::new(Db::open(&dir.path().join("f6-unknown.db")).unwrap());
        corrupt_db.set_proxy_blocks("{not-valid-json").unwrap();
        let manager = ProxyManager::new(
            Some(corrupt_db.clone()),
            proxy_config(&["bilibili", "douyu"]),
        );
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        let bili = target("https://healthy.cdn.example/live.flv");
        let bili_only = proxy_config(&["bilibili"]);
        manager.apply(bili_only.clone());
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        assert_eq!(
            corrupt_db.proxy_blocks().unwrap().as_deref(),
            Some("{not-valid-json"),
            "范围不明的损坏记录不能被自动持久化的空状态覆盖"
        );
        manager.apply(proxy_config(&["bilibili", "douyu"]));
        assert_eq!(
            corrupt_db.proxy_blocks().unwrap().as_deref(),
            Some("{not-valid-json")
        );

        // 读取暂停记录失败按未知范围保守暂停；恢复表后可读也不能被自动空写覆盖。
        let read_db = Arc::new(Db::open(&dir.path().join("f6-read-fail.db")).unwrap());
        let original = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([{
                "platform": "bilibili",
                "target": {"host": "restricted.cdn.example", "port": 443, "tunnel": true},
                "purposes": ["stream"],
                "checked_at_ms": 3333
            }]),
        );
        read_db.set_proxy_blocks(&original).unwrap();
        read_db
            .exec_batch_for_test(
                "ALTER TABLE proxy_block_state RENAME TO proxy_block_state_offline;",
            )
            .unwrap();
        let read_failed =
            ProxyManager::new(Some(read_db.clone()), proxy_config(&["bilibili", "douyu"]));
        assert_eq!(read_failed.runtime().error.as_deref(), Some("storage"));
        assert_eq!(
            read_failed
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        read_db
            .exec_batch_for_test(
                "ALTER TABLE proxy_block_state_offline RENAME TO proxy_block_state;",
            )
            .unwrap();
        read_failed.apply(bili_only.clone());
        assert_eq!(read_failed.runtime().error.as_deref(), Some("storage"));
        assert_eq!(
            read_db.proxy_blocks().unwrap().as_deref(),
            Some(original.as_str())
        );
        assert_eq!(
            read_failed
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );

        // 明确停用属于显式修复：持久化成功后才清除存储错误并写有效空记录。
        read_failed.apply(ProxyConfig {
            enabled: false,
            url: "http://127.0.0.1:7890".into(),
            platforms: vec!["bilibili".into()],
            error: None,
        });
        assert_eq!(read_failed.runtime().error, None);
        let stored: serde_json::Value =
            serde_json::from_str(&read_db.proxy_blocks().unwrap().unwrap()).unwrap();
        assert_eq!(stored["targets"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn write_failure_keeps_scoped_error_and_is_not_expanded_then_retry_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("f6-write-fail.db")).unwrap());
        let record = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([
                {
                    "platform": "bilibili",
                    "target": {"host": "restricted.cdn.example", "port": 443, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 4444
                },
                {
                    "platform": "douyu",
                    "target": {"host": "stream.douyu.example", "port": 0, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 5555
                }
            ]),
        );
        db.set_proxy_blocks(&record).unwrap();
        let manager = ProxyManager::new(Some(db.clone()), proxy_config(&["bilibili", "douyu"]));
        let restricted = target("https://restricted.cdn.example/live.flv");
        let healthy = target("https://healthy.cdn.example/live.flv");
        db.exec_batch_for_test(
            "CREATE TRIGGER fail_proxy_blocks_insert BEFORE INSERT ON proxy_block_state BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
        db.exec_batch_for_test(
            "CREATE TRIGGER fail_proxy_blocks_update BEFORE UPDATE ON proxy_block_state BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();

        let bili_only = proxy_config(&["bilibili"]);
        manager.apply(bili_only.clone());
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        assert!(manager.lock_health().write_error);
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        let healthy_route = manager
            .route("bilibili", Purpose::Stream, Some(&healthy))
            .unwrap();
        assert!(
            !healthy_route.direct && manager.current(&healthy_route),
            "斗鱼的已知范围写库失败不得扩大为 B 站配置错误"
        );
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some(record.as_str()));

        db.exec_batch_for_test("DROP TRIGGER fail_proxy_blocks_insert;")
            .unwrap();
        db.exec_batch_for_test("DROP TRIGGER fail_proxy_blocks_update;")
            .unwrap();
        // 数据目录/写权限修复后，显式重试同一生效配置应完成持久化并清除对应错误。
        manager.apply(bili_only.clone());
        assert_eq!(manager.runtime().error, None);
        assert!(!manager.lock_health().write_error);
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        let healthy_route = manager
            .route("bilibili", Purpose::Stream, Some(&healthy))
            .unwrap();
        assert!(!healthy_route.direct && manager.current(&healthy_route));
        let stored: serde_json::Value =
            serde_json::from_str(&db.proxy_blocks().unwrap().unwrap()).unwrap();
        let targets = stored["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["platform"].as_str(), Some("bilibili"));

        let both = proxy_config(&["bilibili", "douyu"]);
        manager.apply(both.clone());
        assert_eq!(manager.runtime().error, None);
        let douyu = Target {
            host: "stream.douyu.example".into(),
            port: 443,
            tunnel: true,
        };
        let douyu_route = manager
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(!douyu_route.direct && manager.current(&douyu_route));
        let reloaded = ProxyManager::new(Some(db.clone()), both);
        assert_eq!(reloaded.runtime().error, None);
        assert!(
            !reloaded
                .route("douyu", Purpose::Stream, Some(&douyu))
                .unwrap()
                .direct
        );
        assert_eq!(
            reloaded
                .route("bilibili", Purpose::Stream, Some(&restricted))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
    }

    #[test]
    fn two_bad_records_cancel_one_preserves_other_and_reselect_recovers_canceled() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("f6-two-bad.db")).unwrap());
        let record = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([
                {
                    "platform": "bilibili",
                    "target": {"host": "bad.bili.example", "port": 0, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 11
                },
                {
                    "platform": "douyu",
                    "target": {"host": "bad.douyu.example", "port": 0, "tunnel": true},
                    "purposes": ["stream"],
                    "checked_at_ms": 22
                }
            ]),
        );
        db.set_proxy_blocks(&record).unwrap();
        let both = proxy_config(&["bilibili", "douyu"]);
        let manager = ProxyManager::new(Some(db.clone()), both.clone());
        let bili = target("https://healthy.bili.example/live.flv");
        let douyu = Target {
            host: "bad.douyu.example".into(),
            port: 443,
            tunnel: true,
        };
        manager.apply(proxy_config(&["bilibili"]));
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        let stored: serde_json::Value =
            serde_json::from_str(&db.proxy_blocks().unwrap().unwrap()).unwrap();
        let targets = stored["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["platform"].as_str(), Some("bilibili"));
        assert_eq!(targets[0]["target"]["port"].as_u64(), Some(0));

        // 重新勾选已取消的斗鱼：该平台恢复，未修复的 B 站损坏仍保留且重载一致。
        manager.apply(both.clone());
        let douyu_route = manager
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(!douyu_route.direct && manager.current(&douyu_route));
        assert_eq!(
            manager
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );
        let reloaded = ProxyManager::new(Some(db.clone()), both);
        assert_eq!(reloaded.runtime().error.as_deref(), Some("unreadable"));
        let douyu_route = reloaded
            .route("douyu", Purpose::Stream, Some(&douyu))
            .unwrap();
        assert!(!douyu_route.direct && reloaded.current(&douyu_route));
        assert_eq!(
            reloaded
                .route("bilibili", Purpose::Stream, Some(&bili))
                .unwrap_err()
                .code,
            "proxy_config"
        );
    }

    #[test]
    fn persisting_another_platform_restriction_keeps_the_unrepaired_record() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("scoped.db")).unwrap());
        let cfg = proxy_config(&["bilibili", "douyu"]);
        db.set_proxy_blocks(&proxy_record(&cfg.url,serde_json::json!([{
            "platform": "douyu", "target": {"host":"bad.example", "port":0, "tunnel":true}, "purposes":["stream"]
        }]))).unwrap();
        let manager = ProxyManager::new(Some(db.clone()), cfg.clone());
        let cdn = target("https://restricted.example/room.flv");
        let route = manager
            .route("bilibili", Purpose::Stream, Some(&cdn))
            .unwrap();
        assert_eq!(
            manager
                .failed(&route, &cdn, Fault::Restricted)
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
        let fresh = ProxyManager::new(Some(db), cfg);
        assert_eq!(
            fresh
                .route("douyu", Purpose::Stream, None)
                .unwrap_err()
                .code,
            "proxy_config"
        );
        assert_eq!(
            fresh
                .route("bilibili", Purpose::Stream, Some(&cdn))
                .unwrap_err()
                .code,
            "proxy_restricted"
        );
    }

    #[tokio::test]
    async fn recheck_refuses_corrupt_record_without_clearing_or_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("f6-recheck.db")).unwrap());
        let record = proxy_record(
            "http://127.0.0.1:7890",
            serde_json::json!([{
                "platform": "douyu",
                "target": {"host": "stream.douyu.example", "port": 0, "tunnel": true},
                "purposes": ["stream"],
                "checked_at_ms": 6666
            }]),
        );
        db.set_proxy_blocks(&record).unwrap();
        let manager = ProxyManager::new(Some(db.clone()), proxy_config(&["bilibili", "douyu"]));
        assert!(manager.recheck(None, None).await.is_err());
        assert_eq!(manager.runtime().error.as_deref(), Some("unreadable"));
        assert_eq!(db.proxy_blocks().unwrap().as_deref(), Some(record.as_str()));
    }
}
