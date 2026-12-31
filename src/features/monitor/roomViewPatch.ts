import type { RoomView } from "../../lib/ipc";

/**
 * 监控页的增量更新只替换真正变化的房间：
 * - 事件带完整 RoomView，按 room.id 找到旧行替换；
 * - 全量刷新时复用未变化的旧对象，避免行组件因为新对象引用而重渲染。
 */
export function sameRoomView(a: RoomView, b: RoomView): boolean {
  if (a === b) return true;
  return JSON.stringify(a) === JSON.stringify(b);
}

/** 返回新数组；列表里没有这个房间时返回 null，调用方回退到全量刷新。*/
export function patchRoomView(list: RoomView[], next: RoomView): RoomView[] | null {
  const index = list.findIndex((view) => view.room.id === next.room.id);
  if (index < 0) return null;
  if (sameRoomView(list[index], next)) return list;
  const copy = list.slice();
  copy[index] = next;
  return copy;
}

/** 合并一次全量列表：内容相同的房间保留旧对象引用。*/
export function mergeRoomViews(prev: RoomView[], next: RoomView[]): RoomView[] {
  const byId = new Map(prev.map((view) => [view.room.id, view]));
  let changed = prev.length !== next.length;
  const merged = next.map((view, index) => {
    const old = byId.get(view.room.id);
    if (!old) {
      changed = true;
      return view;
    }
    // 内容一致就复用旧对象：行缓存靠引用相等判断这一行没变。
    if (sameRoomView(old, view)) {
      if (prev[index] !== old) changed = true;
      return old;
    }
    changed = true;
    return view;
  });
  if (!changed && prev.every((view, index) => merged[index] === view)) return prev;
  return merged;
}

/** 单房间事件立即登记到在途快照，按 ID 合并后再向 UI 发布。成员和顺序由快照决定。 */
export class RoomViewSync {
  private rows: RoomView[] = [];
  private positions = new Map<string, number>();
  private pending = new Set<Map<string, RoomView>>();
  private queued = new Map<string, RoomView>();
  private paused = false;
  private timer?: ReturnType<typeof setTimeout>;

  /** 用户操作需要即时读到最新房态，即使尚未到批量发布时间。 */
  get current(): RoomView[] {
    let next = this.rows;
    for (const [id, view] of this.queued) {
      const index = this.positions.get(id);
      if (index === undefined || sameRoomView(next[index], view)) continue;
      if (next === this.rows) next = this.rows.slice();
      next[index] = view;
    }
    this.queued.clear();
    this.rows = next;
    return next;
  }

  set current(next: RoomView[]) {
    this.queued.clear();
    this.rows = next;
    this.positions = new Map(next.map((view, index) => [view.room.id, index]));
  }

  enqueue(view: RoomView, publish: (rows: RoomView[]) => void): boolean {
    const id = view.room.id;
    for (const changes of this.pending) changes.set(id, view);
    if (!this.positions.has(id)) return false;
    this.queued.set(id, view);
    if (this.paused) return true;
    // 固定时间窗而非防抖，连续来事件也不会无限推迟刷新。
    this.timer ??= setTimeout(() => {
      this.timer = undefined;
      publish(this.current);
    }, 32);
    return true;
  }

  /** 隐藏时每个 ID 只留最新值。恢复时发布一次，包含操作期间已提前读取的行。 */
  setPaused(paused: boolean, publish: (rows: RoomView[]) => void) {
    if (this.paused === paused) return;
    this.paused = paused;
    clearTimeout(this.timer);
    this.timer = undefined;
    if (!paused) publish(this.current);
  }

  dispose() {
    this.paused = false;
    clearTimeout(this.timer);
    this.timer = undefined;
    this.queued.clear();
    this.pending.clear();
  }

  async refresh(fetch: () => Promise<RoomView[]>): Promise<RoomView[]> {
    const changes = new Map<string, RoomView>();
    this.pending.add(changes);
    try {
      const snapshot = await fetch();
      if (!this.pending.has(changes)) return this.current;
      // 观看页挂载和用户操作可能并行读取。新请求先成功时，作废尚未返回的旧请求。
      for (const earlier of this.pending) {
        if (earlier === changes) break;
        this.pending.delete(earlier);
      }
      const latest = snapshot.map((view) => changes.get(view.room.id) ?? view);
      // 请求前的事件已由快照覆盖，请求后的事件已在 latest 中。不能再回放旧队列。
      this.current = mergeRoomViews(this.rows, latest);
      return this.current;
    } finally {
      this.pending.delete(changes);
    }
  }
}
