//! 首次普通断流提前重试（docs/301 §4）。
//!
//! 只在最近一次正式接管时保存一份仅内存的备线资格摘要，不包含真实媒体地址、
//! 请求头或凭据。首次普通断流时先用原选择器复核当前设置、线路记忆和出口限制，
//! 只有合格时才把原本 3 秒后的正式重取提前到最早 1 秒；后续 6/12 秒和其他
//! 重建类别仍保持原等待与次数保护。

use super::*;

/// 首次普通断流的最早提前重试等待（毫秒），以原退避起点的单调时钟计算。
pub(crate) const EARLY_RETRY_DELAY_MS: i64 = 1_000;

/// 正式接管时保存的内存备线资格摘要。字段只含选线/路由资格元数据，绝不保存
/// 候选的真实 URL、请求头或账号凭据。
#[derive(Clone)]
pub(crate) struct BackupSummary {
    pub(crate) platform: String,
    pub(crate) process_seq: u32,
    pub(crate) live_started_at: Option<i64>,
    pub(crate) live_started_source: Option<&'static str>,
    pub(crate) captured_at_ms: i64,
    pub(crate) valid_until_ms: i64,
    pub(crate) credential_generation: u64,
    pub(crate) egress_key: u64,
    pub(crate) route: crate::proxy::Route,
    pub(crate) prefs: StreamPrefs,
    pub(crate) preferred_line: Option<String>,
    pub(crate) actual_qn: u32,
    pub(crate) actual_line_id: String,
    pub(crate) actual_codec: Option<Codec>,
    pub(crate) actual_format: StreamFormat,
    pub(crate) qualities: Vec<omnirec_ipc::QualityInfo>,
    pub(crate) plan: selection::PlanSnapshot,
}

/// 从刚取得的有效录制计划生成资格摘要。只读取候选身份元数据并剔除地址。
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_summary(
    platform: &str,
    groups: &[StreamGroup],
    qualities: &[omnirec_ipc::QualityInfo],
    route: &crate::proxy::Route,
    credential_generation: u64,
    candidate: &StreamCandidate,
    group_name: &str,
    prefs: StreamPrefs,
    preferred_line: Option<&str>,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    process_seq: u32,
    captured_at_ms: i64,
) -> BackupSummary {
    let group_stub = StreamGroup {
        name: group_name.to_string(),
        priority: 0,
        candidates: Vec::new(),
    };
    let actual_line_id = crate::platform::line_id(platform, &group_stub, candidate);
    let validity_ms = crate::broker::GROUPS_TTL.as_millis().min(i64::MAX as u128) as i64;
    BackupSummary {
        platform: platform.to_string(),
        process_seq,
        live_started_at,
        live_started_source,
        captured_at_ms,
        valid_until_ms: captured_at_ms.saturating_add(validity_ms),
        credential_generation,
        egress_key: super::route_egress_key(route),
        route: route.clone(),
        prefs,
        preferred_line: preferred_line.map(str::to_owned),
        actual_qn: candidate_qn(candidate),
        actual_line_id,
        actual_codec: candidate.codec,
        actual_format: candidate.format,
        qualities: qualities.to_vec(),
        plan: selection::snapshot_plan(platform, groups),
    }
}

/// 正式接管入口使用的便捷封装。
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_acquisition(
    platform: &str,
    acquired: &AcquiredMedia,
    live_started_at: Option<i64>,
    live_started_source: Option<&'static str>,
    process_seq: u32,
    captured_at_ms: i64,
) -> BackupSummary {
    capture_summary(
        platform,
        &acquired.routed.groups,
        &acquired.routed.qualities,
        &acquired.routed.route,
        acquired.routed.credential_generation(),
        &acquired.candidate,
        &acquired.group_name,
        acquired.prefs,
        acquired.preferred_line.as_deref(),
        live_started_at,
        live_started_source,
        process_seq,
        captured_at_ms,
    )
}

/// 断流时从 Active 复制出的资格状态；之后在锁外完成选择与代理/冷却复核。
#[derive(Clone)]
pub(crate) struct RespawnSnapshot {
    pub(crate) summary: BackupSummary,
    pub(crate) process_seq: u32,
    pub(crate) restarts: u32,
    pub(crate) confirmed_media: bool,
    pub(crate) pending_changes: bool,
    pub(crate) wait: bool,
    pub(crate) platform: String,
    pub(crate) qn: u32,
    pub(crate) codec: Option<Codec>,
    pub(crate) format: StreamFormat,
    pub(crate) live_started_at: Option<i64>,
    pub(crate) live_started_source: Option<&'static str>,
}

