//! Only the embedded verified payload can be installed. Keep both the installation
//! mutex and old files until the new main window confirms a successful startup.
use crate::{install, install_receipt, payload, update_bridge::Plan, win_os};
use std::{env, fs, io, path::Path, process::Command};

fn verify(dir: &Path, plan: &Plan) -> io::Result<()> {
    let exe = dir.join("omnirec.exe");
    if !install::same_location(&exe, &plan.executable)
        || win_os::read_installed_version().as_deref() != Some(&plan.old)
        || install::install_hash(dir) != Some(payload::sha256_file(&exe)?.1)
        || plan.new != env!("CARGO_PKG_VERSION")
    {
        return Err(io::Error::other("Installation changed"));
    }
    for name in FILES {
        if !dir.join(name).symlink_metadata()?.is_file() {
            return Err(io::Error::other("Unexpected installation file"));
        }
    }
    Ok(())
}

const FILES: [&str; 3] = ["omnirec.exe", "uninstall.exe", install::MARKER];

// Remove only this transaction's known copies after a confirmed start or
// complete rollback. Never recursively remove an installation directory.
fn discard_backup(backup: &Path) {
    for name in FILES {
        let _ = fs::remove_file(backup.join(name));
    }
    let _ = fs::remove_file(backup.join("hashes.json"));
    let _ = fs::remove_dir(backup);
}

fn register(dir: &Path, version: &str) -> io::Result<()> {
    let exe = dir.join("omnirec.exe");
    let kb = (exe.metadata()?.len() / 1024).min(u64::from(u32::MAX)) as u32;
    win_os::write_uninstall_registry(dir, &exe, &dir.join("uninstall.exe"), version, kb)
        .map_err(io::Error::other)
}

pub fn run() -> io::Result<()> {
    let plan = Plan::read()?;
    let _mutex = win_os::operation_lock().map_err(io::Error::other)?;
    let dir =
        win_os::read_installed_dir().ok_or_else(|| io::Error::other("Missing registration"))?;
    let dir = install::validate_install_dir(&dir.to_string_lossy()).map_err(io::Error::other)?;
    verify(&dir, &plan)?;
    let package = env::current_exe()?;
    let located =
        payload::locate_payload(&package)?.ok_or_else(|| io::Error::other("Missing payload"))?;
    if located.meta.version != plan.new || !install::same_location(&plan.package, &package) {
        return Err(io::Error::other("Mismatched package"));
    }
    let stage = tempfile::tempdir_in(&dir)?;
    payload::extract_verified(&package, &located, &stage.path().join(FILES[0]), |_| {})?;
    payload::copy_clean_uninstaller(&package, &located, &stage.path().join(FILES[1]))?;
    fs::write(
        stage.path().join(FILES[2]),
        install_receipt::content(&located.meta.sha256),
    )?;
    let guard = plan.takeover()?;
    let backup = dir.join(format!(".upgrade-{}", plan.nonce));
    let mut created = false;
    let staged = (|| -> io::Result<()> {
        verify(&dir, &plan)?;
        if win_os::is_app_running().map_err(io::Error::other)? {
            return Err(io::Error::other("Another instance is running"));
        }
        fs::create_dir(&backup)?;
        created = true;
        let mut digests = serde_json::Map::new();
        for name in FILES {
            let dest = backup.join(name);
            fs::copy(dir.join(name), &dest)?;
            fs::File::options().write(true).open(&dest)?.sync_all()?;
            fs::File::options()
                .write(true)
                .open(stage.path().join(name))?
                .sync_all()?;
            digests.insert(
                name.into(),
                serde_json::json!([
                    payload::sha256_file(&dest)?.1,
                    payload::sha256_file(&stage.path().join(name))?.1
                ]),
            );
        }
        let mut receipt = fs::File::create_new(backup.join("hashes.json"))?;
        serde_json::to_writer(&mut receipt, &digests)?;
        receipt.sync_all()?;
        plan.stage("replacing")
    })();
    if let Err(err) = staged {
        if created {
            discard_backup(&backup);
        }
        plan.restart_old(guard);
        return Err(err);
    }
    let mut replaced = Vec::new();
    let install = (|| -> io::Result<bool> {
        // The running executable identifies which set to recover after power loss.
        for name in [FILES[1], FILES[2], FILES[0]] {
            fs::rename(stage.path().join(name), dir.join(name))?;
            replaced.push(name);
        }
        register(&dir, &plan.new)?;
        plan.start(&plan.executable)
    })();
    if matches!(install, Ok(true)) {
        discard_backup(&backup);
    } else if !matches!(&install,Err(e) if e.kind()==io::ErrorKind::TimedOut)
        && !win_os::is_app_running().map_err(io::Error::other)?
        && plan.compatible()
    {
        plan.stage("restoring")?;
        for name in replaced.into_iter().rev() {
            fs::rename(backup.join(name), dir.join(name))?;
        }
        register(&dir, &plan.old)?;
        plan.stage("restored")?;
        discard_backup(&backup);
        drop(guard);
        Command::new(&plan.executable).spawn()?;
    } else {
        plan.stage("unconfirmed")?;
    }
    install.map(|_| ())
}
