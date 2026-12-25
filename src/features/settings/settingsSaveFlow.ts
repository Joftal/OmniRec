import type { Settings } from "../../lib/bindings/Settings";
import type { SettingsLeaveSaveResult } from "../../lib/settingsLeaveGuard.ts";
import { deferredSettingsChanges, IMMEDIATE_SETTING_KEYS, settingValuesEqual } from "./settingsDiff.ts";
import {
  applySettingsSaveResult,
  hasPendingSettingsDraft,
  parseSettingsBaseline,
  planSettingsSave,
  type SettingsSaveJournal,
} from "./settingsDraft.ts";
import type { SettingsConfirmationTracker } from "./settingsConfirmation.ts";
import { buildSettingsUndo, type SettingsUndo } from "./settingsUndo.ts";

export type SettingsSaveResult = SettingsLeaveSaveResult<SettingsUndo>;

export type SettingsEditJournal = {
  /** 新一次保存开始时清空上一次保存期间的写入记录。 */
  beginSave: () => void;
  /** 离开、重载或卸载时丢弃未消费的记录。 */
  clear: () => void;
  /** 记录保存期间的真实表单写入（用户编辑与即时偏好回滚）。 */
  recordForm: (patch: Partial<Settings>) => void;
  /** 记录即时设置乐观预览：更新表单写入与来源 preview，不视为已确认外部覆盖。 */
  recordImmediatePreview: (patch: Partial<Settings>) => void;
  /**
   * 记录顶栏等外部同步：更新外部覆盖日志；默认同时更新表单与持久基线。
   * updateForm=false 时只记持久基线覆盖（用户后改草稿仍占据表单时使用）。
   */
  recordExternal: (patch: Partial<Settings>, options?: { updateForm?: boolean }) => void;
  /** 顶栏等外部偏好写入已落库成功：确认该键属于真实外部覆盖及其写入顺序。 */
  confirmExternal: (patch: Partial<Settings>, order?: number) => void;
  /**
   * 查询字段当前表单值的最后写入来源：
   * - form：用户编辑草稿，权威回填必须保留；
   * - external：顶栏等外部同步，可被权威回填覆盖；
   * - preview：SettingsView 即时设置的乐观预览，等待确认/权威校正，可被覆盖。
   */
  getFormOrigin: (key: string) => "form" | "external" | "preview" | undefined;
  /** 记录保存期间已落库的即时设置基线写入。 */
  recordBaseline: (patch: Partial<Settings>) => void;
  /**
   * 浮层「撤销更改」丢弃本地草稿：把表单还原到基线，同时清除被撤销草稿的 form 来源，
   * 保留未确认外部偏好（external）来源，避免失败回填被误判为用户新草稿。
   */
  resetFormToBaseline: (baseline: Settings, changedKeys: readonly string[]) => void;
  /**
   * 用权威持久值纠正失败的外部写入：
   * - 更新持久基线覆盖（成功落库的外部覆盖保留权威值，失败尝试移除外部覆盖）；
   * - 仅返回可以安全覆盖表单的字段——用户之后又改过的草稿保留，不清空。
   */
  reconcileExternal: (patch: Partial<Settings>) => Partial<Settings>;
  /** 写入顺序晚于给定保存顺序的已确认外部覆盖字段。 */
  confirmedExternalKeysAfter: (order: number) => string[];
  snapshot: () => SettingsSaveJournal;
};

/**
 * 保存期间的写入日志：只记录本次保存发起之后的写入，按写入时间顺序覆盖同键最新值。
 * 同键改回旧值也会保留外部写入记录，避免用前后 diff 反推时丢掉外部覆盖。
 */
