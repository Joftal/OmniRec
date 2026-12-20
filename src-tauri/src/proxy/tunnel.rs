//! 代理底层传输：直连 TCP，或经 HTTP(S) 代理（可选外层 native TLS）+ CONNECT 隧道。
//!
//! 只建立到目标的字节流：不执行目标内层 TLS，不发送业务请求或任何凭据。解析、TCP、
//! 外层 TLS 与 CONNECT 共用 3 秒预算，失败保留阶段与原因码。

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{timeout_at, Instant};

use super::{Fault, Target};

/// 单次建连/复核的总预算，受调用方原总时限约束。
pub(super) const BUDGET: Duration = Duration::from_secs(3);
const MAX_CONNECT_HEADER: usize = 16 * 1024;
const MAX_ENDPOINT_LEN: usize = 2048;

/// 隧道建立后的字节流；不包含目标 TLS。
pub trait TunnelIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> TunnelIo for T {}

/// 带阶段的失败证据，供草稿测试和复核区分代理 TCP、外层 TLS、CONNECT 与目标阶段。
#[derive(Debug, Clone)]
pub(super) struct StageError {
    pub stage: &'static str,
    pub code: &'static str,
    pub status: Option<u16>,
    pub fault: Fault,
}

impl StageError {
    pub(super) fn new(stage: &'static str, code: &'static str, fault: Fault) -> Self {
        Self {
            stage,
            code,
            status: None,
            fault,
        }
    }

    pub(super) fn timed(stage: &'static str, fault: Fault) -> Self {
        Self::new(stage, "timeout", fault)
    }
}

/// 规范化后的代理端点；`host` 为不带方括号的主机名或 IP 字面量。
#[derive(Debug, Clone)]
pub(super) struct ProxyEndpoint {
    https: bool,
    host: String,
    port: u16,
}

/// 解析并防御性校验代理地址：只接受 http/https、无凭据、可选根路径和有效端口。
pub(super) fn parse_endpoint(raw: &str) -> Result<ProxyEndpoint, StageError> {
    let bad = || StageError::new("address", "proxy_config", Fault::Config("proxy_config"));
    let bad_chars = raw.chars().any(|c| c.is_control() || c.is_whitespace());
    if raw.is_empty() || raw.len() > MAX_ENDPOINT_LEN || bad_chars {
        return Err(bad());
    }
    let url = url::Url::parse(raw).map_err(|_| bad())?;
    let https = match url.scheme() {
        "http" => false,
        "https" => true,
        _ => return Err(bad()),
    };
    // 首版只支持免认证代理：带用户信息、查询或非根路径的地址一律拒绝，绝不发送凭据。
    let has_secret =
        !url.username().is_empty() || url.password().is_some() || url.query().is_some();
    if has_secret || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
        return Err(bad());
    }
    let port = url
        .port_or_known_default()
        .filter(|p| *p != 0)
        .ok_or_else(bad)?;
    // host_str 对 IPv6 带方括号，连接与 TLS 校验都需要裸地址。
    let host = url
        .host_str()
        .and_then(bare_host)
        .ok_or_else(bad)?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(bad());
    }
    Ok(ProxyEndpoint { https, host, port })
}

/// 在截止时间前解析主机并顺序连接，区分解析、拒绝、超时与其它建连失败。
async fn connect_tcp(
    host: &str,
    port: u16,
    deadline: Instant,
    stage: &'static str,
    temporary: Fault,
) -> Result<TcpStream, StageError> {
    let Some(bare) = bare_host(host) else {
        return Err(StageError::new(stage, "tcp", temporary));
    };
    if bare.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(StageError::new(stage, "tcp", temporary));
    }
    let addrs: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => match timeout_at(deadline, tokio::net::lookup_host((bare, port))).await {
            Ok(Ok(found)) => found.collect(),
            Ok(Err(_)) => return Err(StageError::new(stage, "dns", temporary)),
            Err(_) => return Err(StageError::timed(stage, temporary)),
        },
    };
    if addrs.is_empty() {
        return Err(StageError::new(stage, "dns", temporary));
    }
    let mut kind = io::ErrorKind::Other;
    for addr in addrs {
        match timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(err)) => kind = err.kind(),
            Err(_) => return Err(StageError::timed(stage, temporary)),
        }
    }
    let code = match kind {
        io::ErrorKind::ConnectionRefused => "refused",
        io::ErrorKind::TimedOut => "timeout",
        _ => "tcp",
    };
    Err(StageError::new(stage, code, temporary))
}

