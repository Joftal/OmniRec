use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use super::images::{ImageHub, ProxyTransport, ServeOutcome, MAX_BATCH_ITEMS};
use super::preview::ImageKind;

/// 只服务本机回环的 HLS 缓存目录与受限图片资源。
///
/// 安全模型：
/// 1. 只绑定 127.0.0.1，端口随机；
/// 2. 路径前缀带一次性 token，会话结束即作废；图片另用独立随机令牌与资源 ID；
/// 3. 校验 Host，拒绝非回环访问；
/// 4. Origin 只放行 Tauri 自身与开发服务器两个来源；
/// 5. 图片入口只接受签发过的资源，不接受任意 URL 参数。
pub struct StreamServer {
    token: String,
    image_token: String,
    port: u16,
    sessions: RwLock<HashMap<String, Arc<SessionDir>>>,
    images: Arc<ImageHub>,
}

impl StreamServer {
    pub async fn start_with_cache(root: &std::path::Path) -> anyhow::Result<Arc<Self>> {
        let hub = ImageHub::new(Arc::new(ProxyTransport)).with_cache(root);
        Self::start_with_hub(Arc::new(hub)).await
    }

    #[cfg(test)]
    pub async fn start() -> anyhow::Result<Arc<Self>> {
        let hub = Arc::new(ImageHub::new(Arc::new(ProxyTransport)));
        Self::start_with_hub(hub).await
    }

    async fn start_with_hub(hub: Arc<ImageHub>) -> anyhow::Result<Arc<Self>> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let image_token = uuid::Uuid::new_v4().simple().to_string();

        let server = Arc::new(Self {
            token,
            image_token,
            port,
            sessions: RwLock::new(HashMap::new()),
            images: hub,
        });

        let app = router(server.clone());
        tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::error!(error = %err, "回环播放服务已停止");
            }
        });

        tracing::info!(port, "回环播放服务已启动，监听 127.0.0.1");
        Ok(server)
    }

    /// 校验并签发图片回环地址；失败返回 None（调用方展示占位）。
    fn issue_image(&self, platform: &str, url: &str, kind: ImageKind) -> Option<String> {
        self.images
            .issue(self.port, &self.image_token, platform, url, kind)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn register(&self, session_id: &str, dir: PathBuf) {
        let session = match SessionDir::open(&dir) {
            Ok(session) => Arc::new(session),
            Err(err) => {
                tracing::warn!(%err, path=%dir.display(), "无法登记播放目录");
                return;
            }
        };
        match self.sessions.write() {
            Ok(mut map) => {
                map.insert(session_id.to_string(), session);
                tracing::debug!(session = session_id, dir = %dir.display(), "登记回环播放会话");
            }
            Err(_) => tracing::warn!(session = session_id, "登记回环播放会话失败：会话表锁被污染"),
        }
    }

    /// 会话结束时调用；M0 的演示流常驻，M2 起每个槽位结束即注销。
    #[allow(dead_code)]
    pub fn unregister(&self, session_id: &str) {
        match self.sessions.write() {
            Ok(mut map) => {
                map.remove(session_id);
                tracing::debug!(session = session_id, "注销回环播放会话");
            }
            Err(_) => tracing::warn!(session = session_id, "注销回环播放会话失败：会话表锁被污染"),
        }
    }

    /// 缓存目录里任意允许扩展名的文件地址（缩略图走这条，省掉 asset 协议的权限配置）。
    pub fn asset_url(&self, session: &str, path: &str) -> String {
        format!(
            "http://127.0.0.1:{port}/s/{token}/{session}/{path}",
            port = self.port,
            token = self.token,
            session = session,
            path = path
        )
    }

    /// 播放列表地址；token 放在路径里，前端拿不到其它会话。
    pub fn playlist_url(&self, session_id: &str) -> String {
        format!(
            "http://127.0.0.1:{port}/s/{token}/{session}/index.m3u8",
            port = self.port,
            token = self.token,
            session = session_id
        )
    }
}

fn router(state: Arc<StreamServer>) -> Router {
    Router::new()
        .route(
            "/s/{token}/{session}/{*path}",
            get(serve_file).options(preflight),
        )
        .route("/i/{token}/{id}", get(serve_image).options(image_preflight))
        .with_state(state)
}

