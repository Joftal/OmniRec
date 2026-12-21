//! 301 第五批：把尚未交付的单段原片只读复制到私有暂存目录，
//! 供后续跨来源无损拼合使用。原分片、原弹幕轨和冻结输入保持不变。

use super::timeline::Timeline;
use super::{chat_tracks, internal_finalize, ManifestClip, SplitManifest};
use crate::{
    chat_archive::{self, Archive},
    error::AppError,
    segment,
};
use omnirec_ipc::RecordSession;
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

const STAGED_NAME: &str = "staged.ts";

fn reject(zh: &'static str, en: &'static str) -> AppError {
    AppError::User(crate::i18n::text(zh, en).into())
}

fn reject_dynamic(zh: String, en: String) -> AppError {
    AppError::User(if crate::i18n::is_english() { en } else { zh })
}

fn ensure_private_empty_dir(dir: &Path) -> Result<(), AppError> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(reject(
            "暂存路径不是独立目录",
            "The staging path is not a private directory",
        ));
    }
    let mut entries = std::fs::read_dir(dir)?;
    if entries.next().transpose()?.is_some() {
        return Err(reject(
            "暂存目录必须为空",
            "The staging directory must be empty",
        ));
    }
    Ok(())
}

fn clear_staging_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                let _ = std::fs::remove_dir_all(&path);
            }
            _ => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn stamp_from_meta(meta: &std::fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

fn not_regular(path: &Path) -> AppError {
    reject_dynamic(
        format!("输入不是普通文件：{}", path.display()),
        format!("Input is not a regular file: {}", path.display()),
    )
}

fn file_stamp(path: &Path) -> Result<FileStamp, AppError> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(not_regular(path));
    }
    Ok(stamp_from_meta(&meta))
}

fn optional_file_stamp(path: &Path) -> Result<Option<FileStamp>, AppError> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
        Ok(meta) => {
            if !meta.is_file() {
                return Err(not_regular(path));
            }
            Ok(Some(stamp_from_meta(&meta)))
        }
    }
}

#[derive(Clone, Debug)]
struct PartFile {
    index: u32,
    path: PathBuf,
    stamp: FileStamp,
}

#[derive(Clone, Debug)]
struct InputSnapshot {
    source: PathBuf,
    first: u32,
    last: u32,
    parts: Vec<PartFile>,
    related: Vec<(PathBuf, Option<FileStamp>)>,
}

fn validate_placeholder(source: &Path) -> Result<(), AppError> {
    match std::fs::symlink_metadata(source) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(()),
        Ok(_) => Err(reject(
            "原预留路径已有内容，保留原独立收尾",
            "The original reserved path already has content; keep the normal finalizer",
        )),
    }
}

fn validate_timeline(id: &str, tl: &Timeline) -> Result<(), AppError> {
    if !tl.session_id().is_empty() && tl.session_id() != id {
        return Err(reject(
            "时间轴会话与待暂存录像不一致",
            "The timeline session does not match the recording being staged",
        ));
    }
    if tl.has_splicing() || tl.pending_scan.is_some() {
        return Err(reject(
            "录像含续录裁剪、片内修复或未完成检查，交回原独立收尾",
            "The recording has reconnect trim, internal repair, or an unfinished check; use the normal finalizer",
        ));
    }
    let runs = tl.runs();
    if runs.is_empty() || tl.duration_ms() <= 0 {
        return Err(reject(
            "时间轴为空，无法暂存",
            "The timeline is empty and cannot be staged",
        ));
    }
    let mut media_end = 0i64;
    let mut prev_wall_end: Option<i64> = None;
    let mut prev_first: Option<u32> = None;
    for run in runs {
        if run.media_start_ms != media_end
            || run.media_end_ms <= run.media_start_ms
            || run.wall_end_ms < run.wall_start_ms
            || run.first_part > run.last_part
        {
            return Err(reject(
                "时间轴记录无效，无法暂存",
                "The timeline is invalid and cannot be staged",
            ));
        }
        if prev_first.is_some_and(|prev| run.first_part <= prev)
            || prev_wall_end.is_some_and(|prev| run.wall_start_ms < prev)
        {
            return Err(reject(
                "时间轴区间顺序无效，无法暂存",
                "The timeline runs are out of order and cannot be staged",
            ));
        }
        media_end = run.media_end_ms;
        prev_wall_end = Some(run.wall_end_ms);
        prev_first = Some(run.first_part);
    }
    if media_end != tl.duration_ms() {
        return Err(reject(
            "时间轴总时长不一致，无法暂存",
            "The timeline duration is inconsistent and cannot be staged",
        ));
    }
    Ok(())
}

