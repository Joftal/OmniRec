//! 286 第 5.3 节：仅清理本次无标题自动录制命中排除词的误录。
//!
//! 目标只由原始会话与其分组唯一确定；先核实房间、分组、状态与文件归属，
//! 再把专属文件逐个移入系统回收站。全部成功后才在一个事务里删除整组历史；
//! 任何失败都不永久删除文件，也不把已有历史改成“已清理”。

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use omnirec_ipc::RecordSession;

use crate::db::Db;

/// 与 `postprocess::write_danmaku_ass` 写入的新版导出注释保持一致；旧版无注释的字幕
/// 无法证明是自动生成还是用户编辑，按“保留用户文件”处理。
const AUTO_ASS_HEADER: &[u8] = b"[Script Info]\n; OmniRec subtitle export\n";

/// 把本次误录的整组专属文件移入系统回收站，成功清理历史后返回需要移除缩略图的会话 ID。
pub(super) async fn trash_mistaken_recording(
    db: &Db,
    room_id: &str,
    root_session_id: &str,
) -> Result<Vec<String>, String> {
    trash_mistaken_recording_with(db, room_id, root_session_id, |path| {
        crate::post::trash_async(path)
    })
    .await
}

async fn trash_mistaken_recording_with<F, Fut>(
    db: &Db,
    room_id: &str,
    root_session_id: &str,
    mut trash: F,
) -> Result<Vec<String>, String>
where
    F: FnMut(PathBuf) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if room_id.trim().is_empty() || root_session_id.trim().is_empty() {
        return Err("录制任务标识无效，无法核实录像归属；未移动任何文件".into());
    }
    if db
        .get_room(room_id)
        .map_err(|err| format!("读取房间信息失败，未移动任何文件：{err}"))?
        .is_none()
    {
        return Err("房间不存在，无法清理本次误录；未移动任何文件".into());
    }
    let root = db
        .get_session(root_session_id)
        .map_err(|err| format!("读取录像记录失败，未移动任何文件：{err}"))?
        .ok_or_else(|| "录像不存在或不属于该房间，未移动任何文件".to_string())?;
    if root.room_id != room_id {
        return Err("录像不属于当前房间，未移动任何文件".into());
    }
    if root
        .group_id
        .as_deref()
        .is_some_and(|group| group != root_session_id)
    {
        return Err("该会话不是本次录制任务的起始分段，未移动任何文件".into());
    }

    // 同组早先一段可能刚生成封面。只短暂等待读占用，超时保留文件与历史。
    let _media = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        db.media_group_lock(root_session_id).write_owned(),
    )
    .await
    .map_err(|_| "这场录像正在播放、导出或被其他任务占用，已保留全部文件和历史记录".to_string())?;

    let mut sessions = load_group(db, room_id, root_session_id)?;
    check_idle(db, &sessions)?;

    // 先补登记已经发布但尚未写回 burn_path 的烧录成品，再按最新路径核对归属。
    for session in &sessions {
        let _ = db.recover_burn_output(&session.id).map_err(|err| {
            format!("录像烧录成品待登记或文件异常，无法确认归属，已保留全部文件和历史记录：{err}")
        })?;
    }
    sessions = load_group(db, room_id, root_session_id)?;
    check_idle(db, &sessions)?;

    verify_recovery_copies(db, &sessions)?;

    let target_ids: HashSet<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
    let outside = collect_outside_references(db, &target_ids)?;

    let mut anchors = HashSet::new();
    let mut tracks = Vec::new();
    let mut bases = Vec::new();
    for session in &sessions {
        for raw in [
            session.file_path.as_deref(),
            session.source_path.as_deref(),
            session.burn_path.as_deref(),
        ] {
            if let Some(path) = raw.and_then(non_empty_path) {
                anchors.insert(path_key_string(&path));
            }
        }
        for raw in [session.source_path.as_deref(), session.file_path.as_deref()] {
            if let Some(path) = raw.and_then(non_empty_path) {
                push_unique_path(&mut bases, path);
            }
        }
        if let Some(path) = non_empty_path(session.danmaku_path.as_deref().unwrap_or("")) {
            push_unique_path(&mut tracks, path);
        }
        for raw in [session.source_path.as_deref(), session.file_path.as_deref()] {
            if let Some(base) = raw.and_then(non_empty_path) {
                push_unique_path(&mut tracks, base.with_extension("jsonl"));
            }
        }
    }

    let mut candidates: BTreeMap<String, (PathBuf, bool)> = BTreeMap::new();
    for session in &sessions {
        let owned = crate::retention::owned_files(db, session)
            .map_err(|err| format!("无法确认录像文件归属，已保留全部文件和历史记录：{err}"))?;
        for path in owned {
            insert_candidate(&mut candidates, path, &anchors);
        }
    }
    for base in bases.iter().chain(tracks.iter()) {
        for ext in [
            "split.json",
            "split.json.lock",
            "ffmpeg.pid",
            "split-src",
            "timeline.json",
            "timeline-raw.jsonl",
            "chat.input",
            "chat.stage",
            "clip0.tmp",
        ] {
            let path = base.with_extension(ext);
            insert_candidate(&mut candidates, path, &anchors);
        }
        for part in crate::segment::collect_parts(base) {
            insert_candidate(&mut candidates, part, &anchors);
        }
    }

    candidates.retain(|_, (path, _)| !outside.conflicts(path));

    let canonical_ass: HashSet<String> = tracks
        .iter()
        .map(|track| path_key_string(&track.with_extension("ass")))
        .collect();
    let mut skip = Vec::new();
    for (key, (path, _)) in &candidates {
        if is_export_ass_sidecar(path, &tracks) {
            skip.push(key.clone());
            continue;
        }
        if canonical_ass.contains(key) && !is_generated_ass(path)? {
            skip.push(key.clone());
        }
    }
    for key in skip {
        candidates.remove(&key);
    }

    let mut existing = preflight_files(candidates.into_values())?;
    // 等待同组收尾时用户可能已移走或替换其中一段。不得凭旧路径清走新文件。
    for session in &sessions {
        let Some(main) = session.file_path.as_deref().and_then(non_empty_path) else {
            return Err("未能确认本次录像的成片路径，已保留全部文件和历史记录".into());
        };
        if outside.conflicts(&main) {
            return Err("成片与其他录像共用路径，已保留全部文件和历史记录".into());
        }
        let size = std::fs::symlink_metadata(&main)
            .map_err(|e| {
                format!(
                    "无法核对成片，已保留全部文件和历史记录：{} ({e})",
                    main.display()
                )
            })?
            .len();
        if size == 0
            || session.file_size <= 0
            || u64::try_from(session.file_size).ok() != Some(size)
        {
            return Err(format!(
                "成片大小与登记不一致，已保留全部文件和历史记录：{}",
                main.display()
            ));
        }
    }
    // 片段/边车先移，主媒体最后移，避免基名在全部旁挂处理完之前被新任务复用。
    existing.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| path_key_string(&a.0).cmp(&path_key_string(&b.0)))
    });

    let mut moved = Vec::new();
    let mut failed = Vec::new();
    for (path, _) in existing {
        match trash(path.clone()).await {
            Ok(()) => moved.push(path),
            Err(err) => failed.push((path, err)),
        }
    }
    if !failed.is_empty() {
        let mut message = format!(
            "部分录像文件未能确认移入废纸篓：已移动 {} 个，失败或待核实 {} 个；已保留录像历史记录和缩略图。",
            moved.len(),
            failed.len()
        );
        if !moved.is_empty() {
            message.push_str("\n已移动：");
            for path in &moved {
                message.push_str(&format!("\n- {}", path.display()));
            }
        }
        message.push_str("\n未完成或待核实：");
        for (path, err) in &failed {
            message.push_str(&format!("\n- {}：{err}", path.display()));
        }
        return Err(message);
    }

    let ids: Vec<String> = sessions.iter().map(|session| session.id.clone()).collect();
    db.delete_recording_group_atomic(room_id, root_session_id, &ids)
        .map_err(|err| {
            if moved.is_empty() {
                format!("清理录像历史记录失败，历史记录和缩略图已保留：{err}")
            } else {
                format!(
                    "文件已移入废纸篓（{} 个），但清理录像历史记录失败；历史记录和缩略图已保留：{err}",
                    moved.len()
                )
            }
        })?;
    Ok(ids)
}

