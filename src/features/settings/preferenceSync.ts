import type { Settings } from "../../lib/bindings/Settings";
import type { SettingsConfirmationTracker } from "./settingsConfirmation.ts";

export type PreferenceField = "theme" | "language";
export type ImmediateKey = "closeAction" | "preventSleep";
type ImmediatePatch = Partial<Pick<Settings, ImmediateKey>>;

/** 由 App 持有，写入返回时同步到当前设置页，避免重入后仍显示旧值。 */
export function createImmediatePreferenceWriter(options: {
  confirmation: SettingsConfirmationTracker;
  write: (patch: ImmediatePatch) => Promise<Settings>;
  readSettings: () => Promise<Settings>;
  /** 写入确认成功后的权威值同步（顶栏/表单/基线）。 */
  sync: (patch: ImmediatePatch) => void;
  /** 写入已被更新确认取代时，用确认快照的权威值纠正先前乐观预览，保护后续点击与草稿。 */
  reconcile: (patch: ImmediatePatch) => void;
  onError: (error: unknown) => void;
}) {
  const latest: Partial<Record<ImmediateKey, number>> = {};
  const { confirmation } = options;
  return async <K extends ImmediateKey>(key: K, value: Settings[K], before: Settings[K]) => {
    const order = confirmation.nextWriteOrder();
    latest[key] = order;
    let stored: unknown;
    try {
      const saved = await options.write({ [key]: value });
      // 即使后一次点击已经发生，前一次成功仍是失败回滚的依据。
      confirmation.rememberConfirmedFields(saved, [key], order);
      stored = saved[key];
    } catch (error) {
      if (latest[key] !== order) return;
      try {
        const token = confirmation.beginRead();
        const fresh = await options.readSettings();
        // 已被取代的回读既不能改写确认值，也不能推进顺序挡住并发的有效读取。
        if (latest[key] !== order) return;
        stored = confirmation.applyRead(fresh, token, [key], order)[key];
      } catch {
        // 只使用已确认的持久值或点击前基线，不能把乐观预览当成写入成功。
        stored = confirmation.getConfirmedField(key) ?? before;
      }
      if (latest[key] !== order) return;
      options.onError(error);
    }
    if (latest[key] !== order) return;
    if (confirmation.isWriteSuperseded(key, order)) {
      const authoritative = confirmation.getConfirmedField(key);
      if (authoritative !== undefined) {
        options.reconcile({ [key]: authoritative } as ImmediatePatch);
      }
      return;
    }
    options.sync({ [key]: stored });
  };
}

export type PreferenceIntents = {
  /** 记录一次用户明确的偏好操作（顶栏切换），返回该字段最新的意图版本。 */
  mark: (field: PreferenceField) => number;
  version: (field: PreferenceField) => number;
  snapshot: () => Record<PreferenceField, number>;
  changedSince: (field: PreferenceField, snapshot: Record<PreferenceField, number>) => boolean;
};

/** 记录用户对顶栏主题/语言的显式操作版本，用于识别异步回包是否已经过期。 */
export function createPreferenceIntents(): PreferenceIntents {
  const versions: Record<PreferenceField, number> = { theme: 0, language: 0 };
  return {
    mark: (field) => {
      versions[field] += 1;
      return versions[field];
    },
    version: (field) => versions[field],
    snapshot: () => ({ ...versions }),
    changedSince: (field, snapshot) => snapshot[field] !== versions[field],
  };
}

export type ThemeModeValue = "light" | "dark" | "system";
export type ResolvedThemeValue = "light" | "dark";
export type ThemeOrigin = { x: string; y: string };

export type ThemeCoordinatorOptions = {
  initialTheme?: ThemeModeValue;
  intents: PreferenceIntents;
  /** 读取当前 <html data-theme> 实际生效的明暗，用于回包后校正 DOM。 */
  getAppliedDomTheme?: () => ResolvedThemeValue | null;
  /** 同步 React 状态（逻辑主题 + 实际明暗）。 */
  setThemeState: (theme: ThemeModeValue, appearance: ResolvedThemeValue) => void;
  /** 只解析不写 DOM（用于 system 主题的预期明暗）。 */
  resolveTheme: (mode: ThemeModeValue) => ResolvedThemeValue;
  /** 写 DOM 并返回实际生效的明暗；origin 存在时可按顶栏动画方式应用。 */
  applyThemeToDom: (mode: ThemeModeValue, origin?: ThemeOrigin) => ResolvedThemeValue;
  scheduleTimer: (run: () => void, delayMs: number) => unknown;
  cancelTimer: (handle: unknown) => void;
  delayMs?: number;
};