/// 直连目标 TCP（不执行目标 TLS）；仅用于 `tunnel(None, ..)` 与直连复核。
pub(super) async fn direct_tcp(
    target: &Target,
    deadline: Instant,
) -> Result<TcpStream, StageError> {
    connect_tcp(
        &target.host,
        target.port,
        deadline,
        "tcp",
        Fault::TemporaryTarget,
    )
    .await
}

/// 连接代理 TCP；端口拒绝、解析失败或超时属于代理端点临时不可达。
pub(super) async fn proxy_tcp(
    endpoint: &ProxyEndpoint,
    deadline: Instant,
) -> Result<TcpStream, StageError> {
    connect_tcp(
        &endpoint.host,
        endpoint.port,
        deadline,
        "proxy_tcp",
        Fault::TemporaryEndpoint,
    )
    .await
}

/// HTTPS 代理执行外层 TLS（系统信任链、SNI 与主机名校验全开，绝不跳过）。
pub(super) async fn proxy_tls(
    endpoint: &ProxyEndpoint,
    tcp: TcpStream,
    deadline: Instant,
) -> Result<Box<dyn TunnelIo>, StageError> {
    if !endpoint.https {
        return Ok(Box::new(tcp));
    }
    let connector = native_tls::TlsConnector::builder().build();
    let connector = connector
        .map_err(|_| StageError::new("proxy_tls", "proxy_cert", Fault::Config("proxy_cert")))?;
    proxy_tls_with(endpoint, tcp, deadline, connector).await
}

async fn proxy_tls_with(
    endpoint: &ProxyEndpoint,
    tcp: TcpStream,
    deadline: Instant,
    connector: native_tls::TlsConnector,
) -> Result<Box<dyn TunnelIo>, StageError> {
    let connector = tokio_native_tls::TlsConnector::from(connector);
    match timeout_at(deadline, connector.connect(&endpoint.host, tcp)).await {
        Err(_) => Err(StageError::timed("proxy_tls", Fault::TemporaryEndpoint)),
        Ok(Ok(stream)) => Ok(Box::new(stream)),
        Ok(Err(err)) => Err(outer_tls_failure(&err)),
    }
}

// native-tls 的 Schannel 后端不透传底层 io::Error，系统错误文案也随语言变化。
// 只取标准库追加在末尾的系统错误码。证书与信任失败即使同时提到断开也不能兜底。
fn windows_os_error_code(text: &str) -> Option<u32> {
    let (_, code) = text.strip_suffix(')')?.rsplit_once("(os error ")?;
    code.parse::<i32>().ok().map(|value| value as u32)
}

/// 外层 TLS 失败：证书/名称问题归配置错误，连接被关闭/重置归端点临时不可达，
/// 其余握手失败（如把明文端口当 HTTPS 代理）归协议配置错误；均不跳过校验。
fn outer_tls_failure(err: &native_tls::Error) -> StageError {
    classify_outer_tls_failure(&err.to_string())
}

fn classify_outer_tls_failure(display: &str) -> StageError {
    let text = display.trim_end().to_ascii_lowercase();
    let windows_code = windows_os_error_code(&text);
    // Schannel 的证书错误、吊销检查错误及 CERT_E_* / TRUST_E_*。
    if matches!(
        windows_code,
        Some(
            0x8009_0311
                | 0x8009_0322
                | 0x8009_0325
                | 0x8009_0327
                | 0x8009_0328
                | 0x8009_0349
                | 0x8009_0352
                | 0x8009_0353
                | 0x8009_2010
                | 0x8009_2012
                | 0x8009_2013
                | 0x800B_0100..=0x800B_0114
        )
    ) {
        return StageError::new("proxy_tls", "proxy_cert", Fault::Config("proxy_cert"));
    }
    let has = |keys: &[&str]| keys.iter().any(|key| text.contains(key));
    if has(&[
        "cert",
        "trust",
        "hostname",
        "peer name",
        "anchor",
        "authority",
        "validity",
    ]) {
        return StageError::new("proxy_tls", "proxy_cert", Fault::Config("proxy_cert"));
    }
    // 仅已知的 Winsock 网络中断、拒绝、超时和不可达错误归为临时故障。
    if matches!(
        windows_code,
        Some(10050..=10054 | 10057 | 10058 | 10060 | 10061 | 10064 | 10065 | 10101)
    ) || has(&[
        "closed",
        "reset",
        "eof",
        "broken pipe",
        "timeout",
        "timed out",
        "aborted",
    ]) {
        return StageError::new("proxy_tls", "tcp", Fault::TemporaryEndpoint);
    }
    StageError::new("proxy_tls", "tls", Fault::Config("proxy_protocol"))
}

