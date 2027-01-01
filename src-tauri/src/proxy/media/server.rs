//! 本机授权短期资源服务：只接受授权会话的 GET/HEAD，按资源 ID 经受控出口拉取并流式转发。
//!
//! 本机地址仅供 FFmpeg 读取已改写/已登记的媒体资源，不接受任意 URL 回源，也不实现 CONNECT 或 TLS 终止。

mod soop_flush;
mod soop_record;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap as AxumHeaders, Method as AxumMethod, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::Router;
use futures_util::stream;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE,
};
use reqwest::{Method, Response, StatusCode as ReqStatus};
use tokio::net::TcpListener;
use url::Url;

use super::diagnostics::{DiagnosticEvent, DiagnosticSession};
use super::egress::{send_request, RequestSpec};
use super::hls::{
    looks_like_playlist, rewrite_manifest, ManifestError, ResourceKind, MAX_MANIFEST_BYTES,
};
use super::policy::MAX_REDIRECTS;
use super::session::{
    acquire_network, wait_shutdown, Core, Permits, Prefetched, Resource, TransferStage,
    UpstreamFailure, WeakCore,
};
use crate::proxy::Target;

/// 本机请求头上限 16 KiB。
const MAX_LOCAL_HEADER_BYTES: usize = 16 * 1024;
const MANIFEST_READ_TIMEOUT: Duration = Duration::from_secs(20);
const SNIFF_LIMIT: usize = 64 * 1024;

pub(crate) fn router(core: WeakCore) -> Router {
    Router::new().fallback(handle_request).with_state(core)
}

/// 启动本机授权资源服务；关闭信号或任务中止时释放监听器。
pub(crate) async fn run_http_server(listener: TcpListener, core: WeakCore) {
    let Some(initial) = core.upgrade() else {
        return;
    };
    let rx = initial.subscribe_shutdown();
    let soop = initial.media_route.platform == "soop";
    drop(initial);
    let app = router(core);
    if soop {
        let service = app.into_make_service_with_connect_info::<soop_flush::Flush>();
        let _ = axum::serve(soop_flush::SoopListener(listener), service)
            .with_graceful_shutdown(wait_shutdown(rx))
            .await;
        return;
    }
    let _ = axum::serve(listener, app)
        .with_graceful_shutdown(wait_shutdown(rx))
        .await;
}

fn plain(status: StatusCode, message: &'static str) -> AxumResponse {
    (
        status,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            ),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        message,
    )
        .into_response()
}

fn failure_response(failure: UpstreamFailure) -> AxumResponse {
    let status = StatusCode::from_u16(failure.http_status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = plain(status, failure.message);
    // 仅进程内读取消费，避免将本机繁忙、代理拒绝等当作可重试的源站 5xx。
    response.extensions_mut().insert(failure);
    response
}

fn local_failure(
    core: &Core,
    code: &'static str,
    http_status: u16,
    message: &'static str,
) -> AxumResponse {
    core.set_failure(code);
    failure_response(UpstreamFailure::new(code, message, http_status))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 解析并校验单个字节范围；多段、越界格式或非数字一律拒绝。
fn parse_range(header: Option<&HeaderValue>) -> Result<Option<String>, ()> {
    let Some(header) = header else {
        return Ok(None);
    };
    let text = header.to_str().map_err(|_| ())?.trim();
    let spec = text.strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') {
        return Err(());
    }
    let (start, end) = spec.split_once('-').ok_or(())?;
    let digits_ok =
        |s: &str| !s.is_empty() && s.len() <= 18 && s.bytes().all(|b| b.is_ascii_digit());
    match (start.is_empty(), end.is_empty()) {
        (true, true) => return Err(()),
        (true, false) => {
            if !digits_ok(end) || end.bytes().all(|b| b == b'0') {
                return Err(());
            }
        }
        (false, true) => {
            if !digits_ok(start) {
                return Err(());
            }
        }
        (false, false) => {
            if !digits_ok(start) || !digits_ok(end) {
                return Err(());
            }
            let s: u64 = start.parse().map_err(|_| ())?;
            let e: u64 = end.parse().map_err(|_| ())?;
            if s > e {
                return Err(());
            }
        }
    }
    Ok(Some(format!("bytes={start}-{end}")))
}

/// 仅转发 FFmpeg 可能附带的 LL-HLS 阻塞重载参数。
fn sanitize_hls_query(query: &str) -> Option<String> {
    let mut kept: Vec<(&str, &str)> = Vec::new();
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if matches!(key, "_HLS_msn" | "_HLS_part")
            && !value.is_empty()
            && value.len() <= 12
            && value.bytes().all(|b| b.is_ascii_digit())
        {
            kept.push((key, value));
        }
    }
    if kept.is_empty() {
        return None;
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in kept {
        serializer.append_pair(key, value);
    }
    Some(serializer.finish())
}

fn append_query(url: &mut Url, query: &str) {
    let existing = url.query().map(|q| q.to_string()).unwrap_or_default();
    let combined = if existing.is_empty() {
        query.to_string()
    } else {
        format!("{existing}&{query}")
    };
    url.set_query(Some(&combined));
}

fn attach_cors_headers(out: &mut AxumHeaders, origin: &str) {
    if origin.is_empty() {
        return;
    }
    if let Ok(value) = HeaderValue::from_str(origin) {
        out.insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    out.append(axum::http::header::VARY, HeaderValue::from_static("Origin"));
    out.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    out.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range"),
    );
    out.insert(
        axum::http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Accept-Ranges"),
    );
    out.insert(
        axum::http::header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
}

fn with_cors(mut response: AxumResponse, allow: bool, origin: &str) -> AxumResponse {
    if allow && !origin.is_empty() {
        attach_cors_headers(response.headers_mut(), origin);
    }
    response
}

async fn handle_request(State(weak): State<WeakCore>, req: Request) -> AxumResponse {
    let Some(core) = weak.upgrade() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "closed");
    };
    if core.is_shutdown() {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "closed");
    }
    if !core.policy.identity_current() {
        return local_failure(&core, "soop_login", 403, "SOOP 观看权限需要重新确认");
    }
    let response = handle_authorized_request(core.clone(), req).await;
    // 请求可能等过上游、预取或共享缓存。交付前再次核对，含完整缓存响应。
    if !core.policy.identity_current() {
        return local_failure(&core, "soop_login", 403, "SOOP 观看权限需要重新确认");
    }
    if matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT
    ) {
        core.clear_busy();
    }
    response
}

