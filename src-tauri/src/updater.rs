//! 版本更新检测、多源更新日志拉取与官方安装包应用内下载（jsDelivr CDN -> GitHub Pages -> GitHub API）。
//!
//! 走后端 `reqwest` 发起请求，自动继承系统代理、避开 WebView CORS 限制并统一控制超时。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use omnirec_ipc::{
    ChangelogNote, ReleaseAsset, ReleaseEntry, UpdateCheckResult, UpdateDownloadProgress,
    UpdateDownloadResult,
};
use semver::Version;
use serde::Deserialize;
use tauri::Emitter;
use tokio::io::AsyncWriteExt;

pub const RELEASES_URL: &str = "https://github.com/Joftal/OmniRec/releases";
pub const CHANGELOG_SITE_URL: &str = "https://joftal.github.io/OmniRec/";
pub const EVENT_UPDATE_DOWNLOAD_PROGRESS: &str = "app://update-download-progress";

const JSDELIVR_CHANGELOG_URL: &str =
    "https://cdn.jsdelivr.net/gh/Joftal/OmniRec@gh-pages/changelog.json";
const GHPAGES_CHANGELOG_URL: &str = "https://joftal.github.io/OmniRec/changelog.json";
const GITHUB_API_RELEASES_URL: &str =
    "https://api.github.com/repos/Joftal/OmniRec/releases?per_page=100";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_API_PAGES: usize = 5;
const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);

static DOWNLOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub(crate) struct DownloadGuard;

impl DownloadGuard {
    pub(crate) fn try_acquire() -> Option<Self> {
        DOWNLOAD_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOAD_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// 仅允许指向本项目官方 GitHub Releases 页面的 https 链接；
/// 防止第三方 CDN/镜像被篡改时把用户导流到恶意下载页。
pub(crate) fn sanitize_release_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return RELEASES_URL.to_string();
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || !parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    {
        return RELEASES_URL.to_string();
    }
    let Some(mut segments) = parsed.path_segments() else {
        return RELEASES_URL.to_string();
    };
    let owner = segments.next().unwrap_or_default();
    let repo = segments.next().unwrap_or_default();
    let section = segments.next().unwrap_or_default();
    let rest_safe =
        !segments.any(|seg| seg == "." || seg == ".." || seg.to_ascii_lowercase().contains("%2e"));
    if owner.eq_ignore_ascii_case("Joftal")
        && repo.eq_ignore_ascii_case("OmniRec")
        && section.eq_ignore_ascii_case("releases")
        && rest_safe
    {
        parsed.into()
    } else {
        RELEASES_URL.to_string()
    }
}

/// 严格校验官方安装包直链：必须为 `https://github.com/Joftal/OmniRec/releases/download/<tag>/<file>`，
/// 且文件名必须是安全的 `.dmg` 或 `.exe` 安装包。
pub(crate) fn sanitize_asset_download_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    if segments.len() != 6 {
        return None;
    }
    if !segments[0].eq_ignore_ascii_case("Joftal")
        || !segments[1].eq_ignore_ascii_case("OmniRec")
        || !segments[2].eq_ignore_ascii_case("releases")
        || !segments[3].eq_ignore_ascii_case("download")
    {
        return None;
    }
    let tag = segments[4];
    let file = segments[5];
    if tag.is_empty()
        || tag == "."
        || tag == ".."
        || tag.to_ascii_lowercase().contains("%2e")
        || !is_safe_installer_filename(file)
    {
        return None;
    }
    Some(parsed.into())
}

fn is_safe_installer_filename(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 160
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.to_ascii_lowercase().contains("%2e")
        || name.to_ascii_lowercase().contains("%2f")
        || name.to_ascii_lowercase().contains("%5c")
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".dmg") || lower.ends_with(".exe")
}

/// 从已校验的发布附件中选择最匹配指定系统与架构的官方安装包。
pub(crate) fn select_installer_asset_for(
    assets: &[ReleaseAsset],
    os: &str,
    arch: &str,
) -> Option<ReleaseAsset> {
    let valid: Vec<ReleaseAsset> = assets
        .iter()
        .filter_map(|asset| {
            let url = sanitize_asset_download_url(&asset.download_url)?;
            let name = asset.name.trim();
            if !is_safe_installer_filename(name) {
                return None;
            }
            Some(ReleaseAsset {
                name: name.to_string(),
                size: asset.size,
                download_url: url,
            })
        })
        .collect();

    let pick = |pred: &dyn Fn(&str) -> bool| -> Option<ReleaseAsset> {
        valid
            .iter()
            .find(|a| pred(&a.name.to_ascii_lowercase()))
            .cloned()
    };

    match os {
        "macos" => match arch {
            "aarch64" => {
                pick(&|n| n.ends_with(".dmg") && (n.contains("arm64") || n.contains("aarch64")))
                    .or_else(|| pick(&|n| n.ends_with(".dmg") && n.contains("universal")))
                    .or_else(|| {
                        pick(&|n| {
                            n.ends_with(".dmg")
                                && !n.contains("x64")
                                && !n.contains("x86_64")
                                && !n.contains("intel")
                        })
                    })
            }
            "x86_64" => pick(&|n| {
                n.ends_with(".dmg")
                    && (n.contains("x64") || n.contains("x86_64") || n.contains("intel"))
            })
            .or_else(|| pick(&|n| n.ends_with(".dmg") && n.contains("universal")))
            .or_else(|| {
                pick(&|n| n.ends_with(".dmg") && !n.contains("arm64") && !n.contains("aarch64"))
            }),
            _ => pick(&|n| n.ends_with(".dmg") && n.contains("universal")),
        },
        "windows" => match arch {
            "x86_64" => pick(&|n| {
                n.ends_with(".exe")
                    && n.contains("setup")
                    && (n.contains("x64") || n.contains("x86_64"))
            })
            .or_else(|| {
                pick(&|n| n.ends_with(".exe") && n.contains("setup") && !n.contains("arm64"))
            }),
            "aarch64" => {
                pick(&|n| n.ends_with(".exe") && n.contains("setup") && n.contains("arm64"))
            }
            _ => pick(&|n| n.ends_with(".exe") && n.contains("setup")),
        },
        _ => None,
    }
}

