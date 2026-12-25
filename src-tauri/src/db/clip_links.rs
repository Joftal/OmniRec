//! 277 跨文件续录交界：正式交接关系、可分析相邻对、待恢复分组与重合结论缓存。
//!
//! 只读写本模块的独立表，不改 `record_session` 等原有记录；全部以会话 ID 关联，
//! 不保存绝对路径。`clip_index` 会在收尾分割时顺延，因此跨会话交界以 `bind_tail`
//! 绑定的最终尾片段为准；旧库仅在段标记可严格互证时才推断相邻对。

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use super::{db_err, now_ts, Db};
use crate::cross_clip::policy::{self, OverlapReason, OverlapResult};
use crate::error::AppError;

const SCHEMA: &str = "
-- 正式交接关系：成功交接时登记旧/新根会话，收尾分割后再绑定旧会话最终尾片段。
CREATE TABLE IF NOT EXISTS clip_link (
    old_root TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    new_root TEXT NOT NULL UNIQUE REFERENCES record_session(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL,
    -- 绑定前为空；尾片段被删除时关系随之失效，绝不回退到更早的片段。
    old_tail TEXT REFERENCES record_session(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (old_root <> new_root),
    CHECK (old_tail IS NULL OR old_tail <> new_root)
);

CREATE INDEX IF NOT EXISTS idx_clip_link_group ON clip_link(group_id);

-- 检测状态：只为新交接或曾触发过检测的分组建行，启动恢复不扫描历史库。
CREATE TABLE IF NOT EXISTS clip_check (
    group_id TEXT PRIMARY KEY,
    pending INTEGER NOT NULL CHECK (pending IN (0, 1)),
    updated_at INTEGER NOT NULL
);

-- 检测结论缓存：同一对相邻片段、同一完整输入版本（媒体角色 + 文件签名）只留一条。
-- reason 可空仅用于兼容旧库；旧行无原因按旧版本处理，不复用也不删除。
CREATE TABLE IF NOT EXISTS clip_overlap (
    old_id TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
    new_id TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
    version TEXT NOT NULL CHECK (version <> ''),
    overlap_ms INTEGER NOT NULL CHECK (overlap_ms >= 0),
    reason TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (old_id, new_id, version)
);
";

const GROUP_SELECT: &str = "SELECT
    s.id, s.room_id, s.started_at, s.ended_at, s.status, s.reason, s.split_reason,
    s.post_state, s.clip_index,
    (s.file_path IS NOT NULL AND s.file_path <> '' AND s.file_size > 0
     AND NOT EXISTS (SELECT 1 FROM media_file mf
                      WHERE mf.session_id = s.id AND mf.path = s.file_path
                        AND mf.state = 'deleted')) AS file_present,
    (s.split_manifest IS NOT NULL AND s.split_manifest <> '') AS manifest_pending
  FROM record_session s
 WHERE COALESCE(s.group_id, s.id) = ?1
 ORDER BY s.clip_index, s.started_at, s.id";

struct Clip {
    id: String,
    room_id: String,
    started_at: i64,
    ended_at: Option<i64>,
    status: String,
    reason: Option<String>,
    split_reason: Option<String>,
    post_state: String,
    clip_index: i64,
    file_present: bool,
    manifest_pending: bool,
}

impl Clip {
    /// 只有收尾、后处理落定且主文件仍在登记中的片段才能参与分析。
    fn ready(&self) -> bool {
        self.file_present
            && !self.manifest_pending
            && self.status == "finished"
            && self.post_state == "done"
    }
}

struct LinkRow {
    old_root: String,
    new_root: String,
    old_tail: Option<String>,
    group_id: String,
}

impl Db {
    /// 建表并加外键；可重复调用，由迁移完成后执行。
    pub(crate) fn init_clip_links(&self) -> Result<(), AppError> {
        let guard = self.lock();
        guard.execute_batch(SCHEMA).map_err(db_err)?;
        let has_reason: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('clip_overlap') WHERE name = 'reason'",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if has_reason == 0 {
            guard
                .execute("ALTER TABLE clip_overlap ADD COLUMN reason TEXT", [])
                .map_err(db_err)?;
        }
        Ok(())
    }

    /// 成功交接时登记旧、新根会话；试录失败或仅写临时分组时不会走到这里。
    pub(crate) fn mark_handover(&self, old: &str, new: &str) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        mark_handover_in(&tx, old, new)?;
        tx.commit().map_err(db_err)
    }

    /// 收尾分割落库后，把旧根会话的最终尾片段绑定到正式关系上。
    pub(crate) fn bind_tail(&self, root: &str, tail: &str) -> Result<(), AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let link: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT new_root, group_id, old_tail FROM clip_link WHERE old_root = ?1",
                params![root],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((new_root, group, previous_tail)) = link else {
            // 普通收尾无交接关系，不需要绑定。
            if root == tail {
                return Ok(());
            }
            return Err(AppError::User("交接关系不存在，无法绑定尾片段".into()));
        };
        let members = load_group(&tx, &group)?;
        if !indices_contiguous(&members) || shared_room(&members).is_none() {
            return Err(AppError::User(
                "分组片段号不连续或不同房，无法绑定尾片段".into(),
            ));
        }
        let position = |id: &str| members.iter().position(|m| m.id == id);
        let (Some(root_pos), Some(tail_pos), Some(new_pos)) =
            (position(root), position(tail), position(&new_root))
        else {
            return Err(AppError::User("交接片段不属于登记分组".into()));
        };
        // 尾片段必须是新会话之前紧邻的那一个；未分割时就是旧根本身。
        if root_pos > tail_pos || tail_pos + 1 != new_pos {
            return Err(AppError::User("尾片段必须紧邻新会话之前".into()));
        }
        if previous_tail.as_deref() == Some(tail) {
            return Ok(());
        }
        let now = now_ts();
        tx.execute(
            "UPDATE clip_link SET old_tail = ?2, updated_at = ?3 WHERE old_root = ?1",
            params![root, tail, now],
        )
        .map_err(db_err)?;
        set_pending(&tx, &group, true, now)?;
        tx.commit().map_err(db_err)
    }

    /// 返回分组内所有符合 277 的可分析相邻对（旧片段 ID，新片段 ID）。
    ///
    /// 正式关系只认已绑定尾片段且尾片段紧邻新会话的交界；旧库必须旧段
    /// `reason` 与新段 `split_reason` 同为 `quality_upgrade` 才互证。两者都要求
    /// 完整分组无断号、同房、无待恢复清单，且两端已完成、后处理落定、文件未删。
    pub(crate) fn clip_pairs(&self, group: &str) -> Result<Vec<(String, String)>, AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let members = load_group(&tx, group)?;
        let pairs = pairs_from(&tx, group, &members)?;
        if !pairs.is_empty() {
            let pending: Option<i64> = tx
                .query_row(
                    "SELECT pending FROM clip_check WHERE group_id = ?1",
                    params![group],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let should_mark = match pending {
                None => true,
                Some(1) => false,
                // 旧版完成标志不能拦住本代按需重查；缺当前代次/原因结论就重新登记。
                Some(_) => !covered_by_current_generation(&tx, &pairs)?,
            };
            if should_mark {
                set_pending(&tx, group, true, now_ts())?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(pairs)
    }

    /// 仅返回需要重启恢复的分组：新交接尚未完成，或曾触发检测但结论未齐全。
    pub(crate) fn pending_clip_groups(&self) -> Result<Vec<String>, AppError> {
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let groups: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT group_id FROM clip_check WHERE pending = 1 ORDER BY group_id")
                .map_err(db_err)?;
            let rows = stmt.query_map([], |row| row.get(0)).map_err(db_err)?;
            rows.collect::<Result<_, _>>().map_err(db_err)?
        };
        let now = now_ts();
        let mut out = Vec::new();
        for group in groups {
            let members = load_group(&tx, &group)?;
            let pairs = pairs_from(&tx, &group, &members)?;
            let waiting = links_waiting(&tx, &group, &members)?;
            if waiting || !pairs.is_empty() {
                out.push(group);
            } else {
                // 关系已被删除或破坏且不再有可分析对，不作为遗留任务反复恢复。
                set_pending(&tx, &group, false, now)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(out)
    }

    /// 按精确输入版本读取当前代次的重合结论；无原因字段的旧行按旧版本处理。
    pub(crate) fn cached_overlap(
        &self,
        old: &str,
        new: &str,
        version: &str,
    ) -> Result<Option<OverlapResult>, AppError> {
        if version.is_empty() {
            return Ok(None);
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let Some((_, group)) = session_scope(&tx, old)? else {
            return Ok(None);
        };
        let members = load_group(&tx, &group)?;
        let pairs = pairs_from(&tx, &group, &members)?;
        if !pairs
            .iter()
            .any(|(o, n)| o.as_str() == old && n.as_str() == new)
        {
            return Ok(None);
        }
        let row: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT overlap_ms, reason FROM clip_overlap
                  WHERE old_id = ?1 AND new_id = ?2 AND version = ?3",
                params![old, new, version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let hit = row.and_then(|(overlap_ms, reason)| {
            let reason = reason.as_deref().and_then(OverlapReason::parse)?;
            reason
                .consistent_with(overlap_ms)
                .then_some(OverlapResult { overlap_ms, reason })
        });
        if hit.is_none() {
            // 无结论或只有旧版/无原因行：视为已触发但未完成，登记待恢复/按需重算。
            set_pending(&tx, &group, true, now_ts())?;
        }
        tx.commit().map_err(db_err)?;
        Ok(hit)
    }

    /// 仅当该对仍是当前有效交界时写入结论；版本由调用方包含角色、代次与文件签名。
    pub(crate) fn store_overlap(
        &self,
        old: &str,
        new: &str,
        version: &str,
        ms: i64,
        reason: OverlapReason,
    ) -> Result<(), AppError> {
        if version.trim().is_empty() {
            return Err(AppError::User("重合检测版本不能为空".into()));
        }
        if ms < 0 {
            return Err(AppError::User("重合时长不能为负".into()));
        }
        if !reason.consistent_with(ms) {
            return Err(AppError::User("重合结论与原因不一致".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let Some((_, group)) = session_scope(&tx, old)? else {
            return Err(AppError::User("交界关系无效，不能缓存检测结论".into()));
        };
        let members = load_group(&tx, &group)?;
        let pairs = pairs_from(&tx, &group, &members)?;
        if !pairs
            .iter()
            .any(|(o, n)| o.as_str() == old && n.as_str() == new)
        {
            return Err(AppError::User("交界关系无效，不能缓存检测结论".into()));
        }
        let now = now_ts();
        tx.execute(
            "INSERT INTO clip_overlap (old_id, new_id, version, overlap_ms, reason, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(old_id, new_id, version) DO UPDATE SET
                overlap_ms = excluded.overlap_ms,
                reason = excluded.reason,
                updated_at = excluded.updated_at",
            params![old, new, version, ms, reason.as_str(), now],
        )
        .map_err(db_err)?;
        // 同组所有当前有效交界都具备该版本结论才算检测完成。
        let done =
            !links_waiting(&tx, &group, &members)? && all_pairs_have_version(&tx, &pairs, version)?;
        set_pending(&tx, &group, !done, now)?;
        tx.commit().map_err(db_err)
    }
}

/// 在调用方事务内登记正式交接关系，不自行提交或嵌套事务。
pub(super) fn mark_handover_in(conn: &Connection, old: &str, new: &str) -> Result<(), AppError> {
    if old.is_empty() || new.is_empty() || old == new {
        return Err(AppError::User("交接会话无效".into()));
    }
    let old_scope = session_scope(conn, old)?
        .ok_or_else(|| AppError::User("旧会话不存在，无法登记交接".into()))?;
    let new_scope = session_scope(conn, new)?
        .ok_or_else(|| AppError::User("新会话不存在，无法登记交接".into()))?;
    if old_scope != new_scope {
        return Err(AppError::User("交接会话不同房或不同场，拒绝登记".into()));
    }
    let group = old_scope.1;
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT new_root, group_id FROM clip_link WHERE old_root = ?1",
            params![old],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    if let Some((recorded_new, recorded_group)) = existing {
        return if recorded_new == new && recorded_group == group {
            Ok(())
        } else {
            Err(AppError::User("旧会话已登记其他交接关系".into()))
        };
    }
    let taken: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM clip_link WHERE new_root = ?1)",
            params![new],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if taken {
        return Err(AppError::User("新会话已登记过交接关系".into()));
    }
    let now = now_ts();
    conn.execute(
        "INSERT INTO clip_link (old_root, new_root, group_id, old_tail, created_at, updated_at)
         VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
        params![old, new, group, now],
    )
    .map_err(db_err)?;
    set_pending(conn, &group, true, now)?;
    Ok(())
}

fn session_scope(conn: &Connection, id: &str) -> Result<Option<(String, String)>, AppError> {
    conn.query_row(
        "SELECT room_id, COALESCE(group_id, id) FROM record_session WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(db_err)
}

fn set_pending(conn: &Connection, group: &str, pending: bool, now: i64) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO clip_check (group_id, pending, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(group_id) DO UPDATE SET
            pending = excluded.pending, updated_at = excluded.updated_at",
        params![group, pending as i64, now],
    )
    .map_err(db_err)?;
    Ok(())
}

fn load_group(conn: &Connection, group: &str) -> Result<Vec<Clip>, AppError> {
    let mut stmt = conn.prepare(GROUP_SELECT).map_err(db_err)?;
    let rows = stmt
        .query_map(params![group], |row| {
            Ok(Clip {
                id: row.get(0)?,
                room_id: row.get(1)?,
                started_at: row.get(2)?,
                ended_at: row.get(3)?,
                status: row.get(4)?,
                reason: row.get(5)?,
                split_reason: row.get(6)?,
                post_state: row.get(7)?,
                clip_index: row.get(8)?,
                file_present: row.get(9)?,
                manifest_pending: row.get(10)?,
            })
        })
        .map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}

fn indices_contiguous(members: &[Clip]) -> bool {
    !members.is_empty()
        && members
            .iter()
            .enumerate()
            .all(|(i, m)| i64::try_from(i).ok() == Some(m.clip_index))
}

fn shared_room(members: &[Clip]) -> Option<&str> {
    let first = members.first()?.room_id.as_str();
    members
        .iter()
        .all(|m| m.room_id.as_str() == first)
        .then_some(first)
}

fn handover_markers(old: &Clip, new: &Clip) -> bool {
    old.reason.as_deref() == Some("quality_upgrade")
        && new.split_reason.as_deref() == Some("quality_upgrade")
}

/// 新段不得早于旧段开始；允许旧段异步收尾导致结束时间晚于新段开始。
fn ordered(before: &Clip, after: &Clip) -> bool {
    let end_ok = |started: i64, ended: Option<i64>| match ended {
        Some(ended) => ended >= started,
        None => false,
    };
    before
        .ended_at
        .is_some_and(|end| end.abs_diff(after.started_at) <= 120)
        && before.started_at <= after.started_at
        && end_ok(before.started_at, before.ended_at)
        && end_ok(after.started_at, after.ended_at)
}

fn load_links_for_group(
    conn: &Connection,
    group: &str,
) -> Result<HashMap<String, LinkRow>, AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT l.old_root, l.new_root, l.old_tail, l.group_id
               FROM clip_link l
               JOIN record_session s ON s.id = l.new_root
              WHERE COALESCE(s.group_id, s.id) = ?1",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![group], |row| {
            Ok(LinkRow {
                old_root: row.get(0)?,
                new_root: row.get(1)?,
                old_tail: row.get(2)?,
                group_id: row.get(3)?,
            })
        })
        .map_err(db_err)?;
    let mut links = HashMap::new();
    for row in rows {
        let row = row.map_err(db_err)?;
        links.insert(row.new_root.clone(), row);
    }
    Ok(links)
}

/// 在收尾校正事务内恢复被 finalize_failed 覆盖的正式交接。返回旧会话片段 ID，
/// None 表示交接证据冲突，调用方应回滚整组。没有正式关系时绝不猜测升档原因。
pub(super) fn recover_handover_in(
    conn: &Connection,
    group: &str,
) -> Result<Option<Vec<String>>, AppError> {
    let links = load_links_for_group(conn, group)?;
    // load_links_for_group 按新根的当前分组查找。若新根已移走，不能把失联的旧根当作单段。
    let expected: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM clip_link WHERE group_id=?1",
            [group],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if expected != links.len() as i64 {
        return Ok(None);
    }
    let mut upgraded = Vec::new();
    if links.is_empty() {
        return Ok(Some(upgraded));
    }
    let members = load_group(conn, group)?;
    if !indices_contiguous(&members) || shared_room(&members).is_none() {
        return Ok(None);
    }
    let position = |id: &str| members.iter().position(|m| m.id == id);
    let recovering =
        |m: &Clip| m.status == "failed" && m.reason.as_deref() == Some("finalize_failed");
    for link in links.values() {
        let (Some(start), Some(end)) = (position(&link.old_root), position(&link.new_root)) else {
            return Ok(None);
        };
        if link.group_id != group || start >= end {
            return Ok(None);
        }
        let old = &members[start..end];
        if !old.iter().any(recovering) {
            continue;
        }
        let tail = &members[end - 1];
        let new = &members[end];
        // 旧根到新根间只能有本次录制的分割片段。不能跨过另一次交接或覆盖已绑定的尾段。
        if new.split_reason.as_deref() != Some("quality_upgrade")
            || !ordered(tail, new)
            || members[start].started_at > new.started_at
            || link.old_tail.as_ref().is_some_and(|id| id != &tail.id)
            || !old.iter().all(|m| {
                recovering(m) || (m.ready() && m.reason.as_deref() == Some("quality_upgrade"))
            })
            || old.iter().skip(1).any(|m| {
                links.contains_key(&m.id)
                    || !matches!(
                        m.split_reason.as_deref(),
                        Some("title" | "duration" | "size")
                    )
            })
        {
            return Ok(None);
        }
        if link.old_tail.is_none() {
            conn.execute(
                "UPDATE clip_link SET old_tail=?2, updated_at=?3 WHERE old_root=?1 AND old_tail IS NULL",
                params![link.old_root, tail.id, now_ts()],
            )
            .map_err(db_err)?;
        }
        upgraded.extend(old.iter().filter(|m| recovering(m)).map(|m| m.id.clone()));
    }
    if !upgraded.is_empty() {
        set_pending(conn, group, true, now_ts())?;
    }
    Ok(Some(upgraded))
}

fn pairs_from(
    conn: &Connection,
    group: &str,
    members: &[Clip],
) -> Result<Vec<(String, String)>, AppError> {
    if !indices_contiguous(members) || members.iter().any(|m| m.manifest_pending) {
        return Ok(Vec::new());
    }
    let Some(room) = shared_room(members) else {
        return Ok(Vec::new());
    };
    let links = load_links_for_group(conn, group)?;
    let positions: HashMap<&str, usize> = members
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.as_str(), i))
        .collect();
    let mut pairs = Vec::new();
    for (i, pair) in members.windows(2).enumerate() {
        let boundary = i + 1;
        let (old, new) = (&pair[0], &pair[1]);
        if !handover_markers(old, new) || !ordered(old, new) {
            continue;
        }
        if let Some(link) = links.get(new.id.as_str()) {
            // 有正式关系的新会话只走正式路径：未绑定尾片段或绑定不符时绝不回退旧规则。
            if link.group_id.as_str() != group || link.old_tail.as_deref() != Some(old.id.as_str())
            {
                continue;
            }
            let Some(&root_pos) = positions.get(link.old_root.as_str()) else {
                continue;
            };
            if root_pos >= boundary {
                continue;
            }
            let root = &members[root_pos];
            if root.room_id.as_str() != room || !root.ready() || root.started_at > new.started_at {
                continue;
            }
        }
        if old.ready()
            && new.ready()
            && old.room_id.as_str() == room
            && new.room_id.as_str() == room
        {
            pairs.push((old.id.clone(), new.id.clone()));
        }
    }
    Ok(pairs)
}

/// 新交接是否仍在等待收尾/绑定；永久失效（断号、错房、关系破坏）不算等待。
fn links_waiting(conn: &Connection, group: &str, members: &[Clip]) -> Result<bool, AppError> {
    let links = load_links_for_group(conn, group)?;
    let ours: Vec<&LinkRow> = links
        .values()
        .filter(|link| link.group_id.as_str() == group)
        .collect();
    if ours.is_empty() || members.is_empty() {
        return Ok(false);
    }
    // 收尾清单未清时片段号与尾片段还可能顺延，仍在等待。
    if members.iter().any(|m| m.manifest_pending) {
        return Ok(true);
    }
    if !indices_contiguous(members) {
        return Ok(false);
    }
    let Some(room) = shared_room(members) else {
        return Ok(false);
    };
    let by_id: HashMap<&str, &Clip> = members.iter().map(|m| (m.id.as_str(), m)).collect();
    for link in ours {
        let Some(tail_id) = link.old_tail.as_deref() else {
            return Ok(true);
        };
        let (Some(root), Some(new), Some(tail)) = (
            by_id.get(link.old_root.as_str()).copied(),
            by_id.get(link.new_root.as_str()).copied(),
            by_id.get(tail_id).copied(),
        ) else {
            // 根会话已不属于本分组，视为失效而非待完成。
            continue;
        };
        if !root.ready() || !new.ready() || !tail.ready() {
            return Ok(true);
        }
        if root.room_id.as_str() != room
            || new.room_id.as_str() != room
            || tail.room_id.as_str() != room
        {
            return Ok(false);
        }
    }
    Ok(false)
}

fn all_pairs_have_version(
    conn: &Connection,
    pairs: &[(String, String)],
    version: &str,
) -> Result<bool, AppError> {
    if pairs.is_empty() {
        return Ok(false);
    }
    let base = version.split('#').next().unwrap_or_default();
    if base.is_empty() {
        return Ok(false);
    }
    for (old, new) in pairs {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM clip_overlap
                  WHERE old_id = ?1 AND new_id = ?2
                    AND (
                        (reason = 'confirmed' AND overlap_ms > 0)
                        OR (reason IN ('no_overlap', 'insufficient') AND overlap_ms = 0)
                    )
                    AND (version = ?3 OR instr(version, ?3 || '#') = 1))",
                params![old, new, base],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if !exists {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 只有当前算法代次、带原因字段且覆盖全部当前交界的结论才算完成。
fn covered_by_current_generation(
    conn: &Connection,
    pairs: &[(String, String)],
) -> Result<bool, AppError> {
    let Some((first_old, first_new)) = pairs.first() else {
        return Ok(false);
    };
    let versions: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT version FROM clip_overlap
                  WHERE old_id = ?1 AND new_id = ?2
                    AND (
                        (reason = 'confirmed' AND overlap_ms > 0)
                        OR (reason IN ('no_overlap', 'insufficient') AND overlap_ms = 0)
                    )",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![first_old, first_new], |row| row.get(0))
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)?
    };
    for version in versions {
        if !policy::is_current_generation(&version) {
            continue;
        }
        if all_pairs_have_version(conn, pairs, &version)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RM1: &str = "rm1";
    const RM2: &str = "rm2";

    struct Seed<'a> {
        id: &'a str,
        group: Option<&'a str>,
        idx: i64,
        room: &'a str,
        status: &'a str,
        reason: Option<&'a str>,
        split: Option<&'a str>,
    }

    fn finished<'a>(
        id: &'a str,
        group: Option<&'a str>,
        idx: i64,
        room: &'a str,
        reason: Option<&'a str>,
        split: Option<&'a str>,
    ) -> Seed<'a> {
        Seed {
            id,
            group,
            idx,
            room,
            status: "finished",
            reason,
            split,
        }
    }

    fn test_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("clip-links.db")).unwrap();
        // 重复初始化应保持幂等，不破坏已有表。
        db.init_clip_links().unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('rm1', 'douyu', '1', 'https://www.douyu.com/1', '主播甲', '房间甲', 0, 0),
                    ('rm2', 'douyu', '2', 'https://www.douyu.com/2', '主播乙', '房间乙', 0, 0);",
        )
        .unwrap();
        (db, dir)
    }

    fn ver(base: &str) -> String {
        format!("{base}:{}", policy::OVERLAP_GENERATION)
    }

    fn seed(db: &Db, s: Seed<'_>) {
        let started = 1_000 + s.idx * 100;
        db.lock()
            .execute(
                "INSERT INTO record_session
                    (id, room_id, started_at, ended_at, status, reason, file_path, file_size,
                     duration_ms, group_id, clip_index, split_reason, post_mode, post_state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 100, 1000, ?8, ?9, ?10, 'copy', 'done')",
                params![
                    s.id,
                    s.room,
                    started,
                    started + 90,
                    s.status,
                    s.reason,
                    format!("fixtures/{}.mp4", s.id),
                    s.group,
                    s.idx,
                    s.split,
                ],
            )
            .unwrap();
    }

    #[test]
    fn formal_handover_waits_for_tail_bind_then_caches_exact_version() {
        let (db, _dir) = test_db();
        seed(
            &db,
            Seed {
                id: "a-root",
                group: None,
                idx: 0,
                room: RM1,
                status: "recording",
                reason: None,
                split: None,
            },
        );
        seed(
            &db,
            Seed {
                id: "b-root",
                group: Some("a-root"),
                idx: 1,
                room: RM1,
                status: "recording",
                reason: None,
                split: Some("quality_upgrade"),
            },
        );
        // 交接成功即登记；此时双方都还没收尾，不能分析。
        db.mark_handover("a-root", "b-root").unwrap();
        assert!(db.clip_pairs("a-root").unwrap().is_empty());
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["a-root".to_string()]
        );

        // 旧段异步收尾：拆成 a-root + a-tail，新会话片号由 1 顺延到 2（允许结束时间重叠）。
        db.exec_batch_for_test(
            "UPDATE record_session SET group_id = 'a-root', status = 'finished',
                    reason = 'quality_upgrade', ended_at = 2500 WHERE id = 'a-root';
             UPDATE record_session SET status = 'finished', reason = 'stopped',
                    ended_at = 2200, clip_index = 2 WHERE id = 'b-root';",
        )
        .unwrap();
        seed(
            &db,
            finished(
                "a-tail",
                Some("a-root"),
                1,
                RM1,
                Some("quality_upgrade"),
                Some("duration"),
            ),
        );
        // 正式关系未绑定尾片段前，即使旧库标记看似齐全也不得回退成 (a-tail, b-root)。
        assert!(db.clip_pairs("a-root").unwrap().is_empty());
        assert!(
            db.bind_tail("a-root", "a-root").is_err(),
            "a-root 不紧邻 b-root"
        );
        assert!(
            db.bind_tail("b-root", "a-tail").is_err(),
            "b-root 没有交接关系"
        );
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["a-root".to_string()]
        );

        db.bind_tail("a-root", "a-tail").unwrap();
        let pair = vec![("a-tail".to_string(), "b-root".to_string())];
        assert_eq!(db.clip_pairs("a-root").unwrap(), pair);
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["a-root".to_string()]
        );

        // 正常分割 a-root→a-tail 不在可分析对里，也不能写缓存。
        assert!(db
            .store_overlap(
                "a-root",
                "a-tail",
                &ver("main"),
                10,
                OverlapReason::Confirmed
            )
            .is_err());
        assert!(db
            .cached_overlap("a-root", "a-tail", &ver("main"))
            .unwrap()
            .is_none());
        assert_eq!(
            db.cached_overlap("a-tail", "b-root", &ver("main")).unwrap(),
            None
        );
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["a-root".to_string()]
        );

        db.store_overlap(
            "a-tail",
            "b-root",
            &ver("main"),
            4530,
            OverlapReason::Confirmed,
        )
        .unwrap();
        let hit = db
            .cached_overlap("a-tail", "b-root", &ver("main"))
            .unwrap()
            .unwrap();
        assert_eq!(hit.overlap_ms, 4530);
        assert_eq!(hit.reason, OverlapReason::Confirmed);
        assert!(db.pending_clip_groups().unwrap().is_empty());
        // 重复绑定同一尾片段是幂等的，不会把已完成的检测重新标成待处理。
        db.bind_tail("a-root", "a-tail").unwrap();
        assert!(db.pending_clip_groups().unwrap().is_empty());

        // 新输入版本（换了媒体角色/签名）未命中即视为触发新检测；明确原因后同样缓存。
        assert_eq!(
            db.cached_overlap("a-tail", "b-root", &ver("source"))
                .unwrap(),
            None
        );
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["a-root".to_string()]
        );
        db.store_overlap(
            "a-tail",
            "b-root",
            &ver("source"),
            0,
            OverlapReason::NoOverlap,
        )
        .unwrap();
        let no_overlap = db
            .cached_overlap("a-tail", "b-root", &ver("source"))
            .unwrap()
            .unwrap();
        assert_eq!(no_overlap.overlap_ms, 0);
        assert_eq!(no_overlap.reason, OverlapReason::NoOverlap);
        assert_eq!(
            db.cached_overlap("a-tail", "b-root", &ver("main"))
                .unwrap()
                .unwrap()
                .overlap_ms,
            4530
        );
        assert!(db.pending_clip_groups().unwrap().is_empty());
        assert!(db
            .store_overlap(
                "a-tail",
                "b-root",
                &ver("main"),
                -1,
                OverlapReason::Confirmed
            )
            .is_err());
        assert!(db
            .store_overlap("a-tail", "b-root", " ", 1, OverlapReason::Confirmed)
            .is_err());
        assert!(db
            .store_overlap(
                "a-tail",
                "b-root",
                &ver("main"),
                100,
                OverlapReason::NoOverlap
            )
            .is_err());
        assert!(db
            .store_overlap(
                "a-tail",
                "b-root",
                &ver("main"),
                0,
                OverlapReason::Confirmed
            )
            .is_err());

        // 原有录制记录保持原样。
        let (reason, split): (Option<String>, Option<String>) = db
            .lock()
            .query_row(
                "SELECT reason, split_reason FROM record_session WHERE id = 'b-root'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(reason.as_deref(), Some("stopped"));
        assert_eq!(split.as_deref(), Some("quality_upgrade"));
    }

    #[test]
    fn legacy_pairs_need_markers_ready_files_and_complete_numbering() {
        let (db, _dir) = test_db();
        // 可靠旧记录：旧段因升档交接结束，新段有对应分段标记。
        seed(
            &db,
            finished("l1", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("l2", Some("l1"), 1, RM1, None, Some("quality_upgrade")),
        );
        // 同一会话升档收尾并拆成多份：sp→s2 是正常分割，s2→s3 才是交接。
        seed(
            &db,
            finished("sp", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "s2",
                Some("sp"),
                1,
                RM1,
                Some("quality_upgrade"),
                Some("duration"),
            ),
        );
        seed(
            &db,
            finished(
                "s3",
                Some("sp"),
                2,
                RM1,
                Some("stopped"),
                Some("quality_upgrade"),
            ),
        );
        assert_eq!(
            db.clip_pairs("l1").unwrap(),
            vec![("l1".to_string(), "l2".to_string())]
        );
        assert_eq!(
            db.clip_pairs("sp").unwrap(),
            vec![("s2".to_string(), "s3".to_string())]
        );

        // 断号：缺中间片段时不能把前后两段当成相邻对。
        seed(
            &db,
            finished("gap", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("gap-c", Some("gap"), 2, RM1, None, Some("quality_upgrade")),
        );
        // 错房：同组两段不属于同一房间。
        seed(
            &db,
            finished("room", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "room-c",
                Some("room"),
                1,
                RM2,
                None,
                Some("quality_upgrade"),
            ),
        );
        // 已删除：文件大小归零；或主文件在登记表中已标记 deleted。
        seed(
            &db,
            finished("del", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("del-c", Some("del"), 1, RM1, None, Some("quality_upgrade")),
        );
        seed(
            &db,
            finished("del2", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "del2-c",
                Some("del2"),
                1,
                RM1,
                None,
                Some("quality_upgrade"),
            ),
        );
        // 未完成：新段仍在录制（无结束时间）；后处理未落定；仍有待恢复收尾清单。
        seed(
            &db,
            finished("unfin", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            Seed {
                id: "unfin-c",
                group: Some("unfin"),
                idx: 1,
                room: RM1,
                status: "recording",
                reason: None,
                split: Some("quality_upgrade"),
            },
        );
        seed(
            &db,
            finished("post", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "post-c",
                Some("post"),
                1,
                RM1,
                None,
                Some("quality_upgrade"),
            ),
        );
        seed(
            &db,
            finished("man", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("man-c", Some("man"), 1, RM1, None, Some("quality_upgrade")),
        );
        // 缺片：删除中间片后前后两段不再连续。
        seed(
            &db,
            finished("gone", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "gone-b",
                Some("gone"),
                1,
                RM1,
                Some("quality_upgrade"),
                Some("quality_upgrade"),
            ),
        );
        seed(
            &db,
            finished(
                "gone-c",
                Some("gone"),
                2,
                RM1,
                Some("stopped"),
                Some("quality_upgrade"),
            ),
        );
        // 正常分割：新段只有 duration 标记。
        seed(&db, finished("norm", None, 0, RM1, Some("stopped"), None));
        seed(
            &db,
            finished(
                "norm-b",
                Some("norm"),
                1,
                RM1,
                Some("stopped"),
                Some("duration"),
            ),
        );
        // 单边标记：旧段正常结束但新段带 quality_upgrade，不足以互证。
        seed(&db, finished("half", None, 0, RM1, Some("stopped"), None));
        seed(
            &db,
            finished(
                "half-b",
                Some("half"),
                1,
                RM1,
                Some("stopped"),
                Some("quality_upgrade"),
            ),
        );
        // 时间顺序颠倒：新段开始早于旧段。
        seed(
            &db,
            finished("time", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "time-c",
                Some("time"),
                1,
                RM1,
                Some("stopped"),
                Some("quality_upgrade"),
            ),
        );

        db.exec_batch_for_test(
            "UPDATE record_session SET file_size = 0 WHERE id = 'del-c';
             INSERT INTO media_file (session_id, path, role, size, state, created_at)
             VALUES ('del2-c', 'fixtures/del2-c.mp4', 'main', 100, 'deleted', 0);
             UPDATE record_session SET ended_at = NULL WHERE id = 'unfin-c';
             UPDATE record_session SET post_state = 'posting' WHERE id = 'post-c';
             UPDATE record_session SET split_manifest = 'split.json' WHERE id = 'man';
             DELETE FROM record_session WHERE id = 'gone-b';
             UPDATE record_session SET started_at = 9000, ended_at = 9100 WHERE id = 'time';",
        )
        .unwrap();

        for group in [
            "gap", "room", "del", "del2", "unfin", "post", "man", "gone", "norm", "half", "time",
        ] {
            assert!(
                db.clip_pairs(group).unwrap().is_empty(),
                "{group} 不应产生可分析对"
            );
        }
        // 只有真正触发且仍有可分析对的分组进入恢复列表。
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["l1".to_string(), "sp".to_string()]
        );
        db.store_overlap("l1", "l2", &ver("main"), 0, OverlapReason::Insufficient)
            .unwrap();
        db.store_overlap("s2", "s3", &ver("main"), 1810, OverlapReason::Confirmed)
            .unwrap();
        assert!(db.pending_clip_groups().unwrap().is_empty());
    }

    #[test]
    fn pending_recovery_ignores_history_and_drops_invalidated_groups() {
        let (db, _dir) = test_db();
        // 未触发的旧记录不在启动恢复列表中。
        seed(
            &db,
            finished("old", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("old-b", Some("old"), 1, RM1, None, Some("quality_upgrade")),
        );
        assert!(db.pending_clip_groups().unwrap().is_empty());

        // 新交接：双方仍在录制、尾片段未绑定也属于未完成，重启后需要恢复。
        seed(
            &db,
            Seed {
                id: "new",
                group: None,
                idx: 0,
                room: RM1,
                status: "recording",
                reason: None,
                split: None,
            },
        );
        seed(
            &db,
            Seed {
                id: "new-b",
                group: Some("new"),
                idx: 1,
                room: RM1,
                status: "recording",
                reason: None,
                split: Some("quality_upgrade"),
            },
        );
        db.mark_handover("new", "new-b").unwrap();
        seed(
            &db,
            Seed {
                id: "new-c",
                group: Some("new"),
                idx: 2,
                room: RM1,
                status: "recording",
                reason: None,
                split: None,
            },
        );
        assert!(db.clip_pairs("new").unwrap().is_empty());
        assert_eq!(db.pending_clip_groups().unwrap(), vec!["new".to_string()]);
        // 同一旧会话不能改配新会话；已是新会话的片段不能被再次登记为新会话。
        assert!(db.mark_handover("new", "new-c").is_err());
        assert!(db.mark_handover("new-c", "new-b").is_err());
        assert!(db.mark_handover("new-b", "new-b").is_err());
        // 重复登记同一关系是幂等的。
        db.mark_handover("new", "new-b").unwrap();

        // 触发了旧库检测但未完成：进入待恢复；若旧记录随后失效（缺片），恢复时自动剔除。
        assert_eq!(
            db.clip_pairs("old").unwrap(),
            vec![("old".to_string(), "old-b".to_string())]
        );
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["new".to_string(), "old".to_string()]
        );
        db.exec_batch_for_test("DELETE FROM record_session WHERE id = 'old-b';")
            .unwrap();
        assert_eq!(db.pending_clip_groups().unwrap(), vec!["new".to_string()]);

        // 删除新会话后正式关系随外键失效，不再反复恢复，也不能再写入缓存。
        db.exec_batch_for_test("DELETE FROM record_session WHERE id = 'new-b';")
            .unwrap();
        let links: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM clip_link", [], |row| row.get(0))
            .unwrap();
        assert_eq!(links, 0);
        assert!(db.pending_clip_groups().unwrap().is_empty());
        assert!(db
            .store_overlap("new", "new-b", &ver("main"), 10, OverlapReason::Confirmed)
            .is_err());
        assert!(db
            .cached_overlap("new", "new-b", &ver("main"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn group_detection_finishes_only_when_all_pairs_share_one_version() {
        let (db, _dir) = test_db();
        seed(
            &db,
            finished("m", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished(
                "m-a2",
                Some("m"),
                1,
                RM1,
                Some("quality_upgrade"),
                Some("duration"),
            ),
        );
        seed(
            &db,
            finished(
                "m-b",
                Some("m"),
                2,
                RM1,
                Some("quality_upgrade"),
                Some("quality_upgrade"),
            ),
        );
        seed(
            &db,
            finished(
                "m-b2",
                Some("m"),
                3,
                RM1,
                Some("quality_upgrade"),
                Some("duration"),
            ),
        );
        seed(
            &db,
            finished(
                "m-c",
                Some("m"),
                4,
                RM1,
                Some("stopped"),
                Some("quality_upgrade"),
            ),
        );

        let pairs = db.clip_pairs("m").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("m-a2".to_string(), "m-b".to_string()),
                ("m-b2".to_string(), "m-c".to_string()),
            ]
        );
        assert_eq!(db.pending_clip_groups().unwrap(), vec!["m".to_string()]);
        let v1 = ver("main");
        db.store_overlap("m-a2", "m-b", &v1, 1000, OverlapReason::Confirmed)
            .unwrap();
        assert_eq!(db.pending_clip_groups().unwrap(), vec!["m".to_string()]);
        db.store_overlap("m-b2", "m-c", "main:v2", 2000, OverlapReason::Confirmed)
            .unwrap();
        assert_eq!(
            db.pending_clip_groups().unwrap(),
            vec!["m".to_string()],
            "两对结论版本不一致时检测仍视为未完成"
        );
        db.store_overlap("m-b2", "m-c", &v1, 2000, OverlapReason::Confirmed)
            .unwrap();
        assert!(db.pending_clip_groups().unwrap().is_empty());
        assert_eq!(
            db.cached_overlap("m-a2", "m-b", &v1).unwrap().unwrap(),
            OverlapResult {
                overlap_ms: 1000,
                reason: OverlapReason::Confirmed,
            }
        );
        assert_eq!(
            db.cached_overlap("m-b2", "m-c", "main:v2")
                .unwrap()
                .unwrap(),
            OverlapResult {
                overlap_ms: 2000,
                reason: OverlapReason::Confirmed,
            }
        );
        // 已完成且结论齐全时再次查询交界，不会重新进入待恢复列表。
        assert_eq!(db.clip_pairs("m").unwrap(), pairs);
        assert!(db.pending_clip_groups().unwrap().is_empty());
    }

    #[test]
    fn six_reconnects_have_distinct_fingerprints_and_one_detection_version() {
        let (db, _dir) = test_db();
        let ids = ["a", "b", "c", "d", "e", "f", "g"];
        for (i, id) in ids.iter().enumerate() {
            seed(
                &db,
                finished(
                    id,
                    Some("a"),
                    i as i64,
                    RM1,
                    Some(if i == 6 { "stopped" } else { "quality_upgrade" }),
                    (i > 0).then_some("quality_upgrade"),
                ),
            );
        }
        for pair in ids.windows(2) {
            db.mark_handover(pair[0], pair[1]).unwrap();
            db.bind_tail(pair[0], pair[0]).unwrap();
        }
        assert_eq!(db.clip_pairs("a").unwrap().len(), 6);
        for (i, pair) in ids.windows(2).enumerate() {
            let version = format!("{}#{i}", ver("main"));
            db.store_overlap(pair[0], pair[1], &version, 1000, OverlapReason::Confirmed)
                .unwrap();
            assert_eq!(db.pending_clip_groups().unwrap().is_empty(), i == 5);
        }
        assert_eq!(db.clip_pairs("a").unwrap().len(), 6);
        assert!(db.pending_clip_groups().unwrap().is_empty());
        assert_eq!(
            db.cached_overlap("b", "c", &format!("{}#1", ver("main")))
                .unwrap()
                .unwrap()
                .overlap_ms,
            1000
        );
        assert!(db.cached_overlap("b", "c", "main:v1#1").unwrap().is_none());
    }

    #[test]
    fn old_generation_and_unreasoned_rows_are_history_not_current_results() {
        let (db, _dir) = test_db();
        seed(
            &db,
            finished("l1", None, 0, RM1, Some("quality_upgrade"), None),
        );
        seed(
            &db,
            finished("l2", Some("l1"), 1, RM1, None, Some("quality_upgrade")),
        );
        db.exec_batch_for_test(
            "INSERT INTO clip_check (group_id, pending, updated_at) VALUES ('l1', 0, 1);
             INSERT INTO clip_overlap (old_id, new_id, version, overlap_ms, reason, updated_at)
             VALUES
               ('l1', 'l2', 'main-main:v2#old-positive', 5000, NULL, 1),
               ('l1', 'l2', 'main-main:v2#old-zero', 0, NULL, 2),
               ('l1', 'l2', 'main-main:v3#legacy-null-reason', 4000, NULL, 3);",
        )
        .unwrap();
        assert!(db.pending_clip_groups().unwrap().is_empty());
        assert_eq!(
            db.cached_overlap("l1", "l2", "main-main:v3#legacy-null-reason")
                .unwrap(),
            None,
            "无原因字段的行即使是新版本键也按旧版本处理"
        );
        // 旧完成标志和旧代次结论都不能拦住按需重查：当前代次缺少带原因的结论。
        assert_eq!(
            db.clip_pairs("l1").unwrap(),
            vec![("l1".to_string(), "l2".to_string())]
        );
        assert_eq!(db.pending_clip_groups().unwrap(), vec!["l1".to_string()]);

        let current = format!("main-main:{}#new:files", policy::OVERLAP_GENERATION);
        assert_eq!(db.cached_overlap("l1", "l2", &current).unwrap(), None);
        db.store_overlap("l1", "l2", &current, 0, OverlapReason::Insufficient)
            .unwrap();
        assert_eq!(
            db.cached_overlap("l1", "l2", &current).unwrap().unwrap(),
            OverlapResult {
                overlap_ms: 0,
                reason: OverlapReason::Insufficient,
            }
        );
        assert!(db.pending_clip_groups().unwrap().is_empty());
        let history: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM clip_overlap
                  WHERE old_id = 'l1' AND reason IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(history, 3, "旧正负值与无原因历史行必须原样保留");
    }

    #[test]
    fn legacy_clip_overlap_migration_adds_reason_without_touching_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-clip-links.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE clip_overlap (
                    old_id TEXT NOT NULL,
                    new_id TEXT NOT NULL,
                    version TEXT NOT NULL CHECK (version <> ''),
                    overlap_ms INTEGER NOT NULL CHECK (overlap_ms >= 0),
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (old_id, new_id, version)
                );
                INSERT INTO clip_overlap (old_id, new_id, version, overlap_ms, updated_at)
                VALUES ('a', 'b', 'main-main:v2#positive', 4530, 1),
                       ('a', 'b', 'main-main:v2#zero', 0, 2);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        db.init_clip_links().unwrap();
        let has_reason: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('clip_overlap') WHERE name = 'reason'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_reason, 1);
        let rows: Vec<(String, i64, Option<String>)> = {
            let guard = db.lock();
            let mut stmt = guard
                .prepare(
                    "SELECT version, overlap_ms, reason FROM clip_overlap
                      ORDER BY version",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(
            rows,
            vec![
                ("main-main:v2#positive".to_string(), 4530, None),
                ("main-main:v2#zero".to_string(), 0, None),
            ]
        );
    }
}
