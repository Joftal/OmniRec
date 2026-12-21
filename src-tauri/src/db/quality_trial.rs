//! 295 主动画质恢复：试录预留、接管提交与崩溃启动恢复。
//!
//! 候选在提交前只存在于本表，不进入 `record_session`、历史、后处理或孤儿扫描；
//! 提交时与正式会话、分组、`clip_link` 和接管决定在同一个短事务完成。启动恢复
//! 只按登记路径、预留文件身份和已有进程归属保护处理，未知或被替换的文件不删除。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use omnirec_ipc::RecordSession;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::clip_links::mark_handover_in;
use super::{db_err, now_ts, Db};
use crate::error::AppError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS quality_trial (
    new_session_id TEXT PRIMARY KEY,
    old_session_id TEXT NOT NULL UNIQUE,
    room_id TEXT NOT NULL,
    reserved_path TEXT NOT NULL UNIQUE,
    reserved_identity TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'committed')),
    auto_ass INTEGER,
    chat_start_ms INTEGER,
    overlap_ms INTEGER,
    created_at INTEGER NOT NULL,
    committed_at INTEGER,
    CHECK (new_session_id <> old_session_id),
    CHECK (reserved_path <> ''),
    CHECK (
        (state = 'reserved' AND auto_ass IS NULL AND chat_start_ms IS NULL
            AND overlap_ms IS NULL AND committed_at IS NULL)
        OR
        (state = 'committed' AND auto_ass IN (0, 1)
            AND chat_start_ms IS NOT NULL AND chat_start_ms >= 0
            AND overlap_ms IS NOT NULL AND overlap_ms >= 0
            AND committed_at IS NOT NULL)
    )
);
";

struct TrialRow {
    new_session_id: String,
    old_session_id: String,
    room_id: String,
    reserved_path: String,
    reserved_identity: String,
    state: String,
    chat_start_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryOutcome {
    Handled,
    Preserved,
    Deferred,
}

fn reserved_identity(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "预留路径不是普通文件",
        ));
    }
    platform_identity(path, &meta)
}

#[cfg(unix)]
fn platform_identity(_path: &Path, meta: &fs::Metadata) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    Ok(format!("unix:{}:{}", meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn platform_identity(path: &Path, _meta: &fs::Metadata) -> io::Result<String> {
    let (volume, index, _) = crate::filename::windows_file_identity(path)?;
    Ok(format!("win:{volume}:{index}"))
}

#[cfg(not(any(unix, windows)))]
fn platform_identity(_path: &Path, meta: &fs::Metadata) -> io::Result<String> {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let created = meta
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    Ok(format!("other:{}:{modified:?}:{created:?}", meta.len()))
}

fn stop_trial_candidate(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute() && crate::orphan::stop_marked_writer(path)
}

fn remove_trial_marker(path: &str) {
    let _ = fs::remove_file(Path::new(path).with_extension("ffmpeg.pid"));
}

fn list_quality_trials(db: &Db) -> Result<Vec<TrialRow>, AppError> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT new_session_id, old_session_id, room_id, reserved_path,
                    reserved_identity, state, chat_start_ms
               FROM quality_trial ORDER BY created_at, new_session_id",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(TrialRow {
                new_session_id: row.get(0)?,
                old_session_id: row.get(1)?,
                room_id: row.get(2)?,
                reserved_path: row.get(3)?,
                reserved_identity: row.get(4)?,
                state: row.get(5)?,
                chat_start_ms: row.get(6)?,
            })
        })
        .map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

impl Db {
    /// 建表并可重复执行；打开数据库时调用。
    pub(crate) fn init_quality_trials(&self) -> Result<(), AppError> {
        self.lock().execute_batch(SCHEMA).map_err(db_err)
    }