export type ThemeCoordinator = {
  getState: () => { theme: ThemeModeValue; appearance: ResolvedThemeValue };
  getThemeIntent: () => number;
  /** 顶栏切换：立即更新 UI 状态，记录用户意图，并安排 320ms 后应用 DOM。 */
  changeTheme: (next: "light" | "dark", origin?: ThemeOrigin) => number;
  /** 立即应用主题并取消待执行的延迟应用（撤销、保存回包、启动读取等）。 */
  commitTheme: (mode: ThemeModeValue) => void;
  /** 顶栏偏好回包成功后的校正：仅当没有更新的主题操作时确保 UI/DOM 与已保存值一致。 */
  reconcileSavedTheme: (mode: ThemeModeValue, intentAtRequest: number) => void;
  /** 跟随系统时，系统明暗变化后更新实际明暗。 */
  syncSystemTheme: () => void;
  dispose: () => void;
};

const THEME_APPLY_DELAY_MS = 320;

/**
 * 顶栏主题偏好协调器：
 * - 逻辑主题允许 system，实际明暗始终是解析后的 light/dark；
 * - 320ms 延迟应用只认最新一次操作，后续切换、撤销或回包校正会取消/取代旧定时器；
 * - 顶栏切换后的持久化回包若期间无更新操作，会校正 UI 与 DOM，确保与最后写入一致。
 */
export function createThemeCoordinator(options: ThemeCoordinatorOptions): ThemeCoordinator {
  let state: { theme: ThemeModeValue; appearance: ResolvedThemeValue } = {
    theme: options.initialTheme ?? "light",
    appearance: options.resolveTheme(options.initialTheme ?? "light"),
  };
  let timer: unknown = null;
  let timerTarget: ThemeModeValue | null = null;
  let applyVersion = 0;

  const commitState = (theme: ThemeModeValue, appearance: ResolvedThemeValue) => {
    state = { theme, appearance };
    options.setThemeState(theme, appearance);
  };

  const clearTimer = () => {
    if (timer !== null) {
      options.cancelTimer(timer);
      timer = null;
    }
    timerTarget = null;
  };

  const applyImmediately = (mode: ThemeModeValue) => {
    const resolved = options.applyThemeToDom(mode);
    commitState(mode, resolved);
  };

  const commitTheme = (mode: ThemeModeValue) => {
    applyVersion += 1;
    clearTimer();
    applyImmediately(mode);
  };

  return {
    getState: () => ({ ...state }),
    getThemeIntent: () => options.intents.version("theme"),
    changeTheme: (next, origin) => {
      const intent = options.intents.mark("theme");
      const version = ++applyVersion;
      clearTimer();
      commitState(next, next);
      timerTarget = next;
      timer = options.scheduleTimer(() => {
        timer = null;
        timerTarget = null;
        if (version !== applyVersion) return;
        const resolved = options.applyThemeToDom(next, origin);
        if (state.theme === next && state.appearance !== resolved) {
          commitState(next, resolved);
        }
      }, options.delayMs ?? THEME_APPLY_DELAY_MS);
      return intent;
    },
    commitTheme,
    reconcileSavedTheme: (mode, intentAtRequest) => {
      if (options.intents.version("theme") !== intentAtRequest) return;
      const resolved = options.resolveTheme(mode);
      if (state.theme !== mode || (timer !== null && timerTarget !== mode)) {
        commitTheme(mode);
        return;
      }
      if (state.appearance !== resolved) {
        if (timer === null) {
          const applied = options.applyThemeToDom(mode);
          commitState(mode, applied);
        } else {
          commitState(state.theme, resolved);
        }
        return;
      }
      if (timer === null) {
        const applied = options.getAppliedDomTheme ? options.getAppliedDomTheme() : null;
        if (applied === null || applied !== resolved) {
          const nextResolved = options.applyThemeToDom(mode);
          if (nextResolved !== state.appearance) commitState(mode, nextResolved);
        }
      }
    },
    syncSystemTheme: () => {
      if (state.theme !== "system") return;
      const resolved = options.applyThemeToDom("system");
      if (state.appearance !== resolved) commitState("system", resolved);
    },
    dispose: () => {
      applyVersion += 1;
      clearTimer();
    },
  };
}

export type LanguagePreference = "system" | "zh-CN" | "en-US";
export type ResolvedLanguage = "zh-CN" | "en-US";

