//! The installer records the payload SHA-256 digest in `.omnirec-install` so
//! upgrades and uninstalls can verify directory ownership.
use std::{fs, path::Path};

pub const MARKER: &str = ".omnirec-install";

pub fn read(root: &Path) -> Option<String> {
    let path = root.join(MARKER);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 66 {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let mut lines = content.lines();
    let hash = lines.next()?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if lines.next().is_some() {
        return None;
    }
    Some(hash.to_owned())
}

pub fn content(hash: &str) -> String {
    hash.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_accepts_only_single_line_sha256_hash() {
        let dir = tempfile::tempdir().unwrap();
        let valid = "a".repeat(64);
        fs::write(dir.path().join(MARKER), content(&valid)).unwrap();
        assert_eq!(read(dir.path()).as_deref(), Some(valid.as_str()));

        // Reject multi-line legacy receipts and malformed markers.
        fs::write(dir.path().join(MARKER), format!("{valid}\nlocal")).unwrap();
        assert!(read(dir.path()).is_none());

        fs::write(dir.path().join(MARKER), format!("{valid}\nsystem")).unwrap();
        assert!(read(dir.path()).is_none());

        fs::write(dir.path().join(MARKER), "short").unwrap();
        assert!(read(dir.path()).is_none());
    }
}
