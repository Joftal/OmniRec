//! 运行期路径解析。
//!
//! - Windows 正式版（release）采用「安装目录优先，不可写或网络盘时回落」：
//!   可写时将 `data/`、`cache/`、`logs/`、`webview/`、`Recording/` 统一放在程序安装目录下；
//!   不可写（如 `Program Files`）或位于 UNC 网络路径时自动回落到系统 `%APPDATA%` / `%LOCALAPPDATA%` / `%USERPROFILE%\Videos\omnirec`。
//! - macOS 保持系统标准目录（`~/Library/...`），默认录像目录固定为 `~/Movies/omnirec`（不再落入 `/Applications/Recording`）。
//! - `OMNIREC_DATA_DIR`、`OMNIREC_CACHE_DIR`、`OMNIREC_LOG_DIR`、`OMNIREC_MEDIA_DIR`、`OMNIREC_WEBVIEW_DIR`
//!   环境变量始终优先，便于自动化测试与高级用户自定义。

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "windows")]
use std::sync::OnceLock;

use tauri::{AppHandle, Manager};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    #[allow(dead_code)]
    pub log_dir: PathBuf,
    /// 仅 Windows 安装目录优先模式启用，用于将 WebView2 数据目录放到 `<install_dir>\webview`。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub webview_data_dir: Option<PathBuf>,
    /// 本次是否命中 Windows 安装目录优先模式。
    pub portable_install_dir: bool,
}

/// 进程内只探测一次：仅 Windows 非 debug 构建启用「安装目录优先」。
pub fn portable_root() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if cfg!(debug_assertions) {
            return None;
        }
        static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
        ROOT.get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let dir = strip_windows_verbatim(exe.parent()?);
            if is_remote_volume(&dir) {
                return None;
            }
            if ensure_writable(&dir) {
                Some(dir)
            } else {
                None
            }
        })
        .clone()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// 根据当前平台解析运行期路径。
pub fn resolve(app: &AppHandle) -> Result<AppPaths, String> {
    let system_data = app.path().app_data_dir().map_err(|err| err.to_string())?;
    let system_cache = app.path().app_cache_dir().map_err(|err| err.to_string())?;

    let env_data = env_path("OMNIREC_DATA_DIR");
    let env_cache = env_path("OMNIREC_CACHE_DIR");
    let env_webview = env_path("OMNIREC_WEBVIEW_DIR");
    let log_dir = crate::logging::default_dir();

    if let Some(root) = portable_root() {
        return Ok(AppPaths {
            data_dir: match env_data {
                Some(dir) => dir,
                None => select_profile(&root.join("data"), &system_data)?,
            },
            cache_dir: env_cache.unwrap_or_else(|| root.join("cache")),
            log_dir,
            webview_data_dir: Some(env_webview.unwrap_or_else(|| root.join("webview"))),
            portable_install_dir: true,
        });
    }

    Ok(AppPaths {
        data_dir: env_data.unwrap_or(system_data),
        cache_dir: env_cache.unwrap_or(system_cache),
        log_dir,
        webview_data_dir: env_webview,
        portable_install_dir: false,
    })
}

// An existing portable profile travels with the executable. Otherwise an upgrade
// continues using the system profile and its matching encryption key.
fn profile_has_user_data(file: &Path) -> Option<bool> {
    use rusqlite::{Connection, OpenFlags};
    let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut recognized = false;
    for table in [
        "room",
        "credential",
        "record_session",
        "task_history",
        "douyin_follow",
        "app_setting",
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |r| r.get(0),
            )
            .ok()?;
        if !exists {
            continue;
        }
        recognized = true;
        let filter = if table == "app_setting" {
            " WHERE key NOT IN ('ui.window_state','db.task_event_fts_v1','install.portable_root','install.system_profile_owner')"
        } else {
            ""
        };
        let populated: bool = db
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table}{filter})"),
                [],
                |r| r.get(0),
            )
            .ok()?;
        if populated {
            return Some(true);
        }
    }
    recognized.then_some(false)
}

