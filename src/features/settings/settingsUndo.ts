import type { Settings } from "../../lib/bindings/Settings";
import {
  IMMEDIATE_SETTING_KEYS,
  PROXY_SETTING_KEYS,
  settingValuesEqual,
} from "./settingsDiff.ts";

/**
 * settings_update 的原子返回契约：
 * 后端必须在写入提交的同一串行临界区内读取代理配置版本并随结果一起返回，
 * 不能在提交释放写锁后再单独读取最新快照（那样可能读到其他更新的版本）。
 * 字段统一使用 IPC camelCase：{ settings, proxyRevision }。
 * 仅返回 Settings 的旧版后端视为没有精确版本，前端不会猜测或事后读取版本来绑定撤销。
 */
export type SettingsUpdateResult = {
  settings: Settings;
  /** 本次提交后的精确代理配置版本；旧版回包没有该信息时为 null。 */
  proxyRevision: number | null;
  /** 前端写入队列在提交前读取到的真实持久设置（撤销前值的权威来源，不改变后端契约）。 */
  previousSettings?: Settings;
};

/**
 * 自动保存后底部「撤销」所需的最小快照：
 * - before 只保留本次实际改动且允许撤销的字段旧值；
 * - count 与 before 字段数一致，用于提示文案；
 * - proxyRevision 仅在 before 含代理字段时存在，绑定本次保存提交后的精确版本。
 */
export type SettingsUndo = {
  before: Partial<Settings>;
  count: number;
  proxyRevision?: number;
  /** 产生该撤销的保存写入顺序，用于区分更早/更晚的外部偏好覆盖。 */
  writeOrder?: number;
};

export type SettingsUndoUpdate = {
  patch: Partial<Settings>;
  options: {
    changedKeys: string[];
    proxyRevision?: number;
  };
};