/// 去掉成对的 IPv6 方括号；括号不配对或为空时拒绝。
pub(super) fn bare_host(host: &str) -> Option<&str> {
    let bare = if let Some(inner) = host.strip_prefix('[') {
        inner.strip_suffix(']')?
    } else if host.ends_with(']') {
        return None;
    } else {
        host
    };
    (!bare.is_empty()).then_some(bare)
}

/// 按 RFC 7230 authority-form 格式化 CONNECT 目标：IPv6 加方括号，拒绝注入字符。
pub(super) fn authority(host: &str, port: u16) -> Option<String> {
    let bare = bare_host(host)?;
    let bad = bare.len() > 255 || bare.chars().any(|c| c.is_control() || c.is_whitespace());
    if bad || bare.chars().any(|c| matches!(c, '/' | '@' | '#' | '?')) {
        return None;
    }
    if bare.contains(':') {
        bare.parse::<std::net::Ipv6Addr>().ok()?;
        Some(format!("[{bare}]:{port}"))
    } else {
        Some(format!("{bare}:{port}"))
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 解析 HTTP/1.x 状态行（CONNECT 与隧道内响应共用）；只接受三位状态码。
pub(super) fn parse_status(head: &[u8]) -> Option<u16> {
    let line = head.split(|byte| *byte == b'\n').next()?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut parts = line
        .split(|byte| matches!(*byte, b' ' | b'\t'))
        .filter(|part| !part.is_empty());
    if !parts.next()?.starts_with(b"HTTP/1.") {
        return None;
    }
    let code = parts.next()?;
    if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let status = std::str::from_utf8(code).ok()?.parse::<u16>().ok()?;
    (100..=599).contains(&status).then_some(status)
}

/// 在已建立的代理连接上发送 CONNECT（只含目标主机与端口，不带任何凭据）并解析响应。
pub(super) async fn connect_tunnel(
    mut io: Box<dyn TunnelIo>,
    target: &Target,
    deadline: Instant,
) -> Result<Box<dyn TunnelIo>, StageError> {
    let Some(authority) = authority(&target.host, target.port) else {
        return Err(StageError::new("connect", "proxy_config", Fault::Other));
    };
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    let failed = |code: &'static str, status: Option<u16>, fault: Fault| StageError {
        stage: "connect",
        code,
        status,
        fault,
    };
    let write = async {
        io.write_all(request.as_bytes()).await?;
        io.flush().await
    };
    match timeout_at(deadline, write).await {
        Err(_) => return Err(StageError::timed("connect", Fault::TemporaryTarget)),
        Ok(Err(_)) => return Err(failed("tcp", None, Fault::TemporaryTarget)),
        Ok(Ok(())) => {}
    }
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        let protocol = || failed("http", None, Fault::Config("proxy_protocol"));
        if buf.len() >= MAX_CONNECT_HEADER {
            return Err(protocol());
        }
        let want = (MAX_CONNECT_HEADER - buf.len()).min(chunk.len());
        match timeout_at(deadline, io.read(&mut chunk[..want])).await {
            Err(_) => return Err(StageError::timed("connect", Fault::TemporaryTarget)),
            Ok(Err(_)) | Ok(Ok(0)) => return Err(failed("tcp", None, Fault::TemporaryTarget)),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let status = parse_status(&buf[..header_end])
        .ok_or_else(|| failed("http", None, Fault::Config("proxy_protocol")))?;
    if (200..300).contains(&status) {
        // CONNECT 成功后代理可能已转发目标首批字节，读完的剩余部分必须保留。
        let leftover = buf[header_end + 4..].to_vec();
        if leftover.is_empty() {
            return Ok(io);
        }
        return Ok(Box::new(Prefixed {
            prefix: leftover,
            pos: 0,
            inner: io,
        }));
    }
    Err(match status {
        407 => failed("proxy_auth", Some(407), Fault::Config("proxy_auth")),
        403 => failed("connect_forbidden", Some(403), Fault::Restricted),
        502..=504 => failed("http", Some(status), Fault::TemporaryTarget),
        405 | 501 => failed("http", Some(status), Fault::Config("proxy_protocol")),
        _ => failed("http", Some(status), Fault::Other),
    })
}

/// 先返回已读过的隧道首包字节，再透传底层流。
struct Prefixed {
    prefix: Vec<u8>,
    pos: usize,
    inner: Box<dyn TunnelIo>,
}

impl AsyncRead for Prefixed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.remaining());
            buf.put_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos >= self.prefix.len() {
                self.prefix = Vec::new();
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Prefixed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 建立代理 TCP + 外层 TLS 连接（不发 CONNECT、不带凭据、不做目标 TLS）。
pub(super) async fn open_proxy(
    raw: &str,
    deadline: Instant,
) -> Result<Box<dyn TunnelIo>, StageError> {
    let endpoint = parse_endpoint(raw)?;
    let tcp = proxy_tcp(&endpoint, deadline).await?;
    proxy_tls(&endpoint, tcp, deadline).await
}

/// 建立到目标的字节流：`None` 直连 TCP；`Some` 经代理 TCP + 外层 TLS + CONNECT。
/// 返回的流尚未执行目标 TLS，失败时按阶段归类为 [`Fault`]。
pub async fn tunnel(endpoint: Option<&str>, target: &Target) -> Result<Box<dyn TunnelIo>, Fault> {
    let deadline = Instant::now() + BUDGET;
    if let Some(raw) = endpoint {
        let io = open_proxy(raw, deadline).await.map_err(|err| err.fault)?;
        connect_tunnel(io, target, deadline)
            .await
            .map_err(|err| err.fault)
    } else {
        let stream = direct_tcp(target, deadline)
            .await
            .map_err(|err| err.fault)?;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use std::process::Command;
    use std::sync::OnceLock;

    /// 运行时在隔离临时目录用 openssl 合成的专用测试根 CA 与 localhost 叶子证书；
    /// 私钥与根证书不进入源码或仓库，也不写入系统信任设置。
    pub struct TestTls {
        root_pem: Vec<u8>,
        cert_pem: Vec<u8>,
        key_pem: Vec<u8>,
    }

    /// 单测共用本机回环端口与简短的 3 秒超时预算：串行执行，避免并行用例复用端口互相干扰。
    pub async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    pub fn test_tls() -> Option<&'static TestTls> {
        static TLS: OnceLock<Option<TestTls>> = OnceLock::new();
        TLS.get_or_init(|| {
            // 只有 macOS 单测依赖本机 openssl；其它平台不硬依赖，相关用例跳过 TLS 部分。
            if cfg!(target_os = "macos") {
                Some(generate().expect("调用本机 openssl 合成测试证书失败"))
            } else {
                None
            }
        })
        .as_ref()
    }

    fn openssl(dir: &std::path::Path, args: &[&str]) -> Result<(), String> {
        let output = Command::new("openssl")
            .current_dir(dir)
            .args(args)
            .output()
            .map_err(|err| format!("无法启动 openssl：{err}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "openssl {} 失败：{}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    fn make_csr(path: &std::path::Path, stem: &str, cn: &str) -> Result<(), String> {
        let key = format!("{stem}.key");
        let csr = format!("{stem}.csr");
        let subject = format!("/CN={cn}");
        openssl(
            path,
            &[
                "req", "-new", "-newkey", "rsa:2048", "-nodes", "-sha256", "-keyout", &key, "-out",
                &csr, "-subj", &subject,
            ],
        )
    }

    fn sign_csr(
        path: &std::path::Path,
        csr: &str,
        cert: &str,
        days: &str,
        ext: &str,
        issuer: &[&str],
    ) -> Result<(), String> {
        let mut args = vec![
            "x509", "-req", "-in", csr, "-sha256", "-days", days, "-extfile", ext, "-out", cert,
        ];
        args.extend_from_slice(issuer);
        openssl(path, &args)
    }

    fn generate() -> Result<TestTls, String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let path = dir.path();
        std::fs::write(
            path.join("ca.ext"),
            "basicConstraints=critical,CA:TRUE\n\
             keyUsage=critical,keyCertSign,cRLSign\n\
             subjectKeyIdentifier=hash\n",
        )
        .map_err(|err| err.to_string())?;
        std::fs::write(
            path.join("leaf.ext"),
            "basicConstraints=critical,CA:FALSE\n\
             keyUsage=critical,digitalSignature,keyEncipherment\n\
             extendedKeyUsage=serverAuth\n\
             subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\n",
        )
        .map_err(|err| err.to_string())?;

        // 专用测试根 CA：自签、CA:TRUE，仅作为本进程测试信任锚，不写入系统信任。
        make_csr(path, "ca", "OmniRec Test Root CA")?;
        sign_csr(
            path,
            "ca.csr",
            "ca.pem",
            "30",
            "ca.ext",
            &["-signkey", "ca.key"],
        )?;

        // 独立的 localhost 叶子证书：CA:FALSE、serverAuth、SHA256，私钥转为 PKCS#8。
        make_csr(path, "leaf", "localhost")?;
        openssl(
            path,
            &[
                "pkcs8", "-topk8", "-nocrypt", "-in", "leaf.key", "-out", "leaf.pk8",
            ],
        )?;
        sign_csr(
            path,
            "leaf.csr",
            "leaf.pem",
            "7",
            "leaf.ext",
            &["-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial"],
        )?;

        let read = |name: &str| std::fs::read(path.join(name)).map_err(|err| err.to_string());
        Ok(TestTls {
            root_pem: read("ca.pem")?,
            cert_pem: read("leaf.pem")?,
            key_pem: read("leaf.pk8")?,
        })
    }

    impl TestTls {
        pub fn identity(&self) -> native_tls::Identity {
            native_tls::Identity::from_pkcs8(&self.cert_pem, &self.key_pem)
                .expect("合成测试叶子证书与 PKCS#8 私钥应可解析")
        }

        pub fn acceptor(&self) -> native_tls::TlsAcceptor {
            native_tls::TlsAcceptor::builder(self.identity())
                .build()
                .expect("测试 TLS 服务端应可构造")
        }

        /// 仅测试用信任锚：只额外加入测试根证书，仍开启完整证书链与主机名校验，不跳过任何校验。
        pub fn trusted_connector(&self) -> native_tls::TlsConnector {
            let root = native_tls::Certificate::from_pem(&self.root_pem)
                .expect("合成测试根证书应可载入信任锚");
            native_tls::TlsConnector::builder()
                .add_root_certificate(root)
                .build()
                .expect("测试 TLS 客户端应可构造")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::test_tls;
    use super::*;
    use tokio::net::TcpListener;

    fn target(host: &str, port: u16) -> Target {
        Target {
            host: host.to_string(),
            port,
            tunnel: true,
        }
    }

    fn expect_io(result: Result<Box<dyn TunnelIo>, Fault>, msg: &str) -> Box<dyn TunnelIo> {
        match result {
            Ok(io) => io,
            Err(err) => panic!("{msg}: {err:?}"),
        }
    }

    fn expect_fault(result: Result<Box<dyn TunnelIo>, Fault>, msg: &str) -> Fault {
        match result {
            Ok(_) => panic!("{msg}"),
            Err(err) => err,
        }
    }

    async fn serve_once(response: &'static str) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 512];
            while find_header_end(&buf).is_none() {
                let n = sock.read(&mut tmp).await.expect("read request");
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            sock.write_all(response.as_bytes())
                .await
                .expect("write response");
            buf
        });
        (port, handle)
    }

    #[test]
    fn endpoint_parse_rejects_credentials_and_bad_schemes() {
        for raw in [
            "",
            "socks5://127.0.0.1:1080",
            "http://user:secret@127.0.0.1:7890",
            "http://127.0.0.1:7890/path",
            "http://127.0.0.1:7890?x=1",
            "http://127.0.0.1:7890#frag",
            "http://127.0.0.1:7890\\x",
        ] {
            let err = parse_endpoint(raw).expect_err(raw);
            assert_eq!(err.fault, Fault::Config("proxy_config"), "{raw}");
            assert_eq!(err.code, "proxy_config");
        }
        let http = parse_endpoint("http://127.0.0.1:7890").expect("http endpoint");
        assert!(!http.https);
        assert_eq!((http.host.as_str(), http.port), ("127.0.0.1", 7890));
        let v6 = parse_endpoint("http://[::1]:8080").expect("ipv6 endpoint");
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 8080));
        let tls = parse_endpoint("HTTPS://Proxy.Example.COM:443/").expect("https endpoint");
        assert!(tls.https);
        assert_eq!((tls.host.as_str(), tls.port), ("proxy.example.com", 443));
    }

    #[test]
    fn authority_formats_ipv6_and_rejects_injection() {
        assert_eq!(
            authority("example.com", 443).as_deref(),
            Some("example.com:443")
        );
        assert_eq!(authority("[::1]", 8501).as_deref(), Some("[::1]:8501"));
        assert_eq!(
            authority("2001:db8::1", 443).as_deref(),
            Some("[2001:db8::1]:443")
        );
        assert!(authority("bad host", 443).is_none());
        assert!(authority("evil\r\nX: y", 443).is_none());
        assert!(authority("[::1", 443).is_none());
    }

    #[tokio::test]
    async fn connect_tunnel_sends_clean_request_and_preserves_leftover() {
        let _guard = super::test_support::serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while find_header_end(&buf).is_none() {
                let n = sock.read(&mut tmp).await.expect("read connect");
                buf.extend_from_slice(&tmp[..n]);
            }
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nEARLY")
                .await
                .expect("write 200");
            let mut ping = [0u8; 4];
            sock.read_exact(&mut ping).await.expect("read ping");
            sock.write_all(b"PONG").await.expect("write pong");
            buf
        });
        let mut io = expect_io(
            tunnel(
                Some(&format!("http://127.0.0.1:{port}")),
                &target("example.invalid", 443),
            )
            .await,
            "tunnel should open",
        );
        let mut early = [0u8; 5];
        io.read_exact(&mut early).await.expect("leftover bytes");
        assert_eq!(&early, b"EARLY");
        io.write_all(b"ping").await.expect("write through tunnel");
        let mut pong = [0u8; 4];
        io.read_exact(&mut pong).await.expect("echo through tunnel");
        assert_eq!(&pong, b"PONG");
        let request = server.await.expect("server task");
        assert_eq!(
            request, b"CONNECT example.invalid:443 HTTP/1.1\r\nHost: example.invalid:443\r\n\r\n",
            "CONNECT 只能携带目标和 Host，不能带凭据或其它头"
        );
        let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
        for forbidden in [
            "proxy-authorization",
            "authorization",
            "cookie",
            "user-agent",
        ] {
            assert!(!text.contains(forbidden), "不得携带 {forbidden}");
        }
    }

    #[tokio::test]
    async fn connect_status_maps_forbidden_auth_and_temporary() {
        let _guard = super::test_support::serial().await;
        let cases: [(&'static str, Fault); 7] = [
            ("HTTP/1.1 403 Forbidden\r\n\r\n", Fault::Restricted),
            (
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n",
                Fault::Config("proxy_auth"),
            ),
            ("HTTP/1.1 502 Bad Gateway\r\n\r\n", Fault::TemporaryTarget),
            (
                "HTTP/1.1 503 Service Unavailable\r\n\r\n",
                Fault::TemporaryTarget,
            ),
            (
                "HTTP/1.1 504 Gateway Timeout\r\n\r\n",
                Fault::TemporaryTarget,
            ),
            (
                "HTTP/1.1 501 Not Implemented\r\n\r\n",
                Fault::Config("proxy_protocol"),
            ),
            ("HTTP/1.1 500 Internal Server Error\r\n\r\n", Fault::Other),
        ];
        for (response, expected) in cases {
            let (port, server) = serve_once(response).await;
            let err = expect_fault(
                tunnel(
                    Some(&format!("http://127.0.0.1:{port}")),
                    &target("example.com", 443),
                )
                .await,
                "代理非 2xx 应失败",
            );
            assert_eq!(err, expected, "{response}");
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn malformed_or_oversized_connect_response_is_protocol_error() {
        let _guard = super::test_support::serial().await;
        let (port, server) = serve_once("NOT-HTTP 200\r\n\r\n").await;
        let err = expect_fault(
            tunnel(
                Some(&format!("http://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "非 HTTP 响应应失败",
        );
        assert_eq!(err, Fault::Config("proxy_protocol"));
        let _ = server.await;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let big = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut tmp = [0u8; 512];
            let _ = sock.read(&mut tmp).await;
            let junk = vec![b'a'; 20 * 1024];
            let _ = sock.write_all(&junk).await;
        });
        let err = expect_fault(
            tunnel(
                Some(&format!("http://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "超长响应头应失败",
        );
        assert_eq!(err, Fault::Config("proxy_protocol"));
        let _ = big.await;
    }

    #[tokio::test]
    async fn refused_proxy_is_temporary_endpoint() {
        let _guard = super::test_support::serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let err = expect_fault(
            tunnel(
                Some(&format!("http://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "未监听的代理端口应失败",
        );
        assert_eq!(err, Fault::TemporaryEndpoint);
    }

    #[tokio::test]
    async fn ipv6_proxy_and_direct_target_are_supported() {
        let _guard = super::test_support::serial().await;
        let listener = TcpListener::bind("[::1]:0").await.expect("bind ipv6");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while find_header_end(&buf).is_none() {
                let n = sock.read(&mut tmp).await.expect("read connect");
                buf.extend_from_slice(&tmp[..n]);
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .expect("write 200");
            buf
        });
        let io = expect_io(
            tunnel(Some(&format!("http://[::1]:{port}")), &target("::1", 8443)).await,
            "IPv6 代理应建立隧道",
        );
        drop(io);
        let request = server.await.expect("server task");
        assert!(
            request.starts_with(b"CONNECT [::1]:8443 HTTP/1.1\r\n"),
            "{request:?}"
        );

        let echo = TcpListener::bind("[::1]:0").await.expect("bind target");
        let echo_port = echo.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let (mut sock, _) = echo.accept().await.expect("accept");
            let mut buf = [0u8; 4];
            sock.read_exact(&mut buf).await.expect("read");
            sock.write_all(&buf).await.expect("write");
        });
        let mut io = expect_io(
            tunnel(None, &target("[::1]", echo_port)).await,
            "IPv6 直连应成功",
        );
        io.write_all(b"ping").await.expect("write");
        let mut pong = [0u8; 4];
        io.read_exact(&mut pong).await.expect("read");
        assert_eq!(&pong, b"ping");
    }

    #[tokio::test]
    async fn outer_tls_failures_are_classified_without_skipping_verification() {
        let _guard = super::test_support::serial().await;
        // 临时测试根签发的证书不受系统信任：客户端必须拒绝并归为代理证书错误。
        if let Some(tls) = test_tls() {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = tls.acceptor();
            let tls_server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.expect("accept");
                let acceptor = tokio_native_tls::TlsAcceptor::from(acceptor);
                let _ = acceptor.accept(tcp).await;
            });
            let started = Instant::now();
            let err = expect_fault(
                tunnel(
                    Some(&format!("https://localhost:{port}")),
                    &target("example.com", 443),
                )
                .await,
                "不可信外层证书必须被拒绝",
            );
            assert!(started.elapsed() < BUDGET, "证书错误应立即失败");
            assert_eq!(err, Fault::Config("proxy_cert"));
            let _ = tls_server.await;
        }

        // 把明文 HTTP 端口当 HTTPS 代理：协议不匹配归配置/协议错误，不触发临时兜底。
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let plain = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let _ = sock.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let err = expect_fault(
            tunnel(
                Some(&format!("https://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "明文端口不能当 HTTPS 代理",
        );
        assert_eq!(err, Fault::Config("proxy_protocol"));
        let _ = plain.await;

        // 外层握手刚发出连接就被关闭：属于代理端点临时不可达。
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let closer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            drop(sock);
        });
        let err = expect_fault(
            tunnel(
                Some(&format!("https://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "握手前关闭应归临时故障",
        );
        assert_eq!(err, Fault::TemporaryEndpoint);
        let _ = closer.await;
    }

    #[test]
    fn localized_windows_tls_errors_use_exact_os_error_suffix() {
        let temporary = Fault::TemporaryEndpoint;
        let cert = Fault::Config("proxy_cert");
        let protocol = Fault::Config("proxy_protocol");
        for (display, code, fault) in [
            ("远程主机强迫关闭了一个现有的连接。 (os error 10054)", "tcp", temporary),
            ("An existing connection was forcibly closed by the remote host. (os error 10054)", "tcp", temporary),
            ("由于软件导致连接中止。 (os error 10053)", "tcp", temporary),
            ("证书链由不受信任的颁发机构颁发。 (os error -2146893019)", "proxy_cert", cert),
            ("The certificate chain was issued by an authority that is not trusted. (os error -2146893019)", "proxy_cert", cert),
            ("目标主体名称不正确。 (os error -2146893022)", "proxy_cert", cert),
            ("收到的消息意外或格式不正确。 (os error -2146893048)", "tls", protocol),
            ("The message received was unexpected or badly formatted. (os error -2146893048)", "tls", protocol),
            ("证书错误 (os error 10054) 不是末尾后缀", "tls", protocol),
        ] {
            let err = classify_outer_tls_failure(display);
            assert_eq!((err.stage, err.code, err.fault), ("proxy_tls", code, fault), "{display}");
        }
    }

    #[tokio::test]
    async fn outer_tls_timeout_is_temporary_endpoint() {
        let _guard = super::test_support::serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let silent = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.expect("accept");
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let started = Instant::now();
        let err = expect_fault(
            tunnel(
                Some(&format!("https://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "外层 TLS 静默应超时",
        );
        let elapsed = started.elapsed();
        assert_eq!(err, Fault::TemporaryEndpoint);
        assert!(
            elapsed >= Duration::from_millis(2800) && elapsed < Duration::from_millis(4800),
            "{elapsed:?}"
        );
        silent.abort();
    }

    #[tokio::test]
    async fn connect_timeout_is_temporary_target() {
        let _guard = super::test_support::serial().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let silent = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while find_header_end(&buf).is_none() {
                let n = sock.read(&mut tmp).await.expect("read connect");
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let started = Instant::now();
        let err = expect_fault(
            tunnel(
                Some(&format!("http://127.0.0.1:{port}")),
                &target("example.com", 443),
            )
            .await,
            "CONNECT 无响应应超时",
        );
        let elapsed = started.elapsed();
        assert_eq!(err, Fault::TemporaryTarget);
        assert!(
            elapsed >= Duration::from_millis(2800) && elapsed < Duration::from_millis(4800),
            "{elapsed:?}"
        );
        silent.abort();
    }

    #[tokio::test]
    async fn outer_tls_proxy_verifies_certificate_and_tunnels_connect() {
        let _guard = super::test_support::serial().await;
        let Some(tls) = test_tls() else {
            return;
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let acceptor = tls.acceptor();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let tls_acceptor = tokio_native_tls::TlsAcceptor::from(acceptor);
            let mut stream = tls_acceptor.accept(tcp).await.expect("outer tls accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while find_header_end(&buf).is_none() {
                let n = stream.read(&mut tmp).await.expect("read connect");
                buf.extend_from_slice(&tmp[..n]);
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nTLS-TUNNEL")
                .await
                .expect("write 200");
            buf
        });
        let deadline = Instant::now() + BUDGET;
        let ep = parse_endpoint(&format!("https://localhost:{port}")).expect("endpoint");
        let tcp = proxy_tcp(&ep, deadline).await.expect("proxy tcp");
        let io = proxy_tls_with(&ep, tcp, deadline, tls.trusted_connector())
            .await
            .expect("测试信任锚下外层 TLS 应成功");
        let mut io = connect_tunnel(io, &target("example.com", 443), deadline)
            .await
            .expect("外层 TLS 内的 CONNECT 应成功");
        let mut marker = [0u8; 10];
        io.read_exact(&mut marker).await.expect("leftover");
        assert_eq!(&marker, b"TLS-TUNNEL");
        let request = server.await.expect("server task");
        assert_eq!(
            request,
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn ipv6_https_proxy_tls_and_connect() {
        let _guard = super::test_support::serial().await;
        let Some(tls) = test_tls() else {
            return;
        };
        let listener = TcpListener::bind("[::1]:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let acceptor = tls.acceptor();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let tls_acceptor = tokio_native_tls::TlsAcceptor::from(acceptor);
            let mut stream = tls_acceptor.accept(tcp).await.expect("outer tls accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while find_header_end(&buf).is_none() {
                let n = stream.read(&mut tmp).await.expect("read connect");
                buf.extend_from_slice(&tmp[..n]);
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .expect("write 200");
            buf
        });
        let deadline = Instant::now() + BUDGET;
        let ep = parse_endpoint(&format!("https://[::1]:{port}")).expect("endpoint");
        let tcp = proxy_tcp(&ep, deadline).await.expect("proxy tcp");
        let io = proxy_tls_with(&ep, tcp, deadline, tls.trusted_connector())
            .await
            .expect("tls");
        let _io = connect_tunnel(io, &target("::1", 8443), deadline)
            .await
            .expect("connect");
        let request = server.await.expect("server task");
        assert_eq!(
            request,
            b"CONNECT [::1]:8443 HTTP/1.1\r\nHost: [::1]:8443\r\n\r\n"
        );
    }
}
