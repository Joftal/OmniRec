import type { RunView } from "../../lib/bindings/RunView";
import type { TaskView } from "../../lib/bindings/TaskView";
import { isRetryCancellation } from "../../lib/retryCancellation.ts";
import { ACTIVE_RUN_STATES, isCancelableTask } from "./taskDetail.ts";

export { isRetryCancellation } from "../../lib/retryCancellation.ts";

export type RetryActionKind = "burn" | "finalize" | "post";

export type RetryActionTimers = {
  setTimeout(handler: () => void, delayMs: number): number;
  clearTimeout(handle: number): void;
};

const defaultTimers: RetryActionTimers = {
  setTimeout: (handler, delayMs) => window.setTimeout(handler, delayMs),
  clearTimeout: (handle) => window.clearTimeout(handle),
};

type ActiveRetry = { taskId: string; sessionId: string };
const activeRetries: ActiveRetry[] = [];
const retryGuardListeners = new Set<() => void>();

function publishRetryGuards() {
  for (const listener of [...retryGuardListeners]) listener();
}

export function subscribeRetryGuards(listener: () => void): () => void {
  retryGuardListeners.add(listener);
  return () => {
    retryGuardListeners.delete(listener);
  };
}

export function activeRetryBusyKeys(): Set<string> {
  const keys = new Set<string>();
  for (const item of activeRetries) {
    keys.add(`retry:${item.taskId}`);
    keys.add(`retry-session:${item.sessionId}`);
  }
  return keys;
}

export function hasSessionRetry(
  taskId: string | null | undefined,
  sessionId: string | null | undefined,
): boolean {
  return activeRetries.some(
    (item) =>
      (!!taskId && item.taskId === taskId) || (!!sessionId && item.sessionId === sessionId),
  );
}

/**
 * 同会话重试的模块级保护：即使离开任务页再返回，旧失败任务短暂仍在快照里，
 * 也不会再次进入同一场次的重试请求；终态通知与释放仍由原请求收尾。
 */
export function acquireSessionRetry(taskId: string, sessionId: string): boolean {
  if (!taskId || !sessionId || hasSessionRetry(taskId, sessionId)) return false;
  activeRetries.push({ taskId, sessionId });
  publishRetryGuards();
  return true;
}

export function releaseSessionRetry(taskId: string, sessionId: string): void {
  const index = activeRetries.findIndex(
    (item) => item.taskId === taskId && item.sessionId === sessionId,
  );
  if (index < 0) return;
  activeRetries.splice(index, 1);
  publishRetryGuards();
}

export function retryStartedNoticeKey(kind: string): string {
  return kind === "finalize" ? "tasks.retryFinalizeRequested" : "tasks.retryRequested";
}

export function retryDoneNoticeKey(kind: RetryActionKind): string {
  if (kind === "burn") return "tasks.retryBurnDone";
  if (kind === "finalize") return "tasks.retryFinalizeDone";
  return "tasks.retryDone";
}

/** post_cancel 返回 0 表示任务在确认期间已结束或无需取消，不能提示已请求取消。 */
export function cancelFeedbackKey(count: number): string {
  return count > 0 ? "tasks.cancelRequested" : "tasks.cancelNothing";
}

/** 单个任务自己的重试锁（任务键或同会话键）；同场其他片段忙碌不会锁住它。 */
export function isTaskRetryBusy(
  task: Pick<TaskView, "id" | "sessionId">,
  busyKeys: ReadonlySet<string>,
): boolean {
  return (
    busyKeys.has(`retry:${task.id}`) ||
    (!!task.sessionId && busyKeys.has(`retry-session:${task.sessionId}`))
  );
}

/** 单个任务自己的取消锁；旧失败任务的 retry 锁不会禁用可取消的新任务。 */
export function isTaskCancelBusy(
  task: Pick<TaskView, "id">,
  busyKeys: ReadonlySet<string>,
): boolean {
  return busyKeys.has(`cancel:${task.id}`);
}

