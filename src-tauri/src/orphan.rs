//! Inspect the recorder's final output argument before touching a surviving process.
use std::path::Path;

fn exe_eq(actual: &str, expected: &str) -> bool {
    if cfg!(windows) {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

/// 进程枚举时只读内存里的手动配置与默认可执行文件名，避免对每个 OS 进程反复拉起 `ffmpeg -version`。
fn expected_executables() -> Vec<String> {
    let default = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let mut names = vec![default.to_string()];
    if let Some(configured) = crate::ffmpeg::configured_path() {
        if let Some(name) = configured.file_name().and_then(|n| n.to_str()) {
            if !names.iter().any(|item| exe_eq(item, name)) {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn matches_executable(name: &str, expected: &[String]) -> bool {
    let Some(actual) = Path::new(name).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    expected.iter().any(|value| exe_eq(actual, value))
}

fn same_executable(name: &str) -> bool {
    matches_executable(name, &expected_executables())
}

fn recording_args(args: &[String], path: &Path) -> bool {
    let Some(output) = args.last() else {
        return false;
    };
    let expected = crate::segment::parts_pattern(path);
    path.is_absolute()
        && args.windows(2).any(|p| p[0] == "-f" && p[1] == "segment")
        && Path::new(output) == Path::new(&expected)
}

#[cfg(windows)]
fn split_windows(command: &str) -> Option<Vec<String>> {
    use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    let wide: Vec<_> = command.encode_utf16().chain(Some(0)).collect();
    let mut count = 0;
    // The API returns a single LocalAlloc block of NUL-terminated strings.
    unsafe {
        let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
        if argv.is_null() {
            return None;
        }
        let args = std::slice::from_raw_parts(argv, count as usize)
            .iter()
            .map(|&p| {
                let mut len = 0;
                while *p.add(len) != 0 {
                    len += 1;
                }
                String::from_utf16(std::slice::from_raw_parts(p, len)).ok()
            })
            .collect();
        LocalFree(argv.cast());
        args
    }
}

/// True when it is safe to finalize the session. An inaccessible process stays pending.
#[cfg(any(windows, test))]
fn classify_denied_process(
    name: Option<&str>,
    args: Option<&[String]>,
    path: &Path,
    expected: &[String],
) -> bool {
    let Some(name) = name else {
        return false;
    };
    if !matches_executable(name, expected) {
        return true;
    }
    let Some(args) = args else {
        return false;
    };
    !recording_args(args, path)
}

#[cfg(windows)]
fn windows_process_info(pid: u32) -> Option<(String, Option<String>)> {
    let script = format!(
        r#"[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' -ErrorAction Stop | Select-Object Name,CommandLine | ConvertTo-Json -Compress"#
    );
    let mut cmd = crate::process::background("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let info = cmd
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())?;
    let name = info["Name"].as_str()?.to_string();
    let command_line = info["CommandLine"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    Some((name, command_line))
}

#[cfg(windows)]
pub fn stop_if_owned(pid: u32, path: &Path) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::*,
    };
    // Keep the handle through inspection, termination and wait. A reused numeric
    // PID can never redirect TerminateProcess to a different process.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let code = std::io::Error::last_os_error().raw_os_error();
        if code == Some(ERROR_INVALID_PARAMETER as i32) {
            return true;
        }
        if code == Some(ERROR_ACCESS_DENIED as i32) {
            // 目标可能是 SYSTEM/其他用户的高权限进程（含 PID 被系统进程复用的
            // 场景）。只读查询 CIM 进程名与命令行：非 ffmpeg 直接判定安全；
            // 查不到或仍是本应用命令行对应的 ffmpeg 时保持保守，继续延后恢复。
            let Some((name, command_line)) = windows_process_info(pid) else {
                return false;
            };
            let args = command_line.as_deref().and_then(split_windows);
            let safe = classify_denied_process(
                Some(name.as_str()),
                args.as_deref(),
                path,
                &expected_executables(),
            );
            if !safe {
                tracing::warn!(pid, name = %name, "无法打开或终止该 FFmpeg 进程，继续延后恢复");
            }
            return safe;
        }
        return false;
    }
    let _owner = unsafe { OwnedHandle::from_raw_handle(handle) };
    let exited = |timeout| unsafe { WaitForSingleObject(handle, timeout) == WAIT_OBJECT_0 };
    if exited(0) {
        return true;
    }
    let Some((name, command_line)) = windows_process_info(pid) else {
        return exited(0);
    };
    if !same_executable(&name) {
        return true;
    }
    let Some(args) = command_line.as_deref().and_then(split_windows) else {
        return exited(0);
    };
    if !recording_args(&args, path) {
        return true;
    }
    unsafe {
        TerminateProcess(handle, 1);
    }
    exited(3000)
}

#[cfg(target_os = "macos")]
fn process_args(pid: i32) -> Option<Vec<String>> {
    // KERN_PROCARGS2 provides argc, executable path, padding, then real argv.
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0;
    unsafe {
        if libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(size);
        let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
        let tail = buf.get(4..)?;
        let end = tail.iter().position(|b| *b == 0)?;
        let arguments = &tail[end..];
        let start = arguments.iter().position(|b| *b != 0)?;
        let mut args: Vec<String> = arguments[start..]
            .split(|b| *b == 0)
            .take(argc)
            .map(|arg| String::from_utf8(arg.to_vec()).ok())
            .collect::<Option<_>>()?;
        if args.len() != argc || args.is_empty() {
            return None;
        }
        args[0] = std::str::from_utf8(&tail[..end]).ok()?.to_owned();
        Some(args)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_args(pid: i32) -> Option<Vec<String>> {
    let data = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args: Vec<String> = data
        .strip_suffix(&[0])?
        .split(|b| *b == 0)
        .map(|arg| String::from_utf8(arg.to_vec()).ok())
        .collect::<Option<_>>()?;
    *args.first_mut()? = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()?
        .to_str()?
        .to_owned();
    Some(args)
}

#[cfg(unix)]
fn unix_pid_is_foreign(owner_uid: Option<u32>, current_uid: u32, kill_eperm: bool) -> bool {
    kill_eperm || owner_uid.is_some_and(|uid| uid != current_uid)
}

#[cfg(unix)]
fn pid_belongs_to_other_user(pid: i32) -> bool {
    let current = unsafe { libc::getuid() };
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if ret == size {
            let info = unsafe { info.assume_init() };
            if unix_pid_is_foreign(Some(info.pbi_uid), current, false) {
                return true;
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(format!("/proc/{pid}")) {
            if unix_pid_is_foreign(Some(meta.uid()), current, false) {
                return true;
            }
        }
    }
    let kill_eperm = unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    unix_pid_is_foreign(None, current, kill_eperm)
}

#[cfg(unix)]
pub fn stop_if_owned(pid: u32, path: &Path) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    let verify = || {
        // EPERM / UID 不符说明该 PID 属于其他用户（例如 launchd/WindowServer），
        // 不可能是当前用户启动的 FFmpeg：返回 Some(false) 让调用方判为安全。
        if pid_belongs_to_other_user(pid) {
            return Some(false);
        }
        let args = process_args(pid)?;
        Some(args.first().is_some_and(|s| same_executable(s)) && recording_args(&args, path))
    };
    stop_unix_pid(
        pid,
        verify,
        std::time::Duration::from_secs(3),
        std::time::Duration::from_secs(2),
    )
}

#[cfg(unix)]
fn stop_unix_pid(
    pid: i32,
    verify_owned: impl Fn() -> Option<bool>,
    term_wait: std::time::Duration,
    kill_wait: std::time::Duration,
) -> bool {
    let gone = || unsafe {
        libc::kill(pid, 0) != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    };
    match verify_owned() {
        None => return gone(),
        Some(false) => return true,
        Some(true) => {}
    }
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        return gone();
    }
    let wait_until_gone = |limit: std::time::Duration| {
        let deadline = std::time::Instant::now() + limit;
        loop {
            if gone() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    if wait_until_gone(term_wait) {
        return true;
    }
    // 升级 SIGKILL 前重新核验 PID 身份，避免等待期间进程退出且 PID 被复用到无关进程。
    match verify_owned() {
        None => return gone(),
        Some(false) => return true,
        Some(true) => {}
    }
    tracing::warn!(pid, "孤儿录制进程忽略 SIGTERM，升级 SIGKILL 强杀");
    if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
        return gone();
    }
    wait_until_gone(kill_wait)
}

/// 核实并停止指定录制路径的遗留 ffmpeg，沿用孤儿收割的 PID 归属保护。
///
/// 标记缺失时仅在目录可读的情况下扫描并停止确实写着该路径的 ffmpeg；
/// 标记损坏、不可读或归属无法确认时返回 `false`，由调用方保留现场并延后恢复。
pub(crate) fn stop_marked_writer(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let marker = path.with_extension("ffmpeg.pid");
    match std::fs::read_to_string(&marker) {
        Ok(raw) => raw
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 0)
            .is_some_and(|pid| stop_if_owned(pid, path)),
        Err(err) => {
            err.kind() == std::io::ErrorKind::NotFound
                && path.parent().is_some_and(Path::is_dir)
                && stop_unmarked(path)
        }
    }
}

/// A missing sidecar alone cannot distinguish a clean stop from a surviving writer.
pub fn stop_unmarked(path: &Path) -> bool {
    recorder_pids().is_some_and(|pids| pids.into_iter().all(|pid| stop_if_owned(pid, path)))
}

#[cfg(windows)]
fn recorder_pids() -> Option<Vec<u32>> {
    let mut cmd = crate::process::background("powershell");
    cmd.args([
        "-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_Process | Select-Object Name,ProcessId)"
    ]);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct Process {
        #[serde(rename = "Name")]
        name: String,
        #[serde(rename = "ProcessId")]
        pid: u32,
    }
    let rows: Vec<Process> = serde_json::from_slice(&output.stdout).ok()?;
    if rows.is_empty() {
        return None;
    }
    let expected = expected_executables();
    Some(
        rows.into_iter()
            .filter(|p| matches_executable(&p.name, &expected))
            .map(|p| p.pid)
            .collect(),
    )
}

#[cfg(unix)]
fn recorder_pids() -> Option<Vec<u32>> {
    let output = std::process::Command::new("ps")
        .args(["-ww", "-axo", "pid=,comm="])
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    Some(parse_ps_pids(&output.stdout, &expected_executables()))
}

#[cfg(any(unix, test))]
fn parse_ps_pids(output: &[u8], expected: &[String]) -> Vec<u32> {
    output
        .split(|byte| *byte == b'\n')
        .filter_map(|bytes| {
            let line = std::str::from_utf8(bytes).ok()?.trim();
            let (pid, name) = line.split_once(char::is_whitespace)?;
            if !matches_executable(name.trim(), expected) {
                return None;
            }
            pid.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_ps_rows_do_not_hide_recorders() {
        let rows = b"garbage\n7 \xff\n 42 /test/ffmpeg\nnot-a-pid ffmpeg\n";
        assert_eq!(parse_ps_pids(rows, &["ffmpeg".into()]), vec![42]);
    }
    #[test]
    fn only_exact_segment_output_matches() {
        let root = std::env::temp_dir();
        let path = root.join("中文 50%").join("a.flv");
        let template = crate::segment::parts_pattern(&path);
        let mut args = vec![
            "ffmpeg".into(),
            "-i".into(),
            path.display().to_string(),
            "-f".into(),
            "segment".into(),
            template.clone(),
        ];
        assert!(recording_args(&args, &path));
        for other in [
            template.replace("a.part", "a.part2.part"),
            root.join("other/a.flv").display().to_string(),
        ] {
            *args.last_mut().unwrap() = other;
            assert!(!recording_args(&args, &path));
        }
        #[cfg(windows)]
        assert!(recording_args(
            &split_windows(&format!("ffmpeg.exe -i x -f segment \"{template}\"")).unwrap(),
            &path
        ));
    }

    #[test]
    fn executable_matcher_covers_default_and_custom_names_without_probing() {
        let default_exe = if cfg!(windows) {
            "C:\\tools\\FFMPEG.EXE"
        } else {
            "/opt/homebrew/bin/ffmpeg"
        };
        let expected = vec![
            if cfg!(windows) {
                "ffmpeg.exe".into()
            } else {
                "ffmpeg".into()
            },
            if cfg!(windows) {
                "custom-ffmpeg.exe".into()
            } else {
                "custom-ffmpeg".into()
            },
        ];
        assert!(matches_executable(default_exe, &expected));
        assert!(matches_executable(
            if cfg!(windows) {
                "D:\\bin\\Custom-FFmpeg.exe"
            } else {
                "/usr/local/bin/custom-ffmpeg"
            },
            &expected
        ));
        assert!(!matches_executable("/usr/bin/ffprobe", &expected));
        assert!(!matches_executable("/bin/sleep", &expected));
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "需要本机 FFmpeg 与 Windows CIM"]
    fn verify_live_owned_segment_process() {
        let dir = std::env::temp_dir().join(format!("中文 50% {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("a.mp4");
        let mut child = std::process::Command::new(crate::ffmpeg::binary())
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=size=128x96",
                "-map",
                "0:v",
                "-t",
                "12",
                "-c:v",
                "mpeg2video",
                "-f",
                "segment",
                "-segment_format",
                "mpegts",
                "-segment_time",
                "1",
            ])
            .arg(crate::segment::parts_pattern(&path))
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let unrelated = stop_if_owned(child.id(), &dir.join("a.part2.mp4"));
        let still_running = child.try_wait().unwrap().is_none();
        let stopped = stop_if_owned(child.id(), &path);
        let exit = child.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(unrelated && still_running && stopped && !exit.success());
    }

    #[cfg(unix)]
    #[test]
    fn unix_foreign_pid_classification_handles_uid_mismatch_and_eperm() {
        assert!(unix_pid_is_foreign(Some(0), 501, false));
        assert!(unix_pid_is_foreign(None, 501, true));
        assert!(!unix_pid_is_foreign(Some(501), 501, false));
        assert!(!unix_pid_is_foreign(None, 501, false));
        let current = std::process::id() as i32;
        assert!(
            !pid_belongs_to_other_user(current),
            "当前用户自己的进程不能误判为其他用户"
        );
    }

    #[test]
    fn windows_denied_pid_classification_only_trusts_non_ffmpeg_processes() {
        let path = std::env::temp_dir().join("omnirec-denied").join("a.flv");
        let template = crate::segment::parts_pattern(&path);
        let matching = vec![
            "ffmpeg.exe".to_string(),
            "-i".into(),
            "x".into(),
            "-f".into(),
            "segment".into(),
            template.clone(),
        ];
        let other_path = std::env::temp_dir()
            .join("omnirec-denied")
            .join("other.flv");
        let other_template = crate::segment::parts_pattern(&other_path);
        let unrelated = vec![
            "ffmpeg.exe".to_string(),
            "-i".into(),
            "other".into(),
            "-f".into(),
            "segment".into(),
            other_template,
        ];
        let ffmpeg = vec!["ffmpeg.exe".to_string()];
        assert!(classify_denied_process(
            Some("svchost.exe"),
            None,
            &path,
            &ffmpeg
        ));
        assert!(!classify_denied_process(
            Some("ffmpeg.exe"),
            Some(&matching),
            &path,
            &ffmpeg
        ));
        assert!(classify_denied_process(
            Some("ffmpeg.exe"),
            Some(&unrelated),
            &path,
            &ffmpeg
        ));
        assert!(!classify_denied_process(
            Some("ffmpeg.exe"),
            None,
            &path,
            &ffmpeg
        ));
        assert!(!classify_denied_process(None, None, &path, &ffmpeg));
    }

    #[cfg(unix)]
    #[test]
    fn stop_unix_pid_escalates_to_sigkill_when_sigterm_ignored() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::Command;
        use std::time::Duration;

        let mut child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; while :; do sleep 1; done"])
            .spawn()
            .expect("启动测试子进程");
        std::thread::sleep(Duration::from_millis(120));
        let pid = child.id() as i32;
        // 单独线程 reap，避免僵尸进程阻塞 kill(pid, 0) 返回 ESRCH。
        let reaper = std::thread::spawn(move || child.wait().expect("等待子进程退出"));
        let stopped = stop_unix_pid(
            pid,
            || Some(true),
            Duration::from_millis(200),
            Duration::from_secs(3),
        );
        let status = reaper.join().expect("回收线程不应 panic");
        assert!(stopped, "忽略 SIGTERM 的子进程必须升级 SIGKILL 终止");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "应由 SIGKILL 结束进程"
        );
    }
}