fn inspect(row: &RecordSession, tl: &Timeline, source: &Path) -> Result<InputSnapshot, AppError> {
    validate_placeholder(source)?;
    validate_timeline(&row.id, tl)?;
    let paths = segment::try_collect_parts(source)?;
    if paths.is_empty() {
        return Err(reject(
            "没有可暂存的原片分片",
            "No source parts are available to stage",
        ));
    }
    let mut parts = Vec::with_capacity(paths.len());
    let mut previous: Option<u32> = None;
    for path in paths {
        let index = segment::part_index(&path).ok_or_else(|| {
            reject(
                "原片分片编号无效，无法暂存",
                "A source part has an invalid index and cannot be staged",
            )
        })?;
        if previous.is_some_and(|prev| prev.checked_add(1) != Some(index)) {
            return Err(reject(
                "原片分片编号不连续，无法暂存",
                "The source part numbers are not contiguous and cannot be staged",
            ));
        }
        let stamp = file_stamp(&path)?;
        if stamp.len == 0 {
            return Err(reject(
                "原片分片为空，无法暂存",
                "A source part is empty and cannot be staged",
            ));
        }
        parts.push(PartFile { index, path, stamp });
        previous = Some(index);
    }
    let first = parts.first().map_or(0, |part| part.index);
    let last = parts.last().map_or(first, |part| part.index);
    let runs = tl.runs();
    if runs.first().is_none_or(|run| run.first_part != first)
        || runs
            .iter()
            .any(|run| run.first_part < first || run.first_part > last || run.last_part > last)
    {
        return Err(reject(
            "时间轴分片范围与原片不一致，无法暂存",
            "The timeline part range does not match the source and cannot be staged",
        ));
    }
    let mut related_paths = vec![source.to_path_buf()];
    for ext in ["jsonl", "chat.stage", "chat.input", "danmaku.profile.json"] {
        related_paths.push(source.with_extension(ext));
    }
    let mut related = Vec::with_capacity(related_paths.len());
    for path in related_paths {
        if related.iter().any(|(seen, _)| seen == &path) {
            continue;
        }
        let stamp = optional_file_stamp(&path)?;
        related.push((path, stamp));
    }
    Ok(InputSnapshot {
        source: source.to_path_buf(),
        first,
        last,
        parts,
        related,
    })
}

fn verify_snapshot(snapshot: &InputSnapshot) -> Result<(), AppError> {
    let current = segment::try_collect_parts(&snapshot.source)?;
    if current.len() != snapshot.parts.len() {
        return Err(reject(
            "暂存期间原片分片数量发生变化",
            "The number of source parts changed during staging",
        ));
    }
    for (path, saved) in current.iter().zip(&snapshot.parts) {
        if path != &saved.path || file_stamp(path)? != saved.stamp {
            return Err(reject(
                "暂存期间原片分片发生变化",
                "A source part changed during staging",
            ));
        }
    }
    for (path, saved) in &snapshot.related {
        if optional_file_stamp(path)? != *saved {
            return Err(reject(
                "暂存期间原始输入或弹幕依据发生变化",
                "Original inputs or chat evidence changed during staging",
            ));
        }
    }
    Ok(())
}

fn clone_private_file(source: &Path, target: &Path) -> Result<(), AppError> {
    let meta = std::fs::symlink_metadata(source)?;
    if !meta.is_file() {
        return Err(not_regular(source));
    }
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(reject(
            "暂存目录存在同名文件",
            "A file with the same name already exists in the staging directory",
        ));
    }
    match std::fs::hard_link(source, target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let input = std::fs::File::open(source)?;
            crate::post::publish_copy(input, target).map_err(|err| AppError::from_io(err, target))
        }
    }
}

