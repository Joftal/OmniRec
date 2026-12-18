//! 弹幕 WSS 统一建连：代理隧道 + 目标 TLS + WebSocket 握手。
//!
//! 本模块不实现选路策略，只使用 路由管理器 提供的 `Route` / `Target` / `tunnel` /
//! `check_target` / `failed`，并把建连错误分成代理健康证据与目标/协议错误。

use std::time::Duration;

use tokio_tungstenite::tungstenite::handshake::client::Request;

use super::{manager, Blocked, Fault, Route, Target, TunnelIo};

/// 四平台弹幕共用的 WebSocket 流类型：
/// 底层是 代理隧道 返回的任意 AsyncRead/AsyncWrite，再由目标 TLS 包裹。
pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<Box<dyn TunnelIo>>>;

/// 目标 TLS 栈选择。当前依赖特性下 tokio-tungstenite 的默认连接器也是
/// native-tls（rustls 特性同时开启时其源码优先 native-tls）；斗鱼仍显式指定
/// NativeTls，避免其网关拒绝 rustls ClientHello。目标 TLS 永远开启，不能关闭。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// 保留各平台原默认选择（与现有连接行为一致）。
    PlatformDefault,
    /// 斗鱼弹幕网关显式要求系统 TLS（NativeTls）。
    NativeTls,
}

/// WSS 建连失败分类。
#[derive(Debug)]
pub enum OpenError {
    /// 仅当前目标被代理策略拒绝：该候选不可用，其他端口/主机仍可尝试。
    TargetRestricted(Blocked),
    /// 平台级阻断：配置错误、双路不可用等，应暂停并等待恢复事件。
    Blocked(Blocked),
    /// 路由管理器 允许安全换线，调用方必须用新路线重做整次前置 HTTP + 握手。
    Switch(Route),
    /// 当前路由已过期，需要重新选路并重做整次操作。
    Stale,
    /// 目标 TLS 校验/握手失败：不影响代理健康，也不自动换出口。
    TargetTls(String),
    /// WebSocket HTTP 握手失败；`status` 仅用于平台判断明确鉴权拒绝。
    Handshake {
        status: Option<u16>,
        message: String,
    },
    /// 目标 TLS/WebSocket 握手超时。
    Timeout(String),
    /// 地址或请求参数不适合安全建连。
    InvalidTarget(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::TargetRestricted(blocked) => {
                write!(f, "弹幕目标被代理策略暂停：{}", blocked.code)
            }
            OpenError::Blocked(blocked) => write!(f, "弹幕代理不可用：{}", blocked.code),
            OpenError::Switch(_) => write!(f, "弹幕代理线路已切换"),
            OpenError::Stale => write!(f, "弹幕代理路由已更新"),
            OpenError::TargetTls(message)
            | OpenError::Timeout(message)
            | OpenError::InvalidTarget(message) => write!(f, "{message}"),
            OpenError::Handshake { message, .. } => write!(f, "{message}"),
        }
    }
}

/// 按固定路由建立一条弹幕 WSS：
/// 1. 校验 WSS 目标与请求 URI 一致、检查目标限制；
/// 2. 通过 路由管理器 `tunnel` 直连或经代理 CONNECT（HTTPS 代理外层 TLS 由 路由管理器 验证）；
/// 3. 在隧道内强制做目标 TLS 校验，再执行 WebSocket 握手；
/// 4. 仅隧道/CONNECT 阶段失败才上报 路由管理器 `failed`，目标 TLS 与握手错误不污染代理健康。
///
/// 握手超时复用调用方传入的 10 秒预算；响应头长度由 tungstenite 的握手状态机
/// 限制（超过上限会返回 AttackAttempt），握手后已读入的额外字节由 tungstenite
/// 保存在 WebSocket 内部缓冲中，不会丢失。
pub async fn open(
    route: &Route,
    url: &str,
    request: Request,
    tls: TlsMode,
    timeout: Duration,
) -> Result<(WsStream, Target), OpenError> {
    let target = validate_wss_target(url, &request)?;

    let proxy = manager();
    if !proxy.current(route) {
        return Err(OpenError::Stale);
    }
    if let Err(blocked) = proxy.check_target(route, &target) {
        return Err(classify_blocked(blocked));
    }

    // 路由管理器 约定：endpoint=None 为直连 TCP，Some 为 HTTP(S) 代理 + CONNECT。
    // Route.direct 表示本会话实际直连（含临时直连），此时绝不把代理地址交给 tunnel。
    let endpoint = if route.direct {
        None
    } else {
        route.endpoint.as_deref()
    };

    let started = tokio::time::Instant::now();
    let deadline = started + timeout;
    let raw = match tokio::time::timeout_at(deadline, super::tunnel(endpoint, &target)).await {
        Ok(Ok(io)) => io,
        Ok(Err(fault)) => return Err(report_failed(route, &target, fault)),
        Err(_) => {
            // tunnel 自身应带阶段超时；这里只是兜底，按临时故障交给 路由管理器 判定，
            // 避免把超时当成目标证书错误或无限等待。
            let fault = if endpoint.is_some() {
                Fault::TemporaryEndpoint
            } else {
                Fault::TemporaryTarget
            };
            return Err(report_failed(route, &target, fault));
        }
    };

    // 目标 TLS 永远开启；错误单独归类，不调用 failed() 破坏代理健康。
    let connector = match tls {
        TlsMode::PlatformDefault | TlsMode::NativeTls => native_tls::TlsConnector::builder()
            .build()
            .map_err(|err| OpenError::TargetTls(format!("初始化弹幕目标 TLS 失败：{err}")))?,
    };
    let connector = tokio_tungstenite::Connector::NativeTls(connector);

    let handshake =
        tokio_tungstenite::client_async_tls_with_config(request, raw, None, Some(connector));
    let (ws, _response) = match tokio::time::timeout_at(deadline, handshake).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Err(classify_handshake_error(err)),
        Err(_) => {
            return Err(OpenError::Timeout(format!(
                "弹幕目标 TLS / WebSocket 握手超时（{} 秒）",
                timeout.as_secs()
            )));
        }
    };
    Ok((ws, target))
}

