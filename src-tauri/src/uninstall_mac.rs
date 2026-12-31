//! macOS 应用内「卸载与数据清理助手」后端逻辑。
//!
//! 安全边界（与 Windows 卸载清理引擎保持同等严格约束）：
//! 1. 绝不删除媒体库目录与任何在数据库登记过的录像、弹幕、烧录或恢复文件；
//! 2. 存在进行中的录制、收尾或后处理任务时拒绝执行清理；
//! 3. 所有路径比较经规范化，拒绝符号链接，只按白名单删除明确归属 OmniRec 的文件；
//! 4. 默认仅清理运行缓存与日志，完整保留数据库、凭据密钥与本地录像；
//! 5. 仅在用户显式开启 `purge_data` 时移除归属当前配置目录的数据库、密钥与合并断点文件。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use omnirec_ipc::{UninstallPreview, UninstallResult};
use tauri::AppHandle;

use crate::error::AppError;
use crate::state::AppState;

static PURGED_PROFILE: AtomicBool = AtomicBool::new(false);

pub fn is_purged() -> bool {
    PURGED_PROFILE.load(Ordering::Acquire)
}

fn is_regular(path: &Path, directory: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        }
    })
}

fn normalize_compare_path(path: &Path) -> PathBuf {
    let resolved = match path.canonicalize() {
        Ok(canon) => canon,
        Err(_) => {
            let mut base = path.to_path_buf();
            for ancestor in path.ancestors() {
                if let Ok(mut canon) = ancestor.canonicalize() {
                    if let Ok(tail) = path.strip_prefix(ancestor) {
                        for part in tail.components() {
                            match part {
                                std::path::Component::Normal(name) => canon.push(name),
                                std::path::Component::ParentDir => {
                                    canon.pop();
                                }
                                _ => {}
                            }
                        }
                    }
                    base = canon;
                    break;
                }
            }
            base
        }
    };
    if cfg!(windows) {
        PathBuf::from(
            resolved
                .to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase(),
        )
    } else {
        resolved
    }
}

fn path_overlaps(candidate: &Path, protected: &Path) -> bool {
    let a = normalize_compare_path(candidate);
    let b = normalize_compare_path(protected);
    a.starts_with(&b) || b.starts_with(&a)
}

fn is_protected(candidate: &Path, protected: &[PathBuf]) -> bool {
    protected.iter().any(|p| path_overlaps(candidate, p))
}

fn is_app_log(name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix("omnirec-")
        .and_then(|s| s.strip_suffix(".log"))
    else {
        return false;
    };
    let (date, part) = stamp.split_once('.').unwrap_or((stamp, "0"));
    date.len() == 10
        && date.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
        && !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
}

fn is_merge_artifact(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && matches!(ext.to_ascii_lowercase().as_str(), "lock" | "json")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_installer_download(name: &str) -> bool {
    crate::update_files::cache_file(name)
}

fn is_owned_session_file(name: &str) -> bool {
    let published = name.strip_suffix(".tmp").unwrap_or(name);
    let segment = published
        .strip_prefix("seg_")
        .and_then(|s| s.split_once('.'))
        .is_some_and(|(number, ext)| {
            number.len() >= 5
                && number.bytes().all(|b| b.is_ascii_digit())
                && matches!(ext, "ts" | "m4s")
        });
    segment || matches!(published, "index.m3u8" | "init.mp4") || name == "ffmpeg.log"
}

fn file_len_if_regular(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .unwrap_or(0)
}

fn scan_session_cache_bytes(root: &Path, protected: &[PathBuf]) -> u64 {
    if !is_regular(root, true) || is_protected(root, protected) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if root.ends_with("view") && name == "ffmpeg.log" && is_regular(&path, false) {
            total = total.saturating_add(file_len_if_regular(&path));
            continue;
        }
        let id = if root.ends_with("play") {
            let Some((id, stamp)) = name.rsplit_once('-') else {
                continue;
            };
            if stamp.parse::<u64>().is_err() {
                continue;
            }
            id
        } else {
            &name
        };
        if !crate::session_cache::session_id(id)
            || !is_regular(&path, true)
            || is_protected(&path, protected)
        {
            continue;
        }
        let Ok(children) = fs::read_dir(&path) else {
            continue;
        };
        for child in children.flatten() {
            let cpath = child.path();
            let cname = child.file_name();
            if is_owned_session_file(&cname.to_string_lossy()) && is_regular(&cpath, false) {
                total = total.saturating_add(file_len_if_regular(&cpath));
            }
        }
    }
    total
}

