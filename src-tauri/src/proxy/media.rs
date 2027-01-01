//! 统一媒体入口：已选平台的受控下载。
//!
//! 每次 `prepare` 为一路媒体在 `127.0.0.1:0` 启动独立授权资源服务：FFmpeg 只拿到带短期随机令牌的
//! 本机资源地址，不获得回源任意地址的能力。Rust 端固定使用传入 `Route` 的实际出口（代理或临时直连），
//! 流式转发 FLV/TS、解析改写 HLS 清单（变体、密钥、初始化段、分片），每个新目标都重新执行域名/端口/
//! 地址策略与会话限制检查，并用 `Purpose::Media` 按目标记账；流内绝不换线，阻断后由进程退出重取流。

mod egress;
mod hls;
mod policy;
mod server;
mod session;
pub(crate) mod share;
mod soop_manifest;
mod soop_ts;
#[cfg(test)]
mod tests;

pub(crate) mod diagnostics {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// 一次虎牙受控流请求的脱敏诊断事件。只含短期序号、状态、布尔值和时间/字节计数，
    /// 不携带 URL、令牌、房间号、代理地址或上游错误原文。
    #[derive(Clone, Debug)]
    pub(crate) struct DiagnosticEvent {
        pub(crate) diagnostic_id: u64,
        pub(crate) state: &'static str,
        pub(crate) status: u16,
        pub(crate) range: bool,
        pub(crate) duration_ms: u64,
        pub(crate) bytes: u64,
        pub(crate) egress: &'static str,
        pub(crate) code: Option<&'static str>,
    }

    pub(crate) struct DiagnosticSession {
        pub(crate) id: u64,
        /// 来自源站的明确拒绝独立于代理阻断，不能触发出口切换。
        rejected: Mutex<Option<(u16, u64)>>,
        #[cfg(test)]
        events: Mutex<Vec<DiagnosticEvent>>,
    }

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    /// 仅虎牙受控会话分配一个短期序号；序号与地址、令牌或 URL 无关。
    pub(crate) fn session(platform: &str) -> Option<Arc<DiagnosticSession>> {
        if !platform.eq_ignore_ascii_case("huya") {
            return None;
        }
        Some(Arc::new(DiagnosticSession {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            rejected: Mutex::new(None),
            #[cfg(test)]
            events: Mutex::new(Vec::new()),
        }))
    }

    // 其他平台录制也需保留服务器明确拒绝和 Retry-After。序号 0 仅收集拒绝，
    // 不开启虎牙专用请求诊断，不把本地转发服务的错误当成源站响应。
    pub(super) fn for_rejection(platform: &str) -> Arc<DiagnosticSession> {
        session(platform).unwrap_or_else(|| {
            Arc::new(DiagnosticSession {
                id: 0,
                rejected: Mutex::new(None),
                #[cfg(test)]
                events: Mutex::new(Vec::new()),
            })
        })
    }

    impl DiagnosticSession {
        pub(super) fn note_status(&self, status: u16, headers: &reqwest::header::HeaderMap) {
            if !matches!(status, 401 | 403 | 412 | 429) {
                return;
            }
            let delay = headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(30)
                .clamp(5, 600);
            if let Ok(mut slot) = self.rejected.lock() {
                if slot.is_none_or(|(_, old)| delay > old) {
                    *slot = Some((status, delay));
                }
            }
        }
        pub(crate) fn rejection(&self) -> Option<(u16, u64)> {
            self.rejected.lock().ok().and_then(|v| *v)
        }

        pub(crate) fn record(&self, event: DiagnosticEvent) {
            debug_assert_eq!(event.diagnostic_id, self.id);
            #[cfg(test)]
            if let Ok(mut events) = self.events.lock() {
                events.push(event.clone());
            }
            tracing::info!(
                target: "omnirec_lib::proxy::media::diag",
                diagnostic_id = event.diagnostic_id,
                state = event.state,
                status = event.status,
                range = event.range,
                duration_ms = event.duration_ms,
                bytes = event.bytes,
                egress = event.egress,
                code = event.code.unwrap_or("-"),
                "虎牙受控媒体流诊断"
            );
        }

        #[cfg(test)]
        pub(crate) fn events(&self) -> Vec<DiagnosticEvent> {
            self.events
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }
}

use std::sync::{Arc, Mutex};

use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use url::Url;

use crate::error::AppError;
use crate::platform::{StreamCandidate, StreamFormat};
use crate::proxy::{Fault, Purpose, Route, Target};

use egress::{build_egress, TlsExtra};
use hls::ResourceKind;
use policy::{sanitize_candidate_headers, Origin, Policy};
use session::{random_token, resource_name, Core, Resources, Session, SESSION_CONCURRENCY};

/// 路由管理层返回的结构化阻断结果（脱离具体管理器类型，便于合成测试）。
#[derive(Clone, Debug)]
pub(crate) struct Verdict {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// 媒体会话向路由管理器记账的最小接口；生产实现调用 `crate::proxy::manager()`。
pub(crate) trait Backend: Send + Sync {
    fn current(&self, route: &Route) -> bool;
    fn check_target(&self, route: &Route, target: &Target) -> Result<(), Verdict>;
    fn success(&self, route: &Route, target: &Target);
    /// 返回 `Ok(())` 表示管理器允许尝试新线路；本会话不会在流内换线，只转为 `proxy_retry`。
    fn failed(&self, route: &Route, target: &Target, fault: Fault) -> Result<(), Verdict>;
    fn revision(&self, platform: &str, purpose: Purpose) -> u64;
    /// 持有该线路的活跃连接计数守卫，随会话释放。
    fn hold_active(&self, route: &Route) -> Box<dyn Send>;
}

struct LiveBackend;

fn intern_code(raw: &str) -> &'static str {
    match raw {
        "proxy_config" => "proxy_config",
        "proxy_restricted" => "proxy_restricted",
        "proxy_unavailable" => "proxy_unavailable",
        "proxy_retry" => "proxy_retry",
        "proxy_stale" => "proxy_stale",
        "proxy_unknown" => "proxy_unknown",
        "media_incompatible" => "media_incompatible",
        _ => "proxy_unknown",
    }
}

fn verdict_from_blocked(blocked: super::Blocked) -> Verdict {
    Verdict {
        code: intern_code(&blocked.code),
        message: blocked.to_string(),
    }
}

impl Backend for LiveBackend {
    fn current(&self, route: &Route) -> bool {
        super::manager().current(route)
    }

