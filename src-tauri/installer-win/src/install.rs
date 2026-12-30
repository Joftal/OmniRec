//! Cross-platform installer core logic: CLI parsing, path validation, FFmpeg detection.

use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    GuiInstall,
    GuiUninstall,
    SilentInstall {
        dir: Option<PathBuf>,
        desktop_shortcut: bool,
    },
    SilentUninstall {
        dir: Option<PathBuf>,
        purge_data: bool,
    },
    SelfTest,
    Pack {
        stub: PathBuf,
        app_exe: PathBuf,
        version: String,
        out_setup: PathBuf,
    },
}

pub fn is_uninstaller_exe(exe_path: &Path) -> bool {
    exe_path
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("uninstall.exe"))
}

#[cfg(test)]
pub fn parse_cli(args: &[String]) -> Result<CliAction, String> {
    parse_cli_for_exe(None, true, args)
}

pub fn parse_cli_for_exe(
    exe_path: Option<&Path>,
    has_payload: bool,
    args: &[String],
) -> Result<CliAction, String> {
    if args.first().is_some_and(|arg| arg == "--pack") {
        if args.len() != 5 {
            return Err("用法: --pack <stub.exe> <omnirec.exe> <version> <out-setup.exe>".into());
        }
        return Ok(CliAction::Pack {
            stub: PathBuf::from(&args[1]),
            app_exe: PathBuf::from(&args[2]),
            version: args[3].clone(),
            out_setup: PathBuf::from(&args[4]),
        });
    }
    if args.iter().any(|a| a == "--self-test") {
        return Ok(CliAction::SelfTest);
    }

    let uninstaller = !has_payload && exe_path.is_some_and(is_uninstaller_exe);
    if !has_payload && !uninstaller {
        return Err("安装包缺少有效载荷或已损坏，请重新下载安装包。".into());
    }
    let mut uninstall = uninstaller;
    let mut silent = false;
    let mut desktop_shortcut = true;
    let mut purge_data = false;
    let mut dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--uninstall" => uninstall = true,
            "--silent" | "/S" => silent = true,
            "--no-shortcut" => desktop_shortcut = false,
            "--purge-data" => purge_data = true,
            "--dir" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--dir 需要传入目标目录".to_string())?;
                dir = Some(PathBuf::from(value));
                i += 1;
            }
            other if other.starts_with("/D=") => {
                dir = Some(PathBuf::from(&other[3..]));
            }
            other => {
                return Err(format!("未知参数：{other}"));
            }
        }
        i += 1;
    }

    match (uninstall, silent) {
        (true, true) => Ok(CliAction::SilentUninstall { dir, purge_data }),
        (true, false) => Ok(CliAction::GuiUninstall),
        (false, true) => Ok(CliAction::SilentInstall {
            dir,
            desktop_shortcut,
        }),
        (false, false) => Ok(CliAction::GuiInstall),
    }
}

/// Strip surrounding whitespace and Explorer's BOM/bidi marks. Only the REG_SZ
/// reader may interpret a NUL as a terminator; keep it here for validation.
pub fn sanitize_dir_input(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\u{feff}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
            )
    })
    .to_string()
}

pub fn default_install_dir() -> PathBuf {
    if let Ok(local) = env::var("LOCALAPPDATA") {
        let clean = sanitize_dir_input(&local);
        if !clean.is_empty() {
            return PathBuf::from(clean).join("omnirec");
        }
    }
    if let Ok(home) = env::var("USERPROFILE").or_else(|_| env::var("HOME")) {
        let clean = sanitize_dir_input(&home);
        if !clean.is_empty() {
            return PathBuf::from(clean).join("omnirec");
        }
    }
    PathBuf::from("omnirec")
}

/// Microsoft Cloud Files / OneDrive reparse tags (base tag `IO_REPARSE_TAG_CLOUD`
/// and its `CLOUD_0`..`CLOUD_F` variants share the same masked value).
#[cfg_attr(not(windows), allow(dead_code))]
pub const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
#[cfg_attr(not(windows), allow(dead_code))]
pub const IO_REPARSE_TAG_ONEDRIVE: u32 = 0x8000_0021;

