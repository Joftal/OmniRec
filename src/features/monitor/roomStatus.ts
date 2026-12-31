import type { TFunction } from "i18next";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RecordingReport } from "../../lib/ipc";
import { cleanGapMs, formatGapSeconds } from "../recording/recordingReport.ts";
import { recordingWaitKind } from "../recording/recordingWaitKind.ts";

export type RoomStatus = {
  label: string;
  tone: "live" | "recording" | "neutral" | "warning" | "processing";
  detail?: string;
  previous?: string;
};

/** 列表只提示录像内容缺失的风险，具体换线、恢复等过程留在详情。 */
export function recordingGapStatus(
  t: TFunction,
  report: Pick<RecordingReport, "confirmedGapMs" | "possibleGap"> | null | undefined,
) {
  const ms = cleanGapMs(report?.confirmedGapMs);
  if (ms) {
    return {
      label: t("monitor.confirmedGap"),
      detail: t("recordingReport.confirmedGap", { seconds: formatGapSeconds(ms) }),
    };
  }
  if (report?.possibleGap !== true) return null;
  return {
    label: t("monitor.possibleGap"),
    detail: t("recordingReport.possibleGapDetail"),
  };
}

export function liveStatus(t: TFunction, { room, recording }: RoomView): RoomStatus {
  if (room.monitorPaused) {
    return {
      label: t("monitor.statusPaused"),
      tone: "neutral",
      detail: recording ? t("monitor.pausedRecordingHint") : undefined,
    };
  }
  return room.isLive
    ? { label: t("monitor.statusLive"), tone: "live" }
    : { label: t("monitor.statusOffline"), tone: "neutral" };
}

export function activeRecordingStatus(
  t: TFunction,
  recording: Pick<RecordingInfo, "phase" | "deadlineMs" | "waitingReason">,
): RoomStatus {
  if (recording.phase === "reconnecting" && recording.waitingReason === "soop_login") {
    return { label: t("soop.waiting"), tone: "warning" };
  }
  const wait = recordingWaitKind(recording);
  if (wait) {
    return {
      label: t(wait === "repair" ? "monitor.waitingRepair" : "monitor.waitingNetwork"),
      tone: "warning",
      detail: t(wait === "repair" ? "monitor.waitingReasonRepair" : "monitor.waitingReasonNetwork"),
    };
  }
  return phaseStatus(t, recording.phase);
}

export function phaseStatus(t: TFunction, phase: string | null | undefined): RoomStatus {
  if (phase === "starting" || phase === "finalizing") {
    return { label: t("monitor.phase." + phase), tone: "processing" };
  }
  if (phase === "reconnecting") {
    return { label: t("monitor.phase.reconnecting"), tone: "warning" };
  }
  return { label: t("monitor.statusRecording"), tone: "recording" };
}

export function recordingStatus(t: TFunction, { room, recording, recordingTransition }: RoomView): RoomStatus {
  if (recording) return activeRecordingStatus(t, recording);
  if (recordingTransition === "starting" || recordingTransition === "finalizing") {
    return phaseStatus(t, recordingTransition);
  }

  // 历史异常只作补充，不能把上次失败显示成当前录制阶段。
  const { lastSessionStatus: status, lastSessionReason: reason } = room;
  const label = t("monitor.statusIdle");
  if (status !== "failed" && status !== "aborted" && status !== "interrupted") {
    return { label, tone: "neutral" };
  }
  const result = t("monitor.status." + status);
  const cause = reason ? t("monitor.reason." + reason, { defaultValue: "" }) : null;
  const diskFailure = reason === "disk_full" || reason === "disk_lost";
  return {
    label,
    tone: "warning",
    previous: t("monitor.previousStatus", { status: diskFailure && cause ? cause : result }),
    detail: [t("monitor.lastResult"), result, cause].filter(Boolean).join(" · "),
  };
}

/** 只用已确认的房态选择封面。停播后数据库仍可能有上一场的 coverUrl。 */
export function roomPreview({ room, recording, error }: RoomView) {
  if (room.isLive) return room.coverUrl?.trim() ? "cover" : "unknown";
  // error 也可能来自房态检测失败，不能把无法确认的状态画成已离线。
  if (recording || error || room.lastCheckedAt == null) return "unknown";
  return "offline";
}