async fn read_body_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!("更新响应过大（超过 {max_bytes} 字节）"));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("更新响应过大（超过 {max_bytes} 字节）"));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| format!("更新响应编码无效：{e}"))
}

fn parse_version(raw: &str) -> Option<Version> {
    let tag = raw.trim();
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StaticChangelogFeed {
    releases: Vec<ReleaseEntry>,
}

#[derive(Debug, Deserialize)]
struct GitHubApiAsset {
    name: String,
    #[serde(default)]
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubApiRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubApiAsset>,
}

/// 按多源回退策略检查最新版本并拉取结构化更新日志。
async fn changelog(current_version: &str) -> UpdateCheckResult {
    let client = match reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("OmniRec/{current_version}"))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            return offline_result(current_version, format!("初始化网络客户端失败：{err}"));
        }
    };

    let mut errors: Vec<String> = Vec::new();

    let mut no_candidate = None;
    for (source, url) in [
        ("jsdelivr", JSDELIVR_CHANGELOG_URL),
        ("gh-pages", GHPAGES_CHANGELOG_URL),
        ("github-api", GITHUB_API_RELEASES_URL),
    ] {
        let fetched = if source == "github-api" {
            fetch_github_api_releases(&client, url).await
        } else {
            fetch_static_feed(&client, url).await
        };
        match fetched {
            Ok(releases) => {
                let result = build_result(current_version, source, releases);
                if result.latest_version.is_some() {
                    return result;
                }
                no_candidate.get_or_insert(result);
            }
            Err(err) => errors.push(format!("{source}: {err}")),
        }
    }
    if let Some(result) = no_candidate {
        return result;
    }

    tracing::warn!(
        target: "omnirec_lib::updater",
        errors = %errors.join(" | "),
        "所有更新源均不可达，返回离线快照"
    );
    offline_result(
        current_version,
        "无法连接更新源，请检查网络或前往 GitHub Releases 查看".to_string(),
    )
}

mod install;
mod release;
use crate::i18n::text;
use crate::state::AppState;
use anyhow::{ensure, Context};
use release::Target;
use std::sync::Mutex;

static OFFER: Mutex<Option<Target>> = Mutex::new(None);
static READY: Mutex<Option<(String, Target)>> = Mutex::new(None);
static CANCEL: AtomicBool = AtomicBool::new(false);

// Only these messages may cross IPC. System errors from temporary files,
// installation tools and HTTP clients can contain absolute paths or URLs.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Notice(&'static str);

pub(crate) fn user_error(err: anyhow::Error) -> crate::error::AppError {
    let message = if let Some(Notice(msg)) = err.downcast_ref::<Notice>() {
        *msg
    } else if err.is::<reqwest::Error>() {
        text(
            "下载连接中断，请重试或切换线路。",
            "The connection failed. Retry or switch download sources.",
        )
    } else if err.is::<std::io::Error>() {
        text(
            "无法读写更新文件，请检查可用空间和目录权限。",
            "Cannot access update files. Check free space and folder permissions.",
        )
    } else {
        text(
            "无法完成更新，请重新检查版本或前往 GitHub 手动安装。",
            "Could not complete the update. Check again or install manually from GitHub.",
        )
    };
    crate::error::AppError::User(message.into())
}

fn routes(route: &str) -> &'static [&'static str] {
    match route {
        "auto" => &["github", "proxy"],
        "proxy" => &["proxy"],
        _ => &["github"],
    }
}

fn test_origin() -> Option<String> {
    release::test_key()?;
    let origin = std::env::var("OMNIREC_TEST_UPDATE_ORIGIN").ok()?;
    let port = origin
        .strip_prefix("http://127.0.0.1:")?
        .parse::<u16>()
        .ok()?;
    Some(format!("http://127.0.0.1:{port}"))
}

fn route_url(route: &str, url: &str) -> Option<String> {
    if release::test_key().is_some() {
        return Some(format!(
            "{}/{route}/{}",
            test_origin()?,
            url.strip_prefix(RELEASES_URL)?.trim_start_matches('/')
        ));
    }
    Some(if route == "proxy" {
        format!("https://gh-proxy.com/{url}")
    } else {
        url.into()
    })
}

