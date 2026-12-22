import type { SplitNode } from "./split";
import type { DanmakuRow } from "./liveDanmaku";

export type ChatPlacement = "auto" | "inside" | "below";
export type ChatContrast = "light" | "standard" | "strong";
export type ColumnSettings = {
  placement: ChatPlacement;
  inside: boolean;
  onPlacement: (placement: ChatPlacement) => void;
  /** 单路简化位置设置，与多路分列各自独立。 */
  single?: boolean;
  onSinglePlacement?: (placement: "inside" | "right") => void;
};

export function isColumnLayout(tree: SplitNode): boolean {
  if (tree.kind !== "split" || tree.dir !== "row") return false;
  return (tree.a.kind === "leaf" || isColumnLayout(tree.a)) &&
    (tree.b.kind === "leaf" || isColumnLayout(tree.b));
}

// 下置可行性沿用 124 + 180 = 304 像素门槛；视频区优先留 162 像素（含非紧凑边框余量）。
const DOCK_MIN_HEIGHT = 124 + 180;
const DOCK_MIN_VIDEO = 162;
const DOCK_LIST_HEIGHT = 180;
const DOCK_FOLDED_HEADER = 40;

export function columnLayout(placement: ChatPlacement, aspect: number, width: number, height: number, folded: boolean) {
  if (!(aspect > 0 && Number.isFinite(aspect))) return null;
  if (placement === "inside" || (placement === "auto" && aspect < 1)) return { inside: true, videoHeight: height };
  // 格子放不下画面和控件时暂时借画内区域保留历史入口，placement 不改，空间恢复后自动还原下置。
  if (height < DOCK_MIN_HEIGHT) return { inside: true, videoHeight: height };
  const natural = folded ? height - DOCK_FOLDED_HEADER : Math.min(height - DOCK_LIST_HEIGHT, Math.round(width / aspect));
  // 自动模式优先保证控件可用；过窄或过矮的横屏/方形改用画内，不强行压扁画面。
  if (placement === "auto" && natural < DOCK_MIN_VIDEO) return { inside: true, videoHeight: height };
  // 手选下置仍优先，控件至少留出 162 像素；格子过矮时才临时借画内区域。
  const videoHeight = folded ? natural : Math.max(DOCK_MIN_VIDEO, natural);
  return { inside: false, videoHeight };
}

export type ChatBox = { left: number; top: number; width: number; height: number };

// 顶栏与底栏属于整个格子，黑边已经留出的空间不能二次扣减。
export function chatBounds(box: ChatBox) {
  const top = Math.max(box.top, 40);
  const bottom = Math.max(box.top, 56);
  const height = Math.max(0, box.height + 2 * box.top - top - bottom);
  return { left: box.left, width: box.width, bottom, height, small: box.width < 180 || height < 72 };
}

export type ReadingPosition = {
  id: number;
  offset: number;
  through: number;
};

export function readingStatus(rows: readonly DanmakuRow[], reading: ReadingPosition | null) {
  const first = rows[0]?.id ?? 0;
  const last = rows.at(-1)?.id ?? 0;
  // 清历史后序号从 1 重新开始；旧锚点序号大于当前最新序号时按已失效处理。
  const wrapped = !!reading && reading.through > 0 && last > 0 && reading.through > last;
  const expired = !!reading && reading.id > 0 && !!rows.length && (reading.id < first || reading.id > last);
  const unread = reading ? (wrapped ? last : Math.max(0, last - reading.through)) : 0;
  // 只读进入阅读时已到达的行，避免底部消息被浏览器夹紧后继续跟随。
  // 一旦阅读锚点已被 200 条上限淘汰或序号回绕，就从当前最早一条读起。
  const visible = reading && !expired && !wrapped && reading.through > 0 && unread > 0
    ? rows.filter(row => row.id <= reading.through)
    : rows;
  const index = reading ? Math.max(0, visible.findIndex(row => row.id === reading.id)) : -1;
  return { expired, unread, index, visible };
}

// 滚动时只让当前列表更新，进入和退出阅读时才通知播放器切换显示方式。
export function createColumnReader() {
  let position: ReadingPosition | null = null;
  const listeners = new Set<() => void>();
  return {
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    getPosition: () => position,
    isReading: () => position !== null,
    move(next: ReadingPosition | null) {
      if (next === position) return;
      position = next;
      for (const notify of listeners) notify();
    },
  };
}
