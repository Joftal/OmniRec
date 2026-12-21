use super::PendingMerge;
use crate::error::AppError;
use crate::postprocess;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum Journal {
    Ready(Box<PendingMerge>),
    Encoding { work: String },
}

fn write_journal(receipt: &Path, value: &impl serde::Serialize) -> Result<(), AppError> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".omnirec-merge-journal-")
        .tempfile_in(
            receipt
                .parent()
                .ok_or_else(|| AppError::Path(receipt.display().to_string()))?,
        )?;
    tmp.write_all(&serde_json::to_vec(value).map_err(std::io::Error::other)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(receipt).map_err(|e| e.error)?;
    #[cfg(unix)]
    std::fs::File::open(receipt.parent().unwrap())?.sync_all()?;
    Ok(())
}

pub(super) fn load(receipt: &Path) -> Result<Journal, AppError> {
    match std::fs::read(receipt) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| AppError::Internal(format!("读取合并登记单失败：{e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Journal::Encoding {
            work: begin(receipt)?,
        }),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn begin(receipt: &Path) -> Result<String, AppError> {
    let work = uuid::Uuid::new_v4().to_string();
    write_journal(receipt, &Journal::Encoding { work: work.clone() })?;
    Ok(work)
}

pub(super) fn checkpoint(dir: &Path, pending: &PendingMerge) -> Result<(), AppError> {
    for ext in std::iter::once("mp4").chain(pending.sidecars.iter().map(|s| s.ext.as_str())) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("out").with_extension(ext))?
            .sync_all()?;
    }
    write_journal(&dir.join("ready.json"), pending)
}

pub(super) fn staged_checkpoint(dir: &Path) -> Result<Option<PendingMerge>, AppError> {
    match std::fs::read(dir.join("ready.json")) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// 续跑一个未完成的合并登记单时该做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resume {
    /// 成品已经发布，或暂存 out.mp4 还在：继续登记/发布。
    Publish,
    /// 成品和暂存文件都不在了：这次暂存已失效，重新合并。
    Restart,
}

fn resume_paths(dest_exists: bool, staged_exists: bool) -> Resume {
    if dest_exists || staged_exists {
        Resume::Publish
    } else {
        Resume::Restart
    }
}

/// 检查 ready.json 指向的成品与暂存文件是否仍然存在。
///
/// `d81fae6` 只比较“work_dir 是否还在”：用户在发布失败后手动删掉未入库的
/// `合并-*.mp4`，work_dir 仍在，重试就会永久报 `NotFound`。这里把“成品与
/// out.mp4 都不存在”视为暂存已失效，允许清理后重新合并。
pub(super) fn resume(parent: &Path, pending: &PendingMerge) -> Result<Resume, AppError> {
    let dest = parent.join(basename(&pending.result.path)?);
    let dest_exists = match dest.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let staged = work_dir(parent, &pending.session.id)?.join("out.mp4");
    let staged_exists = match staged.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    Ok(resume_paths(dest_exists, staged_exists))
}

/// 丢弃一次已失效的暂存：先删私有工作目录，再删登记单。
pub(super) fn discard(receipt: &Path, parent: &Path, session_id: &str) -> Result<(), AppError> {
    let dir = work_dir(parent, session_id)?;
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        result => result?,
    }
    match std::fs::remove_file(receipt) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        result => result?,
    }
    Ok(())
}

pub(super) fn work_dir(parent: &Path, id: &str) -> Result<PathBuf, AppError> {
    let id = uuid::Uuid::parse_str(id).map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(parent.join(format!(".omnirec-merge-{id}")))
}

const EXTENSIONS: [&str; 7] = [
    "mp4",
    "concat.txt",
    "jsonl",
    "ass",
    "danmaku.profile.json",
    "chat.raw.jsonl",
    "chat.map.json",
];

// A stopped process cannot run NamedTempFile's destructor. All four writers use
// tempfile's six random alphanumeric characters after these reserved prefixes.
fn clear_interrupted_writes(dir: &Path) -> std::io::Result<()> {
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                dir.display().to_string(),
            ))
        }
    }
    for entry in dir.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let reserved = [
            ".omnirec-merge-chat-",
            ".omnirec-merge-journal-",
            ".omnirec-copy-",
            ".omnirec-ass-",
        ]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        });
        if reserved && entry.file_type()?.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

