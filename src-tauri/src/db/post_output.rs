use std::path::{Component, Path, PathBuf};

use omnirec_ipc::RecordSession;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use super::{db_err, Db};
use crate::error::AppError;
use crate::post::ManualPost;

#[derive(Serialize, Deserialize)]
struct Receipt {
    name: String,
    staged: String,
    beside_source: bool,
    size: i64,
    sha256: String,
    mode: String,
    action: ManualPost,
    #[serde(default)]
    video_width: Option<u32>,
    #[serde(default)]
    video_height: Option<u32>,
}

impl Db {
    pub(crate) fn has_pending_post_output(&self, id: &str) -> Result<bool, AppError> {
        self.lock()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM post_output_receipt WHERE session_id=?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(db_err)
    }

    /// 一次读取所有已登记待发布的后处理输出，任务中心据此批量判断可恢复性，
    /// 不在轮询时按片段逐条查库。
    pub(crate) fn pending_post_output_ids(&self) -> Result<Vec<String>, AppError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT session_id FROM post_output_receipt")
            .map_err(db_err)?;
        let rows = stmt.query_map([], |row| row.get(0)).map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<String>>>()
            .map_err(db_err)
    }

    #[cfg(test)]
    pub(crate) fn publish_post_output(
        &self,
        id: &str,
        action: ManualPost,
        mode: &str,
        source: &Path,
        temp: &Path,
        target: &Path,
    ) -> Result<PathBuf, AppError> {
        self.publish_post_output_with_size(id, action, mode, source, temp, target, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_post_output_with_size(
        &self,
        id: &str,
        action: ManualPost,
        mode: &str,
        source: &Path,
        temp: &Path,
        target: &Path,
        video_size: Option<(u32, u32)>,
    ) -> Result<PathBuf, AppError> {
        let session = self.post_session(id)?;
        let mut staged = tempfile::TempPath::try_from_path(temp.to_owned())?;
        let size = i64::try_from(temp.symlink_metadata()?.len())
            .map_err(|err| AppError::Internal(err.to_string()))?;
        let valid_size = video_size.filter(|&(w, h)| w > 0 && h > 0);
        let mut receipt = Receipt {
            name: String::new(),
            staged: file_name(temp)?,
            beside_source: session.source_path.as_deref().map(Path::new) == Some(source),
            size,
            sha256: crate::fsutil::file_sha256(temp)?,
            mode: mode.to_owned(),
            action,
            video_width: valid_size.map(|(w, _)| w),
            video_height: valid_size.map(|(_, h)| h),
        };
        let published = {
            let _names = crate::filename::lock_recording_names();
            let mut names = crate::post::output_candidates(target.to_owned());
            (|| -> Result<PathBuf, AppError> {
                loop {
                    let path = crate::post::next_available_output(source, &mut names)?;
                    receipt.name = file_name(&path)?;
                    let raw = serde_json::to_string(&receipt).map_err(std::io::Error::other)?;
                    self.lock()
                        .execute(
                            "INSERT INTO post_output_receipt(session_id,receipt) VALUES (?1,?2)
                         ON CONFLICT(session_id) DO UPDATE SET receipt=excluded.receipt",
                            (id, raw),
                        )
                        .map_err(db_err)?;
                    match crate::fsutil::persist_noclobber(staged, &path) {
                        Ok(()) => return Ok(path),
                        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                            staged = err.path
                        }
                        Err(err) => return Err(AppError::from_io(err.error, path)),
                    }
                }
            })()
        };
        match published {
            Ok(path) => self.register_post_output(&session, source, &path, &receipt),
            Err(err) => {
                if let Err(clear) = self.clear_post_output(id) {
                    tracing::warn!(id, %clear, "清理未发布的后处理登记单失败");
                }
                Err(err)
            }
        }
    }

    pub(crate) fn recover_pending_post_outputs(&self) -> Result<usize, AppError> {
        let ids: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT session_id FROM post_output_receipt")
                .map_err(db_err)?;
            let rows = stmt.query_map([], |row| row.get(0)).map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let mut recovered = 0usize;
        for id in ids {
            match self.recover_post_output(&id) {
                Ok(Some(_)) => recovered += 1,
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(session_id = %id, %err, "启动恢复待登记后处理成品失败，保留登记单");
                }
            }
        }
        Ok(recovered)
    }

    pub(crate) fn recover_post_output(&self, id: &str) -> Result<Option<PathBuf>, AppError> {
        let raw: Option<String> = self
            .lock()
            .query_row(
                "SELECT receipt FROM post_output_receipt WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(raw) = raw else { return Ok(None) };
        let receipt: Receipt = match serde_json::from_str(&raw) {
            Ok(receipt) => receipt,
            Err(err) => {
                tracing::warn!(
                    session_id = %id,
                    %err,
                    "后处理登记单 JSON 损坏，已清理并解除会话锁定"
                );
                self.clear_post_output(id)?;
                return Ok(None);
            }
        };
        let Some(session) = self.get_session(id)? else {
            self.clear_post_output(id)?;
            return Ok(None);
        };
        let source = if receipt.beside_source {
            &session.source_path
        } else {
            &session.file_path
        };
        let source = source
            .as_deref()
            .map(Path::new)
            .ok_or_else(|| AppError::User("待登记的后处理源路径已缺失".into()))?;
        let parent = source
            .parent()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| AppError::Path(source.display().to_string()))?;
        let path = parent.join(basename(&receipt.name)?);
        if matches!(path.symlink_metadata(), Err(ref err) if err.kind() == std::io::ErrorKind::NotFound)
        {
            // 如果在写登记单后、发布前退出，仍可用同一份已校验的暂存恢复。
            let staged = parent.join(basename(&receipt.staged)?);
            if matches!(staged.symlink_metadata(), Err(ref err) if err.kind() == std::io::ErrorKind::NotFound)
            {
                // 目录离线时与缺文件区分开，保留登记单等磁盘恢复。
                std::fs::read_dir(parent).map_err(|err| AppError::from_io(err, parent))?;
                self.clear_post_output(id)?;
                return Ok(None);
            }
            verify_output(&staged, &receipt)?;
            let _names = crate::filename::lock_recording_names();
            let temp = tempfile::TempPath::try_from_path(staged)?;
            if let Err(err) = crate::fsutil::persist_noclobber(temp, &path) {
                let _ = err.path.keep();
                return Err(AppError::from_io(err.error, &path));
            }
        }
        verify_output(&path, &receipt)?;
        self.register_post_output(&session, source, &path, &receipt)
            .map(Some)
    }

    fn post_session(&self, id: &str) -> Result<RecordSession, AppError> {
        self.get_session(id)?
            .ok_or_else(|| AppError::User("录像不存在".into()))
    }

    fn clear_post_output(&self, id: &str) -> Result<(), AppError> {
        self.lock()
            .execute("DELETE FROM post_output_receipt WHERE session_id=?1", [id])
            .map_err(db_err)?;
        Ok(())
    }

    fn register_post_output(
        &self,
        session: &RecordSession,
        source: &Path,
        path: &Path,
        receipt: &Receipt,
    ) -> Result<PathBuf, AppError> {
        let source = source.to_string_lossy();
        let keep_source = match receipt.action {
            ManualPost::Remux => session.source_path.as_deref().or(Some(&source)),
            ManualPost::Retry => Some(source.as_ref()),
        };
        let main = path.to_string_lossy();
        let already_registered = session.file_path.as_deref() == Some(main.as_ref())
            && session.post_state == crate::post::STATE_DONE;
        let video_size = receipt
            .video_width
            .zip(receipt.video_height)
            .filter(|&(w, h)| w > 0 && h > 0);
        let replace_video_size =
            receipt.mode == crate::settings::POST_MODE_CUSTOM || video_size.is_some();
        if !already_registered {
            if let Err(err) = self.update_session_post_file_with_size(
                &session.id,
                &main,
                receipt.size,
                keep_source,
                &receipt.mode,
                crate::post::STATE_DONE,
                session.source_deleted,
                None,
                video_size,
                replace_video_size,
            ) {
                let reason = format!("成品已保存，后处理登记失败：{err}");
                let _ = self.lock().execute(
                    "UPDATE record_session SET post_mode=?2, post_state='failed', post_error=?3 WHERE id=?1",
                    (&session.id, &receipt.mode, reason),
                );
                return Err(AppError::Published {
                    path: main.into_owned(),
                    message: err.to_string(),
                });
            }
        }
        if let Err(err) = self.clear_post_output(&session.id) {
            tracing::warn!(session_id = %session.id, %err, "清理已登记的后处理回执失败");
        }
        Ok(path.to_owned())
    }
}

