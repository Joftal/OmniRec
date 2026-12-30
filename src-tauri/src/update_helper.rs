use crate::update_bridge::{lock, Plan};
use std::{
    fs::{self, File},
    io::{self, BufRead, Write},
    path::Path,
    process::Command,
    time::Duration,
};

fn check(condition: bool) -> io::Result<()> {
    if !condition {
        return Err(io::Error::other("Update precondition failed"));
    }
    Ok(())
}

fn regular(path: &Path) -> io::Result<()> {
    let m = path.symlink_metadata()?;
    check(m.is_file() && m.len() > 0)
}

impl Plan {
    pub fn read() -> io::Result<Self> {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        let plan: Plan = serde_json::from_str(&line)?;
        check(crate::update_files::nonce(&plan.nonce) && plan.data.is_absolute() && plan.pid > 1)?;
        regular(&plan.data.join("omnirec.db"))?;
        regular(&plan.data.join("secret.bin"))?;
        Ok(plan)
    }

    pub fn stage(&self, stage: &str) -> io::Result<()> {
        crate::update_bridge::write_state(
            &self.data,
            &serde_json::json!({
                "stage":stage,"nonce":self.nonce,"old":self.old,"new":self.new,
                "executable":self.executable,"protocol":2
            }),
        )
    }

    pub fn restart_old(&self, guard: File) {
        let _ = self.stage("restored");
        drop(guard);
        let _ = Command::new(&self.executable).spawn();
    }

    // Keep the update lock throughout takeover. Do not accept EOF as consent.
    pub fn takeover(&self) -> io::Result<File> {
        let guard = lock(&self.data)?;
        #[cfg(windows)]
        let parent =
            unsafe { windows_sys::Win32::System::Threading::OpenProcess(0x00100000, 0, self.pid) };
        #[cfg(windows)]
        check(!parent.is_null())?;
        let mut output = io::stdout().lock();
        writeln!(output, "ready {}", self.nonce)?;
        output.flush()?;
        drop(output);
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        check(line.trim() == format!("commit {}", self.nonce))?;
        #[cfg(windows)]
        unsafe {
            let status = windows_sys::Win32::System::Threading::WaitForSingleObject(parent, 30000);
            windows_sys::Win32::Foundation::CloseHandle(parent);
            check(status == 0)?;
        }
        #[cfg(target_os = "macos")]
        {
            let gone = || unsafe {
                libc::kill(self.pid as i32, 0) == -1
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            };
            for _ in 0..300 {
                if gone() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            check(gone())?;
        }
        let instance = File::options()
            .read(true)
            .write(true)
            .open(self.data.join("instance.lock"))?;
        instance.try_lock().map_err(io::Error::from)?;
        if let Err(error) = self.snapshot() {
            drop(instance);
            self.restart_old(guard);
            return Err(error);
        }
        Ok(guard)
    }

    fn snapshot(&self) -> io::Result<()> {
        self.stage("snapshot")?;
        // All DB connections have closed. Keep the entire set together, never
        // repair a live profile by copying a single old database over it.
        let recovery = tempfile::Builder::new()
            .prefix("upgrade-")
            .tempdir_in(&self.data)?;
        for name in [
            "omnirec.db",
            "secret.bin",
            "omnirec.db-wal",
            "omnirec.db-shm",
        ] {
            let from = self.data.join(name);
            if name.starts_with("omnirec.db-") && !from.try_exists()? {
                continue;
            }
            let meta = from.symlink_metadata()?;
            check(meta.is_file() && (name != "secret.bin" || meta.len() == 32))?;
            let to = recovery.path().join(name);
            let mut out = File::create_new(&to)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                out.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            check(io::copy(&mut File::open(from)?, &mut out)? == meta.len())?;
            out.sync_all()?;
        }
        let saved = self.data.join(format!("upgrade-{}", self.nonce));
        fs::rename(recovery.path(), saved)?;
        self.stage("prepared")
    }

    // A timeout with a live process requires manual recovery, never overwrite it.
    pub fn start(&self, exe: &Path) -> io::Result<bool> {
        self.stage("starting")?;
        let ready = self.data.join(format!("ready-{}", self.nonce));
        let mut child = Command::new(exe)
            .env("OMNIREC_UPGRADE_NONCE", &self.nonce)
            .env("OMNIREC_UPGRADE_DATA", &self.data)
            .env("OMNIREC_UPGRADE_VERSION", &self.new)
            .env("OMNIREC_UPGRADE_CHALLENGE", &self.challenge)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let mut received = None;
        for _ in 0..900 {
            if child
                .try_wait()
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Unknown child state"))?
                .is_some()
            {
                let _ = fs::remove_file(&ready);
                return Ok(false);
            }
            if fs::read_to_string(&ready).is_ok_and(|s| s == self.new) {
                // A child can still exit immediately after notifying us. Keep both
                // installations until it has stayed alive for a short grace period.
                if received
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    < Duration::from_secs(1)
                {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                // A failed durable commit must leave both programs available.
                self.stage("installed").map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "Could not confirm startup")
                })?;
                let _ = fs::remove_file(ready);
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.stage("unconfirmed");
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Startup not confirmed",
        ))
    }

    pub fn compatible(&self) -> bool {
        crate::update_bridge::unchanged(
            &self.data,
            &self.data.join(format!("upgrade-{}", self.nonce)),
        )
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn early_receipt_followed_by_startup_failure_does_not_confirm_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("startup");
        fs::write(
            &exe,
            r#"#!/bin/sh
printf "%s" "$OMNIREC_UPGRADE_VERSION" > "$OMNIREC_UPGRADE_DATA/ready-$OMNIREC_UPGRADE_NONCE"
sleep 0.5
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let plan = Plan {
            pid: std::process::id(),
            nonce: uuid::Uuid::new_v4().to_string(),
            data: dir.path().into(),
            old: "1.0.0".into(),
            new: "1.1.0".into(),
            challenge: String::new(),
            package: dir.path().into(),
            manifest: String::new(),
            executable: exe.clone(),
        };
        assert!(!plan.start(&exe).unwrap());
        assert!(!dir.path().join(format!("ready-{}", plan.nonce)).exists());
        let j: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("update-state.json")).unwrap())
                .unwrap();
        assert_ne!(j["stage"], "installed");
    }
}
