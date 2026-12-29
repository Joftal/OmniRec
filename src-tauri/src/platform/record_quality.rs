//! Shared quality ordering and dynamic-range guards for recording selection.
//!
//! Platform adapters describe real tiers, but their qn identifiers are not
//! directly comparable across platforms (and sometimes not even within one).
//! These pure helpers are the common authority for:
//! - comparing two quality qns, including targets missing from a live catalog;
//! - enforcing D1/D2 dynamic-range restrictions (ordinary vs HDR/Dolby);
//! - deriving stable line identities for retry memory.

use std::cmp::Ordering;

use omnirec_ipc::QualityInfo;

use super::{StreamCandidate, StreamGroup};

const HIGHEST_QN: u32 = 40_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlatformKind {
    Bilibili,
    Douyu,
    Huya,
    Douyin,
    Soop,
    Other,
}

fn platform_kind(platform: &str) -> PlatformKind {
    if platform.eq_ignore_ascii_case("bilibili") || platform.eq_ignore_ascii_case("bili") {
        PlatformKind::Bilibili
    } else if platform.eq_ignore_ascii_case("douyu") {
        PlatformKind::Douyu
    } else if platform.eq_ignore_ascii_case("huya") {
        PlatformKind::Huya
    } else if platform.eq_ignore_ascii_case("douyin") {
        PlatformKind::Douyin
    } else if platform.eq_ignore_ascii_case("soop") {
        PlatformKind::Soop
    } else {
        PlatformKind::Other
    }
}

/// `0` (follow platform/auto) and `40000` (highest available) are both
/// "highest" sentinels. Deliberately not `qn >= 40000`: Huya H.264 custom qns
/// (`100000 + bitrate`) are larger than 40000 but are concrete tiers.
fn is_highest_sentinel(qn: u32) -> bool {
    qn == 0 || qn == HIGHEST_QN
}

fn list_position(list: &[QualityInfo], qn: u32) -> Option<usize> {
    list.iter().position(|quality| quality.qn == qn)
}

fn compare_by_list_order(list: &[QualityInfo], a: u32, b: u32) -> Option<Ordering> {
    let a_pos = list_position(list, a)?;
    let b_pos = list_position(list, b)?;
    // Catalogs are ordered best-first.
    Some(b_pos.cmp(&a_pos))
}

fn find_quality(list: &[QualityInfo], qn: u32) -> Option<&QualityInfo> {
    list.iter().find(|quality| quality.qn == qn)
}

fn quality_bitrate(list: &[QualityInfo], qn: u32) -> Option<u32> {
    let entry = find_quality(list, qn)?;
    entry
        .rank_kbps
        .or_else(|| parse_kbps(entry.hint.as_deref().unwrap_or("")))
        .or_else(|| parse_kbps(&entry.label))
}

