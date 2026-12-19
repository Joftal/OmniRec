//! 收尾只从冻结的接收文件派生。分割、重试、裁剪回退均不能再拿回放轨作输入。
use super::{chat_clock::Position, timeline::Timeline, SplitManifest};
use crate::{
    chat_archive::{self, Summary},
    error::AppError,
    fsutil::{file_sha256, persist_named_noclobber},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
type Tracks = Vec<Option<(String, i64)>>;

#[derive(Serialize, Deserialize)]
pub(super) struct Stage {
    session: String,
    hash: Option<String>,
    expected: u64,
    errors: u64,
    interrupted: u64,
    excluded: HashSet<String>,
    timeline: Timeline,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_gaps: Option<Vec<(i64, i64)>>,
}
fn invalid() -> AppError {
    AppError::User("弹幕原件或分段依据不完整，已保留现场供重试".into())
}
fn meta(src: &Path) -> PathBuf {
    src.with_extension("chat.stage")
}
fn frozen(src: &Path) -> PathBuf {
    src.with_extension("chat.input")
}
pub(super) fn exists(src: &Path) -> bool {
    meta(src).is_file()
}
fn read(src: &Path, id: &str) -> Result<Stage, AppError> {
    let stage: Stage =
        serde_json::from_reader(BufReader::new(File::open(meta(src))?)).map_err(|_| invalid())?;
    if stage.session != id {
        return Err(invalid());
    }
    if let Some(hash) = &stage.hash {
        if &file_sha256(&frozen(src))? != hash {
            return Err(invalid());
        }
    }
    Ok(stage)
}
pub(super) fn freeze(
    src: &Path,
    id: &str,
    timeline: &Timeline,
    expected: u64,
    errors: u64,
    interrupted: u64,
    excluded: HashSet<String>,
) -> Result<(), AppError> {
    if exists(src) {
        read(src, id)?;
        return Ok(());
    }
    let master = src.with_extension("jsonl");
    let input = frozen(src);
    let hash = if master.is_file() && (expected > 0 || errors == 0) {
        if !input.try_exists()? && fs::hard_link(&master, &input).is_err() {
            let mut tmp = tempfile::NamedTempFile::new_in(src.parent().ok_or_else(invalid)?)?;
            std::io::copy(&mut File::open(&master)?, &mut tmp)?;
            tmp.as_file().sync_all()?;
            persist_named_noclobber(tmp, &input).map_err(|e| e.error)?;
        }
        let hash = file_sha256(&input)?;
        if file_sha256(&master)? != hash {
            return Err(invalid());
        }
        Some(hash)
    } else if expected == 0 {
        None
    } else {
        return Err(invalid());
    };
    let stage = Stage {
        session: id.into(),
        hash,
        expected,
        errors,
        interrupted,
        excluded,
        timeline: timeline.clone(),
        verified_gaps: None,
    };
    let mut tmp = NamedTempFile::new_in(src.parent().ok_or_else(invalid)?)?;
    serde_json::to_writer(&mut tmp, &stage).map_err(std::io::Error::other)?;
    tmp.as_file().sync_all()?;
    persist_named_noclobber(tmp, &meta(src)).map_err(|e| e.error)?;
    Ok(())
}
pub(super) fn recover_input(src: &Path, id: &str, tl: Option<&Timeline>) -> Result<bool, AppError> {
    if exists(src) {
        return Ok(true);
    }
    let path = src.with_extension("jsonl");
    if !path.is_file() {
        return Ok(false);
    }
    let first = BufReader::new(File::open(&path)?)
        .lines()
        .next()
        .transpose()?
        .unwrap_or_default();
    if !serde_json::from_str::<Value>(&first)
        .is_ok_and(|v| v["rid"].is_string() && v["rx"].is_i64() && v.get("origin").is_none())
    {
        return Ok(false);
    }
    freeze(
        src,
        id,
        &tl.cloned().unwrap_or_default(),
        1,
        1,
        0,
        HashSet::new(),
    )?;
    Ok(true)
}
pub(super) fn cleanup(src: &Path, id: &str) -> Result<(), AppError> {
    if !exists(src) {
        return Ok(());
    }
    let stage: Stage = serde_json::from_reader(File::open(meta(src))?).map_err(|_| invalid())?;
    if stage.session != id {
        return Err(invalid());
    }
    if let Some(hash) = stage.hash {
        let input = frozen(src);
        if input.try_exists()? {
            if file_sha256(&input)? != hash {
                return Err(invalid());
            }
            fs::remove_file(input)?;
        }
    }
    fs::remove_file(meta(src))?;
    Ok(())
}
struct Clip {
    summary: Summary,
    raw: Option<BufWriter<NamedTempFile>>,
    replay: Option<BufWriter<NamedTempFile>>,
}
fn line(
    out: &mut Option<BufWriter<NamedTempFile>>,
    dir: &Path,
    row: &Value,
) -> Result<(), AppError> {
    if out.is_none() {
        *out = Some(BufWriter::new(NamedTempFile::new_in(dir)?))
    }
    let file = out.as_mut().unwrap();
    serde_json::to_writer(&mut *file, row).map_err(std::io::Error::other)?;
    file.write_all(b"\n")?;
    Ok(())
}
fn publish(
    writer: BufWriter<NamedTempFile>,
    path: &Path,
    replace: Option<&String>,
) -> Result<(), AppError> {
    let tmp = writer.into_inner().map_err(|e| e.into_error())?;
    tmp.as_file().sync_all()?;
    if path.try_exists()? {
        if !path.symlink_metadata()?.is_file() {
            return Err(invalid());
        }
        let old = file_sha256(path)?;
        if old == file_sha256(tmp.path())? {
            return Ok(());
        }
        if Some(&old) != replace {
            return Err(invalid());
        }
        tmp.persist(path).map_err(|e| e.error)?;
    } else {
        persist_named_noclobber(tmp, path).map_err(|e| e.error)?;
    }
    Ok(())
}

pub(super) fn build(
    manifest: &SplitManifest,
    tl: Option<&Timeline>,
    durations: &[Option<i64>],
) -> Result<Tracks, AppError> {
    let src = Path::new(&manifest.source);
    let dir = src.parent().ok_or_else(invalid)?;
    let stage = read(src, &manifest.session_id)?;
    let timeline = tl.unwrap_or(&stage.timeline);
    let windows = super::clip_windows(durations).ok_or_else(invalid)?;
    if windows.len() != manifest.clips.len() || windows.is_empty() {
        return Err(invalid());
    }
    let changed = tl.is_some()
        && serde_json::to_vec(timeline).ok() != serde_json::to_vec(&stage.timeline).ok();
    let gaps = match &stage.verified_gaps {
        Some(gaps) if !changed => gaps.clone(),
        _ if stage.hash.is_some() => super::chat_gaps::find(manifest, timeline, &windows),
        _ => vec![],
    };
    if changed || stage.verified_gaps.is_none() {
        let updated = Stage {
            session: stage.session.clone(),
            hash: stage.hash.clone(),
            expected: stage.expected,
            errors: stage.errors,
            interrupted: stage.interrupted,
            excluded: stage.excluded.clone(),
            timeline: timeline.clone(),
            verified_gaps: Some(gaps.clone()),
        };
        let mut tmp = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut tmp, &updated).map_err(std::io::Error::other)?;
        tmp.as_file().sync_all()?;
        tmp.persist(meta(src)).map_err(|e| e.error)?;
    }
    // 重试始终从冻结的原始时钟出发，校正只影响回放映射，不再改动录像或扣减其时长。
    let mut corrected;
    let timeline = if gaps.is_empty() {
        timeline
    } else {
        corrected = timeline.clone();
        corrected.reconcile_chat_gaps(&gaps);
        &corrected
    };
    let end = windows.last().unwrap().1;
    let mut clips: Vec<_> = windows
        .iter()
        .map(|_| Clip {
            summary: Summary {
                complete: true,
                mapped: !timeline.runs().is_empty() && !timeline.chat_interrupted(),
                ..Default::default()
            },
            raw: None,
            replay: None,
        })
        .collect();
    clips[0].summary.errors = stage.errors;
    clips[0].summary.interrupted_ms = stage.interrupted;
    let mut owner = 0;
    let mut seen = 0;
    let mut pending = std::collections::BTreeMap::<(i64, u64), (usize, Value)>::new();
    let hold = timeline
        .cuts()
        .iter()
        .map(|c| c.overlap_ms)
        .max()
        .unwrap_or(0);
    if stage.hash.is_some() {
        for bytes in BufReader::new(File::open(frozen(src))?).split(b'\n') {
            let bytes = bytes?;
            if bytes.is_empty() {
                continue;
            }
            let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
                clips[owner].summary.invalid += 1;
                if clips[owner].raw.is_none() {
                    clips[owner].raw = Some(BufWriter::new(NamedTempFile::new_in(dir)?))
                }
                let w = clips[owner].raw.as_mut().unwrap();
                w.write_all(&bytes)?;
                w.write_all(b"\n")?;
                continue;
            };
            let (Some(rid), Some(rx), Some(t)) =
                (v["rid"].as_str(), v["rx"].as_i64(), v["t"].as_i64())
            else {
                clips[owner].summary.invalid += 1;
                line(&mut clips[owner].raw, dir, &v)?;
                continue;
            };
            seen += 1;
            if stage.excluded.contains(rid) {
                continue;
            }
            let mut pos = if timeline.runs().is_empty() {
                if stage.errors == 0 {
                    Position::At(t)
                } else {
                    Position::Unclear
                }
            } else {
                timeline.measured_chat_position(rx, end)
            };
            let play = match pos {
                Position::At(ms) if (0..end).contains(&ms) => {
                    // 平台跳过的音画仍占用成片时间，保留本段归属，不再扣时。
                    owner = windows.partition_point(|w| w.1 <= ms);
                    let next = gaps.partition_point(|&(_, end)| end <= ms);
                    if gaps.get(next).is_some_and(|&(start, _)| start <= ms) {
                        pos = Position::Gap;
                        None
                    } else {
                        Some((ms, ms - windows[owner].0))
                    }
                }
                _ => {
                    let before = timeline
                        .runs()
                        .iter()
                        .rev()
                        .find(|r| r.wall_end_ms <= rx)
                        .map(|r| r.media_end_ms);
                    if let Some(at) = before {
                        owner = windows.partition_point(|w| w.1 < at).min(windows.len() - 1)
                    }
                    None
                }
            };
            let clip = &mut clips[owner];
            clip.summary.raw += 1;
            v["origin"] = json!(manifest.session_id);
            v["play"] = json!(play.map(|p| p.1));
            if let Some((ms, local)) = play {
                clip.summary.replay += 1;
                let mut replay = v.clone();
                replay["t"] = json!(local);
                pending.insert((ms, seen), (owner, replay));
                while pending
                    .first_key_value()
                    .is_some_and(|((at, _), _)| *at < ms - hold)
                {
                    let (_, (i, msg)) = pending.pop_first().unwrap();
                    line(&mut clips[i].replay, dir, &msg)?;
                }
            } else if pos == Position::Gap {
                clip.summary.gap += 1;
                v["reason"] = json!("gap");
            } else {
                clip.summary.uncertain += 1;
                v["reason"] = json!("uncertain");
            }
            line(&mut clips[owner].raw, dir, &v)?;
        }
    }
    for (i, msg) in pending.into_values() {
        line(&mut clips[i].replay, dir, &msg)?
    }
    if stage.expected > seen {
        clips[0].summary.errors += stage.expected - seen
    }
    let mut result = Vec::new();
    let master = src.with_extension("jsonl");
    for (i, (mut clip, target)) in clips.into_iter().zip(&manifest.clips).enumerate() {
        let base = Path::new(&target.output);
        let track = base.with_extension("jsonl");
        let s = &mut clip.summary;
        s.complete = s.errors == 0 && s.invalid == 0;
        s.mapped &= s.complete && s.uncertain == 0 && s.gap == 0;
        if let Some(raw) = clip.raw {
            publish(raw, &base.with_extension("chat.raw.jsonl"), None)?
        }
        if let Some(replay) = clip.replay {
            publish(
                replay,
                &track,
                if track == master {
                    stage.hash.as_ref()
                } else {
                    None
                },
            )?;
            crate::postprocess::copy_profile_sidecar(&master, &track)?;
            result.push(Some((track.to_string_lossy().to_string(), s.replay as i64)));
        } else {
            if track == master && track.is_file() && Some(file_sha256(&track)?) == stage.hash {
                fs::remove_file(&track)?
            }
            result.push(None);
        }
        let mut timing = json!({"session":manifest.session_id,"clip":target.id,"window":windows[i],"timeline":timeline});
        if !gaps.is_empty() {
            timing["verifiedGaps"] = json!(&gaps)
        }
        chat_archive::write_map(base, s, &timing)?;
    }
    Ok(result)
}
pub(super) fn affected(src: &Path, timeline: &Timeline) -> Result<HashSet<u32>, AppError> {
    let stage = read(src, timeline.session_id())?;
    let mut keep = HashSet::new();
    if stage.hash.is_some() {
        for line in BufReader::new(File::open(frozen(src))?).lines() {
            let line = line?;
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["rid"]
                .as_str()
                .is_some_and(|id| stage.excluded.contains(id))
            {
                continue;
            }
            let Some(rx) = v["rx"].as_i64() else { continue };
            if let Some(part) = timeline.duplicate_at(rx) {
                keep.insert(part);
            } else if let Some((part, Position::Unclear | Position::Gap)) = timeline.prefix_info(rx)
            {
                keep.insert(part);
            }
        }
    }
    Ok(keep)
}

pub(super) async fn protect(src: &Path, timeline: &mut Timeline) -> Result<(), AppError> {
    let path = src.to_owned();
    let snapshot = timeline.clone();
    let mut keep = tokio::task::spawn_blocking(move || affected(&path, &snapshot))
        .await
        .map_err(|_| invalid())??;
    for part in timeline.duplicate_parts() {
        if !keep.contains(part) {
            continue;
        }
        // 整段重放可能从预测帧开始。不能让无法独立解码的残片破坏成片。
        let path = crate::segment::part_name(src, *part);
        if !crate::segment::whole_part_playable(Path::new(&path)).await {
            tracing::warn!(part, "重放分片未通过独立解码，消息保留在原始弹幕中");
            keep.remove(part);
        }
    }
    timeline.retain_chat_replays(keep).map_err(|_| invalid())
}
