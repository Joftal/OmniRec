import type { Settings } from "../../lib/bindings/Settings";

export type SettingsReadToken = { readonly sequence: number };
export type SettingsConfirmationTracker = ReturnType<typeof createSettingsConfirmationTracker>;
type PreferenceReadbackKey = "theme" | "language" | "closeAction" | "preventSleep" | "autoPlaySameGroup";

/** 失败回读只接受后端支持的偏好值。异常结果走调用方已有的缓存回退。 */
function validPreference(key: keyof Settings, value: unknown): boolean {
  switch (key) {
    case "theme": return value === "light" || value === "dark" || value === "system";
    case "language": return value === "zh-CN" || value === "en-US" || value === "system";
    case "closeAction": return value === "tray" || value === "quit";
    case "preventSleep":
    case "autoPlaySameGroup": return typeof value === "boolean";
    default: return false;
  }
}

/**
 * orders 记录已确认的写入队列顺序，供撤销和失败回退比较。
 * sequence 只用于比较读写的先后。读按发起时刻排序，写按确认时刻排序。
 * 只有落地的字段才更新各自的时间，取消和失败的读不会遮挡其他结果。
 */
export function createSettingsConfirmationTracker() {
  let writeOrder = 0;
  let sequence = 0;
  const values: Record<string, unknown> = {};
  const orders: Record<string, number> = {};
  const applied: Record<string, number> = {};
  // 只记录纯读取（非失败回读）落地序号；写完成虽也占用 sequence，但不能在顺序双写中冒充后序写期间的新读。
  const readApplied: Record<string, number> = {};
  // 单独记录已接受的整表快照顺序，仅用于快照合并防止乱序旧快照回退未改字段；不参与确认写序、撤销和纯读。
  const snapshotOrders: Record<string, number> = {};
  // 回读晚于新读返回时，保留新读的值和确认顺序，独立记录已经过期的写入。
  const recoveredThrough: Record<string, number> = {};
  const settledOrder = (key: string) => Math.max(orders[key] ?? -1, recoveredThrough[key] ?? -1);
  // 只用来判断旧写入能否回填。失败恢复可使旧写失效，但不等于一次成功提交。
  const isWriteSuperseded = (key: string, order: number) => settledOrder(key) > order;
  const beginRead = (): SettingsReadToken => ({ sequence: ++sequence });

  const rememberField = (key: string, value: unknown, order: number) => {
    if (order <= settledOrder(key)) return;
    values[key] = value;
    orders[key] = order;
    // 成功回包里未实际写入的字段只补缺，不能阻挡在途初始读取。
    if (order > 0) applied[key] = ++sequence;
  };

  function applyRead(settings: Settings, token: SettingsReadToken): Settings;
  function applyRead<K extends keyof Settings>(
    settings: Settings,
    token: SettingsReadToken,
    fields: readonly K[],
  ): Partial<Pick<Settings, K>>;
  function applyRead<K extends PreferenceReadbackKey>(
    settings: Settings,
    token: SettingsReadToken,
    fields: readonly K[],
    failedWriteOrder: number,
  ): Partial<Pick<Settings, K>>;
  function applyRead(
    settings: Settings,
    token: SettingsReadToken,
    fields?: readonly (keyof Settings)[],
    failedWriteOrder?: number,
  ): Partial<Settings> {
    if (failedWriteOrder !== undefined && !Array.isArray(fields)) {
      throw new TypeError("Preference readback requires an explicit field list");
    }
    if (
      failedWriteOrder !== undefined &&
      (!Number.isSafeInteger(failedWriteOrder) || failedWriteOrder < 0)
    ) {
      throw new TypeError("Preference readback requires a valid failed write order");
    }
    // -0 归一为 +0，其余合法非负安全整数保持原值。
    const failedOrder = failedWriteOrder === 0 ? 0 : failedWriteOrder;
    // 局部回读不访问也不返回范围外的键。先完整取值和校验，避免异常时只更新一半。
    const entries: [string, unknown][] = fields ? [] : Object.entries(settings);
    for (const key of fields ?? []) {
      if (!Object.hasOwn(settings, key)) {
        if (failedOrder !== undefined) throw new TypeError("Missing preference readback");
        continue;
      }
      const value = settings[key];
      if (failedOrder !== undefined && !validPreference(key, value)) {
        throw new TypeError("Invalid preference readback");
      }
      entries.push([key, value]);
    }
    const merged: Record<string, unknown> = {};
    for (const [key, value] of entries) {
      const order = orders[key] ?? -1;
      if (failedOrder !== undefined && isWriteSuperseded(key, failedOrder)) {
        merged[key] = values[key];
        continue;
      }
      if ((applied[key] ?? 0) > token.sequence) {
        if (failedOrder !== undefined) recoveredThrough[key] = failedOrder;
        merged[key] = values[key];
        continue;
      }
      values[key] = value;
      applied[key] = token.sequence;
      if (failedOrder === undefined) readApplied[key] = token.sequence;
      orders[key] = failedOrder ?? Math.max(order, 0);
      merged[key] = value;
    }
    return merged;
  }

  return {
    nextWriteOrder: () => ++writeOrder,
    rememberConfirmedFields: (settings: Settings, fields: readonly string[], order: number) => {
      const record = settings as Record<string, unknown>;
      for (const field of fields) {
        if (Object.prototype.hasOwnProperty.call(record, field)) {
          rememberField(field, record[field], order);
        }
      }
    },
    rememberMissingFields: (settings: Settings, order = 0) => {
      for (const [key, value] of Object.entries(settings)) {
        if (orders[key] === undefined) rememberField(key, value, order);
      }
    },
    rememberConfirmedField: (field: keyof Settings, value: unknown, order: number) => {
      rememberField(field, value, order);
    },
    beginRead,
    applyRead,
    /** 页面卸载、重新加载或请求取消后，旧回包不能先改共享缓存再丢弃。 */
    async readIfCurrent(load: () => Promise<Settings>, current: () => boolean) {
      if (!current()) return null;
      const token = beginRead();
      try {
        const settings = await load();
        return current() ? applyRead(settings, token) : null;
      } catch (error) {
        if (!current()) return null;
        throw error;
      }
    },
    getConfirmedField: (field: keyof Settings) => values[field],
    getConfirmedOrder: (field: keyof Settings) => orders[field] ?? -1,
    isWriteSuperseded,
    /**
     * 写接口返回整表。先登记实际提交的键，再为界面合并在途期间的新读和更新确认。
     * 历史缓存不遮挡后端新值，未提交的键也不凭本次回包提升写入顺序。
     * 后端回包里有效未改字段的新值同步回确认缓存并初始化写序 0，但不阻挡同期的纯读或更新写。
     * 已接受快照顺序仅用于防止乱序旧整表快照回退较新快照的未改字段，不参与确认写序。
     */
    mergeWriteSnapshot: (saved: Settings, order: number, start: SettingsReadToken): Settings => {
      const merged = { ...saved };
      for (const key of Object.keys(saved)) {
        if (
          isWriteSuperseded(key, order) ||
          (readApplied[key] ?? 0) > start.sequence ||
          (snapshotOrders[key] ?? -1) > order
        ) {
          (merged as Record<string, unknown>)[key] = values[key];
          continue;
        }
        values[key] = (saved as Record<string, unknown>)[key];
        if (orders[key] === undefined) orders[key] = 0;
        snapshotOrders[key] = order;
      }
      return merged;
    },
    snapshotConfirmed: (fields: readonly string[]) => {
      const snapshot: Record<string, unknown> = {};
      for (const field of fields) {
        if (Object.prototype.hasOwnProperty.call(values, field)) {
          snapshot[field] = values[field];
        }
      }
      return snapshot as Partial<Settings>;
    },
  };
}
