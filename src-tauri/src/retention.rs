//! 媒体库保留策略：按天数 / 总容量清理旧录像。
//!
//! 只在三个时机跑：应用启动、每次录制收尾、保存设置。都不做定时器——
//! 桌面端绝大多数时间没有新文件，定时扫盘只是耗电。
//!
//! 删除是「文件 + 同名弹幕 + 数据库行」一起删：媒体库按数据库行渲染，
//! 只删文件会留下永远打不开的卡片，只删行会留下永远看不见的孤儿文件。

use std::collections::HashSet;
use std::path::Path;

use crate::db::{Db, PrunedTaskData};

/// 任务中心数据保留 180 天；再按条数封顶，避免一天几百个任务时无限增长。
/// 时间淘汰仍保留最近 500 条已结束任务，长期不录制也不会把历史清空。
pub const TASK_HISTORY_DAYS: i64 = 180;
pub const TASK_HISTORY_KEEP_RECENT: usize = 500;
pub const TASK_HISTORY_MAX: usize = 20_000;
pub const TASK_EVENT_MAX: usize = 200_000;

/// 清理任务历史与阶段事件。
///
/// 任务事件与历史是任务中心的审计数据，不能跟录像文件共用「0 = 不清理」：
/// 一张默认开启的页面不应该无限写库。这里固定一个保守窗口，不做定时器，
/// 跟随应用启动、录制收尾和保存设置三个既有清理时机运行。
pub fn enforce_tasks(db: &Db) -> PrunedTaskData {
    let cutoff = crate::db::now_ts() - TASK_HISTORY_DAYS * 86_400;
    match db.prune_task_data(
        cutoff,
        TASK_HISTORY_KEEP_RECENT,
        TASK_HISTORY_MAX,
        TASK_EVENT_MAX,
    ) {
        Ok(pruned) => {
            if pruned.history > 0 || pruned.events > 0 {
                tracing::info!(
                    history = pruned.history,
                    events = pruned.events,
                    "任务中心保留策略：已清理旧任务与阶段事件"
                );
            }
            pruned
        }
        Err(err) => {
            tracing::warn!(%err, "清理任务中心历史失败");
            PrunedTaskData::default()
        }
    }
}

/// 保留策略按场次核算。受保护场次占预算，不能作为删除目标。
pub(crate) struct Entry {
    pub id: String,
    pub size: i64,
    pub started_at: i64,
    pub protected: bool,
}

struct Selection {
    victims: Vec<String>,
    protected_bytes: u64,
}

/// 清理结果，用于日志与测试。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub deleted: usize,
    pub freed: u64,
}

/// 读设置并执行清理；两个阈值都是 0 表示「不自动删」，直接返回。
#[cfg(test)]
pub fn enforce_from_settings(db: &Db) -> Cleaned {
    enforce_with_thumbnails(db, None)
}

pub fn enforce_with_thumbnails(db: &Db, thumb_dir: Option<&Path>) -> Cleaned {
    let days = read_u32(db, crate::settings::KEY_RETENTION_DAYS).min(3650);
    let max_gb = read_u32(db, crate::settings::KEY_MAX_TOTAL_GB).min(100_000);
    if days == 0 && max_gb == 0 {
        tracing::debug!("保留策略未启用（天数和容量上限都为 0）");
        return Cleaned::default();
    }
    let entries = match db.retention_rows() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(%err, "读取媒体库失败，跳过保留策略");
            return Cleaned::default();
        }
    };
    let max_bytes = u64::from(max_gb) * 1024 * 1024 * 1024;
    let Selection {
        victims,
        protected_bytes,
    } = select(&entries, crate::db::now_ts(), days, max_bytes);
    if max_bytes > 0 && protected_bytes > max_bytes {
        tracing::warn!(
            protected_bytes,
            max_bytes,
            "受保护录像的占用已超过保留容量，等待恢复或收尾后重新清理"
        );
    }
    if victims.is_empty() {
        tracing::debug!(
            total = entries.len(),
            days,
            max_gb,
            "保留策略扫描完成，没有需要清理的录像"
        );
        return Cleaned::default();
    }

    enforce_selected_groups(db, &victims, thumb_dir)
}