export function createSettingsEditJournal(): SettingsEditJournal {
  let formWrites: Record<string, unknown> = {};
  let externalWrites: Record<string, unknown> = {};
  let baselineWrites: Record<string, unknown> = {};
  // 记录表单最后写入来源：持久化外部写入失败回滚时，只覆盖仍由外部同步占据的值，
  // 用户随后编辑的新草稿（来源 form）必须保留。来源跨保存周期记录，直到重新加载清空。
  const formOrigins: Record<string, "form" | "external" | "preview"> = {};
  let confirmedExternalOrders: Record<string, number> = {};
  const keysOf = (patch: Partial<Settings>) => Object.keys(patch as Record<string, unknown>);
  const assign = (target: Record<string, unknown>, patch: Partial<Settings>) => {
    for (const [key, value] of Object.entries(patch as Record<string, unknown>)) {
      target[key] = value;
    }
  };
  return {
    beginSave: () => {
      formWrites = {};
      externalWrites = {};
      baselineWrites = {};
      confirmedExternalOrders = {};
    },
    clear: () => {
      formWrites = {};
      externalWrites = {};
      baselineWrites = {};
      confirmedExternalOrders = {};
      for (const key of Object.keys(formOrigins)) delete formOrigins[key];
    },
    recordForm: (patch) => {
      assign(formWrites, patch);
      for (const key of keysOf(patch)) formOrigins[key] = "form";
    },
    recordImmediatePreview: (patch) => {
      assign(formWrites, patch);
      for (const key of keysOf(patch)) formOrigins[key] = "preview";
    },
    recordExternal: (patch, options) => {
      assign(externalWrites, patch);
      if (options?.updateForm === false) return;
      assign(formWrites, patch);
      for (const key of keysOf(patch)) formOrigins[key] = "external";
    },
    getFormOrigin: (key) => formOrigins[key],
    confirmExternal: (patch, order) => {
      const effectiveOrder = order ?? Number.POSITIVE_INFINITY;
      for (const key of keysOf(patch)) {
        const previous = confirmedExternalOrders[key];
        if (previous === undefined || effectiveOrder > previous) {
          confirmedExternalOrders[key] = effectiveOrder;
        }
      }
    },
    recordBaseline: (patch) => {
      assign(baselineWrites, patch);
    },
    resetFormToBaseline: (baseline, changedKeys) => {
      const baselineRecord = baseline as unknown as Record<string, unknown>;
      // 丢弃草稿：所有 form 来源失效并回落到基线；外部来源（未确认/已确认顶栏偏好）保留。
      for (const key of Object.keys(formOrigins)) {
        if (formOrigins[key] === "form" && !IMMEDIATE_SETTING_KEYS.has(key)) {
          if (Object.prototype.hasOwnProperty.call(baselineRecord, key)) {
            formWrites[key] = baselineRecord[key];
          }
          delete formOrigins[key];
        }
      }
      for (const key of changedKeys) {
        if (Object.prototype.hasOwnProperty.call(baselineRecord, key)) {
          formWrites[key] = baselineRecord[key];
        }
      }
    },
    reconcileExternal: (patch) => {
      const formPatch: Record<string, unknown> = {};
      for (const [key, value] of Object.entries(patch as Record<string, unknown>)) {
        if (confirmedExternalOrders[key] !== undefined) {
          externalWrites[key] = value;
        } else {
          // 本次外部写入失败：不能继续作为覆盖值影响在途保存或撤销剔除。
          delete externalWrites[key];
        }
        if (formOrigins[key] !== "form") {
          formWrites[key] = value;
          formPatch[key] = value;
          formOrigins[key] = "external";
        }
      }
      return formPatch as Partial<Settings>;
    },
    confirmedExternalKeysAfter: (order) =>
      Object.entries(confirmedExternalOrders)
        .filter(([, confirmedOrder]) => confirmedOrder > order)
        .map(([key]) => key),
    snapshot: () => ({
      formWrites: { ...formWrites } as Partial<Settings>,
      externalWrites: { ...externalWrites } as Partial<Settings>,
      baselineWrites: { ...baselineWrites } as Partial<Settings>,
    }),
  };
}

export type SettingsSaveFlowDeps = {
  nextSaveSeq: () => number;
  isLatestSave: (seq: number) => boolean;
  isMounted: () => boolean;
  getLoadFailed: () => boolean;
  getProxyConflict: () => boolean;
  getForm: () => Settings | null;
  getBaselineJson: () => string;
  getProxyRevision: () => number | null;
  applyForm: (next: Settings) => void;
  applyBaseline: (json: string) => void;
  setSaving: (saving: boolean) => void;
  rememberProxyRevision: (revision: number | null) => void;
  setProxyConflict: (conflict: boolean) => void;
  openProxyPage: () => void;
  notifyError: (error: unknown) => void;
  notifySuccess: (message: string) => void;
  translate: (key: string, params?: Record<string, unknown>) => string;
  settingsUpdate: (
    patch: Partial<Settings>,
    options: { changedKeys: string[]; proxyRevision?: number },
  ) => Promise<{
    settings: Settings;
    proxyRevision: number | null;
    previousSettings?: Settings;
  }>;
  proxyRuntime: () => Promise<unknown>;
  checkProxyUrl: (enabled: boolean, raw: string) => { issue: string; blocking: boolean } | null;
  /** 后端确认的保存结果（不含未确认乐观预览）与本次保存写入顺序；返回当前界面实际语言用于提示。 */
  onSaved: (settings: Settings, writeOrder: number) => string | void;
  /** 本次保存已提交落库（在等待运行快照之前触发），用于作废更早的暂存离页撤销。 */
  onSaveCommitted?: () => void;
  onAfterSavedRefresh: () => void;
  /** 只解析已确认设置的语言偏好为实际语言（不写 localStorage/界面）。 */
  resolveSavedLanguage: (settings: Settings) => string;
  confirmation: SettingsConfirmationTracker;
  journal: SettingsEditJournal;
  savingRef: { current: Promise<SettingsSaveResult> | null };
};