const PROXY_KEY_SET = new Set<string>(PROXY_SETTING_KEYS);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isValidProxyRevision(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

/**
 * 兼容新版原子回包 { settings, proxyRevision } 与旧版裸 Settings 回包。
 * 版本缺失或格式非法时只标记为 null，让调用方走安全的降级路径。
 */
export function normalizeSettingsUpdateResult(raw: unknown): SettingsUpdateResult {
  if (!isRecord(raw)) throw new Error("settings_update returned an invalid response");
  if (isRecord(raw.settings)) {
    // 规范字段为 proxyRevision；兼容与运行快照同名的 configRevision，但两者都必须为有效版本号。
    const revision = isValidProxyRevision(raw.proxyRevision)
      ? raw.proxyRevision
      : isValidProxyRevision(raw.configRevision)
        ? raw.configRevision
        : null;
    return {
      settings: raw.settings as unknown as Settings,
      proxyRevision: revision,
    };
  }
  return { settings: raw as unknown as Settings, proxyRevision: null };
}

/**
 * 从本次保存的差异构造撤销快照。只收集真正变化且非即时落库的字段。
 * 若改动包含代理字段但缺少保存提交后的精确版本（旧版后端），只保留无关字段的撤销，
 * 宁可少撤销也绝不携带缺失/猜测的版本去覆盖代理配置。
 */
export function buildSettingsUndo(
  previous: Settings,
  changed: Partial<Settings>,
  savedProxyRevision: number | null,
  options?: { excludedKeys?: ReadonlySet<string>; writeOrder?: number },
): SettingsUndo {
  const prev = previous as unknown as Record<string, unknown>;
  const changedRecord = changed as unknown as Record<string, unknown>;
  const excludedKeys = options?.excludedKeys;
  const changedKeys = Object.keys(changedRecord).filter(
    (key) =>
      !IMMEDIATE_SETTING_KEYS.has(key) &&
      !excludedKeys?.has(key) &&
      // 调用方应传入 settingsChanges 的结果（新值）；这里再次核对，剔除值未变的键。
      !settingValuesEqual(key, prev[key], changedRecord[key]),
  );
  if (changedKeys.length === 0) return { before: {}, count: 0 };
  const touchesProxy = changedKeys.some((key) => PROXY_KEY_SET.has(key));
  let proxyRevision: number | undefined;
  let undoableKeys = changedKeys;
  if (touchesProxy) {
    if (isValidProxyRevision(savedProxyRevision)) proxyRevision = savedProxyRevision;
    else undoableKeys = changedKeys.filter((key) => !PROXY_KEY_SET.has(key));
  }
  if (undoableKeys.length === 0) return { before: {}, count: 0 };
  const before: Record<string, unknown> = {};
  for (const key of undoableKeys) before[key] = prev[key];
  return {
    before: before as unknown as Partial<Settings>,
    count: undoableKeys.length,
    ...(proxyRevision !== undefined ? { proxyRevision } : {}),
    ...(options?.writeOrder !== undefined ? { writeOrder: options.writeOrder } : {}),
  };
}

/**
 * 生成撤销请求：patch 只含 before 中的已变字段，changedKeys 同步收窄；
 * 只有涉及代理字段时才附带保存时绑定的 proxyRevision。
 * 若快照里出现代理字段却缺少有效版本，返回 null 拒绝发送，避免退化成无版本覆盖。
 */
export function buildUndoSettingsUpdate(undo: SettingsUndo): SettingsUndoUpdate | null {
  const before = undo.before as unknown as Record<string, unknown>;
  const keys = Object.keys(before).filter((key) => !IMMEDIATE_SETTING_KEYS.has(key));
  if (keys.length === 0) return null;
  const touchesProxy = keys.some((key) => PROXY_KEY_SET.has(key));
  if (touchesProxy && !isValidProxyRevision(undo.proxyRevision)) return null;
  const patch: Record<string, unknown> = {};
  for (const key of keys) patch[key] = before[key];
  return {
    patch: patch as unknown as Partial<Settings>,
    options: {
      changedKeys: keys,
      ...(touchesProxy ? { proxyRevision: undo.proxyRevision } : {}),
    },
  };
}

export function isProxyConflictError(err: unknown): boolean {
  return isRecord(err) && err.code === "proxy_conflict";
}

/**
 * 顶栏等外部入口在离页保存之后又写了偏好（主题/语言等）时，
 * 从待执行的离页撤销中剔除同名字段，避免撤销把后来的偏好覆盖回去。
 * 没有命中任何字段时返回原对象，命中且仍有其他可撤销字段时返回新快照；
 * 全部字段被剔除时返回 null，由调用方关闭撤销提示。
 */
export function removeSettingsUndoKeys(
  undo: SettingsUndo | null,
  keys: readonly string[],
  externalWriteOrder?: number,
): SettingsUndo | null {
  if (!undo) return null;
  // 外部写入早于产生该撤销的保存时，撤销仍应回到那次保存前的真实值，不能剔除。
  if (
    externalWriteOrder !== undefined &&
    undo.writeOrder !== undefined &&
    externalWriteOrder <= undo.writeOrder
  ) {
    return undo;
  }
  const remove = new Set(keys);
  const beforeRecord = undo.before as unknown as Record<string, unknown>;
  const remainingKeys = Object.keys(beforeRecord).filter(
    (key) => !IMMEDIATE_SETTING_KEYS.has(key) && !remove.has(key),
  );
  if (remainingKeys.length === Object.keys(beforeRecord).length) return undo;
  if (remainingKeys.length === 0) return null;
  const touchesProxy = remainingKeys.some((key) => PROXY_KEY_SET.has(key));
  const undoableKeys =
    touchesProxy && !isValidProxyRevision(undo.proxyRevision)
      ? remainingKeys.filter((key) => !PROXY_KEY_SET.has(key))
      : remainingKeys;
  if (undoableKeys.length === 0) return null;
  const before: Record<string, unknown> = {};
  for (const key of undoableKeys) before[key] = beforeRecord[key];
  const finalTouchesProxy = undoableKeys.some((key) => PROXY_KEY_SET.has(key));
  return {
    before: before as unknown as Partial<Settings>,
    count: undoableKeys.length,
    ...(finalTouchesProxy ? { proxyRevision: undo.proxyRevision } : {}),
    ...(undo.writeOrder !== undefined ? { writeOrder: undo.writeOrder } : {}),
  };
}

/**
 * 撤销剔除同字段仍有更晚在途外部写入（顶栏偏好、播放器同场连播等）的键，保留“后改优先”：
 * 若撤销请求排在外部写入之后执行，会把用户刚改的值再次覆盖回旧值。
 */
export function removePendingPreferenceUndoKeys(
  undo: SettingsUndo | null,
  pendingOrders: Partial<Record<keyof Settings, number | null>>,
): SettingsUndo | null {
  if (!undo) return null;
  const laterKeys: string[] = [];
  for (const [key, pendingOrder] of Object.entries(pendingOrders)) {
    if (pendingOrder === null || pendingOrder === undefined) continue;
    if (undo.writeOrder === undefined || pendingOrder > undo.writeOrder) {
      laterKeys.push(key);
    }
  }
  return laterKeys.length > 0 ? removeSettingsUndoKeys(undo, laterKeys) : undo;
}

/**
 * 撤销在途门闩：撤销写库尚未完成时，重入设置等导航等待它结束再执行，
 * 避免旧撤销回包与刚挂载/加载的设置页基线、草稿交错。
 */
export type SettingsUndoGate = {
  /** 开始一次在途撤销，返回幂等的释放函数。 */
  begin: () => () => void;
  isBusy: () => boolean;
  /** 空闲时立即执行；在途时排队，全部释放后按注册顺序执行一次。 */
  whenIdle: (run: () => void) => void;
};

export function createSettingsUndoGate(): SettingsUndoGate {
  let pending = 0;
  const waiters: Array<() => void> = [];
  const flush = () => {
    if (pending !== 0) return;
    const queued = waiters.splice(0, waiters.length);
    for (const run of queued) {
      try {
        run();
      } catch {
        // 单个等待导航的校验/回调异常不能阻断其他等待者。
      }
    }
  };
  return {
    begin: () => {
      pending += 1;
      let released = false;
      return () => {
        if (released) return;
        released = true;
        pending -= 1;
        if (pending === 0) flush();
      };
    },
    isBusy: () => pending > 0,
    whenIdle: (run) => {
      if (pending === 0) run();
      else waiters.push(run);
    },
  };
}

/**
 * 撤销在途时延迟进入设置等导航；门闩释放后再次确认窗口仍挂载且该导航仍是最新请求。
 * 失效的等待直接丢弃，避免旧撤销回包完成后把用户拉回设置页。
 */
export function runWhenSettingsUndoIdle(input: {
  gate: SettingsUndoGate;
  isMounted: () => boolean;
  isCurrent: () => boolean;
  run: () => void;
}): void {
  const attempt = () => {
    if (!input.isMounted() || !input.isCurrent()) return;
    input.run();
  };
  if (!input.gate.isBusy()) attempt();
  else input.gate.whenIdle(attempt);
}