export type UndoPreferenceResult = {
  themeApplied: boolean;
  languageApplied: boolean;
  /** 撤销完成提示使用的实际界面语言。 */
  toastLanguage: ResolvedLanguage;
};

/**
 * 应用撤销回包里的主题/语言偏好：
 * - 若用户在撤销在途期间通过顶栏改了同字段，保留用户的新操作，不把界面/DOM 拉回旧撤销值；
 * - 未被覆盖的字段按原子回包立即写回（主题会取消待执行的 320ms 定时器，system 按系统明暗解析）。
 */
export function applyUndoSettingsResult(input: {
  intents: PreferenceIntents;
  intentsAtStart: Record<PreferenceField, number>;
  resultTheme: unknown;
  resultLanguage: unknown;
  theme: ThemeCoordinator;
  resolveLanguagePreference: (raw: unknown) => {
    preference: LanguagePreference;
    resolved: ResolvedLanguage;
  };
  applyLanguagePreference: (preference: LanguagePreference) => void;
  currentLanguage: () => ResolvedLanguage;
}): UndoPreferenceResult {
  const mode: ThemeModeValue =
    input.resultTheme === "dark" || input.resultTheme === "system" || input.resultTheme === "light"
      ? input.resultTheme
      : "light";
  const themeApplied = !input.intents.changedSince("theme", input.intentsAtStart);
  if (themeApplied) input.theme.commitTheme(mode);

  const language = input.resolveLanguagePreference(input.resultLanguage);
  const languageApplied = !input.intents.changedSince("language", input.intentsAtStart);
  if (languageApplied) input.applyLanguagePreference(language.preference);

  return {
    themeApplied,
    languageApplied,
    toastLanguage: languageApplied ? language.resolved : input.currentLanguage(),
  };
}

export type PreferenceWritePatch = Partial<Pick<Settings, "theme" | "language">>;

export type PreferencePersistenceOptions = {
  writePreferences: (patch: PreferenceWritePatch) => Promise<Settings>;
  readSettings: () => Promise<Settings>;
  getIntentVersion: (field: PreferenceField) => number;
  /** 已落库确认快照（与设置保存/撤销共享，按字段提交顺序保护）。 */
  confirmation: SettingsConfirmationTracker;
  /** 可选兜底快照（同样只应包含已确认值）。 */
  getKnownSettings?: () => Settings | null;
  acceptSettings: (settings: Settings) => void;
  onExternalConfirmed?: (
    patch: PreferenceWritePatch,
    order: number,
    info?: { supersededFields?: readonly string[] },
  ) => void;
  /** 用已落库的权威值同步设置页表单/基线与在途保存；fallback 表示权威值来自最后确认快照。不直接驱动顶栏 UI。 */
  onSettingsAuthoritative: (patch: Partial<Settings>, info: { fallback: boolean }) => void;
  onError: (error: unknown) => void;
  onThemeSuccess: (
    savedTheme: unknown,
    info: { intentAtRequest: number; intentUnchanged: boolean },
  ) => void;
  onLanguageSuccess: (
    savedLanguage: unknown,
    info: { intentAtRequest: number; intentUnchanged: boolean },
  ) => void;
  /** 统一权威主题 UI 回填：失败回读与仍有效的过期成功各触发一次；由调用方按 intentUnchanged 保护新意图。 */
  onThemeReconcile: (
    storedTheme: unknown,
    info: { fallback: boolean; intentUnchanged: boolean },
  ) => void;
  /** 统一权威语言 UI 回填：失败回读与仍有效的过期成功各触发一次；由调用方按 intentUnchanged 保护新意图。 */
  onLanguageReconcile: (
    storedLanguage: unknown,
    info: { fallback: boolean; intentUnchanged: boolean },
  ) => void;
};

export type PreferencePersistence = {
  persist: (patch: PreferenceWritePatch, requestId?: number) => void;
  /** 该字段是否仍有在途偏好写入（用于设置保存回包不覆盖更新的顶栏预览）。 */
  isFieldPending: (field: PreferenceField) => boolean;
  /** 该字段在途偏好写入的最大写入顺序；无在途时为 null。 */
  getLatestPendingOrder: (field: PreferenceField) => number | null;
};

/**
 * 把后端确认的设置偏好应用到顶栏 UI：
 * - 对应字段仍有在途顶栏写入时跳过，避免旧保存回包覆盖更新的用户预览；
 * - 无在途写入时应用确认值，并返回当前界面实际语言用于保存提示。
 */
