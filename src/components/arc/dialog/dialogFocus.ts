import {
  isUsableFocusTarget,
  resolveTopLayerState,
  shouldRestoreFocusAfterClose,
} from "./focusTarget.ts";

const RESTORE_RETRY_LIMIT = 30;
// 退场按实际时间限时，避免高帧率在 160ms 动画结束前耗尽帧数。
const EXIT_TIMEOUT_MS = 600;

export type DialogFocusWindow = {
  setTimeout(handler: () => void, timeout?: number): number;
  clearTimeout(handle: number): void;
  requestAnimationFrame?(callback: FrameRequestCallback): number;
  cancelAnimationFrame?(handle: number): void;
  MutationObserver?: typeof MutationObserver;
};

export type DialogFocusRestore = {
  sync(open: boolean, restoreFocus?: boolean): void;
  dispose(): void;
};

function isTransientlySuppressedTarget(target: HTMLElement): boolean {
  if (target.hidden || target.getAttribute("hidden") != null) return false;
  if (target.getAttribute("aria-hidden") === "true") return false;
  if ((target as HTMLElement & { disabled?: boolean }).disabled) return false;
  if (target.getAttribute("disabled") != null || target.getAttribute("aria-disabled") === "true") {
    return false;
  }
  if (target.tabIndex < 0 || target.getClientRects().length === 0) return false;
  return target.closest("[inert], [aria-hidden='true']") !== null;
}



/**
 * 共享 Dialog 的单一回焦生命周期：
 * - 每次重开/关闭都先清理上次目标与待执行定时器/帧/观察器；
 * - 关闭后等待自身退场层卸载，尊重用户/其他组件建立的新焦点，遇到新的顶层模态即放弃；
 * - 目标短暂处于 inert/aria-hidden 清理窗口时有限重试，来源消失或不可用则不聚焦。
 */
export function createDialogFocusRestore(
  options: { window?: DialogFocusWindow; document?: Document } = {},
): DialogFocusRestore {
  const win =
    options.window ??
    (typeof window === "undefined" ? null : (window as unknown as DialogFocusWindow));
  const doc = options.document ?? (typeof document === "undefined" ? null : document);

  let returnTarget: HTMLElement | null = null;
  let wasOpen = false;
  let pending: { target: HTMLElement; retries: number } | null = null;
  let timer: number | null = null;
  let exitTimer: number | null = null;
  let frame: number | null = null;
  let observer: MutationObserver | null = null;

  const clearTimer = () => {
    if (timer !== null) {
      win?.clearTimeout(timer);
      timer = null;
    }
  };
  const clearFrame = () => {
    if (frame !== null) {
      win?.cancelAnimationFrame?.(frame);
      frame = null;
    }
  };
  const stopWaitingForExit = () => {
    if (exitTimer !== null) {
      win?.clearTimeout(exitTimer);
      exitTimer = null;
    }
    if (observer) {
      observer.disconnect();
      observer = null;
    }
  };
  const cancelScheduled = () => {
    clearTimer();
    clearFrame();
    stopWaitingForExit();
  };
  const finishPending = () => {
    pending = null;
    cancelScheduled();
  };

  const scheduleFrame = () => {
    if (!pending || frame !== null) return;
    if (win && typeof win.requestAnimationFrame === "function") {
      frame = win.requestAnimationFrame(() => {
        frame = null;
        attempt();
      });
    } else {
      scheduleTimer();
    }
  };

  const scheduleTimer = () => {
    clearTimer();
    if (!pending || !win || typeof win.setTimeout !== "function") return;
    timer = win.setTimeout(() => {
      timer = null;
      attempt();
    }, 0);
  };

  const observeClosingLayers = (): boolean => {
    if (!doc || observer) return observer !== null;
    const ObserverCtor =
      win?.MutationObserver ??
      (doc.defaultView as (Window & { MutationObserver?: typeof MutationObserver }) | null)
        ?.MutationObserver;
    const observeTarget = doc.body ?? doc.documentElement;
    if (typeof ObserverCtor !== "function" || !observeTarget) return false;
    const next = new ObserverCtor(() => {
      if (!pending) {
        stopWaitingForExit();
        return;
      }
      if (!doc) {
        finishPending();
        return;
      }
      const state = resolveTopLayerState(doc, pending.target);
      if (state === "blocked") {
        finishPending();
        return;
      }
      if (state === "clear") {
        stopWaitingForExit();
        scheduleFrame();
      }
    });
    next.observe(observeTarget, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["data-state", "role", "aria-modal", "hidden", "inert", "aria-hidden"],
    });
    observer = next;
    return true;
  };

  function attempt() {
    if (!pending || !doc) return;
    const item = pending;
    const state = resolveTopLayerState(doc, item.target);
    if (state === "blocked") {
      finishPending();
      return;
    }
    if (state === "closing") {
      if (exitTimer === null && win) {
        exitTimer = win.setTimeout(finishPending, EXIT_TIMEOUT_MS);
      }
      // 常规路径由 DOM 卸载唤醒，只有缺少观察器时才逐帧检查。
      if (!observeClosingLayers()) scheduleFrame();
      return;
    }
    stopWaitingForExit();
    if (!shouldRestoreFocusAfterClose(doc)) {
      finishPending();
      return;
    }
    if (!item.target.isConnected) {
      finishPending();
      return;
    }
    if (isUsableFocusTarget(item.target, doc)) {
      const target = item.target;
      finishPending();
      target.focus({ preventScroll: true });
      return;
    }
    if (
      item.target !== doc.body &&
      item.target !== doc.documentElement &&
      isTransientlySuppressedTarget(item.target) &&
      item.retries < RESTORE_RETRY_LIMIT
    ) {
      item.retries += 1;
      scheduleFrame();
      return;
    }
    finishPending();
  }

  return {
    sync(nextOpen, restoreFocus = true) {
      if (nextOpen && !wasOpen) {
        cancelScheduled();
        pending = null;
        returnTarget = null;
        if (restoreFocus && doc) {
          const focused = doc.activeElement;
          if (isUsableFocusTarget(focused, doc)) returnTarget = focused;
        }
      } else if (!nextOpen && wasOpen) {
        const target = returnTarget;
        returnTarget = null;
        cancelScheduled();
        pending = null;
        if (restoreFocus && target) {
          pending = { target, retries: 0 };
          scheduleTimer();
        }
      } else if (nextOpen && wasOpen) {
        if (!restoreFocus) returnTarget = null;
      } else if (!nextOpen && !restoreFocus) {
        if (pending) finishPending();
        returnTarget = null;
      }
      wasOpen = nextOpen;
    },
    dispose() {
      pending = null;
      returnTarget = null;
      cancelScheduled();
    },
  };
}
