export const TOP_LAYER_SELECTOR = '[role="alertdialog"], [role="dialog"][aria-modal="true"]';

export type TopLayerState = "clear" | "closing" | "blocked";

export function queryTopLayers(doc: Document = document): HTMLElement[] {
  return Array.from(doc.querySelectorAll<HTMLElement>(TOP_LAYER_SELECTOR));
}

/**
 * 解析当前顶层模态状态：自身正在退场的关闭层返回 closing；其他打开的模态层
 * 只有包含 ownerTarget（例如仍打开的任务详情抽屉内的目标）时才视为目标所属层级，
 * 否则返回 blocked。ownerTarget 为空的入口任何打开模态层都构成阻挡。
 */
export function resolveTopLayerState(
  doc: Document,
  ownerTarget?: Element | null,
): TopLayerState {
  let closing = false;
  for (const layer of queryTopLayers(doc)) {
    if (!layer || layer.isConnected === false || layer.hidden === true) continue;
    if (layer.getAttribute("data-state") === "closed") {
      closing = true;
      continue;
    }
    const containsOwner =
      ownerTarget != null &&
      typeof layer.contains === "function" &&
      layer.contains(ownerTarget);
    if (!containsOwner) return "blocked";
  }
  return closing ? "closing" : "clear";
}

/** 统一校验可归还焦点的控件：禁止 body、断开、隐藏、禁用、负 tabindex 或不可见元素。 */
export function isUsableFocusTarget(
  element: Element | null | undefined,
  doc: Document = document,
): element is HTMLElement {
  if (!element || element === doc.body || element === doc.documentElement) return false;
  const target = element as HTMLElement & { disabled?: boolean };
  if (target.tagName === "BODY" || target.tagName === "HTML") return false;
  if (!target.isConnected || target.hidden || target.disabled) return false;
  if (
    target.getAttribute("hidden") != null ||
    target.getAttribute("aria-hidden") === "true" ||
    target.getAttribute("disabled") != null ||
    target.getAttribute("aria-disabled") === "true"
  ) {
    return false;
  }
  if (target.closest("[hidden], [inert], [aria-hidden='true']")) return false;
  if (target.tabIndex < 0) return false;
  if (target.getClientRects().length === 0) return false;
  const view = doc.defaultView;
  if (view) {
    const style = view.getComputedStyle(target);
    if (
      style.display === "none" ||
      style.visibility === "hidden" ||
      style.visibility === "collapse"
    ) {
      return false;
    }
  }
  return true;
}

/** 只有焦点确实丢失（body/根节点/断开）时才允许异步归还，尊重用户刚建立的新焦点。 */
export function shouldRestoreFocusAfterClose(doc: Document = document): boolean {
  const active = doc.activeElement;
  if (!active) return true;
  if (active === doc.body || active === doc.documentElement) return true;
  return !active.isConnected;
}