async fn handle_authorized_request(core: Arc<Core>, req: Request) -> AxumResponse {
    let method = req.method().clone();
    let is_head = method == AxumMethod::HEAD;
    let is_options = method == AxumMethod::OPTIONS;
    // 只允许 GET/HEAD（以及轻量观看租约的 OPTIONS 预检）；CONNECT 与其他方法一律拒绝。
    if method != AxumMethod::GET && !is_head && !(is_options && core.allow_browser_cors) {
        let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        response.headers_mut().insert(
            axum::http::header::ALLOW,
            HeaderValue::from_static(if core.allow_browser_cors {
                "GET, HEAD, OPTIONS"
            } else {
                "GET, HEAD"
            }),
        );
        return response;
    }
    let headers = req.headers();
    // Host 必须严格等于本机监听地址，防止 DNS 重绑定或其他本机来源冒用。
    let expected_host = format!("127.0.0.1:{}", core.port);
    let mut host_values = headers.get_all(axum::http::header::HOST).iter();
    let first_host = host_values.next();
    let host_ok = host_values.next().is_none()
        && first_host.is_some_and(|value| {
            value
                .to_str()
                .is_ok_and(|host| host.eq_ignore_ascii_case(&expected_host))
        });
    if !host_ok {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    // 浏览器来源严格复用 StreamServer 白名单；FFmpeg 租约拒绝任何非空 Origin。
    let request_origin = match headers.get(axum::http::header::ORIGIN) {
        None => String::new(),
        Some(value) => match value.to_str() {
            Ok(origin) if !origin.is_empty() => origin.to_string(),
            _ => return plain(StatusCode::FORBIDDEN, "forbidden"),
        },
    };
    if is_options {
        if !crate::stream::server::allowed_origin(&request_origin) {
            return plain(StatusCode::FORBIDDEN, "forbidden");
        }
    } else if !request_origin.is_empty()
        && (!core.allow_browser_cors || !crate::stream::server::allowed_origin(&request_origin))
    {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    // 本机只接受无请求体的读取。
    let has_body = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|len| len > 0)
        || headers.contains_key(axum::http::header::TRANSFER_ENCODING);
    if has_body {
        return plain(StatusCode::BAD_REQUEST, "request body not allowed");
    }
    let header_bytes: usize = headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len() + 4)
        .sum();
    if header_bytes > MAX_LOCAL_HEADER_BYTES {
        return plain(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "headers too large",
        );
    }
    let mut segments = req.uri().path().split('/').filter(|part| !part.is_empty());
    let (Some(token), Some(resource_id)) = (segments.next(), segments.next()) else {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    };
    if !constant_time_eq(token.as_bytes(), core.token.as_bytes()) {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    if is_options {
        let mut response = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(response.headers_mut(), &request_origin);
        return response;
    }
    let (resource, root_resource) = match core.resources.lock() {
        Ok(guard) => (guard.get(resource_id), guard.is_root(resource_id)),
        Err(_) => return plain(StatusCode::SERVICE_UNAVAILABLE, "closed"),
    };
    let Some(resource) = resource else {
        return plain(StatusCode::NOT_FOUND, "unknown resource");
    };
    let root_raw = root_resource && resource.kind == ResourceKind::Raw;
    let range = match parse_range(headers.get(RANGE)) {
        Ok(range) => range,
        Err(()) => {
            let mut response = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            response.headers_mut().insert(
                axum::http::header::CONTENT_RANGE,
                HeaderValue::from_static("bytes */*"),
            );
            return with_cors(response, core.allow_browser_cors, &request_origin);
        }
    };
    if root_raw {
        if let Some(shared_flv) = core.shared_flv.clone() {
            let response = serve_shared_flv(&core, shared_flv, is_head, range.as_deref()).await;
            return with_cors(response, core.allow_browser_cors, &request_origin);
        }
    }
    let hls_query = match resource.kind {
        ResourceKind::Playlist => sanitize_hls_query(req.uri().query().unwrap_or("")),
        ResourceKind::Raw => None,
    };
    if !is_head && range.is_none() {
        let taken = match core.prefetched.lock() {
            Ok(mut guard) => {
                if guard.as_ref().is_some_and(|p| p.resource_id == resource_id) {
                    guard.take()
                } else {
                    None
                }
            }
            Err(_) => None,
        };
        if let Some(prefetched) = taken {
            let permits = match network_permits(&core, None).await {
                Ok(permits) => permits,
                Err(err) => {
                    return with_cors(
                        failure_response(err),
                        core.allow_browser_cors,
                        &request_origin,
                    )
                }
            };
            if let Some(response) = serve_prefetched(&core, prefetched, permits).await {
                return with_cors(response, core.allow_browser_cors, &request_origin);
            }
            return with_cors(
                plain(StatusCode::BAD_GATEWAY, "prefetched response unavailable"),
                core.allow_browser_cors,
                &request_origin,
            );
        }
    } else if resource.kind == ResourceKind::Raw || is_head || range.is_some() {
        // 带 Range/HEAD 或非原始流请求不复用探测连接，直接释放旧探测连接避免占住上游。
        if let Ok(mut guard) = core.prefetched.lock() {
            if guard.as_ref().is_some_and(|p| p.resource_id == resource_id) {
                guard.take();
            }
        }
    }
    let ordered = (root_resource
        && !is_head
        && resource.kind == ResourceKind::Playlist
        && core.media_route.platform == "soop"
        && core.is_recording()
        && range.as_deref().is_none_or(|r| r == "bytes=0-")
        && hls_query.is_none())
    .then(|| resource.clone());
    let response = serve_upstream(&core, resource, root_raw, is_head, range, hls_query).await;
    if let Some(root) = ordered.filter(|_| response.status().is_success()) {
        if let Some(flush) = req
            .extensions()
            .get::<axum::extract::ConnectInfo<soop_flush::Flush>>()
        {
            return soop_record::ordered(core, root, response, flush.0.clone()).await;
        }
    }
    with_cors(response, core.allow_browser_cors, &request_origin)
}

async fn serve_shared_flv(
    core: &Arc<Core>,
    shared: Arc<super::share::SharedFlvConsumer>,
    is_head: bool,
    range: Option<&str>,
) -> AxumResponse {
    if let Some(spec) = range {
        if spec != "bytes=0-" {
            let mut response = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            response.headers_mut().insert(
                axum::http::header::CONTENT_RANGE,
                HeaderValue::from_static("bytes */*"),
            );
            return response;
        }
    }
    let ct = shared
        .content_type
        .as_deref()
        .and_then(|v| HeaderValue::from_str(v).ok())
        .unwrap_or_else(|| HeaderValue::from_static("video/x-flv"));
    if is_head {
        let mut out = AxumResponse::new(Body::empty());
        out.headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, ct);
        out.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        out.headers_mut().insert(
            axum::http::header::ACCEPT_RANGES,
            HeaderValue::from_static("none"),
        );
        out.headers_mut().insert(
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return out;
    }
    let sub = match shared.take_or_subscribe(core.diagnostic.clone()).await {
        Ok(sub) => sub,
        Err(code) => {
            core.set_failure(code);
            return failure_response(UpstreamFailure::new(
                code,
                super::session::failure_message(code),
                super::session::http_status_for(code),
            ));
        }
    };
    let mut out = AxumResponse::new(sub.into_axum_body(
        core.bytes_delivered.clone(),
        shared.closed_tx.clone(),
        Arc::downgrade(core),
        core.subscribe_shutdown(),
        core.diagnostic.clone(),
        200,
        core.egress_kind,
    ));
    let h = out.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, ct);
    h.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    h.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("none"),
    );
    h.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out
}

struct EmitDiag {
    session: Arc<DiagnosticSession>,
    range: bool,
    egress: &'static str,
    started: Instant,
}

impl EmitDiag {
    fn emit(&self, status: u16, state: &'static str, bytes: u64, code: Option<&'static str>) {
        let duration_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.session.record(DiagnosticEvent {
            diagnostic_id: self.session.id,
            state,
            status,
            range: self.range,
            duration_ms,
            bytes,
            egress: self.egress,
            code,
        });
    }
}

/// 非流式请求的诊断上下文；未启用或不满足虎牙根媒体 GET 条件时为空操作。
struct RequestDiag(Option<EmitDiag>);

