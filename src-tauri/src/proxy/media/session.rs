//! 单路媒体会话共享状态：短期资源表、失败码、并发额度、分机关闭与 RAII 释放。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;
use url::Url;

use super::diagnostics::DiagnosticSession;
use super::egress::Egress;
use super::hls::{ManifestError, ResourceKind};
use super::policy::{Origin, Policy};
use super::Backend;
use crate::proxy::{Fault, Route, Target};

/// 单会话同时在途的上游请求/隧道上限。
pub(crate) const SESSION_CONCURRENCY: usize = 32;
/// 实例级同时在途上限（本轮进程内所有受控媒体会话共享）。
pub(crate) const INSTANCE_CONCURRENCY: usize = 256;
/// 单会话最多保留的短期资源 ID 总数（清单与分片/密钥/初始化段合计）。
pub(crate) const MAX_RESOURCES: usize = 8192;
/// 清单资源（主清单、变体、媒体清单）独立额度，避免被海量分片挤出。
const MAX_PLAYLISTS: usize = 256;
/// 原始媒体资源（分片、密钥、初始化段）额度；与清单额度之和等于总上限。
const MAX_RAW_RESOURCES: usize = MAX_RESOURCES - MAX_PLAYLISTS;

static INSTANCE_SEM: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();

fn instance_semaphore() -> Arc<Semaphore> {
    INSTANCE_SEM
        .get_or_init(|| Arc::new(Semaphore::new(INSTANCE_CONCURRENCY)))
        .clone()
}

/// 一次上游请求的失败归类结果。
#[derive(Clone, Debug)]
pub(crate) struct UpstreamFailure {
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
    pub(crate) http_status: u16,
}