impl RespawnSnapshot {
    pub(crate) fn capture(active: &Active) -> Option<Self> {
        let summary = active.backup_summary.clone()?;
        Some(Self {
            summary,
            process_seq: active.process_seq,
            restarts: active.restarts,
            confirmed_media: active.confirmed_media,
            pending_changes: active.pending_respawn.is_some()
                || active.pending_settings.is_some()
                || active.pending_media.is_some(),
            wait: active.wait.is_some(),
            platform: active.platform.clone(),
            qn: active.qn,
            codec: active.codec,
            format: active.format,
            live_started_at: active.live_started_at,
            live_started_source: active.live_started_source,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupIdentity {
    pub(crate) line_id: String,
    pub(crate) group_name: String,
    pub(crate) qn: u32,
    pub(crate) codec: Option<Codec>,
    pub(crate) format: StreamFormat,
}

#[derive(Clone, Debug)]
pub(crate) struct QualifiedBackup {
    pub(crate) identity: BackupIdentity,
    pub(crate) target: crate::proxy::Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotOrdinary,
    NotFirst,
    NoConfirmedMedia,
    PendingChange,
    StaleProcess,
    ClockInvalid,
    Expired,
    PlatformChanged,
    ConfigChanged,
    SceneChanged,
    RouteUnavailable,
    NoBackup,
    SameLine,
    ProfileChanged,
    Demoted,
    Unverifiable,
}

impl Refusal {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NotOrdinary => "not_ordinary",
            Self::NotFirst => "not_first",
            Self::NoConfirmedMedia => "no_confirmed_media",
            Self::PendingChange => "pending_change",
            Self::StaleProcess => "stale_process",
            Self::ClockInvalid => "clock_invalid",
            Self::Expired => "expired",
            Self::PlatformChanged => "platform_changed",
            Self::ConfigChanged => "config_changed",
            Self::SceneChanged => "scene_changed",
            Self::RouteUnavailable => "route_unavailable",
            Self::NoBackup => "no_backup",
            Self::SameLine => "same_line",
            Self::ProfileChanged => "profile_changed",
            Self::Demoted => "demoted",
            Self::Unverifiable => "unverifiable",
        }
    }
}

pub(crate) struct QualifyContext<'a> {
    pub(crate) now_ms: i64,
    pub(crate) process_seq: u32,
    pub(crate) restarts: u32,
    pub(crate) confirmed_media: bool,
    pub(crate) ordinary_disconnect: bool,
    pub(crate) pending_changes: bool,
    pub(crate) platform: &'a str,
    pub(crate) active_qn: u32,
    pub(crate) active_codec: Option<Codec>,
    pub(crate) active_format: StreamFormat,
    pub(crate) live_started_at: Option<i64>,
    pub(crate) live_started_source: Option<&'static str>,
    pub(crate) current_prefs: StreamPrefs,
    pub(crate) current_preferred_line: Option<&'a str>,
    pub(crate) credential_generation: u64,
    pub(crate) route_ready: bool,
    pub(crate) selection: &'a LineSelection,
}

fn normalized_line(line: Option<&str>) -> Option<&str> {
    line.map(str::trim).filter(|line| !line.is_empty())
}

/// 按当时仍生效的设置、线路记忆和原选择器复核备线是否真的可选择。
pub(crate) fn qualify(
    summary: &BackupSummary,
    ctx: &QualifyContext<'_>,
) -> Result<QualifiedBackup, Refusal> {
    if !ctx.ordinary_disconnect {
        return Err(Refusal::NotOrdinary);
    }
    if ctx.restarts != 0 {
        return Err(Refusal::NotFirst);
    }
    if !ctx.confirmed_media {
        return Err(Refusal::NoConfirmedMedia);
    }
    if ctx.pending_changes {
        return Err(Refusal::PendingChange);
    }
    if ctx.process_seq != summary.process_seq {
        return Err(Refusal::StaleProcess);
    }
    if ctx.now_ms < summary.captured_at_ms {
        return Err(Refusal::ClockInvalid);
    }
    if ctx.now_ms >= summary.valid_until_ms {
        return Err(Refusal::Expired);
    }
    if ctx.platform != summary.platform {
        return Err(Refusal::PlatformChanged);
    }
    if ctx.credential_generation != summary.credential_generation
        || ctx.current_prefs != summary.prefs
        || normalized_line(ctx.current_preferred_line)
            != normalized_line(summary.preferred_line.as_deref())
    {
        return Err(Refusal::ConfigChanged);
    }
    if ctx.live_started_at != summary.live_started_at
        || ctx.live_started_source != summary.live_started_source
    {
        return Err(Refusal::SceneChanged);
    }
    if !ctx.route_ready {
        return Err(Refusal::RouteUnavailable);
    }
    if ctx.active_qn != summary.actual_qn
        || ctx.active_codec != summary.actual_codec
        || ctx.active_format != summary.actual_format
    {
        return Err(Refusal::ProfileChanged);
    }
    let Some(codec) = summary
        .actual_codec
        .filter(|codec| *codec != Codec::Unknown)
    else {
        return Err(Refusal::Unverifiable);
    };
    if summary.actual_qn == 0
        || summary.actual_line_id.trim().is_empty()
        || matches!(
            summary.actual_format,
            StreamFormat::Dash | StreamFormat::AudioOnly
        )
    {
        return Err(Refusal::Unverifiable);
    }
    let context = Some((ctx.selection, summary.egress_key));
    let Some((candidate, group)) = selection::choose_snapshot(
        &summary.platform,
        &summary.plan,
        &summary.qualities,
        normalized_line(ctx.current_preferred_line),
        ctx.current_prefs,
        context,
        &[],
    ) else {
        return Err(Refusal::NoBackup);
    };
    if candidate.line_id == summary.actual_line_id {
        return Err(Refusal::SameLine);
    }
    if candidate.qn != summary.actual_qn
        || candidate.codec != Some(codec)
        || candidate.format != summary.actual_format
    {
        return Err(Refusal::ProfileChanged);
    }
    if ctx.selection.lines.selection_combo_demoted(
        summary.egress_key,
        candidate.qn,
        candidate.codec,
        candidate.format,
        &candidate.line_id,
        ctx.selection.now_ms,
    ) {
        return Err(Refusal::Demoted);
    }
    let Some(target) = candidate.target.clone() else {
        return Err(Refusal::Unverifiable);
    };
    Ok(QualifiedBackup {
        identity: BackupIdentity {
            line_id: candidate.line_id.clone(),
            group_name: group.name.clone(),
            qn: candidate.qn,
            codec: candidate.codec,
            format: candidate.format,
        },
        target,
    })
}

/// 以原退避起点单调时钟计算的等待时刻表。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackoffTiming {
    pub(crate) normal_ms: i64,
    pub(crate) started_ms: i64,
}

