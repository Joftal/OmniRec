/**
 * 分屏布局：二叉分割树。
 * 叶子只记「显示位置」（0..count-1），房间顺序由 WatchPage 的 order 数组维护，
 * 这样交换两个格子只是换房间，不碰后端的 slot 与转封装进程。
 */
export type Leaf = { kind: "leaf"; index: number };
export type Split = {
  kind: "split";
  /** row = 左右分（切宽度），col = 上下分（切高度）。 */
  dir: "row" | "col";
  ratio: number;
  /** 双击分割线复位用。 */
  base: number;
  a: SplitNode;
  b: SplitNode;
};
export type SplitNode = Leaf | Split;

export type Rect = { left: number; top: number; width: number; height: number };

export type Divider = {
  path: string;
  dir: "row" | "col";
  ratio: number;
  base: number;
  avail: number;
  /** 当前分割方向上左右/上下子树需要并排容纳的叶子列数/行数。 */
  aLeaves: number;
  bLeaves: number;
  rect: Rect;
};

export type Variant = "default" | "alt";
export type LayoutVariant = Variant | "portrait";

export const STAGE_PAD = 10;
export const STAGE_GAP = 10;
export const MIN_CELL_WIDTH = 272;
export const MIN_CELL_HEIGHT = 124;
export const MIN_RATIO = 0.2;
export const MAX_RATIO = 0.8;

const leaf = (index: number): Leaf => ({ kind: "leaf", index });
const split = (dir: Split["dir"], ratio: number, a: SplitNode, b: SplitNode): Split => ({
  kind: "split",
  dir,
  ratio,
  base: ratio,
  a,
  b,
});

/** 默认版式：1 全屏；2 左右；3 上大下二；4 田字。variant 是同一路数下的另一种分法。 */
export function buildTree(count: number, variant: Variant = "default"): SplitNode {
  const n = Math.max(1, Math.min(4, count));
  if (n === 1) return leaf(0);
  if (n === 2) {
    return variant === "alt"
      ? split("col", 0.5, leaf(0), leaf(1))
      : split("row", 0.5, leaf(0), leaf(1));
  }
  if (n === 3) {
    return variant === "alt"
      ? split("row", 0.62, leaf(0), split("col", 0.5, leaf(1), leaf(2)))
      : split("col", 0.62, leaf(0), split("row", 0.5, leaf(1), leaf(2)));
  }
  return split(
    "col",
    0.5,
    split("row", 0.5, leaf(0), leaf(1)),
    split("row", 0.5, leaf(2), leaf(3)),
  );
}

/** 竖屏优先：把画面排成竖条，每条尽量占满高度，避免竖屏被压扁。 */
export function portraitTree(count: number): SplitNode {
  const n = Math.max(1, Math.min(4, count));
  if (n === 1) return leaf(0);
  if (n === 2) return split("row", 0.5, leaf(0), leaf(1));
  if (n === 3) return split("row", 1 / 3, leaf(0), split("row", 0.5, leaf(1), leaf(2)));
  return split(
    "row",
    0.25,
    leaf(0),
    split("row", 1 / 3, leaf(1), split("row", 0.5, leaf(2), leaf(3))),
  );
}

export function leafIndices(node: SplitNode): number[] {
  if (node.kind === "leaf") return [node.index];
  return [...leafIndices(node.a), ...leafIndices(node.b)];
}

export function leafCount(node: SplitNode): number {
  return leafIndices(node).length;
}

/** 紧凑模式：不留外圈与缝，画面彼此相接。 */
export type LayoutOptions = {
  /** 外圈留白，默认 STAGE_PAD。 */
  pad?: number;
  /** 格子之间的缝，默认 STAGE_GAP。 */
  gap?: number;
  /** 分割线的可拖拽厚度；缝为 0 时线仍要能悬浮出现，所以单独给厚度。 */
  hit?: number;
  /** 缩略图保留原始比例，不受实际播放器的最小宽高限制。 */
  preview?: boolean;
};

