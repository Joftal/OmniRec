//! 只在未交付的同档来源交接期间存在。已登记的合并关系随代表录像清理。
use super::{db_err, Db};
use crate::error::AppError;
use rusqlite::params;
use serde_json::{Map, Value};

impl Db {
    pub(super) fn init_delivery_journal(&self) -> Result<(), AppError> {
        self.lock()
            .execute_batch(
                "
        CREATE TABLE IF NOT EXISTS source_pending(
          id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE RESTRICT,
          group_id TEXT NOT NULL, next_id TEXT NOT NULL,
          receipt TEXT
        );
        CREATE TABLE IF NOT EXISTS source_joined(
          id TEXT PRIMARY KEY, head TEXT NOT NULL REFERENCES record_session(id) ON DELETE CASCADE,
          group_id TEXT NOT NULL,next_id TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_source_joined_group ON source_joined(group_id);
        CREATE TABLE IF NOT EXISTS source_workspace(
          id TEXT PRIMARY KEY REFERENCES source_pending(id) ON DELETE CASCADE,
          path TEXT NOT NULL, nonce TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_source_pending_group ON source_pending(group_id);
        CREATE TABLE IF NOT EXISTS source_retained(
          head TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
          group_id TEXT NOT NULL, kept INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_source_retained_group ON source_retained(group_id);",
            )
            .map_err(db_err)
    }
    pub(crate) fn wait_delivery(&self, id: &str, next: &str) -> Result<(), AppError> {
        let n = self
            .lock()
            .execute(
                "INSERT INTO source_pending(id,group_id,next_id)
            SELECT old_root,group_id,new_root FROM clip_link WHERE old_root=?1 AND new_root=?2
            AND old_tail IS NULL",
                params![id, next],
            )
            .map_err(db_err)?;
        if n != 1 {
            return Err(AppError::Db("缺少相邻录像交接记录".into()));
        }
        Ok(())
    }
    pub(crate) fn register_workspace(
        &self,
        id: &str,
        path: &str,
        nonce: &str,
    ) -> Result<(), AppError> {
        self.lock()
            .execute(
                "INSERT INTO source_workspace(id,path,nonce) VALUES(?1,?2,?3)",
                params![id, path, nonce],
            )
            .map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn delivery_workspace(
        &self,
        id: &str,
    ) -> Result<Option<(String, String)>, AppError> {
        use rusqlite::OptionalExtension;
        self.lock()
            .query_row(
                "SELECT path,nonce FROM source_workspace WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)
    }
    pub(crate) fn seal_delivery(&self, id: &str, receipt: &str) -> Result<(), AppError> {
        if self
            .lock()
            .execute(
                "UPDATE source_pending SET receipt=?2 WHERE id=?1 AND receipt IS NULL",
                params![id, receipt],
            )
            .map_err(db_err)?
            != 1
        {
            return Err(AppError::Db("录像交接已变化".into()));
        }
        Ok(())
    }
    pub(crate) fn delivery_receipts(&self) -> Result<Vec<(String, Option<String>)>, AppError> {
        let conn = self.lock();
        let mut s = conn
            .prepare("SELECT id,receipt FROM source_pending ORDER BY receipt IS NULL")
            .map_err(db_err)?;
        let rows = s
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }
    pub(crate) fn pending_members(&self, head: &str) -> Result<Vec<String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "WITH RECURSIVE chain(id) AS (SELECT ?1 UNION
            SELECT s.next_id FROM source_pending s JOIN chain c ON s.id=c.id)
            SELECT id FROM chain",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map([head], |r| r.get(0)).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }
    pub(crate) fn end_delivery(&self, ids: &[String], joined: bool) -> Result<(), AppError> {
        self.close_delivery(ids, joined, 0)
    }
    pub(crate) fn close_delivery(
        &self,
        ids: &[String],
        joined: bool,
        kept: usize,
    ) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        if joined && kept > 0 {
            tx.execute(
                "INSERT OR IGNORE INTO source_retained(head,group_id,kept)
                SELECT id,group_id,?2 FROM source_pending WHERE id=?1",
                params![ids[0], kept as i64],
            )
            .map_err(db_err)?;
        }
        for id in ids {
            if joined {
                tx.execute(
                    "INSERT OR IGNORE INTO source_joined(id,head,group_id,next_id)
                    SELECT id,?2,group_id,next_id FROM source_pending WHERE id=?1",
                    params![id, &ids[0]],
                )
                .map_err(db_err)?;
            }
            tx.execute("DELETE FROM source_pending WHERE id=?1", [id])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }
    pub(crate) fn annotate_delivery(
        &self,
        group: &str,
        obj: &mut Map<String, Value>,
    ) -> Result<(), AppError> {
        let conn = self.lock();
        let mut s = conn
            .prepare(
                "SELECT id,next_id,'pending' FROM source_pending WHERE group_id=?1
            UNION ALL SELECT id,next_id,'joined' FROM source_joined WHERE group_id=?1
            UNION ALL SELECT c.old_id,c.new_id,'separate' FROM recording_change c
              JOIN record_session a ON a.id=c.old_id
              JOIN record_session b ON b.id=c.new_id
              WHERE c.group_id=?1 AND a.status='finished' AND b.status='finished'
              AND a.file_size>0 AND b.file_size>0",
            )
            .map_err(db_err)?;
        let mut rows = s.query([group]).map_err(db_err)?;
        let mut pending = false;
        while let Some(row) = rows.next().map_err(db_err)? {
            let old: String = row.get(0).map_err(db_err)?;
            let new: String = row.get(1).map_err(db_err)?;
            let state: String = row.get(2).map_err(db_err)?;
            pending |= state == "pending";
            if let Some(changes) = obj.get_mut("changes").and_then(Value::as_array_mut) {
                for change in changes {
                    if change["oldId"] == old && change["newId"] == new {
                        change["delivery"] = state.clone().into();
                    }
                }
            }
        }
        let kept: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(kept),0) FROM source_retained WHERE group_id=?1",
                [group],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if kept > 0 {
            obj.insert("retainedJoins".into(), kept.into());
        }
        obj.insert("pendingDelivery".into(), pending.into());
        Ok(())
    }
}