impl RequestDiag {
    fn new(core: &Core, enabled: bool, range: bool) -> Self {
        let session = if enabled {
            core.diagnostic.clone().filter(|diag| diag.id != 0)
        } else {
            None
        };
        Self(session.map(|session| EmitDiag {
            session,
            range,
            egress: core.egress_kind,
            started: Instant::now(),
        }))
    }

    fn finish(&self, status: u16, state: &'static str, code: Option<&'static str>) {
        if let Some(diag) = &self.0 {
            diag.emit(status, state, 0, code);
        }
    }

    fn stream(self, status: u16, started: Instant, expected: Option<u64>) -> Option<StreamDiag> {
        self.0.map(|mut diag| {
            diag.started = started;
            StreamDiag {
                diag,
                status,
                bytes: 0,
                expected,
                done: false,
            }
        })
    }
}

/// 正文流诊断守卫：未显式完成时析构按取消（已交付声明长度则按 EOF）记账。
struct StreamDiag {
    diag: EmitDiag,
    status: u16,
    bytes: u64,
    expected: Option<u64>,
    done: bool,
}

impl StreamDiag {
    fn add_bytes(&mut self, len: usize) {
        self.bytes = self.bytes.saturating_add(len as u64);
    }

    fn finish(mut self, state: &'static str, code: Option<&'static str>) {
        self.done = true;
        self.diag.emit(self.status, state, self.bytes, code);
    }
}

impl Drop for StreamDiag {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let state = match self.expected {
            Some(expected) if self.bytes >= expected => "eof",
            _ => "cancel",
        };
        self.diag.emit(self.status, state, self.bytes, None);
    }
}

/// 上游声明的正文总长度；只读响应头，不预读正文。
fn declared_content_length(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

struct StreamState {
    core: Arc<Core>,
    target: Target,
    response: Response,
    first: Option<Vec<u8>>,
    done: bool,
    diag: Option<StreamDiag>,
    _permits: Permits,
}

impl StreamState {
    fn finish_diag(&mut self, state: &'static str, code: Option<&'static str>) {
        if let Some(diag) = self.diag.take() {
            diag.finish(state, code);
        }
    }
}

fn stream_body(state: StreamState) -> Body {
    let body_stream = stream::unfold(state, |mut st| async move {
        loop {
            if !st.core.policy.identity_current() {
                st.finish_diag("cancel", None);
                return None;
            }
            if let Some(first) = st.first.take() {
                if !first.is_empty() {
                    st.core
                        .bytes_delivered
                        .fetch_add(first.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    if let Some(diag) = st.diag.as_mut() {
                        diag.add_bytes(first.len());
                    }
                    return Some((Ok::<Vec<u8>, std::io::Error>(first), st));
                }
                continue;
            }
            if st.done {
                return None;
            }
            let shutdown = st.core.subscribe_shutdown();
            let chunk = tokio::select! {
                _ = wait_shutdown(shutdown) => {
                    // 关闭时显式完成取消，守卫析构不再二次记录。
                    st.finish_diag("cancel", None);
                    return None;
                }
                chunk = st.response.chunk() => chunk,
            };
            if !st.core.policy.identity_current() {
                st.finish_diag("cancel", None);
                return None;
            }
            match chunk {
                Ok(Some(bytes)) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    st.core
                        .bytes_delivered
                        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    if let Some(diag) = st.diag.as_mut() {
                        diag.add_bytes(bytes.len());
                    }
                    return Some((Ok(bytes.to_vec()), st));
                }
                Ok(None) => {
                    // 上游正文正常结束（Ok(None)）只记录 EOF，不设置代理故障或改变传输结果。
                    st.finish_diag("eof", None);
                    return None;
                }
                Err(err) => {
                    // 读体中断按目标临时故障归因；不在这里换线，交由进程退出后的重建流程。
                    let code =
                        st.core
                            .report_transfer(&st.target, TransferStage::Body, err.is_timeout());
                    st.done = true;
                    st.finish_diag("read_error", Some(code));
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "upstream media stream interrupted",
                        )),
                        st,
                    ));
                }
            }
        }
    });
    Body::from_stream(body_stream)
}

const PASS_RESPONSE_HEADERS: [HeaderName; 6] = [
    CONTENT_TYPE,
    CONTENT_LENGTH,
    CONTENT_RANGE,
    ACCEPT_RANGES,
    LAST_MODIFIED,
    ETAG,
];

fn copy_response_headers(upstream: &HeaderMap, out: &mut AxumHeaders) {
    for name in PASS_RESPONSE_HEADERS {
        if let Some(value) = upstream.get(&name) {
            if let (Ok(parsed_name), Ok(parsed)) = (
                axum::http::HeaderName::from_bytes(name.as_str().as_bytes()),
                axum::http::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                out.insert(parsed_name, parsed);
            }
        }
    }
    out.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
}

fn upstream_status(status: ReqStatus) -> StatusCode {
    StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

fn is_encoded(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty() && !value.eq_ignore_ascii_case("identity"))
}

/// 上游是否声明这是 HLS 清单（不依赖 URL 后缀）。
fn content_type_is_playlist(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let lower = value.to_ascii_lowercase();
            lower.contains("mpegurl") || lower.contains("m3u8")
        })
}

/// 共享的原始资源前缀读取：首次探测与每次完整/Range GET 都调用。
/// 读到足以判定是否以 `#EXTM3U` 开头（或达到嗅探上限/上游结束）即停止；
/// 已读字节全部返回并原样交给后续流，正常 TS/FLV 与范围响应不丢前缀。
async fn read_raw_prefix(
    core: &Core,
    target: &Target,
    response: &mut Response,
) -> Result<Vec<u8>, UpstreamFailure> {
    let mut prefix: Vec<u8> = Vec::new();
    while let Some(chunk) = read_chunk(core, target, response).await? {
        prefix.extend_from_slice(&chunk);
        if playlist_decidable(&prefix) || prefix.len() >= SNIFF_LIMIT {
            break;
        }
    }
    Ok(prefix)
}

async fn serve_prefetched(
    core: &Arc<Core>,
    prefetched: Prefetched,
    permits: Permits,
) -> Option<AxumResponse> {
    let diag = RequestDiag::new(core, true, false);
    let response = prefetched.response;
    if !response.status().is_success() || is_encoded(&response) {
        diag.finish(502, "unavailable", None);
        return None;
    }
    if content_type_is_playlist(&response) {
        core.set_failure("media_incompatible");
        diag.finish(502, "rejected", Some("media_incompatible"));
        return None;
    }
    let status = upstream_status(response.status());
    let mut out = AxumResponse::new(Body::empty());
    *out.status_mut() = status;
    copy_response_headers(response.headers(), out.headers_mut());
    let target_url = core
        .resources
        .lock()
        .ok()
        .and_then(|guard| guard.get(&prefetched.resource_id))
        .map(|resource| resource.url);
    let Some(target_url) = target_url else {
        diag.finish(502, "unavailable", None);
        return None;
    };
    let Some(target) = Target::from_url(&target_url) else {
        diag.finish(502, "unavailable", None);
        return None;
    };
    let expected = declared_content_length(&response);
    let state = StreamState {
        core: core.clone(),
        target,
        response,
        first: prefetched.first,
        done: false,
        diag: diag.stream(status.as_u16(), Instant::now(), expected),
        _permits: permits,
    };
    *out.body_mut() = stream_body(state);
    Some(out)
}

