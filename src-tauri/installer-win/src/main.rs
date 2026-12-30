#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cleanup;
#[cfg_attr(not(windows), allow(dead_code))]
mod i18n;
mod install;
mod install_receipt;
mod payload;
#[path = "../../src/session_cache.rs"]
mod session_cache;
#[path = "../../src/update_files.rs"]
mod update_files;
mod win_logic;

#[cfg(windows)]
mod gui;
#[cfg(windows)]
#[path = "../../src/update_bridge.rs"]
mod update_bridge;
#[cfg(windows)]
#[path = "../../src/update_helper.rs"]
mod update_helper;
#[cfg(windows)]
#[path = "../../src/update_registry.rs"]
mod update_registry;
#[cfg(windows)]
mod upgrade;
#[cfg(windows)]
mod win_os;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use crate::install::CliAction;

fn system_zh() -> bool {
    #[cfg(windows)]
    {
        win_os::is_system_zh()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    #[cfg(windows)]
    if args == ["--apply-update"] {
        process::exit(if upgrade::run().is_ok() { 0 } else { 1 });
    }
    let current_exe = env::current_exe().ok();
    let has_payload = current_exe
        .as_deref()
        .and_then(|exe| payload::locate_payload(exe).ok().flatten())
        .is_some();
    let uninstall_stub = current_exe
        .as_deref()
        .filter(|exe| payload::is_uninstall_stub(exe));
    let action = match install::parse_cli_for_exe(uninstall_stub, has_payload, &args) {
        Ok(action) => action,
        Err(err) => {
            let localized = i18n::localize_error(&err, system_zh());
            #[cfg(windows)]
            {
                let non_interactive = args
                    .iter()
                    .any(|a| matches!(a.as_str(), "--silent" | "/S" | "--pack" | "--self-test"));
                if !non_interactive {
                    win_os::show_package_error(&localized);
                }
            }
            eprintln!("{localized}");
            process::exit(1);
        }
    };

    #[cfg(windows)]
    let interactive = matches!(action, CliAction::GuiInstall | CliAction::GuiUninstall);
    let result = match action {
        CliAction::Pack {
            stub,
            app_exe,
            version,
            out_setup,
        } => run_pack(&stub, &app_exe, &version, &out_setup),
        CliAction::SelfTest => run_self_test(),
        CliAction::SilentInstall {
            dir,
            desktop_shortcut,
        } => {
            let raw_dir = dir
                .unwrap_or_else(preferred_install_dir)
                .display()
                .to_string();
            perform_install(&raw_dir, desktop_shortcut, |_, _| {})
                .map(|_| ())
                .map_err(InstallError::into_message)
        }
        CliAction::SilentUninstall { dir, purge_data } => {
            resolve_uninstall_dir(dir).and_then(|target| perform_uninstall(&target, purge_data))
        }
        CliAction::GuiInstall => launch_gui(false),
        CliAction::GuiUninstall => launch_gui(true),
    };

    if let Err(err) = result {
        let localized = i18n::localize_error(&err, system_zh());
        #[cfg(windows)]
        if interactive {
            win_os::show_package_error(&localized);
        }
        eprintln!("Error: {localized}");
        process::exit(1);
    }
}

fn run_pack(stub: &Path, app_exe: &Path, version: &str, out_setup: &Path) -> Result<(), String> {
    let meta = payload::pack_installer(stub, app_exe, version, "omnirec.exe", out_setup)
        .map_err(|e| format!("打包安装器失败：{e}"))?;
    println!(
        "packed {} (v{}, raw={} bytes, sha256={})",
        out_setup.display(),
        meta.version,
        meta.raw_size,
        meta.sha256
    );
    Ok(())
}

fn run_self_test() -> Result<(), String> {
    let self_exe = env::current_exe().map_err(|e| format!("无法获取自身路径：{e}"))?;
    let meta =
        payload::verify_embedded_payload(&self_exe).map_err(|e| format!("安装包自检失败：{e}"))?;
    println!(
        "self-test ok: v{} {} ({} bytes, sha256={})",
        meta.version, meta.exe_name, meta.raw_size, meta.sha256
    );
    Ok(())
}

fn preferred_install_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = win_os::read_installed_dir() {
        return path;
    }
    install::default_install_dir()
}