#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_cloud_files_reparse_tag(tag: u32) -> bool {
    (tag & 0xFFFF_0FFF) == IO_REPARSE_TAG_CLOUD
}

/// Allow only Microsoft Cloud Files / OneDrive reparse tags under an install
/// path. Symlinks, junctions/mount points and unknown reparse points stay blocked.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_allowed_install_reparse_tag(tag: u32) -> bool {
    is_cloud_files_reparse_tag(tag) || tag == IO_REPARSE_TAG_ONEDRIVE
}

/// `FindFirstFileW` rejects paths ending with a backslash unless it is a drive root.
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_find_first_file_trailing_separator(wide: &mut Vec<u16>) {
    let is_drive_root = wide.len() == 3
        && u8::try_from(wide[0]).is_ok_and(|byte| byte.is_ascii_alphabetic())
        && wide[1] == u16::from(b':')
        && wide[2] == u16::from(b'\\');
    if !is_drive_root {
        while wide.last() == Some(&u16::from(b'\\')) {
            wide.pop();
        }
    }
}

#[cfg(windows)]
fn find_first_file_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    strip_find_first_file_trailing_separator(&mut wide);
    wide.push(0);
    wide
}

#[cfg(windows)]
fn read_reparse_tag(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let wide = find_first_file_wide(path);
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { FindClose(handle) };
    Some(data.dwReserved0)
}