async fn serve_cached_playlist(core: &Core, blob: &super::share::CachedHlsBlob) -> AxumResponse {
    let rewritten = match controlled_manifest(core, &blob.body, &blob.final_url) {
        Ok(text) => text,
        Err(err) => return manifest_failure(core, err),
    };
    let bytes = rewritten.into_bytes();
    core.bytes_delivered
        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let mut out = AxumResponse::new(Body::from(bytes));
    out.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    out.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    out
}

fn serve_cached_segment(
    core: &Core,
    blob: &super::share::CachedHlsBlob,
    range: Option<&str>,
) -> AxumResponse {
    let total = blob.body.len();
    let content_type = blob
        .content_type
        .as_deref()
        .and_then(|v| HeaderValue::from_str(v).ok());
    let (status, slice, content_range) = match range {
        None => (StatusCode::OK, &blob.body[..], None),
        Some(spec) => {
            let Some(body) = spec.strip_prefix("bytes=") else {
                return plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            };
            let Some((start_s, end_s)) = body.split_once('-') else {
                return plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            };
            if total == 0 {
                let mut res = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                res.headers_mut().insert(
                    axum::http::header::CONTENT_RANGE,
                    HeaderValue::from_static("bytes */0"),
                );
                return res;
            }
            let bounds = match (start_s.is_empty(), end_s.is_empty()) {
                (true, false) => end_s
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .map(|suffix| (total.saturating_sub(suffix), total - 1)),
                (false, true) => start_s
                    .parse::<usize>()
                    .ok()
                    .filter(|start| *start < total)
                    .map(|start| (start, total - 1)),
                (false, false) => match (start_s.parse::<usize>(), end_s.parse::<usize>()) {
                    (Ok(start), Ok(end)) if start < total && start <= end => {
                        Some((start, end.min(total - 1)))
                    }
                    _ => None,
                },
                _ => None,
            };
            let Some((start, end)) = bounds else {
                let mut res = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
                if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    res.headers_mut()
                        .insert(axum::http::header::CONTENT_RANGE, val);
                }
                return res;
            };
            (
                StatusCode::PARTIAL_CONTENT,
                &blob.body[start..=end],
                Some(format!("bytes {start}-{end}/{total}")),
            )
        }
    };
    core.bytes_delivered
        .fetch_add(slice.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let mut data = slice.to_vec();
    if core.media_route.platform == "soop" && !core.allow_browser_cors && slice.len() == total {
        super::soop_ts::mark_boundary(&mut data);
    }
    let mut out = AxumResponse::new(Body::from(data));
    *out.status_mut() = status;
    let h = out.headers_mut();
    if let Some(ct) = content_type {
        h.insert(axum::http::header::CONTENT_TYPE, ct);
    }
    if let Ok(len) = HeaderValue::from_str(&slice.len().to_string()) {
        h.insert(axum::http::header::CONTENT_LENGTH, len);
    }
    if let Some(cr) = content_range {
        if let Ok(val) = HeaderValue::from_str(&cr) {
            h.insert(axum::http::header::CONTENT_RANGE, val);
        }
    }
    h.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    h.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    out
}

async fn wait_hls(
    core: &Core,
    inflight: &super::share::InflightHls,
) -> Result<Option<super::share::CachedHlsBlob>, UpstreamFailure> {
    use super::share::HlsFetchError;
    let result = tokio::select! {
        _ = wait_shutdown(core.subscribe_shutdown()) => return Err(UpstreamFailure::new("media_network", "媒体会话已关闭", 503)),
        result = inflight.wait(core) => result,
    };
    result.map_err(|err| match err {
        HlsFetchError::Status(status, delay) => {
            if let Some(diag) = &core.diagnostic {
                let mut headers = HeaderMap::new();
                if let Some(delay) = delay {
                    headers.insert(reqwest::header::RETRY_AFTER, delay);
                }
                diag.note_status(status, &headers);
            }
            UpstreamFailure::new("media_upstream", "媒体源返回错误状态", status)
        }
        HlsFetchError::Transfer(failure) => {
            core.set_failure(failure.code);
            failure
        }
    })
}

async fn network_permits(
    core: &Core,
    joined: Option<&tokio::sync::Notify>,
) -> Result<Permits, UpstreamFailure> {
    let permits = acquire_network(core, joined).await.ok_or_else(|| {
        if !core.is_shutdown() {
            core.set_failure("media_busy");
        }
        UpstreamFailure::new(
            "media_busy",
            super::session::failure_message("media_busy"),
            503,
        )
    })?;
    if !core.policy.identity_current() {
        core.set_failure("soop_login");
        return Err(UpstreamFailure::new(
            "soop_login",
            "SOOP 观看权限需要重新确认",
            403,
        ));
    }
    Ok(permits)
}

