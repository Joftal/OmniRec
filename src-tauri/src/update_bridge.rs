//! Parent/helper protocol shared by the Mac executable and Windows setup.
//! The only execution target is the installation independently validated by the helper.
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
pub struct Plan {
    pub pid: u32,
    pub nonce: String,
    pub data: PathBuf,
    pub old: String,
    pub new: String,
    pub challenge: String,
    pub package: PathBuf,
    pub manifest: String,
    pub executable: PathBuf,
}

pub fn lock(data: &Path) -> io::Result<File> {
    let f = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("update.lock"))?;
    f.try_lock().map_err(io::Error::from)?;
    Ok(f)
}

#[cfg(target_os = "macos")]
#[path = "update_helper.rs"]
mod helper;

// Never infer downgrade compatibility from the DDL alone. If startup wrote anything
// to the database or the key, preserve both versions for a forward recovery.
#[cfg(any(target_os = "macos", windows, test))]
pub fn unchanged(data: &Path, point: &Path) -> bool {
    use std::io::Read;
    fn equal(a: &Path, b: &Path) -> io::Result<bool> {
        if !crate::update_files::regular(a, false) || !crate::update_files::regular(b, false) {
            return Ok(false);
        }
        let (mut lhs, mut rhs) = (File::open(a)?, File::open(b)?);
        let mut buf = [0; 32768];
        let mut other = [0; 32768];
        if lhs.metadata()?.len() != rhs.metadata()?.len() {
            return Ok(false);
        }
        loop {
            let n = lhs.read(&mut buf)?;
            if n == 0 {
                return Ok(true);
            }
            rhs.read_exact(&mut other[..n])?;
            if buf[..n] != other[..n] {
                return Ok(false);
            }
        }
    }
    ["omnirec.db", "secret.bin", "omnirec.db-wal"]
        .iter()
        .all(|name| {
            let (a, b) = (data.join(name), point.join(name));
            (*name == "omnirec.db-wal"
                && [a.as_path(), b.as_path()].iter().all(|p| {
                    matches!(p.try_exists(), Ok(false))
                        || p.symlink_metadata()
                            .is_ok_and(|m| m.is_file() && m.len() == 0)
                }))
                || equal(&a, &b).unwrap_or(false)
        })
}

pub fn write_state(data: &Path, state: &serde_json::Value) -> io::Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer(&mut f, state)?;
    f.as_file().sync_all()?;
    f.persist(data.join("update-state.json"))?;
    #[cfg(unix)]
    File::open(data)?.sync_all()?;
    Ok(())
}