fn prepare_chat(source: &Path, id: &str, staged: &Path) -> Result<(), AppError> {
    let stage_source = source.with_extension("chat.stage");
    let stage_meta = std::fs::symlink_metadata(&stage_source).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            reject(
                "缺少冻结的弹幕原件，保留原独立收尾",
                "Frozen chat input is missing; keep the normal finalizer",
            )
        } else {
            AppError::from_io(err, &stage_source)
        }
    })?;
    if !stage_meta.is_file() {
        return Err(not_regular(&stage_source));
    }
    let raw_stage = std::fs::read(&stage_source)?;
    let value: serde_json::Value = serde_json::from_slice(&raw_stage).map_err(|_| {
        reject(
            "冻结的弹幕依据损坏，保留原独立收尾",
            "Frozen chat evidence is damaged; keep the normal finalizer",
        )
    })?;
    if value["session"].as_str() != Some(id) {
        return Err(reject(
            "冻结的弹幕依据属于其他录像，保留原独立收尾",
            "Frozen chat evidence belongs to another recording; keep the normal finalizer",
        ));
    }
    let needs_input = value["hash"].is_string();
    let input_source = source.with_extension("chat.input");
    let input_present = match std::fs::symlink_metadata(&input_source) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Err(not_regular(&input_source)),
    };
    if needs_input && !input_present {
        return Err(reject(
            "冻结的弹幕原件缺失，保留原独立收尾",
            "Frozen chat input is missing; keep the normal finalizer",
        ));
    }
    clone_private_file(&stage_source, &staged.with_extension("chat.stage"))?;
    if input_present {
        clone_private_file(&input_source, &staged.with_extension("chat.input"))?;
    }
    let profile_source = source.with_extension("danmaku.profile.json");
    match std::fs::symlink_metadata(&profile_source) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
        Ok(meta) if meta.is_file() => {
            clone_private_file(
                &profile_source,
                &staged.with_extension("danmaku.profile.json"),
            )?;
        }
        Ok(_) => return Err(not_regular(&profile_source)),
    }
    Ok(())
}

fn path_string(path: &Path) -> Result<String, AppError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        reject(
            "暂存路径不是有效文本",
            "The staging path is not valid UTF-8",
        )
    })
}

struct StagedChat {
    track: Option<(String, i64)>,
    archive: Archive,
}

fn build_staged_chat(
    manifest: SplitManifest,
    timeline: Timeline,
    duration_ms: i64,
    staged: PathBuf,
) -> Result<StagedChat, AppError> {
    let tracks = chat_tracks::build(&manifest, Some(&timeline), &[Some(duration_ms)])?;
    if tracks.len() != 1 {
        return Err(reject(
            "暂存弹幕轨数量不正确",
            "The staged chat track count is invalid",
        ));
    }
    let track = tracks.into_iter().next().unwrap();
    let archive = chat_archive::read_unregistered(&staged)?;
    if !archive.summary.complete {
        return Err(reject(
            "原始弹幕归档不完整，保留原独立收尾",
            "The original chat archive is incomplete; keep the normal finalizer",
        ));
    }
    Ok(StagedChat { track, archive })
}

