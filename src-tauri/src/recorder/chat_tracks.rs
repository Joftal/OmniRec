//! 收尾只从冻结的接收文件派生。分割、重试、裁剪回退均不能再拿回放轨作输入。
use super::{chat_clock::Position, internal_scan::Hit, timeline::Timeline, SplitManifest};
use crate::{
    chat_archive::{self, Summary},
    error::AppError,
    fsutil::{file_sha256, persist_named_noclobber},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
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

struct ProtectedEvent {
    rx: i64,
    reliable_ms: Option<i64>,
}

#[derive(Clone, Copy)]
struct HitWindow {
    media_start: i64,
    media_end: i64,
    wall_start: i64,
    wall_end: i64,
    run_wall_start: i64,
    run_wall_end: i64,
}

fn protection_events(
    src: &Path,
    stage: &Stage,
    timeline: &Timeline,
) -> Result<Vec<ProtectedEvent>, AppError> {
    if stage.errors != 0 {
        return Err(invalid());
    }
    if stage.hash.is_none() {
        return if stage.expected == 0 {
            Ok(Vec::new())
        } else {
            Err(invalid())
        };
    }
    let mut seen = 0u64;
    let end = timeline.duration_ms();
    let mut events = Vec::new();
    for line in BufReader::new(File::open(frozen(src))?).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line).map_err(|_| invalid())?;
        let (Some(id), Some(rx), Some(_)) = (v["rid"].as_str(), v["rx"].as_i64(), v["t"].as_i64())
        else {
            return Err(invalid());
        };
        seen += 1;
        if stage.excluded.contains(id) {
            continue;
        }
        let reliable_ms = match timeline.trusted_chat_position(rx) {
            Position::At(ms) if (0..end).contains(&ms) => Some(ms),
            _ => None,
        };
        events.push(ProtectedEvent { rx, reliable_ms });
    }
    if seen != stage.expected {
        return Err(invalid());
    }
    Ok(events)
}

async fn part_duration_ms(
    src: &Path,
    part: u32,
    cache: &mut HashMap<u32, Option<i64>>,
) -> Option<i64> {
    if let Some(value) = cache.get(&part) {
        return *value;
    }
    let path = PathBuf::from(crate::segment::part_name(src, part));
    let value = crate::post::media_duration_ms(&path)
        .await
        .and_then(|ms| i64::try_from(ms).ok())
        .filter(|ms| *ms > 0);
    cache.insert(part, value);
    value
}

async fn hit_window(
    src: &Path,
    hit: &Hit,
    first_part: u32,
    anchor_first: u32,
    anchor: (i64, i64, i64, i64, i64),
    cache: &mut HashMap<u32, Option<i64>>,
) -> Option<HitWindow> {
    let (media_start, media_end, wall_start, wall_end, overlap) = anchor;
    let overlap = overlap.max(0);
    let mut prior_ms = 0i64;
    for part in anchor_first..first_part {
        let duration = part_duration_ms(src, part, cache).await?;
        prior_ms = prior_ms.checked_add(duration)?;
    }
    let media_origin = media_start.checked_sub(overlap)?.checked_add(prior_ms)?;
    let hit_start = media_origin.checked_add(hit.start_ms)?;
    let mut hit_end = media_origin.checked_add(hit.end_ms)?;
    if let Some(tail) = hit.terminal {
        // 进度上报使用包时间，扫描计入末包时长和解码重排。只有已保留双轨
        // 全部落入实测区间且偏差很小时才容许这点差异，弹幕仍核对到整段末尾。
        if media_origin.checked_add(tail.retained_ms)? > media_end
            || hit_end.saturating_sub(media_end) > 250
        {
            return None;
        }
        hit_end = media_end;
    }
    let lower = media_start.checked_sub(overlap)?;
    if hit_start < lower || hit_end > media_end || hit_start > hit_end {
        return None;
    }
    let wall_start_ms = wall_start.checked_add(hit_start.checked_sub(media_start)?)?;
    let wall_end_ms = wall_start.checked_add(hit_end.checked_sub(media_start)?)?;
    let run_wall_start = wall_start.saturating_sub(overlap);
    Some(HitWindow {
        media_start: hit_start,
        media_end: hit_end,
        wall_start: wall_start_ms,
        wall_end: wall_end_ms,
        run_wall_start,
        run_wall_end: wall_end,
    })
}

