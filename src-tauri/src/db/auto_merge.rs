//! 298 跨画质自动无损合并：整场状态机、预期输入顺序与资格查询。
//!
//! 只读写自动合并自己的表，不改录制、交接或合并记录。状态以组根会话为键，
//! 成员按正式交接顺序保存；删除会话或撤销未执行安排时一并清理成员，避免悬空。

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use super::{db_err, now_ts, Db};
use crate::error::AppError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS auto_merge (
    group_id TEXT PRIMARY KEY,
    state TEXT NOT NULL CHECK (state IN (
        'recording', 'waiting', 'running', 'confirm', 'ignored', 'done', 'failed'
    )),
    quality_changed INTEGER NOT NULL DEFAULT 0 CHECK (quality_changed IN (0, 1)),
    blocked INTEGER NOT NULL DEFAULT 0 CHECK (blocked IN (0, 1)),
    message TEXT,
    token TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS auto_merge_member (
    session_id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES auto_merge(group_id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    UNIQUE (group_id, ordinal)
);

-- 撤回未交接的试片不影响正式成员，删除原片时由外键级联清理整组。
CREATE TRIGGER IF NOT EXISTS auto_merge_session_deleted
AFTER DELETE ON record_session
BEGIN
    DELETE FROM auto_merge WHERE group_id = OLD.id OR group_id = (
        SELECT group_id FROM auto_merge_member WHERE session_id = OLD.id
    );
END;
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutoMergeRow {
    pub group_id: String,
    pub state: String,
    pub ids: Vec<String>,
    pub message: Option<String>,
    pub token: Option<String>,
}

fn valid_state(state: &str) -> bool {
    matches!(
        state,
        "recording" | "waiting" | "running" | "confirm" | "ignored" | "done" | "failed"
    )
}

fn terminal_state(state: &str) -> bool {
    matches!(state, "ignored" | "done" | "failed")
}

fn load_members(conn: &Connection, group: &str) -> Result<Vec<String>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT session_id FROM auto_merge_member
              WHERE group_id = ?1 ORDER BY ordinal, session_id",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![group], |row| row.get(0))
        .map_err(db_err)?;
    rows.collect::<Result<Vec<String>, _>>().map_err(db_err)
}

fn find_group_for_root(conn: &Connection, root: &str) -> Result<Option<String>, AppError> {
    if let Some(group) = conn
        .query_row(
            "SELECT group_id FROM auto_merge_member WHERE session_id = ?1",
            params![root],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)?
    {
        return Ok(Some(group));
    }
    let direct: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM auto_merge WHERE group_id = ?1)",
            params![root],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if direct {
        return Ok(Some(root.to_string()));
    }
    let scope: Option<String> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(group_id, ''), id) FROM record_session WHERE id = ?1",
            params![root],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if let Some(group) = scope {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM auto_merge WHERE group_id = ?1)",
                params![group],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if exists {
            return Ok(Some(group));
        }
    }
    Ok(None)
}

fn delete_group(conn: &Connection, group: &str) -> Result<(), AppError> {
    conn.execute(
        "DELETE FROM auto_merge_member WHERE group_id = ?1",
        params![group],
    )
    .map_err(db_err)?;
    conn.execute("DELETE FROM auto_merge WHERE group_id = ?1", params![group])
        .map_err(db_err)?;
    Ok(())
}

/// 原片原子交付后，把已被吸收的成员从自动合并链中移除并重排编号。
///
/// 代表段保留原位置，后续片段（如 A+B -> C 中的 C）接在代表段之后；旧预览凭据
/// 与消息随成员变化失效，只剩单段时不再保留无意义的跨画质待办。
pub(super) fn collapse_source_delivery_in(
    conn: &Connection,
    ids: &[String],
    representative: &str,
) -> Result<(), AppError> {
    if ids.len() < 2 {
        return Ok(());
    }
    let ids_json = serde_json::to_string(ids).map_err(|err| AppError::Internal(err.to_string()))?;
    let groups: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT group_id FROM auto_merge_member
                  WHERE session_id IN (SELECT value FROM json_each(?1))
                  ORDER BY group_id",
            )
            .map_err(db_err)?;
        let mapped = stmt
            .query_map(params![ids_json], |row| row.get(0))
            .map_err(db_err)?;
        mapped.collect::<Result<Vec<_>, _>>().map_err(db_err)?
    };
    let absorbed: std::collections::HashSet<&str> =
        ids.iter().skip(1).map(String::as_str).collect();
    for group in groups {
        let state: Option<String> = conn
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(state) = state else {
            continue;
        };
        let members = load_members(conn, &group)?;
        let removed_at = members
            .iter()
            .position(|member| absorbed.contains(member.as_str()));
        let mut retained: Vec<String> = members
            .into_iter()
            .filter(|member| !absorbed.contains(member.as_str()))
            .collect();
        if let Some(position) = removed_at {
            if !retained.iter().any(|member| member == representative) {
                let position = position.min(retained.len());
                retained.insert(position, representative.to_string());
            }
        }
        conn.execute(
            "DELETE FROM auto_merge_member WHERE group_id = ?1",
            params![group],
        )
        .map_err(db_err)?;
        let now = now_ts();
        if retained.len() < 2 {
            conn.execute("DELETE FROM auto_merge WHERE group_id = ?1", params![group])
                .map_err(db_err)?;
            continue;
        }
        for (ordinal, member) in retained.iter().enumerate() {
            let ordinal =
                i64::try_from(ordinal).map_err(|_| AppError::Internal("自动合并链过长".into()))?;
            conn.execute(
                "INSERT INTO auto_merge_member (session_id, group_id, ordinal)
                 VALUES (?1, ?2, ?3)",
                params![member, group, ordinal],
            )
            .map_err(db_err)?;
        }
        match state.as_str() {
            "waiting" => {
                conn.execute(
                    "UPDATE auto_merge SET token = NULL, message = NULL, updated_at = ?2
                      WHERE group_id = ?1",
                    params![group, now],
                )
                .map_err(db_err)?;
            }
            "confirm" | "running" => {
                conn.execute(
                    "UPDATE auto_merge
                        SET state = 'waiting', token = NULL, message = NULL, updated_at = ?2
                      WHERE group_id = ?1",
                    params![group, now],
                )
                .map_err(db_err)?;
            }
            _ => {
                conn.execute(
                    "UPDATE auto_merge SET updated_at = ?2 WHERE group_id = ?1",
                    params![group, now],
                )
                .map_err(db_err)?;
            }
        }
    }
    Ok(())
}