async fn serve_upstream(
    core: &Arc<Core>,
    resource: Resource,
    root_raw: bool,
    is_head: bool,
    range: Option<String>,
    hls_query: Option<String>,
) -> AxumResponse {
    let is_range = range.is_some();
    let diag = RequestDiag::new(core, root_raw && !is_head, is_range);
    let shared_hls = core
        .shared_hls
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|lease| lease.group().clone()));
    // 共享 HLS 组：清单短缓存 + 在途合并；完整分片/密钥/初始化段在途合并 + 缓存 + 本地 Range 切片。
    if !is_head {
        if let Some(group) = shared_hls.as_ref() {
            if resource.kind == ResourceKind::Playlist {
                let mut cache_url = resource.url.clone();
                cache_url.set_fragment(None);
                if let Some(q) = hls_query.as_deref() {
                    append_query(&mut cache_url, q);
                }
                let cache_key = cache_url.as_str().to_string();
                match group.begin_fetch(ResourceKind::Playlist, &cache_key) {
                    super::share::HlsFetchSlot::Hit(blob) => {
                        return serve_cached_playlist(core, &blob).await;
                    }
                    super::share::HlsFetchSlot::Wait(inflight) => {
                        match wait_hls(core, &inflight).await {
                            Err(err) => return failure_response(err),
                            Ok(None) => (),
                            Ok(Some(blob)) => {
                                return serve_cached_playlist(core, &blob).await;
                            }
                        }
                    }
                    super::share::HlsFetchSlot::Fetch(guard) => {
                        let _permits =
                            match network_permits(core, Some(guard.recorder_joined())).await {
                                Ok(permits) => permits,
                                Err(err) => {
                                    guard.failed(&err);
                                    return failure_response(err);
                                }
                            };
                        guard.network_started();
                        let (mut response, final_url, target, _) = match fetch_follow(
                            core,
                            &resource.url,
                            Method::GET,
                            None,
                            hls_query.as_deref(),
                            false,
                        )
                        .await
                        {
                            Ok(fetched) => fetched,
                            Err(failure) => {
                                guard.failed(&failure);
                                return failure_response(failure);
                            }
                        };
                        if !response.status().is_success() {
                            guard.rejected(&response);
                            return plain(
                                upstream_status(response.status()),
                                "media playlist unavailable",
                            );
                        }
                        if is_encoded(&response) {
                            guard.failed(&UpstreamFailure::new(
                                "media_incompatible",
                                "媒体清单编码不受支持",
                                403,
                            ));
                            return local_failure(
                                core,
                                "media_incompatible",
                                403,
                                "媒体清单编码不受支持",
                            );
                        }
                        let body = match read_manifest_body(
                            core,
                            &target,
                            &mut response,
                            Vec::new(),
                        )
                        .await
                        {
                            Ok(body) => body,
                            Err(failure) => {
                                guard.failed(&failure);
                                return failure_response(failure);
                            }
                        };
                        let blob = super::share::CachedHlsBlob {
                            body: body.into(),
                            final_url,
                            content_type: Some("application/vnd.apple.mpegurl".to_string()),
                            cached_at: Instant::now(),
                        };
                        if let Err(err) = controlled_manifest(core, &blob.body, &blob.final_url) {
                            let failure = manifest_error(core, err);
                            guard.failed(&failure);
                            return failure_response(failure);
                        }
                        guard.complete(Some(blob.clone()));
                        return serve_cached_playlist(core, &blob).await;
                    }
                }
            } else if is_range && range.as_deref() != Some("bytes=0-") {
                if let Some(blob) = group.get_cached_segment(resource.url.as_str()) {
                    return serve_cached_segment(core, &blob, range.as_deref());
                }
            } else {
                let cache_key = resource.url.as_str().to_string();
                match group.begin_fetch(ResourceKind::Raw, &cache_key) {
                    super::share::HlsFetchSlot::Hit(blob) => {
                        return serve_cached_segment(core, &blob, range.as_deref());
                    }
                    super::share::HlsFetchSlot::Wait(inflight) => {
                        match wait_hls(core, &inflight).await {
                            Err(err) => return failure_response(err),
                            Ok(None) => (),
                            Ok(Some(blob)) => {
                                return serve_cached_segment(core, &blob, range.as_deref());
                            }
                        }
                    }
                    super::share::HlsFetchSlot::Fetch(guard) => {
                        let permits =
                            match network_permits(core, Some(guard.recorder_joined())).await {
                                Ok(permits) => permits,
                                Err(err) => {
                                    guard.failed(&err);
                                    return failure_response(err);
                                }
                            };
                        guard.network_started();
                        let (mut response, final_url, target, _) =
                            match fetch_follow(core, &resource.url, Method::GET, None, None, false)
                                .await
                            {
                                Ok(fetched) => fetched,
                                Err(failure) => {
                                    guard.failed(&failure);
                                    diag.finish(
                                        failure.http_status,
                                        "fetch_error",
                                        Some(failure.code),
                                    );
                                    return failure_response(failure);
                                }
                            };
                        if !response.status().is_success() {
                            guard.rejected(&response);
                            if root_raw && (400..=599).contains(&response.status().as_u16()) {
                                core.note_upstream_http_error();
                            }
                            let status = upstream_status(response.status());
                            diag.finish(status.as_u16(), "http_status", None);
                            let mut out = plain(status, "upstream media status");
                            out.headers_mut().remove(axum::http::header::CONTENT_TYPE);
                            return out;
                        }
                        if is_encoded(&response) || content_type_is_playlist(&response) {
                            guard.failed(&UpstreamFailure::new(
                                "media_incompatible",
                                "媒体响应格式不受支持",
                                403,
                            ));
                            diag.finish(403, "rejected", Some("media_incompatible"));
                            return local_failure(
                                core,
                                "media_incompatible",
                                403,
                                "媒体响应格式不受支持",
                            );
                        }
                        let body_started = Instant::now();
                        let mut buf = match read_raw_prefix(core, &target, &mut response).await {
                            Ok(prefix) => prefix,
                            Err(failure) => {
                                guard.failed(&failure);
                                diag.finish(failure.http_status, "read_error", Some(failure.code));
                                return failure_response(failure);
                            }
                        };
                        if core.media_route.platform == "soop" && buf.is_empty() {
                            let err = empty_segment();
                            guard.failed(&err);
                            return failure_response(err);
                        }
                        if looks_like_playlist(&buf) {
                            guard.failed(&UpstreamFailure::new(
                                "media_incompatible",
                                "媒体响应格式不受支持",
                                403,
                            ));
                            diag.finish(403, "rejected", Some("media_incompatible"));
                            return local_failure(
                                core,
                                "media_incompatible",
                                403,
                                "媒体资源返回了未改写的 HLS 清单",
                            );
                        }
                        let declared = declared_content_length(&response);
                        let mut too_large = response.status() == ReqStatus::PARTIAL_CONTENT
                            || declared.is_some_and(|len| {
                                len > super::share::HLS_MAX_SEGMENT_BYTES as u64
                            });
                        if !too_large {
                            loop {
                                match read_chunk(core, &target, &mut response).await {
                                    Ok(Some(chunk)) => {
                                        if buf.len().saturating_add(chunk.len())
                                            > super::share::HLS_MAX_SEGMENT_BYTES
                                        {
                                            buf.extend_from_slice(&chunk);
                                            too_large = true;
                                            break;
                                        }
                                        buf.extend_from_slice(&chunk);
                                    }
                                    Ok(None) => break,
                                    Err(failure) => {
                                        guard.failed(&failure);
                                        diag.finish(
                                            failure.http_status,
                                            "read_error",
                                            Some(failure.code),
                                        );
                                        return failure_response(failure);
                                    }
                                }
                            }
                        }
                        if too_large {
                            guard.complete(None);
                            if let Err(failure) = mark_soop_prefix(
                                core,
                                &target,
                                &mut response,
                                &mut buf,
                                root_raw,
                                range.as_deref(),
                            )
                            .await
                            {
                                return failure_response(failure);
                            }
                            let status = upstream_status(response.status());
                            let mut out = AxumResponse::new(Body::empty());
                            *out.status_mut() = status;
                            copy_response_headers(response.headers(), out.headers_mut());
                            let expected = declared_content_length(&response);
                            let state = StreamState {
                                core: core.clone(),
                                target,
                                response,
                                first: (!buf.is_empty()).then_some(buf),
                                done: false,
                                diag: diag.stream(status.as_u16(), body_started, expected),
                                _permits: permits,
                            };
                            *out.body_mut() = stream_body(state);
                            return out;
                        }
                        let content_type = response
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let blob = super::share::CachedHlsBlob {
                            body: buf.into(),
                            final_url,
                            content_type,
                            cached_at: Instant::now(),
                        };
                        guard.complete(Some(blob.clone()));
                        return serve_cached_segment(core, &blob, range.as_deref());
                    }
                }
            }
        }
    }
    let permits = match network_permits(core, None).await {
        Ok(permits) => permits,
        Err(err) => return failure_response(err),
    };
    let method = if is_head { Method::HEAD } else { Method::GET };
    let query = if resource.kind == ResourceKind::Playlist {
        hls_query.as_deref()
    } else {
        None
    };
    let (mut response, final_url, target, _) = match fetch_follow(
        core,
        &resource.url,
        method,
        range.as_deref(),
        query,
        root_raw && core.root_flv_candidate,
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(failure) => {
            diag.finish(failure.http_status, "fetch_error", Some(failure.code));
            return failure_response(failure);
        }
    };
    if resource.kind == ResourceKind::Playlist {
        if !response.status().is_success() {
            return plain(
                upstream_status(response.status()),
                "media playlist unavailable",
            );
        }
        if is_head {
            let mut out = AxumResponse::new(Body::empty());
            out.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.apple.mpegurl"),
            );
            out.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            return out;
        }
        if is_encoded(&response) {
            return local_failure(core, "media_incompatible", 403, "媒体清单编码不受支持");
        }
        let body = match read_manifest_body(core, &target, &mut response, Vec::new()).await {
            Ok(body) => body,
            Err(failure) => return failure_response(failure),
        };
        let rewritten = match controlled_manifest(core, &body, &final_url) {
            Ok(text) => text,
            Err(err) => return manifest_failure(core, err),
        };
        let mut out = AxumResponse::new(Body::from(rewritten.into_bytes()));
        out.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        out.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        return out;
    }
    // 原始媒体流：错误状态直接回传给 FFmpeg，不把源站业务错误记为代理故障。
    if !response.status().is_success() {
        if root_raw && !is_head && (400..=599).contains(&response.status().as_u16()) {
            core.note_upstream_http_error();
        }
        let status = upstream_status(response.status());
        diag.finish(status.as_u16(), "http_status", None);
        let mut out = plain(status, "upstream media status");
        out.headers_mut().remove(axum::http::header::CONTENT_TYPE);
        return out;
    }
    if is_encoded(&response) {
        diag.finish(403, "rejected", Some("media_incompatible"));
        return local_failure(core, "media_incompatible", 403, "媒体响应编码不受支持");
    }
    // 原始资源（含 FLV/TS 根、HLS 分片）绝不把未改写的 HLS 清单当裸流放过。
    if content_type_is_playlist(&response) {
        diag.finish(403, "rejected", Some("media_incompatible"));
        return local_failure(
            core,
            "media_incompatible",
            403,
            "媒体资源返回了未改写的 HLS 清单",
        );
    }
    let status = upstream_status(response.status());
    let mut out = AxumResponse::new(Body::empty());
    *out.status_mut() = status;
    copy_response_headers(response.headers(), out.headers_mut());
    if is_head {
        return out;
    }
    // 首次探测后的每次拉取（完整 GET、Range GET 含 `bytes=0-`）都按正文窥探开头：
    // 上游此时变成清单（即使 MIME 不是清单类型）则拒绝；正常二进制/范围字节作为前缀原样保留，不丢任何字节。
    let body_started = Instant::now();
    let prefix = match read_raw_prefix(core, &target, &mut response).await {
        Ok(prefix) => prefix,
        Err(failure) => {
            diag.finish(failure.http_status, "read_error", Some(failure.code));
            return failure_response(failure);
        }
    };
    if looks_like_playlist(&prefix) {
        diag.finish(403, "rejected", Some("media_incompatible"));
        return local_failure(
            core,
            "media_incompatible",
            403,
            "媒体资源返回了未改写的 HLS 清单",
        );
    }
    if core.media_route.platform == "soop" && !root_raw && prefix.is_empty() {
        return failure_response(empty_segment());
    }
    let mut prefix = prefix;
    if let Err(failure) = mark_soop_prefix(
        core,
        &target,
        &mut response,
        &mut prefix,
        root_raw,
        range.as_deref(),
    )
    .await
    {
        return failure_response(failure);
    }
    let first = if prefix.is_empty() {
        None
    } else {
        Some(prefix)
    };
    let expected = declared_content_length(&response);
    let state = StreamState {
        core: core.clone(),
        target,
        response,
        first,
        done: false,
        diag: diag.stream(status.as_u16(), body_started, expected),
        _permits: permits,
    };
    *out.body_mut() = stream_body(state);
    out
}

