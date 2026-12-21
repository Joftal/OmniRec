import type { TFunction } from "i18next";
import type { RoomView } from "../../lib/bindings/RoomView";
import { recordingWaitKind } from "../recording/recordingWaitKind.ts";

export type RoomStatus = {
  label: string;
  tone: "live" | "recording" | "neutral" | "warning";
  detail?: string;
  previous?: string;
};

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

export function recordingStatus(t: TFunction, { room, recording }: RoomView): RoomStatus {
  if (recording) {
    const wait = recordingWaitKind(recording);
    if (wait) {
      return {
        label: t(wait === "repair" ? "monitor.waitingRepair" : "monitor.waitingNetwork"),
        tone: "warning",
        detail: t(wait === "repair" ? "monitor.waitingReasonRepair" : "monitor.waitingReasonNetwork"),
      };
    }
    return {
      label: t("monitor.phase." + (recording.phase || "recording"), { defaultValue: t("monitor.statusRecording") }),
      tone: recording.phase === "reconnecting" ? "warning" : "recording",
    };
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
