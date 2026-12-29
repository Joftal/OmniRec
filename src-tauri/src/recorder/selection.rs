//! 四平台录制画质与线路选择（docs/275 §3、§4）。
//!
//! 选择顺序：先按平台可确认的画质顺序确定本轮可用档位（同档、较低档，最后才临时
//! 使用最低的更高档），再在同档内先排除本轮未录稳的失败组合、应用手选线路，随后
//! 按上一段兼容组合、编码/格式偏好、平台顺序、可比较码率与稳定标识排序。

use std::cmp::Ordering;

use super::*;

/// 同一实际档位连续未录稳达到该次数后，没有同档替代才转向下一档。
const UNSTABLE_STREAK_TO_LOWER: u32 = huya_retry::SELECTION_UNSTABLE_DEMOTE_STREAK;

/// 只有 0（跟随平台）和 40000（最高可用）是最高档哨兵；虎牙自定义 qn 可以大于 100000。
fn is_highest_target(target: u32) -> bool {
    target == 0 || target == crate::settings::RECORD_QN_HIGHEST
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoTypeKind {
    Regular,
    Hdr,
    Dolby,
    Unknown,
}

fn parse_video_type(value: &str) -> VideoTypeKind {
    match value.trim().to_ascii_lowercase().as_str() {
        "regular" | "sdr" => VideoTypeKind::Regular,
        "hdr" => VideoTypeKind::Hdr,
        "dolby" => VideoTypeKind::Dolby,
        _ => VideoTypeKind::Unknown,
    }
}

fn candidate_video_type(candidate: &StreamCandidate) -> Option<String> {
    candidate
        .attrs
        .get("videoType")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
}

fn text_video_type(text: &str) -> Option<VideoTypeKind> {
    let lower = text.to_ascii_lowercase();
    if text.contains("杜比") || lower.contains("dolby") {
        Some(VideoTypeKind::Dolby)
    } else if text.contains("高动态") || lower.contains("hdr") {
        Some(VideoTypeKind::Hdr)
    } else {
        None
    }
}

/// 目标画质是否声明为特殊版本（HDR/杜比）。同编号同时存在普通/HDR 时，
/// 菜单条目通常只代表可回选的普通版本，不能被候选的实际 HDR 流改写。
fn target_video_type(
    platform: &str,
    qualities: &[omnirec_ipc::QualityInfo],
    target: u32,
) -> VideoTypeKind {
    if platform.eq_ignore_ascii_case("bilibili") && target == 30_000 {
        return VideoTypeKind::Dolby;
    }
    let Some(entry) = qualities.iter().find(|quality| quality.qn == target) else {
        return VideoTypeKind::Unknown;
    };
    if let Some(kind) = text_video_type(&entry.label) {
        return kind;
    }
    if let Some(kind) = entry.hint.as_deref().and_then(text_video_type) {
        return kind;
    }
    VideoTypeKind::Regular
}

/// 候选实际视频类型必须符合目标：手选普通/未知档不能升到同编号 HDR/杜比；
/// 自动与最高可用保留平台策略，可选取明确支持的特殊版本。
fn target_allows_video_type(
    platform: &str,
    qualities: &[omnirec_ipc::QualityInfo],
    target: u32,
    candidate_type: Option<&str>,
) -> bool {
    if is_highest_target(target) {
        return true;
    }
    let Some(candidate_type) = candidate_type else {
        return true;
    };
    match parse_video_type(candidate_type) {
        VideoTypeKind::Regular | VideoTypeKind::Unknown => true,
        VideoTypeKind::Hdr => target_video_type(platform, qualities, target) == VideoTypeKind::Hdr,
        VideoTypeKind::Dolby => {
            target_video_type(platform, qualities, target) == VideoTypeKind::Dolby
        }
    }
}

/// 已取得录制计划的无地址快照。只保留首次提前重试复核必需的选择元数据，
/// 不保存真实媒体地址、请求头或凭据。
#[derive(Clone, Debug)]
pub(crate) struct PlanSnapshot {
    pub(crate) groups: Vec<SnapshotGroup>,
}

#[derive(Clone, Debug)]
pub(crate) struct SnapshotGroup {
    pub(crate) name: String,
    pub(crate) priority: u32,
    pub(crate) candidates: Vec<SnapshotCandidate>,
}

#[derive(Clone, Debug)]
pub(crate) struct SnapshotCandidate {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) weight: f64,
    pub(crate) format: StreamFormat,
    pub(crate) codec: Option<Codec>,
    pub(crate) qn: u32,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) video_type: Option<String>,
    pub(crate) line_id: String,
    pub(crate) target: Option<crate::proxy::Target>,
}

/// 从已取得的录制计划生成仅内存快照；只收录当前可用的候选元数据。
pub(crate) fn snapshot_plan(platform: &str, groups: &[StreamGroup]) -> PlanSnapshot {
    let mut out = Vec::new();
    for group in groups {
        let mut candidates = Vec::new();
        for candidate in &group.candidates {
            if !candidate_usable(candidate) {
                continue;
            }
            let target = candidate
                .url
                .as_deref()
                .and_then(|url| url::Url::parse(url).ok())
                .and_then(|url| crate::proxy::Target::from_url(&url));
            candidates.push(SnapshotCandidate {
                id: candidate.id.clone(),
                name: candidate.name.clone(),
                weight: candidate.weight,
                format: candidate.format,
                codec: candidate.codec,
                qn: super::candidate_qn(candidate),
                bitrate_kbps: candidate.bitrate_kbps,
                video_type: candidate_video_type(candidate),
                line_id: crate::platform::line_id(platform, group, candidate),
                target,
            });
        }
        if !candidates.is_empty() {
            out.push(SnapshotGroup {
                name: group.name.clone(),
                priority: group.priority,
                candidates,
            });
        }
    }
    PlanSnapshot { groups: out }
}

struct CandidateView {
    id: String,
    name: String,
    weight: f64,
    format: StreamFormat,
    codec: Option<Codec>,
    qn: u32,
    line_id: String,
    group_priority: u32,
    preferred: bool,
    attempts: usize,
    demoted: bool,
    compatible: bool,
    group_index: usize,
    candidate_index: usize,
    bitrate: u32,
}

enum PreferredMatch {
    None,
    Exact(String),
    UniqueGroup(usize),
}

impl PreferredMatch {
    fn matches(&self, line_id: &str, group_index: usize) -> bool {
        match self {
            Self::None => false,
            Self::Exact(id) => line_id == id,
            Self::UniqueGroup(index) => group_index == *index,
        }
    }
}

fn resolve_preferred(preferred: Option<&str>, groups: &[(String, Vec<String>)]) -> PreferredMatch {
    let Some(preferred) = preferred.filter(|preferred| !preferred.trim().is_empty()) else {
        return PreferredMatch::None;
    };
    let exact = groups
        .iter()
        .any(|(_, ids)| ids.iter().any(|id| id == preferred));
    if exact {
        return PreferredMatch::Exact(preferred.to_string());
    }
    // 旧版房间记录只保存显示名：只有唯一同名线路时才沿用，重名按自动选择。
    let mut matching = groups
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| name == preferred);
    match (matching.next(), matching.next()) {
        (Some((index, _)), None) => PreferredMatch::UniqueGroup(index),
        _ => PreferredMatch::None,
    }
}