// 不能缓存空正文。否则重试会一直命中同一个空分片，序号连续但音视频有缺口。
fn empty_segment() -> UpstreamFailure {
    UpstreamFailure::new("media_upstream", "SOOP 媒体分片为空", 502)
}

async fn mark_soop_prefix(
    core: &Core,
    target: &Target,
    response: &mut Response,
    prefix: &mut Vec<u8>,
    root_raw: bool,
    range: Option<&str>,
) -> Result<(), UpstreamFailure> {
    if core.media_route.platform == "soop"
        && !core.allow_browser_cors
        && !root_raw
        && range.is_none_or(|r| r == "bytes=0-")
        && prefix.first() == Some(&0x47)
    {
        while prefix.len() < super::soop_ts::PREFIX {
            match read_chunk(core, target, response).await {
                Ok(Some(chunk)) => prefix.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(failure) => return Err(failure),
            }
        }
        super::soop_ts::mark_boundary(prefix);
    }
    Ok(())
}

pub(super) fn controlled_manifest(
    core: &Core,
    body: &[u8],
    url: &Url,
) -> Result<String, ManifestError> {
    let cleaned = if core.media_route.platform == "soop" {
        super::soop_manifest::media(body, url)?
    } else {
        std::borrow::Cow::Borrowed(body)
    };
    rewrite_manifest(&cleaned, url, &mut |u, kind| {
        core.register_resource(u, kind)
    })
}

pub(super) fn manifest_error(core: &Core, err: ManifestError) -> UpstreamFailure {
    let (code, status) = if err == ManifestError::NotReady {
        ("stream_not_ready", 503)
    } else {
        ("media_incompatible", 403)
    };
    core.set_failure(code);
    UpstreamFailure::new(code, err.message(), status)
}
fn manifest_failure(core: &Core, err: ManifestError) -> AxumResponse {
    failure_response(manifest_error(core, err))
}