impl UpstreamFailure {
    pub(crate) fn new(code: &'static str, message: &'static str, http_status: u16) -> Self {
        Self {
            code,
            message,
            http_status,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TransferStage {
    Resolve,
    Connect,
    Headers,
    Body,
}

/// 结构化阻断码的统一文案（不含地址、令牌或响应原文）。
pub(crate) fn failure_message(code: &str) -> &'static str {
    match code {
        "proxy_config" => "代理线路需要修复",
        "proxy_restricted" => "代理限制了该媒体目标",
        "proxy_unavailable" => "代理和直连均不可用",
        "proxy_retry" => "媒体传输暂时失败，需要重新取流",
        "proxy_stale" => "取流线路已失效，需要重新取流",
        "media_incompatible" => "媒体线路不兼容或目标不在允许范围",
        "media_network" => "媒体传输中断，请检查网络后重试",
        "media_transfer_timeout" => "媒体传输超时，请稍后重试",
        "media_tls" => "媒体目标 TLS 证书校验失败",
        "media_upstream" => "媒体源返回错误",
        "media_busy" => "本机媒体中转繁忙",
        _ => "媒体传输被阻断",
    }
}

/// 转给本机 FFmpeg 的响应状态（不回 407，避免触发本机代理认证逻辑）。
pub(crate) fn http_status_for(code: &str) -> u16 {
    match code {
        "proxy_restricted" | "media_incompatible" | "media_tls" => 403,
        "media_busy" => 503,
        _ => 502,
    }
}

/// 已探测到的原始流首段：FFmpeg 第一次无 Range 的 GET 直接复用，避免二次回源。
pub(crate) struct Prefetched {
    pub(crate) resource_id: String,
    pub(crate) response: reqwest::Response,
    pub(crate) first: Option<Vec<u8>>,
}

/// 本机 CONNECT 适配器拒绝某目标的原因，等待对应请求错误时领取。
#[derive(Clone, Copy, Debug)]
pub(crate) struct TunnelFailure {
    pub(crate) code: &'static str,
    pub(crate) at: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct Resource {
    pub(crate) url: Url,
    pub(crate) kind: ResourceKind,
}

/// 有界短期资源表：首个登记的资源是会话根（主清单或原始流）永不淘汰；其余按清单/原始媒体
/// 分开限额并各自按最旧顺序淘汰。淘汰只从对应队列头部弹出，均摊 O(1)，总条目数受 [`MAX_RESOURCES`] 约束。
#[derive(Default)]
pub(crate) struct Resources {
    by_id: HashMap<String, Resource>,
    by_url: HashMap<String, String>,
    playlists: VecDeque<String>,
    raw: VecDeque<String>,
    counts: [usize; 2],
    root_id: Option<String>,
}

impl Resources {
    pub(crate) fn insert(&mut self, id: String, url: &Url, kind: ResourceKind) -> String {
        let key = format!("{}|{}", kind_key(kind), url.as_str());
        if let Some(existing) = self.by_url.get(&key) {
            return existing.clone();
        }
        let slot = kind_slot(kind);
        let limit = kind_limit(kind);
        // 只在本类额度内淘汰最旧的非根条目，分片洪泛不会挤掉根清单或常用变体。
        while self.counts[slot] >= limit {
            if !self.evict_oldest(kind) {
                break;
            }
        }
        let is_root = self.root_id.is_none();
        self.by_url.insert(key, id.clone());
        self.by_id.insert(
            id.clone(),
            Resource {
                url: url.clone(),
                kind,
            },
        );
        self.counts[slot] += 1;
        if is_root {
            self.root_id = Some(id.clone());
        } else {
            self.queue_mut(kind).push_back(id.clone());
        }
        id
    }

    pub(crate) fn get(&self, id: &str) -> Option<Resource> {
        self.by_id.get(id).cloned()
    }

    pub(crate) fn is_root(&self, id: &str) -> bool {
        self.root_id.as_deref() == Some(id)
    }

    /// 按正文嗅探结果修正资源类型（AudioOnly 根资源）。根资源不进入淘汰队列；
    /// 非根资源改类时旧队列项会在弹出时按类型不匹配跳过，均摊开销仍为常数。
    pub(crate) fn update_kind(&mut self, id: &str, kind: ResourceKind) {
        let Some(old_kind) = self.by_id.get(id).map(|resource| resource.kind) else {
            return;
        };
        if old_kind == kind {
            return;
        }
        let old_key = match self.by_id.get(id) {
            Some(resource) => format!("{}|{}", kind_key(resource.kind), resource.url.as_str()),
            None => return,
        };
        if self
            .by_url
            .get(&old_key)
            .is_some_and(|existing| existing.as_str() == id)
        {
            self.by_url.remove(&old_key);
        }
        let new_key = match self.by_id.get_mut(id) {
            Some(resource) => {
                resource.kind = kind;
                format!("{}|{}", kind_key(resource.kind), resource.url.as_str())
            }
            None => return,
        };
        self.by_url.insert(new_key, id.to_string());
        let old_slot = kind_slot(old_kind);
        let new_slot = kind_slot(kind);
        self.counts[old_slot] = self.counts[old_slot].saturating_sub(1);
        self.counts[new_slot] += 1;
        if self.root_id.as_deref() != Some(id) {
            self.queue_mut(kind).push_back(id.to_string());
        }
        let limit = kind_limit(kind);
        while self.counts[new_slot] > limit {
            if !self.evict_oldest(kind) {
                break;
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.by_id.clear();
        self.by_url.clear();
        self.playlists.clear();
        self.raw.clear();
        self.counts = [0, 0];
        self.root_id = None;
    }

    fn queue_mut(&mut self, kind: ResourceKind) -> &mut VecDeque<String> {
        match kind {
            ResourceKind::Playlist => &mut self.playlists,
            ResourceKind::Raw => &mut self.raw,
        }
    }

    /// 从指定类型的队列头部淘汰一个仍有效的最旧非根条目；根 ID 永不淘汰。
    fn evict_oldest(&mut self, kind: ResourceKind) -> bool {
        loop {
            let Some(candidate) = self.queue_mut(kind).pop_front() else {
                return false;
            };
            if self.root_id.as_deref() == Some(candidate.as_str()) {
                continue;
            }
            match self.by_id.get(&candidate) {
                Some(resource) if resource.kind == kind => {}
                _ => continue,
            }
            let Some(removed) = self.by_id.remove(&candidate) else {
                continue;
            };
            let removed_key = format!("{}|{}", kind_key(removed.kind), removed.url.as_str());
            if self
                .by_url
                .get(&removed_key)
                .is_some_and(|existing| existing.as_str() == candidate.as_str())
            {
                self.by_url.remove(&removed_key);
            }
            let slot = kind_slot(removed.kind);
            self.counts[slot] = self.counts[slot].saturating_sub(1);
            return true;
        }
    }
}

fn kind_slot(kind: ResourceKind) -> usize {
    match kind {
        ResourceKind::Playlist => 0,
        ResourceKind::Raw => 1,
    }
}

fn kind_limit(kind: ResourceKind) -> usize {
    match kind {
        ResourceKind::Playlist => MAX_PLAYLISTS,
        ResourceKind::Raw => MAX_RAW_RESOURCES,
    }
}

fn kind_key(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Playlist => "p",
        ResourceKind::Raw => "r",
    }
}

/// 会话内共享且可被服务任务弱引用的核心状态。
pub(crate) struct Core {
    pub(crate) port: u16,
    pub(crate) token: String,
    pub(crate) candidate_headers: Mutex<Vec<(HeaderName, HeaderValue)>>,
    pub(crate) candidate_origin: Origin,
    pub(crate) policy: Policy,
    pub(crate) media_route: Route,
    /// 原始候选是否为明确 FLV 且路径以 `.flv` 结尾（仅用于受限首跳与斗鱼、虎牙输入参数判定）。
    pub(crate) root_flv_candidate: bool,
    /// 仅轻量观看租约启用：允许 Tauri/开发来源的 OPTIONS 预检与 CORS 响应头；FFmpeg 租约严格关闭。
    pub(crate) allow_browser_cors: bool,
    /// 共享 FLV 源消费端租约（启用时本机根资源从 SharedFlvEntry 扇出，不再重复回源）。
    pub(crate) shared_flv: Option<Arc<super::share::SharedFlvConsumer>>,
    /// 共享 HLS 组租约（启用时同源组内合并在途请求并短时缓存清单与分片）。
    pub(crate) shared_hls: Mutex<Option<super::share::HlsGroupLease>>,
    /// 本消费端已交付给播放器/FFmpeg 的累计字节数（供轻量播放稳定判定）。
    pub(crate) bytes_delivered: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) backend: Arc<dyn Backend>,
    /// 实际出口类型（"direct" / "proxy"）；共享 FLV 消费端从共享上游继承，不重复建客户端。
    pub(crate) egress_kind: &'static str,
    pub(crate) egress: Egress,
    /// 仅虎牙受控输入分配的脱敏诊断会话；生命周期随 `Arc<Core>` 自然管理。
    pub(crate) diagnostic: Option<Arc<DiagnosticSession>>,
    pub(crate) resources: Mutex<Resources>,
    pub(crate) failure: Mutex<Option<&'static str>>,
    pub(crate) tunnel_failures: Mutex<HashMap<String, Vec<TunnelFailure>>>,
    /// 本机 CONNECT 适配器的一次性短期随机令牌，仅写入 reqwest 的代理认证头，不传上游。
    pub(crate) tunnel_token: String,
    /// 代理 HTTPS 目标的 CONNECT 适配器本机端口（普通直连或仅明文代理时为 `None`）。
    #[cfg(test)]
    pub(crate) adapter_port: Option<u16>,
    /// 已登记允许建立隧道的目标及待消费额度（由受控请求在检查策略后登记，请求结束后归还）。
    pub(crate) tunnel_grants: Mutex<HashMap<String, usize>>,
    pub(crate) prefetched: Mutex<Option<Prefetched>>,
    pub(crate) sem: Arc<Semaphore>,
    pub(crate) recording: std::sync::atomic::AtomicBool,
    pub(super) startup_queue: Mutex<StartupQueue>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) tasks: Mutex<Vec<JoinHandle<()>>>,
    pub(crate) active: Mutex<Option<Box<dyn Send>>>,
}

impl Core {
    pub(crate) fn shutdown(&self) {
        self.shutdown_tx.send_replace(true);
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        if let Ok(mut guard) = self.prefetched.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.resources.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.candidate_headers.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.tunnel_failures.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.tunnel_grants.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.active.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.shared_hls.lock() {
            guard.take();
        }
    }

    /// 登记一次即将发生的 HTTPS 目标隧道授权（每个在途请求一次额度）。
    pub(crate) fn grant_tunnel(&self, authority: &str) {
        if let Ok(mut guard) = self.tunnel_grants.lock() {
            *guard.entry(authority.to_string()).or_insert(0) += 1;
        }
    }

    /// 请求结束（含失败/取消）后归还额度，避免残留授权。
    pub(crate) fn release_tunnel_grant(&self, authority: &str) {
        let Ok(mut guard) = self.tunnel_grants.lock() else {
            return;
        };
        let remove = match guard.get_mut(authority) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => true,
            None => false,
        };
        if remove {
            guard.remove(authority);
        }
    }

    /// 适配器建立隧道前检查该目标是否有在途受控请求登记；未登记目标一律拒绝。
    /// 同一请求内因连接池重连产生的多次 CONNECT 仍属于同一已登记目标，额度在请求结束时统一归还。
    pub(crate) fn has_tunnel_grant(&self, authority: &str) -> bool {
        self.tunnel_grants
            .lock()
            .map(|guard| guard.get(authority).is_some_and(|count| *count > 0))
            .unwrap_or(false)
    }

    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    // 短时满载只影响本次请求，不能覆盖真实的出口故障，也不能污染后续成功的请求。
    fn note_busy(&self) {
        if let Ok(mut failure) = self.failure.lock() {
            failure.get_or_insert("media_busy");
        }
    }

    pub(super) fn clear_busy(&self) {
        if let Ok(mut failure) = self.failure.lock() {
            if *failure == Some("media_busy") {
                *failure = None;
            }
        }
    }

    pub(crate) fn set_failure(&self, code: &'static str) {
        if code == "media_busy" {
            return self.note_busy();
        }
        if matches!(
            code,
            "media_network" | "media_transfer_timeout" | "media_upstream"
        ) && RETRYABLE_FETCH.try_with(|_| ()).is_ok()
        {
            return;
        }
        if let Ok(mut guard) = self.failure.lock() {
            *guard = Some(code);
        }
    }

    /// 受控原始流实际起播收到源站 HTTP 错误：仅记录媒体源错误，不覆盖已有代理阻断码。
    pub(crate) fn note_upstream_http_error(&self) {
        if let Ok(mut guard) = self.failure.lock() {
            if guard.is_none() {
                *guard = Some("media_upstream");
            }
        }
    }

    pub(crate) fn failure_code(&self) -> Option<&'static str> {
        self.failure.lock().ok().and_then(|guard| *guard)
    }

