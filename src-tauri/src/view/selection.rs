//! 观看端画质与线路纯函数选择（docs/306 §3、§4）。
//!
//! 所有平台都先按各自档位表比较画质，再在同档内比较手选线路、编码、封装和
//! 平台顺序。这里不按 qn 数值大小跨平台排序，也不把菜单显示文字当成档位标识。

use std::cmp::Ordering;

use omnirec_ipc::{QualityInfo, ViewCodecSupport};

use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};

const HIGHEST_QN: u32 = crate::settings::RECORD_QN_HIGHEST;

/// 实际视频类型（目前 B 站按候选属性提供，其他平台由档位或名称表示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Regular,
    Hdr,
    Dolby,
}

/// 在本次轮询的候选集合中记录排序所需的轻量快照，真正返回时仍取原始候选。
#[derive(Debug, Clone, Copy)]
struct CandidateView {
    group_index: usize,
    candidate_index: usize,
    group_priority: u32,
    codec: Option<Codec>,
    format: StreamFormat,
    weight: f64,
    qn: Option<u32>,
    flavor: Flavor,
}

/// 仅当本档列出的全部编码都被当前 WebView 明确判为不可播放时为 true。
///
/// 编码未知、能力未知或列表为空都不能断言“全部明确不支持”，保持可尝试。
pub(crate) fn unsupported(quality: &QualityInfo, support: &ViewCodecSupport) -> bool {
    let mut saw_codec = false;
    if !quality.codecs.is_empty() {
        for raw in &quality.codecs {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            saw_codec = true;
            match codec_support_flag(raw, support) {
                Some(Some(false)) => {}
                _ => return false,
            }
        }
    } else if let Some(raw) = quality.codec.as_deref() {
        let raw = raw.trim();
        if !raw.is_empty() {
            saw_codec = true;
            match codec_support_flag(raw, support) {
                Some(Some(false)) => {}
                _ => return false,
            }
        }
    }
    saw_codec
}

/// 比较明确目标与实际播放档位；未知或哨兵值不猜升降。
pub(crate) fn relation(
    platform: &str,
    qualities: &[QualityInfo],
    target: u32,
    actual: u32,
) -> &'static str {
    // 0 只是自动请求结果，40000 是最高可用哨兵，两者都不是视频档位。
    if actual == 0 || actual == HIGHEST_QN {
        return "unknown";
    }
    if target == 0 || target == HIGHEST_QN {
        return "same";
    }
    if target == actual {
        return "same";
    }
    match crate::platform::compare_quality(platform, qualities, actual, target) {
        Some(Ordering::Greater) => "higher",
        Some(Ordering::Less) => "lower",
        Some(Ordering::Equal) => "same",
        None => "unknown",
    }
}

/// 从候选集合中按观看模式选出实际要起播的候选与线路。
///
/// `groups` 由调用方预先排除本轮已尝试/失败的地址；本函数还会排除空地址、
/// 明确受限档位、明确不支持的编码/封装以及普通档不匹配的特殊版本组合。
pub(crate) fn pick(
    platform: &str,
    qualities: &[QualityInfo],
    groups: &[StreamGroup],
    target: u32,
    preferred: Option<&str>,
    stream_ends: usize,
    support: &ViewCodecSupport,
) -> Option<(StreamCandidate, StreamGroup)> {
    let mut views: Vec<CandidateView> = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        for (candidate_index, candidate) in group.candidates.iter().enumerate() {
            if !candidate_usable(qualities, candidate, support) {
                continue;
            }
            views.push(CandidateView {
                group_index,
                candidate_index,
                group_priority: group.priority,
                codec: candidate.codec,
                format: candidate.format,
                weight: candidate.weight,
                qn: candidate_qn(candidate),
                flavor: candidate_flavor(platform, qualities, candidate),
            });
        }
    }
    if views.is_empty() {
        return None;
    }
    let all: Vec<&CandidateView> = views.iter().collect();

    let (pool, target_kind): (Vec<&CandidateView>, Option<Flavor>) = if target == 0 {
        // 自动沿用平台本轮真实返回的策略与顺序：以平台最先返回的有效候选所在档
        // 为基准，不在整个清单里自行挑更高档；手选线路仍只在这个同档内优先。
        let first = platform_first_view(&all)?;
        let pool = all
            .iter()
            .copied()
            .filter(|view| same_tier(platform, qualities, view.qn, first.qn))
            .collect();
        (pool, None)
    } else if target == HIGHEST_QN {
        let best = choose_highest_view(platform, qualities, &all)?;
        let pool = all
            .iter()
            .copied()
            .filter(|view| same_tier(platform, qualities, view.qn, best.qn))
            .collect();
        (pool, None)
    } else {
        let kind = target_flavor(platform, qualities, target);
        let mut manual: Vec<&CandidateView> = Vec::new();
        for view in all.iter().copied() {
            let Some(qn) = view.qn else {
                continue;
            };
            if !crate::platform::allowed_quality(platform, qualities, target, qn) {
                continue;
            }
            if !flavor_allowed(view.flavor, kind) {
                continue;
            }
            manual.push(view);
        }
        let mut selected: Option<Vec<&CandidateView>> = None;
        if !manual.is_empty() {
            let exact: Vec<&CandidateView> = manual
                .iter()
                .copied()
                .filter(|view| {
                    view.qn
                        .is_some_and(|qn| same_tier(platform, qualities, Some(qn), Some(target)))
                })
                .collect();
            if !exact.is_empty() {
                selected = Some(exact);
            } else {
                let mut lower: Vec<&CandidateView> = Vec::new();
                let mut higher: Vec<&CandidateView> = Vec::new();
                for view in manual.iter().copied() {
                    let Some(qn) = view.qn else {
                        continue;
                    };
                    match crate::platform::compare_quality(platform, qualities, qn, target) {
                        Some(Ordering::Less) => lower.push(view),
                        Some(Ordering::Greater) => higher.push(view),
                        Some(Ordering::Equal) => {}
                        None => {}
                    }
                }
                if !lower.is_empty() {
                    let best = choose_highest_view(platform, qualities, &lower)?;
                    selected = Some(
                        manual
                            .iter()
                            .copied()
                            .filter(|view| same_tier(platform, qualities, view.qn, best.qn))
                            .collect(),
                    );
                } else if !higher.is_empty() {
                    let best = choose_lowest_higher_view(platform, qualities, &higher)?;
                    selected = Some(
                        manual
                            .iter()
                            .copied()
                            .filter(|view| same_tier(platform, qualities, view.qn, best.qn))
                            .collect(),
                    );
                }
            }
        }
        match selected {
            Some(selected) => (selected, Some(kind)),
            None if !matches!(kind, Flavor::Hdr | Flavor::Dolby)
                && is_known_view_platform(platform) =>
            {
                // 四平台手选已消失的旧动态档且完全缺乏可比依据时，保留平台本轮最先返回的
                // 能确认普通类型且可播放的候选；relation 仍为 unknown，不产生升降提示。
                let safe: Vec<&CandidateView> = all
                    .iter()
                    .copied()
                    .filter(|view| {
                        let Some(qn) = view.qn else {
                            return false;
                        };
                        crate::platform::compare_quality(platform, qualities, qn, target).is_none()
                            && confirmed_ordinary(platform, qualities, groups, view)
                    })
                    .collect();
                if safe.is_empty() {
                    return None;
                }
                let first = platform_first_view(&safe)?;
                let pool = safe
                    .iter()
                    .copied()
                    .filter(|view| same_tier(platform, qualities, view.qn, first.qn))
                    .collect();
                (pool, Some(kind))
            }
            None => return None,
        }
    };

    let target_ctx = TargetContext {
        qn: (target != 0 && target != HIGHEST_QN).then_some(target),
        kind: target_kind,
    };
    let first = best_in_pool(target_ctx, preferred, groups, &pool)?;
    let chosen = if preferred.is_none() && stream_ends >= 2 {
        rotate_choice(
            platform,
            qualities,
            target_ctx,
            groups,
            &pool,
            first,
            stream_ends,
        )
    } else {
        first
    };
    let candidate = groups[chosen.group_index].candidates[chosen.candidate_index].clone();
    let group = groups[chosen.group_index].clone();
    Some((candidate, group))
}