function countAlignedDividers(node: SplitNode, dir: Split["dir"]): number {
  if (node.kind === "leaf" || node.dir !== dir) return 0;
  return 1 + countAlignedDividers(node.a, dir) + countAlignedDividers(node.b, dir);
}

/**
 * 统计子树在指定分割方向上并排需要的叶子列数/行数：
 * 同方向分割相加（左右/上下并排），垂直方向分割取较大值（共享同一宽度/高度）。
 */
export function countAxisLeaves(node: SplitNode, axis: Split["dir"]): number {
  if (node.kind === "leaf") return 1;
  const a = countAxisLeaves(node.a, axis);
  const b = countAxisLeaves(node.b, axis);
  return node.dir === axis ? a + b : Math.max(a, b);
}

/** 拖动只改比例，布局选项由实际分割方向决定，旧存档也能直接识别。 */
export function layoutVariant(tree: SplitNode): LayoutVariant {
  if (tree.kind === "leaf") return "default";
  const count = leafCount(tree);
  if (count >= 3 && countAlignedDividers(tree, "row") === count - 1) return "portrait";
  if ((count === 2 && tree.dir === "col") || (count === 3 && tree.dir === "row")) return "alt";
  return "default";
}

/** 按容器尺寸算出每个叶子的像素矩形，以及每条分割线的可拖拽区域。 */
export function computeLayout(tree: SplitNode, width: number, height: number, options?: LayoutOptions) {
  const pad = options?.pad ?? STAGE_PAD;
  const gap = options?.gap ?? STAGE_GAP;
  // 有缝时拖拽区就是缝本身；无缝时留一条更薄的命中带，悬浮才画线。
  const hit = Math.max(gap, options?.hit ?? 8);
  const cells = new Map<number, Rect>();
  const dividers: Divider[] = [];
  const walk = (node: SplitNode, rect: Rect, path: string) => {
    if (node.kind === "leaf") {
      cells.set(node.index, rect);
      return;
    }
    const size = node.dir === "row" ? rect.width : rect.height;
    const firstDividers = countAlignedDividers(node.a, node.dir);
    const secondDividers = countAlignedDividers(node.b, node.dir);
    // 同轴子树的比例只分配画面尺寸；每条缝预留一次。
    const dividerCount = firstDividers + secondDividers + 1;
    const spacing = Math.min(gap, size / dividerCount);
    const avail = Math.max(0, size - spacing * dividerCount);
    // 外层分隔条移动或退出全屏都会改变内层可分配空间，逐层重新约束。
    const ratio = options?.preview ? node.ratio : clampRatio(
      node.ratio, node.dir, avail, countAxisLeaves(node.a, node.dir), countAxisLeaves(node.b, node.dir),
    );
    const firstContent = Math.min(avail, Math.round(avail * ratio));
    const first = firstContent + spacing * firstDividers;
    const second = avail - firstContent + spacing * secondDividers;
    const overhang = (hit - spacing) / 2;
    if (node.dir === "row") {
      walk(node.a, { left: rect.left, top: rect.top, width: first, height: rect.height }, path + "a");
      walk(
        node.b,
        { left: rect.left + first + spacing, top: rect.top, width: second, height: rect.height },
        path + "b",
      );
      dividers.push({
        path,
        dir: "row",
        ratio,
        base: node.base,
        avail,
        aLeaves: countAxisLeaves(node.a, "row"),
        bLeaves: countAxisLeaves(node.b, "row"),
        rect: { left: rect.left + first - overhang, top: rect.top, width: hit, height: rect.height },
      });
    } else {
      walk(node.a, { left: rect.left, top: rect.top, width: rect.width, height: first }, path + "a");
      walk(
        node.b,
        { left: rect.left, top: rect.top + first + spacing, width: rect.width, height: second },
        path + "b",
      );
      dividers.push({
        path,
        dir: "col",
        ratio,
        base: node.base,
        avail,
        aLeaves: countAxisLeaves(node.a, "col"),
        bLeaves: countAxisLeaves(node.b, "col"),
        rect: { left: rect.left, top: rect.top + first - overhang, width: rect.width, height: hit },
      });
    }
  };
  walk(
    tree,
    {
      left: pad,
      top: pad,
      width: Math.max(0, width - pad * 2),
      height: Math.max(0, height - pad * 2),
    },
    "",
  );
  return { cells, dividers };
}

