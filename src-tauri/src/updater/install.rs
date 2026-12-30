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
mod probe;
use probe::Probe;
#[cfg(windows)]
mod windows;
static COMMIT: Mutex<Option<(ChildStdin, String)>> = Mutex::new(None);
static WAITING: AtomicBool = AtomicBool::new(false);

pub fn automatic_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::current().is_ok()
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
    let probe = Probe::new(60, Some(&super::CANCEL));
    probe.check()?;
    target.validate_file(path)?;
    probe.check()?;
    let exe = std::env::current_exe()?;
    let parent = exe.parent().context("Unknown installation")?;
    space(parent, target.asset.size * 5 + 128 * 1024 * 1024)?;
    #[cfg(target_os = "macos")]
    mac::check(path, &target.version, &probe)?;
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
        let result = probe.run(
            Command::new(path)
                .arg("--self-test")
                .creation_flags(0x08000000),
        )?;
        ensure!(
            result.starts_with(&format!("self-test ok: v{} ", target.version)),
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
    check_existing(&data, true).context(Notice(text(
        "无法核对账号或密钥，请保留原数据并检查档案。",
        "Check your original profile and its key before updating.",
    )))?;
    let mut bytes = 64 * 1024 * 1024;
    for name in ["omnirec.db", "omnirec.db-wal", "omnirec.db-shm"] {
        bytes += fs::metadata(data.join(name))
            .map(|m| m.len())
            .unwrap_or_default();
    }
    let executable = std::env::current_exe()?;
    let parent = executable.parent().context("Invalid executable")?;
    let install_bytes = target
        .asset
        .size
        .saturating_mul(5)
        .saturating_add(fs::metadata(&executable)?.len())
        .saturating_add(128 * 1024 * 1024);
    if crate::disk::volume_key(parent) == crate::disk::volume_key(&data) {
        space(&data, bytes.saturating_add(install_bytes))?;
    } else {
        space(&data, bytes)?;
        space(parent, install_bytes)?;
    }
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

fn journal(data: &Path) -> Result<Option<serde_json::Value>> {
    let path = data.join("update-state.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        crate::update_files::regular(&path, false),
        "Invalid update record"
    );
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

// Do this before Db::open can create a key or migrate the original tables.
fn check_existing(data: &Path, required: bool) -> Result<()> {
    let path = data.join("omnirec.db");
    let key = data.join("secret.bin");
    if !path.try_exists()? {
        ensure!(
            !required
                && !key.try_exists()?
                && !data.join("omnirec.db-wal").try_exists()?
                && !data.join("omnirec.db-shm").try_exists()?,
            "Incomplete existing profile"
        );
        return Ok(());
    }
    ensure!(
        crate::update_files::regular(&path, false) && path.metadata()?.len() > 0,
        "Invalid database"
    );
    let secret = crate::secret::Secret::existing(&key).context("Missing or damaged profile key")?;
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    for (table, column) in [
        ("credential", "cookie"),
        ("credential_secret", "refresh_token"),
        ("credential_secret", "device_id"),
    ] {
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |r| r.get(0),
        )?;
        if !present {
            continue;
        }
        let mut st = conn.prepare(&format!(
            "SELECT {column} FROM {table} WHERE {column} IS NOT NULL"
        ))?;
        for stored in st.query_map([], |r| r.get::<_, String>(0))? {
            let stored = stored?;
            ensure!(
                !crate::secret::Secret::is_sealed(&stored) || secret.open(&stored).is_some(),
                "Unreadable profile credentials"
            );
        }
    }
    Ok(())
}

fn recover(data: &Path, j: &mut serde_json::Value) -> Result<()> {
    let stage = j["stage"].as_str().context("Missing stage")?;
    if matches!(stage, "installed" | "restored" | "acknowledged") {
        return Ok(());
    }
    let id = j["nonce"]
        .as_str()
        .filter(|n| crate::update_files::nonce(n))
        .context("Invalid transaction")?
        .to_owned();
    let new = j["new"] == env!("CARGO_PKG_VERSION");
    let old = j["old"] == env!("CARGO_PKG_VERSION");
    if j["protocol"] != 2 || (!new && !old) {
        // Legacy installations and subsequent manual repairs never use paths from an old transaction.
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    ensure!(
        j["executable"]
            .as_str()
            .is_some_and(|p| Path::new(p) == exe),
        "Different installation"
    );
    if matches!(
        stage,
        "replacing" | "restoring" | "starting" | "unconfirmed"
    ) {
        #[cfg(windows)]
        windows::reconcile(&id, new)?;
        #[cfg(target_os = "macos")]
        mac::validate(&mac::current()?, env!("CARGO_PKG_VERSION"))?;
        if old {
            ensure!(
                update_bridge::unchanged(data, &data.join(format!("upgrade-{id}"))),
                "Data changed. Preserve recovery files"
            );
        }
    } else {
        ensure!(
            old && matches!(stage, "snapshot" | "prepared"),
            "Unexpected update state"
        );
    }
    if new {
        // The helper died after installing the new executable. Complete the normal
        // health handshake locally and keep backups until the window is ready.
        WAITING.store(true, Ordering::Release);
    } else {
        j["stage"] = "restored".into();
        update_bridge::write_state(data, j)?;
        #[cfg(windows)]
        let _ = windows::cleanup(&id);
        #[cfg(target_os = "macos")]
        if let Some(v) = j["new"].as_str() {
            let _ = mac::cleanup(&id, v);
        }
    }
    Ok(())
}

pub fn before_start(data: &Path) -> Result<()> {
    let session = std::env::var("OMNIREC_UPGRADE_NONCE").ok();
    let _guard = if session.is_none()
        && (data.join("update.lock").try_exists()?
            || data.join("update-state.json").try_exists()?)
    {
        Some(update_bridge::lock(data)?)
    } else {
        None
    };
    let current = journal(data)?;
    check_existing(data, current.is_some())?;
    if let Some(nonce) = session {
        ensure!(
            crate::update_files::nonce(&nonce)
                && std::env::var("OMNIREC_UPGRADE_VERSION")? == env!("CARGO_PKG_VERSION")
                && Path::new(&std::env::var_os("OMNIREC_UPGRADE_DATA").context("Missing profile")?)
                    == data,
            "Wrong update destination"
        );
        let j = current.context("Missing transaction")?;
        ensure!(
            j["stage"] == "starting" && j["nonce"] == nonce,
            "Invalid update session"
        );
        verify_profile(data, &std::env::var("OMNIREC_UPGRADE_CHALLENGE")?)?;
        WAITING.store(true, Ordering::Release);
    } else if let Some(mut j) = current {
        recover(data, &mut j)?;
    }
    Ok(())
}

pub fn waiting_for_ui() -> bool {
    WAITING.load(Ordering::Acquire)
}
fn release_monitor() {
    WAITING.store(false, Ordering::Release);
}

// Serialize duplicate WebView notifications, including a reload during recovery.
// An error is terminal for this process: a retry must never confirm a consumed
// recovery sender after resume_work failed.
pub async fn app_ready(app: &tauri::AppHandle, state: &AppState) -> Result<String> {
    static CONFIRM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = CONFIRM.lock().await;
    let starting = waiting_for_ui();
    if starting {
        ensure!(!crate::lifecycle::force_quit(), "Startup aborted");
        let data = Path::new(&state.info.data_dir);
        verify_profile(data, &state.db.upgrade_challenge()?)?;
        check_existing(data, true)?;
        if let Err(error) = state.finish_upgrade(app).await {
            tracing::error!(%error, "Failed to resume after upgrade");
            crate::lifecycle::quit_now(app);
            anyhow::bail!("Startup recovery failed");
        }
        ensure!(!crate::lifecycle::force_quit(), "Startup aborted");
    }
    let status = acknowledge(state)?;
    if starting {
        release_monitor();
    }
    Ok(status)
}

fn acknowledge(state: &AppState) -> Result<String> {
    let data = Path::new(&state.info.data_dir);
    let Some(mut j) = journal(data)? else {
        ensure!(!waiting_for_ui(), "Missing transaction");
        return Ok(String::new());
    };
    if waiting_for_ui() {
        let nonce = j["nonce"]
            .as_str()
            .filter(|n| crate::update_files::nonce(n))
            .context("Invalid transaction")?
            .to_owned();
        let challenge = state.db.upgrade_challenge()?;
        verify_profile(data, &challenge)?;
        check_existing(data, true)?;
        ensure!(j["new"] == state.info.version, "Unexpected version");
        let connected = std::env::var("OMNIREC_UPGRADE_NONCE").is_ok();
        if connected {
            let mut receipt = tempfile::NamedTempFile::new_in(data)?;
            receipt.write_all(state.info.version.as_bytes())?;
            receipt.as_file().sync_all()?;
            receipt.persist(data.join(format!("ready-{nonce}")))?;
        }
        // The child can persist the receipt itself if the helper has quit.
        if !connected || update_bridge::lock(data).is_ok() {
            j["stage"] = "installed".into();
            update_bridge::write_state(data, &j)?;
            #[cfg(windows)]
            let _ = windows::cleanup(&nonce);
            #[cfg(target_os = "macos")]
            if let Some(v) = j["old"].as_str() {
                let _ = mac::cleanup(&nonce, v);
            }
        }
        let root = data.to_owned();
        let cache = super::cache(state);
        tauri::async_runtime::spawn_blocking(move || {
            for _ in 0..100 {
                if let Ok(_lock) = update_bridge::lock(&root) {
                    if journal(&root).is_ok_and(|r| {
                        r.is_some_and(|v| v["nonce"] == nonce && v["stage"] == "installed")
                    }) {
                        let _ = crate::update_files::retain_confirmed(&root, &nonce);
                        if let Some(_guard) = super::DownloadGuard::try_acquire() {
                            let _ = crate::update_files::clear_cache(&cache, None);
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        return Ok("installed".into());
    }
    let status = j["stage"].as_str().unwrap_or_default().to_owned();
    if !matches!(status.as_str(), "installed" | "acknowledged") {
        let _guard = update_bridge::lock(data)?;
        j["stage"] = "acknowledged".into();
        update_bridge::write_state(data, &j)?;
        return Ok(status);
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

    #[test]
    fn missing_key_and_same_length_wrong_key_never_open_an_existing_profile() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path();
        check_existing(d, false).unwrap();
        let db = crate::db::Db::open(&d.join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO credential(platform,cookie,updated_at) VALUES('fixture','synthetic',0)",
        )
        .unwrap();
        db.reseal_credentials().unwrap();
        drop(db);
        check_existing(d, true).unwrap();
        fs::rename(d.join("secret.bin"), d.join("saved")).unwrap();
        assert!(check_existing(d, false).is_err());
        assert!(!d.join("secret.bin").exists());
        fs::write(d.join("secret.bin"), [17; 32]).unwrap();
        assert!(check_existing(d, true).is_err());
    }

    #[test]
    fn upgrade_rejects_unreadable_account_metadata_even_with_a_valid_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("omnirec.db")).unwrap();
        db.exec_batch_for_test(
            "INSERT INTO credential(platform, cookie, updated_at) VALUES('fixture', 'synthetic', 'invalid-date')",
        ).unwrap();
        db.reseal_credentials().unwrap();
        check_existing(dir.path(), true).unwrap();
        assert!(crate::credential::try_load_from_db(&db).is_err());
    }

    #[test]
    fn retained_profile_survives_and_explicit_purge_can_start_fresh() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path();
        drop(crate::db::Db::open(&d.join("omnirec.db")).unwrap());
        drop(update_bridge::lock(d).unwrap());
        update_bridge::write_state(d, &serde_json::json!({"stage":"installed"})).unwrap();
        crate::uninstall_mac::clean_dirs(d, &d.join("cache"), &d.join("logs"), &[], false).unwrap();
        before_start(d).unwrap();
        assert!(d.join("secret.bin").exists());
        crate::uninstall_mac::clean_dirs(d, &d.join("cache"), &d.join("logs"), &[], true).unwrap();
        before_start(d).unwrap();
        assert!(!d.join("update-state.json").exists() && !d.join("update.lock").exists());
    }

    #[test]
    fn rollback_refuses_row_changes_even_if_the_schema_is_the_same() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path();
        let point = d.join("copy");
        fs::create_dir(&point).unwrap();
        let db = crate::db::Db::open(&d.join("omnirec.db")).unwrap();
        db.set_setting("test", "before").unwrap();
        drop(db);
        for file in ["omnirec.db", "secret.bin"] {
            fs::copy(d.join(file), point.join(file)).unwrap();
        }
        assert!(update_bridge::unchanged(d, &point));
        let db = crate::db::Db::open(&d.join("omnirec.db")).unwrap();
        db.set_setting("test", "after").unwrap();
        assert!(!update_bridge::unchanged(d, &point));
        drop(db);
        assert!(!update_bridge::unchanged(d, &point));
    }

    #[test]
    fn interrupted_snapshot_recovers_once_without_replacing_user_data() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path();
        let mut j = serde_json::json!({"protocol":2,"stage":"snapshot","nonce":uuid::Uuid::new_v4().to_string(),
            "executable":std::env::current_exe().unwrap(),"old":env!("CARGO_PKG_VERSION"),"new":"99.0.0"});
        recover(d, &mut j).unwrap();
        assert_eq!(journal(d).unwrap().unwrap()["stage"], "restored");
        recover(d, &mut j).unwrap();
        assert_eq!(j["stage"], "restored");
    }
}
