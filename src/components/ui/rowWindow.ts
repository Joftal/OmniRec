export const ROW_H = 76;
const OVERSCAN = 4;

/** 前缀和只在顺序或实测高度变化时重建。末项同时是整个列表的高度。 */
export function rowOffsets(ids: string[], heights: ReadonlyMap<string, number>, estimate = ROW_H) {
  const offsets = [0];
  for (const id of ids) offsets.push(offsets[offsets.length - 1] + (heights.get(id) ?? estimate));
  return offsets;
}

function rowAt(offsets: number[], y: number) {
  let lo = 0;
  let hi = offsets.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid + 1] <= y) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

export function rowWindow(offsets: number[], top: number, height: number, pinned: number) {
  const count = offsets.length - 1;
  const start = Math.max(0, rowAt(offsets, top) - OVERSCAN);
  const end = Math.min(count, rowAt(offsets, top + height) + OVERSCAN + 1);
  const indices = Array.from({ length: end - start }, (_, i) => start + i);
  if (pinned >= 0 && pinned < start) indices.unshift(pinned);
  if (pinned >= end && pinned < count) indices.push(pinned);
  return indices;
}