export type SettingsExternalConfirmOptions = {
  /** 已有更晚外部用户操作/预览在途的字段：本次较早成功只记确认日志，不覆盖表单/基线中的更晚预览。 */
  supersededKeys?: readonly string[];
};

export type SettingsSyncBridge = {
  /** 顶栏等外部入口的乐观同步：更新表单/基线并记入外部覆盖日志。 */
  syncExternal: (patch: Partial<Settings>) => void;
  /**
   * 外部偏好写入成功：确认该键为真实外部覆盖及其写入顺序，保留撤销剔除依据；
   * 同时安全补齐新挂载设置页的已确认变化（保护用户后改草稿、更晚预览与更新确认）。
   */
  confirmExternal: (
    patch: Partial<Settings>,
    order?: number,
    options?: SettingsExternalConfirmOptions,
  ) => void;
  /** 外部偏好写入失败后的权威值回填：更新基线/在途日志，只覆盖未被用户后改的表单值。 */
  reconcileExternal: (patch: Partial<Settings>) => void;
};

export type SettingsSaveFlow = SettingsSyncBridge & {
  save: (options?: { quiet?: boolean }) => Promise<SettingsSaveResult>;
  /** 用户编辑表单：更新表单并记入当前保存日志。 */
  patchForm: (patch: Partial<Settings>) => void;
  /** 浮层「撤销更改」：丢弃本地草稿并保留未确认外部偏好来源。 */
  discardFormDrafts: () => void;
  recordFormWrite: (patch: Partial<Settings>) => void;
};

const failedSave = (): SettingsSaveResult => ({
  ok: false,
  undo: null,
  hasPendingDraft: true,
});

const errorCode = (err: unknown): unknown =>
  err && typeof err === "object" ? (err as { code?: unknown }).code : undefined;

/**
 * 设置保存流程（与 React 状态解耦，便于离线行为测试）：
 * - 顶栏外部同步不再作废同一次保存结果；外部覆盖按写入日志合并并保留最新偏好和二次草稿；
 * - 保存回包的精确代理版本在等待运行快照前绑定，旧运行快照由调用方按版本判定，不误报冲突；
 * - 只有重新加载/卸载会通过 saveSeq 作废迟到回包；真实失败始终提示并保持当前草稿；
 * - 撤销快照剔除保存期间被外部入口改写的字段，避免撤销覆盖顶栏后来的设置。
 */