/// 跟随重定向执行一次受控上游请求；每个跳点都重新检查策略、会话限制与敏感头范围。
async fn fetch_follow(
    core: &Core,
    initial: &Url,
    method: Method,
    range: Option<&str>,
    hls_query: Option<&str>,
    allow_flv_redirect: bool,
) -> Result<(Response, Url, Target, bool), UpstreamFailure> {
    let mut special_redirect = false;
    let mut current = initial.clone();
    current.set_fragment(None);
    if let Some(query) = hls_query {
        append_query(&mut current, query);
    }
    let mut upgrade_deadline = None;
    if core.media_route.direct && current.scheme() == "http" {
        let started = tokio::time::Instant::now();
        if let Some(https) = core.policy.direct_https_upgrade(&current).await {
            current = https;
            // 原始 HTTP FLV 在普通直连还有 FFmpeg 兼容路径。给同域 HTTPS 尝试和
            // 首跳 CDN 共用一个时限，在外层 8 秒准备超时前交还控制权。
            if allow_flv_redirect && core.media_route.endpoint.is_none() {
                upgrade_deadline = Some(started + Duration::from_secs(5));
            }
        }
    }
    let mut method = method;
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(current.as_str().to_string());
    let mut hops = 0usize;
    let mut target = core.check_target(&current)?;
    loop {
        let mut headers = HeaderMap::new();
        for (name, value) in core.headers_for_url(&current) {
            headers.insert(name, value);
        }
        if let Some(range) = range {
            if let Ok(value) = HeaderValue::from_str(range) {
                headers.insert(RANGE, value);
            }
        }
        let sending = send_request(
            core,
            &target,
            RequestSpec {
                special_redirect,
                method: method.clone(),
                url: current.clone(),
                headers,
            },
        );
        let response = if let Some(deadline) = upgrade_deadline {
            let result = tokio::time::timeout_at(deadline, sending).await;
            match result {
                Err(_) => return Err(unsupported_https_upgrade()),
                Ok(result) => check_https_upgrade(result)?,
            }
        } else {
            sending.await?
        };
        // 收到源站的 HTTP 响应（含错误状态）说明该目标的传输路径可达。
        core.backend.success(&core.media_route, &target);
        let status = response.status();
        if let Some(diag) = &core.diagnostic {
            diag.note_status(status.as_u16(), response.headers());
        }
        let is_redirect = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);
        #[cfg(test)]
        if !status.is_success() {
            println!(
                "media stage=response status={} hops={hops}",
                status.as_u16()
            );
        }
        let location = response.headers().get(reqwest::header::LOCATION).cloned();
        if !is_redirect {
            return Ok((response, current, target, special_redirect));
        }
        let Some(location) = location else {
            return Ok((response, current, target, special_redirect));
        };
        if special_redirect {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体特例重定向后不允许再次跳转",
                403,
            ));
        }
        if hops >= MAX_REDIRECTS {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体重定向次数过多",
                403,
            ));
        }
        let location = location.to_str().map_err(|_| {
            core.set_failure("media_incompatible");
            UpstreamFailure::new("media_incompatible", "媒体重定向地址无效", 403)
        })?;
        let mut next = current.join(location).map_err(|_| {
            core.set_failure("media_incompatible");
            UpstreamFailure::new("media_incompatible", "媒体重定向地址无效", 403)
        })?;
        next.set_fragment(None);
        // 拒绝 HTTPS 降级到明文 HTTP。
        if current.scheme() == "https" && next.scheme() != "https" {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体重定向不允许降级为明文",
                403,
            ));
        }
        special_redirect = match core.policy.validate_redirect(
            &current,
            &next,
            status.as_u16(),
            allow_flv_redirect && hops == 0,
        ) {
            Ok(used) => used,
            Err(reason) => {
                core.set_failure("media_incompatible");
                return Err(UpstreamFailure::new(
                    "media_incompatible",
                    reason.message(),
                    403,
                ));
            }
        };
        if !visited.insert(next.as_str().to_string()) {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体重定向出现循环",
                403,
            ));
        }
        if status.as_u16() == 303 && method != Method::HEAD {
            method = Method::GET;
        }
        // 每跳都验证了 URL，再按当前会话复查该目标的实际限制。
        target = core.check_validated_target(&next)?;
        hops += 1;
        current = next;
    }
}

fn unsupported_https_upgrade() -> UpstreamFailure {
    UpstreamFailure::new("media_incompatible", "该直播线路暂不支持同域 HTTPS", 502)
}

// 仅协议尝试不可达或 HTTPS 未提供该资源时回退。证书错误、鉴权拒绝、限流等照常上报。
fn check_https_upgrade(
    result: Result<Response, UpstreamFailure>,
) -> Result<Response, UpstreamFailure> {
    match result {
        Err(err) if matches!(err.code, "media_network" | "media_transfer_timeout") => {
            Err(unsupported_https_upgrade())
        }
        Ok(response) if matches!(response.status().as_u16(), 404 | 405 | 421 | 501) => {
            Err(unsupported_https_upgrade())
        }
        other => other,
    }
}

async fn read_chunk(
    core: &Core,
    target: &Target,
    response: &mut Response,
) -> Result<Option<Vec<u8>>, UpstreamFailure> {
    match tokio::time::timeout(MANIFEST_READ_TIMEOUT, response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk.map(|bytes| bytes.to_vec())),
        failure => {
            let timeout = !matches!(failure, Ok(Err(err)) if !err.is_timeout());
            let code = core.report_transfer(target, TransferStage::Body, timeout);
            Err(UpstreamFailure::new(
                code,
                super::session::failure_message(code),
                super::session::http_status_for(code),
            ))
        }
    }
}

async fn read_manifest_body(
    core: &Core,
    target: &Target,
    response: &mut Response,
    mut prefix: Vec<u8>,
) -> Result<Vec<u8>, UpstreamFailure> {
    if prefix.len() > MAX_MANIFEST_BYTES {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            ManifestError::TooLarge.message(),
            403,
        ));
    }
    loop {
        match read_chunk(core, target, response).await? {
            Some(chunk) => {
                if prefix.len() + chunk.len() > MAX_MANIFEST_BYTES {
                    core.set_failure("media_incompatible");
                    return Err(UpstreamFailure::new(
                        "media_incompatible",
                        ManifestError::TooLarge.message(),
                        403,
                    ));
                }
                prefix.extend_from_slice(&chunk);
            }
            None => return Ok(prefix),
        }
    }
}

fn upstream_error(status: ReqStatus) -> UpstreamFailure {
    UpstreamFailure::new("media_upstream", "媒体源返回错误状态", status.as_u16())
}

/// `prepare` 探测：HLS 候选必须返回可改写清单（启用共享组时复用缓存与在途合并）。
pub(crate) async fn probe_playlist(core: &Arc<Core>, url: &Url) -> Result<(), UpstreamFailure> {
    if let Some(group) = core
        .shared_hls
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|lease| lease.group().clone()))
    {
        let mut cache_url = url.clone();
        cache_url.set_fragment(None);
        let cache_key = cache_url.as_str().to_string();
        match group.begin_fetch(ResourceKind::Playlist, &cache_key) {
            super::share::HlsFetchSlot::Hit(blob) => {
                controlled_manifest(core, &blob.body, &blob.final_url)
                    .map_err(|err| manifest_error(core, err))?;
                return Ok(());
            }
            super::share::HlsFetchSlot::Wait(inflight) => {
                if let Some(blob) = wait_hls(core, &inflight).await? {
                    controlled_manifest(core, &blob.body, &blob.final_url)
                        .map_err(|err| manifest_error(core, err))?;
                    return Ok(());
                }
            }
            super::share::HlsFetchSlot::Fetch(guard) => {
                guard.network_started();
                let (mut response, final_url, target, _) =
                    match fetch_follow(core, url, Method::GET, None, None, false).await {
                        Ok(fetched) => fetched,
                        Err(err) => {
                            guard.failed(&err);
                            return Err(err);
                        }
                    };
                if !response.status().is_success() {
                    guard.rejected(&response);
                    return Err(upstream_error(response.status()));
                }
                if is_encoded(&response) {
                    guard.failed(&UpstreamFailure::new(
                        "media_incompatible",
                        "媒体清单编码不受支持",
                        403,
                    ));
                    core.set_failure("media_incompatible");
                    return Err(UpstreamFailure::new(
                        "media_incompatible",
                        "媒体清单编码不受支持",
                        403,
                    ));
                }
                let body = match read_manifest_body(core, &target, &mut response, Vec::new()).await
                {
                    Ok(body) => body,
                    Err(err) => {
                        guard.failed(&err);
                        return Err(err);
                    }
                };
                if let Err(err) = controlled_manifest(core, &body, &final_url) {
                    let failure = manifest_error(core, err);
                    guard.failed(&failure);
                    return Err(failure);
                }
                guard.complete(Some(super::share::CachedHlsBlob {
                    body: body.into(),
                    final_url,
                    content_type: Some("application/vnd.apple.mpegurl".to_string()),
                    cached_at: Instant::now(),
                }));
                return Ok(());
            }
        }
    }
    let (mut response, final_url, target, _) =
        fetch_follow(core, url, Method::GET, None, None, false).await?;
    if !response.status().is_success() {
        return Err(upstream_error(response.status()));
    }
    if is_encoded(&response) {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            "媒体清单编码不受支持",
            403,
        ));
    }
    let body = read_manifest_body(core, &target, &mut response, Vec::new()).await?;
    controlled_manifest(core, &body, &final_url).map_err(|err| manifest_error(core, err))?;
    Ok(())
}

