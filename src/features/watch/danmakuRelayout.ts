import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";
import type { SuperChatInfo } from "../../lib/bindings/SuperChatInfo";

export type RelayoutRect = {
  left: number;
  width: number;
  top: number;
  height: number;
};

export type RelayoutAreaOptions = {
  areaTop: number;
  areaBottom: number;
  itemGap: number;
  overlap: boolean;
};

/**
 * 重新排版在屏滚动弹幕时计算纵向 top：
 * 若候选项与已放入项在水平与垂直上都重叠，则顺延到对方底部 + ITEM_GAP；
 * 最终遵守轨道区域上限（areaBottom）与 overlap 设置。
 */
export function resolveRelayoutTop(
  candidate: { left: number; width: number; height: number; preferredTop: number },
  placed: readonly RelayoutRect[],
  options: RelayoutAreaOptions,
): number {
  const areaTop = options.areaTop;
  const areaBottom = Math.max(areaTop, options.areaBottom);
  const maxTop = Math.max(areaTop, areaBottom - candidate.height);
  let top = Number.isFinite(candidate.preferredTop) ? candidate.preferredTop : areaTop;
  top = Math.max(areaTop, top);
  for (let guard = 0; guard <= placed.length; guard += 1) {
    let blockedBottom = -1;
    for (const other of placed) {
      const horizontalOverlap =
        candidate.left < other.left + other.width &&
        candidate.left + candidate.width > other.left;
      const verticalOverlap = top < other.top + other.height && top + candidate.height > other.top;
      if (horizontalOverlap && verticalOverlap) {
        blockedBottom = Math.max(blockedBottom, other.top + other.height);
      }
    }
    if (blockedBottom < 0) break;
    top = Math.ceil(blockedBottom + options.itemGap);
  }
  if (top + candidate.height > areaBottom) {
    // 放不下时遵守轨道区域上限；允许重叠模式下回到首行叠放，否则贴近区域底部。
    return options.overlap ? areaTop : maxTop;
  }
  return top;
}

export type SuperChatCard = {
  message: DanmakuMessage;
  card: SuperChatInfo;
  user: string;
  content: string;
  bornAt: number;
};

/** 构造带平台样式的 SC 卡片条目；统一 spawn 与 scroll→card 切换复用同一字段。 */
export function buildSuperChatCard(message: DanmakuMessage, bornAt: number): SuperChatCard | null {
  if (message.kind !== "super_chat" || !message.superChat) return null;
  return {
    message,
    card: message.superChat,
    user: message.user ?? "",
    content: message.content,
    bornAt,
  };
}

/** scroll→card：把在屏滚动 items 中的 SC 拆出转为卡片（保留 bornAt），其余保持滚动。 */
export function splitScrollItemsForCard<T extends { message: DanmakuMessage; bornAt: number }>(
  items: readonly T[],
): { scroll: T[]; cards: SuperChatCard[] } {
  const scroll: T[] = [];
  const cards: SuperChatCard[] = [];
  for (const item of items) {
    const card = buildSuperChatCard(item.message, item.bornAt);
    if (card) cards.push(card);
    else scroll.push(item);
  }
  return { scroll, cards };
}