/** 路径用 a/b 串表示（如 "ab"）：从根往左第一个孩子是 a。 */
export function updateRatio(tree: SplitNode, path: string, ratio: number): SplitNode {
  if (tree.kind === "leaf") return tree;
  if (path.length === 0) return { ...tree, ratio: Math.min(MAX_RATIO, Math.max(MIN_RATIO, ratio)) };
  const step = path[0];
  const rest = path.slice(1);
  return step === "a"
    ? { ...tree, a: updateRatio(tree.a, rest, ratio) }
    : { ...tree, b: updateRatio(tree.b, rest, ratio) };
}

export function resetRatio(tree: SplitNode, path: string): SplitNode {
  if (tree.kind === "leaf") return tree;
  if (path.length === 0) return { ...tree, ratio: tree.base };
  const step = path[0];
  const rest = path.slice(1);
  return step === "a"
    ? { ...tree, a: resetRatio(tree.a, rest) }
    : { ...tree, b: resetRatio(tree.b, rest) };
}

/**
 * 拖动时按像素限制比例：既守住 0.2–0.8，也保证两侧子树里的每个叶子格都不小于最小尺寸。
 * 3/4 列竖屏布局中右侧子树有 2/3 列并排，需要按叶子列数预留 `minCell * leafCount`；
 * 容器本身放不下所有最小尺寸时按叶子数比例优雅降级，绝不产出 NaN 或倒置区间。
 */
export function clampRatio(
  ratio: number,
  dir: Split["dir"],
  avail: number,
  aLeaves = 1,
  bLeaves = 1,
): number {
  const minCell = dir === "row" ? MIN_CELL_WIDTH : MIN_CELL_HEIGHT;
  const aCount = Number.isFinite(aLeaves) && aLeaves >= 1 ? Math.max(1, Math.floor(aLeaves)) : 1;
  const bCount = Number.isFinite(bLeaves) && bLeaves >= 1 ? Math.max(1, Math.floor(bLeaves)) : 1;
  const leafRatio = aCount / (aCount + bCount);
  if (!Number.isFinite(ratio)) return leafRatio;
  const minA = minCell * aCount;
  const minB = minCell * bCount;
  const totalMin = minA + minB;
  if (!(avail > 0) || avail < totalMin) {
    return Math.min(MAX_RATIO, Math.max(MIN_RATIO, leafRatio));
  }
  const min = Math.max(MIN_RATIO, minA / avail);
  const max = Math.min(MAX_RATIO, 1 - minB / avail);
  if (min > max) {
    return Math.min(MAX_RATIO, Math.max(MIN_RATIO, leafRatio));
  }
  return Math.min(Math.max(ratio, min), max);
}

export type SavedLayout = { count: number; tree: SplitNode; rooms: (string | null)[] };

/** 结构校验：脏数据（缺字段、dir 不对、children 不是节点）直接拒绝，避免渲染时炸掉。 */
function isTreeShape(node: unknown): node is SplitNode {
  if (!node || typeof node !== "object") return false;
  const value = node as { kind?: unknown; index?: unknown; dir?: unknown; ratio?: unknown; a?: unknown; b?: unknown };
  if (value.kind === "leaf") return typeof value.index === "number" && Number.isInteger(value.index);
  if (value.kind !== "split") return false;
  if (value.dir !== "row" && value.dir !== "col") return false;
  if (typeof value.ratio !== "number" || !Number.isFinite(value.ratio)) return false;
  return isTreeShape(value.a) && isTreeShape(value.b);
}

