//! 独立试录仅在交接时以硬链接发布已验收的分片，后续切片沿用同一写入进程。
//! 不具备无覆盖发布能力的文件系统保留原录像。回滚只撤销核对过文件身份的那个链接，
//! 绝不按文件名前缀或目录差集猜测其他文件的归属。
#[cfg(unix)]
use crate::segment;
#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt},
};
use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(unix)]
pub(super) struct TrialOutput {
    formal: PathBuf,
    trial_root: tempfile::TempDir,
    staging_dir: PathBuf,
    out_link: PathBuf,
    trial_path: PathBuf,
    start_number: u32,
    rollback: Option<(PathBuf, u64, u64)>,
}

#[cfg(not(unix))]
pub(super) struct TrialOutput;

#[cfg(unix)]
impl TrialOutput {
    pub(super) fn new(formal: &Path, start_number: u32) -> io::Result<Self> {
        let formal = std::path::absolute(formal)?;
        let parent = formal.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let trial_root = tempfile::Builder::new()
            .prefix(".omnirec-trial-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let staging_dir = trial_root.path().join("staging");
        fs::DirBuilder::new().mode(0o700).create(&staging_dir)?;
        let out_link = trial_root.path().join("out");
        symlink(&staging_dir, &out_link)?;
        let trial_path = out_link.join(formal.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        Ok(Self {
            formal,
            trial_root,
            staging_dir,
            out_link,
            trial_path,
            start_number,
            rollback: None,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.trial_path
    }
    pub(super) fn first(&self) -> PathBuf {
        segment::part_name(self.path(), self.start_number).into()
    }

    pub(super) fn publish(&mut self) -> io::Result<()> {
        let mut files = fs::read_dir(&self.staging_dir)?;
        let first = files.next().ok_or(io::ErrorKind::NotFound)??;
        if files.next().is_some()
            || Some(first.file_name().as_os_str()) != self.first().file_name()
            || !first.file_type()?.is_file()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let meta = first.metadata()?;
        let parent = self.formal.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if segment::try_collect_parts(&self.formal)?
            .iter()
            .any(|p| segment::part_index(p).is_some_and(|n| n >= self.start_number))
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let final_part = PathBuf::from(segment::part_name(&self.formal, self.start_number));
        let next = self.trial_root.path().join("next");
        symlink(parent, &next)?;
        fs::hard_link(first.path(), &final_part)?;
        self.rollback = Some((final_part, meta.dev(), meta.ino()));
        fs::rename(next, &self.out_link)?;
        fs::remove_file(first.path())?;
        Ok(())
    }
    pub(super) fn commit(&mut self) {
        self.rollback = None;
    }
}

#[cfg(unix)]
impl Drop for TrialOutput {
    fn drop(&mut self) {
        if let Some((path, dev, ino)) = self.rollback.take() {
            if fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && m.dev() == dev && m.ino() == ino)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[cfg(not(unix))]
impl TrialOutput {
    pub(super) fn new(_formal: &Path, _start_number: u32) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "trial output publication is only supported on Unix",
        ))
    }

    pub(super) fn path(&self) -> &Path {
        Path::new("")
    }

    pub(super) fn first(&self) -> PathBuf {
        PathBuf::new()
    }

    pub(super) fn publish(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "trial output publication is only supported on Unix",
        ))
    }

    pub(super) fn commit(&mut self) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn formal_part(formal: &Path, index: u32) -> PathBuf {
        PathBuf::from(segment::part_name(formal, index))
    }

    fn write_trial_part(output: &TrialOutput, index: u32, bytes: &[u8]) -> PathBuf {
        let path = PathBuf::from(segment::part_name(output.path(), index));
        fs::write(&path, bytes).expect("write trial part");
        path
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn new_isolates_trial_path_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("主播 标题.mp4");
        fs::write(&formal, b"original-master").unwrap();

        let out = TrialOutput::new(&formal, 7).unwrap();
        let root = out.path().parent().unwrap().parent().unwrap();
        assert_eq!(root.parent(), Some(dir.path()));
        assert!(root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".omnirec-trial-"));
        assert_eq!(out.path().file_name(), formal.file_name());
        assert_ne!(out.path().parent(), Some(dir.path()));
        assert_eq!(mode(out.trial_root.path()), 0o700);
        assert_eq!(mode(&out.staging_dir), 0o700);
        assert!(fs::symlink_metadata(&out.out_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&out.out_link).unwrap(), out.staging_dir);
        assert_eq!(
            out.first(),
            PathBuf::from(segment::part_name(out.path(), 7))
        );
        let pattern = segment::parts_pattern(out.path()).replace("%04d", "0007");
        assert_eq!(out.first(), PathBuf::from(pattern));

        fs::write(out.first(), b"trial-first").unwrap();
        let formal_first = formal_part(&formal, 7);
        assert!(!formal_first.exists());
        assert_eq!(
            fs::read(out.staging_dir.join(formal_first.file_name().unwrap())).unwrap(),
            b"trial-first"
        );
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");

        let root_path = out.trial_root.path().to_path_buf();
        drop(out);
        assert!(!root_path.exists());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        assert!(!formal_first.exists());
    }

