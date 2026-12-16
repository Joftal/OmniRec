import { layerHandlesKey } from "../../lib/keyboard.ts";

export type DanmakuPanelKeyEvent = {
  key: string;
  defaultPrevented?: boolean;
};

/** Escape 优先关闭弹幕设置面板；若其上还有菜单/列表等嵌套浮层则先让给浮层。 */
export function shouldCloseDanmakuPanelOnEscape(
  event: DanmakuPanelKeyEvent,
  panel: Element | null,
): boolean {
  if (event.defaultPrevented || event.key !== "Escape") return false;
  return !layerHandlesKey(event as KeyboardEvent, panel);
}

export type StageOverlayState = {
  prefsOpen: boolean;
  qualityOpen: boolean;
};

/** 浮层打开时点画面只收起浮层，不触发播放/暂停。 */
export function resolveStageClickAction(state: StageOverlayState): "dismiss-overlays" | "toggle-play" {
  return state.prefsOpen || state.qualityOpen ? "dismiss-overlays" : "toggle-play";
}
