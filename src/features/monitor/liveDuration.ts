import type { RecordingDurationUpdate } from "../../lib/ipc";

type Listener = (ms: number) => void;
type Listen = (handle: (update: RecordingDurationUpdate) => void) => Promise<() => void>;
const keyOf = (room: string, session: string) => room + "\u0000" + session;

/**
 * 任务/监控进行中的显示时长 = max(0, taskElapsedBaseMs + 当前会话有效时长)。
 * 只用于展示，不改写文件时长或历史记录。
 */
export function taskDisplayDurationMs(
  baseMs: number | null | undefined,
  sessionDurationMs: number | null | undefined,
): number {
  const base = typeof baseMs === "number" && Number.isFinite(baseMs) ? Math.trunc(baseMs) : 0;
  const session =
    typeof sessionDurationMs === "number" && Number.isFinite(sessionDurationMs)
      ? Math.max(0, sessionDurationMs)
      : 0;
  return Math.max(0, base + session);
}

/** 同一任务换文件/换会话仍沿用首段会话标识；旧数据缺失时退回当前会话。 */
export function recordingTaskId(
  recording: { taskId?: string | null; sessionId?: string | null } | null | undefined,
): string {
  if (!recording) return "";
  const taskId = typeof recording.taskId === "string" ? recording.taskId.trim() : "";
  if (taskId) return taskId;
  return typeof recording.sessionId === "string" ? recording.sessionId : "";
}

// 列表和抽屉共享一个事件订阅。只唤醒对应房间、对应场次的时长组件。
export function createLiveDurationHub() {
  const listeners = new Map<string, Set<Listener>>();
  const latest = new Map<string, number>();
  let stop: (() => void) | undefined;
  let pending = false;

  function deliver({ roomId, sessionId, mediaDurationMs }: RecordingDurationUpdate) {
    if (!roomId || !sessionId || !Number.isFinite(mediaDurationMs) || !listeners.size) return;
    const key = keyOf(roomId, sessionId);
    const ms = Math.max(0, mediaDurationMs);
    if ((latest.get(key) ?? -1) >= ms) return;
    latest.delete(key);
    latest.set(key, ms);
    // 刚切换的会话可能先收到进度、再收到房间快照。仅短期缓存最近的进度。
    if (latest.size > 64) latest.delete(latest.keys().next().value!);
    listeners.get(key)?.forEach((update) => update(ms));
  }

  async function start(listen: Listen) {
    if (stop || pending) return;
    pending = true;
    try {
      const unlisten = await listen(deliver);
      if (listeners.size) stop = unlisten;
      else unlisten();
    } catch {
      // IPC 不可用时仍可显示 RoomView 快照，下次挂载再试。
    } finally {
      pending = false;
    }
  }

  return {
    subscribe(room: string, session: string, listen: Listen, update: Listener) {
      const key = keyOf(room, session);
      const group = listeners.get(key) ?? new Set<Listener>();
      group.add(update);
      listeners.set(key, group);
      void start(listen);
      const cached = latest.get(key);
      if (cached != null) update(cached);
      return () => {
        if (!group.delete(update)) return;
        if (group.size === 0) listeners.delete(key);
        if (listeners.size === 0) {
          stop?.();
          stop = undefined;
          latest.clear();
        }
      };
    },
    current: (room: string, session: string) => latest.get(keyOf(room, session)),
  };
}

export const liveDurationHub = createLiveDurationHub();
