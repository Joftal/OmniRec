import { isAppNoticeAllowed, PROXY_NOTICE_KIND } from "./appNoticeFormat.ts";

export type NoticePreferences = {
  notifyEnabled: boolean;
  notifyError: boolean;
  notifyAuth: boolean;
};

/** 设置尚未加载时先放行所有应用内通知，避免启动早期的事件被静默丢掉。 */
export const DEFAULT_NOTICE_PREFS: NoticePreferences = Object.freeze({
  notifyEnabled: true,
  notifyError: true,
  notifyAuth: true,
});

export function resolveNoticePreferences(settings: NoticePreferences | null): NoticePreferences {
  return settings ?? DEFAULT_NOTICE_PREFS;
}

export type SystemNotifier = (title: string, body: string) => void;

/** 可注入的定时器，测试用假时钟验证退避与清理。 */
export type NoticeRetryScheduler = {
  setTimeout: (handler: () => void, delayMs: number) => unknown;
  clearTimeout: (handle: unknown) => void;
};

export type NoticeRetryOptions = {
  /** 首次重试等待；之后指数递增，默认 500ms 起、上限 8s。 */
  baseDelayMs?: number;
  maxDelayMs?: number;
  scheduler?: NoticeRetryScheduler;
};

const DEFAULT_RETRY_BASE_MS = 500;
const DEFAULT_RETRY_MAX_MS = 8_000;

