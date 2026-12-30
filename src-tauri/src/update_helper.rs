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
        check(
            plan.nonce.len() == 36
                && plan
                    .nonce
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b'-')
                && plan.data.is_absolute()
                && plan.pid > 1,
        )?;
        regular(&plan.data.join("omnirec.db"))?;
        regular(&plan.data.join("secret.bin"))?;
        Ok(plan)
    }

    pub fn stage(&self, stage: &str) -> io::Result<()> {
        let mut f = tempfile::NamedTempFile::new_in(&self.data)?;
        serde_json::to_writer(
            &mut f,
            &serde_json::json!({"stage":stage,"nonce":self.nonce,"old":self.old,"new":self.new}),
        )?;
        f.as_file().sync_all()?;
        f.persist(self.data.join("update-state.json"))?;
        Ok(())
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
        self.stage("prepared")?;
        Ok(guard)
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
        for _ in 0..600 {
            if child
                .try_wait()
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Unknown child state"))?
                .is_some()
            {
                return Ok(false);
            }
            if fs::read_to_string(&ready).is_ok_and(|s| s == self.new) {
                // Never roll back a running app if writing the final receipt fails.
                let _ = self.stage("installed");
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
        fn schema(path: &Path) -> Option<Vec<String>> {
            let db = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .ok()?;
            let mut stmt = db
                .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type,name")
                .ok()?;
            let rows = stmt.query_map([], |r| r.get(0)).ok()?;
            rows.collect::<rusqlite::Result<_>>().ok()
        }
        let previous = self.data.join(format!("upgrade-{}/omnirec.db", self.nonce));
        schema(&previous).is_some_and(|old| schema(&self.data.join("omnirec.db")) == Some(old))
    }
}