    pub(crate) fn record_tunnel_failure(&self, authority: &str, code: &'static str) {
        if let Ok(mut guard) = self.tunnel_failures.lock() {
            let list = guard.entry(authority.to_string()).or_default();
            super::egress::prune_tunnel_failures(list);
            list.push(TunnelFailure {
                code,
                at: Instant::now(),
            });
        }
        self.set_failure(code);
    }

    /// 取出并清除一次由本机适配器拒绝 CONNECT 产生的原因码；过期残留直接丢弃。
    pub(crate) fn take_tunnel_failure(&self, authority: &str) -> Option<&'static str> {
        let mut guard = self.tunnel_failures.lock().ok()?;
        let code = {
            let list = guard.get_mut(authority)?;
            super::egress::prune_tunnel_failures(list);
            list.pop().map(|entry| entry.code)
        };
        if guard.get(authority).is_some_and(|list| list.is_empty()) {
            guard.remove(authority);
        }
        code
    }

    pub(crate) fn headers_for_url(&self, url: &Url) -> Vec<(HeaderName, HeaderValue)> {
        let same_origin =
            Origin::from_url(url).is_some_and(|origin| origin == self.candidate_origin);
        let guard = match self.candidate_headers.lock() {
            Ok(guard) => guard,
            Err(_) => return Vec::new(),
        };
        guard
            .iter()
            .filter(|(name, _)| same_origin || *name != reqwest::header::COOKIE)
            .cloned()
            .collect()
    }

    pub(crate) fn local_url(&self, id: &str, name: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}/{}/{}",
            self.port, self.token, id, name
        )
    }

    /// 校验并把远端地址登记为短期资源 ID；返回本机回环地址。
    pub(crate) fn register_resource(
        &self,
        url: &Url,
        kind: ResourceKind,
    ) -> Result<String, ManifestError> {
        if let Err(reason) = self.policy.validate_url(url) {
            return Err(ManifestError::Denied(reason.message()));
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let name = resource_name(url, kind);
        let mut guard = self.resources.lock().map_err(|_| ManifestError::TooLarge)?;
        let id = guard.insert(id, url, kind);
        drop(guard);
        Ok(self.local_url(&id, &name))
    }

    /// 每个新目标（含重定向、子清单、分片、密钥）发送前检查策略与当前会话限制。
    pub(crate) fn check_target(&self, url: &Url) -> Result<Target, UpstreamFailure> {
        self.check_policy_url(url, false)?;
        self.check_validated_target(url)
    }

    /// CONNECT 适配器在 `has_tunnel_grant` 之后复用同一目标校验管线：
    /// 先复查 `validate_url(https://host/)`，特例主机再做独立的已获准隧道形态校验。
    pub(crate) fn check_tunnel_target(&self, url: &Url) -> Result<Target, UpstreamFailure> {
        self.check_policy_url(url, true)?;
        self.check_validated_target(url)
    }

    fn check_policy_url(&self, url: &Url, tunnel: bool) -> Result<(), UpstreamFailure> {
        let result = match self.policy.validate_url(url) {
            Ok(()) => Ok(()),
            Err(_) if tunnel && self.policy.allows_redirect_tunnel(url) => Ok(()),
            Err(reason) => Err(reason),
        };
        if let Err(reason) = result {
            self.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                reason.message(),
                http_status_for("media_incompatible"),
            ));
        }
        Ok(())
    }

    /// 调用方已通过普通 URL 或单次跳转校验。此处复核当前会话的目标限制。
    pub(super) fn check_validated_target(&self, url: &Url) -> Result<Target, UpstreamFailure> {
        let target = Target::from_url(url).ok_or_else(|| {
            self.set_failure("media_incompatible");
            UpstreamFailure::new(
                "media_incompatible",
                "媒体目标无效",
                http_status_for("media_incompatible"),
            )
        })?;
        if let Err(verdict) = self.backend.check_target(&self.media_route, &target) {
            self.set_failure(verdict.code);
            return Err(UpstreamFailure::new(
                verdict.code,
                failure_message(verdict.code),
                http_status_for(verdict.code),
            ));
        }
        Ok(target)
    }

    /// 把目标故障交给路由管理器归因，并把结果映射为本会话的阻断码。
    /// 返回 Ok 表示管理器允许尝试另一条线路，但本会话不会在流内换线，只报告需要重新取流。
    pub(crate) fn report_fault(&self, target: &Target, fault: Fault) -> &'static str {
        self.record_fault(target, fault, None)
    }

    pub(super) fn report_transfer(
        &self,
        target: &Target,
        stage: TransferStage,
        timeout: bool,
    ) -> &'static str {
        self.record_fault(target, Fault::TemporaryTarget, Some((stage, timeout)))
    }

    fn record_fault(
        &self,
        target: &Target,
        fault: Fault,
        transfer: Option<(TransferStage, bool)>,
    ) -> &'static str {
        let mut code = match self.backend.failed(&self.media_route, target, fault) {
            Ok(()) => "proxy_retry",
            Err(verdict) => verdict.code,
        };
        // 仅普通直连没有代理健康状态。临时直连和显式代理保留管理器的判定。
        if let Some((stage, timeout)) = transfer {
            if self.media_route.direct
                && self.media_route.endpoint.is_none()
                && code == "proxy_unknown"
            {
                code = if timeout {
                    "media_transfer_timeout"
                } else {
                    "media_network"
                };
                tracing::warn!(platform = %self.media_route.platform, ?stage, code, "直连媒体传输失败");
                #[cfg(test)]
                println!("media stage={stage:?} code={code}");
            }
        }
        self.set_failure(code);
        code
    }
}

