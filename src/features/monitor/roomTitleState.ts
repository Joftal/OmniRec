/**
 * 286 §7：把后端标题状态映射到界面文案。
 * 等待、跳过、核对和移入废纸篓都属于正常流程，只有清理未完成需要警示色；
 * 真实网络/磁盘错误仍由 RoomView.error 单独展示，不能被这些状态覆盖。
 */
export type RoomTitleStateKind =
  | "checking"
  | "waiting"
  | "excluded"
  | "notIncluded"
  | "moving"
  | "trashed"
  | "incomplete";

export type RoomTitleStateInfo = {
  kind: RoomTitleStateKind;
  /** checking0/1/2 已计入的有效监控次数；其余状态为 null */
  checked: number | null;
  shortKey: string;
  detailKey: string;
  tone: "neutral" | "warn";
  /** 只有已开录核对首次标题时属于录制中的正常阶段 */
  verifying: boolean;
};

const CHECKING_PATTERN = /^checking([0-2])$/;

const FIXED_STATES: Record<Exclude<RoomTitleStateKind, "checking">, RoomTitleStateInfo> = {
  waiting: {
    kind: "waiting",
    checked: null,
    shortKey: "monitor.titleState.waitingShort",
    detailKey: "monitor.titleState.waiting",
    tone: "neutral",
    verifying: false,
  },
  excluded: {
    kind: "excluded",
    checked: null,
    shortKey: "monitor.titleState.excludedShort",
    detailKey: "monitor.titleState.excluded",
    tone: "neutral",
    verifying: false,
  },
  notIncluded: {
    kind: "notIncluded",
    checked: null,
    shortKey: "monitor.titleState.notIncludedShort",
    detailKey: "monitor.titleState.notIncluded",
    tone: "neutral",
    verifying: false,
  },
  moving: {
    kind: "moving",
    checked: null,
    shortKey: "monitor.titleState.movingShort",
    detailKey: "monitor.titleState.moving",
    tone: "neutral",
    verifying: false,
  },
  trashed: {
    kind: "trashed",
    checked: null,
    shortKey: "monitor.titleState.trashedShort",
    detailKey: "monitor.titleState.trashed",
    tone: "neutral",
    verifying: false,
  },
  incomplete: {
    kind: "incomplete",
    checked: null,
    shortKey: "monitor.titleState.incompleteShort",
    detailKey: "monitor.titleState.incomplete",
    tone: "warn",
    verifying: false,
  },
};

/** 解析 RoomView.titleState；未知值与空值不显示标题状态，避免旧数据误报。 */
export function parseRoomTitleState(value: string | null | undefined): RoomTitleStateInfo | null {
  if (!value) return null;
  const match = CHECKING_PATTERN.exec(value);
  if (match) {
    return {
      kind: "checking",
      checked: Number(match[1]),
      shortKey: "monitor.titleState.checkingShort",
      detailKey: "monitor.titleState.checking",
      tone: "neutral",
      verifying: true,
    };
  }
  return FIXED_STATES[value as Exclude<RoomTitleStateKind, "checking">] ?? null;
}

type TitleView = {
  room: { isLive: boolean; title?: string | null };
  titleMissing?: boolean | null;
};

/** 仅「在播且本场标题尚未确认」时隐藏旧标题；离线与历史录像保留已保存标题。 */
export function isLiveTitleMissing(view: TitleView): boolean {
  return Boolean(view.room.isLive && view.titleMissing);
}

/** 可展示/搜索的本场已确认标题；在播标题暂缺时不回退到未确认的旧标题。 */
export function confirmedRoomTitle(view: TitleView): string {
  return isLiveTitleMissing(view) ? "" : (view.room.title ?? "");
}

/** 界面统一标题文案：在播暂缺时显示暂缺提示，否则显示已确认标题或 fallback。 */
export function displayRoomTitle(view: TitleView, missingLabel: string, fallback = ""): string {
  if (isLiveTitleMissing(view)) return missingLabel;
  return view.room.title || fallback;
}
