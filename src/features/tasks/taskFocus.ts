import {
  isUsableFocusTarget,
  resolveTopLayerState,
  shouldRestoreFocusAfterClose,
} from "../../components/arc/dialog/focusTarget.ts";
import { platformReturnFocusRow, type TaskTab } from "./taskListLogic.ts";

export { isUsableFocusTarget, shouldRestoreFocusAfterClose };

export type TaskFocusEntryKind = "platform" | "list" | "search" | "drawer";

export type TaskDrawerFocusOrigin = {
  entry: TaskFocusEntryKind;
  platform: string | null;
  initialRunId: string;
  runId: string;
  incidentId: string | null;
  source: HTMLElement | null;
};

export type TaskListFocusSource = {
  trigger?: Element | null;
  incidentId?: string | null;
  /** 抽屉内操作走显式抽屉面板身份校验，不依赖 activeElement（可能停留在 tabIndex=-1 面板）。 */
  drawer?: boolean;
};

export type TaskFocusReturnContext = {
  tab: TaskTab;
  searchTrigger?: HTMLElement | null;
};

export type TaskFocusWindow = {
  requestAnimationFrame(callback: FrameRequestCallback): number;
  cancelAnimationFrame(handle: number): void;
  MutationObserver?: typeof MutationObserver;
};

export type TaskFocusController = {
  begin(origin: TaskDrawerFocusOrigin): void;
  updateSelection(previousRunId: string | null, nextRunId: string | null): void;
  close(returnFocus: boolean, context: TaskFocusReturnContext): void;
  cancelReturn(): void;
  dispose(): void;
};

const FALLBACK_SEARCH_SELECTOR = ".tasks-top-actions button";
const FOCUS_RESTORE_RETRY_LIMIT = 30;
const TASK_DRAWER_SELECTOR = "[data-task-detail-drawer]";
const DRAWER_FOCUSABLE_SELECTOR =
  'a[href], button, input, select, textarea, [tabindex], [contenteditable="true"]';

function runRowId(element: Element | null): string | null {
  const value = element?.getAttribute("data-run-id");
  return value != null && value.length > 0 ? value : null;
}

function rowIncidentId(element: Element | null): string | null {
  const value = element?.getAttribute("data-incident-id");
  return value != null && value.length > 0 ? value : null;
}

function sourceWithinRowIdentity(
  doc: Document,
  source: Element | null,
  runId: string | null | undefined,
  incidentId: string | null | undefined,
): HTMLElement | null {
  if (!source || !runId || !isUsableFocusTarget(source, doc)) return null;
  const row = source.closest<HTMLElement>("[data-run-id]");
  if (!row || runRowId(row) !== runId) return null;
  if (incidentId != null && rowIncidentId(row) !== incidentId) return null;
  return source;
}

/**
 * 显式记录列表入口的来源：优先使用触发器事件传入的真实控件（行动作按钮或行本身），
 * 并核验其属于当前 run 与待处理事项；没有显式触发器时才退回 activeElement。
 */
export function createTaskListFocusOrigin(
  runId: string,
  source?: TaskListFocusSource,
  doc: Document = document,
): TaskDrawerFocusOrigin {
  const incidentId = source?.incidentId ?? null;
  const candidate = source?.trigger !== undefined ? source.trigger : doc.activeElement;
  return {
    entry: "list",
    platform: null,
    initialRunId: runId,
    runId,
    incidentId,
    source: sourceWithinRowIdentity(doc, candidate, runId, incidentId),
  };
}

function drawerPanelForRun(doc: Document, runId: string | null | undefined): HTMLElement | null {
  if (!runId) return null;
  for (const panel of Array.from(doc.querySelectorAll<HTMLElement>(TASK_DRAWER_SELECTOR))) {
    if (panel.getAttribute("data-task-detail-drawer") !== runId) continue;
    if (panel.isConnected === false) continue;
    return panel;
  }
  return null;
}

function sourceWithinDrawer(
  doc: Document,
  source: Element | null,
  runId: string | null | undefined,
): HTMLElement | null {
  if (!source || !runId || !isUsableFocusTarget(source, doc)) return null;
  const panel = source.closest<HTMLElement>(TASK_DRAWER_SELECTOR);
  if (!panel || panel.getAttribute("data-task-detail-drawer") !== runId) return null;
  return source;
}

function findDrawerFallbackTarget(doc: Document, runId: string): HTMLElement | null {
  const panel = drawerPanelForRun(doc, runId);
  if (!panel) return null;
  for (const control of Array.from(doc.querySelectorAll<HTMLElement>(DRAWER_FOCUSABLE_SELECTOR))) {
    if (control.closest(TASK_DRAWER_SELECTOR) !== panel) continue;
    if (isUsableFocusTarget(control, doc)) return control;
  }
  return null;
}

/** 抽屉动作按钮显式触发器来源：优先真实按钮，按钮消失时回抽屉内可用控件。 */
export function createTaskDrawerFocusOrigin(
  runId: string,
  trigger: Element | null | undefined,
  doc: Document = document,
): TaskDrawerFocusOrigin {
  return {
    entry: "drawer",
    platform: null,
    initialRunId: runId,
    runId,
    incidentId: null,
    source: sourceWithinDrawer(doc, trigger ?? null, runId),
  };
}