fn select_profile(local: &Path, system: &Path) -> Result<PathBuf, String> {
    for dir in [local, system] {
        if dir.is_file() {
            continue;
        }
        let db = dir.join("omnirec.db");
        if db
            .try_exists()
            .map_err(|e| format!("{}: {e}", db.display()))?
        {
            if dir == local
                && system.join("omnirec.db").is_file()
                && profile_has_user_data(&db) == Some(false)
                && profile_has_user_data(&system.join("omnirec.db")) == Some(true)
            {
                // An older release may already have bootstrapped an unused empty
                // portable profile over a populated legacy one. Keep both files.
                return Ok(system.to_owned());
            }
            return Ok(dir.to_owned());
        }
    }
    Ok(if ensure_writable(local) {
        local
    } else {
        system
    }
    .to_owned())
}

#[cfg(windows)]
fn is_remote_volume(dir: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    if is_unc_path(dir) {
        return true;
    }
    let Some(root) = dir.ancestors().last() else {
        return true;
    };
    let wide: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // DRIVE_UNKNOWN, DRIVE_NO_ROOT_DIR and DRIVE_REMOTE cannot host a portable WAL.
    matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, 0 | 1 | 4)
}

#[cfg(any(windows, test))]
pub(crate) fn relocated(path: &Path, old_root: &Path, root: &Path) -> Option<PathBuf> {
    let path = strip_windows_verbatim(path);
    let mut parts = path.components();
    for expected in strip_windows_verbatim(old_root).components() {
        let actual = parts.next()?;
        if !actual
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str())
        {
            return None;
        }
    }
    let tail = parts.as_path();
    tail.components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
        .then(|| root.join(tail))
}

pub(crate) fn path_key(path: &Path) -> PathBuf {
    let path = strip_windows_verbatim(path);
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path
    }
}

pub(crate) fn overlap(a: &Path, b: &Path) -> bool {
    // A new media directory can sit below a short-name alias or a symlink.
    // Resolve the existing prefix before comparing even when its leaf is missing.
    let key = |path: &Path| {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        for ancestor in absolute.ancestors() {
            if let Ok(mut resolved) = ancestor.canonicalize() {
                for part in absolute.strip_prefix(ancestor).unwrap().components() {
                    match part {
                        std::path::Component::Normal(name) => resolved.push(name),
                        std::path::Component::ParentDir => {
                            resolved.pop();
                        }
                        _ => {}
                    }
                }
                return path_key(&resolved);
            }
        }
        path_key(&absolute)
    };
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

fn env_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(std::path::absolute(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed)))
}

/// 判断是否是 UNC 网络共享路径（SQLite WAL 在 SMB/UNC 上容易损坏）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let upper = raw.to_ascii_uppercase();
    if upper.starts_with(r"\\?\UNC\") || upper.starts_with(r"\\.\UNC\") {
        return true;
    }
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return false;
    }
    raw.starts_with(r"\\") || raw.starts_with("//")
}

/// 去掉 Windows `\\?\C:\...` 逐字前缀，避免 UI 显示和 WebView2 COM 异常。
pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':'
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteProbe {
    Writable,
    StorageFull,
    Unavailable,
}

#[cfg(any(windows, test))]
fn windows_storage_full_code(code: i32) -> bool {
    // ERROR_DISK_FULL (112) and ERROR_HANDLE_DISK_FULL (39) both mean ENOSPC.
    matches!(code, 39 | 112)
}

fn is_storage_full(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ENOSPC) {
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error().is_some_and(windows_storage_full_code) {
        return true;
    }
    false
}

/// 真实写探针：创建并删除唯一 0 字节文件，既不被 Windows 目录只读属性（`FILE_ATTRIBUTE_READONLY`）
/// 误伤，也能识别真正的 NTFS ACL / Unix 权限拒绝与外接盘掉盘。
pub(crate) fn probe_writable(dir: &Path) -> WriteProbe {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    if let Err(err) = fs::create_dir_all(dir) {
        return if is_storage_full(&err) {
            WriteProbe::StorageFull
        } else {
            WriteProbe::Unavailable
        };
    }
    if !dir.is_dir() {
        return WriteProbe::Unavailable;
    }
    // 唯一文件名 + create_new：不能截断用户目录里恰好同名的文件，
    // 也不能跟随已存在的符号链接。
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe = dir.join(format!(
        ".omnirec-write-test-{}-{seq}-{stamp}",
        std::process::id()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            WriteProbe::Writable
        }
        Err(err) if is_storage_full(&err) => WriteProbe::StorageFull,
        Err(_) => WriteProbe::Unavailable,
    }
}

