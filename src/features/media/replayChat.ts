import type { PlaybackVariant } from "../../lib/ipc";
import type { MediaItem } from "../../lib/bindings/MediaItem";
import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";

export const REPLAY_PAGE = 100;
export const FOLLOW_LIMIT = 200;

export type ReplayWindow = {
  source: string;
  from: number;
  to: number;
  messages: DanmakuMessage[];
  failed: boolean;
};

// 切段、切版本或轨道路径变化后，首次渲染就隔离旧窗口，不能等异步读取结束才换掉。
export function currentReplayWindow(window: ReplayWindow | null, source: string | null, position: number) {
  return window && window.source === source && position >= window.from && position <= window.to
    ? window : null;
}

// 一次搜索从第一次实际取页到清空或卸载。翻页复用句柄，异步申请晚到也要释放。
export function createReplaySearch(begin: () => Promise<number>, end: (request: number) => Promise<void>) {
  let pending: Promise<number> | undefined;
  return {
    acquire() {
      if (pending) return pending;
      const request = begin().catch((error) => {
        if (pending === request) pending = undefined;
        throw error;
      });
      pending = request;
      return request;
    },
    dispose() {
      const previous = pending;
      pending = undefined;
      void previous?.then(end).catch(() => undefined);
    },
  };
}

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

// 同一条录像原文可拆成动词、礼物名、数量等多个显示片段。跨片段查询先匹配
// 原文，再取与当前片段相交的部分。变更了写法的金额、数量按整体标亮。
export function matchPieces(text: string, word: string, source?: "sc" | { content: string; start: number; length: number }) {
  if (!word) return [text];
  if (source === "sc") return word.toLowerCase() === "sc" ? ["", text, ""] : [text];
  const escaped = word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const pattern = new RegExp("(" + escaped + ")", "giu");
  if (!source) return text.split(pattern);
  const { content, start, length } = source;
  const end = start + length;
  const transformed = text !== content.slice(start, end);
  // 只对改写后的卡片金额整体高亮。正文也可能以 ¥ 开头。
  if (transformed && start === 0 && text.startsWith("¥") && text.includes(word.replaceAll("￥", "¥"))) {
    return ["", text, ""];
  }
  if (!length) return [text];
  const pieces: string[] = [];
  let cursor = start;
  for (const match of content.matchAll(pattern)) {
    if (match.index >= end) break;
    const left = Math.max(start, match.index);
    const right = Math.min(end, match.index + match[0].length);
    if (left >= right) continue;
    if (transformed) return ["", text, ""];
    pieces.push(content.slice(cursor, left), content.slice(left, right));
    cursor = right;
  }
  return pieces.length ? [...pieces, content.slice(cursor, end)] : [text];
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

// 手动选片与自动连播分开。与后端 Track::from_clip 对齐，烧录版只用于回放。
type ReplayFiles = Pick<MediaItem,
  "hasFile" | "hasSource" | "sourceDeleted" | "hasBurn" | "status">;

export function sourceStatusKey(item: Pick<ReplayFiles, "hasSource" | "sourceDeleted">) {
  if (item.sourceDeleted) return "media.sourceDeleted";
  return item.hasSource ? null : "media.fileMissing";
}

export function hasOriginalVideo(item: ReplayFiles) {
  return item.hasFile || !sourceStatusKey(item);
}

export function manualReplayVariant(item: ReplayFiles, preferred: PlaybackVariant = "main"): PlaybackVariant | null {
  if (item.status === "recording") return null;
  if (preferred === "burn" && item.hasBurn) return "burn";
  if ((!item.hasFile || preferred === "source") && !sourceStatusKey(item)) return "source";
  if (item.hasFile) return "main";
  return item.hasBurn ? "burn" : null;
}

// 没有播放入口也可能只是仍在录制，或其他分页、筛选结果中还有可用片段。
export function missingRecordingState(
  clips: readonly (ReplayFiles & Pick<MediaItem, "postState" | "burnState">)[],
  clipCount: number,
): "partial" | "missing" | null {
  if (!clips.length || clips.some((clip) =>
    clip.hasFile || clip.hasSource || clip.hasBurn || clip.status === "recording" ||
    clip.burnState === "running" ||
    ["recording", "sealed", "posting", "validating", "committing"].includes(clip.postState)
  )) return null;
  return clips.length === clipCount ? "missing" : "partial";
}

export function replayActionKey(variant?: PlaybackVariant | null) {
  if (variant === "burn") return "media.playBurn";
  if (variant === "source") return "media.playSource";
  return "media.play";
}

export function replayStopReason(currentHasMain: boolean, nextHasMain?: boolean, nextVariant?: PlaybackVariant | null) {
  if (!currentHasMain) return "media.autoNextCurrentMissing";
  if (nextHasMain !== false) return "media.autoNextMissing";
  return nextVariant === "burn" ? "media.autoNextBurnOnly" : "media.autoNextSourceOnly";
}

type ClipNumber = Pick<MediaItem, "clipIndex" | "clipCount">;

// 片号来自原始分段，clipCount 是现存条数，不能用展示分母驱动分页、合并或连播。
export function replayClipTotal(current: ClipNumber, clips: readonly ClipNumber[]) {
  return clips.reduce(
    (total, clip) => Math.max(total, clip.clipIndex + 1, clip.clipCount),
    Math.max(current.clipIndex + 1, current.clipCount, clips.length),
  );
}

// 仅对补齐整组并按原始片号排序后的记录执行。
export function mergeBlockReason(ordered: readonly (ClipNumber & Pick<MediaItem, "hasFile">)[]) {
  if (ordered.length < 2 || ordered.some((clip, i) => clip.clipIndex !== i || clip.clipCount > ordered.length)) {
    return "media.mergeRecordGap";
  }
  return ordered.some(clip => !clip.hasFile) ? "media.mergeIncomplete" : null;
}