pub(crate) fn resource_name(url: &Url, kind: ResourceKind) -> String {
    if kind == ResourceKind::Playlist {
        return "index.m3u8".to_string();
    }
    let ext = url
        .path()
        .rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once('.').map(|(_, ext)| ext))
        .filter(|ext| {
            (1..=5).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map(|ext| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("ts") => "segment.ts".to_string(),
        Some(ext @ ("m4s" | "mp4")) => format!("segment.{ext}"),
        Some("key") => "key.bin".to_string(),
        Some(other) => format!("media.{other}"),
        None => "media.bin".to_string(),
    }
}

pub(crate) fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// 持有整个受控下载租约的会话；最后一个 MediaInput 释放时触发关闭。
pub(crate) struct Session {
    pub(crate) core: Arc<Core>,
    pub(crate) original_route: Route,
    /// 仅斗鱼或虎牙受控 `.flv` 且最终确认为 Raw 时给 FFmpeg 输入加 `-seekable 0`。
    pub(crate) flv_seekable_zero: bool,
}

impl Session {
    pub(crate) fn current(&self) -> bool {
        self.core.policy.identity_current()
            && self.core.failure_code().is_none()
            && self.core.backend.current(&self.original_route)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

/// 读取一个完整的 HTTP 头块（到 `\r\n\r\n`），返回（头块含结束符, 其后的剩余字节）。
pub(crate) async fn read_head<S>(
    stream: &mut S,
    limit: usize,
) -> Result<(Vec<u8>, Vec<u8>), std::io::Error>
where
    S: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_head_end(&buf) {
            let rest = buf.split_off(pos);
            return Ok((buf, rest));
        }
        if buf.len() >= limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "header too large",
            ));
        }
        let want = (limit - buf.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..want]).await?;
        if n == 0 {
            if buf.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed before header",
                ));
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed inside header",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

