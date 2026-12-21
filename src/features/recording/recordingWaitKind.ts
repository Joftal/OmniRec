import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";

/** 监控与任务共用。重连时后端保留等待原因和截止时间，恢复录制后才清空。 */
export function recordingWaitKind(
  recording: Pick<RecordingInfo, "phase" | "waitingReason" | "deadlineMs"> | null | undefined,
): "network" | "repair" | null {
  if (!recording) return null;
  const { phase, waitingReason, deadlineMs } = recording;
  if (phase === "waiting_repair") return "repair";
  if (phase === "waiting_network") return "network";
  if (waitingReason === "repair" || waitingReason === "proxy_config" || waitingReason === "proxy_restricted") {
    return "repair";
  }
  if (phase === "waiting" || deadlineMs != null || waitingReason === "network" || waitingReason === "proxy_unavailable") {
    return "network";
  }
  return null;
}