/// 目录能建出来、也能真的写进去一个文件。
pub(crate) fn ensure_writable(dir: &Path) -> bool {
    matches!(probe_writable(dir), WriteProbe::Writable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_probe_never_touches_an_existing_fixed_name() {
        let dir = std::env::temp_dir().join(format!("omnirec-probe-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(".omnirec-write-test");
        fs::write(&legacy, b"do not touch").unwrap();

        assert!(ensure_writable(&dir));
        assert_eq!(fs::read(&legacy).unwrap(), b"do not touch");
        let leaked: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy() != ".omnirec-write-test")
            .collect();
        assert!(leaked.is_empty(), "探测文件必须删除");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn windows_storage_full_error_codes_cover_disk_and_handle_codes() {
        assert!(windows_storage_full_code(112));
        assert!(windows_storage_full_code(39));
        assert!(!windows_storage_full_code(0));
        assert!(!windows_storage_full_code(5));
    }

    #[test]
    fn unc_path_detection_handles_shares_and_local_verbatim_paths() {
        assert!(is_unc_path(Path::new(r"\\nas\share\OmniRec")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\nas\share\OmniRec")));
        assert!(is_unc_path(Path::new("//nas/share/OmniRec")));
        assert!(!is_unc_path(Path::new(r"D:\Apps\OmniRec")));
        assert!(!is_unc_path(Path::new(r"\\?\D:\Apps\OmniRec")));
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\D:\Apps\OmniRec")),
            PathBuf::from(r"D:\Apps\OmniRec")
        );
    }
    #[test]
    fn existing_profiles_and_unusable_portable_directory() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("data");
        let system = dir.path().join("roaming");
        std::fs::write(&local, b"not a directory").unwrap();
        assert_eq!(select_profile(&local, &system).unwrap(), system);
        std::fs::remove_file(&local).unwrap();
        std::fs::create_dir(&system).unwrap();
        std::fs::write(system.join("omnirec.db"), b"existing").unwrap();
        assert_eq!(select_profile(&local, &system).unwrap(), system);
        assert!(!local.exists());
        std::fs::create_dir(&local).unwrap();
        std::fs::write(local.join("omnirec.db"), b"portable").unwrap();
        assert_eq!(select_profile(&local, &system).unwrap(), local);
    }
    #[test]
    fn upgrade_recovers_an_already_bootstrapped_empty_profile() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("data");
        let system = root.path().join("system");
        for dir in [&local, &system] {
            std::fs::create_dir(dir).unwrap();
            drop(crate::db::Db::open(&dir.join("omnirec.db")).unwrap());
        }
        let db = crate::db::Db::open(&system.join("omnirec.db")).unwrap();
        db.set_setting("ui.language", "en-US").unwrap();
        db.exec_batch_for_test("DROP TABLE douyin_follow; DROP TABLE task_history")
            .unwrap();
        assert_eq!(select_profile(&local, &system).unwrap(), system);
        crate::db::Db::open(&local.join("omnirec.db"))
            .unwrap()
            .set_setting("ui.theme", "dark")
            .unwrap();
        assert_eq!(select_profile(&local, &system).unwrap(), local);
    }

    #[test]
    fn portable_bootstrap_keys_do_not_shadow_populated_system_profile() {
        let root = tempfile::tempdir().unwrap();
        let install_root = root.path().join("portable");
        let local = install_root.join("data");
        let system = root.path().join("system");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&system).unwrap();

        let local_db = crate::db::Db::open(&local.join("omnirec.db")).unwrap();
        local_db.relocate_portable_library(&install_root).unwrap();
        local_db
            .set_setting("install.system_profile_owner", "")
            .unwrap();
        drop(local_db);

        let system_db = crate::db::Db::open(&system.join("omnirec.db")).unwrap();
        system_db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,created_at,updated_at) \
                 VALUES ('r1','bilibili','1','','','legacy',0,0)",
            )
            .unwrap();
        drop(system_db);

        assert_eq!(
            profile_has_user_data(&local.join("omnirec.db")),
            Some(false)
        );
        assert_eq!(select_profile(&local, &system).unwrap(), system);
    }
}