impl BackoffTiming {
    pub(crate) fn new(normal_delay: Duration, started_ms: i64) -> Self {
        Self {
            normal_ms: normal_delay.as_millis().min(i64::MAX as u128) as i64,
            started_ms,
        }
    }

    pub(crate) fn elapsed_ms(&self, now_ms: i64) -> i64 {
        now_ms.saturating_sub(self.started_ms).max(0)
    }

    pub(crate) fn remaining_ms(&self, now_ms: i64) -> i64 {
        self.normal_ms
            .saturating_sub(self.elapsed_ms(now_ms))
            .max(0)
    }

    /// 首次资格成立时，最早可提前到原退避起点后 1 秒。
    pub(crate) fn early_wait_ms(&self, now_ms: i64) -> i64 {
        if self.normal_ms <= EARLY_RETRY_DELAY_MS {
            return self.remaining_ms(now_ms);
        }
        (EARLY_RETRY_DELAY_MS - self.elapsed_ms(now_ms)).max(0)
    }

    pub(crate) fn is_early(&self, now_ms: i64) -> bool {
        self.elapsed_ms(now_ms) < self.normal_ms
    }
}

/// 分开记录提前重试各阶段次数；仅内存，不写库。
#[derive(Default)]
pub(crate) struct Metrics {
    qualified: std::sync::atomic::AtomicU64,
    reconfirmed: std::sync::atomic::AtomicU64,
    early_launched: std::sync::atomic::AtomicU64,
    resumed: std::sync::atomic::AtomicU64,
    rejected: std::sync::atomic::AtomicU64,
    new_segment: std::sync::atomic::AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MetricSnapshot {
    pub(crate) qualified: u64,
    pub(crate) reconfirmed: u64,
    pub(crate) early_launched: u64,
    pub(crate) resumed: u64,
    pub(crate) rejected: u64,
    pub(crate) new_segment: u64,
}

impl Metrics {
    fn inc(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_qualified(&self) {
        Self::inc(&self.qualified);
    }
    pub(crate) fn note_reconfirmed(&self) {
        Self::inc(&self.reconfirmed);
    }
    pub(crate) fn note_early_launched(&self) {
        Self::inc(&self.early_launched);
    }
    pub(crate) fn note_resumed(&self) {
        Self::inc(&self.resumed);
    }
    pub(crate) fn note_rejected(&self) {
        Self::inc(&self.rejected);
    }
    pub(crate) fn note_new_segment(&self) {
        Self::inc(&self.new_segment);
    }

    pub(crate) fn snapshot(&self) -> MetricSnapshot {
        MetricSnapshot {
            qualified: self.qualified.load(Ordering::Relaxed),
            reconfirmed: self.reconfirmed.load(Ordering::Relaxed),
            early_launched: self.early_launched.load(Ordering::Relaxed),
            resumed: self.resumed.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            new_segment: self.new_segment.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Codec, StreamCandidate, StreamFormat, StreamGroup};
    use crate::proxy::{Purpose, Route};
    use crate::recorder::tests::{dummy_child, stop_test_active, test_active, test_recorder};
    use std::collections::BTreeMap;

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

    fn qualities() -> Vec<omnirec_ipc::QualityInfo> {
        vec![
            quality(40_000, "最高可用"),
            quality(10_000, "原画"),
            quality(400, "蓝光"),
            quality(250, "超清"),
            quality(150, "高清"),
        ]
    }

    fn candidate(
        name: &str,
        qn: u32,
        cdn: Option<&str>,
        codec: Codec,
        format: StreamFormat,
        url: &str,
    ) -> StreamCandidate {
        let mut attrs = BTreeMap::new();
        attrs.insert("qn".to_string(), qn.to_string());
        if let Some(cdn) = cdn {
            attrs.insert("cdn".to_string(), cdn.to_string());
        }
        StreamCandidate {
            id: format!("{name}-{qn}-{codec:?}-{format:?}"),
            name: name.to_string(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(2_000),
            url: Some(url.to_string()),
            headers: BTreeMap::from([("Cookie".to_string(), "secret-token".to_string())]),
            attrs,
        }
    }

    fn group(name: &str, priority: u32, candidates: Vec<StreamCandidate>) -> StreamGroup {
        StreamGroup {
            name: name.to_string(),
            priority,
            candidates,
        }
    }

    fn route(platform: &str) -> Route {
        Route::new(platform, Purpose::Media, None, true, 1, None)
    }

    fn prefs(qn: u32, codec: Option<Codec>, format: Option<StreamFormat>) -> StreamPrefs {
        StreamPrefs { qn, codec, format }
    }

    fn default_prefs() -> StreamPrefs {
        prefs(10_000, Some(Codec::H264), Some(StreamFormat::Flv))
    }

    fn selection_from(
        retry: &huya_retry::SessionRetry,
        qn: u32,
        codec: Option<Codec>,
        format: StreamFormat,
        now_ms: i64,
    ) -> LineSelection {
        LineSelection {
            lines: retry.lines().clone(),
            profile: StreamProfile { qn, codec, format },
            now_ms,
        }
    }

    fn two_line_groups(platform: &str) -> (Vec<StreamGroup>, StreamCandidate) {
        let url_a = "https://a.cdn.example/live.flv?token=secret-a";
        let url_b = "https://b.cdn.example/live.flv?token=secret-b";
        let groups = vec![
            group(
                "A",
                0,
                vec![candidate(
                    "a",
                    10_000,
                    (platform == "douyu" || platform == "huya").then_some("cdn-a"),
                    Codec::H264,
                    StreamFormat::Flv,
                    url_a,
                )],
            ),
            group(
                "B",
                1,
                vec![candidate(
                    "b",
                    10_000,
                    (platform == "douyu" || platform == "huya").then_some("cdn-b"),
                    Codec::H264,
                    StreamFormat::Flv,
                    url_b,
                )],
            ),
        ];
        let actual = groups[0].candidates[0].clone();
        (groups, actual)
    }

    fn summary_for(
        platform: &str,
        groups: &[StreamGroup],
        actual: &StreamCandidate,
        actual_group: &str,
        prefs: StreamPrefs,
        preferred_line: Option<&str>,
        captured_at_ms: i64,
    ) -> BackupSummary {
        let route = route(platform);
        capture_summary(
            platform,
            groups,
            &qualities(),
            &route,
            7,
            actual,
            actual_group,
            prefs,
            preferred_line,
            Some(100),
            None,
            1,
            captured_at_ms,
        )
    }

    fn context<'a>(
        summary: &'a BackupSummary,
        selection: &'a LineSelection,
        now_ms: i64,
        current_prefs: StreamPrefs,
        preferred_line: Option<&'a str>,
    ) -> QualifyContext<'a> {
        QualifyContext {
            now_ms,
            process_seq: summary.process_seq,
            restarts: 0,
            confirmed_media: true,
            ordinary_disconnect: true,
            pending_changes: false,
            platform: summary.platform.as_str(),
            active_qn: summary.actual_qn,
            active_codec: summary.actual_codec,
            active_format: summary.actual_format,
            live_started_at: summary.live_started_at,
            live_started_source: summary.live_started_source,
            current_prefs,
            current_preferred_line: preferred_line,
            credential_generation: summary.credential_generation,
            route_ready: true,
            selection,
        }
    }

    fn demoted_after_disconnect(
        summary: &BackupSummary,
        _platform: &str,
        now_ms: i64,
    ) -> LineSelection {
        let mut retry = huya_retry::SessionRetry::new(summary.egress_key);
        retry.note_selection_exit(
            &summary.actual_line_id,
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            now_ms,
        );
        selection_from(
            &retry,
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            now_ms + 100,
        )
    }

    #[test]
    fn capture_keeps_only_memory_metadata_and_no_media_url_or_headers() {
        let platform = "bilibili";
        let (groups, actual) = two_line_groups(platform);
        let summary = summary_for(
            platform,
            &groups,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        assert_eq!(summary.actual_line_id, "A");
        assert_eq!(summary.actual_qn, 10_000);
        assert_eq!(summary.actual_codec, Some(Codec::H264));
        assert_eq!(summary.valid_until_ms, 10_000 + 60_000);
        let rendered = format!("{:?}", summary.plan);
        assert!(
            !rendered.contains("secret-a"),
            "计划快照不能保存真实地址/签名"
        );
        assert!(!rendered.contains("secret-b"));
        assert!(!rendered.contains("Cookie"));
        assert!(!rendered.contains("token"));
        assert_eq!(summary.plan.groups.len(), 2);
        assert_eq!(summary.plan.groups[1].candidates[0].line_id, "B");
    }

    #[test]
    fn auto_same_tier_backup_qualifies_with_controlled_clock_and_expiry_boundaries() {
        let platform = "bilibili";
        let (groups, actual) = two_line_groups(platform);
        let summary = summary_for(
            platform,
            &groups,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        let selection = demoted_after_disconnect(&summary, platform, 10_000);
        let ctx = context(&summary, &selection, 11_000, default_prefs(), None);
        let qualified = qualify(&summary, &ctx).expect("同档同编码同格式的自动备线应合格");
        assert_eq!(qualified.identity.line_id, "B");
        assert_eq!(qualified.identity.group_name, "B");
        assert_eq!(qualified.identity.qn, 10_000);
        assert_eq!(qualified.identity.codec, Some(Codec::H264));
        assert_eq!(qualified.identity.format, StreamFormat::Flv);

        // 计划有效期严格按原 60 秒上限，边界前仍可用，到期/墙钟回退照常等待。
        let mut edge = context(
            &summary,
            &selection,
            summary.valid_until_ms - 1,
            default_prefs(),
            None,
        );
        assert!(qualify(&summary, &edge).is_ok());
        edge.now_ms = summary.valid_until_ms;
        assert_eq!(qualify(&summary, &edge).unwrap_err(), Refusal::Expired);
        edge.now_ms = 9_999;
        assert_eq!(qualify(&summary, &edge).unwrap_err(), Refusal::ClockInvalid);
    }

    #[test]
    fn qualification_refuses_single_line_manual_preferred_and_non_same_profile() {
        let platform = "bilibili";
        let (mut groups, actual) = two_line_groups(platform);

        // 单线：选择器仍只能拿到原线，不提前。
        let single_groups = vec![groups[0].clone()];
        let single_summary = summary_for(
            platform,
            &single_groups,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        let single_selection = demoted_after_disconnect(&single_summary, platform, 10_000);
        let ctx = context(
            &single_summary,
            &single_selection,
            11_000,
            default_prefs(),
            None,
        );
        assert_eq!(
            qualify(&single_summary, &ctx).unwrap_err(),
            Refusal::SameLine
        );

        // 手选线路首次未录稳仍优先原线，不绕过原流程。
        let manual_summary = summary_for(
            platform,
            &groups,
            &actual,
            "A",
            default_prefs(),
            Some("A"),
            10_000,
        );
        let mut retry = huya_retry::SessionRetry::new(manual_summary.egress_key);
        retry.note_selection_exit(
            "A",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            true,
            10_000,
        );
        let manual_selection =
            selection_from(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv, 11_000);
        let ctx = context(
            &manual_summary,
            &manual_selection,
            11_000,
            default_prefs(),
            Some("A"),
        );
        assert_eq!(
            qualify(&manual_summary, &ctx).unwrap_err(),
            Refusal::SameLine
        );

        // 备线格式/编码/档位不同都不能提前。
        for (backup, expected) in [
            (
                candidate(
                    "b",
                    10_000,
                    None,
                    Codec::H264,
                    StreamFormat::Hls,
                    "https://b.example/x.m3u8",
                ),
                Refusal::ProfileChanged,
            ),
            (
                candidate(
                    "b",
                    10_000,
                    None,
                    Codec::H265,
                    StreamFormat::Flv,
                    "https://b.example/x.flv",
                ),
                Refusal::ProfileChanged,
            ),
            (
                candidate(
                    "b",
                    400,
                    None,
                    Codec::H264,
                    StreamFormat::Flv,
                    "https://b.example/x.flv",
                ),
                Refusal::ProfileChanged,
            ),
        ] {
            groups[1] = group("B", 1, vec![backup]);
            let summary = summary_for(
                platform,
                &groups,
                &actual,
                "A",
                default_prefs(),
                None,
                10_000,
            );
            // 第二次同线未录稳才允许按原选择器降到下一档。
            let mut retry = huya_retry::SessionRetry::new(summary.egress_key);
            retry.note_selection_exit(
                "A",
                10_000,
                Some(Codec::H264),
                StreamFormat::Flv,
                false,
                10_000,
            );
            retry.note_selection_exit(
                "A",
                10_000,
                Some(Codec::H264),
                StreamFormat::Flv,
                false,
                10_100,
            );
            let selection =
                selection_from(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv, 11_000);
            let ctx = context(&summary, &selection, 11_000, default_prefs(), None);
            assert_eq!(
                qualify(&summary, &ctx).unwrap_err(),
                expected,
                "备线异档/异格式/异编码不得提前"
            );
        }

        // 抖音 FLV 与 HLS 两组不能互相认定为同格式备线。
        let douyin_groups = vec![
            group(
                "FLV",
                0,
                vec![candidate(
                    "flv",
                    10_000,
                    None,
                    Codec::H264,
                    StreamFormat::Flv,
                    "https://a.example/a.flv",
                )],
            ),
            group(
                "HLS",
                1,
                vec![candidate(
                    "hls",
                    10_000,
                    None,
                    Codec::H264,
                    StreamFormat::Hls,
                    "https://b.example/b.m3u8",
                )],
            ),
        ];
        let douyin_actual = douyin_groups[0].candidates[0].clone();
        let douyin_summary = summary_for(
            "douyin",
            &douyin_groups,
            &douyin_actual,
            "FLV",
            default_prefs(),
            None,
            10_000,
        );
        let selection = demoted_after_disconnect(&douyin_summary, "douyin", 10_000);
        let ctx = context(&douyin_summary, &selection, 11_000, default_prefs(), None);
        assert_eq!(
            qualify(&douyin_summary, &ctx).unwrap_err(),
            Refusal::ProfileChanged
        );

        // 斗鱼/虎牙同一 CDN 的不同显示别名不是备用线路。
        let douyu_groups = vec![
            group(
                "显示一",
                0,
                vec![candidate(
                    "one",
                    10_000,
                    Some("same-cdn"),
                    Codec::H264,
                    StreamFormat::Flv,
                    "https://a.example/a.flv",
                )],
            ),
            group(
                "显示二",
                1,
                vec![candidate(
                    "two",
                    10_000,
                    Some("same-cdn"),
                    Codec::H264,
                    StreamFormat::Flv,
                    "https://b.example/b.flv",
                )],
            ),
        ];
        let douyu_actual = douyu_groups[0].candidates[0].clone();
        let douyu_summary = summary_for(
            "douyu",
            &douyu_groups,
            &douyu_actual,
            "显示一",
            default_prefs(),
            None,
            10_000,
        );
        let mut retry = huya_retry::SessionRetry::new(douyu_summary.egress_key);
        retry.note_selection_exit(
            "cdn:same-cdn",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            10_000,
        );
        let selection =
            selection_from(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv, 11_000);
        let ctx = context(&douyu_summary, &selection, 11_000, default_prefs(), None);
        assert_eq!(
            qualify(&douyu_summary, &ctx).unwrap_err(),
            Refusal::SameLine
        );
    }

    #[test]
    fn backup_failure_demotion_restriction_and_unverifiable_candidate_refuse() {
        let platform = "bilibili";
        let (groups, actual) = two_line_groups(platform);
        // 只保留备线 B，并在断流前已被失败降权：仍返回降权候选时不能提前。
        let demoted_plan = vec![groups[1].clone()];
        let summary = summary_for(
            platform,
            &demoted_plan,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        let mut retry = huya_retry::SessionRetry::new(summary.egress_key);
        retry.note_selection_exit(
            "B",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            10_000,
        );
        let selection =
            selection_from(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv, 11_000);
        let ctx = context(&summary, &selection, 11_000, default_prefs(), None);
        assert_eq!(qualify(&summary, &ctx).unwrap_err(), Refusal::Demoted);

        // 无法解析目标主机/端口或候选非 HTTP(S)：无法核实目标限制，照常等待。
        let bad_groups = vec![group(
            "B",
            1,
            vec![candidate(
                "bad",
                10_000,
                None,
                Codec::H264,
                StreamFormat::Flv,
                "not a url",
            )],
        )];
        let bad_summary = summary_for(
            platform,
            &bad_groups,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        let selection = selection_from(
            &huya_retry::SessionRetry::new(bad_summary.egress_key),
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            11_000,
        );
        let ctx = context(&bad_summary, &selection, 11_000, default_prefs(), None);
        assert_eq!(
            qualify(&bad_summary, &ctx).unwrap_err(),
            Refusal::Unverifiable
        );

        // 没有可用备选时明确拒绝。
        let empty_summary = summary_for(platform, &[], &actual, "A", default_prefs(), None, 10_000);
        let selection = selection_from(
            &huya_retry::SessionRetry::new(empty_summary.egress_key),
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            11_000,
        );
        let ctx = context(&empty_summary, &selection, 11_000, default_prefs(), None);
        assert_eq!(
            qualify(&empty_summary, &ctx).unwrap_err(),
            Refusal::NoBackup
        );
        // route_ready 为 false 时即使选择器合格也不放行。
        let summary = summary_for(
            platform,
            &groups,
            &actual,
            "A",
            default_prefs(),
            None,
            10_000,
        );
        let selection = demoted_after_disconnect(&summary, platform, 10_000);
        let mut ctx = context(&summary, &selection, 11_000, default_prefs(), None);
        ctx.route_ready = false;
        assert_eq!(
            qualify(&summary, &ctx).unwrap_err(),
            Refusal::RouteUnavailable
        );
    }

    #[test]
    fn configuration_counterexamples_revoke_early_qualification() {
        let platform = "bilibili";
        let (groups, actual) = two_line_groups(platform);
        let base_prefs = default_prefs();
        let summary = summary_for(
            platform,
            &groups,
            &actual,
            "A",
            base_prefs,
            Some("line-a"),
            10_000,
        );
        let selection = demoted_after_disconnect(&summary, platform, 10_000);

        type Modification = Box<dyn Fn(&mut QualifyContext<'_>)>;
        let cases: Vec<(&str, Refusal, Modification)> = vec![
            (
                "目标画质变了",
                Refusal::ConfigChanged,
                Box::new(|ctx| ctx.current_prefs.qn = 400),
            ),
            (
                "编码偏好变了",
                Refusal::ConfigChanged,
                Box::new(|ctx| ctx.current_prefs.codec = Some(Codec::H265)),
            ),
            (
                "来源格式偏好变了",
                Refusal::ConfigChanged,
                Box::new(|ctx| ctx.current_prefs.format = Some(StreamFormat::Hls)),
            ),
            (
                "手选线路变了",
                Refusal::ConfigChanged,
                Box::new(|ctx| ctx.current_preferred_line = Some("line-b")),
            ),
            (
                "凭据代次变了",
                Refusal::ConfigChanged,
                Box::new(|ctx| ctx.credential_generation += 1),
            ),
            (
                "平台变了",
                Refusal::PlatformChanged,
                Box::new(|ctx| ctx.platform = "douyin"),
            ),
            (
                "场次变了",
                Refusal::SceneChanged,
                Box::new(|ctx| ctx.live_started_at = Some(101)),
            ),
            (
                "已非首次普通断流",
                Refusal::NotFirst,
                Box::new(|ctx| ctx.restarts = 1),
            ),
            (
                "不是普通意外断流",
                Refusal::NotOrdinary,
                Box::new(|ctx| ctx.ordinary_disconnect = false),
            ),
            (
                "尚未确认有效媒体",
                Refusal::NoConfirmedMedia,
                Box::new(|ctx| ctx.confirmed_media = false),
            ),
            (
                "存在尚未提交的接管变化",
                Refusal::PendingChange,
                Box::new(|ctx| ctx.pending_changes = true),
            ),
            (
                "进程序号已变化",
                Refusal::StaleProcess,
                Box::new(|ctx| ctx.process_seq += 1),
            ),
            (
                "实际档位不一致",
                Refusal::ProfileChanged,
                Box::new(|ctx| ctx.active_qn = 400),
            ),
            (
                "实际编码不一致",
                Refusal::ProfileChanged,
                Box::new(|ctx| ctx.active_codec = Some(Codec::H265)),
            ),
        ];
        for (name, expected, mutate) in cases {
            let mut ctx = context(&summary, &selection, 11_000, base_prefs, Some("line-a"));
            mutate(&mut ctx);
            assert_eq!(
                qualify(&summary, &ctx).unwrap_err(),
                expected,
                "{name} 必须撤销提前资格"
            );
        }
    }

    #[test]
    fn timing_shortens_only_first_to_one_second_and_falls_back_to_remaining_three() {
        let first = BackoffTiming::new(Duration::from_secs(3), 1_000);
        assert_eq!(first.early_wait_ms(1_000), 1_000);
        assert_eq!(first.early_wait_ms(1_500), 500);
        assert_eq!(first.early_wait_ms(2_000), 0);
        assert_eq!(first.remaining_ms(1_000), 3_000);
        // 提前取流后发现候选变化：只等原 3 秒剩余部分，不能重开完整 3 秒。
        assert_eq!(first.remaining_ms(2_000), 2_000);
        assert_eq!(first.remaining_ms(3_999), 1);
        assert_eq!(first.remaining_ms(4_000), 0);
        assert_eq!(first.remaining_ms(9_000), 0);
        assert!(first.is_early(3_999));
        assert!(!first.is_early(4_000));

        // 原 3/6/12 秒表与重建类别保护保持不变。
        let restart = RespawnSpec::restart(true, true);
        let ordinary = RespawnSpec::restart_ordinary(true, true);
        assert!(!restart.early_retry);
        assert!(ordinary.early_retry);
        for (restarts, secs) in [(0, 3), (1, 6), (2, 12), (3, 12)] {
            assert_eq!(
                respawn_backoff(&restart, restarts),
                Some(Duration::from_secs(secs))
            );
            assert_eq!(
                respawn_backoff(&ordinary, restarts),
                Some(Duration::from_secs(secs))
            );
        }
        assert_eq!(respawn_backoff(&RespawnSpec::resume(true), 0), None);
        let second = BackoffTiming::new(Duration::from_secs(6), 1_000);
        assert_eq!(second.remaining_ms(1_000), 6_000);
        let third = BackoffTiming::new(Duration::from_secs(12), 1_000);
        assert_eq!(third.remaining_ms(1_000), 12_000);
    }

    #[test]
    fn metrics_count_qualification_reconfirm_launch_resume_reject_and_segment_separately() {
        let metrics = Metrics::default();
        metrics.note_qualified();
        metrics.note_reconfirmed();
        metrics.note_reconfirmed();
        metrics.note_early_launched();
        metrics.note_resumed();
        metrics.note_rejected();
        metrics.note_rejected();
        metrics.note_rejected();
        metrics.note_new_segment();
        assert_eq!(
            metrics.snapshot(),
            MetricSnapshot {
                qualified: 1,
                reconfirmed: 2,
                early_launched: 1,
                resumed: 1,
                rejected: 3,
                new_segment: 1,
            }
        );
    }

    #[test]
    fn snapshot_selector_matches_original_selector_ordering() {
        let platform = "huya";
        let groups = vec![
            group(
                "A",
                0,
                vec![
                    candidate(
                        "a-flv",
                        10_000,
                        Some("cdn-a"),
                        Codec::H264,
                        StreamFormat::Flv,
                        "https://a.example/a.flv",
                    ),
                    candidate(
                        "a-low",
                        400,
                        Some("cdn-a"),
                        Codec::H264,
                        StreamFormat::Flv,
                        "https://a.example/low.flv",
                    ),
                ],
            ),
            group(
                "B",
                1,
                vec![
                    candidate(
                        "b-h265",
                        10_000,
                        Some("cdn-b"),
                        Codec::H265,
                        StreamFormat::Flv,
                        "https://b.example/b.flv",
                    ),
                    candidate(
                        "b-flv",
                        10_000,
                        Some("cdn-b"),
                        Codec::H264,
                        StreamFormat::Flv,
                        "https://b.example/b2.flv",
                    ),
                ],
            ),
        ];
        let qs = qualities();
        let pf = prefs(10_000, Some(Codec::H264), Some(StreamFormat::Flv));
        let summary = summary_for(
            platform,
            &groups,
            &groups[0].candidates[0],
            "A",
            pf,
            None,
            10_000,
        );
        let mut retry = huya_retry::SessionRetry::new(summary.egress_key);
        retry.note_selection_exit(
            "cdn:a",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            10_000,
        );
        let selection =
            selection_from(&retry, 10_000, Some(Codec::H264), StreamFormat::Flv, 11_000);
        let context = Some((&selection, summary.egress_key));
        let tried = [(10_000u32, "cdn:b".to_string())];
        let real = selection::choose_for_run(platform, &groups, &qs, None, pf, context, &tried)
            .expect("原选择器应选出候选");
        let snap =
            selection::choose_snapshot(platform, &summary.plan, &qs, None, pf, context, &tried)
                .expect("快照选择器应选出候选");
        assert_eq!(snap.0.id, real.0.id);
        assert_eq!(snap.1.name, real.1.name);
    }

    #[tokio::test]
    async fn recorder_qualification_reads_latest_settings_and_revokes_on_config_change() {
        let rec = test_recorder("early-gate-recorder");
        assert_eq!(rec.early_retry_metrics(), MetricSnapshot::default());
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        rec.db
            .exec_batch_for_test(
                "INSERT INTO room(id,platform,room_key,canonical_url,title,host_name,is_live,started_at,\
                 auto_record,monitor_paused,created_at,updated_at) \
                 VALUES('r1','bilibili','1','https://live.bilibili.com/1','标题','主播',1,100,1,0,1,1);",
            )
            .unwrap();
        let room = rec.db.get_room("r1").unwrap().unwrap();
        let (_, _, prefs, _, _) = rec.effective_start_settings(&room);
        let platform = "bilibili";
        let route = crate::proxy::manager()
            .route(platform, Purpose::Media, None)
            .unwrap();
        let (groups, actual) = two_line_groups(platform);
        let summary = capture_summary(
            platform,
            &groups,
            &qualities(),
            &route,
            crate::credential::generation(platform),
            &actual,
            "A",
            prefs,
            room.record_line.as_deref(),
            Some(100),
            None,
            1,
            rec.mono_now_ms(),
        );
        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.platform = platform.into();
        active.qn = 10_000;
        active.codec = Some(Codec::H264);
        active.format = StreamFormat::Flv;
        active.recording.line = "A".into();
        active.recording.quality = "原画".into();
        active.target_qn = prefs.qn;
        active.plan_qn = prefs.qn;
        active.prefs = prefs;
        active.backup_summary = Some(summary);
        // 用真实路由出口构造线路记忆，模拟自动模式刚断开的原线降权。
        active.retry = huya_retry::SessionRetry::new(super::route_egress_key(&route));
        active.retry.note_selection_exit(
            "A",
            10_000,
            Some(Codec::H264),
            StreamFormat::Flv,
            false,
            rec.mono_now_ms(),
        );
        let selection = LineSelection::snapshot(&active, rec.mono_now_ms());
        let snapshot = RespawnSnapshot::capture(&active).unwrap();
        rec.inner.lock().unwrap().insert("r1".into(), active);
        let broker = StreamBroker::new();
        let reference = crate::monitor::room_ref(&room);
        assert!(rec
            .early_respawn_selection_if_current("r1", "s1", &snapshot)
            .is_some());
        let qualified = rec
            .qualify_early_respawn(&broker, "r1", &reference, &room, &snapshot, &selection)
            .expect("当前设置、出口与选择器均符合时应取得提前资格");
        assert_eq!(qualified.identity.line_id, "B");
        rec.db.set_quality("r1", Some(400), None).unwrap();
        let latest = rec.db.get_room("r1").unwrap().unwrap();
        assert_eq!(
            rec.qualify_early_respawn(&broker, "r1", &reference, &latest, &snapshot, &selection)
                .unwrap_err(),
            Refusal::ConfigChanged,
            "等待期间用户修改目标画质必须撤销提前资格"
        );
        // 进程序号变化/停录撤销资格。
        rec.inner.lock().unwrap().get_mut("r1").unwrap().process_seq += 1;
        assert!(rec
            .early_respawn_selection_if_current("r1", "s1", &snapshot)
            .is_none());
        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        active.stop_reason = Some("stopped".into());
        stop_test_active(&mut active).await;
    }
}