fn download_client() -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("OmniRec/", env!("CARGO_PKG_VERSION")))
        .no_gzip()
        .referer(false)
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let u = attempt.url();
            if attempt.previous().len() < 6
                && u.scheme() == "https"
                && u.port().is_none()
                && u.username().is_empty()
                && u.password().is_none()
                && matches!(
                    u.host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                            | "gh-proxy.com"
                    )
                )
                && release::test_key().is_none()
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }));
    if release::test_key().is_some() {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

fn cache(state: &AppState) -> PathBuf {
    Path::new(&state.info.cache_dir).join("updates")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FeedError {
    Network,
    Invalid,
    Expired,
    NoUpgrade,
}

async fn signed_feed(url: &str, current: &str) -> Result<Target, FeedError> {
    let client = download_client().map_err(|_| FeedError::Network)?;
    let resp = client
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| FeedError::Network)?;
    if resp.status() != reqwest::StatusCode::OK {
        return Err(FeedError::Network);
    }
    let raw = read_body_limited(resp, 128 * 1024)
        .await
        .map_err(|_| FeedError::Invalid)?;
    release::verify(&raw, current).map_err(|err| match err.downcast_ref::<release::Rejection>() {
        Some(release::Rejection::Time) => FeedError::Expired,
        Some(release::Rejection::Current) => FeedError::NoUpgrade,
        _ => FeedError::Invalid,
    })
}

async fn offers(
    current: &str,
    route: &str,
    urls: &[String],
) -> Vec<(&'static str, Result<Target, FeedError>)> {
    let mut requests = vec![];
    for line in routes(route) {
        for url in urls {
            if let Some(url) = route_url(line, url) {
                requests.push(async move { (*line, signed_feed(&url, current).await) });
            }
        }
    }
    futures_util::future::join_all(requests).await
}

pub async fn check_for_updates(state: &AppState, route: &str) -> UpdateCheckResult {
    let current = &state.info.version;
    let data = Path::new(&state.info.data_dir);
    let preview = release::test_key().is_some();
    let enabled = release::key().is_some() && install::automatic_supported();
    let history = async {
        if preview {
            build_result(current, "preview", vec![])
        } else if !enabled {
            changelog(current).await
        } else {
            tokio::time::timeout(REQUEST_TIMEOUT, changelog(current))
                .await
                .unwrap_or_else(|_| offline_result(current, String::new()))
        }
    };
    let mut urls = vec![];
    if enabled {
        urls.push(format!("{RELEASES_URL}/latest/download/update.json"));
        if !preview {
            urls.push(
                "https://raw.githubusercontent.com/Joftal/OmniRec/update-feed/update.json"
                    .to_string(),
            );
        }
    }
    let (mut result, mut candidates) = tokio::join!(history, offers(current, route, &urls));
    result.installer_asset = None;
    result.error = None;
    if !enabled {
        return result;
    }
    if let Some(v) = result.latest_version.as_deref().and_then(parse_version) {
        if result.has_update
            && !candidates
                .iter()
                .any(|(_, t)| t.as_ref().is_ok_and(|t| t.version == v.to_string()))
        {
            candidates.extend(
                offers(
                    current,
                    route,
                    &[format!("{RELEASES_URL}/download/v{v}/update.json")],
                )
                .await,
            );
        }
    }
    let mut failure = FeedError::Network;
    for (_, t) in &candidates {
        match t {
            Err(FeedError::NoUpgrade) => failure = FeedError::NoUpgrade,
            Err(FeedError::Expired) if failure != FeedError::NoUpgrade => {
                failure = FeedError::Expired
            }
            Err(FeedError::Invalid) if failure == FeedError::Network => {
                failure = FeedError::Invalid
            }
            _ => {}
        }
    }
    if let Ok(raw) = std::fs::read_to_string(cache(state).join("download.json")) {
        if let Ok(t) = release::verify(&raw, current) {
            candidates.push(("cache", Ok(t)));
        }
    }
    // A local copy can restore an interrupted download but cannot establish
    // whether a newer version is available online.
    let online_version = candidates
        .iter()
        .filter(|(s, _)| *s != "cache")
        .filter_map(|(_, t)| parse_version(&t.as_ref().ok()?.version))
        .max();
    let mut valid: Vec<_> = candidates
        .into_iter()
        .filter_map(|(source, t)| Some((source, t.ok()?)))
        .collect();
    valid.sort_by_cached_key(|(_, t)| std::cmp::Reverse((parse_version(&t.version), t.issued)));
    let mut offer = OFFER.lock().unwrap();
    *offer = None;
    let mut ready = READY.lock().unwrap();
    for (source, target) in valid {
        // Keep the committed trust record and ticket for the user's existing
        // package until they actually choose to replace it.
        let pending = ready
            .as_ref()
            .is_some_and(|(_, t)| t.version != target.version);
        if target.check_trust(data, !pending).is_err() {
            failure = FeedError::Invalid;
            continue;
        }
        if let Some((_, saved)) = ready.as_mut() {
            if saved.version == target.version && saved.hash == target.hash {
                *saved = target.clone();
            }
        }
        result = target.result(current, source, std::mem::take(&mut result.releases));
        if source == "cache" && online_version != parse_version(&target.version) {
            result.error = Some(
                text(
                    "仅使用已校验的本地更新，稍后将重新检查。",
                    "Using a verified cached update. Will check again later.",
                )
                .into(),
            );
        }
        *offer = Some(target);
        return result;
    }
    if failure == FeedError::NoUpgrade && !result.has_update {
        // A verified "already current" response is useful even if history is offline.
        if result.source == "offline" || result.latest_version.is_none() {
            result.source = "verified".into();
            result.latest_version = Some(current.clone());
        }
    } else {
        result.error = Some(
            match failure {
                FeedError::Expired => text(
                    "更新清单已过期或系统时间有误，请检查时间或前往 GitHub。",
                    "Update metadata has expired. Check your clock or visit GitHub.",
                ),
                FeedError::Network => text(
                    "无法取得更新清单，请切换线路或前往 GitHub。",
                    "Update metadata unavailable. Switch sources or visit GitHub.",
                ),
                _ => text(
                    "更新清单未通过校验，请重新检查或前往 GitHub。",
                    "Update metadata could not be verified. Check again or visit GitHub.",
                ),
            }
            .into(),
        );
    }
    result
}

pub fn cached(state: &AppState) -> Option<UpdateCheckResult> {
    let raw = std::fs::read_to_string(cache(state).join("download.json")).ok()?;
    let t = release::verify(&raw, &state.info.version).ok()?;
    t.remember(Path::new(&state.info.data_dir)).ok()?;
    let result = t.result(&state.info.version, "cache", vec![]);
    *OFFER.lock().unwrap() = Some(t);
    Some(result)
}

pub fn discard(state: &AppState) -> anyhow::Result<()> {
    let _guard = DownloadGuard::try_acquire().context("Update in progress")?;
    READY.lock().unwrap().take();
    crate::update_files::clear_cache(&cache(state), None)?;
    Ok(())
}

pub fn cancel() {
    CANCEL.store(true, Ordering::Release);
}

async fn cancelled() {
    while !CANCEL.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn verify_range(resp: &reqwest::Response, offset: u64, size: u64) -> anyhow::Result<u64> {
    ensure!(
        resp.headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .is_none_or(|encoding| encoding.as_bytes().eq_ignore_ascii_case(b"identity")),
        "Unsupported content encoding"
    );
    let start = match resp.status() {
        reqwest::StatusCode::OK => 0,
        reqwest::StatusCode::PARTIAL_CONTENT => {
            let value = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .context("Missing Content-Range")?
                .to_str()?;
            ensure!(
                value == format!("bytes {offset}-{}/{size}", size - 1),
                "Invalid Content-Range"
            );
            offset
        }
        code => anyhow::bail!("HTTP {code}"),
    };
    ensure!(
        resp.content_length().is_none_or(|len| len == size - start),
        "Unexpected download length"
    );
    Ok(start)
}

async fn download_to_dir(
    client: &reqwest::Client,
    url: &str,
    dir: &Path,
    target: &Target,
    allow_switch: bool,
    mut progress: impl FnMut(u64, &str),
) -> anyhow::Result<PathBuf> {
    let path = target.file(dir);
    let size = target.asset.size;
    if path.try_exists()? {
        if target.validate_file(&path).is_ok() {
            return Ok(path);
        }
        std::fs::remove_file(&path)?;
    }
    let part = dir.join(format!("{}.part", target.asset.name));
    let offset = if part.try_exists()? {
        let meta = part.symlink_metadata()?;
        ensure!(meta.is_file(), "Invalid partial download");
        if meta.len() >= size {
            std::fs::remove_file(&part)?;
            0
        } else {
            meta.len()
        }
    } else {
        0
    };
    ensure!(
        crate::disk::free_bytes(dir).is_some_and(|f| f > size - offset + 64 * 1024 * 1024),
        Notice(text(
            "下载空间不足，请释放磁盘空间后重试。",
            "Not enough space to download. Free up disk space and retry."
        ))
    );
    let get = || {
        client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
    };
    let mut resp = if offset > 0 {
        get().header(reqwest::header::RANGE, format!("bytes={offset}-"))
    } else {
        get()
    }
    .send()
    .await
    .map_err(reqwest::Error::without_url)?;
    // Only an explicit range rejection or inconsistent partial response warrants
    // a full request. Preserve progress on ordinary outages and HTTP errors.
    let mut done = match verify_range(&resp, offset, size) {
        Ok(n) => n,
        Err(_)
            if offset > 0
                && matches!(
                    resp.status(),
                    reqwest::StatusCode::PARTIAL_CONTENT
                        | reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                ) =>
        {
            drop(resp);
            resp = get().send().await.map_err(reqwest::Error::without_url)?;
            verify_range(&resp, 0, size)?
        }
        Err(error) => return Err(error),
    };
    if done == 0 && part.try_exists()? {
        std::fs::remove_file(&part)?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(done == 0)
        .append(done > 0)
        .open(&part)
        .await?;
    ensure!(
        file.metadata().await?.len() == done,
        "Partial download changed"
    );
    progress(done, "downloading");
    let mut last = Instant::now();
    let began = last;
    let resumed_from = done;
    while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        done += chunk.len() as u64;
        ensure!(done <= size, "Oversized package");
        file.write_all(&chunk).await?;
        if began.elapsed() > Duration::from_secs(30)
            && done - resumed_from < 32 * 1024 * began.elapsed().as_secs()
            && allow_switch
        {
            file.flush().await?;
            anyhow::bail!("Slow download");
        }
        if last.elapsed() >= PROGRESS_EMIT_INTERVAL {
            progress(done, "downloading");
            last = Instant::now();
        }
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    ensure!(done == size, "Truncated download");
    progress(done, "verifying");
    if let Err(e) = target.validate_file(&part) {
        std::fs::remove_file(&part)?;
        return Err(e);
    }
    tokio::fs::rename(part, &path).await?;
    Ok(path)
}

pub async fn download(
    app: &tauri::AppHandle,
    state: &AppState,
    version: &str,
    route: &str,
) -> anyhow::Result<UpdateDownloadResult> {
    let _guard = DownloadGuard::try_acquire().context("Update already in progress")?;
    CANCEL.store(false, Ordering::Release);
    let target = OFFER
        .lock()
        .unwrap()
        .clone()
        .filter(|t| t.version == version)
        .context("Check for updates again")?;
    release::verify(&target.raw, &state.info.version).context(Notice(text(
        "更新信息已失效，请重新检查更新。",
        "Update information is no longer valid. Check for updates again.",
    )))?;
    target.remember(Path::new(&state.info.data_dir))?;
    let dir = cache(state);
    std::fs::create_dir_all(&dir)?;
    ensure!(dir.symlink_metadata()?.is_dir(), "Invalid cache");
    READY.lock().unwrap().take();
    crate::update_files::clear_cache(&dir, Some(&target.asset.name))?;
    let tmp = tempfile::NamedTempFile::new_in(&dir)?;
    std::io::Write::write_all(&mut tmp.as_file(), target.raw.as_bytes())?;
    tmp.persist(dir.join("download.json"))?;
    let client = download_client()?;
    let mut last = None;
    for &line in routes(route).iter().cycle().take(3) {
        let Some(url) = route_url(line, &target.asset.download_url) else {
            break;
        };
        let progress = |done, stage: &str| {
            let _ = app.emit(
                EVENT_UPDATE_DOWNLOAD_PROGRESS,
                UpdateDownloadProgress {
                    file_name: target.asset.name.clone(),
                    downloaded_bytes: done,
                    total_bytes: Some(target.asset.size),
                    stage: stage.into(),
                    route: line.into(),
                },
            );
        };
        let res = tokio::select! {
            _=cancelled()=>anyhow::bail!("cancelled"),
            r=download_to_dir(&client,&url,&dir,&target,route=="auto" && line=="github",progress)=>r
        };
        match res {
            Ok(path) => {
                progress(target.asset.size, "preparing");
                let t = target.clone();
                tauri::async_runtime::spawn_blocking(move || install::preflight(&path, &t))
                    .await??;
                ensure!(!CANCEL.load(Ordering::Acquire), "cancelled");
                let ticket = uuid::Uuid::new_v4().to_string();
                *READY.lock().unwrap() = Some((ticket.clone(), target));
                return Ok(UpdateDownloadResult { ticket });
            }
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!(text("更新源不可用", "Update source unavailable"))))
}
pub use install::{app_ready, apply, before_start, complete_drain, helper_mode, waiting_for_ui};

async fn fetch_static_feed(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<ReleaseEntry>, String> {
    let resp = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let text = read_body_limited(resp, MAX_FEED_BYTES).await?;
    parse_static_feed(&text)
}

async fn fetch_github_api_releases(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<ReleaseEntry>, String> {
    let mut releases = Vec::new();
    for page in 1..=MAX_API_PAGES {
        let resp = client
            .get(format!("{url}&page={page}"))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let more = resp
            .headers()
            .get(reqwest::header::LINK)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("rel=\"next\""));
        let text = read_body_limited(resp, MAX_FEED_BYTES).await?;
        releases.extend(parse_github_api_releases(&text)?);
        if !more {
            break;
        }
    }
    Ok(releases)
}

pub fn parse_static_feed(raw: &str) -> Result<Vec<ReleaseEntry>, String> {
    let feed: StaticChangelogFeed =
        serde_json::from_str(raw).map_err(|e| format!("JSON 解析失败：{e}"))?;
    Ok(feed.releases)
}

pub fn parse_github_api_releases(raw: &str) -> Result<Vec<ReleaseEntry>, String> {
    let items: Vec<GitHubApiRelease> =
        serde_json::from_str(raw).map_err(|e| format!("GitHub API 解析失败：{e}"))?;
    let mut out = Vec::new();
    for item in items.into_iter().filter(|r| !r.draft) {
        let version = item
            .tag_name
            .trim()
            .strip_prefix('v')
            .unwrap_or(item.tag_name.trim())
            .to_string();
        let published_at = item
            .published_at
            .as_deref()
            .and_then(|s| s.get(0..10))
            .unwrap_or("")
            .to_string();
        let notes = parse_release_notes(item.body.as_deref().unwrap_or(""));
        let assets = item
            .assets
            .into_iter()
            .map(|a| ReleaseAsset {
                name: a.name,
                size: a.size,
                download_url: a.browser_download_url,
            })
            .collect();
        out.push(ReleaseEntry {
            version,
            published_at,
            url: item.html_url,
            prerelease: item.prerelease,
            notes,
            assets,
        });
    }
    Ok(out)
}

/// 从 GitHub Release Markdown 正文提取简明变更条目，跳过纯安装说明段落。
pub fn parse_release_notes(body: &str) -> Vec<ChangelogNote> {
    let mut notes = Vec::new();
    let mut guide_depth = None;
    let mut section_kind = "other";
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.starts_with('#') {
            let title = line.trim_start_matches('#');
            let depth = line.len() - title.len();
            if guide_depth.is_none_or(|d| depth <= d) {
                let normalized = title.trim().to_ascii_lowercase();
                guide_depth = matches!(
                    normalized.as_str(),
                    "安装说明" | "installation" | "installation instructions" | "录制与更新"
                )
                .then_some(depth);
                if guide_depth.is_none() {
                    section_kind = classify_heading_kind(&normalized);
                }
            }
            continue;
        }
        if guide_depth.is_some() {
            continue;
        }
        let bullet = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .map(str::trim);
        let Some(text) = bullet else {
            continue;
        };
        if text.is_empty() || text.starts_with("Full Changelog:") {
            continue;
        }
        let cleaned = strip_markdown_links(text);
        let (kind, body_text) = classify_note(&cleaned, section_kind);
        if !body_text.is_empty() {
            notes.push(ChangelogNote {
                kind: kind.to_string(),
                text: body_text,
            });
        }
        if notes.len() >= 80 {
            break;
        }
    }
    notes
}

fn classify_heading_kind(lower_title: &str) -> &'static str {
    if lower_title.contains("新增")
        || lower_title.contains("feat")
        || lower_title.contains("feature")
    {
        "feat"
    } else if lower_title.contains("修复") || lower_title.contains("fix") {
        "fix"
    } else if lower_title.contains("优化")
        || lower_title.contains("perf")
        || lower_title.contains("体验")
        || lower_title.contains("改进")
    {
        "perf"
    } else {
        "other"
    }
}

fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(mid) = input[i + 1..].find("](") {
                let label_end = i + 1 + mid;
                if let Some(end_rel) = input[label_end + 2..].find(')') {
                    out.push_str(&input[i + 1..label_end]);
                    i = label_end + 2 + end_rel + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    let cleaned = out.replace("**", "").replace('`', "");
    let trimmed = cleaned.trim();
    if let Some(open_idx) = trimmed.rfind('(') {
        if trimmed.ends_with(')') {
            let inner = &trimmed[open_idx + 1..trimmed.len() - 1];
            if (7..=40).contains(&inner.len()) && inner.bytes().all(|b| b.is_ascii_hexdigit()) {
                return trimmed[..open_idx].trim_end().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn classify_note(text: &str, fallback_kind: &'static str) -> (&'static str, String) {
    let lower = text.to_ascii_lowercase();
    for (prefix, kind) in [
        ("feat:", "feat"),
        ("feat(", "feat"),
        ("新增：", "feat"),
        ("新增:", "feat"),
        ("新增 ", "feat"),
        ("fix:", "fix"),
        ("fix(", "fix"),
        ("修复：", "fix"),
        ("修复:", "fix"),
        ("修复 ", "fix"),
        ("perf:", "perf"),
        ("优化：", "perf"),
        ("优化:", "perf"),
        ("优化 ", "perf"),
    ] {
        if lower.starts_with(prefix) {
            let stripped = if prefix.ends_with('(') {
                text.split_once("):")
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or(text)
            } else {
                text[prefix.len()..].trim()
            };
            return (kind, stripped.to_string());
        }
    }
    (fallback_kind, text.to_string())
}

fn sanitize_assets(assets: Vec<ReleaseAsset>) -> Vec<ReleaseAsset> {
    assets
        .into_iter()
        .filter_map(|asset| {
            let url = sanitize_asset_download_url(&asset.download_url)?;
            let name = asset.name.trim().to_string();
            if !is_safe_installer_filename(&name) {
                return None;
            }
            Some(ReleaseAsset {
                name,
                size: asset.size,
                download_url: url,
            })
        })
        .collect()
}

pub fn build_result(
    current_version: &str,
    source: &str,
    releases: Vec<ReleaseEntry>,
) -> UpdateCheckResult {
    let current = parse_version(current_version);
    let allow_prerelease = current.as_ref().is_some_and(|v| !v.pre.is_empty());

    let best = releases
        .iter()
        .filter(|r| allow_prerelease || !r.prerelease)
        .filter_map(|r| {
            parse_version(&r.version)
                .filter(|v| allow_prerelease || v.pre.is_empty())
                .map(|v| (v, r))
        })
        .max_by(|(va, _), (vb, _)| va.cmp_precedence(vb));

    let (latest_version, has_update, download_url, installer_asset) = match (current, best) {
        (Some(cur), Some((latest_v, entry))) => {
            let newer = latest_v.cmp_precedence(&cur).is_gt();
            let asset = select_installer_asset_for(
                &entry.assets,
                std::env::consts::OS,
                std::env::consts::ARCH,
            );
            (
                Some(entry.version.clone()),
                newer,
                sanitize_release_url(&entry.url),
                asset,
            )
        }
        (_, Some((_, entry))) => (
            Some(entry.version.clone()),
            false,
            sanitize_release_url(&entry.url),
            select_installer_asset_for(&entry.assets, std::env::consts::OS, std::env::consts::ARCH),
        ),
        _ => (None, false, RELEASES_URL.to_string(), None),
    };

    UpdateCheckResult {
        current_version: current_version.to_string(),
        error: latest_version
            .is_none()
            .then(|| "当前更新通道暂无有效发布".into()),
        latest_version,
        has_update,
        download_url,
        changelog_url: CHANGELOG_SITE_URL.to_string(),
        source: source.to_string(),
        releases: releases
            .into_iter()
            .take(8)
            .map(|mut entry| {
                entry.url = sanitize_release_url(&entry.url);
                entry.assets = sanitize_assets(entry.assets);
                entry
            })
            .collect(),
        installer_asset,
    }
}

fn offline_result(current_version: &str, error: String) -> UpdateCheckResult {
    UpdateCheckResult {
        current_version: current_version.to_string(),
        latest_version: None,
        has_update: false,
        download_url: RELEASES_URL.to_string(),
        changelog_url: CHANGELOG_SITE_URL.to_string(),
        source: "offline".to_string(),
        error: Some(error),
        releases: Vec::new(),
        installer_asset: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_errors_only_show_safe_messages() {
        let raw = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "/private/test-path");
        let err = anyhow::Error::new(raw).context(Notice("Try again"));
        assert_eq!(user_error(err).to_string(), "Try again");
        let other = anyhow::anyhow!("failure at /private/test-path");
        assert!(!user_error(other).to_string().contains("test-path"));
    }

    #[test]
    fn semver_ordering_handles_stable_and_prerelease() {
        let v010 = parse_version("0.1.0").unwrap();
        let v020_rc1 = parse_version("v0.2.0-rc.1").unwrap();
        let v020_rc2 = parse_version("0.2.0-rc.2").unwrap();
        let v020 = parse_version("0.2.0").unwrap();

        assert!(v010 < v020_rc1);
        assert!(v020_rc1 < v020_rc2);
        assert!(v020_rc2 < v020);
        assert!(parse_version("invalid").is_none());
    }

    #[test]
    fn stable_client_ignores_prerelease_updates() {
        let releases = vec![
            ReleaseEntry {
                version: "0.2.0-rc.1".into(),
                published_at: "2026-11-26".into(),
                url: "https://github.com/Joftal/OmniRec/releases/tag/v0.2.0-rc.1".into(),
                prerelease: true,
                notes: vec![],
                assets: vec![],
            },
            ReleaseEntry {
                version: "0.1.0".into(),
                published_at: "2026-11-24".into(),
                url: "https://github.com/Joftal/OmniRec/releases/tag/v0.1.0".into(),
                prerelease: false,
                notes: vec![],
                assets: vec![],
            },
        ];

        let stable_res = build_result("0.1.0", "jsdelivr", releases.clone());
        assert!(!stable_res.has_update);
        assert_eq!(stable_res.latest_version.as_deref(), Some("0.1.0"));

        let pre_res = build_result("0.1.0-rc.1", "jsdelivr", releases);
        assert!(pre_res.has_update);
        assert_eq!(pre_res.latest_version.as_deref(), Some("0.2.0-rc.1"));
    }

    #[test]
    fn choose_stable_before_limiting_history() {
        let mut raw = vec![
            serde_json::json!({"tag_name":"v2.0.0-rc.1","prerelease":true,"html_url":"rc"});
            8
        ];
        raw.push(serde_json::json!({"tag_name":"v1.1.0","html_url":"stable"}));
        let api = parse_github_api_releases(&serde_json::to_string(&raw).unwrap()).unwrap();
        let feed = serde_json::json!({"releases":api});
        for entries in [api, parse_static_feed(&feed.to_string()).unwrap()] {
            let r = build_result("1.0.0", "fixture", entries);
            assert!(r.has_update);
            assert_eq!(r.latest_version.as_deref(), Some("1.1.0"));
            assert_eq!(r.releases.len(), 8);
        }
        assert!(build_result("1.0.0", "fixture", vec![]).error.is_some());
        let notes = parse_release_notes("## 安装说明\n### Windows（x64）\n- setup\n## Windows fixes\n- fix: capture\n## macOS 修复\n- fix: playback");
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].text, "capture");
    }

    #[tokio::test]
    async fn api_follows_next_page_before_selecting_release() {
        use axum::{http::Uri, response::IntoResponse, routing::get, Router};
        let server = Router::new().route(
            "/releases",
            get(|uri: Uri| async move {
                match uri.query() {
                    Some("per_page=100&page=1") => (
                        [("link", "<next>; rel=\"next\"")],
                        r#"[{"tag_name":"v3.0.0-rc.1","prerelease":true,"html_url":"rc"}]"#,
                    )
                        .into_response(),
                    Some("per_page=100&page=2") => {
                        r#"[{"tag_name":"v2.0.0","html_url":"stable"}]"#.into_response()
                    }
                    _ => axum::http::StatusCode::BAD_REQUEST.into_response(),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!(
            "http://{}/releases?per_page=100",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap();
        let entries = fetch_github_api_releases(&client, &url).await.unwrap();
        task.abort();
        assert_eq!(
            build_result("1.0.0", "github-api", entries)
                .latest_version
                .as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn sanitize_release_url_restricts_to_official_github_releases() {
        assert_eq!(
            sanitize_release_url("https://github.com/Joftal/OmniRec/releases/tag/v0.2.0"),
            "https://github.com/Joftal/OmniRec/releases/tag/v0.2.0"
        );
        for bad in [
            "",
            "http://github.com/Joftal/OmniRec/releases/tag/v0.2.0",
            "https://evil.example/Joftal/OmniRec/releases/tag/v0.2.0",
            "https://github.com/attacker/OmniRec/releases/tag/v0.2.0",
            "https://github.com/Joftal/OmniRec/releases/../../attacker/repo/releases",
            "https://user@github.com/Joftal/OmniRec/releases/tag/v0.2.0",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                sanitize_release_url(bad),
                RELEASES_URL,
                "非法更新地址必须回落官方 Releases：{bad}"
            );
        }
        let tainted = vec![ReleaseEntry {
            version: "9.9.9".into(),
            published_at: "2026-12-07".into(),
            url: "https://evil.example/fake.exe".into(),
            prerelease: false,
            notes: vec![],
            assets: vec![ReleaseAsset {
                name: "OmniRec-9.9.9-Windows-x64-setup.exe".into(),
                size: 123,
                download_url: "https://evil.example/fake.exe".into(),
            }],
        }];
        let res = build_result("0.1.0", "jsdelivr", tainted);
        assert_eq!(res.download_url, RELEASES_URL);
        assert_eq!(res.releases[0].url, RELEASES_URL);
        assert!(res.releases[0].assets.is_empty());
        assert!(res.installer_asset.is_none());
    }

    #[test]
    fn sanitize_and_select_installer_asset_matches_os_and_arch() {
        let valid_mac_arm =
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/OmniRec-0.2.0-macOS-arm64.dmg";
        let valid_mac_uni =
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/OmniRec-0.2.0-macOS-universal.dmg";
        let valid_win_x64 =
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/OmniRec-0.2.0-Windows-x64-setup.exe";

        assert_eq!(
            sanitize_asset_download_url(valid_mac_arm).as_deref(),
            Some(valid_mac_arm)
        );
        for bad in [
            "https://github.com/Joftal/OmniRec/releases/tag/v0.2.0",
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/SHA256SUMS.txt",
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/../../evil.dmg",
            "https://evil.example/Joftal/OmniRec/releases/download/v0.2.0/OmniRec.dmg",
            "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/OmniRec.dmg?x=1",
        ] {
            assert!(
                sanitize_asset_download_url(bad).is_none(),
                "非法附件直链必须被拒绝：{bad}"
            );
        }

        let assets = vec![
            ReleaseAsset {
                name: "OmniRec-0.2.0-macOS-universal.dmg".into(),
                size: 40_000_000,
                download_url: valid_mac_uni.into(),
            },
            ReleaseAsset {
                name: "OmniRec-0.2.0-macOS-arm64.dmg".into(),
                size: 28_000_000,
                download_url: valid_mac_arm.into(),
            },
            ReleaseAsset {
                name: "OmniRec-0.2.0-Windows-x64-setup.exe".into(),
                size: 24_000_000,
                download_url: valid_win_x64.into(),
            },
            ReleaseAsset {
                name: "OmniRec-0.2.0-tampered.dmg".into(),
                size: 100,
                download_url: "https://evil.example/bad.dmg".into(),
            },
        ];

        assert_eq!(
            select_installer_asset_for(&assets, "macos", "aarch64")
                .unwrap()
                .name,
            "OmniRec-0.2.0-macOS-arm64.dmg"
        );
        assert_eq!(
            select_installer_asset_for(&assets, "macos", "x86_64")
                .unwrap()
                .name,
            "OmniRec-0.2.0-macOS-universal.dmg"
        );
        assert_eq!(
            select_installer_asset_for(&assets, "windows", "x86_64")
                .unwrap()
                .name,
            "OmniRec-0.2.0-Windows-x64-setup.exe"
        );
        assert!(select_installer_asset_for(&assets, "linux", "x86_64").is_none());
    }

    #[tokio::test]
    async fn rejected_resume_falls_back_once_but_outages_preserve_progress() {
        use axum::{
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::get,
            Router,
        };
        use base64::Engine;
        use sha2::Digest;
        use std::sync::{atomic::AtomicUsize, Arc};

        for mode in ["refused", "wrong-range", "outage", "corrupt"] {
            let hits = Arc::new(AtomicUsize::new(0));
            let requests = hits.clone();
            let server = Router::new().route(
                "/",
                get(move |headers: HeaderMap| {
                    let i = requests.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(headers["accept-encoding"], "identity");
                        if i == 0 {
                            assert_eq!(headers["range"], "bytes=3-");
                            return match mode {
                                "wrong-range" => (
                                    StatusCode::PARTIAL_CONTENT,
                                    [("Content-Range", "bytes 4-5/6")],
                                    "ef",
                                )
                                    .into_response(),
                                "outage" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                                _ => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
                            };
                        }
                        assert!(!headers.contains_key("range"));
                        if mode == "corrupt" {
                            "xxxxxx"
                        } else {
                            "abcdef"
                        }
                        .into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
            let d = tempfile::tempdir().unwrap();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let target = Target {
                version: "1.2.3".into(),
                asset: ReleaseAsset {
                    name: "OmniRec-v1.2.3-macOS-arm64.dmg".into(),
                    size: 6,
                    download_url: url.clone(),
                },
                hash: base64::engine::general_purpose::STANDARD
                    .encode(sha2::Sha256::digest(b"abcdef")),
                raw: String::new(),
                issued: 0,
                notes: String::new(),
            };
            let part = d.path().join(format!("{}.part", target.asset.name));
            std::fs::write(&part, b"abc").unwrap();
            let result = download_to_dir(&client, &url, d.path(), &target, false, |_, _| {}).await;
            assert_eq!(
                hits.load(Ordering::SeqCst),
                if mode == "outage" { 1 } else { 2 }
            );
            match mode {
                "outage" => {
                    assert!(result.is_err());
                    assert_eq!(std::fs::read(&part).unwrap(), b"abc");
                }
                "corrupt" => {
                    assert!(result.is_err() && !target.file(d.path()).exists() && !part.exists())
                }
                _ => assert_eq!(std::fs::read(result.unwrap()).unwrap(), b"abcdef"),
            }
            task.abort();
        }
    }

    #[tokio::test]
    async fn resume_requires_the_exact_signed_byte_range() {
        use axum::{routing::get, Router};
        let server = Router::new().route(
            "/ok",
            get(|| async {
                (
                    reqwest::StatusCode::PARTIAL_CONTENT,
                    [("Content-Range", "bytes 3-5/6")],
                    "def",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}/ok", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        assert_eq!(verify_range(&resp, 3, 6).unwrap(), 3);
        assert!(verify_range(&resp, 2, 6).is_err());
        assert!(verify_range(&resp, 3, 7).is_err());
        task.abort();
    }

    #[tokio::test]
    async fn download_to_dir_streams_and_atomically_renames() {
        use axum::{routing::get, Router};

        let payload = vec![0x5Au8; 64 * 1024];
        let body = payload.clone();
        let server = Router::new().route(
            "/OmniRec-0.2.0-macOS-arm64.dmg",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!(
            "http://{}/OmniRec-0.2.0-macOS-arm64.dmg",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut last_done = 0u64;
        use base64::Engine;
        use sha2::Digest;
        let target = Target {
            version: "0.2.0".into(),
            asset: ReleaseAsset {
                name: "OmniRec-0.2.0-macOS-arm64.dmg".into(),
                size: payload.len() as u64,
                download_url: url.clone(),
            },
            hash: base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&payload)),
            raw: String::new(),
            issued: 0,
            notes: String::new(),
        };
        std::fs::write(
            dir.path().join(format!("{}.part", target.asset.name)),
            b"old",
        )
        .unwrap();
        let path = download_to_dir(&client, &url, dir.path(), &target, false, |done, _| {
            last_done = done
        })
        .await
        .unwrap();
        task.abort();

        assert_eq!(path, dir.path().join("OmniRec-0.2.0-macOS-arm64.dmg"));
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert_eq!(last_done, payload.len() as u64);
        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .all(|e| !e.file_name().to_string_lossy().ends_with(".part")),
            "下载完成后不得残留 .part 文件"
        );
    }

    #[tokio::test]
    async fn api_pagination_stops_at_max_pages_and_enforces_size_limit() {
        use axum::{http::Uri, response::IntoResponse, routing::get, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let server = Router::new()
            .route(
                "/infinite",
                get(move |_uri: Uri| {
                    let hits = hits_clone.clone();
                    async move {
                        let page = hits.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            [("link", "<next>; rel=\"next\"")],
                            format!(
                                r#"[{{"tag_name":"v0.1.{page}","html_url":"https://github.com/Joftal/OmniRec/releases/tag/v0.1.{page}"}}]"#
                            ),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/huge",
                get(|| async move { "x".repeat(MAX_FEED_BYTES + 1024) }),
            );

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap();

        let entries =
            fetch_github_api_releases(&client, &format!("http://{addr}/infinite?per_page=100"))
                .await
                .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), MAX_API_PAGES);
        assert_eq!(entries.len(), MAX_API_PAGES);

        let err = fetch_static_feed(&client, &format!("http://{addr}/huge"))
            .await
            .expect_err("超限响应体必须被拒绝");
        assert!(err.contains("过大"), "err={err}");
        task.abort();
    }

    #[test]
    fn parses_static_changelog_feed_and_github_release_markdown() {
        let feed_json = r#"{
          "releases": [
            {
              "version": "0.2.0",
              "publishedAt": "2026-11-26",
              "url": "https://github.com/Joftal/OmniRec/releases/tag/v0.2.0",
              "prerelease": false,
              "notes": [
                { "kind": "feat", "text": "新安装与升级体验" }
              ],
              "assets": [
                {
                  "name": "OmniRec-0.2.0-macOS-arm64.dmg",
                  "size": 28000000,
                  "downloadUrl": "https://github.com/Joftal/OmniRec/releases/download/v0.2.0/OmniRec-0.2.0-macOS-arm64.dmg"
                }
              ]
            }
          ]
        }"#;
        let parsed = parse_static_feed(feed_json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].version, "0.2.0");
        assert_eq!(parsed[0].assets.len(), 1);

        let res = build_result("0.1.0", "jsdelivr", parsed);
        assert!(res.has_update);
        assert_eq!(res.latest_version.as_deref(), Some("0.2.0"));

        let md = r#"
## 安装说明
- macOS 请拖拽安装
## What's Changed
* feat: 新安装与升级体验 in https://github.com/Joftal/OmniRec/pull/1
* fix(merge): 修复 FLV 合并时长核验
* 优化：减少空闲轮询开销
"#;
        let notes = parse_release_notes(md);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0].kind, "feat");
        assert_eq!(notes[1].kind, "fix");
        assert_eq!(notes[2].kind, "perf");

        let categorized_md = r#"
## 更新内容

### ✨ 新增功能
- 支持多平台直播监控 ([0e54571](https://github.com/Joftal/OmniRec/commit/0e54571))

### 🐛 问题修复
- 安装器浏览目录自动补齐 OmniRec ([da080ba](https://github.com/Joftal/OmniRec/commit/da080ba))

### ⚡ 优化与体验
- 对齐关于页图标视觉 ([c0dadcb](https://github.com/Joftal/OmniRec/commit/c0dadcb))

### 🔧 工程与维护
- 新增自动化分诊工作流 ([da16d54](https://github.com/Joftal/OmniRec/commit/da16d54))

---

## 安装说明

- **macOS**：拖拽安装
"#;
        let categorized = parse_release_notes(categorized_md);
        assert_eq!(categorized.len(), 4);
        assert_eq!(categorized[0].kind, "feat");
        assert_eq!(categorized[0].text, "支持多平台直播监控");
        assert_eq!(categorized[1].kind, "fix");
        assert_eq!(categorized[1].text, "安装器浏览目录自动补齐 OmniRec");
        assert_eq!(categorized[2].kind, "perf");
        assert_eq!(categorized[2].text, "对齐关于页图标视觉");
        assert_eq!(categorized[3].kind, "other");
        assert_eq!(categorized[3].text, "新增自动化分诊工作流");

        let many_lines = (1..=20)
            .map(|i| {
                format!("- 修复 `item-{i}` 同步问题 ([1234567](https://example.invalid/c/{i}))")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let many_notes =
            parse_release_notes(&format!("## 更新内容\n### 🐛 问题修复\n{many_lines}"));
        assert_eq!(many_notes.len(), 20);
        assert_eq!(many_notes[0].text, "item-1 同步问题");
        assert_eq!(many_notes[19].text, "item-20 同步问题");

        let offline = offline_result("1.0.0", "network error".into());
        assert!(offline.releases.is_empty());
    }
}
