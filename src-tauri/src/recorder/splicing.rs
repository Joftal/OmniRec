//! 重建处重叠裁剪与原片回退的输入校验、摘要和 Prepared 构建（266 §5.3–§5.4）。
//!
//! 只处理已经由 `boundary` 确认、并由 `timeline` 持久化的决定：
//! - 校验会话、片号、原始分片指纹与时间轴摘要，拒绝错配输入；
//! - 通过 `segment::Prepared` 在临时文件上裁剪，绝不改写原始分片；
//! - 记录保留片元数据与原件摘要，供分割清单恢复时复验。

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::internal_scan::{Hit, Span};
use super::overlap::Cut;
use super::timeline::Timeline;
use crate::segment::{self, Prepared};

const SPLICING_VERSION_V1: u32 = 1;
const SPLICING_VERSION: u32 = 2;

type PartMeta = (u32, u64, i64);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PartFingerprint {
    pub(crate) part: u32,
    pub(crate) size: u64,
    pub(crate) mtime: i64,
    #[serde(default)]
    sha256: String,
}

/// 写入 `SplitManifest` 的可选裁剪回执；旧版本清单没有该字段时按普通录像恢复。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ManifestSplicing {
    #[serde(default)]
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) cuts: Vec<Cut>,
    #[serde(default)]
    pub(crate) duplicate_parts: Vec<u32>,
    /// Prepared 保留的有效分片元数据 `(片号, 实际大小, 原始 mtime 秒)`。
    #[serde(default)]
    pub(crate) retained: Vec<PartMeta>,
    /// 裁剪输入的原件指纹；恢复前必须与磁盘原件一致。
    #[serde(default)]
    pub(crate) originals: Vec<PartFingerprint>,
    /// 有效时间轴映射摘要（不含弹幕校正记录，可在校正后复用）。
    #[serde(default)]
    pub(crate) timeline_sha256: String,
    /// 裁剪决定（cuts + duplicate_parts，v2 还含 internal）的输入摘要。
    #[serde(default)]
    pub(crate) decisions_sha256: String,
    /// 片内重复修复决定（v2 新增）；v1 回执没有该字段时必须为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) internal: Vec<Hit>,
}

/// 将未被时间窗口接受的试录原件移出分片集合，不删除。仅针对同一场最后一次试启动。
/// 目录在第一次确实需要移动时创建，独占新目录，不覆盖之前隔离的同名分片。
pub(super) async fn isolate_trial(source: &Path, first: u32) -> Result<(), String> {
    let source = source.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut quarantined = None;
        for part in segment::try_collect_parts(&source)? {
            if !segment::part_index(&part).is_some_and(|n| n >= first) {
                continue;
            }
            let dest = match quarantined.as_ref() {
                Some(dir) => dir,
                None => quarantined.insert(
                    tempfile::Builder::new()
                        .prefix(".omnirec-late-")
                        .tempdir_in(source.parent().unwrap_or(Path::new(".")))?
                        .keep(),
                ),
            };
            let name = part
                .file_name()
                .ok_or_else(|| std::io::Error::other("无分片名"))?;
            std::fs::rename(&part, dest.join(name))?;
        }
        if quarantined.is_some() {
            tracing::warn!(first, "等待期间未确认有效新增，试录原件已单独保留");
        }
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())
}

pub(crate) fn normalize_decisions(cuts: &[Cut], duplicate_parts: &[u32]) -> (Vec<Cut>, Vec<u32>) {
    let mut cuts = cuts.to_vec();
    cuts.sort_by_key(|cut| (cut.new_part, cut.old_part));
    cuts.dedup();
    let mut duplicate_parts = duplicate_parts.to_vec();
    duplicate_parts.sort_unstable();
    duplicate_parts.dedup();
    (cuts, duplicate_parts)
}

fn decisions_digest_v1(cuts: &[Cut], duplicate_parts: &[u32]) -> String {
    let body = serde_json::to_vec(&serde_json::json!({
        "version": SPLICING_VERSION_V1,
        "cuts": cuts,
        "duplicate_parts": duplicate_parts,
    }))
    .unwrap_or_default();
    sha256_hex(&body)
}

fn decisions_digest_v2(cuts: &[Cut], duplicate_parts: &[u32], internal: &[Hit]) -> String {
    let body = serde_json::to_vec(&serde_json::json!({
        "version": SPLICING_VERSION,
        "cuts": cuts,
        "duplicate_parts": duplicate_parts,
        "internal": internal,
    }))
    .unwrap_or_default();
    sha256_hex(&body)
}

/// 回执版本与片内决定必须匹配：v1 只能无片内决定，v2 必须实际携带片内决定。
fn check_receipt_version(receipt: &ManifestSplicing) -> Result<(), String> {
    match receipt.version {
        SPLICING_VERSION_V1 if receipt.internal.is_empty() => Ok(()),
        SPLICING_VERSION_V1 => Err("v1 裁剪回执不能包含内部修复决定".into()),
        SPLICING_VERSION if !receipt.internal.is_empty() => Ok(()),
        SPLICING_VERSION => Err("v2 裁剪回执缺少内部修复决定".into()),
        _ => Err("裁剪回执版本不受支持".into()),
    }
}