/** 按当前快照的 run 与可选的待处理事项 id 查找列表行，优先返回仍可见可聚焦的节点。 */
export function findTaskRunRow(
  doc: Document,
  runId: string | null | undefined,
  incidentId: string | null = null,
): HTMLElement | null {
  if (!runId) return null;
  for (const row of Array.from(doc.querySelectorAll<HTMLElement>("[data-run-id]"))) {
    if (runRowId(row) !== runId) continue;
    if (incidentId != null && rowIncidentId(row) !== incidentId) continue;
    if (isUsableFocusTarget(row, doc)) return row;
  }
  return null;
}

function findOriginRow(
  doc: Document,
  origin: TaskDrawerFocusOrigin,
  runId: string | null | undefined,
): HTMLElement | null {
  if (origin.incidentId == null) return findTaskRunRow(doc, runId);
  const exact = findTaskRunRow(doc, runId, origin.incidentId);
  if (exact) return exact;
  if (runId === origin.initialRunId) return null;
  // 过渡到新 run 时允许落到无事项标识的正式行，但绝不拿同一待处理页签的另一事项。
  for (const row of Array.from(doc.querySelectorAll<HTMLElement>("[data-run-id]"))) {
    if (runRowId(row) !== runId) continue;
    if (rowIncidentId(row) != null) continue;
    if (isUsableFocusTarget(row, doc)) return row;
  }
  return null;
}

function findFallbackFocus(
  doc: Document,
  context: TaskFocusReturnContext,
): HTMLElement | null {
  const tab = doc.getElementById(`tasks-tab-${context.tab}`);
  if (isUsableFocusTarget(tab, doc)) return tab;
  const searchTrigger =
    context.searchTrigger ?? doc.querySelector<HTMLElement>(FALLBACK_SEARCH_SELECTOR);
  if (isUsableFocusTarget(searchTrigger, doc)) return searchTrigger;
  return null;
}

/**
 * 解析关闭任务详情后的归还目标：
 * - 平台入口：对应平台行，缺失时沿用首行回落；
 * - 列表入口：衔接后的新行优先，其次属于对应行的原触发控件/原行；
 * - 搜索定位入口：对应行优先；
 * - 兜底到当前页签或事件检索入口；任何不可用或身份不匹配的控件都不聚焦。
 */
export function findTaskFocusReturnTarget(
  origin: TaskDrawerFocusOrigin,
  doc: Document = document,
  context: TaskFocusReturnContext = { tab: "running" },
): HTMLElement | null {
  if (origin.entry === "drawer") {
    const source = sourceWithinDrawer(doc, origin.source, origin.runId);
    if (source) return source;
    // 抽屉已关闭/切换到其他任务时不抢抽屉关闭控制器的平台/列表回退；抽屉仍开着则回内部可用控件。
    return findDrawerFallbackTarget(doc, origin.runId);
  }
  if (origin.entry === "platform") {
    const rows = Array.from(doc.querySelectorAll<HTMLElement>("[data-platform-row]")).filter(
      (row) => isUsableFocusTarget(row, doc),
    );
    const row = platformReturnFocusRow(rows, origin.platform);
    if (row) return row;
    return findFallbackFocus(doc, context);
  }

  const latestRow = findOriginRow(doc, origin, origin.runId);
  if (origin.entry === "search") {
    if (latestRow) return latestRow;
    if (origin.runId !== origin.initialRunId) {
      const initialRow = findTaskRunRow(doc, origin.initialRunId);
      if (initialRow) return initialRow;
    }
    return findFallbackFocus(doc, context);
  }

  if (origin.runId !== origin.initialRunId) {
    // 开录占位/合并任务过渡到正式场次后，优先把焦点落到衔接后的对应行。
    if (latestRow) return latestRow;
    const initialSource = sourceWithinRowIdentity(
      doc,
      origin.source,
      origin.initialRunId,
      origin.incidentId,
    );
    if (initialSource) return initialSource;
    const initialRow = findOriginRow(doc, origin, origin.initialRunId);
    if (initialRow) return initialRow;
  } else {
    const currentSource = sourceWithinRowIdentity(
      doc,
      origin.source,
      origin.runId,
      origin.incidentId,
    );
    if (currentSource) return currentSource;
    if (latestRow) return latestRow;
  }
  return findFallbackFocus(doc, context);
}

/** 是否存在会阻挡归还焦点的顶层模态层（确认框/搜索框/任意模态对话框）。 */
export function hasBlockingTopLayer(doc: Document = document): boolean {
  return resolveTopLayerState(doc) !== "clear";
}

function ownerLayerForOrigin(
  doc: Document,
  origin: TaskDrawerFocusOrigin,
): Element | null {
  if (origin.entry !== "drawer") return null;
  const fromSource = origin.source?.closest(TASK_DRAWER_SELECTOR) ?? null;
  if (
    fromSource &&
    fromSource.isConnected !== false &&
    fromSource.getAttribute("data-task-detail-drawer") === origin.runId
  ) {
    return fromSource;
  }
  return drawerPanelForRun(doc, origin.runId);
}

