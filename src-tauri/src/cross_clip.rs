//! 277 只分析已保存的相邻成片。检测不持有录制状态锁，也不改写原片时间轴。
pub(crate) mod detect;
mod plan;
pub(crate) mod policy;
pub(crate) mod profile;
pub(crate) mod sample;
pub(crate) mod space;
#[cfg(test)]
mod tests;
pub(crate) use plan::{check_merge_safe, prepare, ChatCheck, Preview, Receipt};
use policy::{OverlapReason, OverlapResult};
use sample::{DetectError, DetectOutcome};

use crate::{db::Db, error::AppError};
use base64::Engine;
use omnirec_ipc::RecordSession;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;

static ANALYSIS: Semaphore = Semaphore::const_new(1);
const WINDOW_MS: i64 = 15_000;

#[derive(serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    overlap_ms: i64,
    count: usize,
    checked: usize,
    confirmed: usize,
    /// 匹配证据不足或局部无法确认而保留的交界数（不含已可靠确认无重合）。
    insufficient: usize,
    /// 取样和分析完成、本次未发现重合的交界数。
    no_overlap: usize,
    complete: bool,
}

fn version_of(path: &Path) -> std::io::Result<String> {
    if !path.is_absolute() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update(meta.len().to_le_bytes());
    hash.update(format!("{:?}", meta.modified()?));
    let mut buf = vec![0u8; meta.len().min(65536) as usize];
    file.read_exact(&mut buf)?;
    hash.update(&buf);
    if meta.len() > buf.len() as u64 {
        file.seek(SeekFrom::End(-(buf.len() as i64)))?;
        file.read_exact(&mut buf)?;
        hash.update(&buf);
    }
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize()))
}

async fn version(path: &Path) -> Result<String, AppError> {
    let p = path.to_owned();
    tokio::task::spawn_blocking(move || version_of(&p))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| {
            AppError::User(
                crate::i18n::text("录像文件缺失或不可读", "Recording is missing or unreadable")
                    .into(),
            )
        })
}

fn file(row: &RecordSession, role: &str) -> Option<PathBuf> {
    match role {
        "source" if !row.source_deleted => row.source_path.as_ref(),
        "burn" if row.burn_state == "done" => row.burn_path.as_ref(),
        "main" => row.file_path.as_ref(),
        _ => None,
    }
    .map(PathBuf::from)
}

fn group(row: &RecordSession) -> &str {
    row.group_id.as_deref().unwrap_or(&row.id)
}

struct Pair<'a> {
    a: &'a RecordSession,
    b: &'a RecordSession,
    left: &'a Path,
    right: &'a Path,
}

fn pair_version(left_role: &str, right_role: &str, left: &str, right: &str) -> String {
    format!(
        "{left_role}-{right_role}:{}#{left}:{right}",
        policy::OVERLAP_GENERATION
    )
}

fn detect_failure(err: DetectError) -> AppError {
    let (zh, en) = match err {
        DetectError::Cancelled => (
            "合并检查已取消，原片已保留",
            "Overlap check was cancelled. Originals kept.",
        ),
        DetectError::Tool => (
            "无法启动媒体读取工具，未完成合并检查，原片已保留",
            "Media tools are unavailable. Merge check did not complete. Originals kept.",
        ),
        DetectError::Timeout => (
            "读取录像样本超时，未完成合并检查，原片已保留",
            "Reading recording samples timed out. Merge check did not complete. Originals kept.",
        ),
        DetectError::Changed => (
            "录像文件已缺失或发生变化，请重新检查合并",
            "Recording files are missing or changed. Review the merge again.",
        ),
        DetectError::Corrupt => (
            "录像尾部样本无法安全读取，未生成合并，原片已保留",
            "Recording tail samples could not be read safely. Merge was not created. Originals kept.",
        ),
    };
    AppError::User(crate::i18n::text(zh, en).into())
}