fn resolve_uninstall_dir(cli_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    if install::is_uninstaller_exe(&exe) {
        let parent = exe.parent().ok_or("无法定位卸载程序目录")?;
        if cli_dir
            .as_ref()
            .is_some_and(|dir| !install::same_location(dir, parent))
        {
            return Err("卸载目标与卸载程序所在目录不一致".into());
        }
        return Ok(parent.to_owned());
    }
    Ok(cli_dir.unwrap_or_else(preferred_install_dir))
}

// Keep original files on their own volume until registry and shortcut changes have succeeded.
struct Replacement {
    dest: PathBuf,
    previous: Option<tempfile::TempDir>,
}

fn replace_file(source: &Path, dest: &Path, changes: &mut Vec<Replacement>) -> Result<(), String> {
    let parent = dest.parent().ok_or("目标路径缺少上级目录")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let next = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    fs::copy(source, next.path()).map_err(|e| e.to_string())?;
    let previous = if dest.try_exists().map_err(|e| e.to_string())? {
        if !dest.is_file() {
            return Err(format!("目标不是文件：{}", dest.display()));
        }
        let backup = tempfile::tempdir_in(parent).map_err(|e| e.to_string())?;
        fs::rename(dest, backup.path().join("original"))
            .map_err(|e| format!("备份 {} 失败：{e}", dest.display()))?;
        Some(backup)
    } else {
        None
    };
    let result = next.persist_noclobber(dest);
    if previous.is_some() || result.is_ok() {
        changes.push(Replacement {
            dest: dest.to_owned(),
            previous,
        });
    }
    result.map_err(|e| format!("写入 {} 失败：{e}", dest.display()))?;
    Ok(())
}