const DEFAULT_RETRY_SCHEDULER: NoticeRetryScheduler = {
  setTimeout: (handler, delayMs) => setTimeout(handler, delayMs),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

type RetryTimer = {
  readonly scheduled: boolean;
  schedule: (task: () => void) => void;
  cancel: () => void;
  reset: () => void;
};

/** 指数退避定时器：同一时间最多挂一个任务，成功或销毁时取消。 */
function createRetryTimer(options: NoticeRetryOptions | undefined): RetryTimer {
  const scheduler = options?.scheduler ?? DEFAULT_RETRY_SCHEDULER;
  const base = Math.max(1, options?.baseDelayMs ?? DEFAULT_RETRY_BASE_MS);
  const max = Math.max(base, options?.maxDelayMs ?? DEFAULT_RETRY_MAX_MS);
  let handle: unknown = null;
  let delay = base;
  return {
    get scheduled() {
      return handle !== null;
    },
    schedule(task) {
      if (handle !== null) return;
      const wait = delay;
      delay = Math.min(max, delay * 2);
      handle = scheduler.setTimeout(() => {
        handle = null;
        task();
      }, wait);
    },
    cancel() {
      if (handle === null) return;
      scheduler.clearTimeout(handle);
      handle = null;
    },
    reset() {
      delay = base;
    },
  };
}

export type NoticeBridgeOptions<TNotice> = {
  subscribe: (handler: (notice: TNotice) => void) => Promise<() => void>;
  onNotice: (notice: TNotice, sendSystem: SystemNotifier) => void;
  /** 独立的系统通知权限探测/授权流程；失败或挂起都不能影响应用内监听。 */
  requestSystemNotifier: () => Promise<SystemNotifier | null>;
  onError?: (stage: "subscribe" | "permission", error: unknown) => void;
};

export type NoticeBridgeHandle = {
  dispose: () => void;
  /** 监听注册完成后 resolve(true)，注册失败或提前销毁为 false。 */
  ready: Promise<boolean>;
  /** 系统权限流程独立完成后的发送器；失败、拒绝或销毁均 resolve(null)。 */
  systemReady: Promise<SystemNotifier | null>;
};

/**
 * 启动应用通知桥：
 * 1. 立即无条件订阅后端事件（必须在任何权限探测之前）；
 * 2. 把系统通知权限流程放到独立 Promise + try/catch 中异步执行；
 * 3. 通过 ready / systemReady 暴露两个通道的就绪时机，代理摘要必须等就绪后再领取。
 */
export function connectNoticeBridge<TNotice>(
  options: NoticeBridgeOptions<TNotice>,
): NoticeBridgeHandle {
  let disposed = false;
  let unlisten: (() => void) | null = null;
  let systemNotifier: SystemNotifier | null = null;
  let resolveReady!: (ready: boolean) => void;
  const ready = new Promise<boolean>((resolve) => {
    resolveReady = resolve;
  });
  let resolveSystem!: (notifier: SystemNotifier | null) => void;
  const systemReady = new Promise<SystemNotifier | null>((resolve) => {
    resolveSystem = resolve;
  });

  const sendSystem: SystemNotifier = (title, body) => {
    if (disposed || !systemNotifier) return;
    try {
      systemNotifier(title, body);
    } catch {
      // 系统通知只是附加通道，失败不能影响应用内 Toast。
    }
  };

  try {
    const registration = options.subscribe((notice) => {
      if (!disposed) options.onNotice(notice, sendSystem);
    });
    void Promise.resolve(registration)
      .then((off) => {
        if (disposed) {
          off();
          resolveReady(false);
        } else {
          unlisten = off;
          resolveReady(true);
        }
      })
      .catch((err) => {
        if (!disposed) options.onError?.("subscribe", err);
        resolveReady(false);
      });
  } catch (err) {
    options.onError?.("subscribe", err);
    resolveReady(false);
  }

  let permission: Promise<SystemNotifier | null>;
  try {
    permission = Promise.resolve(options.requestSystemNotifier());
  } catch (err) {
    options.onError?.("permission", err);
    permission = Promise.resolve(null);
  }
  void permission
    .then((notifier) => {
      const resolved = disposed ? null : (notifier ?? null);
      if (resolved) systemNotifier = resolved;
      resolveSystem(resolved);
    })
    .catch((err) => {
      if (!disposed) options.onError?.("permission", err);
      resolveSystem(null);
    });

  return {
    ready,
    systemReady,
    dispose() {
      disposed = true;
      unlisten?.();
      unlisten = null;
      systemNotifier = null;
      resolveReady(false);
      resolveSystem(null);
    },
  };
}

/** 系统通知权限与发送通道独立初始化；任何异常只降级为不发送系统通知。 */
export async function createSystemNotifier(): Promise<SystemNotifier | null> {
  try {
    const { isPermissionGranted, requestPermission, sendNotification } = await import(
      "@tauri-apps/plugin-notification"
    );
    let granted = await isPermissionGranted();
    if (!granted) granted = (await requestPermission()) === "granted";
    if (!granted) return null;
    return (title, body) => {
      try {
        void Promise.resolve(sendNotification({ title, body })).catch(() => undefined);
      } catch {
        // 系统通知失败不能影响应用内 Toast。
      }
    };
  } catch (err) {
    console.warn("notification permission unavailable", err);
    return null;
  }
}

export function isAppInBackground(visibilityState: string | null | undefined): boolean {
  return visibilityState === "hidden";
}

export type ProxyPreferenceLoaderOptions<TPreferences extends NoticePreferences = NoticePreferences> = {
  /** 合并共享设置前须先确认读取未被 accept 或 dispose 作废。 */
  load: (current: () => boolean) => Promise<TPreferences | null>;
  /** 读取成功后写回通知偏好，并同步主题/语言等启动设置。 */
  onLoaded: (preferences: TPreferences) => void;
  /** 偏好首次或恢复后就绪，用于触发等待中的代理摘要领取。 */
  onReady?: () => void;
  onError?: (error: unknown) => void;
  retry?: NoticeRetryOptions;
};

export type ProxyPreferenceLoader<TPreferences extends NoticePreferences = NoticePreferences> = {
  /** 启动或收到代理故障信号时触发；已就绪、在途或等待退避时不重复发起。 */
  ensureLoaded: () => void;
  /** 保存、撤销或同步得到更新的偏好：立即就绪、取消重试并让迟到的旧读取失效。 */
  accept: (preferences: TPreferences) => void;
  getPreferences: () => TPreferences | null;
  isReady: () => boolean;
  dispose: () => void;
};

/**
 * 通知偏好加载器：启动读取与故障信号补读共用一路请求。
 * 失败后按指数退避重试，不并发、不忙轮询；读到的旧值晚到不会覆盖已保存的新偏好。
 */
export function createProxyPreferenceLoader<TPreferences extends NoticePreferences = NoticePreferences>(
  options: ProxyPreferenceLoaderOptions<TPreferences>,
): ProxyPreferenceLoader<TPreferences> {
  let disposed = false;
  let loading = false;
  let ready = false;
  let current: TPreferences | null = null;
  let generation = 0;
  const retry = createRetryTimer(options.retry);

  async function attempt(loadGeneration: number) {
    if (disposed || ready || loading) return;
    const isCurrent = () => !disposed && !ready && generation === loadGeneration;
    loading = true;
    let loaded: TPreferences | null = null;
    let failed = false;
    let failure: unknown = undefined;
    try {
      loaded = await options.load(isCurrent);
    } catch (error) {
      failed = true;
      failure = error;
    } finally {
      loading = false;
    }
    if (!isCurrent()) return;
    if (failed) {
      options.onError?.(failure);
      if (isCurrent() && !loading) {
        retry.schedule(() => {
          if (disposed || ready) return;
          void attempt(loadGeneration);
        });
      }
      return;
    }
    if (loaded === null) return;
    current = loaded;
    ready = true;
    retry.cancel();
    retry.reset();
    options.onLoaded(loaded);
    if (!disposed) options.onReady?.();
  }

  return {
    ensureLoaded() {
      if (disposed || ready || loading || retry.scheduled) return;
      void attempt(generation);
    },
    accept(preferences) {
      if (disposed) return;
      generation += 1;
      current = preferences;
      ready = true;
      retry.cancel();
      retry.reset();
    },
    getPreferences() {
      return disposed || !ready ? null : current;
    },
    isReady() {
      return !disposed && ready;
    },
    dispose() {
      disposed = true;
      retry.cancel();
    },
  };
}

export type ProxyClaimedNotice = {
  kind: string;
  incidentId?: string | null;
  platforms?: readonly string[] | null;
  purposes?: readonly string[] | null;
  waitingCount?: number | null;
  code?: string | null;
};

export type ProxyNoticeCoordinatorOptions<TNotice extends ProxyClaimedNotice> = {
  /** 原子领取命令；只有返回非空的那次调用可以交付。 */
  claim: () => Promise<TNotice | null>;
  /** 只返回已加载完成的偏好；null 表示尚未就绪，此时绝不领取也不沿用默认放行。 */
  getPreferences: () => NoticePreferences | null;
  isBackground: () => boolean;
  getSystemNotifier: () => Promise<SystemNotifier | null>;
  deliverToast: (notice: TNotice) => void;
  deliverSystem: (notice: TNotice, sendSystem: SystemNotifier) => void;
  onError?: (stage: "claim" | "deliver", error: unknown) => void;
  /** 领取暂失败时的退避重试；默认开启，避免忙轮询。 */
  retry?: NoticeRetryOptions;
};

export type ProxyNoticeCoordinator = {
  /** 后端提示或启动补查触发领取；会合并在途请求并在当前调用结束后返回。 */
  notifyPending: () => Promise<void>;
  dispose: () => void;
  readonly pending: boolean;
};

/** 前端领取协调器：串行领取、同一事件 ID 只交付一次、前台 Toast / 后台系统通知单通道。 */
export function createProxyNoticeCoordinator<TNotice extends ProxyClaimedNotice>(
  options: ProxyNoticeCoordinatorOptions<TNotice>,
): ProxyNoticeCoordinator {
  let disposed = false;
  let pending = false;
  let inFlight = false;
  let active: Promise<void> = Promise.resolve();
  const delivered: string[] = [];
  const deliveredSet = new Set<string>();
  const retry = createRetryTimer(options.retry);

  const remember = (incidentId: string) => {
    if (deliveredSet.has(incidentId)) return;
    deliveredSet.add(incidentId);
    delivered.push(incidentId);
    while (delivered.length > 64) {
      const old = delivered.shift();
      if (old) deliveredSet.delete(old);
    }
  };

  /** 返回 false 表示领取命令暂失败，需要保留 pending 并退避重试。 */
  async function deliverOnce(): Promise<boolean> {
    let notice: TNotice | null = null;
    try {
      notice = await options.claim();
    } catch (err) {
      if (disposed) return true;
      options.onError?.("claim", err);
      return false;
    }
    if (disposed) return true;
    retry.reset();
    if (!notice) return true;
    if (notice.kind !== PROXY_NOTICE_KIND) return true;
    const incidentId =
      typeof notice.incidentId === "string" && notice.incidentId.length > 0
        ? notice.incidentId
        : null;
    if (incidentId && deliveredSet.has(incidentId)) return true;
    if (incidentId) remember(incidentId);

    // 领取结果返回后再按已加载偏好复核；全局异常通知关闭时不展示，也不补发。
    const prefs = options.getPreferences();
    if (!prefs || !isAppNoticeAllowed(notice.kind, prefs)) return true;

    if (options.isBackground()) {
      let notifier: SystemNotifier | null = null;
      try {
        notifier = await options.getSystemNotifier();
      } catch (err) {
        if (!disposed) options.onError?.("deliver", err);
      }
      if (disposed) return true;
      // 权限/系统通道结果可能晚到：期间偏好被关闭或应用回到前台都要按现状处理。
      const currentPrefs = options.getPreferences();
      if (!currentPrefs || !isAppNoticeAllowed(notice.kind, currentPrefs)) return true;
      if (!options.isBackground()) {
        try {
          options.deliverToast(notice);
        } catch (err) {
          options.onError?.("deliver", err);
        }
        return true;
      }
      if (!notifier) return true;
      try {
        options.deliverSystem(notice, notifier);
      } catch (err) {
        options.onError?.("deliver", err);
      }
      return true;
    }

    if (disposed) return true;
    try {
      options.deliverToast(notice);
    } catch (err) {
      options.onError?.("deliver", err);
    }
    return true;
  }

  async function pump() {
    inFlight = true;
    try {
      while (!disposed && pending) {
        if (!options.getPreferences()) break;
        pending = false;
        const claimed = await deliverOnce();
        if (!claimed) {
          if (!disposed) {
            pending = true;
            retry.schedule(() => {
              if (!disposed) void notifyPending();
            });
          }
          break;
        }
      }
    } finally {
      inFlight = false;
    }
  }

  function notifyPending() {
    if (disposed) return Promise.resolve();
    pending = true;
    // 新的明确触发可以立即补领已排队的退避任务，但不重置已增长的退避等待。
    retry.cancel();
    if (inFlight) return active;
    active = pump();
    return active;
  }

  return {
    notifyPending,
    dispose() {
      disposed = true;
      pending = false;
      retry.cancel();
    },
    get pending() {
      return !disposed && (pending || inFlight || retry.scheduled);
    },
  };
}
