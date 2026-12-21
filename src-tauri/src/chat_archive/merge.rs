use super::*;
use crate::postprocess::{copy_profile_sidecar, MergedChat};
use serde_json::{json, Value};

// 临时库负责交界逆序和旧轨乱序，正文不进应用数据库。相同毫秒保留输入顺序。
fn db_error(e: rusqlite::Error) -> AppError {
    AppError::Db(e.to_string())
}

fn raw_only_note(english: bool, count: u64, gap: bool) -> String {
    if english {
        let reason = if gap {
            "no matching video"
        } else {
            "unconfirmed timing"
        };
        if count == 1 {
            format!("1 chat message has {reason}. It remains available in the raw chat export.")
        } else {
            format!(
                "{count} chat messages have {reason}. They remain available in the raw chat export."
            )
        }
    } else if gap {
        format!("{count} 条弹幕无对应画面，已保留在原始记录中，可导出。")
    } else {
        format!("{count} 条弹幕的回放时间待确认，已保留在原始记录中，可导出。")
    }
}

fn legacy_note(english: bool, count: u64) -> String {
    if english {
        if count == 1 {
            "1 legacy clip lacks raw chat. Only existing replay messages can be used.".to_string()
        } else {
            format!(
                "{count} legacy clips lack raw chat. Only existing replay messages can be used."
            )
        }
    } else {
        format!("{count} 段旧录像缺少原始弹幕，只能使用已有的回放弹幕。")
    }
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
        notes: Vec::new(),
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
    let english = crate::i18n::is_english();
    if summary.gap > 0 {
        result.notes.push(raw_only_note(english, summary.gap, true));
    }
    if summary.uncertain > 0 {
        result
            .notes
            .push(raw_only_note(english, summary.uncertain, false));
    }
    if summary.old_clips > 0 {
        result.notes.push(legacy_note(english, summary.old_clips));
    }
    if !summary.complete {
        result.warnings.push(
            text(
                "部分弹幕无法读取或归档不完整，请查看详情",
                "Some chat could not be read or the archive is incomplete. See details.",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, file: &Path, danmaku: Option<&Path>) -> RecordSession {
        RecordSession {
            id: id.into(),
            room_id: "room".into(),
            started_at: 1,
            ended_at: Some(2),
            status: "finished".into(),
            media_kind: omnirec_ipc::MediaKind::Recording,
            reason: Some("stopped".into()),
            file_path: Some(file.display().to_string()),
            file_size: 1,
            duration_ms: 10_000,
            quality: None,
            video_width: None,
            video_height: None,
            output_mixed_dimensions: None,
            quality_history: Vec::new(),
            line: None,
            error: None,
            danmaku_path: danmaku.map(|p| p.display().to_string()),
            danmaku_count: 0,
            source_path: None,
            post_mode: "source".into(),
            post_state: "done".into(),
            source_deleted: false,
            post_error: None,
            burn_path: None,
            burn_state: "none".into(),
            burn_error: None,
            group_id: None,
            clip_index: 0,
        }
    }

    fn archive(base: &Path, lines: &[Value], summary: &Summary) -> Archive {
        let raw_path = base.with_extension("chat.raw.jsonl");
        let raw = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        std::fs::write(&raw_path, raw.as_bytes()).unwrap();
        let map_path = base.with_extension("chat.map.json");
        std::fs::write(&map_path, b"{}").unwrap();
        let mut summary = summary.clone();
        summary.bytes = raw.len() as u64;
        Archive {
            raw_hash: Some(file_sha256(&raw_path).unwrap()),
            map_hash: file_sha256(&map_path).unwrap(),
            raw: Some(raw_path),
            map: map_path,
            summary,
        }
    }

    fn map_summary(base: &Path) -> Summary {
        let value: Value =
            serde_json::from_slice(&std::fs::read(base.with_extension("chat.map.json")).unwrap())
                .unwrap();
        serde_json::from_value(value["summary"].clone()).unwrap()
    }

    #[test]
    fn raw_only_notes_are_plain_and_bilingual() {
        assert_eq!(
            raw_only_note(false, 6, false),
            "6 条弹幕的回放时间待确认，已保留在原始记录中，可导出。"
        );
        assert_eq!(
            raw_only_note(false, 2, true),
            "2 条弹幕无对应画面，已保留在原始记录中，可导出。"
        );
        assert_eq!(
            raw_only_note(true, 6, false),
            "6 chat messages have unconfirmed timing. They remain available in the raw chat export."
        );
        assert_eq!(
            raw_only_note(true, 1, true),
            "1 chat message has no matching video. It remains available in the raw chat export."
        );
        assert_eq!(
            legacy_note(false, 1),
            "1 段旧录像缺少原始弹幕，只能使用已有的回放弹幕。"
        );
        assert_eq!(
            legacy_note(true, 2),
            "2 legacy clips lack raw chat. Only existing replay messages can be used."
        );
    }

    #[test]
    fn complete_archive_with_gap_and_uncertain_reports_counts_as_notes() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("a.mp4");
        let track = dir.path().join("a.jsonl");
        std::fs::write(&track, "{\"t\":1000,\"c\":\"ok\"}\n").unwrap();
        let mut lines = vec![json!({
            "rid": "a:0", "t": 1000, "rx": 1000, "play": 1000, "k": "chat", "c": "ok"
        })];
        for i in 1..=6 {
            let t = 2000 + i * 100;
            lines.push(json!({
                "rid": format!("a:{i}"), "t": t, "rx": t, "play": Value::Null, "reason": "uncertain"
            }));
        }
        for i in 7..=8 {
            let t = 2000 + i * 100;
            lines.push(json!({
                "rid": format!("a:{i}"), "t": t, "rx": t, "play": Value::Null, "reason": "gap"
            }));
        }
        let archive = archive(
            &base,
            &lines,
            &Summary {
                raw: 9,
                replay: 1,
                gap: 2,
                uncertain: 6,
                complete: true,
                mapped: true,
                ..Default::default()
            },
        );
        let rows = vec![row("a", &base, Some(&track))];
        let out = dir.path().join("out.mp4");
        let chat = merge(&[Some(archive)], &rows, &[10_000], &[0], &out, 10_000).unwrap();

        assert!(chat.warnings.is_empty(), "{:?}", chat.warnings);
        let uncertain_zh = raw_only_note(false, 6, false);
        let uncertain_en = raw_only_note(true, 6, false);
        assert!(
            chat.notes
                .iter()
                .any(|note| note == &uncertain_zh || note == &uncertain_en),
            "{:?}",
            chat.notes
        );
        let gap_zh = raw_only_note(false, 2, true);
        let gap_en = raw_only_note(true, 2, true);
        assert!(
            chat.notes
                .iter()
                .any(|note| note == &gap_zh || note == &gap_en),
            "{:?}",
            chat.notes
        );

        let raw = std::fs::read_to_string(out.with_extension("chat.raw.jsonl")).unwrap();
        let values = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(values.len(), 9);
        assert_eq!(values[0]["play"], 1000);
        for value in &values[1..7] {
            assert!(value["play"].is_null());
            assert_eq!(value["reason"], "uncertain");
        }
        for value in &values[7..] {
            assert!(value["play"].is_null());
            assert_eq!(value["reason"], "gap");
        }
        let replay = std::fs::read_to_string(chat.path.unwrap()).unwrap();
        let replay: Value = serde_json::from_str(replay.trim()).unwrap();
        assert_eq!(replay["t"], 1000);
        assert_eq!(replay["c"], "ok");
        let summary = map_summary(&out);
        assert!(summary.complete);
        assert_eq!(
            (summary.raw, summary.replay, summary.gap, summary.uncertain),
            (9, 1, 2, 6)
        );
    }

    #[test]
    fn incomplete_archive_keeps_warning_alongside_plain_note() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("a.mp4");
        let line = json!({
            "rid": "a:0", "t": 3000, "rx": 3000, "play": Value::Null, "reason": "uncertain"
        });
        let archive = archive(
            &base,
            std::slice::from_ref(&line),
            &Summary {
                raw: 1,
                uncertain: 1,
                invalid: 1,
                complete: false,
                ..Default::default()
            },
        );
        let rows = vec![row("a", &base, None)];
        let out = dir.path().join("out.mp4");
        let chat = merge(&[Some(archive)], &rows, &[10_000], &[0], &out, 10_000).unwrap();

        assert!(!chat.warnings.is_empty());
        let warning = chat.warnings.join("\n");
        assert!(
            !warning.contains("字幕") && !warning.contains("subtitle"),
            "{warning}"
        );
        assert!(
            chat.notes.iter().any(|note| note.contains('1')
                && (note.contains("时间待确认") || note.contains("unconfirmed timing"))),
            "{:?}",
            chat.notes
        );
        assert!(!map_summary(&out).complete);
    }

    #[test]
    fn legacy_replay_only_is_a_plain_note_not_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("legacy.mp4");
        let track = dir.path().join("legacy.jsonl");
        std::fs::write(&track, "{\"t\":500,\"c\":\"old\"}\n").unwrap();
        let rows = vec![row("old", &base, Some(&track))];
        let out = dir.path().join("out.mp4");
        let chat = merge(&[None], &rows, &[10_000], &[0], &out, 10_000).unwrap();

        assert!(chat.warnings.is_empty(), "{:?}", chat.warnings);
        assert!(
            chat.notes
                .iter()
                .any(|note| note == &legacy_note(false, 1) || note == &legacy_note(true, 1)),
            "{:?}",
            chat.notes
        );
        assert!(!out.with_extension("chat.raw.jsonl").exists());
        assert!(out.with_extension("jsonl").is_file());
        let summary = map_summary(&out);
        assert!(summary.complete);
        assert_eq!(
            (summary.old_clips, summary.legacy, summary.replay),
            (1, 1, 1)
        );
    }

    #[test]
    fn legacy_invalid_line_still_warns_with_plain_legacy_note() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("legacy.mp4");
        let track = dir.path().join("legacy.jsonl");
        std::fs::write(&track, "{\"t\":500,\"c\":\"old\"}\nnot-json\n").unwrap();
        let rows = vec![row("old", &base, Some(&track))];
        let out = dir.path().join("out.mp4");
        let chat = merge(&[None], &rows, &[10_000], &[0], &out, 10_000).unwrap();

        assert!(!chat.warnings.is_empty());
        assert!(
            chat.notes
                .iter()
                .any(|note| note == &legacy_note(false, 1) || note == &legacy_note(true, 1)),
            "{:?}",
            chat.notes
        );
        assert_eq!(map_summary(&out).invalid, 1);
    }
}
