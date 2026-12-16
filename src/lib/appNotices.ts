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

/**
 * 启动应用通知桥：
 * 1. 立即无条件订阅后端事件（必须在任何权限探测之前）；
 * 2. 把系统通知权限流程放到独立 Promise + try/catch 中异步执行。
 */
export function connectNoticeBridge<TNotice>(
  options: NoticeBridgeOptions<TNotice>,
): { dispose: () => void } {
  let disposed = false;
  let unlisten: (() => void) | null = null;
  let systemNotifier: SystemNotifier | null = null;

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
        if (disposed) off();
        else unlisten = off;
      })
      .catch((err) => {
        if (!disposed) options.onError?.("subscribe", err);
      });
  } catch (err) {
    options.onError?.("subscribe", err);
  }

  try {
    void Promise.resolve(options.requestSystemNotifier())
      .then((notifier) => {
        if (!disposed) systemNotifier = notifier;
      })
      .catch((err) => {
        if (!disposed) options.onError?.("permission", err);
      });
  } catch (err) {
    options.onError?.("permission", err);
  }

  return {
    dispose() {
      disposed = true;
      unlisten?.();
      unlisten = null;
      systemNotifier = null;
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