export function applyConfirmedSettingsPreferences(input: {
  settings: Settings;
  themePending: boolean;
  languagePending: boolean;
  theme: ThemeCoordinator;
  resolveLanguagePreference: (raw: unknown) => {
    preference: LanguagePreference;
    resolved: ResolvedLanguage;
  };
  applyLanguagePreference: (preference: LanguagePreference) => void;
  currentLanguage: () => ResolvedLanguage;
}): ResolvedLanguage {
  const language = input.resolveLanguagePreference(input.settings.language);
  if (!input.languagePending) input.applyLanguagePreference(language.preference);
  const mode: ThemeModeValue =
    input.settings.theme === "dark" ||
    input.settings.theme === "system" ||
    input.settings.theme === "light"
      ? input.settings.theme
      : "light";
  if (!input.themePending && mode !== input.theme.getState().theme) {
    input.theme.commitTheme(mode);
  }
  return input.languagePending ? input.currentLanguage() : language.resolved;
}

/**
 * 顶栏/外部偏好持久化协调器：
 * - 按字段维护最新请求序号与意图版本，不同键的更新互不吞掉失败或成功；
 * - 同字段连续点击只保留最后一次选择获胜，旧成功/旧失败回包都按字段序号忽略；
 * - 写入失败后回读权威设置，只有字段仍是最新请求时才把权威值同步回设置表单/基线/在途保存；
 * - 失败回读与仍有效的过期成功通过统一的顶栏 UI 回填回调各触发一次，过期成功不按错误提示；
 * - 回读失败时退回最后确认的持久值快照，仍按字段与最新意图保护新选择；
 * - 后续用户草稿与更新的同字段意图不会被权威回填覆盖。
 */