pub(super) fn candidate_usable(candidate: &StreamCandidate) -> bool {
    candidate
        .url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
        && !matches!(candidate.codec, Some(Codec::Av1 | Codec::Aac))
        && !matches!(
            candidate.format,
            StreamFormat::Dash | StreamFormat::AudioOnly
        )
}

fn better_cmp(a: &CandidateView, b: &CandidateView, prefs: StreamPrefs) -> Ordering {
    let codec_a = codec_rank(a.codec, prefs.codec);
    let codec_b = codec_rank(b.codec, prefs.codec);
    let format_a = format_rank(a.format, prefs.format);
    let format_b = format_rank(b.format, prefs.format);
    // 返回 Less 表示 a 更优先。
    a.attempts
        .cmp(&b.attempts)
        .then_with(|| b.preferred.cmp(&a.preferred))
        .then_with(|| b.compatible.cmp(&a.compatible))
        .then_with(|| codec_b.cmp(&codec_a))
        .then_with(|| format_b.cmp(&format_a))
        .then_with(|| a.group_priority.cmp(&b.group_priority))
        .then_with(|| b.bitrate.cmp(&a.bitrate))
        .then_with(|| b.weight.partial_cmp(&a.weight).unwrap_or(Ordering::Equal))
        .then_with(|| a.line_id.cmp(&b.line_id))
        .then_with(|| a.id.cmp(&b.id))
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.group_index.cmp(&b.group_index))
        .then_with(|| a.candidate_index.cmp(&b.candidate_index))
}

fn best_in_quality(
    views: &[CandidateView],
    qn: u32,
    include_demoted: bool,
    prefs: StreamPrefs,
) -> Option<usize> {
    let mut pool: Vec<usize> = views
        .iter()
        .enumerate()
        .filter(|(_, view)| view.qn == qn && (include_demoted || !view.demoted))
        .map(|(index, _)| index)
        .collect();
    pool.sort_by(|&left, &right| better_cmp(&views[left], &views[right], prefs));
    pool.first().copied()
}

fn quality_known(platform: &str, qualities: &[omnirec_ipc::QualityInfo], qn: u32) -> bool {
    if qn == 0 {
        return false;
    }
    qualities.iter().any(|quality| quality.qn == qn)
        || qualities.iter().any(|quality| {
            quality.qn != qn
                && crate::platform::compare_quality(platform, qualities, qn, quality.qn).is_some()
        })
}

fn sort_best_first(
    platform: &str,
    qualities: &[omnirec_ipc::QualityInfo],
    qns: &mut [u32],
    prefer_known: bool,
) {
    qns.sort_by(|left, right| {
        let left = *left;
        let right = *right;
        if prefer_known {
            let left_known = quality_known(platform, qualities, left);
            let right_known = quality_known(platform, qualities, right);
            if left_known != right_known {
                return if left_known {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
        }
        match crate::platform::compare_quality(platform, qualities, left, right) {
            Some(Ordering::Greater) => Ordering::Less,
            Some(Ordering::Less) => Ordering::Greater,
            Some(Ordering::Equal) => left.cmp(&right),
            None => {
                let left_pos = qualities.iter().position(|quality| quality.qn == left);
                let right_pos = qualities.iter().position(|quality| quality.qn == right);
                match (left_pos, right_pos) {
                    (Some(a), Some(b)) => a.cmp(&b).then_with(|| left.cmp(&right)),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                }
            }
        }
    });
}

fn ordered_quality_tiers(
    platform: &str,
    qualities: &[omnirec_ipc::QualityInfo],
    views: &[CandidateView],
    target: u32,
) -> Vec<u32> {
    let highest = is_highest_target(target);
    let mut all = Vec::new();
    for view in views {
        if !all.contains(&view.qn) {
            all.push(view.qn);
        }
    }
    if highest {
        sort_best_first(platform, qualities, &mut all, true);
        return all;
    }
    let mut same = Vec::new();
    let mut lower = Vec::new();
    let mut higher = Vec::new();
    for qn in all {
        if qn == target {
            same.push(qn);
            continue;
        }
        match crate::platform::compare_quality(platform, qualities, target, qn) {
            Some(Ordering::Equal) => same.push(qn),
            Some(Ordering::Greater) => lower.push(qn),
            Some(Ordering::Less) => higher.push(qn),
            // 未知档位不凭编号推断升降；明确选中的未知档只按原始标识精确匹配。
            None => {}
        }
    }
    if same.len() > 1 {
        sort_best_first(platform, qualities, &mut same, false);
        if let Some(index) = same.iter().position(|qn| *qn == target) {
            let exact = same.remove(index);
            same.insert(0, exact);
        }
    }
    if !same.is_empty() || !lower.is_empty() {
        sort_best_first(platform, qualities, &mut lower, false);
        same.extend(lower);
        return same;
    }
    // 只有更高档可选：从最接近目标的更高档开始，而不是直接取最高。
    sort_best_first(platform, qualities, &mut higher, false);
    higher.reverse();
    higher
}

pub(super) fn demoted(
    platform: &str,
    group: &StreamGroup,
    candidate: &StreamCandidate,
    context: Option<(&LineSelection, u64)>,
) -> bool {
    let Some((selection, egress)) = context else {
        return false;
    };
    let id = crate::platform::line_id(platform, group, candidate);
    selection.lines.selection_combo_demoted(
        egress,
        candidate_qn(candidate),
        candidate.codec,
        candidate.format,
        &id,
        selection.now_ms,
    )
}

fn choose_view_index(
    platform: &str,
    views: &[CandidateView],
    qualities: &[omnirec_ipc::QualityInfo],
    prefs: StreamPrefs,
    context: Option<(&LineSelection, u64)>,
) -> Option<usize> {
    if views.is_empty() {
        return None;
    }
    let tiers = ordered_quality_tiers(platform, qualities, views, prefs.qn);
    let mut fallback = None;
    for qn in tiers {
        if !views.iter().any(|view| view.qn == qn) {
            continue;
        }
        let has_normal = views.iter().any(|view| view.qn == qn && !view.demoted);
        if has_normal {
            return best_in_quality(views, qn, false, prefs);
        }
        let streak = context.map_or(0, |(selection, egress)| {
            selection
                .lines
                .selection_quality_streak(egress, qn, selection.now_ms)
        });
        if streak >= UNSTABLE_STREAK_TO_LOWER {
            if let Some(pick) = best_in_quality(views, qn, true, prefs) {
                fallback = Some(pick);
            }
            continue;
        }
        // 首次未录稳仍先重试原档；唯一组合复用不造成死胡同。
        return best_in_quality(views, qn, true, prefs);
    }
    fallback
}

/// 开录、续录、等待试连与主动恢复共用的画质/线路选择器。
pub(super) fn choose<'a>(
    platform: &str,
    groups: &'a [StreamGroup],
    qualities: &[omnirec_ipc::QualityInfo],
    preferred: Option<&str>,
    prefs: StreamPrefs,
    context: Option<(&LineSelection, u64)>,
) -> Option<(&'a StreamCandidate, &'a StreamGroup)> {
    choose_for_run(platform, groups, qualities, preferred, prefs, context, &[])
}

pub(super) fn choose_for_run<'a>(
    platform: &str,
    groups: &'a [StreamGroup],
    qualities: &[omnirec_ipc::QualityInfo],
    preferred: Option<&str>,
    prefs: StreamPrefs,
    context: Option<(&LineSelection, u64)>,
    tried: &[(u32, String)],
) -> Option<(&'a StreamCandidate, &'a StreamGroup)> {
    let highest = is_highest_target(prefs.qn);
    let lookup: Vec<(String, Vec<String>)> = groups
        .iter()
        .map(|group| {
            let ids = group
                .candidates
                .iter()
                .map(|candidate| crate::platform::line_id(platform, group, candidate))
                .collect();
            (group.name.clone(), ids)
        })
        .collect();
    let preferred_match = resolve_preferred(preferred, &lookup);
    let mut views = Vec::new();
    let mut locations = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        for (candidate_index, candidate) in group.candidates.iter().enumerate() {
            if !candidate_usable(candidate) {
                continue;
            }
            let qn = candidate_qn(candidate);
            if !highest && !crate::platform::allowed_quality(platform, qualities, prefs.qn, qn) {
                continue;
            }
            if !target_allows_video_type(
                platform,
                qualities,
                prefs.qn,
                candidate_video_type(candidate).as_deref(),
            ) {
                continue;
            }
            let line_id = lookup[group_index].1[candidate_index].clone();
            let demoted = demoted(platform, group, candidate, context);
            let compatible =
                context.is_some_and(|(selection, _)| selection.profile.matches(candidate));
            let preferred = preferred_match.matches(&line_id, group_index);
            views.push(CandidateView {
                id: candidate.id.clone(),
                name: candidate.name.clone(),
                weight: candidate.weight,
                format: candidate.format,
                codec: candidate.codec,
                qn,
                line_id,
                group_priority: group.priority,
                preferred,
                attempts: tried
                    .iter()
                    .filter(|(quality, id)| {
                        *quality == qn && id == &lookup[group_index].1[candidate_index]
                    })
                    .count(),
                demoted,
                compatible,
                group_index,
                candidate_index,
                bitrate: candidate.bitrate_kbps.unwrap_or(0),
            });
            locations.push((group_index, candidate_index));
        }
    }
    let index = choose_view_index(platform, &views, qualities, prefs, context)?;
    let (group_index, candidate_index) = locations[index];
    Some((
        &groups[group_index].candidates[candidate_index],
        &groups[group_index],
    ))
}