fn codec_support_flag(codec: &str, support: &ViewCodecSupport) -> Option<Option<bool>> {
    match codec.trim().to_ascii_lowercase().as_str() {
        "h264" | "h.264" | "avc" => Some(support.h264),
        "h265" | "h.265" | "hevc" => Some(support.h265),
        "av1" => Some(support.av1),
        _ => None,
    }
}

fn candidate_qn(candidate: &StreamCandidate) -> Option<u32> {
    candidate
        .attrs
        .get("qn")
        .map(|value| value.trim())
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|qn| *qn > 0 && *qn != HIGHEST_QN)
}

fn quality_entry(qualities: &[QualityInfo], qn: u32) -> Option<&QualityInfo> {
    qualities.iter().find(|quality| quality.qn == qn)
}

fn candidate_usable(
    qualities: &[QualityInfo],
    candidate: &StreamCandidate,
    support: &ViewCodecSupport,
) -> bool {
    let Some(url) = candidate.url.as_deref() else {
        return false;
    };
    if url.trim().is_empty() {
        return false;
    }
    if matches!(
        candidate.format,
        StreamFormat::Dash | StreamFormat::AudioOnly
    ) {
        return false;
    }
    if matches!(candidate.codec, Some(Codec::Aac)) {
        return false;
    }
    let quality = candidate_qn(candidate).and_then(|qn| quality_entry(qualities, qn));
    if let Some(quality) = quality {
        if quality
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
        {
            return false;
        }
    }
    // 每个候选先按自身实际编码判断；只有候选未给出可判定编码时才回看档位摘要。
    match candidate.codec {
        Some(Codec::H264) => support.h264 != Some(false),
        Some(Codec::H265) => support.h265 != Some(false),
        Some(Codec::Av1) => support.av1 != Some(false),
        Some(Codec::Aac) => false,
        Some(Codec::Unknown) | None => {
            !quality.is_some_and(|quality| unsupported(quality, support))
        }
    }
}

fn flavor_from_text(text: &str) -> Option<Flavor> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("dolby") || text.contains("杜比") {
        return Some(Flavor::Dolby);
    }
    if lower.contains("hdr") || text.contains("高动态") {
        return Some(Flavor::Hdr);
    }
    None
}

fn platform_known_special(platform: &str, qn: u32) -> Option<Flavor> {
    if platform.eq_ignore_ascii_case("bilibili") || platform.eq_ignore_ascii_case("bili") {
        (qn == 30_000).then_some(Flavor::Dolby)
    } else if platform.eq_ignore_ascii_case("huya") {
        matches!(qn, 15_100 | 30_000).then_some(Flavor::Hdr)
    } else {
        None
    }
}

fn is_known_view_platform(platform: &str) -> bool {
    platform.eq_ignore_ascii_case("bilibili")
        || platform.eq_ignore_ascii_case("bili")
        || platform.eq_ignore_ascii_case("douyu")
        || platform.eq_ignore_ascii_case("huya")
        || platform.eq_ignore_ascii_case("douyin")
        || platform.eq_ignore_ascii_case("soop")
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

fn platform_known_regular(platform: &str, qn: u32) -> bool {
    if platform.eq_ignore_ascii_case("bilibili") || platform.eq_ignore_ascii_case("bili") {
        matches!(qn, 25_000 | 20_000 | 15_000 | 10_000 | 400 | 250 | 150 | 80)
    } else if platform.eq_ignore_ascii_case("douyu") {
        matches!(douyu_rate_for_qn(qn), Some(0 | 1 | 2 | 3 | 4 | 8))
    } else if platform.eq_ignore_ascii_case("huya") {
        qn >= 100_000 || matches!(qn, 80 | 150 | 250 | 400 | 10_000 | 15_000 | 20_000)
    } else if platform.eq_ignore_ascii_case("douyin") {
        matches!(qn, 10_000 | 400 | 250 | 150 | 80 | 79)
    } else if platform.eq_ignore_ascii_case("soop") {
        crate::platform::soop::preset_height(qn).is_some_and(|height| {
            matches!(height, 2160 | 1440 | 1080 | 720 | 540 | 480 | 360 | 240)
        })
    } else {
        false
    }
}

fn entry_has_regular_marker(entry: &QualityInfo) -> bool {
    let hint = entry.hint.as_deref().unwrap_or("");
    let combined = format!("{} {hint}", entry.label).to_ascii_lowercase();
    [
        "原画", "蓝光", "超清", "高清", "标清", "极速", "流畅", "普通", "标准", "sdr", "2k", "4k",
        "1080", "720", "540", "480", "360",
    ]
    .iter()
    .any(|marker| combined.contains(marker))
}

fn confirmed_ordinary(
    platform: &str,
    qualities: &[QualityInfo],
    groups: &[StreamGroup],
    view: &CandidateView,
) -> bool {
    if view.flavor != Flavor::Regular {
        return false;
    }
    let Some(qn) = view.qn else {
        return false;
    };
    let candidate = &groups[view.group_index].candidates[view.candidate_index];
    if candidate
        .attrs
        .get("videoType")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("regular"))
    {
        return true;
    }
    if platform_known_regular(platform, qn) {
        return true;
    }
    quality_entry(qualities, qn).is_some_and(entry_has_regular_marker)
}

fn target_flavor(platform: &str, qualities: &[QualityInfo], target: u32) -> Flavor {
    if let Some(entry) = quality_entry(qualities, target) {
        if let Some(flavor) = flavor_from_text(&entry.label)
            .or_else(|| entry.hint.as_deref().and_then(flavor_from_text))
        {
            return flavor;
        }
    }
    platform_known_special(platform, target).unwrap_or(Flavor::Regular)
}

fn candidate_flavor(
    platform: &str,
    qualities: &[QualityInfo],
    candidate: &StreamCandidate,
) -> Flavor {
    // 候选实际视频类型优先于菜单的单行摘要；同编号多类型时不能用菜单普通行覆盖。
    if let Some(raw) = candidate.attrs.get("videoType") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "regular" => return Flavor::Regular,
            "hdr" => return Flavor::Hdr,
            "dolby" => return Flavor::Dolby,
            _ => {}
        }
    }
    if let Some(label) = candidate.attrs.get("label") {
        if let Some(flavor) = flavor_from_text(label) {
            return flavor;
        }
    }
    if let Some(flavor) = flavor_from_text(&candidate.name) {
        return flavor;
    }
    if let Some(qn) = candidate_qn(candidate) {
        if let Some(entry) = quality_entry(qualities, qn) {
            if let Some(flavor) = flavor_from_text(&entry.label)
                .or_else(|| entry.hint.as_deref().and_then(flavor_from_text))
            {
                return flavor;
            }
        }
        if let Some(flavor) = platform_known_special(platform, qn) {
            return flavor;
        }
    }
    Flavor::Regular
}

fn flavor_allowed(candidate: Flavor, target: Flavor) -> bool {
    match candidate {
        Flavor::Regular => true,
        Flavor::Hdr => target == Flavor::Hdr,
        Flavor::Dolby => target == Flavor::Dolby,
    }
}

fn compare_tier(
    platform: &str,
    qualities: &[QualityInfo],
    left: Option<u32>,
    right: Option<u32>,
) -> Option<Ordering> {
    match (left, right) {
        (Some(left), Some(right)) => {
            if left == right {
                Some(Ordering::Equal)
            } else {
                crate::platform::compare_quality(platform, qualities, left, right)
            }
        }
        (None, None) => Some(Ordering::Equal),
        _ => None,
    }
}

fn same_tier(
    platform: &str,
    qualities: &[QualityInfo],
    left: Option<u32>,
    right: Option<u32>,
) -> bool {
    compare_tier(platform, qualities, left, right) == Some(Ordering::Equal)
}

