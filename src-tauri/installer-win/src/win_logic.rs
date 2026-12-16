//! Pure cross-platform helpers for Windows-specific installer behavior.
//! Platform handles and COM stay in `win_os`; the decision logic lives here so
//! unit tests run on macOS and Windows CI alike.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Parse `tasklist.exe` output for the OmniRec process. Any failure to run the
/// query is fail-closed: callers must not assume the app is stopped.
pub(crate) fn parse_tasklist_output(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<bool, String> {
    if !success {
        let stderr = String::from_utf8_lossy(stderr);
        let stdout = String::from_utf8_lossy(stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        if detail.is_empty() {
            return Err("无法确认 OmniRec 是否正在运行，请先关闭应用后重试".into());
        }
        return Err(format!(
            "无法确认 OmniRec 是否正在运行，请先关闭应用后重试：{detail}"
        ));
    }
    Ok(String::from_utf8_lossy(stdout)
        .to_ascii_lowercase()
        .contains("omnirec.exe"))
}

/// Resolve `.lnk` file paths (not directories). Start Menu shortcuts intentionally
/// prefer the `APPDATA` environment override first so isolated smoke/upgrade tests
/// keep their shortcuts inside their temporary profile; only when it is absent do
/// we fall back to the shell known folder. Desktop uses the shell known folder so
/// redirected/OneDrive desktops are respected.
pub(crate) fn resolve_shortcut_paths(
    desktop: bool,
    appdata: Option<&OsStr>,
    programs_fallback: Option<&Path>,
    desktop_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(appdata) = appdata.filter(|value| !value.is_empty()) {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    } else if let Some(programs) = programs_fallback {
        dirs.push(programs.to_path_buf());
    }
    if desktop {
        if let Some(desktop_dir) = desktop_dir {
            dirs.push(desktop_dir.to_path_buf());
        }
    }
    dirs.into_iter()
        .map(|dir| dir.join("OmniRec.lnk"))
        .collect()
}

/// Normalize a Windows path string for case-insensitive shortcut comparison.
fn normalize_shortcut_path(raw: &str) -> String {
    let mut value = raw.trim().replace('/', "\\");
    if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
        value = format!(r"\\{unc}");
    } else if let Some(local) = value.strip_prefix(r"\\?\") {
        value = local.to_string();
    }
    while value.ends_with('\\') && value.len() > 3 {
        value.pop();
    }
    value.to_lowercase()
}

pub(crate) fn shortcut_target_matches(actual: &str, expected: &str) -> bool {
    let actual = actual.trim();
    !actual.is_empty() && normalize_shortcut_path(actual) == normalize_shortcut_path(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tasklist_output_reports_running_stopped_and_fetch_failures() {
        assert_eq!(
            parse_tasklist_output(
                true,
                b"omnirec.exe                 4242 Console                    1     55,000 K\r\n",
                b""
            ),
            Ok(true)
        );
        assert_eq!(
            parse_tasklist_output(
                true,
                "信息: 没有运行的任务匹配指定标准。\r\n".as_bytes(),
                b""
            ),
            Ok(false)
        );
        assert_eq!(
            parse_tasklist_output(
                true,
                b"INFO: No tasks are running which match the specified criteria.\r\n",
                b""
            ),
            Ok(false)
        );

        for (stdout, stderr, expected_detail) in [
            (b"".as_slice(), b"access denied".as_slice(), "access denied"),
            (
                b"tasklist failed".as_slice(),
                b"".as_slice(),
                "tasklist failed",
            ),
            (b"".as_slice(), b"".as_slice(), ""),
        ] {
            let error = parse_tasklist_output(false, stdout, stderr)
                .expect_err("tasklist failure must never report not running");
            assert!(
                error.contains("无法确认 OmniRec 是否正在运行"),
                "unexpected error: {error}"
            );
            assert!(
                error.contains(expected_detail),
                "missing detail `{expected_detail}` in {error}"
            );
        }
    }

    #[test]
    fn shortcut_paths_prefer_appdata_override_and_keep_desktop_known_folder() {
        let appdata = Path::new("profile-roaming");
        let programs = Path::new("known-programs");
        let desktop = Path::new("known-desktop");

        let both = resolve_shortcut_paths(
            true,
            Some(appdata.as_os_str()),
            Some(programs),
            Some(desktop),
        );
        assert_eq!(
            both,
            vec![
                appdata
                    .join(r"Microsoft\Windows\Start Menu\Programs")
                    .join("OmniRec.lnk"),
                desktop.join("OmniRec.lnk"),
            ]
        );
        assert!(
            both.iter().all(|path| path.ends_with("OmniRec.lnk")),
            "stage_shortcut callers expect .lnk file paths: {both:?}"
        );

        let start_only = resolve_shortcut_paths(
            false,
            Some(appdata.as_os_str()),
            Some(programs),
            Some(desktop),
        );
        assert_eq!(
            start_only,
            vec![appdata
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join("OmniRec.lnk")]
        );

        for empty in [None, Some(OsStr::new(""))] {
            let fallback = resolve_shortcut_paths(true, empty, Some(programs), Some(desktop));
            assert_eq!(
                fallback,
                vec![programs.join("OmniRec.lnk"), desktop.join("OmniRec.lnk")]
            );
            assert!(
                fallback.iter().all(|path| path.ends_with("OmniRec.lnk")),
                "fallback paths must end with OmniRec.lnk: {fallback:?}"
            );
        }

        assert!(
            resolve_shortcut_paths(true, Some(appdata.as_os_str()), None, Some(desktop))
                .contains(&desktop.join("OmniRec.lnk"))
        );
        assert!(
            resolve_shortcut_paths(true, Some(appdata.as_os_str()), None, None)
                .iter()
                .all(|path| !path.to_string_lossy().contains("desktop"))
        );
    }

    #[test]
    fn shortcut_target_comparison_is_case_and_separator_insensitive() {
        assert!(shortcut_target_matches(
            r"C:\Users\Alice\AppData\Local\OmniRec\omnirec.exe",
            r"c:\users\alice\appdata\local\omnirec\omnirec.exe"
        ));
        assert!(shortcut_target_matches(
            r"\\?\C:\Users\Alice\OmniRec\omnirec.exe",
            r"C:\Users\Alice\OmniRec\omnirec.exe"
        ));
        assert!(shortcut_target_matches(
            r"C:/Users/Alice/OmniRec/omnirec.exe",
            r"C:\Users\Alice\OmniRec\omnirec.exe"
        ));
        assert!(!shortcut_target_matches(
            r"C:\Users\Alice\Elsewhere\omnirec.exe",
            r"C:\Users\Alice\OmniRec\omnirec.exe"
        ));
        assert!(!shortcut_target_matches(
            "",
            r"C:\Users\Alice\OmniRec\omnirec.exe"
        ));
    }
}
