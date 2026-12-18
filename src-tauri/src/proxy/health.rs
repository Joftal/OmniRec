//! 代理健康状态、暂停记录与持久化格式。
//!
//! 运行时的临时故障、临时直连与双路阻断只保存在内存；只有已确认的端点配置错误
//! 和目标策略拒绝会随当前生效端点落库，记录中不保存完整 URL、房间号或凭据。

use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::config::ProxyConfig;
use super::{Purpose, Target};

pub(crate) const STORED_VERSION: u32 = 1;

/// 启动时暂停记录的读取来源；读取失败不能伪装成“没有记录”。
#[derive(Clone, Debug)]
pub(crate) enum BlockSource {
    Absent,
    Raw(String),
    ReadFailed,
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TempReason {
    /// 共享代理端点建连/外层握手临时失败。
    Endpoint,
    /// 某一平台用途的目标级临时失败。
    Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TempPhase {
    TryingDirect,
    TemporaryDirect,
}

/// 某一平台用途下、按目标区分的临时直连或双路失败。
#[derive(Clone, Debug)]
pub(crate) struct TargetTemp {
    pub target: Target,
    /// Endpoint 表示共享端点临时失败下直连也失败；Target 表示目标级代理握手失败。
    pub reason: TempReason,
    /// Some 表示允许该目标安全直连一次（TryingDirect/TemporaryDirect）；None 表示仍阻断。
    pub phase: Option<TempPhase>,
    pub unavailable: bool,
    pub checked_at_ms: i64,
    pub generation: u64,
    pub proxy_due_ms: Option<i64>,
    pub proxy_attempts: u32,
    pub proxy_inflight: Option<u64>,
    pub direct_due_ms: Option<i64>,
    pub direct_attempts: u32,
    pub direct_inflight: Option<u64>,
}

impl TargetTemp {
    pub(crate) fn new(
        target: Target,
        reason: TempReason,
        phase: Option<TempPhase>,
        now: i64,
        due: Option<i64>,
    ) -> Self {
        let unavailable = phase.is_none();
        let (proxy_due_ms, direct_due_ms) = if unavailable {
            (due, due)
        } else if reason == TempReason::Target {
            (due, None)
        } else {
            (None, None)
        };
        Self {
            target,
            reason,
            phase,
            unavailable,
            checked_at_ms: now,
            generation: 1,
            proxy_due_ms,
            proxy_attempts: 0,
            proxy_inflight: None,
            direct_due_ms,
            direct_attempts: 0,
            direct_inflight: None,
        }
    }

    pub(crate) fn next_due_ms(&self) -> Option<i64> {
        match (self.proxy_due_ms, self.direct_due_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// 平台 × 用途的运行状态。`rev` 只在基点出口或目标阻断集合变化时递增。
#[derive(Clone, Debug, Default)]
pub(crate) struct Scope {
    pub rev: u64,
    /// 仅唤醒等待者。解除单个目标的限制不应使同用途其他正常连接失效。
    pub recovered: u64,
    pub touched: bool,
    pub proxy_ok: bool,
    /// 共享端点临时失败期间，本用途的直连尝试状态。
    pub endpoint_phase: Option<TempPhase>,
    pub blocked_target_id: Option<String>,
    pub checked_at_ms: Option<i64>,
    pub last_check_ok: Option<bool>,
    /// 以规范目标 ID 为键；单个 CDN/端口异常不影响同用途的其他候选。
    pub targets: HashMap<String, TargetTemp>,
    /// 最近一次失败/受限的目标，供快照展示与复验定位。
    pub last_target_id: Option<String>,
}

impl Scope {
    pub(crate) fn bump(&mut self) -> u64 {
        self.rev = self.rev.saturating_add(1);
        self.rev
    }

    pub(crate) fn unavailable_target(&self) -> Option<&TargetTemp> {
        let preferred = self
            .last_target_id
            .as_ref()
            .and_then(|id| self.targets.get(id))
            .filter(|t| t.unavailable);
        preferred.or_else(|| self.targets.values().find(|t| t.unavailable))
    }

    pub(crate) fn temp_target(&self) -> Option<&TargetTemp> {
        let preferred = self
            .last_target_id
            .as_ref()
            .and_then(|id| self.targets.get(id))
            .filter(|t| !t.unavailable && t.phase.is_some());
        preferred.or_else(|| {
            self.targets
                .values()
                .find(|t| !t.unavailable && t.phase.is_some())
        })
    }

    pub(crate) fn unavailable_count(&self) -> usize {
        self.targets.values().filter(|t| t.unavailable).count()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EndpointTemp {
    pub endpoint: String,
    pub checked_at_ms: i64,
    pub next_check_ms: i64,
    pub attempts: u32,
    pub inflight: bool,
    pub generation: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct EndpointError {
    pub endpoint: String,
    pub cause: String,
    pub checked_at_ms: i64,
    pub generation: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct TargetBlock {
    pub id: String,
    pub platform: String,
    pub target: Target,
    pub purposes: BTreeSet<Purpose>,
    pub checked_at_ms: i64,
    pub generation: u64,
}

impl TargetBlock {
    pub(crate) fn make_id(platform: &str, target: &Target) -> String {
        format!("{platform}|{}", target.id())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LeaseRecord {
    pub platform: String,
    pub purpose: Purpose,
    pub endpoint: Option<String>,
    pub direct: bool,
    pub revision: u64,
    pub target_id: Option<String>,
}

/// 暂停记录本身不可读/损坏/版本不明时的错误范围；`platforms` 为空表示所有已选平台。
#[derive(Clone, Debug)]
pub(crate) enum ProbeOutcome {
    Ok,
    Unknown,
    Config(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ProbeRecord {
    pub outcome: ProbeOutcome,
    pub endpoint: String,
    pub config_rev: u64,
    pub checked_at_ms: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordError {
    pub code: String,
    pub platforms: Vec<String>,
}

/// 所有运行状态都在同一把锁内更新，外部 I/O 与通知在锁外执行。
#[derive(Debug)]
pub(crate) struct Health {
    pub config: ProxyConfig,
    pub config_rev: u64,
    pub revision: u64,
    pub scopes: HashMap<(String, Purpose), Scope>,
    pub endpoint_temp: Option<EndpointTemp>,
    pub endpoint_error: Option<EndpointError>,
    pub target_blocks: Vec<TargetBlock>,
    /// 可定位到平台的无效原目标；随完整记录一起保存，避免其他限制落库时丢失或提前解封。
    pub(super) invalid_targets: Vec<StoredTargetBlock>,
    pub record_error: Option<RecordError>,
    /// 每个平台公开目标的最近一次手动重检结果（独立于业务用途，不互相代表）。
    pub probe_entries: HashMap<String, ProbeRecord>,
    /// 暂停记录写入失败：保留内存暂停并展示存储异常，直到成功写入或显式停用/换端点。
    pub write_error: bool,
    pub leases: HashMap<u64, LeaseRecord>,
    pub next_lease_id: u64,
    pub jitter_counter: u64,
}

impl Health {
    pub(crate) fn new(config: ProxyConfig, source: BlockSource) -> Self {
        let config = normalize_config(config);
        let mut health = Self {
            config,
            config_rev: 1,
            revision: 1,
            scopes: HashMap::new(),
            endpoint_temp: None,
            endpoint_error: None,
            target_blocks: Vec::new(),
            invalid_targets: Vec::new(),
            record_error: None,
            probe_entries: HashMap::new(),
            write_error: false,
            leases: HashMap::new(),
            next_lease_id: 1,
            jitter_counter: 1,
        };
        match source {
            BlockSource::Absent => {}
            BlockSource::ReadFailed => health.set_record_error("storage", Vec::new()),
            BlockSource::Raw(raw) => health.load_stored(&raw),
        }
        health
    }

    fn valid_enabled_config(&self) -> bool {
        self.config.enabled && self.config.error.is_none() && !self.config.url.is_empty()
    }

    /// 配置文本可判定且有效启用、已勾选该平台：才受代理端点状态约束。
    pub(crate) fn selected(&self, platform: &str) -> bool {
        self.valid_enabled_config() && self.config.platforms.iter().any(|p| p == platform)
    }

    pub(crate) fn config_error_for(&self, platform: &str) -> bool {
        if !self.config.enabled || !self.config.platforms.iter().any(|p| p == platform) {
            return false;
        }
        if self.config.error.is_some() {
            return true;
        }
        self.record_error_for(platform)
    }

    /// 损坏/读取失败的暂停记录按可判定范围阻断；范围不明时覆盖全部已选平台。
    pub(crate) fn record_error_for(&self, platform: &str) -> bool {
        if !self.config.enabled || self.config.error.is_some() || self.config.url.is_empty() {
            return false;
        }
        let Some(err) = &self.record_error else {
            return false;
        };
        if !self.config.platforms.iter().any(|p| p == platform) {
            return false;
        }
        err.platforms.is_empty() || err.platforms.iter().any(|p| p == platform)
    }

    pub(crate) fn set_record_error(&mut self, code: &str, platforms: Vec<String>) {
        let mut merged = platforms;
        if let Some(existing) = &mut self.record_error {
            if existing.code == "unreadable" || code == "unreadable" {
                existing.code = "unreadable".into();
            } else {
                existing.code = code.to_string();
            }
            if existing.platforms.is_empty() || merged.is_empty() {
                existing.platforms.clear();
            } else {
                existing.platforms.extend(merged);
                existing.platforms.sort();
                existing.platforms.dedup();
            }
        } else {
            merged.sort();
            merged.dedup();
            self.record_error = Some(RecordError {
                code: code.to_string(),
                platforms: merged,
            });
        }
    }

    /// 快照顶层的配置/存储异常码（前端按既有错误码展示）。
    pub(crate) fn runtime_error(&self) -> Option<String> {
        if let Some(err) = &self.config.error {
            return Some(err.clone());
        }
        if let Some(err) = &self.record_error {
            return Some(err.code.clone());
        }
        if self.write_error {
            return Some("storage".into());
        }
        None
    }

    pub(crate) fn endpoint_error_active(&self) -> Option<&EndpointError> {
        if !self.valid_enabled_config() {
            return None;
        }
        let err = self.endpoint_error.as_ref()?;
        (err.endpoint == self.config.url).then_some(err)
    }

    pub(crate) fn scope(&self, platform: &str, purpose: Purpose) -> Option<&Scope> {
        self.scopes.get(&(platform.to_string(), purpose))
    }

    pub(crate) fn scope_mut(&mut self, platform: &str, purpose: Purpose) -> &mut Scope {
        self.scopes
            .entry((platform.to_string(), purpose))
            .or_default()
    }

    pub(crate) fn rev(&self, platform: &str, purpose: Purpose) -> u64 {
        self.scopes
            .get(&(platform.to_string(), purpose))
            .map(|s| s.rev)
            .unwrap_or(0)
    }

    pub(crate) fn find_target_block_by_id(&self, id: &str) -> Option<&TargetBlock> {
        self.target_blocks.iter().find(|b| b.id == id)
    }

    /// 当前是否因目标限制而暂停该平台用途。
    pub(crate) fn blocked_target_for(
        &self,
        platform: &str,
        purpose: Purpose,
    ) -> Option<&TargetBlock> {
        let scope = self.scope(platform, purpose)?;
        let id = scope.blocked_target_id.as_deref()?;
        let block = self.find_target_block_by_id(id)?;
        if block.platform == platform && block.purposes.contains(&purpose) {
            Some(block)
        } else {
            None
        }
    }

    pub(crate) fn touch(&mut self, platform: &str, purpose: Purpose) -> &mut Scope {
        let scope = self.scope_mut(platform, purpose);
        scope.touched = true;
        scope
    }

    /// 已取得的路由是否仍代表当前允许出口；目标级状态只影响绑定该目标的路由。
    pub(crate) fn route_current(
        &self,
        platform: &str,
        purpose: Purpose,
        target_id: Option<&str>,
        endpoint: Option<&str>,
        direct: bool,
        rev: u64,
    ) -> bool {
        if self.config_error_for(platform)
            || (self.selected(platform) && self.endpoint_error_active().is_some())
        {
            return false;
        }
        if !self.selected(platform) {
            return endpoint.is_none()
                && target_id.is_none()
                && direct
                && rev == self.rev(platform, purpose);
        }
        if endpoint != Some(self.config.url.as_str()) || rev != self.rev(platform, purpose) {
            return false;
        }
        let scope = self.scope(platform, purpose);
        if let Some(tid) = target_id {
            if self
                .target_blocks
                .iter()
                .any(|b| b.platform == platform && b.id == tid)
            {
                return false;
            }
            if let Some(state) = scope.and_then(|s| s.targets.get(tid)) {
                return if direct {
                    !state.unavailable && state.phase.is_some()
                } else {
                    !state.unavailable && state.phase.is_none()
                };
            }
            return if direct {
                self.endpoint_temp.is_some()
            } else {
                self.endpoint_temp.is_none()
            };
        }
        if !direct {
            self.endpoint_temp.is_none()
        } else {
            self.endpoint_temp.is_some()
        }
    }
}

/// 配置规范化：平台排序去重；其它字段由配置模块 校验产出。
pub(crate) fn normalize_config(mut config: ProxyConfig) -> ProxyConfig {
    config.platforms.retain(|p| !p.is_empty());
    config.platforms.sort();
    config.platforms.dedup();
    config
}

pub(crate) fn effective_equal(a: &ProxyConfig, b: &ProxyConfig) -> bool {
    let a = normalize_config(a.clone());
    let b = normalize_config(b.clone());
    a.enabled == b.enabled && a.url == b.url && a.platforms == b.platforms && a.error == b.error
}

/// 约 5、15、30、60 秒退避，之后约 60 秒并按调用序号加入约 10% 抖动。
pub(crate) fn backoff_ms(attempt: u32, seed: u64, counter: u64) -> i64 {
    match attempt {
        0 => 5_000,
        1 => 15_000,
        2 => 30_000,
        _ => {
            let mixed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(counter.wrapping_mul(1442695040888963407));
            let unit = ((mixed >> 33) % 2001) as i64;
            let jitter = 54_000 + unit * 12;
            let _ = counter;
            jitter
        }
    }
}

/// 把 `Fault::Config` 原因限制为稳定短码，损坏记录不把任意文本带进快照。
pub(crate) fn sanitize_cause(cause: &str) -> String {
    match cause {
        "proxy_auth" | "proxy_cert" | "proxy_protocol" => cause.to_owned(),
        "proxy_tls" => "proxy_cert".to_owned(),
        _ => "proxy_config".to_owned(),
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct StoredBlocks {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    endpoint_error: Option<StoredEndpointError>,
    #[serde(default)]
    targets: Vec<StoredTargetBlock>,
}

#[derive(Serialize, Deserialize, Clone)]
struct StoredEndpointError {
    cause: String,
    #[serde(default)]
    checked_at_ms: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct StoredTargetBlock {
    platform: String,
    target: Target,
    #[serde(default)]
    purposes: Vec<Purpose>,
    #[serde(default)]
    checked_at_ms: i64,
}

impl Health {
    /// 恢复当前生效端点的记录：解析/版本/结构异常按可判定范围暂停；
    /// 只有结构有效且端点明确不同时才安全忽略。
    pub(crate) fn load_stored(&mut self, raw: &str) {
        if !self.valid_enabled_config() {
            return;
        }
        let Ok(stored) = serde_json::from_str::<StoredBlocks>(raw) else {
            self.set_record_error("unreadable", Vec::new());
            return;
        };
        if stored.version != STORED_VERSION {
            self.set_record_error("unreadable", Vec::new());
            return;
        }
        if stored.endpoint.is_empty() {
            self.set_record_error("unreadable", Vec::new());
            return;
        }
        if stored.endpoint != self.config.url {
            // 有效记录属于另一个端点：旧暂停不适用于当前配置，安全忽略。
            return;
        }
        if let Some(err) = stored.endpoint_error {
            self.endpoint_error = Some(EndpointError {
                endpoint: self.config.url.clone(),
                cause: sanitize_cause(&err.cause),
                checked_at_ms: err.checked_at_ms,
                generation: 1,
            });
        }
        for item in stored.targets {
            let target_valid = !item.target.host.is_empty() && item.target.port != 0;
            let scope: Vec<String> = if item.platform.is_empty() {
                Vec::new()
            } else {
                vec![item.platform.clone()]
            };
            if item.platform.is_empty() {
                self.set_record_error("unreadable", scope);
                continue;
            }
            if !self.selected(&item.platform) {
                continue;
            }
            if !target_valid || item.purposes.is_empty() {
                self.set_record_error("unreadable", scope);
                self.invalid_targets.push(item);
                continue;
            }
            let id = TargetBlock::make_id(&item.platform, &item.target);
            let purposes: BTreeSet<Purpose> = item.purposes.into_iter().collect();
            if let Some(existing) = self.target_blocks.iter_mut().find(|b| b.id == id) {
                existing.purposes.extend(purposes);
                existing.checked_at_ms = existing.checked_at_ms.max(item.checked_at_ms);
            } else {
                self.target_blocks.push(TargetBlock {
                    id,
                    platform: item.platform,
                    target: item.target,
                    purposes,
                    checked_at_ms: item.checked_at_ms,
                    generation: 1,
                });
            }
        }
    }

    /// 当前端点下完整记录的序列化（无限制时也写出显式空记录，区别于损坏/缺失）。
    pub(crate) fn encode_record(&self) -> String {
        let endpoint_error = self.endpoint_error.as_ref().and_then(|err| {
            (self.valid_enabled_config()
                && !self.config.platforms.is_empty()
                && err.endpoint == self.config.url)
                .then(|| StoredEndpointError {
                    cause: sanitize_cause(&err.cause),
                    checked_at_ms: err.checked_at_ms,
                })
        });
        let mut targets: Vec<StoredTargetBlock> = self
            .target_blocks
            .iter()
            .filter(|b| self.selected(&b.platform) && !b.purposes.is_empty())
            .map(|b| StoredTargetBlock {
                platform: b.platform.clone(),
                target: b.target.clone(),
                purposes: b.purposes.iter().copied().collect(),
                checked_at_ms: b.checked_at_ms,
            })
            .collect();
        targets.extend(
            self.invalid_targets
                .iter()
                .filter(|b| self.selected(&b.platform))
                .cloned(),
        );
        serde_json::to_string(&StoredBlocks {
            version: STORED_VERSION,
            endpoint: self.config.url.clone(),
            endpoint_error,
            targets,
        })
        .unwrap_or_else(|_| {
            r#"{"version":1,"endpoint":"","endpoint_error":null,"targets":[]}"#.to_string()
        })
    }

    pub(crate) fn has_persisted_facts(&self) -> bool {
        self.endpoint_error_active().is_some()
            || !self.target_blocks.is_empty()
            || !self.invalid_targets.is_empty()
    }

    pub(crate) fn has_unknown_record_error(&self) -> bool {
        self.record_error
            .as_ref()
            .is_some_and(|err| err.platforms.is_empty())
    }

    /// 成功保存当前端点的完整记录后，统一收窄内存范围并解除已修复的错误。
    pub(crate) fn reconcile_after_persist(&mut self) {
        let valid = self.valid_enabled_config();
        if !valid || self.config.platforms.is_empty() {
            self.target_blocks.clear();
            self.invalid_targets.clear();
            self.endpoint_error = None;
            self.endpoint_temp = None;
            self.record_error = None;
            return;
        }
        let selected = &self.config.platforms;
        self.target_blocks
            .retain(|b| selected.contains(&b.platform));
        self.invalid_targets
            .retain(|b| selected.contains(&b.platform));
        if let Some(err) = &mut self.record_error {
            // 空范围代表全局错误，不能因普通平台勾选变化解除。
            if !err.platforms.is_empty() {
                err.platforms.retain(|p| selected.contains(p));
                if err.platforms.is_empty() {
                    self.record_error = None;
                }
            }
        }
    }
}
