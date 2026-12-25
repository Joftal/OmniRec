import type { Settings } from "../../lib/bindings/Settings";
import {
  deferredSettingsChanges,
  hasDeferredSettingChanges,
  PROXY_SETTING_KEYS,
  settingsChanges,
} from "./settingsDiff.ts";

/** 解析设置保存基线；空串、非法 JSON 或非对象一律视为尚未建立可用基线。 */
export function parseSettingsBaseline(initialJson: string): Settings | null {
  if (!initialJson) return null;
  try {
    const parsed = JSON.parse(initialJson) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    return parsed as Settings;
  } catch {
    return null;
  }
}

export type SettingsSavePlan =
  | { kind: "failed" }
  | { kind: "clean" }
  | {
      kind: "update";
      previous: Settings;
      changed: Partial<Settings>;
      proxyChanged: boolean;
    };

/**
 * 离页/手动保存前的统一判定：
 * - 未加载、加载失败或基线不可解析：保持阻断（failed）；
 * - 已加载且按 settingsChanges/countDeferredSettingChanges 口径无实际差异：无需更新（clean）；
 * - 确有延迟设置差异：只提交这些字段，并标记是否涉及代理字段以启用版本保护。
 */
export function planSettingsSave(input: {
  loadFailed: boolean;
  form: Settings | null;
  initialJson: string;
}): SettingsSavePlan {
  if (input.loadFailed) return { kind: "failed" };
  const previous = parseSettingsBaseline(input.initialJson);
  if (!input.form || !previous) return { kind: "failed" };
  const changed = deferredSettingsChanges(previous, input.form);
  if (Object.keys(changed).length === 0) return { kind: "clean" };
  const proxyChanged = PROXY_SETTING_KEYS.some((key) => key in changed);
  return { kind: "update", previous, changed, proxyChanged };
}

/**
 * 保存回包落地时的状态合并：
 * - 基线保留保存期间外部同步进来的字段（例如顶栏切换主题/语言）；
 * - 表单保留保存期间用户相对发起时表单新增的实际草稿差异；
 * - 两者都用规范化比较，因此同值 patch、改后复原和代理集合重排不会留下假脏。
 */
export type SettingsSaveJournal = {
  /** 保存期间所有表单写入（用户编辑、即时偏好、外部同步）的最新值。 */
  formWrites: Partial<Settings>;
  /** 保存期间顶栏等外部入口同步的最新值（包括改回原值的键）。 */
  externalWrites: Partial<Settings>;
  /** 保存期间已落库的即时设置基线写入（不经过外部偏好通道）。 */
  baselineWrites?: Partial<Settings>;
};

export function applySettingsSaveResult(input: {
  previous: Settings;
  formAtStart: Settings;
  formNow: Settings;
  baselineNow: Settings;
  saved: Settings;
  /** 保存期间显式记录的写入来源；给出时不再从前后差异反推外部覆盖。 */
  journal?: SettingsSaveJournal;
}): { nextForm: Settings; nextBaseline: Settings } {
  if (input.journal) {
    // 基线以本次后端原子回包为权威，再叠加保存期间显式记录的即时基线写入与外部覆盖。
    // 不能用 previous/baselineNow 的差异反推：previous 可能含未确认的乐观预览，
    // baselineNow 也可能已被更早写入的失败回读修正，二者都会把旧值错误覆盖到本次保存结果上。
    const nextBaseline = {
      ...input.saved,
      ...(input.journal.baselineWrites ?? {}),
      ...input.journal.externalWrites,
    };
    // 保存期间真实发生的表单写入（包括二次草稿和外部同步的最后一次写入）都要保留。
    const nextForm = { ...input.saved, ...input.journal.formWrites };
    return { nextForm, nextBaseline };
  }
  const baselineDrift = settingsChanges(input.previous, input.baselineNow);
  const nextBaseline = { ...input.saved, ...baselineDrift };
  const draftDelta = settingsChanges(input.formAtStart, input.formNow);
  const nextForm = { ...input.saved, ...draftDelta };
  return { nextForm, nextBaseline };
}

export type ProxyRuntimeSyncDecision = "ignore" | "conflict" | "follow";

/**
 * 运行快照版本变化时的统一处理口径：
 * - 正在保存时不处理，保存回包会绑定精确版本；
 * - 本地已有版本且运行快照更旧或相等：不是外部并发修改，不报冲突也不跟随；
 * - 快照确实更新且存在代理草稿：标冲突并保留草稿；
 * - 无草稿才自动跟随；本地版本缺失（旧后端/读取失败）时保持安全判断，有草稿仍报冲突。
 */
export function planProxyRuntimeSync(input: {
  runtimeRevision: number;
  localRevision: number | null;
  saving: boolean;
  proxyDirty: boolean;
}): ProxyRuntimeSyncDecision {
  if (input.saving) return "ignore";
  if (input.localRevision !== null && input.runtimeRevision <= input.localRevision) {
    return "ignore";
  }
  if (input.proxyDirty) return "conflict";
  return "follow";
}

/** 以当前表单相对最新已保存基线的实际差异判断是否仍有未保存草稿（含加载失败阻断）。 */
export function hasPendingSettingsDraft(input: {
  loadFailed: boolean;
  form: Settings | null;
  baseline: Settings | null;
}): boolean {
  if (input.loadFailed || !input.form || !input.baseline) return true;
  return hasDeferredSettingChanges(input.baseline, input.form);
}

export type ProxySettingsSnapshot = Pick<
  Settings,
  "proxyEnabled" | "proxyUrl" | "proxyPlatforms"
>;

export type ProxyRuntimeFollowOptions = {
  /** 运行快照给出的目标配置版本（runtime.configRevision）。 */
  targetRevision: number;
  /** 在请求开始时读取本地绑定的代理版本快照。 */
  getLocalRevision: () => number | null;
  /** 当前表单是否相对基线改过代理字段（请求结束时重新判断）。 */
  hasProxyDraft: () => boolean;
  isCancelled: () => boolean;
  isSaving: () => boolean;
  load: () => Promise<ProxySettingsSnapshot | null>;
  apply: (fresh: ProxySettingsSnapshot, revision: number) => void;
  onError: () => void;
};

/**
 * 运行快照配置版本变化时自动跟随最新已保存代理配置。
 * 过期判定以请求开始时的本地版本为基线；请求期间本地版本变化、开始保存、
 * 出现代理草稿或 effect 已取消时都不能用旧回包覆盖当前状态。
 */
export async function followProxyRuntimeSettings(
  options: ProxyRuntimeFollowOptions,
): Promise<void> {
  const localRevisionAtStart = options.getLocalRevision();
  // 运行快照可能晚于本地已绑定的新版本到达：旧版本不能把本地 revision 回滚。
  if (
    localRevisionAtStart !== null &&
    options.targetRevision <= localRevisionAtStart
  ) {
    return;
  }
  let fresh: ProxySettingsSnapshot | null;
  try {
    fresh = await options.load();
  } catch {
    if (options.isCancelled() || options.isSaving()) return;
    if (options.getLocalRevision() !== localRevisionAtStart) return;
    options.onError();
    return;
  }
  if (!fresh || options.isCancelled() || options.isSaving()) return;
  if (options.getLocalRevision() !== localRevisionAtStart) return;
  if (options.hasProxyDraft()) return;
  options.apply(fresh, options.targetRevision);
}
