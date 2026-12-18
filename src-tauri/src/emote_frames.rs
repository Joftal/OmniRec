mod decode;

use crate::error::AppError;
use omnirec_ipc::EmoteFrames;
use std::sync::{LazyLock, Mutex};

const MAX_DOWNLOAD: usize = 4 * 1024 * 1024;
const CACHE_ENTRIES: usize = 64;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const PLATFORM: &str = "bilibili";

/// 同一表情在回放里会被反复请求。缓存的是最终帧图集（已解码），
/// 避免每次弹幕滑块变化/重绘都重新下载和解码。
/// 键包含图片路线作用域（出口 + 路由版本），换线后自动失效。
static CACHE: LazyLock<Mutex<Vec<(String, EmoteFrames)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// 最近一次使用的路线作用域；变化时清空旧路线下的帧缓存。
static CACHE_SCOPE: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

fn cache_get(key: &str) -> Option<EmoteFrames> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let index = cache.iter().position(|(item, _)| item == key)?;
    let entry = cache.remove(index);
    let frames = entry.1.clone();
    cache.push(entry);
    Some(frames)
}

fn cache_put(key: String, scope: String, frames: &EmoteFrames) {
    if frames.image.len() > CACHE_BYTES {
        return;
    }
    let mut last = CACHE_SCOPE.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(scope.as_str()) {
        cache.clear();
        *last = Some(scope);
    }
    cache.retain(|(item, _)| item != &key);
    cache.push((key, frames.clone()));
    let mut total: usize = cache.iter().map(|(_, frames)| frames.image.len()).sum();
    while cache.len() > CACHE_ENTRIES || total > CACHE_BYTES {
        let (_, removed) = cache.remove(0);
        total = total.saturating_sub(removed.image.len());
    }
}

fn cache_sync_scope(scope: &str) {
    let mut last = CACHE_SCOPE.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(scope) {
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *last = Some(scope.to_string());
    }
}

fn invalid() -> AppError {
    AppError::User("表情动画不可用".into())
}

/// 只读取弹幕协议允许的 B 站表情 CDN。走 B 站图片统一选路，禁止重定向，
/// 不带账号凭据，保留 4 MiB 解码后上限与 3 路并发。
#[tauri::command]
pub async fn danmaku_emote_frames(url: String) -> Result<EmoteFrames, AppError> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let url = crate::danmaku::bilibili_emote_url(&url).ok_or_else(invalid)?;
    // 路线不可用时不回源，也不用旧路线的帧缓存。
    let scope = crate::stream::images::image_scope(PLATFORM, &url).ok_or_else(invalid)?;
    cache_sync_scope(&scope);
    let cache_key = format!("{url}|{scope}");
    if let Some(frames) = cache_get(&cache_key) {
        return Ok(frames);
    }
    let permit = SLOTS.acquire().await.map_err(|_| invalid())?;
    let (_, bytes) = crate::stream::images::fetch_platform_image(
        PLATFORM,
        &url,
        MAX_DOWNLOAD,
        crate::stream::images::NO_REDIRECTS,
    )
    .await
    .map_err(|_| invalid())?;
    let frames = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode::decode(&bytes)
    })
    .await
    .map_err(|_| invalid())??;
    cache_put(cache_key, scope, &frames);
    Ok(frames)
}