/// 在内存计划快照上按与正式取流同一套规则选线，用于首次提前重试资格复核。
#[allow(clippy::too_many_arguments)]
pub(super) fn choose_snapshot<'a>(
    platform: &str,
    plan: &'a PlanSnapshot,
    qualities: &[omnirec_ipc::QualityInfo],
    preferred: Option<&str>,
    prefs: StreamPrefs,
    context: Option<(&LineSelection, u64)>,
    tried: &[(u32, String)],
) -> Option<(&'a SnapshotCandidate, &'a SnapshotGroup)> {
    let highest = is_highest_target(prefs.qn);
    let lookup: Vec<(String, Vec<String>)> = plan
        .groups
        .iter()
        .map(|group| {
            (
                group.name.clone(),
                group
                    .candidates
                    .iter()
                    .map(|candidate| candidate.line_id.clone())
                    .collect(),
            )
        })
        .collect();
    let preferred_match = resolve_preferred(preferred, &lookup);
    let mut views = Vec::new();
    let mut locations = Vec::new();
    for (group_index, group) in plan.groups.iter().enumerate() {
        for (candidate_index, candidate) in group.candidates.iter().enumerate() {
            let qn = candidate.qn;
            if !highest && !crate::platform::allowed_quality(platform, qualities, prefs.qn, qn) {
                continue;
            }
            if !target_allows_video_type(
                platform,
                qualities,
                prefs.qn,
                candidate.video_type.as_deref(),
            ) {
                continue;
            }
            let demoted = context.is_some_and(|(selection, egress)| {
                selection.lines.selection_combo_demoted(
                    egress,
                    qn,
                    candidate.codec,
                    candidate.format,
                    &candidate.line_id,
                    selection.now_ms,
                )
            });
            let compatible = context.is_some_and(|(selection, _)| {
                selection
                    .profile
                    .matches_parts(qn, candidate.codec, candidate.format)
            });
            let preferred = preferred_match.matches(&candidate.line_id, group_index);
            views.push(CandidateView {
                id: candidate.id.clone(),
                name: candidate.name.clone(),
                weight: candidate.weight,
                format: candidate.format,
                codec: candidate.codec,
                qn,
                line_id: candidate.line_id.clone(),
                group_priority: group.priority,
                preferred,
                attempts: tried
                    .iter()
                    .filter(|(quality, id)| *quality == qn && id == &candidate.line_id)
                    .count(),
                demoted,
                compatible,
                group_index,
                candidate_index,
                bitrate: candidate.bitrate_kbps.unwrap_or(0),
            });
            locations.push((group_index, candidate_index));
        }
    }
    let index = choose_view_index(platform, &views, qualities, prefs, context)?;
    let (group_index, candidate_index) = locations[index];
    Some((
        &plan.groups[group_index].candidates[candidate_index],
        &plan.groups[group_index],
    ))
}

/// 指定目标缺失/不可用时，按优先顺序返回可补取的较低档位（高到低）。
pub(super) fn lower_targets(
    platform: &str,
    qualities: &[omnirec_ipc::QualityInfo],
    target: u32,
) -> Vec<u32> {
    let highest = is_highest_target(target);
    let mut targets = Vec::new();
    for quality in qualities {
        if quality.qn == 0
            || quality.qn == crate::settings::RECORD_QN_HIGHEST
            || quality.qn == target
            || !quality.available
        {
            continue;
        }
        if !highest {
            if crate::platform::compare_quality(platform, qualities, target, quality.qn)
                != Some(Ordering::Greater)
            {
                continue;
            }
            if !crate::platform::allowed_quality(platform, qualities, target, quality.qn) {
                continue;
            }
        }
        if !targets.contains(&quality.qn) {
            targets.push(quality.qn);
        }
    }
    sort_best_first(platform, qualities, &mut targets, false);
    targets
}