async fn stage_inner(
    row: RecordSession,
    tl: Timeline,
    chat: bool,
    dir: &Path,
) -> Result<(RecordSession, Option<Archive>), AppError> {
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(reject(
            "应用正在退出，已取消暂存",
            "The app is exiting; staging was cancelled",
        ));
    }
    let source_text = row
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            reject(
                "录像缺少原预留路径",
                "The recording has no original reserved path",
            )
        })?
        .to_owned();
    let source = PathBuf::from(&source_text);
    let snapshot = {
        let row = row.clone();
        let tl = tl.clone();
        let source = source.clone();
        tokio::task::spawn_blocking(move || inspect(&row, &tl, &source))
            .await
            .map_err(|err| AppError::Internal(err.to_string()))??
    };
    let staged = dir.join(STAGED_NAME);
    let staged_text = path_string(&staged)?;
    if chat {
        let source = source.clone();
        let id = row.id.clone();
        let staged_clone = staged.clone();
        tokio::task::spawn_blocking(move || prepare_chat(&source, &id, &staged_clone))
            .await
            .map_err(|err| AppError::Internal(err.to_string()))??;
    }
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(reject(
            "应用正在退出，已取消暂存",
            "The app is exiting; staging was cancelled",
        ));
    }
    let end = snapshot.last.checked_add(1).ok_or_else(|| {
        reject(
            "分片编号溢出，无法暂存",
            "Part index overflow; cannot stage",
        )
    })?;
    let merged_size = segment::merge_range(&source, &staged, snapshot.first, Some(end))
        .await
        .map_err(AppError::Ffmpeg)?;
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(reject(
            "应用正在退出，已取消暂存",
            "The app is exiting; staging was cancelled",
        ));
    }
    let staged_meta = std::fs::symlink_metadata(&staged)?;
    if !staged_meta.is_file() || staged_meta.len() == 0 || staged_meta.len() != merged_size {
        return Err(reject(
            "暂存媒体未完整落盘",
            "The staged media was not written completely",
        ));
    }
    let measured = crate::post::media_duration_ms(&staged)
        .await
        .ok_or_else(|| {
            reject(
                "无法确认暂存媒体时长",
                "Could not determine the staged media duration",
            )
        })?;
    let duration_ms = i64::try_from(measured)
        .ok()
        .filter(|duration| *duration > 0)
        .ok_or_else(|| reject("暂存媒体时长无效", "The staged media duration is invalid"))?;
    let file_size = i64::try_from(staged_meta.len())
        .map_err(|_| reject("暂存媒体大小无效", "The staged media size is invalid"))?;
    let (danmaku_path, danmaku_count, archive) = if chat {
        let manifest = SplitManifest {
            writer_started_ms: None,
            danmaku_windows: vec![(0, duration_ms)],
            version: internal_finalize::MANIFEST_VERSION,
            session_id: row.id.clone(),
            room_id: row.room_id.clone(),
            source: staged_text.clone(),
            status: row.status.clone(),
            reason: row.reason.clone().unwrap_or_default(),
            error: row.error.clone(),
            quality: row.quality.clone(),
            quality_history: row.quality_history.clone(),
            line: row.line.clone(),
            post: Default::default(),
            clips: vec![ManifestClip {
                id: row.id.clone(),
                output: staged_text.clone(),
                path: staged_text.clone(),
                final_path: None,
                post_state: None,
                post_error: None,
                start: snapshot.first,
                end: Some(end),
                reason: None,
                started_at: row.started_at,
                ended_at: row.ended_at.unwrap_or(row.started_at),
            }],
            rendered: 0,
            completed: false,
            timeline: None,
            splicing: None,
            split_plan: None,
            suspected_overlap: false,
            retained: None,
            fallback: None,
            internal_summary: None,
        };
        let staged_for_build = staged.clone();
        let built = tokio::task::spawn_blocking(move || {
            build_staged_chat(manifest, tl, duration_ms, staged_for_build)
        })
        .await
        .map_err(|err| AppError::Internal(err.to_string()))??;
        let expected_track = staged.with_extension("jsonl");
        let (path, count) = match built.track {
            Some((path, count)) => {
                if Path::new(&path) != expected_track || count <= 0 || !expected_track.is_file() {
                    return Err(reject(
                        "暂存弹幕回放轨无效",
                        "The staged chat replay track is invalid",
                    ));
                }
                (Some(path), count)
            }
            None => (None, 0),
        };
        (path, count, Some(built.archive))
    } else {
        (None, 0, None)
    };
    let snapshot_for_verify = snapshot.clone();
    tokio::task::spawn_blocking(move || verify_snapshot(&snapshot_for_verify))
        .await
        .map_err(|err| AppError::Internal(err.to_string()))??;
    if crate::process::shutting_down() || crate::process::probes_stopped() {
        return Err(reject(
            "应用正在退出，已取消暂存",
            "The app is exiting; staging was cancelled",
        ));
    }
    let final_meta = std::fs::symlink_metadata(&staged)?;
    if !final_meta.is_file() || final_meta.len() != merged_size {
        return Err(reject(
            "暂存媒体在收尾前发生变化",
            "The staged media changed before completion",
        ));
    }
    let mut staged_row = row;
    staged_row.file_path = Some(staged_text);
    staged_row.file_size = file_size;
    staged_row.duration_ms = duration_ms;
    staged_row.danmaku_path = danmaku_path;
    staged_row.danmaku_count = danmaku_count;
    Ok((staged_row, archive))
}