export function createPreferencePersistence(
  options: PreferencePersistenceOptions,
): PreferencePersistence {
  const fields: PreferenceField[] = ["theme", "language"];
  const latestByField: Record<PreferenceField, number> = { theme: 0, language: 0 };
  const pendingOrdersByField: Record<PreferenceField, number[]> = { theme: [], language: [] };
  let internalRequestSeq = 0;

  const readKnownField = (field: PreferenceField): unknown => {
    const confirmed = options.confirmation.getConfirmedField(field);
    if (confirmed !== undefined) return confirmed;
    const snapshot = options.getKnownSettings?.();
    return snapshot ? snapshot[field] : undefined;
  };

  const persist = (patch: PreferenceWritePatch, requestId?: number) => {
    const touched = fields.filter((field) => patch[field] !== undefined);
    if (touched.length === 0) return;
    // 调用方传入全局唯一递增请求号时直接使用，否则使用模块内部序号（测试/独立调用）。
    const id = requestId ?? ++internalRequestSeq;
    const writeOrder = options.confirmation.nextWriteOrder();
    const snapshotStart = options.confirmation.beginRead();
    const requestKnown = options.getKnownSettings?.();
    const intents: Partial<Record<PreferenceField, number>> = {};
    const requestFallback: Partial<Record<PreferenceField, unknown>> = {};
    for (const field of touched) {
      latestByField[field] = id;
      pendingOrdersByField[field].push(writeOrder);
      intents[field] = options.getIntentVersion(field);
      requestFallback[field] =
        readKnownField(field) ?? (requestKnown ? requestKnown[field] : undefined);
    }
    const writePatch: PreferenceWritePatch = {};
    for (const field of touched) {
      (writePatch as Record<string, unknown>)[field] = patch[field];
    }
    let writeTask: Promise<Settings>;
    try {
      writeTask = options.writePreferences(writePatch);
    } catch (error) {
      writeTask = Promise.reject(error);
    }
    const settlePending = () => {
      for (const field of touched) {
        const index = pendingOrdersByField[field].indexOf(writeOrder);
        if (index !== -1) pendingOrdersByField[field].splice(index, 1);
      }
    };
    void writeTask.then(
      (saved) => {
        settlePending();
        // 只把本次实际写入的字段标成新确认顺序；未改字段不能借完整快照压过更早失败的回读。
        options.confirmation.rememberConfirmedFields(saved, touched, writeOrder);
        // 写入事实仍按原顺序交给撤销日志，过期字段不能再同步到表单、通知或顶栏。
        const stale = touched.filter(
          (field) => options.confirmation.getConfirmedOrder(field) !== writeOrder,
        );
        const confirmed: PreferenceWritePatch = {};
        for (const field of touched) {
          if (saved[field] !== undefined) {
            (confirmed as Record<string, unknown>)[field] = saved[field];
          }
        }
        const supersededFields = touched.filter(
          (field) =>
            (latestByField[field] !== id || stale.includes(field)) &&
            Object.prototype.hasOwnProperty.call(confirmed, field),
        );
        if (Object.keys(confirmed).length > 0) {
          options.onExternalConfirmed?.(confirmed, writeOrder, { supersededFields });
        }
        // 过期成功只保留真实写入事实；当前最新请求仍被外部/更新确认取代时，
        // 每字段用确认快照里的权威值各纠正一次顶栏 UI 与设置页预览，后续点击与用户草稿仍优先。
        const staleAuthoritative: Partial<Settings> = {};
        for (const field of stale) {
          if (latestByField[field] !== id) continue;
          if (options.getIntentVersion(field) !== (intents[field] ?? 0)) continue;
          const value = options.confirmation.getConfirmedField(field);
          if (value === undefined) continue;
          (staleAuthoritative as Record<string, unknown>)[field] = value;
          const reconcileInfo = { fallback: true, intentUnchanged: true };
          if (field === "theme") {
            options.onThemeReconcile(value, reconcileInfo);
          } else {
            options.onLanguageReconcile(value, reconcileInfo);
          }
        }
        if (Object.keys(staleAuthoritative).length > 0) {
          options.onSettingsAuthoritative(staleAuthoritative, { fallback: true });
        }
        if (stale.length === touched.length) return;
        const snapshot = options.confirmation.mergeWriteSnapshot(saved, writeOrder, snapshotStart);
        options.acceptSettings(snapshot);
        for (const field of touched) {
          // 同字段已有更新操作，或更晚的保存已确认该字段：旧成功回包不再校正该字段 UI。
          if (latestByField[field] !== id) continue;
          if (options.confirmation.getConfirmedOrder(field) !== writeOrder) continue;
          const intentAtRequest = intents[field] ?? 0;
          const intentUnchanged = options.getIntentVersion(field) === intentAtRequest;
          if (field === "theme") {
            options.onThemeSuccess(saved.theme, { intentAtRequest, intentUnchanged });
          } else {
            options.onLanguageSuccess(saved.language, { intentAtRequest, intentUnchanged });
          }
        }
      },
      async (error) => {
        settlePending();
        // 同字段已有更新请求：旧失败完全让位给最后一次选择，不回滚、不提示、不覆盖表单。
        if (!touched.some((field) => latestByField[field] === id)) return;
        let fresh: Settings | null;
        const readToken = options.confirmation.beginRead();
        try {
          fresh = await options.readSettings();
        } catch {
          fresh = null;
        }
        // applyRead 会更新共享确认值，必须先排除回读期间被取代的请求。
        const active = touched.filter((field) => latestByField[field] === id);
        if (active.length === 0) return;
        // 即使请求只有一个键，也不能用失败回读初始化或回滚无关设置。
        const scope = active.filter(
          (field) => !options.confirmation.isWriteSuperseded(field, writeOrder),
        );
        let stored: PreferenceWritePatch | null = null;
        if (fresh && scope.length > 0) {
          try {
            stored = options.confirmation.applyRead(fresh, readToken, scope, writeOrder);
          } catch {
            // 回包缺字段或值无效时与读取失败一样，使用最新确认快照。
          }
        }
        const fallback = stored === null;
        options.onError(error);
        const authoritative: Partial<Settings> = {};
        for (const field of scope) {
          const value = stored === null
            ? readKnownField(field) ?? requestFallback[field]
            : stored[field];
          if (value === undefined) continue;
          const intentUnchanged =
            options.getIntentVersion(field) === (intents[field] ?? 0);
          if (field === "theme") {
            options.onThemeReconcile(value, { fallback, intentUnchanged });
          } else {
            options.onLanguageReconcile(value, { fallback, intentUnchanged });
          }
          // 意图已变化说明用户已有更新选择：只更新内部权威快照，不回写覆盖新选择。
          if (!intentUnchanged) continue;
          (authoritative as Record<string, unknown>)[field] = value;
        }
        if (Object.keys(authoritative).length > 0) {
          options.onSettingsAuthoritative(authoritative, { fallback });
        }
      },
    );
  };

  return {
    persist,
    isFieldPending: (field) => pendingOrdersByField[field].length > 0,
    getLatestPendingOrder: (field) => {
      const orders = pendingOrdersByField[field];
      return orders.length > 0 ? Math.max(...orders) : null;
    },
  };
}