/// 当前只返回未录稳的原档时，是否已连续两次应当补取较低档地址。
pub(super) fn should_try_lower(target: u32, context: Option<(&LineSelection, u64)>) -> bool {
    let Some((selection, egress)) = context else {
        return false;
    };
    let qn = if is_highest_target(target) {
        // 「最高可用」没有真实目标编号，按上一段实际确认的档位判断。
        let actual = selection.profile.qn;
        if actual == 0 || is_highest_target(actual) {
            return false;
        }
        actual
    } else {
        target
    };
    selection
        .lines
        .selection_quality_streak(egress, qn, selection.now_ms)
        >= UNSTABLE_STREAK_TO_LOWER
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};

    const EGRESS: u64 = 77;

    fn quality(qn: u32, label: &str) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            qn,
            label: label.to_string(),
            hint: None,
            available: true,
            codec: Some("h264".into()),
            ..Default::default()
        }
    }

    fn ranked_quality(
        qn: u32,
        label: &str,
        hint: &str,
        rank_kbps: u32,
    ) -> omnirec_ipc::QualityInfo {
        omnirec_ipc::QualityInfo {
            hint: Some(hint.to_string()),
            rank_kbps: Some(rank_kbps),
            ..quality(qn, label)
        }
    }

    #[test]
    fn bilibili_manual_regular_never_upgrades_to_same_qn_hdr() {
        let qs = vec![quality(10_000, "1080P 原画")];
        let mut regular = candidate(
            "regular-hevc",
            10_000,
            Codec::H265,
            StreamFormat::Flv,
            5_000,
        );
        regular.attrs.insert("videoType".into(), "regular".into());
        let mut hdr = candidate("hdr-hevc", 10_000, Codec::H265, StreamFormat::Flv, 5_000);
        hdr.attrs.insert("videoType".into(), "hdr".into());
        hdr.weight = 2.0;
        let groups = vec![group("A", 0, vec![hdr.clone(), regular.clone()])];
        let manual = StreamPrefs {
            qn: 10_000,
            codec: None,
            format: None,
        };
        assert_eq!(
            choose("bilibili", &groups, &qs, None, manual, None)
                .unwrap()
                .0
                .name,
            regular.name,
            "同编号普通档不能被平台权重更高的 HDR 候选顶替"
        );
        let only_hdr = vec![group("A", 0, vec![hdr.clone()])];
        assert!(
            choose("bilibili", &only_hdr, &qs, None, manual, None).is_none(),
            "手选普通档只剩同编号 HDR 时必须保持未命中，不能升到 HDR"
        );
        let highest = StreamPrefs {
            qn: 40_000,
            codec: None,
            format: None,
        };
        assert_eq!(
            choose("bilibili", &only_hdr, &qs, None, highest, None)
                .unwrap()
                .0
                .name,
            hdr.name,
            "最高可用仍允许明确可用的特殊版本"
        );

        let plan = snapshot_plan("bilibili", &groups);
        assert_eq!(
            choose_snapshot("bilibili", &plan, &qs, None, manual, None, &[])
                .unwrap()
                .0
                .name,
            regular.name
        );
        let plan_only_hdr = snapshot_plan("bilibili", &only_hdr);
        assert!(
            choose_snapshot("bilibili", &plan_only_hdr, &qs, None, manual, None, &[]).is_none(),
            "提前重试快照必须保留视频类型约束"
        );
    }

    #[test]
    fn huya_source_30m_and_20m_selection_uses_shared_ranker() {
        let qs = vec![
            ranked_quality(100_000, "蓝光30M", "源码率", 30_000),
            ranked_quality(120_000, "蓝光20M", "20000 kbps", 20_000),
            ranked_quality(104_000, "蓝光4M", "4000 kbps", 4_000),
            ranked_quality(250, "超清", "2000 kbps", 2_000),
        ];
        let mut source = candidate(
            "source-30m",
            100_000,
            Codec::H264,
            StreamFormat::Flv,
            30_000,
        );
        source.attrs.insert("cdn".into(), "B".into());
        source.weight = 0.5;
        let mut twenty = candidate("blue-20m", 120_000, Codec::H264, StreamFormat::Flv, 20_000);
        twenty.attrs.insert("cdn".into(), "A".into());
        twenty.weight = 50.0;
        let mut low = candidate("blue-4m", 104_000, Codec::H264, StreamFormat::Flv, 4_000);
        low.attrs.insert("cdn".into(), "C".into());
        let groups = vec![
            group("A 20M", 0, vec![twenty.clone()]),
            group("B 源流", 1, vec![source.clone()]),
            group("C 4M", 2, vec![low.clone()]),
        ];
        let any = |prefs: StreamPrefs| {
            choose("huya", &groups, &qs, None, prefs, None)
                .unwrap()
                .0
                .name
                .clone()
        };
        let prefs_for = |qn: u32| StreamPrefs {
            qn,
            codec: Some(Codec::H264),
            format: Some(StreamFormat::Flv),
        };
        // 自动/最高可用按新比较器选源码率 30M，不被低优先级与 20M 的更高权重影响。
        assert_eq!(any(prefs_for(0)), source.name);
        assert_eq!(any(prefs_for(40_000)), source.name);
        // 手选 30M 命中源码率，手选 20M 精确命中 20M，不被并列存在的 30M 越档。
        assert_eq!(any(prefs_for(100_000)), source.name);
        assert_eq!(any(prefs_for(120_000)), twenty.name);
        // 手选 20M 缺档但仍有 30M 与更低 4M 时先选较低档，不越到更高档。
        let no_twenty = vec![
            group("B 源流", 0, vec![source.clone()]),
            group("C 4M", 1, vec![low.clone()]),
        ];
        assert_eq!(
            choose("huya", &no_twenty, &qs, None, prefs_for(120_000), None)
                .unwrap()
                .0
                .name,
            low.name
        );
        // 提前重试快照与正式选择遵循同一顺序。
        let plan = snapshot_plan("huya", &groups);
        assert_eq!(
            choose_snapshot("huya", &plan, &qs, None, prefs_for(40_000), None, &[])
                .unwrap()
                .0
                .qn,
            100_000
        );
        assert_eq!(
            choose_snapshot("huya", &plan, &qs, None, prefs_for(120_000), None, &[])
                .unwrap()
                .0
                .qn,
            120_000
        );
    }

    fn qualities(platform: &str) -> Vec<omnirec_ipc::QualityInfo> {
        match platform {
            "douyu" => vec![
                quality(10_000, "原画"),
                quality(401, "蓝光8M"),
                quality(400, "蓝光4M"),
                quality(250, "超清3M"),
                quality(150, "高清2M"),
                quality(80, "标清1M"),
            ],
            "douyin" => vec![
                quality(10_000, "原画"),
                quality(400, "蓝光"),
                quality(250, "超清"),
                quality(150, "高清"),
                quality(80, "标清"),
                quality(79, "极速"),
            ],
            "huya" => vec![
                quality(10_000, "原画"),
                quality(400, "蓝光"),
                quality(250, "超清"),
                quality(150, "高清"),
                quality(80, "标清"),
            ],
            _ => vec![
                quality(10_000, "原画"),
                quality(400, "蓝光"),
                quality(250, "超清"),
                quality(150, "高清"),
                quality(80, "标清"),
            ],
        }
    }

    fn candidate(
        name: &str,
        qn: u32,
        codec: Codec,
        format: StreamFormat,
        bitrate: u32,
    ) -> StreamCandidate {
        StreamCandidate {
            id: format!("{name}-{qn}-{codec:?}-{format:?}"),
            name: name.to_string(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(bitrate),
            url: Some(format!("http://127.0.0.1:9/{name}")),
            headers: Default::default(),
            attrs: [("qn".to_string(), qn.to_string())].into_iter().collect(),
        }
    }

    fn candidate_with_cdn(name: &str, qn: u32, cdn: &str, format: StreamFormat) -> StreamCandidate {
        let mut stream = candidate(name, qn, Codec::H264, format, 1_000);
        stream.attrs.insert("cdn".into(), cdn.to_string());
        stream
    }

    fn group(name: &str, priority: u32, candidates: Vec<StreamCandidate>) -> StreamGroup {
        StreamGroup {
            name: name.to_string(),
            priority,
            candidates,
        }
    }

    fn prefs(qn: u32) -> StreamPrefs {
        StreamPrefs {
            qn,
            codec: Some(Codec::H264),
            format: Some(StreamFormat::Flv),
        }
    }

    fn selection(
        retry: &huya_retry::SessionRetry,
        profile_qn: u32,
        codec: Option<Codec>,
        format: StreamFormat,
    ) -> LineSelection {
        LineSelection {
            lines: retry.lines().clone(),
            profile: StreamProfile {
                qn: profile_qn,
                codec,
                format,
            },
            now_ms: 10_000,
        }
    }

    fn line_name(platform: &str, name: &str) -> String {
        if matches!(platform, "douyu" | "huya") {
            format!("cdn:{name}")
        } else {
            name.to_string()
        }
    }

    #[test]
    fn failed_address_yields_to_another_line_in_the_same_tier_only() {
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let groups = vec![
                group(
                    "A",
                    0,
                    vec![candidate_with_cdn("second-a", 250, "A", StreamFormat::Flv)],
                ),
                group(
                    "B",
                    1,
                    vec![candidate_with_cdn("b", 250, "B", StreamFormat::Flv)],
                ),
                group(
                    "C",
                    2,
                    vec![candidate_with_cdn("low", 150, "C", StreamFormat::Flv)],
                ),
            ];
            let line = crate::platform::line_id(platform, &groups[0], &groups[0].candidates[0]);
            for (qn, expected) in [(250, "B"), (150, "A")] {
                let (_, g) = choose_for_run(
                    platform,
                    &groups,
                    &qualities(platform),
                    Some(&line),
                    prefs(250),
                    None,
                    &[(qn, line.clone())],
                )
                .unwrap();
                assert_eq!(g.name, expected);
            }
        }
    }

    #[test]
    fn soop_missing_record_tier_uses_lower_first_or_nearest_higher() {
        let list = [quality(720, "720p"), quality(360, "360p")];
        let groups = [group(
            "SOOP",
            0,
            vec![
                candidate("720", 720, Codec::H264, StreamFormat::Hls, 7500),
                candidate("360", 360, Codec::H264, StreamFormat::Hls, 650),
            ],
        )];
        for (target, actual) in [(1080, "720"), (540, "360"), (180, "360"), (360, "360")] {
            let picked = choose("soop", &groups, &list, None, prefs(target), None).unwrap();
            assert_eq!(picked.0.name, actual);
        }
    }

    #[test]
    fn q01_quality_beats_manual_line_and_follows_platform_order() {
        let platform = "douyin";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "A",
                0,
                vec![
                    candidate("a-high", 150, Codec::H264, StreamFormat::Flv, 1_000),
                    candidate("a-super", 250, Codec::H264, StreamFormat::Flv, 2_000),
                ],
            ),
            group(
                "B",
                1,
                vec![
                    candidate("b-origin", 10_000, Codec::H264, StreamFormat::Flv, 5_000),
                    candidate("b-bluray", 400, Codec::H264, StreamFormat::Flv, 3_000),
                ],
            ),
            group(
                "C",
                2,
                vec![candidate(
                    "c-high",
                    150,
                    Codec::H264,
                    StreamFormat::Flv,
                    1_000,
                )],
            ),
        ];
        let pick = |target, preferred| {
            choose(platform, &groups, &qs, preferred, prefs(target), None)
                .unwrap()
                .0
                .name
                .clone()
        };
        // 最高可用先比较所有线路的档位，不被手选 A 压到低档。
        assert_eq!(pick(0, Some("A")), "b-origin");
        assert_eq!(pick(40_000, Some("A")), "b-origin");
        // A 有原画目标但只到高清时，去 B 的原画，不留在 A 降档。
        assert_eq!(pick(10_000, Some("A")), "b-origin");
        // A 有目标蓝光时保持 A。
        assert_eq!(pick(400, Some("A")), "b-bluray");
        // B 有更高画质也不越过超清目标。
        assert_eq!(pick(250, Some("B")), "a-super");
        // 手选线路消失时从其他线路按正确档位选择。
        assert_eq!(pick(150, Some("已消失的D")), "a-high");
        // 目标超清且较高档 B 存在、较低档 C 存在时先选较低档。
        let no_super: Vec<StreamGroup> = groups
            .iter()
            .map(|group| {
                let mut group = group.clone();
                group
                    .candidates
                    .retain(|c| candidate_qn(c) != 250 && c.name != "a-high");
                group
            })
            .collect();
        assert_eq!(
            choose(platform, &no_super, &qs, Some("B"), prefs(250), None)
                .unwrap()
                .0
                .name,
            "c-high"
        );
        // 只剩较高档时取最低的更高档（蓝光），不是原画。
        let only_higher = vec![group(
            "B",
            0,
            vec![
                candidate("b-origin", 10_000, Codec::H264, StreamFormat::Flv, 5_000),
                candidate("b-bluray", 400, Codec::H264, StreamFormat::Flv, 3_000),
            ],
        )];
        assert_eq!(
            choose(platform, &only_higher, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .name,
            "b-bluray"
        );
    }

    #[test]
    fn d1_prefers_lower_then_lowest_higher_and_d2_excludes_hdr_for_normal_target() {
        let platform = "douyin";
        let qs = qualities(platform);
        let no_high = vec![
            group(
                "A",
                0,
                vec![candidate(
                    "blue",
                    400,
                    Codec::H264,
                    StreamFormat::Flv,
                    3_000,
                )],
            ),
            group(
                "B",
                1,
                vec![candidate("low", 80, Codec::H264, StreamFormat::Flv, 800)],
            ),
        ];
        // 目标超清，只剩蓝光和标清：先录标清，不能按编号更近选更高档。
        assert_eq!(
            choose(platform, &no_high, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .name,
            "low"
        );
        let only_higher = vec![group(
            "A",
            0,
            vec![
                candidate("blue", 400, Codec::H264, StreamFormat::Flv, 3_000),
                candidate("origin", 10_000, Codec::H264, StreamFormat::Flv, 8_000),
            ],
        )];
        // 两者都更高时取最低超出档。
        assert_eq!(
            choose(platform, &only_higher, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .name,
            "blue"
        );

        // 普通目标不能自动进入杜比/HDR；最高可用允许特殊版本。
        let special_qs = vec![
            quality(30_000, "杜比"),
            quality(10_000, "原画"),
            quality(250, "超清"),
        ];
        let special = vec![group(
            "A",
            0,
            vec![
                candidate("dolby", 30_000, Codec::H265, StreamFormat::Hls, 5_000),
                candidate("normal", 250, Codec::H264, StreamFormat::Flv, 2_000),
            ],
        )];
        assert_eq!(
            choose("bilibili", &special, &special_qs, None, prefs(250), None)
                .unwrap()
                .0
                .name,
            "normal"
        );
        let only_special = vec![group(
            "A",
            0,
            vec![candidate(
                "dolby",
                30_000,
                Codec::H265,
                StreamFormat::Hls,
                5_000,
            )],
        )];
        assert!(
            choose(
                "bilibili",
                &only_special,
                &special_qs,
                None,
                prefs(250),
                None
            )
            .is_none(),
            "普通目标缺档时不能暗中切到杜比"
        );
        assert_eq!(
            choose(
                "bilibili",
                &only_special,
                &special_qs,
                None,
                prefs(40_000),
                None
            )
            .unwrap()
            .0
            .name,
            "dolby"
        );
    }

    #[test]
    fn d8_manual_line_gets_one_retry_then_prefers_same_quality_alternative() {
        for platform in ["bilibili", "douyu", "huya", "douyin"] {
            let qs = qualities(platform);
            let make_groups = || {
                if matches!(platform, "douyu" | "huya") {
                    vec![
                        group(
                            "A显示",
                            0,
                            vec![candidate_with_cdn("a", 250, "a", StreamFormat::Flv)],
                        ),
                        group(
                            "B显示",
                            1,
                            vec![candidate_with_cdn("b", 250, "b", StreamFormat::Flv)],
                        ),
                        group(
                            "C低档",
                            2,
                            vec![candidate_with_cdn("c-low", 150, "c", StreamFormat::Flv)],
                        ),
                    ]
                } else {
                    vec![
                        group(
                            "A",
                            0,
                            vec![candidate("a", 250, Codec::H264, StreamFormat::Flv, 2_000)],
                        ),
                        group(
                            "B",
                            1,
                            vec![candidate("b", 250, Codec::H264, StreamFormat::Flv, 2_000)],
                        ),
                        group(
                            "C低档",
                            2,
                            vec![candidate(
                                "c-low",
                                150,
                                Codec::H264,
                                StreamFormat::Flv,
                                1_000,
                            )],
                        ),
                    ]
                }
            };
            let groups = make_groups();
            let preferred = if matches!(platform, "douyu" | "huya") {
                line_name(platform, "a")
            } else {
                "A".to_string()
            };
            let line_a = preferred.clone();
            let mut retry = huya_retry::SessionRetry::new(EGRESS);
            let mut sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
            assert_eq!(
                choose(
                    platform,
                    &groups,
                    &qs,
                    Some(&preferred),
                    prefs(250),
                    Some((&sel, EGRESS))
                )
                .unwrap()
                .0
                .name,
                "a"
            );
            // 手选线路首次未录稳仍重试原线。
            retry.note_selection_exit(
                &line_a,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                true,
                1_000,
            );
            sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
            assert_eq!(
                choose(
                    platform,
                    &groups,
                    &qs,
                    Some(&preferred),
                    prefs(250),
                    Some((&sel, EGRESS))
                )
                .unwrap()
                .0
                .name,
                "a",
                "{platform}"
            );
            // 同一组合连续第二次未录稳后优先同档 B，而不是直接降到低档 C。
            retry.note_selection_exit(
                &line_a,
                250,
                Some(Codec::H264),
                StreamFormat::Flv,
                true,
                3_000,
            );
            sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
            assert_eq!(
                choose(
                    platform,
                    &groups,
                    &qs,
                    Some(&preferred),
                    prefs(250),
                    Some((&sel, EGRESS))
                )
                .unwrap()
                .0
                .name,
                "b",
                "{platform}"
            );
            // 稳定写入清除失败记录后恢复手选线路。
            assert!(!retry.note_new_growth_with_progress(4_000, 60_000));
            assert!(!retry.note_new_growth_with_progress(34_000, 60_000));
            assert!(retry.note_new_growth_with_progress(64_000, 60_000));
            sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
            assert_eq!(
                choose(
                    platform,
                    &groups,
                    &qs,
                    Some(&preferred),
                    prefs(250),
                    Some((&sel, EGRESS))
                )
                .unwrap()
                .0
                .name,
                "a",
                "{platform}"
            );
        }
    }

    #[test]
    fn d8_auto_switches_immediately_and_exhausts_same_quality_before_lowering() {
        let platform = "douyin";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "A",
                0,
                vec![candidate("a", 250, Codec::H264, StreamFormat::Flv, 2_000)],
            ),
            group(
                "B",
                1,
                vec![candidate("b", 250, Codec::H264, StreamFormat::Flv, 2_000)],
            ),
            group(
                "C",
                2,
                vec![candidate("c", 250, Codec::H264, StreamFormat::Flv, 2_000)],
            ),
            group(
                "D",
                3,
                vec![candidate(
                    "d-low",
                    150,
                    Codec::H264,
                    StreamFormat::Flv,
                    1_000,
                )],
            ),
        ];
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        let mut sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
        let mut now = 0;
        let expect = |line: &str, sel: &LineSelection| {
            let (picked, _) = choose(
                platform,
                &groups,
                &qs,
                None,
                prefs(250),
                Some((sel, EGRESS)),
            )
            .unwrap();
            assert_eq!(picked.name, line);
        };
        expect("a", &sel);
        // 自动 A 首次异常立即尝试同档 B。
        retry.note_selection_exit("A", 250, Some(Codec::H264), StreamFormat::Flv, false, {
            now += 1_000;
            now
        });
        sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
        expect("b", &sel);
        // A、B 各一次后仍有未试的 C，继续同档 C 而不是降 D。
        retry.note_selection_exit("B", 250, Some(Codec::H264), StreamFormat::Flv, false, {
            now += 1_000;
            now
        });
        sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
        expect("c", &sel);
        // C 也失败后才降到低档 D。
        retry.note_selection_exit("C", 250, Some(Codec::H264), StreamFormat::Flv, false, {
            now += 1_000;
            now
        });
        sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
        expect("d-low", &sel);
    }

    #[test]
    fn d8_single_line_retries_once_lowers_after_two_failures_and_never_dead_ends() {
        let platform = "douyu";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "唯一线路",
                0,
                vec![
                    candidate_with_cdn("a-origin", 10_000, "a", StreamFormat::Flv),
                    candidate_with_cdn("a-blue", 400, "a", StreamFormat::Flv),
                ],
            ),
            group(
                "低档线路",
                1,
                vec![candidate_with_cdn("low", 150, "b", StreamFormat::Flv)],
            ),
        ];
        let line = "cdn:a";
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        retry.note_selection_exit(
            line,
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        let sel = selection(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv);
        let (picked, _) = choose(
            platform,
            &groups,
            &qs,
            None,
            prefs(10_000),
            Some((&sel, EGRESS)),
        )
        .unwrap();
        // 原画首次未录稳仍先尝试原画，不提前降蓝光/低档。
        assert_eq!(picked.name, "a-origin");
        assert!(!should_try_lower(10_000, Some((&sel, EGRESS))));

        retry.note_selection_exit(
            line,
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            3_000,
        );
        let sel = selection(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv);
        let (picked, _) = choose(
            platform,
            &groups,
            &qs,
            None,
            prefs(10_000),
            Some((&sel, EGRESS)),
        )
        .unwrap();
        // 连续两次后优先下一条可用较低档（若原档同线还有蓝光，先试它）。
        assert_eq!(picked.name, "a-blue");
        assert!(should_try_lower(10_000, Some((&sel, EGRESS))));
        // 出口变化不沿用旧判断。
        assert!(!should_try_lower(10_000, Some((&sel, EGRESS + 1))));

        // 去掉蓝光后仍能复用唯一原画组合，不空转也不提前删短段。
        let single_only = vec![group(
            "唯一线路",
            0,
            vec![candidate_with_cdn(
                "a-origin",
                10_000,
                "a",
                StreamFormat::Flv,
            )],
        )];
        let (picked, _) = choose(
            platform,
            &single_only,
            &qs,
            None,
            prefs(10_000),
            Some((&sel, EGRESS)),
        )
        .unwrap();
        assert_eq!(picked.name, "a-origin");
    }

    #[test]
    fn stable_exit_does_not_lower_quality_but_auto_may_switch_same_quality_line() {
        let platform = "huya";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "A",
                0,
                vec![candidate_with_cdn("a", 250, "a", StreamFormat::Flv)],
            ),
            group(
                "B",
                1,
                vec![candidate_with_cdn("b", 250, "b", StreamFormat::Flv)],
            ),
            group(
                "C",
                2,
                vec![candidate_with_cdn("low", 150, "c", StreamFormat::Flv)],
            ),
        ];
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        assert!(!retry.note_new_growth_with_progress(0, 60_000));
        assert!(!retry.note_new_growth_with_progress(30_000, 60_000));
        assert!(retry.note_new_growth_with_progress(60_000, 60_000));
        // 稳定自动连接结束：不计未录稳，但仍可临时切同档 B。
        retry.note_selection_exit(
            "cdn:a",
            250,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            70_000,
        );
        let sel = selection(&retry, 250, Some(Codec::H264), StreamFormat::Flv);
        let (picked, _) = choose(
            platform,
            &groups,
            &qs,
            None,
            prefs(250),
            Some((&sel, EGRESS)),
        )
        .unwrap();
        assert_eq!(picked.name, "b");
        assert!(!should_try_lower(250, Some((&sel, EGRESS))));

        // 只有单线时稳定结束不会降到低档。
        let single = vec![groups[0].clone(), groups[2].clone()];
        let (picked, _) = choose(
            platform,
            &single,
            &qs,
            None,
            prefs(250),
            Some((&sel, EGRESS)),
        )
        .unwrap();
        assert_eq!(picked.name, "a");
        assert!(!should_try_lower(250, Some((&sel, EGRESS))));
    }

    #[test]
    fn line_identity_uses_stable_cdn_id_with_unique_legacy_label_fallback() {
        let platform = "douyu";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "同名线路",
                0,
                vec![candidate_with_cdn("one", 400, "one", StreamFormat::Flv)],
            ),
            group(
                "同名线路",
                1,
                vec![candidate_with_cdn("two", 400, "two", StreamFormat::Flv)],
            ),
        ];
        // 精确稳定 id 能区分同名线路。
        assert_eq!(
            choose(platform, &groups, &qs, Some("cdn:two"), prefs(400), None)
                .unwrap()
                .0
                .name,
            "two"
        );
        // 旧记录重名无法唯一对应时按自动选择（优先平台顺序）。
        assert_eq!(
            choose(platform, &groups, &qs, Some("同名线路"), prefs(400), None)
                .unwrap()
                .0
                .name,
            "one"
        );
        // 旧记录显示名唯一时仍可沿用。
        let unique = vec![
            group(
                "线路A",
                0,
                vec![candidate_with_cdn("a", 400, "a", StreamFormat::Flv)],
            ),
            group(
                "线路B",
                1,
                vec![candidate_with_cdn("b", 400, "b", StreamFormat::Flv)],
            ),
        ];
        assert_eq!(
            choose(platform, &unique, &qs, Some("线路B"), prefs(400), None)
                .unwrap()
                .0
                .name,
            "b"
        );
        // 失败记忆按 cdn:ID 只影响对应线路组合。
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        retry.note_selection_exit(
            "cdn:one",
            400,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        let sel = selection(&retry, 400, Some(Codec::H264), StreamFormat::Flv);
        assert_eq!(
            choose(
                platform,
                &groups,
                &qs,
                None,
                prefs(400),
                Some((&sel, EGRESS))
            )
            .unwrap()
            .0
            .name,
            "two"
        );
    }

    #[test]
    fn same_quality_prefers_profile_compat_then_prefs_and_stable_tiebreak() {
        let platform = "bilibili";
        let qs = qualities(platform);
        let groups = vec![
            group(
                "A",
                0,
                vec![
                    candidate("a-h265", 250, Codec::H265, StreamFormat::Flv, 2_000),
                    candidate("a-hls", 250, Codec::H264, StreamFormat::Hls, 2_000),
                    candidate("a-flv", 250, Codec::H264, StreamFormat::Flv, 2_000),
                ],
            ),
            group(
                "B",
                1,
                vec![candidate(
                    "b-flv",
                    250,
                    Codec::H264,
                    StreamFormat::Flv,
                    2_000,
                )],
            ),
        ];
        let profile = selection(
            &huya_retry::SessionRetry::new(EGRESS),
            250,
            Some(Codec::H264),
            StreamFormat::Hls,
        );
        // 自动模式优先兼容上一段 H264 + HLS 组合，再按编码/格式偏好。
        assert_eq!(
            choose(
                platform,
                &groups,
                &qs,
                None,
                prefs(250),
                Some((&profile, EGRESS))
            )
            .unwrap()
            .0
            .name,
            "a-hls"
        );
        // 手选线路有多个同档地址时同样先选兼容组合。
        assert_eq!(
            choose(
                platform,
                &groups,
                &qs,
                Some("A"),
                prefs(250),
                Some((&profile, EGRESS))
            )
            .unwrap()
            .0
            .name,
            "a-hls"
        );
        // 无历史组合时编码/格式偏好优先于平台顺序。
        let groups_pref = vec![
            group(
                "A",
                0,
                vec![candidate(
                    "a-h265",
                    250,
                    Codec::H265,
                    StreamFormat::Flv,
                    9_000,
                )],
            ),
            group(
                "B",
                1,
                vec![candidate(
                    "b-h264",
                    250,
                    Codec::H264,
                    StreamFormat::Flv,
                    1_000,
                )],
            ),
        ];
        assert_eq!(
            choose(platform, &groups_pref, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .name,
            "b-h264"
        );
        // 完全并列时用稳定标识决定，不同输入顺序结果一致。
        let tie_a = vec![
            group(
                "z-line",
                0,
                vec![{
                    let mut c = candidate("same", 250, Codec::H264, StreamFormat::Flv, 2_000);
                    c.id = "z-id".into();
                    c
                }],
            ),
            group(
                "a-line",
                0,
                vec![{
                    let mut c = candidate("same", 250, Codec::H264, StreamFormat::Flv, 2_000);
                    c.id = "a-id".into();
                    c
                }],
            ),
        ];
        let tie_b = vec![tie_a[1].clone(), tie_a[0].clone()];
        assert_eq!(
            choose(platform, &tie_a, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .id,
            "a-id"
        );
        assert_eq!(
            choose(platform, &tie_b, &qs, None, prefs(250), None)
                .unwrap()
                .0
                .id,
            "a-id"
        );
    }

    #[test]
    fn lower_targets_and_should_try_lower_follow_platform_order_and_filters() {
        let douyin = qualities("douyin");
        assert_eq!(lower_targets("douyin", &douyin, 250), vec![150, 80, 79]);
        assert_eq!(lower_targets("douyin", &douyin, 150), vec![80, 79]);
        assert_eq!(
            lower_targets("douyin", &douyin, 10_000),
            vec![400, 250, 150, 80, 79]
        );
        // 不可选档位不补取；更高档不出现在较低档列表中。
        let mut capped = douyin.clone();
        capped.iter_mut().find(|q| q.qn == 150).unwrap().available = false;
        assert_eq!(lower_targets("douyin", &capped, 250), vec![80, 79]);
        // 最高可用返回可选档位高到低；普通目标缺档不会自动补取 HDR/杜比由 allowed 过滤。
        let douyu = qualities("douyu");
        assert_eq!(lower_targets("douyu", &douyu, 400), vec![250, 150, 80]);
        assert_eq!(lower_targets("douyu", &douyu, 401), vec![400, 250, 150, 80]);
        assert_eq!(
            lower_targets("douyu", &douyu, crate::settings::RECORD_QN_HIGHEST),
            vec![10_000, 401, 400, 250, 150, 80]
        );

        // 最高可用时按上一段实际档位判断 failed streak。
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        retry.note_selection_exit(
            "A",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        let once = selection(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv);
        assert!(!should_try_lower(40_000, Some((&once, EGRESS))));
        retry.note_selection_exit(
            "A",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            2_000,
        );
        let twice = selection(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv);
        assert!(should_try_lower(40_000, Some((&twice, EGRESS))));
        assert!(!should_try_lower(40_000, None));
    }

    #[test]
    fn huya_custom_qns_above_40000_stay_concrete_tiers() {
        let qs = vec![
            quality(100_000, "原画"),
            quality(108_000, "蓝光8M"),
            quality(106_000, "蓝光6M"),
            quality(104_000, "蓝光4M"),
            quality(250, "超清2M"),
        ];
        let groups = vec![
            group(
                "A",
                0,
                vec![
                    candidate_with_cdn("origin", 100_000, "a", StreamFormat::Flv),
                    candidate_with_cdn("blue8", 108_000, "a", StreamFormat::Flv),
                    candidate_with_cdn("blue6", 106_000, "a", StreamFormat::Flv),
                    candidate_with_cdn("blue4", 104_000, "a", StreamFormat::Flv),
                    candidate_with_cdn("super", 250, "a", StreamFormat::Flv),
                ],
            ),
            group(
                "B",
                1,
                vec![candidate_with_cdn("b-super", 250, "b", StreamFormat::Flv)],
            ),
        ];
        // 自定义 qn 106000 是具体 6M 蓝光档位，不是「最高可用」哨兵。
        let (picked, _) = choose("huya", &groups, &qs, None, prefs(106_000), None).unwrap();
        assert_eq!(picked.name, "blue6");
        assert_eq!(
            lower_targets("huya", &qs, 106_000),
            vec![104_000, 250],
            "6M 的较低档是 4M 与超清，不包含 8M/原画"
        );
        // 最高可用仍按真实码率选择 100000 原画。
        let (picked, _) = choose("huya", &groups, &qs, None, prefs(40_000), None).unwrap();
        assert_eq!(picked.name, "origin");
        assert_eq!(
            lower_targets("huya", &qs, 40_000),
            vec![100_000, 108_000, 106_000, 104_000, 250]
        );
        // should_try_lower 对自定义目标直接使用其真实档位计数。
        let mut retry = huya_retry::SessionRetry::new(EGRESS);
        retry.note_selection_exit(
            "cdn:a",
            106_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            1_000,
        );
        let sel = selection(&retry, 100_000, Some(Codec::H264), StreamFormat::Flv);
        assert!(!should_try_lower(106_000, Some((&sel, EGRESS))));
        retry.note_selection_exit(
            "cdn:a",
            106_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            2_000,
        );
        let sel = selection(&retry, 100_000, Some(Codec::H264), StreamFormat::Flv);
        assert!(should_try_lower(106_000, Some((&sel, EGRESS))));
    }

    #[test]
    fn unknown_quality_never_wins_by_numeric_id_when_target_is_known() {
        let platform = "douyin";
        let qs = qualities(platform);
        // 合成未知 qn 9000 数值介于原画和蓝光之间，但不能因此排到可确认档位之前。
        let groups = vec![group(
            "A",
            0,
            vec![
                candidate("unknown-new", 9_000, Codec::H264, StreamFormat::Flv, 9_000),
                candidate("normal-blue", 400, Codec::H264, StreamFormat::Flv, 3_000),
            ],
        )];
        assert_eq!(
            choose(platform, &groups, &qs, None, prefs(0), None)
                .unwrap()
                .0
                .name,
            "normal-blue"
        );
        // 用户明确选中的未知档按原始标识精确匹配。
        assert_eq!(
            choose(platform, &groups, &qs, None, prefs(9_000), None)
                .unwrap()
                .0
                .name,
            "unknown-new"
        );
        // 目标超清只给未知档时不能凭编号接近误选。
        let only_unknown = vec![group(
            "A",
            0,
            vec![candidate(
                "unknown-new",
                9_001,
                Codec::H264,
                StreamFormat::Flv,
                9_000,
            )],
        )];
        assert!(choose(platform, &only_unknown, &qs, None, prefs(250), None).is_none());
    }
}
