//! 301 第 6 节：按录制组保存中断、接回、来源变化与可靠缺口证据。
//!
//! 只保存脱敏后的计数、原因、时间和实际参数值，不保存媒体地址、代理地址、
//! 账号、凭据或弹幕正文。旧库没有证据时查询返回 `null`，不补造正常值。

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::{db_err, now_ts, Db};
use crate::error::AppError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS recording_report_group (
    group_id TEXT PRIMARY KEY,
    room_id TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recording_gap_evidence (
    session_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    gap_ms INTEGER NOT NULL CHECK(gap_ms>0)
);
CREATE INDEX IF NOT EXISTS idx_gap_group ON recording_gap_evidence(group_id);

CREATE TABLE IF NOT EXISTS recording_interruption (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    room_id TEXT NOT NULL DEFAULT '',
    session_id TEXT NOT NULL,
    task_id TEXT,
    process_seq INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    recovered_at INTEGER,
    recovered_session_id TEXT,
    waited_proxy INTEGER NOT NULL DEFAULT 0 CHECK (waited_proxy IN (0, 1)),
    line_changed INTEGER NOT NULL DEFAULT 0 CHECK (line_changed IN (0, 1)),
    from_quality TEXT,
    from_format TEXT,
    from_codec TEXT,
    from_line TEXT,
    gap_known INTEGER NOT NULL DEFAULT 0 CHECK (gap_known IN (0, 1)),
    gap_ms INTEGER NOT NULL DEFAULT 0 CHECK (gap_ms >= 0),
    gap_ranges TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL,
    UNIQUE (session_id, process_seq)
);

CREATE INDEX IF NOT EXISTS idx_recording_interruption_group
    ON recording_interruption (group_id, id);

CREATE TABLE IF NOT EXISTS recording_change (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    group_id TEXT NOT NULL REFERENCES recording_report_group(group_id) ON DELETE CASCADE,
    change_key TEXT NOT NULL UNIQUE,
    old_id TEXT NOT NULL,
    new_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('quality', 'codec', 'format', 'unknown', 'line')),
    from_quality TEXT,
    to_quality TEXT,
    from_format TEXT,
    to_format TEXT,
    from_codec TEXT,
    to_codec TEXT,
    from_line TEXT,
    to_line TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_recording_change_group
    ON recording_change (group_id, id);

-- 删除分组最后一条会话时一并清理证据；删除单个片段或临时试录行时保留整组证据。
CREATE TRIGGER IF NOT EXISTS recording_report_session_deleted
AFTER DELETE ON record_session
WHEN EXISTS (
    SELECT 1 FROM recording_report_group
     WHERE group_id = COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
)
BEGIN
    DELETE FROM recording_report_group
     WHERE group_id = COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
       AND NOT EXISTS (
           SELECT 1 FROM record_session
            WHERE COALESCE(NULLIF(group_id, ''), id) =
                  COALESCE(NULLIF(OLD.group_id, ''), OLD.id)
       );
END;
";

/// 新录制的正式会话登记证据组；旧历史不调用这里，因此仍返回 `null`。
#[derive(Clone, Debug)]
pub(crate) struct RecordingInterruption {
    pub(crate) group_id: String,
    pub(crate) room_id: String,
    pub(crate) session_id: String,
    pub(crate) task_id: Option<String>,
    pub(crate) process_seq: i64,
    pub(crate) started_at: i64,
    pub(crate) waited_proxy: bool,
    pub(crate) line_changed: bool,
    pub(crate) from_quality: Option<String>,
    pub(crate) from_format: Option<String>,
    pub(crate) from_codec: Option<String>,
    pub(crate) from_line: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordingChange {
    pub(crate) group_id: String,
    pub(crate) change_key: String,
    pub(crate) old_id: String,
    pub(crate) new_id: String,
    pub(crate) reason: String,
    pub(crate) from_quality: Option<String>,
    pub(crate) to_quality: Option<String>,
    pub(crate) from_format: Option<String>,
    pub(crate) to_format: Option<String>,
    pub(crate) from_codec: Option<String>,
    pub(crate) to_codec: Option<String>,
    pub(crate) from_line: Option<String>,
    pub(crate) to_line: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordingRecovery {
    pub(crate) early_media: bool,
    pub(crate) event_id: Option<i64>,
    pub(crate) group_id: String,
    pub(crate) event_session_id: String,
    pub(crate) process_seq: i64,
    pub(crate) recovered_session_id: String,
    pub(crate) recovered_at: i64,
    /// `Some([])` 表示有证据证明接回覆盖完整；`Some(ranges)` 是可靠缺口区间；
    /// `None` 表示没有足够证据，既不算 0 也不按断线时长猜测。
    pub(crate) gap_ranges: Option<Vec<(i64, i64)>>,
    pub(crate) line_changed: bool,
}

fn normalize_ranges(ranges: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut sorted: Vec<(i64, i64)> = ranges
        .iter()
        .filter_map(|&(start, end)| {
            let (start, end) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            let start = start.max(0);
            (end > start).then_some((start, end))
        })
        .collect();
    sorted.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn union_ms(ranges: &[(i64, i64)]) -> i64 {
    normalize_ranges(ranges)
        .into_iter()
        .fold(0i64, |total, (start, end)| {
            total.saturating_add(end.saturating_sub(start))
        })
}

fn valid_reason(reason: &str) -> bool {
    matches!(reason, "quality" | "codec" | "format" | "unknown" | "line")
}

fn ensure_group_in(conn: &Connection, group_id: &str, room_id: &str) -> Result<(), AppError> {
    let group_id = group_id.trim();
    if group_id.is_empty() {
        return Err(AppError::User("录制组标识无效".into()));
    }
    let room_id = room_id.trim();
    let room_id = if room_id.is_empty() {
        conn.query_row(
            "SELECT COALESCE(
                (SELECT room_id FROM record_session
                  WHERE COALESCE(NULLIF(group_id, ''), id) = ?1 LIMIT 1), '')",
            params![group_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(db_err)?
    } else {
        room_id.to_string()
    };
    let now = now_ts();
    conn.execute(
        "INSERT OR IGNORE INTO recording_report_group
            (group_id, room_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3)",
        params![group_id, room_id, now],
    )
    .map_err(db_err)?;
    conn.execute(
        "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
        params![group_id, now],
    )
    .map_err(db_err)?;
    Ok(())
}

impl Db {
    /// 建表并安装分组清理触发器；可重复执行，由打开数据库流程调用。
    pub(crate) fn save_recording_gaps(
        &self,
        session: &str,
        ranges: &[(i64, i64)],
    ) -> Result<(), AppError> {
        let total = union_ms(ranges);
        if total > 0 {
            self.lock()
                .execute(
                    "INSERT INTO recording_gap_evidence (session_id,group_id,gap_ms)
                 SELECT s.id,r.group_id,?2 FROM record_session s
                 JOIN recording_report_group r ON r.group_id=COALESCE(s.group_id,s.id) WHERE s.id=?1
                 ON CONFLICT(session_id) DO UPDATE SET gap_ms=excluded.gap_ms",
                    params![session, total],
                )
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub(crate) fn init_recording_report(&self) -> Result<(), AppError> {
        self.lock().execute_batch(SCHEMA).map_err(db_err)
    }

    /// 新正式录制开始时登记证据组，具备“无事件”的可信起点。
    pub(crate) fn begin_recording_report(
        &self,
        group_id: &str,
        room_id: &str,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        ensure_group_in(&conn, group_id, room_id)
    }

    /// 记录一次实际意外中断；同一旧采集会话与进程序号只登记一次，多次重试复用原事件。
    pub(crate) fn record_recording_interruption(
        &self,
        event: &RecordingInterruption,
    ) -> Result<i64, AppError> {
        if event.session_id.trim().is_empty() || event.process_seq <= 0 {
            return Err(AppError::User("录制中断事件标识无效".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        ensure_group_in(&tx, &event.group_id, &event.room_id)?;
        let now = now_ts();
        let started_at = if event.started_at > 0 {
            event.started_at
        } else {
            now
        };
        tx.execute(
            "INSERT OR IGNORE INTO recording_interruption (
                group_id, room_id, session_id, task_id, process_seq, started_at,
                waited_proxy, line_changed, from_quality, from_format, from_codec,
                from_line, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                event.group_id.trim(),
                event.room_id.trim(),
                event.session_id.trim(),
                event.task_id.as_deref(),
                event.process_seq,
                started_at,
                event.waited_proxy as i64,
                event.line_changed as i64,
                event.from_quality.as_deref(),
                event.from_format.as_deref(),
                event.from_codec.as_deref(),
                event.from_line.as_deref(),
                now,
            ],
        )
        .map_err(db_err)?;
        let id = tx
            .query_row(
                "SELECT id FROM recording_interruption
                  WHERE session_id = ?1 AND process_seq = ?2",
                params![event.session_id.trim(), event.process_seq],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(id)
    }

    /// 实际确认有效新增后登记接回并沿用原中断事件；无证据时不写入 0 或推测值。
    pub(crate) fn recover_recording_interruption(
        &self,
        recovery: &RecordingRecovery,
    ) -> Result<(), AppError> {
        if recovery.group_id.trim().is_empty() {
            return Err(AppError::User("录制组标识无效".into()));
        }
        let recovered_at = if recovery.recovered_at > 0 {
            recovery.recovered_at
        } else {
            now_ts()
        };
        let evidence = recovery.gap_ranges.as_ref().map(|ranges| {
            let merged = normalize_ranges(ranges);
            let gap_ms = union_ms(&merged);
            (
                gap_ms,
                serde_json::to_string(&merged).unwrap_or_else(|_| "[]".into()),
            )
        });
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let changed = if let Some(event_id) = recovery.event_id {
            if let Some((gap_ms, gap_ranges)) = evidence.as_ref() {
                tx.execute(
                    "UPDATE recording_interruption
                        SET recovered_at = ?2,
                            ended_at = COALESCE(ended_at, ?2),
                            recovered_session_id = ?3,
                            line_changed = CASE WHEN ?4 = 1 THEN 1 ELSE line_changed END,
                            gap_known = 1, gap_ms = ?5, gap_ranges = ?6
                      WHERE id = ?1 AND group_id = ?7 AND recovered_at IS NULL",
                    params![
                        event_id,
                        recovered_at,
                        recovery.recovered_session_id,
                        recovery.line_changed as i64,
                        gap_ms,
                        gap_ranges,
                        recovery.group_id.trim(),
                    ],
                )
                .map_err(db_err)?
            } else {
                tx.execute(
                    "UPDATE recording_interruption
                        SET recovered_at = ?2,
                            ended_at = COALESCE(ended_at, ?2),
                            recovered_session_id = ?3,
                            line_changed = CASE WHEN ?4 = 1 THEN 1 ELSE line_changed END
                      WHERE id = ?1 AND group_id = ?5 AND recovered_at IS NULL",
                    params![
                        event_id,
                        recovered_at,
                        recovery.recovered_session_id,
                        recovery.line_changed as i64,
                        recovery.group_id.trim(),
                    ],
                )
                .map_err(db_err)?
            }
        } else if let Some((gap_ms, gap_ranges)) = evidence.as_ref() {
            tx.execute(
                "UPDATE recording_interruption
                    SET recovered_at = ?4,
                        ended_at = COALESCE(ended_at, ?4),
                        recovered_session_id = ?5,
                        line_changed = CASE WHEN ?6 = 1 THEN 1 ELSE line_changed END,
                        gap_known = 1, gap_ms = ?7, gap_ranges = ?8
                  WHERE group_id = ?1 AND session_id = ?2 AND process_seq = ?3
                    AND recovered_at IS NULL",
                params![
                    recovery.group_id.trim(),
                    recovery.event_session_id,
                    recovery.process_seq,
                    recovered_at,
                    recovery.recovered_session_id,
                    recovery.line_changed as i64,
                    gap_ms,
                    gap_ranges,
                ],
            )
            .map_err(db_err)?
        } else {
            tx.execute(
                "UPDATE recording_interruption
                    SET recovered_at = ?4,
                        ended_at = COALESCE(ended_at, ?4),
                        recovered_session_id = ?5,
                        line_changed = CASE WHEN ?6 = 1 THEN 1 ELSE line_changed END
                  WHERE group_id = ?1 AND session_id = ?2 AND process_seq = ?3
                    AND recovered_at IS NULL",
                params![
                    recovery.group_id.trim(),
                    recovery.event_session_id,
                    recovery.process_seq,
                    recovered_at,
                    recovery.recovered_session_id,
                    recovery.line_changed as i64,
                ],
            )
            .map_err(db_err)?
        };
        if changed > 0 {
            tx.execute(
                "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
                params![recovery.group_id.trim(), recovered_at],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 记录两段正式采集之间的实际变化；同一次交接重复提交保持幂等。
    pub(crate) fn record_recording_change(&self, change: &RecordingChange) -> Result<(), AppError> {
        if change.group_id.trim().is_empty()
            || change.old_id.trim().is_empty()
            || change.new_id.trim().is_empty()
            || change.old_id == change.new_id
        {
            return Err(AppError::User("录制来源变化标识无效".into()));
        }
        if change.change_key.trim().is_empty() {
            return Err(AppError::User("录制来源变化去重键无效".into()));
        }
        if !valid_reason(&change.reason) {
            return Err(AppError::User("录制来源变化原因无效".into()));
        }
        let now = now_ts();
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        ensure_group_in(&tx, &change.group_id, "")?;
        tx.execute(
            "INSERT INTO recording_change (
                group_id, change_key, old_id, new_id, reason,
                from_quality, to_quality, from_format, to_format,
                from_codec, to_codec, from_line, to_line, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(change_key) DO UPDATE SET
                group_id = excluded.group_id,
                old_id = excluded.old_id,
                new_id = excluded.new_id,
                reason = excluded.reason,
                from_quality = excluded.from_quality,
                to_quality = excluded.to_quality,
                from_format = excluded.from_format,
                to_format = excluded.to_format,
                from_codec = excluded.from_codec,
                to_codec = excluded.to_codec,
                from_line = excluded.from_line,
                to_line = excluded.to_line",
            params![
                change.group_id.trim(),
                change.change_key.trim(),
                change.old_id.trim(),
                change.new_id.trim(),
                change.reason,
                change.from_quality.as_deref(),
                change.to_quality.as_deref(),
                change.from_format.as_deref(),
                change.to_format.as_deref(),
                change.from_codec.as_deref(),
                change.to_codec.as_deref(),
                change.from_line.as_deref(),
                change.to_line.as_deref(),
                now,
            ],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 采集最终结束时补齐仍未接回事件的退出时间；不改接回状态或缺口证据。
    pub(crate) fn finish_recording_report_interruptions(
        &self,
        group_id: &str,
        ended_at: i64,
    ) -> Result<(), AppError> {
        if group_id.trim().is_empty() {
            return Ok(());
        }
        let ended_at = if ended_at > 0 { ended_at } else { now_ts() };
        let conn = self.lock();
        conn.execute(
            "UPDATE recording_interruption
                SET ended_at = COALESCE(ended_at, ?2)
              WHERE group_id = ?1 AND recovered_at IS NULL",
            params![group_id.trim(), ended_at],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// 按录制组汇总：有证据组返回固定 JSON，旧库无证据或组不存在返回 `null`。
    pub fn recording_report(&self, group_id: &str) -> Result<Value, AppError> {
        let requested = group_id.trim();
        if requested.is_empty() {
            return Ok(Value::Null);
        }
        let conn = self.lock();
        let direct: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM recording_report_group WHERE group_id = ?1)",
                params![requested],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db_err)?
            != 0;
        let group = if direct {
            requested.to_string()
        } else {
            let resolved: Option<String> = conn
                .query_row(
                    "SELECT rr.group_id
                       FROM record_session s
                       JOIN recording_report_group rr
                         ON rr.group_id = COALESCE(NULLIF(s.group_id, ''), s.id)
                      WHERE s.id = ?1",
                    params![requested],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(group) = resolved else {
                return Ok(Value::Null);
            };
            group
        };

        let mut interruptions = 0i64;
        let mut recovered = 0i64;
        let mut possible_gap = false;
        let mut known_gaps = false;
        let mut gap_ranges: Vec<(i64, i64)> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT recovered_at, gap_known, gap_ms, gap_ranges
                       FROM recording_interruption
                      WHERE group_id = ?1
                      ORDER BY id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![group], |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (recovered_at, gap_known, gap_ms, raw_ranges) = row.map_err(db_err)?;
                interruptions = interruptions.saturating_add(1);
                if recovered_at.is_some() {
                    recovered = recovered.saturating_add(1);
                } else {
                    possible_gap = true;
                }
                if gap_known == 0 {
                    possible_gap = true;
                } else {
                    known_gaps = true;
                    let parsed: Vec<(i64, i64)> =
                        serde_json::from_str(&raw_ranges).unwrap_or_default();
                    if parsed.is_empty() && gap_ms > 0 {
                        gap_ranges.push((0, gap_ms));
                    } else {
                        gap_ranges.extend(parsed);
                    }
                    if gap_ms > 0 {
                        possible_gap = true;
                    }
                }
            }
        }
        let verified: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(gap_ms), 0) FROM recording_gap_evidence
                  WHERE group_id = ?1",
                [&group],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if verified > 0 {
            possible_gap = true;
        }
        let confirmed_gap_ms =
            (known_gaps || verified > 0).then(|| union_ms(&gap_ranges).saturating_add(verified));

        let mut changes = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT old_id, new_id, reason,
                            from_quality, to_quality,
                            from_format, to_format,
                            from_codec, to_codec,
                            from_line, to_line
                       FROM recording_change
                      WHERE group_id = ?1
                      ORDER BY id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![group], |row| {
                    Ok(json!({
                        "oldId": row.get::<_, String>(0)?,
                        "newId": row.get::<_, String>(1)?,
                        "reason": row.get::<_, String>(2)?,
                        "fromQuality": row.get::<_, Option<String>>(3)?,
                        "toQuality": row.get::<_, Option<String>>(4)?,
                        "fromFormat": row.get::<_, Option<String>>(5)?,
                        "toFormat": row.get::<_, Option<String>>(6)?,
                        "fromCodec": row.get::<_, Option<String>>(7)?,
                        "toCodec": row.get::<_, Option<String>>(8)?,
                        "fromLine": row.get::<_, Option<String>>(9)?,
                        "toLine": row.get::<_, Option<String>>(10)?,
                    }))
                })
                .map_err(db_err)?;
            for row in rows {
                changes.push(row.map_err(db_err)?);
            }
        }

        Ok(json!({
            "interruptions": interruptions,
            "recovered": recovered,
            "possibleGap": possible_gap,
            "confirmedGapMs": confirmed_gap_ms,
            "changes": changes,
        }))
    }
}

/// 启动恢复把崩溃遗留的 recording 行收口时，若该组已有新证据且没有未接回事件，
/// 记一次未接回中断；不猜测时长，不补造缺口证据。
pub(super) fn record_orphan_interruption(
    conn: &Connection,
    session_id: &str,
    ended_at: i64,
) -> Result<(), AppError> {
    let group: Option<String> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(group_id, ''), id)
               FROM record_session WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let Some(group) = group else {
        return Ok(());
    };
    let has_report: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recording_report_group WHERE group_id = ?1)",
            params![group],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?
        != 0;
    if !has_report {
        return Ok(());
    }
    let open: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recording_interruption
                            WHERE group_id = ?1 AND recovered_at IS NULL)",
            params![group],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_err)?
        != 0;
    if open {
        return Ok(());
    }
    let (room_id, quality, line): (String, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT room_id, quality, line FROM record_session WHERE id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or_default();
    let now = now_ts();
    let started = if ended_at > 0 { ended_at } else { now };
    conn.execute(
        "INSERT OR IGNORE INTO recording_interruption (
            group_id, room_id, session_id, task_id, process_seq, started_at, ended_at,
            waited_proxy, line_changed, from_quality, from_line, created_at
         ) VALUES (?1, ?2, ?3, NULL, -1, ?4, ?4, 0, 0, ?5, ?6, ?7)",
        params![group, room_id, session_id, started, quality, line, now],
    )
    .map_err(db_err)?;
    conn.execute(
        "UPDATE recording_report_group SET updated_at = ?2 WHERE group_id = ?1",
        params![group, now],
    )
    .map_err(db_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn memory_db() -> Db {
        Db::open(Path::new(":memory:")).expect("打开内存库失败")
    }

    fn seed_session(db: &Db, id: &str, group: Option<&str>) {
        db.exec_batch_for_test(&format!(
            "INSERT OR IGNORE INTO room (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
             VALUES ('r1', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '标题', 0, 0);
             INSERT INTO record_session
                (id, room_id, started_at, status, file_path, file_size, duration_ms,
                 quality, line, group_id, clip_index)
             VALUES ('{id}', 'r1', 100, 'recording', '/tmp/{id}.flv', 0, 0,
                     '原画', '线路A', {}, 0);",
            group.map_or("NULL".to_string(), |g| format!("'{g}'"))
        ))
        .expect("播种会话失败");
    }

    #[test]
    fn legacy_history_without_evidence_is_null() {
        let db = memory_db();
        seed_session(&db, "old", None);
        assert_eq!(db.recording_report("old").unwrap(), Value::Null);
        assert_eq!(db.recording_report("missing").unwrap(), Value::Null);
    }

    #[test]
    fn interruption_dedupes_retries_and_does_not_guess_gap() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let event = |seq| RecordingInterruption {
            group_id: "s1".into(),
            room_id: "r1".into(),
            session_id: "s1".into(),
            task_id: None,
            process_seq: seq,
            started_at: 120,
            waited_proxy: false,
            line_changed: false,
            from_quality: Some("原画".into()),
            from_format: Some("flv".into()),
            from_codec: Some("h264".into()),
            from_line: Some("线路A".into()),
        };
        let id1 = db.record_recording_interruption(&event(1)).unwrap();
        let id2 = db.record_recording_interruption(&event(1)).unwrap();
        assert_eq!(id1, id2, "同会话同进程序号多次登记必须复用事件");
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 0);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], Value::Null);
        assert_eq!(report["changes"], json!([]));

        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(id1),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 1,
            recovered_session_id: "s1".into(),
            recovered_at: 180,
            gap_ranges: None,
            line_changed: false,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 1);
        assert_eq!(
            report["possibleGap"], true,
            "接回本身不能证明没有缺失，没有证据时不报无缺失"
        );
        assert_eq!(report["confirmedGapMs"], Value::Null);

        // 接回后再录到新内容并再次中断，记为第二次。
        db.record_recording_interruption(&event(2)).unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 1);
    }

    #[test]
    fn explicit_coverage_and_gap_ranges_are_unioned_without_duration_guess() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let record = |seq| {
            db.record_recording_interruption(&RecordingInterruption {
                group_id: "s1".into(),
                room_id: "r1".into(),
                session_id: "s1".into(),
                task_id: None,
                process_seq: seq,
                started_at: 100,
                waited_proxy: true,
                line_changed: false,
                from_quality: None,
                from_format: None,
                from_codec: None,
                from_line: None,
            })
            .unwrap()
        };
        let first = record(1);
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(first),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 1,
            recovered_session_id: "s1".into(),
            recovered_at: 150,
            gap_ranges: Some(vec![(0, 2_000), (1_000, 3_000), (5_000, 5_500)]),
            line_changed: true,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], 3_500, "重叠区间只计一次");

        // 明确证明完整覆盖（空区间集合）后，才显示无缺失与 0。
        let second = record(2);
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(second),
            group_id: "s1".into(),
            event_session_id: "s1".into(),
            process_seq: 2,
            recovered_session_id: "s1".into(),
            recovered_at: 300,
            gap_ranges: Some(vec![]),
            line_changed: false,
        })
        .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 2);
        assert_eq!(
            report["possibleGap"], true,
            "仍有一处已确认缺口，不能声称全部无缺失"
        );
        assert_eq!(report["confirmedGapMs"], 3_500);

        seed_session(&db, "s2", Some("s2"));
        db.begin_recording_report("s2", "r1").unwrap();
        let clean = db
            .record_recording_interruption(&RecordingInterruption {
                group_id: "s2".into(),
                room_id: "r1".into(),
                session_id: "s2".into(),
                task_id: None,
                process_seq: 1,
                started_at: 100,
                waited_proxy: false,
                line_changed: false,
                from_quality: None,
                from_format: None,
                from_codec: None,
                from_line: None,
            })
            .unwrap();
        db.recover_recording_interruption(&RecordingRecovery {
            early_media: false,
            event_id: Some(clean),
            group_id: "s2".into(),
            event_session_id: "s2".into(),
            process_seq: 1,
            recovered_session_id: "s2".into(),
            recovered_at: 150,
            gap_ranges: Some(vec![]),
            line_changed: false,
        })
        .unwrap();
        let report = db.recording_report("s2").unwrap();
        assert_eq!(report["recovered"], 1);
        assert_eq!(report["possibleGap"], false);
        assert_eq!(report["confirmedGapMs"], 0);
    }

    #[test]
    fn changes_are_ordered_idempotent_and_cleanup_follows_group_deletion() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        let change = |old: &str, new: &str, reason: &str| RecordingChange {
            group_id: "s1".into(),
            change_key: format!("handoff:{old}:{new}"),
            old_id: old.into(),
            new_id: new.into(),
            reason: reason.into(),
            from_quality: Some("超清".into()),
            to_quality: Some("超清".into()),
            from_format: Some("flv".into()),
            to_format: Some("ts".into()),
            from_codec: Some("h264".into()),
            to_codec: Some("h264".into()),
            from_line: Some("线路A".into()),
            to_line: Some("线路B".into()),
        };
        db.record_recording_change(&change("s1", "s2", "format"))
            .unwrap();
        db.record_recording_change(&change("s1", "s2", "format"))
            .unwrap();
        let report = db.recording_report("s1").unwrap();
        let changes = report["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["oldId"], "s1");
        assert_eq!(changes[0]["newId"], "s2");
        assert_eq!(changes[0]["reason"], "format");
        assert_eq!(changes[0]["fromQuality"], "超清");
        assert_eq!(changes[0]["toQuality"], "超清");
        assert_eq!(changes[0]["fromFormat"], "flv");
        assert_eq!(changes[0]["toFormat"], "ts");
        assert_eq!(changes[0]["fromCodec"], "h264");
        assert_eq!(changes[0]["toCodec"], "h264");
        assert_eq!(changes[0]["fromLine"], "线路A");
        assert_eq!(changes[0]["toLine"], "线路B");

        // 删除单个会话后整组证据一并清理；重复删除不报错。
        db.delete_session("s1").unwrap();
        assert_eq!(db.recording_report("s1").unwrap(), Value::Null);
        let rows: i64 = db
            .lock()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM recording_change)
                      + (SELECT COUNT(*) FROM recording_report_group)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);

        // 旧库历史没有证据，删除不影响。
        seed_session(&db, "legacy", None);
        db.delete_session("legacy").unwrap();
        assert_eq!(db.recording_report("legacy").unwrap(), Value::Null);
    }

    #[test]
    fn reported_verified_gap_evidence_is_unioned_and_marks_possible_gap() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        db.save_recording_gaps("s1", &[(0, 1_000), (500, 3_000), (5_000, 5_500)])
            .unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["confirmedGapMs"], 3_500);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["interruptions"], 0);
    }

    #[test]
    fn crash_recovery_records_unrecovered_interruption_once() {
        let db = memory_db();
        seed_session(&db, "s1", Some("s1"));
        db.begin_recording_report("s1", "r1").unwrap();
        db.close_orphan_sessions(&Default::default()).unwrap();
        let report = db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 0);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], Value::Null);

        // 未登记证据的旧会话崩溃收口不补造报告。
        seed_session(&db, "old", None);
        db.close_orphan_sessions(&Default::default()).unwrap();
        assert_eq!(db.recording_report("old").unwrap(), Value::Null);
    }
}