    /// 交接决定和旧进程完全退出可能相隔数秒。只有旧段确认退出才让下一间开始试录，
    /// 旧段后续转封装和字幕处理不占用这个名额。
    pub(crate) fn quality_writer_pending(&self) -> bool {
        self.lock()
            .query_row(
                "SELECT EXISTS(
                SELECT 1 FROM quality_trial q JOIN record_session s ON s.id=q.old_session_id
                WHERE q.state='committed' AND s.capture_closed_at IS NULL AND s.ended_at IS NULL
            )",
                [],
                |r| r.get(0),
            )
            .unwrap_or(true)
    }

    /// 运行中撤销也必须核对预留文件身份，不能仅凭绝对路径删除同名替换文件。
    pub(crate) fn owns_quality_reservation(&self, new: &str, path: &Path) -> bool {
        let Ok(identity) = reserved_identity(path) else {
            return false;
        };
        self.lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM quality_trial WHERE new_session_id=?1
             AND state='reserved' AND reserved_path=?2 AND reserved_identity=?3)",
                params![new, path.to_string_lossy(), identity],
                |r| r.get(0),
            )
            .unwrap_or(false)
    }

    /// 启动试录前登记候选会话、旧会话与独占预留的空 `source_path`。
    ///
    /// `path` 必须已是普通空文件且同基名的分片、弹幕、进程标记等旁挂路径都未被占用。
    /// 候选进程启动后再由调用方写入 `path.with_extension("ffmpeg.pid")`。
    pub(crate) fn reserve_quality_trial(
        &self,
        old: &str,
        new: &str,
        path: &Path,
    ) -> Result<(), AppError> {
        if old.trim().is_empty() || new.trim().is_empty() || old == new {
            return Err(AppError::User("试录会话标识无效".into()));
        }
        if !path.is_absolute() {
            return Err(AppError::User("试录预留路径必须是绝对路径".into()));
        }
        let meta = fs::symlink_metadata(path).map_err(|err| AppError::from_io(err, path))?;
        if !meta.is_file() || meta.len() != 0 {
            return Err(AppError::User(
                "试录预留路径必须是独占预留的空普通文件".into(),
            ));
        }
        let identity = reserved_identity(path).map_err(|err| AppError::from_io(err, path))?;
        if crate::filename::stem_in_use_except(path, Some(path))
            .map_err(|err| AppError::from_io(err, path))?
        {
            return Err(AppError::User(
                "试录路径的同基名分片、弹幕或临时文件已被占用".into(),
            ));
        }
        let path_text = path.to_string_lossy().into_owned();
        let now = now_ts();
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;

        let old_row: Option<(String, String, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT room_id, status, ended_at, capture_closed_at
                   FROM record_session WHERE id = ?1",
                params![old],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((room_id, status, ended_at, capture_closed_at)) = old_row else {
            return Err(AppError::User("旧会话不存在，无法登记试录".into()));
        };
        if status != "recording" || ended_at.is_some() || capture_closed_at.is_some() {
            return Err(AppError::User("旧会话已不在采集，无法登记试录".into()));
        }
        let removed: Option<Option<i64>> = tx
            .query_row(
                "SELECT removed_at FROM room WHERE id = ?1",
                params![room_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if !matches!(removed, Some(None)) {
            return Err(AppError::User("房间不存在或已移除，无法登记试录".into()));
        }
        let new_exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session WHERE id = ?1)",
                params![new],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if new_exists {
            return Err(AppError::User("候选会话标识已登记为正式录像".into()));
        }
        let occupied: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM quality_trial
                     WHERE old_session_id = ?1 OR old_session_id = ?2
                        OR new_session_id = ?1 OR new_session_id = ?2
                        OR reserved_path = ?3
                )",
                params![old, new, path_text],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if occupied {
            return Err(AppError::User("试录会话或预留路径已被占用".into()));
        }
        let path_owned: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM record_session
                     WHERE file_path = ?1 OR source_path = ?1 OR danmaku_path = ?1
                    UNION ALL
                    SELECT 1 FROM media_file WHERE path = ?1
                    UNION ALL
                    SELECT 1 FROM chat_archive WHERE raw_path = ?1 OR map_path = ?1
                )",
                params![path_text],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if path_owned {
            return Err(AppError::User("试录预留路径已被其他录像登记".into()));
        }
        tx.execute(
            "INSERT INTO quality_trial
                (new_session_id, old_session_id, room_id, reserved_path,
                 reserved_identity, state, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6)",
            params![new, old, room_id, path_text, identity, now],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 短事务提交接管：登记新正式会话、旧组自指与片段号、`quality_upgrade` 标记、
    /// 正式交接关系及可恢复的接管决定。任一复核失败都整体回滚，旧会话保持原样。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_quality_trial(
        &self,
        old: &str,
        new: &RecordSession,
        auto_ass: bool,
        chat_start_ms: i64,
        overlap_ms: i64,
    ) -> Result<(), AppError> {
        if old.trim().is_empty() || new.id.trim().is_empty() || old == new.id {
            return Err(AppError::User("试录会话标识无效".into()));
        }
        if chat_start_ms < 0 {
            return Err(AppError::User("试录弹幕交接边界无效".into()));
        }
        if overlap_ms < 0 {
            return Err(AppError::User("试录重合时长不能为负".into()));
        }
        if new.status != "recording" || new.ended_at.is_some() {
            return Err(AppError::User("候选会话已不在录制中，拒绝提交".into()));
        }
        let now = now_ts();
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;

        type PriorCapture = (String, String, Option<i64>, Option<i64>, Option<String>);
        let old_row: Option<PriorCapture> = tx
            .query_row(
                "SELECT room_id, status, ended_at, capture_closed_at, group_id
                   FROM record_session WHERE id = ?1",
                params![old],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        let Some((room_id, status, ended_at, capture_closed_at, old_group)) = old_row else {
            return Err(AppError::User("旧会话不存在，拒绝提交试录".into()));
        };
        if status != "recording" || ended_at.is_some() || capture_closed_at.is_some() {
            return Err(AppError::User("旧会话已不在采集，拒绝提交试录".into()));
        }
        if new.room_id != room_id {
            return Err(AppError::User("候选会话不属于旧会话房间，拒绝提交".into()));
        }
        let room_removed: Option<Option<i64>> = tx
            .query_row(
                "SELECT removed_at FROM room WHERE id = ?1",
                params![room_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if !matches!(room_removed, Some(None)) {
            return Err(AppError::User("房间已移除，拒绝提交试录".into()));
        }
        let trial: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT state, old_session_id, room_id, reserved_path, reserved_identity
                   FROM quality_trial WHERE new_session_id = ?1",
                params![new.id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        let Some((state, recorded_old, recorded_room, reserved_path, identity)) = trial else {
            return Err(AppError::User("试录预留记录不存在，拒绝提交".into()));
        };
        if state != "reserved"
            || recorded_old != old
            || recorded_room != room_id
            || reserved_path.trim().is_empty()
        {
            return Err(AppError::User("试录预留记录已变化，拒绝提交".into()));
        }
        if new.source_path.as_deref() != Some(reserved_path.as_str())
            || new.file_path.as_deref() != Some(reserved_path.as_str())
        {
            return Err(AppError::User(
                "候选会话路径与试录预留身份不一致，拒绝提交".into(),
            ));
        }
        let current_identity = match reserved_identity(Path::new(&reserved_path)) {
            Ok(current) => current,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(AppError::User("试录预留文件已丢失，拒绝提交".into()));
            }
            Err(err) => return Err(AppError::from_io(err, Path::new(&reserved_path))),
        };
        if current_identity != identity {
            return Err(AppError::User("试录预留文件已被替换，拒绝提交".into()));
        }
        let new_exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session WHERE id = ?1)",
                params![new.id],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if new_exists {
            return Err(AppError::User("候选会话标识已登记为正式录像".into()));
        }

        let group_id = match old_group.as_deref() {
            Some(group) if !group.trim().is_empty() => group.to_owned(),
            Some(_) => return Err(AppError::User("旧会话分组无效，拒绝提交".into())),
            None => {
                let changed = tx
                    .execute(
                        "UPDATE record_session
                            SET group_id = ?2, clip_index = 0
                          WHERE id = ?1 AND group_id IS NULL",
                        params![old, old],
                    )
                    .map_err(db_err)?;
                if changed != 1 {
                    return Err(AppError::User("旧会话分组已变化，拒绝提交".into()));
                }
                old.to_owned()
            }
        };
        let foreign_member: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM record_session
                     WHERE COALESCE(group_id, id) = ?1 AND room_id <> ?2
                )",
                params![group_id, room_id],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if foreign_member {
            return Err(AppError::User("旧会话分组含其他房间片段，拒绝提交".into()));
        }
        let next_index: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(clip_index), -1) + 1
                   FROM record_session
                  WHERE COALESCE(group_id, id) = ?1",
                params![group_id],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        let clip_index = next_index.max(1);
        let quality_history =
            serde_json::to_string(&new.quality_history).unwrap_or_else(|_| "[]".into());
        tx.execute(
            "INSERT INTO record_session (
                    id, room_id, started_at, ended_at, status, reason, file_path,
                    file_size, duration_ms, quality, line, error,
                    danmaku_path, danmaku_count, group_id, clip_index, split_reason,
                    source_path, post_mode, post_state, source_deleted, post_error,
                    burn_path, burn_state, burn_error, quality_history, auto_ass
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                          ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
            params![
                new.id,
                new.room_id,
                new.started_at,
                new.ended_at,
                new.status,
                new.reason,
                new.file_path,
                new.file_size,
                new.duration_ms,
                new.quality,
                new.line,
                new.error,
                new.danmaku_path,
                new.danmaku_count,
                group_id,
                clip_index,
                "quality_upgrade",
                new.source_path,
                new.post_mode,
                new.post_state,
                new.source_deleted as i64,
                new.post_error,
                new.burn_path,
                new.burn_state,
                new.burn_error,
                quality_history,
                auto_ass as i64,
            ],
        )
        .map_err(db_err)?;
        super::sync_media_files_on(
            &tx,
            &new.id,
            new.file_path.as_deref(),
            new.source_path.as_deref(),
            new.source_deleted,
        )
        .map_err(db_err)?;
        super::refresh_room_last_session(&tx, &new.room_id).map_err(db_err)?;
        mark_handover_in(&tx, old, &new.id)?;
        let changed = tx
            .execute(
                "UPDATE quality_trial
                    SET state = 'committed', auto_ass = ?2, chat_start_ms = ?3,
                        overlap_ms = ?4, committed_at = ?5
                  WHERE new_session_id = ?1 AND old_session_id = ?6 AND state = 'reserved'",
                params![new.id, auto_ass as i64, chat_start_ms, overlap_ms, now, old],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(AppError::User("试录预留记录已变化，拒绝提交".into()));
        }
        tx.commit().map_err(db_err)
    }

    /// 提交后交接完成或撤回后的幂等清理；只删除临时行，不改正式会话或交接关系。
    pub(crate) fn finish_quality_trial(&self, new: &str) -> Result<(), AppError> {
        if new.trim().is_empty() {
            return Err(AppError::User("试录会话标识无效".into()));
        }
        self.lock()
            .execute(
                "DELETE FROM quality_trial WHERE new_session_id = ?1",
                params![new],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// 启动恢复入口（无既有孤儿延后集合时使用）。
    #[cfg(test)]
    pub(crate) fn recover_quality_trials(&self) -> Result<HashSet<String>, AppError> {
        self.recover_quality_trials_after_reap(&HashSet::new())
    }

    /// 在常规孤儿进程检查之后恢复试录登记。
    ///
    /// `deferred` 是常规恢复已确认不能安全处理的会话；命中的分组继续延后到下次启动，
    /// 不触碰其原片与弹幕。返回新增的延后会话/分组 ID。
    pub(crate) fn recover_quality_trials_after_reap(
        &self,
        deferred: &HashSet<String>,
    ) -> Result<HashSet<String>, AppError> {
        let rows = list_quality_trials(self)?;
        let mut additional = HashSet::new();
        for row in rows {
            let related = self.quality_trial_related_ids(&row)?;
            if !stop_trial_candidate(&row.reserved_path) {
                tracing::warn!(
                    room_id = %row.room_id,
                    new_session = %row.new_session_id,
                    old_session = %row.old_session_id,
                    "试录候选进程归属未确认，延后旧录像恢复"
                );
                additional.extend(related);
                continue;
            }
            if related.iter().any(|id| deferred.contains(id)) {
                additional.extend(related);
                continue;
            }
            match self.recover_one_quality_trial(&row) {
                Ok(RecoveryOutcome::Handled) => remove_trial_marker(&row.reserved_path),
                Ok(RecoveryOutcome::Preserved) => {}
                Ok(RecoveryOutcome::Deferred) => additional.extend(related),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        new_session = %row.new_session_id,
                        old_session = %row.old_session_id,
                        "试录崩溃恢复失败，延后旧录像"
                    );
                    additional.extend(related);
                }
            }
        }
        Ok(additional)
    }

    fn quality_trial_related_ids(&self, row: &TrialRow) -> Result<HashSet<String>, AppError> {
        let conn = self.lock();
        let mut out = HashSet::new();
        for probe in [row.old_session_id.as_str(), row.new_session_id.as_str()] {
            let group: Option<String> = conn
                .query_row(
                    "SELECT COALESCE(group_id, id) FROM record_session WHERE id = ?1",
                    params![probe],
                    |line| line.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let key = group.unwrap_or_else(|| probe.to_string());
            out.insert(probe.to_string());
            out.insert(key.clone());
            let mut stmt = conn
                .prepare("SELECT id FROM record_session WHERE id = ?1 OR group_id = ?1")
                .map_err(db_err)?;
            let ids = stmt
                .query_map(params![key], |line| line.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            out.extend(ids);
        }
        Ok(out)
    }

    fn recover_one_quality_trial(&self, row: &TrialRow) -> Result<RecoveryOutcome, AppError> {
        let old = self.get_session(&row.old_session_id)?;
        if row.state == "committed" {
            if let Some(new_session) = self.get_session(&row.new_session_id)? {
                let Some(old_session) = old.as_ref() else {
                    tracing::warn!(
                        new_session = %row.new_session_id,
                        old_session = %row.old_session_id,
                        "试录已提交但旧会话不存在，保留候选文件与正式关系"
                    );
                    self.finish_quality_trial(&row.new_session_id)?;
                    return Ok(RecoveryOutcome::Handled);
                };
                let boundary = row
                    .chat_start_ms
                    .ok_or_else(|| AppError::Internal("试录接管决定缺少弹幕接收边界".into()))?;
                let old_chat = old_session_chat_path(old_session);
                let new_chat = new_session
                    .danmaku_path
                    .as_deref()
                    .and_then(|path| (!path.trim().is_empty()).then(|| PathBuf::from(path)))
                    .or_else(|| {
                        let fallback = Path::new(&row.reserved_path).with_extension("jsonl");
                        fs::symlink_metadata(&fallback).is_ok().then_some(fallback)
                    });
                if let (Some(old_path), Some(new_path)) = (old_chat, new_chat) {
                    match reconcile_chat(
                        &old_path,
                        &new_path,
                        ChatMode::Committed {
                            boundary_ms: boundary,
                        },
                    ) {
                        Ok(outcome) => {
                            if outcome.protected {
                                tracing::warn!(
                                    old = %old_path.display(),
                                    new = %new_path.display(),
                                    "试录弹幕现场无法安全核对，保留原件待处理"
                                );
                                return Ok(RecoveryOutcome::Preserved);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                old = %old_path.display(),
                                new = %new_path.display(),
                                "试录弹幕恢复失败，保留原件与登记"
                            );
                            return Ok(RecoveryOutcome::Deferred);
                        }
                    }
                }
                self.finish_quality_trial(&row.new_session_id)?;
                return Ok(RecoveryOutcome::Handled);
            }
        }
        self.recover_uncommitted_trial(row, old.as_ref())
    }

    fn recover_uncommitted_trial(
        &self,
        row: &TrialRow,
        old: Option<&RecordSession>,
    ) -> Result<RecoveryOutcome, AppError> {
        let reserved = Path::new(&row.reserved_path);
        let identity_matches = match reserved_identity(reserved) {
            Ok(identity) => identity == row.reserved_identity,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(AppError::from_io(err, reserved)),
        };
        if !identity_matches {
            tracing::warn!(
                path = %reserved.display(),
                new_session = %row.new_session_id,
                "试录预留文件已被替换或缺失，保留全部现场待核对"
            );
            return Ok(RecoveryOutcome::Preserved);
        }
        let Some(old_session) = old else {
            tracing::warn!(
                new_session = %row.new_session_id,
                old_session = %row.old_session_id,
                "试录未提交但旧会话不存在，保留候选现场待核对"
            );
            return Ok(RecoveryOutcome::Preserved);
        };
        let candidate_chat = reserved.with_extension("jsonl");
        let old_chat = old_session_chat_path(old_session);
        let old_chat_registered = old_session
            .danmaku_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty());
        if let Some(old_path) = old_chat.as_deref() {
            match reconcile_chat(
                old_path,
                &candidate_chat,
                ChatMode::Withdraw {
                    old_start_ms: old_session.started_at.saturating_mul(1000),
                },
            ) {
                Ok(outcome) => {
                    if outcome.protected || outcome.preserve_candidate {
                        tracing::warn!(
                            old = %old_path.display(),
                            candidate = %candidate_chat.display(),
                            "撤回试录弹幕无法确认归属，保留候选文件待核对"
                        );
                        return Ok(RecoveryOutcome::Preserved);
                    }
                    if !old_chat_registered && fs::symlink_metadata(old_path).is_ok() {
                        self.set_session_danmaku_path_if_missing(&row.old_session_id, old_path)?;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        old = %old_path.display(),
                        candidate = %candidate_chat.display(),
                        "撤回试录弹幕恢复失败，保留原件与登记"
                    );
                    return Ok(RecoveryOutcome::Deferred);
                }
            }
        } else if fs::symlink_metadata(&candidate_chat).is_ok() {
            tracing::warn!(
                candidate = %candidate_chat.display(),
                "旧会话没有可归属弹幕路径，保留候选现场"
            );
            return Ok(RecoveryOutcome::Preserved);
        }
        match cleanup_candidate_media(reserved) {
            Ok(()) => {
                self.finish_quality_trial(&row.new_session_id)?;
                Ok(RecoveryOutcome::Handled)
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    path = %reserved.display(),
                    "清理未提交试录文件失败，保留登记待重试"
                );
                Ok(RecoveryOutcome::Deferred)
            }
        }
    }

    fn set_session_danmaku_path_if_missing(&self, id: &str, path: &Path) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE record_session SET danmaku_path = ?2
                  WHERE id = ?1 AND (danmaku_path IS NULL OR TRIM(danmaku_path) = '')",
                params![id, path.to_string_lossy().into_owned()],
            )
            .map_err(db_err)?;
        Ok(())
    }
}

