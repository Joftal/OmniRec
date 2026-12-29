//! 运行期路径解析。
//!
//! - Windows 与 macOS 统一使用平台标准用户目录：
//!   - Windows：`%APPDATA%\com.omnirec.desktop`（数据与密钥）、`%LOCALAPPDATA%\com.omnirec.desktop`（缓存、日志与 WebView2）、`%USERPROFILE%\Videos\omnirec`（默认录像目录）。
//!   - macOS：`~/Library/Application Support/com.omnirec.desktop`、`~/Library/Caches/com.omnirec.desktop`、`~/Library/Logs/com.omnirec.desktop`、`~/Movies/omnirec`。
//! - `OMNIREC_DATA_DIR`、`OMNIREC_CACHE_DIR`、`OMNIREC_LOG_DIR`、`OMNIREC_MEDIA_DIR`、`OMNIREC_WEBVIEW_DIR`
//!   环境变量始终优先，便于自动化测试与高级用户自定义。

use std::fs;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    #[allow(dead_code)]
    pub log_dir: PathBuf,
    /// 通过 `OMNIREC_WEBVIEW_DIR` 显式指定的 Windows WebView2 数据目录。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub webview_data_dir: Option<PathBuf>,
}

/// 根据当前平台解析运行期路径。
pub fn resolve(app: &AppHandle) -> Result<AppPaths, String> {
    let system_data = app.path().app_data_dir().map_err(|err| err.to_string())?;
    let system_cache = app.path().app_cache_dir().map_err(|err| err.to_string())?;

    let env_data = env_path("OMNIREC_DATA_DIR");
    let env_cache = env_path("OMNIREC_CACHE_DIR");
    let env_webview = env_path("OMNIREC_WEBVIEW_DIR");
    let log_dir = crate::logging::default_dir();

    Ok(AppPaths {
        data_dir: env_data.unwrap_or(system_data),
        cache_dir: env_cache.unwrap_or(system_cache),
        log_dir,
        webview_data_dir: env_webview,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_probe_never_touches_an_existing_fixed_name() {
        let dir = std::env::temp_dir().join(format!("omnirec-probe-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(".omnirec-write-test");
        fs::write(&legacy, b"do not touch").unwrap();

        assert_eq!(probe_writable(&dir), WriteProbe::Writable);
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
    fn strip_windows_verbatim_removes_local_drive_prefix() {
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\D:\Apps\OmniRec")),
            PathBuf::from(r"D:\Apps\OmniRec")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"D:\Apps\OmniRec")),
            PathBuf::from(r"D:\Apps\OmniRec")
        );
    }
}