fn remove_empty(dir: &Path) -> io::Result<()> {
    if is_regular(dir, true) && fs::read_dir(dir)?.next().is_none() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

fn avatar_cache_files(cache: &Path, protected: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let dir = cache.join(crate::stream::preview::CACHE_DIR);
    if !is_regular(&dir, true) || is_protected(&dir, protected) {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if crate::stream::preview::owned_file(&path)
            && is_regular(&path, false)
            && !is_protected(&path, protected)
        {
            files.push(path);
        }
    }
    Ok(files)
}

/// 统计可清理的运行缓存、日志与配置档案字节数（严格与 `clean_dirs` 白名单一致）。
pub(crate) fn scan_cleanup_bytes(
    data_dir: &Path,
    cache_dir: &Path,
    log_dir: &Path,
    protected: &[PathBuf],
) -> (u64, u64, u64) {
    let mut cache_bytes = 0u64;
    if is_regular(cache_dir, true) && !is_protected(cache_dir, protected) {
        for sub in ["view", "play"] {
            cache_bytes = cache_bytes
                .saturating_add(scan_session_cache_bytes(&cache_dir.join(sub), protected));
        }
        for path in avatar_cache_files(cache_dir, protected).unwrap_or_default() {
            cache_bytes = cache_bytes.saturating_add(file_len_if_regular(&path));
        }
        let thumbs = cache_dir.join("thumbs");
        if is_regular(&thumbs, true) && !is_protected(&thumbs, protected) {
            if let Ok(entries) = fs::read_dir(&thumbs) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let owned = path.extension().is_some_and(|e| e == "jpg")
                        && path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(crate::session_cache::session_id);
                    if owned && is_regular(&path, false) && !is_protected(&path, protected) {
                        cache_bytes = cache_bytes.saturating_add(file_len_if_regular(&path));
                    }
                }
            }
        }
        let updates = cache_dir.join("updates");
        if is_regular(&updates, true) && !is_protected(&updates, protected) {
            if let Ok(entries) = fs::read_dir(&updates) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    if is_installer_download(&name.to_string_lossy())
                        && is_regular(&path, false)
                        && !is_protected(&path, protected)
                    {
                        cache_bytes = cache_bytes.saturating_add(file_len_if_regular(&path));
                    }
                }
            }
        }
    }

    let mut log_bytes = 0u64;
    if is_regular(log_dir, true) && !is_protected(log_dir, protected) {
        if let Ok(entries) = fs::read_dir(log_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                if is_app_log(&name.to_string_lossy())
                    && is_regular(&path, false)
                    && !is_protected(&path, protected)
                {
                    log_bytes = log_bytes.saturating_add(file_len_if_regular(&path));
                }
            }
        }
    }

    let mut profile_bytes = 0u64;
    if is_regular(data_dir, true) {
        for name in [
            "omnirec.db",
            "omnirec.db-wal",
            "omnirec.db-shm",
            "omnirec.db-journal",
            "secret.bin",
            "secret.bin.bak",
            "instance.lock",
        ] {
            let p = data_dir.join(name);
            if is_regular(&p, false) && !is_protected(&p, protected) {
                profile_bytes = profile_bytes.saturating_add(file_len_if_regular(&p));
            }
        }
        for file in crate::update_files::profile_files(data_dir).unwrap_or_default() {
            if !is_protected(&file, protected) {
                profile_bytes = profile_bytes.saturating_add(crate::update_files::size(&file));
            }
        }
        let pending = data_dir.join("pending-merges");
        if is_regular(&pending, true) && !is_protected(&pending, protected) {
            if let Ok(entries) = fs::read_dir(&pending) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    if is_merge_artifact(&name.to_string_lossy())
                        && is_regular(&path, false)
                        && !is_protected(&path, protected)
                    {
                        profile_bytes = profile_bytes.saturating_add(file_len_if_regular(&path));
                    }
                }
            }
        }
    }

    (cache_bytes, log_bytes, profile_bytes)
}