    #[test]
    fn publish_and_commit_preserve_originals_and_future_split() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();
        let prior = formal_part(&formal, 4);
        fs::write(&prior, b"prior-part").unwrap();
        let notes = dir.path().join("notes.txt");
        fs::write(&notes, b"user-notes").unwrap();

        let mut out = TrialOutput::new(&formal, 5).unwrap();
        let root = out.trial_root.path().to_path_buf();
        let out_link = out.out_link.clone();
        let staged_name = out.first().file_name().unwrap().to_os_string();
        fs::write(out.first(), b"trial-first").unwrap();
        out.publish().unwrap();

        let formal_first = formal_part(&formal, 5);
        assert_eq!(fs::read(&formal_first).unwrap(), b"trial-first");
        assert_eq!(fs::read(out.first()).unwrap(), b"trial-first");
        assert!(!out.staging_dir.join(&staged_name).exists());
        assert_eq!(fs::read_dir(&out.staging_dir).unwrap().count(), 0);
        assert_eq!(fs::read_link(&out.out_link).unwrap(), dir.path());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        assert_eq!(fs::read(&prior).unwrap(), b"prior-part");
        assert_eq!(fs::read(&notes).unwrap(), b"user-notes");

        // 模拟 ffmpeg 按原模板切出下一片：符号链接已指向正式目录。
        let future = write_trial_part(&out, 6, b"future-split");
        let formal_second = formal_part(&formal, 6);
        assert_eq!(
            fs::canonicalize(&future).unwrap(),
            fs::canonicalize(&formal_second).unwrap()
        );
        assert_eq!(fs::read(&formal_second).unwrap(), b"future-split");

