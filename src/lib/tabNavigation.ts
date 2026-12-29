import {
  isLatestRequestSeq,
  isOriginRequestCurrent,
  nextRequestSeq,
  type RequestSeqHolder,
} from "./requestSequence.ts";
import {
  createSettingsLeaveGuard,
  type SettingsLeaveGuard,
  type SettingsLeaveOutcome,
  type SettingsLeaveSaveResult,
} from "./settingsLeaveGuard.ts";

export type SettingsUndoLike = { count: number };
export type RoomFilesEntry<Room> = { room: Room };

export type TabNavigationOptions<
  Tab extends string,
  Room extends { id: string },
  Undo extends SettingsUndoLike,
> = {
  navSeq: RequestSeqHolder;
  isMounted: () => boolean;
  getTab: () => Tab;
  getRoomFiles: () => Room | null;
  getSettingsDirty: () => boolean;
  saveSettings: () => Promise<SettingsLeaveSaveResult<Undo>> | null;
  onSettingsSaved: (undo: Undo | null, pendingDraft: boolean) => void;
  /** 保存已落库且没有保存期间新增草稿：只清除脏标记，尚未确认离页，不发布撤销。 */
  onSettingsClean?: () => void;
  /** 外部入口写入偏好时，过滤尚未发布的离页撤销快照；返回 null 表示不再提供撤销。 */
  filterUndo?: (undo: Undo, keys: readonly string[], order?: number) => Undo | null;
  clearSettingsUndo: () => void;
  setTab: (tab: Tab) => void;
  setRoomFiles: (room: Room | null) => void;
  preloadFilesPage: () => void;
  listRooms: () => Promise<ReadonlyArray<RoomFilesEntry<Room>>>;
  listRemovedRooms: () => Promise<ReadonlyArray<RoomFilesEntry<Room>>>;
  onMissingRoomFiles: () => void;
  onError: (error: unknown) => void;
};

export type TabNavigator<Tab extends string, Undo extends SettingsUndoLike> = {
  requestTab: (next: Tab, onCommit?: () => void) => Promise<void>;
  openTaskRoomFiles: (roomId: string) => Promise<void>;
  leaveGuard: SettingsLeaveGuard<Undo>;
  /** 顶栏等外部入口写偏好后，移除尚未发布的离页撤销中对应字段（可按写入顺序判断是否更晚）。 */
  discardUndoKeys: (keys: readonly string[], order?: number) => void;
  /** 后续独立保存已提交：作废更早暂存的离页撤销，但不取消正在等待的导航。 */
  invalidatePendingUndo: () => void;
  /** 取消尚未确认的离页等待（例如切换设置子页），丢弃未发布的撤销。 */
  cancelPendingLeave: () => void;
};

type SavedOutcome<Undo extends SettingsUndoLike> = Extract<
  SettingsLeaveOutcome<Undo>,
  { kind: "saved" }
>;

type SettlementState = { clean: boolean; finalized: boolean; undoInvalidated: boolean };

type PendingLeave<Undo extends SettingsUndoLike> = {
  outcome: SavedOutcome<Undo>;
  /** 当前最新的离页导航序号；只有同一导航仍有效时才能认领这个离页结果。 */
  seq: number;
};

/**
 * 统一跨页导航与设置离页保护：
 * - requestTab 与全局通知的 openTaskRoomFiles 共用同一离页保存协调；
 * - 所有 tab / dirty / 保存处理都通过读取最新值的回调获取，不依赖通知创建时闭包；
 * - 即使保存期间实际差异先消失，只要存在在途保存也必须加入等待，不能绕过保护直接切页；
 * - 保存期间新增草稿时阻止离页保留修改；
 * - 保存先完成而后续导航仍在查房时，保留一份未发布撤销交给仍在等待的最新离页导航认领；
 *   只有最终真正离页才发布一次；取消、失败、未命中、切换设置子页或新草稿都会丢弃过期撤销；
 * - 异步读取或保存期间出现新导航（含同 tab 返回监控根列表）时，旧操作不再切页或设置子页。
 */