/// Extract an explicit kbps value from platform hints or labels.
///
/// Supports `"1500 kbps"`, `"HEVC · 14100 kbps · 当前不可用"`, `"1.5Mbps"`
/// and `"蓝光8M"`. Bare numbers and resolution markers (`4K`, `1080P`) do not
/// count as bitrate proof.
fn parse_kbps(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index + 1 < bytes.len() && bytes[index] == b'.' && bytes[index + 1].is_ascii_digit() {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
        }
        let number = &text[start..index];
        let mut unit_start = index;
        while unit_start < bytes.len() && bytes[unit_start].is_ascii_whitespace() {
            unit_start += 1;
        }
        let rest = &text[unit_start..];
        let lower = rest.to_ascii_lowercase();
        let multiplier = if lower.starts_with("kbps")
            || lower.starts_with("kbit")
            || lower.starts_with("kb/s")
        {
            Some(1.0)
        } else if lower.starts_with("mbps")
            || lower.starts_with("mbit")
            || lower.starts_with("mb/s")
        {
            Some(1000.0)
        } else if let Some(after_m) = lower.strip_prefix('m') {
            if after_m
                .as_bytes()
                .first()
                .is_none_or(|byte| !byte.is_ascii_alphabetic())
            {
                Some(1000.0)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(multiplier) = multiplier {
            if let Ok(value) = number.parse::<f64>() {
                let kbps = (value * multiplier).round();
                if kbps.is_finite() && kbps > 0.0 && kbps <= f64::from(u32::MAX) {
                    return Some(kbps as u32);
                }
            }
        }
    }
    None
}

/// Compare two quality qns for `platform`.
///
/// `Greater` means `a` is better than `b`. Returns `None` when either side
/// cannot be ranked reliably (for example an unknown Douyin key or Douyu rate
/// without verifiable bitrate/platform data).
pub(crate) fn compare_quality(
    platform: &str,
    list: &[QualityInfo],
    a: u32,
    b: u32,
) -> Option<Ordering> {
    if a == b {
        return Some(Ordering::Equal);
    }
    match (is_highest_sentinel(a), is_highest_sentinel(b)) {
        (true, true) => return Some(Ordering::Equal),
        (true, false) => return Some(Ordering::Greater),
        (false, true) => return Some(Ordering::Less),
        (false, false) => {}
    }
    match platform_kind(platform) {
        PlatformKind::Bilibili => compare_bilibili(list, a, b),
        PlatformKind::Douyu => compare_douyu(list, a, b),
        PlatformKind::Huya => compare_huya(list, a, b),
        PlatformKind::Douyin => compare_douyin(list, a, b),
        PlatformKind::Soop => {
            Some(super::soop::preset_height(a)?.cmp(&super::soop::preset_height(b)?))
        }
        PlatformKind::Other => compare_by_list_order(list, a, b),
    }
}

// ---------------------------------------------------------------------------
// Bilibili
// ---------------------------------------------------------------------------

fn bilibili_known_rank(qn: u32) -> Option<u8> {
    match qn {
        30_000 => Some(9), // 杜比
        25_000 => Some(8), // 原画真彩
        20_000 => Some(7), // 4K
        15_000 => Some(6), // 2K
        10_000 => Some(5), // 原画
        400 => Some(4),    // 蓝光
        250 => Some(3),    // 超清
        150 => Some(2),    // 高清
        80 => Some(1),     // 流畅
        _ => None,
    }
}

fn compare_bilibili(list: &[QualityInfo], a: u32, b: u32) -> Option<Ordering> {
    match (bilibili_known_rank(a), bilibili_known_rank(b)) {
        (Some(a_rank), Some(b_rank)) => Some(a_rank.cmp(&b_rank)),
        // New qns can still be ordered when the live catalog itself places both.
        _ => compare_by_list_order(list, a, b),
    }
}

// ---------------------------------------------------------------------------
// Huya
// ---------------------------------------------------------------------------

fn huya_known_tier_bitrate(qn: u32) -> Option<u32> {
    match qn {
        80 => Some(500),
        150 => Some(1_000),
        250 => Some(2_000),
        400 => Some(4_000),
        15_000 => Some(14_000),
        15_100 => Some(14_100),
        20_000 => Some(20_000),
        30_000 => Some(20_100),
        _ => None,
    }
}

/// 旧版蓝光只有一项，按当前最低普通蓝光处理；新选的 4M 使用 104000。
fn huya_legacy_blue_bitrate(list: &[QualityInfo], entry: Option<&QualityInfo>) -> Option<u32> {
    if let Some(entry) = entry {
        if let Some(rank) = entry.rank_kbps {
            return Some(rank);
        }
        if let Some(kbps) = parse_kbps(entry.hint.as_deref().unwrap_or("")) {
            return Some(kbps);
        }
    }
    let lowest = list
        .iter()
        .filter(|q| {
            q.available
                && (104_000..110_000).contains(&q.qn)
                && special_kind_from_entry(q).is_none()
        })
        .filter_map(|q| {
            q.rank_kbps
                .or_else(|| q.qn.checked_sub(100_000))
                .filter(|kbps| *kbps > 0)
        })
        .min();
    Some(lowest.unwrap_or(4_000))
}

/// 虎牙档位的可比较码率：优先使用同场证据确认的 `rank_kbps`，其次才是提示里的
/// 明确码率和兼容的编号编码。源码率 0 不再固定换算成 10M。
fn huya_rank_kbps(list: &[QualityInfo], qn: u32) -> Option<u32> {
    if let Some(entry) = find_quality(list, qn) {
        if let Some(rank) = entry.rank_kbps {
            return Some(rank);
        }
        if qn == 400 {
            return huya_legacy_blue_bitrate(list, Some(entry));
        }
        if let Some(kbps) = parse_kbps(entry.hint.as_deref().unwrap_or("")) {
            return Some(kbps);
        }
        if qn == 10_000 || qn == 100_000 {
            return None;
        }
        if let Some(encoded) = qn.checked_sub(100_000).filter(|encoded| *encoded > 0) {
            return Some(encoded);
        }
        return huya_known_tier_bitrate(qn);
    }
    if qn == 400 {
        return huya_legacy_blue_bitrate(list, None);
    }
    if qn == 10_000 || qn == 100_000 {
        return None;
    }
    if let Some(encoded) = qn.checked_sub(100_000).filter(|encoded| *encoded > 0) {
        return Some(encoded);
    }
    huya_known_tier_bitrate(qn)
}

fn compare_huya(list: &[QualityInfo], a: u32, b: u32) -> Option<Ordering> {
    let a_bitrate = huya_rank_kbps(list, a);
    let b_bitrate = huya_rank_kbps(list, b);
    // 同码率的等价档（含旧版 400 蓝光偏好与最低可用普通蓝光）保持同档，
    // 不让同码率跨编码普通档仅靠平台位置被提升为高档。
    if a_bitrate.is_some() && a_bitrate == b_bitrate {
        return Some(Ordering::Equal);
    }
    if find_quality(list, a).is_some() && find_quality(list, b).is_some() {
        // 已按同场依据排好序的目录（含跨编码特殊版本/源档与明确码率档）以目录顺序为准，
        // 避免再按跨编码名义码率重新判定高低。
        return compare_by_list_order(list, a, b);
    }
    match (a_bitrate, b_bitrate) {
        (Some(a_bitrate), Some(b_bitrate)) => Some(a_bitrate.cmp(&b_bitrate)),
        // 源码率等没有可比较码率的档位只能回退到已确认的平台清单顺序；
        // 不在清单中的未知档位不凭名称数字或内部编号宣布高低。
        _ => compare_by_list_order(list, a, b),
    }
}

// ---------------------------------------------------------------------------
// Douyu
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct DouyuQuality {
    original: bool,
    bitrate: Option<u32>,
    known_priority: u8,
}

fn douyu_rate_for_qn(qn: u32) -> Option<i64> {
    match qn {
        10_000 => Some(0),
        401 => Some(8),
        400 => Some(4),
        250 => Some(3),
        150 => Some(2),
        80 => Some(1),
        1_000..=9_999 => Some(i64::from(qn - 1_000)),
        _ => None,
    }
}

fn douyu_known_rate(rate: i64) -> Option<(u32, u8)> {
    match rate {
        1 => Some((1_000, 1)),
        2 => Some((2_000, 2)),
        3 => Some((3_000, 3)),
        4 => Some((4_000, 4)),
        8 => Some((8_000, 5)),
        _ => None,
    }
}

fn douyu_quality(list: &[QualityInfo], qn: u32) -> DouyuQuality {
    let hint_bitrate = quality_bitrate(list, qn);
    let Some(rate) = douyu_rate_for_qn(qn) else {
        return DouyuQuality {
            original: false,
            bitrate: hint_bitrate,
            known_priority: 0,
        };
    };
    if rate == 0 {
        return DouyuQuality {
            original: true,
            bitrate: hint_bitrate,
            known_priority: 6,
        };
    }
    let known = douyu_known_rate(rate);
    DouyuQuality {
        original: false,
        bitrate: hint_bitrate.or_else(|| known.map(|(bitrate, _)| bitrate)),
        known_priority: known.map(|(_, priority)| priority).unwrap_or(0),
    }
}

fn compare_douyu(list: &[QualityInfo], a: u32, b: u32) -> Option<Ordering> {
    let a_quality = douyu_quality(list, a);
    let b_quality = douyu_quality(list, b);
    if a_quality.original || b_quality.original {
        return Some(match (a_quality.original, b_quality.original) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => unreachable!(),
        });
    }
    let a_bitrate = a_quality.bitrate?;
    let b_bitrate = b_quality.bitrate?;
    match a_bitrate.cmp(&b_bitrate) {
        Ordering::Equal => match a_quality.known_priority.cmp(&b_quality.known_priority) {
            Ordering::Equal => Some(compare_by_list_order(list, a, b).unwrap_or(Ordering::Equal)),
            ordering => Some(ordering),
        },
        ordering => Some(ordering),
    }
}