fn enforce_selected_groups(db: &Db, groups: &[String], thumb_dir: Option<&Path>) -> Cleaned {
    let mut cleaned = Cleaned::default();
    for group in groups {
        let lock = db.media_group_lock(group);
        let Ok(_media) = lock.try_write_owned() else {
            continue;
        };
        let mut sessions = match db.group_sessions(group) {
            Ok(sessions) => sessions,
            Err(err) => {
                tracing::warn!(%err, %group, "读取整场录像失败，跳过");
                continue;
            }
        };
        // 候选快照后，手动后处理可能已发布成品但登记失败。持组锁复查每个片段。
        if sessions.is_empty()
            || sessions
                .iter()
                .any(|session| !matches!(db.has_pending_post_output(&session.id), Ok(false)))
        {
            continue;
        }
        // A recovery may have created a new receipt since the initial scan;
        // a single active member blocks the whole group.
        let mut skip = false;
        for session in &sessions {
            if let Err(err) = db.recover_burn_output(&session.id) {
                tracing::warn!(%err, id = %session.id, "恢复待登记烧录失败，保留整场录像");
                skip = true;
                break;
            }
        }
        if skip {
            continue;
        }
        sessions = match db.group_sessions(group) {
            Ok(sessions) => sessions,
            Err(_) => continue,
        };
        if sessions.iter().any(|session| {
            session.status == "recording"
                || session.burn_state == "running"
                || matches!(
                    session.post_state.as_str(),
                    "recording" | "sealed" | "posting" | "validating" | "committing"
                )
                || crate::post::session_active(&session.id)
                || !matches!(db.split_manifest_for(&session.id), Ok(None))
        }) {
            continue;
        }
        let mut targets = Vec::new();
        let mut failed = false;
        for session in &sessions {
            match owned_files(db, session) {
                Ok(files) => targets.extend(files),
                Err(err) => {
                    tracing::warn!(%err, id = %session.id, "读取录像文件清单失败，保留整场录像");
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let freed = match remove_owned_files(&targets) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(%err, %group, "保留策略删除失败，保留整场录像");
                continue;
            }
        };
        let mut removed = 0usize;
        for session in &sessions {
            if let Err(err) = db.delete_session(&session.id) {
                tracing::warn!(%err, id = %session.id, "删除历史记录失败");
                failed = true;
                break;
            }
            if let Some(dir) = thumb_dir {
                crate::thumbs::remove_image(dir, &session.id);
            }
            removed += 1;
        }
        if failed {
            // 文件已删但库行没删完：保留计数，下一次启动会继续清理。
            tracing::warn!(%group, removed, total = sessions.len(), "整场录像只删除了部分数据库行");
        }
        cleaned.deleted += removed;
        cleaned.freed += freed;
    }
    if cleaned.deleted > 0 {
        tracing::info!(
            deleted = cleaned.deleted,
            freed = cleaned.freed,
            "媒体库保留策略：已清理旧录像"
        );
    }
    cleaned
}

/// Preflight every directory and remove primary media first. Stop on the first
/// failure so a locked video keeps its track, edited subtitles and profile for retry.
pub(crate) fn remove_owned_files(
    files: &[std::path::PathBuf],
) -> Result<u64, crate::error::AppError> {
    use crate::error::AppError;
    let _names = crate::filename::lock_recording_names();
    let check_parent = |path: &Path| -> Result<(), AppError> {
        let parent = path
            .parent()
            .filter(|p| p.is_absolute())
            .ok_or_else(|| AppError::Path(format!("录像路径尚未定位：{}", path.display())))?;
        std::fs::read_dir(parent).map_err(|e| AppError::from_io(e, parent))?;
        Ok(())
    };
    for file in files {
        check_parent(file)?;
    }
    let mut freed = 0;
    for file in files {
        let removed = std::fs::symlink_metadata(file).and_then(|meta| {
            std::fs::remove_file(file)?;
            Ok(meta.len())
        });
        match removed {
            Ok(bytes) => freed += bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => check_parent(file)?,
            Err(err) => return Err(AppError::from_io(err, file)),
        }
    }
    Ok(freed)
}

/// 手动导出会生成 `相同 stem.export-1.ass`；它们也属于这场录像的旁挂，
/// 删除整场或保留策略清理时不能留下无宿主的字幕副本。
fn export_ass_sidecars(track: &Path) -> Vec<std::path::PathBuf> {
    let Some(parent) = track.parent() else {
        return Vec::new();
    };
    let Some(stem) = track.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.export-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let number = name.strip_prefix(&prefix)?.strip_suffix(".ass")?;
            if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some(entry.path())
        })
        .collect()
}

