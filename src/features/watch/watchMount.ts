import type { ViewSlotInfo } from "../../lib/bindings/ViewSlotInfo";

export type WatchMountSnapshot<TRooms> = {
  rawLayout: string | null;
  rooms: TRooms[];
  slots: ViewSlotInfo[];
};

export type WatchMountReadyMeta = {
  /** 快照之后没有新的 onViewChanged 事件覆盖，可安全写入 slots。 */
  slotsFresh: boolean;
  /** Monitor 多选带来的 seed 已激活，挂载快照不能覆写其状态。 */
  seedActive: boolean;
  /** 订阅后收到的最新视图事件快照；快照不新鲜时用它初始化布局。 */
  latestEventSlots: ViewSlotInfo[] | null;
};

export type WatchMountSyncOptions<TRooms> = {
  subscribeViews: (handler: (slots: ViewSlotInfo[]) => void) => Promise<() => void>;
  fetchSnapshot: () => Promise<WatchMountSnapshot<TRooms>>;
  isSeedActive: () => boolean;
  onViewEvent: (slots: ViewSlotInfo[]) => void;
  onReady: (
    snapshot: WatchMountSnapshot<TRooms>,
    meta: WatchMountReadyMeta,
  ) => Promise<void> | void;
  onError?: (stage: "subscribe", error: unknown) => void;
};

export type WatchMountSync = {
  ready: Promise<void>;
  dispose: () => void;
};

/**
 * 观看页挂载同步：
 * 1. 先订阅 onViewChanged 并等待订阅生效；
 * 2. 订阅完成后再拉取初始快照（内部会等待上次挂起完成）；
 * 3. 拉取期间若有新视图事件，快照视为过期并重新拉取；
 * 4. seed 激活时只通知调用方 seedActive，不允许 stale 快照覆写 slots/布局。
 */
export function startWatchMountSync<TRooms>(
  options: WatchMountSyncOptions<TRooms>,
): WatchMountSync {
  let disposed = false;
  let unlisten: (() => void) | null = null;
  let eventVersion = 0;
  let latestEventSlots: ViewSlotInfo[] | null = null;
  let subscribed = false;
  let resolveSubscribed: (() => void) | null = null;
  const subscribedReady = new Promise<void>((resolve) => {
    resolveSubscribed = resolve;
  });
  const markSubscribed = () => {
    if (subscribed) return;
    subscribed = true;
    resolveSubscribed?.();
  };

  const onView = (slots: ViewSlotInfo[]) => {
    if (disposed) return;
    eventVersion += 1;
    latestEventSlots = slots;
    options.onViewEvent(slots);
  };

  try {
    const registration = options.subscribeViews(onView);
    void Promise.resolve(registration)
      .then((off) => {
        if (disposed) off();
        else unlisten = off;
        markSubscribed();
      })
      .catch((err) => {
        if (!disposed) options.onError?.("subscribe", err);
        markSubscribed();
      });
  } catch (err) {
    options.onError?.("subscribe", err);
    markSubscribed();
  }

  const ready = (async () => {
    await subscribedReady;
    if (disposed) return;
    let snapshot: WatchMountSnapshot<TRooms> | null = null;
    let fresh = false;
    for (let attempt = 0; attempt < 3 && !disposed; attempt += 1) {
      const versionBefore = eventVersion;
      snapshot = await options.fetchSnapshot();
      if (disposed) return;
      if (options.isSeedActive()) {
        await options.onReady(snapshot, {
          slotsFresh: false,
          seedActive: true,
          latestEventSlots,
        });
        return;
      }
      if (eventVersion === versionBefore) {
        fresh = true;
        break;
      }
    }
    if (disposed || !snapshot) return;
    if (!fresh) {
      await options.onReady(snapshot, {
        slotsFresh: false,
        seedActive: options.isSeedActive(),
        latestEventSlots,
      });
      return;
    }
    await options.onReady(snapshot, {
      slotsFresh: true,
      seedActive: false,
      latestEventSlots,
    });
  })();

  return {
    ready,
    dispose() {
      disposed = true;
      unlisten?.();
      unlisten = null;
    },
  };
}

/** 新事件会使在途快照失效。恢复布局在队列里等待时，也要用刚刚收到的会话。 */
export function createViewSnapshots() {
  let version = 0;
  let latest: ViewSlotInfo[] = [];
  return {
    event(slots: ViewSlotInfo[]) {
      ++version;
      latest = slots;
    },
    begin() {
      const request = ++version;
      return (slots: ViewSlotInfo[]) => {
        if (request === version) latest = slots;
        return latest;
      };
    },
  };
}
