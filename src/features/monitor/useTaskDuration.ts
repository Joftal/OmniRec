import { useEffect, useState } from "react";
import { isTauri, onRecordingProgress } from "../../lib/ipc";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import { liveDurationHub, taskDisplayDurationMs } from "./liveDuration";

/**
 * 任务中心当前会话有效时长：快照优先，实时事件单调递增，旧会话事件不会串入。
 * 页面重新挂载时会从快照恢复；不依赖必须先收到某条事件。
 */
export function useLiveSessionDuration(
  roomId: string | null | undefined,
  sessionId: string | null | undefined,
  snapshotMs: number | null | undefined,
): number {
  const key = roomId && sessionId ? `${roomId}\u0000${sessionId}` : "";
  const [live, setLive] = useState<{ key: string; ms: number } | null>(null);
  useEffect(() => {
    if (!isTauri() || !roomId || !sessionId) return;
    let active = true;
    const unsubscribe = liveDurationHub.subscribe(roomId, sessionId, onRecordingProgress, (next) => {
      if (active) setLive({ key, ms: next });
    });
    return () => {
      active = false;
      unsubscribe();
    };
  }, [key, roomId, sessionId]);
  const liveMs = live?.key === key ? live.ms : 0;
  const snapshot =
    typeof snapshotMs === "number" && Number.isFinite(snapshotMs) ? Math.max(0, snapshotMs) : 0;
  return Math.max(snapshot, liveMs);
}

/**
 * 进行中任务显示时长 = max(0, taskElapsedBaseMs + 当前会话有效时长)。
 * 换文件/换会话时基底带过已确认覆盖量；没有活动会话（历史/收尾后）仍显示文件时长。
 */
export function useTaskDurationMs(
  recording: RecordingInfo | null | undefined,
  fallbackMs: number,
): number {
  const sessionMs = useLiveSessionDuration(
    recording?.roomId,
    recording?.sessionId,
    recording?.mediaDurationMs,
  );
  if (!recording) return fallbackMs;
  return taskDisplayDurationMs(recording.taskElapsedBaseMs, sessionMs);
}
