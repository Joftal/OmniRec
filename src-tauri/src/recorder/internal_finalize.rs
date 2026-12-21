//! 291 片内重复检测的后端接线辅助：
//! - 按录制代次（有效区间）与连续片号分组，逐组只读扫描；
//! - 合并续录裁剪/纯重复/前序候选冲突与弹幕保护结论；
//! - 持久化汇总，并在成功登记后用 `task_event_once` 幂等写入一条结果事件。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::db::{Db, RetainedCounts};
use crate::segment;

use super::internal_scan::{self, Hit};
use super::overlap::Cut;
use super::splicing;
use super::timeline::Timeline;
use super::{chat_tracks, ClipPlan, SplitManifest};

/// 当前支持的最高收尾清单版本（v6 增加 291 片内检查/修复汇总）。
pub(super) const MANIFEST_VERSION: u8 = 6;
pub(super) const MANIFEST_MIN_VERSION: u8 = 1;

/// 旧清单没有该字段时按普通录像读取；只有涉及 291 的清单才写入。
pub(crate) const INTERNAL_STAGE: &str = "internal_repair";
pub(super) const CHECKING_STAGE_NAME: &str = "checking_media";
pub(super) const SAVED_PREFIX: &str = "录像已保存。";

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

/// 291 检查与修复的持久汇总（不含已应用候选本身，后者保存在裁剪回执里）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct InternalRepairSummary {
    /// 至少一个有效分片未能完成时间检查（工具缺失、超时、损坏等）。
    #[serde(default)]
    pub(crate) scan_incomplete: bool,
    /// 因弹幕时间依据不足而保护、保留重复内容的事件数。
    #[serde(default)]
    pub(crate) protected: u32,
    /// 弹幕归档未就绪或读取校验失败而保守保留的事件数（不归因于独有弹幕保护）。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub(crate) protected_unverified: u32,
    /// 与裁剪/前序候选/分割/准备校验冲突而撤销的事件数。
    #[serde(default)]
    pub(crate) unsafe_count: u32,
    /// 自动修复整体失败并保留原片/回退原片。
    #[serde(default)]
    pub(crate) fallback: bool,
    /// 续录保护结论附带的可定位位置，纯文本（如 `文件名 00:30`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) locations: Vec<String>,
    /// 只记录本场已校验的产物，键只含文件名，支持整体迁移录像根目录。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) outputs: BTreeMap<String, String>,
}

impl InternalRepairSummary {
    pub(super) fn is_reportable(&self, applied: usize) -> bool {
        applied > 0
            || self.scan_incomplete
            || self.protected > 0
            || self.protected_unverified > 0
            || self.unsafe_count > 0
            || self.fallback
            || !self.locations.is_empty()
    }
}

/// 扫描与保护后的候选结论。
#[derive(Default)]
pub(super) struct Discovery {
    pub(super) positions: Vec<(u32, i64)>,
    /// 已通过裁剪/前序冲突与弹幕保护的候选。
    pub(super) hits: Vec<Hit>,
    pub(super) protected: u32,
    pub(super) protected_unverified: u32,
    pub(super) unsafe_count: u32,
    pub(super) scan_incomplete: bool,
}

/// 收尾清单版本是否在支持范围内。未知版本必须中止恢复并保留原件。
pub(super) fn manifest_version_supported(manifest: &SplitManifest) -> bool {
    (MANIFEST_MIN_VERSION..=MANIFEST_VERSION).contains(&manifest.version)
}

/// 旧版清单不应携带 291 字段；版本与内容不一致时按未知/损坏处理。
pub(super) fn manifest_internal_consistent(manifest: &SplitManifest) -> bool {
    if manifest.version >= 6 {
        return manifest.internal_summary.is_some();
    }
    let has_internal = manifest.internal_summary.is_some()
        || manifest
            .splicing
            .as_ref()
            .is_some_and(|receipt| !receipt.internal.is_empty())
        || manifest
            .fallback
            .as_ref()
            .and_then(|fallback| fallback.previous_splicing.as_ref())
            .is_some_and(|receipt| !receipt.internal.is_empty());
    !has_internal
}

