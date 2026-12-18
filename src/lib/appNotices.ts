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

  const remember = (incidentId: string) => {
    if (deliveredSet.has(incidentId)) return;
    deliveredSet.add(incidentId);
    delivered.push(incidentId);
    while (delivered.length > 64) {
      const old = delivered.shift();
      if (old) deliveredSet.delete(old);
    }
  };

  async function deliverOnce() {
    let notice: TNotice | null = null;
    try {
      notice = await options.claim();
    } catch (err) {
      options.onError?.("claim", err);
      return;
    }
    if (disposed || !notice) return;
    if (notice.kind !== PROXY_NOTICE_KIND) return;
    const incidentId =
      typeof notice.incidentId === "string" && notice.incidentId.length > 0
        ? notice.incidentId
        : null;
    if (incidentId && deliveredSet.has(incidentId)) return;
    if (incidentId) remember(incidentId);

    // 领取结果返回后再按已加载偏好复核；全局异常通知关闭时不展示，也不补发。
    const prefs = options.getPreferences();
    if (!prefs || !isAppNoticeAllowed(notice.kind, prefs)) return;

    if (options.isBackground()) {
      let notifier: SystemNotifier | null = null;
      try {
        notifier = await options.getSystemNotifier();
      } catch (err) {
        options.onError?.("deliver", err);
        return;
      }
      if (disposed || !notifier) return;
      try {
        options.deliverSystem(notice, notifier);
      } catch (err) {
        options.onError?.("deliver", err);
      }
      return;
    }

    if (disposed) return;
    try {
      options.deliverToast(notice);
    } catch (err) {
      options.onError?.("deliver", err);
    }
  }

  async function pump() {
    inFlight = true;
    try {
      while (!disposed && pending) {
        if (!options.getPreferences()) break;
        pending = false;
        await deliverOnce();
      }
    } finally {
      inFlight = false;
    }
  }

  return {
    notifyPending() {
      if (disposed) return Promise.resolve();
      pending = true;
      if (inFlight) return active;
      active = pump();
      return active;
    },
    dispose() {
      disposed = true;
      pending = false;
    },
    get pending() {
      return pending || inFlight;
    },
  };
}