/// Validate that a chosen install path is safe (absolute, non-root, non-system).
pub fn validate_install_dir(raw: &str) -> Result<PathBuf, String> {
    let trimmed = sanitize_dir_input(raw);
    if trimmed.is_empty() {
        return Err("安装路径不能为空".into());
    }
    if let Some(bad) = trimmed.chars().find(|c| c.is_control()) {
        return Err(format!("安装路径包含非法控制字符（U+{:04X}）", bad as u32));
    }
    let path = if cfg!(windows)
        || looks_like_windows_absolute(&trimmed)
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
    {
        PathBuf::from(trimmed.replace('/', "\\").trim_end_matches('\\'))
    } else {
        PathBuf::from(trimmed.trim_end_matches('/'))
    };
    if !path.is_absolute() && !looks_like_windows_absolute(&trimmed) {
        return Err("请选择完整的绝对路径".into());
    }
    let normalized = trimmed
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let network = normalized.starts_with(r"\\");
    let components: Vec<_> = normalized.trim_start_matches('\\').split('\\').collect();
    if normalized.starts_with(r"\\?\")
        || normalized.starts_with(r"\\.\")
        || components.iter().any(|part| {
            part.is_empty() || matches!(*part, "." | "..") || part.ends_with(['.', ' '])
        })
        || network && components.len() < 3
    {
        return Err("请选择未包含特殊路径段的安装子目录".into());
    }
    let forbidden = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .chain(std::env::var_os("SystemRoot").map(|base| PathBuf::from(base).join("System32")))
    .chain(
        std::env::var_os("SystemDrive")
            .map(|drive| PathBuf::from(format!("{}\\Users", drive.to_string_lossy()))),
    );
    if forbidden.into_iter().any(|base| {
        base.to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(&normalized)
    }) {
        return Err("不能直接安装到系统目录".into());
    }
    #[cfg(windows)]
    for ancestor in path.ancestors() {
        use std::os::windows::fs::MetadataExt;
        match ancestor.symlink_metadata() {
            Ok(meta) if meta.file_attributes() & 0x400 != 0 => {
                let allowed =
                    read_reparse_tag(ancestor).is_some_and(is_allowed_install_reparse_tag);
                if !allowed {
                    return Err("安装目录包含重解析点".into());
                }
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.to_string())
            }
            _ => {}
        }
    }
    if normalized.is_empty() || normalized.len() <= 2 && normalized.ends_with(':') {
        return Err("不能直接安装到磁盘根目录，请选择子文件夹".into());
    }
    for forbidden in [
        "c:\\windows",
        "c:\\windows\\system32",
        "c:\\program files",
        "c:\\program files (x86)",
        "c:\\users",
    ] {
        if normalized == forbidden {
            return Err("不能直接安装到系统目录，请在子目录中安装（例如 ...\\omnirec）".into());
        }
    }
    Ok(path)
}

fn looks_like_windows_absolute(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Detect whether FFmpeg is already available on PATH or common Windows install locations.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn detect_ffmpeg() -> Option<String> {
    let exe_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate.display().to_string());
            }
        }
    }
    if cfg!(windows) {
        let mut extras = vec![PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe")];
        if let Ok(local) = env::var("LOCALAPPDATA") {
            extras.push(
                PathBuf::from(&local)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join("ffmpeg.exe"),
            );
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            extras.push(
                PathBuf::from(&profile)
                    .join("scoop")
                    .join("shims")
                    .join("ffmpeg.exe"),
            );
        }
        for candidate in extras {
            if candidate.is_file() {
                return Some(candidate.display().to_string());
            }
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn has_existing_install(dir: &Path) -> bool {
    let exe = dir.join("omnirec.exe");
    if !exe.is_file() {
        return false;
    }
    #[cfg(windows)]
    if crate::win_os::has_description(&exe, "OmniRec") {
        return true;
    }
    install_hash(dir).is_some_and(|hash| {
        crate::payload::sha256_file(&exe).is_ok_and(|(_, digest)| digest == hash)
    })
}

pub use crate::install_receipt::MARKER;

pub fn install_hash(dir: &Path) -> Option<String> {
    crate::install_receipt::read(dir)
}

pub fn same_location(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a)
        .ok()
        .zip(std::fs::canonicalize(b).ok())
        .is_some_and(|(a, b)| a == b)
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug)]
pub enum TargetDirError {
    NonEmpty,
    Other(String),
}

impl From<String> for TargetDirError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for TargetDirError {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

/// Versions before the standard-profile change appended a second line.
/// Accept it *only* during an in-place install, never as uninstall authority.
/// An old local profile must not silently turn into a blank system profile.
fn compatible_legacy_install(
    dir: &Path,
    registered: Option<&Path>,
    external: Option<&Path>,
) -> bool {
    let marker = dir.join(MARKER);
    if !registered.is_some_and(|r| same_location(r, dir))
        || !marker
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 80)
    {
        return false;
    }
    let Ok(receipt) = std::fs::read_to_string(marker) else {
        return false;
    };
    let mut lines = receipt.lines();
    let Some(hash) = lines.next() else {
        return false;
    };
    let profile = lines.next();
    if lines.next().is_some()
        || !dir
            .join("omnirec.exe")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
        || !crate::payload::sha256_file(&dir.join("omnirec.exe")).is_ok_and(|(_, h)| h == hash)
    {
        return false;
    }
    match profile {
        Some("system") => external.is_none() && !dir.join("data/omnirec.db").exists(),
        Some("external") => external.is_some_and(|root| {
            root.is_absolute()
                && root.join("omnirec.db").is_file()
                && root
                    .join("secret.bin")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == 32)
        }),
        _ => false,
    }
}

