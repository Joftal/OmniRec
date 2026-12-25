import type { ListFilters, SortMap, TaskTab } from "./taskListLogic";

export type TasksViewMemory = {
  tab: TaskTab;
  filters: ListFilters;
  sorts: SortMap;
  historyLimit: number;
  /** “仅看实际录制”的返回上下文与临时视图一起跨页保存在会话内。 */
  recordingsReturn?: { tab: TaskTab; filters: ListFilters } | null;
};

/**
 * 仅保存在当前渲染进程内存里的任务页上下文（页签、筛选、排序与历史分页上限），
 * 用于切离主页面再返回时恢复；不落盘、不包含弹框、选中抽屉、搜索弹窗或任何凭据。
 */
let memory: TasksViewMemory | null = null;

function cloneSorts(sorts: SortMap): SortMap {
  return {
    running: { ...sorts.running },
    queued: { ...sorts.queued },
    pending: { ...sorts.pending },
    history: { ...sorts.history },
  };
}

export function recallTasksView(): TasksViewMemory | null {
  if (!memory) return null;
  const restored: TasksViewMemory = {
    tab: memory.tab,
    filters: { ...memory.filters },
    sorts: cloneSorts(memory.sorts),
    historyLimit: memory.historyLimit,
  };
  if (memory.recordingsReturn) {
    restored.recordingsReturn = {
      tab: memory.recordingsReturn.tab,
      filters: { ...memory.recordingsReturn.filters },
    };
  }
  return restored;
}

export function rememberTasksView(snapshot: TasksViewMemory): void {
  const stored: TasksViewMemory = {
    tab: snapshot.tab,
    filters: { ...snapshot.filters },
    sorts: cloneSorts(snapshot.sorts),
    historyLimit: snapshot.historyLimit,
  };
  if (snapshot.recordingsReturn) {
    stored.recordingsReturn = {
      tab: snapshot.recordingsReturn.tab,
      filters: { ...snapshot.recordingsReturn.filters },
    };
  }
  memory = stored;
}

/**
 * 单房临时视图（seed）只覆盖当前展示，不写入长期记忆；
 * 只有用户离开临时视图或正常浏览时才更新记忆，避免返回任务页丢失原筛选/分页。
 */
export function rememberTasksViewIfActive(
  persist: boolean,
  snapshot: TasksViewMemory,
): void {
  if (!persist) return;
  rememberTasksView(snapshot);
}
