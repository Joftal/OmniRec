import type { Settings } from "../../lib/bindings/Settings";
import type { SettingsUpdateResult } from "./settingsUndo.ts";
import type { SettingsConfirmationTracker } from "./settingsConfirmation.ts";

export type AutoPlayPreferenceControllerOptions = {
  isTauri: () => boolean;
  getCurrent: () => boolean;
  setUi: (value: boolean) => void;
  /** 乐观同步到设置页表单/基线与写入日志。 */
  syncOptimistic: (patch: { autoPlaySameGroup: boolean }) => void;
  /** 写入成功确认外部覆盖及其写入顺序；被更晚用户操作取代时只记确认日志。 */
  confirmExternal: (
    patch: { autoPlaySameGroup: boolean },
    order: number,
    options?: { supersededKeys?: readonly string[] },
  ) => void;
  /** 写入失败用权威值回填设置页表单/基线并清理未确认覆盖。 */
  reconcileExternal: (patch: { autoPlaySameGroup: boolean }) => void;
  discardUndoKeys: (keys: readonly string[], order?: number) => void;
  write: (
    patch: Partial<Settings>,
    options: { changedKeys: string[] },
  ) => Promise<SettingsUpdateResult>;
  read: () => Promise<Settings>;
  confirmation: SettingsConfirmationTracker;
  reportError: (error: unknown) => void;
};

export type AutoPlayPreferenceController = {
  change: (next: boolean) => Promise<void>;
  /** 保存或撤销只同步不早于最后一次播放器操作的结果。 */
  applyCommitted: (value: boolean, writeOrder: number) => void;
  /** 是否已有用户播放器操作（启动只读回包不得覆盖）。 */
  hasUserAction: () => boolean;
  /** 在途播放器写入的最大顺序；无在途时为 null（用于撤销执行时保护后改在途写入）。 */
  getLatestPendingOrder: () => number | null;
};

/**
 * 播放器「同场连播」偏好写入协调器：
 * - 写入顺序在真正入队前同步分配，成功/失败都更新共享确认快照；
 * - 连续点击按写入链串行，只有最后一次点击的 UI 结果生效，但每次成功仍确认其写入顺序；
 * - 失败时用带读取水位的权威回读恢复，回读失败退回最后确认值/点击前值；
 * - 成功确认外部覆盖顺序，失败清理未确认覆盖，避免污染设置页表单/基线与撤销。
 */
export function createAutoPlayPreferenceController(
  options: AutoPlayPreferenceControllerOptions,
): AutoPlayPreferenceController {
  let saveSeq = 0;
  let writeChain: Promise<void> = Promise.resolve();
  const pendingOrders: number[] = [];
  // 已点击但写入顺序尚未在写链中分配的播放器操作数：撤销保护需要把这段窗口也视为“在途”。
  let pendingActions = 0;
  let latestPlayerOrder = 0;
  const settlePending = (order: number) => {
    if (order <= 0) return;
    const index = pendingOrders.indexOf(order);
    if (index !== -1) pendingOrders.splice(index, 1);
  };

  const change = async (next: boolean) => {
    const seq = ++saveSeq;
    const previous = options.getCurrent();
    options.setUi(next);
    options.syncOptimistic({ autoPlaySameGroup: next });
    if (!options.isTauri()) return;
    pendingActions += 1;
    let actionSettled = false;
    const settleAction = () => {
      if (actionSettled) return;
      actionSettled = true;
      pendingActions -= 1;
    };
    let failedOrder = 0;
    try {
      // 保证连续点击按用户操作顺序写库，前一次失败不阻断下一次。
      const write = writeChain.then(() => {
        const order = options.confirmation.nextWriteOrder();
        latestPlayerOrder = order;
        failedOrder = order;
        pendingOrders.push(order);
        return options
          .write({ autoPlaySameGroup: next }, { changedKeys: ["autoPlaySameGroup"] })
          .then((result) => ({ result, order }));
      });
      writeChain = write.then(
        () => undefined,
        () => undefined,
      );
      const { result, order } = await write;
      settlePending(order);
      settleAction();
      const savedValue = result.settings.autoPlaySameGroup === true;
      // 每次成功写入都按真实提交顺序确认，即使 UI 已被更晚点击/权威回包取代。
      options.confirmation.rememberConfirmedFields(
        result.settings,
        ["autoPlaySameGroup"],
        order,
      );
      options.confirmation.rememberMissingFields(result.settings, 0);
      const stale = options.confirmation.isWriteSuperseded("autoPlaySameGroup", order);
      const superseded = seq !== saveSeq || stale;
      options.confirmExternal(
        { autoPlaySameGroup: savedValue },
        order,
        superseded ? { supersededKeys: ["autoPlaySameGroup"] } : undefined,
      );
      options.discardUndoKeys(["autoPlaySameGroup"], order);
      if (seq !== saveSeq) return;
      if (stale) {
        // 没有后续点击时，界面和设置页可能仍停在本次乐观预览，按最新确认值纠正。
        const current = options.confirmation.getConfirmedField("autoPlaySameGroup");
        if (typeof current === "boolean") {
          options.setUi(current);
          options.reconcileExternal({ autoPlaySameGroup: current });
        }
        return;
      }
      options.setUi(savedValue);
    } catch (err) {
      settlePending(failedOrder);
      settleAction();
      if (seq !== saveSeq) return;
      let restored: boolean | undefined;
      try {
        const token = options.confirmation.beginRead();
        const fresh = await options.read();
        if (seq !== saveSeq) return;
        restored = options.confirmation.applyRead(
          fresh, token, ["autoPlaySameGroup"], failedOrder,
        ).autoPlaySameGroup;
      } catch {
        // 回读期间可能有其他有效读取，等回读结算后再取最新确认值。
      }
      if (seq !== saveSeq) return;
      if (restored === undefined) {
        const confirmed = options.confirmation.getConfirmedField("autoPlaySameGroup");
        restored = typeof confirmed === "boolean" ? confirmed : previous;
      }
      options.setUi(restored);
      options.reconcileExternal({ autoPlaySameGroup: restored });
      options.reportError(err);
    }
  };

  return {
    change,
    applyCommitted: (value, writeOrder) => {
      const confirmedOrder = options.confirmation.getConfirmedOrder("autoPlaySameGroup");
      // 点击后到写链分配顺序前也算在途。失败回读阶段已不在 pendingOrders，
      // 仍需保留写入顺序，避免迟到的撤销吞掉失败回滚或错误提示。
      if (
        pendingActions > pendingOrders.length ||
        latestPlayerOrder > writeOrder ||
        options.confirmation.isWriteSuperseded("autoPlaySameGroup", writeOrder)
      ) return;
      // 保存和撤销均已按实际修改的键登记顺序。只有同键提交能取代播放器操作，
      // 否则失败回读结束时仍须通知用户并同步设置页。
      if (confirmedOrder === writeOrder) saveSeq += 1;
      options.setUi(value);
    },
    hasUserAction: () => saveSeq > 0,
    getLatestPendingOrder: () => {
      if (pendingActions > pendingOrders.length) return Number.POSITIVE_INFINITY;
      return pendingOrders.length > 0 ? Math.max(...pendingOrders) : null;
    },
  };
}