fn old_session_chat_path(session: &RecordSession) -> Option<PathBuf> {
    if let Some(path) = session
        .danmaku_path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    {
        return Some(PathBuf::from(path));
    }
    let source = session
        .file_path
        .as_deref()
        .or(session.source_path.as_deref())
        .filter(|path| !path.trim().is_empty())?;
    Some(Path::new(source).with_extension("jsonl"))
}

fn cleanup_candidate_media(reserved: &Path) -> io::Result<()> {
    let parts = crate::segment::try_collect_parts(reserved)?;
    match fs::remove_file(reserved) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    for part in parts {
        match fs::symlink_metadata(&part) {
            Ok(meta) if meta.is_file() => match fs::remove_file(&part) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            },
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let profile = crate::postprocess::danmaku_profile_path(&reserved.with_extension("jsonl"));
    match fs::symlink_metadata(&profile) {
        Ok(meta) if meta.is_file() => match fs::remove_file(&profile) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        },
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ChatMode {
    Committed { boundary_ms: i64 },
    Withdraw { old_start_ms: i64 },
}

#[derive(Default)]
struct ReconcileOutcome {
    /// 原文件不是普通文件、无法读取或无法安全判断，保留现场。
    protected: bool,
    /// 候选弹幕无法安全归属，不能动其文件或媒体。
    preserve_candidate: bool,
}

struct ChatLine {
    raw: String,
    event: Option<ChatEvent>,
}

struct ChatEvent {
    rid: String,
    rx: i64,
    t: i64,
    canonical: String,
}

enum ChatRead {
    Missing,
    Protected,
    Lines(Vec<ChatLine>),
}

fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), canonical_value(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

/// 同一接收事件的正文与分发字段（不含各写入器自己的相对 `t` 或派生回放字段）。
fn canonical_content(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    let mut keys: Vec<&String> = map
        .keys()
        .filter(|key| !matches!(key.as_str(), "t" | "origin" | "play" | "reason"))
        .collect();
    keys.sort();
    let mut out = serde_json::Map::new();
    for key in keys {
        out.insert(key.clone(), canonical_value(&map[key]));
    }
    serde_json::to_string(&Value::Object(out)).ok()
}

fn parse_chat_line(raw: &str) -> Option<ChatEvent> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let map = value.as_object()?;
    let rid = map.get("rid")?.as_str()?.trim();
    if rid.is_empty() {
        return None;
    }
    let rx = map.get("rx")?.as_i64()?;
    let t = map.get("t")?.as_i64()?;
    let canonical = canonical_content(&value)?;
    Some(ChatEvent {
        rid: rid.to_string(),
        rx,
        t,
        canonical,
    })
}

fn read_chat_file(path: &Path) -> io::Result<ChatRead> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ChatRead::Missing),
        Err(err) => return Err(err),
    };
    if !meta.is_file() {
        return Ok(ChatRead::Protected);
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ChatRead::Missing),
        Err(err) => return Err(err),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(ChatRead::Protected);
    };
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|raw| ChatLine {
            raw: raw.to_string(),
            event: parse_chat_line(raw),
        })
        .collect();
    Ok(ChatRead::Lines(lines))
}

