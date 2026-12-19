//! 279 弹幕归档登记：每条录像至多一行，指向原始弹幕与时间依据两个受管文件。
//!
//! 正文不入库；行随录像删除级联清理。独立成表，旧库打开时直接补建，
//! 不猜测或改写旧录像记录。

use super::*;
use rusqlite::{params, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS chat_archive (
    session_id TEXT PRIMARY KEY REFERENCES record_session(id) ON DELETE CASCADE,
    raw_path TEXT,
    map_path TEXT,
    raw_size INTEGER NOT NULL DEFAULT 0 CHECK (raw_size >= 0),
    map_size INTEGER NOT NULL DEFAULT 0 CHECK (map_size >= 0),
    summary TEXT NOT NULL DEFAULT ''
);
";

/// 一条录像的弹幕归档登记；路径可缺省，大小按受管文件自身字节数记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchiveRow {
    pub raw_path: Option<String>,
    pub map_path: Option<String>,
    pub raw_size: i64,
    pub map_size: i64,
    pub summary: String,
}

impl Db {
    /// 建表并启用录像外键级联；可重复调用，由数据库打开时执行。
    pub(crate) fn init_chat_archives(&self) -> Result<(), AppError> {
        self.lock().execute_batch(SCHEMA).map_err(db_err)
    }