fn load_group(db: &Db, room_id: &str, root_session_id: &str) -> Result<Vec<RecordSession>, String> {
    let sessions = db
        .group_sessions(root_session_id)
        .map_err(|err| format!("读取录像分组失败，未移动任何文件：{err}"))?;
    if sessions.is_empty() || !sessions.iter().any(|session| session.id == root_session_id) {
        return Err("录像分组不存在或已变化，未移动任何文件".into());
    }
    if sessions.iter().any(|session| session.room_id != room_id) {
        return Err("录像分组包含其他房间的记录，无法确认归属，未移动任何文件".into());
    }
    Ok(sessions)
}

fn check_idle(db: &Db, sessions: &[RecordSession]) -> Result<(), String> {
    for session in sessions {
        if session.status == "recording" {
            return Err("录像仍在录制或收尾中，暂不能清理；已保留全部文件和历史记录".into());
        }
        if matches!(
            session.post_state.as_str(),
            "recording" | "sealed" | "posting" | "validating" | "committing"
        ) {
            return Err("录像后处理尚未结束，暂不能清理；已保留全部文件和历史记录".into());
        }
        if session.burn_state == "running" {
            return Err("录像仍在烧录，暂不能清理；已保留全部文件和历史记录".into());
        }
        if crate::post::session_active(&session.id) {
            return Err("录像仍有后台任务在运行，暂不能清理；已保留全部文件和历史记录".into());
        }
        if db
            .has_pending_post_output(&session.id)
            .map_err(|err| format!("读取后处理登记失败，未移动任何文件：{err}"))?
        {
            return Err(
                "录像仍有待登记的后处理成品，无法确认归属；已保留全部文件和历史记录".into(),
            );
        }
        if db
            .split_manifest_for(&session.id)
            .map_err(|err| format!("读取分片清单失败，未移动任何文件：{err}"))?
            .is_some()
        {
            return Err("录像仍有待恢复的分片，请先完成收尾；已保留全部文件和历史记录".into());
        }
    }
    Ok(())
}