    fn check_target(&self, route: &Route, target: &Target) -> Result<(), Verdict> {
        // 已稳定媒体会话使用专用检查：仍服从该会话端点的已知目标限制，但不因全局恢复或
        // 修改代理地址/勾选而中断；首次 prepare 与起播前由 `current()` 另行复核。
        super::manager()
            .check_session_target(route, target)
            .map_err(verdict_from_blocked)
    }

    fn success(&self, route: &Route, target: &Target) {
        super::manager().success(route, target);
    }

    fn failed(&self, route: &Route, target: &Target, fault: Fault) -> Result<(), Verdict> {
        super::manager()
            .failed(route, target, fault)
            .map(|_| ())
            .map_err(verdict_from_blocked)
    }

    fn revision(&self, platform: &str, purpose: Purpose) -> u64 {
        super::manager().revision(platform, purpose)
    }

    fn hold_active(&self, route: &Route) -> Box<dyn Send> {
        Box::new(super::manager().active(route))
    }
}

#[derive(Clone)]
enum InputInner {
    /// 已选平台（代理或临时直连）：受控下载会话。
    Controlled(Arc<Session>),
    /// 未选或关闭代理的普通直连：保持原有 FFmpeg 网络输入，不创建任何本机中转。
    OrdinaryDirect {
        route: Route,
        backend: Arc<dyn Backend>,
    },
}

/// 媒体输入：受控下载持有整路本机服务与短期令牌的 RAII 租约（最后一个克隆释放时关闭监听与连接）；
/// 普通直连只携带原始候选地址、候选头与路由快照。
#[derive(Clone)]
pub struct MediaInput {
    /// 交给 FFmpeg 的地址：受控下载为本机已授权资源地址，普通直连为原始播放地址。
    pub url: String,
    /// 交给 FFmpeg 的请求头：受控下载为空（上游头只留在 Rust 侧），普通直连沿用候选头。
    pub headers: Vec<(String, String)>,
    /// 仅受控 HLS 会话在停录卡住时允许提前关闭本会话连接；普通直连与受控原始流保持原状。
    #[cfg(not(windows))]
    controlled_hls: bool,
    /// 本路输入在探测完成后的实际资源类型是否为 HLS 清单。
    is_playlist: bool,
    /// 本路输入创建时的共享诊断快照（供非敏感日志与测量）。
    share_upstream_id: Option<u64>,
    share_join_order: Option<&'static str>,
    inner: InputInner,
}

impl MediaInput {
    /// 仅录制命令在启动前标记本租约。观看也可能通过 FFmpeg，不能用 CORS 推断。
    pub(crate) fn for_recording(&self) {
        if let InputInner::Controlled(session) = &self.inner {
            session
                .core
                .recording
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn recording_queue_delay(&self) -> std::time::Duration {
        match &self.inner {
            InputInner::Controlled(s) => s
                .core
                .startup_queue
                .lock()
                .map(|q| q.elapsed())
                .unwrap_or_default(),
            InputInner::OrdinaryDirect { .. } => std::time::Duration::ZERO,
        }
    }

    /// 与 Cookie 轮换无关，只有受限 SOOP 输入绑定账号代次。
    pub(crate) fn soop_identity(&self) -> Option<u64> {
        match &self.inner {
            InputInner::Controlled(session) => session.core.policy.soop_identity,
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    pub(crate) fn soop_broadcast(&self) -> Option<&str> {
        match &self.inner {
            InputInner::Controlled(session) => session.core.policy.soop_broadcast.as_deref(),
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    pub(crate) fn is_soop_hls(&self) -> bool {
        self.is_playlist
            && matches!(&self.inner, InputInner::Controlled(s) if s.core.media_route.platform == "soop")
    }

    /// 停录发出 SIGINT 后仍阻塞时，仅释放这一路受控 HLS 会话的本机连接与在途传输，
    /// 让 FFmpeg 从等待网络返回并写完完整尾包。普通直连/受控原始流不做处理；
    /// 不设置故障码、不上报路由失败，也不影响其他会话。返回本次是否实际触发关闭。
    #[cfg(not(windows))]
    pub(crate) fn close_controlled_hls_for_stop(&self) -> bool {
        match &self.inner {
            InputInner::Controlled(session) if self.controlled_hls => {
                if session.core.is_shutdown() {
                    return false;
                }
                session.core.shutdown();
                true
            }
            _ => false,
        }
    }

    /// 受控入口也可能直连，传输方式不能代替实际出口。
    pub(crate) fn diagnostic_route(&self) -> (&'static str, &'static str) {
        match &self.inner {
            InputInner::Controlled(session) => ("controlled", session.core.egress_kind),
            InputInner::OrdinaryDirect { .. } => ("direct", "direct"),
        }
    }

    pub(crate) fn huya_rejection(&self) -> Option<(u16, u64)> {
        match &self.inner {
            InputInner::Controlled(session) => session
                .core
                .diagnostic
                .as_ref()
                .and_then(|d| d.rejection())
                .or_else(|| {
                    session
                        .core
                        .shared_flv
                        .as_ref()
                        .and_then(|s| s.entry().last_rejection())
                }),
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    /// 实际探测结果是否为 HLS 清单（即使原候选标记为 FLV）。
    pub(crate) fn is_playlist(&self) -> bool {
        self.is_playlist
    }

    /// 当前是否与其他活跃消费端共享同一路上游媒体流。
    pub(crate) fn is_shared(&self) -> bool {
        match &self.inner {
            InputInner::Controlled(session) => {
                if let Some(shared) = &session.core.shared_flv {
                    return shared.is_shared();
                }
                if let Ok(guard) = session.core.shared_hls.lock() {
                    if let Some(lease) = guard.as_ref() {
                        return lease.group().is_shared();
                    }
                }
                false
            }
            InputInner::OrdinaryDirect { .. } => false,
        }
    }

    /// 订阅共享状态变化（另一端加入或离开时唤醒）。
    pub(crate) fn share_changed(&self) -> Option<watch::Receiver<bool>> {
        match &self.inner {
            InputInner::Controlled(session) => {
                if let Some(shared) = &session.core.shared_flv {
                    return Some(shared.share_changed());
                }
                if let Ok(guard) = session.core.shared_hls.lock() {
                    if let Some(lease) = guard.as_ref() {
                        return Some(lease.group().share_changed());
                    }
                }
                None
            }
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    /// 订阅共享 FLV 上游结束/错误/慢消费者驱逐通知。
    pub(crate) fn stream_closed(&self) -> Option<watch::Receiver<Option<&'static str>>> {
        match &self.inner {
            InputInner::Controlled(session) => session
                .core
                .shared_flv
                .as_ref()
                .map(|shared| shared.closed_rx()),
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    /// 本消费端已交付给播放器或 FFmpeg 的累计字节数。
    pub(crate) fn bytes_delivered(&self) -> u64 {
        match &self.inner {
            InputInner::Controlled(session) => session
                .core
                .bytes_delivered
                .load(std::sync::atomic::Ordering::Relaxed),
            InputInner::OrdinaryDirect { .. } => 0,
        }
    }

    pub(crate) fn share_upstream_id(&self) -> Option<u64> {
        self.share_upstream_id
    }

    pub(crate) fn share_join_order(&self) -> Option<&'static str> {
        self.share_join_order
    }
    /// 虎牙受控拉流的短期不敏感序号，用于关联媒体层与调用方诊断；同一输入克隆共享，
    /// 最后一个输入释放即失效。普通直连与其他平台返回 `None`。
    pub(crate) fn diagnostic_id(&self) -> Option<u64> {
        match &self.inner {
            InputInner::Controlled(session) => session
                .core
                .diagnostic
                .as_ref()
                .map(|session| session.id)
                .filter(|id| *id != 0),
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn diagnostic_events(&self) -> Vec<diagnostics::DiagnosticEvent> {
        match &self.inner {
            InputInner::Controlled(session) => session
                .core
                .diagnostic
                .as_ref()
                .map(|session| session.events())
                .unwrap_or_default(),
            InputInner::OrdinaryDirect { .. } => Vec::new(),
        }
    }

    /// 最近一次结构化阻断错误码；未发生阻断（含普通直连）时为 `None`。
    pub fn failure(&self) -> Option<&'static str> {
        match &self.inner {
            InputInner::Controlled(session) if !session.core.policy.identity_current() => {
                Some("soop_identity_changed")
            }
            InputInner::Controlled(session) => session.core.failure_code(),
            InputInner::OrdinaryDirect { .. } => None,
        }
    }

    /// 该路输入对应的路由快照是否仍是管理器当前决定，且未发生阻断。
    /// 仅用于启动前复核；已经稳定的流不会因为保存设置或全局恢复而自行退出。
    pub fn current(&self) -> bool {
        match &self.inner {
            InputInner::Controlled(session) => session.current(),
            InputInner::OrdinaryDirect { route, backend } => backend.current(route),
        }
    }
}

/// 清除媒体子进程继承的代理环境变量（变量名大小写不敏感），不修改主进程环境。
pub fn clean_env(cmd: &mut tokio::process::Command) {
    const NAMES: [&str; 4] = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];
    for (key, _) in std::env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if NAMES.contains(&lower.as_str()) {
            cmd.env_remove(&key);
        }
    }
    for name in NAMES {
        cmd.env_remove(name);
        cmd.env_remove(name.to_ascii_uppercase());
    }
}

/// 放在 `-i` 之前的媒体输入参数：
/// - 受控下载：限制 FFmpeg 输入协议为本地 http（含 TLS/crypto 供 HLS 使用），不注入 `-http_proxy` 或中转环境变量；
/// - 普通直连：不增加任何协议限制（HTTPS 等原有输入保持原样），只传递安全的 `-headers`。
pub fn input_args(input: &MediaInput) -> Vec<String> {
    let mut args = Vec::new();
    if let InputInner::Controlled(session) = &input.inner {
        args.push("-protocol_whitelist".to_string());
        args.push("http,tcp,tls,crypto".to_string());
        if session.flv_seekable_zero {
            args.push("-seekable".to_string());
            args.push("0".to_string());
        }
    }
    if !input.headers.is_empty() {
        let mut raw = String::new();
        for (name, value) in &input.headers {
            let name_ok = !name.is_empty()
                && !name.contains(['\r', '\n', ':'])
                && name.bytes().all(|b| b.is_ascii_graphic());
            if !name_ok || value.contains(['\r', '\n']) {
                continue;
            }
            raw.push_str(name);
            raw.push_str(": ");
            raw.push_str(value);
            raw.push_str("\r\n");
        }
        if !raw.is_empty() {
            args.push("-headers".to_string());
            args.push(raw);
        }
    }
    args
}

fn platform_error(code: &'static str, message: impl Into<String>) -> AppError {
    AppError::Platform {
        code,
        message: message.into(),
    }
}

#[derive(Clone, Default)]
pub(crate) struct PrepareOptions {
    pub(crate) backend: Option<Arc<dyn Backend>>,
    pub(crate) allow_loopback: bool,
    pub(crate) tls_extra: TlsExtra,
    pub(crate) allow_browser_cors: bool,
}

/// 构造一路受控媒体输入。返回的 `MediaInput` 必须存活到对应 FFmpeg 进程退出。
pub async fn prepare(route: &Route, candidate: &StreamCandidate) -> Result<MediaInput, AppError> {
    prepare_with(route, candidate, PrepareOptions::default()).await
}

pub(crate) async fn prepare_with(
    route: &Route,
    candidate: &StreamCandidate,
    options: PrepareOptions,
) -> Result<MediaInput, AppError> {
    let diagnostic = diagnostics::session(&route.platform);
    prepare_with_diagnostic(route, candidate, options, diagnostic).await
}

/// 同源共享准备入口：在严格匹配键命中时复用单路上游（FLV 字节流或 HLS 分片组）；
/// 无论直连还是代理模式，均通过本机高熵令牌与策略校验提供给轻量播放器或 FFmpeg。
pub(crate) async fn prepare_shared(
    route: &Route,
    candidate: &StreamCandidate,
    share_ctx: share::ShareContext,
    on_denied: impl FnOnce(u16, u64),
) -> Result<MediaInput, AppError> {
    prepare_shared_with(
        route,
        candidate,
        share_ctx,
        PrepareOptions {
            allow_browser_cors: false,
            ..Default::default()
        },
        share::SharedStreamHub::global(),
        on_denied,
    )
    .await
}

pub(crate) async fn prepare_shared_with(
    route: &Route,
    candidate: &StreamCandidate,
    share_ctx: share::ShareContext,
    options: PrepareOptions,
    hub: Arc<share::SharedStreamHub>,
    on_denied: impl FnOnce(u16, u64),
) -> Result<MediaInput, AppError> {
    let diagnostic = diagnostics::for_rejection(&route.platform);
    let allow_browser_cors = share_ctx.allow_browser_cors || options.allow_browser_cors;
    let raw_url = candidate
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| platform_error("media_incompatible", "流候选缺少播放地址"))?;
    let backend: Arc<dyn Backend> = options
        .backend
        .clone()
        .unwrap_or_else(|| Arc::new(LiveBackend));
    if !backend.current(route) {
        return Err(platform_error(
            "proxy_stale",
            "取流线路已失效，需要重新取流",
        ));
    }
    let mut url =
        Url::parse(raw_url).map_err(|_| platform_error("media_incompatible", "流候选地址无效"))?;
    url.set_fragment(None);
    let root_flv_candidate = candidate.format == StreamFormat::Flv && url.path().ends_with(".flv");
    let root_kind = match candidate.format {
        StreamFormat::Flv | StreamFormat::HttpTs | StreamFormat::AudioOnly => ResourceKind::Raw,
        StreamFormat::Hls => ResourceKind::Playlist,
        StreamFormat::Dash => {
            return Err(platform_error(
                "media_incompatible",
                "受控媒体下载暂不支持 DASH 候选",
            ));
        }
    };
    let policy = Policy::new(&route.platform, &url, options.allow_loopback)
        .map_err(|reason| platform_error("media_incompatible", reason.message()))?
        .bind_identity(candidate);
    let media_route = if route.purpose == Purpose::Media {
        route.clone()
    } else {
        let mut derived = route.clone();
        derived.purpose = Purpose::Media;
        derived.revision = backend.revision(&route.platform, Purpose::Media);
        derived
    };
    let initial_target = Target::from_url(&url)
        .ok_or_else(|| platform_error("media_incompatible", "媒体目标无效"))?;
    if let Err(verdict) = backend.check_target(&media_route, &initial_target) {
        return Err(platform_error(verdict.code, verdict.message));
    }
    let candidate_origin = Origin::from_url(&url)
        .ok_or_else(|| platform_error("media_incompatible", "媒体来源无效"))?;
    let candidate_headers = sanitize_candidate_headers(&candidate.headers);
    let share_key = share::ShareKey::build(&share_ctx, &media_route, candidate);

    // 1. 严格匹配 FLV 共享键：优先尝试复用既有单路上游，未命中时由 leader 启动上游泵。
    if candidate.format == StreamFormat::Flv {
        if let Some(key) = share_key.clone() {
            match hub
                .acquire_flv_slot(
                    key,
                    share_ctx.role,
                    &backend,
                    &media_route,
                    Some(diagnostic.clone()),
                )
                .await
            {
                share::FlvAcquireOutcome::Joined {
                    consumer,
                    diag: sdiag,
                } => {
                    return spawn_shared_flv_consumer(
                        route,
                        media_route,
                        url,
                        candidate_headers,
                        candidate_origin,
                        policy,
                        root_flv_candidate,
                        allow_browser_cors,
                        backend,
                        diagnostic,
                        consumer,
                        sdiag,
                    )
                    .await;
                }
                share::FlvAcquireOutcome::StartLeader {
                    key,
                    id,
                    _lock: leader_lock,
                } => {
                    let (egress, adapter, tunnel_token) =
                        match build_egress(route, &options.tls_extra, options.allow_loopback).await
                        {
                            Ok(built) => built,
                            Err(err) => {
                                if let Some((status, delay)) = diagnostic.rejection() {
                                    on_denied(status, delay);
                                }
                                return Err(err);
                            }
                        };
                    let egress_kind = egress.kind();
                    let active = backend.hold_active(&media_route);
                    let (up_shutdown_tx, _) = watch::channel(false);
                    let upstream_core = Arc::new(Core {
                        port: 0,
                        token: random_token(),
                        candidate_headers: Mutex::new(candidate_headers.clone()),
                        candidate_origin: candidate_origin.clone(),
                        policy: policy.clone(),
                        media_route: media_route.clone(),
                        root_flv_candidate,
                        allow_browser_cors: false,
                        shared_flv: None,
                        shared_hls: Mutex::new(None),
                        bytes_delivered: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                        backend: backend.clone(),
                        egress_kind,
                        egress,
                        diagnostic: Some(diagnostic.clone()),
                        resources: Mutex::new(Resources::default()),
                        failure: Mutex::new(None),
                        tunnel_failures: Mutex::new(std::collections::HashMap::new()),
                        tunnel_token,
                        #[cfg(test)]
                        adapter_port: None,
                        tunnel_grants: Mutex::new(std::collections::HashMap::new()),
                        prefetched: Mutex::new(None),
                        recording: Default::default(),
                        startup_queue: Default::default(),
                        sem: Arc::new(Semaphore::new(SESSION_CONCURRENCY)),
                        shutdown_tx: up_shutdown_tx,
                        tasks: Mutex::new(Vec::new()),
                        active: Mutex::new(Some(active)),
                    });
                    // 若外层超时取消 prepare_shared future，确保已启动的代理适配器任务立即中止。
                    struct CoreShutdownGuard(Option<Arc<Core>>);
                    impl Drop for CoreShutdownGuard {
                        fn drop(&mut self) {
                            if let Some(core) = self.0.take() {
                                core.shutdown();
                            }
                        }
                    }
                    let mut upstream_guard = CoreShutdownGuard(Some(upstream_core.clone()));
                    if let Some(adapter_listener) = adapter {
                        let task = tokio::spawn(egress::run_adapter(
                            adapter_listener,
                            Arc::downgrade(&upstream_core),
                        ));
                        if let Ok(mut tasks) = upstream_core.tasks.lock() {
                            tasks.push(task);
                        }
                    }
                    let diag_ref = diagnostic.clone();
                    let open_result = server::open_raw_for_share(
                        &upstream_core,
                        &url,
                        Some(&move |status, headers| diag_ref.note_status(status, headers)),
                    )
                    .await;
                    let opened = match open_result {
                        Ok(opened) => opened,
                        Err(failure) => {
                            if let Some((status, delay)) = diagnostic.rejection() {
                                on_denied(status, delay);
                            }
                            return Err(platform_error(failure.code, failure.message));
                        }
                    };
                    if opened.is_playlist {
                        // 候选标签为 FLV，但正文实际为 HLS 清单：释放占用的 FLV leader 锁，转受控 HLS。
                        drop(leader_lock);
                        let is_proxy = matches!(upstream_core.egress, egress::Egress::Proxy { .. });
                        if is_proxy {
                            drop(upstream_guard);
                            let hls_opts = PrepareOptions {
                                backend: Some(backend),
                                allow_loopback: options.allow_loopback,
                                tls_extra: options.tls_extra.clone(),
                                allow_browser_cors,
                            };
                            return prepare_with_diagnostic(
                                route,
                                candidate,
                                hls_opts,
                                Some(diagnostic),
                            )
                            .await;
                        }
                        // 直连场景：原地复用已读清单正文与直连客户端，不再二次请求上游。
                        let listener = TcpListener::bind(("127.0.0.1", 0))
                            .await
                            .map_err(AppError::Io)?;
                        let port = listener.local_addr().map_err(AppError::Io)?.port();
                        let root_id = uuid::Uuid::new_v4().simple().to_string();
                        let token = random_token();
                        let mut resources = Resources::default();
                        resources.insert(root_id.clone(), &url, ResourceKind::Playlist);
                        let (shutdown_tx, _) = watch::channel(false);
                        let active_hls = backend.hold_active(&media_route);
                        let direct_egress = match &upstream_core.egress {
                            egress::Egress::Direct { client } => egress::Egress::Direct {
                                client: client.clone(),
                            },
                            egress::Egress::Proxy { .. } | egress::Egress::LocalOnly => {
                                unreachable!()
                            }
                        };
                        drop(upstream_guard);
                        let hls_core = Arc::new(Core {
                            port,
                            token,
                            candidate_headers: Mutex::new(candidate_headers),
                            candidate_origin,
                            policy,
                            media_route,
                            root_flv_candidate,
                            allow_browser_cors,
                            shared_flv: None,
                            shared_hls: Mutex::new(None),
                            bytes_delivered: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                            backend,
                            egress_kind,
                            egress: direct_egress,
                            diagnostic: Some(diagnostic),
                            resources: Mutex::new(resources),
                            failure: Mutex::new(None),
                            tunnel_failures: Mutex::new(std::collections::HashMap::new()),
                            tunnel_token: String::new(),
                            #[cfg(test)]
                            adapter_port: None,
                            tunnel_grants: Mutex::new(std::collections::HashMap::new()),
                            prefetched: Mutex::new(None),
                            recording: Default::default(),
                            startup_queue: Default::default(),
                            sem: Arc::new(Semaphore::new(SESSION_CONCURRENCY)),
                            shutdown_tx,
                            tasks: Mutex::new(Vec::new()),
                            active: Mutex::new(Some(active_hls)),
                        });
                        if let Err(e) = server::controlled_manifest(
                            &hls_core,
                            &opened.prefix,
                            &opened.final_url,
                        ) {
                            let failure = server::manifest_error(&hls_core, e);
                            hls_core.shutdown();
                            return Err(platform_error(failure.code, failure.message));
                        }
                        let http_task = tokio::spawn(server::run_http_server(
                            listener,
                            Arc::downgrade(&hls_core),
                        ));
                        if let Ok(mut tasks) = hls_core.tasks.lock() {
                            tasks.push(http_task);
                        }
                        let local_url = hls_core.local_url(&root_id, "index.m3u8");
                        let session = Arc::new(Session {
                            core: hls_core,
                            original_route: route.clone(),
                            flv_seekable_zero: false,
                        });
                        return Ok(MediaInput {
                            url: local_url,
                            headers: Vec::new(),
                            #[cfg(not(windows))]
                            controlled_hls: true,
                            is_playlist: true,
                            share_upstream_id: None,
                            share_join_order: Some("unshared_playlist"),
                            inner: InputInner::Controlled(session),
                        });
                    }
                    // 检查是否为标准 FLV 头；非 FLV（如未知裸流）仍交付给首消费端但不登记共享。
                    let looks_flv = opened.prefix.len() >= 3 && &opened.prefix[..3] == b"FLV";
                    let active_upstream = upstream_core
                        .active
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take())
                        .unwrap_or_else(|| backend.hold_active(&media_route));
                    let (entry, consumer, sdiag) = hub.register_flv_leader(
                        id,
                        key,
                        media_route.clone(),
                        opened.target.clone(),
                        share_ctx.role,
                        active_upstream,
                        Some(diagnostic.clone()),
                        opened.content_type.clone(),
                        egress_kind,
                        looks_flv,
                    );
                    // 已将 upstream_core 移交上游泵托管，取消超时守卫。
                    upstream_guard.0 = None;
                    share::spawn_flv_upstream_pump(share::FlvUpstreamContext {
                        entry,
                        upstream_core,
                        target: opened.target,
                        prefix: opened.prefix,
                        response: opened.response,
                    });
                    drop(leader_lock);
                    return spawn_shared_flv_consumer(
                        route,
                        media_route,
                        url,
                        candidate_headers,
                        candidate_origin,
                        policy,
                        root_flv_candidate,
                        allow_browser_cors,
                        backend,
                        diagnostic,
                        consumer,
                        sdiag,
                    )
                    .await;
                }
            }
        }
    }

    // 2. HLS 共享组（或未达到共享键条件的 FLV/TS/HLS 受控下载）
    let hls_lease = if candidate.format == StreamFormat::Hls {
        share_key.map(|key| hub.acquire_hls_group(key))
    } else {
        None
    };
    let mut opts = options;
    opts.allow_browser_cors = allow_browser_cors;
    let result = prepare_with_diagnostic_and_hls(
        route,
        candidate,
        opts,
        Some(diagnostic.clone()),
        hls_lease,
    )
    .await;
    if result.is_err() {
        if let Some((status, delay)) = diagnostic.rejection() {
            on_denied(status, delay);
        }
    }
    let _ = root_kind;
    result
}

#[allow(clippy::too_many_arguments)]
async fn spawn_shared_flv_consumer(
    original_route: &Route,
    media_route: Route,
    url: Url,
    candidate_headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
    candidate_origin: Origin,
    policy: Policy,
    root_flv_candidate: bool,
    allow_browser_cors: bool,
    backend: Arc<dyn Backend>,
    diagnostic: Arc<diagnostics::DiagnosticSession>,
    consumer: Arc<share::SharedFlvConsumer>,
    sdiag: share::ShareDiag,
) -> Result<MediaInput, AppError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(AppError::Io)?;
    let port = listener.local_addr().map_err(AppError::Io)?.port();
    let token = random_token();
    let root_id = uuid::Uuid::new_v4().simple().to_string();
    let mut resources = Resources::default();
    resources.insert(root_id.clone(), &url, ResourceKind::Raw);
    let (shutdown_tx, _) = watch::channel(false);
    let egress_kind = consumer.egress_kind;
    let bytes_delivered = consumer.bytes_delivered.clone();
    let core = Arc::new(Core {
        port,
        token,
        candidate_headers: Mutex::new(candidate_headers),
        candidate_origin,
        policy,
        media_route,
        root_flv_candidate,
        allow_browser_cors,
        shared_flv: Some(consumer),
        shared_hls: Mutex::new(None),
        bytes_delivered,
        backend,
        egress_kind,
        egress: egress::Egress::LocalOnly,
        diagnostic: Some(diagnostic),
        resources: Mutex::new(resources),
        failure: Mutex::new(None),
        tunnel_failures: Mutex::new(std::collections::HashMap::new()),
        tunnel_token: String::new(),
        #[cfg(test)]
        adapter_port: None,
        tunnel_grants: Mutex::new(std::collections::HashMap::new()),
        prefetched: Mutex::new(None),
        recording: Default::default(),
        startup_queue: Default::default(),
        sem: Arc::new(Semaphore::new(SESSION_CONCURRENCY)),
        shutdown_tx,
        tasks: Mutex::new(Vec::new()),
        active: Mutex::new(None),
    });
    let http_task = tokio::spawn(server::run_http_server(listener, Arc::downgrade(&core)));
    if let Ok(mut tasks) = core.tasks.lock() {
        tasks.push(http_task);
    }
    let final_name = resource_name(&url, ResourceKind::Raw);
    let local_url = core.local_url(&root_id, &final_name);
    tracing::info!(
        target: "omnirec_lib::stream_share",
        upstream_id = sdiag.upstream_id,
        shared = sdiag.shared,
        subscribers = sdiag.subscribers,
        join_order = sdiag.join_order,
        role = match sdiag.role {
            share::ShareRole::Viewer => "viewer",
            share::ShareRole::Recorder => "recorder",
        },
        egress = egress_kind,
        browser_cors = allow_browser_cors,
        "共享 FLV 消费端已就绪"
    );
    let session = Arc::new(Session {
        core,
        original_route: original_route.clone(),
        // 所有共享 FLV 实时流统一禁止 FFmpeg 二次 Range 回拉，避免重开连接。
        flv_seekable_zero: true,
    });
    Ok(MediaInput {
        url: local_url,
        headers: Vec::new(),
        #[cfg(not(windows))]
        controlled_hls: false,
        is_playlist: false,
        share_upstream_id: Some(sdiag.upstream_id),
        share_join_order: Some(sdiag.join_order),
        inner: InputInner::Controlled(session),
    })
}

/// 预读失败时把源站建议的冷却时间交给对应的录制或观看任务。
pub(crate) async fn prepare_with_rejection(
    route: &Route,
    candidate: &StreamCandidate,
    on_denied: impl FnOnce(u16, u64),
) -> Result<MediaInput, AppError> {
    let diagnostic = diagnostics::for_rejection(&route.platform);
    let result = prepare_with_diagnostic(
        route,
        candidate,
        PrepareOptions::default(),
        Some(diagnostic.clone()),
    )
    .await;
    if result.is_err() {
        if let Some((status, delay)) = diagnostic.rejection() {
            on_denied(status, delay);
        }
    }
    result
}

async fn prepare_with_diagnostic(
    route: &Route,
    candidate: &StreamCandidate,
    options: PrepareOptions,
    diagnostic: Option<Arc<diagnostics::DiagnosticSession>>,
) -> Result<MediaInput, AppError> {
    prepare_with_diagnostic_and_hls(route, candidate, options, diagnostic, None).await
}

async fn prepare_with_diagnostic_and_hls(
    route: &Route,
    candidate: &StreamCandidate,
    options: PrepareOptions,
    diagnostic: Option<Arc<diagnostics::DiagnosticSession>>,
    shared_hls: Option<share::HlsGroupLease>,
) -> Result<MediaInput, AppError> {
    let raw_url = candidate
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| platform_error("media_incompatible", "流候选缺少播放地址"))?;
    let backend: Arc<dyn Backend> = options
        .backend
        .clone()
        .unwrap_or_else(|| Arc::new(LiveBackend));
    if !backend.current(route) {
        return Err(platform_error(
            "proxy_stale",
            "取流线路已失效，需要重新取流",
        ));
    }
    // 普通直连（总开关关闭或未勾选）：非浏览器轻量且未启用 HLS 共享时保留 FFmpeg 原始网络输入，
    // 不建本机服务、不套受控域名/端口策略，也不限制 HTTPS 等原有协议。
    if route.platform != "soop"
        && route.endpoint.is_none()
        && !options.allow_browser_cors
        && shared_hls.is_none()
    {
        let headers = candidate
            .headers
            .iter()
            .filter(|(name, value)| {
                !name.is_empty()
                    && !name.contains(['\r', '\n', ':'])
                    && !value.contains(['\r', '\n'])
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        return Ok(MediaInput {
            url: raw_url.to_string(),
            headers,
            #[cfg(not(windows))]
            controlled_hls: false,
            is_playlist: candidate.format == StreamFormat::Hls,
            share_upstream_id: None,
            share_join_order: None,
            inner: InputInner::OrdinaryDirect {
                route: route.clone(),
                backend,
            },
        });
    }
    let mut url =
        Url::parse(raw_url).map_err(|_| platform_error("media_incompatible", "流候选地址无效"))?;
    url.set_fragment(None);
    let root_flv_candidate = candidate.format == StreamFormat::Flv && url.path().ends_with(".flv");
    // 受控原始根（FLV、TS、AudioOnly）在探测与每次拉取时统一按正文识别是否为 HLS 清单，
    // 不能只靠后缀或格式标签；已知 Hls 候选仍走严格清单校验。
    let root_kind = match candidate.format {
        StreamFormat::Flv | StreamFormat::HttpTs | StreamFormat::AudioOnly => ResourceKind::Raw,
        StreamFormat::Hls => ResourceKind::Playlist,
        StreamFormat::Dash => {
            return Err(platform_error(
                "media_incompatible",
                "受控媒体下载暂不支持 DASH 候选",
            ));
        }
    };
    let policy = Policy::new(&route.platform, &url, options.allow_loopback)
        .map_err(|reason| platform_error("media_incompatible", reason.message()))?
        .bind_identity(candidate);
    // 媒体故障与限制统一按 Purpose::Media 记账，保留传入路线的实际出口与版本快照。
    let media_route = if route.purpose == Purpose::Media {
        route.clone()
    } else {
        let mut derived = route.clone();
        derived.purpose = Purpose::Media;
        derived.revision = backend.revision(&route.platform, Purpose::Media);
        derived
    };
    let initial_target = Target::from_url(&url)
        .ok_or_else(|| platform_error("media_incompatible", "媒体目标无效"))?;
    if let Err(verdict) = backend.check_target(&media_route, &initial_target) {
        return Err(platform_error(verdict.code, verdict.message));
    }
    let candidate_origin = Origin::from_url(&url)
        .ok_or_else(|| platform_error("media_incompatible", "媒体来源无效"))?;
    let candidate_headers = sanitize_candidate_headers(&candidate.headers);
    let (egress, adapter, tunnel_token) =
        build_egress(route, &options.tls_extra, options.allow_loopback).await?;
    #[cfg(test)]
    let adapter_port = match &adapter {
        Some(listener) => Some(listener.local_addr().map_err(AppError::Io)?.port()),
        None => None,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(AppError::Io)?;
    let port = listener.local_addr().map_err(AppError::Io)?.port();
    let token = random_token();
    let root_id = uuid::Uuid::new_v4().simple().to_string();
    let mut resources = Resources::default();
    resources.insert(root_id.clone(), &url, root_kind);
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let active = backend.hold_active(&media_route);
    let egress_kind = egress.kind();
    let share_upstream_id = shared_hls.as_ref().map(|lease| lease.group().id);
    let core = Arc::new(Core {
        port,
        token,
        candidate_headers: Mutex::new(candidate_headers),
        candidate_origin,
        policy,
        media_route,
        root_flv_candidate,
        allow_browser_cors: options.allow_browser_cors,
        shared_flv: None,
        shared_hls: Mutex::new(shared_hls),
        bytes_delivered: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        backend: backend.clone(),
        egress_kind,
        egress,
        diagnostic,
        resources: Mutex::new(resources),
        failure: Mutex::new(None),
        tunnel_failures: Mutex::new(std::collections::HashMap::new()),
        tunnel_token,
        #[cfg(test)]
        adapter_port,
        tunnel_grants: Mutex::new(std::collections::HashMap::new()),
        prefetched: Mutex::new(None),
        recording: Default::default(),
        startup_queue: Default::default(),
        sem: Arc::new(Semaphore::new(SESSION_CONCURRENCY)),
        shutdown_tx,
        tasks: Mutex::new(Vec::new()),
        active: Mutex::new(Some(active)),
    });
    let mut handles = Vec::new();
    handles.push(tokio::spawn(server::run_http_server(
        listener,
        Arc::downgrade(&core),
    )));
    if let Some(adapter_listener) = adapter {
        handles.push(tokio::spawn(egress::run_adapter(
            adapter_listener,
            Arc::downgrade(&core),
        )));
    }
    if let Ok(mut tasks) = core.tasks.lock() {
        tasks.extend(handles);
    }

    let probe = match root_kind {
        ResourceKind::Playlist => server::probe_playlist(&core, &url)
            .await
            .map(|()| ResourceKind::Playlist),
        ResourceKind::Raw => match server::probe_raw(&core, &root_id, &url).await {
            Ok(server::RawProbe::Raw) => Ok(ResourceKind::Raw),
            Ok(server::RawProbe::Playlist) => Ok(ResourceKind::Playlist),
            Err(failure) => Err(failure),
        },
    };
    let final_kind = match probe {
        Ok(kind) => kind,
        Err(failure) => {
            core.shutdown();
            return Err(platform_error(failure.code, failure.message));
        }
    };
    let final_name = resource_name(&url, final_kind);
    if final_kind != root_kind {
        if let Ok(mut guard) = core.resources.lock() {
            guard.update_kind(&root_id, final_kind);
        }
        if final_kind == ResourceKind::Playlist {
            if let Ok(mut guard) = core.prefetched.lock() {
                guard.take();
            }
        }
    }
    let local_url = core.local_url(&root_id, &final_name);
    // 直播 FLV 重开 Range 会丢掉已通过预读的连接，部分 CDN 会直接拒绝第二次请求。
    let flv_seekable_zero = (route.platform.eq_ignore_ascii_case("douyu")
        || route.platform.eq_ignore_ascii_case("huya"))
        && root_flv_candidate
        && final_kind == ResourceKind::Raw;
    let share_join_order = if share_upstream_id.is_some() {
        Some(
            if core
                .shared_hls
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|l| l.group().is_shared()))
                .unwrap_or(false)
            {
                "hls_shared"
            } else {
                "hls_solo"
            },
        )
    } else {
        None
    };
    let session = Arc::new(Session {
        core,
        original_route: route.clone(),
        flv_seekable_zero,
    });
    Ok(MediaInput {
        url: local_url,
        headers: Vec::new(),
        #[cfg(not(windows))]
        controlled_hls: final_kind == ResourceKind::Playlist,
        is_playlist: final_kind == ResourceKind::Playlist,
        share_upstream_id,
        share_join_order,
        inner: InputInner::Controlled(session),
    })
}