    /// 整行登记（存在则覆盖），保持同一录像只有一份当前归档描述。
    pub(crate) fn save_chat_archive(&self, id: &str, row: &ArchiveRow) -> Result<(), AppError> {
        if row.raw_size < 0 || row.map_size < 0 {
            return Err(AppError::User("弹幕归档大小无效".into()));
        }
        let mut guard = self.lock();
        let tx = guard.transaction().map_err(db_err)?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM record_session WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if !exists {
            return Err(AppError::User("录像不存在".into()));
        }
        tx.execute(
            "INSERT INTO chat_archive (session_id, raw_path, map_path, raw_size, map_size, summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
                raw_path = excluded.raw_path,
                map_path = excluded.map_path,
                raw_size = excluded.raw_size,
                map_size = excluded.map_size,
                summary = excluded.summary",
            params![
                id,
                row.raw_path.as_deref(),
                row.map_path.as_deref(),
                row.raw_size,
                row.map_size,
                row.summary,
            ],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn chat_archive(&self, id: &str) -> Result<Option<ArchiveRow>, AppError> {
        self.lock()
            .query_row(
                "SELECT raw_path, map_path, COALESCE(raw_size, 0), COALESCE(map_size, 0),
                        COALESCE(summary, '')
                   FROM chat_archive WHERE session_id = ?1",
                params![id],
                |row| {
                    Ok(ArchiveRow {
                        raw_path: row.get(0)?,
                        map_path: row.get(1)?,
                        raw_size: row.get(2)?,
                        map_size: row.get(3)?,
                        summary: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use std::path::Path;

    fn seed(db: &Db, id: &str, file: Option<&Path>) {
        db.lock()
            .execute_batch(
                "INSERT OR IGNORE INTO room
                    (id, platform, room_key, canonical_url, host_name, title, created_at, updated_at)
                 VALUES ('r', 'bilibili', '1', 'https://live.bilibili.com/1', '主播', '房间', 0, 0);",
            )
            .unwrap();
        db.lock()
            .execute(
                "INSERT INTO record_session (id, room_id, started_at, status, file_path)
                 VALUES (?1, 'r', 1, 'finished', ?2)",
                params![id, file.map(|p| p.to_string_lossy().into_owned())],
            )
            .unwrap();
    }

    fn row(raw: Option<&Path>, map: Option<&Path>) -> ArchiveRow {
        ArchiveRow {
            raw_path: raw.map(|p| p.to_string_lossy().into_owned()),
            map_path: map.map(|p| p.to_string_lossy().into_owned()),
            raw_size: 120,
            map_size: 45,
            summary: "{\"version\":1}".into(),
        }
    }

    #[test]
    fn round_trip_upsert_and_cascade_without_touching_other_sessions() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.init_chat_archives().unwrap();
        db.init_chat_archives().unwrap();
        seed(&db, "s", Some(Path::new("/tmp/live.mp4")));
        seed(&db, "other", Some(Path::new("/tmp/other.mp4")));

        assert!(db.chat_archive("s").unwrap().is_none());
        let first = row(
            Some(Path::new("/tmp/live.chat.raw.jsonl")),
            Some(Path::new("/tmp/live.chat.map.json")),
        );
        db.save_chat_archive("s", &first).unwrap();
        assert_eq!(db.chat_archive("s").unwrap(), Some(first.clone()));
        assert!(db.chat_archive("other").unwrap().is_none());

        let second = ArchiveRow {
            raw_path: Some("/tmp/merged.chat.raw.jsonl".into()),
            map_path: None,
            raw_size: 7,
            map_size: 0,
            summary: "partial".into(),
        };
        db.save_chat_archive("s", &second).unwrap();
        assert_eq!(db.chat_archive("s").unwrap(), Some(second));

        assert!(db.save_chat_archive("missing", &first).is_err());
        assert!(db
            .save_chat_archive(
                "s",
                &ArchiveRow {
                    raw_size: -1,
                    ..first
                }
            )
            .is_err());

        db.delete_session("s").unwrap();
        assert!(db.chat_archive("s").unwrap().is_none());
        assert!(db.get_session("other").unwrap().is_some());
    }

    #[test]
    fn legacy_database_without_archive_table_is_upgraded_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        {
            let db = Db::open(&path).unwrap();
            seed(&db, "s", Some(Path::new("/tmp/legacy.mp4")));
            db.exec_batch_for_test("DROP TABLE chat_archive;").unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert!(db.chat_archive("s").unwrap().is_none());
        let saved = row(
            Some(Path::new("/tmp/legacy.chat.raw.jsonl")),
            Some(Path::new("/tmp/legacy.chat.map.json")),
        );
        db.save_chat_archive("s", &saved).unwrap();
        assert_eq!(db.chat_archive("s").unwrap(), Some(saved));
    }

    #[test]
    fn other_session_exact_path_and_stem_references_include_archives() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.mp4");
        let raw = dir.path().join("live.chat.raw.jsonl");
        let map = dir.path().join("live.chat.map.json");
        seed(&db, "a", Some(&live));
        seed(&db, "b", Some(&dir.path().join("other.mp4")));
        db.save_chat_archive("a", &row(Some(&raw), Some(&map)))
            .unwrap();

        assert!(!db.other_session_owns_path("a", &raw).unwrap());
        assert!(!db.other_session_owns_path("a", Path::new("")).unwrap());
        assert!(!db.other_session_owns_stem("a", &live).unwrap());

        // b 的回放弹幕路径恰好等于 a 的原始归档：按精确路径保护，且 基名冲突也覆盖归档。
        db.lock()
            .execute(
                "UPDATE record_session SET danmaku_path = ?2 WHERE id = ?1",
                params!["b", raw.to_string_lossy()],
            )
            .unwrap();
        assert!(db.other_session_owns_path("a", &raw).unwrap());
        assert!(db.other_session_owns_path("b", &map).unwrap());
        assert!(db.other_session_owns_stem("a", &live).unwrap());

        // 两份录像登记同一 map 路径时双方都视其为“其他录像仍引用”。
        db.save_chat_archive("b", &row(None, Some(&map))).unwrap();
        assert!(db.other_session_owns_path("a", &map).unwrap());
        assert!(db.other_session_owns_path("b", &map).unwrap());
        assert!(db.other_session_owns_path("a", &raw).unwrap());
        assert!(db.other_session_owns_path("b", &raw).unwrap());

        // 只被本录像引用的路径不算冲突，但对其他录像成立。
        let own = dir.path().join("b-only.chat.raw.jsonl");
        db.lock()
            .execute(
                "UPDATE record_session SET burn_path = ?2 WHERE id = ?1",
                params!["b", own.to_string_lossy()],
            )
            .unwrap();
        assert!(!db.other_session_owns_path("b", &own).unwrap());
        assert!(db.other_session_owns_path("a", &own).unwrap());
    }

    #[test]
    fn media_file_and_recovery_references_are_checked_by_exact_path() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        seed(&db, "a", Some(Path::new("/tmp/a.mp4")));
        seed(&db, "b", Some(Path::new("/tmp/b.mp4")));
        let raw = Path::new("/tmp/shared.chat.raw.jsonl");
        let map = Path::new("/tmp/shared.chat.map.json");
        db.lock()
            .execute(
                "INSERT INTO media_file (session_id, path, role, size, state, created_at)
                 VALUES ('b', ?1, 'derived', 1, 'present', 0)",
                params![raw.to_string_lossy()],
            )
            .unwrap();
        db.register_recovery_copy("b", map, 1, "digest").unwrap();
        assert!(db.other_session_owns_path("a", raw).unwrap());
        assert!(db.other_session_owns_path("a", map).unwrap());
        // 大小写差异按 Windows 路径口径也视为占用，避免误删。
        assert!(db
            .other_session_owns_path("a", Path::new("/tmp/SHARED.chat.raw.jsonl"))
            .unwrap());
    }

    #[test]
    fn relocation_and_legacy_location_update_archive_paths() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        std::fs::create_dir_all(old.join("Recording")).unwrap();
        let db = Db::open(&dir.path().join("relocate.db")).unwrap();
        let old_main = old.join("Recording/clip.mp4");
        let old_raw = old.join("Recording/clip.chat.raw.jsonl");
        let old_map = old.join("Recording/clip.chat.map.json");
        seed(&db, "s", Some(&old_main));
        db.save_chat_archive("s", &row(Some(&old_raw), Some(&old_map)))
            .unwrap();
        db.set_setting("install.portable_root", &old.to_string_lossy())
            .unwrap();
        db.set_setting(
            crate::settings::KEY_MEDIA_ROOT,
            &old.join("Recording").to_string_lossy(),
        )
        .unwrap();

        db.relocate_portable_library(&new).unwrap();
        let moved = db.chat_archive("s").unwrap().unwrap();
        let new_raw = new.join("Recording/clip.chat.raw.jsonl");
        let new_map = new.join("Recording/clip.chat.map.json");
        assert_eq!(
            moved.raw_path.as_deref(),
            Some(new_raw.to_string_lossy().as_ref())
        );
        assert_eq!(
            moved.map_path.as_deref(),
            Some(new_map.to_string_lossy().as_ref())
        );
        let paths: Vec<_> = Db::media_paths(&db.lock())
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert!(paths.contains(&new_raw.to_string_lossy().into_owned()));
        assert!(paths.contains(&new_map.to_string_lossy().into_owned()));
        assert!(!paths
            .iter()
            .any(|p| p.as_str() == old_raw.to_string_lossy().as_ref()));

        // 旧相对路径在选定媒体根后也能定位并回写归档表。
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        seed(&db, "legacy", None);
        let rel_raw = root.join("legacy.chat.raw.jsonl");
        let rel_map = root.join("legacy.chat.map.json");
        std::fs::write(&rel_raw, b"raw").unwrap();
        std::fs::write(&rel_map, b"map").unwrap();
        db.save_chat_archive(
            "legacy",
            &row(
                Some(Path::new("legacy.chat.raw.jsonl")),
                Some(Path::new("legacy.chat.map.json")),
            ),
        )
        .unwrap();
        db.locate_legacy_media(&root, None).unwrap();
        let located = db.chat_archive("legacy").unwrap().unwrap();
        assert_eq!(
            located.raw_path.as_deref(),
            Some(rel_raw.to_string_lossy().as_ref())
        );
        assert_eq!(
            located.map_path.as_deref(),
            Some(rel_map.to_string_lossy().as_ref())
        );
    }
}