export function createSettingsSaveFlow(deps: SettingsSaveFlowDeps): SettingsSaveFlow {
  const { journal } = deps;
  // 当前保存已分配的写入顺序：早于它的外部确认已包含在本次 settings_update 的读取结果中，
  // 不能再写入本次保存日志叠加覆盖保存回包。
  let activeSaveWriteOrder: number | null = null;

  const patchForm = (patch: Partial<Settings>) => {
    const current = deps.getForm();
    if (!current) return;
    deps.applyForm({ ...current, ...patch });
    const draft: Record<string, unknown> = {};
    const preview: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(patch as Record<string, unknown>)) {
      // 即时设置没有延迟草稿：saveImmediate 的 patchForm 只是乐观预览，需允许权威回填纠正。
      if (IMMEDIATE_SETTING_KEYS.has(key)) preview[key] = value;
      else draft[key] = value;
    }
    if (Object.keys(draft).length > 0) journal.recordForm(draft as Partial<Settings>);
    if (Object.keys(preview).length > 0) journal.recordImmediatePreview(preview as Partial<Settings>);
  };

  const syncExternal = (patch: Partial<Settings>) => {
    // 先记录外部写入（即使表单/基线尚未加载或已卸载数据），再合并到当前表单与持久基线。
    journal.recordExternal(patch);
    const current = deps.getForm();
    if (current) deps.applyForm({ ...current, ...patch });
    const baseline = parseSettingsBaseline(deps.getBaselineJson());
    if (baseline) deps.applyBaseline(JSON.stringify({ ...baseline, ...patch }));
  };

  const confirmExternal = (
    patch: Partial<Settings>,
    order?: number,
    options?: SettingsExternalConfirmOptions,
  ) => {
    // 早于当前提交的成功已计入写前值。若在此登记，下一次失败回填会把旧值
    // 当作本次保存后的外部覆盖，导致更晚的表单保存被误判为未保存。
    const recordForSave =
      activeSaveWriteOrder === null || order === undefined || order > activeSaveWriteOrder;
    if (recordForSave) journal.confirmExternal(patch, order);
    const superseded = new Set(options?.supersededKeys ?? []);
    const form = deps.getForm();
    const baseline = parseSettingsBaseline(deps.getBaselineJson());
    const appliedPatch: Record<string, unknown> = {};
    const baselineOnlyPatch: Record<string, unknown> = {};
    const formPatch: Record<string, unknown> = {};
    const baselinePatch: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(patch as Record<string, unknown>)) {
      if (superseded.has(key)) continue;
      // 更新的写入或失败恢复都可能已使这次确认过期。
      if (order !== undefined && deps.confirmation.isWriteSuperseded(key, order)) continue;
      const origin = journal.getFormOrigin(key);
      if (origin === "external" || origin === "preview") {
        const externalPreview = journal.snapshot().externalWrites as Record<string, unknown>;
        const visibleValue = form ? form[key as keyof Settings] : externalPreview[key];
        if (
          (form || Object.prototype.hasOwnProperty.call(externalPreview, key)) &&
          !settingValuesEqual(key, visibleValue, value)
        ) {
          // 表单或加载期日志里已有比本次确认更晚的外部预览：保留预览，等待更晚写入结算或失败回读。
          continue;
        }
      }
      baselinePatch[key] = value;
      if (origin === "form") {
        // 用户后改的同键草稿：只更新持久基线与外部覆盖日志，不清空草稿。
        baselineOnlyPatch[key] = value;
        continue;
      }
      appliedPatch[key] = value;
      formPatch[key] = value;
    }
    if (recordForSave) {
      if (Object.keys(appliedPatch).length > 0) {
        journal.recordExternal(appliedPatch as Partial<Settings>);
        if (Object.keys(baselineOnlyPatch).length > 0) {
          journal.recordExternal(baselineOnlyPatch as Partial<Settings>, { updateForm: false });
        }
      } else if (Object.keys(baselineOnlyPatch).length > 0) {
        journal.recordExternal(baselineOnlyPatch as Partial<Settings>, { updateForm: false });
      }
    }
    if (form && Object.keys(formPatch).length > 0) {
      deps.applyForm({ ...form, ...formPatch } as Settings);
    }
    if (baseline && Object.keys(baselinePatch).length > 0) {
      deps.applyBaseline(JSON.stringify({ ...baseline, ...baselinePatch }));
    }
  };

  const reconcileExternal = (patch: Partial<Settings>) => {
    const formPatch = journal.reconcileExternal(patch);
    if (Object.keys(formPatch).length > 0) {
      const current = deps.getForm();
      if (current) deps.applyForm({ ...current, ...formPatch });
    }
    const baseline = parseSettingsBaseline(deps.getBaselineJson());
    if (baseline) deps.applyBaseline(JSON.stringify({ ...baseline, ...patch }));
  };

  const discardFormDrafts = () => {
    const baseline = parseSettingsBaseline(deps.getBaselineJson());
    if (!baseline) return;
    const current = deps.getForm();
    if (!current) return;
    // 即时设置可能仍在排队写入，不属于本地撤销范围。
    const rollback = deferredSettingsChanges(current, baseline);
    deps.applyForm({ ...current, ...rollback });
    journal.resetFormToBaseline(baseline, Object.keys(rollback));
  };

  const recordFormWrite = (patch: Partial<Settings>) => {
    journal.recordForm(patch);
  };

  // 本地校验失败时连提示组件自身也可能抛错，不能让手动保存同步抛出或重复通知。
  const reportPreflightError = (error: unknown) => {
    try {
      deps.notifyError(error);
    } catch {
      console.warn("Could not display the settings validation error");
    }
  };

  const save = (options?: { quiet?: boolean }): Promise<SettingsSaveResult> => {
    const running = deps.savingRef.current;
    if (running) return running;
    const formSnapshot = deps.getForm();
    const plan = planSettingsSave({
      loadFailed: deps.getLoadFailed(),
      form: formSnapshot,
      initialJson: deps.getBaselineJson(),
    });
    if (plan.kind === "failed") return Promise.resolve(failedSave());
    if (plan.kind === "clean") {
      return Promise.resolve({ ok: true, undo: null, hasPendingDraft: false });
    }
    const { previous, changed, proxyChanged } = plan;
    const formAtStart = formSnapshot as Settings;
    let proxyRevisionAtStart: number | null = null;
    // 未通过本地检查就不会提交。保留进行中的「重新核对」与草稿日志。
    if (proxyChanged) {
      try {
        const proxyConflictAtStart = deps.getProxyConflict();
        proxyRevisionAtStart = deps.getProxyRevision();
        if (proxyConflictAtStart || proxyRevisionAtStart === null) {
          deps.setProxyConflict(true);
          deps.openProxyPage();
          reportPreflightError(deps.translate("proxy.conflict.toast"));
          return Promise.resolve(failedSave());
        }
        // 非空地址即使关闭也要校验，后端仍作最终裁决。
        const urlCheck = deps.checkProxyUrl(
          formAtStart.proxyEnabled ?? false,
          formAtStart.proxyUrl ?? "",
        );
        if (urlCheck?.blocking) {
          deps.openProxyPage();
          reportPreflightError(deps.translate(`proxy.issues.${urlCheck.issue}`, {
            defaultValue: deps.translate("proxy.issues.invalid"),
          }));
          return Promise.resolve(failedSave());
        }
      } catch (error) {
        reportPreflightError(error);
        return Promise.resolve(failedSave());
      }
    }
    const seq = deps.nextSaveSeq();
    const task = (async (): Promise<SettingsSaveResult> => {
      journal.beginSave();
      deps.setSaving(true);
      let currentWriteOrder: number | null = null;
      try {
        // 与真实 IPC 写入队列同步分配提交顺序，供确认快照与失败回读判定新旧。
        const writeOrder = deps.confirmation.nextWriteOrder();
        const snapshotStart = deps.confirmation.beginRead();
        currentWriteOrder = writeOrder;
        activeSaveWriteOrder = writeOrder;
        const savedResult = await deps.settingsUpdate(changed, {
          changedKeys: Object.keys(changed),
          ...(proxyChanged && proxyRevisionAtStart !== null
            ? { proxyRevision: proxyRevisionAtStart }
            : {}),
        });
        const result = savedResult.settings;
        // 原子回包给出的是本次提交后的精确版本；旧版后端没有该字段时绝不能事后读快照猜测。
        const savedProxyRevision = savedResult.proxyRevision;
        // 撤销前值取本次提交前真正已确认的持久值，不取可能含乐观预览的 previous。
        const confirmedBefore = deps.confirmation.snapshotConfirmed(Object.keys(changed));
        // 只把本次实际提交的字段标成新确认顺序；未改字段不压过更早失败偏好的回读。
        deps.confirmation.rememberConfirmedFields(result, Object.keys(changed), writeOrder);
        // 持久化成功独立于页面存活。旧页面只登记真正写入的键，不改表单、不提示、不发布撤销。
        if (!deps.isMounted() || !deps.isLatestSave(seq)) {
          return failedSave();
        }
        const confirmedSettings = deps.confirmation.mergeWriteSnapshot(result, writeOrder, snapshotStart);
        const formNow = deps.getForm() ?? formAtStart;
        const baselineNow = parseSettingsBaseline(deps.getBaselineJson()) ?? previous;
        const { nextForm, nextBaseline } = applySettingsSaveResult({
          previous,
          formAtStart,
          formNow,
          baselineNow,
          saved: confirmedSettings,
          journal: journal.snapshot(),
        });
        deps.applyForm(nextForm);
        deps.applyBaseline(JSON.stringify(nextBaseline));
        // 新保存已经提交落库：更早暂存的离页撤销立即过期，导航仍可继续。
        try {
          deps.onSaveCommitted?.();
        } catch (err) {
          deps.notifyError(err);
        }
        if (proxyChanged) {
          // 版本缺失时需要重新核对，不能猜测此后读到的版本仍属于这份草稿。
          // 在等待运行快照前先绑定保存回包里的精确版本，后续外部同步不得回退它。
          deps.rememberProxyRevision(savedProxyRevision);
        }
        // 清脏后可以随时离页。把全局副作用和提交放在同一个同步阶段，
        // 不依赖页面在运行快照返回时仍挂载，也不在返回后重复覆盖新的顶栏操作。
        const savedLanguage =
          deps.onSaved(confirmedSettings, writeOrder) ??
          deps.resolveSavedLanguage(confirmedSettings);
        // save 闭包捕获的是切换语言前的 t；提示文案要按刚保存的语言取，否则会滞后一版。
        if (!options?.quiet) {
          deps.notifySuccess(deps.translate("settings.savedAll", { lng: savedLanguage }));
        }
        if (proxyChanged) {
          try {
            await deps.proxyRuntime();
          } catch {
            // 运行快照刷新失败不影响已经落库的保存，订阅与后续事件会重试。
          }
          if (!deps.isMounted()) {
            // 保存已经同步给 App，不再触碰离开的页面或发布过期撤销。
            return { ok: true, undo: null, hasPendingDraft: false };
          }
          // 原页仍挂载但已重载时，旧离页请求无权清除新草稿。
          if (!deps.isLatestSave(seq)) return failedSave();
        }
        deps.onAfterSavedRefresh();
        // 只有写入顺序晚于本次保存的已确认外部覆盖才剔除撤销；
        // 更早的顶栏写入即使回包迟到，也应能撤销回它刚确认的值。
        const externalKeys = new Set(journal.confirmedExternalKeysAfter(writeOrder));
        // 失败回读本身不应剥夺撤销。只有更新结果确实替换了本次提交值，才跳过该键。
        for (const key of Object.keys(changed) as (keyof Settings)[]) {
          if (deps.confirmation.isWriteSuperseded(key, writeOrder) &&
              !settingValuesEqual(key, result[key], deps.confirmation.getConfirmedField(key))) {
            externalKeys.add(key);
          }
        }
        const undoPreviousRecord = { ...previous, ...confirmedBefore } as Record<string, unknown>;
        const previousSettings = savedResult.previousSettings;
        if (previousSettings) {
          // 优先使用 settingsUpdate 内部 settingsGet 读到的真实写前值（不增加 IPC）。
          for (const key of Object.keys(changed)) {
            if (Object.prototype.hasOwnProperty.call(previousSettings, key)) {
              undoPreviousRecord[key] = (previousSettings as Record<string, unknown>)[key];
            }
          }
        }
        const undoPrevious = undoPreviousRecord as Settings;
        return {
          ok: true,
          undo: buildSettingsUndo(undoPrevious, changed, savedProxyRevision, {
            excludedKeys: externalKeys,
            writeOrder,
          }),
          hasPendingDraft: hasPendingSettingsDraft({
            loadFailed: false,
            form: deps.getForm(),
            baseline: parseSettingsBaseline(deps.getBaselineJson()),
          }),
        };
      } catch (err) {
        if (deps.isMounted() && deps.isLatestSave(seq)) {
          if (errorCode(err) === "proxy_conflict") {
            // 后端拒绝旧版本代理草稿：用本地化文案提示，并立即重读快照显示重新核对入口。
            deps.setProxyConflict(true);
            deps.openProxyPage();
            deps.notifyError(deps.translate("proxy.conflict.toast"));
            void deps.proxyRuntime().catch(() => undefined);
          } else {
            deps.notifyError(err);
            // 代理字段可能因并发版本冲突被后端拒绝：立刻重读快照，让冲突提示与重新核对入口出现。
            if (proxyChanged) {
              void deps.proxyRuntime().catch(() => undefined);
            }
          }
        }
        return failedSave();
      } finally {
        if (deps.isMounted()) deps.setSaving(false);
        if (currentWriteOrder !== null && activeSaveWriteOrder === currentWriteOrder) {
          activeSaveWriteOrder = null;
        }
      }
    })();
    deps.savingRef.current = task;
    void task.finally(() => {
      if (deps.savingRef.current === task) deps.savingRef.current = null;
    });
    return task;
  };

  return {
    save,
    patchForm,
    discardFormDrafts,
    syncExternal,
    confirmExternal,
    reconcileExternal,
    recordFormWrite,
  };
}