fn file_name(path: &Path) -> Result<String, AppError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| AppError::Path(path.display().to_string()))
}

fn basename(raw: &str) -> Result<&Path, AppError> {
    let path = Path::new(raw);
    let mut components = path.components();
    if matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) {
        Ok(path)
    } else {
        Err(AppError::Path(raw.to_owned()))
    }
}

fn verify_output(path: &Path, receipt: &Receipt) -> Result<(), AppError> {
    let meta = path
        .symlink_metadata()
        .map_err(|err| AppError::from_io(err, path))?;
    if !meta.is_file()
        || meta.len() != receipt.size as u64
        || crate::fsutil::file_sha256(path)? != receipt.sha256
    {
        return Err(AppError::User(format!(
            "待登记的后处理文件内容已改变：{}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remux_and_retry_recover_published_output_with_source_missing() {
        for action in [ManualPost::Remux, ManualPost::Retry] {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::open(&dir.path().join("fixture.db")).unwrap();
            let media = dir.path().join("media");
            std::fs::create_dir(&media).unwrap();
            let source = media.join("clip.flv");
            let staged = media.join(".stage.mp4");
            let target = media.join("clip.mp4");
            std::fs::write(&source, b"original source").unwrap();
            std::fs::write(&staged, b"verified output").unwrap();
            db.exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
                 VALUES('r','bilibili','9','fixture',1,1);",
            )
            .unwrap();
            db.lock().execute(
                "INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_path,post_state)
                 VALUES('s','r',1,2,'finished',?1,'failed')",
                [source.to_string_lossy().as_ref()],
            ).unwrap();
            db.exec_batch_for_test(
                "CREATE TRIGGER reject_post_commit BEFORE UPDATE OF file_path ON record_session
                 BEGIN SELECT RAISE(FAIL, 'test reject registration'); END;",
            )
            .unwrap();
            assert!(matches!(
                db.publish_post_output("s", action, "convert", &source, &staged, &target),
                Err(AppError::Published { .. })
            ));
            assert!(db.has_pending_post_output("s").unwrap());
            assert_eq!(std::fs::read(&target).unwrap(), b"verified output");
            assert!(!staged.exists());
            let rows = db.retention_rows().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].protected);
            db.exec_batch_for_test("DROP TRIGGER reject_post_commit;")
                .unwrap();
            std::fs::rename(&source, media.join("moved.flv")).unwrap();

            let unavailable = dir.path().join("unavailable");
            std::fs::rename(&media, &unavailable).unwrap();
            assert!(db.recover_post_output("s").is_err());
            assert!(db.has_pending_post_output("s").unwrap());
            std::fs::rename(&unavailable, &media).unwrap();

            std::fs::write(&target, b"altered output!").unwrap();
            assert!(db.recover_post_output("s").is_err());
            assert!(db.has_pending_post_output("s").unwrap());
            std::fs::write(&target, b"verified output").unwrap();
            assert_eq!(db.recover_post_output("s").unwrap(), Some(target.clone()));
            assert!(!db.has_pending_post_output("s").unwrap());
            assert!(!media.join("clip.1.mp4").exists());
            assert_eq!(std::fs::read(&target).unwrap(), b"verified output");
            assert_eq!(db.recover_post_output("s").unwrap(), None);
            let session = db.get_session("s").unwrap().unwrap();
            assert_eq!(session.file_path.as_deref(), target.to_str());
            assert_eq!(session.source_path.as_deref(), source.to_str());
            assert_eq!(session.post_state, "done");
        }
    }

    #[test]
    fn recover_pending_post_outputs_registers_valid_and_cleans_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("fixture.db")).unwrap();
        let media = dir.path().join("media");
        std::fs::create_dir(&media).unwrap();
        let source = media.join("clip.flv");
        let target = media.join("clip.mp4");
        std::fs::write(&source, b"orig").unwrap();
        std::fs::write(&target, b"converted").unwrap();
        db.exec_batch_for_test(
            "INSERT INTO room(id,platform,room_key,canonical_url,created_at,updated_at)
             VALUES('r','bilibili','9','fixture',1,1);",
        )
        .unwrap();
        db.lock()
            .execute(
                "INSERT INTO record_session(id,room_id,started_at,ended_at,status,file_path,post_state)
                 VALUES('s-ok','r',1,2,'finished',?1,'failed'),
                       ('s-bad','r',3,4,'finished',?1,'failed')",
                [source.to_string_lossy().as_ref()],
            )
            .unwrap();
        let valid_receipt = serde_json::to_string(&Receipt {
            name: "clip.mp4".into(),
            staged: ".stage.mp4".into(),
            beside_source: false,
            size: 9,
            sha256: crate::fsutil::file_sha256(&target).unwrap(),
            mode: "convert".into(),
            action: ManualPost::Remux,
            video_width: None,
            video_height: None,
        })
        .unwrap();
        db.lock()
            .execute(
                "INSERT INTO post_output_receipt(session_id,receipt) VALUES ('s-ok',?1),('s-bad','{not json')",
                [valid_receipt],
            )
            .unwrap();

        let count = db.recover_pending_post_outputs().unwrap();
        assert_eq!(count, 1);
        assert!(!db.has_pending_post_output("s-ok").unwrap());
        assert!(!db.has_pending_post_output("s-bad").unwrap());
        let ok_session = db.get_session("s-ok").unwrap().unwrap();
        assert_eq!(ok_session.file_path.as_deref(), target.to_str());
        assert_eq!(ok_session.post_state, "done");

        let legacy: Receipt = serde_json::from_str(
            r#"{"name":"clip.mp4","staged":".stage.mp4","beside_source":false,"size":9,"sha256":"abc","mode":"custom","action":"Remux"}"#,
        )
        .unwrap();
        assert_eq!((legacy.video_width, legacy.video_height), (None, None));
        db.update_session_post_file_with_size(
            "s-ok",
            &target.to_string_lossy(),
            9,
            Some(&source.to_string_lossy()),
            "custom",
            "done",
            false,
            None,
            Some((1280, 720)),
            true,
        )
        .unwrap();
        assert_eq!(
            (
                db.get_session("s-ok").unwrap().unwrap().video_width,
                db.get_session("s-ok").unwrap().unwrap().video_height,
            ),
            (Some(1280), Some(720))
        );
        db.update_session_post_file_with_size(
            "s-ok",
            &target.to_string_lossy(),
            9,
            Some(&source.to_string_lossy()),
            "custom",
            "done",
            false,
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(db.get_session("s-ok").unwrap().unwrap().video_width, None);
    }
}
