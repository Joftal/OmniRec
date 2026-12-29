use std::path::{Component, Path, PathBuf};

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use super::{db_err, Db};
use crate::error::AppError;

/// Written before the exclusive same-directory rename so staged burn outputs
/// resolve reliably relative to the source directory.
#[derive(Serialize, Deserialize)]
struct BurnReceipt {
    name: String,
    beside_source: bool,
    size: u64,
    #[serde(default)]
    sha256: Option<String>,
}

impl Db {
    pub(crate) fn publish_burn_output(
        &self,
        session_id: &str,
        task_id: &str,
        source: &Path,
        temp: &Path,
    ) -> Result<PathBuf, AppError> {
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| AppError::User("录像不存在".into()))?;
        let mut temp = tempfile::TempPath::try_from_path(temp)?;
        let mut receipt = BurnReceipt {
            name: String::new(),
            beside_source: session.source_path.as_deref().map(Path::new) == Some(source),
            size: std::fs::symlink_metadata(&temp)?.len(),
            sha256: Some(crate::fsutil::file_sha256(&temp)?),
        };
        let published = {
            let _names = crate::filename::lock_recording_names();
            let mut candidates =
                crate::post::output_candidates(source.with_extension("danmaku.mp4"));
            (|| -> Result<PathBuf, AppError> {
                loop {
                    let target = crate::post::next_available_output(source, &mut candidates)?;
                    receipt.name = target
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| AppError::Path(target.display().to_string()))?
                        .to_owned();
                    let raw = serde_json::to_string(&receipt)
                        .map_err(|e| AppError::Internal(e.to_string()))?;
                    let changed = self.lock().execute(
                        "UPDATE record_session SET burn_receipt=?3 WHERE id=?1 AND burn_task_id=?2 AND burn_state='running'",
                        (session_id, task_id, raw),
                    ).map_err(db_err)?;
                    if changed != 1 {
                        return Err(AppError::User("烧录任务已结束，无法登记成品".into()));
                    }
                    match crate::fsutil::persist_noclobber(temp, &target) {
                        Ok(()) => return Ok(target),
                        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                            temp = e.path;
                        }
                        Err(e) => return Err(AppError::from_io(e.error, target)),
                    }
                }
            })()
        };
        let path = match published {
            Ok(path) => path,
            Err(err) => {
                // 发布失败（权限、空间、候选名耗尽等）时不能留下指向不存在
                // 成品的 burn_receipt；否则下次启动会把它误报成“待登记成品
                // 已缺失或改变”，掩盖真实错误。
                if let Err(clear) = self.clear_burn_receipt(session_id, task_id) {
                    tracing::warn!(%clear, session_id, "清理失败的烧录登记单失败");
                }
                return Err(err);
            }
        };
        self.finish_session_burn(session_id, &path.to_string_lossy())
            .map_err(|e| AppError::Published {
                path: path.display().to_string(),
                message: e.to_string(),
            })?;
        Ok(path)
    }

    fn clear_burn_receipt(&self, id: &str, task_id: &str) -> Result<(), AppError> {
        self.lock()
            .execute(
                "UPDATE record_session SET burn_receipt=NULL
                  WHERE id=?1 AND burn_task_id=?2 AND burn_state='running'",
                (id, task_id),
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// The caller owns the group or is running before commands become available.
    pub(crate) fn recover_burn_output(&self, id: &str) -> Result<Option<PathBuf>, AppError> {
        let row = self.lock().query_row(
            "SELECT burn_receipt, source_path, file_path FROM record_session WHERE id=?1 AND burn_receipt IS NOT NULL",
            [id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional().map_err(db_err)?;
        let Some((raw, source, main)) = row else {
            return Ok(None);
        };
        let receipt: BurnReceipt = match serde_json::from_str(&raw) {
            Ok(receipt) => receipt,
            Err(err) => {
                // 一条损坏的登记单不能让烧录、删除、删源和保留策略永久失败。
                // 清掉坏 JSON 并留下明确错误，允许用户重新烧录或删除录像。
                tracing::warn!(id, %err, "烧录登记单损坏，清除并标记失败");
                self.lock()
                    .execute(
                        "UPDATE record_session
                            SET burn_receipt=NULL, burn_state='failed',
                                burn_error='烧录登记单损坏，请重新烧录'
                          WHERE id=?1 AND burn_receipt=?2",
                        (id, raw),
                    )
                    .map_err(db_err)?;
                return Ok(None);
            }
        };
        let mut components = Path::new(&receipt.name).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            return Err(AppError::Path(receipt.name));
        }
        let base = if receipt.beside_source { source } else { main };
        let base = base
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| AppError::User("录像目录尚未定位".into()))?;
        let path = base.with_file_name(&receipt.name);
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 保留离线卷的回执。目录可读且成品已移走时，允许重新烧录。
                std::fs::read_dir(path.parent().expect("absolute output directory"))?;
                self.fail_burn_recovery(id, &raw, "待登记烧录文件已移走或丢失", true)?;
                return Ok(None);
            }
            Err(e) => return Err(AppError::from_io(e, path)),
        };
        let problem = match receipt.sha256 {
            Some(digest)
                if meta.is_file()
                    && meta.len() == receipt.size
                    && crate::fsutil::file_sha256(&path)? == digest =>
            {
                self.finish_session_burn(id, &path.to_string_lossy())?;
                return Ok(Some(path));
            }
            Some(_) => "待登记烧录成品内容已改变",
            None => "旧烧录登记单缺少内容校验值",
        };
        let message = format!("{problem}，请核对并移走该文件后重试：{}", path.display());
        self.fail_burn_recovery(id, &raw, &message, false)?;
        Err(AppError::User(message))
    }

    fn fail_burn_recovery(
        &self,
        id: &str,
        receipt: &str,
        message: &str,
        clear: bool,
    ) -> Result<(), AppError> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            "UPDATE task_history SET state='failed', stage='failed', message=?3,
                    finished_at=COALESCE(finished_at, ?4)
              WHERE id=(SELECT burn_task_id FROM record_session WHERE id=?1 AND burn_receipt=?2)",
            (id, receipt, message, crate::db::now_ts()),
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE record_session SET burn_state='failed', burn_error=?3,
                    burn_receipt=CASE WHEN ?4 THEN NULL ELSE burn_receipt END
              WHERE id=?1 AND burn_receipt=?2",
            (id, receipt, message, clear),
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn recover_published_burns(&self) -> Result<(), AppError> {
        let ids = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT id FROM record_session WHERE burn_receipt IS NOT NULL")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        for id in ids {
            if let Err(e) = self.recover_burn_output(&id) {
                tracing::warn!(%id, %e, "烧录成品待登记，将在下次重试");
                if let Err(err) = self.set_session_burn_state(&id, "failed", Some(&e.to_string())) {
                    tracing::warn!(%id, %err, "更新烧录成品待登记状态失败");
                }
            }
        }
        Ok(())
    }
}
