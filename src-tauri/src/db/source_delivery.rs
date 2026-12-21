//! 301 第五批：待交付原片的一次性原子登记。
//!
//! 仅接受同房同组、相邻且已登记交接的已封口 recording 行；在一个事务内把首段
//! 登记为正式原片、媒体索引、弹幕归档、历史与最近录制，其余成员保留 ID 与采集
//! 数据并以 `absorbed` 脱离分组。被吸收成员映射由独立表保存，删除代表时同步清理，
//! 避免删除子会话触发其外键级联而丢失采集数据。

use std::collections::BTreeSet;

use rusqlite::{params, OptionalExtension};

use super::{db_err, now_ts, Db};
use crate::error::AppError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS source_delivery_member (
    absorbed_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    representative_id TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    absorbed_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_source_delivery_member_representative
    ON source_delivery_member(representative_id);

-- 删除代表时先按映射清理被吸收成员及其依赖索引，再删除代表本身。
CREATE TRIGGER IF NOT EXISTS source_delivery_representative_deleted
BEFORE DELETE ON record_session
WHEN EXISTS (
    SELECT 1 FROM source_delivery_member WHERE representative_id = OLD.id
)
BEGIN
    DELETE FROM source_joined
     WHERE id IN (
         SELECT absorbed_id FROM source_delivery_member
          WHERE representative_id = OLD.id
     );
    DELETE FROM source_pending
     WHERE id IN (
         SELECT absorbed_id FROM source_delivery_member
          WHERE representative_id = OLD.id
     );
    DELETE FROM record_session
     WHERE id IN (
         SELECT absorbed_id FROM source_delivery_member
          WHERE representative_id = OLD.id
     );
    DELETE FROM source_delivery_member WHERE representative_id = OLD.id;
END;
";

/// 一次正式原片交付的全部登记数据，来自已核验的待交付清单。
pub(crate) struct SourceDelivery {
    pub ids: Vec<String>,
    pub output: String,
    pub size: i64,
    pub duration_ms: i64,
    pub ended_at: i64,
    pub reason: String,
    pub replay: Option<String>,
    pub count: i64,
    pub archive: Option<crate::db::ArchiveRow>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
}

struct MemberRow {
    id: String,
    room_id: String,
    status: String,
    capture_closed_at: Option<i64>,
    file_path: Option<String>,
    source_path: Option<String>,
    file_size: i64,
    group_key: String,
    clip_index: i64,
    split_manifest: Option<String>,
    has_formal_media: bool,
}

struct GroupMember {
    id: String,
    room_id: String,
}

struct OutgoingLink {
    new_root: String,
    group_id: String,
    created_at: i64,
}

impl Db {
    /// 建表与删除清理触发器；可重复执行，由数据库打开流程调用。
    pub(crate) fn init_source_delivery(&self) -> Result<(), AppError> {
        self.lock().execute_batch(SCHEMA).map_err(db_err)
    }

    /// 在同一事务内登记代表原片、媒体索引、弹幕归档、历史与最近录制。
    ///
    /// 任一条件不符或任一步写入失败都会整体回滚，不改动其他会话。
    pub(crate) fn commit_source_delivery(&self, d: &SourceDelivery) -> Result<(), AppError> {
        validate_delivery(d)?;
        let now = now_ts();
        let ids_json =
            serde_json::to_string(&d.ids).map_err(|err| AppError::Internal(err.to_string()))?;
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;

        let mut rows = Vec::with_capacity(d.ids.len());
        for id in &d.ids {
            let row = tx
                .query_row(
                    "SELECT s.id, s.room_id, s.status, s.capture_closed_at,
                            s.file_path, s.source_path, s.file_size,
                            COALESCE(s.group_id, s.id), s.clip_index, s.split_manifest,
                            EXISTS(
                                SELECT 1 FROM media_file mf
                                 WHERE mf.session_id = s.id
                                   AND mf.state <> 'deleted'
                                   AND (mf.size > 0 OR (
                                        mf.role IN ('main', 'source')
                                        AND mf.path <> COALESCE(s.file_path, '')
                                        AND mf.path <> COALESCE(s.source_path, '')
                                   ))
                            )
                       FROM record_session s WHERE s.id = ?1",
                    params![id],
                    |row| {
                        Ok(MemberRow {
                            id: row.get(0)?,
                            room_id: row.get(1)?,
                            status: row.get(2)?,
                            capture_closed_at: row.get(3)?,
                            file_path: row.get(4)?,
                            source_path: row.get(5)?,
                            file_size: row.get(6)?,
                            group_key: row.get(7)?,
                            clip_index: row.get(8)?,
                            split_manifest: row.get(9)?,
                            has_formal_media: row.get(10)?,
                        })
                    },
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| AppError::User("待交付录像成员不存在".into()))?;
            rows.push(row);
        }

        let representative = &d.ids[0];
        let room_id = rows[0].room_id.clone();
        let group_key = rows[0].group_key.clone();
        if group_key.trim().is_empty() {
            return Err(AppError::User("待交付录像分组无效".into()));
        }
        for row in &rows {
            if row.room_id != room_id || row.group_key != group_key {
                return Err(AppError::User(
                    "待交付成员不同房或不同分组，拒绝登记".into(),
                ));
            }
            if row.status != "recording" {
                return Err(AppError::User(
                    "待交付成员已不在采集封口状态，拒绝登记".into(),
                ));
            }
            if row.capture_closed_at.is_none() {
                return Err(AppError::User(
                    "待交付成员尚未登记采集结束时刻，拒绝登记".into(),
                ));
            }
            if row
                .split_manifest
                .as_deref()
                .is_some_and(|manifest| !manifest.trim().is_empty())
            {
                return Err(AppError::User("待交付成员仍有收尾清单，拒绝登记".into()));
            }
            if row.file_size > 0 || row.has_formal_media {
                return Err(AppError::User(
                    "待交付成员已有正式文件，拒绝重复登记".into(),
                ));
            }
        }

        let reserved = rows[0]
            .file_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .or_else(|| {
                rows[0]
                    .source_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
            });
        if reserved != Some(d.output.as_str()) {
            return Err(AppError::User(
                "首段预留路径与交付输出不一致，拒绝登记".into(),
            ));
        }

        let output_owned_elsewhere: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM record_session s
                     WHERE s.id NOT IN (SELECT value FROM json_each(?1))
                       AND (s.file_path = ?2 COLLATE NOCASE
                            OR s.source_path = ?2 COLLATE NOCASE
                            OR s.danmaku_path = ?2 COLLATE NOCASE
                            OR s.burn_path = ?2 COLLATE NOCASE)
                    UNION ALL
                    SELECT 1 FROM media_file mf
                     WHERE mf.session_id NOT IN (SELECT value FROM json_each(?1))
                       AND mf.path = ?2 COLLATE NOCASE AND mf.state <> 'deleted'
                    UNION ALL
                    SELECT 1 FROM chat_archive ca
                     WHERE ca.session_id NOT IN (SELECT value FROM json_each(?1))
                       AND (ca.raw_path = ?2 COLLATE NOCASE
                            OR ca.map_path = ?2 COLLATE NOCASE)
                    UNION ALL
                    SELECT 1 FROM recording_recovery_copy rc
                     WHERE rc.session_id NOT IN (SELECT value FROM json_each(?1))
                       AND rc.path = ?2 COLLATE NOCASE
                )",
                params![ids_json, d.output],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if output_owned_elsewhere {
            return Err(AppError::User(
                "交付输出路径已被其他录像占用，拒绝登记".into(),
            ));
        }

        let group_members: Vec<GroupMember> = {
            let mut stmt = tx
                .prepare(
                    "SELECT s.id, s.room_id
                       FROM record_session s
                      WHERE COALESCE(s.group_id, s.id) = ?1
                        AND s.status <> 'absorbed'
                      ORDER BY s.clip_index, s.started_at, s.id",
                )
                .map_err(db_err)?;
            let mapped = stmt
                .query_map(params![group_key], |row| {
                    Ok(GroupMember {
                        id: row.get(0)?,
                        room_id: row.get(1)?,
                    })
                })
                .map_err(db_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        if group_members.iter().any(|member| member.room_id != room_id) {
            return Err(AppError::User(
                "待交付分组包含其他房间的片段，拒绝登记".into(),
            ));
        }
        let mut last_position: Option<usize> = None;
        let mut last_clip_index: Option<i64> = None;
        for row in &rows {
            let position = group_members
                .iter()
                .position(|member| member.id == row.id)
                .ok_or_else(|| AppError::User("待交付成员不属于当前分组".into()))?;
            if let Some(previous) = last_position {
                if position != previous + 1 {
                    return Err(AppError::User("待交付成员在分组内不相邻，拒绝登记".into()));
                }
            }
            if let Some(previous) = last_clip_index {
                if row.clip_index != previous + 1 {
                    return Err(AppError::User("待交付成员片段号不连续，拒绝登记".into()));
                }
            }
            last_position = Some(position);
            last_clip_index = Some(row.clip_index);
        }

        for pair in d.ids.windows(2) {
            let link: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT group_id, old_tail FROM clip_link
                      WHERE old_root = ?1 AND new_root = ?2",
                    params![pair[0], pair[1]],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((link_group, old_tail)) = link else {
                return Err(AppError::User(
                    "待交付相邻成员缺少正式交接关系，拒绝登记".into(),
                ));
            };
            if link_group != group_key
                || old_tail
                    .as_deref()
                    .is_some_and(|tail| tail != pair[0].as_str())
            {
                return Err(AppError::User("待交付交接关系与分组不符，拒绝登记".into()));
            }
        }
        let last_id = d.ids.last().expect("至少两段已校验");
        let outgoing: Option<OutgoingLink> = tx
            .query_row(
                "SELECT new_root, group_id, created_at FROM clip_link WHERE old_root = ?1",
                params![last_id],
                |row| {
                    Ok(OutgoingLink {
                        new_root: row.get(0)?,
                        group_id: row.get(1)?,
                        created_at: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)?;
        if let Some(link) = outgoing.as_ref() {
            if d.ids.iter().any(|id| id == &link.new_root) {
                return Err(AppError::User("待交付交接关系闭环，拒绝登记".into()));
            }
            if link.group_id != group_key {
                return Err(AppError::User("待交付后续交接分组不符，拒绝登记".into()));
            }
        }

        let video_width = super::valid_dim(d.video_width);
        let video_height = super::valid_dim(d.video_height);
        let (video_width, video_height) = match (video_width, video_height) {
            (Some(w), Some(h)) => (Some(w), Some(h)),
            _ => (None, None),
        };
        let changed = tx
            .execute(
                "UPDATE record_session
                    SET status = 'finished', reason = ?2, ended_at = ?3,
                        file_path = ?4, file_size = ?5, duration_ms = ?6,
                        source_path = ?4, post_state = 'done', post_error = NULL,
                        error = NULL, source_deleted = 0,
                        danmaku_path = ?7, danmaku_count = ?8, group_id = ?9,
                        video_width = CASE WHEN ?10 IS NOT NULL AND ?11 IS NOT NULL THEN ?10 ELSE video_width END,
                        video_height = CASE WHEN ?10 IS NOT NULL AND ?11 IS NOT NULL THEN ?11 ELSE video_height END
                  WHERE id = ?1 AND status = 'recording'",
                params![
                    representative,
                    d.reason,
                    d.ended_at,
                    d.output,
                    d.size,
                    d.duration_ms,
                    d.replay,
                    d.count,
                    group_key,
                    video_width,
                    video_height,
                ],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(AppError::User("代表录像状态已变化，登记已取消".into()));
        }

        tx.execute(
            "UPDATE media_file SET role = 'derived'
              WHERE session_id = ?1 AND role = 'main' AND path <> ?2",
            params![representative, d.output],
        )
        .map_err(db_err)?;
        let format = super::file_format(&d.output);
        tx.execute(
            "INSERT INTO media_file
                (session_id, path, role, size, format, state, created_at, deleted_at)
             VALUES (?1, ?2, 'main', ?3, ?4, 'present', ?5, NULL)
             ON CONFLICT(session_id, path) DO UPDATE SET
                role = 'main', size = excluded.size,
                format = COALESCE(excluded.format, media_file.format),
                state = 'present', deleted_at = NULL",
            params![representative, d.output, d.size, format, now],
        )
        .map_err(db_err)?;

        if let Some(archive) = d.archive.as_ref() {
            tx.execute(
                "INSERT INTO chat_archive
                    (session_id, raw_path, map_path, raw_size, map_size, summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id) DO UPDATE SET
                    raw_path = excluded.raw_path,
                    map_path = excluded.map_path,
                    raw_size = excluded.raw_size,
                    map_size = excluded.map_size,
                    summary = excluded.summary",
                params![
                    representative,
                    archive.raw_path.as_deref(),
                    archive.map_path.as_deref(),
                    archive.raw_size,
                    archive.map_size,
                    archive.summary,
                ],
            )
            .map_err(db_err)?;
        }

        for (index, row) in rows.iter().enumerate().skip(1) {
            let changed = tx
                .execute(
                    "UPDATE record_session
                        SET status = 'absorbed', group_id = id, clip_index = 0,post_state='done'
                      WHERE id = ?1 AND status = 'recording'",
                    params![row.id],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Err(AppError::User("待交付成员状态已变化，登记已取消".into()));
            }
            let ordinal =
                i64::try_from(index).map_err(|_| AppError::Internal("待交付成员过多".into()))?;
            tx.execute(
                "INSERT INTO source_delivery_member
                    (absorbed_id, representative_id, group_id, ordinal, absorbed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![row.id, representative, group_key, ordinal, now],
            )
            .map_err(db_err)?;
        }

        let remaining: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM record_session
                      WHERE COALESCE(group_id, id) = ?1 AND status <> 'absorbed'
                      ORDER BY clip_index, started_at, id",
                )
                .map_err(db_err)?;
            let mapped = stmt
                .query_map(params![group_key], |row| row.get(0))
                .map_err(db_err)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        for (index, id) in remaining.iter().enumerate() {
            let clip_index =
                i64::try_from(index).map_err(|_| AppError::Internal("录像分组片段过多".into()))?;
            tx.execute(
                "UPDATE record_session SET clip_index = ?2
                  WHERE id = ?1 AND status <> 'absorbed'",
                params![id, clip_index],
            )
            .map_err(db_err)?;
        }

        tx.execute(
            "DELETE FROM clip_link
              WHERE old_root IN (SELECT value FROM json_each(?1))",
            params![ids_json],
        )
        .map_err(db_err)?;
        if let Some(link) = outgoing.as_ref() {
            tx.execute(
                "INSERT INTO clip_link
                    (old_root, new_root, group_id, old_tail, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?1, ?4, ?5)",
                params![
                    representative,
                    link.new_root,
                    link.group_id,
                    link.created_at,
                    now,
                ],
            )
            .map_err(db_err)?;
        }
        tx.execute(
            "DELETE FROM clip_overlap
              WHERE old_id IN (SELECT value FROM json_each(?1))
                 OR new_id IN (SELECT value FROM json_each(?1))",
            params![ids_json],
        )
        .map_err(db_err)?;
        let has_links: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM clip_link WHERE group_id = ?1)",
                params![group_key],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if has_links {
            tx.execute(
                "INSERT INTO clip_check (group_id, pending, updated_at)
                 VALUES (?1, 1, ?2)
                 ON CONFLICT(group_id) DO UPDATE SET
                    pending = 1, updated_at = excluded.updated_at",
                params![group_key, now],
            )
            .map_err(db_err)?;
        } else {
            tx.execute(
                "DELETE FROM clip_check WHERE group_id = ?1",
                params![group_key],
            )
            .map_err(db_err)?;
        }

        super::auto_merge::collapse_source_delivery_in(&tx, &d.ids, representative)?;
        super::refresh_room_last_session(&tx, &room_id).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
}

fn validate_delivery(d: &SourceDelivery) -> Result<(), AppError> {
    if d.ids.len() < 2 {
        return Err(AppError::User("待交付原片至少需要两个封口分段".into()));
    }
    let mut seen = BTreeSet::new();
    for id in &d.ids {
        if id.trim().is_empty() {
            return Err(AppError::User("待交付成员标识无效".into()));
        }
        if !seen.insert(id.as_str()) {
            return Err(AppError::User("待交付成员标识重复".into()));
        }
    }
    if d.output.trim().is_empty() {
        return Err(AppError::User("交付输出路径不能为空".into()));
    }
    if d.size <= 0 {
        return Err(AppError::User("交付原片大小无效".into()));
    }
    if d.duration_ms < 0 {
        return Err(AppError::User("交付原片时长无效".into()));
    }
    if d.ended_at < 0 {
        return Err(AppError::User("交付原片结束时刻无效".into()));
    }
    if d.reason.trim().is_empty() {
        return Err(AppError::User("交付原片结束原因不能为空".into()));
    }
    if d.count < 0 {
        return Err(AppError::User("交付原片弹幕数量无效".into()));
    }
    if let Some(archive) = d.archive.as_ref() {
        if archive.raw_size < 0 || archive.map_size < 0 {
            return Err(AppError::User("弹幕归档大小无效".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        db: Db,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::open(&dir.path().join("source-delivery.db")).unwrap();
            db.exec_batch_for_test(
                "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('rm1', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                        ('rm2', 'bilibili', '2', 'https://live.bilibili.com/2', '主播乙', '房间乙', 0, 0);",
            )
            .unwrap();
            Self { db, dir }
        }

        fn path(&self, name: &str) -> String {
            self.dir.path().join(name).display().to_string()
        }
    }

    fn seed_member(db: &Db, id: &str, room: &str, group: &str, idx: i64, reserved: &str) {
        let started = 1_000 + idx * 100;
        db.lock()
            .execute(
                "INSERT INTO record_session
                    (id, room_id, started_at, ended_at, status, reason, file_path, file_size,
                     duration_ms, quality, line, danmaku_path, danmaku_count, group_id,
                     clip_index, split_reason, source_path, post_mode, post_state,
                     capture_closed_at)
                 VALUES (?1, ?2, ?3, NULL, 'recording', NULL, ?4, 0, 0, '原画', '主线',
                         ?5, 3, ?6, ?7, ?8, ?4, 'source', 'recording', ?9)",
                params![
                    id,
                    room,
                    started,
                    reserved,
                    format!("{reserved}.jsonl"),
                    group,
                    idx,
                    (idx > 0).then_some("quality_upgrade"),
                    started + 90,
                ],
            )
            .unwrap();
        // 真实录制启动时会登记一条 0 字节的占位索引，不能把它误判成正式文件。
        db.lock()
            .execute(
                "INSERT INTO media_file (session_id, path, role, size, state, created_at)
                 VALUES (?1, ?2, 'main', 0, 'present', 0)",
                params![id, reserved],
            )
            .unwrap();
    }

    fn seed_other(db: &Db, id: &str, room: &str, path: &str) {
        db.lock()
            .execute(
                "INSERT INTO record_session
                    (id, room_id, started_at, ended_at, status, reason, file_path, file_size,
                     duration_ms, quality, line, post_mode, post_state)
                 VALUES (?1, ?2, 1, 2, 'finished', 'stopped', ?3, 10, 20, '原画', '主线',
                         'source', 'done')",
                params![id, room, path],
            )
            .unwrap();
    }

    fn archive() -> crate::db::ArchiveRow {
        crate::db::ArchiveRow {
            raw_path: Some("/tmp/merged.chat.raw.jsonl".into()),
            map_path: Some("/tmp/merged.chat.map.json".into()),
            raw_size: 120,
            map_size: 45,
            summary: "{\"version\":1}".into(),
        }
    }

    fn delivery(ids: &[&str], output: &str) -> SourceDelivery {
        SourceDelivery {
            ids: ids.iter().map(|id| (*id).to_string()).collect(),
            output: output.to_string(),
            size: 1_234,
            duration_ms: 5_678,
            ended_at: 1_900,
            reason: "stopped".into(),
            replay: Some("/tmp/merged.jsonl".into()),
            count: 7,
            archive: Some(archive()),
            video_width: None,
            video_height: None,
        }
    }

    fn seed_ab(fx: &Fixture) -> (String, String) {
        let a = fx.path("a.mp4");
        let b = fx.path("b.mp4");
        seed_member(&fx.db, "a", "rm1", "a", 0, &a);
        seed_member(&fx.db, "b", "rm1", "a", 1, &b);
        fx.db.mark_handover("a", "b").unwrap();
        (a, b)
    }

    fn count(db: &Db, sql: &str) -> i64 {
        db.lock().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn commits_representative_index_archive_history_and_absorbs_rest() {
        let fx = Fixture::new();
        let other = fx.path("other.mp4");
        seed_other(&fx.db, "other", "rm2", &other);
        let (a, b) = seed_ab(&fx);
        let c = fx.path("c.mp4");
        seed_member(&fx.db, "c", "rm1", "a", 2, &c);
        fx.db.mark_handover("b", "c").unwrap();
        fx.db
            .set_setting(crate::settings::KEY_AUTO_MERGE_QUALITY, "true")
            .unwrap();
        fx.db.auto_begin("a").unwrap();
        fx.db.auto_handoff("a", "b", false, false).unwrap();
        fx.db.auto_handoff("b", "c", true, false).unwrap();
        fx.db.wait_delivery("a", "b").unwrap();

        let d = delivery(&["a", "b"], &a);
        fx.db.commit_source_delivery(&d).unwrap();

        let rep = fx.db.get_session("a").unwrap().unwrap();
        assert_eq!(rep.status, "finished");
        assert_eq!(rep.reason.as_deref(), Some("stopped"));
        assert_eq!(rep.ended_at, Some(1_900));
        assert_eq!(rep.file_path.as_deref(), Some(a.as_str()));
        assert_eq!(rep.source_path.as_deref(), Some(a.as_str()));
        assert_eq!(rep.file_size, 1_234);
        assert_eq!(rep.duration_ms, 5_678);
        assert_eq!(rep.post_state, "done");
        assert_eq!(rep.danmaku_path.as_deref(), Some("/tmp/merged.jsonl"));
        assert_eq!(rep.danmaku_count, 7);
        assert_eq!(fx.db.capture_closed_at(&rep.id).unwrap(), Some(1_090));
        assert_eq!(rep.quality.as_deref(), Some("原画"));
        assert_eq!(rep.line.as_deref(), Some("主线"));
        assert_eq!(rep.group_id.as_deref(), Some("a"));
        assert_eq!(rep.clip_index, 0);

        let (role, size, format, state): (String, i64, Option<String>, String) = fx
            .db
            .lock()
            .query_row(
                "SELECT role, size, format, state FROM media_file
                  WHERE session_id = 'a' AND path = ?1",
                params![a],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (role.as_str(), size, format.as_deref(), state.as_str()),
            ("main", 1_234, Some("mp4"), "present")
        );
        assert_eq!(fx.db.chat_archive("a").unwrap(), Some(archive()));
        assert_eq!(
            count(
                &fx.db,
                "SELECT COUNT(*) FROM media_file WHERE session_id='a' AND size > 0"
            ),
            1
        );

        let absorbed = fx.db.get_session("b").unwrap().unwrap();
        assert_eq!(absorbed.status, "absorbed");
        assert_eq!(absorbed.id, "b");
        assert_eq!(absorbed.group_id.as_deref(), Some("b"));
        assert_eq!(fx.db.capture_closed_at(&absorbed.id).unwrap(), Some(1_190));
        assert_eq!(absorbed.file_path.as_deref(), Some(b.as_str()));
        assert_eq!(absorbed.quality.as_deref(), Some("原画"));
        assert_eq!(absorbed.danmaku_count, 3);
        assert_eq!(
            absorbed.danmaku_path.as_deref(),
            Some(format!("{b}.jsonl").as_str())
        );

        let remaining_c = fx.db.get_session("c").unwrap().unwrap();
        assert_eq!(remaining_c.status, "recording");
        assert_eq!(remaining_c.group_id.as_deref(), Some("a"));
        assert_eq!(remaining_c.clip_index, 1);

        let links: Vec<(String, String, Option<String>)> = {
            let conn = fx.db.lock();
            let mut stmt = conn
                .prepare("SELECT old_root, new_root, old_tail FROM clip_link WHERE group_id='a'")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(
            links,
            vec![("a".to_string(), "c".to_string(), Some("a".to_string()))]
        );

        let members: Vec<(String, i64)> = {
            let conn = fx.db.lock();
            let mut stmt = conn
                .prepare("SELECT session_id, ordinal FROM auto_merge_member WHERE group_id='a' ORDER BY ordinal")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(members, vec![("a".to_string(), 0), ("c".to_string(), 1)]);
        let (state, changed): (String, i64) = fx
            .db
            .lock()
            .query_row(
                "SELECT state, quality_changed FROM auto_merge WHERE group_id='a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((state.as_str(), changed), ("recording", 1));
        fx.db.auto_end("c", false).unwrap();
        assert_eq!(
            fx.db.auto_rows().unwrap()[0].ids,
            vec!["a".to_string(), "c".to_string()]
        );
        fx.db
            .exec_batch_for_test(
                "UPDATE record_session SET status='finished', post_state='done', file_size=100, ended_at=1999 WHERE id='c';",
            )
            .unwrap();
        fx.db
            .set_session_group("c", "a", 1, Some("quality_upgrade"))
            .unwrap();
        assert!(fx.db.auto_eligible("a").unwrap());

        // 吸收成员不再进入任何可见历史、统计或恢复入口。
        let listed = fx.db.list_sessions(Some("rm1"), 20, 0).unwrap();
        assert_eq!(
            listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["c", "a"]
        );
        assert_eq!(fx.db.group_sessions("a").unwrap().len(), 2);
        let items = fx.db.media_group_items("a").unwrap();
        assert_eq!(
            items.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        let (media, total) = fx
            .db
            .media_list(&crate::db::MediaFilter {
                room_id: Some("rm1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total, 2);
        assert!(media.iter().all(|item| item.id != "b"));
        let summary = fx.db.session_summary("rm1").unwrap();
        assert_eq!(summary.total, 1);
        assert_eq!(summary.total_bytes, 1_334);
        assert_eq!(summary.file_count, 2);
        let retention = fx.db.retention_rows().unwrap();
        assert!(retention
            .iter()
            .any(|entry| entry.id == "a" && entry.size == 1_234 + 120 + 45));
        assert!(retention.iter().all(|entry| entry.id != "b"));
        assert!(fx
            .db
            .recording_sessions()
            .unwrap()
            .iter()
            .all(|(id, _)| id != "b"));
        assert!(fx.db.manifest_sessions().unwrap().is_empty());
        assert_eq!(
            fx.db
                .get_session("other")
                .unwrap()
                .unwrap()
                .file_path
                .as_deref(),
            Some(other.as_str())
        );
        let (last_id, last_status): (Option<String>, Option<String>) = fx
            .db
            .lock()
            .query_row(
                "SELECT last_session_id, last_session_status FROM room WHERE id='rm1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_status.as_deref(), Some("finished"));
        assert_eq!(last_id.as_deref(), Some("c"));
    }

    #[test]
    fn deletes_absorbed_members_and_dependent_indexes_with_representative() {
        let fx = Fixture::new();
        let (a, _b) = seed_ab(&fx);
        let other = fx.path("other.mp4");
        seed_other(&fx.db, "other", "rm2", &other);
        fx.db.wait_delivery("a", "b").unwrap();
        fx.db
            .commit_source_delivery(&delivery(&["a", "b"], &a))
            .unwrap();
        fx.db.end_delivery(&["a".into(), "b".into()], true).unwrap();
        fx.db
            .exec_batch_for_test(
                "INSERT INTO chat_archive (session_id, raw_path, raw_size, summary)
                 VALUES ('b', '/tmp/b.jsonl', 5, '');",
            )
            .unwrap();
        assert_eq!(
            count(&fx.db, "SELECT COUNT(*) FROM source_delivery_member"),
            1
        );

        fx.db.delete_session("a").unwrap();
        assert!(fx.db.get_session("a").unwrap().is_none());
        assert!(fx.db.get_session("b").unwrap().is_none());
        assert!(fx.db.get_session("other").unwrap().is_some());
        assert_eq!(
            count(
                &fx.db,
                "SELECT COUNT(*) FROM media_file WHERE session_id IN ('a','b')"
            ),
            0
        );
        assert_eq!(
            count(
                &fx.db,
                "SELECT COUNT(*) FROM chat_archive WHERE session_id IN ('a','b')"
            ),
            0
        );
        assert_eq!(
            count(&fx.db, "SELECT COUNT(*) FROM source_delivery_member"),
            0
        );
        assert_eq!(count(&fx.db, "SELECT COUNT(*) FROM source_pending"), 0);
        assert_eq!(count(&fx.db, "SELECT COUNT(*) FROM source_joined"), 0);
    }

    #[test]
    fn rejection_and_failed_writes_leave_all_rows_unchanged() {
        let fx = Fixture::new();
        let (a, b) = seed_ab(&fx);
        let bad_cases: Vec<(&str, SourceDelivery)> = vec![
            ("empty", delivery(&[], &a)),
            ("one", delivery(&["a"], &a)),
            ("duplicate", delivery(&["a", "a"], &a)),
            ("reversed", delivery(&["b", "a"], &b)),
            ("output", delivery(&["a", "b"], &b)),
            (
                "size",
                SourceDelivery {
                    size: 0,
                    ..delivery(&["a", "b"], &a)
                },
            ),
            (
                "duration",
                SourceDelivery {
                    duration_ms: -1,
                    ..delivery(&["a", "b"], &a)
                },
            ),
            (
                "count",
                SourceDelivery {
                    count: -1,
                    ..delivery(&["a", "b"], &a)
                },
            ),
            (
                "reason",
                SourceDelivery {
                    reason: " ".into(),
                    ..delivery(&["a", "b"], &a)
                },
            ),
            (
                "archive",
                SourceDelivery {
                    archive: Some(crate::db::ArchiveRow {
                        raw_size: -1,
                        ..archive()
                    }),
                    ..delivery(&["a", "b"], &a)
                },
            ),
        ];
        for (name, d) in bad_cases {
            assert!(fx.db.commit_source_delivery(&d).is_err(), "{name} 应拒绝");
        }
        let mutations = [
            ("status", "UPDATE record_session SET status='finished' WHERE id='b'"),
            ("capture_closed", "UPDATE record_session SET capture_closed_at=NULL WHERE id='b'"),
            ("formal_size", "UPDATE record_session SET file_size=10 WHERE id='b'"),
            ("formal_media", "INSERT INTO media_file(session_id,path,role,size,state,created_at) VALUES ('b','/tmp/formal.mp4','main',10,'present',0)"),
            ("manifest", "UPDATE record_session SET split_manifest='split.json' WHERE id='b'"),
            ("room", "UPDATE record_session SET room_id='rm2' WHERE id='b'"),
            ("group", "UPDATE record_session SET group_id='x' WHERE id='b'"),
            ("gap", "UPDATE record_session SET clip_index=2 WHERE id='b'"),
            ("link", "DELETE FROM clip_link WHERE old_root='a'"),
            ("link_tail", "UPDATE clip_link SET old_tail='other' WHERE old_root='a'"),
            ("owned_output", "INSERT INTO record_session(id,room_id,started_at,status,file_path) VALUES ('other','rm2',1,'finished',?1)"),
        ];
        for (name, sql) in mutations {
            let fx = Fixture::new();
            let (a, _) = seed_ab(&fx);
            let valid = delivery(&["a", "b"], &a);
            if name == "owned_output" {
                fx.db.lock().execute(sql, params![a]).unwrap();
            } else if name == "link_tail" {
                fx.db
                    .exec_batch_for_test(
                        "INSERT INTO record_session(id, room_id, started_at, status)
                         VALUES ('other', 'rm2', 1, 'finished');
                         UPDATE clip_link SET old_tail='other' WHERE old_root='a';",
                    )
                    .unwrap();
            } else {
                fx.db.exec_batch_for_test(sql).unwrap();
            }
            let before_a = fx.db.get_session("a").unwrap().unwrap();
            let before_b = fx.db.get_session("b").unwrap().unwrap();
            assert!(
                fx.db.commit_source_delivery(&valid).is_err(),
                "{name} 应拒绝"
            );
            let after_a = fx.db.get_session("a").unwrap().unwrap();
            let after_b = fx.db.get_session("b").unwrap().unwrap();
            assert_eq!(after_a.status, before_a.status, "{name}");
            assert_eq!(after_a.file_path, before_a.file_path, "{name}");
            assert_eq!(after_a.file_size, before_a.file_size, "{name}");
            assert_eq!(after_b.status, before_b.status, "{name}");
            assert_eq!(after_b.group_id, before_b.group_id, "{name}");
            assert_eq!(after_b.clip_index, before_b.clip_index, "{name}");
        }

        // 事务中途失败必须整体回滚。
        let fx = Fixture::new();
        let (a, _) = seed_ab(&fx);
        fx.db
            .exec_batch_for_test(
                "CREATE TRIGGER reject_archive BEFORE INSERT ON chat_archive
                 BEGIN SELECT RAISE(ABORT, 'archive failed'); END;",
            )
            .unwrap();
        assert!(fx
            .db
            .commit_source_delivery(&delivery(&["a", "b"], &a))
            .is_err());
        let rep = fx.db.get_session("a").unwrap().unwrap();
        assert_eq!(rep.status, "recording");
        assert_eq!(rep.file_path.as_deref(), Some(a.as_str()));
        assert_eq!(rep.file_size, 0);
        let absorbed = fx.db.get_session("b").unwrap().unwrap();
        assert_eq!(absorbed.status, "recording");
        assert_eq!(absorbed.group_id.as_deref(), Some("a"));
        assert_eq!(absorbed.clip_index, 1);
        assert_eq!(
            count(
                &fx.db,
                "SELECT COUNT(*) FROM media_file WHERE session_id='a' AND size > 0"
            ),
            0
        );
        assert_eq!(
            count(
                &fx.db,
                "SELECT COUNT(*) FROM clip_link WHERE old_root='a' AND new_root='b'"
            ),
            1
        );
        assert_eq!(
            count(&fx.db, "SELECT COUNT(*) FROM source_delivery_member"),
            0
        );
    }

    #[test]
    fn commit_source_delivery_updates_video_size_or_preserves_on_legacy_receipt() {
        let fx = Fixture::new();
        let (a, _) = seed_ab(&fx);
        let mut with_size = delivery(&["a", "b"], &a);
        with_size.video_width = Some(1920);
        with_size.video_height = Some(1080);
        fx.db.commit_source_delivery(&with_size).unwrap();
        let rep = fx.db.get_session("a").unwrap().unwrap();
        assert_eq!(
            (rep.video_width, rep.video_height),
            (Some(1920), Some(1080))
        );

        let fx_legacy = Fixture::new();
        let (a_legacy, _) = seed_ab(&fx_legacy);
        fx_legacy
            .db
            .update_recording_video_size("a", Some((1280, 720)))
            .unwrap();
        fx_legacy
            .db
            .commit_source_delivery(&delivery(&["a", "b"], &a_legacy))
            .unwrap();
        let rep_legacy = fx_legacy.db.get_session("a").unwrap().unwrap();
        assert_eq!(
            (rep_legacy.video_width, rep_legacy.video_height),
            (Some(1280), Some(720))
        );
    }
}
