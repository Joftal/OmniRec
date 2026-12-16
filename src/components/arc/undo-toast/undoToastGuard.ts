import { layerHandlesKey } from "../../../lib/keyboard.ts";

export interface UndoKeyLike {
  key: string;
  metaKey?: boolean;
  ctrlKey?: boolean;
  shiftKey?: boolean;
  altKey?: boolean;
  defaultPrevented: boolean;
  target: EventTarget | null;
}

function isEditableElement(target: EventTarget | null): boolean {
  if (!target || typeof target !== "object") return false;
  const el = target as {
    isContentEditable?: boolean;
    tagName?: string;
    closest?: (selector: string) => unknown;
  };
  if (el.isContentEditable) return true;
  if (typeof el.closest === "function") {
    if (el.closest("input, textarea, [contenteditable='true'], [contenteditable='']")) {
      return true;
    }
  }
  const tag = typeof el.tagName === "string" ? el.tagName.toUpperCase() : "";
  return tag === "INPUT" || tag === "TEXTAREA";
}

/** 事件目标是否位于 UndoToast（含撤销按钮）内部。 */
export function isUndoToastTarget(target: EventTarget | null): boolean {
  if (!target || typeof target !== "object") return false;
  const el = target as { closest?: (selector: string) => unknown };
  if (typeof el.closest !== "function") return false;
  try {
    return Boolean(el.closest("[data-undo-toast]"));
  } catch {
    return false;
  }
}

/** 是否存在打开的模态对话框（role=dialog + aria-modal=true）。 */
export function hasOpenModalDialog(): boolean {
  if (typeof document === "undefined" || typeof document.querySelectorAll !== "function") {
    return false;
  }
  return document.querySelectorAll('[role="dialog"][aria-modal="true"]').length > 0;
}

/**
 * 仅允许纯粹的 Cmd/Ctrl+Z（不含 Shift/Alt）、未在可编辑框内、且当前无模态弹窗接管键盘时触发撤销。
 * 模态抽屉/弹窗打开时，只有焦点就在 UndoToast 自身按钮上才允许撤销，避免穿透到背景页面。
 */
export function shouldHandleUndoHotkey(event: UndoKeyLike): boolean {
  if (!(event.metaKey || event.ctrlKey)) return false;
  if (event.shiftKey || event.altKey) return false;
  if (event.key.toLowerCase() !== "z") return false;
  if (event.defaultPrevented) return false;
  if (isEditableElement(event.target)) return false;
  if (isUndoToastTarget(event.target)) return true;
  if (hasOpenModalDialog()) return false;
  if (layerHandlesKey(event as KeyboardEvent)) return false;
  return true;
}
