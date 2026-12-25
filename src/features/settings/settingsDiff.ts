/** 即时落库的系统偏好键：不进入设置页脏状态，也不产生可撤销快照。 */
export const IMMEDIATE_SETTING_KEYS = new Set<string>(["closeAction", "preventSleep"]);

/** 分平台代理的三个可编辑字段（Settings 的 camelCase 名）：参与脏检查、保存校验与并发版本保护。 */
export const PROXY_SETTING_KEYS = ["proxyEnabled", "proxyUrl", "proxyPlatforms"] as const;
export type ProxySettingKey = (typeof PROXY_SETTING_KEYS)[number];

function normalizeNestedValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(normalizeNestedValue);
  if (value && typeof value === "object") {
    const record = value as Record<string, unknown>;
    return Object.fromEntries(
      Object.keys(record)
        .sort()
        .map((key) => [key, normalizeNestedValue(record[key])]),
    );
  }
  return value;
}

/**
 * 设置字段的规范化比较值：
 * - proxyPlatforms 作为集合比较（去重、排序），顺序或重复不算用户修改；
 * - 其他数组按元素内容逐项比较，对象按键排序后比较。
 */
export function normalizeSettingValue(key: string, value: unknown): unknown {
  if (key === "proxyPlatforms" && Array.isArray(value)) {
    return [...new Set(value.filter((item): item is string => typeof item === "string"))].sort();
  }
  return normalizeNestedValue(value);
}

export function settingValuesEqual(key: string, left: unknown, right: unknown): boolean {
  const a = normalizeSettingValue(key, left);
  const b = normalizeSettingValue(key, right);
  if (a === b) return true;
  const aJson = JSON.stringify(a);
  const bJson = JSON.stringify(b);
  // undefined 与缺省字段无法经 JSON 往返，按不相等处理，避免把新增字段误判成无改动。
  if (aJson === undefined || bJson === undefined) return false;
  return aJson === bJson;
}

export function countDeferredSettingChanges(
  base: Record<string, unknown>,
  current: Record<string, unknown>,
): number {
  return Object.keys(deferredSettingsChanges(base, current)).length;
}

/**
 * 返回 after 中相对 before 真正发生变化的延迟设置字段（排除即时落库键，走统一规范化比较）。
 * 脏状态、保存请求内容与保存期间的新草稿判定都必须使用这一口径。
 */
export function deferredSettingsChanges<T extends object>(before: T, after: T): Partial<T> {
  const changed = settingsChanges(before, after);
  for (const key of IMMEDIATE_SETTING_KEYS) delete (changed as Record<string, unknown>)[key];
  return changed;
}

export function hasDeferredSettingChanges<T extends object>(before: T, after: T): boolean {
  return Object.keys(deferredSettingsChanges(before, after)).length > 0;
}

/**
 * 返回 after 中相对 before 实际变化的字段及其新值。
 * settings 保存（settingsChanges）与脏状态计数（countDeferredSettingChanges）共用同一套规范化比较。
 */
export function settingsChanges<T extends object>(before: T, after: T): Partial<T> {
  const base = before as Record<string, unknown>;
  const next = after as Record<string, unknown>;
  const changed: Record<string, unknown> = {};
  for (const key of Object.keys(next)) {
    if (!settingValuesEqual(key, base[key], next[key])) changed[key] = next[key];
  }
  return changed as Partial<T>;
}
