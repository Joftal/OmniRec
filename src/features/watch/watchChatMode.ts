import type { LayoutVariant, SplitNode } from "./split.ts";
import { buildTree, portraitTree } from "./split.ts";

// 换位和替换期间，后端可能短暂保留已不在画面内的房间。
export function supportsSlotChat(platform: string | undefined): boolean {
  return Boolean(platform && platform !== "soop");
}

export function visibleChatRooms(
  order: readonly (string | null)[],
  watched: ReadonlySet<string>,
  platformFor: (id: string) => string | undefined,
): Set<string> {
  const rooms = new Set<string>();
  for (const id of order) {
    if (id && watched.has(id) && supportsSlotChat(platformFor(id))) rooms.add(id);
  }
  return rooms;
}

export type SingleDanmakuListMode = "inside" | "right";

export type SingleListState = {
  enabled: boolean;
  mode: SingleDanmakuListMode;
};

/**
 * 单路右侧列表与画内列表共用一份开关：点已启用的按钮关闭列表，
 * 点另一个按钮一键换到另一位置，两者不会同时生效。
 */
export function toggleSingleList(
  current: SingleListState,
  action: SingleDanmakuListMode,
): SingleListState {
  if (current.enabled && current.mode === action) {
    return { enabled: false, mode: current.mode };
  }
  return { enabled: true, mode: action };
}

/** 单路画布飘屏是否可见：画内列表开关打开期间始终关闭（含隐藏本路），右栏沿用其临时开关，关闭列表后才恢复原画布偏好。 */
export function singleListCanvasVisible(
  listEnabled: boolean,
  listInside: boolean,
  rightListOverlay: boolean,
  canvasPreference: boolean,
): boolean {
  if (listEnabled && listInside) return false;
  if (listEnabled) return rightListOverlay;
  return canvasPreference;
}

/** 播放器弹幕设置里明确选位置时保持列表开启。 */
export function selectSingleListPlacement(placement: SingleDanmakuListMode): SingleListState {
  return { enabled: true, mode: placement };
}

/** 单路与多路共用同一套版式选择：分列弹幕开启时使用全竖排，否则使用默认版式。 */
export function chatLayoutTree(count: number, columnChat: boolean): SplitNode {
  const n = Math.max(1, Math.min(4, count));
  if (n <= 1) return buildTree(1);
  return columnChat ? portraitTree(n) : buildTree(n);
}

/**
 * 清理阅读和临时状态用的布局标识：切布局、切单路位置或开关列表时变化，
 * 拖列宽、全屏、紧凑模式和换位保持不变。
 */
export function chatLayoutKey(options: {
  columns: boolean;
  count: number;
  variant: LayoutVariant;
  singleList: boolean;
  listInside: boolean;
}): string {
  if (options.columns) return `columns:${options.count}:${options.variant}`;
  if (options.singleList) return options.listInside ? "single:inside" : "single:right";
  return "";
}
