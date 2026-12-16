//! Only clean a recognized profile and product runtime paths. A missing or unreadable
//! profile is never evidence that a different profile should be deleted.
use rusqlite::{Connection, OpenFlags};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

const WEBVIEW_MARKER: &str = ".omnirec-webview";
const WEBVIEW_MARKER_CONTENT: &[u8] = b"OmniRec WebView2 v1";
const WEBVIEW_REMOVE_ATTEMPTS: usize = 75;
const WEBVIEW_REMOVE_DELAY: Duration = Duration::from_millis(200);
/// Bounded retry window for the installer's per-process WebView2 temp folder at exit.
#[cfg_attr(not(windows), allow(dead_code))]
pub const INSTALLER_TEMP_REMOVE_ATTEMPTS: usize = 15;
#[cfg_attr(not(windows), allow(dead_code))]
pub const INSTALLER_TEMP_REMOVE_DELAY: Duration = Duration::from_millis(100);

/// Remove the installer's `%TEMP%\omnirec-installer-wv2-*` folder, retrying briefly
/// while WebView2 child processes release their file handles. Immediate success and
/// `NotFound` both return `Ok(())` without sleeping.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn remove_installer_temp_dir(path: &Path) -> io::Result<()> {
    remove_installer_temp_dir_with(
        path,
        INSTALLER_TEMP_REMOVE_ATTEMPTS,
        INSTALLER_TEMP_REMOVE_DELAY,
        |path| fs::remove_dir_all(path),
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
fn remove_installer_temp_dir_with(
    path: &Path,
    max_attempts: usize,
    delay: Duration,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut last = None;
    for attempt in 0..max_attempts {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < max_attempts && !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("删除安装器临时目录失败")))
}

fn regular(path: &Path, directory: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if m.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        if directory {
            m.is_dir()
        } else {
            m.is_file()
        }
    })
}

fn owned_webview(dir: &Path) -> bool {
    let marker = dir.join(WEBVIEW_MARKER);
    regular(&marker, false) && fs::read(marker).is_ok_and(|value| value == WEBVIEW_MARKER_CONTENT)
}

fn remove_webview_profile(path: &Path) -> io::Result<()> {
    // WebView2 children can briefly keep profile files open after the app exits.
    // Retry up to 15 seconds within the uninstall request, then fail loudly if still locked.
    remove_webview_profile_with_retries(path, WEBVIEW_REMOVE_ATTEMPTS, WEBVIEW_REMOVE_DELAY)
}

fn remove_webview_profile_with_retries(
    path: &Path,
    max_attempts: usize,
    delay: Duration,
) -> io::Result<()> {
    remove_webview_profile_with(path, max_attempts, delay, |path| fs::remove_dir_all(path))
}