/// 回退原片时把 291 失败结论写入清单，供后续成功登记后汇总。
pub(super) fn mark_internal_fallback(manifest: &mut SplitManifest) {
    let has_internal = manifest.internal_summary.is_some()
        || manifest
            .splicing
            .as_ref()
            .is_some_and(|receipt| !receipt.internal.is_empty())
        || manifest
            .fallback
            .as_ref()
            .and_then(|fallback| fallback.previous_splicing.as_ref())
            .is_some_and(|receipt| !receipt.internal.is_empty());
    if !has_internal {
        return;
    }
    manifest.version = manifest.version.max(MANIFEST_VERSION);
    manifest
        .internal_summary
        .get_or_insert_with(InternalRepairSummary::default)
        .fallback = true;
}

/// 按 `timeline.runs()` 的录制代次范围切出可安全检查的连续分片组。
///
/// 只在同一有效区间（同一正式写入进程）内、片号连续且未被整片跳过的分片才进入同组。
/// 分组同时报告正式区间内应有的分片是否缺失/不可读。
fn scan_plan(
    source: &Path,
    timeline: &Timeline,
    excluded: &[u32],
) -> (Vec<Vec<(u32, PathBuf)>>, bool) {
    let mut parts = BTreeMap::new();
    for part in segment::collect_parts(source) {
        let Some(index) = segment::part_index(&part) else {
            continue;
        };
        if std::fs::metadata(&part).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            parts.insert(index, part);
        }
    }
    let mut runs: Vec<(u32, u32)> = timeline
        .runs()
        .iter()
        .map(|run| (run.first_part, run.last_part))
        .collect();
    if runs.is_empty() {
        return (Vec::new(), false);
    }
    runs.sort_unstable_by_key(|(first, _)| *first);
    let excluded_set: HashSet<u32> = excluded.iter().copied().collect();
    let missing = runs.iter().any(|(first, last)| {
        (*first..=*last).any(|index| !parts.contains_key(&index) && !excluded_set.contains(&index))
    });
    if parts.is_empty() {
        return (Vec::new(), missing);
    }
    let bounds: Vec<(u32, Option<u32>)> = runs
        .iter()
        .enumerate()
        .map(|(index, (first, _))| (*first, runs.get(index + 1).map(|next| next.0)))
        .filter(|(first, next)| next.is_none_or(|next| next > *first))
        .collect();
    (group_parts(&parts, &bounds, &excluded_set), missing)
}

fn group_parts(
    parts: &BTreeMap<u32, PathBuf>,
    bounds: &[(u32, Option<u32>)],
    excluded: &HashSet<u32>,
) -> Vec<Vec<(u32, PathBuf)>> {
    let mut groups = Vec::new();
    for (lower, upper) in bounds {
        let entries = match upper {
            Some(upper) => parts.range(*lower..*upper),
            None => parts.range(*lower..),
        };
        let mut chunk: Vec<(u32, PathBuf)> = Vec::new();
        for (index, path) in entries {
            if excluded.contains(index) {
                if !chunk.is_empty() {
                    groups.push(std::mem::take(&mut chunk));
                }
                continue;
            }
            if chunk
                .last()
                .is_some_and(|(previous, _)| previous.saturating_add(1) != *index)
            {
                groups.push(std::mem::take(&mut chunk));
            }
            chunk.push((*index, path.clone()));
        }
        if !chunk.is_empty() {
            groups.push(chunk);
        }
    }
    groups
}

