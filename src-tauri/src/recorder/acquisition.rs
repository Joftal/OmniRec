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
    acquire(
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
    )
    .await
}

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
    acquire_media_once_with_clock(
        broker, room_id, reference, line, prefs, fresh, resume, selection, None,
    )
    .await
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
    acquire(
        broker, room_id, reference, line, prefs, fresh, fresh, resume, selection, false, false,
        clock,
    )
    .await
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
) -> AcquireOutcome {
    acquire(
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
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn acquire(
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
) -> AcquireOutcome {
    if let Some(err) = broker.recording_backoff(room_id) {
        return AcquireOutcome::Failed(err.into());
    }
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
                        return AcquireOutcome::Failed(AppError::User(message));
                    }
                    Ok(Err(err)) => return plan_error(err),
                    Err(_) => {
                        return AcquireOutcome::Failed(AppError::User("重新选择画质超时".into()))
                    }
                }
            } else {
                (previous, run)
            }
        }
        None => match plan(prefs.qn, refetch).await {
            Ok(routed) => (routed, crate::broker::MediaCandidateRun::new()),
            Err(err) => return plan_error(err),
        },
    };
    candidates.target = Some(prefs.qn);
    let platform = reference.platform.as_str();
    let mut supplement_failed = false;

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
                    return AcquireOutcome::Failed(AppError::User(crate::i18n::text(
                        "本轮未能确认可用画质，暂不使用更高档",
                        "Could not confirm the available qualities. Skipping the higher tier for now.",
                    ).to_string()));
                }
                candidates.supplemental.push(qn);
                if let Some(err) = broker.recording_backoff(room_id) {
                    return AcquireOutcome::Failed(err.into());
                }
                match tokio::time::timeout_at(candidates.deadline(), plan(qn, false)).await {
                    Ok(Ok(next)) => {
                        if !routed.current()
                            || !next.current()
                            || route_egress_key(&routed.route) != route_egress_key(&next.route)
                        {
                            return AcquireOutcome::Transient {
                                code: "proxy_stale",
                                message: "取流出口已变更".into(),
                            };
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
                        return AcquireOutcome::Failed(AppError::User(message));
                    }
                    Ok(Err(err)) => return plan_error(err),
                    Err(_) => return AcquireOutcome::Failed(AppError::User("补取画质超时".into())),
                }
            }
        }
        if restore && !matches!(prefs.qn, 0 | 40000) && selected != Some(prefs.qn) {
            return AcquireOutcome::Failed(AppError::User("目标画质尚未恢复".into()));
        }
        let rooms = vec![room_id.to_string()];
        let mut choice = picked.map(|(c, g)| {
            candidates
                .recording_lines
                .push((candidate_qn(c), platform::line_id(platform, g, c)));
            (c.clone(), g.clone())
        });
        let prepared = candidates
            .prepare_next(
                &routed,
                |_| choice.take(),
                |candidate| {
                    let rooms = rooms.clone();
                    let route = &routed.route;
                    async move {
                        // 每次候选准备都保留房间归属，使拒绝/不兼容记账进入正确的通知上下文。
                        crate::proxy::notice::with_rooms(rooms, async {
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
            && candidates.has_budget()
            && matches!(&prepared, Err(err) if matches!(err.code(), "proxy_restricted" | "media_incompatible"))
        {
            continue;
        }
        let prepared = match prepared {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                let message = if only_av1_available(&routed.groups) {
                    "当前直播只提供 AV1 编码，录制链路暂不支持 AV1".to_string()
                } else {
                    crate::i18n::text("没有符合录制设置的可用线路，请检查画质和视频类型（普通、HDR、杜比）","No compatible recording stream. Check the selected quality and video type (SDR, HDR or Dolby).").to_string()
                };
                return AcquireOutcome::Failed(AppError::User(message));
            }
            Err(AppError::Platform { code, message }) => {
                return match proxy_code_class(code) {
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
                };
            }
            Err(err) => return AcquireOutcome::Failed(err),
        };
        let crate::broker::PreparedMediaCandidate {
            candidate,
            group,
            value: media,
        } = prepared;
        let group_name = group.name;
        if !routed.current() || !media.current() {
            return AcquireOutcome::Transient {
                code: "proxy_stale",
                message: "取流线路已失效，需要重新取流".into(),
            };
        }
        return AcquireOutcome::Ready(Box::new(AcquiredMedia {
            prefs,
            preferred_line: line.map(str::to_owned),
            candidates,
            routed,
            candidate,
            group_name,
            media,
        }));
    }
}
