export type AutoMergeGroupAction = "preview" | "dismiss" | "merge";

/**
 * 自动合并待办的操作锁与刷新信号放在模块级：用户点「后台运行」后切页签、
 * 甚至切离任务主页面导致组件卸载，进行中的合并锁与终态通知仍然有效；
 * 重新进入任务页时读取同一份锁状态，合并结束则由当前挂载的页面刷新。
 */
const locks = new Map<string, AutoMergeGroupAction>();
let snapshot: Readonly<Record<string, AutoMergeGroupAction>> = Object.freeze({});
const actionListeners = new Set<() => void>();
const refreshListeners = new Set<() => void>();

function publish() {
  snapshot = Object.freeze(Object.fromEntries(locks));
  for (const listener of [...actionListeners]) listener();
}

export function subscribeAutoMergeActions(listener: () => void): () => void {
  actionListeners.add(listener);
  return () => {
    actionListeners.delete(listener);
  };
}

export function getAutoMergeActionsSnapshot(): Readonly<Record<string, AutoMergeGroupAction>> {
  return snapshot;
}

export function acquireAutoMergeAction(groupId: string, action: AutoMergeGroupAction): boolean {
  if (locks.has(groupId)) return false;
  locks.set(groupId, action);
  publish();
  return true;
}

export function releaseAutoMergeAction(groupId: string, action: AutoMergeGroupAction): void {
  if (locks.get(groupId) !== action) return;
  locks.delete(groupId);
  publish();
}

export function subscribeAutoMergeRefresh(listener: () => void): () => void {
  refreshListeners.add(listener);
  return () => {
    refreshListeners.delete(listener);
  };
}

/** 通知当前已挂载的任务页刷新；返回是否至少通知到一个订阅者。 */
export function requestAutoMergeRefresh(): boolean {
  let delivered = false;
  for (const listener of [...refreshListeners]) {
    try {
      listener();
      delivered = true;
    } catch {
      // 单个订阅者异常不应阻止其他订阅者刷新。
    }
  }
  return delivered;
}
