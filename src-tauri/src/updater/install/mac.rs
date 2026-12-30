use super::*;
use std::{ffi::CString, os::unix::ffi::OsStrExt};

pub(super) fn current() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let app = exe.ancestors().nth(3).context("Missing app bundle")?;
    ensure!(
        app.extension().is_some_and(|e| e == "app")
            && !app.starts_with("/Volumes")
            && !app
                .components()
                .any(|p| p.as_os_str() == "AppTranslocation"),
        "Move OmniRec to a writable Applications directory"
    );
    Ok(app.into())
}

fn run_checked(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "{} failed: {}",
        cmd.get_program().to_string_lossy(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().into())
}

pub(super) fn team(app: &Path) -> Result<String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(app)
        .output()?;
    let s = String::from_utf8_lossy(&out.stderr);
    let id = s
        .lines()
        .find_map(|l| l.strip_prefix("TeamIdentifier="))
        .context("Missing team")?;
    ensure!(
        out.status.success() && id.len() == 10 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Missing Developer ID"
    );
    Ok(id.into())
}

fn validate(app: &Path, version: &str) -> Result<()> {
    ensure!(app.symlink_metadata()?.is_dir(), "Invalid bundle");
    let prop = |k: &str| {
        run_checked(
            Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", &format!("Print :{k}")])
                .arg(app.join("Contents/Info.plist")),
        )
    };
    let id = if release::test_key().is_some() {
        "com.omnirec.desktop.updatetest"
    } else {
        "com.omnirec.desktop"
    };
    ensure!(
        prop("CFBundleIdentifier")? == id && prop("CFBundleShortVersionString")? == version,
        "Wrong app identifier or version"
    );
    let exe = app.join("Contents/MacOS").join(prop("CFBundleExecutable")?);
    ensure!(
        exe.symlink_metadata()?.is_file()
            && exe.parent() == Some(app.join("Contents/MacOS").as_path()),
        "Unexpected executable"
    );
    run_checked(
        Command::new("/usr/bin/lipo")
            .arg(exe)
            .args(["-verify_arch", "arm64"]),
    )?;
    let components = |s: &str| {
        s.split('.')
            .map(|v| v.parse::<u32>())
            .collect::<Result<Vec<_>, _>>()
    };
    let os = run_checked(Command::new("/usr/bin/sw_vers").arg("-productVersion"))?;
    ensure!(
        components(&os)? >= components(&prop("LSMinimumSystemVersion")?)?,
        "This update requires a newer macOS"
    );
    run_checked(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(app),
    )?;
    if release::test_key().is_none() {
        ensure!(team(app)? == team(&current()?)?, "Unexpected developer");
        run_checked(
            Command::new("/usr/sbin/spctl")
                .args(["--assess", "--type", "execute"])
                .arg(app),
        )?;
    }
    Ok(())
}

fn mount(path: &Path, version: &str, copy: Option<&Path>) -> Result<()> {
    let mount = tempfile::tempdir()?;
    run_checked(
        Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-readonly",
                "-nobrowse",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(mount.path())
            .arg(path),
    )?;
    let source = mount.path().join("OmniRec.app");
    let result = (|| -> Result<()> {
        validate(&source, version)?;
        if let Some(dest) = copy {
            run_checked(Command::new("/usr/bin/ditto").arg(source).arg(dest))?;
            validate(dest, version)?;
        }
        Ok(())
    })();
    if let Err(e) = run_checked(
        Command::new("/usr/bin/hdiutil")
            .arg("detach")
            .arg(mount.path()),
    ) {
        let _ = mount.keep();
        return Err(e);
    }
    result
}

pub(super) fn check(path: &Path, version: &str) -> Result<()> {
    let app = current()?;
    tempfile::tempdir_in(app.parent().context("Missing parent")?).context(Notice(text(
        "安装目录不可写，请将 OmniRec 移到可写的应用程序目录后重试。",
        "The installation folder is read-only. Move OmniRec to a writable Applications folder and retry."
    )))?;
    mount(path, version, None)
}

fn swap(a: &Path, b: &Path) -> Result<()> {
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    // RENAME_SWAP is atomic and requires both bundles to be on the same volume.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let plan = Plan::read()?;
    let original = current()?;
    ensure!(
        plan.executable == std::env::current_exe()? && plan.old == env!("CARGO_PKG_VERSION"),
        "Wrong installation"
    );
    let t = release::verify(&plan.manifest, &plan.old)?;
    ensure!(plan.new == t.version, "Mismatched target");
    t.validate_file(&plan.package)?;
    let parent = original.parent().context("Missing installation")?;
    let install_lock = fs::File::open(&original)?;
    install_lock.try_lock()?;
    let staging = tempfile::Builder::new()
        .prefix(".OmniRec-upgrade-")
        .tempdir_in(parent)?;
    let next = staging.path().join("OmniRec.app");
    mount(&plan.package, &plan.new, Some(&next))?;
    let guard = plan.takeover()?;
    plan.stage("replacing")?;
    if let Err(e) = swap(&original, &next) {
        plan.stage("restored")?;
        drop(guard);
        Command::new(&plan.executable).spawn()?;
        return Err(e);
    }
    // Keep the previous program on the installation volume until health is confirmed.
    let backup = staging.keep();
    let started = plan.start(&plan.executable);
    if matches!(started, Ok(true)) {
        let _ = fs::remove_dir_all(backup);
    } else if !matches!(&started,Err(e) if e.kind()==std::io::ErrorKind::TimedOut)
        && plan.compatible()
    {
        swap(&original, &next)?;
        plan.stage("restored")?;
        drop(guard);
        Command::new(&plan.executable).spawn()?;
    } else {
        plan.stage("unconfirmed")?;
    }
    Ok(())
}