fn events_allow_hit(events: &[ProtectedEvent], window: &HitWindow) -> bool {
    let start = events.partition_point(|event| event.rx < window.wall_start);
    let end = events.partition_point(|event| event.rx <= window.wall_end);
    if start > end
        || events[start..end]
            .iter()
            .any(|event| event.reliable_ms.is_none())
    {
        return false;
    }
    // 前后最近可靠位置之间仍无法定位的消息不能排除属于本处，保守撤销。
    let lower = events[..start]
        .iter()
        .rev()
        .find(|event| event.reliable_ms.is_some_and(|ms| ms <= window.media_start))
        .map_or(window.run_wall_start, |event| event.rx);
    let upper = events[end..]
        .iter()
        .find(|event| event.reliable_ms.is_some_and(|ms| ms >= window.media_end))
        .map_or(window.run_wall_end, |event| event.rx);
    let lo = events.partition_point(|event| event.rx < lower);
    let hi = events.partition_point(|event| event.rx <= upper);
    lo <= hi
        && events[lo..hi]
            .iter()
            .all(|event| event.reliable_ms.is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InternalHitDecision {
    Allow,
    Protected,
    Unverified,
}

pub(super) struct InternalProtection {
    pub(super) kept: Vec<Hit>,
    pub(super) protected: usize,
    pub(super) unverified: usize,
}

async fn hit_allows(
    src: &Path,
    timeline: &Timeline,
    hit: &Hit,
    events: &[ProtectedEvent],
    cache: &mut HashMap<u32, Option<i64>>,
) -> InternalHitDecision {
    let Some(first_part) = hit
        .spans
        .iter()
        .filter(|span| span.first)
        .map(|span| span.part)
        .min()
    else {
        return InternalHitDecision::Unverified;
    };
    let Some((anchor_first, media_start, media_end, wall_start, wall_end, overlap)) =
        timeline.run_anchor_for_part(first_part)
    else {
        return InternalHitDecision::Unverified;
    };
    let overlap = overlap.max(0);
    let broad_start = wall_start.saturating_sub(overlap);
    let broad_end = wall_end;
    let (run_start, run_end) = (broad_start.min(broad_end), broad_start.max(broad_end));
    let broad_first = events.partition_point(|event| event.rx < run_start);
    let broad_last = events.partition_point(|event| event.rx <= run_end);
    if broad_first == broad_last {
        return InternalHitDecision::Allow;
    }
    let Some(window) = hit_window(
        src,
        hit,
        first_part,
        anchor_first,
        (media_start, media_end, wall_start, wall_end, overlap),
        cache,
    )
    .await
    else {
        return InternalHitDecision::Unverified;
    };
    let window = HitWindow {
        run_wall_start: run_start,
        run_wall_end: run_end,
        ..window
    };
    if let Some(tail) = hit.terminal {
        // 即使原时钟能定位，落在被删除的尾巴上的新消息也没有后续画面可承接。
        let Some(limit) = window
            .media_start
            .checked_add(tail.retained_ms.saturating_sub(hit.start_ms))
        else {
            return InternalHitDecision::Unverified;
        };
        if events[broad_first..broad_last]
            .iter()
            .any(|event| event.reliable_ms.is_some_and(|ms| ms >= limit))
        {
            return InternalHitDecision::Protected;
        }
    }
    if events_allow_hit(events, &window) {
        InternalHitDecision::Allow
    } else {
        InternalHitDecision::Protected
    }
}

/// 核对片内重复处的新弹幕：区分已确认弹幕保护（`protected`）与定位工具/时间窗失败（`unverified`）。
/// 调用者仅在有归档时调用，并负责把错误与数量单独计入任务结果。
pub(super) async fn protect_internal_classified(
    src: &Path,
    timeline: &Timeline,
    hits: Vec<Hit>,
) -> Result<InternalProtection, AppError> {
    if hits.is_empty() {
        return Ok(InternalProtection {
            kept: hits,
            protected: 0,
            unverified: 0,
        });
    }
    let source = src.to_owned();
    let frozen_timeline = timeline.clone();
    let mut events = tokio::task::spawn_blocking(move || {
        let stage = read(&source, frozen_timeline.session_id())?;
        protection_events(&source, &stage, &frozen_timeline)
    })
    .await
    .map_err(|_| invalid())??;
    if events.is_empty() {
        return Ok(InternalProtection {
            kept: hits,
            protected: 0,
            unverified: 0,
        });
    }
    events.sort_by_key(|event| event.rx);
    let mut cache = HashMap::new();
    let mut kept = Vec::with_capacity(hits.len());
    let mut protected = 0usize;
    let mut unverified = 0usize;
    for hit in hits {
        match hit_allows(src, timeline, &hit, &events, &mut cache).await {
            InternalHitDecision::Allow => kept.push(hit),
            InternalHitDecision::Protected => protected = protected.saturating_add(1),
            InternalHitDecision::Unverified => unverified = unverified.saturating_add(1),
        }
    }
    Ok(InternalProtection {
        kept,
        protected,
        unverified,
    })
}

#[cfg(test)]
pub(super) async fn protect_internal(
    src: &Path,
    timeline: &Timeline,
    hits: Vec<Hit>,
) -> Result<Vec<Hit>, AppError> {
    Ok(protect_internal_classified(src, timeline, hits).await?.kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::internal_scan::Span;
    use crate::recorder::timeline::Progress;

    fn span(part: u32, first: bool) -> Span {
        let range = if first { [0, 2] } else { [2, 4] };
        Span {
            part,
            video: range,
            audio: range,
            first,
        }
    }

    fn hit_on(part: u32, start_ms: i64, end_ms: i64) -> Hit {
        Hit {
            spans: vec![span(part, true), span(part, false)],
            start_ms,
            end_ms,
            audio_rate: 48_000,
            audio_samples: 1024,
            terminal: None,
        }
    }

    fn write_events(src: &Path, rows: &[(i64, &str)]) {
        let mut file = BufWriter::new(File::create(src.with_extension("jsonl")).unwrap());
        for (index, (rx, rid)) in rows.iter().enumerate() {
            let row = json!({"t": index as i64, "rx": rx, "rid": rid, "c": "666"});
            serde_json::to_writer(&mut file, &row).unwrap();
            file.write_all(b"\n").unwrap();
        }
    }

    fn linear_timeline(src: &Path, w: i64) -> Timeline {
        let mut timeline = Timeline::default();
        timeline.set_session("s1");
        timeline.update(src, w, 0, &Progress::fixed_at(10_000, None, w, w + 10_000));
        timeline
    }

    fn strip_clock(timeline: &Timeline) -> Timeline {
        let mut value = serde_json::to_value(timeline).unwrap();
        value.as_object_mut().unwrap().remove("clock");
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn event_bracket_rejects_unlocated_messages_only_between_reliable_anchors() {
        let window = HitWindow {
            media_start: 2_000,
            media_end: 3_000,
            wall_start: 2_000,
            wall_end: 3_000,
            run_wall_start: 0,
            run_wall_end: 10_000,
        };
        let event = |rx, reliable_ms| ProtectedEvent { rx, reliable_ms };
        // 可疑区内有可靠位置：保持原位置，允许修复。
        assert!(events_allow_hit(
            &[event(1_000, Some(1_000)), event(2_500, Some(2_500))],
            &window
        ));
        // 可疑区内无法定位：只撤销这一处。
        assert!(!events_allow_hit(
            &[
                event(1_000, Some(1_000)),
                event(2_500, None),
                event(4_000, Some(4_000))
            ],
            &window
        ));
        // 两个可靠锚点之间、可疑区外的无法定位消息也不能排除。
        assert!(!events_allow_hit(
            &[
                event(1_000, Some(1_000)),
                event(3_500, None),
                event(4_000, Some(4_000)),
            ],
            &window
        ));
        // 已落在可靠锚点之外的消息不受该处影响。
        assert!(events_allow_hit(
            &[
                event(500, None),
                event(1_000, Some(1_000)),
                event(4_000, Some(4_000)),
                event(6_000, None),
            ],
            &window
        ));
    }

    #[tokio::test]
    async fn hit_window_uses_prior_actual_part_durations_and_refuses_missing() {
        let src = Path::new("/nonexistent/live.flv");
        let w = 1_000_000;
        let hit = hit_on(1, 1_000, 3_000);
        let anchor = (0, 30_000, w, w + 30_000, 0);
        // 片 0 之前没有别的片，命中从片 1 起点后 1 秒开始，必须加上片 0 实际时长。
        let mut cache = HashMap::new();
        cache.insert(0, Some(5_000));
        let window = hit_window(src, &hit, 1, 0, anchor, &mut cache)
            .await
            .unwrap();
        assert_eq!(window.media_start, 6_000);
        assert_eq!(window.media_end, 8_000);
        assert_eq!(window.wall_start, w + 6_000);
        assert_eq!(window.wall_end, w + 8_000);
        // 取不到实际片长时不能仅凭相对片时假定起点，保守放弃定位。
        let mut missing = HashMap::new();
        missing.insert(0, None);
        assert!(hit_window(src, &hit, 1, 0, anchor, &mut missing)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn reject_incomplete_chat_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("live.flv");
        let tl = linear_timeline(&src, 1_000_000);
        write_events(&src, &[(1_001_000, "batch:0")]);
        freeze(&src, "s1", &tl, 2, 0, 0, Default::default()).unwrap();
        assert!(protect_internal(&src, &tl, vec![hit_on(0, 1_000, 3_000)])
            .await
            .is_err());
    }

    #[tokio::test]
    async fn protect_internal_requires_archive_and_keeps_all_without_messages() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("live.flv");
        let w = 1_000_000;
        let timeline = linear_timeline(&src, w);
        let hit = hit_on(0, 2_000, 4_000);
        // 没有封存归档时明确报错，由调用者计入保护数量。
        assert!(protect_internal(&src, &timeline, vec![hit.clone()])
            .await
            .is_err());
        // 有归档但零条消息：不存在受影响的新弹幕。
        freeze(&src, "s1", &timeline, 0, 0, 0, Default::default()).unwrap();
        let kept = protect_internal(&src, &timeline, vec![hit.clone()])
            .await
            .unwrap();
        assert_eq!(kept, vec![hit]);
    }

    #[tokio::test]
    async fn protect_internal_keeps_reliably_located_messages_and_revokes_unclear_clock() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("live.flv");
        let w = 1_000_000;
        let timeline = linear_timeline(&src, w);
        let hit = hit_on(0, 2_000, 4_000);
        // 命中区内收到的新消息在原始进度时钟下有唯一位置，时间关系不变，保留修复。
        write_events(&src, &[(w + 3_000, "batch:0")]);
        freeze(&src, "s1", &timeline, 1, 0, 0, Default::default()).unwrap();
        let kept = protect_internal(&src, &timeline, vec![hit.clone()])
            .await
            .unwrap();
        assert_eq!(kept, vec![hit.clone()]);
        // 同一消息在无可信时钟时无法确认落点，只撤销这一处。
        let legacy = strip_clock(&timeline);
        let kept = protect_internal(&src, &legacy, vec![hit.clone()])
            .await
            .unwrap();
        assert!(kept.is_empty());

        // 命中区外、仍位于同一有界区间且可定位的消息不影响该处。
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("live.flv");
        let outside_tl = linear_timeline(&outside, w);
        write_events(&outside, &[(w + 8_000, "batch:0")]);
        freeze(&outside, "s1", &outside_tl, 1, 0, 0, Default::default()).unwrap();
        let kept = protect_internal(&outside, &outside_tl, vec![hit.clone()])
            .await
            .unwrap();
        assert_eq!(kept, vec![hit]);
    }

    #[tokio::test]
    async fn terminal_replay_keeps_messages_beyond_retained_media() {
        for (offset, end, safe) in [
            (8_200, 10_067, true),
            (9_600, 10_067, false),
            (8_200, 10_500, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("tail.flv");
            let w = 1_000_000;
            let timeline = linear_timeline(&src, w);
            let mut hit = hit_on(0, 8_000, end);
            hit.terminal = Some(crate::recorder::internal_scan::TerminalReplay {
                copies: 1,
                retained_ms: 9_500,
            });
            write_events(&src, &[(w + offset, "batch:0")]);
            freeze(&src, "s1", &timeline, 1, 0, 0, Default::default()).unwrap();
            let kept = protect_internal(&src, &timeline, vec![hit]).await.unwrap();
            assert_eq!(!kept.is_empty(), safe);
        }
    }

    #[tokio::test]
    async fn protect_internal_revokes_only_hit_with_unsafe_new_chat() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("live.flv");
        let w = 1_000_000;
        let mut timeline = Timeline::default();
        timeline.set_session("s1");
        timeline.update(&src, w, 0, &Progress::fixed_at(10_000, None, w, w + 10_000));
        timeline.gap(&src);
        timeline.update(
            &src,
            w,
            1,
            &Progress::fixed_at(10_000, None, w + 20_000, w + 30_000),
        );
        let legacy = strip_clock(&timeline);
        let safe_hit = hit_on(0, 1_000, 2_000);
        let unsafe_hit = hit_on(1, 1_000, 2_000);
        // 消息落在第 2 个进程区间；旧时间轴无时钟，无法安全放置，只保护第二处。
        write_events(&src, &[(w + 25_000, "batch:0")]);
        freeze(&src, "s1", &legacy, 1, 0, 0, Default::default()).unwrap();
        let kept = protect_internal(&src, &legacy, vec![safe_hit.clone(), unsafe_hit])
            .await
            .unwrap();
        assert_eq!(kept, vec![safe_hit]);
    }

    #[tokio::test]
    async fn protect_internal_classified_marks_missing_part_duration_as_unverified() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("multi.flv");
        let w = 1_000_000;
        let timeline = linear_timeline(&src, w);
        // first_part=1 > anchor_first=0 且分片 0 不存在，定位工具无法测时 -> unverified 而非 protected。
        let missing_duration_hit = hit_on(1, 1_000, 2_000);
        write_events(&src, &[(w + 2_000, "batch:0")]);
        freeze(&src, "s1", &timeline, 1, 0, 0, Default::default()).unwrap();
        let result = protect_internal_classified(&src, &timeline, vec![missing_duration_hit])
            .await
            .unwrap();
        assert!(result.kept.is_empty());
        assert_eq!(result.protected, 0);
        assert_eq!(result.unverified, 1);
    }
}
