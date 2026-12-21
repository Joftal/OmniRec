//! 301 第 6 节：录制中断、实际接回与来源变化的运行时取证。
//!
//! 只在已录到有效内容的正式采集发生实际中断时登记；试录、正常停录/分割、
//! 主动升档、手停、正常下播和仅监控请求失败都不算中断。写库失败只记日志，
//! 不阻塞或改变取流、等待、录制与收尾逻辑。

use super::*;
use crate::db::recording_report::{RecordingChange, RecordingInterruption, RecordingRecovery};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SourceSnapshot {
    pub(super) qn: u32,
    pub(super) quality: Option<String>,
    pub(super) format: Option<String>,
    pub(super) codec: Option<String>,
    pub(super) line: Option<String>,
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn normalize_codec(value: Option<&str>) -> Option<String> {
    clean(value)
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| !matches!(value.as_str(), "unknown" | "auto"))
}

fn normalize_format(value: Option<&str>) -> Option<String> {
    clean(value).map(|value| value.to_ascii_lowercase())
}

impl SourceSnapshot {
    #[cfg(test)]
    pub(super) fn new(
        qn: u32,
        quality: Option<&str>,
        format: Option<&str>,
        codec: Option<&str>,
        line: Option<&str>,
    ) -> Self {
        Self {
            qn,
            quality: clean(quality),
            format: normalize_format(format),
            codec: normalize_codec(codec),
            line: clean(line),
        }
    }