fn quality_known(platform: &str, qualities: &[QualityInfo], qn: u32) -> bool {
    if qn == 0 || qn == HIGHEST_QN {
        return false;
    }
    qualities.iter().any(|quality| quality.qn == qn)
        || qualities.iter().any(|quality| {
            quality.qn != 0
                && quality.qn != HIGHEST_QN
                && quality.qn != qn
                && crate::platform::compare_quality(platform, qualities, qn, quality.qn).is_some()
        })
}

/// 高到低排序；无法比较时优先可确认档位，未确认的两项保持平台原顺序。
fn tier_order(
    platform: &str,
    qualities: &[QualityInfo],
    left: Option<u32>,
    right: Option<u32>,
) -> Ordering {
    match compare_tier(platform, qualities, left, right) {
        Some(Ordering::Greater) => Ordering::Less,
        Some(Ordering::Less) => Ordering::Greater,
        Some(Ordering::Equal) => Ordering::Equal,
        None => match (left, right) {
            (Some(left), Some(right)) => {
                let left_known = quality_known(platform, qualities, left);
                let right_known = quality_known(platform, qualities, right);
                match (left_known, right_known) {
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    _ => Ordering::Equal,
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
    }
}

fn platform_first_view<'a>(views: &[&'a CandidateView]) -> Option<&'a CandidateView> {
    let mut best: Option<&'a CandidateView> = None;
    for view in views.iter().copied() {
        let replace = match best {
            None => true,
            Some(current) => {
                (view.group_priority, view.group_index, view.candidate_index)
                    < (
                        current.group_priority,
                        current.group_index,
                        current.candidate_index,
                    )
            }
        };
        if replace {
            best = Some(view);
        }
    }
    best
}

fn choose_highest_view<'a>(
    platform: &str,
    qualities: &[QualityInfo],
    views: &[&'a CandidateView],
) -> Option<&'a CandidateView> {
    let mut best: Option<&'a CandidateView> = None;
    for view in views.iter().copied() {
        let replace = match best {
            None => true,
            Some(current) => tier_order(platform, qualities, view.qn, current.qn) == Ordering::Less,
        };
        if replace {
            best = Some(view);
        }
    }
    best
}

fn choose_lowest_higher_view<'a>(
    platform: &str,
    qualities: &[QualityInfo],
    views: &[&'a CandidateView],
) -> Option<&'a CandidateView> {
    let mut best: Option<&'a CandidateView> = None;
    for view in views.iter().copied() {
        let replace = match best {
            None => true,
            Some(current) => {
                compare_tier(platform, qualities, view.qn, current.qn) == Some(Ordering::Less)
            }
        };
        if replace {
            best = Some(view);
        }
    }
    best
}

fn codec_rank(codec: Option<Codec>) -> u8 {
    u8::from(codec == Some(Codec::H264))
}

fn format_rank(format: StreamFormat) -> u8 {
    match format {
        StreamFormat::Flv => 3,
        StreamFormat::Hls => 2,
        StreamFormat::HttpTs => 1,
        StreamFormat::Dash | StreamFormat::AudioOnly => 0,
    }
}

fn flavor_rank(flavor: Flavor, target_kind: Option<Flavor>) -> u8 {
    match target_kind.filter(|kind| matches!(kind, Flavor::Hdr | Flavor::Dolby)) {
        Some(special) => match flavor {
            Flavor::Regular => 1,
            flavor if flavor == special => 2,
            _ => 0,
        },
        // 菜单同一编号以普通版为先；特殊版只在普通版未提供时参与最高可用/自动。
        None => u8::from(flavor == Flavor::Regular),
    }
}

/// 当前目标上下文：明确目标的 qn 与视频类型；自动/最高可用哨兵时均为 None。
#[derive(Debug, Clone, Copy)]
struct TargetContext {
    qn: Option<u32>,
    kind: Option<Flavor>,
}

fn within_tier_order(
    target: TargetContext,
    preferred: Option<&str>,
    groups: &[StreamGroup],
    left: &CandidateView,
    right: &CandidateView,
) -> Ordering {
    flavor_rank(right.flavor, target.kind)
        .cmp(&flavor_rank(left.flavor, target.kind))
        .then_with(|| {
            let left_exact = target.qn.is_some_and(|qn| left.qn == Some(qn));
            let right_exact = target.qn.is_some_and(|qn| right.qn == Some(qn));
            right_exact.cmp(&left_exact)
        })
        .then_with(|| {
            let left_preferred =
                preferred.is_some_and(|name| groups[left.group_index].name == name);
            let right_preferred =
                preferred.is_some_and(|name| groups[right.group_index].name == name);
            right_preferred.cmp(&left_preferred)
        })
        .then_with(|| codec_rank(right.codec).cmp(&codec_rank(left.codec)))
        .then_with(|| format_rank(right.format).cmp(&format_rank(left.format)))
        .then_with(|| left.group_priority.cmp(&right.group_priority))
        .then_with(|| left.group_index.cmp(&right.group_index))
        .then_with(|| match right.weight.partial_cmp(&left.weight) {
            Some(order) => order,
            None => Ordering::Equal,
        })
        .then_with(|| left.candidate_index.cmp(&right.candidate_index))
}

fn best_in_pool<'a>(
    target: TargetContext,
    preferred: Option<&str>,
    groups: &[StreamGroup],
    pool: &[&'a CandidateView],
) -> Option<&'a CandidateView> {
    let mut best: Option<&'a CandidateView> = None;
    for view in pool.iter().copied() {
        let replace = match best {
            None => true,
            Some(current) => {
                within_tier_order(target, preferred, groups, view, current) == Ordering::Less
            }
        };
        if replace {
            best = Some(view);
        }
    }
    best
}

