//! 录像的原始接收记录和时间依据。只按数据库登记的路径读取，禁止按文件名猜测历史录像的归属。
pub(crate) mod merge;
use crate::{
    db::{ArchiveRow, Db},
    error::AppError,
    fsutil::file_sha256,
    i18n::text,
    state::AppState,
};
use omnirec_ipc::RecordSession;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};
use tauri_plugin_dialog::DialogExt;

#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Summary {
    pub raw: u64,
    pub replay: u64,
    pub gap: u64,
    pub uncertain: u64,
    pub legacy: u64,
    pub old_clips: u64,
    pub invalid: u64,
    pub errors: u64,
    pub interrupted_ms: u64,
    pub bytes: u64,
    pub complete: bool,
    pub mapped: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Seal {
    summary: Summary,
    raw_hash: Option<String>,
    map_hash: String,
}
#[derive(Clone)]
pub(crate) struct Archive {
    pub raw: Option<PathBuf>,
    pub map: PathBuf,
    pub summary: Summary,
    raw_hash: Option<String>,
    map_hash: String,
}
fn damaged() -> AppError {
    AppError::User(
        text(
            "原始弹幕或时间依据不完整，请检查录像文件。",
            "The original chat or timing data is incomplete. Check your recording files.",
        )
        .into(),
    )
}
fn regular(path: &Path) -> Result<u64, AppError> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Err(damaged());
    }
    Ok(meta.len())
}
impl Archive {
    pub fn verify(&self) -> Result<(), AppError> {
        regular(&self.map)?;
        if file_sha256(&self.map)? != self.map_hash {
            return Err(damaged());
        }
        if let Some(raw) = &self.raw {
            if regular(raw)? != self.summary.bytes || Some(file_sha256(raw)?) != self.raw_hash {
                return Err(damaged());
            }
        } else if self.summary.raw != 0 || self.raw_hash.is_some() {
            return Err(damaged());
        }
        Ok(())
    }
}
pub(crate) fn locate(db: &Db, row: &RecordSession) -> Result<Option<Archive>, AppError> {
    let Some(record) = db.chat_archive(&row.id)? else {
        return Ok(None);
    };
    let Seal {
        summary,
        raw_hash,
        map_hash,
    } = serde_json::from_str(&record.summary).map_err(|_| damaged())?;
    Ok(Some(Archive {
        raw: record.raw_path.map(PathBuf::from),
        map: record.map_path.map(PathBuf::from).ok_or_else(damaged)?,
        summary,
        raw_hash,
        map_hash,
    }))
}
fn valid_totals(s: &Summary) -> bool {
    s.replay
        .checked_sub(s.legacy)
        .and_then(|n| n.checked_add(s.gap))
        .and_then(|n| n.checked_add(s.uncertain))
        == Some(s.raw)
}
pub(crate) fn write_map(
    base: &Path,
    summary: &Summary,
    timing: &serde_json::Value,
) -> Result<(), AppError> {
    if !valid_totals(summary) {
        return Err(damaged());
    }
    let mut summary = summary.clone();
    let raw = base.with_extension("chat.raw.jsonl");
    let raw_hash = if summary.raw > 0 || (summary.invalid > 0 && raw.try_exists()?) {
        summary.bytes = regular(&raw)?;
        Some(file_sha256(&raw)?)
    } else {
        None
    };
    let path = base.with_extension("chat.map.json");
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(damaged)?)?;
    let map = serde_json::json!({"version":1,"summary":summary,"rawHash":raw_hash,"timing":timing,
    "videoBytes":fs::metadata(base).ok().map(|m|m.len())});
    serde_json::to_writer(&mut tmp, &map).map_err(std::io::Error::other)?;
    tmp.as_file().sync_all()?;
    if path.try_exists()? {
        regular(&path)?;
        if file_sha256(tmp.path())? != file_sha256(&path)? {
            return Err(damaged());
        }
        return Ok(());
    }
    crate::fsutil::persist_named_noclobber(tmp, &path).map_err(|e| e.error)?;
    Ok(())
}
/// 读取指定基名的归档文件；未登记到数据库的临时归档也走同一套完整性校验。
fn read_archive(base: &Path) -> Result<Option<(Archive, u64)>, AppError> {
    let map = base.with_extension("chat.map.json");
    let map_size = match fs::symlink_metadata(&map) {
        Ok(_) => regular(&map)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let value: serde_json::Value =
        serde_json::from_reader(BufReader::new(File::open(&map)?)).map_err(|_| damaged())?;
    let summary: Summary =
        serde_json::from_value(value["summary"].clone()).map_err(|_| damaged())?;
    if value["version"] != 1 || !valid_totals(&summary) {
        return Err(damaged());
    }
    let raw_hash = value["rawHash"].as_str().map(str::to_owned);
    let raw = raw_hash
        .as_ref()
        .map(|_| base.with_extension("chat.raw.jsonl"));
    let map_hash = file_sha256(&map)?;
    let archive = Archive {
        map,
        raw,
        summary,
        raw_hash,
        map_hash,
    };
    archive.verify()?;
    Ok(Some((archive, map_size)))
}

/// 读取尚未登记数据库的临时归档（例如待交付暂存文件），并核实摘要与原件大小。
pub(crate) fn read_unregistered(base: &Path) -> Result<Archive, AppError> {
    read_archive(base)?
        .map(|(archive, _)| archive)
        .ok_or_else(damaged)
}

pub(crate) fn register(db: &Db, id: &str, base: &Path) -> Result<(), AppError> {
    let Some((archive, map_size)) = read_archive(base)? else {
        return Ok(());
    };
    let seal = Seal {
        summary: archive.summary.clone(),
        raw_hash: archive.raw_hash.clone(),
        map_hash: archive.map_hash.clone(),
    };
    if let Some(old) = db.chat_archive(id)? {
        let prev: Seal = serde_json::from_str(&old.summary).map_err(|_| damaged())?;
        if prev.map_hash != seal.map_hash {
            return Err(damaged());
        }
    }
    db.save_chat_archive(
        id,
        &ArchiveRow {
            raw_path: archive.raw.map(|p| p.to_string_lossy().into_owned()),
            map_path: Some(archive.map.to_string_lossy().into_owned()),
            raw_size: seal.summary.bytes as i64,
            map_size: map_size as i64,
            summary: serde_json::to_string(&seal).map_err(|_| damaged())?,
        },
    )
}
fn summarize(db: &Db, row: &RecordSession) -> Result<Summary, AppError> {
    if let Some(a) = locate(db, row)? {
        let mut s = a.summary.clone();
        if a.verify().is_err() {
            s.complete = false;
            s.errors += 1;
            s.mapped = false
        }
        return Ok(s);
    }
    let mut s = Summary {
        complete: row.danmaku_path.is_none(),
        ..Default::default()
    };
    if let Some(track) = row.danmaku_path.as_deref() {
        s.old_clips = 1;
        if let Ok(f) = File::open(track) {
            for line in BufReader::new(f).lines() {
                let t = serde_json::from_str::<serde_json::Value>(&line?)
                    .ok()
                    .and_then(|v| v["t"].as_i64());
                if t.is_some_and(|t| t >= 0 && (row.duration_ms <= 0 || t < row.duration_ms)) {
                    s.legacy += 1
                } else {
                    s.invalid += 1
                }
            }
            s.replay = s.legacy;
        } else {
            s.errors += 1
        }
    }
    Ok(s)
}
fn selection(db: &Db, id: &str, whole: bool) -> Result<Vec<RecordSession>, AppError> {
    let row = db.get_session(id)?.ok_or_else(damaged)?;
    if whole {
        db.group_sessions(row.group_id.as_deref().unwrap_or(id))
    } else {
        Ok(vec![row])
    }
}
#[tauri::command]
pub(crate) async fn media_chat_summary(
    state: tauri::State<'_, AppState>,
    session_id: String,
    whole: bool,
) -> Result<Summary, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let mut total = Summary {
            complete: true,
            mapped: true,
            ..Default::default()
        };
        for row in selection(&db, &session_id, whole)? {
            let _guard = db.use_media(&row.id)?;
            let s = summarize(&db, &row)?;
            total.raw += s.raw;
            total.replay += s.replay;
            total.gap += s.gap;
            total.uncertain += s.uncertain;
            total.legacy += s.legacy;
            total.old_clips += s.old_clips;
            total.invalid += s.invalid;
            total.errors += s.errors;
            total.interrupted_ms += s.interrupted_ms;
            total.bytes += s.bytes;
            total.complete &= s.complete;
            total.mapped &= s.mapped;
        }
        Ok(total)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}
