use super::{release, Notice, Target};
use crate::{
    i18n::text,
    state::AppState,
    update_bridge::{self, Plan},
};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Duration,
};
use tauri::Manager;

#[cfg(target_os = "macos")]
mod mac;
static COMMIT: Mutex<Option<(ChildStdin, String)>> = Mutex::new(None);
static WAITING: AtomicBool = AtomicBool::new(false);

pub fn automatic_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        release::test_key().is_some() || mac::team(&mac::current().unwrap_or_default()).is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        cfg!(windows)
    }
}

pub fn helper_mode() -> bool {
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("--apply-update") {
        if let Err(err) = mac::run() {
            eprintln!("{err}");
        }
        return true;
    }
    false
}

fn space(path: &Path, size: u64) -> Result<()> {
    ensure!(
        crate::disk::free_bytes(path).is_some_and(|bytes| bytes > size),
        Notice(text(
            "更新所需空间不足，请释放磁盘空间后重试。",
            "Not enough space to update. Free up disk space and retry."
        ))
    );
    Ok(())
}

pub(super) fn preflight(path: &Path, target: &Target) -> Result<()> {
    target.validate_file(path)?;
    let exe = std::env::current_exe()?;
    let parent = exe.parent().context("Unknown installation")?;
    space(parent, target.asset.size * 5 + 128 * 1024 * 1024)?;
    #[cfg(target_os = "macos")]
    mac::check(path, &target.version)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        ensure!(
            parent.join(".omnirec-install").is_file(),
            Notice(text(
                "请使用安装版更新",
                "Update requires an installed copy"
            ))
        );
        let result = Command::new(path)
            .arg("--self-test")
            .creation_flags(0x08000000)
            .output()?;
        ensure!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout)
                    .starts_with(&format!("self-test ok: v{} ", target.version)),
            "Invalid installer"
        );
    }
    Ok(())
}

fn verify_profile(data: &Path, challenge: &str) -> Result<()> {
    let db = data.join("omnirec.db");
    let meta = db.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() > 0
            && crate::secret::Secret::matches(&data.join("secret.bin"), challenge),
        Notice(text(
            "数据库或配套密钥异常，升级已停止",
            "Database or paired key could not be verified"
        ))
    );
    let conn =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    ensure!(check == "ok", "Database check failed");
    Ok(())
}

fn prepare(
    data: PathBuf,
    challenge: String,
    package: PathBuf,
    target: Target,
) -> Result<(ChildStdin, String)> {
    let old = env!("CARGO_PKG_VERSION");
    release::verify(&target.raw, old)?.remember(&data)?;
    verify_profile(&data, &challenge)?;
    let mut bytes = 64 * 1024 * 1024;
    for name in ["omnirec.db", "omnirec.db-wal", "omnirec.db-shm"] {
        bytes += fs::metadata(data.join(name))
            .map(|m| m.len())
            .unwrap_or_default();
    }
    space(&data, bytes)?;
    target.validate_file(&package)?;
    let plan = Plan {
        pid: std::process::id(),
        nonce: uuid::Uuid::new_v4().to_string(),
        data,
        old: old.into(),
        new: target.version,
        challenge,
        package,
        manifest: target.raw,
        executable: std::env::current_exe()?,
    };
    #[cfg(windows)]
    let mut cmd = Command::new(&plan.package);
    #[cfg(not(windows))]
    let mut cmd = Command::new(&plan.executable);
    for key in ["NONCE", "DATA", "VERSION", "CHALLENGE"] {
        cmd.env_remove(format!("OMNIREC_UPGRADE_{key}"));
    }
    let mut child = cmd
        .arg("--apply-update")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("Update pipe")?;
    writeln!(input, "{}", serde_json::to_string(&plan)?)?;
    let mut reader = BufReader::new(child.stdout.take().context("Update handshake")?);
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    ensure!(
        reply.trim() == format!("ready {}", plan.nonce),
        Notice(text(
            "无法准备升级，请检查安装目录和权限，或使用手动安装",
            "Unable to stage the update. Check install permissions or install manually."
        ))
    );
    Ok((input, plan.nonce))
}