fn write_chat_atomic(path: &Path, lines: &[String]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    for line in lines {
        temp.write_all(line.as_bytes())?;
        temp.write_all(b"\n")?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn remove_chat_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn reconcile_chat(
    old_path: &Path,
    new_path: &Path,
    mode: ChatMode,
) -> io::Result<ReconcileOutcome> {
    let mut outcome = ReconcileOutcome::default();
    if old_path == new_path {
        outcome.protected = true;
        outcome.preserve_candidate = matches!(mode, ChatMode::Withdraw { .. });
        return Ok(outcome);
    }
    let old_read = read_chat_file(old_path)?;
    let new_read = read_chat_file(new_path)?;
    if matches!(old_read, ChatRead::Protected) || matches!(new_read, ChatRead::Protected) {
        outcome.protected = true;
        outcome.preserve_candidate =
            matches!(mode, ChatMode::Withdraw { .. }) || matches!(old_read, ChatRead::Protected);
        return Ok(outcome);
    }
    let old_exists = matches!(old_read, ChatRead::Lines(_));
    let new_exists = matches!(new_read, ChatRead::Lines(_));
    if !new_exists {
        return Ok(outcome);
    }
    if matches!(mode, ChatMode::Committed { .. }) && !old_exists {
        return Ok(outcome);
    }
    let (old_lines, new_lines) = match (old_read, new_read) {
        (ChatRead::Lines(old), ChatRead::Lines(new)) => (old, new),
        (ChatRead::Missing, ChatRead::Lines(new)) => (Vec::new(), new),
        _ => return Ok(outcome),
    };
    if new_lines.is_empty() {
        if matches!(mode, ChatMode::Withdraw { .. }) {
            remove_chat_file(new_path)?;
        }
        return Ok(outcome);
    }

    let mut contents: HashMap<(String, i64), String> = HashMap::new();
    let mut conflicts: HashSet<(String, i64)> = HashSet::new();
    for line in old_lines.iter().chain(new_lines.iter()) {
        let Some(event) = line.event.as_ref() else {
            continue;
        };
        let id = (event.rid.clone(), event.rx);
        match contents.get(&id) {
            Some(existing) if existing != &event.canonical => {
                conflicts.insert(id);
            }
            Some(_) => {}
            None => {
                contents.insert(id, event.canonical.clone());
            }
        }
    }

    let collapse = |lines: &[ChatLine]| -> Vec<bool> {
        let mut seen: HashSet<(String, i64, String)> = HashSet::new();
        lines
            .iter()
            .map(|line| match line.event.as_ref() {
                None => true,
                Some(event) => {
                    let id = (event.rid.clone(), event.rx);
                    conflicts.contains(&id)
                        || seen.insert((event.rid.clone(), event.rx, event.canonical.clone()))
                }
            })
            .collect()
    };
    let mut old_keep = collapse(&old_lines);
    let mut new_keep = collapse(&new_lines);

    let collect_ids = |lines: &[ChatLine], keep: &[bool]| {
        let mut map: HashMap<(String, i64), String> = HashMap::new();
        for (index, line) in lines.iter().enumerate() {
            if !keep.get(index).copied().unwrap_or(false) {
                continue;
            }
            if let Some(event) = line.event.as_ref() {
                map.entry((event.rid.clone(), event.rx))
                    .or_insert_with(|| event.canonical.clone());
            }
        }
        map
    };
    let old_ids = collect_ids(&old_lines, &old_keep);
    let new_ids = collect_ids(&new_lines, &new_keep);

    let mut transferred = Vec::new();
    match mode {
        ChatMode::Committed { boundary_ms } => {
            for (index, line) in old_lines.iter().enumerate() {
                if !old_keep.get(index).copied().unwrap_or(false) {
                    continue;
                }
                let Some(event) = line.event.as_ref() else {
                    continue;
                };
                let id = (event.rid.clone(), event.rx);
                if conflicts.contains(&id) || event.rx < boundary_ms {
                    continue;
                }
                if new_ids
                    .get(&id)
                    .is_some_and(|canonical| canonical == &event.canonical)
                {
                    old_keep[index] = false;
                }
            }
            for (index, line) in new_lines.iter().enumerate() {
                if !new_keep.get(index).copied().unwrap_or(false) {
                    continue;
                }
                let Some(event) = line.event.as_ref() else {
                    continue;
                };
                let id = (event.rid.clone(), event.rx);
                if conflicts.contains(&id) || event.rx >= boundary_ms {
                    continue;
                }
                if old_ids
                    .get(&id)
                    .is_some_and(|canonical| canonical == &event.canonical)
                {
                    new_keep[index] = false;
                }
            }
        }
        ChatMode::Withdraw { .. } => {
            for (index, line) in new_lines.iter().enumerate() {
                if !new_keep.get(index).copied().unwrap_or(false) {
                    continue;
                }
                let Some(event) = line.event.as_ref() else {
                    continue;
                };
                let id = (event.rid.clone(), event.rx);
                if conflicts.contains(&id) {
                    continue;
                }
                if old_ids
                    .get(&id)
                    .is_some_and(|canonical| canonical == &event.canonical)
                {
                    new_keep[index] = false;
                } else {
                    new_keep[index] = false;
                    transferred.push(index);
                }
            }
        }
    }

    let mut old_raws: Vec<String> = Vec::new();
    let mut old_changed = false;
    for (index, line) in old_lines.iter().enumerate() {
        if old_keep.get(index).copied().unwrap_or(true) {
            old_raws.push(line.raw.clone());
        } else {
            old_changed = true;
        }
    }
    if let ChatMode::Withdraw { old_start_ms } = mode {
        if !transferred.is_empty() {
            let destination_start = old_lines
                .iter()
                .find_map(|line| {
                    line.event
                        .as_ref()
                        .map(|event| event.rx.saturating_sub(event.t))
                })
                .unwrap_or(old_start_ms);
            for index in transferred {
                let line = &new_lines[index];
                let event = line.event.as_ref().expect("转移的弹幕事件有效");
                let mut value: Value = serde_json::from_str(&line.raw).map_err(io::Error::other)?;
                if let Some(map) = value.as_object_mut() {
                    let t = event.rx.saturating_sub(destination_start).max(0);
                    map.insert("t".to_string(), Value::from(t));
                }
                old_raws.push(serde_json::to_string(&value).map_err(io::Error::other)?);
                old_changed = true;
            }
        }
    }

    let mut new_raws = Vec::new();
    let mut new_changed = false;
    for (index, line) in new_lines.iter().enumerate() {
        if new_keep.get(index).copied().unwrap_or(true) {
            new_raws.push(line.raw.clone());
        } else {
            new_changed = true;
        }
    }

    if old_changed || (!old_exists && !old_raws.is_empty()) {
        if old_raws.is_empty() {
            remove_chat_file(old_path)?;
        } else {
            write_chat_atomic(old_path, &old_raws)?;
        }
    }
    if new_changed {
        if new_raws.is_empty() {
            remove_chat_file(new_path)?;
        } else {
            write_chat_atomic(new_path, &new_raws)?;
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn memory_db() -> Db {
        let db = Db::open(Path::new(":memory:")).expect("内存数据库");
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);",
        )
        .unwrap();
        db
    }

    fn reserve_empty(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => path,
            Err(_) => {
                let _ = fs::remove_file(&path);
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .unwrap();
                path
            }
        }
    }

    fn seed_old(
        db: &Db,
        id: &str,
        room: &str,
        file: &Path,
        chat: Option<&Path>,
        group: Option<&str>,
        clip_index: i64,
    ) {
        db.lock()
            .execute(
                "INSERT INTO record_session
                    (id, room_id, started_at, status, file_path, file_size, duration_ms,
                     source_path, post_mode, post_state, group_id, clip_index,
                     split_reason, danmaku_path, danmaku_count)
                 VALUES (?1, ?2, 1000, 'recording', ?3, 0, 0, ?3, 'source', 'recording',
                         ?4, ?5, NULL, ?6, 0)",
                params![
                    id,
                    room,
                    file.to_string_lossy().into_owned(),
                    group,
                    clip_index,
                    chat.map(|path| path.to_string_lossy().into_owned()),
                ],
            )
            .unwrap();
    }

    fn session(id: &str, room: &str, path: &Path, started_at: i64) -> RecordSession {
        RecordSession {
            id: id.into(),
            room_id: room.into(),
            started_at,
            ended_at: None,
            status: "recording".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: None,
            file_path: Some(path.to_string_lossy().into_owned()),
            file_size: 0,
            duration_ms: 0,
            quality: Some("原画".into()),
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: Some("线路B".into()),
            error: None,
            danmaku_path: Some(path.with_extension("jsonl").to_string_lossy().into_owned()),
            danmaku_count: 0,
            source_path: Some(path.to_string_lossy().into_owned()),
            post_mode: "source".into(),
            post_state: "recording".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        }
    }

    type TrialState = (String, Option<i64>, Option<i64>, Option<i64>);
    fn trial_state(db: &Db, new: &str) -> Option<TrialState> {
        db.lock()
            .query_row(
                "SELECT state, auto_ass, chat_start_ms, overlap_ms
                   FROM quality_trial WHERE new_session_id = ?1",
                params![new],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .unwrap()
    }

    fn write_lines(path: &Path, rows: &[Value]) {
        let mut body = String::new();
        for row in rows {
            body.push_str(&serde_json::to_string(row).unwrap());
            body.push('\n');
        }
        fs::write(path, body).unwrap();
    }

    fn read_rows(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn chat_row(rid: &str, rx: i64, t: i64, content: &str) -> Value {
        serde_json::json!({
            "t": t, "rid": rid, "rx": rx, "k": "chat", "c": content, "col": 16777215
        })
    }

    fn ids(rows: &[Value]) -> Vec<String> {
        rows.iter()
            .filter_map(|row| row.get("rid").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    fn expected(rids: &[&str]) -> Vec<String> {
        rids.iter().map(|rid| (*rid).to_string()).collect()
    }

    #[test]
    fn reserve_commit_short_transaction_and_idempotent_finish() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old.mp4");
        let reserved = reserve_empty(dir.path(), "new.mp4");
        seed_old(&db, "old", "rm", &old_file, None, None, 0);
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        assert!(db.owns_quality_reservation("new", &reserved));
        assert!(!db.quality_writer_pending());
        assert_eq!(
            trial_state(&db, "new"),
            Some(("reserved".into(), None, None, None))
        );
        let new = session("new", "rm", &reserved, 2000);

        // 房间归属不符、路径不符或边界无效时整个提交回滚，旧组保持原状。
        let mut wrong_room = new.clone();
        wrong_room.room_id = "other".into();
        assert!(db
            .commit_quality_trial("old", &wrong_room, true, 5000, 100)
            .is_err());
        let mut wrong_path = new.clone();
        wrong_path.source_path = Some(dir.path().join("elsewhere.mp4").to_string_lossy().into());
        assert!(db
            .commit_quality_trial("old", &wrong_path, true, 5000, 100)
            .is_err());
        assert!(db
            .commit_quality_trial("old", &new, true, 5000, -1)
            .is_err());
        let old_group: Option<String> = db
            .lock()
            .query_row(
                "SELECT group_id FROM record_session WHERE id='old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(old_group.is_none());
        assert!(!db
            .lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session WHERE id='new')",
                [],
                |r| { r.get::<_, bool>(0) }
            )
            .unwrap());
        assert_eq!(
            trial_state(&db, "new"),
            Some(("reserved".into(), None, None, None))
        );

        db.commit_quality_trial("old", &new, true, 5000, 321)
            .unwrap();
        let old = db.get_session("old").unwrap().unwrap();
        assert_eq!(old.group_id.as_deref(), Some("old"));
        assert_eq!(old.clip_index, 0);
        let committed = db.get_session("new").unwrap().unwrap();
        assert_eq!(committed.room_id, "rm");
        assert_eq!(committed.group_id.as_deref(), Some("old"));
        assert_eq!(committed.clip_index, 1);
        assert_eq!(committed.quality.as_deref(), Some("原画"));
        assert_eq!(committed.line.as_deref(), Some("线路B"));
        assert_eq!(committed.quality_history.len(), 0);
        assert!(db.session_auto_ass("new").unwrap());
        assert_eq!(
            db.lock()
                .query_row(
                    "SELECT split_reason FROM record_session WHERE id='new'",
                    [],
                    |r| r.get::<_, Option<String>>(0)
                )
                .unwrap()
                .as_deref(),
            Some("quality_upgrade")
        );
        assert_eq!(
            db.lock()
                .query_row(
                    "SELECT new_root, group_id FROM clip_link WHERE old_root='old'",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                )
                .unwrap(),
            ("new".to_string(), "old".to_string())
        );
        assert!(db
            .lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM clip_check WHERE group_id='old' AND pending=1)",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap());
        assert_eq!(
            trial_state(&db, "new"),
            Some(("committed".into(), Some(1), Some(5000), Some(321)))
        );
        let last: Option<String> = db
            .lock()
            .query_row("SELECT last_session_id FROM room WHERE id='rm'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(last.as_deref(), Some("new"));

        db.finish_quality_trial("new").unwrap();
        db.finish_quality_trial("new").unwrap();
        assert!(trial_state(&db, "new").is_none());
        assert!(db.get_session("new").unwrap().is_some());
        assert!(db
            .commit_quality_trial("old", &new, true, 5000, 321)
            .is_err());
    }

    #[test]
    fn reserve_rejects_occupied_or_unverified_paths_and_stale_commits_reject() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old.mp4");
        seed_old(&db, "old", "rm", &old_file, None, None, 0);

        let non_empty = dir.path().join("nonempty.mp4");
        fs::write(&non_empty, b"x").unwrap();
        assert!(db.reserve_quality_trial("old", "new", &non_empty).is_err());
        assert!(db
            .reserve_quality_trial("old", "new", Path::new("relative.mp4"))
            .is_err());
        let missing = dir.path().join("missing.mp4");
        assert!(db.reserve_quality_trial("old", "new", &missing).is_err());

        let reserved = reserve_empty(dir.path(), "new.mp4");
        // 同基名已有残留旁挂文件时不能登记为独占预留。
        fs::write(reserved.with_extension("jsonl"), b"").unwrap();
        assert!(db.reserve_quality_trial("old", "new", &reserved).is_err());
        fs::remove_file(reserved.with_extension("jsonl")).unwrap();
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        assert!(db.reserve_quality_trial("old", "new", &reserved).is_err());
        let other = reserve_empty(dir.path(), "other.mp4");
        assert!(db.reserve_quality_trial("old", "other", &other).is_err());
        assert!(db.reserve_quality_trial("old", "other", &reserved).is_err());

        // 预留文件被替换（不同文件身份）时提交拒绝且整体回滚。
        fs::rename(&reserved, dir.path().join("moved-reserved.mp4")).unwrap();
        fs::write(&reserved, b"").unwrap();
        let new = session("new", "rm", &reserved, 2000);
        assert!(db.commit_quality_trial("old", &new, false, 0, 0).is_err());
        assert!(db.get_session("new").unwrap().is_none());
        assert_eq!(
            trial_state(&db, "new"),
            Some(("reserved".into(), None, None, None))
        );

        // 旧会话停止采集或房间移除后也不得提交。
        let db2 = memory_db();
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = reserve_empty(dir2.path(), "new.mp4");
        seed_old(
            &db2,
            "old",
            "rm",
            &dir2.path().join("old.mp4"),
            None,
            None,
            0,
        );
        db2.reserve_quality_trial("old", "new", &path2).unwrap();
        db2.exec_batch_for_test(
            "UPDATE record_session SET capture_closed_at = 1200 WHERE id='old';",
        )
        .unwrap();
        let new2 = session("new", "rm", &path2, 2000);
        assert!(db2.commit_quality_trial("old", &new2, false, 0, 0).is_err());
        db2.exec_batch_for_test(
            "UPDATE record_session SET capture_closed_at = NULL, status = 'recording';
             UPDATE room SET removed_at = 1500;",
        )
        .unwrap();
        assert!(db2.commit_quality_trial("old", &new2, false, 0, 0).is_err());
        db2.exec_batch_for_test("UPDATE room SET removed_at = NULL WHERE id='rm';")
            .unwrap();
        assert!(db2.commit_quality_trial("old", &new2, true, 0, 0).is_ok());
        db2.finish_quality_trial("new").unwrap();
    }

    #[test]
    fn commit_into_existing_group_uses_next_clip_index_and_checks_members() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        seed_old(
            &db,
            "root",
            "rm",
            &dir.path().join("root.mp4"),
            None,
            Some("root"),
            0,
        );
        seed_old(
            &db,
            "old",
            "rm",
            &dir.path().join("old.mp4"),
            None,
            Some("root"),
            1,
        );
        let reserved = reserve_empty(dir.path(), "new.mp4");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        let new = session("new", "rm", &reserved, 3000);
        db.commit_quality_trial("old", &new, false, 10, 5).unwrap();
        let row = db.get_session("new").unwrap().unwrap();
        assert_eq!(row.group_id.as_deref(), Some("root"));
        assert_eq!(row.clip_index, 2);

        // 其他房间成员混入同组时拒绝提交。
        let db2 = memory_db();
        db2.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm2', 'douyu', '2', 'https://www.douyu.com/2', '乙', '房间乙', 0, 0);",
        )
        .unwrap();
        seed_old(
            &db2,
            "old",
            "rm",
            &dir.path().join("old2.mp4"),
            None,
            Some("mixed"),
            0,
        );
        seed_old(
            &db2,
            "foreign",
            "rm2",
            &dir.path().join("foreign.mp4"),
            None,
            Some("mixed"),
            1,
        );
        let reserved2 = reserve_empty(dir.path(), "new2.mp4");
        db2.reserve_quality_trial("old", "new", &reserved2).unwrap();
        let new2 = session("new", "rm", &reserved2, 4000);
        assert!(db2.commit_quality_trial("old", &new2, false, 0, 0).is_err());
        assert!(db2.get_session("new").unwrap().is_none());
    }

    fn marker_for(path: &Path) {
        // 超出各平台实际 PID 范围的合法正整数：模拟已退出进程的遗留标记，
        // 归属保护应确认为安全退出而不是误杀其他进程。
        fs::write(path.with_extension("ffmpeg.pid"), "2000000000").unwrap();
    }

    #[test]
    fn uncommitted_recovery_salvages_unique_chat_and_cleans_verified_trial() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old.mp4");
        let old_chat = dir.path().join("old.jsonl");
        seed_old(&db, "old", "rm", &old_file, Some(&old_chat), None, 0);
        let old_rows = vec![
            chat_row("recv:1", 1100, 100, "旧独有"),
            chat_row("recv:2", 1200, 200, "同文"),
        ];
        write_lines(&old_chat, &old_rows);

        let reserved = reserve_empty(dir.path(), "new.mp4");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        marker_for(&reserved);
        let part = PathBuf::from(crate::segment::part_name(&reserved, 0));
        fs::write(&part, b"trial-media").unwrap();
        let candidate_chat = reserved.with_extension("jsonl");
        let candidate_rows = vec![
            chat_row("recv:2", 1200, 15, "同文"),
            chat_row("recv:3", 1400, 315, "候选独有"),
            chat_row("recv:4", 1500, 415, "同文"),
            chat_row("recv:3", 1400, 415, "候选独有"),
        ];
        write_lines(&candidate_chat, &candidate_rows);
        let candidate_profile = crate::postprocess::danmaku_profile_path(&candidate_chat);
        fs::write(&candidate_profile, b"{}").unwrap();

        let deferred = db.recover_quality_trials().unwrap();
        assert!(deferred.is_empty());
        assert!(trial_state(&db, "new").is_none());
        assert!(!reserved.exists());
        assert!(!part.exists());
        assert!(!reserved.with_extension("ffmpeg.pid").exists());
        assert!(!candidate_chat.exists());
        assert!(!candidate_profile.exists());
        let rows = read_rows(&old_chat);
        let got = ids(&rows);
        assert_eq!(
            got,
            expected(&["recv:1", "recv:2", "recv:3", "recv:4"]),
            "共享只留原片一份，候选独有补回，同文不同接收标识保留"
        );
        let by_id = |rid: &str| {
            rows.iter()
                .find(|row| row["rid"] == rid)
                .cloned()
                .expect("事件存在")
        };
        assert_eq!(by_id("recv:2")["rx"].as_i64(), Some(1200));
        assert_eq!(by_id("recv:3")["rx"].as_i64(), Some(1400));
        assert_eq!(
            by_id("recv:3")["t"].as_i64(),
            Some(400),
            "候选独有事件按原片写入器时间基准校正 t"
        );
        assert_eq!(by_id("recv:4")["c"], "同文");
        assert_eq!(by_id("recv:2")["c"], "同文");
        assert_eq!(read_rows(&old_chat).len(), 4);
        // 二次恢复保持幂等。
        assert!(db.recover_quality_trials().unwrap().is_empty());
        assert_eq!(read_rows(&old_chat).len(), 4);
    }

    #[test]
    fn withdraw_recovery_preserves_conflicting_and_malformed_candidate_lines() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_chat = dir.path().join("old.jsonl");
        let old_file = dir.path().join("old.mp4");
        seed_old(&db, "old", "rm", &old_file, Some(&old_chat), None, 0);
        write_lines(&old_chat, &[chat_row("recv:c", 1000, 100, "原内容")]);
        let reserved = reserve_empty(dir.path(), "new.mp4");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        marker_for(&reserved);
        let candidate_chat = reserved.with_extension("jsonl");
        let body = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&chat_row("recv:c", 1000, 50, "冲突内容")).unwrap(),
            serde_json::to_string(&chat_row("recv:u", 1300, 350, "独有")).unwrap(),
            "{not-json"
        );
        fs::write(&candidate_chat, body).unwrap();

        let deferred = db.recover_quality_trials().unwrap();
        assert!(deferred.is_empty());
        assert!(trial_state(&db, "new").is_none());
        assert!(!reserved.exists());
        let old_rows = read_rows(&old_chat);
        assert_eq!(ids(&old_rows), expected(&["recv:c", "recv:u"]));
        assert_eq!(old_rows[0]["c"], "原内容");
        assert_eq!(old_rows[1]["c"], "独有");
        let remaining = fs::read_to_string(&candidate_chat).unwrap();
        assert!(remaining.contains("冲突内容"), "{remaining}");
        assert!(remaining.contains("{not-json"), "{remaining}");
        assert!(!remaining.contains("独有"), "{remaining}");
        assert!(
            !reserved.with_extension("ffmpeg.pid").exists(),
            "已核实并停止候选后移除进程标记"
        );
    }

    #[test]
    fn recovery_defers_unclear_process_and_preserves_replaced_reservation() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_chat = dir.path().join("old.jsonl");
        let old_file = dir.path().join("old.mp4");
        seed_old(&db, "old", "rm", &old_file, Some(&old_chat), None, 0);
        write_lines(&old_chat, &[chat_row("recv:1", 1000, 100, "原")]);
        let reserved = reserve_empty(dir.path(), "new.mp4");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        let candidate_chat = reserved.with_extension("jsonl");
        write_lines(&candidate_chat, &[chat_row("recv:2", 1200, 200, "候")]);
        let part = PathBuf::from(crate::segment::part_name(&reserved, 0));
        fs::write(&part, b"trial").unwrap();
        let marker = reserved.with_extension("ffmpeg.pid");
        fs::write(&marker, b"not-a-pid").unwrap();

        let deferred = db.recover_quality_trials().unwrap();
        assert!(deferred.contains("old"));
        assert_eq!(
            trial_state(&db, "new"),
            Some(("reserved".into(), None, None, None))
        );
        assert!(marker.exists(), "归属不明时不能清掉进程标记");
        assert!(reserved.exists());
        assert!(part.exists());
        assert_eq!(ids(&read_rows(&old_chat)), expected(&["recv:1"]));
        assert_eq!(ids(&read_rows(&candidate_chat)), expected(&["recv:2"]));

        // 预留文件被替换后即使进程可确认停止也不删除现场。
        fs::remove_file(&marker).unwrap();
        marker_for(&reserved);
        fs::rename(&reserved, dir.path().join("moved-reserved.mp4")).unwrap();
        fs::write(&reserved, b"replacement").unwrap();
        let deferred = db.recover_quality_trials().unwrap();
        assert!(deferred.is_empty());
        assert_eq!(fs::read(&reserved).unwrap(), b"replacement");
        assert!(part.exists());
        assert_eq!(ids(&read_rows(&old_chat)), expected(&["recv:1"]));
        assert_eq!(ids(&read_rows(&candidate_chat)), expected(&["recv:2"]));
        assert!(
            trial_state(&db, "new").is_some(),
            "身份不符的预留保留登记待人工核对"
        );
    }

    #[test]
    fn committed_recovery_dedupes_same_reception_identity_by_boundary() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_chat = dir.path().join("old.jsonl");
        let old_file = dir.path().join("old.mp4");
        seed_old(&db, "old", "rm", &old_file, Some(&old_chat), None, 0);
        let reserved = reserve_empty(dir.path(), "new.mp4");
        let new_chat = reserved.with_extension("jsonl");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        let new = session("new", "rm", &reserved, 2000);
        write_lines(
            &old_chat,
            &[
                chat_row("recv:old", 900, 100, "旧独有"),
                chat_row("recv:pre", 1000, 200, "交接前"),
                chat_row("recv:post", 5000, 300, "交接后"),
                chat_row("recv:conflict", 4500, 250, "旧侧冲突"),
            ],
        );
        write_lines(
            &new_chat,
            &[
                chat_row("recv:pre", 1000, 20, "交接前"),
                chat_row("recv:post", 5000, 40, "交接后"),
                chat_row("recv:new", 5200, 60, "新独有"),
                chat_row("recv:same-text", 5300, 70, "旧独有"),
                chat_row("recv:conflict", 4500, 30, "新侧冲突"),
            ],
        );
        marker_for(&reserved);
        let part = PathBuf::from(crate::segment::part_name(&reserved, 0));
        fs::write(&part, b"formal-trial-media").unwrap();
        db.commit_quality_trial("old", &new, true, 5000, 400)
            .unwrap();
        let deferred = db.recover_quality_trials().unwrap();
        assert!(deferred.is_empty());
        assert!(trial_state(&db, "new").is_none());
        assert!(!reserved.with_extension("ffmpeg.pid").exists());
        assert!(reserved.exists(), "已提交候选媒体属于正式片段，不能清理");
        assert!(part.exists(), "已提交候选分片必须交由正式恢复");
        assert!(db.get_session("old").unwrap().is_some());
        assert!(db.get_session("new").unwrap().is_some());

        let old_rows = read_rows(&old_chat);
        assert_eq!(
            ids(&old_rows),
            expected(&["recv:old", "recv:pre", "recv:conflict"])
        );
        assert_eq!(old_rows[2]["c"], "旧侧冲突");
        let new_rows = read_rows(&new_chat);
        assert_eq!(
            ids(&new_rows),
            expected(&["recv:post", "recv:new", "recv:same-text", "recv:conflict"])
        );
        assert_eq!(new_rows[3]["c"], "新侧冲突");

        let old_raw = fs::read_to_string(&old_chat).unwrap();
        let new_raw = fs::read_to_string(&new_chat).unwrap();
        let second = db.recover_quality_trials().unwrap();
        assert!(second.is_empty());
        assert_eq!(fs::read_to_string(&old_chat).unwrap(), old_raw);
        assert_eq!(fs::read_to_string(&new_chat).unwrap(), new_raw);
    }

    #[test]
    fn committed_recovery_respects_existing_deferred_groups() {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let old_chat = dir.path().join("old.jsonl");
        seed_old(
            &db,
            "old",
            "rm",
            &dir.path().join("old.mp4"),
            Some(&old_chat),
            None,
            0,
        );
        let reserved = reserve_empty(dir.path(), "new.mp4");
        let new_chat = reserved.with_extension("jsonl");
        db.reserve_quality_trial("old", "new", &reserved).unwrap();
        let new = session("new", "rm", &reserved, 2000);
        write_lines(&old_chat, &[chat_row("recv:s", 5000, 100, "共享")]);
        write_lines(&new_chat, &[chat_row("recv:s", 5000, 20, "共享")]);
        marker_for(&reserved);
        db.commit_quality_trial("old", &new, false, 5000, 100)
            .unwrap();

        let mut deferred = HashSet::new();
        deferred.insert("old".to_string());
        let extra = db.recover_quality_trials_after_reap(&deferred).unwrap();
        assert!(extra.contains("old"));
        assert!(extra.contains("new"));
        assert!(trial_state(&db, "new").is_some());
        assert_eq!(ids(&read_rows(&old_chat)), expected(&["recv:s"]));
        assert_eq!(ids(&read_rows(&new_chat)), expected(&["recv:s"]));

        let extra = db.recover_quality_trials().unwrap();
        assert!(extra.is_empty());
        assert!(trial_state(&db, "new").is_none());
        assert!(!old_chat.exists());
        assert_eq!(ids(&read_rows(&new_chat)), expected(&["recv:s"]));
    }
}
