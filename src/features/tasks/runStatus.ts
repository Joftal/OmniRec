import type { TFunction } from "i18next";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RunView } from "../../lib/bindings/RunView";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import { activeRecordingStatus, phaseStatus, type RoomStatus } from "../monitor/roomStatus.ts";
import { recordingTaskId } from "../monitor/liveDuration.ts";
import { recordingWaitKind } from "../recording/recordingWaitKind.ts";

export function recordingForRun(
  run: RunView,
  views: Record<string, RoomView>,
): RecordingInfo | null {
  if (run.state !== "recording" || run.stage === "starting" || !run.room) return null;
  const recording = views[run.room.id]?.recording;
  if (!recording || recording.roomId !== run.room.id) return null;
  // 两份快照并行返回，换段时只叠加同一会话的状态，不能给旧任务挂上新一场的停止按钮。
  const session = run.clips?.find(clip => clip.active)?.sessionId
    ?? run.tasks.find(task => task.kind === "record" && task.state === "running")?.sessionId;
  if (session) return session === recording.sessionId ? recording : null;
  return run.id === "session:" + recordingTaskId(recording) || run.id === "session:" + recording.sessionId
    ? recording
    : null;
}

export function runStatus(t: TFunction, run: RunView, recording: RecordingInfo | null): RoomStatus {
  if (run.state === "recording") {
    if (run.stage === "starting") return phaseStatus(t, "starting");
    if (recording) return activeRecordingStatus(t, recording);
    return phaseStatus(t, "recording");
  }
  return taskStatus(t, run.state);
}

const STATE_KEYS: Record<string, string> = {
  running: "tasks.stateRunning",
  active: "tasks.stateRunning",
  queued: "tasks.stateQueued",
  pending: "tasks.statePending",
  skipped: "tasks.stateSkipped",
  done: "tasks.stateDone",
  finished: "tasks.stateDone",
  failed: "tasks.stateFailed",
  cancelled: "tasks.stateCancelled",
  aborted: "tasks.stateInterrupted",
  interrupted: "tasks.stateInterrupted",
  recording: "tasks.stateRecording",
  finalizing: "tasks.stateFinalizing",
  partial: "tasks.statePartial",
};

export function stateLabel(t: TFunction, state: string): string {
  return t(STATE_KEYS[state] ?? "tasks.stateUnknown");
}

export function taskStatus(t: TFunction, state: string): RoomStatus {
  if (state === "starting" || state === "finalizing" || state === "recording") return phaseStatus(t, state);
  const label = stateLabel(t, state);
  switch (state) {
    case "active":
    case "running":
      return { label, tone: "processing" };
    case "queued":
    case "partial":
    case "aborted":
    case "interrupted":
      return { label, tone: "warning" };
    case "done":
    case "finished":
      return { label, tone: "live" };
    case "failed":
      return { label, tone: "recording" };
    default:
      return { label, tone: "neutral" };
  }
}

export const RECORDING_QUALITY_STATES = ["lower", "higher", "deferred", "alternate"] as const;
export type RecordingQualityState = (typeof RECORDING_QUALITY_STATES)[number];

/** 仅采信后端确认的 qualityState；未知或缺失值不据此推断降档/替代线路。 */
export function recordingQualityState(
  recording: Pick<RecordingInfo, "qualityState"> | null | undefined,
): RecordingQualityState | null {
  const raw =
    typeof recording?.qualityState === "string"
      ? recording.qualityState.trim().toLowerCase()
      : "";
  return (RECORDING_QUALITY_STATES as readonly string[]).includes(raw)
    ? (raw as RecordingQualityState)
    : null;
}

/** 等待网络/修复或正在重连时，等待状态优先于录制/降档文案。 */
export function recordingWaiting(
  recording: Pick<RecordingInfo, "phase" | "waitingReason" | "deadlineMs"> | null | undefined,
): boolean {
  if (!recording) return false;
  return recordingWaitKind(recording) != null || recording.phase === "reconnecting";
}