/// 扫描有效分片并按裁剪/纯重复、前序候选、弹幕归档顺序过滤候选。
///
/// `progress(index, total)` 在每组检查前后各调用一次，`index` 为 1 基分片位置。
pub(super) async fn discover<F>(
    source: &Path,
    timeline: &Timeline,
    cuts: &[Cut],
    dups: &[u32],
    has_archive: bool,
    archive_ready: bool,
    mut progress: F,
) -> Discovery
where
    F: FnMut(usize, usize),
{
    let (groups, missing_parts) = scan_plan(source, timeline, dups);
    let total: usize = groups.iter().map(Vec::len).sum();
    let mut raw_hits = Vec::new();
    let mut scan_incomplete = missing_parts;
    let mut done = 0usize;
    for group in &groups {
        // 单组失败只标记该范围未完整检查，其他组仍继续。
        match internal_scan::scan_with_progress(group, |index| progress(done + index, total)).await
        {
            Ok(mut hits) => raw_hits.append(&mut hits),
            Err(err) => {
                scan_incomplete = true;
                tracing::warn!(
                    %err,
                    first = group.first().map(|(part, _)| *part).unwrap_or(0),
                    parts = group.len(),
                    "片内重复检查未完成，保留该组分片原内容"
                );
            }
        }
        done += group.len();
    }
    if groups.is_empty() {
        return Discovery {
            positions: vec![],
            hits: Vec::new(),
            protected: 0,
            protected_unverified: 0,
            unsafe_count: 0,
            scan_incomplete,
        };
    }
    raw_hits.sort_by(|left, right| {
        let key = |hit: &Hit| {
            (
                hit.spans.first().map_or(u32::MAX, |span| span.part),
                hit.start_ms,
                hit.end_ms,
            )
        };
        key(left).cmp(&key(right))
    });
    let positions = raw_hits
        .iter()
        .filter_map(|h| Some((h.spans.first()?.part, h.end_ms)))
        .collect();
    let mut safe: Vec<Hit> = Vec::with_capacity(raw_hits.len());
    let mut unsafe_count = 0u32;
    for hit in raw_hits {
        // 缺片或被排除片也会切断扫描分组。组尾不一定是本次连续写入的真正末尾。
        let false_tail = hit.terminal.is_some()
            && !timeline
                .runs()
                .iter()
                .any(|run| run.last_part == hit.spans[0].part);
        if false_tail || splicing::internal_conflicts(&hit, cuts, dups, &safe) {
            unsafe_count = unsafe_count.saturating_add(1);
            tracing::info!(
                start_ms = hit.start_ms,
                end_ms = hit.end_ms,
                "片内重复候选与续录保护或前序候选冲突，保留重复内容"
            );
        } else {
            safe.push(hit);
        }
    }
    let mut hits = safe;
    let mut protected = 0u32;
    let mut protected_unverified = 0u32;
    if !hits.is_empty() {
        if !has_archive {
            // 未开启弹幕录制：无需弹幕归属核对。
        } else if !archive_ready {
            protected_unverified = hits.len().min(u32::MAX as usize) as u32;
            hits.clear();
            tracing::warn!("弹幕归档未就绪，保留全部片内重复候选范围");
        } else {
            let before = hits.len();
            match chat_tracks::protect_internal_classified(
                source,
                timeline,
                std::mem::take(&mut hits),
            )
            .await
            {
                Ok(outcome) => {
                    protected = outcome.protected.min(u32::MAX as usize) as u32;
                    protected_unverified = outcome.unverified.min(u32::MAX as usize) as u32;
                    hits = outcome.kept;
                }
                Err(err) => {
                    protected_unverified = before.min(u32::MAX as usize) as u32;
                    hits.clear();
                    tracing::warn!(%err, "无法核对弹幕时间位置，保留片内重复内容");
                }
            }
        }
    }
    Discovery {
        positions,
        hits,
        protected,
        protected_unverified,
        unsafe_count,
        scan_incomplete,
    }
}

/// 用实际分割后的文件名和片内位置标记交接处，未知时不猜时间。
pub(super) async fn locations(
    source: &Path,
    clips: &[super::ManifestClip],
    positions: &[(u32, i64)],
) -> Vec<String> {
    let mut result = vec![];
    let mut durations = BTreeMap::new();
    for &(part, offset) in positions.iter().take(16) {
        let Some(clip) = clips
            .iter()
            .find(|c| part >= c.start && c.end.is_none_or(|end| part < end))
        else {
            continue;
        };
        let Some(name) = Path::new(&clip.output).file_name() else {
            continue;
        };
        let mut elapsed = Some(offset);
        for index in clip.start..part {
            let ms = if let Some(&ms) = durations.get(&index) {
                ms
            } else {
                let file = PathBuf::from(segment::part_name(source, index));
                let ms = crate::post::media_duration_ms(&file)
                    .await
                    .and_then(|n| i64::try_from(n).ok());
                durations.insert(index, ms);
                ms
            };
            elapsed = elapsed.zip(ms).and_then(|(a, b)| a.checked_add(b));
            if elapsed.is_none() {
                break;
            }
        }
        if let Some(ms) = elapsed {
            let sec = ms.max(0) / 1000;
            result.push(format!(
                "{} {:02}:{:02}:{:02}",
                name.to_string_lossy(),
                sec / 3600,
                sec / 60 % 60,
                sec % 60
            ));
        }
    }
    result
}