/// 空白字符串或纯空白路径不能变成 `PathBuf::from("")`：那会被
/// `remove_owned_files` 判为相对路径，导致整场录像无法清理/删除。
fn non_empty_path(path: Option<&str>) -> Option<&Path> {
    path.map(str::trim)
        .filter(|path| !path.is_empty())
        .map(Path::new)
}

/// Only the original recording owns recorder sidecars and segments. A published
/// derivative owns its exact file, regardless of what another recording calls itself.
pub(crate) fn owned_files(
    db: &Db,
    session: &omnirec_ipc::RecordSession,
) -> Result<Vec<std::path::PathBuf>, crate::error::AppError> {
    // A failed registration can have appeared after the retention candidate scan.
    db.recover_burn_output(&session.id)?;
    let mut files = Vec::new();
    let source_base = non_empty_path(session.source_path.as_deref());
    let file_base = non_empty_path(session.file_path.as_deref());
    let original = match source_base {
        Some(source) if !session.source_deleted => Some(source),
        None => file_base,
        _ => None,
    };
    files.extend(file_base.map(std::path::PathBuf::from));
    files.extend(original.map(std::path::PathBuf::from));
    files.extend(non_empty_path(session.burn_path.as_deref()).map(std::path::PathBuf::from));
    for file in db.media_files(&session.id)? {
        if file.state != "deleted" {
            if let Some(path) = non_empty_path(Some(file.path.as_str())) {
                files.push(path.to_path_buf());
            }
        }
    }
    for (path, size, sha256) in db.recovery_copies(&session.id)? {
        use crate::error::AppError;
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().filter(|p| p.is_absolute()).ok_or_else(|| {
                    AppError::Path(format!("恢复副本路径尚未定位：{}", path.display()))
                })?;
                std::fs::read_dir(parent).map_err(|err| AppError::from_io(err, parent))?;
                continue;
            }
            Err(err) => return Err(AppError::from_io(err, &path)),
        };
        if metadata.is_file()
            && i64::try_from(metadata.len()).ok() == Some(size)
            && crate::fsutil::file_sha256(&path)? == sha256
        {
            files.push(path);
        } else {
            tracing::warn!(file = %path.display(), "恢复副本已变更，保留现有文件");
        }
    }
    // 弹幕归档只认本场登记表里的精确路径：不按同名扫描，不碰用户另存的导出副本；
    // 其他录像仍以精确路径引用时保留文件，避免误删。
    if let Some(archive) = db.chat_archive(&session.id)? {
        if let Some(registered) = crate::chat_archive::locate(db, session)? {
            registered.verify()?;
        }
        for raw in [archive.raw_path, archive.map_path].into_iter().flatten() {
            let Some(path) = non_empty_path(Some(raw.as_str())) else {
                continue;
            };
            if db.other_session_owns_path(&session.id, path)? {
                tracing::warn!(
                    session = %session.id,
                    file = %path.display(),
                    "弹幕归档仍被其他录像引用，保留文件"
                );
                continue;
            }
            files.push(path.to_path_buf());
        }
    }
    // 删源后 source_path 仍指向回收站里的母带，但它旁边的 split.json、
    // 分片和弹幕旁挂仍是本场录像的专属内部文件，必须继续清理；不能因为
    // source_deleted 就把 original 置空，留下永远占着 recording_stem_in_use
    // 的孤儿分片。
    if let Some(path) = source_base.or(original) {
        files.extend(
            ["split.json", "split.json.lock", "ffmpeg.pid", "split-src"]
                .map(|ext| path.with_extension(ext)),
        );
        files.extend(crate::segment::collect_parts(path));
    }
    if let Some(track) = non_empty_path(session.danmaku_path.as_deref())
        .map(std::path::PathBuf::from)
        .or_else(|| source_base.or(original).map(|p| p.with_extension("jsonl")))
    {
        files.extend([
            track.with_extension("ass"),
            crate::postprocess::danmaku_profile_path(&track),
        ]);
        for candidate in export_ass_sidecars(&track) {
            if !crate::filename::stem_in_use_except(&candidate, Some(&candidate))?
                && !db.other_session_owns_stem(&session.id, &candidate)?
            {
                files.push(candidate);
            }
        }
        files.push(track);
    }
    let mut seen = HashSet::new();
    files.retain(|path| seen.insert(path.clone()));
    Ok(files)
}