// 视频通过校验后先独立记账。写弹幕或 ASS 遇到磁盘错误时，重试只重建旁挂。
// 保存实际扣除量而非预检值，包含接缝验证失败后的局部回退。
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct VideoCheckpoint {
    pub token: String,
    pub removed: Vec<i64>,
    pub ranges: Vec<(i64, i64)>,
    pub sha: String,
    pub result: omnirec_ipc::PostResult,
}
pub(super) fn save_video(dir: &Path, video: &VideoCheckpoint) -> Result<(), AppError> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("out.mp4"))?
        .sync_all()?;
    write_journal(&dir.join("video.json"), video)
}
pub(super) fn resume_video(
    dir: &Path,
    token: &str,
    expected: &[i64],
) -> Result<Option<VideoCheckpoint>, AppError> {
    let file = dir.join("video.json");
    if !file.try_exists()? {
        return Ok(None);
    }
    if !dir.symlink_metadata()?.is_dir() || !file.symlink_metadata()?.is_file() {
        return Err(AppError::Path(dir.display().to_string()));
    }
    let saved: VideoCheckpoint = serde_json::from_reader(std::fs::File::open(&file)?)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let out = dir.join("out.mp4");
    if saved.token != token
        || saved.removed.len() != expected.len()
        || saved.ranges.len() != expected.len()
        || saved
            .removed
            .iter()
            .zip(expected)
            .any(|(r, d)| *r != 0 && r != d)
        || !out.try_exists()?
        || crate::fsutil::file_sha256(&out)? != saved.sha
    {
        return Ok(None);
    }
    clear_interrupted_writes(dir)?;
    for ext in &EXTENSIONS[1..] {
        let path = out.with_extension(ext);
        if path.try_exists()? {
            std::fs::remove_file(path)?
        }
    }
    Ok(Some(saved))
}
pub(super) fn prepare(dir: &Path) -> Result<PathBuf, AppError> {
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && dir.symlink_metadata()?.is_dir() =>
        {
            clear_interrupted_writes(dir)?;
            // Only clean the files named by this interrupted private workspace.
            let previous = dir.join("video.json");
            if previous.try_exists()? {
                std::fs::remove_file(previous)?
            }
            for ext in EXTENSIONS {
                match std::fs::remove_file(dir.join("out").with_extension(ext)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(dir.join("out.mp4"))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Sidecar {
    pub(super) ext: String,
    pub(super) size: u64,
    #[serde(default)]
    sha256: Option<String>,
}

pub(super) fn sidecars(staged: &Path) -> Result<Vec<Sidecar>, AppError> {
    let mut result = Vec::new();
    for ext in &EXTENSIONS[2..] {
        let path = staged.with_extension(ext);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => result.push(Sidecar {
                ext: ext.to_string(),
                size: meta.len(),
                sha256: Some(crate::fsutil::file_sha256(&path)?),
            }),
            Ok(_) => {
                return Err(AppError::Path(
                    staged.with_extension(ext).display().to_string(),
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}

fn basename(path: &str) -> Result<&Path, AppError> {
    let path = Path::new(path);
    let mut c = path.components();
    if matches!(c.next(), Some(Component::Normal(_))) && c.next().is_none() {
        Ok(path)
    } else {
        Err(AppError::Path(path.display().to_string()))
    }
}

/// Verify the exact bytes at the current location before publishing or registering.
/// Returns true if this asset still needs to be published from its workspace.
fn verify_asset(
    staged: &Path,
    dest: &Path,
    size: u64,
    sha256: Option<&str>,
) -> Result<bool, AppError> {
    let (path, meta) = match staged.symlink_metadata() {
        Ok(meta) => (staged, meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            dest,
            dest.symlink_metadata()
                .map_err(|e| AppError::from_io(e, dest))?,
        ),
        Err(e) => return Err(AppError::from_io(e, staged)),
    };
    let Some(digest) = sha256 else {
        return Err(AppError::User(format!(
            "旧合并登记单缺少内容校验值，请保留文件备份并移走后重试：{}",
            path.display()
        )));
    };
    if !meta.is_file() || meta.len() != size || crate::fsutil::file_sha256(path)? != digest {
        return Err(AppError::User(format!(
            "待登记的合并文件内容已改变，请核对文件：{}",
            path.display()
        )));
    }
    Ok(path == staged)
}

fn publish_staged(staged: &Path, dest: &Path) -> Result<(), AppError> {
    // Keep the checkpoint's file when publication fails.
    let mut temp = tempfile::TempPath::try_from_path(staged)?;
    temp.disable_cleanup(true);
    crate::fsutil::persist_noclobber(temp, dest).map_err(|e| AppError::from_io(e.error, dest))
}

/// Commit the ready receipt before exposing any file. A retry can finish an interrupted rename
/// or register an already published video. All persisted paths are relative to the first clip.
pub(super) fn publish(
    receipt: &Path,
    parent: &Path,
    pending: &mut PendingMerge,
) -> Result<(), AppError> {
    let dir = work_dir(parent, &pending.session.id)?;
    let staged = dir.join("out.mp4");
    let mut target = parent.join(basename(&pending.result.path)?);
    let video_staged = verify_asset(
        &staged,
        &target,
        pending.result.size as u64,
        pending.sha256.as_deref(),
    )?;
    let mut staged_sidecars = Vec::new();
    for asset in &pending.sidecars {
        if !EXTENSIONS[2..].contains(&asset.ext.as_str()) {
            return Err(AppError::Path(asset.ext.clone()));
        }
        let path = staged.with_extension(&asset.ext);
        if verify_asset(
            &path,
            &target.with_extension(&asset.ext),
            asset.size,
            asset.sha256.as_deref(),
        )? {
            staged_sidecars.push((&asset.ext, path));
        } else if video_staged {
            return Err(AppError::Path(path.display().to_string()));
        }
    }
    if video_staged || !staged_sidecars.is_empty() {
        let _names = crate::filename::lock_recording_names();
        if video_staged {
            target = postprocess::available_merge_output(
                parent,
                &crate::clock::format_now_local("%Y%m%d-%H%M%S"),
            )?;
            pending.result.path = target
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| AppError::Path(target.display().to_string()))?
                .to_owned();
            write_journal(receipt, pending)?;
            publish_staged(&staged, &target)?;
        }
        for (ext, path) in staged_sidecars {
            publish_staged(&path, &target.with_extension(ext))?;
        }
    }
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    clear_interrupted_writes(&dir)?;
    let video = dir.join("video.json");
    if video.try_exists()? {
        std::fs::remove_file(video)?
    }
    match std::fs::remove_file(dir.join("ready.json")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        result => result?,
    }
    if let Err(e) = std::fs::remove_dir(&dir) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%e,path=%dir.display(),"合并临时目录清理失败");
        }
    }
    if pending.session.danmaku_path.is_some() {
        pending.session.danmaku_path = Some(target.with_extension("jsonl").display().to_string());
    }
    pending.result.path = target.display().to_string();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_retry_reuses_only_verified_video_and_actual_cuts() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let movie = dir.join("out.mp4");
        std::fs::write(&movie, b"video").unwrap();
        let partial = dir.join("out.chat.raw.jsonl");
        std::fs::write(&partial, b"incomplete").unwrap();
        let result = omnirec_ipc::PostResult {
            overlap_message: None,
            kind: "merge".into(),
            path: "out.mp4".into(),
            size: 5,
            duration_ms: Some(26000),
            video_width: None,
            video_height: None,
            mixed_dimensions: None,
            shortfall_ms: None,
            warning: None,
            message: None,
        };
        save_video(
            dir,
            &VideoCheckpoint {
                token: "inputs".into(),
                removed: vec![0, 0, 4000],
                ranges: vec![(0, 10000), (0, 6000), (0, 10000)],
                sha: crate::fsutil::file_sha256(&movie).unwrap(),
                result,
            },
        )
        .unwrap();
        assert!(resume_video(dir, "changed", &[0, 2000, 4000])
            .unwrap()
            .is_none());
        assert!(partial.exists());
        let saved = resume_video(dir, "inputs", &[0, 2000, 4000])
            .unwrap()
            .unwrap();
        assert_eq!(saved.removed, vec![0, 0, 4000]);
        assert!(!partial.exists());
        assert!(movie.exists());
        std::fs::write(&movie, b"other").unwrap();
        assert!(resume_video(dir, "inputs", &[0, 2000, 4000])
            .unwrap()
            .is_none());
    }

    #[test]
    fn missing_destination_and_staging_restarts_instead_of_deadlocking() {
        assert_eq!(resume_paths(false, false), Resume::Restart);
        assert_eq!(resume_paths(true, false), Resume::Publish);
        assert_eq!(resume_paths(false, true), Resume::Publish);
        assert_eq!(resume_paths(true, true), Resume::Publish);
    }

    #[test]
    fn retry_cleans_aborted_writes_only_inside_the_merge_workspace() {
        let root = tempfile::tempdir().unwrap();
        let dir = work_dir(root.path(), &uuid::Uuid::new_v4().to_string()).unwrap();
        prepare(&dir).unwrap();
        for prefix in [
            ".omnirec-merge-chat-",
            ".omnirec-copy-",
            ".omnirec-ass-",
            ".omnirec-merge-journal-",
        ] {
            let file = tempfile::Builder::new()
                .prefix(prefix)
                .tempfile_in(&dir)
                .unwrap();
            let (file, _) = file.keep().unwrap();
            drop(file);
        }
        let user_file = dir.join(".omnirec-ass-notes.txt");
        let user_dir = dir.join(".omnirec-copy-abcdef");
        let outside = root.path().join(".omnirec-ass-ABC123");
        std::fs::write(&user_file, b"keep").unwrap();
        std::fs::create_dir(&user_dir).unwrap();
        std::fs::write(&outside, b"keep").unwrap();
        prepare(&dir).unwrap();
        assert_eq!(dir.read_dir().unwrap().count(), 2);
        assert_eq!(std::fs::read(user_file).unwrap(), b"keep");
        assert!(user_dir.is_dir());
        assert_eq!(std::fs::read(outside).unwrap(), b"keep");
    }
}
