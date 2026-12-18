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
): SettingsUndo {
  const prev = previous as unknown as Record<string, unknown>;
  const changedRecord = changed as unknown as Record<string, unknown>;
  const changedKeys = Object.keys(changedRecord).filter(
    (key) =>
      !IMMEDIATE_SETTING_KEYS.has(key) &&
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
