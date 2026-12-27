use super::*;
use crate::platform::{self, PlatformError};

/// 录制线路菜单预览：与正式开录同一套画质/线路/编码/格式规则，但不带续录上下文，
/// 不读取上次连接的临时降权，也不检查实际网络权限与失败地址。
pub(crate) fn menu_candidate<'a>(
    platform: &str,
    group: &'a StreamGroup,
    qualities: &[omnirec_ipc::QualityInfo],
    prefs: StreamPrefs,
) -> Option<&'a StreamCandidate> {
    selection::choose(
        platform,
        std::slice::from_ref(group),
        qualities,
        None,
        prefs,
        None,
    )
    .map(|x| x.0)
}

/// 菜单明确不可录的原因短码；None 表示可用，或缺少证据（没有地址/仍待确认）。
pub(crate) fn menu_unavailable_reason(
    platform: &str,
    group: &StreamGroup,
    qualities: &[omnirec_ipc::QualityInfo],
    prefs: StreamPrefs,
) -> Option<&'static str> {
    if menu_candidate(platform, group, qualities, prefs).is_some() {
        return None;
    }
    let with_url: Vec<&StreamCandidate> = group
        .candidates
        .iter()
        .filter(|candidate| {
            candidate
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
        })
        .collect();
    if with_url.is_empty() {
        return None;
    }
    if with_url
        .iter()
        .all(|candidate| candidate.codec == Some(Codec::Av1))
    {
        return Some("av1_only");
    }
    if with_url
        .iter()
        .all(|candidate| matches!(candidate.codec, Some(Codec::Av1 | Codec::Aac)))
    {
        return Some("codec_unsupported");
    }
    if with_url.iter().all(|candidate| {
        matches!(
            candidate.format,
            StreamFormat::Dash | StreamFormat::AudioOnly
        )
    }) {
        return Some("format_unsupported");
    }
    if with_url
        .iter()
        .all(|candidate| selection::candidate_usable(candidate))
    {
        return Some("quality_unsupported");
    }
    Some("no_compatible")
}

fn plan_error(error: PlatformError) -> AcquireOutcome {
    match error {
        PlatformError::Proxy(blocked) => blocked_outcome(&blocked),
        PlatformError::StreamNotReady(message) => AcquireOutcome::StreamNotReady { message },
        err => AcquireOutcome::Failed(err.into()),
    }
}

/// 提前重取选中候选变化时，保留同一轮仍有效的计划与候选预算，交调用方等满原退避剩余。
pub(super) struct RespawnResume {
    pub(super) routed: crate::broker::RoutedPlan,
    pub(super) candidates: crate::broker::MediaCandidateRun,
}

/// 续录（含首次提前重试）的取流结果；Deferred 只会在提前门禁发现选线变化时出现。
pub(super) enum RespawnAcquireOutcome {
    Ready(Box<AcquiredMedia>),
    Deferred(Box<RespawnResume>),
    Blocked {
        kind: WaitKind,
        code: &'static str,
        message: String,
    },
    Transient {
        code: &'static str,
        message: String,
    },
    StreamNotReady {
        message: String,
    },
    Failed(AppError),
}

impl From<AcquireOutcome> for RespawnAcquireOutcome {
    fn from(outcome: AcquireOutcome) -> Self {
        match outcome {
            AcquireOutcome::Ready(acquired) => Self::Ready(acquired),
            AcquireOutcome::Blocked {
                kind,
                code,
                message,
            } => Self::Blocked {
                kind,
                code,
                message,
            },
            AcquireOutcome::Transient { code, message } => Self::Transient { code, message },
            AcquireOutcome::StreamNotReady { message } => Self::StreamNotReady { message },
            AcquireOutcome::Failed(err) => Self::Failed(err),
        }
    }
}

enum AcquireFlow {
    Outcome(AcquireOutcome),
    Deferred(Box<RespawnResume>),
}

impl AcquireFlow {
    fn into_outcome(self) -> AcquireOutcome {
        match self {
            Self::Outcome(outcome) => outcome,
            Self::Deferred(_) => unreachable!("deferred only applies to early respawn acquisition"),
        }
    }