/// 按白名单执行清理，返回实际释放字节数。绝不删除受保护媒体路径、符号链接或第三方文件。
pub(crate) fn clean_dirs(
    data_dir: &Path,
    cache_dir: &Path,
    log_dir: &Path,
    protected: &[PathBuf],
    purge_data: bool,
) -> io::Result<u64> {
    let mut freed = 0u64;

    if is_regular(cache_dir, true) && !is_protected(cache_dir, protected) {
        for sub in ["view", "play"] {
            let dir = cache_dir.join(sub);
            if is_regular(&dir, true) && !is_protected(&dir, protected) {
                let before = scan_session_cache_bytes(&dir, protected);
                crate::session_cache::clean(&dir)?;
                let after = scan_session_cache_bytes(&dir, protected);
                freed = freed.saturating_add(before.saturating_sub(after));
                let _ = remove_empty(&dir);
            }
        }

        for path in avatar_cache_files(cache_dir, protected)? {
            let len = file_len_if_regular(&path);
            fs::remove_file(path)?;
            freed = freed.saturating_add(len);
        }
        let thumbs = cache_dir.join("thumbs");
        if is_regular(&thumbs, true) && !is_protected(&thumbs, protected) {
            for entry in fs::read_dir(&thumbs)? {
                let path = entry?.path();
                let owned = path.extension().is_some_and(|e| e == "jpg")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(crate::session_cache::session_id);
                if owned && is_regular(&path, false) && !is_protected(&path, protected) {
                    let len = file_len_if_regular(&path);
                    fs::remove_file(&path)?;
                    freed = freed.saturating_add(len);
                }
            }
            let _ = remove_empty(&thumbs);
        }

        let updates = cache_dir.join("updates");
        if is_regular(&updates, true) && !is_protected(&updates, protected) {
            for entry in fs::read_dir(&updates)? {
                let path = entry?.path();
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if is_installer_download(&name)
                    && is_regular(&path, false)
                    && !is_protected(&path, protected)
                {
                    let len = file_len_if_regular(&path);
                    fs::remove_file(&path)?;
                    freed = freed.saturating_add(len);
                }
            }
            let _ = remove_empty(&updates);
        }
    }

    if is_regular(log_dir, true) && !is_protected(log_dir, protected) {
        for entry in fs::read_dir(log_dir)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if is_app_log(&name) && is_regular(&path, false) && !is_protected(&path, protected) {
                let len = file_len_if_regular(&path);
                fs::remove_file(&path)?;
                freed = freed.saturating_add(len);
            }
        }
        let _ = remove_empty(log_dir);
    }

    if purge_data && is_regular(data_dir, true) {
        let mut files = crate::update_files::profile_files(data_dir)?;
        for name in [
            "instance.lock",
            "secret.bin",
            "secret.bin.bak",
            "omnirec.db-wal",
            "omnirec.db-shm",
            "omnirec.db-journal",
            "omnirec.db",
        ] {
            let path = data_dir.join(name);
            if is_regular(&path, false) {
                files.push(path);
            }
        }
        if files.iter().any(|p| is_protected(p, protected)) {
            return Err(io::Error::other("Protected profile"));
        }
        freed = freed.saturating_add(crate::update_files::purge(data_dir, &files)?);
        let pending = data_dir.join("pending-merges");
        if is_regular(&pending, true) && !is_protected(&pending, protected) {
            for entry in fs::read_dir(&pending)? {
                let path = entry?.path();
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if is_merge_artifact(&name)
                    && is_regular(&path, false)
                    && !is_protected(&path, protected)
                {
                    let len = file_len_if_regular(&path);
                    fs::remove_file(&path)?;
                    freed = freed.saturating_add(len);
                }
            }
            let _ = remove_empty(&pending);
        }
    }

    Ok(freed)
}