impl Pair<'_> {
    async fn key(&self) -> Result<String, AppError> {
        let role = |r: &RecordSession, p: &Path| {
            if r.file_path.as_deref().is_some_and(|x| Path::new(x) == p) {
                "main"
            } else {
                "source"
            }
        };
        Ok(pair_version(
            role(self.a, self.left),
            role(self.b, self.right),
            &version(self.left).await?,
            &version(self.right).await?,
        ))
    }
    async fn check(&self, db: &Db, analyze: bool) -> Result<Option<OverlapResult>, AppError> {
        let old = &self.a.id;
        let new = &self.b.id;
        let left_guard = db.use_media(old)?;
        let right_guard = db.use_media(new)?;
        let key = self.key().await?;
        let get = || db.cached_overlap(old, new, &key);
        let usable = |hit: OverlapResult| {
            hit.reason != OverlapReason::Confirmed || (1..WINDOW_MS).contains(&hit.overlap_ms)
        };
        if let Some(hit) = get()? {
            if usable(hit) {
                return Ok(Some(hit));
            }
        }
        // 下一段的点击只消费已有证据，不让用户等待分析。
        if !analyze || crate::process::shutting_down() {
            return Ok(None);
        }
        // 后台排队不能阻止用户清理文件。轮到时重新申请并检查版本。
        drop((left_guard, right_guard));
        let Ok(_permit) = ANALYSIS.acquire().await else {
            return Ok(None);
        };
        if crate::process::shutting_down() {
            return Ok(None);
        }
        let left = db.use_media(old)?;
        let right = db.use_media(new)?;
        if key != self.key().await? {
            return Ok(None);
        }
        if let Some(hit) = get()? {
            if usable(hit) {
                return Ok(Some(hit));
            }
        }
        // 探测和解码期间不持有媒体占用锁，完成后重新复核文件版本与身份。
        drop((left, right));
        let left_path = self.left.to_path_buf();
        let right_path = self.right.to_path_buf();
        let (a, b) = tokio::join!(profile::probe(&left_path), profile::probe(&right_path));
        let (Some(a), Some(b)) = (a, b) else {
            return Ok(None);
        };
        // 单轨无法佐证，不解码；保留该交界而不是写成已确认无重合。
        let outcome = if a.audio_streams == 1
            && b.audio_streams == 1
            && a.video_streams == 1
            && b.video_streams == 1
        {
            detect::detect(&left_path, &right_path, a.duration_ms, b.duration_ms).await
        } else {
            Ok(DetectOutcome::Insufficient)
        };
        let result = match outcome {
            Ok(DetectOutcome::Confirmed { overlap_ms })
                if (1..WINDOW_MS).contains(&overlap_ms)
                    && overlap_ms < a.duration_ms
                    && overlap_ms < b.duration_ms =>
            {
                OverlapResult {
                    overlap_ms,
                    reason: OverlapReason::Confirmed,
                }
            }
            Ok(DetectOutcome::Confirmed { .. }) | Ok(DetectOutcome::Insufficient) => {
                OverlapResult {
                    overlap_ms: 0,
                    reason: OverlapReason::Insufficient,
                }
            }
            Ok(DetectOutcome::NoOverlap) => OverlapResult {
                overlap_ms: 0,
                reason: OverlapReason::NoOverlap,
            },
            Err(DetectError::Cancelled) => return Ok(None),
            Err(err) => return Err(detect_failure(err)),
        };
        if crate::process::shutting_down() {
            return Ok(None);
        }
        let _left = db.use_media(old)?;
        let _right = db.use_media(new)?;
        if key != self.key().await? {
            return Ok(None);
        }
        db.store_overlap(old, new, &key, result.overlap_ms, result.reason)?;
        Ok(Some(result))
    }
}

// 短中间片不能在前一处和后一处被重复扣掉，先标记全部冲突再统一撤销。
fn disjoint(overlaps: &mut [i64], durations: &[i64]) {
    let mut keep = vec![true; overlaps.len()];
    for (i, edges) in overlaps.windows(2).enumerate() {
        if edges[0] > 0 && edges[1] > 0 && edges[0] + edges[1] >= durations[i + 1] {
            keep[i] = false;
            keep[i + 1] = false;
        }
    }
    for (ms, ok) in overlaps.iter_mut().zip(keep) {
        if !ok {
            *ms = 0
        }
    }
}

async fn group_data(
    db: &Db,
    id: &str,
    analyze: bool,
) -> Result<(Summary, Vec<(String, String, i64)>), AppError> {
    let rows = db.group_sessions(id)?;
    let pairs = db.clip_pairs(id)?;
    let mut info = Summary {
        complete: !rows.is_empty()
            && rows.iter().enumerate().all(|(i, r)| {
                r.clip_index == i as i64
                    && r.status != "recording"
                    && r.duration_ms > 0
                    && r.file_path
                        .as_deref()
                        .is_some_and(|p| Path::new(p).is_file())
            }),
        ..Default::default()
    };
    if db.pending_finalize_groups()?.contains(id) {
        info.complete = false;
        return Ok((info, vec![]));
    }
    let mut amounts = vec![0; rows.len().saturating_sub(1)];
    let mut reasons: Vec<Option<OverlapReason>> = vec![None; rows.len().saturating_sub(1)];
    for (i, ab) in rows.windows(2).enumerate() {
        let (a, b) = (&ab[0], &ab[1]);
        if !pairs.iter().any(|(l, r)| l == &a.id && r == &b.id) {
            continue;
        }
        info.count += 1;
        let (Some(left), Some(right)) = (file(a, "main"), file(b, "main")) else {
            continue;
        };
        let check = Pair {
            a,
            b,
            left: &left,
            right: &right,
        }
        .check(db, analyze)
        .await;
        if let Ok(Some(result)) = check {
            info.checked += 1;
            amounts[i] = result.overlap_ms;
            reasons[i] = Some(result.reason);
        }
    }
    disjoint(
        &mut amounts,
        &rows.iter().map(|r| r.duration_ms).collect::<Vec<_>>(),
    );
    for (i, reason) in reasons.iter().enumerate() {
        match reason {
            Some(OverlapReason::NoOverlap) => info.no_overlap += 1,
            Some(OverlapReason::Insufficient) => info.insufficient += 1,
            // 相邻两处重合合计覆盖中间段时双方都被撤回，按无法确认保留提示。
            Some(OverlapReason::Confirmed) if amounts[i] == 0 => info.insufficient += 1,
            _ => {}
        }
    }
    info.complete &= info.count == info.checked;
    info.overlap_ms = amounts.iter().sum();
    info.confirmed = amounts.iter().filter(|d| **d > 0).count();
    let pairs = rows
        .windows(2)
        .zip(amounts)
        .map(|(ab, d)| (ab[0].id.clone(), ab[1].id.clone(), d))
        .collect();
    Ok((info, pairs))
}