/**
 * 详情抽屉只按当前选中 Run 自己的操作键判断忙碌，不再被其他任务的长操作全局锁死。
 * 重试进行中时 Run 可能仍保留被重试的旧失败任务及其 retry 锁；只要当前已有
 * 可取消的新运行任务，就只按该新任务的 cancel 键判断，避免旧任务锁住取消按钮。
 * 逐任务的按钮禁用使用 isTaskRetryBusy / isTaskCancelBusy，避免多片段混态互相连坐。
 */
export function runDetailBusy(
  run: Pick<RunView, "id" | "tasks"> | null | undefined,
  busyKeys: ReadonlySet<string>,
  stale: boolean,
): boolean {
  if (stale) return true;
  if (!run) return false;
  if (busyKeys.has(`stop:${run.id}`)) return true;
  const activeCancelable = run.tasks.find(isCancelableTask);
  if (activeCancelable) {
    return isTaskCancelBusy(activeCancelable, busyKeys);
  }
  return run.tasks.some(
    (task) =>
      (task.state === "failed" || task.state === "interrupted") &&
      isTaskRetryBusy(task, busyKeys),
  );
}

/** 延后定位只在目标 Run 真正进入活动/排队状态时跳转；等待启动时继续轮询，动作结束仍未出现则放弃。 */
export function retryRevealDecision(
  run: Pick<RunView, "state"> | null | undefined,
  pending: boolean,
): "reveal" | "wait" | "stop" {
  if (run && ACTIVE_RUN_STATES.has(run.state)) return "reveal";
  return pending ? "wait" : "stop";
}

export type RetryActionOptions = {
  kind: RetryActionKind;
  run: () => Promise<unknown>;
  notifyStarted: (kind: RetryActionKind) => void;
  notifySucceeded: (kind: RetryActionKind) => void;
  notifyFailed: (kind: RetryActionKind, error: unknown) => void;
  /** 明确取消终态使用信息级提示；未提供时退回 notifyFailed。 */
  notifyCancelled?: (kind: RetryActionKind, error: unknown) => void;
  /** 延迟定位；回调参数可确认动作是否仍在途（慢启动轮询用）。 */
  reveal: (isPending: () => boolean) => void;
  refresh: () => void;
  release: () => void;
  isMounted: () => boolean;
  /** 用户导航序号：提交后用户切去其它页面/任务时，延迟的 reveal 不再拉回。 */
  navigationToken?: () => number;
  delayMs?: number;
  timers?: RetryActionTimers;
};

/**
 * 统一重试命令的前端生命周期：
 * - 提交后立刻提示并延迟切到「进行中」，让用户能及时看到/取消正在重试的任务；
 * - 终态只通知一次（成功 / 已取消 / 失败），且通知不依赖组件仍挂载；
 * - 完成/失败/取消只刷新数据，不再改写页签或筛选，避免抢回用户后来的导航。
 */
export function startRetryAction(options: RetryActionOptions): void {
  const timers = options.timers ?? defaultTimers;
  const delayMs = options.delayMs ?? 250;
  let settled = false;
  const startNavigation = options.navigationToken?.();
  options.notifyStarted(options.kind);
  const revealTimer = timers.setTimeout(() => {
    if (settled || !options.isMounted()) return;
    if (
      options.navigationToken !== undefined &&
      options.navigationToken() !== startNavigation
    ) {
      return;
    }
    options.reveal(() => !settled);
  }, delayMs);

  let pending: Promise<unknown>;
  try {
    pending = Promise.resolve(options.run());
  } catch (error) {
    pending = Promise.reject(error);
  }

  void pending.then(
    () => {
      if (settled) return;
      settled = true;
      timers.clearTimeout(revealTimer);
      try {
        options.notifySucceeded(options.kind);
      } finally {
        if (options.isMounted()) options.refresh();
        options.release();
      }
    },
    (error) => {
      if (settled) return;
      settled = true;
      timers.clearTimeout(revealTimer);
      try {
        if (isRetryCancellation(error) && options.notifyCancelled) {
          options.notifyCancelled(options.kind, error);
        } else {
          options.notifyFailed(options.kind, error);
        }
      } finally {
        if (options.isMounted()) options.refresh();
        options.release();
      }
    },
  );
}