/// 先为不可删除的场次预留容量，其余按天数和从新到旧的顺序保留。
fn select(entries: &[Entry], now: i64, days: u32, max_bytes: u64) -> Selection {
    let (protected, mut sorted): (Vec<_>, Vec<_>) =
        entries.iter().partition(|entry| entry.protected);
    let protected_bytes = protected.iter().fold(0u64, |total, entry| {
        total.saturating_add(entry.size.max(0) as u64)
    });
    sorted.sort_unstable_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let cutoff = if days == 0 {
        i64::MIN
    } else {
        now - days as i64 * 86_400
    };
    let mut victims = Vec::new();
    let mut available = max_bytes.saturating_sub(protected_bytes);
    let mut overflow = max_bytes > 0 && protected_bytes > max_bytes;
    for entry in sorted {
        let size = entry.size.max(0) as u64;
        let expired = days > 0 && entry.started_at < cutoff;
        if expired {
            victims.push(entry.id.clone());
        } else if max_bytes > 0 {
            overflow |= size > available;
            if overflow {
                victims.push(entry.id.clone());
            } else {
                available -= size;
            }
        }
    }
    Selection {
        victims,
        protected_bytes,
    }
}

fn read_u32(db: &Db, key: &str) -> u32 {
    db.get_setting(key)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, started_at: i64, size: i64) -> Entry {
        Entry {
            id: id.to_string(),
            size,
            started_at,
            protected: false,
        }
    }

    #[test]
    fn zero_thresholds_keep_everything() {
        let entries = vec![entry("a", 0, 100)];
        assert!(select(&entries, 2_000_000_000, 0, 0).victims.is_empty());
    }

    #[test]
    fn days_drop_only_expired() {
        let now = 2_000_000_000;
        let entries = vec![
            entry("new", now - 3_600, 10),
            entry("old", now - 40 * 86_400, 10),
        ];
        assert_eq!(select(&entries, now, 30, 0).victims, ["old"]);
    }

    #[test]
    fn capacity_drops_from_oldest_and_takes_the_rest() {
        // 容量 250：new(100) 留，mid(100) 留，old(100) 溢出 → old 删；
        // 更旧的 ancient(1) 虽然很小，也一起删，避免「新删旧留」。
        let now = 2_000_000_000;
        let entries = vec![
            entry("new", now - 10, 100),
            entry("mid", now - 20, 100),
            entry("old", now - 30, 100),
            entry("ancient", now - 40, 1),
        ];
        assert_eq!(
            select(&entries, now, 0, 250).victims,
            vec!["old".to_string(), "ancient".to_string()]
        );
    }

    #[test]
    fn protected_capacity_is_reserved_before_expiry_and_newest_first_selection() {
        let now = 2_000_000_000;
        let mut protected = entry("pending", now - 30, 100);
        protected.protected = true;
        let mut expired_protected = entry("expired-pending", now - 90_000, 40);
        expired_protected.protected = true;
        let entries = [
            protected,
            expired_protected,
            entry("new", now - 1, 30),
            entry("old", now - 2, 40),
            entry("expired", now - 100_000, 15),
        ];
        let result = select(&entries, now, 1, 200);
        assert_eq!(result.protected_bytes, 140);
        assert_eq!(result.victims, ["old", "expired"]);
        assert_eq!(select(&entries, now, 1, 0).victims, ["expired"]);
        assert_eq!(
            select(&entries, now, 1, 100).victims,
            ["new", "old", "expired"]
        );
    }

    #[test]
    fn enforce_removes_every_artifact_of_a_session() {
        use std::time::{Duration, UNIX_EPOCH};
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = std::env::temp_dir().join(format!("omnirec-ret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录失败");
        let final_path = dir.join("旧录像.mp4");
        let started = crate::db::now_ts() - 3 * 86_400;
        std::fs::write(&final_path, vec![0u8; 1_048_576]).expect("写成品");
        for (suffix, bytes) in [("jsonl", 56usize), ("ass", 14), ("concat.txt", 84)] {
            std::fs::write(final_path.with_extension(suffix), vec![b'x'; bytes])
                .expect("写旁路文件");
        }
        let part = crate::segment::part_name(&final_path, 0);
        std::fs::write(&part, vec![b'x'; 32_768]).expect("写残留分片");
        let _ = std::fs::File::options()
            .write(true)
            .open(&final_path)
            .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)));

        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .expect("设置保留天数失败");
        db.exec_batch_for_test(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-r', 'bilibili', '8', 'https://live.bilibili.com/8', '主播', '房间', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
                 VALUES ('12345678-1234-1234-1234-123456789abc', 'rm-r', {started}, 'finished', '{}', 1048576, 60000);",
                final_path.display()
            ))
            .expect("播种失败");

        let cache = tempfile::tempdir().unwrap();
        let image = cache
            .path()
            .join("12345678-1234-1234-1234-123456789abc.jpg");
        std::fs::write(&image, b"thumb").unwrap();
        std::fs::write(cache.path().join("other.jpg"), b"keep").unwrap();
        let cleaned = enforce_with_thumbnails(&db, Some(cache.path()));
        assert!(!image.exists() && cache.path().join("other.jpg").is_file());
        assert_eq!(cleaned.deleted, 1);
        assert_eq!(cleaned.freed, 1_048_576 + 56 + 14 + 32_768);
        assert!(final_path.with_extension("concat.txt").is_file());
        for suffix in ["mp4", "jsonl", "ass"] {
            assert!(
                !final_path.with_extension(suffix).exists(),
                "{suffix} 应被清掉"
            );
        }
        assert!(!std::path::Path::new(&part).exists(), "残留分片应被清掉");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enforce_removes_burn_sidecars_when_main_stem_changes() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = std::env::temp_dir().join(format!(
            "omnirec-ret-burn-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("建目录失败");
        let main = dir.join("旧录像.danmaku.mp4");
        let source = dir.join("旧录像.flv");
        let jsonl = dir.join("旧录像.jsonl");
        let ass = dir.join("旧录像.ass");
        let profile = dir.join("旧录像.danmaku.profile.json");
        for path in [&main, &jsonl, &ass, &profile] {
            std::fs::write(path, vec![b'x'; 32]).expect("写测试文件失败");
        }
        let started = crate::db::now_ts() - 3 * 86_400;
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .expect("设置保留天数失败");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm-burn', 'bilibili', '10', 'https://live.bilibili.com/10', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms, danmaku_path, source_path, post_mode, post_state, source_deleted)
             VALUES ('s-burn', 'rm-burn', {started}, 'finished', '{}', 32, 1000, '{}', '{}', 'burn', 'done', 1);",
            main.display(),
            jsonl.display(),
            source.display()
        ))
        .expect("播种失败");

        let cleaned = enforce_from_settings(&db);

        assert_eq!(cleaned.deleted, 1, "烧录录像应被保留策略清理");
        assert!(!main.exists(), "烧录主文件应删除");
        assert!(!jsonl.exists(), "原始 JSONL 应删除");
        assert!(!ass.exists(), "原始 ASS 应删除");
        assert!(!profile.exists(), "原始 Profile 快照应删除");
        assert!(
            db.get_session("s-burn").expect("查询会话失败").is_none(),
            "会话行应删除"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn retention_rows_are_grouped_and_active_members_block_the_whole_group() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let now = crate::db::now_ts();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, group_id, clip_index)
             VALUES ('a0', 'r', {start}, 'finished', '/tmp/a0.mp4', 600, 'a0', 0),
                    ('a1', 'r', {start2}, 'finished', '/tmp/a1.mp4', 600, 'a0', 1);",
            start = now - 100,
            start2 = now - 50,
        ))
        .unwrap();
        let rows = db.retention_rows().unwrap();
        assert_eq!(rows.len(), 1, "同一场只应占一条保留策略候选");
        assert_eq!(rows[0].id, "a0");
        assert_eq!(rows[0].size, 1200, "容量应按整场合计");
        assert_eq!(rows[0].started_at, now - 100, "开始时间取最早片段");
        assert!(!rows[0].protected);

        db.exec_batch_for_test("UPDATE record_session SET burn_receipt='{}' WHERE id='a1';")
            .unwrap();
        let rows = db.retention_rows().unwrap();
        assert_eq!(rows[0].size, 1200);
        assert!(rows[0].protected, "任一片段有待登记烧录时整场都不能淘汰");

        db.exec_batch_for_test(
            "UPDATE record_session SET burn_receipt=NULL WHERE id='a1';
             INSERT INTO post_output_receipt VALUES ('a1', '{}');
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size)
             VALUES ('old', 'r', 1, 'finished', '/tmp/old.mp4', 400);",
        )
        .unwrap();
        let result = select(&db.retention_rows().unwrap(), now, 0, 1500);
        assert_eq!(result.protected_bytes, 1200);
        assert_eq!(result.victims, ["old"]);
    }

    #[test]
    fn retention_keeps_a_group_when_a_post_receipt_appears_after_selection() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("part-1.flv");
        let second = dir.path().join("part-2.flv");
        let track = second.with_extension("jsonl");
        let staged = dir.path().join(".staged.mp4");
        let output = second.with_extension("mp4");
        let eligible = dir.path().join("unrelated.flv");
        for path in [&first, &second, &track, &staged, &eligible] {
            std::fs::write(path, b"test media").unwrap();
        }
        let sql_path = |path: &Path| path.to_string_lossy().replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'fixture', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, group_id, clip_index)
             VALUES ('first', 'r', 1, 'finished', '{}', 'first', 0),
                    ('second', 'r', 2, 'finished', '{}', 'first', 1),
                    ('eligible', 'r', 3, 'finished', '{}', 'eligible', 0);",
            sql_path(&first),
            sql_path(&second),
            sql_path(&eligible),
        ))
        .unwrap();
        let selected = select(&db.retention_rows().unwrap(), crate::db::now_ts(), 1, 0).victims;
        assert_eq!(selected, ["eligible", "first"]);

        db.exec_batch_for_test(
            "CREATE TRIGGER reject_post_commit BEFORE UPDATE OF file_path ON record_session
             WHEN OLD.id='second' BEGIN SELECT RAISE(FAIL, 'test reject registration'); END;",
        )
        .unwrap();
        {
            let _media = db
                .session_media_lock("second")
                .unwrap()
                .try_write_owned()
                .unwrap();
            assert!(matches!(
                db.publish_post_output(
                    "second",
                    crate::post::ManualPost::Remux,
                    "convert",
                    &second,
                    &staged,
                    &output
                ),
                Err(crate::error::AppError::Published { .. })
            ));
        }

        let cleaned = enforce_selected_groups(&db, &selected, None);
        assert_eq!(cleaned.deleted, 1);
        assert!(!eligible.exists());
        assert!(db.get_session("eligible").unwrap().is_none());
        assert_eq!(db.group_sessions("first").unwrap().len(), 2);
        assert!(db.has_pending_post_output("second").unwrap());
        for path in [&first, &second, &track, &output] {
            assert_eq!(std::fs::read(path).unwrap(), b"test media");
        }
    }

    #[test]
    fn deleted_source_still_owns_split_files_and_danmaku_sidecars() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let main = dir.path().join("live.mp4");
        let track = dir.path().join("live.jsonl");
        for path in [&source, &main, &track] {
            std::fs::write(path, b"x").unwrap();
        }
        let split = source.with_extension("split.json");
        let part = std::path::PathBuf::from(crate::segment::part_name(&source, 0));
        std::fs::write(&split, b"{}").unwrap();
        std::fs::write(&part, b"x").unwrap();
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, source_path, source_deleted, danmaku_path, post_mode, post_state)
             VALUES ('s', 'r', 1, 'finished', '{}', 1, '{}', 1, '{}', 'convert', 'done');",
            main.display(),
            source.display(),
            track.display()
        ))
        .unwrap();
        let export = track.with_extension("export-1.ass");
        let export_two = track.with_extension("export-2.ass");
        std::fs::write(&export, b"x").unwrap();
        std::fs::write(&export_two, b"x").unwrap();
        let session = db.get_session("s").unwrap().unwrap();
        let files = owned_files(&db, &session).unwrap();
        assert!(files.contains(&split), "split.json 必须清理");
        assert!(files.contains(&part), "残留分片必须清理");
        assert!(files.contains(&export), "手导 ASS 副本应清理");
        assert!(files.contains(&export_two), "多份手导 ASS 副本应清理");
        std::fs::write(export.with_extension("flv"), b"another recording").unwrap();
        db.exec_batch_for_test(&format!("INSERT INTO record_session (id,room_id,started_at,status,source_path) VALUES ('other','r',2,'finished','{}')", export_two.with_extension("flv").display())).unwrap();
        let protected = owned_files(&db, &session).unwrap();
        assert!(!protected.contains(&export) && !protected.contains(&export_two));
        assert!(!files.contains(&source), "已删的源母带不应再次进入删除清单");
    }

    #[test]
    fn enforce_keeps_the_session_when_an_artifact_cannot_be_removed() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = std::env::temp_dir().join(format!("omnirec-ret-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录失败");
        // 把一个非空目录当作录像主文件：remove_file 会返回 EISDIR，模拟文件被占用/卷不可写。
        let final_path = dir.join("busy.mp4");
        std::fs::create_dir_all(&final_path).expect("建主文件目录失败");
        std::fs::write(final_path.join("keep"), b"x").expect("写占位文件失败");
        let started = crate::db::now_ts() - 3 * 86_400;
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .expect("设置保留天数失败");
        db.exec_batch_for_test(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-busy', 'bilibili', '9', 'https://live.bilibili.com/9', '主播', '房间', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
                 VALUES ('s-busy', 'rm-busy', {started}, 'finished', '{}', 1048576, 60000);",
                final_path.display()
            ))
            .expect("播种失败");

        let cleaned = enforce_from_settings(&db);
        assert_eq!(cleaned.deleted, 0, "删除失败时不能移除会话");
        assert!(
            db.get_session("s-busy").expect("查询会话失败").is_some(),
            "会话应保留以便下次重试"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enforce_keeps_the_session_when_the_parent_directory_is_gone() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = std::env::temp_dir().join(format!("omnirec-ret-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录失败");
        let final_path = dir.join("外置盘录像.mp4");
        std::fs::write(&final_path, b"x").expect("写成品");
        let started = crate::db::now_ts() - 3 * 86_400;
        db.set_setting(crate::settings::KEY_RETENTION_DAYS, "1")
            .expect("设置保留天数失败");
        db.exec_batch_for_test(&format!(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm-gone', 'bilibili', '10', 'https://live.bilibili.com/10', '主播', '房间', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, duration_ms)
                 VALUES ('s-gone', 'rm-gone', {started}, 'finished', '{}', 1, 60000);",
                final_path.display()
            ))
            .expect("播种失败");

        // 模拟外置盘拔出/挂载点消失：整棵目录都不存在，所有目标都是 NotFound。
        std::fs::remove_dir_all(&dir).expect("删除目录失败");
        let cleaned = enforce_from_settings(&db);
        assert_eq!(cleaned.deleted, 0, "父目录不可见时不能移除会话");
        assert!(
            db.get_session("s-gone").expect("查询会话失败").is_some(),
            "会话应保留，等卷恢复后重试"
        );
    }

    #[test]
    fn enforce_is_noop_without_settings() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        assert_eq!(enforce_from_settings(&db), Cleaned::default());
    }

    #[test]
    fn session_files_includes_split_manifest_lock() {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let main = dir.path().join("demo.flv");
        let lock = main.with_extension("split.json.lock");
        std::fs::write(&main, b"video").unwrap();
        std::fs::write(&lock, b"").unwrap();
        let session = omnirec_ipc::RecordSession {
            id: "s-lock".into(),
            room_id: "r1".into(),
            started_at: 1,
            ended_at: Some(2),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: Some(main.display().to_string()),
            file_size: 5,
            duration_ms: 1000,
            quality: None,
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: None,
            error: None,
            danmaku_path: None,
            danmaku_count: 0,
            source_path: Some(main.display().to_string()),
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        };
        let files = owned_files(&db, &session).expect("收集场次文件");
        assert!(
            files.contains(&lock),
            "删除/清理场次时必须一并清理 split.json.lock"
        );
    }

    #[test]
    fn owned_files_skips_blank_paths_without_blocking_cleanup() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = tempfile::tempdir().expect("创建临时目录");
        let source = dir.path().join("valid-source.flv");
        let track = dir.path().join("valid-source.jsonl");
        let main = dir.path().join("valid-main.mp4");
        for path in [&source, &track, &main] {
            std::fs::write(path, b"x").expect("写测试文件失败");
        }
        let sql_path = |path: &Path| path.to_string_lossy().replace('\'', "''");
        db.exec_batch_for_test(&format!(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r', 'bilibili', '1', 'fixture', 'host', 'title', 0, 0);
             INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size, source_path, post_mode, post_state, burn_path, danmaku_path)
             VALUES ('s', 'r', 1, 'finished', '', 1, '{}', 'source', 'done', '', '   ');
             INSERT INTO media_file (session_id, path, role, size, state, created_at)
             VALUES ('s', '', 'derived', 0, 'present', 0),
                    ('s', '   ', 'derived', 0, 'present', 0),
                    ('s', '{}', 'derived', 1, 'present', 0);",
            sql_path(&source),
            sql_path(&main),
        ))
        .expect("播种失败");

        let session = db.get_session("s").expect("查询失败").expect("会话存在");
        let files = owned_files(&db, &session).expect("收集文件清单");
        assert!(
            files
                .iter()
                .all(|path| !path.as_os_str().is_empty() && path.is_absolute()),
            "不应产生空路径或相对旁挂路径：{files:?}"
        );
        assert!(files.contains(&source), "有效源母带应进入清理清单");
        assert!(files.contains(&main), "有效登记派生文件应进入清理清单");
        assert!(files.contains(&track), "有效派生的弹幕侧车应进入清理清单");
        let removed = remove_owned_files(&files).expect("空串路径不应阻断正常删除");
        assert!(removed > 0);
        assert!(!source.exists() && !track.exists() && !main.exists());
    }

    #[test]
    fn owned_files_cleans_only_owned_chat_archives_and_keeps_exports() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        let dir = tempfile::tempdir().expect("创建临时目录");
        let main = dir.path().join("live.mp4");
        let raw = dir.path().join("live.chat.raw.jsonl");
        let map = dir.path().join("live.chat.map.json");
        let export = dir.path().join("live.export-1.chat.raw.jsonl");
        let sibling = dir.path().join("live.chat.map.json.tmp");
        let legacy_main = dir.path().join("legacy.mp4");
        let legacy_raw = dir.path().join("legacy.chat.raw.jsonl");
        for path in [
            &main,
            &raw,
            &map,
            &export,
            &sibling,
            &legacy_main,
            &legacy_raw,
        ] {
            std::fs::write(path, b"payload").expect("写测试文件失败");
        }
        db.exec_batch_for_test(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('r', 'bilibili', '1', 'fixture', 'host', 'title', 0, 0);",
            )
            .unwrap();
        let insert = |id: &str, file: &Path| {
            db.exec_batch_for_test(&format!("INSERT INTO record_session (id,room_id,started_at,status,file_path,file_size) VALUES ('{id}','r',1,'finished','{}',1000)",file.display())).unwrap();
        };
        insert("s", &main);
        insert("legacy", &legacy_main);
        std::fs::remove_file(&map).unwrap();
        crate::chat_archive::write_map(
            &main,
            &crate::chat_archive::Summary {
                raw: 1,
                replay: 1,
                complete: true,
                ..Default::default()
            },
            &serde_json::json!({}),
        )
        .unwrap();
        crate::chat_archive::register(&db, "s", &main).unwrap();
        let session = db.get_session("s").unwrap().unwrap();
        let files = owned_files(&db, &session).unwrap();
        assert!(files.contains(&raw) && files.contains(&map));
        assert!(!files.contains(&export), "用户另存的导出副本不在清理范围");
        assert!(!files.contains(&sibling), "不得按同名/同前缀扫描归档文件");

        // 没有登记行的旧录像，即使目录里有同名归档文件也不自动纳入清理。
        let legacy = db.get_session("legacy").unwrap().unwrap();
        let legacy_files = owned_files(&db, &legacy).unwrap();
        assert!(!legacy_files.contains(&legacy_raw));

        // 其他录像按精确路径仍引用同一文件时，保留该文件但仍清理本场其余归档。
        insert("other", &raw);
        let guarded = owned_files(&db, &session).unwrap();
        assert!(guarded.contains(&map));
        assert!(!guarded.contains(&raw), "其他录像引用的归档文件必须保留");
        remove_owned_files(&guarded).unwrap();
        assert!(raw.exists(), "被其他录像引用的原始归档不能被删");
        assert!(export.exists(), "导出副本必须保留");
        assert!(!map.exists(), "只属于本场的时间依据应随录像清理");
        assert!(!main.exists());
    }

    #[test]
    fn retention_rows_include_chat_archive_sizes() {
        let db = Db::open(Path::new(":memory:")).expect("内存库");
        db.exec_batch_for_test(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('r', 'bilibili', '1', 'fixture', 'host', 'title', 0, 0);
                 INSERT INTO record_session (id, room_id, started_at, status, file_path, file_size)
                 VALUES ('s', 'r', 100, 'finished', '/tmp/live.mp4', 1000);",
            )
            .unwrap();
        db.save_chat_archive(
            "s",
            &crate::db::ArchiveRow {
                raw_path: Some("/tmp/live.chat.raw.jsonl".into()),
                map_path: Some("/tmp/live.chat.map.json".into()),
                raw_size: 300,
                map_size: 50,
                summary: "v1".into(),
            },
        )
        .unwrap();
        let rows = db.retention_rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "s");
        assert_eq!(rows[0].size, 1350, "归档大小应计入保留容量，视频大小不变");
    }
}