pub(crate) fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

// 仅在 SOOP 尚未交付字节的拉取中延迟提交可恢复的错误。同一会话的其他
// 并发请求仍独立报告故障，不用一次重试成功去清空另一个请求的终态。
tokio::task_local! { pub(super) static RETRYABLE_FETCH: (); }

const QUEUE_TIMEOUT: Duration = Duration::from_secs(8);

// 只补偿开录时真实等待的墙钟时间。并发拉多片时重叠部分只算一次。
#[derive(Default)]
pub(super) struct StartupQueue {
    waiting: usize,
    since: Option<Instant>,
    waited: Duration,
}

impl StartupQueue {
    pub(super) fn elapsed(&self) -> Duration {
        (self.waited + self.since.map_or(Duration::ZERO, |t| t.elapsed())).min(QUEUE_TIMEOUT)
    }
}

pub(super) struct WaitGuard<'a>(&'a Mutex<StartupQueue>);
impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut q) = self.0.lock() {
            q.waiting -= 1;
            if q.waiting == 0 {
                q.waited = q.elapsed();
                q.since = None;
            }
        }
    }
}

impl Core {
    pub(super) fn is_recording(&self) -> bool {
        self.recording.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn track_wait(&self) -> Option<WaitGuard<'_>> {
        if !self.is_recording() {
            return None;
        }
        let mut q = self.startup_queue.lock().ok()?;
        if q.waited >= QUEUE_TIMEOUT {
            return None;
        }
        q.waiting += 1;
        q.since.get_or_insert_with(Instant::now);
        Some(WaitGuard(&self.startup_queue))
    }
}

