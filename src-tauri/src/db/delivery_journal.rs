//! 只在未交付的同档来源交接期间存在。已登记的合并关系随代表录像清理。
use super::{db_err, Db};
use crate::error::AppError;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 交界或片内重复最终保留原因分类统计。
///
/// `total` 为最终保留总处数；`chat`、`overlap`、`cut` 仅记录后端已确认原因的处数，
/// 差额 `total - chat - overlap - cut` 为未分类或旧无分类记录。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RetainedCounts {
    #[serde(default)]
    pub(crate) total: usize,
    #[serde(default)]
    pub(crate) chat: usize,
    #[serde(default)]
    pub(crate) overlap: usize,
    #[serde(default)]
    pub(crate) cut: usize,
}

impl RetainedCounts {
    pub(crate) fn from_legacy(total: usize) -> Self {
        Self {
            total,
            chat: 0,
            overlap: 0,
            cut: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts(chat: usize, overlap: usize, cut: usize, unclassified: usize) -> Self {
        Self {
            total: chat
                .saturating_add(overlap)
                .saturating_add(cut)
                .saturating_add(unclassified),
            chat,
            overlap,
            cut,
        }
    }

    pub(crate) fn normalized(self) -> Self {
        let classified = self
            .chat
            .saturating_add(self.overlap)
            .saturating_add(self.cut);
        Self {
            total: self.total.max(classified),
            chat: self.chat,
            overlap: self.overlap,
            cut: self.cut,
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.normalized().total == 0
    }

    pub(crate) fn has_classification(self) -> bool {
        self.chat > 0 || self.overlap > 0 || self.cut > 0
    }

    pub(crate) fn unclassified(self) -> usize {
        let normalized = self.normalized();
        let classified = normalized
            .chat
            .saturating_add(normalized.overlap)
            .saturating_add(normalized.cut);
        normalized.total.saturating_sub(classified)
    }

    pub(crate) fn add_chat(&mut self, count: usize) {
        self.chat = self.chat.saturating_add(count);
        self.total = self.total.saturating_add(count);
    }

    pub(crate) fn add_overlap(&mut self, count: usize) {
        self.overlap = self.overlap.saturating_add(count);
        self.total = self.total.saturating_add(count);
    }

    pub(crate) fn add_cut(&mut self, count: usize) {
        self.cut = self.cut.saturating_add(count);
        self.total = self.total.saturating_add(count);
    }

    pub(crate) fn add_unclassified(&mut self, count: usize) {
        self.total = self.total.saturating_add(count);
    }
}

fn ensure_source_retained_columns(conn: &rusqlite::Connection) -> Result<(), AppError> {
    let mut existing = std::collections::HashSet::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(source_retained)")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(db_err)?;
    for row in rows {
        existing.insert(row.map_err(db_err)?);
    }
    for col in ["chat", "overlap", "cut"] {
        if !existing.contains(col) {
            conn.execute(
                &format!("ALTER TABLE source_retained ADD COLUMN {col} INTEGER"),
                [],
            )
            .map_err(db_err)?;
        }
    }
    Ok(())
}

fn db_classification_values(counts: RetainedCounts) -> (Option<i64>, Option<i64>, Option<i64>) {
    if counts.has_classification() {
        (
            Some(counts.chat.min(i64::MAX as usize) as i64),
            Some(counts.overlap.min(i64::MAX as usize) as i64),
            Some(counts.cut.min(i64::MAX as usize) as i64),
        )
    } else {
        (None, None, None)
    }
}

impl Db {
    pub(super) fn init_delivery_journal(&self) -> Result<(), AppError> {
        let conn = self.lock();
        conn.execute_batch(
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
          group_id TEXT NOT NULL, kept INTEGER NOT NULL,
          chat INTEGER, overlap INTEGER, cut INTEGER);
        CREATE INDEX IF NOT EXISTS idx_source_retained_group ON source_retained(group_id);
        CREATE TABLE IF NOT EXISTS session_retained(
          session_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
          total INTEGER NOT NULL CHECK (total >= 0),
          chat INTEGER, overlap INTEGER, cut INTEGER);",
        )
        .map_err(db_err)?;
        ensure_source_retained_columns(&conn)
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
        self.close_delivery_classified(ids, joined, RetainedCounts::from_legacy(kept))
    }
    pub(crate) fn close_delivery_classified(
        &self,
        ids: &[String],
        joined: bool,
        counts: RetainedCounts,
    ) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let counts = counts.normalized();
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        if joined && counts.total > 0 {
            let (chat, overlap, cut) = db_classification_values(counts);
            tx.execute(
                "INSERT OR IGNORE INTO source_retained(head,group_id,kept,chat,overlap,cut)
                SELECT id,group_id,?2,?3,?4,?5 FROM source_pending WHERE id=?1",
                params![
                    ids[0],
                    counts.total.min(i64::MAX as usize) as i64,
                    chat,
                    overlap,
                    cut
                ],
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
    pub(crate) fn record_session_retained(
        &self,
        session_id: &str,
        counts: RetainedCounts,
    ) -> Result<(), AppError> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(());
        }
        let counts = counts.normalized();
        let conn = self.lock();
        if counts.total == 0 {
            conn.execute(
                "DELETE FROM session_retained WHERE session_id=?1",
                [session_id],
            )
            .map_err(db_err)?;
            return Ok(());
        }
        let (chat, overlap, cut) = db_classification_values(counts);
        conn.execute(
            "INSERT INTO session_retained(session_id,total,chat,overlap,cut)
            VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(session_id) DO UPDATE SET
              total=excluded.total,
              chat=excluded.chat,
              overlap=excluded.overlap,
              cut=excluded.cut",
            params![
                session_id,
                counts.total.min(i64::MAX as usize) as i64,
                chat,
                overlap,
                cut
            ],
        )
        .map_err(db_err)?;
        Ok(())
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
              WHERE c.group_id=?1 AND c.old_id!=c.new_id
              AND a.status='finished' AND b.status='finished'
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
        let (total, chat, overlap, cut, classified_rows): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                    COALESCE(SUM(kept),0),
                    COALESCE(SUM(chat),0),
                    COALESCE(SUM(overlap),0),
                    COALESCE(SUM(cut),0),
                    COALESCE(SUM(CASE
                        WHEN chat IS NOT NULL OR overlap IS NOT NULL OR cut IS NOT NULL
                        THEN 1 ELSE 0 END),0)
                 FROM (
                    SELECT kept,chat,overlap,cut FROM source_retained WHERE group_id=?1
                    UNION ALL
                    SELECT r.total AS kept,r.chat,r.overlap,r.cut
                    FROM session_retained r
                    JOIN record_session s ON s.id=r.session_id
                    WHERE COALESCE(NULLIF(s.group_id,''),s.id)=?1
                 )",
                [group],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(db_err)?;
        if total > 0 {
            obj.insert("retainedJoins".into(), total.into());
            if classified_rows > 0 && (chat > 0 || overlap > 0 || cut > 0) {
                obj.insert("retainedChat".into(), chat.into());
                obj.insert("retainedOverlap".into(), overlap.into());
                obj.insert("retainedCut".into(), cut.into());
            }
        }
        obj.insert("pendingDelivery".into(), pending.into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn seed_finished(db: &Db, id: &str, group_id: &str) {
        db.exec_batch_for_test(&format!(
            "INSERT OR IGNORE INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r1','huya','919191','https://example.com',0,0);
             INSERT INTO record_session(id,room_id,started_at,status,file_path,file_size,group_id,clip_index)
             VALUES('{id}','r1',10,'finished','/tmp/{id}.flv',1024,'{group_id}',0);"
        ))
        .unwrap();
    }

    #[test]
    fn annotate_delivery_excludes_same_session_line_change_from_separate() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_finished(&db, "s1", "g1");
        db.exec_batch_for_test(
            "INSERT INTO recording_report_group(group_id,room_id,created_at,updated_at)
             VALUES('g1','r1',1,1);
             INSERT INTO recording_change(group_id,change_key,old_id,new_id,reason,from_line,to_line,created_at)
             VALUES('g1','same-line','s1','s1','line','腾讯云','华为云',1);",
        )
        .unwrap();
        let mut obj = json!({
            "changes": [{ "oldId": "s1", "newId": "s1", "reason": "line" }]
        })
        .as_object()
        .unwrap()
        .clone();
        db.annotate_delivery("g1", &mut obj).unwrap();
        assert!(obj["changes"][0].get("delivery").is_none());
        assert_eq!(obj["pendingDelivery"], json!(false));
    }

    #[test]
    fn annotate_delivery_distinguishes_legacy_and_classified_retained_counts() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed_finished(&db, "legacy", "g_legacy");
        db.exec_batch_for_test(
            "INSERT INTO source_retained(head,group_id,kept) VALUES('legacy','g_legacy',2);",
        )
        .unwrap();
        let mut legacy = Map::new();
        db.annotate_delivery("g_legacy", &mut legacy).unwrap();
        assert_eq!(legacy.get("retainedJoins"), Some(&json!(2)));
        assert!(!legacy.contains_key("retainedChat"));
        assert!(!legacy.contains_key("retainedOverlap"));
        assert!(!legacy.contains_key("retainedCut"));

        seed_finished(&db, "huya", "g_huya");
        let counts = RetainedCounts::from_parts(1, 2, 1, 0);
        db.record_session_retained("huya", counts).unwrap();
        // 幂等覆盖写入，不累加。
        db.record_session_retained("huya", counts).unwrap();
        let mut huya = Map::new();
        db.annotate_delivery("g_huya", &mut huya).unwrap();
        assert_eq!(huya.get("retainedJoins"), Some(&json!(4)));
        assert_eq!(huya.get("retainedChat"), Some(&json!(1)));
        assert_eq!(huya.get("retainedOverlap"), Some(&json!(2)));
        assert_eq!(huya.get("retainedCut"), Some(&json!(1)));

        // 旧无分类与新分类同组汇总时，未分类差额保留在 retainedJoins 总数中，不归因弹幕。
        seed_finished(&db, "mixed_old", "g_mixed");
        seed_finished(&db, "mixed_new", "g_mixed");
        db.exec_batch_for_test(
            "INSERT INTO source_retained(head,group_id,kept) VALUES('mixed_old','g_mixed',2);",
        )
        .unwrap();
        db.record_session_retained("mixed_new", RetainedCounts::from_parts(1, 0, 0, 0))
            .unwrap();
        let mut mixed = Map::new();
        db.annotate_delivery("g_mixed", &mut mixed).unwrap();
        assert_eq!(mixed.get("retainedJoins"), Some(&json!(3)));
        assert_eq!(mixed.get("retainedChat"), Some(&json!(1)));
        assert_eq!(mixed.get("retainedOverlap"), Some(&json!(0)));
        assert_eq!(mixed.get("retainedCut"), Some(&json!(0)));

        // 纯未分类新记录只输出总数，不输出分类字段。
        seed_finished(&db, "unclass", "g_unclass");
        db.record_session_retained("unclass", RetainedCounts::from_parts(0, 0, 0, 2))
            .unwrap();
        let mut unclass = Map::new();
        db.annotate_delivery("g_unclass", &mut unclass).unwrap();
        assert_eq!(unclass.get("retainedJoins"), Some(&json!(2)));
        assert!(!unclass.contains_key("retainedChat"));
        assert!(!unclass.contains_key("retainedOverlap"));
        assert!(!unclass.contains_key("retainedCut"));

        // 删除会话级联清理。
        db.delete_session("huya").unwrap();
        let mut after_delete = Map::new();
        db.annotate_delivery("g_huya", &mut after_delete).unwrap();
        assert!(!after_delete.contains_key("retainedJoins"));
    }

    #[test]
    fn init_delivery_journal_migrates_old_source_retained_table() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.exec_batch_for_test(
            "DROP TABLE source_retained;
             CREATE TABLE source_retained(
               head TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
               group_id TEXT NOT NULL, kept INTEGER NOT NULL);",
        )
        .unwrap();
        seed_finished(&db, "old1", "g_old");
        db.exec_batch_for_test(
            "INSERT INTO source_retained(head,group_id,kept) VALUES('old1','g_old',3);",
        )
        .unwrap();
        db.init_delivery_journal().unwrap();
        let mut obj = Map::new();
        db.annotate_delivery("g_old", &mut obj).unwrap();
        assert_eq!(obj.get("retainedJoins"), Some(&json!(3)));
        assert!(!obj.contains_key("retainedChat"));
    }
}
