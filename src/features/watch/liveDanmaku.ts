import type { DanmakuBatch } from "../../lib/bindings/DanmakuBatch";
import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";

export const HISTORY_LIMIT = 200;
export type DanmakuRow = { id: number; time: string; message: DanmakuMessage };
type Receive = (messages: DanmakuMessage[]) => void;
type Listen = (handler: (batch: DanmakuBatch) => void) => Promise<() => void>;

export function canShowDanmakuList(order: readonly (string | null)[], slots: readonly { roomId: string }[]) {
  return order.length === 1 && slots.length === 1 && !!order[0] && order[0] === slots[0].roomId;
}

export function atLatest({ scrollHeight, scrollTop, clientHeight }: Pick<HTMLElement, "scrollHeight" | "scrollTop" | "clientHeight">) {
  return scrollHeight - clientHeight - scrollTop <= 2;
}

/**
 * 生命周期跟随房间。画布只接收增量，列表读取最近的快照。
 * 切显示方式、换画质都不重订阅，也不把旧消息重新喷到画面上。
 */
export function createLiveDanmaku(roomId: string, viewGeneration: string | null = null) {
  const listeners = new Set<Receive>();
  let history: readonly DanmakuRow[] = [];
  let sequence = 0;
  let remember = false;

  return {
    roomId,
    getSnapshot: () => history,
    subscribe(listener: Receive) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    // 只为正在使用列表的房间保留有界历史。清历史时序号一并回绕，避免重新开启后
    // 空列表的阅读锚点（id/through 为 0）把此前累计的旧序号误算成未读数。
    setHistoryEnabled(enabled: boolean) {
      remember = enabled;
      if (!enabled) {
        history = [];
        sequence = 0;
      }
    },
    connect(listen: Listen) {
      let closed = false;
      let off: (() => void) | undefined;
      void listen((batch) => {
        if (closed || batch.roomId !== roomId || !batch.messages.length) return;
        if ((batch.viewGeneration ?? null) !== viewGeneration) return;
        const { messages } = batch;
        if (remember) {
          // offsetMs 是连接内的相对时间，列表显示本机收到这一批的时间。
          const time = new Date().toTimeString().slice(0, 8);
          sequence += messages.length;
          const tail = messages.slice(-HISTORY_LIMIT);
          const next = tail.map((message, i) => ({ id: sequence - tail.length + i + 1, time, message }));
          history = [...history.slice(Math.max(0, history.length + next.length - HISTORY_LIMIT)), ...next];
        }
        for (const receive of listeners) receive(messages);
      }).then((unlisten) => {
        if (closed) unlisten();
        else off = unlisten;
      }).catch(() => undefined);
      return () => {
        if (closed) return;
        closed = true;
        off?.();
      };
    },
  };
}

export type LiveDanmaku = ReturnType<typeof createLiveDanmaku>;

/** 上翻后固定最上方可见的消息。全屏改变列宽、换行和高度，浏览器可能同时夹紧 scrollTop。 */
export function createReadingAnchor() {
  let anchor: { row: Element; offset: number } | null = null;
  let restored: number | null = null;

  return {
    remember(view: HTMLElement, list: HTMLElement) {
      const top = view.getBoundingClientRect().top;
      const row = Array.from(list.children).find((item) => item.getBoundingClientRect().bottom > top);
      anchor = row ? { row, offset: row.getBoundingClientRect().top - top } : null;
      restored = null;
    },
    restore(view: HTMLElement) {
      if (!anchor || !view.contains(anchor.row)) return;
      const offset = anchor.row.getBoundingClientRect().top - view.getBoundingClientRect().top;
      view.scrollTop += offset - anchor.offset;
      restored = view.scrollTop;
    },
    isRestored(view: HTMLElement) {
      return restored !== null && Math.abs(view.scrollTop - restored) < 0.5;
    },
    reset() {
      anchor = null;
      restored = null;
    },
  };
}