pub async fn apply(app: &tauri::AppHandle, ticket: &str) -> Result<()> {
    let _guard = super::DownloadGuard::try_acquire().context("Update already in progress")?;
    let state = app.state::<AppState>();
    let busy = text(
        "仍有任务在进行，请等待完成",
        "Wait for active tasks to finish",
    );
    ensure!(
        crate::lifecycle::active_tasks(&state).is_empty() && crate::post::active_count() == 0,
        Notice(busy)
    );
    let target = super::READY
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(id, _)| id == ticket)
        .map(|(_, t)| t.clone())
        .context("Check the update again")?;
    let package = target.file(&super::cache(&state));
    let data = PathBuf::from(&state.info.data_dir);
    let challenge = state.db.upgrade_challenge()?;
    let handoff = tokio::time::timeout(
        Duration::from_secs(120),
        tauri::async_runtime::spawn_blocking(move || prepare(data, challenge, package, target)),
    )
    .await???;
    ensure!(
        crate::lifecycle::commit_idle_quit(&state, || {
            if crate::post::active_count() != 0 || crate::lifecycle::force_quit() {
                return false;
            }
            *COMMIT.lock().unwrap() = Some(handoff);
            true
        }),
        Notice(busy)
    );
    super::READY.lock().unwrap().take();
    crate::lifecycle::cancel_auto_quit();
    crate::lifecycle::quit_now(app);
    Ok(())
}

pub fn complete_drain() {
    if let Some((mut input, nonce)) = COMMIT.lock().unwrap().take() {
        let _ = writeln!(input, "commit {nonce}");
    }
}

fn journal(data: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(data.join("update-state.json")).ok()?).ok()
}

pub fn before_start(data: &Path) -> Result<()> {
    if let Ok(nonce) = std::env::var("OMNIREC_UPGRADE_NONCE") {
        ensure!(
            uuid::Uuid::parse_str(&nonce).is_ok()
                && std::env::var("OMNIREC_UPGRADE_VERSION")? == env!("CARGO_PKG_VERSION")
                && Path::new(&std::env::var_os("OMNIREC_UPGRADE_DATA").context("Missing profile")?)
                    == data,
            "Wrong version or data directory"
        );
        let j = journal(data).context("Missing transaction")?;
        ensure!(
            j["stage"] == "starting" && j["nonce"] == nonce,
            "Invalid update session"
        );
        verify_profile(data, &std::env::var("OMNIREC_UPGRADE_CHALLENGE")?)?;
        WAITING.store(true, Ordering::Release);
    } else if data.join("update.lock").try_exists()? {
        let _guard = update_bridge::lock(data)?;
        if journal(data).is_some() {
            ensure!(
                data.join("omnirec.db").is_file()
                    && fs::metadata(data.join("secret.bin"))?.len() == 32,
                "Incomplete update profile"
            );
        }
    }
    Ok(())
}

pub fn waiting_for_ui() -> bool {
    WAITING.load(Ordering::Acquire)
}

pub fn app_ready(state: &AppState) -> Result<String> {
    let data = Path::new(&state.info.data_dir);
    if waiting_for_ui() {
        let nonce = std::env::var("OMNIREC_UPGRADE_NONCE")?;
        verify_profile(data, &std::env::var("OMNIREC_UPGRADE_CHALLENGE")?)?;
        fs::write(data.join(format!("ready-{nonce}")), &state.info.version)?;
        WAITING.store(false, Ordering::Release);
        return Ok("installed".into());
    }
    if let Some(j) = journal(data) {
        let stage = j["stage"].as_str().unwrap_or_default();
        if stage != "installed" && update_bridge::lock(data).is_ok() {
            return Ok(stage.into());
        }
    }
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upgrade_never_regenerates_a_missing_or_mismatched_key() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let db = crate::db::Db::open(&data.join("omnirec.db")).unwrap();
        let challenge = db.upgrade_challenge().unwrap();
        verify_profile(data, &challenge).unwrap();
        let key = data.join("secret.bin");
        fs::rename(&key, data.join("original")).unwrap();
        assert!(verify_profile(data, &challenge).is_err());
        assert!(!key.exists());
        fs::write(&key, [0; 32]).unwrap();
        assert!(verify_profile(data, &challenge).is_err());
        assert_eq!(fs::read(&key).unwrap(), vec![0; 32]);
    }
}
