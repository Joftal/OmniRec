export type TaskLoadKind = "initial" | "poll" | "event" | "refresh" | "more";

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
};

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export type TaskLoadScheduler<T> = {
  load(limit: number, kind?: TaskLoadKind): Promise<T>;
  isIdle(): boolean;
};

function mergeLoadKind(current: TaskLoadKind, incoming: TaskLoadKind): TaskLoadKind {
  if (current === incoming) return current;
  if (current === "more" || incoming === "more") return "more";
  if (current === "initial" || incoming === "initial") return "initial";
  if (current === "refresh" || incoming === "refresh") return "refresh";
  if (current === "event" || incoming === "event") return "event";
  return "poll";
}

/**
 * 历史分页上限失败回滚：只有失败请求自己仍是当前上限且没有更高成功上限时才回退，
 * 避免排队刷新按更大上限成功前后把已确认的 historyLimit 拉低。
 */
export function historyLimitAfterLoadFailure(input: {
  previous: number;
  requested: number;
  current: number;
  confirmed: number;
}): number {
  const { previous, requested, current, confirmed } = input;
  if (current > requested) return current;
  if (confirmed >= requested) return requested;
  return Math.max(previous, Math.min(confirmed, requested));
}

/**
 * 任务页快照读取的单飞调度器：
 * - 同一时刻只允许一个读请求在途，首载/轮询的重复调用直接共享在途结果
 *   （避免 StrictMode 重复 effect 或恢复可见时叠加 IPC）；
 * - 手动刷新、事件刷新与加载更多在已有请求在途时合并为一个后续请求，
 *   取最大分页上限，保证刷新不被丢弃且分页不丢；
 * - 后续请求只在上一个结束后启动，绝不与在途读请求重叠。
 */
export function createTaskLoadScheduler<T>(options: {
  run: (limit: number, kind: TaskLoadKind) => Promise<T>;
}): TaskLoadScheduler<T> {
  type Flight = { limit: number; kind: TaskLoadKind; pending: Deferred<T> };
  let inflight: Flight | null = null;
  let queued: { limit: number; kind: TaskLoadKind; pending: Deferred<T> } | null = null;

  function flushQueued() {
    if (inflight || !queued) return;
    const next = queued;
    queued = null;
    start(next.limit, next.kind, next.pending);
  }

  function start(limit: number, kind: TaskLoadKind, pending: Deferred<T>) {
    const flight: Flight = { limit, kind, pending };
    inflight = flight;
    let result: Promise<T>;
    try {
      result = Promise.resolve(options.run(limit, kind));
    } catch (error) {
      result = Promise.reject(error);
    }
    result.then(
      (value) => {
        if (inflight === flight) inflight = null;
        flight.pending.resolve(value);
        flushQueued();
      },
      (error) => {
        if (inflight === flight) inflight = null;
        flight.pending.reject(error);
        flushQueued();
      },
    );
  }

  return {
    load(limit, kind = "poll") {
      const requested = Number.isFinite(limit) && limit > 0 ? Math.floor(limit) : 1;
      if (!inflight) {
        const pending = deferred<T>();
        start(requested, kind, pending);
        return pending.promise;
      }
      if (kind === "initial" || kind === "poll") {
        return inflight.pending.promise;
      }
      if (queued) {
        queued.limit = Math.max(queued.limit, requested);
        queued.kind = mergeLoadKind(queued.kind, kind);
        return queued.pending.promise;
      }
      const pending = deferred<T>();
      queued = { limit: requested, kind, pending };
      return pending.promise;
    },
    isIdle() {
      return inflight === null && queued === null;
    },
  };
}
