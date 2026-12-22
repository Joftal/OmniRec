//! 观看页的显示偏好：紧凑模式和单路弹幕布局只影响显示，不写数据库。
//!
//! 为什么放前端：这是「这台机器怎么看」的偏好，换设备本来就该重新选；
//! 存 localStorage 比走 app_setting 表少一次 IPC，也不用重新导出类型。
import type { ChatContrast } from "../features/watch/columnChat";
import type { SingleDanmakuListMode } from "../features/watch/watchChatMode";
import { create } from "zustand";
import { persist } from "zustand/middleware";

type Store = {
  /** 紧凑：去掉外圈与格子之间的缝，画面彼此相接。 */
  compact: boolean;
  setCompact: (compact: boolean) => void;
  /** 只在单路观看时应用，进入多格后需要手动重新打开。 */
  danmakuList: boolean;
  setDanmakuList: (visible: boolean) => void;
  /** 单路列表位置；旧偏好没有此字段时按右侧恢复。 */
  danmakuListMode: SingleDanmakuListMode;
  setDanmakuListMode: (mode: SingleDanmakuListMode) => void;
  columnChat: boolean;
  setColumnChat: (columnChat: boolean) => void;
  chatContrast: ChatContrast;
  setChatContrast: (chatContrast: ChatContrast) => void;
  applyCellCount: (count: number) => void;
};

export const useWatchPrefs = create<Store>()(
  persist(
    (set, get) => ({
      compact: true,
      setCompact: (compact) => set({ compact }),
      danmakuList: false,
      danmakuListMode: "right",
      setDanmakuListMode: (danmakuListMode) => set({ danmakuListMode }),
      columnChat: false,
      setColumnChat: (columnChat) => set({ columnChat }),
      chatContrast: "standard",
      setChatContrast: (chatContrast) => set({ chatContrast }),
      applyCellCount: (count) => {
        if (count <= 1 && get().columnChat) set({ columnChat: false });
        if (count > 1 && get().danmakuList) set({ danmakuList: false });
      },
      setDanmakuList: (danmakuList) => set({ danmakuList }),
    }),
    { name: "omnirec.watch" },
  ),
);
