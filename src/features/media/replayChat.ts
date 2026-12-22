import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";

export const REPLAY_PAGE = 100;
export const FOLLOW_LIMIT = 200;

export function replayTime(ms: number) {
  const seconds = Math.max(0, Math.round(ms / 1000));
  const hours = Math.floor(seconds / 3600);
  const pad = (n: number) => String(n).padStart(2, "0");
  const minutes = Math.floor(seconds / 60) % 60;
  return (hours ? hours + ":" + pad(minutes) : minutes) + ":" + pad(seconds % 60);
}

// 窗口同时包含未来消息。只对已到达的部分取尾页，同毫秒消息保留原先顺序。
export function replayCursor(messages: readonly DanmakuMessage[], positionMs: number) {
  let left = 0;
  let right = messages.length;
  while (left < right) {
    const mid = Math.floor((left + right) / 2);
    if (messages[mid].offsetMs <= positionMs) left = mid + 1;
    else right = mid;
  }
  return left;
}

export function matchPieces(text: string, word: string) {
  if (!word) return [text];
  const escaped = word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return text.split(new RegExp("(" + escaped + ")", "giu"));
}

export function searchStep(index: number, direction: -1 | 1, total: number, offset = 0) {
  // 初始反向查找到全场末条。手动翻页后从当前页开始，选中后按全局序号连续查找。
  const end = offset ? Math.min(offset + REPLAY_PAGE, total) : total;
  const target = index < 0 ? (direction === 1 ? offset : end - 1) : index + direction;
  return target >= 0 && target < total ? target : null;
}

export function replayPageOffset(index: number) {
  return Math.floor(Math.max(0, index) / REPLAY_PAGE) * REPLAY_PAGE;
}

export function replayTarget(offsetMs: number, durationMs: number) {
  return Number.isSafeInteger(offsetMs) && offsetMs >= 0 && (durationMs <= 0 || offsetMs < durationMs)
    ? offsetMs
    : null;
}
