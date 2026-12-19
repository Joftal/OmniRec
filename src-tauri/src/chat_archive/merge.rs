use super::*;
use crate::postprocess::{copy_profile_sidecar, MergedChat};
use serde_json::{json, Value};

// 临时库负责交界逆序和旧轨乱序，正文不进应用数据库。相同毫秒保留输入顺序。
fn db_error(e: rusqlite::Error) -> AppError {
    AppError::Db(e.to_string())
}
pub(crate) fn merge(
    archives: &[Option<Archive>],
    rows: &[RecordSession],
    durations: &[i64],
    removed: &[i64],
    out: &Path,
    output_ms: i64,
) -> Result<MergedChat, AppError> {
    let mut result = MergedChat {
        path: None,
        warnings: Vec::new(),
    };
    if durations.len() != rows.len() || removed.len() != rows.len() || archives.len() != rows.len()
    {
        return Err(damaged());
    }
    if archives.iter().all(Option::is_none) && rows.iter().all(|r| r.danmaku_path.is_none()) {
        return Ok(result);
    }
    let dir = out.parent().ok_or_else(damaged)?;
    let mut raw = tempfile::Builder::new()
        .prefix(".omnirec-merge-chat-")
        .tempfile_in(dir)?;
    let mut summary = Summary {
        complete: true,
        ..Default::default()
    };
    let mut spool = rusqlite::Connection::open("").map_err(db_error)?;
    spool
        .execute_batch("CREATE TABLE replay(t INTEGER, body TEXT);")
        .map_err(db_error)?;
    let tx = spool.transaction().map_err(db_error)?;
    let mut offset = 0i64;
    let mut timing = vec![];
    let mut first = None;
    {
        let mut insert = tx
            .prepare("INSERT INTO replay VALUES(?,?)")
            .map_err(db_error)?;
        let mut writer = std::io::BufWriter::new(&mut raw);
        for (i, (row, a)) in rows.iter().zip(archives).enumerate() {
            let d = durations[i];
            let cut = removed[i];
            if d <= 0 || cut < 0 || cut >= d || cut > offset {
                return Err(damaged());
            }
            offset -= cut;
            let mut info =
                json!({"session":row.id,"index":i,"duration":d,"removed":cut,"offset":offset});
            if let Some(a) = a {
                a.verify()?;
                let s = &a.summary;
                summary.complete &= s.complete;
                summary.invalid += s.invalid;
                summary.errors += s.errors;
                summary.interrupted_ms += s.interrupted_ms;
                summary.old_clips += s.old_clips;
                info["map"] =
                    serde_json::from_reader(File::open(&a.map)?).map_err(|_| damaged())?;
                let mut valid = 0;
                if let Some(input) = &a.raw {
                    for line in BufReader::new(File::open(input)?).lines() {
                        let line = line?;
                        let Ok(mut v) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if !v["rid"].is_string() || !v["t"].is_i64() || !v["rx"].is_i64() {
                            continue;
                        }
                        valid += 1;
                        summary.raw += 1;
                        let at = v["play"].as_i64();
                        v["input"] = json!(i);
                        if let Some(t) = at.filter(|t| {
                            (0..d).contains(t) && (0..output_ms).contains(&(offset + t))
                        }) {
                            if t < cut && !s.mapped {
                                return Err(damaged());
                            }
                            v["play"] = json!(offset + t);
                            let mut play = v.clone();
                            play["t"] = v["play"].clone();
                            insert
                                .execute(rusqlite::params![offset + t, play.to_string()])
                                .map_err(db_error)?;
                            summary.replay += 1;
                        } else if v["reason"] == "gap" {
                            summary.gap += 1
                        } else {
                            summary.uncertain += 1;
                            v["play"] = Value::Null;
                            v["reason"] = json!("uncertain");
                        }
                        writeln!(writer, "{v}")?;
                    }
                }
                if valid != s.raw {
                    return Err(damaged());
                }
            }
            if let Some(path) = row.danmaku_path.as_deref().map(Path::new) {
                if first.is_none() && path.is_file() {
                    first = Some(path)
                }
                if a.as_ref().is_none_or(|a| a.summary.legacy > 0) {
                    if a.is_none() {
                        summary.old_clips += 1
                    }
                    if let Some(f) = path.is_absolute().then(|| File::open(path).ok()).flatten() {
                        for line in BufReader::new(f).lines() {
                            let Ok(mut v) = serde_json::from_str::<Value>(&line?) else {
                                summary.invalid += 1;
                                continue;
                            };
                            if a.is_some() && v.get("rid").is_some() {
                                continue;
                            }
                            let Some(t) = v["t"].as_i64().filter(|t| {
                                (0..d).contains(t) && (0..output_ms).contains(&(offset + t))
                            }) else {
                                summary.invalid += 1;
                                continue;
                            };
                            if t < cut {
                                return Err(damaged());
                            }
                            v["t"] = json!(offset + t);
                            v["input"] = json!(i);
                            v["legacy"] = json!(true);
                            insert
                                .execute(rusqlite::params![offset + t, v.to_string()])
                                .map_err(db_error)?;
                            summary.legacy += 1;
                            summary.replay += 1;
                        }
                    } else {
                        summary.errors += 1;
                        result.warnings.push(format!(
                            "{} ({})",
                            path.display(),
                            text("无法读取旧弹幕", "Unreadable legacy chat")
                        ))
                    }
                }
            }
            timing.push(info);
            offset += d;
        }
        writer.flush()?;
    }
    tx.commit().map_err(db_error)?;
    if summary.raw > 0 {
        raw.as_file().sync_all()?;
        crate::fsutil::persist_named_noclobber(raw, &out.with_extension("chat.raw.jsonl"))
            .map_err(|e| e.error)?;
    }
    if summary.replay > 0 {
        let mut temp = tempfile::Builder::new()
            .prefix(".omnirec-merge-chat-")
            .tempfile_in(dir)?;
        let mut stmt = spool
            .prepare("SELECT body FROM replay ORDER BY t,rowid")
            .map_err(db_error)?;
        let mut writer = std::io::BufWriter::new(&mut temp);
        for record in stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_error)?
        {
            writeln!(writer, "{}", record.map_err(db_error)?)?
        }
        writer.flush()?;
        drop(writer);
        let track = out.with_extension("jsonl");
        temp.as_file().sync_all()?;
        crate::fsutil::persist_named_noclobber(temp, &track).map_err(|e| e.error)?;
        if let Some(path) = first {
            copy_profile_sidecar(path, &track)?
        }
        result.path = Some(track)
    }
    summary.complete &= summary.errors == 0 && summary.invalid == 0;
    if !summary.complete || summary.uncertain > 0 {
        result.warnings.push(
            text(
                "部分弹幕不可读取或无法确定回放时间，请查看详情",
                "Some chat could not be read or timed. See details.",
            )
            .into(),
        )
    }
    if summary.old_clips > 0 {
        result.warnings.push(
            text(
                "旧录像只有回放弹幕，无法导出缺失的原始记录",
                "Only replay chat is available for legacy clips.",
            )
            .into(),
        )
    }
    write_map(
        out,
        &summary,
        &json!({"inputs":timing,"duration":output_ms}),
    )?;
    Ok(result)
}
