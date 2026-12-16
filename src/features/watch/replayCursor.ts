export type ReplayCursorMessage = { offsetMs: number };

export type ReplayBounds = { from: number; to: number };

export type ReplayCursorState = {
  cursor: number;
  lastPos: number | null;
  lastMessages: readonly ReplayCursorMessage[] | null;
  lastSeekRevision: number;
  waitingForWindow: boolean;
};

export const REPLAY_PLAYBACK_JUMP_MS = 2500;
/** 暂停时等待缓冲可能让 currentTime 前进 1ms；超过该阈值才视为真实位置跳变。 */
export const REPLAY_PAUSED_DRIFT_MS = 25;

export function lowerBoundReplayOffset(
  messages: readonly ReplayCursorMessage[],
  positionMs: number,
): number {
  let low = 0;
  let high = messages.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if (messages[mid].offsetMs < positionMs) low = mid + 1;
    else high = mid;
  }
  return low;
}

export type ReplayFrameInput = {
  messages: readonly ReplayCursorMessage[];
  pos: number;
  oldest: number;
  bounds?: ReplayBounds;
  paused: boolean;
  seekRevision: number;
  state: ReplayCursorState;
};

export type ReplayFramePlan = {
  jumped: boolean;
  outside: boolean;
  rebuild: boolean;
  cursor: number;
  waitingForWindow: boolean;
  /** 暂停态且未重建时不能改写 lastPos，避免游标与基准位置错位。 */
  updateLastPos: boolean;
};

/**
 * 计算回放弹幕帧的游标规划：
 * - seekRevision 变化（含暂停态跨窗 seek）立即触发重建并重置游标；
 * - 暂停态位置相对基准发生明显变化也按跳变处理；
 * - 暂停态小幅漂移不覆盖 lastPos，也不清屏；
 * - 重叠窗口切换仍从上次已消费位置之后继续。
 */
export function planReplayFrame(input: ReplayFrameInput): ReplayFramePlan {
  const { messages, pos, oldest, bounds, paused, seekRevision, state } = input;
  const hasHistory = state.lastPos !== null;
  const revisionChanged = seekRevision !== state.lastSeekRevision;
  const pausedMoved =
    paused && hasHistory && Math.abs(pos - (state.lastPos as number)) > REPLAY_PAUSED_DRIFT_MS;
  const playbackJumped =
    !paused &&
    hasHistory &&
    (pos < (state.lastPos as number) || pos > (state.lastPos as number) + REPLAY_PLAYBACK_JUMP_MS);
  const jumped = !hasHistory || revisionChanged || pausedMoved || playbackJumped;
  const from = jumped || state.waitingForWindow ? oldest : pos;
  const outside = Boolean(bounds && (from < bounds.from || pos > bounds.to));
  const needsReset = jumped || state.waitingForWindow || outside;
  // 原本就在等待窗口且仍未进入窗口时不重复清屏。
  const rebuild = needsReset && (!state.waitingForWindow || !outside);
  let cursor = state.cursor;
  if (needsReset) {
    if (!outside) cursor = lowerBoundReplayOffset(messages, oldest);
  } else if (messages !== state.lastMessages) {
    // 切换重叠窗口从上一次已消费的时间之后开始，包括同毫秒的所有独立消息。
    cursor = lowerBoundReplayOffset(messages, Math.floor(state.lastPos as number) + 1);
  }
  return {
    jumped,
    outside,
    rebuild,
    cursor,
    waitingForWindow: outside,
    updateLastPos: !paused || rebuild,
  };
}