// ---------------------------------------------------------------------------
// Douyin
// ---------------------------------------------------------------------------

fn douyin_known_rank(qn: u32) -> Option<u8> {
    match qn {
        10_000 => Some(6), // 原画 / origin
        400 => Some(5),    // 蓝光 / uhd
        250 => Some(4),    // 超清 / hd
        150 => Some(3),    // 高清 / sd
        80 => Some(2),     // 标清 / ld
        79 => Some(1),     // 极速 / md
        _ => None,
    }
}

fn douyin_label_tier(label: &str) -> Option<u8> {
    match label.trim() {
        "原画" => Some(6),
        "蓝光" => Some(5),
        "超清" => Some(4),
        "高清" => Some(3),
        "标清" => Some(2),
        "极速" => Some(1),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum DouyinQuality {
    Known(u8),
    Unknown {
        bitrate: Option<u32>,
        label_tier: Option<u8>,
    },
}

fn douyin_quality(list: &[QualityInfo], qn: u32) -> DouyinQuality {
    if let Some(rank) = douyin_known_rank(qn) {
        return DouyinQuality::Known(rank);
    }
    DouyinQuality::Unknown {
        bitrate: quality_bitrate(list, qn),
        label_tier: find_quality(list, qn).and_then(|quality| douyin_label_tier(&quality.label)),
    }
}

/// Ordering of an unknown key relative to a known tier.
fn douyin_unknown_vs_known(
    unknown: DouyinQuality,
    known_rank: u8,
    known_bitrate: Option<u32>,
) -> Option<Ordering> {
    let DouyinQuality::Unknown {
        bitrate,
        label_tier,
    } = unknown
    else {
        return None;
    };
    if let (Some(unknown_bitrate), Some(known_bitrate)) = (bitrate, known_bitrate) {
        // On a verified bitrate tie the recognizable standard tier wins so a
        // synthetic key never displaces a known quality without evidence.
        return Some(if unknown_bitrate > known_bitrate {
            Ordering::Greater
        } else {
            Ordering::Less
        });
    }
    label_tier.map(|tier| tier.cmp(&known_rank))
}

fn compare_douyin(list: &[QualityInfo], a: u32, b: u32) -> Option<Ordering> {
    let a_quality = douyin_quality(list, a);
    let b_quality = douyin_quality(list, b);
    match (a_quality, b_quality) {
        (DouyinQuality::Known(a_rank), DouyinQuality::Known(b_rank)) => Some(a_rank.cmp(&b_rank)),
        (unknown_a, DouyinQuality::Known(b_rank)) => {
            douyin_unknown_vs_known(unknown_a, b_rank, quality_bitrate(list, b))
        }
        (DouyinQuality::Known(a_rank), unknown_b) => {
            douyin_unknown_vs_known(unknown_b, a_rank, quality_bitrate(list, a))
                .map(Ordering::reverse)
        }
        (
            DouyinQuality::Unknown {
                bitrate: a_bitrate,
                label_tier: a_tier,
            },
            DouyinQuality::Unknown {
                bitrate: b_bitrate,
                label_tier: b_tier,
            },
        ) => match (a_bitrate, b_bitrate) {
            (Some(a_bitrate), Some(b_bitrate)) => match a_bitrate.cmp(&b_bitrate) {
                Ordering::Equal => match (a_tier, b_tier) {
                    (Some(a_tier), Some(b_tier)) => Some(a_tier.cmp(&b_tier)),
                    _ => Some(Ordering::Equal),
                },
                ordering => Some(ordering),
            },
            _ => match (a_tier, b_tier) {
                (Some(a_tier), Some(b_tier)) => Some(a_tier.cmp(&b_tier)),
                _ => None,
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Dynamic-range guards (D2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualityKind {
    Regular,
    Hdr,
    Dolby,
    Unknown,
}

fn has_ascii_or_chinese(text: &str, ascii: &str, chinese: &str) -> bool {
    text.to_ascii_lowercase().contains(ascii) || text.contains(chinese)
}

fn special_kind_from_entry(entry: &QualityInfo) -> Option<QualityKind> {
    let hint = entry.hint.as_deref().unwrap_or("");
    // Check both fields for Dolby before HDR so "HDR label + 杜比 hint"
    // still classifies as Dolby.
    if has_ascii_or_chinese(&entry.label, "dolby", "杜比")
        || has_ascii_or_chinese(hint, "dolby", "杜比")
    {
        return Some(QualityKind::Dolby);
    }
    if has_ascii_or_chinese(&entry.label, "hdr", "高动态")
        || has_ascii_or_chinese(hint, "hdr", "高动态")
    {
        return Some(QualityKind::Hdr);
    }
    None
}

fn label_has_regular_marker(entry: &QualityInfo) -> bool {
    let hint = entry.hint.as_deref().unwrap_or("");
    let combined = format!("{} {hint}", entry.label).to_ascii_lowercase();
    [
        "原画", "蓝光", "超清", "高清", "标清", "极速", "流畅", "普通", "标准", "sdr", "2k", "4k",
        "1080", "720", "480",
    ]
    .iter()
    .any(|marker| combined.contains(marker))
}

fn quality_kind(platform: PlatformKind, list: &[QualityInfo], qn: u32) -> QualityKind {
    if is_highest_sentinel(qn) {
        return QualityKind::Unknown;
    }
    let entry = find_quality(list, qn);
    if let Some(kind) = entry.and_then(special_kind_from_entry) {
        return kind;
    }
    match (platform, qn) {
        (PlatformKind::Bilibili, 30_000) => return QualityKind::Dolby,
        (PlatformKind::Huya, 15_100 | 30_000) => return QualityKind::Hdr,
        _ => {}
    }
    let known_regular = match platform {
        PlatformKind::Bilibili => bilibili_known_rank(qn).is_some(),
        PlatformKind::Huya => {
            qn >= 100_000 || matches!(qn, 80 | 150 | 250 | 400 | 10_000 | 15_000 | 20_000)
        }
        PlatformKind::Douyu => matches!(douyu_rate_for_qn(qn), Some(0 | 1 | 2 | 3 | 4 | 8)),
        PlatformKind::Douyin => douyin_known_rank(qn).is_some(),
        PlatformKind::Soop => super::soop::preset_height(qn).is_some(),
        PlatformKind::Other => false,
    };
    if known_regular {
        return QualityKind::Regular;
    }
    if entry.is_some_and(label_has_regular_marker) {
        return QualityKind::Regular;
    }
    QualityKind::Unknown
}

/// Whether `actual` is allowed as a fallback/selection for `target`.
///
/// This enforces dynamic-range restrictions only (D2, which takes priority
/// over D1's higher-tier fallback):
/// - auto/highest targets (`0` / `40000`) allow any actual quality;
/// - an explicit ordinary target only allows ordinary actual qualities;
/// - HDR/Dolby may fall back to a lower tier of the same type or an
///   ordinary tier of equal or lower rank, never a different special type;
/// - genuinely unclassified new tiers are never auto-picked for an ordinary
///   target, while an exact unknown target still matches itself.
pub(crate) fn allowed_quality(
    platform: &str,
    list: &[QualityInfo],
    target: u32,
    actual: u32,
) -> bool {
    if is_highest_sentinel(target) {
        return true;
    }
    if target == actual {
        return true;
    }
    let kind = platform_kind(platform);
    let target_kind = quality_kind(kind, list, target);
    let actual_kind = quality_kind(kind, list, actual);
    match target_kind {
        QualityKind::Regular => actual_kind == QualityKind::Regular,
        QualityKind::Hdr | QualityKind::Dolby | QualityKind::Unknown => {
            let same_special = target_kind != QualityKind::Unknown && actual_kind == target_kind;
            if actual_kind != QualityKind::Regular && !same_special {
                return false;
            }
            matches!(
                compare_quality(platform, list, actual, target),
                Some(Ordering::Less | Ordering::Equal)
            )
        }
    }
}

/// Stable identity for retry/demotion memory.
///
/// Douyu and Huya can expose duplicate display names for different CDNs, so
/// their candidates use the platform CDN attribute. Other platforms (and
/// candidates without `cdn`) fall back to the group display name.
pub(crate) fn line_id(platform: &str, group: &StreamGroup, candidate: &StreamCandidate) -> String {
    if matches!(
        platform_kind(platform),
        PlatformKind::Douyu | PlatformKind::Huya
    ) {
        if let Some(cdn) = candidate.attrs.get("cdn") {
            return format!("cdn:{cdn}");
        }
    }
    group.name.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::platform::{Codec, StreamFormat};

    fn quality(qn: u32, label: &str, hint: Option<&str>) -> QualityInfo {
        QualityInfo {
            qn,
            label: label.to_string(),
            hint: hint.map(str::to_string),
            available: true,
            codec: Some("h264".to_string()),
            ..Default::default()
        }
    }

    fn ranked_quality(qn: u32, label: &str, hint: Option<&str>, rank_kbps: u32) -> QualityInfo {
        QualityInfo {
            rank_kbps: Some(rank_kbps),
            ..quality(qn, label, hint)
        }
    }

    fn ranked_codec_quality(
        qn: u32,
        label: &str,
        hint: Option<&str>,
        codec: &str,
        rank_kbps: u32,
    ) -> QualityInfo {
        QualityInfo {
            codec: Some(codec.to_string()),
            rank_kbps: Some(rank_kbps),
            ..quality(qn, label, hint)
        }
    }

    fn codec_quality(qn: u32, label: &str, hint: Option<&str>, codec: &str) -> QualityInfo {
        QualityInfo {
            codec: Some(codec.to_string()),
            ..quality(qn, label, hint)
        }
    }

    fn candidate(cdn: Option<&str>) -> StreamCandidate {
        let mut attrs = BTreeMap::new();
        if let Some(cdn) = cdn {
            attrs.insert("cdn".to_string(), cdn.to_string());
        }
        StreamCandidate {
            id: "candidate".to_string(),
            name: "候选".to_string(),
            weight: 1.0,
            format: StreamFormat::Flv,
            codec: Some(Codec::H264),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some("https://example.invalid/live.flv".to_string()),
            headers: BTreeMap::new(),
            attrs,
        }
    }

    #[test]
    fn sentinels_are_highest_but_large_custom_qns_are_not() {
        let empty: Vec<QualityInfo> = Vec::new();
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            assert_eq!(
                compare_quality(platform, &empty, 0, 10_000),
                Some(Ordering::Greater)
            );
            assert_eq!(
                compare_quality(platform, &empty, 40_000, 10_000),
                Some(Ordering::Greater)
            );
            assert_eq!(
                compare_quality(platform, &empty, 0, 40_000),
                Some(Ordering::Equal)
            );
            assert_eq!(
                compare_quality(platform, &empty, 40_000, 0),
                Some(Ordering::Equal)
            );
        }
        // Huya custom qn 108000 is 8M, not a ">40000 therefore highest" tier.
        assert_eq!(
            compare_quality("huya", &empty, 108_000, 40_000),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("huya", &empty, 108_000, 30_000),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("huya", &empty, 0, 108_000),
            Some(Ordering::Greater)
        );
        assert_eq!(parse_kbps("HEVC · 14100 kbps · 当前不可用"), Some(14_100));
        assert_eq!(parse_kbps("1.5 Mbps"), Some(1_500));
        assert_eq!(parse_kbps("蓝光8M"), Some(8_000));
        assert_eq!(parse_kbps("4K"), None);
        assert_eq!(parse_kbps("1080P"), None);
    }

    #[test]
    fn soop_missing_tier_preserves_ordinary_and_special_boundaries() {
        let qs = [
            quality(720, "720p", None),
            quality(360, "360p", None),
            quality(2160, "HDR", None),
        ];
        assert_eq!(
            compare_quality("soop", &qs, 1080, 720),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("soop", &qs, 72_000_123, 720),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_quality("soop", &qs, 50_000, 720), None);
        assert!(allowed_quality("soop", &qs, 180, 360));
        assert!(!allowed_quality("soop", &qs, 1080, 2160));
        assert_eq!(compare_quality("other", &qs, 1080, 720), None);
    }

    #[test]
    fn bilibili_orders_catalog_including_missing_target() {
        let list = vec![
            codec_quality(30_000, "杜比", Some("杜比"), "h265"),
            codec_quality(25_000, "原画真彩", Some("HEVC"), "h265"),
            codec_quality(20_000, "4K", Some("HEVC"), "h265"),
            codec_quality(15_000, "2K", Some("HEVC"), "h265"),
            quality(10_000, "原画", None),
            quality(400, "蓝光", None),
            quality(250, "超清", None),
            quality(150, "高清", None),
            quality(80, "流畅", None),
        ];
        let ordered = [30_000, 25_000, 20_000, 15_000, 10_000, 400, 250, 150, 80];
        for pair in ordered.windows(2) {
            assert_eq!(
                compare_quality("bilibili", &list, pair[0], pair[1]),
                Some(Ordering::Greater)
            );
            assert_eq!(
                compare_quality("bilibili", &list, pair[1], pair[0]),
                Some(Ordering::Less)
            );
        }
        // Target missing from the live list still uses the known Bilibili table.
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("bilibili", &empty, 20_000, 15_000),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("bilibili", &empty, 10_000, 400),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("bilibili", &empty, 250_000, 30_000),
            None,
            "unknown Bili qn is not silently ranked by a large number"
        );
    }

    #[test]
    fn douyu_uses_real_bitrate_and_requires_proof_for_unknown_rate() {
        let list = vec![
            quality(10_000, "原画", Some("0 kbps")),
            quality(401, "蓝光8M", Some("8000 kbps")),
            quality(400, "蓝光4M", Some("4000 kbps")),
            quality(250, "超清", Some("3000 kbps")),
            quality(150, "高清", Some("2000 kbps")),
            quality(80, "流畅", Some("1000 kbps")),
            quality(1_005, "蓝光1.5M", Some("1500 kbps")),
        ];
        // 1.5M new rate has qn 1005 > 401, but its real rate is below 8M/2M.
        assert_eq!(
            compare_quality("douyu", &list, 401, 1_005),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 1_005, 401),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("douyu", &list, 250, 1_005),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 1_005, 150),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("douyu", &list, 1_005, 80),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 10_000, 401),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 401, 400),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 400, 250),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &list, 250, 150),
            Some(Ordering::Greater)
        );
        // Known standard qns still rank when the target is missing from list.
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("douyu", &empty, 401, 400),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &empty, 10_000, 401),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &empty, 1_005, 401),
            None,
            "new rate without bitrate/platform proof is unrankable"
        );
        let label_proof = vec![
            quality(1_005, "蓝光1.5M", None),
            quality(80, "流畅", None),
            quality(150, "高清", None),
        ];
        assert_eq!(
            compare_quality("douyu", &label_proof, 1_005, 80),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyu", &label_proof, 1_005, 150),
            Some(Ordering::Less)
        );
        let unproven = vec![
            quality(1_005, "rate5", Some("H264")),
            quality(401, "蓝光8M", None),
        ];
        assert_eq!(compare_quality("douyu", &unproven, 401, 1_005), None);
    }

    #[test]
    fn huya_orders_custom_h264_tiers_and_legacy_400() {
        let list = vec![
            quality(30_000, "4K HDR", Some("HEVC · 20100 kbps")),
            quality(20_000, "4K", Some("HEVC · 20000 kbps")),
            quality(15_100, "2K HDR", Some("HEVC · 14100 kbps")),
            quality(15_000, "2K", Some("HEVC · 14000 kbps")),
            quality(110_000, "蓝光10M", Some("10000 kbps")),
            quality(108_000, "蓝光8M", Some("8000 kbps")),
            quality(106_000, "蓝光6M", Some("6000 kbps")),
            quality(104_000, "蓝光4M", Some("4000 kbps")),
            quality(400, "蓝光4M", Some("4000 kbps")),
            quality(250, "超清", Some("2000 kbps")),
            quality(150, "高清", Some("900 kbps")),
            quality(80, "流畅", Some("500 kbps")),
        ];
        let ordered = [
            30_000, 20_000, 15_100, 15_000, 110_000, 108_000, 106_000, 104_000, 250, 150, 80,
        ];
        for pair in ordered.windows(2) {
            assert_eq!(
                compare_quality("huya", &list, pair[0], pair[1]),
                Some(Ordering::Greater),
                "expected {} > {}",
                pair[0],
                pair[1]
            );
            assert_eq!(
                compare_quality("huya", &list, pair[1], pair[0]),
                Some(Ordering::Less)
            );
        }
        assert_eq!(
            compare_quality("huya", &list, 400, 104_000),
            Some(Ordering::Equal)
        );
        // Missing target/list still derives custom qn rates and legacy 400=4M.
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("huya", &empty, 108_000, 106_000),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &empty, 106_000, 108_000),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("huya", &empty, 106_000, 400),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &empty, 106_000, 250),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &empty, 400, 250),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &empty, 400, 104_000),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_quality("huya", &empty, 400, 102_000),
            Some(Ordering::Greater),
            "legacy 4M is above custom 2M"
        );
    }

    #[test]
    fn huya_source_session_rank_and_catalog_order_share_one_ordering() {
        let list = vec![
            ranked_quality(100_000, "蓝光30M", Some("源码率"), 30_000),
            ranked_quality(120_000, "蓝光20M", Some("20000 kbps"), 20_000),
            ranked_quality(104_000, "蓝光4M", Some("4000 kbps"), 4_000),
            ranked_quality(250, "超清", Some("2000 kbps"), 2_000),
        ];
        for pair in [
            (100_000, 120_000),
            (120_000, 104_000),
            (104_000, 250),
            (100_000, 250),
        ] {
            assert_eq!(
                compare_quality("huya", &list, pair.0, pair.1),
                Some(Ordering::Greater),
                "expected {} > {}",
                pair.0,
                pair.1
            );
            assert_eq!(
                compare_quality("huya", &list, pair.1, pair.0),
                Some(Ordering::Less)
            );
        }
        assert_eq!(
            compare_quality("huya", &list, 40_000, 100_000),
            Some(Ordering::Greater),
            "highest-available sentinel stays above the concrete source tier"
        );
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("huya", &empty, 120_000, 104_000),
            Some(Ordering::Greater),
            "explicit custom qn still encodes its real bitrate"
        );
        assert_eq!(
            compare_quality("huya", &empty, 100_000, 120_000),
            None,
            "source 0 must not fall back to a fixed 10M rank"
        );
        assert_eq!(compare_quality("huya", &empty, 100_000, 104_000), None);
    }

    #[test]
    fn huya_unknown_source_uses_catalog_order_without_fabricated_10m() {
        let list = vec![
            quality(100_000, "原画", Some("源码率")),
            ranked_quality(120_000, "蓝光20M", Some("20000 kbps"), 20_000),
            ranked_quality(104_000, "蓝光4M", Some("4000 kbps"), 4_000),
        ];
        assert_eq!(
            compare_quality("huya", &list, 100_000, 120_000),
            Some(Ordering::Greater),
            "unknown source placed first by platform order ranks above 20M"
        );
        assert_eq!(
            compare_quality("huya", &list, 120_000, 100_000),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("huya", &list, 120_000, 104_000),
            Some(Ordering::Greater)
        );
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(compare_quality("huya", &empty, 100_000, 120_000), None);
        assert_eq!(compare_quality("huya", &empty, 10_000, 120_000), None);
        // A numeric-looking display name alone is not comparable bitrate proof.
        let label_only = vec![quality(100_000, "蓝光30M", None)];
        assert_eq!(compare_quality("huya", &label_only, 100_000, 120_000), None);

        let reversed = vec![
            ranked_quality(120_000, "蓝光20M", Some("20000 kbps"), 20_000),
            quality(100_000, "原画", Some("源码率")),
            ranked_quality(104_000, "蓝光4M", Some("4000 kbps"), 4_000),
        ];
        assert_eq!(
            compare_quality("huya", &reversed, 120_000, 100_000),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &reversed, 100_000, 104_000),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn huya_cross_codec_catalog_order_governs_special_and_source() {
        let list = vec![
            ranked_codec_quality(30_000, "4K HDR", Some("HEVC · 20100 kbps"), "h265", 20_100),
            ranked_codec_quality(15_100, "2K HDR", Some("HEVC · 14100 kbps"), "h265", 14_100),
            ranked_codec_quality(100_000, "蓝光30M", Some("源码率"), "h264", 30_000),
            ranked_codec_quality(120_000, "蓝光20M", Some("20000 kbps"), "h264", 20_000),
            ranked_codec_quality(20_000, "4K", Some("HEVC · 20000 kbps"), "h265", 20_000),
        ];
        assert_eq!(
            compare_quality("huya", &list, 30_000, 100_000),
            Some(Ordering::Greater),
            "special HEVC 4K HDR follows trusted catalog order above source 30M"
        );
        assert_eq!(
            compare_quality("huya", &list, 15_100, 100_000),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("huya", &list, 100_000, 120_000),
            Some(Ordering::Greater),
            "source 30M stays above 20M"
        );
        assert_eq!(
            compare_quality("huya", &list, 100_000, 20_000),
            Some(Ordering::Greater),
            "ordinary HEVC 4K is not promoted above source 30M"
        );
        assert_eq!(
            compare_quality("huya", &list, 120_000, 20_000),
            Some(Ordering::Equal),
            "同码率 H.264 20M 与普通 HEVC 4K 等价，不提升为高档"
        );
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("huya", &empty, 30_000, 20_000),
            Some(Ordering::Greater)
        );
        assert_eq!(compare_quality("huya", &empty, 100_000, 120_000), None);
    }

    #[test]
    fn huya_source_session_keeps_dynamic_range_guards() {
        let catalog = vec![
            ranked_quality(100_000, "蓝光30M", Some("源码率"), 30_000),
            ranked_quality(120_000, "蓝光20M", Some("20000 kbps"), 20_000),
            ranked_quality(104_000, "蓝光4M", Some("4000 kbps"), 4_000),
            quality(15_100, "2K HDR", Some("HEVC · 14100 kbps")),
        ];
        assert!(allowed_quality("huya", &catalog, 120_000, 100_000));
        assert!(allowed_quality("huya", &catalog, 40_000, 100_000));
        assert!(allowed_quality("huya", &catalog, 100_000, 100_000));
        assert!(
            !allowed_quality("huya", &catalog, 120_000, 15_100),
            "ordinary 20M target still never falls into 2K HDR"
        );
        assert!(
            !allowed_quality("huya", &catalog, 15_100, 100_000),
            "HDR target does not switch to a higher ordinary tier"
        );
    }

    #[test]
    fn douyin_known_tiers_win_and_unknown_keys_need_proof() {
        let list = vec![
            quality(10_000, "原画", Some("6000 kbps · H264")),
            quality(400, "蓝光", Some("4000 kbps · H264")),
            quality(250, "超清", Some("2000 kbps · H264")),
            quality(150, "高清", Some("1200 kbps · H264")),
            quality(80, "标清", Some("800 kbps · H264")),
            quality(79, "极速", Some("500 kbps · H264")),
            quality(8_500, "未知", Some("1500 kbps · H264")),
            quality(8_000, "未知", Some("H264")),
            quality(8_100, "蓝光", None),
        ];
        let ordered = [10_000, 400, 250, 150, 80, 79];
        for pair in ordered.windows(2) {
            assert_eq!(
                compare_quality("douyin", &list, pair[0], pair[1]),
                Some(Ordering::Greater)
            );
        }
        // Target 超清 with 标清/蓝光: 标清 is lower even though 蓝光 is closer.
        assert_eq!(
            compare_quality("douyin", &list, 250, 80),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyin", &list, 250, 400),
            Some(Ordering::Less)
        );
        // Unknown key qn 8500 does not beat known tiers by number: real 1500
        // kbps sits between 高清 1200 and 超清 2000.
        assert_eq!(
            compare_quality("douyin", &list, 8_500, 250),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_quality("douyin", &list, 250, 8_500),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyin", &list, 8_500, 150),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyin", &list, 150, 8_500),
            Some(Ordering::Less)
        );
        // Without bitrate proof the unknown key is unrankable against others.
        assert_eq!(compare_quality("douyin", &list, 8_000, 250), None);
        assert_eq!(
            compare_quality("douyin", &list, 8_000, 8_000),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_quality("douyin", &list, 8_000, 8_500), None);
        // Platform label data can order an unknown key, but real bitrate wins
        // when both sides have it.
        assert_eq!(
            compare_quality("douyin", &list, 8_100, 250),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyin", &list, 8_100, 400),
            Some(Ordering::Equal)
        );
        // Missing target: standard tiers still rank; unknown needs catalog data.
        let empty: Vec<QualityInfo> = Vec::new();
        assert_eq!(
            compare_quality("douyin", &empty, 250, 80),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_quality("douyin", &empty, 400, 250),
            Some(Ordering::Greater)
        );
        assert_eq!(compare_quality("douyin", &empty, 8_500, 250), None);
        let unknown_only = vec![quality(8_500, "未知", Some("1500 kbps · H264"))];
        assert_eq!(
            compare_quality("douyin", &unknown_only, 8_500, 250),
            None,
            "known tier missing from catalog has no bitrate proof to compare"
        );
    }

    #[test]
    fn allowed_quality_enforces_d2_dynamic_range_rules() {
        let empty: Vec<QualityInfo> = Vec::new();
        // Highest/auto allows everything, including HDR, Dolby and unknowns.
        for target in [0, 40_000] {
            assert!(allowed_quality("huya", &empty, target, 15_100));
            assert!(allowed_quality("huya", &empty, target, 30_000));
            assert!(allowed_quality("bilibili", &empty, target, 30_000));
            assert!(allowed_quality("douyin", &empty, target, 8_500));
        }
        // Ordinary target never takes HDR/Dolby, but ordinary same/higher/lower
        // qualities remain in D1's domain.
        assert!(!allowed_quality("huya", &empty, 15_000, 15_100));
        assert!(!allowed_quality("huya", &empty, 20_000, 30_000));
        assert!(!allowed_quality("huya", &empty, 10_000, 15_100));
        assert!(allowed_quality("huya", &empty, 15_000, 15_000));
        assert!(allowed_quality("huya", &empty, 15_000, 10_000));
        assert!(allowed_quality("huya", &empty, 15_000, 20_000));
        assert!(allowed_quality("huya", &empty, 400, 104_000));
        assert!(!allowed_quality("huya", &empty, 400, 15_100));
        // Exact HDR target: own HDR or ordinary same/lower only.
        assert!(allowed_quality("huya", &empty, 15_100, 15_100));
        assert!(allowed_quality("huya", &empty, 15_100, 15_000));
        assert!(allowed_quality("huya", &empty, 15_100, 400));
        assert!(
            !allowed_quality("huya", &empty, 15_100, 10_000),
            "unranked legacy source tier is not assumed to be a lower 10M tier"
        );
        assert!(!allowed_quality("huya", &empty, 15_100, 20_000));
        assert!(!allowed_quality("huya", &empty, 15_100, 30_000));
        assert!(allowed_quality("huya", &empty, 30_000, 30_000));
        assert!(allowed_quality("huya", &empty, 30_000, 20_000));
        assert!(allowed_quality("huya", &empty, 30_000, 108_000));
        assert!(allowed_quality("huya", &empty, 30_000, 15_100));
        // Bilibili qn 30000 is Dolby, not an ordinary 4K tier.
        assert!(allowed_quality("bilibili", &empty, 30_000, 30_000));
        assert!(allowed_quality("bilibili", &empty, 30_000, 25_000));
        assert!(allowed_quality("bilibili", &empty, 30_000, 10_000));
        assert!(!allowed_quality("bilibili", &empty, 25_000, 30_000));
        assert!(!allowed_quality("bilibili", &empty, 10_000, 30_000));
        // Unclassified new tiers are not auto-selected for ordinary targets,
        // and explicit HDR/Dolby labels are recognized from catalog metadata.
        let catalog = vec![
            quality(30_000, "杜比", Some("杜比")),
            quality(25_000, "原画真彩", Some("HEVC")),
            quality(250, "超清", Some("2000 kbps · H264")),
            quality(8_500, "HDR", Some("4000 kbps · H264")),
            quality(8_600, "未知", Some("4000 kbps · H264")),
            quality(8_700, "杜比", Some("4000 kbps · H264")),
        ];
        assert!(!allowed_quality("bilibili", &catalog, 25_000, 30_000));
        assert!(allowed_quality("bilibili", &catalog, 30_000, 25_000));
        assert!(!allowed_quality("douyin", &catalog, 250, 8_500));
        assert!(!allowed_quality("douyin", &catalog, 250, 8_600));
        assert!(!allowed_quality("douyin", &catalog, 250, 8_700));
        assert!(allowed_quality("douyin", &catalog, 8_500, 8_500));
        assert!(allowed_quality("douyin", &catalog, 8_500, 250));
    }

    #[test]
    fn line_id_uses_cdn_for_douyu_and_huya_only() {
        let group = StreamGroup {
            name: "线路A".to_string(),
            priority: 0,
            candidates: Vec::new(),
        };
        let douyu = candidate(Some("tct.hlwsnode.com"));
        let huya = candidate(Some("AL"));
        let bilibili = candidate(Some("cdn.example.com"));
        assert_eq!(line_id("douyu", &group, &douyu), "cdn:tct.hlwsnode.com");
        assert_eq!(line_id("huya", &group, &huya), "cdn:AL");
        assert_eq!(line_id("bilibili", &group, &bilibili), "线路A");
        assert_eq!(line_id("douyin", &group, &bilibili), "线路A");
        let without_cdn = candidate(None);
        assert_eq!(line_id("douyu", &group, &without_cdn), "线路A");
        assert_eq!(line_id("huya", &group, &without_cdn), "线路A");
    }
}