fn rotate_choice<'a>(
    platform: &str,
    qualities: &[QualityInfo],
    target: TargetContext,
    groups: &[StreamGroup],
    pool: &[&'a CandidateView],
    first: &'a CandidateView,
    stream_ends: usize,
) -> &'a CandidateView {
    let Some(first_qn) = first.qn else {
        return first;
    };
    if first_qn == 0 || first_qn == HIGHEST_QN {
        return first;
    }
    let first_group_name = groups[first.group_index].name.as_str();
    let mut group_best: Vec<&'a CandidateView> = Vec::new();
    for group_index in 0..groups.len() {
        let in_group: Vec<&'a CandidateView> = pool
            .iter()
            .copied()
            .filter(|view| view.group_index == group_index)
            .collect();
        if let Some(best) = best_in_pool(target, None, groups, &in_group) {
            group_best.push(best);
        }
    }
    let alternatives: Vec<&'a CandidateView> = group_best
        .into_iter()
        .filter(|view| {
            let group = &groups[view.group_index];
            view.group_index != first.group_index
                && group.name != first_group_name
                && view.codec == first.codec
                && view.flavor == first.flavor
                && same_tier(platform, qualities, view.qn, Some(first_qn))
        })
        .collect();
    if alternatives.is_empty() {
        return first;
    }
    // 连续两次未播稳才开始轮换同档其它线路，第三次回到首选；不改变手选线路。
    let index = (stream_ends - 1) % (alternatives.len() + 1);
    if index == 0 {
        first
    } else {
        alternatives[index - 1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn quality(qn: u32, label: &str) -> QualityInfo {
        QualityInfo {
            qn,
            label: label.to_string(),
            available: true,
            codec: Some("h264".into()),
            codecs: vec!["h264".into()],
            ..Default::default()
        }
    }

    fn with_codecs(mut item: QualityInfo, codecs: &[&str]) -> QualityInfo {
        item.codecs = codecs.iter().map(|codec| (*codec).to_string()).collect();
        item.codec = item.codecs.first().cloned();
        item
    }

    fn with_rank(mut item: QualityInfo, kbps: u32) -> QualityInfo {
        item.rank_kbps = Some(kbps);
        item
    }

    fn unavailable(mut item: QualityInfo, reason: &str) -> QualityInfo {
        item.available = false;
        item.unavailable_reason = Some(reason.to_string());
        item
    }

    fn support(h264: Option<bool>, h265: Option<bool>, av1: Option<bool>) -> ViewCodecSupport {
        ViewCodecSupport {
            h264,
            h265,
            av1,
            ..Default::default()
        }
    }

    fn candidate(qn: u32, codec: Codec, format: StreamFormat) -> StreamCandidate {
        let mut attrs = BTreeMap::new();
        attrs.insert("qn".to_string(), qn.to_string());
        StreamCandidate {
            id: format!("{qn}-{codec:?}-{format:?}"),
            name: format!("{qn}"),
            weight: qn as f64,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: None,
            url: Some(format!("https://example.invalid/{qn}-{codec:?}-{format:?}")),
            headers: BTreeMap::new(),
            attrs,
        }
    }

    fn with_attr(mut candidate: StreamCandidate, key: &str, value: &str) -> StreamCandidate {
        candidate.attrs.insert(key.to_string(), value.to_string());
        candidate
    }

    fn group(name: &str, priority: u32, candidates: Vec<StreamCandidate>) -> StreamGroup {
        StreamGroup {
            name: name.to_string(),
            priority,
            candidates,
        }
    }

    fn picked_qn(result: Option<(StreamCandidate, StreamGroup)>) -> Option<u32> {
        result.and_then(|(candidate, _)| candidate_qn(&candidate))
    }

    #[test]
    fn unsupported_requires_all_tier_codecs_explicitly_rejected() {
        let both = with_codecs(quality(10_000, "1080P"), &["h264", "h265"]);
        assert!(unsupported(&both, &support(Some(false), Some(false), None)));
        assert!(!unsupported(&both, &support(Some(false), Some(true), None)));
        assert!(!unsupported(&both, &support(Some(false), None, None)));

        let with_unknown = with_codecs(quality(10_000, "1080P"), &["h264", "unknown"]);
        assert!(!unsupported(
            &with_unknown,
            &support(Some(false), Some(false), Some(false))
        ));

        let single = QualityInfo {
            codec: Some("h265".into()),
            codecs: Vec::new(),
            ..quality(25_000, "2K")
        };
        assert!(unsupported(&single, &support(None, Some(false), None)));
        assert!(!unsupported(&single, &support(None, Some(true), None)));

        let unknown = QualityInfo {
            codec: None,
            codecs: Vec::new(),
            ..quality(400, "蓝光")
        };
        assert!(!unsupported(&unknown, &ViewCodecSupport::default()));
    }

    #[test]
    fn soop_selects_nearest_fallback_and_reports_direction() {
        let list = [quality(720, "720p"), quality(360, "360p")];
        let groups = [group(
            "SOOP",
            0,
            vec![
                candidate(720, Codec::H264, StreamFormat::Hls),
                candidate(360, Codec::H264, StreamFormat::Hls),
            ],
        )];
        for (target, actual, direction) in [
            (1080, 720, "lower"),
            (540, 360, "lower"),
            (180, 360, "higher"),
            (720, 720, "same"),
        ] {
            assert_eq!(
                picked_qn(pick(
                    "soop",
                    &list,
                    &groups,
                    target,
                    None,
                    0,
                    &ViewCodecSupport::default()
                )),
                Some(actual)
            );
            assert_eq!(relation("soop", &list, target, actual), direction);
        }
    }

    #[test]
    fn soop_safe_ordinary_fallback_recognizes_regular_presets_and_secondary_ids() {
        let can_play = support(Some(true), Some(true), None);
        // 100_000 对 SOOP 属于无法解析高度的旧/未知档位（preset_height == None），
        // 应落入安全普通档兜底，并识别 540p / 360p 及带子后缀的普通预设。
        let secondary_720 = 720 * 100_000 + 12_345;
        let qualities = vec![
            quality(secondary_720, "720p · hd"),
            quality(540, "540p"),
            quality(360, "360p"),
        ];
        let groups = vec![group(
            "SOOP",
            0,
            vec![
                with_attr(
                    candidate(1080, Codec::H265, StreamFormat::Hls),
                    "videoType",
                    "hdr",
                ),
                candidate(secondary_720, Codec::H264, StreamFormat::Hls),
                candidate(540, Codec::H264, StreamFormat::Hls),
                candidate(360, Codec::H264, StreamFormat::Hls),
            ],
        )];
        let picked = pick("soop", &qualities, &groups, 100_000, None, 0, &can_play)
            .expect("SOOP 应跳过 HDR 候选并回落到可确认的普通预设");
        assert_eq!(picked_qn(Some(picked)), Some(secondary_720));
        assert_eq!(
            relation("soop", &qualities, 100_000, secondary_720),
            "unknown"
        );

        // 仅含 540p / 360p 普通预设时同样可识别并安全兜底。
        let lower_only = vec![quality(540, "540p"), quality(360, "360p")];
        let lower_groups = vec![group(
            "SOOP",
            0,
            vec![
                candidate(540, Codec::H264, StreamFormat::Hls),
                candidate(360, Codec::H264, StreamFormat::Hls),
            ],
        )];
        assert_eq!(
            picked_qn(pick(
                "soop",
                &lower_only,
                &lower_groups,
                100_000,
                None,
                0,
                &can_play
            )),
            Some(540)
        );
        assert!(entry_has_regular_marker(&quality(540, "540p")));
        assert!(entry_has_regular_marker(&quality(360, "360p")));
    }

    #[test]
    fn relation_uses_platform_order_and_never_guesses_unknown_tiers() {
        let bilibili = vec![
            quality(25_000, "2K 原画（高帧率）"),
            quality(10_000, "1080P 高码率（高帧率）"),
            quality(400, "1080P 蓝光"),
        ];
        assert_eq!(relation("bilibili", &bilibili, 25_000, 10_000), "lower");
        assert_eq!(relation("bilibili", &bilibili, 10_000, 25_000), "higher");
        assert_eq!(relation("bilibili", &bilibili, 10_000, 10_000), "same");
        assert_eq!(relation("bilibili", &bilibili, 0, 400), "same");
        assert_eq!(relation("bilibili", &bilibili, 40_000, 400), "same");
        assert_eq!(relation("bilibili", &bilibili, 10_000, 0), "unknown");

        let douyin = vec![
            quality(10_000, "原画"),
            quality(400, "蓝光"),
            quality(250, "超清"),
            quality(80, "标清"),
        ];
        assert_eq!(relation("douyin", &douyin, 250, 400), "higher");
        assert_eq!(relation("douyin", &douyin, 250, 80), "lower");
        assert_eq!(
            relation("douyin", &douyin, 250, 250_000),
            "unknown",
            "未知新增键关系不能瞎猜"
        );

        let huya = vec![
            with_rank(quality(100_000, "蓝光30M"), 30_000),
            with_rank(quality(120_000, "蓝光20M"), 20_000),
        ];
        assert_eq!(
            relation("huya", &huya, 100_000, 120_000),
            "lower",
            "虎牙自定义编号不按数字大小排序"
        );
        assert_eq!(relation("huya", &huya, 120_000, 100_000), "higher");
    }

    #[test]
    fn q01_bilibili_cross_line_selection_and_line_preview_share_rules() {
        let qualities = vec![
            with_codecs(quality(25_000, "2K 原画（高帧率）"), &["h265"]),
            with_codecs(quality(10_000, "1080P 高码率（高帧率）"), &["h264"]),
        ];
        let groups = vec![
            group(
                "线路1",
                0,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路2",
                1,
                vec![
                    candidate(25_000, Codec::H265, StreamFormat::Flv),
                    candidate(10_000, Codec::H264, StreamFormat::Flv),
                ],
            ),
            group(
                "线路3",
                2,
                vec![candidate(25_000, Codec::H265, StreamFormat::Flv)],
            ),
        ];
        let both = support(Some(true), Some(true), None);

        // 自动请求沿用平台自动返回的首个可播放档，不自行跨线升级。
        let auto = pick("bilibili", &qualities, &groups, 0, None, 0, &both).unwrap();
        assert_eq!(picked_qn(Some(auto.clone())), Some(10_000));
        assert_eq!(auto.1.name, "线路1");

        // 手选 2K 先在全部线路里匹配目标档，再在混合线路内优先 2K 而不是 1080P H.264。
        let manual = pick("bilibili", &qualities, &groups, 25_000, None, 0, &both).unwrap();
        assert_eq!(picked_qn(Some(manual.clone())), Some(25_000));
        assert_eq!(manual.1.name, "线路2");

        // 最高可用与手选 2K 命中同一实际档位。
        let highest = pick("bilibili", &qualities, &groups, 40_000, None, 0, &both).unwrap();
        assert_eq!(picked_qn(Some(highest.clone())), Some(25_000));
        assert_eq!(highest.1.name, "线路2");

        // 手选低档也必须优先满足低档，不因存在更高档跳到 2K。
        let low = pick("bilibili", &qualities, &groups, 10_000, None, 0, &both).unwrap();
        assert_eq!(picked_qn(Some(low)), Some(10_000));

        // 指定线路的预览在单线路内运行同一函数。
        let line1 = pick("bilibili", &qualities, &groups[..1], 25_000, None, 0, &both).unwrap();
        assert_eq!(picked_qn(Some(line1.clone())), Some(10_000));
        assert_eq!(line1.1.name, "线路1");
        let line2 = pick(
            "bilibili",
            &qualities,
            std::slice::from_ref(&groups[1]),
            25_000,
            None,
            0,
            &both,
        )
        .unwrap();
        assert_eq!(picked_qn(Some(line2.clone())), Some(25_000));
        assert_eq!(line2.1.name, "线路2");
        let line3 = pick(
            "bilibili",
            &qualities,
            std::slice::from_ref(&groups[2]),
            25_000,
            None,
            0,
            &both,
        )
        .unwrap();
        assert_eq!(picked_qn(Some(line3)), Some(25_000));

        // HEVC 不可播放时，手选 2K 和最高可用同档换到可解码的 1080P H.264。
        let no_hevc = support(Some(true), Some(false), None);
        assert_eq!(
            picked_qn(pick(
                "bilibili", &qualities, &groups, 25_000, None, 0, &no_hevc
            )),
            Some(10_000)
        );
        assert_eq!(
            picked_qn(pick(
                "bilibili", &qualities, &groups, 40_000, None, 0, &no_hevc
            )),
            Some(10_000)
        );

        // 能力未知时不能误禁整档，仍尝试 2K HEVC。
        let unknown_capability = ViewCodecSupport::default();
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &qualities,
                &groups,
                40_000,
                None,
                0,
                &unknown_capability
            )),
            Some(25_000)
        );
    }

    #[test]
    fn q02_candidate_codec_wins_over_tier_summary_and_rejects_only_confirmed_mismatch() {
        // 档位摘要写 HEVC，但实际返回 H.264 候选；本机 HEVC 不支持也不应误杀。
        let qualities = vec![with_codecs(quality(25_000, "2K 原画"), &["h265"])];
        let actual_h264 = vec![group(
            "线路1",
            0,
            vec![candidate(25_000, Codec::H264, StreamFormat::Flv)],
        )];
        let h264_only = support(Some(true), Some(false), None);
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &qualities,
                &actual_h264,
                25_000,
                None,
                0,
                &h264_only
            )),
            Some(25_000)
        );

        // 档位摘要写 H.264，但实际返回 HEVC 且本机明确不支持：必须排除该候选。
        let summary_h264 = vec![with_codecs(quality(10_000, "1080P 高码率"), &["h264"])];
        let groups = vec![
            group(
                "线路1",
                0,
                vec![
                    candidate(10_000, Codec::H265, StreamFormat::Flv),
                    candidate(10_000, Codec::H264, StreamFormat::Flv),
                ],
            ),
            group(
                "线路2",
                1,
                vec![candidate(10_000, Codec::H265, StreamFormat::Flv)],
            ),
        ];
        let picked = pick(
            "bilibili",
            &summary_h264,
            &groups,
            10_000,
            None,
            0,
            &h264_only,
        )
        .expect("应选可解码的 H.264");
        assert_eq!(picked.0.codec, Some(Codec::H264));

        // 候选没有可判定编码时才回看档位摘要，且仍只在明确全不支持时排除。
        let mut unknown_codec = candidate(10_000, Codec::Unknown, StreamFormat::Flv);
        unknown_codec.attrs.insert("qn".into(), "10000".into());
        let fallback = vec![group("线路1", 0, vec![unknown_codec])];
        assert!(pick(
            "bilibili",
            &summary_h264,
            &fallback,
            10_000,
            None,
            0,
            &support(Some(false), None, None)
        )
        .is_none());
        assert!(pick(
            "bilibili",
            &summary_h264,
            &fallback,
            10_000,
            None,
            0,
            &ViewCodecSupport::default()
        )
        .is_some());

        // 已尝试/失败或空地址候选被排除后，同档其它可解码组合继续可用。
        let mut failed = candidate(10_000, Codec::H265, StreamFormat::Flv);
        failed.url = None;
        let after_failure = vec![group(
            "线路1",
            0,
            vec![failed, candidate(10_000, Codec::H264, StreamFormat::Flv)],
        )];
        let picked = pick(
            "bilibili",
            &summary_h264,
            &after_failure,
            10_000,
            None,
            0,
            &support(Some(true), Some(true), None),
        )
        .expect("同档仍有 H.264 候选");
        assert_eq!(picked.0.codec, Some(Codec::H264));
    }

    #[test]
    fn q03_huya_source_rank_and_zero_rate_are_not_fabricated_or_overridden() {
        let qualities = vec![
            with_rank(
                QualityInfo {
                    hint: Some("源码率".into()),
                    ..quality(100_000, "蓝光30M")
                },
                30_000,
            ),
            with_rank(
                QualityInfo {
                    hint: Some("20000 kbps".into()),
                    ..quality(120_000, "蓝光20M")
                },
                20_000,
            ),
            with_rank(quality(104_000, "蓝光4M"), 4_000),
        ];
        let groups = vec![group(
            "线路1",
            0,
            vec![
                candidate(104_000, Codec::H264, StreamFormat::Flv),
                candidate(120_000, Codec::H264, StreamFormat::Flv),
                candidate(100_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let can_play = support(Some(true), Some(false), None);
        assert_eq!(
            picked_qn(pick(
                "huya", &qualities, &groups, 40_000, None, 0, &can_play
            )),
            Some(100_000),
            "最高可用按同场源码率排序取 30M"
        );
        assert_eq!(
            picked_qn(pick(
                "huya", &qualities, &groups, 120_000, None, 0, &can_play
            )),
            Some(120_000),
            "手选 20M 不越档到 30M"
        );

        // 无标称码率、源码率 0 的普通房：按已确认平台顺序，不固定换算成 10M。
        // 清单把 400 放在 10000 前时，400 即可信顺序的较高档，不按编号大小反推。
        let ordinary = vec![
            quality(400, "蓝光"),
            QualityInfo {
                hint: Some("源码率".into()),
                ..quality(10_000, "原画")
            },
        ];
        let ordinary_groups = vec![group(
            "线路1",
            0,
            vec![
                candidate(400, Codec::H264, StreamFormat::Flv),
                candidate(10_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        assert_eq!(
            picked_qn(pick(
                "huya",
                &ordinary,
                &ordinary_groups,
                40_000,
                None,
                0,
                &can_play
            )),
            Some(400),
            "缺可比较码率时只信任已确认的平台清单顺序，不按编号大小"
        );
        assert_eq!(
            picked_qn(pick(
                "huya",
                &ordinary,
                &ordinary_groups,
                10_000,
                None,
                0,
                &can_play
            )),
            Some(10_000)
        );
    }

    #[test]
    fn q05_douyin_same_size_tiers_missing_target_and_unknown_keys() {
        let mut qualities = vec![
            quality(10_000, "原画"),
            quality(400, "蓝光"),
            quality(80, "标清"),
        ];
        qualities[0].rank_kbps = Some(8_000);
        qualities[1].rank_kbps = Some(6_000);
        qualities[2].rank_kbps = Some(1_000);
        let mut original = candidate(10_000, Codec::H264, StreamFormat::Flv);
        original.width = Some(1920);
        original.height = Some(1080);
        let mut blue = candidate(400, Codec::H264, StreamFormat::Flv);
        blue.width = Some(1920);
        blue.height = Some(1080);
        let mut sd = candidate(80, Codec::H264, StreamFormat::Flv);
        sd.width = Some(1920);
        sd.height = Some(1080);
        let groups = vec![group(
            "线路1",
            0,
            vec![blue.clone(), sd.clone(), original.clone()],
        )];
        let can_play = support(Some(true), Some(false), None);
        assert_eq!(
            picked_qn(pick(
                "douyin", &qualities, &groups, 10_000, None, 0, &can_play
            )),
            Some(10_000),
            "同尺寸仍按不同档位身份精确回选原画"
        );
        assert_eq!(
            picked_qn(pick("douyin", &qualities, &groups, 400, None, 0, &can_play)),
            Some(400)
        );

        // 目标超清缺失：有低档标清时先选低档，不按编号差选择更高的蓝光。
        assert_eq!(
            picked_qn(pick("douyin", &qualities, &groups, 250, None, 0, &can_play)),
            Some(80)
        );
        let only_higher = vec![group("线路1", 0, vec![original.clone(), blue.clone()])];
        assert_eq!(
            picked_qn(pick(
                "douyin",
                &qualities,
                &only_higher,
                250,
                None,
                0,
                &can_play
            )),
            Some(400),
            "只剩更高档时取最接近的更高档"
        );

        // 未知新增键不影响已知档选择，也不靠合成编号大小猜关系。
        let unknown = with_codecs(quality(250_000, "新档"), &["h264"]);
        let mut unknown_candidate = candidate(250_000, Codec::H264, StreamFormat::Flv);
        unknown_candidate
            .attrs
            .insert("sdkKey".into(), "new".into());
        let with_unknown = vec![quality(10_000, "原画"), quality(400, "蓝光"), unknown];
        let unknown_groups = vec![group(
            "线路1",
            0,
            vec![unknown_candidate.clone(), blue.clone()],
        )];
        assert_eq!(
            picked_qn(pick(
                "douyin",
                &with_unknown,
                &unknown_groups,
                400,
                None,
                0,
                &can_play
            )),
            Some(400)
        );
        let only_unknown = vec![group("线路1", 0, vec![unknown_candidate])];
        assert!(
            pick(
                "douyin",
                &with_unknown,
                &only_unknown,
                400,
                None,
                0,
                &can_play
            )
            .is_none(),
            "未知键不能冒充已知普通档"
        );
    }

    #[test]
    fn q06_modes_fallback_order_and_unrankable_targets() {
        // 临时使用更高档：没有同档或低档时选最低更高档。
        let qualities = vec![
            quality(10_000, "原画"),
            quality(400, "蓝光"),
            quality(250, "超清"),
            quality(80, "标清"),
        ];
        let only_high = vec![group(
            "线路1",
            0,
            vec![
                candidate(10_000, Codec::H264, StreamFormat::Flv),
                candidate(400, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let can_play = support(Some(true), Some(false), None);
        assert_eq!(
            picked_qn(pick(
                "douyin", &qualities, &only_high, 250, None, 0, &can_play
            )),
            Some(400),
            "只剩更高档时取最近的更高档，不取最高原画"
        );

        // 手选目标比最高档还高且没有低档时，不能误报无法比较之外的结果。
        let other_platform = vec![group(
            "线路1",
            0,
            vec![candidate(250, Codec::H264, StreamFormat::Flv)],
        )];
        assert!(pick(
            "custom",
            &qualities,
            &other_platform,
            999,
            None,
            0,
            &can_play
        )
        .is_none());

        // 其他平台只能按本房间清单顺序比较，不能按 qn 数字大小。
        let ordered = vec![quality(80, "高"), quality(10_000, "低")];
        let ordered_groups = vec![group(
            "线路1",
            0,
            vec![
                candidate(10_000, Codec::H264, StreamFormat::Flv),
                candidate(80, Codec::H264, StreamFormat::Flv),
            ],
        )];
        assert_eq!(
            picked_qn(pick(
                "custom",
                &ordered,
                &ordered_groups,
                40_000,
                None,
                0,
                &can_play
            )),
            Some(80),
            "清单顺序优先于编号大小"
        );

        // 自动与最高可用不同：自动尊重平台先返回结果，最高可用选清单最高档。
        let auto_vs_highest = vec![
            quality(25_000, "2K 原画（高帧率）"),
            quality(10_000, "1080P 高码率（高帧率）"),
        ];
        let bili_groups = vec![
            group(
                "线路1",
                0,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路2",
                1,
                vec![candidate(25_000, Codec::H264, StreamFormat::Flv)],
            ),
        ];
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &auto_vs_highest,
                &bili_groups,
                0,
                None,
                0,
                &can_play
            )),
            Some(10_000)
        );
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &auto_vs_highest,
                &bili_groups,
                40_000,
                None,
                0,
                &can_play
            )),
            Some(25_000)
        );

        // 斗鱼：目标蓝光 4M 缺失时低档优先于高档，且明确受限候选不参与。
        let douyu = vec![
            quality(10_000, "原画"),
            quality(401, "蓝光8M"),
            quality(400, "蓝光4M"),
            quality(250, "超清3M"),
            unavailable(quality(150, "高清2M"), "permission"),
        ];
        let douyu_groups = vec![group(
            "线路1",
            0,
            vec![
                candidate(401, Codec::H264, StreamFormat::Flv),
                candidate(250, Codec::H264, StreamFormat::Flv),
                candidate(150, Codec::H264, StreamFormat::Flv),
            ],
        )];
        assert_eq!(
            picked_qn(pick(
                "douyu",
                &douyu,
                &douyu_groups,
                400,
                None,
                0,
                &can_play
            )),
            Some(250),
            "权限不可用的高清跳过，剩余较低档优先于较高档"
        );

        // 明确不可用原因才过滤；原因未知（None）不凭猜测禁用已有地址候选。
        let mut uncertain = quality(401, "蓝光8M");
        uncertain.available = false;
        let uncertain_qualities = vec![quality(250, "超清3M"), uncertain];
        let uncertain_groups = vec![group(
            "线路1",
            0,
            vec![candidate(401, Codec::H264, StreamFormat::Flv)],
        )];
        assert_eq!(
            picked_qn(pick(
                "douyu",
                &uncertain_qualities,
                &uncertain_groups,
                401,
                None,
                0,
                &can_play
            )),
            Some(401)
        );
    }

    #[test]
    fn empty_urls_incompatible_formats_and_duplicate_source_taxes_are_filtered() {
        let qualities = vec![quality(10_000, "原画")];
        let mut no_url = candidate(10_000, Codec::H264, StreamFormat::Flv);
        no_url.url = None;
        let mut blank_url = candidate(10_000, Codec::H264, StreamFormat::Flv);
        blank_url.url = Some("   ".into());
        let groups = vec![group("线路1", 0, vec![no_url, blank_url])];
        assert!(pick(
            "bilibili",
            &qualities,
            &groups,
            10_000,
            None,
            0,
            &ViewCodecSupport::default()
        )
        .is_none());

        let dash = candidate(10_000, Codec::H264, StreamFormat::Dash);
        let audio = candidate(10_000, Codec::H264, StreamFormat::AudioOnly);
        let aac = candidate(10_000, Codec::Aac, StreamFormat::Flv);
        let good = candidate(10_000, Codec::H264, StreamFormat::Flv);
        let groups = vec![group("线路1", 0, vec![dash, audio, aac, good.clone()])];
        let picked = pick(
            "bilibili",
            &qualities,
            &groups,
            10_000,
            None,
            0,
            &ViewCodecSupport::default(),
        )
        .expect("只保留可播放的封装/编码组合");
        assert_eq!(picked.0.id, good.id);
    }

    #[test]
    fn line_preview_preference_and_stable_ordering_keep_platform_order() {
        let qualities = vec![
            quality(25_000, "2K 原画"),
            quality(10_000, "1080P 高码率"),
            quality(400, "蓝光"),
        ];
        let can_play = support(Some(true), Some(true), None);
        let groups = vec![
            group(
                "线路A",
                0,
                vec![candidate(10_000, Codec::H265, StreamFormat::Hls)],
            ),
            group(
                "线路B",
                1,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
        ];
        // 同档跨线路仍优先 H.264/FLV 兼容组合，再按平台线路顺序。
        let picked = pick("bilibili", &qualities, &groups, 10_000, None, 0, &can_play).unwrap();
        assert_eq!(picked.1.name, "线路B");
        assert_eq!(picked.0.codec, Some(Codec::H264));

        // 手选线路只在同档内优先：偏好 A 会压过 B 的编码/封装偏好。
        let preferred = pick(
            "bilibili",
            &qualities,
            &groups,
            10_000,
            Some("线路A"),
            0,
            &can_play,
        )
        .unwrap();
        assert_eq!(preferred.1.name, "线路A");

        // 偏好线路没有目标档时仍按档位优先选到其它线路，不能跨档留在 A。
        let tier_groups = vec![
            group(
                "线路A",
                0,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路B",
                1,
                vec![candidate(25_000, Codec::H264, StreamFormat::Flv)],
            ),
        ];
        let picked = pick(
            "bilibili",
            &qualities,
            &tier_groups,
            25_000,
            Some("线路A"),
            0,
            &can_play,
        )
        .unwrap();
        assert_eq!(picked.1.name, "线路B");
        assert_eq!(picked_qn(Some(picked)), Some(25_000));

        // 完全等价候选稳定保持先出现的线路；priority 决定平台顺序。
        let stable_groups = vec![
            group(
                "线路Z",
                1,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路Y",
                0,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
        ];
        let picked = pick(
            "bilibili",
            &qualities,
            &stable_groups,
            10_000,
            None,
            0,
            &can_play,
        )
        .unwrap();
        assert_eq!(picked.1.name, "线路Y");

        // 连续断流同档换线：stream_ends=2 试另一条线，3 回到首选；手选线路不轮换。
        let rotate_groups = vec![
            group(
                "线路A",
                0,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路B",
                1,
                vec![candidate(10_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "低档",
                2,
                vec![candidate(400, Codec::H264, StreamFormat::Flv)],
            ),
        ];
        assert_eq!(
            pick("huya", &qualities, &rotate_groups, 0, None, 0, &can_play)
                .unwrap()
                .1
                .name,
            "线路A"
        );
        assert_eq!(
            pick("huya", &qualities, &rotate_groups, 0, None, 1, &can_play)
                .unwrap()
                .1
                .name,
            "线路A"
        );
        assert_eq!(
            pick("huya", &qualities, &rotate_groups, 0, None, 2, &can_play)
                .unwrap()
                .1
                .name,
            "线路B"
        );
        assert_eq!(
            pick("huya", &qualities, &rotate_groups, 0, None, 3, &can_play)
                .unwrap()
                .1
                .name,
            "线路A"
        );
        assert_eq!(
            pick(
                "huya",
                &qualities,
                &rotate_groups,
                0,
                Some("线路A"),
                2,
                &can_play
            )
            .unwrap()
            .1
            .name,
            "线路A"
        );

        // 线路预览：单线路缺少目标时按相同回退规则给出该线路实际能提供的档位。
        let preview = pick(
            "bilibili",
            &qualities,
            &rotate_groups[..2],
            25_000,
            None,
            0,
            &can_play,
        )
        .unwrap();
        assert_eq!(picked_qn(Some(preview)), Some(10_000));
    }

    #[test]
    fn bilibili_same_qn_regular_and_hdr_versions_respect_actual_video_type() {
        // 菜单同编号只能展示一行且以普通为先；候选实际 videoType 才是类型依据。
        let regular_menu = vec![with_codecs(
            quality(10_000, "1080P 原画"),
            &["h264", "h265"],
        )];
        let make_groups = || {
            vec![
                group(
                    "线路1",
                    0,
                    vec![with_attr(
                        candidate(10_000, Codec::H264, StreamFormat::Flv),
                        "videoType",
                        "regular",
                    )],
                ),
                group(
                    "线路2",
                    1,
                    vec![with_attr(
                        candidate(10_000, Codec::H265, StreamFormat::Flv),
                        "videoType",
                        "hdr",
                    )],
                ),
            ]
        };
        let both = support(Some(true), Some(true), None);

        let regular = pick(
            "bilibili",
            &regular_menu,
            &make_groups(),
            10_000,
            Some("线路2"),
            0,
            &both,
        )
        .expect("手选普通应命中普通候选");
        assert_eq!(regular.0.codec, Some(Codec::H264));
        assert_eq!(regular.1.name, "线路1", "手选路线不能把普通目标带进 HDR");

        // 普通档即使只有 HDR 候选可用也不能误入；应返回无可用结果等待提示。
        let only_hdr = vec![group(
            "线路2",
            0,
            vec![with_attr(
                candidate(10_000, Codec::H265, StreamFormat::Flv),
                "videoType",
                "hdr",
            )],
        )];
        assert!(pick("bilibili", &regular_menu, &only_hdr, 10_000, None, 0, &both).is_none());
        // 菜单显示普通一行并不会把 HDR 候选伪造成普通候选；最高可用才可识别特殊版。
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &regular_menu,
                &only_hdr,
                40_000,
                None,
                0,
                &both
            )),
            Some(10_000)
        );
        assert_eq!(
            pick("bilibili", &regular_menu, &only_hdr, 40_000, None, 0, &both)
                .unwrap()
                .0
                .codec,
            Some(Codec::H265)
        );
        assert!(pick(
            "bilibili",
            &regular_menu,
            &only_hdr,
            40_000,
            None,
            0,
            &support(Some(true), Some(false), None)
        )
        .is_none());

        // 明确选 HDR 时优先原选项，同编号普通 H.264 只在 HDR 不可用时作为允许的回退。
        let hdr_menu = vec![with_codecs(quality(10_000, "1080P HDR"), &["h264", "h265"])];
        let picked = pick(
            "bilibili",
            &hdr_menu,
            &make_groups(),
            10_000,
            Some("线路1"),
            0,
            &both,
        )
        .expect("HDR 目标应优先 HDR 候选");
        assert_eq!(picked.0.codec, Some(Codec::H265));
        assert_eq!(picked.1.name, "线路2");
        let regular_only = vec![group(
            "线路1",
            0,
            vec![with_attr(
                candidate(10_000, Codec::H264, StreamFormat::Flv),
                "videoType",
                "regular",
            )],
        )];
        let fallback = pick("bilibili", &hdr_menu, &regular_only, 10_000, None, 0, &both)
            .expect("HDR 缺失时允许同清晰度普通版回退");
        assert_eq!(fallback.0.codec, Some(Codec::H264));
    }

    #[test]
    fn sentinel_numbers_and_candidate_types_are_not_used_as_platform_ranks() {
        // 候选属性误带 0 或 40000 时不能当成视频档位或最高档哨兵。
        let qualities = vec![quality(10_000, "原画")];
        let mut zero = candidate(10_000, Codec::H264, StreamFormat::Flv);
        zero.attrs.insert("qn".into(), "0".into());
        let mut sentinel = candidate(10_000, Codec::H264, StreamFormat::Flv);
        sentinel.attrs.insert("qn".into(), "40000".into());
        let groups = vec![group("线路1", 0, vec![zero.clone(), sentinel.clone()])];
        assert!(pick(
            "bilibili",
            &qualities,
            &groups,
            10_000,
            None,
            0,
            &ViewCodecSupport::default()
        )
        .is_none());
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &qualities,
                &groups,
                40_000,
                None,
                0,
                &ViewCodecSupport::default()
            )),
            None
        );

        // 加入真实普通候选后，误带的 0/40000 也不能以无档身份压过真实档。
        let mixed = vec![group(
            "线路1",
            0,
            vec![
                zero,
                sentinel,
                candidate(10_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        assert_eq!(
            picked_qn(pick(
                "bilibili",
                &qualities,
                &mixed,
                40_000,
                None,
                0,
                &ViewCodecSupport::default()
            )),
            Some(10_000)
        );
    }

    #[test]
    fn disappeared_dynamic_tier_keeps_safe_ordinary_candidate_with_unknown_relation() {
        let can_play = support(Some(true), Some(true), None);

        // 四个已知平台：旧动态档不在本场清单，与当前可播普通档没有可比较依据。
        let bili_qualities = vec![quality(10_000, "1080P 原画"), quality(400, "蓝光")];
        let bili_groups = vec![group(
            "线路B",
            0,
            vec![
                candidate(400, Codec::H264, StreamFormat::Flv),
                candidate(10_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let target = 123_456;
        let picked = pick(
            "bilibili",
            &bili_qualities,
            &bili_groups,
            target,
            None,
            0,
            &can_play,
        )
        .expect("B 站应保留平台先返回的安全普通档");
        assert_eq!(picked_qn(Some(picked)), Some(400));
        assert_eq!(
            relation("bilibili", &bili_qualities, target, 400),
            "unknown"
        );

        let douyu_qualities = vec![
            quality(10_000, "原画"),
            quality(401, "蓝光8M"),
            quality(400, "蓝光4M"),
        ];
        let douyu_groups = vec![group(
            "线路D",
            0,
            vec![
                candidate(401, Codec::H264, StreamFormat::Flv),
                candidate(400, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let picked = pick(
            "douyu",
            &douyu_qualities,
            &douyu_groups,
            99_999,
            None,
            0,
            &can_play,
        )
        .expect("斗鱼应保留平台先返回的安全普通档");
        assert_eq!(picked_qn(Some(picked)), Some(401));
        assert_eq!(relation("douyu", &douyu_qualities, 99_999, 401), "unknown");

        let huya_qualities = vec![quality(104_000, "蓝光4M"), quality(120_000, "蓝光20M")];
        let huya_groups = vec![group(
            "线路H",
            0,
            vec![
                candidate(104_000, Codec::H264, StreamFormat::Flv),
                candidate(120_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let picked = pick(
            "huya",
            &huya_qualities,
            &huya_groups,
            100_000,
            None,
            0,
            &can_play,
        )
        .expect("虎牙应保留平台先返回的安全普通档");
        assert_eq!(picked_qn(Some(picked)), Some(104_000));
        assert_eq!(
            relation("huya", &huya_qualities, 100_000, 104_000),
            "unknown"
        );

        let douyin_qualities = vec![quality(10_000, "原画"), quality(400, "蓝光")];
        let douyin_groups = vec![group(
            "线路Y",
            0,
            vec![
                candidate(400, Codec::H264, StreamFormat::Flv),
                candidate(10_000, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let picked = pick(
            "douyin",
            &douyin_qualities,
            &douyin_groups,
            250_000,
            None,
            0,
            &can_play,
        )
        .expect("抖音消失的动态键应保留平台先返回的安全普通档");
        assert_eq!(picked_qn(Some(picked)), Some(400));
        assert_eq!(
            relation("douyin", &douyin_qualities, 250_000, 400),
            "unknown"
        );
    }

    #[test]
    fn safe_ordinary_fallback_rejects_special_unknown_type_and_unknown_platform() {
        let can_play = support(Some(true), Some(true), None);

        // 明确特殊目标（HDR）不进入普通档兜底。
        let hdr_target_qualities = vec![quality(250_000, "旧HDR"), quality(400, "蓝光")];
        let hdr_target_groups = vec![group(
            "线路1",
            0,
            vec![candidate(400, Codec::H264, StreamFormat::Flv)],
        )];
        assert!(pick(
            "douyin",
            &hdr_target_qualities,
            &hdr_target_groups,
            250_000,
            None,
            0,
            &can_play
        )
        .is_none());

        // 普通目标只剩 HDR 或未知类型候选时，不借动态档兜底误入。
        let bili_qualities = vec![quality(400, "蓝光")];
        let hdr_only = vec![group(
            "线路2",
            0,
            vec![with_attr(
                candidate(400, Codec::H265, StreamFormat::Flv),
                "videoType",
                "hdr",
            )],
        )];
        assert!(pick(
            "bilibili",
            &bili_qualities,
            &hdr_only,
            123_456,
            None,
            0,
            &can_play
        )
        .is_none());
        let hdr_and_regular = vec![group(
            "线路2",
            0,
            vec![
                with_attr(
                    candidate(10_000, Codec::H265, StreamFormat::Flv),
                    "videoType",
                    "hdr",
                ),
                candidate(400, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let picked = pick(
            "bilibili",
            &bili_qualities,
            &hdr_and_regular,
            123_456,
            None,
            0,
            &can_play,
        )
        .expect("应跳过 HDR 选择可确认的普通档");
        assert_eq!(picked_qn(Some(picked)), Some(400));

        let unknown_qualities = vec![quality(300_000, "新档")];
        let unknown_groups = vec![group(
            "线路3",
            0,
            vec![candidate(300_000, Codec::H264, StreamFormat::Flv)],
        )];
        assert!(pick(
            "douyin",
            &unknown_qualities,
            &unknown_groups,
            250_000,
            None,
            0,
            &can_play
        )
        .is_none());
        let mixed_qualities = vec![quality(300_000, "新档"), quality(400, "蓝光")];
        let mixed_groups = vec![group(
            "线路3",
            0,
            vec![
                candidate(300_000, Codec::H264, StreamFormat::Flv),
                candidate(400, Codec::H264, StreamFormat::Flv),
            ],
        )];
        let picked = pick(
            "douyin",
            &mixed_qualities,
            &mixed_groups,
            250_000,
            None,
            0,
            &can_play,
        )
        .expect("未知类型跳过，保留能确认的普通档");
        assert_eq!(picked_qn(Some(picked)), Some(400));

        // 未知平台 custom 不享受四平台兜底。
        assert!(pick(
            "custom",
            &bili_qualities,
            &hdr_target_groups,
            123_456,
            None,
            0,
            &can_play
        )
        .is_none());
    }

    #[test]
    fn exact_target_qn_beats_equal_ranked_versions_even_on_preferred_line() {
        let qualities = vec![
            with_rank(quality(15_000, "2K"), 14_000),
            with_rank(quality(114_000, "蓝光14M"), 14_000),
        ];
        assert_eq!(
            crate::platform::compare_quality("huya", &qualities, 114_000, 15_000),
            Some(Ordering::Equal),
            "两个不同版本同码率时比较器返回同档"
        );
        let groups = vec![
            group(
                "线路A",
                0,
                vec![candidate(114_000, Codec::H264, StreamFormat::Flv)],
            ),
            group(
                "线路B",
                1,
                vec![candidate(15_000, Codec::H265, StreamFormat::Flv)],
            ),
        ];
        let can_play = support(Some(true), Some(true), None);
        let picked = pick("huya", &qualities, &groups, 15_000, None, 0, &can_play)
            .expect("确切 qn 应优先于比较器返回同档的其他版本");
        assert_eq!(picked_qn(Some(picked.clone())), Some(15_000));
        assert_eq!(picked.0.codec, Some(Codec::H265));

        let preferred = pick(
            "huya",
            &qualities,
            &groups,
            15_000,
            Some("线路A"),
            0,
            &can_play,
        )
        .expect("偏好同档其它版本也不能压过确切 qn");
        assert_eq!(picked_qn(Some(preferred.clone())), Some(15_000));
        assert_eq!(preferred.1.name, "线路B");
    }
}