pub(crate) enum RawProbe {
    Raw,
    Playlist,
}

/// `prepare` 探测：所有原始根（FLV/TS/AudioOnly）统一按正文识别是否为 HLS 清单。
/// 是清单则改写并返回 `Playlist`；真实原始流保留已读前缀供 FFmpeg 首次 GET 复用。
pub(crate) async fn probe_raw(
    core: &Arc<Core>,
    root_id: &str,
    url: &Url,
) -> Result<RawProbe, UpstreamFailure> {
    let (mut response, final_url, target, special_redirect) =
        fetch_follow(core, url, Method::GET, None, None, core.root_flv_candidate).await?;
    if !response.status().is_success() {
        return Err(upstream_error(response.status()));
    }
    if is_encoded(&response) {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            "媒体响应编码不受支持",
            403,
        ));
    }
    let prefix = read_raw_prefix(core, &target, &mut response).await?;
    if prefix.is_empty() {
        return Err(UpstreamFailure::new(
            "media_upstream",
            "媒体源未返回数据",
            502,
        ));
    }
    if looks_like_playlist(&prefix) {
        if special_redirect {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体重定向后的响应不能作为媒体清单使用",
                403,
            ));
        }
        let body = read_manifest_body(core, &target, &mut response, prefix).await?;
        controlled_manifest(core, &body, &final_url).map_err(|err| manifest_error(core, err))?;
        return Ok(RawProbe::Playlist);
    }
    if content_type_is_playlist(&response) {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            "媒体清单格式无效",
            403,
        ));
    }
    if let Ok(mut guard) = core.prefetched.lock() {
        *guard = Some(Prefetched {
            resource_id: root_id.to_string(),
            response,
            first: Some(prefix),
        });
    }
    Ok(RawProbe::Raw)
}

/// 供共享 FLV 启动前探测：执行受控重定向、状态校验、编码检查与首段嗅探，返回完整响应供泵任务消费。
pub(crate) struct RawOpenResult {
    pub(crate) response: Response,
    pub(crate) final_url: Url,
    pub(crate) target: Target,
    pub(crate) prefix: Vec<u8>,
    pub(crate) is_playlist: bool,
    pub(crate) content_type: Option<String>,
}

type RejectionHook<'a> = &'a (dyn Fn(u16, &HeaderMap) + Sync);

pub(crate) async fn open_raw_for_share(
    core: &Arc<Core>,
    url: &Url,
    on_rejection: Option<RejectionHook<'_>>,
) -> Result<RawOpenResult, UpstreamFailure> {
    let (mut response, final_url, target, special_redirect) =
        fetch_follow(core, url, Method::GET, None, None, core.root_flv_candidate).await?;
    if !response.status().is_success() {
        if let Some(cb) = on_rejection {
            cb(response.status().as_u16(), response.headers());
        }
        return Err(upstream_error(response.status()));
    }
    if is_encoded(&response) {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            "媒体响应编码不受支持",
            403,
        ));
    }
    let prefix = read_raw_prefix(core, &target, &mut response).await?;
    if prefix.is_empty() {
        return Err(UpstreamFailure::new(
            "media_upstream",
            "媒体源未返回数据",
            502,
        ));
    }
    if looks_like_playlist(&prefix) {
        if special_redirect {
            core.set_failure("media_incompatible");
            return Err(UpstreamFailure::new(
                "media_incompatible",
                "媒体重定向后的响应不能作为媒体清单使用",
                403,
            ));
        }
        let body = read_manifest_body(core, &target, &mut response, prefix).await?;
        controlled_manifest(core, &body, &final_url).map_err(|err| manifest_error(core, err))?;
        return Ok(RawOpenResult {
            response,
            final_url,
            target,
            prefix: body,
            is_playlist: true,
            content_type: Some("application/vnd.apple.mpegurl".to_string()),
        });
    }
    if content_type_is_playlist(&response) {
        core.set_failure("media_incompatible");
        return Err(UpstreamFailure::new(
            "media_incompatible",
            "媒体清单格式无效",
            403,
        ));
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok(RawOpenResult {
        response,
        final_url,
        target,
        prefix,
        is_playlist: false,
        content_type,
    })
}

/// 前缀是否已足以判断是否为 HLS 清单。
fn playlist_decidable(prefix: &[u8]) -> bool {
    let text = prefix.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(prefix);
    let Some(start) = text.iter().position(|b| !b.is_ascii_whitespace()) else {
        return false;
    };
    let rest = &text[start..];
    rest.starts_with(b"#EXTM3U") || rest.len() >= 7
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hv(raw: &str) -> HeaderValue {
        HeaderValue::from_str(raw).unwrap()
    }

    #[test]
    fn optional_https_upgrade_preserves_rejections_and_tls_errors() {
        for status in [200, 302, 401, 403, 404, 405, 412, 421, 429, 501, 503] {
            let response = axum::http::Response::builder()
                .status(status)
                .body(Vec::<u8>::new())
                .unwrap();
            let result = check_https_upgrade(Ok(response.into()));
            if matches!(status, 404 | 405 | 421 | 501) {
                assert_eq!(result.unwrap_err().code, "media_incompatible");
            } else {
                assert_eq!(result.unwrap().status().as_u16(), status);
            }
        }
        for code in [
            "media_network",
            "media_transfer_timeout",
            "media_tls",
            "proxy_stale",
            "proxy_restricted",
        ] {
            let err = check_https_upgrade(Err(UpstreamFailure::new(code, "", 502))).unwrap_err();
            let retry = matches!(code, "media_network" | "media_transfer_timeout");
            assert_eq!(err.code, if retry { "media_incompatible" } else { code });
        }
    }

    #[test]
    fn range_validation_accepts_single_bytes_and_rejects_multi_or_malformed() {
        assert_eq!(parse_range(None), Ok(None));
        for good in ["bytes=0-1023", "bytes=1024-", "bytes=-512", "bytes=0-0"] {
            assert_eq!(
                parse_range(Some(&hv(good))),
                Ok(Some(good.to_string())),
                "{good}"
            );
        }
        for bad in [
            "bytes=0-1,4-5",
            "bytes=",
            "bytes=-",
            "bytes=5-1",
            "items=0-1",
            "bytes=abc-def",
            "bytes=-0",
            "bytes=0-1-2",
            "bytes= 0-1",
            "bytes=0-99999999999999999999999",
        ] {
            assert!(parse_range(Some(&hv(bad))).is_err(), "{bad}");
        }
    }

    #[test]
    fn hls_query_only_forwards_numeric_blocking_params() {
        assert_eq!(
            sanitize_hls_query("_HLS_msn=12&_HLS_part=3&x=1"),
            Some("_HLS_msn=12&_HLS_part=3".to_string())
        );
        assert_eq!(
            sanitize_hls_query("_HLS_msn=abc&_HLS_part=-1&foo=bar"),
            None
        );
        let mut url = Url::parse("https://cdn.example/a.m3u8?token=1").unwrap();
        append_query(&mut url, "_HLS_msn=5");
        assert_eq!(
            url.as_str(),
            "https://cdn.example/a.m3u8?token=1&_HLS_msn=5"
        );
    }
}