fn verify_recovery_copies(db: &Db, sessions: &[RecordSession]) -> Result<(), String> {
    for session in sessions {
        for (path, size, sha256) in db
            .recovery_copies(&session.id)
            .map_err(|err| format!("读取恢复副本记录失败，未移动任何文件：{err}"))?
        {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if !meta.is_file()
                        || i64::try_from(meta.len()).ok() != Some(size)
                        || crate::fsutil::file_sha256(&path).map_err(|err| {
                            format!(
                                "无法核对恢复副本，已保留全部文件和历史记录：{} ({err})",
                                path.display()
                            )
                        })? != sha256
                    {
                        return Err(format!(
                            "恢复副本内容已变化，无法确认录像归属，已保留全部文件和历史记录：{}",
                            path.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = path.parent().filter(|parent| parent.is_absolute()) else {
                        return Err(format!(
                            "恢复副本路径尚未定位，无法确认归属，已保留全部文件和历史记录：{}",
                            path.display()
                        ));
                    };
                    std::fs::read_dir(parent).map_err(|err| {
                        format!(
                            "录像所在目录不可用，未移动任何文件：{} ({err})",
                            parent.display()
                        )
                    })?;
                }
                Err(err) => {
                    return Err(format!(
                        "无法读取恢复副本，已保留全部文件和历史记录：{} ({err})",
                        path.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct OutsideRefs {
    exact: HashSet<String>,
    stem_prefixes: HashSet<String>,
}

impl OutsideRefs {
    fn add(&mut self, path: &Path) {
        let key = path_key_string(path);
        if key.is_empty() || key == "." {
            return;
        }
        let stem = path_key_string(&path.with_extension(""));
        if !stem.is_empty() && stem != "." {
            self.stem_prefixes.insert(format!("{stem}."));
        }
        self.exact.insert(key);
    }

    fn conflicts(&self, path: &Path) -> bool {
        let key = path_key_string(path);
        if self.exact.contains(&key) {
            return true;
        }
        key.bytes()
            .enumerate()
            .any(|(index, byte)| byte == b'.' && self.stem_prefixes.contains(&key[..=index]))
    }
}

fn collect_outside_references(db: &Db, target_ids: &HashSet<&str>) -> Result<OutsideRefs, String> {
    let mut sessions = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = db
            .list_sessions(None, 500, offset)
            .map_err(|err| format!("读取录像索引失败，未移动任何文件：{err}"))?;
        let count = page.len();
        sessions.extend(page);
        if count < 500 {
            break;
        }
        offset += count;
    }
    let manifests = db
        .split_manifest_groups()
        .map_err(|err| format!("读取分片清单索引失败，未移动任何文件：{err}"))?;
    let mut refs = OutsideRefs::default();
    for session in &sessions {
        if target_ids.contains(session.id.as_str()) {
            continue;
        }
        for raw in [
            session.file_path.as_deref(),
            session.source_path.as_deref(),
            session.danmaku_path.as_deref(),
            session.burn_path.as_deref(),
        ] {
            if let Some(path) = raw.and_then(non_empty_path) {
                refs.add(&path);
            }
        }
        for file in db
            .media_files(&session.id)
            .map_err(|err| format!("读取媒体文件索引失败，未移动任何文件：{err}"))?
        {
            if let Some(path) = non_empty_path(&file.path) {
                refs.add(&path);
            }
        }
        if let Some(archive) = db
            .chat_archive(&session.id)
            .map_err(|err| format!("读取弹幕归档索引失败，未移动任何文件：{err}"))?
        {
            for raw in [archive.raw_path.as_deref(), archive.map_path.as_deref()]
                .into_iter()
                .flatten()
            {
                if let Some(path) = non_empty_path(raw) {
                    refs.add(&path);
                }
            }
        }
        for (path, _, _) in db
            .recovery_copies(&session.id)
            .map_err(|err| format!("读取恢复副本索引失败，未移动任何文件：{err}"))?
        {
            refs.add(&path);
        }
    }
    for manifest in manifests.values() {
        if let Some(path) = non_empty_path(manifest) {
            refs.add(&path);
        }
    }
    Ok(refs)
}

fn insert_candidate(
    candidates: &mut BTreeMap<String, (PathBuf, bool)>,
    path: PathBuf,
    anchors: &HashSet<String>,
) {
    let Some(cleaned) = non_empty_path(&path.to_string_lossy()) else {
        return;
    };
    let key = path_key_string(&cleaned);
    let anchor = anchors.contains(&key);
    let entry = candidates.entry(key).or_insert_with(|| (cleaned, anchor));
    entry.1 |= anchor;
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    let key = path_key_string(&path);
    if !paths
        .iter()
        .any(|existing| path_key_string(existing) == key)
    {
        paths.push(path);
    }
}

fn preflight_files(
    candidates: impl IntoIterator<Item = (PathBuf, bool)>,
) -> Result<Vec<(PathBuf, bool)>, String> {
    let mut existing = Vec::new();
    for (path, anchor) in candidates {
        if !path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(format!(
                "录像路径尚未定位，未移动任何文件，已保留录像历史记录：{}",
                path.display()
            ));
        }
        let Some(parent) = path.parent().filter(|parent| parent.is_absolute()) else {
            return Err(format!(
                "录像路径尚未定位，未移动任何文件，已保留录像历史记录：{}",
                path.display()
            ));
        };
        std::fs::read_dir(parent).map_err(|err| {
            format!(
                "录像所在磁盘或目录不可用，未移动任何文件，已保留录像历史记录：{} ({err})",
                parent.display()
            )
        })?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => existing.push((path, anchor)),
            Ok(_) => {
                return Err(format!(
                    "录像文件类型异常，未移动任何文件，已保留录像历史记录：{}",
                    path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "无法读取录像文件，未移动任何文件，已保留录像历史记录：{} ({err})",
                    path.display()
                ));
            }
        }
    }
    Ok(existing)
}

fn is_export_ass_sidecar(path: &Path, tracks: &[PathBuf]) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let parent_key = path_key_string(parent);
    for track in tracks {
        if !track
            .parent()
            .is_some_and(|track_parent| path_key_string(track_parent) == parent_key)
        {
            continue;
        }
        let Some(stem) = track.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(stem) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(".export-") else {
            continue;
        };
        let Some(number) = rest.strip_suffix(".ass") else {
            continue;
        };
        if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn is_generated_ass(path: &Path) -> Result<bool, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => {
            return Err(format!(
                "无法读取弹幕字幕文件，未移动任何文件，已保留录像历史记录：{} ({err})",
                path.display()
            ));
        }
    };
    let mut header = [0u8; AUTO_ASS_HEADER.len()];
    let mut read = 0usize;
    while read < header.len() {
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(format!(
                    "无法读取弹幕字幕文件，未移动任何文件，已保留录像历史记录：{} ({err})",
                    path.display()
                ));
            }
        }
    }
    Ok(header[..read].starts_with(AUTO_ASS_HEADER))
}

fn non_empty_path(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

fn path_key_string(path: &Path) -> String {
    crate::paths::path_key(path)
        .to_string_lossy()
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use rusqlite::Connection;

    use crate::db::Db;
    use crate::error::AppError;

    const ROOT_ID: &str = "root-session";

    struct Fixture {
        dir: tempfile::TempDir,
        db_path: PathBuf,
        db: Db,
        trash_dir: PathBuf,
        calls: Rc<RefCell<Vec<PathBuf>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("test.db");
            let db = Db::open(&db_path).unwrap();
            let trash_dir = dir.path().join("mock-trash");
            std::fs::create_dir_all(&trash_dir).unwrap();
            Self {
                dir,
                db_path,
                db,
                trash_dir,
                calls: Rc::new(RefCell::new(Vec::new())),
            }
        }

        fn seed_room(&self, id: &str, key: &str) {
            self.db
                .exec_batch_for_test(&format!(
                    "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                     VALUES ('{id}', 'bilibili', '{key}', 'https://live.bilibili.com/{key}', '主播', '房间', 0, 0);"
                ))
                .unwrap();
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, path: &Path, bytes: &[u8]) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, bytes).unwrap();
        }

        async fn run(
            &self,
            room_id: &str,
            root_session_id: &str,
            fail: Option<&Path>,
        ) -> Result<Vec<String>, String> {
            self.run_with(room_id, root_session_id, fail, None).await
        }

        async fn run_with(
            &self,
            room_id: &str,
            root_session_id: &str,
            fail: Option<&Path>,
            fake_ok_without_move: Option<&Path>,
        ) -> Result<Vec<String>, String> {
            let trash_dir = self.trash_dir.clone();
            let calls = self.calls.clone();
            let failed = fail.map(Path::to_path_buf);
            let fake = fake_ok_without_move.map(Path::to_path_buf);
            let mut serial = 0usize;
            trash_mistaken_recording_with(&self.db, room_id, root_session_id, |path| {
                calls.borrow_mut().push(path.clone());
                if failed.as_deref() == Some(path.as_path()) {
                    return std::future::ready(Err("模拟移入失败（文件被占用）".to_string()));
                }
                let result = if fake.as_deref() == Some(path.as_path()) {
                    Err("移入回收站超时，操作结果未确认".to_string())
                } else {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "file".into());
                    serial += 1;
                    let target = trash_dir.join(format!("{serial:03}-{name}"));
                    std::fs::rename(&path, target).map_err(|err| format!("模拟回收站失败：{err}"))
                };
                std::future::ready(result)
            })
            .await
        }
    }

    fn session(
        id: &str,
        room_id: &str,
        started_at: i64,
        file_path: &Path,
        source_path: &Path,
        danmaku_path: Option<&Path>,
    ) -> RecordSession {
        RecordSession {
            id: id.into(),
            room_id: room_id.into(),
            started_at,
            ended_at: Some(started_at + 10),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: Some(file_path.display().to_string()),
            file_size: std::fs::metadata(file_path).map_or(10, |m| m.len() as i64),
            duration_ms: 1000,
            quality: Some("1080p".into()),
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: Some("line".into()),
            error: None,
            danmaku_path: danmaku_path.map(|path| path.display().to_string()),
            danmaku_count: 1,
            source_path: Some(source_path.display().to_string()),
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

    #[allow(clippy::too_many_arguments)]
    fn seed_clip(
        fixture: &Fixture,
        id: &str,
        room_id: &str,
        group: &str,
        index: i64,
        started_at: i64,
        main: &Path,
        source: &Path,
        track: Option<&Path>,
    ) {
        let row = session(id, room_id, started_at, main, source, track);
        if index == 0 {
            fixture.db.create_session(&row).unwrap();
        } else {
            fixture
                .db
                .create_clip(&row, group, index, Some("duration"))
                .unwrap();
        }
    }

    fn auto_ass_bytes() -> &'static [u8] {
        b"[Script Info]\n; OmniRec subtitle export\nScriptType: v4.00+\n[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,hi\n"
    }

    #[tokio::test]
    async fn cleans_only_target_group_artifacts_and_keeps_shared_exports_and_other_recordings() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        fixture.seed_room("r-other", "2");

        // Same room, earlier independent recording (should become the new recent summary).
        let older_main = fixture.path("older.mp4");
        fixture.write(&older_main, b"older");
        seed_clip(
            &fixture,
            "s-old",
            "r",
            "s-old",
            0,
            10,
            &older_main,
            &older_main,
            None,
        );
        let other_room_main = fixture.path("other-room.mp4");
        fixture.write(&other_room_main, b"other room");
        seed_clip(
            &fixture,
            "s-other-room",
            "r-other",
            "s-other-room",
            0,
            11,
            &other_room_main,
            &other_room_main,
            None,
        );

        let root_main = fixture.path("live.mp4");
        let root_source = fixture.path("live.flv");
        let root_track = fixture.path("live.jsonl");
        let root_ass = fixture.path("live.ass");
        let root_export = fixture.path("live.export-1.ass");
        let root_part = PathBuf::from(crate::segment::part_name(&root_source, 0));
        let root_split = root_source.with_extension("split.json");
        let root_timeline = root_source.with_extension("timeline.json");
        let root_raw = root_source.with_extension("chat.raw.jsonl");
        let root_map = root_source.with_extension("chat.map.json");
        let root_burn = fixture.path("live.danmaku.mp4");
        let root_derived = fixture.path("live.extra.mp4");
        let root_recovery = fixture.path("live.part0001.recovery-source.ts");
        let root_profile = root_track.with_extension("danmaku.profile.json");
        for path in [
            &root_main,
            &root_source,
            &root_track,
            &root_export,
            &root_part,
            &root_split,
            &root_timeline,
            &root_raw,
            &root_burn,
            &root_derived,
            &root_recovery,
            &root_profile,
        ] {
            fixture.write(path, b"artifact");
        }
        fixture.write(&root_ass, auto_ass_bytes());

        let clip_main = fixture.path("clip1.mp4");
        let clip_source = fixture.path("clip1.flv");
        let clip_track = fixture.path("clip1.jsonl");
        let clip_ass = fixture.path("clip1.ass");
        let clip_export = fixture.path("clip1.export-2.ass");
        for path in [&clip_main, &clip_source, &clip_track, &clip_export] {
            fixture.write(path, b"clip artifact");
        }
        fixture.write(&clip_ass, b"user edited subtitles\n");

        // User files sharing a prefix must never be swept by name.
        let user_sidecar = fixture.path("live.notes");
        let similar_prefix = fixture.path("live-other.mp4");
        let invalid_part = fixture.path("live.extra.part0000.omnirec-ts");
        for path in [&user_sidecar, &similar_prefix, &invalid_part] {
            fixture.write(path, b"user file");
        }

        seed_clip(
            &fixture,
            ROOT_ID,
            "r",
            ROOT_ID,
            0,
            20,
            &root_main,
            &root_source,
            Some(&root_track),
        );
        seed_clip(
            &fixture,
            "clip-1",
            "r",
            ROOT_ID,
            1,
            21,
            &clip_main,
            &clip_source,
            Some(&clip_track),
        );
        fixture
            .db
            .set_session_group(ROOT_ID, ROOT_ID, 0, None)
            .unwrap();

        // Valid registered chat archive; raw is shared with another recording and must stay.
        crate::chat_archive::write_map(
            &root_source,
            &crate::chat_archive::Summary {
                raw: 1,
                replay: 1,
                complete: true,
                ..Default::default()
            },
            &serde_json::json!({}),
        )
        .unwrap();
        crate::chat_archive::register(&fixture.db, ROOT_ID, &root_source).unwrap();

        // Another independent recording in the same room references the target raw archive.
        let shared_main = fixture.path("shared-other.mp4");
        fixture.write(&shared_main, b"other");
        let shared_row = session(
            "s-shared-user",
            "r",
            12,
            &shared_main,
            &shared_main,
            Some(&root_raw),
        );
        fixture.db.create_session(&shared_row).unwrap();
        fixture
            .db
            .set_session_group("s-shared-user", "s-shared-user", 0, None)
            .unwrap();

        // Burn path, derived file and recovery copy must all be part of the target scope.
        fixture
            .db
            .exec_batch_for_test(&format!(
                "UPDATE record_session SET burn_path='{}', burn_state='done' WHERE id='{ROOT_ID}';
                 INSERT INTO media_file (session_id, path, role, size, format, state, created_at)
                 VALUES ('{ROOT_ID}', '{}', 'derived', 8, 'mp4', 'present', 0);
                 INSERT INTO clip_check (group_id, pending, updated_at) VALUES ('{ROOT_ID}', 1, 0);",
                root_burn.display(),
                root_derived.display(),
            ))
            .unwrap();
        let recovery_sha = crate::fsutil::file_sha256(&root_recovery).unwrap();
        fixture
            .db
            .register_recovery_copy(
                ROOT_ID,
                &root_recovery,
                std::fs::metadata(&root_recovery).unwrap().len(),
                &recovery_sha,
            )
            .unwrap();

        let before_summary = fixture.db.session_summary("r").unwrap();
        assert_eq!(before_summary.total, 3);

        let ids = fixture.run("r", ROOT_ID, None).await.unwrap();
        assert_eq!(ids, vec![ROOT_ID.to_string(), "clip-1".to_string()]);

        let moved = fixture.calls.borrow();
        for path in [
            &root_main,
            &root_source,
            &root_track,
            &root_ass,
            &root_part,
            &root_split,
            &root_timeline,
            &root_map,
            &root_burn,
            &root_derived,
            &root_recovery,
            &root_profile,
            &clip_main,
            &clip_source,
            &clip_track,
        ] {
            assert!(moved.contains(path), "应移入模拟回收站：{}", path.display());
            assert!(!path.exists(), "文件应已离开原处：{}", path.display());
        }
        for kept in [
            &root_export,
            &clip_export,
            &clip_ass,
            &root_raw,
            &user_sidecar,
            &similar_prefix,
            &invalid_part,
            &older_main,
            &other_room_main,
            &shared_main,
        ] {
            assert!(
                kept.is_file(),
                "不得移动共享/用户/其他录像文件：{}",
                kept.display()
            );
        }
        assert_eq!(
            std::fs::read(&clip_ass).unwrap(),
            b"user edited subtitles\n",
            "用户修改的字幕保留原文"
        );
        assert_eq!(
            std::fs::read(&root_raw).unwrap(),
            b"artifact",
            "被其他录像引用的归档保留"
        );

        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_none());
        assert!(fixture.db.get_session("clip-1").unwrap().is_none());
        assert!(fixture.db.get_session("s-old").unwrap().is_some());
        assert!(fixture.db.get_session("s-other-room").unwrap().is_some());
        assert!(fixture.db.get_session("s-shared-user").unwrap().is_some());
        assert!(fixture.db.chat_archive(ROOT_ID).unwrap().is_none());
        assert!(fixture.db.media_files(ROOT_ID).unwrap().is_empty());
        assert!(fixture.db.recovery_copies(ROOT_ID).unwrap().is_empty());

        let room = fixture.db.get_room("r").unwrap().unwrap();
        assert_eq!(
            room.last_session_id.as_deref(),
            Some("s-shared-user"),
            "最近摘要要按剩余最新录像刷新"
        );
        assert_eq!(room.last_session_duration_ms, 1000);
        assert_eq!(fixture.db.session_summary("r").unwrap().total, 2);

        let conn = Connection::open(&fixture.db_path).unwrap();
        let clip_checks: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM clip_check WHERE group_id = ?1",
                [ROOT_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(clip_checks, 0, "关联的分组检测索引应随之清理");
    }

    #[tokio::test]
    async fn preserves_user_modified_and_exported_ass_but_trashes_generated_ass() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        let track = fixture.path("live.jsonl");
        let ass = fixture.path("live.ass");
        let export = fixture.path("live.export-1.ass");
        fixture.write(&main, b"main");
        fixture.write(&track, b"track");
        fixture.write(&ass, b"user edits");
        fixture.write(&export, b"export copy");
        seed_clip(
            &fixture,
            ROOT_ID,
            "r",
            ROOT_ID,
            0,
            1,
            &main,
            &main,
            Some(&track),
        );

        let ids = fixture.run("r", ROOT_ID, None).await.unwrap();
        assert_eq!(ids, vec![ROOT_ID.to_string()]);
        assert!(!main.exists(), "主文件已移走");
        assert!(ass.is_file(), "没有归属注释的用户字幕后保留");
        assert!(export.is_file(), "用户导出的 ASS 副本保留");
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_none());

        // Generated canonical ASS is moved with the mistaken recording.
        fixture.seed_room("r2", "2");
        let main2 = fixture.path("live2.mp4");
        let track2 = fixture.path("live2.jsonl");
        let ass2 = fixture.path("live2.ass");
        fixture.write(&main2, b"main");
        fixture.write(&track2, b"track");
        fixture.write(&ass2, auto_ass_bytes());
        seed_clip(
            &fixture,
            "s2",
            "r2",
            "s2",
            0,
            1,
            &main2,
            &main2,
            Some(&track2),
        );
        fixture.run("r2", "s2", None).await.unwrap();
        assert!(!main2.exists() && !ass2.exists());
    }

    #[tokio::test]
    async fn partial_failure_keeps_history_and_can_be_retried_without_permanent_delete() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        let sidecar = fixture.path("live.split.json");
        let track = fixture.path("live.jsonl");
        fixture.write(&main, b"main");
        fixture.write(&sidecar, b"index");
        fixture.write(&track, b"track");
        seed_clip(
            &fixture,
            ROOT_ID,
            "r",
            ROOT_ID,
            0,
            1,
            &main,
            &main,
            Some(&track),
        );

        let error = fixture
            .run("r", ROOT_ID, Some(main.as_path()))
            .await
            .unwrap_err();
        assert!(
            error.contains("已移动") && error.contains("失败或待核实"),
            "{error}"
        );
        assert!(error.contains(main.to_string_lossy().as_ref()), "{error}");
        assert!(!sidecar.exists(), "先移动到回收站的边车不恢复也不永久删除");
        assert!(main.is_file(), "失败文件仍留在原处");
        assert!(
            fixture.db.get_session(ROOT_ID).unwrap().is_some(),
            "失败时保留历史"
        );
        let moved: Vec<_> = std::fs::read_dir(&fixture.trash_dir)
            .unwrap()
            .flatten()
            .collect();
        assert!(moved
            .iter()
            .any(|entry| { std::fs::read(entry.path()).unwrap().as_slice() == b"index" }));

        // Retry: already-moved sidecar is skipped; remaining main succeeds and history clears.
        fixture.calls.borrow_mut().clear();
        let ids = fixture.run("r", ROOT_ID, None).await.unwrap();
        assert_eq!(ids, vec![ROOT_ID.to_string()]);
        assert!(!main.exists());
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_none());
    }

    #[tokio::test]
    async fn timeout_or_unconfirmed_trash_keeps_history_and_reports_detail() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        fixture.write(&main, b"main");
        seed_clip(&fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &main, &main, None);

        let error = fixture
            .run_with("r", ROOT_ID, None, Some(main.as_path()))
            .await
            .unwrap_err();
        assert!(
            error.contains("超时") && error.contains("待核实"),
            "{error}"
        );
        assert!(main.is_file(), "未确认超时不得当成功");
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }

    #[tokio::test]
    async fn replaced_or_missing_master_preserves_chat_and_history() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        let chat = fixture.path("live.jsonl");
        fixture.write(&main, b"video");
        fixture.write(&chat, b"chat");
        seed_clip(
            &fixture,
            ROOT_ID,
            "r",
            ROOT_ID,
            0,
            1,
            &main,
            &main,
            Some(&chat),
        );
        fixture.write(&main, b"different content");
        assert!(fixture
            .run("r", ROOT_ID, None)
            .await
            .unwrap_err()
            .contains("大小"));
        std::fs::rename(&main, fixture.path("moved.mp4")).unwrap();
        assert!(fixture
            .run("r", ROOT_ID, None)
            .await
            .unwrap_err()
            .contains("无法核对"));
        assert!(fixture.calls.borrow().is_empty());
        assert!(chat.is_file() && fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }

    #[tokio::test]
    async fn missing_volume_or_parent_rejects_before_moving_anything() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let missing_dir = fixture.path("unmounted-drive");
        let main = missing_dir.join("live.mp4");
        seed_clip(&fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &main, &main, None);

        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("磁盘或目录不可用"), "{error}");
        assert!(
            fixture.calls.borrow().is_empty(),
            "预检失败前不得移动任何文件"
        );
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }

    #[tokio::test]
    async fn ownership_mismatch_and_root_checks_do_not_touch_files() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        fixture.seed_room("r2", "2");
        let root_main = fixture.path("root.mp4");
        let clip_main = fixture.path("clip.mp4");
        fixture.write(&root_main, b"root");
        fixture.write(&clip_main, b"clip");
        seed_clip(
            &fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &root_main, &root_main, None,
        );
        seed_clip(
            &fixture, "clip-1", "r", ROOT_ID, 1, 2, &clip_main, &clip_main, None,
        );

        for (room, root) in [("r2", ROOT_ID), ("r", "clip-1"), ("r", "missing")] {
            let error = fixture.run(room, root, None).await.unwrap_err();
            assert!(
                error.contains("房间") || error.contains("起始分段") || error.contains("不存在")
            );
            assert!(fixture.calls.borrow().is_empty());
            assert!(root_main.is_file() && clip_main.is_file());
            assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
            assert!(fixture.db.get_session("clip-1").unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn pending_recovery_processing_recording_and_media_lock_preserve_everything() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        fixture.write(&main, b"main");
        seed_clip(&fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &main, &main, None);

        fixture
            .db
            .set_split_manifest(ROOT_ID, Some("/tmp/pending.split.json"))
            .unwrap();
        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("待恢复的分片"), "{error}");
        assert!(fixture.calls.borrow().is_empty());
        fixture.db.set_split_manifest(ROOT_ID, None).unwrap();

        fixture
            .db
            .exec_batch_for_test(
                "UPDATE record_session SET status='recording' WHERE id='root-session';",
            )
            .unwrap();
        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("录制"), "{error}");
        fixture
            .db
            .exec_batch_for_test(
                "UPDATE record_session SET status='finished' WHERE id='root-session';",
            )
            .unwrap();

        fixture
            .db
            .exec_batch_for_test("INSERT INTO post_output_receipt(session_id, receipt) VALUES ('root-session', '{}');")
            .unwrap();
        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("后处理"), "{error}");
        fixture
            .db
            .exec_batch_for_test("DELETE FROM post_output_receipt WHERE session_id='root-session';")
            .unwrap();

        fixture
            .db
            .exec_batch_for_test(
                "UPDATE record_session SET burn_state='running' WHERE id='root-session';",
            )
            .unwrap();
        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("烧录"), "{error}");
        fixture
            .db
            .exec_batch_for_test(
                "UPDATE record_session SET burn_state='none' WHERE id='root-session';",
            )
            .unwrap();

        let lock = fixture.db.media_group_lock(ROOT_ID).write_owned().await;
        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("占用") || error.contains("播放"), "{error}");
        drop(lock);

        assert!(fixture.calls.borrow().is_empty());
        assert!(main.is_file());
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }

    #[tokio::test]
    async fn changed_recovery_copy_is_rejected_before_any_move() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let main = fixture.path("live.mp4");
        let recovery = fixture.path("live.part0000.recovery-source.ts");
        fixture.write(&main, b"main");
        fixture.write(&recovery, b"original");
        seed_clip(&fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &main, &main, None);
        fixture
            .db
            .register_recovery_copy(
                ROOT_ID,
                &recovery,
                std::fs::metadata(&recovery).unwrap().len(),
                &crate::fsutil::file_sha256(&recovery).unwrap(),
            )
            .unwrap();
        fixture.write(&recovery, b"user changed copy");

        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("恢复副本内容已变化"), "{error}");
        assert!(fixture.calls.borrow().is_empty());
        assert!(main.is_file() && recovery.is_file());
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }

    #[tokio::test]
    async fn history_delete_failure_is_atomic_and_reports_moved_files() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let root_main = fixture.path("root.mp4");
        let clip_main = fixture.path("clip.mp4");
        fixture.write(&root_main, b"root");
        fixture.write(&clip_main, b"clip");
        seed_clip(
            &fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &root_main, &root_main, None,
        );
        seed_clip(
            &fixture, "clip-1", "r", ROOT_ID, 1, 2, &clip_main, &clip_main, None,
        );
        fixture
            .db
            .exec_batch_for_test(&format!(
                "INSERT INTO clip_check (group_id, pending, updated_at) VALUES ('{ROOT_ID}', 1, 0);
                 CREATE TRIGGER reject_clip_delete BEFORE DELETE ON record_session
                 WHEN OLD.id='clip-1' BEGIN SELECT RAISE(ABORT, 'boom'); END;"
            ))
            .unwrap();

        let error = fixture.run("r", ROOT_ID, None).await.unwrap_err();
        assert!(error.contains("清理录像历史记录失败"), "{error}");
        assert!(
            !root_main.exists() && !clip_main.exists(),
            "文件已在回收站，如实报告"
        );
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
        assert!(fixture.db.get_session("clip-1").unwrap().is_some());
        assert!(!fixture.db.media_files(ROOT_ID).unwrap().is_empty());
        let room = fixture.db.get_room("r").unwrap().unwrap();
        assert_eq!(room.last_session_id.as_deref(), Some("clip-1"));

        let conn = Connection::open(&fixture.db_path).unwrap();
        let clip_checks: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM clip_check WHERE group_id = ?1",
                [ROOT_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(clip_checks, 1, "事务回滚保留索引，不出现半清理");
    }

    #[tokio::test]
    async fn history_delete_is_transactional_when_expected_ids_change() {
        let fixture = Fixture::new();
        fixture.seed_room("r", "1");
        let root_main = fixture.path("root.mp4");
        fixture.write(&root_main, b"root");
        seed_clip(
            &fixture, ROOT_ID, "r", ROOT_ID, 0, 1, &root_main, &root_main, None,
        );
        let result = fixture
            .db
            .delete_recording_group_atomic("r", ROOT_ID, &["wrong".to_string()]);
        assert!(matches!(result, Err(AppError::User(_))));
        assert!(fixture.db.get_session(ROOT_ID).unwrap().is_some());
    }
}