fn ranges_overlap(a: [u64; 2], b: [u64; 2]) -> bool {
    a[0] < a[1] && b[0] < b[1] && a[0] < b[1] && b[0] < a[1]
}

fn range_overlaps_tail(range: [u64; 2], keep: u64) -> bool {
    range[0] < range[1] && range[1] > keep
}

fn span_has_packets(span: &Span) -> bool {
    span.video[0] < span.video[1] || span.audio[0] < span.audio[1]
}

/// 校验单处片内重复决定的结构：A/B 两侧齐全、包范围合法、同片同轨互不重叠。
pub(crate) fn validate_internal_shape(hit: &Hit) -> Result<(), &'static str> {
    if hit.start_ms < 0
        || hit.end_ms <= hit.start_ms
        || hit.audio_rate == 0
        || hit.audio_samples == 0
    {
        return Err("内部修复可疑区间非法");
    }
    if hit.spans.is_empty() {
        return Err("内部修复缺少分片范围");
    }
    let mut totals = [[0u64; 2]; 2];
    let first_part = hit.spans[0].part;
    if hit.spans.len() > 4 {
        return Err("内部修复超出相邻片范围");
    }
    for (index, span) in hit.spans.iter().enumerate() {
        if span.video[0] > span.video[1] || span.audio[0] > span.audio[1] {
            return Err("内部修复包范围非法");
        }
        if !span_has_packets(span) || span.part.abs_diff(first_part) > 1 || span.part < first_part {
            return Err("内部修复缺少连续的分片");
        }
        for (track, [lo, hi]) in [span.video, span.audio].into_iter().enumerate() {
            let n = &mut totals[usize::from(!span.first)][track];
            *n = n.checked_add(hi - lo).ok_or("内部修复包数越界")?;
        }
        for prev in &hit.spans[..index] {
            if prev.part == span.part
                && (ranges_overlap(prev.video, span.video)
                    || ranges_overlap(prev.audio, span.audio))
            {
                return Err("内部修复轨迹范围重叠");
            }
        }
    }
    if hit.terminal.is_some() {
        if !hit.valid_terminal_layout() {
            return Err("内部修复尾部副本与原始范围不一致");
        }
    } else if totals[0].contains(&0) || totals[0] != totals[1] {
        return Err("内部修复缺少保留或丢弃范围");
    }
    for video in [true, false] {
        let mut seq: Vec<_> = hit
            .spans
            .iter()
            .filter_map(|s| {
                let [lo, hi] = if video { s.video } else { s.audio };
                (lo != hi).then_some((s.part, lo, hi, s.first))
            })
            .collect();
        seq.sort_unstable();
        if seq.windows(2).any(|pair| {
            let [(part, _, hi, keep), (next, lo, _, keep_next)] = pair else {
                unreachable!()
            };
            (!keep && *keep_next) || (part == next && hi != lo) || (part != next && *lo != 0)
        }) {
            return Err("内部修复双轨包顺序不连续");
        }
    }
    Ok(())
}

/// 片内修复与已有裁剪、纯重复或更早片内决定是否范围冲突。
/// 同一包的保留/丢弃归属只能有一个决定；已有安全决定优先于片内修复。
pub(crate) fn internal_conflicts(hit: &Hit, cuts: &[Cut], dups: &[u32], earlier: &[Hit]) -> bool {
    for (index, span) in hit.spans.iter().enumerate() {
        if span.video[0] > span.video[1] || span.audio[0] > span.audio[1] {
            return true;
        }
        for prev in &hit.spans[..index] {
            if prev.part == span.part
                && (ranges_overlap(prev.video, span.video)
                    || ranges_overlap(prev.audio, span.audio))
            {
                return true;
            }
        }
        if dups.contains(&span.part) {
            return true;
        }
        if cuts
            .iter()
            .any(|cut| span.part > cut.old_part && span.part < cut.new_part)
        {
            return true;
        }
        for cut in cuts.iter().filter(|cut| cut.old_part == span.part) {
            if cut.keep_video == 0 || cut.keep_audio == 0 {
                return true;
            }
            if span_has_packets(span)
                && (range_overlaps_tail(span.video, cut.keep_video)
                    || range_overlaps_tail(span.audio, cut.keep_audio))
            {
                return true;
            }
        }
    }
    for cut in cuts {
        let touches_before = hit.spans.iter().any(|span| span.part <= cut.old_part);
        let touches_after = hit.spans.iter().any(|span| span.part >= cut.new_part);
        if touches_before && touches_after {
            return true;
        }
    }
    earlier.iter().any(|prev| {
        hit.spans.iter().any(|a| {
            prev.spans.iter().any(|b| {
                a.part == b.part
                    && (ranges_overlap(a.video, b.video) || ranges_overlap(a.audio, b.audio))
            })
        })
    })
}

