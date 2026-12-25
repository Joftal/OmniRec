export type RowActionClickEvent = {
  currentTarget?: unknown;
  target?: unknown;
  defaultPrevented?: boolean;
};

/**
 * 行内按钮点击的统一入口守卫：
 * - 只接受真实 button 的 currentTarget（嵌套子元素点击经冒泡仍归到按钮）；
 * - 拒绝已被阻止的事件、原生禁用、aria-disabled 与 loading/aria-busy 状态；
 * - 返回真实按钮作为焦点来源，后续仍由下游校验任务/动作状态。
 */
export function resolveRowActionTrigger(event: RowActionClickEvent): HTMLElement | null {
  if (event.defaultPrevented) return null;
  const current = event.currentTarget;
  if (!current || typeof current !== "object") return null;
  const button = current as Partial<HTMLElement> & { disabled?: boolean; tagName?: string };
  if (typeof button.tagName !== "string" || button.tagName.toUpperCase() !== "BUTTON") {
    return null;
  }
  if (typeof button.getAttribute !== "function") return null;
  if (button.disabled === true) return null;
  if (
    button.getAttribute("disabled") != null ||
    button.getAttribute("aria-disabled") === "true" ||
    button.getAttribute("aria-busy") === "true"
  ) {
    return null;
  }
  const target = event.target;
  if (
    target &&
    target !== current &&
    typeof button.contains === "function" &&
    !button.contains(target as Node)
  ) {
    return null;
  }
  return button as HTMLElement;
}