fn rollback(changes: Vec<Replacement>, cause: String) -> String {
    let mut errors = vec![cause];
    for change in changes.into_iter().rev() {
        let result = match change.previous {
            Some(backup) => fs::rename(backup.path().join("original"), &change.dest).map_err(|e| {
                format!(
                    "恢复 {} 失败：{e}，原文件备份在 {}",
                    change.dest.display(),
                    backup.keep().display()
                )
            }),
            None => fs::remove_file(&change.dest)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = result {
            errors.push(e);
        }
    }
    errors.join("；")
}

#[derive(serde::Serialize)]
#[serde(tag = "type", content = "message")]
pub(crate) enum InstallError {
    #[serde(rename = "installDirError")]
    Directory(String),
    #[serde(rename = "error")]
    Other(String),
    #[cfg(windows)]
    #[serde(rename = "installAppRunning")]
    AppRunning,
    #[cfg(windows)]
    #[serde(rename = "installDirNonEmpty")]
    DirectoryNonEmpty,
}

impl InstallError {
    fn into_message(self) -> String {
        match self {
            Self::Directory(message) | Self::Other(message) => message,
            #[cfg(windows)]
            Self::AppRunning => "检测到 OmniRec 正在运行，请先关闭应用后再安装或升级。".into(),
            #[cfg(windows)]
            Self::DirectoryNonEmpty => "目录非空，请选择新的 OmniRec 专用子目录".into(),
        }
    }
}

impl From<String> for InstallError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

pub(crate) fn perform_install<F>(
    raw_dir: &str,
    desktop_shortcut: bool,
    mut on_progress: F,
) -> Result<(PathBuf, PathBuf, bool), InstallError>
where
    F: FnMut(u8, u8),
{
    let target = install::validate_install_dir(raw_dir).map_err(InstallError::Directory)?;
    let install_dir = target.as_path();
    #[cfg(windows)]
    let _lock = win_os::operation_lock()?;
    #[cfg(windows)]
    if win_os::is_app_running()? {
        return Err(InstallError::AppRunning);
    }

    #[cfg(windows)]
    {
        let registered = win_os::read_installed_dir();
        install::check_target_dir_policy(install_dir, registered.as_deref()).map_err(|error| {
            match error {
                install::TargetDirError::NonEmpty => InstallError::DirectoryNonEmpty,
                install::TargetDirError::Other(message) => InstallError::Directory(message),
            }
        })?;
    }
    fs::create_dir_all(install_dir).map_err(|e| InstallError::Directory(e.to_string()))?;
    let staging =
        tempfile::tempdir_in(install_dir).map_err(|e| InstallError::Directory(e.to_string()))?;
    let self_exe = env::current_exe().map_err(|e| format!("无法获取安装程序路径：{e}"))?;
    let located = payload::locate_payload(&self_exe)
        .map_err(|e| format!("读取安装包结构失败：{e}"))?
        .ok_or_else(|| "当前程序不包含内嵌载荷，请下载正式安装包。".to_string())?;

    on_progress(5, 0);
    let dest_exe = install_dir.join("omnirec.exe");
    let upgrading = install::has_existing_install(install_dir);
    let staged_app = staging.path().join("omnirec.exe");
    payload::extract_verified(&self_exe, &located, &staged_app, |pct| {
        // Map extraction 0..=100 into overall 5..=80%.
        let scaled = 5u8.saturating_add(((u16::from(pct) * 75) / 100) as u8);
        on_progress(scaled, 0);
    })
    .map_err(|e| format!("释放主程序失败：{e}"))?;

    on_progress(84, 1);
    let uninstall_exe = install_dir.join("uninstall.exe");
    let staged_uninstaller = staging.path().join("uninstall.exe");
    payload::copy_clean_uninstaller(&self_exe, &located, &staged_uninstaller)
        .map_err(|e| format!("写入卸载程序失败：{e}"))?;

    // Re-check after the lengthy extraction/uninstaller copy so an OmniRec
    // launched during setup stops us before any installed file is replaced.
    #[cfg(windows)]
    if win_os::is_app_running()? {
        return Err(InstallError::AppRunning);
    }

    let mut changes = Vec::new();
    let result = (|| {
        #[cfg(windows)]
        let links = win_os::stage_shortcut(&dest_exe, desktop_shortcut, staging.path())?;
        let marker = staging.path().join(install::MARKER);
        fs::write(&marker, install_receipt::content(&located.meta.sha256))
            .map_err(|e| e.to_string())?;
        replace_file(&marker, &install_dir.join(install::MARKER), &mut changes)?;
        replace_file(&staged_app, &dest_exe, &mut changes)?;
        replace_file(&staged_uninstaller, &uninstall_exe, &mut changes)?;
        #[cfg(windows)]
        {
            for link in links {
                replace_file(&staging.path().join("OmniRec.lnk"), &link, &mut changes)?;
            }
            on_progress(92, 1);
            let estimated_kb = (located.meta.raw_size / 1024).min(u64::from(u32::MAX)) as u32;
            win_os::write_uninstall_registry(
                install_dir,
                &dest_exe,
                &uninstall_exe,
                &located.meta.version,
                estimated_kb,
            )?;
        }
        #[cfg(not(windows))]
        let _ = desktop_shortcut;
        Ok(())
    })();
    if let Err(err) = result {
        return Err(rollback(changes, err).into());
    }

    on_progress(100, 2);
    Ok((target, dest_exe, upgrading))
}

/// Run file cleanup/scheduling first and delete the uninstall registry entry
/// only after every cleanup step succeeded, so failures leave the entry intact
/// for a retry instead of stranding files with no uninstall registration.
fn finalize_uninstall<C, D>(cleanup_step: C, delete_registry: D) -> Result<(), String>
where
    C: FnOnce() -> Result<(), String>,
    D: FnOnce() -> Result<(), String>,
{
    cleanup_step()?;
    delete_registry()
}

pub(crate) fn perform_uninstall(install_dir: &Path, purge_data: bool) -> Result<(), String> {
    // 切换当前工作目录至临时目录，防止继承安装目录作 CWD 导致卸载收尾无法删除目录。
    let _ = env::set_current_dir(env::temp_dir());
    let app_exe = install_dir.join("omnirec.exe");
    let uninstaller = install_dir.join("uninstall.exe");
    #[cfg(windows)]
    let _lock = win_os::operation_lock()?;
    #[cfg(windows)]
    {
        if !win_os::read_installed_dir()
            .is_some_and(|registered| install::same_location(&registered, install_dir))
        {
            return Err("卸载目录与当前安装登记不符".into());
        }
        if win_os::is_app_running()? {
            return Err("检测到 OmniRec 正在运行，请先关闭应用后再卸载。".into());
        }
    }
    if app_exe.exists() && !install::has_existing_install(install_dir) {
        return Err("登记目录的主程序与产品不符，已保留目录内容".into());
    }
    cleanup::clean(install_dir, purge_data)?;
    #[cfg(windows)]
    win_os::remove_shortcuts(&app_exe)?;
    if app_exe.exists() {
        fs::remove_file(&app_exe).map_err(|e| format!("删除主程序失败：{e}"))?;
    }
    #[cfg(windows)]
    {
        let exe = env::current_exe().map_err(|e| e.to_string())?;
        if install::same_location(&exe, &uninstaller) {
            // 先把正在运行的旧卸载程序改名到唯一的临时路径，再让清理脚本只删这个
            // 唯一路径；这样即便用户停留在卸载完成页并在此期间重装，原路径上的新
            // uninstall.exe 也绝不会被旧自删脚本误删。只有文件收尾、自删规划与调度
            // 全部确认成功后才删除卸载注册表，失败时保留登记方便重试。
            return finalize_uninstall(
                || {
                    cleanup::finish(install_dir)?;
                    let plan = self_cleanup::plan_self_cleanup(&exe, install_dir)?;
                    win_os::schedule_self_cleanup(&plan, install_dir)
                },
                win_os::delete_uninstall_registry,
            );
        }
    }
    // 非自运行卸载：先删 uninstall.exe 并收尾文件，全部成功后才删除卸载注册表。
    finalize_uninstall(
        || {
            if uninstaller.exists() {
                fs::remove_file(&uninstaller).map_err(|e| e.to_string())?;
            }
            cleanup::finish(install_dir)
        },
        || {
            #[cfg(windows)]
            win_os::delete_uninstall_registry()?;
            Ok(())
        },
    )?;
    if fs::read_dir(install_dir)
        .map_err(|e| e.to_string())?
        .next()
        .is_none()
    {
        fs::remove_dir(install_dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
mod self_cleanup {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const UNIQUE_PREFIX: &str = ".omnirec-uninstall-";
    const WINDOWS_TO_UNIX_SECS: u64 = 11_644_473_600;
    static CLEANUP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct SelfFileIdentity {
        pub(crate) len: u64,
        pub(crate) sha256: String,
        pub(crate) created_ticks: Option<String>,
        pub(crate) modified_ticks: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum SelfCleanupTarget {
        /// 运行中的旧卸载器已成功改名到唯一路径，只删除这个唯一路径。
        Renamed(PathBuf),
        /// 改名失败时的兜底：只有内容哈希、长度与创建/修改时间戳全部一致才删除原路径。
        Verified {
            path: PathBuf,
            identity: SelfFileIdentity,
        },
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct SelfCleanupPlan {
        pub(crate) target: SelfCleanupTarget,
        pub(crate) install_dir_created_ticks: Option<String>,
    }

    impl SelfCleanupPlan {
        pub(crate) fn delete_path(&self) -> &Path {
            match &self.target {
                SelfCleanupTarget::Renamed(path) => path,
                SelfCleanupTarget::Verified { path, .. } => path,
            }
        }
    }

    fn system_time_to_filetime_ticks(time: SystemTime) -> Option<String> {
        let since_unix = time.duration_since(UNIX_EPOCH).ok()?;
        let ticks = since_unix
            .as_secs()
            .checked_add(WINDOWS_TO_UNIX_SECS)?
            .checked_mul(10_000_000)?
            .checked_add(u64::from(since_unix.subsec_nanos() / 100))?;
        Some(ticks.to_string())
    }

    pub(crate) fn file_identity(path: &Path) -> Result<SelfFileIdentity, String> {
        let meta = fs::metadata(path).map_err(|e| format!("读取文件元数据失败：{e}"))?;
        let (len, sha256) =
            crate::payload::sha256_file(path).map_err(|e| format!("读取文件摘要失败：{e}"))?;
        Ok(SelfFileIdentity {
            len,
            sha256,
            created_ticks: meta.created().ok().and_then(system_time_to_filetime_ticks),
            modified_ticks: meta.modified().ok().and_then(system_time_to_filetime_ticks),
        })
    }

    pub(crate) fn identity_matches(expected: &SelfFileIdentity, actual: &SelfFileIdentity) -> bool {
        expected.len == actual.len
            && expected.sha256 == actual.sha256
            && expected.created_ticks == actual.created_ticks
            && expected.modified_ticks == actual.modified_ticks
    }

    fn cleanup_nonce() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let sequence = CLEANUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        format!("{}-{nanos}-{sequence}", process::id())
    }

    /// 同卷 rename 可以移动正在运行的 exe；优先移到 %TEMP%，再退到安装目录父目录，
    /// 最后才放在安装目录内，避免残留文件挡住同目录重装。
    pub(crate) fn self_cleanup_candidates(
        self_exe: &Path,
        install_dir: &Path,
        nonce: &str,
    ) -> Vec<PathBuf> {
        let name = format!("{UNIQUE_PREFIX}{nonce}.exe");
        let mut dirs = vec![std::env::temp_dir()];
        if let Some(parent) = install_dir.parent() {
            if !parent.as_os_str().is_empty() {
                dirs.push(parent.to_path_buf());
            }
        }
        dirs.push(install_dir.to_path_buf());
        let mut candidates = Vec::new();
        for dir in dirs {
            let candidate = dir.join(&name);
            if candidate != self_exe && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        candidates
    }

    pub(crate) fn relocate_self_for_cleanup(
        self_exe: &Path,
        install_dir: &Path,
        nonce: &str,
    ) -> Result<PathBuf, String> {
        let mut last_error = String::new();
        for candidate in self_cleanup_candidates(self_exe, install_dir, nonce) {
            if candidate.exists() {
                continue;
            }
            match fs::rename(self_exe, &candidate) {
                Ok(()) => return Ok(candidate),
                Err(err) => {
                    last_error =
                        format!("{} -> {}: {err}", self_exe.display(), candidate.display());
                }
            }
        }
        Err(if last_error.is_empty() {
            "没有可用的自删重命名目标".to_string()
        } else {
            format!("无法重命名旧卸载程序：{last_error}")
        })
    }

    pub(crate) fn plan_self_cleanup(
        self_exe: &Path,
        install_dir: &Path,
    ) -> Result<SelfCleanupPlan, String> {
        let install_dir_created_ticks = fs::metadata(install_dir)
            .ok()
            .and_then(|meta| meta.created().ok())
            .and_then(system_time_to_filetime_ticks);
        let nonce = cleanup_nonce();
        match relocate_self_for_cleanup(self_exe, install_dir, &nonce) {
            Ok(path) => Ok(SelfCleanupPlan {
                target: SelfCleanupTarget::Renamed(path),
                install_dir_created_ticks,
            }),
            Err(_) => {
                let identity = file_identity(self_exe)?;
                Ok(SelfCleanupPlan {
                    target: SelfCleanupTarget::Verified {
                        path: self_exe.to_path_buf(),
                        identity,
                    },
                    install_dir_created_ticks,
                })
            }
        }
    }
}

fn launch_gui(uninstall: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let self_exe = env::current_exe().map_err(|e| format!("无法获取自身路径：{e}"))?;
        let version = payload::locate_payload(&self_exe)
            .ok()
            .flatten()
            .map(|l| l.meta.version)
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let mode = if uninstall {
            gui::GuiMode::Uninstall
        } else {
            gui::GuiMode::Install
        };
        gui::run(mode, version)
    }
    #[cfg(not(windows))]
    {
        let _ = uninstall;
        Err("GUI 安装界面仅支持 Windows 运行；非 Windows 环境请使用 --pack / --self-test / --silent。".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_directory_reports_a_field_error_before_installation_starts() {
        for raw in ["relative", r"C:\", r"C:\Windows", ""] {
            let error = perform_install(raw, false, |_, _| panic!("unexpected install progress"))
                .unwrap_err();
            let event = serde_json::json!(error);
            assert_eq!(event["type"], "installDirError");
            assert_eq!(
                event["message"],
                install::validate_install_dir(raw).unwrap_err()
            );
        }
    }

    #[test]
    fn self_cleanup_relocates_old_uninstaller_and_never_deletes_reinstalled_copy() {
        let root = tempfile::tempdir().unwrap();
        let install_dir = root.path().join("OmniRec");
        fs::create_dir_all(&install_dir).unwrap();
        let original = install_dir.join("uninstall.exe");
        fs::write(&original, b"old-uninstaller-binary").unwrap();
        let before = self_cleanup::file_identity(&original).unwrap();

        let plan = self_cleanup::plan_self_cleanup(&original, &install_dir).unwrap();
        let delete_path = plan.delete_path().to_path_buf();
        assert_ne!(
            delete_path, original,
            "自删目标绝不能仍是原 uninstall.exe 路径"
        );
        assert!(
            matches!(plan.target, self_cleanup::SelfCleanupTarget::Renamed(_)),
            "同卷应优先原子改名到唯一临时路径"
        );
        assert!(!original.exists(), "旧卸载器已从原路径移走");
        assert_eq!(fs::read(&delete_path).unwrap(), b"old-uninstaller-binary");

        // 模拟旧卸载完成页未关闭时重装到同一目录：原路径写入全新的 uninstall.exe。
        fs::write(&original, b"new-uninstaller-binary").unwrap();
        let after = self_cleanup::file_identity(&original).unwrap();
        assert!(!self_cleanup::identity_matches(&before, &after));

        // 旧清理脚本只删除唯一改名目标，新装的 uninstall.exe 保持不变。
        fs::remove_file(&delete_path).unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"new-uninstaller-binary");
    }

    #[test]
    fn self_cleanup_identity_guard_rejects_reinstalled_uninstaller() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("uninstall.exe");
        fs::write(&file, b"old-uninstaller-binary").unwrap();
        let expected = self_cleanup::file_identity(&file).unwrap();
        let unchanged = self_cleanup::file_identity(&file).unwrap();
        assert!(self_cleanup::identity_matches(&expected, &unchanged));

        // 内容不同：必然拒绝删除。
        fs::write(&file, b"new-uninstaller-binary").unwrap();
        let replaced = self_cleanup::file_identity(&file).unwrap();
        assert!(!self_cleanup::identity_matches(&expected, &replaced));

        // 即使字节完全相同，重装产生的新文件修改时间不同也必须拒绝删除。
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&file, b"old-uninstaller-binary").unwrap();
        let reinstalled_same_bytes = self_cleanup::file_identity(&file).unwrap();
        assert!(
            !self_cleanup::identity_matches(&expected, &reinstalled_same_bytes),
            "哈希相同但创建/修改时间变化的新卸载器不能被旧清理脚本误删"
        );
    }

    #[test]
    fn uninstall_registry_is_deleted_only_after_all_cleanup_steps_succeed() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // Planning/scheduling failure must not delete the uninstall registry entry.
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let result = finalize_uninstall(
            {
                let events = Rc::clone(&events);
                move || {
                    events.borrow_mut().push("cleanup");
                    events.borrow_mut().push("plan");
                    events.borrow_mut().push("schedule");
                    Err("schedule failed".into())
                }
            },
            {
                let events = Rc::clone(&events);
                move || {
                    events.borrow_mut().push("delete_registry");
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("schedule failed".into()));
        assert_eq!(*events.borrow(), vec!["cleanup", "plan", "schedule"]);

        // Plan failure alone also stops before delete_registry.
        let calls = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let result = finalize_uninstall(
            {
                let calls = Rc::clone(&calls);
                move || {
                    calls.borrow_mut().push("plan");
                    Err("plan failed".into())
                }
            },
            {
                let calls = Rc::clone(&calls);
                move || {
                    calls.borrow_mut().push("delete_registry");
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("plan failed".into()));
        assert_eq!(*calls.borrow(), vec!["plan"]);

        // Success runs cleanup before the registry delete, and propagates its failure.
        let calls = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        finalize_uninstall(
            {
                let calls = Rc::clone(&calls);
                move || {
                    calls.borrow_mut().push("finish_files");
                    Ok(())
                }
            },
            {
                let calls = Rc::clone(&calls);
                move || {
                    calls.borrow_mut().push("delete_registry");
                    Ok(())
                }
            },
        )
        .unwrap();
        assert_eq!(*calls.borrow(), vec!["finish_files", "delete_registry"]);

        let result = finalize_uninstall(|| Ok(()), || Err("access denied".into()));
        assert_eq!(result, Err("access denied".into()));
    }

    #[test]
    fn self_cleanup_candidates_use_unique_names_outside_original_path() {
        let root = tempfile::tempdir().unwrap();
        let install_dir = root.path().join("OmniRec");
        fs::create_dir_all(&install_dir).unwrap();
        let original = install_dir.join("uninstall.exe");
        let first = self_cleanup::self_cleanup_candidates(&original, &install_dir, "nonce-a");
        let second = self_cleanup::self_cleanup_candidates(&original, &install_dir, "nonce-b");
        assert!(!first.is_empty());
        assert!(first.iter().all(|candidate| candidate != &original));
        assert!(!first.iter().any(|candidate| second.contains(candidate)));
        assert!(first.iter().all(|candidate| candidate
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".omnirec-uninstall-")));
    }
}
