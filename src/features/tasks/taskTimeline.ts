import type { TaskEvent } from "../../lib/bindings/TaskEvent";

/** 单次轮询最多追赶的分页数；剩余积压留到下一拍继续，避免长时间阻塞主线程。 */
export const TIMELINE_CATCHUP_PAGE_LIMIT = 5;
/** 时间线在内存中保留的事件上限；更早的事件仍可通过“加载更早”继续查看。 */
export const TIMELINE_MAX_EVENTS = 2000;

export type TimelinePage = {
  events: readonly TaskEvent[];
  hasMore: boolean;
};

export type TimelineWindow = {
  events: TaskEvent[];
  before: TaskEvent | undefined;
  after: number | null;
  hasOlder: boolean;
  /** 用户主动加载过更早历史后暂停自动追加，避免定时轮询把刚查看的旧事件顶走。 */
  pinnedOlder: boolean;
  /**
   * 自动追加淘汰的较旧事件：仅用于加载更早期间新事件先到时补齐窗口接合处，
   * 防止合并出内部缺口；加载更早页成功后即丢弃，不参与页面展示。
   */
  evictedOlder?: TaskEvent[];
};

/** 合并两段事件，按 id 去重并按时间正序排列；后传入的覆盖旧状态。 */
export function mergeTimelineEvents(
  current: readonly TaskEvent[],
  incoming: readonly TaskEvent[],
): TaskEvent[] {
  const map = new Map<number, TaskEvent>();
  for (const event of current) map.set(event.id, event);
  for (const event of incoming) map.set(event.id, event);
  return [...map.values()].sort((a, b) => a.at - b.at || a.id - b.id);
}

/**
 * 追加较新事件时保留最新窗口：超出上限从最旧一侧淘汰，并告知调用方把
 * 更早的历史标记为仍可加载，避免占用无界内存。
 */
export function appendTimelineEvents(
  current: readonly TaskEvent[],
  incoming: readonly TaskEvent[],
  max: number = TIMELINE_MAX_EVENTS,
): { events: TaskEvent[]; droppedOlder: boolean } {
  const merged = mergeTimelineEvents(current, incoming);
  if (merged.length <= max) return { events: merged, droppedOlder: false };
  return { events: merged.slice(merged.length - max), droppedOlder: true };
}

/**
 * 向前加载历史时保留最早窗口：超出上限从最新一侧淘汰，让用户能持续向更早翻页。
 */
export function prependTimelineEvents(
  current: readonly TaskEvent[],
  incoming: readonly TaskEvent[],
  max: number = TIMELINE_MAX_EVENTS,
): { events: TaskEvent[]; droppedNewer: boolean } {
  const merged = mergeTimelineEvents(current, incoming);
  if (merged.length <= max) return { events: merged, droppedNewer: false };
  return { events: merged.slice(0, max), droppedNewer: true };
}

export function emptyTimelineWindow(): TimelineWindow {
  return { events: [], before: undefined, after: null, hasOlder: false, pinnedOlder: false };
}

export function initialTimelineWindow(
  page: TimelinePage,
  max: number = TIMELINE_MAX_EVENTS,
): TimelineWindow {
  const merged = mergeTimelineEvents([], page.events);
  const dropped = merged.length > max;
  const events = dropped ? merged.slice(merged.length - max) : merged;
  return {
    events,
    before: events[0],
    after: events.reduce((id, event) => Math.max(id, event.id), 0),
    hasOlder: page.hasMore || dropped,
    pinnedOlder: false,
  };
}

/**
 * 合并一次较新事件的追赶结果。用户正在查看手动加载的更早历史时，直接放弃
 * 自动追加，既不让轮询顶走旧事件，也不推进游标制造中间缺口。
 */
export function appendTimelineWindow(
  window: TimelineWindow,
  incoming: readonly TaskEvent[],
  after: number,
  max: number = TIMELINE_MAX_EVENTS,
): { window: TimelineWindow; droppedOlder: boolean } {
  if (window.pinnedOlder) return { window, droppedOlder: false };
  const { events, droppedOlder } = appendTimelineEvents(window.events, incoming, max);
  let evictedOlder = window.evictedOlder;
  if (droppedOlder) {
    const merged = mergeTimelineEvents(window.events, incoming);
    const evicted = merged.slice(0, Math.max(0, merged.length - max));
    if (evicted.length > 0) {
      evictedOlder = mergeTimelineEvents(window.evictedOlder ?? [], evicted).slice(-max);
    }
  }
  const next: TimelineWindow = {
    ...window,
    events,
    // 空首载后首批事件到来或时钟回拨把更早事件排在队首时，游标与真实首项保持一致。
    before: events[0] ?? window.before,
    after,
    hasOlder: window.hasOlder || droppedOlder,
  };
  if (evictedOlder && evictedOlder.length > 0) next.evictedOlder = evictedOlder;
  else delete next.evictedOlder;
  return { droppedOlder, window: next };
}

/**
 * 合并一页更早历史：窗口超限时淘汰最新一侧，因此游标必须退到最后一条仍在
 * 窗口内的事件，后续追赶才不会跳过被淘汰的新事件形成中间缺口。
 */
export function prependTimelineWindow(
  window: TimelineWindow,
  page: TimelinePage,
  max: number = TIMELINE_MAX_EVENTS,
): { window: TimelineWindow; droppedNewer: boolean; added: boolean } {
  if (page.events.length === 0) {
    return {
      window: { ...window, hasOlder: page.hasMore },
      droppedNewer: false,
      added: false,
    };
  }
  const base = window.evictedOlder?.length
    ? mergeTimelineEvents(window.events, window.evictedOlder)
    : window.events;
  const { events, droppedNewer } = prependTimelineEvents(base, page.events, max);
  const lastKept = events.at(-1);
  const next: TimelineWindow = {
    ...window,
    events,
    before: events[0],
    after: droppedNewer && lastKept ? lastKept.id : window.after,
    hasOlder: page.hasMore,
    pinnedOlder: true,
  };
  delete next.evictedOlder;
  return {
    droppedNewer,
    added: true,
    window: next,
  };
}

export function shouldPollTimelineWindow(
  pinnedOlder: boolean,
  active: boolean,
  hasNewerBacklog: boolean,
): boolean {
  return !pinnedOlder && (active || hasNewerBacklog);
}

/**
 * StrictMode 的 setup→cleanup→setup 会排队两个微任务：先检查本轮是否已取消，
 * 只有仍有效的挂载才消费“回到最新后跳过初始追赶”标记，避免第一次取消的微任务
 * 提前清掉标记导致第二次挂载重复请求最新事件页。
 */
export function initialDetailFetchDecision(
  cancelled: boolean,
  skipRef: { current: boolean },
): boolean {
  if (cancelled) return false;
  const skip = skipRef.current;
  skipRef.current = false;
  return !skip;
}