/** 读回持久化的布局；结构不合法就当没存过，绝不因为脏数据崩掉观看页。 */
export function parseLayout(raw: string | null): SavedLayout | null {
  if (!raw) return null;
  try {
    const data = JSON.parse(raw) as Partial<SavedLayout> & { version?: number };
    if (data.version !== 1) return null;
    if (typeof data.count !== "number" || !Number.isInteger(data.count)) return null;
    // 用户把格子全关掉也要记住「空布局」，否则下次回来会复活上一次的房间。
    if (data.count === 0) return { count: 0, tree: buildTree(1), rooms: [] };
    if (!data.tree) return null;
    if (data.count < 1 || data.count > 4) return null;
    if (!isTreeShape(data.tree)) return null;
    const count = data.count;
    const leaves = leafIndices(data.tree);
    if (leaves.length !== count) return null;
    if (new Set(leaves).size !== leaves.length) return null;
    if (leaves.some((index) => index < 0 || index >= count)) return null;
    if (!Array.isArray(data.rooms) || data.rooms.length < count) return null;
    const rooms = data.rooms.slice(0, count);
    if (rooms.some((room) => typeof room !== "string" || room.trim().length === 0)) return null;
    if (new Set(rooms).size !== count) return null;
    return {
      count,
      tree: sanitizeTree(data.tree),
      rooms: rooms as string[],
    };
  } catch {
    return null;
  }
}

/** 比例夹到合法区间；路径损坏的节点退化成叶子，避免渲染时死循环。 */
function sanitizeTree(node: SplitNode): SplitNode {
  if (node.kind === "leaf") return { kind: "leaf", index: node.index };
  return {
    kind: "split",
    dir: node.dir === "col" ? "col" : "row",
    ratio: Number.isFinite(node.ratio) ? Math.min(MAX_RATIO, Math.max(MIN_RATIO, node.ratio)) : 0.5,
    base: Number.isFinite(node.base) ? Math.min(MAX_RATIO, Math.max(MIN_RATIO, node.base)) : 0.5,
    a: sanitizeTree(node.a),
    b: sanitizeTree(node.b),
  };
}

export function serializeLayout(count: number, tree: SplitNode, rooms: (string | null)[]): string {
  return JSON.stringify({ version: 1, count, tree, rooms: rooms.slice(0, count) });
}

export const DRAG_SWAP_THRESHOLD_PX = 4;

export type DragTrack = {
  startX: number;
  startY: number;
  x: number;
  y: number;
  moved: boolean;
};

/** 记录 pointerdown 起点；后续 move 只更新当前位置，起点永不覆写。 */
export function beginDragTrack(x: number, y: number): DragTrack {
  return { startX: x, startY: y, x, y, moved: false };
}

/** 用相对 pointerdown 起点的累计曼哈顿位移判断是否已开始拖拽。 */
export function moveDragTrack(
  track: DragTrack,
  x: number,
  y: number,
  threshold = DRAG_SWAP_THRESHOLD_PX,
): DragTrack {
  const moved =
    track.moved || Math.abs(x - track.startX) + Math.abs(y - track.startY) > threshold;
  return { ...track, x, y, moved };
}

/** 落点换位：只有累计移动超过阈值且目标格不同于源格才交换。 */
export function resolveDragSwap(
  fromIndex: number,
  targetIndex: number | null,
  moved: boolean,
): number | null {
  if (
    !moved ||
    targetIndex === null ||
    targetIndex === fromIndex ||
    !Number.isInteger(fromIndex) ||
    !Number.isInteger(targetIndex) ||
    fromIndex < 0 ||
    targetIndex < 0
  ) {
    return null;
  }
  return targetIndex;
}

/** Apply a completed backend command to the layout that exists when it finishes. */
export function applyRoomOpen(
  rooms: (string | null)[], room: string, previous: string | null | undefined, target: number,
): (string | null)[] {
  if (rooms.includes(room)) return rooms;
  const index = previous ? rooms.indexOf(previous) : target;
  if (index < 0 || index >= rooms.length || rooms[index] !== previous) return [...rooms, room];
  return rooms.map((id, i) => i === index ? room : id);
}