fn validate_internal(
    internal: &[Hit],
    cuts: &[Cut],
    duplicate_parts: &[u32],
    originals: &[PartFingerprint],
) -> Result<(), String> {
    let parts: HashSet<u32> = originals.iter().map(|item| item.part).collect();
    for (index, hit) in internal.iter().enumerate() {
        validate_internal_shape(hit).map_err(str::to_string)?;
        if hit.spans.iter().any(|span| !parts.contains(&span.part)) {
            return Err("内部修复引用了不存在的分片号".into());
        }
        if internal_conflicts(hit, cuts, duplicate_parts, &internal[..index]) {
            return Err("内部修复范围与已有决定冲突".into());
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn part_meta(part: &Path) -> Result<Option<PartFingerprint>, String> {
    let Some(index) = segment::part_index(part) else {
        return Ok(None);
    };
    let meta = std::fs::metadata(part)
        .map_err(|err| format!("读取原始分片失败（{}）：{err}", part.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    Ok(Some(PartFingerprint {
        part: index,
        size: meta.len(),
        mtime,
        sha256: crate::fsutil::file_sha256(part)
            .map_err(|e| format!("原始分片 {index} 摘要失败：{e}"))?,
    }))
}

/// 仅在已有裁剪决定时于阻塞线程流式计算，避免同尺寸、同修改时间的文件被当作原件。
async fn collect_originals(source: &Path) -> Result<Vec<PartFingerprint>, String> {
    let source = source.to_owned();
    tokio::task::spawn_blocking(move || collect_originals_sync(&source))
        .await
        .map_err(|err| err.to_string())?
}

fn collect_originals_sync(source: &Path) -> Result<Vec<PartFingerprint>, String> {
    let parts =
        segment::try_collect_parts(source).map_err(|err| format!("读取原始分片目录失败：{err}"))?;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(fingerprint) = part_meta(&part)? {
            out.push(fingerprint);
        }
    }
    out.sort_by_key(|fingerprint| fingerprint.part);
    Ok(out)
}

fn validate_decisions(
    cuts: &[Cut],
    duplicate_parts: &[u32],
    originals: &[PartFingerprint],
) -> Result<(), String> {
    let parts: HashSet<u32> = originals.iter().map(|item| item.part).collect();
    let duplicates: HashSet<u32> = duplicate_parts.iter().copied().collect();
    if duplicate_parts.len() != duplicates.len() {
        return Err("纯重复分片存在重复编号".into());
    }
    if duplicate_parts.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("纯重复分片未按片号升序".into());
    }
    let mut prev_new = None;
    for cut in cuts {
        if cut.old_part >= cut.new_part {
            return Err("裁剪决定片号顺序非法".into());
        }
        if cut.overlap_ms < 0 {
            return Err("裁剪重叠长度非法".into());
        }
        if prev_new.is_some_and(|prev| cut.new_part <= prev) {
            return Err("裁剪重建位置重复或乱序".into());
        }
        prev_new = Some(cut.new_part);
        if !parts.contains(&cut.old_part) || !parts.contains(&cut.new_part) {
            return Err("裁剪决定引用了不存在的分片号".into());
        }
        if duplicates.contains(&cut.old_part) || duplicates.contains(&cut.new_part) {
            return Err("裁剪决定与纯重复分片冲突".into());
        }
    }
    for part in duplicate_parts {
        if !parts.contains(part) {
            return Err("纯重复分片号不在原始分片内".into());
        }
    }
    Ok(())
}

fn validate_metas(metas: &[PartMeta], originals: &[PartFingerprint]) -> Result<(), String> {
    if metas.is_empty() {
        return Err("裁剪后没有可合并的保留分片".into());
    }
    let by_part: std::collections::HashMap<u32, &PartFingerprint> =
        originals.iter().map(|item| (item.part, item)).collect();
    let mut prev = None;
    for (part, size, mtime) in metas {
        if prev.is_some_and(|prev| *part <= prev) {
            return Err("保留分片号重复或乱序".into());
        }
        prev = Some(*part);
        let Some(original) = by_part.get(part) else {
            return Err("保留分片号不在原始分片内".into());
        };
        if *size == 0 {
            return Err("保留分片为空".into());
        }
        if *mtime != original.mtime {
            return Err("保留分片修改时间与原件不一致".into());
        }
    }
    Ok(())
}

fn build_receipt(
    cuts: Vec<Cut>,
    duplicate_parts: Vec<u32>,
    internal: Vec<Hit>,
    metas: Vec<PartMeta>,
    originals: Vec<PartFingerprint>,
    timeline: &Timeline,
) -> ManifestSplicing {
    let (version, decisions_sha256) = if internal.is_empty() {
        (
            SPLICING_VERSION_V1,
            decisions_digest_v1(&cuts, &duplicate_parts),
        )
    } else {
        (
            SPLICING_VERSION,
            decisions_digest_v2(&cuts, &duplicate_parts, &internal),
        )
    };
    ManifestSplicing {
        version,
        cuts,
        duplicate_parts,
        retained: metas,
        originals,
        timeline_sha256: timeline.mapping_sha256(),
        decisions_sha256,
        internal,
    }
}

/// 收尾前构建 Prepared 并生成裁剪回执；失败时不改动任何原始分片。
pub(crate) async fn prepare(
    source: &Path,
    cuts: &[Cut],
    duplicate_parts: &[u32],
    timeline: &Timeline,
) -> Result<(Prepared, Vec<PartMeta>, ManifestSplicing), String> {
    let (cuts, duplicate_parts) = normalize_decisions(cuts, duplicate_parts);
    let internal = timeline.internal_hits().to_vec();
    if cuts.is_empty() && duplicate_parts.is_empty() && internal.is_empty() {
        return Err("没有裁剪决定".into());
    }
    let originals = collect_originals(source).await?;
    validate_decisions(&cuts, &duplicate_parts, &originals)?;
    validate_internal(&internal, &cuts, &duplicate_parts, &originals)?;
    let (timeline_cuts, timeline_dups) =
        normalize_decisions(timeline.cuts(), timeline.duplicate_parts());
    if timeline_cuts != cuts || timeline_dups != duplicate_parts {
        return Err("裁剪决定与有效时间轴记录不一致".into());
    }
    let prepared = if internal.is_empty() {
        Prepared::build(source, &cuts, &duplicate_parts).await?
    } else {
        Prepared::build_for_runs(
            source,
            &cuts,
            &duplicate_parts,
            &internal,
            &timeline
                .runs()
                .iter()
                .map(|r| r.first_part)
                .collect::<Vec<_>>(),
        )
        .await?
    };
    let metas = prepared.metas();
    validate_metas(&metas, &originals)?;
    let receipt = build_receipt(
        cuts,
        duplicate_parts,
        internal,
        metas.clone(),
        originals,
        timeline,
    );
    Ok((prepared, metas, receipt))
}

/// 从有效时间轴生成无清单恢复用的裁剪回执（保留片由恢复时 Prepared 构建补全）。
pub(crate) async fn receipt_from_timeline(
    source: &Path,
    session_id: &str,
    timeline: &Timeline,
) -> Result<ManifestSplicing, String> {
    if !timeline.session_id().is_empty() && timeline.session_id() != session_id {
        return Err("时间轴会话与待恢复场次不一致".into());
    }
    let (cuts, duplicate_parts) = normalize_decisions(timeline.cuts(), timeline.duplicate_parts());
    let internal = timeline.internal_hits().to_vec();
    if cuts.is_empty() && duplicate_parts.is_empty() && internal.is_empty() {
        return Err("时间轴没有裁剪决定".into());
    }
    let originals = collect_originals(source).await?;
    validate_decisions(&cuts, &duplicate_parts, &originals)?;
    validate_internal(&internal, &cuts, &duplicate_parts, &originals)?;
    Ok(build_receipt(
        cuts,
        duplicate_parts,
        internal,
        Vec::new(),
        originals,
        timeline,
    ))
}

/// 恢复前校验裁剪回执与磁盘原件、时间轴一致；`check_originals=false` 仅用于
/// 所有片段已有成品、原件已清理后的收尾补全。
pub(crate) async fn verify_manifest(
    source: &Path,
    session_id: &str,
    timeline: &Timeline,
    receipt: &ManifestSplicing,
    check_originals: bool,
) -> Result<(), String> {
    check_receipt_version(receipt)?;
    if !timeline.session_id().is_empty() && timeline.session_id() != session_id {
        return Err("时间轴会话与清单不一致".into());
    }
    let (cuts, duplicate_parts) = normalize_decisions(&receipt.cuts, &receipt.duplicate_parts);
    if receipt.cuts != cuts || receipt.duplicate_parts != duplicate_parts {
        return Err("裁剪回执决定未规范化".into());
    }
    let (timeline_cuts, timeline_dups) =
        normalize_decisions(timeline.cuts(), timeline.duplicate_parts());
    if timeline_cuts != cuts || timeline_dups != duplicate_parts {
        return Err("清单裁剪决定与时间轴不一致".into());
    }
    if receipt.internal != timeline.internal_hits() {
        return Err("清单内部修复决定与时间轴不一致".into());
    }
    let expected_digest = if receipt.version == SPLICING_VERSION_V1 {
        decisions_digest_v1(&cuts, &duplicate_parts)
    } else {
        decisions_digest_v2(&cuts, &duplicate_parts, &receipt.internal)
    };
    if receipt.decisions_sha256.is_empty() || receipt.decisions_sha256 != expected_digest {
        return Err("裁剪决定摘要不一致".into());
    }
    if receipt.timeline_sha256.is_empty() || receipt.timeline_sha256 != timeline.mapping_sha256() {
        return Err("时间轴映射摘要不一致".into());
    }
    let stored_parts: HashSet<u32> = receipt.originals.iter().map(|item| item.part).collect();
    if receipt.originals.len() != stored_parts.len() {
        return Err("裁剪回执原件指纹重复".into());
    }
    validate_decisions(&cuts, &duplicate_parts, &receipt.originals)?;
    validate_internal(
        &receipt.internal,
        &cuts,
        &duplicate_parts,
        &receipt.originals,
    )?;
    if check_originals {
        let current = collect_originals(source).await?;
        if current != receipt.originals {
            return Err("原始分片与裁剪回执不一致".into());
        }
    } else {
        let current = collect_originals(source).await?;
        let stored: std::collections::HashMap<u32, &PartFingerprint> = receipt
            .originals
            .iter()
            .map(|item| (item.part, item))
            .collect();
        for fingerprint in &current {
            if stored.get(&fingerprint.part).copied() != Some(fingerprint) {
                return Err("原始分片与裁剪回执不一致".into());
            }
        }
    }
    if !receipt.retained.is_empty() {
        validate_metas(&receipt.retained, &receipt.originals)?;
    }
    Ok(())
}

pub(crate) fn verify_retained(
    receipt: &ManifestSplicing,
    metas: &[PartMeta],
) -> Result<(), String> {
    validate_metas(metas, &receipt.originals)?;
    if !receipt.retained.is_empty() && receipt.retained != metas {
        return Err("裁剪保留片与清单记录不一致".into());
    }
    Ok(())
}

/// 复验当前原始分片是否仍与裁剪回执记录一致，不依赖时间轴旁挂。
/// 回退原片前必须通过严格校验；已有成片的补缺恢复可允许已成功片段的分片被清理，
/// 但任何现存分片仍必须与回执指纹逐项一致，额外出现的分片也视为不一致。
pub(crate) async fn verify_originals(
    source: &Path,
    receipt: &ManifestSplicing,
    allow_missing: bool,
) -> Result<(), String> {
    let source = source.to_owned();
    let receipt = receipt.clone();
    tokio::task::spawn_blocking(move || verify_originals_sync(&source, &receipt, allow_missing))
        .await
        .map_err(|err| err.to_string())?
}

pub(crate) fn verify_originals_sync(
    source: &Path,
    receipt: &ManifestSplicing,
    allow_missing: bool,
) -> Result<(), String> {
    check_receipt_version(receipt)?;
    let stored_parts: HashSet<u32> = receipt.originals.iter().map(|item| item.part).collect();
    if receipt.originals.len() != stored_parts.len() {
        return Err("裁剪回执原件指纹重复".into());
    }
    if receipt.version == SPLICING_VERSION {
        let (cuts, duplicate_parts) = normalize_decisions(&receipt.cuts, &receipt.duplicate_parts);
        if receipt.cuts != cuts || receipt.duplicate_parts != duplicate_parts {
            return Err("裁剪回执决定未规范化".into());
        }
        if receipt.decisions_sha256.is_empty()
            || receipt.decisions_sha256
                != decisions_digest_v2(&cuts, &duplicate_parts, &receipt.internal)
        {
            return Err("裁剪决定摘要不一致".into());
        }
        validate_decisions(&cuts, &duplicate_parts, &receipt.originals)?;
        validate_internal(
            &receipt.internal,
            &cuts,
            &duplicate_parts,
            &receipt.originals,
        )?;
    }
    let current = collect_originals_sync(source)?;
    if !allow_missing {
        if current != receipt.originals {
            return Err("原始分片与裁剪回执不一致".into());
        }
        return Ok(());
    }
    let stored: std::collections::HashMap<u32, &PartFingerprint> = receipt
        .originals
        .iter()
        .map(|item| (item.part, item))
        .collect();
    for fingerprint in &current {
        if stored.get(&fingerprint.part).copied() != Some(fingerprint) {
            return Err("原始分片与裁剪回执不一致".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(old_part: u32, new_part: u32, overlap_ms: i64) -> Cut {
        Cut {
            old_part,
            keep_video: 10,
            keep_audio: 10,
            new_part,
            audio_shift_us: 0,
            overlap_ms,
            video_offset_us: 0,
        }
    }

    #[test]
    fn decisions_are_normalized_and_validated_against_original_parts() {
        let (cuts, dups) = normalize_decisions(
            &[cut(1, 3, 4_000), cut(0, 1, 2_000), cut(0, 1, 2_000)],
            &[2, 2, 5],
        );
        assert_eq!(cuts.len(), 2);
        assert_eq!((cuts[0].old_part, cuts[0].new_part), (0, 1));
        assert_eq!(dups, vec![2, 5]);
        let originals = vec![
            PartFingerprint {
                part: 0,
                size: 10,
                mtime: 100,
                sha256: String::new(),
            },
            PartFingerprint {
                part: 1,
                size: 10,
                mtime: 110,
                sha256: String::new(),
            },
            PartFingerprint {
                part: 2,
                size: 0,
                mtime: 120,
                sha256: String::new(),
            },
            PartFingerprint {
                part: 3,
                size: 10,
                mtime: 130,
                sha256: String::new(),
            },
            PartFingerprint {
                part: 5,
                size: 10,
                mtime: 150,
                sha256: String::new(),
            },
        ];
        assert!(validate_decisions(&cuts, &dups, &originals).is_ok());
        // 片号不存在、顺序错误、与纯重复冲突、重叠长度为负都必须拒绝。
        assert!(validate_decisions(&[cut(0, 9, 1_000)], &[], &originals).is_err());
        assert!(validate_decisions(&[cut(3, 1, 1_000)], &[], &originals).is_err());
        assert!(validate_decisions(&[cut(0, 1, -1)], &[], &originals).is_err());
        assert!(validate_decisions(&cuts, &[1], &originals).is_err());
        assert!(validate_decisions(&cuts, &[9], &originals).is_err());
        // 保留片修改时间必须与原件一致，空片与乱序拒绝。
        let metas = vec![(0, 10, 100), (3, 10, 130)];
        assert!(validate_metas(&metas, &originals).is_ok());
        assert!(validate_metas(&[(0, 10, 101)], &originals).is_err());
        assert!(validate_metas(&[(3, 10, 130), (0, 10, 100)], &originals).is_err());
        assert!(validate_metas(&[(0, 0, 100)], &originals).is_err());
    }

    #[tokio::test]
    async fn original_fingerprint_check_is_strict_before_fallback_and_allows_cleaned_parts_later() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let first = std::path::PathBuf::from(crate::segment::part_name(&source, 0));
        let second = std::path::PathBuf::from(crate::segment::part_name(&source, 1));
        std::fs::write(&first, b"old-part").unwrap();
        std::fs::write(&second, b"new-part").unwrap();
        let w = 1_700_000_000_000i64;
        let timeline_json = serde_json::json!({
            "version": 1,
            "session_id": "s1",
            "writer_start_ms": w,
            "runs": [
                {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
                 "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
                {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
                 "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
            ],
            "gaps": [],
            "cuts": [serde_json::to_value(cut(0, 1, 4_000)).unwrap()],
            "duplicate_parts": []
        });
        std::fs::write(
            super::super::timeline::timeline_path(&source),
            timeline_json.to_string(),
        )
        .unwrap();
        let timeline = super::super::timeline::Timeline::load(&source)
            .unwrap()
            .unwrap();
        let receipt = receipt_from_timeline(&source, "s1", &timeline)
            .await
            .unwrap();
        verify_originals(&source, &receipt, false).await.unwrap();
        verify_originals(&source, &receipt, true).await.unwrap();
        let original_mtime = std::fs::metadata(&second).unwrap().modified().unwrap();
        std::fs::write(&second, b"tampered").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        assert!(verify_originals(&source, &receipt, false).await.is_err());
        assert!(verify_originals(&source, &receipt, true).await.is_err());
        std::fs::write(&second, b"new-part").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        std::fs::remove_file(&second).unwrap();
        assert!(verify_originals(&source, &receipt, false).await.is_err());
        verify_originals(&source, &receipt, true).await.unwrap();
        std::fs::write(crate::segment::part_name(&source, 2), b"extra").unwrap();
        assert!(verify_originals(&source, &receipt, true).await.is_err());
    }

    #[tokio::test]
    async fn receipt_verification_rejects_foreign_session_and_original_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        let first = std::path::PathBuf::from(crate::segment::part_name(&source, 0));
        let second = std::path::PathBuf::from(crate::segment::part_name(&source, 1));
        std::fs::write(&first, b"old-part").unwrap();
        std::fs::write(&second, b"new-part").unwrap();
        let w = 1_700_000_000_000i64;
        let timeline_json = serde_json::json!({
            "version": 1,
            "session_id": "s1",
            "writer_start_ms": w,
            "runs": [
                {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
                 "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
                {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
                 "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
            ],
            "gaps": [],
            "cuts": [serde_json::to_value(cut(0, 1, 4_000)).unwrap()],
            "duplicate_parts": []
        });
        std::fs::write(
            super::super::timeline::timeline_path(&source),
            timeline_json.to_string(),
        )
        .unwrap();
        let timeline = super::super::timeline::Timeline::load(&source)
            .unwrap()
            .expect("时间轴可读");
        let receipt = receipt_from_timeline(&source, "s1", &timeline)
            .await
            .unwrap();
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, true)
            .await
            .is_ok());
        // 场次不一致或原件被改动都必须拒绝裁剪/清理。
        assert!(verify_manifest(&source, "s2", &timeline, &receipt, true)
            .await
            .is_err());
        let original_mtime = std::fs::metadata(&second).unwrap().modified().unwrap();
        std::fs::write(&second, b"bad-part").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&second)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, true)
            .await
            .is_err());
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, false)
            .await
            .is_err());
        // 原件已全部清理而仅剩成品收尾时，允许不比对原件完成清理；
        // 但缺原件时仍不能重建裁剪准备。
        std::fs::remove_file(&first).unwrap();
        std::fs::remove_file(&second).unwrap();
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, false)
            .await
            .is_ok());
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, true)
            .await
            .is_err());
    }

    fn span(part: u32, first: bool, video: [u64; 2], audio: [u64; 2]) -> Span {
        Span {
            part,
            video,
            audio,
            first,
        }
    }

    fn make_sample_hit(spans: Vec<Span>, start_ms: i64, end_ms: i64) -> Hit {
        Hit {
            spans,
            start_ms,
            end_ms,
            audio_rate: 48_000,
            audio_samples: 1024,
            terminal: None,
        }
    }

    fn sample_hit() -> Hit {
        make_sample_hit(
            vec![
                span(0, true, [0, 4], [0, 6]),
                span(0, false, [4, 8], [6, 12]),
            ],
            0,
            2_000,
        )
    }

    #[test]
    fn internal_conflicts_detect_cut_tail_duplicates_overlap_and_cut_crossing() {
        let trim = Cut {
            old_part: 1,
            keep_video: 10,
            keep_audio: 8,
            new_part: 3,
            audio_shift_us: 0,
            overlap_ms: 1_000,
            video_offset_us: 0,
        };
        let cuts = vec![trim.clone()];
        let kept_prefix = make_sample_hit(
            vec![
                span(1, true, [0, 5], [0, 4]),
                span(1, false, [5, 10], [4, 8]),
            ],
            0,
            2_000,
        );
        assert!(!internal_conflicts(&kept_prefix, &cuts, &[], &[]));
        let mut tail = kept_prefix.clone();
        tail.spans[1].video = [5, 11];
        assert!(internal_conflicts(&tail, &cuts, &[], &[]));
        let mut audio_tail = kept_prefix.clone();
        audio_tail.spans[1].audio = [4, 9];
        assert!(internal_conflicts(&audio_tail, &cuts, &[], &[]));
        assert!(internal_conflicts(&kept_prefix, &cuts, &[1], &[]));
        assert!(!internal_conflicts(&kept_prefix, &cuts, &[2], &[]));
        // 跨越裁剪旧片与新片的单处修复不能独立证明坐标。
        let crossing = make_sample_hit(
            vec![
                span(1, true, [0, 5], [0, 4]),
                span(3, false, [0, 2], [0, 2]),
            ],
            0,
            2_000,
        );
        assert!(internal_conflicts(&crossing, &cuts, &[], &[]));
        // 新片内独立修复可与裁剪共存。
        let new_side = make_sample_hit(
            vec![
                span(3, true, [4, 6], [4, 6]),
                span(3, false, [6, 8], [6, 8]),
            ],
            0,
            1_000,
        );
        assert!(!internal_conflicts(&new_side, &cuts, &[], &[]));
        // 单轨可在片界为空，整份 A 缺失就不能作为修复依据。
        let zero = make_sample_hit(
            vec![
                span(0, true, [4, 4], [6, 6]),
                span(0, false, [8, 12], [12, 16]),
            ],
            1_000,
            2_000,
        );
        assert!(validate_internal_shape(&zero).is_err());
        assert!(!internal_conflicts(&zero, &[], &[], &[sample_hit()]));
        let overlapping = make_sample_hit(
            vec![
                span(0, true, [2, 6], [2, 6]),
                span(0, false, [10, 12], [10, 12]),
            ],
            0,
            1_000,
        );
        assert!(internal_conflicts(&overlapping, &[], &[], &[sample_hit()]));
        assert!(!internal_conflicts(&sample_hit(), &[], &[], &[zero]));
    }

    #[test]
    fn internal_shape_requires_both_sides_and_rejects_malformed_ranges() {
        assert!(validate_internal_shape(&sample_hit()).is_ok());
        let only_drop = make_sample_hit(vec![span(0, false, [4, 8], [6, 12])], 0, 10);
        assert!(validate_internal_shape(&only_drop).is_err());
        let only_keep = make_sample_hit(vec![span(0, true, [0, 4], [0, 6])], 0, 10);
        assert!(validate_internal_shape(&only_keep).is_err());
        let bad_range = make_sample_hit(
            vec![
                span(0, true, [2, 1], [0, 1]),
                span(0, false, [4, 8], [0, 2]),
            ],
            0,
            10,
        );
        assert!(validate_internal_shape(&bad_range).is_err());
        let reversed_time = make_sample_hit(sample_hit().spans, 20, 10);
        assert!(validate_internal_shape(&reversed_time).is_err());
        let self_overlap = make_sample_hit(
            vec![
                span(0, true, [0, 5], [0, 4]),
                span(0, false, [4, 8], [4, 8]),
            ],
            0,
            10,
        );
        assert!(validate_internal_shape(&self_overlap).is_err());
    }

    #[tokio::test]
    async fn legacy_v1_receipt_keeps_original_digest_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(crate::segment::part_name(&source, 0), b"old-part").unwrap();
        std::fs::write(crate::segment::part_name(&source, 1), b"new-part").unwrap();
        let w = 1_700_000_000_000i64;
        let legacy = cut(0, 1, 4_000);
        let timeline_json = serde_json::json!({
            "version": 1,
            "session_id": "s1",
            "writer_start_ms": w,
            "runs": [
                {"media_start_ms": 0, "media_end_ms": 10_000, "wall_start_ms": w,
                 "wall_end_ms": w + 10_000, "first_part": 0, "last_part": 0, "recovered": false},
                {"media_start_ms": 10_000, "media_end_ms": 16_000, "wall_start_ms": w + 14_000,
                 "wall_end_ms": w + 20_000, "first_part": 1, "last_part": 1, "recovered": false}
            ],
            "gaps": [],
            "cuts": [serde_json::to_value(&legacy).unwrap()],
            "duplicate_parts": []
        });
        std::fs::write(
            super::super::timeline::timeline_path(&source),
            timeline_json.to_string(),
        )
        .unwrap();
        let timeline = super::super::timeline::Timeline::load(&source)
            .unwrap()
            .unwrap();
        let receipt = receipt_from_timeline(&source, "s1", &timeline)
            .await
            .unwrap();
        assert_eq!(receipt.version, 1);
        assert!(receipt.internal.is_empty());
        let old_body = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "cuts": [legacy],
            "duplicate_parts": [],
        }))
        .unwrap();
        assert_eq!(receipt.decisions_sha256, sha256_hex(&old_body));
        assert_eq!(receipt.timeline_sha256, timeline.mapping_sha256());
        assert!(verify_manifest(&source, "s1", &timeline, &receipt, true)
            .await
            .is_ok());
        assert!(verify_originals(&source, &receipt, false).await.is_ok());
    }

    #[tokio::test]
    async fn v2_internal_receipt_validates_consistency_conflicts_and_digest() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        std::fs::write(crate::segment::part_name(&source, 0), b"part-zero").unwrap();
        std::fs::write(crate::segment::part_name(&source, 1), b"part-one").unwrap();
        let w = 1_700_000_000_000i64;
        let sample = sample_hit();
        let timeline_json = serde_json::json!({
            "version": 1,
            "session_id": "s1",
            "writer_start_ms": w,
            "runs": [
                {"media_start_ms": 0, "media_end_ms": 20_000, "wall_start_ms": w,
                 "wall_end_ms": w + 20_000, "first_part": 0, "last_part": 1, "recovered": false}
            ],
            "gaps": [],
            "internal": [serde_json::to_value(&sample).unwrap()]
        });
        std::fs::write(
            super::super::timeline::timeline_path(&source),
            timeline_json.to_string(),
        )
        .unwrap();
        let timeline = super::super::timeline::Timeline::load(&source)
            .unwrap()
            .unwrap();
        assert_eq!(timeline.internal_hits(), std::slice::from_ref(&sample));
        let receipt = receipt_from_timeline(&source, "s1", &timeline)
            .await
            .unwrap();
        assert_eq!(receipt.version, 2);
        assert_eq!(receipt.internal, vec![sample.clone()]);
        assert_eq!(
            receipt.decisions_sha256,
            decisions_digest_v2(&[], &[], std::slice::from_ref(&sample))
        );
        verify_manifest(&source, "s1", &timeline, &receipt, true)
            .await
            .unwrap();
        verify_originals(&source, &receipt, false).await.unwrap();

        // 时间轴改动内部决定、回执摘要被改写、v1 夹带内部决定都必须拒绝。
        let mut changed_timeline = timeline.clone();
        changed_timeline.set_internal_hits(Vec::new());
        assert!(
            verify_manifest(&source, "s1", &changed_timeline, &receipt, true)
                .await
                .is_err()
        );
        let mut bad_digest = receipt.clone();
        bad_digest.decisions_sha256 = decisions_digest_v1(&[], &[]);
        assert!(verify_manifest(&source, "s1", &timeline, &bad_digest, true)
            .await
            .is_err());
        assert!(verify_originals(&source, &bad_digest, false).await.is_err());
        let mut wrong_version = receipt.clone();
        wrong_version.version = 1;
        assert!(
            verify_manifest(&source, "s1", &timeline, &wrong_version, true)
                .await
                .is_err()
        );
        assert!(verify_originals(&source, &wrong_version, false)
            .await
            .is_err());
        let mut empty_v2 = receipt.clone();
        empty_v2.internal.clear();
        empty_v2.decisions_sha256 = decisions_digest_v2(&[], &[], &[]);
        assert!(verify_manifest(&source, "s1", &timeline, &empty_v2, true)
            .await
            .is_err());
        assert!(verify_originals(&source, &empty_v2, false).await.is_err());

        // 回执内部范围与原件归属不一致（不存在的分片）必须拒绝。
        let missing_part = make_sample_hit(
            vec![
                span(5, true, [0, 2], [0, 2]),
                span(5, false, [2, 4], [2, 4]),
            ],
            0,
            1_000,
        );
        let mut invalid_internal = receipt.clone();
        invalid_internal.internal = vec![missing_part.clone()];
        invalid_internal.decisions_sha256 =
            decisions_digest_v2(&[], &[], std::slice::from_ref(&missing_part));
        assert!(verify_originals(&source, &invalid_internal, false)
            .await
            .is_err());
        // 回执与清单内部决定的冲突由独立校验拒绝。
        let mut conflict_internal = receipt.clone();
        let overlapping = vec![
            sample.clone(),
            make_sample_hit(
                vec![
                    span(0, true, [2, 6], [2, 6]),
                    span(0, false, [10, 12], [10, 12]),
                ],
                0,
                1_000,
            ),
        ];
        conflict_internal.internal = overlapping.clone();
        conflict_internal.decisions_sha256 = decisions_digest_v2(&[], &[], &overlapping);
        assert!(verify_originals(&source, &conflict_internal, false)
            .await
            .is_err());
    }
}

#[cfg(test)]
#[tokio::test]
async fn isolate_expired_trial_preserves_original_and_excludes_only_late_parts() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("record.flv");
    let other = root.path().join("other.flv");
    std::fs::write(segment::part_name(&other, 2), b"other").unwrap();
    for index in 0..4 {
        std::fs::write(segment::part_name(&source, index), [index as u8; 10]).unwrap();
    }
    isolate_trial(&source, 2).await.unwrap();
    isolate_trial(&source, 2).await.unwrap();
    assert_eq!(segment::parts_total(&source), 20);
    assert_eq!(segment::parts_total(&other), 5);
    let late = std::fs::read_dir(root.path())
        .unwrap()
        .flatten()
        .find(|e| e.path().is_dir())
        .unwrap()
        .path();
    for index in 0..4 {
        let path = if index < 2 {
            source.clone()
        } else {
            late.join("record.flv")
        };
        assert_eq!(
            std::fs::read(segment::part_name(&path, index)).unwrap(),
            [index as u8; 10]
        );
    }
}