pub(super) async fn stage(
    row: RecordSession,
    tl: Timeline,
    chat: bool,
    dir: &Path,
) -> Result<(RecordSession, Option<Archive>), AppError> {
    ensure_private_empty_dir(dir)?;
    let result = stage_inner(row, tl, chat, dir).await;
    if result.is_err() {
        clear_staging_dir(dir);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::internal_scan::{Hit, Span};
    use crate::recorder::timeline::{PendingScan, Progress, Timeline};

    fn row(id: &str, source: &Path) -> RecordSession {
        RecordSession {
            id: id.into(),
            room_id: "r1".into(),
            started_at: 1,
            ended_at: Some(2),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: Some(source.display().to_string()),
            file_size: 0,
            duration_ms: 0,
            quality: None,
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: None,
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: Some(source.display().to_string()),
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        }
    }

    fn timeline(source: &Path, id: &str, last_part: u32) -> Timeline {
        let mut tl = Timeline::default();
        tl.set_session(id);
        tl.update(
            source,
            1_000_000,
            0,
            &Progress::fixed_at(10_000, None, 1_000_000, 1_010_000),
        );
        tl.note_part(last_part);
        tl
    }

    fn write_parts(source: &Path, indices: &[u32]) {
        for index in indices {
            std::fs::write(
                PathBuf::from(segment::part_name(source, *index)),
                format!("part-{index}"),
            )
            .unwrap();
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("live.flv");
        std::fs::write(&source, b"").unwrap();
        write_parts(&source, &[0, 1]);
        let dir = tmp.path().join("stage");
        std::fs::create_dir(&dir).unwrap();
        (tmp, source, dir)
    }

    #[tokio::test]
    async fn rejects_existing_271_and_291_risks_without_touching_inputs() {
        for case in ["internal", "pending", "duplicates"] {
            let (tmp, source, dir) = setup();
            let mut tl = timeline(&source, "s1", 1);
            match case {
                "internal" => {
                    tl.set_internal_hits(vec![Hit {
                        spans: vec![Span {
                            part: 0,
                            video: [0, 4],
                            audio: [0, 4],
                            first: true,
                        }],
                        start_ms: 1_000,
                        end_ms: 2_000,
                        audio_rate: 48_000,
                        audio_samples: 1_024,
                        terminal: None,
                    }]);
                }
                "pending" => {
                    tl.pending_scan = Some(PendingScan {
                        parts: vec![(0, 5, 1), (1, 5, 2)],
                        chat: false,
                    });
                }
                "duplicates" => {
                    tl.note_duplicates(
                        &source,
                        1_000_000,
                        1,
                        &Progress::fixed_at(1_000, None, 1_011_000, 1_012_000),
                        &[1],
                    );
                }
                _ => unreachable!(),
            }
            let before = std::fs::read(segment::part_name(&source, 1)).unwrap();
            assert!(
                stage(row("s1", &source), tl, false, &dir).await.is_err(),
                "{case}"
            );
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "{case}");
            assert_eq!(std::fs::read(&source).unwrap(), b"");
            assert_eq!(
                std::fs::read(segment::part_name(&source, 1)).unwrap(),
                before
            );
            drop(tmp);
        }
    }

    #[tokio::test]
    async fn rejects_non_contiguous_parts_and_non_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("live.flv");
        std::fs::write(&source, b"").unwrap();
        write_parts(&source, &[0, 2]);
        let dir = tmp.path().join("stage");
        std::fs::create_dir(&dir).unwrap();
        let tl = timeline(&source, "s1", 2);
        assert!(stage(row("s1", &source), tl, false, &dir).await.is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert!(!Path::new(&segment::part_name(&source, 1)).exists());

        let (_tmp, source, dir) = setup();
        let keep = dir.join("keep.txt");
        std::fs::write(&keep, b"existing").unwrap();
        let tl = timeline(&source, "s1", 1);
        assert!(stage(row("s1", &source), tl, false, &dir).await.is_err());
        assert_eq!(std::fs::read(&keep).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn requires_frozen_chat_input_before_copying_media() {
        let (_tmp, source, dir) = setup();
        let tl = timeline(&source, "s1", 1);
        assert!(stage(row("s1", &source), tl.clone(), true, &dir)
            .await
            .is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(std::fs::read(&source).unwrap(), b"");

        std::fs::write(
            source.with_extension("chat.stage"),
            br#"{"session":"s1","hash":"missing"}"#,
        )
        .unwrap();
        assert!(stage(row("s1", &source), tl, true, &dir).await.is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn clones_frozen_chat_evidence_without_touching_originals() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("live.flv");
        let stage_bytes = br#"{"session":"s1","hash":"abc"}"#;
        let input_bytes = b"{\"rid\":\"a:0\",\"rx\":1,\"t\":1}\n";
        std::fs::write(source.with_extension("chat.stage"), stage_bytes).unwrap();
        std::fs::write(source.with_extension("chat.input"), input_bytes).unwrap();
        let staged = tmp.path().join("staged.ts");
        prepare_chat(&source, "s1", &staged).unwrap();
        assert_eq!(
            std::fs::read(staged.with_extension("chat.stage")).unwrap(),
            stage_bytes
        );
        assert_eq!(
            std::fs::read(staged.with_extension("chat.input")).unwrap(),
            input_bytes
        );
        assert_eq!(
            std::fs::read(source.with_extension("chat.stage")).unwrap(),
            stage_bytes
        );
        assert_eq!(
            std::fs::read(source.with_extension("chat.input")).unwrap(),
            input_bytes
        );
        assert!(prepare_chat(&source, "other", &tmp.path().join("again.ts")).is_err());
    }

    #[test]
    fn snapshot_detects_changed_or_new_source_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("live.flv");
        std::fs::write(&source, b"").unwrap();
        write_parts(&source, &[0, 1]);
        let tl = timeline(&source, "s1", 1);
        let snapshot = inspect(&row("s1", &source), &tl, &source).unwrap();
        verify_snapshot(&snapshot).unwrap();
        std::fs::write(segment::part_name(&source, 1), b"changed").unwrap();
        assert!(verify_snapshot(&snapshot).is_err());
        std::fs::write(segment::part_name(&source, 1), b"part-1").unwrap();
        std::fs::write(segment::part_name(&source, 2), b"part-2").unwrap();
        assert!(verify_snapshot(&snapshot).is_err());
    }

    #[test]
    fn reads_and_verifies_unregistered_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("staged.ts");
        std::fs::write(
            base.with_extension("chat.raw.jsonl"),
            b"{\"rid\":\"a:0\",\"rx\":1,\"t\":1,\"c\":\"x\"}\n",
        )
        .unwrap();
        let summary = crate::chat_archive::Summary {
            raw: 1,
            replay: 1,
            complete: true,
            mapped: true,
            ..Default::default()
        };
        crate::chat_archive::write_map(&base, &summary, &serde_json::json!({"duration": 1000}))
            .unwrap();
        let archive = crate::chat_archive::read_unregistered(&base).unwrap();
        assert_eq!(archive.summary.raw, 1);
        archive.verify().unwrap();
        std::fs::write(base.with_extension("chat.raw.jsonl"), b"changed").unwrap();
        assert!(crate::chat_archive::read_unregistered(&base).is_err());
    }
}