        out.commit();
        drop(out);
        assert!(fs::symlink_metadata(&root).is_err());
        assert!(fs::symlink_metadata(&out_link).is_err());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        assert_eq!(fs::read(&prior).unwrap(), b"prior-part");
        assert_eq!(fs::read(&notes).unwrap(), b"user-notes");
        assert_eq!(fs::read(&formal_first).unwrap(), b"trial-first");
        assert_eq!(fs::read(&formal_second).unwrap(), b"future-split");
    }

    #[test]
    fn drop_without_commit_rolls_back_only_owned_parts() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();
        let prior = formal_part(&formal, 4);
        fs::write(&prior, b"prior-part").unwrap();
        let notes = dir.path().join("notes.txt");
        fs::write(&notes, b"user-notes").unwrap();

        let mut out = TrialOutput::new(&formal, 5).unwrap();
        let root = out.trial_root.path().to_path_buf();
        let out_link = out.out_link.clone();
        fs::write(out.first(), b"trial-first").unwrap();
        out.publish().unwrap();
        assert_eq!(fs::read(formal_part(&formal, 5)).unwrap(), b"trial-first");
        write_trial_part(&out, 6, b"future-split");
        write_trial_part(&out, 7, b"future-split-2");
        assert_eq!(fs::read(formal_part(&formal, 6)).unwrap(), b"future-split");
        assert_eq!(
            fs::read(formal_part(&formal, 7)).unwrap(),
            b"future-split-2"
        );

        drop(out);
        assert!(!formal_part(&formal, 5).exists());
        assert!(formal_part(&formal, 6).exists());
        assert!(formal_part(&formal, 7).exists());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        assert_eq!(fs::read(&prior).unwrap(), b"prior-part");
        assert_eq!(fs::read(&notes).unwrap(), b"user-notes");
        assert!(fs::symlink_metadata(&root).is_err());
        assert!(fs::symlink_metadata(&out_link).is_err());
    }

    #[test]
    fn collision_keeps_existing_part_and_original() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();
        let existing = formal_part(&formal, 3);
        fs::write(&existing, b"existing-formal-part").unwrap();

        let mut out = TrialOutput::new(&formal, 3).unwrap();
        let root = out.trial_root.path().to_path_buf();
        fs::write(out.first(), b"trial-should-not-publish").unwrap();
        let err = out.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&existing).unwrap(), b"existing-formal-part");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        assert_eq!(fs::read_link(&out.out_link).unwrap(), out.staging_dir);
        assert_eq!(fs::read(out.first()).unwrap(), b"trial-should-not-publish");

        drop(out);
        assert!(fs::symlink_metadata(&root).is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"existing-formal-part");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
    }

    #[test]
    fn collision_at_future_index_is_rejected_without_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();
        let existing_next = formal_part(&formal, 4);
        fs::write(&existing_next, b"existing-future-part").unwrap();

        let mut out = TrialOutput::new(&formal, 3).unwrap();
        fs::write(out.first(), b"trial-first").unwrap();
        let err = out.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!formal_part(&formal, 3).exists());
        assert_eq!(fs::read(&existing_next).unwrap(), b"existing-future-part");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        drop(out);
        assert_eq!(fs::read(&existing_next).unwrap(), b"existing-future-part");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
    }

    #[test]
    fn competing_trial_cannot_clobber_already_published_part() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();

        let mut winner = TrialOutput::new(&formal, 1).unwrap();
        let mut loser = TrialOutput::new(&formal, 1).unwrap();
        assert_ne!(winner.path(), loser.path());
        fs::write(winner.first(), b"from-winner").unwrap();
        fs::write(loser.first(), b"from-loser").unwrap();
        winner.publish().unwrap();

        let err = loser.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        drop(loser);
        assert_eq!(fs::read(formal_part(&formal, 1)).unwrap(), b"from-winner");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");

        winner.commit();
        drop(winner);
        assert_eq!(fs::read(formal_part(&formal, 1)).unwrap(), b"from-winner");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
    }

    #[test]
    fn publish_requires_exactly_one_part_at_start_index() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();

        let mut empty = TrialOutput::new(&formal, 1).unwrap();
        let err = empty.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        drop(empty);
        assert!(!formal_part(&formal, 1).exists());

        let mut split = TrialOutput::new(&formal, 1).unwrap();
        fs::write(split.first(), b"first").unwrap();
        write_trial_part(&split, 2, b"second");
        let err = split.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!formal_part(&formal, 1).exists());
        assert!(!formal_part(&formal, 2).exists());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        drop(split);

        let mut wrong_index = TrialOutput::new(&formal, 3).unwrap();
        write_trial_part(&wrong_index, 4, b"wrong");
        let err = wrong_index.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!formal_part(&formal, 3).exists());
        assert!(!formal_part(&formal, 4).exists());
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
        drop(wrong_index);
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
    }

    #[test]
    fn rollback_cleans_trial_links_without_following_them() {
        let dir = tempfile::tempdir().unwrap();
        let formal = dir.path().join("show.mp4");
        fs::write(&formal, b"original-master").unwrap();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, b"victim-data").unwrap();

        let out = TrialOutput::new(&formal, 1).unwrap();
        let root = out.trial_root.path().to_path_buf();
        let victim_link = out.staging_dir.join("link-to-victim");
        let dir_link = out.staging_dir.join("link-to-dir");
        symlink(&victim, &victim_link).unwrap();
        symlink(dir.path(), &dir_link).unwrap();

        drop(out);
        assert!(fs::symlink_metadata(&root).is_err());
        assert!(fs::symlink_metadata(&victim_link).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"victim-data");
        assert_eq!(fs::read(&formal).unwrap(), b"original-master");
    }
}