pub(crate) async fn summary(db: &Db, id: &str) -> Result<Summary, AppError> {
    Ok(group_data(db, id, true).await?.0)
}

pub(crate) async fn skip(
    db: &Db,
    old: &str,
    new: &str,
    left: &str,
    right: &str,
) -> Result<i64, AppError> {
    // 首版只对已逐轨核对的主文件应用，其他版本不能继承主文件的播放偏移。
    if left != "main" || right != "main" {
        return Ok(0);
    }
    let Some(a) = db.get_session(old)? else {
        return Ok(0);
    };
    let id = group(&a);
    let (_, pairs) = group_data(db, id, false).await?;
    let Some((_, _, ms)) = pairs.iter().find(|(l, r, _)| l == old && r == new) else {
        return Ok(0);
    };
    if *ms == 0 || !db.clip_pairs(id)?.iter().any(|(l, r)| l == old && r == new) {
        return Ok(0);
    }
    let Some(b) = db.get_session(new)? else {
        return Ok(0);
    };
    let (Some(x), Some(y)) = (file(&a, left), file(&b, right)) else {
        return Ok(0);
    };
    let result = Pair {
        a: &a,
        b: &b,
        left: &x,
        right: &y,
    }
    .check(db, false)
    .await?;
    Ok(
        if result.is_some_and(|r| r.reason == OverlapReason::Confirmed && r.overlap_ms == *ms)
            && plan::skip_safe(db, &b, *ms).await
        {
            *ms
        } else {
            0
        },
    )
}

pub(crate) fn schedule(db: &Arc<Db>, session: Option<&str>) {
    let db = db.clone();
    let requested = session.map(str::to_owned);
    tauri::async_runtime::spawn(async move {
        let Ok(mut groups) = db.pending_clip_groups() else {
            return;
        };
        if let Some(session) = requested {
            let Ok(Some(a)) = db.get_session(&session) else {
                return;
            };
            groups.retain(|g| g == group(&a));
        }
        for g in groups {
            if crate::process::shutting_down() {
                break;
            }
            let _ = summary(&db, &g).await;
        }
    });
}

#[cfg(test)]
mod range_tests {
    use super::*;
    #[test]
    fn conflicting_short_clip_does_not_shorten_either_neighbor() {
        let mut d = [1500, 2000, 3000, 1200];
        disjoint(&mut d, &[9000, 3000, 5000, 9000, 9000]);
        assert_eq!(d, [0, 0, 0, 1200]);
    }

    #[test]
    fn cache_key_uses_current_generation() {
        let key = pair_version("main", "main", "left-hash", "right-hash");
        assert_eq!(
            key,
            format!(
                "main-main:{}#left-hash:right-hash",
                policy::OVERLAP_GENERATION
            )
        );
        assert!(!key.contains(":v2#"));
        assert!(policy::is_current_generation(&key));
    }
}

#[tauri::command]
pub(crate) async fn media_chat_protected(
    state: tauri::State<'_, crate::state::AppState>,
    old_id: String,
    new_id: String,
) -> Result<bool, AppError> {
    let _command = state.admit_media_command().await?;
    let db = &state.db;
    crate::danmaku::require_session(db, &old_id)?;
    crate::danmaku::require_session(db, &new_id)?;
    let _old = db.use_media(&old_id)?;
    let _new = db.use_media(&new_id)?;
    let (Some(old), Some(new)) = (db.get_session(&old_id)?, db.get_session(&new_id)?) else {
        return Ok(false);
    };
    let id = group(&old);
    if !db
        .clip_pairs(id)?
        .iter()
        .any(|(l, r)| l == &old_id && r == &new_id)
    {
        return Ok(false);
    }
    let (_, pairs) = group_data(db, id, false).await?;
    let Some((_, _, ms)) = pairs
        .into_iter()
        .find(|(l, r, ms)| l == &old_id && r == &new_id && *ms > 0)
    else {
        return Ok(false);
    };
    Ok(plan::check_skip_safe(db, &new, ms).await == plan::ChatCheck::Protected)
}