/// 只在空目录、可验证的产品安装或留有归属凭据的目录安装。
/// 已登记的有效安装须原位升级，主程序与其他文件混放时拒绝覆盖。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn check_target_dir_policy(
    install_dir: &Path,
    registered_dir: Option<&Path>,
) -> Result<(), TargetDirError> {
    let dir_exists = install_dir.try_exists().map_err(|e| e.to_string())?;
    if dir_exists && !install_dir.is_dir() {
        return Err("所选路径不是有效文件夹".into());
    }
    if dir_exists {
        let exe = install_dir.join("omnirec.exe");
        if exe.try_exists().map_err(|e| e.to_string())? && !has_existing_install(install_dir) {
            return Err("所选目录含有无法确认为 OmniRec 的同名程序".into());
        }
        if install_dir.join(MARKER).exists() && install_hash(install_dir).is_none() {
            let external = std::env::var_os("OMNIREC_DATA_DIR").map(PathBuf::from);
            if compatible_legacy_install(install_dir, registered_dir, external.as_deref()) {
                return Ok(());
            }
            if install_dir.join("data/omnirec.db").exists() {
                return Err("检测到旧便携档案，请保留整个 data 目录。退出旧版后，使用 OMNIREC_DATA_DIR 指向原档案并在独立目录安装".into());
            }
            return Err("无法核对旧版本安装标记或数据路径，请保留原数据并检查安装目录".into());
        }
        if registered_dir.is_some_and(|dir| same_location(dir, install_dir))
            && (has_existing_install(install_dir) || install_hash(install_dir).is_some())
        {
            return Ok(());
        }
        #[cfg(windows)]
        if install_dir.join("uninstall.exe").exists()
            && !crate::win_os::has_description(&install_dir.join("uninstall.exe"), "OmniRec Setup")
        {
            return Err("所选目录含有其他卸载程序".into());
        }
    }
    // A bare executable placed in a shared folder (such as Downloads) does not make it an install dir.
    if dir_exists && install_hash(install_dir).is_none() && has_existing_install(install_dir) {
        for entry in std::fs::read_dir(install_dir).map_err(|e| e.to_string())? {
            let name = entry
                .map_err(|e| e.to_string())?
                .file_name()
                .to_string_lossy()
                .to_ascii_lowercase();
            if !matches!(name.as_str(), "omnirec.exe" | "uninstall.exe") {
                return Err("检测到 OmniRec 主程序与其他文件混放，请选择专用安装目录".into());
            }
        }
    }
    if registered_dir.is_some_and(has_existing_install) {
        return Err("请使用已登记的安装目录升级，或先卸载原版本".into());
    }
    if dir_exists
        && std::fs::read_dir(install_dir)
            .map_err(|e| e.to_string())?
            .next()
            .is_some()
        && !is_reusable_preserved_dir(install_dir)
        && !has_existing_install(install_dir)
    {
        return Err(TargetDirError::NonEmpty);
    }
    Ok(())
}

/// 通过文件夹选择框选中父目录（如 `D:\` 或 `D:\Apps`）时自动补齐 `\omnirec` 子目录。
/// 已命名为 `omnirec` 的目录、既有安装目录以及持有有效安装回执的目录保持原样。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn normalize_browsed_dir(chosen: &Path) -> PathBuf {
    if has_existing_install(chosen) || is_reusable_preserved_dir(chosen) {
        return chosen.to_path_buf();
    }
    let raw = chosen.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let last_segment = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    if last_segment.eq_ignore_ascii_case("omnirec") {
        return chosen.to_path_buf();
    }
    chosen.join("omnirec")
}