export function createTabNavigator<
  Tab extends string,
  Room extends { id: string },
  Undo extends SettingsUndoLike,
>(
  options: TabNavigationOptions<Tab, Room, Undo>,
): TabNavigator<Tab, Undo> {
  const leaveGuard = createSettingsLeaveGuard<Tab, Undo>({
    getTab: options.getTab,
    isDirty: options.getSettingsDirty,
    save: options.saveSettings,
    onSaved: (undo, pendingDraft) => {
      // 任何新的保存成功都使更早暂存的离页撤销过期（手动保存不经 guard 时由 App onSaveCommitted 处理）。
      if (pendingLeave) invalidatePendingOutcome(pendingLeave.outcome);
      // pendingDraft 必须立刻让外层保留脏状态；无草稿的成功结果等导航有效性确认后再发布。
      if (pendingDraft) options.onSettingsSaved(undo, pendingDraft);
    },
    onError: options.onError,
  });
  const alive = () => options.isMounted();
  const settlements = new WeakMap<object, SettlementState>();
  const settlementState = (outcome: object): SettlementState => {
    let state = settlements.get(outcome);
    if (!state) {
      state = { clean: false, finalized: false, undoInvalidated: false };
      settlements.set(outcome, state);
    }
    return state;
  };

  // 最近一个真正准备离开设置页且在等待结果的导航序号；同 tab 取消或设置子页切换会清空。
  let activeLeaveSeq: number | null = null;
  // 保存已成功但原导航被新导航取代时，暂存结果供仍在等待的最新离页导航认领，避免清脏后丢失撤销。
  let pendingLeave: PendingLeave<Undo> | null = null;

  const clearPending = (outcome?: SavedOutcome<Undo>) => {
    if (!pendingLeave) return;
    if (outcome && pendingLeave.outcome !== outcome) return;
    pendingLeave = null;
  };

  // 被后续保存覆盖的暂存撤销：只作废撤销内容，不阻断已经认领它的导航完成。
  const invalidatePendingOutcome = (outcome: SavedOutcome<Undo>) => {
    settlementState(outcome).undoInvalidated = true;
    clearPending(outcome);
  };

  const markClean = (outcome: SavedOutcome<Undo>) => {
    const state = settlementState(outcome);
    if (state.clean || state.finalized) return;
    state.clean = true;
    // 新的保存已成功落库：更早暂存的离页撤销立即过期。
    if (pendingLeave && pendingLeave.outcome !== outcome) {
      invalidatePendingOutcome(pendingLeave.outcome);
    }
    if (!alive()) return;
    try {
      options.onSettingsClean?.();
    } catch (error) {
      options.onError(error);
    }
  };

  // 真实离页：只发布一次撤销快照（可能为空）；已被后续保存作废时仍完成导航但不发布旧撤销。
  const publishLeaveUndo = (outcome: SavedOutcome<Undo>): boolean => {
    const state = settlementState(outcome);
    if (state.finalized) return false;
    state.finalized = true;
    clearPending(outcome);
    if (!alive()) return false;
    try {
      options.onSettingsSaved(state.undoInvalidated ? null : outcome.undo, false);
    } catch (error) {
      options.onError(error);
      return false;
    }
    return true;
  };

  // 保存成功但导航已失效/被取消并留在设置页：清脏但不发布离页撤销。
  const settleWithoutLeave = (outcome: SavedOutcome<Undo>): void => {
    const state = settlementState(outcome);
    if (state.finalized) return;
    queueMicrotask(() => {
      if (state.finalized) return;
      state.finalized = true;
      clearPending(outcome);
      if (!alive()) return;
      // 保存后又出现新草稿时保留脏状态，不能被旧的结算清掉。
      if (options.getSettingsDirty()) return;
      try {
        options.onSettingsSaved(null, false);
      } catch (error) {
        options.onError(error);
      }
    });
  };

  // 过期或已被新草稿取代的结果：只标记结束，不调用任何回调（尤其不能清掉新草稿的脏状态）。
  const dropPendingSilently = (outcome?: SavedOutcome<Undo>) => {
    if (!outcome) {
      if (!pendingLeave) return;
      const stale = pendingLeave.outcome;
      pendingLeave = null;
      settlementState(stale).finalized = true;
      return;
    }
    clearPending(outcome);
    settlementState(outcome).finalized = true;
  };

  const expirePendingForSeq = (seq: number) => {
    if (pendingLeave && pendingLeave.seq === seq) {
      dropPendingSilently(pendingLeave.outcome);
    }
  };

  // 开始一次新的导航：若外部入口（如切换设置子页）推进过 navSeq 而没有新离页等待，旧撤销立即过期。
  const beginNavigation = (leavingSettings: boolean): number => {
    const previousNavSeq = options.navSeq.current;
    const seq = nextRequestSeq(options.navSeq);
    if (pendingLeave && pendingLeave.seq !== previousNavSeq) {
      dropPendingSilently(pendingLeave.outcome);
    }
    if (leavingSettings) {
      activeLeaveSeq = seq;
      if (pendingLeave) pendingLeave.seq = seq;
    }
    return seq;
  };

  const claimOrPrepareLeave = (): Promise<SettingsLeaveOutcome<Undo>> => {
    if (pendingLeave) {
      if (!alive()) return Promise.resolve({ kind: "failed" });
      if (pendingLeave.seq === options.navSeq.current && !options.getSettingsDirty()) {
        return Promise.resolve(pendingLeave.outcome);
      }
      if (pendingLeave.seq !== options.navSeq.current) {
        dropPendingSilently(pendingLeave.outcome);
      }
      // 用户又输入了新草稿：保留旧暂存结果直到新保存结果明确；新保存成功会使其过期，
      // 新保存失败则旧撤销仍可在用户放弃草稿后正常使用。
    }
    return leaveGuard.prepareLeave();
  };

  // 旧导航成功保存但已被新离页导航取代：把结果交给当前最新的离页操作，不在这里清脏或发布。
  const handOffToLatestLeave = (outcome: SavedOutcome<Undo>, seq: number): boolean => {
    if (options.getTab() !== "settings") return false;
    if (activeLeaveSeq === null) return false;
    if (activeLeaveSeq !== options.navSeq.current) return false;
    if (activeLeaveSeq === seq) return false;
    if (pendingLeave?.outcome === outcome) return true;
    if (pendingLeave) invalidatePendingOutcome(pendingLeave.outcome);
    pendingLeave = { outcome, seq: activeLeaveSeq };
    return true;
  };

  const requestTab = async (next: Tab, onCommit?: () => void): Promise<void> => {
    if (!alive()) return;
    const commit = () => {
      onCommit?.();
      options.setTab(next);
    };
    const currentTab = options.getTab();
    if (next === currentTab) {
      // 主动点击当前 tab（含返回监控根列表/收起录制文件子页）同样取消在途异步跳转，
      // 避免慢查询回来又把用户拉进某个录制文件子页；在设置页则视为取消离页。
      nextRequestSeq(options.navSeq);
      if (currentTab === "settings") {
        activeLeaveSeq = null;
        if (pendingLeave) dropPendingSilently(pendingLeave.outcome);
      }
      if (next === "monitor" && options.getRoomFiles()) options.setRoomFiles(null);
      onCommit?.();
      return;
    }
    const leavingSettings = currentTab === "settings";
    const seq = beginNavigation(leavingSettings);
    // 离开监控去别的 tab 时收起子页，避免下次回来还停在某个房间的录像里。
    if (currentTab === "monitor" && options.getRoomFiles()) options.setRoomFiles(null);
    if (leavingSettings) {
      try {
        const outcome = await claimOrPrepareLeave();
        if (outcome.kind === "failed") return;
        if (outcome.kind === "saved") {
          if (outcome.pendingDraft) return;
          if (!alive()) return;
          markClean(outcome);
          // 保存期间用户可能再次导航/留在设置子页/应用已卸载：旧导航不得抢回页面或发布撤销。
          if (!isLatestRequestSeq(options.navSeq, seq) || options.getTab() !== "settings") {
            if (!handOffToLatestLeave(outcome, seq)) settleWithoutLeave(outcome);
            return;
          }
          if (!publishLeaveUndo(outcome)) return;
          commit();
          return;
        }
        if (
          !alive() ||
          !isLatestRequestSeq(options.navSeq, seq) ||
          options.getTab() !== "settings"
        ) {
          return;
        }
        commit();
        return;
      } finally {
        if (activeLeaveSeq === seq) activeLeaveSeq = null;
      }
    }
    activeLeaveSeq = null;
    if (next === "settings") options.clearSettingsUndo();
    commit();
  };

  const openTaskRoomFiles = async (roomId: string): Promise<void> => {
    const leavingSettings = options.getTab() === "settings";
    const seq = beginNavigation(leavingSettings);
    const originTab = options.getTab();
    const isCurrent = () =>
      alive() && isOriginRequestCurrent(options.navSeq, seq, originTab, options.getTab());
    options.preloadFilesPage();
    try {
      const rooms = await options.listRooms();
      if (!isCurrent()) {
        expirePendingForSeq(seq);
        return;
      }
      let target = rooms.find((entry) => entry.room?.id === roomId)?.room ?? null;
      if (!target) {
        const removed = await options.listRemovedRooms();
        if (!isCurrent()) {
          expirePendingForSeq(seq);
          return;
        }
        target = removed.find((entry) => entry.room?.id === roomId)?.room ?? null;
        if (!target) {
          expirePendingForSeq(seq);
          options.onMissingRoomFiles();
          return;
        }
      }
      // 已移除与正常房间两条分支都先经过统一离页保护；保存成功且导航仍有效才落地。
      if (options.getTab() === "settings") {
        const outcome = await claimOrPrepareLeave();
        if (outcome.kind === "failed") return;
        if (outcome.kind === "saved") {
          if (outcome.pendingDraft) return;
          if (!alive()) return;
          markClean(outcome);
          if (!isCurrent()) {
            if (!handOffToLatestLeave(outcome, seq)) settleWithoutLeave(outcome);
            return;
          }
          if (!publishLeaveUndo(outcome)) return;
          options.setRoomFiles(target);
          options.setTab("monitor" as Tab);
          return;
        }
        if (!isCurrent()) return;
      }
      if (!isCurrent()) return;
      options.setRoomFiles(target);
      options.setTab("monitor" as Tab);
    } catch (error) {
      if (isCurrent()) {
        expirePendingForSeq(seq);
        options.onError(error);
      } else {
        expirePendingForSeq(seq);
      }
    } finally {
      if (activeLeaveSeq === seq) activeLeaveSeq = null;
    }
  };

  const discardUndoKeys = (keys: readonly string[], order?: number) => {
    if (!options.filterUndo || !pendingLeave || keys.length === 0) return;
    const outcome = pendingLeave.outcome;
    if (!outcome.undo) return;
    const filtered = options.filterUndo(outcome.undo, keys, order);
    outcome.undo = filtered && filtered.count > 0 ? filtered : null;
  };

  const invalidatePendingUndo = () => {
    if (!pendingLeave) return;
    invalidatePendingOutcome(pendingLeave.outcome);
  };

  const cancelPendingLeave = () => {
    // 取消等待中的离页导航（例如切换到设置子页）：旧通知/切页迟到回包不得再离开设置页。
    nextRequestSeq(options.navSeq);
    activeLeaveSeq = null;
    if (pendingLeave) dropPendingSilently(pendingLeave.outcome);
  };

  return {
    requestTab,
    openTaskRoomFiles,
    leaveGuard,
    discardUndoKeys,
    invalidatePendingUndo,
    cancelPendingLeave,
  };
}