// 先排本会话，再排观看额度，最后进入全局 FIFO。观看不能占满最后 16 个名额。
// 直接传输和超大分片的许可随响应流释放；关闭会话会取消尚在排队的请求。
const VIEWER_CONCURRENCY: usize = INSTANCE_CONCURRENCY - 16;
pub(super) type Permits = (
    tokio::sync::OwnedSemaphorePermit,
    Option<tokio::sync::OwnedSemaphorePermit>,
    tokio::sync::OwnedSemaphorePermit,
);

#[cfg(test)]
pub(super) async fn acquire_permits(core: &Core) -> Option<Permits> {
    acquire_network(core, None).await
}

pub(super) async fn acquire_network(
    core: &Core,
    recorder_joined: Option<&tokio::sync::Notify>,
) -> Option<Permits> {
    static VIEWERS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    let acquire = async {
        let local = core.sem.clone().acquire_owned().await.ok()?;
        let viewer = if core.is_recording() {
            None
        } else {
            let sem = VIEWERS.get_or_init(|| Arc::new(Semaphore::new(VIEWER_CONCURRENCY)));
            let slot = sem.clone().acquire_owned();
            if let Some(joined) = recorder_joined {
                // 观看先排队时，后来合流的录制也能使用预留额度。
                tokio::select! {
                    _ = joined.notified() => None,
                    permit = slot => Some(permit.ok()?),
                }
            } else {
                Some(slot.await.ok()?)
            }
        };
        let global = instance_semaphore().acquire_owned().await.ok()?;
        Some((local, viewer, global))
    };
    if core.is_shutdown() {
        return None;
    }
    tokio::pin!(acquire);
    if let std::task::Poll::Ready(result) = futures_util::poll!(&mut acquire) {
        return result;
    }
    let _wait = core.track_wait();
    tokio::select! {
        biased;
        _ = wait_shutdown(core.subscribe_shutdown()) => None,
        result = tokio::time::timeout(QUEUE_TIMEOUT, acquire) => result.ok().flatten(),
    }
}

#[cfg(test)]
pub(super) fn try_acquire_permits(session: &Arc<Semaphore>) -> Option<Permits> {
    Some((
        session.clone().try_acquire_owned().ok()?,
        None,
        instance_semaphore().try_acquire_owned().ok()?,
    ))
}

/// 服务端任务通过弱引用访问会话；只有 MediaInput 持有 Session 的强引用。
pub(crate) type WeakCore = Weak<Core>;

