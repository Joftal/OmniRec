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

use super::overlap::Cut;
use super::timeline::Timeline;
use crate::segment::{self, Prepared};

const SPLICING_VERSION: u32 = 1;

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
    /// 裁剪决定（cuts + duplicate_parts）的输入摘要。
    #[serde(default)]
    pub(crate) decisions_sha256: String,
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

fn decisions_digest(cuts: &[Cut], duplicate_parts: &[u32]) -> String {
    let body = serde_json::to_vec(&serde_json::json!({
        "version": SPLICING_VERSION,
        "cuts": cuts,
        "duplicate_parts": duplicate_parts,
    }))
    .unwrap_or_default();
    sha256_hex(&body)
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
    metas: Vec<PartMeta>,
    originals: Vec<PartFingerprint>,
    timeline: &Timeline,
) -> ManifestSplicing {
    let decisions_sha256 = decisions_digest(&cuts, &duplicate_parts);
    ManifestSplicing {
        version: SPLICING_VERSION,
        cuts,
        duplicate_parts,
        retained: metas,
        originals,
        timeline_sha256: timeline.mapping_sha256(),
        decisions_sha256,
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
    if cuts.is_empty() && duplicate_parts.is_empty() {
        return Err("没有裁剪决定".into());
    }
    let originals = collect_originals(source).await?;
    validate_decisions(&cuts, &duplicate_parts, &originals)?;
    let (timeline_cuts, timeline_dups) =
        normalize_decisions(timeline.cuts(), timeline.duplicate_parts());
    if timeline_cuts != cuts || timeline_dups != duplicate_parts {
        return Err("裁剪决定与有效时间轴记录不一致".into());
    }
    let prepared = Prepared::build(source, &cuts, &duplicate_parts).await?;
    let metas = prepared.metas();
    validate_metas(&metas, &originals)?;
    let receipt = build_receipt(cuts, duplicate_parts, metas.clone(), originals, timeline);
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
    if cuts.is_empty() && duplicate_parts.is_empty() {
        return Err("时间轴没有裁剪决定".into());
    }
    let originals = collect_originals(source).await?;
    validate_decisions(&cuts, &duplicate_parts, &originals)?;
    Ok(build_receipt(
        cuts,
        duplicate_parts,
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
    if receipt.version != SPLICING_VERSION {
        return Err("裁剪回执版本不受支持".into());
    }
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
    if receipt.decisions_sha256.is_empty()
        || receipt.decisions_sha256 != decisions_digest(&cuts, &duplicate_parts)
    {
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
    if receipt.version != SPLICING_VERSION {
        return Err("裁剪回执版本不受支持".into());
    }
    let stored_parts: HashSet<u32> = receipt.originals.iter().map(|item| item.part).collect();
    if receipt.originals.len() != stored_parts.len() {
        return Err("裁剪回执原件指纹重复".into());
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
