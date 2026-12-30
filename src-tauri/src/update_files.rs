//! Files owned by the updater. Never glob-delete a profile, a cache or a backup.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub fn nonce(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn regular(path: &Path, dir: bool) -> bool {
    path.symlink_metadata().is_ok_and(|m| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if m.file_attributes() & 0x400 != 0 {
                return false;
            }
        }
        if dir {
            m.is_dir()
        } else {
            m.is_file()
        }
    })
}

pub fn cache_file(name: &str) -> bool {
    if name == "download.json" {
        return true;
    }
    let stem = name.strip_suffix(".part").unwrap_or(name);
    let Some(version) = stem.strip_prefix("OmniRec-") else {
        return false;
    };
    let Some(version) = ["-Windows-x64-setup.exe", "-macOS-arm64.dmg", ".dmg", ".exe"]
        .iter()
        .find_map(|s| version.strip_suffix(s))
    else {
        return false;
    };
    let version = version.strip_prefix('v').unwrap_or(version);
    let core = version.split('-').next().unwrap_or_default();
    core.split('.').count() == 3
        && core
            .split('.')
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

pub fn clear_cache(dir: &Path, keep: Option<&str>) -> io::Result<()> {
    if !regular(dir, true) {
        return Ok(());
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if cache_file(&name)
            && regular(&item.path(), false)
            && !keep.is_some_and(|k| {
                name == "download.json" || name == k || name.strip_suffix(".part") == Some(k)
            })
        {
            fs::remove_file(item.path())?;
        }
    }
    Ok(())
}

const SET: &[&str] = &[
    "omnirec.db",
    "secret.bin",
    "omnirec.db-wal",
    "omnirec.db-shm",
    "confirmed",
];

fn owned_point(dir: &Path) -> io::Result<bool> {
    if !regular(dir, true)
        || !regular(&dir.join("omnirec.db"), false)
        || !regular(&dir.join("secret.bin"), false)
        || dir.join("secret.bin").metadata()?.len() != 32
    {
        return Ok(false);
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !SET.contains(&item.file_name().to_string_lossy().as_ref())
            || !regular(&item.path(), false)
        {
            return Ok(false);
        }
    }
    // Older recovery points have no receipt. Check the product schema without creating
    // SQLite sidecars in the backup.
    let url = dir.join("omnirec.db").canonicalize()?;
    #[cfg(windows)]
    let url = PathBuf::from(url.to_string_lossy().trim_start_matches(r"\\?\"));
    let url = url
        .to_string_lossy()
        .replace('\\', "/")
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let uri = format!(
        "file:{}{}?immutable=1",
        if url.starts_with('/') { "" } else { "/" },
        url
    );
    use rusqlite::{Connection, OpenFlags};
    Ok(Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .is_ok_and(|c| {
        c.prepare("SELECT r.room_key,a.value FROM room r,app_setting a LIMIT 0")
            .is_ok()
    }))
}

pub fn profile_files(data: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = vec![];
    for item in fs::read_dir(data)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if matches!(
            name.as_ref(),
            "update.lock" | "update-state.json" | "trusted-update.json" | "preview-update.json"
        ) || name.strip_prefix("ready-").is_some_and(nonce)
        {
            if regular(&item.path(), false) {
                files.push(item.path());
            }
        } else if name.strip_prefix("upgrade-").is_some_and(nonce) && owned_point(&item.path())? {
            files.push(item.path());
        }
    }
    Ok(files)
}

// Move complete sets on the same volume first. A sharing violation must leave
// the live key, database and recovery points together.
pub fn purge(data: &Path, files: &[PathBuf]) -> io::Result<u64> {
    let stash = tempfile::tempdir_in(data)?;
    let mut moved: Vec<&PathBuf> = vec![];
    let mut bytes = 0u64;
    for path in files {
        let dest = stash.path().join(path.file_name().unwrap());
        if let Err(e) = fs::rename(path, &dest) {
            let saved = stash.keep();
            for p in moved.into_iter().rev() {
                fs::rename(saved.join(p.file_name().unwrap()), p)?;
            }
            fs::remove_dir(saved)?;
            return Err(e);
        }
        bytes = bytes.saturating_add(size(&dest));
        moved.push(path);
    }
    stash.close()?;
    Ok(bytes)
}

pub fn size(path: &Path) -> u64 {
    if regular(path, true) {
        return SET.iter().map(|n| size_file(&path.join(n))).sum();
    }
    size_file(path)
}

fn size_file(path: &Path) -> u64 {
    path.symlink_metadata().map_or(0, |m| m.len())
}

// Keep the two latest *confirmed*, app-managed recovery sets. Never age out
// interrupted operations, legacy points without receipts or user backups.
#[cfg_attr(not(test), allow(dead_code))]
pub fn retain_confirmed(data: &Path, id: &str) -> io::Result<()> {
    if !nonce(id) {
        return Err(io::Error::other("Invalid transaction"));
    }
    let current = data.join(format!("upgrade-{id}"));
    if !owned_point(&current)? {
        return Ok(());
    }
    let mut receipt = fs::File::create_new(current.join("confirmed"))?;
    std::io::Write::write_all(&mut receipt, id.as_bytes())?;
    receipt.sync_all()?;
    let mut previous = Vec::new();
    for p in profile_files(data)? {
        if p == current || !regular(&p, true) {
            continue;
        }
        let receipt = p.join("confirmed");
        if let Ok(n) = fs::read_to_string(&receipt) {
            if nonce(&n) && p == data.join(format!("upgrade-{n}")) {
                previous.push((receipt.metadata()?.modified()?, p));
            }
        }
    }
    previous.sort_unstable();
    previous.pop();
    for (_, p) in previous {
        purge(data, &[p])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn purge_removes_only_product_points_and_owned_downloads() {
        let root = tempfile::tempdir().unwrap();
        let d = root.path();
        for n in [
            "update.lock",
            "update-state.json",
            "trusted-update.json",
            "preview-update.json",
            "personal.dmg",
            "download.json",
            "OmniRec-v1.2.3-Windows-x64-setup.exe.part",
        ] {
            fs::write(d.join(n), "x").unwrap();
        }
        let point = d.join("upgrade-8a6d73ca-2900-4a45-b39b-bfdab431866f");
        fs::create_dir(&point).unwrap();
        fs::write(point.join("secret.bin"), [1; 32]).unwrap();
        rusqlite::Connection::open(point.join("omnirec.db"))
            .unwrap()
            .execute_batch("CREATE TABLE room(room_key); CREATE TABLE app_setting(value);")
            .unwrap();
        fs::write(point.join("keep.mp4"), "user").unwrap();
        assert_eq!(profile_files(d).unwrap().len(), 4);
        fs::remove_file(point.join("keep.mp4")).unwrap();
        retain_confirmed(d, "8a6d73ca-2900-4a45-b39b-bfdab431866f").unwrap();
        let files = profile_files(d).unwrap();
        assert_eq!(files.len(), 5);
        purge(d, &files).unwrap();
        clear_cache(d, None).unwrap();
        assert_eq!(fs::read_dir(d).unwrap().count(), 1);
        assert!(d.join("personal.dmg").exists());
    }
}