/// 准备失败时，分别核对各候选，避免无条件丢弃最后一处正确修复。
/// 只有组合才出错时，每轮撤销最后一个依赖项。总预算限制重复探测和重封装成本。
pub(super) async fn isolate_failed(
    source: &Path,
    cuts: &[Cut],
    dups: &[u32],
    hits: &mut Vec<Hit>,
    budget: &mut usize,
) {
    if hits.len() <= 1 || *budget == 0 {
        hits.clear();
        return;
    }
    let before = hits.len();
    let mut safe = Vec::new();
    for hit in hits.drain(..) {
        if *budget == 0 || crate::process::shutting_down() {
            break;
        }
        *budget -= 1;
        if segment::Prepared::build_internal(source, cuts, dups, std::slice::from_ref(&hit))
            .await
            .is_ok()
        {
            safe.push(hit);
        }
    }
    if safe.len() == before {
        safe.pop();
    }
    *hits = safe;
}

/// 从候选里仅去掉跨越冲突分界的事件；每轮至少减少一项。
pub(super) fn drop_hits_for_split_conflicts(
    hits: &[Hit],
    plans: &[ClipPlan],
    conflicts: &[usize],
) -> Vec<Hit> {
    let ranges: Vec<(u32, Option<u32>)> = conflicts
        .iter()
        .filter_map(|index| plans.get(*index))
        .map(|plan| (plan.start, plan.end))
        .collect();
    hits.iter()
        .filter(|hit| {
            let crosses = |boundary: u32| {
                hit.spans.iter().any(|s| s.part < boundary)
                    && hit.spans.iter().any(|s| s.part >= boundary)
            };
            !ranges
                .iter()
                .any(|(start, end)| crosses(*start) || end.is_some_and(crosses))
        })
        .cloned()
        .collect()
}

fn key(path: &Path) -> Result<String, String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .ok_or_else(|| "成片路径不合法".into())
}

async fn digest(path: &Path) -> Result<String, String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::fsutil::file_sha256(&path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub(super) async fn note_product(manifest: &mut SplitManifest, path: &Path) -> Result<(), String> {
    if let Some(summary) = manifest.internal_summary.as_mut() {
        let name = key(path)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = summary.outputs.entry(name) {
            entry.insert(digest(path).await?);
        }
    }
    Ok(())
}

pub(super) async fn verify_products(manifest: &SplitManifest) -> Result<(), String> {
    let Some(summary) = manifest.internal_summary.as_ref() else {
        return Ok(());
    };
    let mut seen = HashSet::new();
    for clip in &manifest.clips {
        for file in [
            Some(&clip.output),
            Some(&clip.path),
            clip.final_path.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !seen.insert(file) {
                continue;
            }
            let path = Path::new(file);
            match tokio::fs::metadata(path).await {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.to_string()),
                Ok(meta) if meta.is_file() && meta.len() == 0 => continue,
                Ok(_) => {}
            }
            let expected = summary
                .outputs
                .get(&key(path)?)
                .ok_or("同名文件没有本场发布凭据，已保留原件")?;
            if digest(path).await? != *expected {
                return Err("成片已被替换，已保留原件供核对".into());
            }
        }
    }
    Ok(())
}