    pub(super) fn from_active(active: &Active) -> Self {
        let codec = normalize_codec(active.recording.codec.as_deref())
            .or_else(|| normalize_codec(candidate_codec_string(active.codec).as_deref()));
        let format = normalize_format(active.recording.source_format.as_deref())
            .or_else(|| Some(active.format.as_str().to_owned()));
        Self {
            qn: active.qn,
            quality: clean(active.recording.quality.split(" · ").next()),
            format,
            codec,
            line: clean(Some(
                active
                    .recording
                    .line
                    .trim_end_matches(" FLV")
                    .trim_end_matches(" HLS"),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChangeReason {
    Quality,
    Codec,
    Format,
    Unknown,
    Line,
}

impl ChangeReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Quality => "quality",
            Self::Codec => "codec",
            Self::Format => "format",
            Self::Unknown => "unknown",
            Self::Line => "line",
        }
    }
}

/// 主原因按真实换档、编码变化、来源格式变化、兼容性不明的顺序判断；
/// 仅线路变化才记为 line。实际值缺失无法确认时归为 unknown，不猜测。
pub(super) fn classify_change(old: &SourceSnapshot, new: &SourceSnapshot) -> ChangeReason {
    let old_quality = old.quality.as_deref().unwrap_or("");
    let new_quality = new.quality.as_deref().unwrap_or("");
    if actual_quality_changed(old.qn, old_quality, new.qn, new_quality) {
        return ChangeReason::Quality;
    }
    if let (Some(old_codec), Some(new_codec)) = (&old.codec, &new.codec) {
        if old_codec != new_codec {
            return ChangeReason::Codec;
        }
    }
    if let (Some(old_format), Some(new_format)) = (&old.format, &new.format) {
        if old_format != new_format {
            return ChangeReason::Format;
        }
    }
    if old.codec.is_none() || new.codec.is_none() || old.format.is_none() || new.format.is_none() {
        return ChangeReason::Unknown;
    }
    if let (Some(old_line), Some(new_line)) = (&old.line, &new.line) {
        if old_line != new_line {
            return ChangeReason::Line;
        }
    }
    ChangeReason::Unknown
}

#[derive(Clone, Debug, Default)]
pub(super) struct ContinuityState {
    pub(super) group_id: String,
    pub(super) interruption_open: bool,
    pub(super) early_process: Option<u32>,
    pub(super) event_id: Option<i64>,
    pub(super) event_session_id: Option<String>,
    pub(super) event_process_seq: Option<u32>,
    pub(super) event_start_line: Option<String>,
}

impl ContinuityState {
    pub(super) fn for_session(session_id: &str) -> Self {
        Self {
            group_id: session_id.to_string(),
            ..Self::default()
        }
    }
}

/// 有效新增确认后取走本场未接回事件；没有证据时不填 `gap_ranges`。
pub(super) fn take_media_recovery(active: &mut Active) -> Option<RecordingRecovery> {
    if !active.continuity.interruption_open {
        return None;
    }
    let state = &mut active.continuity;
    state.interruption_open = false;
    let event_id = state.event_id.take();
    let event_session_id = state
        .event_session_id
        .take()
        .unwrap_or_else(|| active.recording.session_id.clone());
    let process_seq = state
        .event_process_seq
        .take()
        .map(i64::from)
        .unwrap_or(i64::from(active.process_seq));
    let old_line = state.event_start_line.take();
    let new_line = clean(Some(&active.recording.line));
    let line_changed = old_line
        .as_ref()
        .zip(new_line.as_ref())
        .is_some_and(|(old, new)| old != new);
    let group_id = if state.group_id.trim().is_empty() {
        active.recording.session_id.clone()
    } else {
        state.group_id.clone()
    };
    Some(RecordingRecovery {
        early_media: state.early_process.take() == Some(active.process_seq),
        event_id,
        group_id,
        event_session_id,
        process_seq,
        recovered_session_id: active.recording.session_id.clone(),
        recovered_at: crate::db::now_ts(),
        gap_ranges: None,
        line_changed,
    })
}

fn notify_report_changed(app: Option<&AppHandle>, group_id: &str) {
    let Some(app) = app else {
        return;
    };
    if let Err(err) = app.emit("recording://report-changed", group_id) {
        tracing::debug!(%err, group_id, "广播录制报告变化失败");
    }
}

impl Recorder {
    /// 正式录制已确认有效媒体后登记证据组；失败不阻断录制。
    pub(super) fn start_recording_report(
        &self,
        app: Option<&AppHandle>,
        session_id: &str,
        room_id: &str,
    ) {
        if let Err(err) = self.db.begin_recording_report(session_id, room_id) {
            tracing::warn!(%err, session_id, room_id, "登记录制报告起点失败");
            return;
        }
        notify_report_changed(app, session_id);
    }

    /// 原路实际中断时登记一次；同一轮重试期间保持打开状态去重，接回后才会关闭。
    pub(super) fn note_recording_interruption(&self, app: Option<&AppHandle>, room_id: &str) {
        let event = {
            let mut inner = self.inner.lock().expect("录制状态被污染");
            let Some(active) = inner.get_mut(room_id) else {
                return;
            };
            if !active.confirmed_media
                || active.stop_reason.is_some()
                || active.continuity.interruption_open
            {
                return;
            }
            let session_id = active.recording.session_id.clone();
            let process_seq = active.process_seq as i64;
            let group_id = if active.continuity.group_id.trim().is_empty() {
                session_id.clone()
            } else {
                active.continuity.group_id.clone()
            };
            active.continuity.group_id = group_id.clone();
            active.continuity.interruption_open = true;
            active.continuity.event_id = None;
            active.continuity.event_session_id = Some(session_id.clone());
            active.continuity.event_process_seq = Some(active.process_seq);
            active.continuity.event_start_line = clean(Some(&active.recording.line));
            let snapshot = SourceSnapshot::from_active(active);
            RecordingInterruption {
                group_id,
                room_id: active.recording.room_id.clone(),
                session_id,
                task_id: active.recording.task_id.clone(),
                process_seq,
                started_at: crate::db::now_ts(),
                waited_proxy: active.wait.is_some(),
                line_changed: false,
                from_quality: snapshot.quality,
                from_format: snapshot.format,
                from_codec: snapshot.codec,
                from_line: snapshot.line,
            }
        };
        match self.db.record_recording_interruption(&event) {
            Ok(id) => {
                let mut inner = self.inner.lock().expect("录制状态被污染");
                if let Some(active) = inner.get_mut(room_id) {
                    if active.continuity.interruption_open
                        && active.continuity.event_session_id.as_deref()
                            == Some(event.session_id.as_str())
                        && active.continuity.event_process_seq == Some(event.process_seq as u32)
                    {
                        active.continuity.event_id = Some(id);
                    }
                }
                notify_report_changed(app, &event.group_id);
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    room_id,
                    session_id = %event.session_id,
                    process_seq = event.process_seq,
                    "登记录制中断证据失败，继续录制"
                );
            }
        }
    }

    pub(super) fn persist_report_recovery(
        &self,
        app: Option<&AppHandle>,
        recovery: Option<RecordingRecovery>,
    ) {
        let Some(recovery) = recovery else {
            return;
        };
        if recovery.early_media {
            self.early_retry_metrics.note_resumed();
            tracing::debug!(
                resumed = self.early_retry_metrics.snapshot().resumed,
                "提前接回已确认有效新增"
            );
        }
        if let Err(err) = self.db.recover_recording_interruption(&recovery) {
            tracing::warn!(
                %err,
                group_id = %recovery.group_id,
                session_id = %recovery.recovered_session_id,
                "登记录制接回证据失败，继续录制"
            );
            return;
        }
        notify_report_changed(app, &recovery.group_id);
    }

    /// 两段正式采集接管后登记实际变化；若旧段有未接回事件，同时用新会话登记实际接回。
    pub(super) fn record_recording_handoff(
        &self,
        app: Option<&AppHandle>,
        previous: &Active,
        new_session_id: &str,
        new_snapshot: &SourceSnapshot,
    ) {
        let old_id = previous.recording.session_id.as_str();
        let group_id = if previous.continuity.group_id.trim().is_empty() {
            old_id.to_string()
        } else {
            previous.continuity.group_id.clone()
        };
        let old_snapshot = SourceSnapshot::from_active(previous);
        let reason = classify_change(&old_snapshot, new_snapshot);
        let change = RecordingChange {
            group_id: group_id.clone(),
            change_key: format!("handoff:{old_id}->{new_session_id}"),
            old_id: old_id.to_string(),
            new_id: new_session_id.to_string(),
            reason: reason.as_str().to_string(),
            from_quality: old_snapshot.quality,
            to_quality: new_snapshot.quality.clone(),
            from_format: old_snapshot.format,
            to_format: new_snapshot.format.clone(),
            from_codec: old_snapshot.codec,
            to_codec: new_snapshot.codec.clone(),
            from_line: old_snapshot.line,
            to_line: new_snapshot.line.clone(),
        };
        let line_changed = change.from_line.is_some()
            && change.to_line.is_some()
            && change.from_line != change.to_line;
        if let Err(err) = self.db.record_recording_change(&change) {
            tracing::warn!(
                %err,
                group_id = %group_id,
                old_id,
                new_id = new_session_id,
                "登记录制来源变化失败，继续录制"
            );
        }
        if previous.continuity.interruption_open {
            let recovery = RecordingRecovery {
                early_media: false,
                event_id: previous.continuity.event_id,
                group_id: group_id.clone(),
                event_session_id: previous
                    .continuity
                    .event_session_id
                    .clone()
                    .unwrap_or_else(|| old_id.to_string()),
                process_seq: previous
                    .continuity
                    .event_process_seq
                    .map(i64::from)
                    .unwrap_or(i64::from(previous.process_seq)),
                recovered_session_id: new_session_id.to_string(),
                recovered_at: crate::db::now_ts(),
                gap_ranges: None,
                line_changed,
            };
            if let Err(err) = self.db.recover_recording_interruption(&recovery) {
                tracing::warn!(
                    %err,
                    group_id = %group_id,
                    event_session_id = %recovery.event_session_id,
                    "登记换段接回证据失败，继续录制"
                );
            }
        }
        notify_report_changed(app, &group_id);
    }

    pub(super) fn finish_recording_report_capture(&self, group_id: &str, ended_at: i64) {
        if let Err(err) = self
            .db
            .finish_recording_report_interruptions(group_id, ended_at)
        {
            tracing::warn!(%err, group_id, "登记录制中断结束时刻失败");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::tests::{
        dummy_child, seed_recovery_session_with_id, stop_test_active, test_active, test_recorder,
    };

    fn snap(
        qn: u32,
        quality: &str,
        format: &str,
        codec: Option<&str>,
        line: &str,
    ) -> SourceSnapshot {
        SourceSnapshot::new(qn, Some(quality), Some(format), codec, Some(line))
    }

    #[test]
    fn change_reason_uses_actual_values_and_priority() {
        let base = snap(10_000, "原画", "flv", Some("h264"), "线路A");
        assert_eq!(classify_change(&base, &base), ChangeReason::Unknown);
        assert_eq!(
            classify_change(&base, &snap(250, "高清", "flv", Some("h264"), "线路A")),
            ChangeReason::Quality
        );
        assert_eq!(
            classify_change(&base, &snap(10_000, "原画", "flv", Some("h265"), "线路A")),
            ChangeReason::Codec
        );
        // 同时换编码和格式时按主原因顺序只报编码，其他变化仍保留在字段里。
        assert_eq!(
            classify_change(&base, &snap(10_000, "原画", "ts", Some("h265"), "线路A")),
            ChangeReason::Codec
        );
        assert_eq!(
            classify_change(&base, &snap(10_000, "原画", "ts", Some("h264"), "线路A")),
            ChangeReason::Format
        );
        assert_eq!(
            classify_change(&base, &snap(10_000, "原画", "flv", Some("h264"), "线路B")),
            ChangeReason::Line
        );
        assert_eq!(
            classify_change(&base, &snap(10_000, "原画", "flv", None, "线路A")),
            ChangeReason::Unknown,
            "编码未知无法确认兼容性，不能猜成编码变化"
        );
        assert_eq!(
            classify_change(
                &snap(0, "超清", "flv", Some("h264"), "线路A"),
                &snap(0, "高清", "flv", Some("h264"), "线路A")
            ),
            ChangeReason::Quality,
            "缺少 qn 时按实际画质名判断"
        );
        // 格式明确变化时即使编码未知也优先报告已确认的格式变化。
        assert_eq!(
            classify_change(
                &snap(10_000, "原画", "flv", None, "线路A"),
                &snap(10_000, "原画", "ts", Some("h264"), "线路A")
            ),
            ChangeReason::Format
        );
    }

    #[tokio::test]
    async fn recorder_dedupes_attempts_and_only_records_actual_recovery() {
        let rec = Arc::new(test_recorder("continuity-report"));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("live.flv");
        seed_recovery_session_with_id(&rec.db, &source, "s1");
        rec.start_recording_report(None, "s1", "r1");
        assert_eq!(rec.db.recording_report("s1").unwrap()["interruptions"], 0);

        let mut active = test_active("r1", "s1", &source, dummy_child(), "标题");
        active.confirmed_media = true;
        active.recording.quality = "超清".into();
        active.recording.codec = Some("h264".into());
        active.recording.source_format = Some("flv".into());
        active.recording.line = "线路A".into();
        active.qn = 10_000;
        rec.inner.lock().unwrap().insert("r1".into(), active);

        // 手停、无有效媒体或正在收尾都不是意外中断。
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.stop_reason = Some("stopped".into());
        }
        rec.note_recording_interruption(None, "r1");
        assert_eq!(rec.db.recording_report("s1").unwrap()["interruptions"], 0);
        {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.stop_reason = None;
            active.confirmed_media = false;
        }
        rec.note_recording_interruption(None, "r1");
        assert_eq!(rec.db.recording_report("s1").unwrap()["interruptions"], 0);

        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut("r1").unwrap().confirmed_media = true;
        }
        // 多次重试尝试仍只记一次中断。
        rec.note_recording_interruption(None, "r1");
        rec.note_recording_interruption(None, "r1");
        let report = rec.db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 0);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], serde_json::Value::Null);

        // 实际有效新增确认接回，不把等待/断线时长当缺口，也不凭接回显示无缺失。
        std::fs::write(segment::part_name(&source, 0), vec![1u8; 256]).unwrap();
        let recovery = {
            let mut inner = rec.inner.lock().unwrap();
            let active = inner.get_mut("r1").unwrap();
            active.progress =
                timeline::Progress::fixed_at(2_000, None, 1_700_000_000_000, 1_700_000_002_000);
            let obs = super::super::observe_active_media(active, &source, 256, 0);
            assert!(obs.wrote, "真实新增应确认接回");
            obs.report_recovery
        };
        assert!(recovery.is_some());
        rec.persist_report_recovery(None, recovery);
        let report = rec.db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 1);
        assert_eq!(report["recovered"], 1);
        assert_eq!(report["possibleGap"], true);
        assert_eq!(report["confirmedGapMs"], serde_json::Value::Null);

        // 接回后又录到新内容再断，才是第二次。
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.get_mut("r1").unwrap().process_seq = 2;
        }
        rec.note_recording_interruption(None, "r1");
        let report = rec.db.recording_report("s1").unwrap();
        assert_eq!(report["interruptions"], 2);
        assert_eq!(report["recovered"], 1);

        let mut active = rec.inner.lock().unwrap().remove("r1").unwrap();
        stop_test_active(&mut active).await;

        // 跨会话接管记录旧、新段实际值；同进程线路变化不会凭空变成两段。
        let mut old = test_active("r1", "s2", &source, dummy_child(), "标题");
        old.continuity.group_id = "s1".into();
        old.recording.quality = "超清".into();
        old.recording.codec = Some("h264".into());
        old.recording.source_format = Some("flv".into());
        old.recording.line = "线路A".into();
        old.qn = 10_000;
        let next = SourceSnapshot::new(
            10_000,
            Some("超清"),
            Some("ts"),
            Some("h264"),
            Some("线路B"),
        );
        rec.record_recording_handoff(None, &old, "s3", &next);
        let report = rec.db.recording_report("s1").unwrap();
        let change = &report["changes"][0];
        assert_eq!(change["oldId"], "s2");
        assert_eq!(change["newId"], "s3");
        assert_eq!(change["reason"], "format");
        assert_eq!(change["fromFormat"], "flv");
        assert_eq!(change["toFormat"], "ts");
        assert_eq!(change["fromLine"], "线路A");
        assert_eq!(change["toLine"], "线路B");
        // 幂等：重复接管登记不会重复追加变化。
        rec.record_recording_handoff(None, &old, "s3", &next);
        assert_eq!(
            rec.db.recording_report("s1").unwrap()["changes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        stop_test_active(&mut old).await;
    }
}