/// 只验证并推导 WSS 目标，不访问网络；目标 TLS 强制开启的约束在此统一检查。
fn validate_wss_target(url: &str, request: &Request) -> Result<Target, OpenError> {
    let parsed = url::Url::parse(url)
        .map_err(|_| OpenError::InvalidTarget("弹幕地址不是合法 URL".into()))?;
    if parsed.scheme() != "wss" {
        return Err(OpenError::InvalidTarget("弹幕连接必须使用 WSS".into()));
    }
    let target = Target::from_url(&parsed)
        .ok_or_else(|| OpenError::InvalidTarget("弹幕地址缺少主机或端口".into()))?;
    let uri = request.uri();
    if uri.scheme_str() != Some("wss") {
        return Err(OpenError::InvalidTarget("弹幕握手请求必须使用 WSS".into()));
    }
    let uri_host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
    let target_host = target.host.trim_matches(['[', ']']);
    let uri_port = uri.port_u16().unwrap_or(443);
    if !uri_host.eq_ignore_ascii_case(target_host) || uri_port != target.port {
        return Err(OpenError::InvalidTarget(
            "弹幕握手请求与目标主机或端口不一致".into(),
        ));
    }
    Ok(target)
}

fn classify_blocked(blocked: Blocked) -> OpenError {
    match blocked.code.as_str() {
        "proxy_restricted" => OpenError::TargetRestricted(blocked),
        "proxy_stale" => OpenError::Stale,
        _ => OpenError::Blocked(blocked),
    }
}

fn report_failed(route: &Route, target: &Target, fault: Fault) -> OpenError {
    match manager().failed(route, target, fault) {
        Ok(next) => OpenError::Switch(next),
        Err(blocked) => classify_blocked(blocked),
    }
}

fn classify_handshake_error(err: tokio_tungstenite::tungstenite::Error) -> OpenError {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match err {
        WsError::Tls(inner) => OpenError::TargetTls(format!("弹幕目标 TLS 握手失败：{inner}")),
        WsError::Http(response) => {
            let status = response.status().as_u16();
            OpenError::Handshake {
                status: Some(status),
                message: format!("弹幕 WebSocket 握手被拒绝：HTTP {status}"),
            }
        }
        WsError::AttackAttempt => OpenError::Handshake {
            status: None,
            message: "弹幕 WebSocket 握手响应头超过上限".into(),
        },
        other => OpenError::Handshake {
            status: None,
            message: format!("弹幕 WebSocket 握手失败：{other}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_request(uri: &str) -> Request {
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(uri)
            .expect("测试 URI 应可构造请求")
    }

    #[test]
    fn validate_wss_target_rejects_plain_ws_and_mismatched_uri() {
        let request = dummy_request("ws://127.0.0.1:1/sub");
        let err =
            validate_wss_target("ws://127.0.0.1:1/sub", &request).expect_err("ws:// 必须被拒绝");
        assert!(
            matches!(err, OpenError::InvalidTarget(ref m) if m.contains("WSS")),
            "{err:?}"
        );

        let request = dummy_request("wss://127.0.0.1:8443/sub");
        assert!(validate_wss_target("wss://127.0.0.1:8443/sub", &request).is_ok());

        let err = validate_wss_target("wss://127.0.0.1:9443/sub", &request)
            .expect_err("请求目标与目标地址不一致必须拒绝");
        assert!(matches!(err, OpenError::InvalidTarget(_)), "{err:?}");
    }

    #[test]
    fn oversized_handshake_header_error_is_reported_as_protocol_failure() {
        let err = classify_handshake_error(tokio_tungstenite::tungstenite::Error::AttackAttempt);
        match err {
            OpenError::Handshake { status, message } => {
                assert_eq!(status, None);
                assert!(message.contains("响应头"), "{message}");
            }
            other => panic!("应归类为握手失败：{other:?}"),
        }
    }
}