/// 统计 `chat_tracks::protect` 在时间轴上实际撤销的裁剪与恢复的纯重复分片处数。
pub(super) fn count_cancelled_splicing(
    cuts_before: &[Cut],
    cuts_after: &[Cut],
    dups_before: &[u32],
    dups_after: &[u32],
) -> usize {
    let cancelled_cuts = cuts_before
        .iter()
        .filter(|cut| !cuts_after.contains(cut))
        .count();
    let restored_dups = dups_before
        .iter()
        .filter(|part| !dups_after.contains(part))
        .count();
    cancelled_cuts.saturating_add(restored_dups)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoundaryRetainedKind {
    Overlap,
    Cut,
    Unclassified,
}

/// 区分封口接缝复核未应用的原因：仅明确归属时才计入对应分类，其余保留为未分类。
pub(super) fn classify_boundary_unconfirmed(reason: &str) -> BoundaryRetainedKind {
    match reason {
        "cut_mismatch" | "decision_conflict" => BoundaryRetainedKind::Cut,
        "duplicate_preserved" => BoundaryRetainedKind::Unclassified,
        "recheck_limit"
        | "no_comparable_range"
        | "recheck_deadline"
        | "recheck_timeout"
        | "pending"
        | "unknown"
        | "insufficient" => BoundaryRetainedKind::Overlap,
        _ => BoundaryRetainedKind::Unclassified,
    }
}

/// 汇总续录/交接侧保留处数；已有 `retained` 时不再重复计入 `fallback.previous_splicing`。
pub(super) fn continuation_retained_counts(
    retained: Option<RetainedCounts>,
    fallback_splicing: Option<&splicing::ManifestSplicing>,
) -> RetainedCounts {
    if let Some(counts) = retained {
        return counts.normalized();
    }
    let fallback_unclassified = fallback_splicing.map_or(0, |receipt| {
        receipt
            .cuts
            .len()
            .saturating_add(receipt.duplicate_parts.len())
    });
    RetainedCounts::from_legacy(fallback_unclassified)
}

/// 汇总写入 `session_retained`（供 RecordingReport 读取）的最终保留处数。
pub(super) fn report_retained_counts(
    summary: Option<&InternalRepairSummary>,
    retained: Option<RetainedCounts>,
    fallback_splicing: Option<&splicing::ManifestSplicing>,
) -> RetainedCounts {
    let mut total = continuation_retained_counts(retained, fallback_splicing);
    if let Some(summary) = summary {
        total.add_chat(summary.protected as usize);
        total.add_unclassified(summary.protected_unverified as usize);
        total.add_cut(summary.unsafe_count as usize);
    }
    total.normalized()
}

/// 生成与 docs/304 §5.1 一致的保留原因子句；未分类差额使用旧通用保留文案，不归因弹幕。
pub(super) fn retained_clauses(counts: RetainedCounts) -> Vec<String> {
    let counts = counts.normalized();
    let mut clauses = Vec::new();
    if counts.chat > 0 {
        clauses.push(format!(
            "因保留独有弹幕，{} 处重复内容未裁剪，回放时可能重复。",
            counts.chat
        ));
    }
    if counts.overlap > 0 {
        clauses.push(format!(
            "{} 处交界无法确认是否重复，已保留全部内容。",
            counts.overlap
        ));
    }
    if counts.cut > 0 {
        clauses.push(format!(
            "{} 处无法确认安全切点，已保留全部内容。",
            counts.cut
        ));
    }
    let unclassified = counts.unclassified();
    if unclassified > 0 {
        clauses.push(format!(
            "有 {unclassified} 处交界无法安全去重，已保留全部内容，回放时可能重复。"
        ));
    }
    clauses
}

/// 为续录/同档跨来源交付生成完整的标准任务提示文本。
pub(super) fn retained_notice_message(counts: RetainedCounts) -> Option<String> {
    let clauses = retained_clauses(counts);
    if clauses.is_empty() {
        return None;
    }
    let mut message = String::from(SAVED_PREFIX);
    for clause in clauses {
        message.push_str(&clause);
    }
    Some(message)
}

/// 旧“续录去重未完成”提示是否仍适用：仅旧清单缺少分类记录且存在续录回退/怀疑重叠时为真。
/// 已有 `manifest.retained` 时改用分类子句，不再追加模糊的旧续录警告。
pub(super) fn legacy_overlap_warning(manifest: &SplitManifest) -> bool {
    if manifest.retained.is_some() {
        return false;
    }
    if manifest.suspected_overlap {
        return true;
    }
    manifest
        .fallback
        .as_ref()
        .and_then(|fallback| fallback.previous_splicing.as_ref())
        .is_some_and(|receipt| !receipt.cuts.is_empty() || !receipt.duplicate_parts.is_empty())
}

/// 生成前端约定的结果消息纯文本；没有任何需要说明的结果时返回 None。
#[cfg(test)]
pub(super) fn summary_message(
    summary: &InternalRepairSummary,
    applied: usize,
    legacy_overlap: bool,
) -> Option<String> {
    summary_message_with_retained(summary, applied, RetainedCounts::default(), legacy_overlap)
}

pub(super) fn summary_message_with_retained(
    summary: &InternalRepairSummary,
    applied: usize,
    continuation_retained: RetainedCounts,
    legacy_overlap: bool,
) -> Option<String> {
    let mut clauses: Vec<String> = Vec::new();
    if applied > 0 {
        clauses.push(format!("已修复 {applied} 处重复画面和声音，保留原画质。"));
    }
    if summary.protected > 0 {
        clauses.push(format!(
            "有 {} 处因弹幕时间无法确认，保留了重复内容。",
            summary.protected
        ));
    }
    if summary.protected_unverified > 0 {
        clauses.push(format!(
            "有 {} 处未能核对弹幕归档，保留了重复内容。",
            summary.protected_unverified
        ));
    }
    if summary.unsafe_count > 0 {
        clauses.push(format!(
            "有 {} 处无法安全修复，保留了重复内容。",
            summary.unsafe_count
        ));
    }
    if summary.scan_incomplete {
        clauses.push("部分分片未能完成检查，已保留原内容。".to_string());
    }
    if summary.fallback {
        clauses.push("自动修复未完成，部分画面和声音可能重复。".to_string());
    }
    clauses.extend(retained_clauses(continuation_retained));
    if legacy_overlap {
        clauses.push("续录去重未完成，断流附近可能出现重复画面和声音。".to_string());
    }
    if clauses.is_empty() {
        return None;
    }
    let mut message = String::from(SAVED_PREFIX);
    for clause in clauses {
        message.push_str(&clause);
    }
    if !summary.locations.is_empty() {
        message.push_str("位置：");
        message.push_str(&summary.locations.join("、"));
    }
    Some(message)
}

/// 成功登记后写入一条持久任务事件；同一会话重复恢复/重试不会重复追加。
///
/// 返回 `Ok(true)` 表示已生成（或此前已存在）291 汇总事件，调用方不再单独发旧提示。
pub(super) fn emit_repair_summary(
    db: &Db,
    manifest: &SplitManifest,
    legacy_overlap: bool,
) -> Result<bool, String> {
    let applied = manifest
        .splicing
        .as_ref()
        .map_or(0, |receipt| receipt.internal.len());
    let default_summary;
    let summary = match manifest.internal_summary.as_ref() {
        Some(summary) => summary,
        None if applied > 0 => {
            default_summary = InternalRepairSummary::default();
            &default_summary
        }
        None => return Ok(false),
    };
    // 仅显式写入 manifest.retained 的清单使用分类/未分类子句；
    // 旧清单（manifest.retained 为 None）走 legacy_overlap，避免同一处回退被提示两次。
    let continuation = manifest
        .retained
        .map(RetainedCounts::normalized)
        .unwrap_or_default();
    let Some(message) =
        summary_message_with_retained(summary, applied, continuation, legacy_overlap)
    else {
        return Ok(false);
    };
    let event = omnirec_ipc::TaskEvent {
        id: 0,
        task_id: format!("finalize:notice:{}:internal", manifest.session_id),
        run_id: Some(format!("session:{}", manifest.session_id)),
        kind: "finalize".to_string(),
        stage: INTERNAL_STAGE.to_string(),
        state: "done".to_string(),
        percent: 100,
        message: Some(message),
        at: crate::db::now_ts(),
    };
    db.task_event_once(&event)
        .map(|_| true)
        .map_err(|err| err.to_string())
}

/// 实时任务进度文案：正在检查录像，第 N / M 个分片。
pub(super) fn checking_message(index: usize, total: usize) -> String {
    format!(
        "正在检查录像，第 {} / {} 个分片",
        index.min(total).max(1),
        total.max(1)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::internal_scan::Span;

    fn hit(part: u32, first: bool) -> Hit {
        Hit {
            spans: vec![Span {
                part,
                video: [0, 10],
                audio: [0, 10],
                first,
            }],
            start_ms: 1000,
            end_ms: 2000,
            audio_rate: 48_000,
            audio_samples: 1024,
            terminal: None,
        }
    }

    fn plan(start: u32, end: Option<u32>) -> ClipPlan {
        ClipPlan {
            start,
            end,
            reason: None,
            started_at: 0,
            ended_at: 0,
            media: None,
        }
    }

    #[test]
    fn groups_only_contiguous_parts_within_same_run() {
        let mut parts = BTreeMap::new();
        for index in 0..6u32 {
            parts.insert(index, PathBuf::from(format!("r.{index}.ts")));
        }
        // 第二段录制从片 3 开始；片 1 是纯重复被跳过；片 5 与前面不连续。
        let bounds = vec![(0u32, Some(3u32)), (3u32, None)];
        let excluded: HashSet<u32> = [1, 5].into_iter().collect();
        let groups = group_parts(&parts, &bounds, &excluded);
        let indices: Vec<Vec<u32>> = groups
            .iter()
            .map(|group| group.iter().map(|(index, _)| *index).collect())
            .collect();
        assert_eq!(indices, vec![vec![0], vec![2], vec![3, 4]]);
    }

    #[test]
    fn groups_do_not_join_across_missing_part_numbers() {
        let mut parts = BTreeMap::new();
        parts.insert(0, PathBuf::from("a"));
        parts.insert(2, PathBuf::from("c"));
        let groups = group_parts(&parts, &[(0, None)], &HashSet::new());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0].0, 0);
        assert_eq!(groups[1][0].0, 2);
    }

    #[test]
    fn summary_messages_match_frontend_contract() {
        let mut summary = InternalRepairSummary {
            scan_incomplete: true,
            protected: 1,
            protected_unverified: 0,
            unsafe_count: 2,
            fallback: true,
            locations: vec!["录像 00:30".into(), "录像 04:31".into()],
            outputs: Default::default(),
        };
        assert_eq!(
            summary_message(&summary, 1, true).unwrap(),
            "录像已保存。已修复 1 处重复画面和声音，保留原画质。有 1 处因弹幕时间无法确认，保留了重复内容。有 2 处无法安全修复，保留了重复内容。部分分片未能完成检查，已保留原内容。自动修复未完成，部分画面和声音可能重复。续录去重未完成，断流附近可能出现重复画面和声音。位置：录像 00:30、录像 04:31"
        );
        assert_eq!(
            summary_message(&InternalRepairSummary::default(), 1, false).unwrap(),
            "录像已保存。已修复 1 处重复画面和声音，保留原画质。"
        );
        assert_eq!(
            summary_message(
                &InternalRepairSummary {
                    protected: 2,
                    ..Default::default()
                },
                0,
                false
            )
            .unwrap(),
            "录像已保存。有 2 处因弹幕时间无法确认，保留了重复内容。"
        );
        assert_eq!(
            summary_message(
                &InternalRepairSummary {
                    fallback: true,
                    ..Default::default()
                },
                0,
                false
            )
            .unwrap(),
            "录像已保存。自动修复未完成，部分画面和声音可能重复。"
        );
        assert_eq!(
            summary_message(&InternalRepairSummary::default(), 0, true).unwrap(),
            "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。"
        );
        summary.protected = 0;
        summary.unsafe_count = 0;
        summary.scan_incomplete = false;
        summary.fallback = false;
        summary.locations.clear();
        assert_eq!(summary_message(&summary, 0, false), None);
        assert!(!InternalRepairSummary::default().is_reportable(0));
        assert!(InternalRepairSummary::default().is_reportable(1));
    }

    #[test]
    fn split_conflict_preserves_independent_events_in_the_same_clip() {
        let mut crossing = hit(2, true);
        crossing.spans.push(hit(3, false).spans.remove(0));
        let inner = hit(3, true);
        let hits = vec![crossing, inner.clone()];
        let plans = vec![plan(0, Some(3)), plan(3, Some(6)), plan(6, None)];
        assert_eq!(
            drop_hits_for_split_conflicts(&hits, &plans, &[0, 1]),
            vec![inner]
        );
        assert_eq!(drop_hits_for_split_conflicts(&hits, &plans, &[2]), hits);
    }

    #[test]
    fn checking_message_uses_expected_progress_wording() {
        assert_eq!(checking_message(4, 12), "正在检查录像，第 4 / 12 个分片");
        assert_eq!(checking_message(0, 0), "正在检查录像，第 1 / 1 个分片");
    }

    #[test]
    fn retained_notice_and_report_counts_distinguish_all_causes() {
        let counts = RetainedCounts::from_parts(3, 2, 1, 4);
        assert_eq!(
            retained_notice_message(counts).unwrap(),
            "录像已保存。因保留独有弹幕，3 处重复内容未裁剪，回放时可能重复。2 处交界无法确认是否重复，已保留全部内容。1 处无法确认安全切点，已保留全部内容。有 4 处交界无法安全去重，已保留全部内容，回放时可能重复。"
        );
        assert_eq!(retained_notice_message(RetainedCounts::default()), None);

        let unverified = InternalRepairSummary {
            protected_unverified: 2,
            ..Default::default()
        };
        assert!(unverified.is_reportable(0));
        assert_eq!(
            summary_message(&unverified, 0, false).unwrap(),
            "录像已保存。有 2 处未能核对弹幕归档，保留了重复内容。"
        );

        let mut prev = splicing::ManifestSplicing::default();
        prev.duplicate_parts.push(2);
        let with_existing = report_retained_counts(
            Some(&unverified),
            Some(RetainedCounts::from_parts(1, 0, 0, 1)),
            Some(&prev),
        );
        assert_eq!(with_existing, RetainedCounts::from_parts(1, 0, 0, 3));

        let legacy_fallback = report_retained_counts(None, None, Some(&prev));
        assert_eq!(legacy_fallback, RetainedCounts::from_legacy(1));

        // 旧清单（retained=None）搭配 fallback.previous_splicing 时，任务提示只保留一条旧未分类告警，不重复计数。
        let legacy_summary = InternalRepairSummary::default();
        assert_eq!(
            summary_message_with_retained(&legacy_summary, 0, RetainedCounts::default(), true)
                .unwrap(),
            "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。"
        );

        let cut = Cut {
            old_part: 0,
            new_part: 1,
            keep_video: 10,
            keep_audio: 10,
            audio_shift_us: 0,
            video_offset_us: 0,
            overlap_ms: 1500,
        };
        assert_eq!(
            count_cancelled_splicing(std::slice::from_ref(&cut), &[], &[2], &[]),
            2
        );
        assert_eq!(
            count_cancelled_splicing(
                std::slice::from_ref(&cut),
                std::slice::from_ref(&cut),
                &[2],
                &[2]
            ),
            0
        );
        assert_eq!(
            classify_boundary_unconfirmed("unknown"),
            BoundaryRetainedKind::Overlap
        );
        assert_eq!(
            classify_boundary_unconfirmed("recheck_timeout"),
            BoundaryRetainedKind::Overlap
        );
        assert_eq!(
            classify_boundary_unconfirmed("cut_mismatch"),
            BoundaryRetainedKind::Cut
        );
        assert_eq!(
            classify_boundary_unconfirmed("decision_conflict"),
            BoundaryRetainedKind::Cut
        );
        assert_eq!(
            classify_boundary_unconfirmed("duplicate_preserved"),
            BoundaryRetainedKind::Unclassified
        );
    }
}
