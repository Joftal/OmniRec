/**
 * 设置页离页保存协调：跨页动作（普通切页、通知跳转）共用同一份保存状态。
 * - 同一时刻只发起一次保存，保存中再次离开会等待同一个结果；
 * - 保存期间产生新草稿时返回 pendingDraft，调用方必须留在设置页保留修改；
 * - 保存失败/异常保持设置页与原草稿，调用方不得继续导航；
 * - 单次保存的异常只上报一次，避免并发等待或过期请求重复弹错。
 */
export type SettingsLeaveSaveResult<Undo> = {
  ok: boolean;
  undo: Undo | null;
  /** 保存成功但保存期间又产生了未保存草稿时，不得离页或清脏。 */
  hasPendingDraft?: boolean;
};

export type SettingsLeaveOutcome<Undo> =
  | { kind: "not_needed" }
  | { kind: "saved"; undo: Undo | null; pendingDraft: boolean }
  | { kind: "failed" };

export type SettingsLeaveGuardOptions<Tab extends string, Undo> = {
  getTab: () => Tab;
  isDirty: () => boolean;
  /** 返回最新注册的保存函数结果；未注册时返回 null。 */
  save: () => Promise<SettingsLeaveSaveResult<Undo>> | null;
  /** 一次保存成功只回调一次；pendingDraft 为 true 时调用方不得清脏或设置撤销。 */
  onSaved: (undo: Undo | null, pendingDraft: boolean) => void;
  /** 保存抛异常/被拒绝时只调用一次；正常业务失败由保存实现自行提示。 */
  onError?: (error: unknown) => void;
};

export type SettingsLeaveGuard<Undo> = {
  prepareLeave: () => Promise<SettingsLeaveOutcome<Undo>>;
  isSaving: () => boolean;
};

export function createSettingsLeaveGuard<Tab extends string, Undo>(
  options: SettingsLeaveGuardOptions<Tab, Undo>,
): SettingsLeaveGuard<Undo> {
  let inflight: Promise<SettingsLeaveOutcome<Undo>> | null = null;

  const reportError = (error: unknown) => {
    try {
      options.onError?.(error);
    } catch {
      // 错误上报本身失败不能留下未处理的拒绝或卡住离页保护。
    }
  };

  const startSave = (): Promise<SettingsLeaveOutcome<Undo>> => {
    let pending: Promise<SettingsLeaveSaveResult<Undo>> | null;
    try {
      pending = options.save();
    } catch (error) {
      reportError(error);
      return Promise.resolve({ kind: "failed" });
    }
    if (!pending) return Promise.resolve({ kind: "failed" });
    let task!: Promise<SettingsLeaveOutcome<Undo>>;
    task = Promise.resolve(pending)
      .then(
        (result): SettingsLeaveOutcome<Undo> => {
          if (!result || result.ok !== true) return { kind: "failed" };
          const pendingDraft = result.hasPendingDraft === true;
          try {
            options.onSaved(result.undo ?? null, pendingDraft);
          } catch (error) {
            reportError(error);
            return { kind: "failed" };
          }
          return { kind: "saved", undo: result.undo ?? null, pendingDraft };
        },
        (error): SettingsLeaveOutcome<Undo> => {
          reportError(error);
          return { kind: "failed" };
        },
      )
      .finally(() => {
        if (inflight === task) inflight = null;
      });
    inflight = task;
    return task;
  };

  return {
    prepareLeave: () => {
      if (options.getTab() !== "settings") return Promise.resolve({ kind: "not_needed" });
      if (inflight) return inflight;
      if (!options.isDirty()) return Promise.resolve({ kind: "not_needed" });
      return startSave();
    },
    isSaving: () => inflight !== null,
  };
}