/// 复用安装回执确认的既有安装目录。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_reusable_preserved_dir(dir: &Path) -> bool {
    install_hash(dir).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_profile_requires_registered_matching_install_and_paired_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("omnirec.exe"), b"old").unwrap();
        let (_, hash) = crate::payload::sha256_file(&root.join("omnirec.exe")).unwrap();
        let mark =
            |class: &str| std::fs::write(root.join(MARKER), format!("{hash}\n{class}")).unwrap();
        mark("system");
        assert!(compatible_legacy_install(root, Some(root), None));
        assert!(!compatible_legacy_install(root, None, None));
        mark("local");
        assert!(!compatible_legacy_install(root, Some(root), None));
        mark("external");
        assert!(!compatible_legacy_install(root, Some(root), None));
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join("omnirec.db"), b"fixture").unwrap();
        assert!(!compatible_legacy_install(
            root,
            Some(root),
            Some(profile.path())
        ));
        std::fs::write(profile.path().join("secret.bin"), [0; 32]).unwrap();
        assert!(compatible_legacy_install(
            root,
            Some(root),
            Some(profile.path())
        ));
        std::fs::write(root.join("omnirec.exe"), b"changed").unwrap();
        assert!(!compatible_legacy_install(
            root,
            Some(root),
            Some(profile.path())
        ));
    }

    #[test]
    fn cli_parses_pack_self_test_silent_and_uninstall() {
        assert_eq!(parse_cli(&[]).unwrap(), CliAction::GuiInstall);
        assert_eq!(
            parse_cli(&["--self-test".into()]).unwrap(),
            CliAction::SelfTest
        );
        assert_eq!(
            parse_cli(&["--uninstall".into()]).unwrap(),
            CliAction::GuiUninstall
        );
        assert_eq!(
            parse_cli(&[
                "--silent".into(),
                "--dir".into(),
                r"D:\Apps\omnirec".into(),
                "--no-shortcut".into()
            ])
            .unwrap(),
            CliAction::SilentInstall {
                dir: Some(PathBuf::from(r"D:\Apps\omnirec")),
                desktop_shortcut: false,
            }
        );
        assert_eq!(
            parse_cli(&[
                "--uninstall".into(),
                "--silent".into(),
                "--purge-data".into()
            ])
            .unwrap(),
            CliAction::SilentUninstall {
                dir: None,
                purge_data: true,
            }
        );
        assert_eq!(
            parse_cli(&[
                "--pack".into(),
                "a".into(),
                "b".into(),
                "0.1.0".into(),
                "out".into()
            ])
            .unwrap(),
            CliAction::Pack {
                stub: PathBuf::from("a"),
                app_exe: PathBuf::from("b"),
                version: "0.1.0".into(),
                out_setup: PathBuf::from("out"),
            }
        );
    }

    #[test]
    fn install_dir_validation_blocks_roots_and_system_dirs() {
        assert!(validate_install_dir(r"C:\Users\alice\AppData\Local\omnirec").is_ok());
        assert!(validate_install_dir(r"D:\工具\omnirec").is_ok());
        assert_eq!(
            validate_install_dir(" \u{feff} \u{202a}C:\\Users\\alice\\omnirec\u{202c} ").unwrap(),
            PathBuf::from(r"C:\Users\alice\omnirec")
        );
        assert_eq!(
            validate_install_dir("C:/Temp/omnirec/").unwrap(),
            PathBuf::from(r"C:\Temp\omnirec")
        );
        assert_eq!(
            validate_install_dir(r"D:\Apps\omnirec\\\").unwrap(),
            PathBuf::from(r"D:\Apps\omnirec")
        );
        for bad in [
            "",
            "   ",
            "relative\\dir",
            r"C:\",
            r"C:\Windows",
            r"C:\safe\..\Windows",
            r"\\?\C:\Windows",
            r"\\server\share\",
            r"C:\Program Files",
            "C:\\Bad\nPath",
        ] {
            assert!(
                validate_install_dir(bad).is_err(),
                "expected invalid install dir: {bad:?}"
            );
        }
    }

    #[test]
    fn entered_path_rejects_nul_instead_of_installing_to_a_prefix() {
        for raw in ["\0C:\\Apps", "C:\\Apps\0", "C:\\Apps\0\\omnirec"] {
            assert!(validate_install_dir(raw).unwrap_err().contains("U+0000"));
        }
    }

    #[test]
    fn preserved_directory_requires_evidence_of_product_ownership() {
        let root = tempfile::tempdir().unwrap();
        assert!(!is_reusable_preserved_dir(root.path()));

        let only_recording = root.path().join("only-recording");
        std::fs::create_dir_all(only_recording.join("Recording")).unwrap();
        assert!(!is_reusable_preserved_dir(&only_recording));

        let both = root.path().join("both");
        std::fs::create_dir_all(both.join("data")).unwrap();
        std::fs::create_dir_all(both.join("Recording")).unwrap();
        assert!(!is_reusable_preserved_dir(&both));
        std::fs::write(both.join(MARKER), "a".repeat(64)).unwrap();
        assert!(is_reusable_preserved_dir(&both));

        let foreign_file = root.path().join("foreign-file");
        std::fs::create_dir_all(foreign_file.join("data")).unwrap();
        std::fs::write(foreign_file.join("other.txt"), b"x").unwrap();
        assert!(!is_reusable_preserved_dir(&foreign_file));

        let foreign_dir = root.path().join("foreign-dir");
        std::fs::create_dir_all(foreign_dir.join("OtherApp")).unwrap();
        assert!(!is_reusable_preserved_dir(&foreign_dir));
    }

    #[test]
    fn browsed_folder_appends_omnirec_subdir_unless_already_named_or_existing() {
        let root = tempfile::tempdir().unwrap();

        let parent = root.path().join("Apps");
        std::fs::create_dir_all(&parent).unwrap();
        assert_eq!(normalize_browsed_dir(&parent), parent.join("omnirec"));

        let already_named = root.path().join("OmniRec");
        std::fs::create_dir_all(&already_named).unwrap();
        assert_eq!(normalize_browsed_dir(&already_named), already_named);

        let lower_named = root.path().join("omnirec");
        std::fs::create_dir_all(&lower_named).unwrap();
        assert_eq!(normalize_browsed_dir(&lower_named), lower_named);

        let existing_custom = root.path().join("MyStudio");
        std::fs::create_dir_all(&existing_custom).unwrap();
        std::fs::write(existing_custom.join("omnirec.exe"), b"exe").unwrap();
        assert_eq!(
            normalize_browsed_dir(&existing_custom),
            existing_custom.join("omnirec")
        );

        let preserved_custom = root.path().join("KeptData");
        std::fs::create_dir_all(preserved_custom.join("data")).unwrap();
        assert_eq!(
            normalize_browsed_dir(&preserved_custom),
            preserved_custom.join("omnirec")
        );

        // Windows drive root path appends the default install subdirectory.
        assert_eq!(
            normalize_browsed_dir(Path::new(r"D:\")),
            Path::new(r"D:\").join("omnirec")
        );
    }

    #[test]
    fn uninstaller_exe_defaults_to_uninstall_without_flag() {
        assert_eq!(
            parse_cli_for_exe(Some(Path::new("uninstall.exe")), false, &[]).unwrap(),
            CliAction::GuiUninstall
        );
        for name in ["remove-omnirec.exe", "damaged-setup.exe"] {
            assert!(parse_cli_for_exe(Some(Path::new(name)), false, &["--silent".into()]).is_err());
        }
        assert_eq!(
            parse_cli_for_exe(
                Some(Path::new("/tmp/UNINSTALL.EXE")),
                false,
                &["--silent".into(), "--purge-data".into()]
            )
            .unwrap(),
            CliAction::SilentUninstall {
                dir: None,
                purge_data: true,
            }
        );
        assert_eq!(
            parse_cli_for_exe(
                Some(Path::new("OmniRec-v1.0.0-Windows-x64-setup.exe")),
                true,
                &[]
            )
            .unwrap(),
            CliAction::GuiInstall
        );
    }

    #[test]
    fn target_dir_policy_allows_moved_or_registry_lost_omnirec_but_blocks_foreign_dirs() {
        let root = tempfile::tempdir().unwrap();

        // 1. Registry-lost OmniRec installation directory with receipt is allowed to upgrade/repair in place.
        let lost_reg = root.path().join("omnirec-moved");
        std::fs::create_dir_all(&lost_reg).unwrap();
        std::fs::write(lost_reg.join("omnirec.exe"), b"old-exe").unwrap();
        assert!(check_target_dir_policy(&lost_reg, None).is_err());
        let (_, hash) = crate::payload::sha256_file(&lost_reg.join("omnirec.exe")).unwrap();
        std::fs::write(lost_reg.join(MARKER), hash).unwrap();
        assert!(check_target_dir_policy(&lost_reg, None).is_ok());

        // 2. Old registered path no longer exists (user moved folder) -> upgrading new location succeeds.
        let stale_reg = root.path().join("omnirec-old-gone");
        assert!(check_target_dir_policy(&lost_reg, Some(&stale_reg)).is_ok());

        // 3. Another active registered installation still exists -> refuse duplicate install elsewhere.
        let other_dir = root.path().join("omnirec-second");
        assert!(check_target_dir_policy(&other_dir, Some(&lost_reg)).is_err());

        // 4. Registered installation itself -> allowed.
        assert!(check_target_dir_policy(&lost_reg, Some(&lost_reg)).is_ok());

        // 5. Foreign non-empty directory (even with uninstall.exe, but no omnirec.exe) -> blocked.
        let foreign = root.path().join("OtherApp");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("uninstall.exe"), b"other").unwrap();
        assert!(check_target_dir_policy(&foreign, None).is_err());

        let nonempty = root.path().join("NonEmpty");
        std::fs::create_dir(&nonempty).unwrap();
        std::fs::write(nonempty.join("sentinel.txt"), b"keep").unwrap();
        assert!(matches!(
            check_target_dir_policy(&nonempty, None),
            Err(TargetDirError::NonEmpty)
        ));
    }

    #[test]
    fn install_reparse_tag_whitelist_allows_cloud_files_and_rejects_links() {
        assert!(is_cloud_files_reparse_tag(0x9000_001A));
        assert!(is_cloud_files_reparse_tag(0x9000_101A));
        assert!(is_cloud_files_reparse_tag(0x9000_F01A));
        assert!(is_allowed_install_reparse_tag(0x9000_001A));
        for nibble in 1..=0xF {
            assert!(
                is_allowed_install_reparse_tag(0x9000_001A | (nibble << 12)),
                "CLOUD_{nibble:X} must be allowed"
            );
        }
        assert!(is_allowed_install_reparse_tag(IO_REPARSE_TAG_ONEDRIVE));
        assert!(is_allowed_install_reparse_tag(0x8000_0021));
        assert!(!is_cloud_files_reparse_tag(0x8000_0021));
        for rejected in [
            0xA000_000C, // IO_REPARSE_TAG_SYMLINK
            0xA000_0003, // IO_REPARSE_TAG_MOUNT_POINT
            0x9000_001B, // not a cloud-files pattern match
            0x9000_FF1A,
            0x8000_0000,
            0,
        ] {
            assert!(
                !is_allowed_install_reparse_tag(rejected),
                "tag {rejected:#010x} must be rejected"
            );
        }
    }

    #[test]
    fn find_first_file_path_strips_trailing_backslashes_except_drive_roots() {
        let mut directory: Vec<u16> = r"C:\Users\alice\omnirec\\".encode_utf16().collect();
        strip_find_first_file_trailing_separator(&mut directory);
        assert_eq!(
            String::from_utf16(&directory).unwrap(),
            r"C:\Users\alice\omnirec"
        );

        let mut drive_root: Vec<u16> = r"C:\".encode_utf16().collect();
        strip_find_first_file_trailing_separator(&mut drive_root);
        assert_eq!(String::from_utf16(&drive_root).unwrap(), r"C:\");

        let mut unc: Vec<u16> = r"\\server\share\".encode_utf16().collect();
        strip_find_first_file_trailing_separator(&mut unc);
        assert_eq!(String::from_utf16(&unc).unwrap(), r"\\server\share");
    }

    #[test]
    fn cli_rejects_unknown_flags() {
        let err = parse_cli(&["--unknown-flag".into()]).unwrap_err();
        assert!(
            err.contains("--unknown-flag"),
            "未知参数必须显式报错: {err}"
        );
        assert!(parse_cli(&["--silent".into(), "stray-arg".into()]).is_err());
    }
}
