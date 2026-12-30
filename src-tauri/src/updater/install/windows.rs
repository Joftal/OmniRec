use super::*;
use crate::update_registry::{
    operation_lock, read_reg_string, write_uninstall_registry, UNINSTALL_REG_SUBKEY,
};
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

const FILES: [&str; 3] = ["omnirec.exe", "uninstall.exe", ".omnirec-install"];

fn hash(path: &Path) -> Result<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::fmt::Write;
    let mut out = String::new();
    for byte in STANDARD.decode(crate::fsutil::file_sha256(path)?)? {
        write!(&mut out, "{byte:02x}")?;
    }
    Ok(out)
}

pub(super) fn reconcile(id: &str, new: bool) -> Result<()> {
    let _lock = operation_lock().map_err(anyhow::Error::msg)?;
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("Missing installation")?;
    let reg = read_reg_string(HKEY_CURRENT_USER, UNINSTALL_REG_SUBKEY, "InstallLocation")
        .context("No installation")?;
    ensure!(same_file::is_same_file(dir, reg)?, "Different installation");
    let backup = dir.join(format!(".upgrade-{id}"));
    ensure!(
        crate::update_files::regular(&backup, true),
        "Missing backup"
    );
    let hashes: serde_json::Value = serde_json::from_slice(&fs::read(backup.join("hashes.json"))?)?;
    for name in FILES {
        let dest = dir.join(name);
        let actual = hash(&dest)?;
        if hashes[name][usize::from(new)] == actual {
            continue;
        }
        // The main executable was committed last. Only roll sidecars back if
        // both their current and saved contents match the transaction receipt.
        let prev = backup.join(name);
        ensure!(
            !new && name != FILES[0]
                && hashes[name][1] == actual
                && hashes[name][0] == hash(&prev)?,
            "Unexpected installed file"
        );
        fs::rename(prev, dest)?;
    }
    ensure!(
        fs::read_to_string(dir.join(FILES[2]))?.trim() == hash(&exe)?,
        "Mismatched receipt"
    );
    write_uninstall_registry(
        dir,
        &exe,
        &dir.join(FILES[1]),
        env!("CARGO_PKG_VERSION"),
        (exe.metadata()?.len() / 1024) as u32,
    )
    .map_err(anyhow::Error::msg)
}

pub(super) fn cleanup(id: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let backup = exe
        .parent()
        .context("Missing installation")?
        .join(format!(".upgrade-{id}"));
    if !crate::update_files::regular(&backup, true) {
        return Ok(());
    }
    let hashes: serde_json::Value = serde_json::from_slice(&fs::read(backup.join("hashes.json"))?)?;
    for name in FILES {
        let file = backup.join(name);
        if file.try_exists()? && hashes[name][0] == hash(&file)? {
            fs::remove_file(file)?;
        }
    }
    fs::remove_file(backup.join("hashes.json"))?;
    fs::remove_dir(backup)?;
    Ok(())
}