    fn into_respawn_outcome(self) -> RespawnAcquireOutcome {
        match self {
            Self::Outcome(outcome) => outcome.into(),
            Self::Deferred(resume) => RespawnAcquireOutcome::Deferred(resume),
        }
    }
}

#[derive(Clone)]
struct EarlyExpected {
    line_id: String,
    qn: u32,
    codec: Option<Codec>,
    format: StreamFormat,
}

impl From<&early_retry::BackupIdentity> for EarlyExpected {
    fn from(identity: &early_retry::BackupIdentity) -> Self {
        Self {
            line_id: identity.line_id.clone(),
            qn: identity.qn,
            codec: identity.codec,
            format: identity.format,
        }
    }
}

/// 单次取流：broker.media_plan → 选候选 → proxy::media::prepare；失败时保留结构化原因。
///
/// `resume` 仅承载同一份已成功取到的 `RoutedPlan` 及其候选预算：实际起播失败后继续试
/// 同计划剩余候选时由调用方放回，下一轮优先 take；否则重新取流并创建新 run。
#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_restore(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    recorder: &super::Recorder,
) -> AcquireOutcome {
    // 主动检查沿用同房最近的坏线记录和上次实际录制格式。取流期间不持有录制锁。
    let selection = recorder
        .inner
        .lock()
        .expect("录制状态被污染")
        .get(room_id)
        .map(|active| LineSelection::snapshot(active, recorder.mono_now_ms()));
    acquire_flow(
        broker,
        room_id,
        reference,
        line,
        prefs,
        true,
        false,
        None,
        selection.as_ref(),
        true,
        false,
        Some(recorder),
        None,
        None,
    )
    .await
    .into_outcome()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_media_once(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    fresh: bool,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
) -> AcquireOutcome {
    acquire_media_once_for_scene(
        broker, room_id, reference, line, prefs, fresh, resume, selection, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_media_once_for_scene(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    fresh: bool,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
    room_started_at: Option<i64>,
) -> AcquireOutcome {
    acquire_flow(
        broker,
        room_id,
        reference,
        line,
        prefs,
        fresh,
        fresh,
        resume,
        selection,
        false,
        false,
        None,
        None,
        room_started_at,
    )
    .await
    .into_outcome()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_media_once_with_clock(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    fresh: bool,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
    clock: Option<&super::Recorder>,
) -> AcquireOutcome {
    let started_at = active_started_at(clock, room_id);
    acquire_flow(
        broker, room_id, reference, line, prefs, fresh, fresh, resume, selection, false, false,
        clock, None, started_at,
    )
    .await
    .into_outcome()
}

/// 新场首次/补试取流：走录制场次计划；重新取地址不等于允许跳过网络冷却。
#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_scene_media_once(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    refetch: bool,
    bypass_network_cooldown: bool,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
    room_started_at: Option<i64>,
) -> AcquireOutcome {
    acquire_flow(
        broker,
        room_id,
        reference,
        line,
        prefs,
        refetch,
        bypass_network_cooldown,
        resume,
        selection,
        false,
        true,
        None,
        None,
        room_started_at,
    )
    .await
    .into_outcome()
}

/// 首次提前重试的正式取流：走最新计划与原有单轮候选预算，但请求失败退避不被
/// 普通重取的 fresh 选项绕过；选线器若改选其他线路或档位，返回 Deferred 保留
/// 当前计划与候选记录，由调用方等满原 3 秒的剩余时间后继续。
#[allow(clippy::too_many_arguments)]
pub(super) async fn acquire_media_early_once_with_clock(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
    expected: &early_retry::BackupIdentity,
    clock: Option<&super::Recorder>,
) -> RespawnAcquireOutcome {
    let expected = EarlyExpected::from(expected);
    let started_at = active_started_at(clock, room_id);
    acquire_flow(
        broker,
        room_id,
        reference,
        line,
        prefs,
        true,
        false,
        resume,
        selection,
        false,
        false,
        clock,
        Some(&expected),
        started_at,
    )
    .await
    .into_respawn_outcome()
}

fn active_started_at(clock: Option<&super::Recorder>, room_id: &str) -> Option<i64> {
    clock.and_then(|rec| {
        rec.inner
            .lock()
            .ok()
            .and_then(|map| map.get(room_id).and_then(|active| active.live_started_at))
    })
}

#[allow(clippy::too_many_arguments)]
async fn acquire_flow(
    broker: &StreamBroker,
    room_id: &str,
    reference: &crate::platform::RoomRef,
    line: Option<&str>,
    prefs: StreamPrefs,
    refetch: bool,
    skip_network_cooldown: bool,
    resume: Option<(crate::broker::RoutedPlan, crate::broker::MediaCandidateRun)>,
    selection: Option<&LineSelection>,
    restore: bool,
    scene_plan: bool,
    clock: Option<&super::Recorder>,
    early: Option<&EarlyExpected>,
    room_started_at: Option<i64>,
) -> AcquireFlow {
    if let Some(err) = broker.recording_backoff(room_id) {
        return AcquireFlow::Outcome(AcquireOutcome::Failed(err.into()));
    }
    let early_cooldown = early.is_some();
    let plan = |qn, refetch: bool| {
        platform::for_recording(crate::proxy::notice::with_rooms(
            vec![room_id.to_string()],
            async move {
                if restore {
                    broker.restore_plan(reference, qn).await
                } else if scene_plan {
                    broker
                        .media_plan_scene(reference, qn, refetch, skip_network_cooldown)
                        .await
                } else if early_cooldown && refetch {
                    broker.media_plan_early(reference, qn).await
                } else {
                    broker.media_plan(reference, qn, refetch).await
                }
            },
        ))
    };
    let (mut routed, mut candidates) = match resume {
        Some((previous, mut run)) => {
            run.reselect();
            if refetch && run.target != Some(prefs.qn) {
                match tokio::time::timeout_at(run.deadline(), plan(prefs.qn, true)).await {
                    Ok(Ok(routed)) => (routed, run),
                    Ok(Err(PlatformError::StreamNotReady(message))) => {
                        // 重新选择画质或补档失败不能额外获得整轮开录预算。
                        return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                            message,
                        )));
                    }
                    Ok(Err(err)) => return AcquireFlow::Outcome(plan_error(err)),
                    Err(_) => {
                        return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                            "重新选择画质超时".into(),
                        )));
                    }
                }
            } else {
                (previous, run)
            }
        }
        None => match plan(prefs.qn, refetch).await {
            Ok(routed) => (routed, crate::broker::MediaCandidateRun::new()),
            Err(err) => return AcquireFlow::Outcome(plan_error(err)),
        },
    };
    candidates.target = Some(prefs.qn);
    let platform = reference.platform.as_str();
    let mut supplement_failed = false;
    let mut last_prepare_timeout: Option<AppError> = None;

    loop {
        // 到期判断按真正选线时刻核对，不能把退避前快照里的时间一直用到取流完成。
        let refreshed_selection = match (selection, clock) {
            (Some(snapshot), Some(recorder)) => Some(LineSelection {
                lines: snapshot.lines.clone(),
                profile: snapshot.profile,
                now_ms: recorder.mono_now_ms(),
            }),
            _ => None,
        };
        let selection_now = refreshed_selection.as_ref().or(selection);
        let context = selection_now.map(|s| (s, route_egress_key(&routed.route)));
        // 有些适配器一轮只给一个档的地址。只在实际需要时补取，并共享同一个截止和 URL 集合。
        let available = candidates.available(&routed.groups);
        let picked = selection::choose_for_run(
            platform,
            &available,
            &routed.qualities,
            line,
            prefs,
            context,
            &candidates.recording_lines,
        );
        if let Some(expected) = early {
            let matches = picked.is_some_and(|(candidate, group)| {
                crate::platform::line_id(platform, group, candidate) == expected.line_id
                    && candidate_qn(candidate) == expected.qn
                    && candidate.codec == expected.codec
                    && candidate.format == expected.format
                    && !selection::demoted(platform, group, candidate, context)
            });
            if !matches {
                return AcquireFlow::Deferred(Box::new(RespawnResume { routed, candidates }));
            }
        }
        let selected = picked.map(|v| candidate_qn(v.0));
        let unstable = picked.is_some_and(|(c, g)| {
            selection::demoted(platform, g, c, context)
                && selection::should_try_lower(candidate_qn(c), context)
        });
        let above = selected.is_some_and(|qn| {
            !matches!(prefs.qn, 0 | 40000)
                && platform::compare_quality(platform, &routed.qualities, qn, prefs.qn)
                    .is_some_and(|v| v.is_gt())
        });
        if !restore
            && !supplement_failed
            && (above || candidates.can_supplement())
            && (unstable || selected.is_none() || above)
        {
            let base = if unstable {
                selected.unwrap_or(prefs.qn)
            } else {
                prefs.qn
            };
            let mut targets = selection::lower_targets(platform, &routed.qualities, base);
            if !matches!(prefs.qn, 0 | 40000) && !unstable {
                let mut higher: Vec<_> = routed
                    .qualities
                    .iter()
                    .filter_map(|q| {
                        (q.available
                            && platform::allowed_quality(
                                platform,
                                &routed.qualities,
                                prefs.qn,
                                q.qn,
                            )
                            && platform::compare_quality(
                                platform,
                                &routed.qualities,
                                q.qn,
                                prefs.qn,
                            )
                            .is_some_and(|v| v.is_gt())
                            && selected.is_none_or(|sel| {
                                platform::compare_quality(platform, &routed.qualities, q.qn, sel)
                                    .is_some_and(|v| v.is_lt())
                            }))
                        .then_some(q.qn)
                    })
                    .collect();
                higher.reverse();
                targets.extend(higher);
            }
            if let Some(qn) = targets.into_iter().find(|qn| {
                *qn != prefs.qn
                    && !candidates.supplemental.contains(qn)
                    && !routed
                        .groups
                        .iter()
                        .flat_map(|g| &g.candidates)
                        .any(|c| candidate_qn(c) == *qn)
            }) {
                if !candidates.can_supplement() {
                    // 还有未核实的低档或更接近目标的档位，不能以次数用尽证明只剩高档。
                    return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                        crate::i18n::text(
                            "本轮未能确认可用画质，暂不使用更高档",
                            "Could not confirm the available qualities. Skipping the higher tier for now.",
                        )
                        .to_string(),
                    )));
                }
                candidates.supplemental.push(qn);
                if let Some(err) = broker.recording_backoff(room_id) {
                    return AcquireFlow::Outcome(AcquireOutcome::Failed(err.into()));
                }
                match tokio::time::timeout_at(candidates.deadline(), plan(qn, false)).await {
                    Ok(Ok(next)) => {
                        if !routed.current()
                            || !next.current()
                            || route_egress_key(&routed.route) != route_egress_key(&next.route)
                        {
                            return AcquireFlow::Outcome(AcquireOutcome::Transient {
                                code: "proxy_stale",
                                message: "取流出口已变更".into(),
                            });
                        }
                        Arc::make_mut(&mut routed.plan)
                            .groups
                            .extend(next.groups.iter().cloned());
                        candidates.reselect();
                        continue;
                    }
                    Ok(Err(PlatformError::Network(_) | PlatformError::Parse(_)))
                        if unstable && !above =>
                    {
                        // 低档补取没有成功，原档仍可作为唯一候选。不能据此判定目标缺档而升档。
                        supplement_failed = true;
                        continue;
                    }
                    Ok(Err(PlatformError::StreamNotReady(_)))
                        if selected.is_some() || (unstable && !above) =>
                    {
                        // 目标档位暂未生成地址时，已有候选仍可继续；不能把补取空结果升级成整轮未就绪。
                        supplement_failed = true;
                        continue;
                    }
                    Ok(Err(PlatformError::StreamNotReady(message))) => {
                        // 重新选择画质或补档失败不能额外获得整轮开录预算。
                        return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                            message,
                        )));
                    }
                    Ok(Err(err)) => return AcquireFlow::Outcome(plan_error(err)),
                    Err(_) => {
                        return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                            "补取画质超时".into(),
                        )));
                    }
                }
            }
        }
        if restore && !matches!(prefs.qn, 0 | 40000) && selected != Some(prefs.qn) {
            return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(
                "目标画质尚未恢复".into(),
            )));
        }
        let rooms = vec![room_id.to_string()];
        let picked_group_for_share = picked.map(|(_, g)| g.clone());
        let mut choice = picked.map(|(c, g)| {
            candidates
                .recording_lines
                .push((candidate_qn(c), platform::line_id(platform, g, c)));
            (c.clone(), g.clone())
        });
        let share_routed = &routed;
        let prepared = candidates
            .prepare_next(
                &routed,
                |_| choice.take(),
                |candidate| {
                    let rooms = rooms.clone();
                    let route = &share_routed.route;
                    let picked_group_for_share = picked_group_for_share.clone();
                    async move {
                        // 每次候选准备都保留房间归属，使拒绝/不兼容记账进入正确的通知上下文。
                        crate::proxy::notice::with_rooms(rooms, async {
                            let can_share = !restore
                                && matches!(
                                    candidate.format,
                                    StreamFormat::Flv | StreamFormat::Hls
                                );
                            if can_share {
                                if let Some(group) = picked_group_for_share.as_ref() {
                                    let share_ctx = broker.share_context(
                                        room_id,
                                        reference,
                                        room_started_at,
                                        group,
                                        &candidate,
                                        share_routed,
                                        crate::proxy::media::share::ShareRole::Recorder,
                                        false,
                                    );
                                    let prepared = match tokio::time::timeout(
                                        crate::broker::SHARE_PREPARE_TIMEOUT,
                                        crate::proxy::media::prepare_shared(
                                            route,
                                            &candidate,
                                            share_ctx,
                                            |status, delay| {
                                                broker.note_recording_rejection(
                                                    room_id, status, delay,
                                                )
                                            },
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(result) => result,
                                        Err(_) => {
                                            Err(crate::broker::media_candidate_timeout_error())
                                        }
                                    };
                                    if let Some(err) = broker.recording_backoff(room_id) {
                                        return Err(err.into());
                                    }
                                    match prepared {
                                        Ok(media) => return Ok(media),
                                        Err(AppError::Platform {
                                            code: "media_incompatible",
                                            ..
                                        }) if route.endpoint.is_none() => {
                                            // 仅普通直连允许策略不兼容时回退原始直连 FFmpeg；代理路径绝不绕过策略。
                                            tracing::info!(
                                                target: "omnirec_lib::stream_share",
                                                room_id,
                                                platform = %reference.platform,
                                                reason = "policy_incompatible",
                                                "录制共享未通过直连策略，回退独立直连路径"
                                            );
                                            return crate::proxy::media::prepare(route, &candidate)
                                                .await;
                                        }
                                        Err(err) => return Err(err),
                                    }
                                }
                            }
                            if route.endpoint.is_some() {
                                let prepared = crate::proxy::media::prepare_with_rejection(
                                    route,
                                    &candidate,
                                    |status, delay| {
                                        broker.note_recording_rejection(room_id, status, delay)
                                    },
                                )
                                .await;
                                if let Some(err) = broker.recording_backoff(room_id) {
                                    return Err(err.into());
                                }
                                prepared
                            } else {
                                crate::proxy::media::prepare(route, &candidate).await
                            }
                        })
                        .await
                    }
                },
            )
            .await;
        if picked.is_some()
            && matches!(
                &prepared,
                Err(err) if crate::broker::should_retry_prepare_candidate(
                    Some(err.code()),
                    candidates.has_budget(),
                )
            )
        {
            if !routed.current() {
                return AcquireFlow::Outcome(AcquireOutcome::Transient {
                    code: "proxy_stale",
                    message: "取流线路已失效，需要重新取流".into(),
                });
            }
            if let Err(err) = prepared {
                if err.code() == "media_timeout" {
                    last_prepare_timeout = Some(err);
                } else {
                    candidates.record_start_failure(err.code());
                }
            }
            continue;
        }
        let prepared = match prepared {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                if let Some(timeout_err) = last_prepare_timeout.take() {
                    return AcquireFlow::Outcome(AcquireOutcome::Failed(timeout_err));
                }
                let message = if only_av1_available(&routed.groups) {
                    "当前直播只提供 AV1 编码，录制链路暂不支持 AV1".to_string()
                } else {
                    crate::i18n::text("没有符合录制设置的可用线路，请检查画质和视频类型（普通、HDR、杜比）","No compatible recording stream. Check the selected quality and video type (SDR, HDR or Dolby).").to_string()
                };
                return AcquireFlow::Outcome(AcquireOutcome::Failed(AppError::User(message)));
            }
            Err(AppError::Platform { code, message }) => {
                return AcquireFlow::Outcome(match proxy_code_class(code) {
                    CodeClass::Network => AcquireOutcome::Blocked {
                        kind: WaitKind::Network,
                        code,
                        message,
                    },
                    CodeClass::Repair => AcquireOutcome::Blocked {
                        kind: WaitKind::Repair,
                        code,
                        message,
                    },
                    CodeClass::Transient => AcquireOutcome::Transient { code, message },
                    CodeClass::Ordinary => {
                        AcquireOutcome::Failed(AppError::Platform { code, message })
                    }
                });
            }
            Err(err) => return AcquireFlow::Outcome(AcquireOutcome::Failed(err)),
        };
        let crate::broker::PreparedMediaCandidate {
            candidate,
            group,
            value: media,
        } = prepared;
        let group_name = group.name;
        if !routed.current() || !media.current() {
            return AcquireFlow::Outcome(AcquireOutcome::Transient {
                code: "proxy_stale",
                message: "取流线路已失效，需要重新取流".into(),
            });
        }
        return AcquireFlow::Outcome(AcquireOutcome::Ready(Box::new(AcquiredMedia {
            prefs,
            preferred_line: line.map(str::to_owned),
            candidates,
            routed,
            candidate,
            group_name,
            media,
        })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::StreamPlan;
    use crate::proxy::{Purpose, Route};
    use std::collections::BTreeMap;

    fn candidate(id: &str, qn: u32, codec: Codec, format: StreamFormat) -> StreamCandidate {
        StreamCandidate {
            id: id.to_string(),
            name: id.to_string(),
            weight: 1.0,
            format,
            codec: Some(codec),
            width: None,
            height: None,
            fps: None,
            bitrate_kbps: Some(2_000),
            url: Some(format!("https://{id}.example/live")),
            headers: BTreeMap::new(),
            attrs: BTreeMap::from([("qn".to_string(), qn.to_string())]),
        }
    }

    fn group(name: &str, priority: u32, candidate: StreamCandidate) -> StreamGroup {
        StreamGroup {
            name: name.to_string(),
            priority,
            candidates: vec![candidate],
        }
    }

    #[tokio::test]
    async fn early_candidate_change_defers_with_same_plan_and_round_budget() {
        let platform = "bilibili";
        let route = Route::new(platform, Purpose::Media, None, true, 1, None);
        let plan = StreamPlan {
            groups: vec![
                group(
                    "A",
                    0,
                    candidate("a", 10_000, Codec::H264, StreamFormat::Flv),
                ),
                group(
                    "B",
                    1,
                    candidate("b", 10_000, Codec::H264, StreamFormat::Flv),
                ),
            ],
            qualities: vec![omnirec_ipc::QualityInfo {
                qn: 10_000,
                label: "原画".into(),
                hint: None,
                available: true,
                codec: Some("h264".into()),
                ..Default::default()
            }],
        };
        let routed = crate::broker::RoutedPlan::for_test(plan, route);
        let prefs = StreamPrefs {
            qn: 10_000,
            codec: Some(Codec::H264),
            format: Some(StreamFormat::Flv),
        };
        let mut run = crate::broker::MediaCandidateRun::new();
        run.target = Some(prefs.qn);
        let expected = early_retry::BackupIdentity {
            line_id: "B".into(),
            group_name: "B".into(),
            qn: 10_000,
            codec: Some(Codec::H264),
            format: StreamFormat::Flv,
        };
        let reference = crate::platform::RoomRef {
            platform: platform.into(),
            room_key: "1".into(),
            canonical_url: String::new(),
            input: String::new(),
        };
        let broker = StreamBroker::new();
        let outcome = acquire_media_early_once_with_clock(
            &broker,
            "r1",
            &reference,
            None,
            prefs,
            Some((routed, run)),
            None,
            &expected,
            None,
        )
        .await;
        let RespawnAcquireOutcome::Deferred(resume) = outcome else {
            panic!("新计划改选 A 应退回原退避，而不是提前准备或重新取流");
        };
        assert_eq!(resume.routed.plan.groups.len(), 2);
        assert_eq!(resume.routed.plan.groups[0].name, "A");
        assert_eq!(resume.routed.plan.groups[1].name, "B");
        assert!(
            resume.candidates.has_budget(),
            "退回时继续沿用同一轮候选记录和预算"
        );
    }

    #[tokio::test]
    async fn recording_candidate_retry_handles_503_timeout_and_preserves_higher_priority_error() {
        // 不依赖进程全局 proxy::manager() 或 credential::generation()，避免并行单测修改导致 proxy_stale。
        let groups = vec![
            group("TX", 0, candidate("a", 400, Codec::H264, StreamFormat::Flv)),
            group("AL", 1, candidate("b", 400, Codec::H264, StreamFormat::Flv)),
        ];
        let mut run = crate::broker::MediaCandidateRun::new();
        run.target = Some(400);

        // 候选 A 返回 503 media_upstream 后同轮有预算允许切到 B；若无 B 则保留 media_upstream。
        let first = run
            .prepare_next_for_test(
                &groups,
                |groups| {
                    let g = groups.first()?;
                    let c = g.candidates.first()?;
                    Some((c.clone(), g.clone()))
                },
                |c| async move {
                    if c.id == "a" {
                        Err::<String, AppError>(AppError::Platform {
                            code: "media_upstream",
                            message: "503".into(),
                        })
                    } else {
                        Ok(c.id)
                    }
                },
            )
            .await;
        let Err(err_a) = first else {
            panic!("预期 A 返回 media_upstream");
        };
        assert!(crate::broker::should_retry_prepare_candidate(
            Some(err_a.code()),
            run.has_budget(),
        ));
        run.record_start_failure(err_a.code());

        let second = run
            .prepare_next_for_test(
                &groups,
                |groups| {
                    let g = groups.first()?;
                    let c = g.candidates.first()?;
                    Some((c.clone(), g.clone()))
                },
                |c| async move { Ok::<String, AppError>(c.id) },
            )
            .await
            .expect("B 应成功准备")
            .expect("应选出 B");
        assert_eq!(second.candidate.id, "b");

        // 仅单候选且报 proxy_restricted 后再遇 media_upstream -> 保持更高优先级 proxy_restricted。
        let mut run_single = crate::broker::MediaCandidateRun::new();
        run_single.target = Some(400);
        let single_groups = vec![group(
            "TX",
            0,
            candidate("a", 400, Codec::H264, StreamFormat::Flv),
        )];
        let _ = run_single
            .prepare_next_for_test(
                &single_groups,
                |groups| {
                    let g = groups.first()?;
                    let c = g.candidates.first()?;
                    Some((c.clone(), g.clone()))
                },
                |_| async move {
                    Err::<String, AppError>(AppError::Platform {
                        code: "proxy_restricted",
                        message: "blocked".into(),
                    })
                },
            )
            .await;
        run_single.record_start_failure("media_upstream");
        let retained = run_single
            .prepare_next_for_test(
                &single_groups,
                |groups| {
                    let g = groups.first()?;
                    let c = g.candidates.first()?;
                    Some((c.clone(), g.clone()))
                },
                |_| async move { Ok::<String, AppError>("unused".into()) },
            )
            .await
            .err()
            .expect("耗尽后应保留代理受限错误");
        assert_eq!(retained.code(), "proxy_restricted");
    }
}