pub(crate) fn export(db: &Db, rows: &[RecordSession], out: &Path) -> Result<(), AppError> {
    let _guards = rows
        .iter()
        .map(|r| db.use_media(&r.id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut tmp = tempfile::NamedTempFile::new_in(out.parent().ok_or_else(damaged)?)?;
    let mut count = 0;
    {
        let mut writer = std::io::BufWriter::new(&mut tmp);
        for row in rows {
            let Some(a) = locate(db, row)? else { continue };
            a.verify()?;
            let Some(path) = a.raw else { continue };
            let mut copied = 0;
            for line in BufReader::new(File::open(path)?).split(b'\n') {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                if serde_json::from_slice::<serde_json::Value>(&line)
                    .ok()
                    .is_some_and(|v| v["rid"].is_string() && v["rx"].is_i64() && v["t"].is_i64())
                {
                    writer.write_all(&line)?;
                    writer.write_all(b"\n")?;
                    copied += 1;
                }
            }
            if copied != a.summary.raw {
                return Err(damaged());
            }
            count += copied;
        }
        writer.flush()?;
    }
    if count == 0 {
        return Err(damaged());
    }
    tmp.as_file().sync_all()?;
    crate::fsutil::persist_named_noclobber(tmp, out).map_err(|e| e.error)?;
    Ok(())
}
#[tauri::command]
pub(crate) async fn media_export_raw_chat(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    session_id: String,
    whole: bool,
) -> Result<Option<String>, AppError> {
    crate::danmaku::require_session(&state.db, &session_id)?;
    let _command = state.admit_media_command().await?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let Some(file) = app
            .dialog()
            .file()
            .set_file_name("OmniRec-chat.jsonl")
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let path = file.into_path().map_err(|_| damaged())?;
        export(&db, &selection(&db, &session_id, whole)?, &path)?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

impl Archive {
    pub(crate) fn row_for(&self, base: &Path) -> Result<ArchiveRow, AppError> {
        self.verify()?;
        let seal = Seal {
            summary: self.summary.clone(),
            raw_hash: self.raw_hash.clone(),
            map_hash: self.map_hash.clone(),
        };
        Ok(ArchiveRow {
            raw_path: self
                .raw
                .as_ref()
                .map(|_| base.with_extension("chat.raw.jsonl").display().to_string()),
            map_path: Some(base.with_extension("chat.map.json").display().to_string()),
            raw_size: self.summary.bytes as i64,
            map_size: regular(&self.map)? as i64,
            summary: serde_json::to_string(&seal).map_err(|_| damaged())?,
        })
    }
}