struct ClipCheck {
    id: String,
    room_id: String,
    clip_index: i64,
    status: String,
    post_state: String,
    split_reason: Option<String>,
    ended_at: Option<i64>,
    manifest_pending: bool,
    file_present: bool,
}

impl ClipCheck {
    fn ready(&self) -> bool {
        self.file_present
            && self.ended_at.is_some()
            && !self.manifest_pending
            && self.status == "finished"
            && self.post_state == "done"
    }

    fn unsplit(&self) -> bool {
        matches!(
            self.split_reason.as_deref(),
            None | Some("") | Some("quality_upgrade")
        )
    }
}

fn load_group_clips(conn: &Connection, group: &str) -> Result<Vec<ClipCheck>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.room_id, s.clip_index, s.status, s.post_state,
                    s.split_reason, s.ended_at,
                    (s.split_manifest IS NOT NULL AND s.split_manifest <> '') AS manifest_pending,
                    (s.file_path IS NOT NULL AND s.file_path <> '' AND s.file_size > 0
                     AND NOT EXISTS (
                        SELECT 1 FROM media_file mf
                         WHERE mf.session_id = s.id AND mf.path = s.file_path
                           AND mf.state = 'deleted'
                     )) AS file_present
               FROM record_session s
              WHERE COALESCE(NULLIF(s.group_id, ''), s.id) = ?1
                AND s.status <> 'absorbed'
              ORDER BY s.clip_index, s.started_at, s.id",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![group], |row| {
            Ok(ClipCheck {
                id: row.get(0)?,
                room_id: row.get(1)?,
                clip_index: row.get(2)?,
                status: row.get(3)?,
                post_state: row.get(4)?,
                split_reason: row.get(5)?,
                ended_at: row.get(6)?,
                manifest_pending: row.get(7)?,
                file_present: row.get(8)?,
            })
        })
        .map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

impl Db {
    /// 建表并安装删除清理触发器；可重复执行，由数据库打开流程调用。
    pub(crate) fn init_auto_merge(&self) -> Result<(), AppError> {
        self.lock().execute_batch(SCHEMA).map_err(db_err)
    }

    /// 仅在应用启动、任何新开录之前调用。崩溃时未收到正式终止的任务没有整场依据。
    pub(crate) fn auto_abandon_unfinished(&self) -> Result<(), AppError> {
        self.lock()
            .execute("DELETE FROM auto_merge WHERE state='recording'", [])
            .map_err(db_err)?;
        Ok(())
    }