fn is_image_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn image_cors(mut res: Response, origin: &str) -> Response {
    if !origin.is_empty() {
        if let Ok(value) = HeaderValue::from_str(origin) {
            res.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
            res.headers_mut()
                .append(header::VARY, HeaderValue::from_static("Origin"));
        }
    }
    res
}

async fn image_preflight(
    State(state): State<Arc<StreamServer>>,
    Path((token, _id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if token != state.image_token || !is_loopback_host(&headers, state.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !allowed_origin(&origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().extend(cors_headers(&headers, &origin));
    res
}

async fn serve_image(
    State(state): State<Arc<StreamServer>>,
    Path((token, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    // 令牌与资源 ID 都是访问凭据，只记结果不落明文。
    if token != state.image_token {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !is_loopback_host(&headers, state.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !origin.is_empty() && !allowed_origin(&origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_image_id(&id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.images.serve(&id).await {
        ServeOutcome::NotFound => StatusCode::NOT_FOUND.into_response(),
        ServeOutcome::Gone => {
            let mut res = StatusCode::GONE.into_response();
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            image_cors(res, &origin)
        }
        ServeOutcome::Image {
            mime,
            body,
            placeholder,
        } => {
            let len = body.len();
            let mut res = Response::new(Body::from(body));
            let h = res.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(if placeholder {
                    "no-store"
                } else {
                    "private, max-age=60"
                }),
            );
            h.insert(
                "x-omnirec-image-status",
                HeaderValue::from_static(if placeholder { "placeholder" } else { "ok" }),
            );
            if let Ok(value) = HeaderValue::from_str(&len.to_string()) {
                h.insert(header::CONTENT_LENGTH, value);
            }
            image_cors(res, &origin)
        }
    }
}

/// 批量签发图片回环资源：输入（平台 ID，候选远端地址），未通过平台/地址校验的项返回 None。
fn issue_images(
    server: &StreamServer,
    items: &[(String, String)],
    kind: ImageKind,
) -> Vec<Option<String>> {
    items
        .iter()
        .enumerate()
        .map(|(index, (platform, url))| {
            if index >= MAX_BATCH_ITEMS {
                return None;
            }
            server.issue_image(platform, url, kind)
        })
        .collect()
}

/// 受信 IPC：仅供当前窗口批量申请短期图片回环地址，不广播、不记录结果。
/// 使用拥有的 AppHandle 取状态，保持 async 命令返回 `Vec<Option<String>>`。
#[tauri::command]
pub async fn proxy_images(
    app: tauri::AppHandle,
    items: Vec<(String, String)>,
    kind: Option<ImageKind>,
) -> Vec<Option<String>> {
    use tauri::Manager as _;
    let state = app.state::<crate::state::AppState>();
    issue_images(&state.server, &items, kind.unwrap_or_default())
}

struct SessionDir {
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(windows)]
    root: PathBuf,
}

impl SessionDir {
    fn open(dir: &std::path::Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let directory = std::fs::File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)?;
            Ok(Self { directory })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let meta = dir.symlink_metadata()?;
            if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(Self {
                root: dir.canonicalize()?,
            })
        }
    }

    fn open_file(&self, name: &str) -> std::io::Result<(std::fs::File, u64)> {
        use std::io::ErrorKind;
        if safe_relative_path(name).is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        #[cfg(unix)]
        let file = {
            use std::os::fd::{AsRawFd, FromRawFd};
            let mut file = self.directory.try_clone()?;
            for component in name.split('/') {
                if !safe_component(component) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                let component = std::ffi::CString::new(component)?;
                // The open directory descriptor pins the parent across renames.
                let fd = unsafe {
                    libc::openat(
                        file.as_raw_fd(),
                        component.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                file = unsafe { std::fs::File::from_raw_fd(fd) };
            }
            file
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::{
                ffi::OsStringExt,
                fs::{MetadataExt, OpenOptionsExt},
                io::AsRawHandle,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                GetFinalPathNameByHandleW, FILE_FLAG_OPEN_REPARSE_POINT,
            };
            let mut path = self.root.clone();
            for component in name.split('/') {
                if !safe_component(component) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                path.push(component);
                if path.symlink_metadata()?.file_attributes() & 0x400 != 0 {
                    return Err(ErrorKind::PermissionDenied.into());
                }
            }
            let file = std::fs::File::options()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            let mut wide = vec![0; 32768];
            let count = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    wide.as_mut_ptr(),
                    wide.len() as u32,
                    0,
                )
            } as usize;
            if count == 0 || count >= wide.len() {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let actual = PathBuf::from(std::ffi::OsString::from_wide(&wide[..count]));
            if !actual.starts_with(&self.root) || file.metadata()?.file_attributes() & 0x400 != 0 {
                return Err(ErrorKind::PermissionDenied.into());
            }
            file
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok((file, meta.len()))
    }
}

/// 解析单一 `Range: bytes=start-end` 头（含开区间 `start-` 与尾区间 `-suffix`）。
fn parse_byte_range(header_val: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = header_val.trim().strip_prefix("bytes=")?;
    // 不支持多段 multipart range，回落到 200 整文件或拒绝。
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    let (start, end) = if start_s.is_empty() {
        let suffix: u64 = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        (total.saturating_sub(suffix), total - 1)
    } else {
        let start: u64 = start_s.trim().parse().ok()?;
        if start >= total {
            return Some(Err(()));
        }
        let end = if end_s.trim().is_empty() {
            total - 1
        } else {
            end_s.trim().parse::<u64>().ok()?.min(total - 1)
        };
        if end < start {
            return Some(Err(()));
        }
        (start, end)
    };
    Some(Ok((start, end)))
}

fn stream_file_slice(file: tokio::fs::File, remaining: u64) -> Body {
    use tokio::io::AsyncReadExt;
    const CHUNK_SIZE: usize = 64 * 1024;
    let stream = futures_util::stream::unfold((file, remaining), |(mut file, left)| async move {
        if left == 0 {
            return None;
        }
        let to_read = (left as usize).min(CHUNK_SIZE);
        let mut buf = vec![0u8; to_read];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), (file, left - n as u64)))
            }
            Err(err) => Some((Err(err), (file, 0))),
        }
    });
    Body::from_stream(stream)
}

pub(crate) fn allowed_origin(origin: &str) -> bool {
    matches!(
        origin,
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) || cfg!(debug_assertions)
        && matches!(origin, "http://localhost:1420" | "http://127.0.0.1:1420")
}

fn is_loopback_host(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn cors_headers(headers: &HeaderMap, origin: &str) -> HeaderMap {
    let mut out = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(origin) {
        out.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    out.insert(header::VARY, HeaderValue::from_static("Origin"));
    out.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    out.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range"),
    );
    out.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Accept-Ranges"),
    );
    let _ = headers;
    out
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "m3u8" => "application/vnd.apple.mpegurl",
        "m4s" | "mp4" => "video/mp4",
        "ts" => "video/mp2t",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// 只允许这些扩展名的文件被读出，避免把缓存目录里的日志等文件暴露出去。
fn allowed_extension(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or_default(),
        "m3u8" | "m4s" | "mp4" | "ts" | "jpg" | "jpeg" | "png"
    )
}

/// 单个路径段守卫：拒绝空段与 `.` / `..`，Unix 与 Windows 共用同一口径。
fn safe_component(component: &str) -> bool {
    !component.is_empty() && component != "." && component != ".."
}

fn safe_relative_path(path: &str) -> Option<&str> {
    if path.is_empty()
        || path.contains("..")
        || path.contains('\\')
        || path.starts_with('/')
        || path.contains("//")
    {
        return None;
    }
    let ok = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    if !ok || !path.split('/').all(safe_component) {
        return None;
    }
    Some(path)
}

async fn preflight(State(state): State<Arc<StreamServer>>, headers: HeaderMap) -> Response {
    if !is_loopback_host(&headers, state.port) {
        tracing::warn!("拒绝非回环 Host 的预检请求");
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !allowed_origin(&origin) {
        tracing::warn!(origin = %origin, "拒绝来源不在白名单的预检请求");
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().extend(cors_headers(&headers, &origin));
    res
}

async fn serve_file(
    State(state): State<Arc<StreamServer>>,
    Path((token, session, path)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    // token 本身是访问凭据，只记录「不匹配」，不落任何一段明文。
    if token != state.token {
        tracing::debug!(session = %session, path = %path, "回环播放 token 不匹配");
        return StatusCode::NOT_FOUND.into_response();
    }
    if !is_loopback_host(&headers, state.port) {
        tracing::warn!(session = %session, "拒绝非回环 Host 的播放请求");
        return StatusCode::FORBIDDEN.into_response();
    }

    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if !origin.is_empty() && !allowed_origin(&origin) {
        tracing::warn!(session = %session, origin = %origin, "拒绝来源不在白名单的播放请求");
        return StatusCode::FORBIDDEN.into_response();
    }

    if !allowed_extension(&path) {
        tracing::warn!(session = %session, path = %path, "拒绝扩展名不在白名单的播放请求");
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(relative) = safe_relative_path(&path) else {
        tracing::warn!(session = %session, path = %path, "拒绝路径非法的播放请求");
        return StatusCode::BAD_REQUEST.into_response();
    };

    let Some(dir) = state
        .sessions
        .read()
        .ok()
        .and_then(|map| map.get(&session).cloned())
    else {
        tracing::debug!(session = %session, path = %path, "播放会话不存在或已注销");
        return StatusCode::NOT_FOUND.into_response();
    };

    let name = relative.to_owned();
    let (std_file, total) = match tokio::task::spawn_blocking(move || dir.open_file(&name)).await {
        Ok(Ok(opened)) => opened,
        _ => {
            tracing::debug!(session = %session, file = %relative, "读取播放缓存文件失败");
            return StatusCode::NOT_FOUND.into_response();
        }
    };

    let mutable_playlist = relative.ends_with(".m3u8");
    let cache_control = if mutable_playlist {
        "no-store"
    } else {
        "public, max-age=30"
    };

    let mut file = tokio::fs::File::from_std(std_file);
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, content_range, length) =
        match range_header.and_then(|r| parse_byte_range(r, total)) {
            Some(Ok((start, end))) => {
                use tokio::io::AsyncSeekExt;
                if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let len = end - start + 1;
                (
                    StatusCode::PARTIAL_CONTENT,
                    Some(format!("bytes {start}-{end}/{total}")),
                    len,
                )
            }
            Some(Err(())) => {
                let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    res.headers_mut().insert(header::CONTENT_RANGE, val);
                }
                if !origin.is_empty() {
                    res.headers_mut().extend(cors_headers(&headers, &origin));
                }
                return res;
            }
            None => (StatusCode::OK, None, total),
        };

    let mut res = Response::new(stream_file_slice(file, length));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(relative)),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Ok(val) = HeaderValue::from_str(&length.to_string()) {
        h.insert(header::CONTENT_LENGTH, val);
    }
    if let Some(cr) = content_range {
        if let Ok(val) = HeaderValue::from_str(&cr) {
            h.insert(header::CONTENT_RANGE, val);
        }
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !origin.is_empty() {
        h.extend(cors_headers(&headers, &origin));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn session_reads_ordinary_file_and_rejects_link() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("init.mp4"), b"test").unwrap();
        let dir = SessionDir::open(root.path()).unwrap();
        let (mut f, len) = dir.open_file("init.mp4").unwrap();
        assert_eq!(len, 4);
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"test");
        assert!(dir.open_file("../other.mp4").is_err());
        assert_eq!(
            allowed_origin("http://localhost:1420"),
            cfg!(debug_assertions)
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("init.mp4", root.path().join("link.mp4")).unwrap();
            assert!(dir.open_file("link.mp4").is_err());
        }
    }

    #[test]
    fn safe_relative_path_rejects_dot_and_empty_segments_on_both_platforms() {
        for bad in [
            "./index.m3u8",
            "a/./b.ts",
            "a//b.ts",
            "../x",
            ".",
            "..",
            "/index.m3u8",
            "a\\b.ts",
            "seg/",
            "",
        ] {
            assert!(safe_relative_path(bad).is_none(), "{bad:?} 应被统一拒绝");
        }
        for good in ["index.m3u8", "seg/001.ts"] {
            assert_eq!(safe_relative_path(good), Some(good));
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("index.m3u8"), b"#EXTM3U").unwrap();
        let dir = SessionDir::open(root.path()).unwrap();
        assert!(dir.open_file("index.m3u8").is_ok());
        assert!(dir.open_file("./index.m3u8").is_err());
        assert!(dir.open_file("a/./b.ts").is_err());
        assert!(dir.open_file("a//b.ts").is_err());
        assert!(dir.open_file("../x").is_err());
    }

    #[test]
    fn parse_byte_range_handles_valid_suffix_and_invalid_ranges() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Some(Ok((0, 9))));
        assert_eq!(parse_byte_range("bytes=90-", 100), Some(Ok((90, 99))));
        assert_eq!(parse_byte_range("bytes=-10", 100), Some(Ok((90, 99))));
        assert_eq!(parse_byte_range("bytes=50-999", 100), Some(Ok((50, 99))));
        assert_eq!(parse_byte_range("bytes=100-110", 100), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=10-5", 100), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=-0", 100), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=0-1", 0), Some(Err(())));
        assert_eq!(parse_byte_range("bytes=0-1,2-3", 100), None);
    }

    #[tokio::test]
    async fn serve_file_streams_partial_content_and_rejects_unsatisfiable_range() {
        let server = StreamServer::start().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("seg.mp4"), b"0123456789abcdefghij").unwrap();
        server.register("s-range", root.path().to_path_buf());
        let url = server.asset_url("s-range", "seg.mp4");

        let client = reqwest::Client::new();
        let partial = client
            .get(&url)
            .header(reqwest::header::RANGE, "bytes=4-9")
            .send()
            .await
            .unwrap();
        assert_eq!(partial.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes 4-9/20")
        );
        assert_eq!(
            partial
                .headers()
                .get(reqwest::header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(partial.bytes().await.unwrap().as_ref(), b"456789");

        let invalid = client
            .get(&url)
            .header(reqwest::header::RANGE, "bytes=50-60")
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            invalid
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes */20")
        );
    }

    struct StaticTransport {
        revision: std::sync::atomic::AtomicU64,
        fail: std::sync::atomic::AtomicBool,
    }

    const TEST_PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 7, 7];

    #[async_trait::async_trait]
    impl super::super::images::ImageTransport for StaticTransport {
        fn revision(&self, _platform: &str) -> u64 {
            self.revision.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn scope(
            &self,
            _platform: &str,
            _url: &url::Url,
        ) -> Option<super::super::images::ExitScope> {
            let revision = self.revision.load(std::sync::atomic::Ordering::SeqCst);
            Some(super::super::images::ExitScope {
                revision,
                key: format!("static:{revision}"),
            })
        }
        async fn fetch_hop(
            &self,
            _platform: &str,
            _url: &url::Url,
            _max_bytes: usize,
        ) -> Result<super::super::images::FetchedHop, super::super::images::FetchError> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(super::super::images::FetchError::Network);
            }
            Ok(super::super::images::FetchedHop {
                status: 200,
                location: None,
                content_type: Some("image/png".into()),
                body: axum::body::Bytes::from_static(TEST_PNG),
            })
        }
    }

    async fn start_image_server() -> (Arc<StreamServer>, Arc<StaticTransport>) {
        let transport = Arc::new(StaticTransport {
            revision: std::sync::atomic::AtomicU64::new(3),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let hub = Arc::new(ImageHub::new(transport.clone()));
        let server = StreamServer::start_with_hub(hub).await.unwrap();
        (server, transport)
    }

    #[tokio::test]
    async fn image_route_enforces_host_origin_token_and_batch_admission() {
        let (server, _transport) = start_image_server().await;
        let items = vec![
            (
                "bilibili".to_string(),
                "//i0.hdslb.com/bfs/face/a.png".to_string(),
            ),
            (
                "bilibili".to_string(),
                "https://evil.example/a.png".to_string(),
            ),
            (
                "unknown".to_string(),
                "https://i0.hdslb.com/a.png".to_string(),
            ),
            (
                "huya".to_string(),
                "https://huyaimg.msstatic.com/avatar/b.jpg".to_string(),
            ),
            (
                "bilibili".to_string(),
                "https://127.0.0.1/a.png".to_string(),
            ),
        ];
        let issued = issue_images(&server, &items, ImageKind::Original);
        assert_eq!(issued.len(), items.len());
        assert!(issued[0].is_some());
        assert!(issued[1].is_none() && issued[2].is_none() && issued[4].is_none());
        assert!(issued[3].is_some());
        let url = issued[0].clone().unwrap();
        assert!(url.starts_with(&format!("http://127.0.0.1:{}/i/", server.port())));

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ok = client.get(&url).send().await.unwrap();
        assert_eq!(ok.status(), reqwest::StatusCode::OK);
        assert_eq!(
            ok.headers().get(reqwest::header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(ok.headers().get("x-omnirec-image-status").unwrap(), "ok");
        assert_eq!(
            ok.headers()
                .get(reqwest::header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        assert_eq!(ok.bytes().await.unwrap().as_ref(), TEST_PNG);

        // 允许的 Tauri Origin 可读取并得到精确回显的 CORS；非法 Origin 拒绝。
        let with_origin = client
            .get(&url)
            .header(reqwest::header::ORIGIN, "tauri://localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(with_origin.status(), reqwest::StatusCode::OK);
        assert_eq!(
            with_origin
                .headers()
                .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "tauri://localhost"
        );
        let bad_origin = client
            .get(&url)
            .header(reqwest::header::ORIGIN, "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);
        let bad_host = client
            .get(&url)
            .header(reqwest::header::HOST, "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN);
        let tail = url.rsplit('/').next().unwrap();
        let wrong_token = format!(
            "http://127.0.0.1:{}/i/{}/{}",
            server.port(),
            "0".repeat(32),
            tail
        );
        assert_eq!(
            client.get(&wrong_token).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        // 任意 URL 参数不会改变已签发资源，也不会让未知资源回源。
        let arbitrary = format!(
            "http://127.0.0.1:{}/i/{}/{}?url=https://evil.example/x.png",
            server.port(),
            server.image_token,
            "f".repeat(32)
        );
        assert_eq!(
            client.get(&arbitrary).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(tail.len(), 32);
        // 超过批量上限的项按失败返回，但保持返回长度与输入一致。
        let oversize: Vec<(String, String)> = (0..MAX_BATCH_ITEMS + 2)
            .map(|_| {
                (
                    "bilibili".to_string(),
                    "https://i0.hdslb.com/a.png".to_string(),
                )
            })
            .collect();
        let result = issue_images(&server, &oversize, ImageKind::Original);
        assert_eq!(result.len(), MAX_BATCH_ITEMS + 2);
        assert!(result[..MAX_BATCH_ITEMS].iter().all(Option::is_some));
        assert!(result[MAX_BATCH_ITEMS..].iter().all(Option::is_none));
    }

    #[tokio::test]
    async fn image_route_expires_on_revision_change_and_serves_placeholder_on_failure() {
        let (server, transport) = start_image_server().await;
        let first = server
            .issue_image(
                "bilibili",
                "https://i0.hdslb.com/a.png",
                ImageKind::Original,
            )
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            client.get(&first).send().await.unwrap().status(),
            reqwest::StatusCode::OK
        );

        transport
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let gone = client.get(&first).send().await.unwrap();
        assert_eq!(gone.status(), reqwest::StatusCode::GONE);
        assert_eq!(
            gone.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        // 重新签发后生效；回源失败返回 200 占位图并带占位标记，不把上游错误暴露为坏图。
        transport
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let resigned = server
            .issue_image(
                "bilibili",
                "https://i0.hdslb.com/a.png",
                ImageKind::Original,
            )
            .unwrap();
        assert_ne!(first, resigned);
        let placeholder = client.get(&resigned).send().await.unwrap();
        assert_eq!(placeholder.status(), reqwest::StatusCode::OK);
        assert_eq!(
            placeholder
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .unwrap(),
            "image/png"
        );
        assert_eq!(
            placeholder.headers().get("x-omnirec-image-status").unwrap(),
            "placeholder"
        );
        assert_eq!(
            placeholder
                .headers()
                .get(reqwest::header::CACHE_CONTROL)
                .unwrap(),
            "no-store"
        );
        assert_eq!(
            placeholder.bytes().await.unwrap(),
            super::super::images::placeholder_png()
        );
    }
}
