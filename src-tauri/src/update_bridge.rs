//! Parent/helper protocol shared by the signed Mac executable and Windows setup.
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