function hasTransientFocusSuppression(
  doc: Document,
  context: TaskFocusReturnContext,
): boolean {
  const candidates: HTMLElement[] = [];
  for (const selector of [
    "[data-run-id]",
    "[data-platform-row]",
    TASK_DRAWER_SELECTOR,
    `#tasks-tab-${context.tab}`,
  ]) {
    candidates.push(...Array.from(doc.querySelectorAll<HTMLElement>(selector)));
  }
  const searchTrigger =
    context.searchTrigger ?? doc.querySelector<HTMLElement>(FALLBACK_SEARCH_SELECTOR);
  if (searchTrigger) candidates.push(searchTrigger);
  return candidates.some(
    (candidate) =>
      candidate !== doc.body &&
      candidate !== doc.documentElement &&
      candidate.isConnected &&
      candidate.getClientRects().length > 0 &&
      candidate.closest("[inert], [aria-hidden='true']") !== null,
  );
}

export function createTaskFocusController(
  options: {
    window?: TaskFocusWindow;
    document?: Document;
    isAlive?: () => boolean;
  } = {},
): TaskFocusController {
  const win =
    options.window ?? (typeof window === "undefined" ? null : (window as unknown as TaskFocusWindow));
  const doc = options.document ?? (typeof document === "undefined" ? null : document);
  const isAlive = options.isAlive ?? (() => true);

  let origin: TaskDrawerFocusOrigin | null = null;
  let pending: {
    origin: TaskDrawerFocusOrigin;
    context: TaskFocusReturnContext;
    retries: number;
  } | null = null;
  let frame: number | null = null;
  let observer: MutationObserver | null = null;

  const cancelObserver = () => {
    if (observer) {
      observer.disconnect();
      observer = null;
    }
  };

  const cancelFrame = () => {
    if (frame !== null) {
      win?.cancelAnimationFrame?.(frame);
      frame = null;
    }
  };

  const cancelScheduled = () => {
    cancelFrame();
    cancelObserver();
  };

  const finishPending = () => {
    pending = null;
    cancelScheduled();
  };

  const requestFrame = () => {
    if (!pending || frame !== null || !win) return;
    frame = win.requestAnimationFrame(() => {
      frame = null;
      runPending();
    });
  };

  const scheduleModalWait = () => {
    if (!pending || !doc) return;
    if (observer) return;
    const ObserverCtor =
      win?.MutationObserver ??
      (doc.defaultView as (Window & { MutationObserver?: typeof MutationObserver }) | null)
        ?.MutationObserver;
    const target = doc.body ?? doc.documentElement;
    if (typeof ObserverCtor === "function" && target) {
      const next = new ObserverCtor(() => {
        if (!pending) {
          cancelObserver();
          return;
        }
        if (!doc) return;
        const owner = ownerLayerForOrigin(doc, pending.origin);
        if (resolveTopLayerState(doc, owner) !== "clear") return;
        cancelObserver();
        requestFrame();
      });
      next.observe(target, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["role", "aria-modal", "hidden", "inert"],
      });
      observer = next;
      return;
    }
    requestFrame();
  };

  function runPending() {
    if (!pending) return;
    if (!isAlive() || !doc) {
      finishPending();
      return;
    }
    const owner = ownerLayerForOrigin(doc, pending.origin);
    if (resolveTopLayerState(doc, owner) !== "clear") {
      scheduleModalWait();
      return;
    }
    if (!shouldRestoreFocusAfterClose(doc)) {
      finishPending();
      return;
    }
    const item = pending;
    const target = findTaskFocusReturnTarget(item.origin, doc, item.context);
    if (!target) {
      if (
        item.retries < FOCUS_RESTORE_RETRY_LIMIT &&
        hasTransientFocusSuppression(doc, item.context)
      ) {
        item.retries += 1;
        requestFrame();
        return;
      }
      finishPending();
      return;
    }
    finishPending();
    if (isUsableFocusTarget(target, doc)) target.focus({ preventScroll: true });
  }

  return {
    begin(nextOrigin) {
      cancelScheduled();
      pending = null;
      origin = { ...nextOrigin };
    },
    updateSelection(previousRunId, nextRunId) {
      if (!origin || previousRunId === null || nextRunId === null) return;
      if (origin.runId !== previousRunId) return;
      origin = { ...origin, runId: nextRunId };
    },
    close(returnFocus, context) {
      const finishedOrigin = origin;
      origin = null;
      cancelScheduled();
      pending = null;
      if (!returnFocus || !finishedOrigin) return;
      pending = {
        origin: finishedOrigin,
        context: { tab: context.tab, searchTrigger: context.searchTrigger ?? null },
        retries: 0,
      };
      requestFrame();
    },
    cancelReturn() {
      cancelScheduled();
      pending = null;
    },
    dispose() {
      origin = null;
      cancelScheduled();
      pending = null;
    },
  };
}