/// 等待分机关闭信号；已置位时立即返回。
pub(crate) async fn wait_shutdown(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[cfg(test)]
pub(super) mod resource_tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("url")
    }

    fn resource_id(prefix: &str, n: usize) -> String {
        format!("{prefix}-{n}")
    }

    #[test]
    fn root_and_playlists_survive_segment_flood_beyond_total_limit() {
        let mut resources = Resources::default();
        resources.insert(
            "root".into(),
            &url("https://cdn.example/live/master.m3u8"),
            ResourceKind::Playlist,
        );
        resources.insert(
            "variant-a".into(),
            &url("https://cdn.example/live/variant-a.m3u8"),
            ResourceKind::Playlist,
        );
        resources.insert(
            "variant-b".into(),
            &url("https://cdn.example/live/variant-b.m3u8"),
            ResourceKind::Playlist,
        );
        let flood = MAX_RAW_RESOURCES + 1500;
        for n in 0..flood {
            resources.insert(
                resource_id("seg", n),
                &url(&format!("https://cdn.example/live/seg-{n}.m4s")),
                ResourceKind::Raw,
            );
        }
        assert_eq!(
            resources.get("root").map(|resource| resource.kind),
            Some(ResourceKind::Playlist)
        );
        assert!(
            resources.get("variant-a").is_some(),
            "常用变体不能随分片洪泛被淘汰"
        );
        assert!(resources.get("variant-b").is_some());
        assert!(resources.by_id.len() <= MAX_RESOURCES);
        assert_eq!(
            resources.counts[0] + resources.counts[1],
            resources.by_id.len()
        );
        assert_eq!(resources.by_id.len(), resources.by_url.len());
        assert_eq!(resources.counts[0], 3);
        assert_eq!(resources.counts[1], MAX_RAW_RESOURCES);
        assert!(resources.get(&resource_id("seg", 0)).is_none());
        assert!(resources.get(&resource_id("seg", flood - 1)).is_some());
        assert!(resources.raw.len() <= MAX_RAW_RESOURCES);
    }

    #[test]
    fn playlist_quota_evicts_oldest_non_root_and_keeps_root() {
        let mut resources = Resources::default();
        resources.insert(
            "root".into(),
            &url("https://cdn.example/live/index.m3u8"),
            ResourceKind::Playlist,
        );
        let flood = MAX_PLAYLISTS + 300;
        for n in 0..flood {
            resources.insert(
                resource_id("v", n),
                &url(&format!("https://cdn.example/live/v{n}/index.m3u8")),
                ResourceKind::Playlist,
            );
            assert!(resources.get("root").is_some(), "根清单始终保留");
        }
        assert!(resources.get(&resource_id("v", 0)).is_none());
        assert!(resources.get(&resource_id("v", flood - 1)).is_some());
        assert_eq!(resources.counts[0], MAX_PLAYLISTS);
        assert!(resources.by_id.len() <= MAX_PLAYLISTS);
        // 再灌入超过原始资源额度的分片：清单额度不被挤占，根与最新变体仍在。
        for n in 0..(MAX_RAW_RESOURCES + 100) {
            resources.insert(
                resource_id("r", n),
                &url(&format!("https://cdn.example/live/r{n}.ts")),
                ResourceKind::Raw,
            );
        }
        assert!(resources.get("root").is_some());
        assert!(resources.get(&resource_id("v", flood - 1)).is_some());
        assert_eq!(resources.counts[0], MAX_PLAYLISTS);
        assert_eq!(resources.counts[1], MAX_RAW_RESOURCES);
        assert_eq!(resources.by_id.len(), MAX_RESOURCES);
        assert_eq!(resources.by_id.len(), resources.by_url.len());
    }

    #[test]
    fn root_kind_change_and_dedupe_keep_bounds_and_root() {
        let mut resources = Resources::default();
        let root_url = url("https://cdn.example/live/audio-only");
        // 首次插入的是根资源（Raw），随后按正文嗅探改为 Playlist；根不进淘汰队列。
        assert_eq!(
            resources.insert("root".into(), &root_url, ResourceKind::Raw),
            "root"
        );
        for n in 0..(MAX_RAW_RESOURCES + 50) {
            resources.insert(
                resource_id("r", n),
                &url(&format!("https://cdn.example/live/r{n}.ts")),
                ResourceKind::Raw,
            );
        }
        assert!(resources.get("root").is_some());
        assert!(resources.get(&resource_id("r", 0)).is_none());
        resources.update_kind("root", ResourceKind::Playlist);
        assert_eq!(
            resources.get("root").map(|resource| resource.kind),
            Some(ResourceKind::Playlist)
        );
        assert_eq!(resources.counts[0], 1);
        assert_eq!(resources.counts[1], MAX_RAW_RESOURCES - 1);
        for n in 0..(MAX_PLAYLISTS + 100) {
            let rid = resource_id("p", n);
            resources.insert(
                rid.clone(),
                &url(&format!("https://cdn.example/live/{rid}.m3u8")),
                ResourceKind::Playlist,
            );
        }
        assert!(resources.get("root").is_some(), "根资源改类后仍不淘汰");
        assert_eq!(resources.counts[0], MAX_PLAYLISTS);
        assert_eq!(resources.counts[1], MAX_RAW_RESOURCES - 1);
        assert_eq!(resources.by_id.len(), resources.by_url.len());
        assert!(resources.by_id.len() < MAX_RESOURCES);
        // 同 URL 同类去重：返回已有 ID，不新增、不触发淘汰。
        let before = resources.by_id.len();
        let newest = resource_id("p", MAX_PLAYLISTS + 99);
        let again = resources.insert(
            "duplicate".into(),
            &url(&format!("https://cdn.example/live/{newest}.m3u8")),
            ResourceKind::Playlist,
        );
        assert_eq!(again, newest);
        assert_eq!(resources.by_id.len(), before);
        let root_again = resources.insert("other".into(), &root_url, ResourceKind::Playlist);
        assert_eq!(root_again, "root");
        assert_eq!(resources.by_id.len(), before);
        resources.clear();
        assert!(resources.by_id.is_empty());
        assert!(resources.by_url.is_empty());
        assert_eq!(resources.counts, [0, 0]);
        assert!(resources.root_id.is_none());
    }
    struct AllowBackend;

    impl Backend for AllowBackend {
        fn current(&self, _route: &Route) -> bool {
            true
        }
        fn check_target(
            &self,
            _route: &Route,
            _target: &Target,
        ) -> Result<(), super::super::Verdict> {
            Ok(())
        }
        fn success(&self, _route: &Route, _target: &Target) {}
        fn failed(
            &self,
            _route: &Route,
            _target: &Target,
            _fault: Fault,
        ) -> Result<(), super::super::Verdict> {
            Ok(())
        }
        fn revision(&self, _platform: &str, _purpose: crate::proxy::Purpose) -> u64 {
            0
        }
        fn hold_active(&self, _route: &Route) -> Box<dyn Send> {
            Box::new(())
        }
    }

    pub(in crate::proxy::media) fn test_core(platform: &str, candidate_url: &str) -> Core {
        let candidate = url(candidate_url);
        let (shutdown_tx, _) = watch::channel(false);
        Core {
            port: 1,
            token: String::new(),
            candidate_headers: Mutex::new(Vec::new()),
            candidate_origin: Origin::from_url(&candidate).unwrap(),
            policy: Policy::new(platform, &candidate, false).unwrap(),
            media_route: Route {
                platform: platform.to_string(),
                purpose: crate::proxy::Purpose::Media,
                endpoint: Some("http://127.0.0.1:9".into()),
                direct: false,
                revision: 0,
                target_id: None,
            },
            root_flv_candidate: true,
            allow_browser_cors: false,
            shared_flv: None,
            shared_hls: Mutex::new(None),
            bytes_delivered: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            backend: Arc::new(AllowBackend),
            egress_kind: "direct",
            egress: Egress::Direct {
                client: Arc::new(super::super::egress::DirectClients::new(
                    Default::default(),
                    true,
                )),
            },
            diagnostic: None,
            resources: Mutex::new(Resources::default()),
            failure: Mutex::new(None),
            tunnel_failures: Mutex::new(HashMap::new()),
            tunnel_token: String::new(),
            adapter_port: None,
            tunnel_grants: Mutex::new(HashMap::new()),
            prefetched: Mutex::new(None),
            recording: Default::default(),
            startup_queue: Default::default(),
            sem: Arc::new(Semaphore::new(1)),
            shutdown_tx,
            tasks: Mutex::new(Vec::new()),
            active: Mutex::new(None),
        }
    }

    #[test]
    fn register_resource_rejects_raw_flv_redirect_targets_but_keeps_ordinary_cdn() {
        let douyu = test_core("douyu", "https://huos1a.douyucdn2.cn/live/a.flv");
        assert!(douyu
            .register_resource(
                &url("https://61-147-163-158.bytefcdnrd.com/live/a.flv"),
                ResourceKind::Raw
            )
            .is_err());
        assert!(douyu
            .register_resource(
                &url("https://tc-tct.douyucdn.cn/live/b.flv"),
                ResourceKind::Raw
            )
            .is_ok());
        let huya = test_core("huya", "https://al.flv.huya.com/src/a.flv");
        let tbcache = format!(
            "https://{}.mobgslb.tbcache.com/al.flv.huya.com/src/a.flv",
            "a".repeat(33)
        );
        assert!(huya
            .register_resource(&url(&tbcache), ResourceKind::Raw)
            .is_err());
        assert!(huya
            .register_resource(
                &url("https://al.hls.huya.com/src/a.m3u8"),
                ResourceKind::Playlist
            )
            .is_ok());
    }
}