/// 定位当前运行的 `.app` 包路径；开发模式若 `/Applications/OmniRec.app` 存在则回退到该路径。
pub fn resolve_app_bundle() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors() {
                if ancestor
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("app"))
                    && ancestor.is_dir()
                {
                    return Some(ancestor.to_path_buf());
                }
            }
        }
        let standard = PathBuf::from("/Applications/OmniRec.app");
        if standard.is_dir() {
            return Some(standard);
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 返回卸载前的数据清理预检快照（只读，不做任何删除）。
pub fn preview(state: &AppState) -> Result<UninstallPreview, AppError> {
    let data_dir = PathBuf::from(&state.info.data_dir);
    let cache_dir = PathBuf::from(&state.info.cache_dir);
    let log_dir = PathBuf::from(crate::logging::status().dir);
    let media_root = if is_purged() {
        state.media_root.clone()
    } else {
        PathBuf::from(crate::settings::load(&state.db).media_root)
    };
    let active_tasks = crate::lifecycle::active_tasks(state);
    let protected = if is_purged() {
        vec![normalize_compare_path(&media_root)]
    } else {
        state
            .db
            .protected_media_paths(&media_root)?
            .unwrap_or_else(|| vec![media_root.clone()])
            .into_iter()
            .map(|p| normalize_compare_path(&p))
            .collect()
    };

    let (cache_bytes, log_bytes, profile_bytes) =
        scan_cleanup_bytes(&data_dir, &cache_dir, &log_dir, &protected);

    Ok(UninstallPreview {
        supported: cfg!(target_os = "macos"),
        data_dir: data_dir.display().to_string(),
        cache_dir: cache_dir.display().to_string(),
        log_dir: log_dir.display().to_string(),
        media_root: media_root.display().to_string(),
        app_bundle_path: resolve_app_bundle().map(|p| p.display().to_string()),
        cache_bytes,
        log_bytes,
        profile_bytes,
        active_tasks,
    })
}

/// 执行 macOS 卸载前数据清理，并可选在访达中定位 `OmniRec.app`。
pub async fn execute(
    app: &AppHandle,
    state: &AppState,
    purge_data: bool,
    reveal_app: bool,
) -> Result<UninstallResult, AppError> {
    if !cfg!(target_os = "macos") {
        return Err(AppError::User(
            "应用内卸载清理助手仅适用于 macOS，请在 Windows 系统「应用与功能」中执行卸载".into(),
        ));
    }

    let _update = crate::updater::DownloadGuard::try_acquire().ok_or_else(|| {
        AppError::User(
            crate::i18n::text(
                "请先暂停下载或等待更新完成",
                "Pause the download or wait for the update",
            )
            .into(),
        )
    })?;
    let tasks = crate::lifecycle::active_tasks(state);
    if !tasks.is_empty() {
        return Err(AppError::User(
            "当前仍有正在进行的录制或后处理任务，请先停止后再执行清理".into(),
        ));
    }

    let Ok(_media_guard) = state.media_commands.try_write() else {
        return Err(AppError::User(
            "当前仍有正在进行的录制或后处理任务，请先停止后再执行清理".into(),
        ));
    };

    if state.recorder.active_count() > 0
        || state.recorder.starting_count() > 0
        || !state.recorder.finalizing_rooms().is_empty()
        || !state.recorder.finalize_sessions().is_empty()
        || !state.jobs.list().is_empty()
        || crate::post::active_count() > 0
    {
        return Err(AppError::User(
            "当前仍有正在进行的录制或后处理任务，请先停止后再执行清理".into(),
        ));
    }

    // 停掉实时观看与本地回放，避免清理 view/play 缓存时仍在写入分片。
    state.local.stop_all().await;
    state.view.shutdown_all(app).await;
    state.danmaku.shutdown_all();

    let data_dir = PathBuf::from(&state.info.data_dir);
    let cache_dir = PathBuf::from(&state.info.cache_dir);
    let log_dir = PathBuf::from(crate::logging::status().dir);
    let media_root = if is_purged() {
        state.media_root.clone()
    } else {
        PathBuf::from(crate::settings::load(&state.db).media_root)
    };

    let protected: Vec<PathBuf> = if is_purged() {
        vec![normalize_compare_path(&media_root)]
    } else {
        let Some(raw) = state.db.protected_media_paths(&media_root)? else {
            return Err(AppError::User(
                "检测到未解析的相对录像路径，为防止误删录像已中止清理".into(),
            ));
        };
        raw.into_iter()
            .map(|p| normalize_compare_path(&p))
            .collect()
    };

    // 关闭日志文件句柄并停止继续落盘，避免刚清理的日志立即被后台线程重建。
    crate::logging::suspend_file_output();

    if purge_data {
        PURGED_PROFILE.store(true, Ordering::SeqCst);
        state.recorder.begin_shutdown();
        state.db.freeze_for_uninstall();
    }

    let freed_bytes = tauri::async_runtime::spawn_blocking(move || {
        clean_dirs(&data_dir, &cache_dir, &log_dir, &protected, purge_data)
    })
    .await
    .map_err(|err| AppError::Internal(err.to_string()))?
    .map_err(|err| AppError::Internal(format!("清理应用数据失败：{err}")))?;

    let app_bundle = resolve_app_bundle();
    let revealed_app = if reveal_app {
        reveal_app_bundle(app_bundle.as_deref())
    } else {
        false
    };

    Ok(UninstallResult {
        freed_bytes,
        purged_profile: purge_data,
        revealed_app,
        app_bundle_path: app_bundle.map(|p| p.display().to_string()),
    })
}

fn reveal_app_bundle(bundle: Option<&Path>) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(path) = bundle.filter(|p| p.exists()) else {
            return false;
        };
        std::process::Command::new("open")
            .args(["-R"])
            .arg(path)
            .spawn()
            .is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cleanup_removes_owned_cache_and_logs_but_preserves_profile_and_media() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let cache = root.path().join("cache");
        let logs = root.path().join("logs");
        let media = root.path().join("media");
        let session_id = "12345678-1234-1234-1234-1234567890ab";
        fs::create_dir_all(cache.join("view").join(session_id)).unwrap();
        fs::create_dir_all(cache.join("thumbs")).unwrap();
        fs::create_dir_all(cache.join("updates")).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&media).unwrap();

        fs::write(
            cache.join("view").join(session_id).join("seg_00001.ts"),
            vec![1u8; 400],
        )
        .unwrap();
        fs::write(
            cache.join("thumbs").join(format!("{session_id}.jpg")),
            vec![2u8; 300],
        )
        .unwrap();
        fs::write(cache.join("thumbs").join("foreign.jpg"), b"keep").unwrap();
        let dir = cache.join(crate::stream::preview::CACHE_DIR);
        fs::create_dir_all(&dir).unwrap();
        let avatar = dir.join(format!("{}.webp", "a".repeat(64)));
        fs::write(&avatar, vec![1u8; 80]).unwrap();
        fs::write(dir.join("foreign.webp"), b"keep").unwrap();
        fs::write(
            cache.join("updates").join("OmniRec-0.2.0.dmg"),
            vec![3u8; 200],
        )
        .unwrap();
        fs::write(logs.join("omnirec-2026-12-30.log"), vec![4u8; 100]).unwrap();
        fs::write(logs.join("notes.txt"), b"keep").unwrap();
        fs::write(data.join("omnirec.db"), vec![5u8; 500]).unwrap();
        fs::write(data.join("secret.bin"), vec![6u8; 32]).unwrap();
        fs::write(media.join("clip.mp4"), b"recording").unwrap();

        let protected = vec![normalize_compare_path(&media)];
        let (c_bytes, l_bytes, p_bytes) = scan_cleanup_bytes(&data, &cache, &logs, &protected);
        assert_eq!(c_bytes, 980);
        assert_eq!(l_bytes, 100);
        assert_eq!(p_bytes, 532);

        let freed = clean_dirs(&data, &cache, &logs, &protected, false).unwrap();
        assert_eq!(freed, 1080);
        assert!(!avatar.exists());
        assert_eq!(fs::read(dir.join("foreign.webp")).unwrap(), b"keep");
        assert!(!cache.join("view").join(session_id).exists());
        assert!(!cache
            .join("thumbs")
            .join(format!("{session_id}.jpg"))
            .exists());
        assert!(!cache.join("updates").join("OmniRec-0.2.0.dmg").exists());
        assert!(!logs.join("omnirec-2026-12-30.log").exists());
        assert_eq!(
            fs::read(cache.join("thumbs").join("foreign.jpg")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(logs.join("notes.txt")).unwrap(), b"keep");
        assert!(data.join("omnirec.db").is_file());
        assert!(data.join("secret.bin").is_file());
        assert_eq!(fs::read(media.join("clip.mp4")).unwrap(), b"recording");
    }

    #[test]
    fn purge_cleanup_removes_owned_profile_while_keeping_foreign_files_and_media() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let cache = root.path().join("cache");
        let logs = root.path().join("logs");
        let media = root.path().join("media");
        fs::create_dir_all(data.join("pending-merges")).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&media).unwrap();

        fs::write(data.join("omnirec.db"), vec![1u8; 256]).unwrap();
        fs::write(data.join("omnirec.db-wal"), vec![2u8; 64]).unwrap();
        fs::write(data.join("secret.bin"), vec![3u8; 32]).unwrap();
        fs::write(data.join("pending-merges").join("task_1.json"), b"{}").unwrap();
        fs::write(data.join("pending-merges").join("user.txt"), b"keep").unwrap();
        fs::write(data.join("custom-backup.txt"), b"keep").unwrap();
        fs::write(media.join("stream.flv"), b"video").unwrap();

        let protected = vec![normalize_compare_path(&media)];
        let freed = clean_dirs(&data, &cache, &logs, &protected, true).unwrap();
        assert_eq!(freed, 256 + 64 + 32 + 2);
        assert!(!data.join("omnirec.db").exists());
        assert!(!data.join("omnirec.db-wal").exists());
        assert!(!data.join("secret.bin").exists());
        assert!(!data.join("pending-merges").join("task_1.json").exists());
        assert_eq!(
            fs::read(data.join("pending-merges").join("user.txt")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(data.join("custom-backup.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(media.join("stream.flv")).unwrap(), b"video");
    }

    #[test]
    fn protected_media_inside_cache_or_logs_is_never_deleted() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let cache = root.path().join("cache");
        let logs = root.path().join("logs");
        let nested_media = cache.join("thumbs/clip.mp4");
        fs::create_dir_all(nested_media.parent().unwrap()).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::write(&nested_media, b"precious").unwrap();
        let session_id = "12345678-1234-1234-1234-1234567890ab";
        fs::write(
            cache.join("thumbs").join(format!("{session_id}.jpg")),
            b"thumb",
        )
        .unwrap();

        let protected = vec![normalize_compare_path(&nested_media)];
        let freed = clean_dirs(&data, &cache, &logs, &protected, false).unwrap();
        assert_eq!(freed, 0);
        assert_eq!(fs::read(&nested_media).unwrap(), b"precious");
        assert!(cache
            .join("thumbs")
            .join(format!("{session_id}.jpg"))
            .is_file());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_log_or_profile_file_is_never_deleted() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let cache = root.path().join("cache");
        let logs = root.path().join("logs");
        let outside = root.path().join("outside.txt");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::write(&outside, b"untouched").unwrap();

        let link = logs.join("omnirec-2026-12-30.log");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let freed = clean_dirs(&data, &cache, &logs, &[], false).unwrap();
        assert_eq!(freed, 0);
        assert!(link.symlink_metadata().is_ok());
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
    }
}