fn remove_webview_profile_with(
    path: &Path,
    max_attempts: usize,
    delay: Duration,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut last = None;
    for attempt in 0..max_attempts {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < max_attempts && !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("删除 WebView2 缓存失败")))
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// 规范化比较路径：对不存在的尾段先解析最深已存在祖先，统一剥离 Windows `\\?\` 前缀、
/// 统一分隔符并在 Windows 下忽略大小写，避免不存在的受保护路径漏判。
fn normalize_compare_path(path: &Path) -> PathBuf {
    let stripped = strip_windows_verbatim(path);
    let resolved = match stripped.canonicalize() {
        Ok(canon) => canon,
        Err(_) => {
            let mut base = stripped.clone();
            for ancestor in stripped.ancestors() {
                if let Ok(mut canon) = ancestor.canonicalize() {
                    if let Ok(tail) = stripped.strip_prefix(ancestor) {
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
    let clean = strip_windows_verbatim(&resolved);
    if cfg!(windows) {
        PathBuf::from(
            clean
                .to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase(),
        )
    } else {
        clean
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

pub fn product_db(dir: &Path) -> Option<Connection> {
    let file = dir.join("omnirec.db");
    if !regular(dir, true) || !regular(&file, false) {
        return None;
    }
    let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    db.prepare("SELECT r.room_key,s.file_path,c.platform,a.value FROM room r,record_session s,credential c,app_setting a LIMIT 0").ok()?;
    Some(db)
}

fn protected_paths(db: &Connection) -> rusqlite::Result<Option<Vec<PathBuf>>> {
    let mut query = "SELECT value FROM app_setting WHERE key='media.root'".to_owned();
    // Older databases can be uninstalled before the upgraded app has run its migration.
    for (table, column) in [
        ("record_session", "file_path"),
        ("record_session", "source_path"),
        ("record_session", "danmaku_path"),
        ("record_session", "split_manifest"),
        ("record_session", "burn_path"),
        ("recording_recovery_copy", "path"),
        ("media_file", "path"),
        ("media_root_history", "path"),
    ] {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |r| r.get(0),
        )?;
        if exists {
            query.push_str(&format!(" UNION SELECT {column} FROM {table}"));
        }
    }
    let mut stmt = db.prepare(&query)?;
    let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
    let mut paths = Vec::new();
    for row in rows {
        if let Some(value) = row?.filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Ok(None);
            }
            paths.push(normalize_compare_path(&path));
        }
    }
    Ok(Some(paths))
}

fn remove_empty(dir: &Path) -> io::Result<()> {
    if regular(dir, true) && fs::read_dir(dir)?.next().is_none() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

fn clean_runtime(root: &Path, protected: Option<&[PathBuf]>) -> io::Result<()> {
    for (parent, children) in [
        ("cache", &["play", "thumbs", "view"][..]),
        ("webview", &["EBWebView"][..]),
        ("logs", &[][..]),
    ] {
        let dir = root.join(parent);
        if !regular(&dir, true) {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(protected) = protected else {
                continue;
            };
            if !regular(&path, true) && !regular(&path, false) {
                continue;
            }
            let actual = normalize_compare_path(&path);
            if is_protected(&actual, protected) {
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if children.contains(&name.as_ref()) && regular(&path, true) {
                match name.as_ref() {
                    "view" | "play" => crate::session_cache::clean(&path)?,
                    "thumbs" => {
                        for file in fs::read_dir(&path)? {
                            let file = file?.path();
                            let owned = file.extension().is_some_and(|ext| ext == "jpg")
                                && file
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .is_some_and(crate::session_cache::session_id);
                            if owned && regular(&file, false) {
                                fs::remove_file(file)?;
                            }
                        }
                    }
                    "EBWebView" => {
                        // The marker is written before WebView2 creates the profile. Once
                        // present, EBWebView is this app's disposable runtime cache; WebView2
                        // adds opaque files across runtime versions, so content sniffing is
                        // not a stable ownership test. Registered media was skipped above.
                        if owned_webview(&dir) {
                            remove_webview_profile(&path)?;
                        }
                    }
                    _ => {}
                }
                remove_empty(&path)?;
            } else if parent == "logs" && regular(&path, false) && is_app_log(&name) {
                fs::remove_file(&path)?;
            }
        }
        if parent == "webview" && !dir.join("EBWebView").exists() && owned_webview(&dir) {
            fs::remove_file(dir.join(WEBVIEW_MARKER))?;
        }
        remove_empty(&dir)?;
    }
    Ok(())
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

fn purge_profile(dir: &Path, protected: &[PathBuf]) -> io::Result<()> {
    // Stage the matching database, journals and key on the same volume. A locked
    // file must leave the readable database and its original key together.
    let mut files = Vec::new();
    for name in [
        "instance.lock",
        "secret.bin",
        "secret.bin.bak",
        "omnirec.db-wal",
        "omnirec.db-shm",
        "omnirec.db-journal",
        "omnirec.db",
    ] {
        let src = dir.join(name);
        if !regular(&src, false) {
            continue;
        }
        let actual = normalize_compare_path(&src);
        if is_protected(&actual, protected) {
            return Ok(());
        }
        files.push(name);
    }
    let backup = tempfile::tempdir_in(dir)?;
    let mut staged = Vec::new();
    for name in files {
        let src = dir.join(name);
        if let Err(err) = fs::rename(&src, backup.path().join(name)) {
            let backup = backup.keep();
            for previous in staged {
                fs::rename(backup.join(previous), dir.join(previous)).map_err(|restore| {
                    io::Error::other(format!("{err}; {restore}; {}", backup.display()))
                })?;
            }
            fs::remove_dir(backup)?;
            return Err(err);
        }
        staged.push(name);
    }
    backup.close()?;
    // 勾选 --purge-data 清除数据库后，同步按白名单清理 pending-merges/ 内的合并锁与断点凭据
    // （仅限 *.lock / *.json 且避开受保护路径），保留任何外部/用户文件。
    let pending = dir.join("pending-merges");
    if regular(&pending, true) && !is_protected(&pending, protected) {
        for entry in fs::read_dir(&pending)? {
            let path = entry?.path();
            if !regular(&path, false) || is_protected(&path, protected) {
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if is_merge_artifact(&name) {
                fs::remove_file(&path)?;
            }
        }
        remove_empty(&pending)?;
    }
    remove_empty(dir)
}

pub fn clean(root: &Path, purge: bool) -> Result<(), String> {
    let fallback = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("com.omnirec.desktop"));
    let override_dir = std::env::var_os("OMNIREC_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let media_override = std::env::var_os("OMNIREC_MEDIA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    clean_with_env(
        root,
        purge,
        fallback.as_deref(),
        override_dir.as_deref(),
        media_override.as_deref(),
    )
}

fn clean_with_env(
    root: &Path,
    purge: bool,
    fallback: Option<&Path>,
    override_dir: Option<&Path>,
    media_override: Option<&Path>,
) -> Result<(), String> {
    let data = root.join("data");
    let class = crate::install_receipt::read(root).and_then(|(_, class)| class);
    // 1) 解耦「只读核对受保护录像路径」与「是否允许 --purge-data 删除该档案」：
    //    即使系统档案属于旧版 %APPDATA%、多安装共享或 OMNIREC_DATA_DIR，仍应只读查询录像路径
    //    并正常清理本安装目录下的 cache/logs/webview。
    let local_db =
        if override_dir.is_none() && !matches!(class.as_deref(), Some("system" | "external")) {
            product_db(&data)
        } else {
            None
        };
    let inspect_db = if let Some(dir) = override_dir {
        product_db(dir)
    } else if local_db.is_some() {
        local_db
    } else if !matches!(class.as_deref(), Some("external" | "local")) {
        fallback.and_then(product_db)
    } else {
        None
    };
    // 2) 仅在明确归属本安装时允许 --purge-data 清理用户数据档案。
    let purge_profile_dir: Option<PathBuf> = if override_dir.is_some() {
        None
    } else if !matches!(class.as_deref(), Some("system" | "external"))
        && product_db(&data).is_some()
    {
        Some(data.clone())
    } else if !matches!(class.as_deref(), Some("external" | "local")) {
        fallback.and_then(|dir| {
            let db = product_db(dir)?;
            let owned = db
                .query_row(
                    "SELECT value FROM app_setting WHERE key='install.system_profile_owner'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .is_ok_and(|p| crate::install::same_location(root, Path::new(&p)));
            owned.then(|| dir.to_path_buf())
        })
    } else {
        None
    };

    let mut protected = inspect_db
        .as_ref()
        .map(protected_paths)
        .transpose()
        .map_err(|e| format!("无法核对录像位置：{e}"))?
        .flatten();
    if let (Some(list), Some(media)) = (&mut protected, media_override) {
        list.push(normalize_compare_path(media));
    }
    drop(inspect_db);
    clean_runtime(root, protected.as_deref()).map_err(|e| format!("清理运行文件失败：{e}"))?;
    if purge {
        if let (Some(dir), Some(paths)) = (purge_profile_dir.as_deref(), protected.as_deref()) {
            purge_profile(dir, paths).map_err(|e| format!("清理账号设置失败：{e}"))?;
        }
    }
    Ok(())
}

pub fn finish(root: &Path) -> Result<(), String> {
    let data = root.join("data");
    // Keep an ownership receipt when user data or recordings survive uninstall.
    if !data.exists()
        && ["Recording", "cache", "webview", "logs"]
            .iter()
            .all(|name| !root.join(name).exists())
        && crate::install::install_hash(root).is_some()
    {
        fs::remove_file(root.join(crate::install::MARKER)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_preserves_foreign_files_and_registered_media_under_runtime_paths() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("data");
        fs::create_dir(&dir).unwrap();
        let historic = root.path().join("webview/EBWebView/old/clip.mp4");
        let library = root.path().join("cache/view/library");
        fs::create_dir_all(&library).unwrap();
        fs::create_dir_all(historic.parent().unwrap()).unwrap();
        fs::write(&historic, b"old video").unwrap();
        fs::write(library.join("new.mp4"), b"new video").unwrap();
        let db = Connection::open(dir.join("omnirec.db")).unwrap();
        db.execute_batch("CREATE TABLE app_setting(key TEXT,value TEXT);CREATE TABLE room(room_key TEXT);
            CREATE TABLE record_session(file_path TEXT,source_path TEXT,danmaku_path TEXT,split_manifest TEXT);
            CREATE TABLE credential(platform TEXT); CREATE TABLE media_file(path TEXT);").unwrap();
        db.execute(
            "INSERT INTO app_setting VALUES('media.root',?1)",
            [library.to_string_lossy()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO media_file VALUES(?1)",
            [historic.to_string_lossy()],
        )
        .unwrap();
        drop(db);
        let paths = protected_paths(&product_db(&dir).unwrap())
            .unwrap()
            .unwrap();
        fs::write(
            root.path().join("webview").join(WEBVIEW_MARKER),
            WEBVIEW_MARKER_CONTENT,
        )
        .unwrap();
        fs::write(dir.join("secret.bin"), b"key").unwrap();
        fs::write(dir.join("project.txt"), b"user").unwrap();
        clean_runtime(root.path(), Some(&paths)).unwrap();
        purge_profile(&dir, &paths).unwrap();
        assert_eq!(fs::read(&historic).unwrap(), b"old video");
        assert_eq!(fs::read(library.join("new.mp4")).unwrap(), b"new video");
        assert_eq!(fs::read(dir.join("project.txt")).unwrap(), b"user");
        assert!(!dir.join("secret.bin").exists());
        assert!(!dir.join("omnirec.db").exists());
    }

    #[test]
    fn burn_and_recovery_copies_are_protected_across_schema_versions() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE app_setting(key,value); CREATE TABLE record_session(file_path TEXT)",
        )
        .unwrap();
        assert!(protected_paths(&db).unwrap().unwrap().is_empty());
        db.execute_batch("ALTER TABLE record_session ADD COLUMN burn_path TEXT; CREATE TABLE recording_recovery_copy(path TEXT)").unwrap();
        let a = root.path().join("burn.mp4");
        let b = root.path().join("recovery.flv");
        db.execute(
            "INSERT INTO record_session(burn_path) VALUES(?1)",
            [a.to_str()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO recording_recovery_copy VALUES(?1)",
            [b.to_str()],
        )
        .unwrap();
        let protected = protected_paths(&db).unwrap().unwrap();
        assert!(is_protected(&a, &protected) && is_protected(&b, &protected));
    }

    #[test]
    fn dangling_runtime_entry_is_preserved() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        fs::create_dir(&logs).unwrap();
        let link = logs.join("unknown");
        #[cfg(unix)]
        std::os::unix::fs::symlink("gone", &link).unwrap();
        #[cfg(windows)]
        {
            let target = root.path().join("gone");
            fs::create_dir(&target).unwrap();
            let result = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(result.status.success());
            fs::remove_dir(target).unwrap();
        }
        clean_runtime(root.path(), Some(&[])).unwrap();
        assert!(link.symlink_metadata().is_ok());
    }

    #[test]
    fn clean_runtime_removes_owned_profile_with_arbitrary_files() {
        let root = tempfile::tempdir().unwrap();
        let webview = root.path().join("webview");
        let profile = webview.join("EBWebView");
        fs::create_dir_all(profile.join("Default/SomeFutureComponent")).unwrap();
        fs::write(profile.join("Local State"), b"{}").unwrap();
        fs::write(profile.join("Default/SomeFutureComponent/blob"), b"browser").unwrap();
        fs::write(
            profile.join("Default/notes.txt"),
            b"not a whitelisted browser file",
        )
        .unwrap();
        fs::write(webview.join(WEBVIEW_MARKER), WEBVIEW_MARKER_CONTENT).unwrap();
        clean_runtime(root.path(), Some(&[])).unwrap();
        assert!(!webview.exists());
    }

    #[test]
    fn relative_legacy_path_preserves_unverified_runtime_and_profile() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("data");
        fs::create_dir(&dir).unwrap();
        let file = dir.join("omnirec.db");
        let db = Connection::open(&file).unwrap();
        db.execute_batch("CREATE TABLE app_setting(key TEXT,value TEXT); CREATE TABLE room(room_key TEXT); CREATE TABLE credential(platform TEXT); CREATE TABLE record_session(file_path TEXT); INSERT INTO record_session VALUES('old/clip.mp4')").unwrap();
        drop(db);
        let logs = root.path().join("logs");
        fs::create_dir(&logs).unwrap();
        let log = logs.join("omnirec-2026-12-06.log");
        fs::write(&log, b"keep").unwrap();
        clean(root.path(), true).unwrap();
        assert!(file.is_file() && log.is_file());
    }

    #[test]
    fn clean_runtime_keeps_profile_without_creation_marker() {
        let root = tempfile::tempdir().unwrap();
        let webview = root.path().join("webview");
        let profile = webview.join("EBWebView");
        fs::create_dir_all(profile.join("Default")).unwrap();
        fs::write(profile.join("Default/notes.txt"), b"unowned").unwrap();
        clean_runtime(root.path(), Some(&[])).unwrap();
        assert!(profile.join("Default/notes.txt").exists());
        assert!(!webview.join(WEBVIEW_MARKER).exists());
    }

    #[test]
    fn clean_runtime_keeps_profile_with_foreign_marker() {
        let root = tempfile::tempdir().unwrap();
        let webview = root.path().join("webview");
        let profile = webview.join("EBWebView");
        fs::create_dir_all(profile.join("Default")).unwrap();
        fs::write(profile.join("Default/notes.txt"), b"unowned").unwrap();
        fs::write(webview.join(WEBVIEW_MARKER), b"another app").unwrap();
        clean_runtime(root.path(), Some(&[])).unwrap();
        assert!(profile.join("Default/notes.txt").exists());
    }

    #[test]
    fn legacy_system_profile_cleans_runtime_without_purging_system_data() {
        let root = tempfile::tempdir().unwrap();
        let install_dir = root.path().join("install");
        let system_dir = root.path().join("appdata-legacy");
        let media_dir = root.path().join("recordings");
        fs::create_dir_all(install_dir.join("cache/thumbs")).unwrap();
        fs::create_dir_all(install_dir.join("logs")).unwrap();
        fs::create_dir_all(install_dir.join("webview/EBWebView/Default")).unwrap();
        fs::create_dir_all(&system_dir).unwrap();
        fs::create_dir_all(&media_dir).unwrap();

        fs::write(
            install_dir.join(crate::install::MARKER),
            crate::install_receipt::content(&"a".repeat(64), Some("system")),
        )
        .unwrap();
        fs::write(
            install_dir.join("webview").join(WEBVIEW_MARKER),
            WEBVIEW_MARKER_CONTENT,
        )
        .unwrap();
        fs::write(install_dir.join("webview/EBWebView/Default/Cache"), b"wv2").unwrap();
        fs::write(install_dir.join("logs/omnirec-2026-12-07.log"), b"log").unwrap();
        fs::write(
            install_dir.join("cache/thumbs/12345678-1234-1234-1234-1234567890ab.jpg"),
            b"jpg",
        )
        .unwrap();

        // 老版 %APPDATA% 数据库无 install.system_profile_owner
        let db = Connection::open(system_dir.join("omnirec.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE app_setting(key TEXT,value TEXT);
             CREATE TABLE room(room_key TEXT);
             CREATE TABLE record_session(file_path TEXT);
             CREATE TABLE credential(platform TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO app_setting VALUES('media.root',?1)",
            [media_dir.to_string_lossy()],
        )
        .unwrap();
        drop(db);

        clean_with_env(&install_dir, true, Some(&system_dir), None, None).unwrap();
        assert!(!install_dir.join("cache").exists(), "cache 必须被清理");
        assert!(!install_dir.join("logs").exists(), "logs 必须被清理");
        assert!(!install_dir.join("webview").exists(), "webview 必须被清理");
        assert!(
            system_dir.join("omnirec.db").is_file(),
            "无归属标记的旧系统档案绝不能被 --purge-data 误删"
        );
    }

    #[test]
    fn nonexistent_protected_path_still_protects_runtime_parent() {
        let root = tempfile::tempdir().unwrap();
        let webview = root.path().join("webview");
        let profile = webview.join("EBWebView");
        fs::create_dir_all(&profile).unwrap();
        fs::write(webview.join(WEBVIEW_MARKER), WEBVIEW_MARKER_CONTENT).unwrap();
        fs::write(profile.join("State"), b"keep").unwrap();

        // 尚未创建/已删除的受保护子路径（位于 EBWebView 内）仍须保护 EBWebView 不被整删。
        let missing_clip = profile.join("archived/clip.mp4");
        let protected = vec![normalize_compare_path(&missing_clip)];
        clean_runtime(root.path(), Some(&protected)).unwrap();
        assert!(profile.join("State").exists());
    }

    #[test]
    fn installer_temp_cleanup_retries_transient_locks_until_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("omnirec-installer-wv2-1234");
        fs::create_dir_all(dir.join("EBWebView")).unwrap();
        fs::write(dir.join("EBWebView/Local State"), b"locked").unwrap();
        let mut calls = 0;
        remove_installer_temp_dir_with(
            &dir,
            INSTALLER_TEMP_REMOVE_ATTEMPTS,
            Duration::from_millis(1),
            |path| {
                calls += 1;
                if calls < 4 {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "still locked by WebView2",
                    ))
                } else {
                    fs::remove_dir_all(path)
                }
            },
        )
        .unwrap();
        assert_eq!(calls, 4);
        assert!(!dir.exists());
    }

    #[test]
    fn installer_temp_cleanup_bounds_retries_and_treats_missing_as_success() {
        let window_ms =
            INSTALLER_TEMP_REMOVE_ATTEMPTS as u128 * INSTALLER_TEMP_REMOVE_DELAY.as_millis();
        assert_eq!(INSTALLER_TEMP_REMOVE_ATTEMPTS, 15);
        assert!(window_ms >= 1_500, "retry window was {window_ms}ms");

        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        remove_installer_temp_dir(&missing).unwrap();

        let dir = root.path().join("locked");
        fs::create_dir(&dir).unwrap();
        let mut calls = 0;
        let err = remove_installer_temp_dir_with(&dir, 5, Duration::from_millis(1), |_| {
            calls += 1;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "still locked",
            ))
        })
        .unwrap_err();
        assert_eq!(calls, 5);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn webview_cleanup_retry_window_is_at_least_fifteen_seconds() {
        let window_ms = WEBVIEW_REMOVE_ATTEMPTS as u128 * WEBVIEW_REMOVE_DELAY.as_millis();
        assert!(window_ms >= 15_000, "retry window was {window_ms}ms");
    }

    #[test]
    fn webview_cleanup_retries_transient_failures_until_removed() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("EBWebView");
        fs::create_dir_all(profile.join("Default")).unwrap();
        fs::write(profile.join("Default/State"), b"locked").unwrap();
        let mut calls = 0;
        remove_webview_profile_with(&profile, 5, Duration::from_millis(1), |path| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "still locked",
                ))
            } else {
                fs::remove_dir_all(path)
            }
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(!profile.exists());
    }

    #[test]
    fn webview_cleanup_fails_loudly_after_exhausting_retries() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("EBWebView");
        fs::create_dir_all(&profile).unwrap();
        let mut calls = 0;
        let err = remove_webview_profile_with(&profile, 4, Duration::from_millis(1), |_| {
            calls += 1;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "still locked",
            ))
        })
        .unwrap_err();
        assert_eq!(calls, 4);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn webview_cleanup_handles_missing_and_real_directories() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("EBWebView");
        remove_webview_profile_with_retries(&missing, 3, Duration::from_millis(1)).unwrap();

        let profile = root.path().join("real-webview");
        fs::create_dir_all(profile.join("Default")).unwrap();
        fs::write(profile.join("Default/State"), b"data").unwrap();
        remove_webview_profile_with_retries(&profile, 3, Duration::from_millis(1)).unwrap();
        assert!(!profile.exists());
    }

    #[test]
    fn purge_cleans_pending_merges_artifacts_and_preserves_foreign_files() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let pending = data.join("pending-merges");
        fs::create_dir_all(&pending).unwrap();
        let db = Connection::open(data.join("omnirec.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE app_setting(key TEXT,value TEXT);
             CREATE TABLE room(room_key TEXT);
             CREATE TABLE record_session(file_path TEXT);
             CREATE TABLE credential(platform TEXT);",
        )
        .unwrap();
        drop(db);
        let lock_file = pending.join("abcdef0123456789.lock");
        let json_file = pending.join("abcdef0123456789.json");
        fs::write(&lock_file, b"").unwrap();
        fs::write(&json_file, b"{}").unwrap();

        // 普通卸载（purge=false）完整保留 pending-merges 与数据目录。
        clean_with_env(root.path(), false, None, None, None).unwrap();
        assert!(lock_file.exists() && json_file.exists());

        // 彻底卸载（purge=true）安全清理白名单内 .lock/.json 并移除空的 data/pending-merges。
        clean_with_env(root.path(), true, None, None, None).unwrap();
        assert!(!pending.exists() && !data.exists());

        // 若 pending-merges 内有用户外来文件，则仅清理白名单产物并保留外来文件。
        fs::create_dir_all(&pending).unwrap();
        let db2 = Connection::open(data.join("omnirec.db")).unwrap();
        db2.execute_batch(
            "CREATE TABLE app_setting(key TEXT,value TEXT);
             CREATE TABLE room(room_key TEXT);
             CREATE TABLE record_session(file_path TEXT);
             CREATE TABLE credential(platform TEXT);",
        )
        .unwrap();
        drop(db2);
        fs::write(pending.join("deadbeef.lock"), b"").unwrap();
        let foreign = pending.join("user-note.txt");
        fs::write(&foreign, b"keep").unwrap();
        clean_with_env(root.path(), true, None, None, None).unwrap();
        assert!(!pending.join("deadbeef.lock").exists());
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");
    }
}