    /// 正式开录且设置开启时登记整场，初始仅含起始根会话。
    pub(crate) fn auto_begin(&self, root: &str) -> Result<(), AppError> {
        if root.is_empty() {
            return Err(AppError::User("自动合并起始会话不能为空".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        // 开录准备期间可能已关闭自动合并，与设置写入在同一把库锁下判定。
        let enabled: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM app_setting WHERE key = ?1 AND value = 'true')",
                [crate::settings::KEY_AUTO_MERGE_QUALITY],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !enabled {
            return Ok(());
        }
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM auto_merge WHERE group_id = ?1)",
                params![root],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if exists {
            return Ok(());
        }
        let taken: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM auto_merge_member WHERE session_id = ?1)",
                params![root],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if taken {
            return Err(AppError::User("该会话已属于其他自动合并组".into()));
        }
        let now = now_ts();
        tx.execute(
            "INSERT INTO auto_merge
                (group_id, state, quality_changed, blocked, message, token, created_at, updated_at)
             VALUES (?1, 'recording', 0, 0, NULL, NULL, ?2, ?2)",
            params![root, now],
        )
        .map_err(db_err)?;
        tx.execute(
            "INSERT INTO auto_merge_member (session_id, group_id, ordinal) VALUES (?1, ?1, 0)",
            params![root],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 正式交接时严格沿链尾追加下一段根，并累积实际画质变化与禁止标记。
    pub(crate) fn auto_handoff(
        &self,
        old: &str,
        new: &str,
        quality_changed: bool,
        blocked: bool,
    ) -> Result<(), AppError> {
        if old.is_empty() || new.is_empty() || old == new {
            return Err(AppError::User("自动合并交接会话无效".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let Some(group) = tx
            .query_row(
                "SELECT group_id FROM auto_merge_member WHERE session_id = ?1",
                params![old],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_err)?
        else {
            // 开录时未开启或未登记的任务不追补自动合并。
            return Ok(());
        };
        let state: String = tx
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if state != "recording" {
            return Err(AppError::User("自动合并组已不在录制状态".into()));
        }
        let members = load_members(&tx, &group)?;
        let tail = members
            .last()
            .ok_or_else(|| AppError::User("自动合并组缺少链尾".into()))?;
        if tail != old {
            return Err(AppError::User("交接必须从当前链尾继续".into()));
        }
        let taken: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM auto_merge_member WHERE session_id = ?1)",
                params![new],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if taken {
            return Err(AppError::User("新交接会话已登记自动合并".into()));
        }
        let ordinal = i64::try_from(members.len())
            .map_err(|_| AppError::Internal("自动合并链过长".into()))?;
        tx.execute(
            "INSERT INTO auto_merge_member (session_id, group_id, ordinal) VALUES (?1, ?2, ?3)",
            params![new, group, ordinal],
        )
        .map_err(db_err)?;
        let now = now_ts();
        tx.execute(
            "UPDATE auto_merge
                SET quality_changed = CASE WHEN ?2 THEN 1 ELSE quality_changed END,
                    blocked = CASE WHEN ?3 THEN 1 ELSE blocked END,
                    updated_at = ?4
              WHERE group_id = ?1",
            params![group, quality_changed as i64, blocked as i64, now],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// 最后一段根结束：无实际画质变化、整组被禁止或仅单段时跳过，否则转 waiting。
    pub(crate) fn auto_end(&self, root: &str, blocked: bool) -> Result<(), AppError> {
        if root.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let Some(group) = find_group_for_root(&tx, root)? else {
            return Ok(());
        };
        let row: Option<(String, i64, i64)> = tx
            .query_row(
                "SELECT state, quality_changed, blocked FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((state, changed, flagged)) = row else {
            return Ok(());
        };
        if state != "recording" {
            return Ok(());
        }
        let members = load_members(&tx, &group)?;
        if members.last().map(String::as_str) != Some(root) {
            return Ok(());
        }
        let skip = blocked || flagged != 0 || changed == 0 || members.len() < 2;
        if skip {
            delete_group(&tx, &group)?;
        } else {
            tx.execute(
                "UPDATE auto_merge SET state = 'waiting', updated_at = ?2
                  WHERE group_id = ?1 AND state = 'recording'",
                params![group, now_ts()],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    /// 任一段不符合条件时取消包含此根的全组；保留忽略/失败/成功终态。
    pub(crate) fn auto_block(&self, root: &str) -> Result<(), AppError> {
        if root.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let Some(group) = find_group_for_root(&tx, root)? else {
            return Ok(());
        };
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(state) = state else {
            return Ok(());
        };
        if !terminal_state(&state) {
            delete_group(&tx, &group)?;
        }
        tx.commit().map_err(db_err)
    }

    /// 关闭全局开关：撤销尚未执行的 recording/waiting，保留 confirm、running 与终态。
    pub(crate) fn auto_disable(&self) -> Result<(), AppError> {
        Self::auto_disable_in(&self.lock())
    }

    pub(super) fn auto_disable_in(conn: &Connection) -> Result<(), AppError> {
        conn.execute(
            "DELETE FROM auto_merge WHERE state IN ('recording', 'waiting')",
            [],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// 返回 tasks 中心需要展示的状态行，新到旧排序，ids 为预期输入顺序。
    pub(crate) fn auto_rows(&self) -> Result<Vec<AutoMergeRow>, AppError> {
        let conn = self.lock();
        // 先一次取齐待办行的成员，避免每个待办各跑一条 load_members。
        let members: HashMap<String, Vec<String>> = {
            let mut member_stmt = conn
                .prepare(
                    "SELECT m.group_id, m.session_id
                       FROM auto_merge_member m
                       JOIN auto_merge a ON a.group_id = m.group_id
                      WHERE a.state IN ('waiting', 'running', 'confirm', 'failed')
                      ORDER BY m.group_id, m.ordinal, m.session_id",
                )
                .map_err(db_err)?;
            let rows = member_stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_err)?;
            let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
            for row in rows {
                let (group_id, session_id) = row.map_err(db_err)?;
                grouped.entry(group_id).or_default().push(session_id);
            }
            grouped
        };
        let mut stmt = conn
            .prepare(
                "SELECT group_id, state, message, token FROM auto_merge
                  WHERE state IN ('waiting', 'running', 'confirm', 'failed')
                  ORDER BY created_at DESC, rowid DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        let mut members = members;
        for row in rows {
            let (group_id, state, message, token) = row.map_err(db_err)?;
            let ids = members.remove(&group_id).unwrap_or_default();
            out.push(AutoMergeRow {
                group_id,
                state,
                ids,
                message,
                token,
            });
        }
        Ok(out)
    }

    /// 校验整组正式 clip_link、收尾、文件与顺序均完整，缺任一项返回 false。
    pub(crate) fn auto_eligible(&self, group: &str) -> Result<bool, AppError> {
        if group.is_empty() {
            return Ok(false);
        }
        let conn = self.lock();
        let row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT state, quality_changed, blocked FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((state, changed, blocked)) = row else {
            return Ok(false);
        };
        if changed == 0 || blocked != 0 || matches!(state.as_str(), "recording" | "ignored") {
            return Ok(false);
        }
        let expected = load_members(&conn, group)?;
        if expected.len() < 2 || expected.first().map(String::as_str) != Some(group) {
            return Ok(false);
        }
        let actual = load_group_clips(&conn, group)?;
        if actual.len() != expected.len() {
            return Ok(false);
        }
        let Some(room) = actual.first().map(|clip| clip.room_id.as_str()) else {
            return Ok(false);
        };
        for (index, clip) in actual.iter().enumerate() {
            if clip.id != expected[index]
                || i64::try_from(index).ok() != Some(clip.clip_index)
                || clip.room_id != room
                || !clip.ready()
                || !clip.unsplit()
            {
                return Ok(false);
            }
        }

        let mut stmt = conn
            .prepare("SELECT old_root, new_root, old_tail FROM clip_link WHERE group_id = ?1")
            .map_err(db_err)?;
        let links = stmt
            .query_map(params![group], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        if links.len() != expected.len() - 1 {
            return Ok(false);
        }
        for pair in expected.windows(2) {
            let old = pair[0].as_str();
            let new = pair[1].as_str();
            let bound = links.iter().any(|(old_root, new_root, tail)| {
                old_root == old && new_root == new && tail.as_deref() == Some(old)
            });
            if !bound {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 状态 CAS；忽略/失败/成功终态重复写入同一结果幂等成功，且不被其他迁移覆盖。
    pub(crate) fn auto_transition(
        &self,
        group: &str,
        from: &str,
        to: &str,
        message: Option<&str>,
        token: Option<&str>,
    ) -> Result<bool, AppError> {
        if !valid_state(from) || !valid_state(to) {
            return Ok(false);
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(current) = current else {
            return Ok(false);
        };
        // 重复写入同一终态直接幂等成功；忽略与成功不再被改写，失败仅允许用户明确忽略。
        if current == to && terminal_state(&current) {
            return Ok(true);
        }
        if current == "ignored" || current == "done" {
            return Ok(false);
        }
        if current == "failed" && to != "ignored" {
            return Ok(false);
        }
        if current != from {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "UPDATE auto_merge
                    SET state = ?3, message = ?4, token = ?5, updated_at = ?6
                  WHERE group_id = ?1 AND state = ?2
                    AND state NOT IN ('ignored', 'done')",
                params![group, current, to, message, token, now_ts()],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Ok(false);
        }
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    /// 用户手动合并成功且所选 ids 恰好是某个自动合并组整组时标记 done。
    pub(crate) fn auto_manual_done(&self, ids: &[String]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut unique = std::collections::BTreeSet::new();
        if !ids.iter().all(|id| unique.insert(id.as_str())) {
            return Ok(());
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let group: Option<String> = tx
            .query_row(
                "SELECT group_id FROM auto_merge_member WHERE session_id = ?1",
                params![ids[0]],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(group) = group else {
            return Ok(());
        };
        let members = load_members(&tx, &group)?;
        let expected: std::collections::BTreeSet<&str> =
            members.iter().map(String::as_str).collect();
        if expected.len() != ids.len() || !ids.iter().all(|id| expected.contains(id.as_str())) {
            return Ok(());
        }
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(state) = state else {
            return Ok(());
        };
        if state == "done" {
            return Ok(());
        }
        tx.execute(
            "UPDATE auto_merge SET state = 'done', updated_at = ?2 WHERE group_id = ?1",
            params![group, now_ts()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const RM1: &str = "rm1";

    fn test_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("auto-merge.db")).unwrap();
        db.init_auto_merge().unwrap();
        db.set_setting(crate::settings::KEY_AUTO_MERGE_QUALITY, "true")
            .unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm1', 'bilibili', '1', 'https://live.bilibili.com/1', '主播甲', '房间甲', 0, 0),
                    ('rm2', 'bilibili', '2', 'https://live.bilibili.com/2', '主播乙', '房间乙', 0, 0);",
        )
        .unwrap();
        (db, dir)
    }

    struct Seed<'a> {
        id: &'a str,
        group: Option<&'a str>,
        idx: i64,
        room: &'a str,
        status: &'a str,
        post: &'a str,
        split: Option<&'a str>,
        manifest: Option<&'a str>,
        file_size: i64,
        ended: bool,
    }

    fn clip<'a>(id: &'a str, group: Option<&'a str>, idx: i64) -> Seed<'a> {
        Seed {
            id,
            group,
            idx,
            room: RM1,
            status: "finished",
            post: "done",
            split: None,
            manifest: None,
            file_size: 100,
            ended: true,
        }
    }

    fn seed(db: &Db, s: Seed<'_>) {
        let started = 1_000 + s.idx * 100;
        let ended = if s.ended { Some(started + 90) } else { None };
        db.lock()
            .execute(
                "INSERT INTO record_session
                    (id, room_id, started_at, ended_at, status, file_path, file_size,
                     duration_ms, group_id, clip_index, split_reason, split_manifest,
                     post_mode, post_state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1000, ?8, ?9, ?10, ?11, 'copy', ?12)",
                params![
                    s.id,
                    s.room,
                    started,
                    ended,
                    s.status,
                    format!("fixtures/{}.mp4", s.id),
                    s.file_size,
                    s.group,
                    s.idx,
                    s.split,
                    s.manifest,
                    s.post,
                ],
            )
            .unwrap();
    }

    fn seed_chain(db: &Db, ids: &[&str]) {
        for (i, id) in ids.iter().enumerate() {
            seed(
                db,
                clip(id, if i == 0 { None } else { Some(ids[0]) }, i as i64),
            );
        }
    }

    fn link(db: &Db, group: &str, old: &str, new: &str, tail: Option<&str>) {
        db.lock()
            .execute(
                "INSERT INTO clip_link
                    (old_root, new_root, group_id, old_tail, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 0)",
                params![old, new, group, tail],
            )
            .unwrap();
    }

    fn build_waiting(db: &Db, ids: &[&str]) {
        seed_chain(db, ids);
        db.auto_begin(ids[0]).unwrap();
        for pair in ids.windows(2) {
            db.auto_handoff(pair[0], pair[1], true, false).unwrap();
        }
        db.auto_end(ids[ids.len() - 1], false).unwrap();
    }

    fn eligible_group(db: &Db, ids: &[&str]) {
        build_waiting(db, ids);
        for pair in ids.windows(2) {
            link(db, ids[0], pair[0], pair[1], Some(pair[0]));
        }
    }

    fn state(db: &Db, group: &str) -> Option<String> {
        db.lock()
            .query_row(
                "SELECT state FROM auto_merge WHERE group_id = ?1",
                params![group],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    #[test]
    fn begin_handoff_end_waits_only_with_quality_change_and_multiple_segments() {
        let (db, _dir) = test_db();
        seed_chain(&db, &["a", "b", "c"]);
        db.auto_begin("a").unwrap();
        db.auto_begin("a").unwrap();
        assert_eq!(state(&db, "a").as_deref(), Some("recording"));
        assert!(db.auto_rows().unwrap().is_empty(), "录制中不展示");

        // 第一段没有画质变化，第二段有变化：累积后允许进入 waiting。
        db.auto_handoff("a", "b", false, false).unwrap();
        db.auto_end("a", false).unwrap();
        assert!(
            state(&db, "a").as_deref() == Some("recording"),
            "非链尾不能结束整组"
        );
        db.auto_handoff("b", "c", true, false).unwrap();
        // 旧链尾不能再分叉或重复登记。
        assert!(db.auto_handoff("a", "d", true, false).is_err());
        assert!(db.auto_handoff("c", "b", true, false).is_err());
        db.auto_end("c", true).unwrap();
        assert_eq!(state(&db, "a"), None, "blocked 结束跳过自动合并");
        assert!(db.auto_rows().unwrap().is_empty());

        // 无变化：开录并交接但始终没有实际画质变化，结束时跳过。
        seed_chain(&db, &["n1", "n2"]);
        db.auto_begin("n1").unwrap();
        db.auto_handoff("n1", "n2", false, false).unwrap();
        db.auto_end("n2", false).unwrap();
        assert_eq!(state(&db, "n1"), None);

        // 单段：即使标记 changed 也没有交接，跳过。
        seed_chain(&db, &["s1"]);
        db.auto_begin("s1").unwrap();
        db.auto_end("s1", false).unwrap();
        assert_eq!(state(&db, "s1"), None);

        // 正常两段：进入 waiting，ids 保持预期顺序，message/token 可后续写入。
        build_waiting(&db, &["w", "x"]);
        let rows = db.auto_rows().unwrap();
        assert_eq!(
            rows,
            vec![AutoMergeRow {
                group_id: "w".into(),
                state: "waiting".into(),
                ids: vec!["w".into(), "x".into()],
                message: None,
                token: None,
            }]
        );
        // 再次结束不会回退 waiting。
        db.auto_end("x", true).unwrap();
        assert_eq!(state(&db, "w").as_deref(), Some("waiting"));
    }

    #[test]
    fn handoff_is_ignored_when_task_not_tracked_and_requires_chain_tail() {
        let (db, _dir) = test_db();
        seed_chain(&db, &["a", "b"]);
        // 开录时未开启：不追补自动合并。
        db.auto_handoff("a", "b", true, false).unwrap();
        assert!(db.auto_rows().unwrap().is_empty());

        db.auto_begin("a").unwrap();
        db.auto_handoff("a", "b", true, false).unwrap();
        assert_eq!(load_members(&db.lock(), "a").unwrap(), vec!["a", "b"]);
        // 新会话重复加入任意链都拒绝。
        assert!(db.auto_handoff("b", "a", true, false).is_err());
    }

    #[test]
    fn block_and_disable_cancel_only_unfinished_states_and_keep_terminals() {
        let (db, _dir) = test_db();
        for (root, mid) in [("r0", "r1"), ("r2", "r3"), ("r4", "r5"), ("r6", "r7")] {
            seed_chain(&db, &[root, mid]);
            db.auto_begin(root).unwrap();
            db.auto_handoff(root, mid, true, false).unwrap();
        }
        // 含任意成员根都能取消整组。
        db.auto_block("r1").unwrap();
        assert_eq!(state(&db, "r0"), None);
        assert!(db
            .auto_rows()
            .unwrap()
            .iter()
            .all(|row| row.group_id != "r0"));

        build_waiting(&db, &["d0", "d1"]);
        db.auto_block("d1").unwrap();
        assert_eq!(state(&db, "d0"), None);

        // 终态不受 block 影响。
        seed_chain(&db, &["t0", "t1"]);
        db.auto_begin("t0").unwrap();
        db.auto_handoff("t0", "t1", true, false).unwrap();
        db.auto_end("t1", false).unwrap();
        assert!(db
            .auto_transition("t0", "waiting", "ignored", Some("用户忽略"), None)
            .unwrap());
        db.auto_block("t1").unwrap();
        assert_eq!(state(&db, "t0").as_deref(), Some("ignored"));

        // disable：删除 recording/waiting，保留 confirm/running 及 ignored/done/failed。
        let (db, _dir) = test_db();
        for (root, to) in [
            ("pending-a", None),
            ("pending-b", None),
            ("keep-confirm", Some("confirm")),
            ("keep-running", Some("running")),
            ("keep-ignored", Some("ignored")),
            ("keep-done", Some("done")),
            ("keep-failed", Some("failed")),
        ] {
            let tail = format!("{root}-tail");
            seed_chain(&db, &[root, tail.as_str()]);
            db.auto_begin(root).unwrap();
            db.auto_handoff(root, &tail, true, false).unwrap();
            if let Some(to) = to {
                db.auto_end(&tail, false).unwrap();
                let from = if matches!(to, "confirm" | "running" | "ignored") {
                    "waiting"
                } else if matches!(to, "done" | "failed") {
                    db.auto_transition(root, "waiting", "running", None, None)
                        .unwrap();
                    "running"
                } else {
                    unreachable!()
                };
                assert!(db.auto_transition(root, from, to, None, None).unwrap());
            }
        }
        db.auto_disable().unwrap();
        assert_eq!(state(&db, "pending-a"), None);
        assert_eq!(state(&db, "pending-b"), None);
        assert_eq!(state(&db, "keep-confirm").as_deref(), Some("confirm"));
        assert_eq!(state(&db, "keep-running").as_deref(), Some("running"));
        assert_eq!(state(&db, "keep-ignored").as_deref(), Some("ignored"));
        assert_eq!(state(&db, "keep-done").as_deref(), Some("done"));
        assert_eq!(state(&db, "keep-failed").as_deref(), Some("failed"));
        let orphans: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM auto_merge_member
                  WHERE group_id NOT IN (SELECT group_id FROM auto_merge)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);
    }

    #[test]
    fn rows_list_only_task_states_newest_first_with_order() {
        let (db, _dir) = test_db();
        build_waiting(&db, &["a", "b"]);
        build_waiting(&db, &["c", "d"]);
        build_waiting(&db, &["e", "f"]);
        // 指定不同创建时间验证严格新到旧。
        db.exec_batch_for_test(
            "UPDATE auto_merge SET created_at = 10 WHERE group_id = 'a';
             UPDATE auto_merge SET created_at = 30 WHERE group_id = 'c';
             UPDATE auto_merge SET created_at = 20 WHERE group_id = 'e';
             UPDATE auto_merge SET token = 'tok', message = '待确认', state = 'confirm'
               WHERE group_id = 'c';",
        )
        .unwrap();
        let rows = db.auto_rows().unwrap();
        let order: Vec<_> = rows.iter().map(|row| row.group_id.as_str()).collect();
        assert_eq!(order, vec!["c", "e", "a"]);
        assert_eq!(rows[0].state, "confirm");
        assert_eq!(rows[0].token.as_deref(), Some("tok"));
        assert_eq!(rows[0].message.as_deref(), Some("待确认"));
        assert_eq!(rows[0].ids, vec!["c", "d"]);
        db.auto_transition("e", "waiting", "running", None, Some("task"))
            .unwrap();
        db.auto_transition("e", "running", "failed", Some("失败原因"), None)
            .unwrap();
        let rows = db.auto_rows().unwrap();
        assert_eq!(rows[1].group_id, "e");
        assert_eq!(rows[1].state, "failed");
        assert_eq!(rows[1].token, None);
        assert_eq!(rows[1].message.as_deref(), Some("失败原因"));
    }

    #[test]
    fn eligible_requires_complete_formal_chain_ready_files_and_no_split() {
        let (db, _dir) = test_db();
        eligible_group(&db, &["g", "g1", "g2"]);
        assert!(db.auto_eligible("g").unwrap());

        // 只有历史标记/分组、没有新正式 clip_link 不触发。
        let (db, _dir) = test_db();
        seed_chain(&db, &["legacy", "legacy-b"]);
        db.auto_begin("legacy").unwrap();
        db.auto_handoff("legacy", "legacy-b", true, false).unwrap();
        db.auto_end("legacy-b", false).unwrap();
        assert!(!db.auto_eligible("legacy").unwrap());
        db.exec_batch_for_test(
            "UPDATE record_session SET reason = 'quality_upgrade'
              WHERE id = 'legacy';
             UPDATE record_session SET split_reason = 'quality_upgrade'
              WHERE id = 'legacy-b';",
        )
        .unwrap();
        assert!(!db.auto_eligible("legacy").unwrap());
        // 未绑定尾片段仍不算完整。
        link(&db, "legacy", "legacy", "legacy-b", None);
        assert!(!db.auto_eligible("legacy").unwrap());
        db.exec_batch_for_test(
            "UPDATE clip_link SET old_tail = 'legacy' WHERE old_root = 'legacy'",
        )
        .unwrap();
        assert!(db.auto_eligible("legacy").unwrap());

        // 缺少整组记录、单段或未结束均不合格。
        let (db, _dir) = test_db();
        seed_chain(&db, &["solo"]);
        assert!(!db.auto_eligible("solo").unwrap());
        db.auto_begin("solo").unwrap();
        db.auto_end("solo", false).unwrap();
        assert!(!db.auto_eligible("solo").unwrap());

        // 各失败维度独立验证。
        let cases: Vec<(&str, &str)> = vec![
            (
                "post",
                "UPDATE record_session SET post_state = 'posting' WHERE id = 'p1'",
            ),
            (
                "status",
                "UPDATE record_session SET status = 'failed' WHERE id = 'p1'",
            ),
            (
                "unended",
                "UPDATE record_session SET ended_at = NULL WHERE id = 'p1'",
            ),
            (
                "file_zero",
                "UPDATE record_session SET file_size = 0 WHERE id = 'p1'",
            ),
            (
                "media_deleted",
                "INSERT INTO media_file (session_id, path, role, size, state, created_at)
                 VALUES ('p1', 'fixtures/p1.mp4', 'main', 100, 'deleted', 0)",
            ),
            (
                "manifest",
                "UPDATE record_session SET split_manifest = 'split.json' WHERE id = 'p1'",
            ),
            (
                "split_reason",
                "UPDATE record_session SET split_reason = 'duration' WHERE id = 'p2'",
            ),
            (
                "extra_clip",
                "INSERT INTO record_session
                    (id, room_id, started_at, ended_at, status, file_path, file_size, duration_ms,
                     group_id, clip_index, split_reason, post_mode, post_state)
                 VALUES ('extra', 'rm1', 2000, 2090, 'finished', 'fixtures/extra.mp4', 100,
                         1000, 'p0', 2, 'title', 'copy', 'done')",
            ),
            ("missing_clip", "DELETE FROM record_session WHERE id = 'p2'"),
            (
                "wrong_room",
                "UPDATE record_session SET room_id = 'rm2' WHERE id = 'p2'",
            ),
            (
                "gap_index",
                "UPDATE record_session SET clip_index = 5 WHERE id = 'p2'",
            ),
            (
                "unbound_tail",
                "UPDATE clip_link SET old_tail = NULL WHERE new_root = 'p2'",
            ),
        ];
        for (name, mutation) in cases {
            let (db, _dir) = test_db();
            eligible_group(&db, &["p0", "p1", "p2"]);
            assert!(db.auto_eligible("p0").unwrap(), "{name} 初始应合格");
            db.exec_batch_for_test(mutation).unwrap();
            assert!(!db.auto_eligible("p0").unwrap(), "{name} 应拒绝");
        }

        // 旧段实际被分割：多出尾片段且旧尾不是交接根，即使关系存在也拒绝。
        let (db, _dir) = test_db();
        eligible_group(&db, &["q0", "q1"]);
        seed(&db, clip("q1-tail", Some("q0"), 1));
        db.exec_batch_for_test(
            "UPDATE record_session SET clip_index = 2 WHERE id = 'q1';
             UPDATE clip_link SET old_tail = 'q1-tail' WHERE old_root = 'q0';",
        )
        .unwrap();
        assert!(!db.auto_eligible("q0").unwrap());

        // 禁止标记或无画质变化不进入资格。
        let (db, _dir) = test_db();
        eligible_group(&db, &["b0", "b1"]);
        db.exec_batch_for_test("UPDATE auto_merge SET blocked = 1 WHERE group_id = 'b0'")
            .unwrap();
        assert!(!db.auto_eligible("b0").unwrap());
    }

    #[test]
    fn transition_is_cas_and_terminal_outcomes_are_idempotent() {
        let (db, _dir) = test_db();
        build_waiting(&db, &["g", "g1"]);
        assert!(!db
            .auto_transition("g", "confirm", "running", None, None)
            .unwrap());
        assert!(!db
            .auto_transition("g", "waiting", "bogus", None, None)
            .unwrap());
        assert!(!db
            .auto_transition("missing", "waiting", "running", None, None)
            .unwrap());
        assert!(db
            .auto_transition("g", "waiting", "running", Some("开始"), Some("task-1"))
            .unwrap());
        assert_eq!(state(&db, "g").as_deref(), Some("running"));
        assert!(db
            .auto_transition("g", "running", "done", Some("已另存"), Some("out-1"))
            .unwrap());
        // 重复成功事件幂等返回 true，且不覆盖已有结果字段。
        assert!(db
            .auto_transition("g", "running", "done", Some("重复"), Some("out-2"))
            .unwrap());
        let (message, token): (Option<String>, Option<String>) = db
            .lock()
            .query_row(
                "SELECT message, token FROM auto_merge WHERE group_id = 'g'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(message.as_deref(), Some("已另存"));
        assert_eq!(token.as_deref(), Some("out-1"));
        // 终态不能再被改写。
        assert!(!db
            .auto_transition("g", "done", "failed", None, None)
            .unwrap());
        assert!(!db
            .auto_transition("g", "waiting", "ignored", None, None)
            .unwrap());

        for (root, to) in [("i", "ignored"), ("f", "failed")] {
            let tail = format!("{root}1");
            build_waiting(&db, &[root, tail.as_str()]);
            assert!(db
                .auto_transition(root, "waiting", to, Some("原因"), None)
                .unwrap());
            assert!(db
                .auto_transition(root, "waiting", to, Some("重复"), Some("x"))
                .unwrap());
            assert_eq!(state(&db, root).as_deref(), Some(to));
        }
        // 用户可忽略失败任务；忽略后不能再被迁移。
        assert!(db
            .auto_transition("f", "failed", "ignored", None, None)
            .unwrap());
        assert_eq!(state(&db, "f").as_deref(), Some("ignored"));
        assert!(db
            .auto_transition("f", "ignored", "ignored", None, None)
            .unwrap());
        assert!(!db
            .auto_transition("f", "ignored", "failed", None, None)
            .unwrap());
        // 确认/失败都能被忽略循环命中。
        build_waiting(&db, &["c", "c1"]);
        db.auto_transition("c", "waiting", "confirm", None, Some("preview"))
            .unwrap();
        assert!(db
            .auto_transition("c", "confirm", "ignored", None, None)
            .unwrap());
        assert_eq!(state(&db, "c").as_deref(), Some("ignored"));
    }

    #[test]
    fn manual_done_requires_exact_whole_group_and_is_idempotent() {
        let (db, _dir) = test_db();
        build_waiting(&db, &["m", "m1"]);
        let ids =
            |list: &[&str]| -> Vec<String> { list.iter().map(|id| (*id).to_string()).collect() };
        db.auto_manual_done(&ids(&["m"])).unwrap();
        assert_eq!(state(&db, "m").as_deref(), Some("waiting"));
        db.auto_manual_done(&ids(&["m", "m1", "extra"])).unwrap();
        assert_eq!(state(&db, "m").as_deref(), Some("waiting"));
        db.auto_manual_done(&ids(&["m", "m"])).unwrap();
        assert_eq!(state(&db, "m").as_deref(), Some("waiting"));
        db.auto_manual_done(&ids(&["m1", "m"])).unwrap();
        assert_eq!(state(&db, "m").as_deref(), Some("done"));
        db.auto_manual_done(&ids(&["m", "m1"])).unwrap();
        assert_eq!(state(&db, "m").as_deref(), Some("done"));
        assert!(db.auto_rows().unwrap().is_empty());

        // 手动合并成功覆盖已忽略/失败的结果，重复调用保持幂等。
        build_waiting(&db, &["n", "n1"]);
        db.auto_transition("n", "waiting", "ignored", None, None)
            .unwrap();
        db.auto_manual_done(&ids(&["n", "n1"])).unwrap();
        assert_eq!(state(&db, "n").as_deref(), Some("done"));
        db.auto_manual_done(&ids(&["n1", "n"])).unwrap();
        assert_eq!(state(&db, "n").as_deref(), Some("done"));
    }

    #[test]
    fn trial_removal_preserves_members_and_disabling_cancels_only_pending_work() {
        let (db, _dir) = test_db();
        eligible_group(&db, &["a", "b"]);
        seed(&db, clip("trial", Some("a"), 2));
        db.exec_batch_for_test("DELETE FROM record_session WHERE id = 'trial'")
            .unwrap();
        assert!(db.auto_eligible("a").unwrap());
        let key = crate::settings::KEY_AUTO_MERGE_QUALITY;
        db.set_settings(&[(key, "false".into())]).unwrap();
        db.auto_begin("late").unwrap();
        db.set_settings(&[(key, "true".into())]).unwrap();
        assert_eq!(state(&db, "a"), None);
        assert_eq!(state(&db, "late"), None);
    }

    #[test]
    fn deleting_record_session_removes_auto_group_and_members_without_dangling() {
        let (db, _dir) = test_db();
        eligible_group(&db, &["d0", "d1"]);
        // 删除非根成员也会清理整组与全部成员。
        db.exec_batch_for_test("DELETE FROM record_session WHERE id = 'd1';")
            .unwrap();
        assert_eq!(state(&db, "d0"), None);
        let (groups, members): (i64, i64) = db
            .lock()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM auto_merge),
                        (SELECT COUNT(*) FROM auto_merge_member)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((groups, members), (0, 0));

        // 删除组根会话同样级联清理，不留下无主安排。
        eligible_group(&db, &["e0", "e1"]);
        db.exec_batch_for_test("DELETE FROM record_session WHERE id = 'e0';")
            .unwrap();
        assert_eq!(state(&db, "e0"), None);
        let members: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM auto_merge_member", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(members, 0);
    }
}
