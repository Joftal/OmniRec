// 顶栏偏好与撤销交错行为回归：直接驱动生产使用的 preferenceSync 协调器，
// 覆盖 320ms 延迟主题应用、逻辑 system 与实际明暗、连续操作、撤销在途顶栏覆盖、
// 回包校正和 IPC 串行写入顺序。纯本地合成，无真实 DOM/应用依赖。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

import {
  applyConfirmedSettingsPreferences,
  applyUndoSettingsResult,
  createImmediatePreferenceWriter,
  createPreferenceIntents,
  createPreferencePersistence,
  createThemeCoordinator,
} from "../src/features/settings/preferenceSync.ts";
import {
  buildSettingsUndo,
  buildUndoSettingsUpdate,
  removePendingPreferenceUndoKeys,
  removeSettingsUndoKeys,
} from "../src/features/settings/settingsUndo.ts";
import { settingsChanges } from "../src/features/settings/settingsDiff.ts";
import {
  hasPendingSettingsDraft,
  parseSettingsBaseline,
} from "../src/features/settings/settingsDraft.ts";
import {
  createSettingsEditJournal,
  createSettingsSaveFlow,
} from "../src/features/settings/settingsSaveFlow.ts";
import { createSettingsConfirmationTracker } from "../src/features/settings/settingsConfirmation.ts";
import { createAutoPlayPreferenceController } from "../src/features/settings/autoPlayPreference.ts";

const tick = () => new Promise((resolve) => setImmediate(resolve));

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeThemeHarness({ systemDark = false, initialTheme = 'light' } = {}) {
  let prefersDark = systemDark;
  let nextTimerId = 1;
  const timers = new Map();
  const states = [];
  const applyCalls = [];
  const dom = { theme: "light", lastOrigin: undefined };
  const intents = createPreferenceIntents();
  let canceled = 0;
  const resolveTheme = (mode) =>
    mode === "system" ? (prefersDark ? "dark" : "light") : mode;
  const coordinator = createThemeCoordinator({
    initialTheme,
    intents,
    setThemeState: (theme, appearance) => states.push({ theme, appearance }),
    resolveTheme,
    applyThemeToDom: (mode, origin) => {
      const resolved = resolveTheme(mode);
      dom.theme = resolved;
      dom.lastOrigin = origin;
      applyCalls.push({ mode, origin, resolved });
      return resolved;
    },
    getAppliedDomTheme: () => dom.theme,
    scheduleTimer: (run, delayMs) => {
      const id = nextTimerId;
      nextTimerId += 1;
      timers.set(id, { run, delayMs });
      return id;
    },
    cancelTimer: (id) => {
      if (timers.delete(id)) canceled += 1;
    },
  });
  return {
    coordinator,
    intents,
    states,
    applyCalls,
    dom,
    timers,
    getState: () => coordinator.getState(),
    getCanceledCount: () => canceled,
    runTimers() {
      for (const [id, timer] of [...timers]) {
        timers.delete(id);
        timer.run();
      }
    },
    setSystemDark(value) {
      prefersDark = value;
    },
  };
}

test("建窗主题在首帧与 React 保持一致，兼容根元素稍后创建和系统明暗切换", () => {
  const script = readFileSync(new URL("../src-tauri/src/startup-theme.js", import.meta.url), "utf8");
  for (const mode of ["dark", "light", "system"]) {
    for (const dark of [true, false]) {
      const expected = mode === "system" ? (dark ? "dark" : "light") : mode;
      for (const immediate of [false, true]) {
        const root = { dataset: {} };
        const document = { documentElement: immediate ? root : null };
        let observed, disconnected = false;
        runInNewContext(script.replace("__MODE__", mode), {
          document, matchMedia: () => ({ matches: dark }),
          MutationObserver: class {
            constructor(cb) { observed = cb; }
            observe(target) { assert.equal(target, document); }
            disconnect() { disconnected = true; }
          },
        });
        if (!immediate) {
          observed();
          assert.equal(disconnected, false);
          document.documentElement = root;
          observed();
          assert.equal(disconnected, true);
        }
        assert.deepEqual(root.dataset, { startupTheme: mode, theme: expected });
      }
      const h = makeThemeHarness({ systemDark: dark, initialTheme: mode });
      assert.deepEqual(h.getState(), { theme: mode, appearance: expected });
      h.setSystemDark(!dark);
      h.coordinator.syncSystemTheme();
      assert.equal(h.getState().appearance, mode === "system" ? (dark ? "light" : "dark") : mode);
    }
  }
});

test("顶栏主题 320ms 延迟应用、连续切换、system 解析与实际明暗保持一致", () => {
  const h = makeThemeHarness({ systemDark: true });
  assert.deepEqual(h.getState(), { theme: "light", appearance: "light" });

  // 顶栏切换立即更新逻辑主题/图标外观，DOM 延迟 320ms 后应用。
  const intent = h.coordinator.changeTheme("dark", { x: "10px", y: "20px" });
  assert.equal(intent, 1);
  assert.equal(h.intents.version("theme"), 1);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  assert.equal(h.dom.theme, "light");
  assert.equal(h.timers.size, 1);
  const [timer] = [...h.timers.values()];
  assert.equal(timer.delayMs, 320);
  h.runTimers();
  assert.equal(h.dom.theme, "dark");
  assert.deepEqual(h.dom.lastOrigin, { x: "10px", y: "20px" });
  assert.equal(h.timers.size, 0);

  // 连续操作只保留最后一次延迟应用，前一个定时器被取消。
  h.coordinator.changeTheme("light", { x: "1px", y: "1px" });
  h.coordinator.changeTheme("dark", { x: "2px", y: "2px" });
  assert.equal(h.timers.size, 1);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  const before = h.applyCalls.length;
  h.runTimers();
  assert.equal(h.dom.theme, "dark");
  assert.equal(h.applyCalls.length, before + 1);
  assert.deepEqual(h.applyCalls.at(-1).origin, { x: "2px", y: "2px" });
  assert.equal(h.dom.lastOrigin.x, "2px");
  assert.equal(h.intents.version("theme"), 3);

  // 撤销/保存恢复 system：取消旧延迟定时器，按系统实际明暗解析；系统变化继续跟随。
  h.coordinator.changeTheme("light", { x: "3px", y: "3px" });
  assert.equal(h.timers.size, 1);
  h.coordinator.commitTheme("system");
  assert.equal(h.timers.size, 0);
  assert.equal(h.dom.theme, "dark");
  assert.deepEqual(h.getState(), { theme: "system", appearance: "dark" });
  // 被取消的 light 定时器不能覆盖 system 的解析结果。
  h.runTimers();
  assert.equal(h.dom.theme, "dark");
  h.setSystemDark(false);
  h.coordinator.syncSystemTheme();
  assert.equal(h.dom.theme, "light");
  assert.deepEqual(h.getState(), { theme: "system", appearance: "light" });

  // 卸载清理取消尚未触发的 320ms 回调。
  h.coordinator.changeTheme("dark", { x: "0px", y: "0px" });
  assert.equal(h.timers.size, 1);
  h.coordinator.dispose();
  assert.equal(h.timers.size, 0);
  h.runTimers();
  assert.equal(h.dom.theme, "light");
});

test("撤销在途时点顶栏主题/语言：保留用户新操作，DOM 定时与最后写入一致", async () => {
  const h = makeThemeHarness({ systemDark: false });
  const intentsAtStart = h.intents.snapshot();
  const appliedLanguages = [];
  let currentLanguage = "zh-CN";

  // 撤销 settingsUpdate 在途：用户点顶栏主题（light -> dark）并切换语言为英文。
  const themeIntentDuringUndo = h.coordinator.changeTheme("dark", { x: "5px", y: "6px" });
  const languageIntentDuringUndo = h.intents.mark("language");
  currentLanguage = "en-US";

  const result = applyUndoSettingsResult({
    intents: h.intents,
    intentsAtStart,
    resultTheme: "system",
    resultLanguage: "zh-CN",
    theme: h.coordinator,
    resolveLanguagePreference: (raw) =>
      raw === "system"
        ? { preference: "system", resolved: "en-US" }
        : raw === "en-US"
          ? { preference: "en-US", resolved: "en-US" }
          : { preference: "zh-CN", resolved: "zh-CN" },
    applyLanguagePreference: (preference) => appliedLanguages.push(preference),
    currentLanguage: () => currentLanguage,
  });

  // 旧撤销回包不得覆盖顶栏更新的操作：不改状态、不清掉待执行的 320ms 主题定时器、不改语言。
  assert.equal(result.themeApplied, false);
  assert.equal(result.languageApplied, false);
  assert.equal(result.toastLanguage, "en-US");
  assert.deepEqual(appliedLanguages, []);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  assert.equal(h.timers.size, 1, "undo must not cancel the newer topbar theme timer");
  assert.equal(h.dom.theme, "light");

  // 顶栏偏好写入排在撤销写库之后并成功：最终写入/UI/DOM 都以顶栏 dark 为准。
  h.runTimers();
  assert.equal(h.dom.theme, "dark");
  h.coordinator.reconcileSavedTheme("dark", themeIntentDuringUndo);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  assert.equal(h.dom.theme, "dark");
  assert.equal(h.intents.version("theme"), themeIntentDuringUndo);
  assert.equal(h.intents.version("language"), languageIntentDuringUndo);

  // 连续多次点顶栏：只认最后一次定时器和最终写入。
  h.coordinator.changeTheme("light", { x: "7px", y: "8px" });
  const lastIntent = h.coordinator.changeTheme("dark", { x: "9px", y: "10px" });
  assert.equal(h.timers.size, 1);
  // 旧回包对应旧意图时忽略，不覆盖较新的主题状态。
  const beforeApply = h.applyCalls.length;
  h.coordinator.reconcileSavedTheme("light", lastIntent - 1);
  assert.equal(h.applyCalls.length, beforeApply);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  h.runTimers();
  assert.equal(h.dom.theme, "dark");
  // 最后一次回包校正保持 UI/DOM/最后写入一致。
  h.coordinator.reconcileSavedTheme("dark", lastIntent);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  assert.equal(h.dom.theme, "dark");
});

test("撤销未被顶栏覆盖时按回包应用主题/语言并取消过期定时器；回包校正可修复 DOM 偏差", () => {
  const h = makeThemeHarness({ systemDark: true });
  const intentsAtStart = h.intents.snapshot();
  // 先有一次顶栏切换留下 320ms 定时器，随后撤销立即恢复 system：必须取消旧定时器并解析 system。
  h.coordinator.changeTheme("light", { x: "0px", y: "0px" });
  assert.equal(h.timers.size, 1);
  const appliedLanguages = [];
  const result = applyUndoSettingsResult({
    intents: h.intents,
    intentsAtStart: h.intents.snapshot(),
    resultTheme: "system",
    resultLanguage: "system",
    theme: h.coordinator,
    resolveLanguagePreference: (raw) =>
      raw === "system"
        ? { preference: "system", resolved: "en-US" }
        : { preference: "zh-CN", resolved: "zh-CN" },
    applyLanguagePreference: (preference) => appliedLanguages.push(preference),
    currentLanguage: () => "zh-CN",
  });
  assert.equal(result.themeApplied, true);
  assert.equal(result.languageApplied, true);
  assert.equal(result.toastLanguage, "en-US");
  assert.deepEqual(appliedLanguages, ["system"]);
  assert.equal(h.timers.size, 0, "undo commit must cancel stale 320ms timer");
  assert.equal(h.dom.theme, "dark", "system resolves to current OS dark");
  assert.deepEqual(h.getState(), { theme: "system", appearance: "dark" });
  // 旧定时器已取消，不会把 DOM 改回 light。
  h.runTimers();
  assert.equal(h.dom.theme, "dark");

  // 回包校正：期间无新主题操作时，若 DOM 因旧操作偏差则按已保存主题修复。
  h.dom.theme = "light";
  const savedIntent = h.intents.version("theme");
  h.coordinator.reconcileSavedTheme("system", savedIntent);
  assert.equal(h.dom.theme, "dark");
  assert.deepEqual(h.getState(), { theme: "system", appearance: "dark" });

  // 若逻辑主题已被其他路径改成旧值而回包最新：校正回已保存主题并取消旧定时器。
  h.coordinator.commitTheme("light");
  assert.equal(h.dom.theme, "light");
  h.coordinator.changeTheme("light", { x: "1px", y: "2px" });
  const currentIntent = h.intents.version("theme");
  h.coordinator.reconcileSavedTheme("system", currentIntent);
  assert.equal(h.timers.size, 0);
  assert.equal(h.dom.theme, "dark");
  assert.deepEqual(h.getState(), { theme: "system", appearance: "dark" });
});

test("IPC 串行队列下撤销写库与顶栏偏好覆盖：最后写入、界面与 DOM 一致", async () => {
  // 模拟 backend + enqueueSettings 串行队列。
  let stored = { theme: "light", language: "zh-CN", proxyUrl: "" };
  let tail = Promise.resolve();
  const enqueue = (write) => {
    const result = tail.then(write);
    tail = result.then(
      () => undefined,
      () => undefined,
    );
    return result;
  };
  const settingsUpdate = (patch) =>
    enqueue(async () => {
      await Promise.resolve();
      stored = { ...stored, ...patch };
      return { settings: { ...stored } };
    });
  const settingsPreferences = (patch) =>
    enqueue(async () => {
      await Promise.resolve();
      stored = { ...stored, ...patch };
      return { ...stored };
    });

  const previous = { theme: "light", language: "zh-CN", proxyUrl: "" };
  const edited = { ...previous, theme: "dark", language: "en-US", proxyUrl: "http://127.0.0.1:8080" };
  const undo = buildSettingsUndo(
    previous,
    settingsChanges(previous, edited),
    4,
  );
  const request = buildUndoSettingsUpdate(undo);
  assert.ok(request);

  const h = makeThemeHarness({ systemDark: false });
  h.coordinator.commitTheme("dark");
  const intentsAtStart = h.intents.snapshot();

  // 撤销写库先入队并挂起；期间用户点顶栏切主题和语言，偏好写入排在撤销之后。
  const undoTask = settingsUpdate(request.patch).then(({ settings }) => {
    applyUndoSettingsResult({
      intents: h.intents,
      intentsAtStart,
      resultTheme: settings.theme,
      resultLanguage: settings.language,
      theme: h.coordinator,
      resolveLanguagePreference: (raw) =>
        raw === "en-US"
          ? { preference: "en-US", resolved: "en-US" }
          : raw === "system"
            ? { preference: "system", resolved: "en-US" }
            : { preference: "zh-CN", resolved: "zh-CN" },
      applyLanguagePreference: () => {},
      currentLanguage: () => "en-US",
    });
  });
  // 顶栏操作：因为撤销已开始，当前主题状态 dark，切换到 light。
  const intentAtTopbar = h.coordinator.changeTheme("light", { x: "3px", y: "4px" });
  const languageIntent = h.intents.mark("language");
  let languagePreferenceApplied = null;
  const persistTask = settingsPreferences({ theme: "light", language: "en-US" }).then((saved) => {
    languagePreferenceApplied = saved.language;
    h.coordinator.reconcileSavedTheme(saved.theme, intentAtTopbar);
  });
  await Promise.all([undoTask, persistTask]);

  // 撤销写库先成功写入旧值（主题/语言旧值加代理恢复到保存前），但顶栏偏好写入排在后面并成为最后写入。
  assert.deepEqual(stored, {
    theme: "light",
    language: "en-US",
    proxyUrl: "",
  });
  assert.equal(languagePreferenceApplied, "en-US");
  // 撤销回包已因新意图被跳过；顶栏 light 的 320ms 定时器仍按计划应用，UI/DOM 与持久值一致。
  assert.deepEqual(h.getState(), { theme: "light", appearance: "light" });
  assert.equal(h.timers.size, 1);
  h.runTimers();
  assert.equal(h.dom.theme, "light");
  assert.equal(h.intents.version("theme"), intentAtTopbar);
  assert.equal(h.intents.version("language"), languageIntent);
});

function makePersistenceHarness(initial, overrides = {}) {
  const intents = overrides.intents ?? createPreferenceIntents();
  const confirmation = overrides.confirmation ?? createSettingsConfirmationTracker();
  if (initial) confirmation.applyRead(initial, confirmation.beginRead());
  const state = {
    known: initial ? { ...initial } : null,
    confirmation,
    accepted: [],
    confirmed: [],
    confirmedOrders: [],
    confirmedInfos: [],
    authoritative: [],
    errors: [],
    themeSuccess: [],
    themeFailure: [],
    languageSuccess: [],
    languageFailure: [],
    reads: 0,
    writeImpl: overrides.writePreferences ?? (() => Promise.reject(new Error("write not configured"))),
    readImpl: overrides.readSettings ?? (() => Promise.reject(new Error("read failed"))),
  };
  const persistence = createPreferencePersistence({
    writePreferences: (patch) => state.writeImpl(patch, state),
    readSettings: () => {
      state.reads += 1;
      return state.readImpl(state);
    },
    getIntentVersion: (field) => intents.version(field),
    confirmation,
    getKnownSettings: () => state.known,
    acceptSettings: (saved) => {
      state.accepted.push(saved);
      state.known = { ...saved };
    },
    onExternalConfirmed: (patch, order, info) => {
      state.confirmed.push(patch);
      state.confirmedOrders.push(order);
      state.confirmedInfos.push(info);
    },
    onSettingsAuthoritative: (patch, info) => {
      state.authoritative.push({ patch, info });
      if (state.known) state.known = { ...state.known, ...patch };
    },
    onError: (error) => state.errors.push(error),
    onThemeSuccess: (theme, info) => state.themeSuccess.push({ theme, ...info }),
    onLanguageSuccess: (language, info) => state.languageSuccess.push({ language, ...info }),
    onThemeReconcile: (theme, info) => state.themeFailure.push({ theme, ...info }),
    onLanguageReconcile: (language, info) => state.languageFailure.push({ language, ...info }),
  });
  return { state, persistence, intents, confirmation };
}

const preferenceBase = {
  theme: "light",
  language: "zh-CN",
  monitorIntervalSec: 30,
  proxyUrl: "",
  proxyEnabled: false,
  proxyPlatforms: ["bilibili"],
  notifyEnabled: true,
  closeAction: "tray",
  preventSleep: false,
};

const resolveLanguagePreferenceForTest = (raw) =>
  raw === "system"
    ? { preference: "system", resolved: "en-US" }
    : raw === "en-US"
      ? { preference: "en-US", resolved: "en-US" }
      : { preference: "zh-CN", resolved: "zh-CN" };

const resolveThemeModeForTest = (raw) =>
  raw === "dark" || raw === "system" || raw === "light" ? raw : "light";

function makeR03Harness(initial) {
  const hTheme = makeThemeHarness({ systemDark: false });
  const intents = createPreferenceIntents();
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(initial, confirmation.beginRead());
  let form = { ...initial };
  let baselineJson = JSON.stringify(initial);
  let saveSeqCounter = 0;
  const updateCalls = [];
  const updateQueue = [];
  const journal = createSettingsEditJournal();
  const savingRef = { current: null };
  const flowErrors = [];
  const successes = [];
  const savedConfirmed = [];
  const accepted = [];
  const confirmed = [];
  const authoritative = [];
  const themeFailures = [];
  const languageFailures = [];
  const errors = [];
  const appliedLanguages = [];
  let currentLanguage = "zh-CN";
  let writeImpl = () => Promise.reject(new Error("write not configured"));
  let readImpl = () => Promise.reject(new Error("read not configured"));
  let runtimeImpl = async () => ({});
  let saveCommittedCount = 0;
  let persistence;
  const flow = createSettingsSaveFlow({
    nextSaveSeq: () => {
      saveSeqCounter += 1;
      return saveSeqCounter;
    },
    isLatestSave: (seq) => seq === saveSeqCounter,
    isMounted: () => true,
    getLoadFailed: () => false,
    getProxyConflict: () => false,
    getForm: () => form,
    getBaselineJson: () => baselineJson,
    getProxyRevision: () => 3,
    applyForm: (next) => {
      form = next;
    },
    applyBaseline: (json) => {
      baselineJson = json;
    },
    setSaving: () => {},
    rememberProxyRevision: () => {},
    setProxyConflict: () => {},
    openProxyPage: () => {},
    notifyError: (error) => flowErrors.push(error),
    notifySuccess: (message) => successes.push(message),
    translate: (key) => key,
    settingsUpdate: (...args) => {
      updateCalls.push(args);
      return updateQueue.shift().promise;
    },
    proxyRuntime: () => runtimeImpl(),
    checkProxyUrl: () => null,
    onSaveCommitted: () => {
      saveCommittedCount += 1;
    },
    onSaved: (settings, writeOrder) => {
      savedConfirmed.push(settings);
      const pendingThemeOrder = persistence.getLatestPendingOrder("theme");
      const pendingLanguageOrder = persistence.getLatestPendingOrder("language");
      const themePending =
        pendingThemeOrder !== null &&
        (writeOrder === undefined || pendingThemeOrder > writeOrder);
      const languagePending =
        pendingLanguageOrder !== null &&
        (writeOrder === undefined || pendingLanguageOrder > writeOrder);
      return applyConfirmedSettingsPreferences({
        settings,
        themePending,
        languagePending,
        theme: hTheme.coordinator,
        resolveLanguagePreference: resolveLanguagePreferenceForTest,
        applyLanguagePreference: (preference) => {
          appliedLanguages.push(preference);
          currentLanguage = preference === "system" ? "en-US" : preference;
        },
        currentLanguage: () => currentLanguage,
      });
    },
    onAfterSavedRefresh: () => {},
    resolveSavedLanguage: (settings) =>
      resolveLanguagePreferenceForTest(settings.language).resolved,
    confirmation,
    journal,
    savingRef,
  });
  persistence = createPreferencePersistence({
    writePreferences: (patch) => writeImpl(patch),
    readSettings: () => readImpl(),
    getIntentVersion: (field) => intents.version(field),
    confirmation,
    acceptSettings: (saved) => accepted.push(saved),
    onExternalConfirmed: (patch, order, info) => {
      confirmed.push(patch);
      flow.confirmExternal(patch, order, { supersededKeys: info?.supersededFields });
    },
    onSettingsAuthoritative: (patch) => {
      authoritative.push(patch);
      flow.reconcileExternal(patch);
    },
    onError: (error) => errors.push(error),
    onThemeSuccess: (savedTheme, info) => {
      hTheme.coordinator.reconcileSavedTheme(
        resolveThemeModeForTest(savedTheme),
        info.intentAtRequest,
      );
    },
    onLanguageSuccess: (savedLanguage, info) => {
      if (!info.intentUnchanged) return;
      const preference = resolveLanguagePreferenceForTest(savedLanguage).preference;
      appliedLanguages.push(preference);
      currentLanguage = preference === "system" ? "en-US" : preference;
    },
    onThemeReconcile: (storedTheme, info) => {
      if (!info.intentUnchanged) return;
      themeFailures.push({ theme: storedTheme, ...info });
      hTheme.coordinator.commitTheme(resolveThemeModeForTest(storedTheme));
    },
    onLanguageReconcile: (storedLanguage, info) => {
      if (!info.intentUnchanged) return;
      languageFailures.push({ language: storedLanguage, ...info });
      const preference = resolveLanguagePreferenceForTest(storedLanguage).preference;
      appliedLanguages.push(preference);
      currentLanguage = preference === "system" ? "en-US" : preference;
    },
  });
  return {
    hTheme,
    intents,
    confirmation,
    journal,
    updateQueue,
    updateCalls,
    flowErrors,
    successes,
    savedConfirmed,
    accepted,
    confirmed,
    authoritative,
    themeFailures,
    languageFailures,
    errors,
    appliedLanguages,
    flow,
    persistence,
    getForm: () => form,
    getBaseline: () => parseSettingsBaseline(baselineJson),
    getCurrentLanguage: () => currentLanguage,
    getSaveCommittedCount: () => saveCommittedCount,
    setWriteImpl: (impl) => {
      writeImpl = impl;
    },
    setReadImpl: (impl) => {
      readImpl = impl;
    },
    setRuntimeImpl: (impl) => {
      runtimeImpl = impl;
    },
    persist: (patch, id) => {
      persistence.persist(patch, id);
    },
  };
}

test("不同键偏好写入并发：一字段失败不被另一字段成功吞掉，失败回读仅回填失败字段", async () => {
  for (const failingField of ["theme", "language"]) {
    const firstWrite = deferred();
    const secondWrite = deferred();
    const readPending = deferred();
    let writeCount = 0;
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => {
        writeCount += 1;
        return writeCount === 1 ? firstWrite.promise : secondWrite.promise;
      },
      readSettings: () => readPending.promise,
    });
    const failingPatch =
      failingField === "theme" ? { theme: "dark" } : { language: "en-US" };
    const succeedingPatch =
      failingField === "theme" ? { language: "en-US" } : { theme: "dark" };
    if (failingField === "theme") {
      h.intents.mark("theme");
      h.persistence.persist(failingPatch, 11);
      h.intents.mark("language");
      h.persistence.persist(succeedingPatch, 12);
    } else {
      h.intents.mark("language");
      h.persistence.persist(failingPatch, 11);
      h.intents.mark("theme");
      h.persistence.persist(succeedingPatch, 12);
    }
    const failure = new Error(`${failingField} write failed`);
    firstWrite.reject(failure);
    await tick();
    // 第一个写入失败后已进入权威回读；第二个不同键的成功回包同时到达。
    const secondSaved =
      failingField === "theme"
        ? { ...preferenceBase, language: "en-US" }
        : { ...preferenceBase, theme: "dark" };
    secondWrite.resolve(secondSaved);
    await tick();

    assert.deepEqual(h.state.errors, [], "error waits for authoritative read to settle");
    assert.equal(h.state.accepted.length, 1);
    assert.deepEqual(h.state.accepted[0], secondSaved);
    if (failingField === "theme") {
      assert.deepEqual(h.state.confirmed, [{ language: "en-US" }]);
      assert.deepEqual(h.state.languageSuccess, [
        { language: "en-US", intentAtRequest: 1, intentUnchanged: true },
      ]);
    } else {
      assert.deepEqual(h.state.confirmed, [{ theme: "dark" }]);
      assert.deepEqual(h.state.themeSuccess, [
        { theme: "dark", intentAtRequest: 1, intentUnchanged: true },
      ]);
    }
    assert.equal(h.state.reads, 1);

    // 权威回读返回已落库设置（失败键仍是旧值，成功键已是新值）。
    readPending.resolve(secondSaved);
    await tick();
    assert.deepEqual(h.state.errors, [failure]);
    if (failingField === "theme") {
      assert.deepEqual(h.state.themeFailure, [
        { theme: "light", fallback: false, intentUnchanged: true },
      ]);
      assert.deepEqual(h.state.authoritative, [
        { patch: { theme: "light" }, info: { fallback: false } },
      ]);
      assert.deepEqual(h.state.languageFailure, []);
    } else {
      assert.deepEqual(h.state.languageFailure, [
        { language: "zh-CN", fallback: false, intentUnchanged: true },
      ]);
      assert.deepEqual(h.state.authoritative, [
        { patch: { language: "zh-CN" }, info: { fallback: false } },
      ]);
      assert.deepEqual(h.state.themeFailure, []);
    }
    // 成功键没有被失败键的回滚覆盖。
    assert.deepEqual(h.state.known, secondSaved);
  }
});

test("不同键一成一败：旧全局序号不吞先成功的确认，后失败只回填自身字段", async () => {
  for (const failingField of ["theme", "language"]) {
    const firstWrite = deferred();
    const secondWrite = deferred();
    const readPending = deferred();
    let writeCount = 0;
    // 模拟旧实现会用的全局最新序号：第二次点击后第一次回包不再全局最新。
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => {
        writeCount += 1;
        return writeCount === 1 ? firstWrite.promise : secondWrite.promise;
      },
      readSettings: () => readPending.promise,
    });
    const firstPatch = failingField === "language" ? { theme: "dark" } : { language: "en-US" };
    const secondPatch = failingField === "language" ? { language: "en-US" } : { theme: "dark" };
    if (failingField === "language") {
      h.intents.mark("theme");
      h.persistence.persist(firstPatch, 11);
      h.intents.mark("language");
      h.persistence.persist(secondPatch, 12);
    } else {
      h.intents.mark("language");
      h.persistence.persist(firstPatch, 11);
      h.intents.mark("theme");
      h.persistence.persist(secondPatch, 12);
    }
    const firstSaved =
      failingField === "language"
        ? { ...preferenceBase, theme: "dark" }
        : { ...preferenceBase, language: "en-US" };
    firstWrite.resolve(firstSaved);
    await tick();
    // 第一笔成功虽非全局最新，但仍按自身字段确认/校正，并接受权威快照。
    assert.deepEqual(h.state.accepted, [firstSaved]);
    if (failingField === "language") {
      assert.deepEqual(h.state.confirmed, [{ theme: "dark" }]);
      assert.deepEqual(h.state.themeSuccess, [
        { theme: "dark", intentAtRequest: 1, intentUnchanged: true },
      ]);
    } else {
      assert.deepEqual(h.state.confirmed, [{ language: "en-US" }]);
      assert.deepEqual(h.state.languageSuccess, [
        { language: "en-US", intentAtRequest: 1, intentUnchanged: true },
      ]);
    }

    const failure = new Error(`${failingField} failed`);
    secondWrite.reject(failure);
    await tick();
    await tick();
    readPending.resolve(firstSaved);
    await tick();
    assert.deepEqual(h.state.errors, [failure]);
    if (failingField === "theme") {
      assert.deepEqual(h.state.themeFailure, [
        { theme: "light", fallback: false, intentUnchanged: true },
      ]);
      assert.deepEqual(h.state.authoritative, [
        { patch: { theme: "light" }, info: { fallback: false } },
      ]);
      assert.deepEqual(h.state.known, { ...firstSaved, theme: "light" });
      assert.equal(h.state.known.language, "en-US");
    } else {
      assert.deepEqual(h.state.languageFailure, [
        { language: "zh-CN", fallback: false, intentUnchanged: true },
      ]);
      assert.deepEqual(h.state.authoritative, [
        { patch: { language: "zh-CN" }, info: { fallback: false } },
      ]);
      assert.deepEqual(h.state.known, { ...firstSaved, language: "zh-CN" });
      assert.equal(h.state.known.theme, "dark");
    }
  }
});

test("同字段连续点击：旧失败让位给最新选择，旧成功被确认且旧回包不覆盖新草稿", async () => {
  // A) 第一笔尚未失败时用户已再次点同一字段：旧失败完全忽略，不重读/不提示/不回滚。
  {
    const first = deferred();
    const second = deferred();
    let writeCount = 0;
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => {
        writeCount += 1;
        return writeCount === 1 ? first.promise : second.promise;
      },
    });
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }, 21);
    h.intents.mark("theme");
    h.persistence.persist({ theme: "light" }, 22);
    first.reject(new Error("stale theme failure"));
    await tick();
    assert.equal(h.state.reads, 0);
    assert.deepEqual(h.state.errors, []);
    assert.deepEqual(h.state.themeFailure, []);
    assert.deepEqual(h.state.authoritative, []);
    second.resolve({ ...preferenceBase, theme: "light" });
    await tick();
    assert.deepEqual(h.state.themeSuccess, [
      { theme: "light", intentAtRequest: 2, intentUnchanged: true },
    ]);
    assert.deepEqual(h.state.confirmed, [{ theme: "light" }]);
    assert.equal(h.state.known.theme, "light");
  }

  // B) 第一笔失败进入权威回读期间用户又点同字段：旧失败同样过期，不能回退新选择。
  {
    const first = deferred();
    const second = deferred();
    const readPending = deferred();
    let writeCount = 0;
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => {
        writeCount += 1;
        return writeCount === 1 ? first.promise : second.promise;
      },
      readSettings: () => readPending.promise,
    });
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }, 31);
    first.reject(new Error("theme failed while rereading"));
    await tick();
    await tick();
    assert.equal(h.state.reads, 1);
    h.intents.mark("theme");
    h.persistence.persist({ theme: "light" }, 32);
    // 过期的权威回读返回旧值，不能覆盖用户最新选择 light。
    readPending.resolve({ ...preferenceBase, theme: "light" });
    await tick();
    assert.deepEqual(h.state.errors, []);
    assert.deepEqual(h.state.themeFailure, []);
    assert.deepEqual(h.state.authoritative, []);
    assert.deepEqual(h.state.confirmed, []);
    second.resolve({ ...preferenceBase, theme: "light" });
    await tick();
    assert.deepEqual(h.state.themeSuccess, [
      { theme: "light", intentAtRequest: 2, intentUnchanged: true },
    ]);
    assert.deepEqual(h.state.confirmed, [{ theme: "light" }]);
  }

  // C) 第一笔成功已落库，第二笔失败：权威回读取第一笔结果，不回退更早旧值。
  {
    const first = deferred();
    const second = deferred();
    const readPending = deferred();
    let writeCount = 0;
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => {
        writeCount += 1;
        return writeCount === 1 ? first.promise : second.promise;
      },
      readSettings: () => readPending.promise,
    });
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }, 41);
    h.intents.mark("theme");
    h.persistence.persist({ theme: "light" }, 42);
    first.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    // 旧请求成功快照被接受/确认，但不校正已是最新选择的 UI。
    assert.equal(h.state.accepted.length, 1);
    assert.deepEqual(h.state.confirmed, [{ theme: "dark" }]);
    assert.deepEqual(h.state.confirmedInfos, [{ supersededFields: ["theme"] }]);
    assert.deepEqual(h.state.themeSuccess, []);
    const secondError = new Error("second theme failed");
    second.reject(secondError);
    await tick();
    await tick();
    readPending.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    assert.deepEqual(h.state.errors, [secondError]);
    assert.deepEqual(h.state.themeFailure, [
      { theme: "dark", fallback: false, intentUnchanged: true },
    ]);
    assert.deepEqual(h.state.authoritative, [
      { patch: { theme: "dark" }, info: { fallback: false } },
    ]);
    assert.equal(h.state.known.theme, "dark");
    assert.equal(h.state.confirmedInfos.length, 1);
  }
});

test("偏好重读失败使用最后确认快照回滚；意图已变化时只更新内部权威不回写新选择", async () => {
  // A) 重读失败：用最后一次成功/已确认快照回滚，不猜旧初始值。
  {
    const first = deferred();
    const second = deferred();
    const third = deferred();
    const writes = [first, second, third];
    let writeIndex = 0;
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => writes[writeIndex++].promise,
      readSettings: async () => {
        throw new Error("settings reread failed");
      },
    });
    // 第一次主题写入成功 -> 最后确认主题 dark。
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }, 51);
    first.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    assert.equal(h.state.known.theme, "dark");
    // 第二次语言写入失败且重读失败 -> 回退到最后确认语言 zh-CN。
    const langError = new Error("language failed");
    h.intents.mark("language");
    h.persistence.persist({ language: "en-US" }, 52);
    second.reject(langError);
    await tick();
    await tick();
    assert.deepEqual(h.state.errors, [langError]);
    assert.deepEqual(h.state.languageFailure, [
      { language: "zh-CN", fallback: true, intentUnchanged: true },
    ]);
    assert.deepEqual(h.state.authoritative.at(-1), {
      patch: { language: "zh-CN" },
      info: { fallback: true },
    });
    // 第三次主题写入也失败且重读失败 -> 回退到最后确认主题 dark，而不是初始 light。
    const themeError = new Error("theme failed");
    h.intents.mark("theme");
    h.persistence.persist({ theme: "system" }, 53);
    third.reject(themeError);
    await tick();
    await tick();
    assert.deepEqual(h.state.errors, [langError, themeError]);
    assert.deepEqual(h.state.themeFailure.at(-1), {
      theme: "dark",
      fallback: true,
      intentUnchanged: true,
    });
    assert.deepEqual(h.state.authoritative.at(-1), {
      patch: { theme: "dark" },
      info: { fallback: true },
    });
  }

  // B) 重读期间意图版本已变化（用户已有更新选择）：不把旧权威值同步回表单/基线。
  {
    const writePending = deferred();
    const readPending = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => writePending.promise,
      readSettings: () => readPending.promise,
    });
    const error = new Error("theme failed");
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }, 61);
    writePending.reject(error);
    await tick();
    await tick();
    h.intents.mark("theme"); // 更新的用户选择（即使新请求尚未开始）
    readPending.resolve({ ...preferenceBase, theme: "light" });
    await tick();
    assert.deepEqual(h.state.errors, [error]);
    assert.deepEqual(h.state.themeFailure, [
      { theme: "light", fallback: false, intentUnchanged: false },
    ]);
    assert.deepEqual(h.state.authoritative, []);
  }
});

test("持久化协调器联动生产保存流程：失败偏好回填同步表单基线且不污染后续保存", async () => {
  const initial = { ...preferenceBase };
  let form = { ...initial };
  let baselineJson = JSON.stringify(initial);
  let saveSeqCounter = 0;
  const updateCalls = [];
  const updateQueue = [];
  const journal = createSettingsEditJournal();
  const savingRef = { current: null };
  const flowErrors = [];
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(initial, confirmation.beginRead());
  const flow = createSettingsSaveFlow({
    nextSaveSeq: () => {
      saveSeqCounter += 1;
      return saveSeqCounter;
    },
    isLatestSave: (seq) => seq === saveSeqCounter,
    isMounted: () => true,
    getLoadFailed: () => false,
    getProxyConflict: () => false,
    getForm: () => form,
    getBaselineJson: () => baselineJson,
    getProxyRevision: () => 3,
    applyForm: (next) => {
      form = next;
    },
    applyBaseline: (json) => {
      baselineJson = json;
    },
    setSaving: () => {},
    rememberProxyRevision: () => {},
    setProxyConflict: () => {},
    openProxyPage: () => {},
    notifyError: (error) => flowErrors.push(error),
    notifySuccess: () => {},
    translate: (key) => key,
    settingsUpdate: (...args) => {
      updateCalls.push(args);
      return updateQueue.shift().promise;
    },
    proxyRuntime: async () => ({}),
    checkProxyUrl: () => null,
    onSaved: () => {},
    onAfterSavedRefresh: () => {},
    resolveSavedLanguage: (settings) => settings.language,
    confirmation,
    journal,
    savingRef,
  });
  const intents = createPreferenceIntents();
  let known = { ...initial };
  const accepted = [];
  const confirmed = [];
  const authoritative = [];
  const themeFailures = [];
  const errors = [];
  const writePending = deferred();
  const readPending = deferred();
  const persistence = createPreferencePersistence({
    writePreferences: () => writePending.promise,
    readSettings: () => readPending.promise,
    getIntentVersion: (field) => intents.version(field),
    confirmation,
    getKnownSettings: () => known,
    acceptSettings: (saved) => {
      accepted.push(saved);
      known = { ...saved };
    },
    onExternalConfirmed: (patch, order, info) => {
      confirmed.push(patch);
      flow.confirmExternal(patch, order, { supersededKeys: info?.supersededFields });
    },
    onSettingsAuthoritative: (patch) => {
      authoritative.push(patch);
      flow.reconcileExternal(patch);
      known = { ...known, ...patch };
    },
    onError: (error) => errors.push(error),
    onThemeSuccess: () => {},
    onLanguageSuccess: () => {},
    onThemeReconcile: (theme, info) => themeFailures.push({ theme, ...info }),
    onLanguageReconcile: () => {},
  });

  // 设置页在途保存先发起，顶栏随后切换主题并写入失败（真实 IPC 队列下 settings_update 先落库）。
  const firstUpdate = deferred();
  updateQueue.push(firstUpdate);
  flow.patchForm({ monitorIntervalSec: 60 });
  const saveRun = flow.save();
  assert.equal(updateCalls.length, 1);
  assert.deepEqual(updateCalls[0][1], { changedKeys: ["monitorIntervalSec"] });

  intents.mark("theme");
  flow.syncExternal({ theme: "dark" });
  persistence.persist({ theme: "dark" }, 1);
  assert.equal(form.theme, "dark");
  assert.equal(parseSettingsBaseline(baselineJson).theme, "dark");

  // settings_update 回包先到：乐观外部同步暂时进入基线与表单（复现污染窗口）。
  firstUpdate.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
  await saveRun;
  assert.equal(form.theme, "dark");
  assert.equal(parseSettingsBaseline(baselineJson).theme, "dark");
  assert.equal(form.monitorIntervalSec, 60);

  // 随后主题偏好写入失败：权威读取返回已落库 light + monitor 60。
  const writeError = new Error("theme preference failed");
  writePending.reject(writeError);
  await tick();
  await tick();
  readPending.resolve({ ...initial, monitorIntervalSec: 60 });
  await tick();
  await tick();

  assert.deepEqual(errors, [writeError]);
  assert.deepEqual(flowErrors, []);
  assert.deepEqual(themeFailures, [
    { theme: "light", fallback: false, intentUnchanged: true },
  ]);
  assert.deepEqual(authoritative, [{ theme: "light" }]);
  assert.deepEqual(accepted, []);
  assert.deepEqual(confirmed, []);
  // 权威回填同步设置表单与基线，且保留已保存的 monitor 60；顶栏失败值不残留。
  assert.equal(form.theme, "light");
  assert.equal(parseSettingsBaseline(baselineJson).theme, "light");
  assert.equal(form.monitorIntervalSec, 60);
  assert.equal(parseSettingsBaseline(baselineJson).monitorIntervalSec, 60);
  assert.equal(known.theme, "light");

  // 后续设置保存只提交用户新改的 language，不会把失败的主题重新写回或显示。
  const secondUpdate = deferred();
  updateQueue.push(secondUpdate);
  flow.patchForm({ language: "en-US" });
  const secondRun = flow.save();
  assert.equal(updateCalls.length, 2);
  assert.deepEqual(updateCalls[1][1].changedKeys, ["language"]);
  secondUpdate.resolve({
    settings: { ...initial, monitorIntervalSec: 60, language: "en-US" },
    proxyRevision: 3,
  });
  const secondResult = await secondRun;
  assert.equal(secondResult.ok, true);
  assert.equal(form.theme, "light");
  assert.equal(parseSettingsBaseline(baselineJson).theme, "light");
  assert.equal(form.language, "en-US");
  assert.equal(parseSettingsBaseline(baselineJson).language, "en-US");
});

test("R-03 写失败且回读失败：onSaved 不污染确认快照，回退可靠值且不残留未确认主题/语言", async () => {
  const initial = { ...preferenceBase };
  const h = makeR03Harness(initial);
  const firstUpdate = deferred();
  h.updateQueue.push(firstUpdate);
  h.flow.patchForm({ monitorIntervalSec: 60 });
  const saveRun = h.flow.save();

  // 顶栏主题预览 dark 在途，设置保存先提交成功。
  h.intents.mark("theme");
  h.hTheme.coordinator.changeTheme("dark", { x: "1px", y: "1px" });
  h.flow.syncExternal({ theme: "dark" });
  const writePending = deferred();
  const readPending = deferred();
  h.setWriteImpl(() => writePending.promise);
  h.setReadImpl(() => readPending.promise);
  h.persist({ theme: "dark" }, 1);
  assert.equal(h.getForm().theme, "dark");
  assert.equal(h.hTheme.getState().theme, "dark");
  assert.equal(h.hTheme.timers.size, 1);

  firstUpdate.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  // onSaved 只拿到后端确认的 light/zh-CN/monitor60；主题仍在途，不覆盖预览。
  assert.equal(h.savedConfirmed.at(-1).theme, "light");
  assert.equal(h.savedConfirmed.at(-1).language, "zh-CN");
  assert.equal(h.savedConfirmed.at(-1).monitorIntervalSec, 60);
  assert.deepEqual(h.accepted, []);
  assert.equal(h.confirmation.getConfirmedField("theme"), "light");
  assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 60);
  assert.equal(h.hTheme.getState().theme, "dark");
  assert.deepEqual(h.appliedLanguages, ["zh-CN"]);
  assert.equal(h.getForm().theme, "dark");
  assert.equal(h.getBaseline().theme, "dark");

  // 顶栏写入失败且权威回读也失败：退回可靠确认值 light，而不是被 onSaved 污染的 dark。
  const writeError = new Error("theme preference failed");
  writePending.reject(writeError);
  await tick();
  await tick();
  readPending.reject(new Error("settings reread failed"));
  await tick();
  await tick();
  assert.deepEqual(h.errors, [writeError]);
  assert.deepEqual(h.flowErrors, []);
  assert.deepEqual(h.themeFailures, [
    { theme: "light", fallback: true, intentUnchanged: true },
  ]);
  assert.deepEqual(h.authoritative, [{ theme: "light" }]);
  assert.deepEqual(h.hTheme.getState(), { theme: "light", appearance: "light" });
  assert.equal(h.hTheme.dom.theme, "light");
  assert.equal(h.hTheme.timers.size, 0);
  assert.equal(h.getForm().theme, "light");
  assert.equal(h.getBaseline().theme, "light");
  assert.equal(h.getForm().monitorIntervalSec, 60);
  assert.equal(h.getBaseline().monitorIntervalSec, 60);
  assert.equal(h.confirmation.getConfirmedField("theme"), "light");
  assert.deepEqual(h.appliedLanguages, ["zh-CN"]);
  const clean = await h.flow.save();
  assert.deepEqual(clean, { ok: true, undo: null, hasPendingDraft: false });
  assert.equal(h.updateCalls.length, 1, "failed preference must not be written back on leave");

  // 语言缓存隔离：在途语言写入失败且回读失败时只应用已确认语言，不缓存未确认预览。
  const langHarness = makeR03Harness(initial);
  const langUpdate = deferred();
  langHarness.updateQueue.push(langUpdate);
  langHarness.flow.patchForm({ monitorIntervalSec: 60 });
  const langSave = langHarness.flow.save();
  langHarness.intents.mark("language");
  langHarness.flow.syncExternal({ language: "en-US" });
  const langWrite = deferred();
  const langRead = deferred();
  langHarness.setWriteImpl(() => langWrite.promise);
  langHarness.setReadImpl(() => langRead.promise);
  langHarness.persist({ language: "en-US" }, 1);
  langUpdate.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
  await langSave;
  assert.deepEqual(langHarness.appliedLanguages, [], "pending language preview not cached");
  assert.equal(langHarness.savedConfirmed.at(-1).language, "zh-CN");
  const langError = new Error("language preference failed");
  langWrite.reject(langError);
  await tick();
  await tick();
  langRead.reject(new Error("settings reread failed"));
  await tick();
  await tick();
  assert.deepEqual(langHarness.errors, [langError]);
  assert.deepEqual(langHarness.languageFailures, [
    { language: "zh-CN", fallback: true, intentUnchanged: true },
  ]);
  assert.deepEqual(langHarness.appliedLanguages, ["zh-CN"]);
  assert.equal(langHarness.getCurrentLanguage(), "zh-CN");
});

test("R-03 同键顶栏失败与设置保存交错：回读先于或迟于第二次保存都不虚假留页/写回旧值", async () => {
  for (const mode of ["read-first", "save-first", "read-fail-first", "read-fail-last"]) {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    // 顶栏预览 dark 在途（顺序 1）。
    h.intents.mark("theme");
    h.hTheme.coordinator.changeTheme("dark", { x: "2px", y: "2px" });
    h.flow.syncExternal({ theme: "dark" });
    const writePending = deferred();
    const readPending = deferred();
    h.setWriteImpl(() => writePending.promise);
    h.setReadImpl(() => readPending.promise);
    h.persist({ theme: "dark" }, 1);

    // 用户随后在设置页把同字段改为跟随系统并离页保存（顺序 2）。
    h.flow.patchForm({ theme: "system" });
    const updatePending = deferred();
    h.updateQueue.push(updatePending);
    const saveRun = h.flow.save();
    const writeError = new Error("theme preference failed");
    writePending.reject(writeError);
    await tick();
    await tick();

    if (mode === "read-first" || mode === "read-fail-first") {
      if (mode === "read-first") {
        readPending.resolve({ ...initial, theme: "light" });
      } else {
        readPending.reject(new Error("settings reread failed"));
      }
      await tick();
      await tick();
      // 失败回读先到：顶栏回滚 light，但表单里用户新改的 system 草稿保留。
      assert.deepEqual(h.hTheme.getState(), { theme: "light", appearance: "light" });
      assert.equal(h.getForm().theme, "system");
      assert.equal(h.getBaseline().theme, "light");
      updatePending.resolve({
        settings: { ...initial, theme: "system" },
        proxyRevision: 3,
      });
      const result = await saveRun;
      assert.equal(result.ok, true, mode);
      assert.equal(result.hasPendingDraft, false, mode);
      assert.deepEqual(result.undo?.before, { theme: "light" }, mode);
      assert.equal(result.undo?.count, 1, mode);
    } else {
      updatePending.resolve({
        settings: { ...initial, theme: "system" },
        proxyRevision: 3,
      });
      const result = await saveRun;
      assert.equal(result.ok, true, mode);
      assert.equal(result.hasPendingDraft, false, mode);
      assert.deepEqual(result.undo?.before, { theme: "light" }, mode);
      assert.equal(result.undo?.count, 1, mode);
      // 保存先结算：确认 system 并应用；随后迟到的失败回读不能把状态拉回 light。
      assert.deepEqual(h.hTheme.getState(), { theme: "system", appearance: "light" });
      if (mode === "save-first") {
        readPending.resolve({ ...initial, theme: "light" });
      } else {
        readPending.reject(new Error("settings reread failed"));
      }
      await tick();
      await tick();
    }

    // 两种回包顺序最终一致：表单/基线/界面/确认快照都是 system，撤销回到真正前值 light。
    assert.equal(h.getForm().theme, "system", mode);
    assert.equal(h.getBaseline().theme, "system", mode);
    assert.equal(h.confirmation.getConfirmedField("theme"), "system", mode);
    assert.deepEqual(h.hTheme.getState(), { theme: "system", appearance: "light" }, mode);
    assert.equal(h.hTheme.dom.theme, "light", mode);
    assert.equal(h.hTheme.timers.size, 0, mode);
    assert.deepEqual(h.errors, [writeError], mode);
    assert.equal(h.flowErrors.length, 0, mode);
    assert.equal(
      hasPendingSettingsDraft({
        loadFailed: false,
        form: h.getForm(),
        baseline: h.getBaseline(),
      }),
      false,
      mode,
    );
    // 撤销写回真正上一次持久值 light；重启后状态为 light。
    const undo = buildUndoSettingsUpdate({ before: { theme: "light" }, count: 1 });
    assert.deepEqual(undo?.patch, { theme: "light" }, mode);
    h.confirmation.rememberConfirmedFields({ ...initial, theme: "light" }, ["theme"], 3);
    assert.equal(h.confirmation.getConfirmedField("theme"), "light", mode);
  }
});

test("R-03 旧写成功后新写失败、成功后外部覆盖与确认快照顺序", async () => {
  const initial = { ...preferenceBase };
  // 旧写成功 dark（顺序 1），新写 light（顺序 2）失败：回读确认 dark，不回退到更早 light。
  {
    const h = makeR03Harness(initial);
    const write1 = deferred();
    const write2 = deferred();
    const read2 = deferred();
    let writeCount = 0;
    h.setWriteImpl(() => {
      writeCount += 1;
      return writeCount === 1 ? write1.promise : write2.promise;
    });
    h.setReadImpl(() => read2.promise);
    h.intents.mark("theme");
    h.persist({ theme: "dark" }, 11);
    h.intents.mark("theme");
    h.persist({ theme: "light" }, 12);
    write1.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
    const error = new Error("second theme failed");
    write2.reject(error);
    await tick();
    await tick();
    read2.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.deepEqual(h.errors, [error]);
    assert.deepEqual(h.themeFailures, [
      { theme: "dark", fallback: false, intentUnchanged: true },
    ]);
    assert.deepEqual(h.authoritative, [{ theme: "dark" }]);
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.hTheme.getState(), { theme: "dark", appearance: "dark" });
  }

  // 设置保存成功后被顶栏外部覆盖：确认快照与撤销剔除按真实提交顺序处理。
  {
    const h = makeR03Harness(initial);
    const updatePending = deferred();
    h.updateQueue.push(updatePending);
    h.flow.patchForm({ theme: "dark", monitorIntervalSec: 60 });
    const saveRun = h.flow.save();
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "light" });
    const writePending = deferred();
    h.setWriteImpl(() => writePending.promise);
    h.persist({ theme: "light" }, 1);
    updatePending.resolve({
      settings: { ...initial, theme: "dark", monitorIntervalSec: 60 },
      proxyRevision: 3,
    });
    const result = await saveRun;
    assert.equal(result.ok, true);
    // 顶栏写入尚未确认：撤销保留 theme 的真实前值 light 与 monitor。
    assert.deepEqual(result.undo?.before, { theme: "light", monitorIntervalSec: 30 });
    writePending.resolve({ ...initial, theme: "light", monitorIntervalSec: 60 });
    await tick();
    assert.deepEqual(h.confirmed, [{ theme: "light" }]);
    assert.equal(h.confirmation.getConfirmedField("theme"), "light");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 60);
    // 顶栏确认成功后 App 会剔除撤销字段；确认快照保持 light。
    assert.deepEqual(h.hTheme.getState(), { theme: "light", appearance: "light" });
  }
});

test("R-03 撤销前值取真实已确认值：顶栏成功后再保存同键、代理慢保存期间偏好失败", async () => {
  // A) 顶栏 dark 成功落库（顺序 1），设置页再改 system 保存（顺序 2）：撤销回到 dark 而非 light。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    h.intents.mark("theme");
    h.hTheme.coordinator.changeTheme("dark", { x: "1px", y: "1px" });
    h.flow.syncExternal({ theme: "dark" });
    const write1 = deferred();
    h.setWriteImpl(() => write1.promise);
    h.persist({ theme: "dark" }, 1);
    write1.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
    h.flow.patchForm({ theme: "system" });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const saveRun = h.flow.save();
    update1.resolve({ settings: { ...initial, theme: "system" }, proxyRevision: 3 });
    const result = await saveRun;
    assert.equal(result.ok, true);
    assert.equal(result.hasPendingDraft, false);
    assert.deepEqual(result.undo?.before, { theme: "dark" });
    assert.equal(result.undo?.count, 1);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getBaseline().theme, "system");
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
  }

  // B) 代理慢保存等待运行快照期间顶栏主题写入失败且回读失败：回退可靠 dark，撤销前值仍为 light。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    const runtimePending = deferred();
    h.setRuntimeImpl(() => runtimePending.promise);
    const update1 = deferred();
    h.updateQueue.push(update1);
    h.flow.patchForm({
      theme: "dark",
      proxyEnabled: true,
      proxyUrl: "http://127.0.0.1:8080",
    });
    const saveRun = h.flow.save();
    update1.resolve({
      settings: {
        ...initial,
        theme: "dark",
        proxyEnabled: true,
        proxyUrl: "http://127.0.0.1:8080",
      },
      proxyRevision: 4,
    });
    await tick();
    assert.equal(h.getSaveCommittedCount(), 1);
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");

    h.intents.mark("theme");
    h.hTheme.coordinator.changeTheme("light", { x: "3px", y: "3px" });
    h.flow.syncExternal({ theme: "light" });
    const writePending = deferred();
    const readPending = deferred();
    h.setWriteImpl(() => writePending.promise);
    h.setReadImpl(() => readPending.promise);
    h.persist({ theme: "light" }, 2);
    const writeError = new Error("theme preference failed");
    writePending.reject(writeError);
    await tick();
    await tick();
    readPending.reject(new Error("settings reread failed"));
    await tick();
    await tick();
    assert.deepEqual(h.errors, [writeError]);
    assert.deepEqual(h.themeFailures, [
      { theme: "dark", fallback: true, intentUnchanged: true },
    ]);
    assert.deepEqual(h.authoritative, [{ theme: "dark" }]);
    assert.deepEqual(h.hTheme.getState(), { theme: "dark", appearance: "dark" });
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.getBaseline().theme, "dark");

    runtimePending.resolve({ configRevision: 4 });
    const result = await saveRun;
    assert.equal(result.ok, true);
    assert.equal(result.hasPendingDraft, false);
    assert.deepEqual(result.undo?.before, {
      theme: "light",
      proxyEnabled: false,
      proxyUrl: "",
    });
    assert.equal(result.undo?.count, 3);
    assert.equal(result.undo?.proxyRevision, 4);
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.getBaseline().theme, "dark");
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
  }
});

test("R-03 确认回调写入顺序与撤销前值：早于保存的迟到确认不剔除撤销，晚于保存的顶栏写入优先", async () => {
  // A) 顶栏写入顺序 1 早于表单保存顺序 2，但确认回调迟到：撤销仍回到刚确认的 dark。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    h.intents.mark("theme");
    h.hTheme.coordinator.changeTheme("dark", { x: "1px", y: "1px" });
    h.flow.syncExternal({ theme: "dark" });
    const write1 = deferred();
    h.setWriteImpl(() => write1.promise);
    h.persist({ theme: "dark" }, 1);

    h.flow.patchForm({ theme: "system" });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const saveRun = h.flow.save();
    update1.resolve({
      settings: { ...initial, theme: "system" },
      proxyRevision: 3,
      // settingsUpdate 内部 settingsGet 读到的真实写前值（顶栏顺序 1 已落库 dark）。
      previousSettings: { ...initial, theme: "dark" },
    });
    const result = await saveRun;
    assert.equal(result.ok, true);
    assert.equal(result.hasPendingDraft, false);
    assert.deepEqual(result.undo?.before, { theme: "dark" });
    assert.equal(result.undo?.writeOrder, 2);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getBaseline().theme, "system");
    assert.deepEqual(h.hTheme.getState(), { theme: "system", appearance: "light" });

    // 顶栏确认回调迟到（顺序 1）：不能把撤销字段剔除，也不能把界面拉回旧 dark。
    write1.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.deepEqual(h.confirmed, [{ theme: "dark" }]);
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.hTheme.getState(), { theme: "system", appearance: "light" });
    assert.deepEqual(h.journal.confirmedExternalKeysAfter(2), []);
    assert.deepEqual(h.journal.confirmedExternalKeysAfter(0), ["theme"]);
    assert.equal(removeSettingsUndoKeys(result.undo, ["theme"], 1), result.undo);
    assert.equal(removeSettingsUndoKeys(result.undo, ["theme"], 3), null);
  }

  // B) 表单保存顺序 1 先成功，同键顶栏写入顺序 2 仍在队列：立即点撤销不能覆盖后改顶栏。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    h.flow.patchForm({ theme: "system" });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const saveRun = h.flow.save();
    update1.resolve({
      settings: { ...initial, theme: "system" },
      proxyRevision: 3,
      previousSettings: { ...initial, theme: "light" },
    });
    const result = await saveRun;
    assert.equal(result.ok, true);
    assert.deepEqual(result.undo?.before, { theme: "light" });
    assert.equal(result.undo?.writeOrder, 1);

    h.intents.mark("theme");
    h.hTheme.coordinator.changeTheme("dark", { x: "2px", y: "2px" });
    h.flow.syncExternal({ theme: "dark" });
    const write2 = deferred();
    h.setWriteImpl(() => write2.promise);
    h.persist({ theme: "dark" }, 2);
    // 撤销时发现同键顶栏写入顺序 2 晚于保存顺序 1 且在途：剔除该字段，不发送覆盖请求。
    assert.equal(h.persistence.getLatestPendingOrder("theme"), 2);
    const effectiveUndo = removePendingPreferenceUndoKeys(result.undo, {
      theme: h.persistence.getLatestPendingOrder("theme"),
      language: h.persistence.getLatestPendingOrder("language"),
    });
    assert.equal(effectiveUndo, null);

    write2.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.hTheme.getState(), { theme: "dark", appearance: "dark" });
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.getBaseline().theme, "dark");
    // 顶栏确认成功后，即使撤销快照已发布也按更晚顺序剔除。
    assert.equal(removeSettingsUndoKeys(result.undo, ["theme"], 2), null);
  }
});

test("R-03 确认快照与读取水位：新读可读到读取前确认，读取期间新确认不被迟到旧读覆盖", () => {
  const tracker = createSettingsConfirmationTracker();
  tracker.applyRead(preferenceBase, tracker.beginRead());
  assert.equal(tracker.getConfirmedField("theme"), "light");
  assert.equal(tracker.getConfirmedOrder("theme"), 0);

  // 读取发起前已确认的新写入：真实新读会读到它，但不把只读结果伪造成新的写入顺序。
  assert.equal(tracker.nextWriteOrder(), 1);
  tracker.rememberConfirmedFields(
    { ...preferenceBase, theme: "dark", language: "en-US" },
    ["theme"],
    1,
  );
  assert.equal(tracker.getConfirmedField("theme"), "dark");
  assert.equal(tracker.getConfirmedOrder("theme"), 1);
  assert.equal(tracker.getConfirmedField("language"), "zh-CN");
  assert.equal(tracker.getConfirmedOrder("language"), 0);

  // 复现实机回归：确认快照停留在旧值（如另一入口已落库新值但快照未更新），
  // 读取发起时没有读取期间的新确认 → 新读必须能刷新为库里的新值，且保持原写入顺序。
  tracker.rememberConfirmedField("autoPlaySameGroup", true, 2);
  const refreshToken = tracker.beginRead();
  const refreshed = tracker.applyRead(
    { ...preferenceBase, autoPlaySameGroup: false, monitorIntervalSec: 90 },
    refreshToken,
  );
  assert.equal(refreshed.autoPlaySameGroup, false);
  assert.equal(tracker.getConfirmedField("autoPlaySameGroup"), false);
  assert.equal(tracker.getConfirmedOrder("autoPlaySameGroup"), 2);
  assert.equal(refreshed.monitorIntervalSec, 90);
  assert.equal(tracker.getConfirmedField("monitorIntervalSec"), 90);
  assert.equal(tracker.getConfirmedOrder("monitorIntervalSec"), 0);

  // 读取期间发生新确认：迟到的旧读不能覆盖新确认值，其他字段仍可采用读取结果。
  const lateReadToken = tracker.beginRead();
  tracker.rememberConfirmedField("autoPlaySameGroup", true, 3);
  const protectedRead = tracker.applyRead(
    {
      ...preferenceBase,
      autoPlaySameGroup: false,
      theme: "system",
      notifyEnabled: false,
    },
    lateReadToken,
  );
  assert.equal(protectedRead.autoPlaySameGroup, true);
  assert.equal(tracker.getConfirmedField("autoPlaySameGroup"), true);
  assert.equal(tracker.getConfirmedOrder("autoPlaySameGroup"), 3);
  assert.equal(protectedRead.theme, "system");
  assert.equal(tracker.getConfirmedField("theme"), "system");
  assert.equal(tracker.getConfirmedOrder("theme"), 1);
  assert.equal(protectedRead.notifyEnabled, false);
  assert.equal(tracker.getConfirmedField("notifyEnabled"), false);
  assert.equal(tracker.getConfirmedOrder("notifyEnabled"), 0);

  // 迟到的旧写入顺序不能覆盖更新的确认。
  tracker.rememberConfirmedField("autoPlaySameGroup", false, 2);
  tracker.rememberConfirmedField("theme", "light", 0);
  assert.equal(tracker.getConfirmedField("autoPlaySameGroup"), true);
  assert.equal(tracker.getConfirmedOrder("autoPlaySameGroup"), 3);
  assert.equal(tracker.getConfirmedField("theme"), "system");
  assert.equal(tracker.getConfirmedOrder("theme"), 1);

  // 代理与即时偏好字段同理：读取发起前已确认的新值能被真实新读读到并刷新确认快照。
  tracker.rememberConfirmedFields(
    {
      ...preferenceBase,
      proxyEnabled: true,
      proxyUrl: "http://127.0.0.1:8080",
      theme: "dark",
      language: "en-US",
    },
    ["proxyEnabled", "proxyUrl", "theme", "language"],
    4,
  );
  const preferenceRead = tracker.applyRead(
    {
      ...preferenceBase,
      proxyEnabled: true,
      proxyUrl: "http://127.0.0.1:8080",
      theme: "dark",
      language: "en-US",
    },
    tracker.beginRead(),
  );
  assert.equal(preferenceRead.proxyEnabled, true);
  assert.equal(preferenceRead.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(preferenceRead.theme, "dark");
  assert.equal(preferenceRead.language, "en-US");
  assert.equal(tracker.getConfirmedField("proxyEnabled"), true);
  assert.equal(tracker.getConfirmedOrder("proxyEnabled"), 4);
  assert.equal(tracker.getConfirmedField("theme"), "dark");
  assert.equal(tracker.getConfirmedOrder("theme"), 4);
  assert.equal(tracker.getConfirmedField("language"), "en-US");
  assert.equal(tracker.getConfirmedOrder("language"), 4);

  // 缺失字段补齐只填未确认字段，不覆盖已有确认值或伪造新顺序。
  const freshTracker = createSettingsConfirmationTracker();
  freshTracker.rememberMissingFields({ ...preferenceBase, notifyEnabled: false }, 0);
  assert.equal(freshTracker.getConfirmedField("notifyEnabled"), false);
  assert.equal(freshTracker.getConfirmedOrder("notifyEnabled"), 0);
  freshTracker.rememberConfirmedField("notifyEnabled", true, 1);
  freshTracker.rememberMissingFields({ ...preferenceBase, notifyEnabled: false }, 0);
  assert.equal(freshTracker.getConfirmedField("notifyEnabled"), true);
  assert.equal(freshTracker.getConfirmedOrder("notifyEnabled"), 1);

  // App onSaved 回调：在途字段跳过，不覆盖预览；无在途时应用确认值并返回当前语言。
  const h = makeThemeHarness({ systemDark: false });
  const applied = [];
  const pendingResult = applyConfirmedSettingsPreferences({
    settings: { ...preferenceBase, theme: "dark", language: "en-US" },
    themePending: true,
    languagePending: true,
    theme: h.coordinator,
    resolveLanguagePreference: resolveLanguagePreferenceForTest,
    applyLanguagePreference: (preference) => applied.push(preference),
    currentLanguage: () => "zh-CN",
  });
  assert.equal(pendingResult, "zh-CN");
  assert.deepEqual(applied, []);
  assert.deepEqual(h.getState(), { theme: "light", appearance: "light" });
  const appliedResult = applyConfirmedSettingsPreferences({
    settings: { ...preferenceBase, theme: "dark", language: "en-US" },
    themePending: false,
    languagePending: false,
    theme: h.coordinator,
    resolveLanguagePreference: resolveLanguagePreferenceForTest,
    applyLanguagePreference: (preference) => applied.push(preference),
    currentLanguage: () => "zh-CN",
  });
  assert.equal(appliedResult, "en-US");
  assert.deepEqual(applied, ["en-US"]);
  assert.deepEqual(h.getState(), { theme: "dark", appearance: "dark" });
  assert.equal(h.dom.theme, "dark");
});

const runtimeBase = {
  ...preferenceBase,
  autoPlaySameGroup: false,
};

function makeRuntimeRegressionHarness(initial, overrides = {}) {
  const stored = { ...initial };
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(stored, confirmation.beginRead());
  let form = { ...initial };
  let baselineJson = JSON.stringify(initial);
  let settingsMounted = overrides.mounted ?? true;
  let saveSeqCounter = 0;
  const journal = createSettingsEditJournal();
  const savingRef = { current: null };
  const flowErrors = [];
  const errors = [];
  const savedConfirmed = [];
  const playerState = { ui: initial.autoPlaySameGroup === true, history: [] };
  const optimistic = [];
  const confirmedExternal = [];
  const reconciledExternal = [];
  const discarded = [];
  const writeCalls = [];
  const readCalls = [];
  let autoPlayWriteImpl =
    overrides.autoPlayWrite ??
    ((patch, options) => {
      const previous = { ...stored };
      for (const key of options.changedKeys) stored[key] = patch[key];
      return Promise.resolve({
        settings: { ...stored },
        proxyRevision: 3,
        previousSettings: previous,
      });
    });
  let autoPlayReadImpl =
    overrides.autoPlayRead ?? (() => Promise.resolve({ ...stored }));
  const flow = createSettingsSaveFlow({
    nextSaveSeq: () => {
      saveSeqCounter += 1;
      return saveSeqCounter;
    },
    isLatestSave: (seq) => seq === saveSeqCounter,
    isMounted: () => true,
    getLoadFailed: () => false,
    getProxyConflict: () => false,
    getForm: () => form,
    getBaselineJson: () => baselineJson,
    getProxyRevision: () => 3,
    applyForm: (next) => {
      form = next;
    },
    applyBaseline: (json) => {
      baselineJson = json;
    },
    setSaving: () => {},
    rememberProxyRevision: () => {},
    setProxyConflict: () => {},
    openProxyPage: () => {},
    notifyError: (error) => flowErrors.push(error),
    notifySuccess: () => {},
    translate: (key) => key,
    settingsUpdate: (patch, options) => {
      const previous = { ...stored };
      const changedKeys = options?.changedKeys ?? Object.keys(patch);
      for (const key of changedKeys) stored[key] = patch[key];
      return Promise.resolve({
        settings: { ...stored },
        proxyRevision: 3,
        previousSettings: previous,
      });
    },
    proxyRuntime: async () => ({ configRevision: 3 }),
    checkProxyUrl: () => null,
    onSaved: (settings, order) => {
      savedConfirmed.push(settings);
      controller.applyCommitted(settings.autoPlaySameGroup === true, order);
      return resolveLanguagePreferenceForTest(settings.language).resolved;
    },
    onAfterSavedRefresh: () => {},
    resolveSavedLanguage: (settings) =>
      resolveLanguagePreferenceForTest(settings.language).resolved,
    confirmation,
    journal,
    savingRef,
  });
  const controller = createAutoPlayPreferenceController({
    isTauri: overrides.isTauri ?? (() => true),
    getCurrent: () => playerState.ui,
    setUi: (value) => {
      playerState.ui = value;
      playerState.history.push(value);
    },
    syncOptimistic: (patch) => {
      optimistic.push(patch);
      if (settingsMounted) flow.syncExternal(patch);
    },
    confirmExternal: (patch, order, options) => {
      confirmedExternal.push({ patch, order });
      if (settingsMounted) flow.confirmExternal(patch, order, options);
    },
    reconcileExternal: (patch) => {
      reconciledExternal.push(patch);
      if (settingsMounted) flow.reconcileExternal(patch);
    },
    discardUndoKeys: (keys, order) => discarded.push({ keys, order }),
    write: (patch, options) => {
      writeCalls.push({ patch, options });
      return autoPlayWriteImpl(patch, options);
    },
    read: () => {
      readCalls.push(true);
      return autoPlayReadImpl();
    },
    confirmation,
    reportError: (error) => errors.push(error),
  });
  const loadSettingsPage = async (rawImpl) => {
    journal.clear();
    const token = confirmation.beginRead();
    const raw = rawImpl ? await rawImpl() : { ...stored };
    const loaded = confirmation.applyRead(raw, token);
    const pendingExternal = journal.snapshot().externalWrites;
    const merged =
      Object.keys(pendingExternal).length > 0
        ? { ...loaded, ...pendingExternal }
        : loaded;
    form = merged;
    baselineJson = JSON.stringify(merged);
    return merged;
  };
  return {
    flow,
    controller,
    confirmation,
    journal,
    stored,
    playerState,
    getForm: () => form,
    getBaseline: () => parseSettingsBaseline(baselineJson),
    loadSettingsPage,
    setSettingsMounted: (value) => {
      settingsMounted = value;
    },
    resetFormForMount: () => {
      form = null;
      baselineJson = "";
      journal.clear();
    },
    optimistic,
    confirmedExternal,
    reconciledExternal,
    discarded,
    writeCalls,
    readCalls,
    errors,
    flowErrors,
    savedConfirmed,
  };
}

test("R-03 实机回归：设置页保存同场连播后播放器切换，重入设置读到最新持久值", async () => {
  for (const scenario of [
    { initial: false, savedBySettings: true, switchedByPlayer: false },
    { initial: true, savedBySettings: false, switchedByPlayer: true },
  ]) {
    const h = makeRuntimeRegressionHarness({
      ...runtimeBase,
      autoPlaySameGroup: scenario.initial,
    });
    const firstLoad = await h.loadSettingsPage();
    assert.equal(firstLoad.autoPlaySameGroup, scenario.initial);

    // 设置页开启/关闭同场连播并手动保存（写入顺序 1）。
    h.flow.patchForm({ autoPlaySameGroup: scenario.savedBySettings });
    const saved = await h.flow.save();
    assert.equal(saved.ok, true);
    assert.equal(h.stored.autoPlaySameGroup, scenario.savedBySettings);
    assert.equal(h.playerState.ui, scenario.savedBySettings);
    assert.equal(
      h.confirmation.getConfirmedField("autoPlaySameGroup"),
      scenario.savedBySettings,
    );
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);

    // 关闭设置页进入播放器并切换同场连播（写入顺序 2）。
    h.setSettingsMounted(false);
    await h.controller.change(scenario.switchedByPlayer);
    assert.equal(h.stored.autoPlaySameGroup, scenario.switchedByPlayer);
    assert.equal(h.playerState.ui, scenario.switchedByPlayer);
    assert.equal(
      h.confirmation.getConfirmedField("autoPlaySameGroup"),
      scenario.switchedByPlayer,
    );
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);

    // 重新进入设置页：读取发起前已确认的新值必须被真实读取看到，
    // 不能像旧实现那样用历史确认值覆盖本次读取结果。
    h.setSettingsMounted(true);
    const reloaded = await h.loadSettingsPage();
    assert.equal(reloaded.autoPlaySameGroup, scenario.switchedByPlayer);
    assert.equal(h.getForm().autoPlaySameGroup, scenario.switchedByPlayer);
    assert.equal(h.getBaseline().autoPlaySameGroup, scenario.switchedByPlayer);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);
  }
});

test("R-03 读回包晚到：读取期间的新确认不被旧读覆盖，其他键与顺序仍按真实读取更新", async () => {
  const h = makeRuntimeRegressionHarness({
    ...runtimeBase,
    autoPlaySameGroup: true,
    monitorIntervalSec: 30,
  });
  const staleRead = deferred();
  const loadPromise = h.loadSettingsPage(() => staleRead.promise);

  // 设置页整表读取已发起（已捕获每键确认水位）：播放器先关闭同场连播并确认。
  await h.controller.change(false);
  assert.equal(h.stored.autoPlaySameGroup, false);
  assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
  assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);

  // 读取期间顶栏也确认了主题写入（顺序 2）。
  const themeOrder = h.confirmation.nextWriteOrder();
  assert.equal(themeOrder, 2);
  h.confirmation.rememberConfirmedFields(
    { ...h.stored, theme: "dark" },
    ["theme"],
    themeOrder,
  );

  // 旧读回包晚到：autoPlay/theme 是读取期间的新确认，必须保留新确认值；
  // 其他读取期间无新确认的键正常采用本次读取结果，且不伪造写入顺序。
  staleRead.resolve({
    ...runtimeBase,
    autoPlaySameGroup: true,
    theme: "light",
    monitorIntervalSec: 60,
    notifyEnabled: false,
  });
  const loaded = await loadPromise;
  assert.equal(loaded.autoPlaySameGroup, false);
  assert.equal(loaded.theme, "dark");
  assert.equal(loaded.monitorIntervalSec, 60);
  assert.equal(loaded.notifyEnabled, false);
  assert.equal(h.getForm().autoPlaySameGroup, false);
  assert.equal(h.getForm().theme, "dark");
  assert.equal(h.getBaseline().monitorIntervalSec, 60);
  assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
  assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
  assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
  assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 60);
  assert.equal(h.confirmation.getConfirmedOrder("monitorIntervalSec"), 0);
  assert.equal(h.confirmation.getConfirmedField("notifyEnabled"), false);
  assert.equal(h.confirmation.getConfirmedOrder("notifyEnabled"), 0);
});

test("R-03 播放器同场连播连续操作：按提交顺序写库，旧成功不回退新选择，失败回读恢复权威值", async () => {
  // A) 连续 true→false 都成功：串行写库，每次成功都确认，但旧成功回包不覆盖最新 UI。
  {
    const first = deferred();
    const second = deferred();
    let count = 0;
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => {
        count += 1;
        return count === 1 ? first.promise : second.promise;
      },
    });
    const p1 = h.controller.change(true);
    await tick();
    assert.equal(h.writeCalls.length, 1);
    assert.deepEqual(h.writeCalls[0].patch, { autoPlaySameGroup: true });
    assert.deepEqual(h.writeCalls[0].options, { changedKeys: ["autoPlaySameGroup"] });
    assert.deepEqual(h.discarded, [], "optimistic preview must not discard undo before success");
    const p2 = h.controller.change(false);
    await tick();
    assert.equal(h.writeCalls.length, 1, "second write waits for first in chain");
    assert.equal(h.playerState.ui, false);

    first.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await p1;
    await tick();
    await tick();
    assert.equal(h.writeCalls.length, 2);
    assert.deepEqual(h.writeCalls[1].patch, { autoPlaySameGroup: false });
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
    assert.equal(h.playerState.ui, false, "older success must not revert newest choice");

    second.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: false },
      proxyRevision: 3,
    });
    await p2;
    await tick();
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);
    assert.equal(h.playerState.ui, false);
    assert.deepEqual(
      h.discarded.map((entry) => entry.order),
      [1, 2],
    );
    assert.deepEqual(h.confirmedExternal, [
      { patch: { autoPlaySameGroup: true }, order: 1 },
      { patch: { autoPlaySameGroup: false }, order: 2 },
    ]);
    assert.deepEqual(h.errors, []);
  }

  // B) 第一笔失败、第二笔成功：旧失败让位给最新选择，不重读、不回滚、不提示。
  {
    const first = deferred();
    const second = deferred();
    let count = 0;
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => {
        count += 1;
        return count === 1 ? first.promise : second.promise;
      },
    });
    const p1 = h.controller.change(true);
    await tick();
    const p2 = h.controller.change(false);
    await tick();
    first.reject(new Error("stale player failure"));
    await p1;
    await tick();
    await tick();
    assert.equal(h.readCalls.length, 0);
    assert.deepEqual(h.errors, []);
    assert.deepEqual(h.reconciledExternal, []);
    assert.equal(h.playerState.ui, false);
    assert.equal(h.writeCalls.length, 2);
    second.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: false },
      proxyRevision: 3,
    });
    await p2;
    await tick();
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);
    assert.equal(h.playerState.ui, false);
    assert.deepEqual(h.errors, []);
  }

  // C) 第一笔成功、第二笔失败：权威回读恢复第一笔结果并同步表单/基线。
  {
    const first = deferred();
    const second = deferred();
    const readPending = deferred();
    let count = 0;
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => {
        count += 1;
        return count === 1 ? first.promise : second.promise;
      },
      autoPlayRead: () => readPending.promise,
    });
    const p1 = h.controller.change(true);
    await tick();
    const p2 = h.controller.change(false);
    await tick();
    first.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await p1;
    await tick();
    await tick();
    assert.equal(h.playerState.ui, false);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);

    const failure = new Error("second player write failed");
    second.reject(failure);
    await tick();
    await tick();
    assert.equal(h.readCalls.length, 1);
    readPending.resolve({
      ...runtimeBase,
      autoPlaySameGroup: true,
      monitorIntervalSec: 75,
    });
    await p2;
    await tick();
    assert.equal(h.playerState.ui, true);
    assert.deepEqual(h.reconciledExternal, [{ autoPlaySameGroup: true }]);
    assert.deepEqual(h.errors, [failure]);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);
    // 播放器的失败回读没有权限覆盖监控设置。
    assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), runtimeBase.monitorIntervalSec);
    assert.equal(h.confirmation.getConfirmedOrder("monitorIntervalSec"), 0);
  }
});

test("R-03 播放器失败回读失败回退最后确认值；失效在途回包与非 Tauri 行为保持", async () => {
  // A) 回读失败：退回最后确认值，不保留错误乐观预览。
  {
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => Promise.reject(new Error("write failed")),
      autoPlayRead: () => Promise.reject(new Error("read failed")),
    });
    await h.controller.change(true);
    assert.equal(h.playerState.ui, false);
    assert.deepEqual(h.reconciledExternal, [{ autoPlaySameGroup: false }]);
    assert.deepEqual(h.discarded, [], "failed external write must not discard undo");
    assert.equal(h.errors.length, 1);
    assert.equal(String(h.errors[0].message), "write failed");
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 0);
  }

  // B) 更晚的保存/撤销已经生效，较早的播放器回包只确认落库，不覆盖 UI。
  {
    const writePending = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => writePending.promise,
    });
    assert.equal(h.controller.hasUserAction(), false);
    const run = h.controller.change(true);
    await tick();
    assert.equal(h.controller.hasUserAction(), true);
    const order = h.confirmation.nextWriteOrder();
    h.confirmation.rememberConfirmedFields(runtimeBase, ["autoPlaySameGroup"], order);
    h.controller.applyCommitted(false, order);
    writePending.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await run;
    await tick();
    assert.equal(h.playerState.ui, false);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), order);
    assert.deepEqual(h.confirmedExternal, [
      { patch: { autoPlaySameGroup: true }, order: 1 },
    ]);
  }

  // C) 非 Tauri 预览：只同步界面，不发起写入、不伪造确认。
  {
    const h = makeRuntimeRegressionHarness(runtimeBase, { isTauri: () => false });
    await h.controller.change(true);
    assert.equal(h.playerState.ui, true);
    assert.equal(h.writeCalls.length, 0);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.controller.hasUserAction(), true);
  }
});

test("R-03 播放器失败回读晚到：保留读取期间新确认，不覆盖设置页同键新草稿", async () => {
  const readPending = deferred();
  const h = makeRuntimeRegressionHarness(
    { ...runtimeBase, autoPlaySameGroup: true },
    {
      autoPlayWrite: () => Promise.reject(new Error("player write failed")),
      autoPlayRead: () => readPending.promise,
    },
  );
  const run = h.controller.change(false);
  await tick();
  await tick();
  assert.equal(h.getForm().autoPlaySameGroup, false);
  assert.equal(h.readCalls.length, 1);

  // 设置页用户把同一键改回 true：这是必须保留的真实新草稿（来源 form）。
  h.flow.patchForm({ autoPlaySameGroup: true });
  // 失败回读在途时另一入口确认 false（顺序 2）：旧读结果与失败写入旧水位都不能覆盖它。
  h.confirmation.rememberConfirmedField("autoPlaySameGroup", false, 2);
  readPending.resolve({ ...runtimeBase, autoPlaySameGroup: true });
  await run;
  await tick();
  assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
  assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 2);
  assert.equal(h.playerState.ui, false);
  assert.deepEqual(h.reconciledExternal, [{ autoPlaySameGroup: false }]);
  assert.equal(h.getForm().autoPlaySameGroup, true, "user draft on same key must remain");
  assert.equal(h.getBaseline().autoPlaySameGroup, false);
  assert.equal(h.errors.length, 1);
});

test("R-03 慢播放器写入挂载读到旧值后成功补齐，后改草稿与更晚预览受保护，多次切换最后一次生效", async () => {
  // A) 播放器慢写先开始，设置页随后挂载并读到旧值；写入成功后表单/基线补齐为新值。
  {
    const writePending = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false,
      autoPlayWrite: () => writePending.promise,
    });
    const changeRun = h.controller.change(true);
    await tick();
    assert.equal(h.writeCalls.length, 1);
    h.setSettingsMounted(true);
    const loaded = await h.loadSettingsPage();
    assert.equal(loaded.autoPlaySameGroup, false);
    assert.equal(h.getForm().autoPlaySameGroup, false);

    writePending.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await changeRun;
    await tick();
    // confirmExternal 安全补齐新挂载设置页，不再永久停留在挂载时的旧值。
    assert.equal(h.getForm().autoPlaySameGroup, true);
    assert.equal(h.getBaseline().autoPlaySameGroup, true);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
    assert.equal(h.playerState.ui, true);
    assert.deepEqual(h.confirmation.snapshotConfirmed(["autoPlaySameGroup"]), {
      autoPlaySameGroup: true,
    });
  }

  // B) 挂载后用户先改同键草稿，慢写成功只更新持久基线，不清空草稿。
  {
    const writePending = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false,
      autoPlayWrite: () => writePending.promise,
    });
    const changeRun = h.controller.change(true);
    await tick();
    h.setSettingsMounted(true);
    await h.loadSettingsPage();
    h.flow.patchForm({ autoPlaySameGroup: false });
    writePending.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await changeRun;
    await tick();
    assert.equal(h.getForm().autoPlaySameGroup, false, "user draft must survive slow success");
    assert.equal(h.getBaseline().autoPlaySameGroup, true);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(
      hasPendingSettingsDraft({
        loadFailed: false,
        form: h.getForm(),
        baseline: h.getBaseline(),
      }),
      true,
    );
  }

  // C) 同一时间相同键连续切换多次（慢写串行）：最终以最后一次写入为准，较早成功不覆盖。
  {
    const writes = [deferred(), deferred(), deferred()];
    let writeIndex = 0;
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false,
      autoPlayWrite: () => writes[writeIndex++].promise,
    });
    const p1 = h.controller.change(true);
    await tick();
    const p2 = h.controller.change(false);
    await tick();
    const p3 = h.controller.change(true);
    await tick();
    h.setSettingsMounted(true);
    await h.loadSettingsPage();
    assert.equal(h.getForm().autoPlaySameGroup, false);

    writes[0].resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await p1;
    await tick();
    await tick();
    assert.equal(h.writeCalls.length, 2);
    assert.equal(h.getForm().autoPlaySameGroup, false);

    writes[1].resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: false },
      proxyRevision: 3,
    });
    await p2;
    await tick();
    await tick();
    assert.equal(h.writeCalls.length, 3);
    assert.equal(h.getForm().autoPlaySameGroup, false);

    writes[2].resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await p3;
    await tick();
    assert.equal(h.getForm().autoPlaySameGroup, true);
    assert.equal(h.getBaseline().autoPlaySameGroup, true);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 3);
    assert.equal(h.playerState.ui, true);
  }

  // D) 加载期间到达的播放器预览写入 journal，挂载回包旧值不能覆盖更晚预览；失败后权威回读纠正。
  {
    const loadRead = deferred();
    const writePending = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false,
      autoPlayWrite: () => writePending.promise,
      autoPlayRead: () =>
        Promise.resolve({ ...runtimeBase, autoPlaySameGroup: false }),
    });
    h.resetFormForMount();
    h.setSettingsMounted(true);
    const loadRun = h.loadSettingsPage(() => loadRead.promise);
    const changeRun = h.controller.change(true);
    await tick();
    assert.equal(h.getForm(), null);
    loadRead.resolve({ ...runtimeBase, autoPlaySameGroup: false });
    const loaded = await loadRun;
    assert.equal(loaded.autoPlaySameGroup, true, "pending external preview survives old mount read");
    assert.equal(h.getForm().autoPlaySameGroup, true);
    assert.equal(h.getBaseline().autoPlaySameGroup, true);

    writePending.reject(new Error("slow player write failed"));
    await changeRun;
    await tick();
    assert.equal(h.getForm().autoPlaySameGroup, false);
    assert.equal(h.getBaseline().autoPlaySameGroup, false);
    assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), false);
    assert.equal(h.errors.length, 1);
  }
});

test("R-03 顶栏慢写成功补齐挂载设置页，快速同键多次写入与失败回读最终一致", async () => {
  // A) 顶栏慢写成功（设置页挂载时未收到同步预览，读到旧值）：成功补齐表单/基线。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    const pending = deferred();
    h.setWriteImpl(() => pending.promise);
    h.intents.mark("theme");
    h.persist({ theme: "dark" }, 1);
    assert.equal(h.getForm().theme, "light");
    pending.resolve({ ...initial, theme: "dark" });
    await tick();
    await tick();
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.getBaseline().theme, "dark");
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
  }

  // B) 挂载后用户新改同键草稿：慢写成功只更新基线，草稿保留。
  {
    const initial = { ...preferenceBase };
    const h = makeR03Harness(initial);
    const pending = deferred();
    h.setWriteImpl(() => pending.promise);
    h.intents.mark("theme");
    h.persist({ theme: "dark" }, 1);
    h.flow.patchForm({ theme: "system" });
    pending.resolve({ ...initial, theme: "dark" });
    await tick();
    await tick();
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getBaseline().theme, "dark");
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(
      hasPendingSettingsDraft({
        loadFailed: false,
        form: h.getForm(),
        baseline: h.getBaseline(),
      }),
      true,
    );
  }

  // C) 同一时间同键快速切两次：旧成功不覆盖更晚预览，最后一次成功生效。
  {
    const initial = { ...preferenceBase, theme: "system" };
    const h = makeR03Harness(initial);
    const write1 = deferred();
    const write2 = deferred();
    let count = 0;
    h.setWriteImpl(() => {
      count += 1;
      return count === 1 ? write1.promise : write2.promise;
    });
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "dark" });
    h.persist({ theme: "dark" }, 1);
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "light" });
    h.persist({ theme: "light" }, 2);
    assert.equal(h.getForm().theme, "light");

    write1.resolve({ ...initial, theme: "dark" });
    await tick();
    await tick();
    assert.equal(h.getForm().theme, "light", "older success must keep later preview");
    assert.equal(h.getBaseline().theme, "light");

    write2.resolve({ ...initial, theme: "light" });
    await tick();
    await tick();
    assert.equal(h.getForm().theme, "light");
    assert.equal(h.getBaseline().theme, "light");
    assert.equal(h.confirmation.getConfirmedField("theme"), "light");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
  }

  // D) 旧成功落库、后一预览失败：权威回读纠正表单/基线到最后成功值。
  {
    const initial = { ...preferenceBase, theme: "system" };
    const h = makeR03Harness(initial);
    const write1 = deferred();
    const write2 = deferred();
    const read2 = deferred();
    let count = 0;
    h.setWriteImpl(() => {
      count += 1;
      return count === 1 ? write1.promise : write2.promise;
    });
    h.setReadImpl(() => read2.promise);
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "dark" });
    h.persist({ theme: "dark" }, 1);
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "light" });
    h.persist({ theme: "light" }, 2);

    write1.resolve({ ...initial, theme: "dark" });
    await tick();
    await tick();
    const failure = new Error("second theme failed");
    write2.reject(failure);
    await tick();
    await tick();
    read2.resolve({ ...initial, theme: "dark" });
    await tick();
    await tick();
    assert.equal(h.getForm().theme, "dark");
    assert.equal(h.getBaseline().theme, "dark");
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.errors, [failure]);
  }
});

test("R-03 顶栏慢写先确认、随后同键表单保存成功：基线为保存结果且无假脏，撤销回到 dark", async () => {
  const initial = { ...preferenceBase };
  const h = makeR03Harness(initial);
  const writePending = deferred();
  const updatePending = deferred();
  h.setWriteImpl(() => writePending.promise);

  // 顶栏深色慢写已排队（写入顺序 1）；用户在表单选跟随系统并离页保存（写入顺序 2）。
  h.intents.mark("theme");
  h.flow.syncExternal({ theme: "dark" });
  h.persist({ theme: "dark" }, 1);
  h.flow.patchForm({ theme: "system" });
  h.updateQueue.push(updatePending);
  const saveRun = h.flow.save();

  // 顶栏写入 1 先成功回调（此时保存 2 仍在途，beginSave 已清空日志）。
  writePending.resolve({ ...initial, theme: "dark" });
  await tick();
  await tick();
  assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);

  // 保存 2 随后成功落库 system。
  updatePending.resolve({
    settings: { ...initial, theme: "system" },
    proxyRevision: 3,
    previousSettings: { ...initial, theme: "dark" },
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.equal(h.getForm().theme, "system");
  assert.equal(h.getBaseline().theme, "system");
  assert.equal(h.confirmation.getConfirmedField("theme"), "system");
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
  assert.deepEqual(result.undo?.before, { theme: "dark" });
  assert.equal(result.undo?.count, 1);
  assert.equal(
    hasPendingSettingsDraft({
      loadFailed: false,
      form: h.getForm(),
      baseline: h.getBaseline(),
    }),
    false,
  );
  assert.deepEqual(h.confirmed, [{ theme: "dark" }]);
  assert.deepEqual(h.errors, []);
});

test("N-01 撤销先发，播放器后改，分配顺序前后及失败回读期间都保护最后一次操作", async () => {
  for (const phase of ["queued", "writing", "written", "failed", "reading"]) {
    const write = deferred(), read = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false, autoPlayWrite: () => write.promise, autoPlayRead: () => read.promise,
    });
    const undoOrder = h.confirmation.nextWriteOrder();
    const run = h.controller.change(true);
    const error = new Error("player failed");
    if (phase !== "queued") await tick();
    if (phase === "written") {
      write.resolve({ settings: { ...runtimeBase, autoPlaySameGroup: true } });
      await run;
    } else if (phase === "reading") {
      write.reject(error);
      await tick();
    }
    h.controller.applyCommitted(false, undoOrder);
    assert.equal(h.playerState.ui, true, phase);
    if (phase === "failed" || phase === "reading") {
      if (phase === "failed") write.reject(error);
      read.resolve(runtimeBase);
      await run;
      assert.deepEqual(h.errors, [error], phase);
      assert.equal(h.playerState.ui, false, phase);
    } else {
      write.resolve({ settings: { ...runtimeBase, autoPlaySameGroup: true } });
      await run;
      assert.equal(h.playerState.ui, true, phase);
      assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), true);
      assert.ok(!h.playerState.history.includes(false), "no flicker");
    }
  }
});

test("M-01 播放器失败回读时，无关保存或撤销不吞错误，后来同键提交仍取代旧操作", async () => {
  for (const sameKey of [false, true]) {
    for (const readFails of [false, true]) {
      const read = deferred();
      const failure = new Error("player write failed");
      const h = makeRuntimeRegressionHarness(runtimeBase, {
        autoPlayWrite: async () => { throw failure; },
        autoPlayRead: () => read.promise,
      });
      const pending = h.controller.change(true);
      await tick();
      assert.equal(h.readCalls.length, 1);
      const order = h.confirmation.nextWriteOrder();
      const patch = sameKey ? { autoPlaySameGroup: true } : { monitorIntervalSec: 60 };
      const saved = { ...runtimeBase, ...patch };
      h.confirmation.rememberConfirmedFields(saved, Object.keys(patch), order);
      h.controller.applyCommitted(saved.autoPlaySameGroup, order);
      if (readFails) read.reject(new Error("recovery failed"));
      else read.resolve(runtimeBase);
      await pending;
      assert.deepEqual(h.errors, sameKey ? [] : [failure]);
      assert.equal(h.playerState.ui, saved.autoPlaySameGroup);
      assert.equal(h.confirmation.getConfirmedField("autoPlaySameGroup"), saved.autoPlaySameGroup);
      assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), saved.monitorIntervalSec);
      assert.deepEqual(h.reconciledExternal, sameKey ? [] : [{ autoPlaySameGroup: false }]);
    }
  }
});

test("M-02 已被取代的即时失败回读不得抬高确认顺序或遮盖新读取，无论谁先返回", async () => {
  for (const [key, next] of [["preventSleep", true], ["closeAction", "quit"]]) {
    for (const staleFirst of [true, false]) {
      const confirmation = createSettingsConfirmationTracker();
      confirmation.applyRead(preferenceBase, confirmation.beginRead());
      const stale = deferred();
      const synced = [], errors = [];
      let reads = 0;
      const save = createImmediatePreferenceWriter({
        confirmation,
        write: async () => { throw new Error("failed"); },
        readSettings: async () => {
          if (++reads !== 1) throw new Error("read failed");
          return stale.promise;
        },
        sync: patch => synced.push(patch),
        reconcile: () => {},
        onError: error => errors.push(error),
      });
      const first = save(key, next, preferenceBase[key]);
      await tick();
      await save(key, preferenceBase[key], preferenceBase[key]);
      const token = confirmation.beginRead();
      const applyFresh = () => {
        const loaded = confirmation.applyRead({ ...preferenceBase, [key]: next }, token);
        assert.equal(loaded[key], next);
      };
      if (!staleFirst) applyFresh();
      stale.resolve(preferenceBase);
      await first;
      assert.equal(confirmation.getConfirmedOrder(key), 0);
      if (staleFirst) applyFresh();
      assert.equal(confirmation.getConfirmedField(key), next);
      assert.equal(errors.length, 1);
      assert.deepEqual(synced, [{ [key]: preferenceBase[key] }]);
    }
  }
});

test("N-02 即时偏好写读双败按键回滚，保留其他草稿与原确认顺序", async () => {
  const h = makeR03Harness(preferenceBase);
  const errors = [];
  const save = createImmediatePreferenceWriter({
    confirmation: h.confirmation,
    write: async () => { throw new Error("write failed"); },
    readSettings: async () => { throw new Error("unavailable"); },
    sync: h.flow.syncExternal,
    reconcile: h.flow.reconcileExternal,
    onError: error => errors.push(error),
  });
  h.flow.patchForm({ notifyEnabled: false });
  const writes = [["preventSleep", true], ["closeAction", "quit"]].map(([key, next]) => {
    const before = h.getBaseline()[key];
    h.flow.patchForm({ [key]: next });
    return save(key, next, before);
  });
  await Promise.all(writes);
  assert.equal(errors.length, 2);
  assert.deepEqual(h.getBaseline(), preferenceBase);
  assert.deepEqual(h.getForm(), { ...preferenceBase, notifyEnabled: false });
  assert.equal(h.confirmation.getConfirmedOrder("closeAction"), 0);
  assert.equal(h.confirmation.getConfirmedOrder("preventSleep"), 0);
});

test("N-02 同值再次点击受写序保护，旧回读不能覆盖新预览，双败退回前一笔成功值", async () => {
  const h = makeR03Harness(preferenceBase);
  const firstRead = deferred(), thirdWrite = deferred();
  const writes = [deferred(), deferred(), thirdWrite];
  let position = 0, reads = 0;
  const errors = [];
  const save = createImmediatePreferenceWriter({
    confirmation: h.confirmation,
    write: () => writes[position++].promise,
    readSettings: () => ++reads === 1 ? firstRead.promise : Promise.reject(new Error("read failed")),
    sync: h.flow.syncExternal,
    reconcile: h.flow.reconcileExternal,
    onError: error => errors.push(error),
  });
  const click = value => {
    h.flow.patchForm({ preventSleep: value });
    return save("preventSleep", value, h.getBaseline().preventSleep);
  };
  const first = click(true);
  writes[0].reject(new Error("first failed"));
  await tick();
  const second = click(false), third = click(true);
  writes[1].resolve(preferenceBase);
  await second;
  firstRead.resolve(preferenceBase);
  await first;
  assert.equal(h.getForm().preventSleep, true);
  assert.equal(h.confirmation.getConfirmedOrder("preventSleep"), 2);
  thirdWrite.reject(new Error("third failed"));
  await third;
  assert.equal(h.getForm().preventSleep, false);
  assert.equal(h.getBaseline().preventSleep, false);
  assert.equal(h.confirmation.getConfirmedOrder("preventSleep"), 2);
  assert.equal(errors.length, 1);
});

test("N-02 即时写入确认后补齐新挂载设置，失败时真实回读优先于旧基线", async () => {
  const first = deferred();
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(preferenceBase, confirmation.beginRead());
  let current = makeR03Harness(preferenceBase);
  let errors = 0;
  const save = createImmediatePreferenceWriter({
    confirmation,
    write: ({ closeAction }) => closeAction ? first.promise : Promise.reject(new Error("failed")),
    readSettings: async () => ({ ...preferenceBase, preventSleep: true }),
    sync: patch => current.flow.syncExternal(patch),
    reconcile: patch => current.flow.reconcileExternal(patch),
    onError: () => { errors++; },
  });
  const pending = save("closeAction", "quit", "tray");
  current = makeR03Harness(preferenceBase);
  current.flow.patchForm({ notifyEnabled: false });
  first.resolve({ ...preferenceBase, closeAction: "quit" });
  await pending;
  assert.equal(current.getForm().closeAction, "quit");
  assert.equal(current.getBaseline().closeAction, "quit");
  await save("preventSleep", true, false);
  assert.equal(errors, 1);
  assert.equal(current.getForm().preventSleep, true);
  assert.equal(current.getBaseline().preventSleep, true);
  assert.equal(current.getForm().notifyEnabled, false);
  assert.equal(confirmation.getConfirmedOrder("preventSleep"), 2);
});

test("C-01 顶栏 A 成功、B 失败、表单 C 保存时，旧确认不能覆盖 C 的基线或撤销前值", async () => {
  for (const timing of ["read-first", "save-first", "read-failed", "read-failed-last"]) {
    const h = makeR03Harness(preferenceBase);
    const a = deferred(), b = deferred(), c = deferred(), read = deferred();
    h.setWriteImpl(({ theme }) => theme === "dark" ? a.promise : b.promise);
    h.setReadImpl(() => read.promise);
    for (const theme of ["dark", "light"]) {
      h.intents.mark("theme");
      h.flow.syncExternal({ theme });
      h.persist({ theme });
    }
    h.flow.patchForm({ theme: "system" });
    h.updateQueue.push(c);
    const save = h.flow.save({ quiet: true });
    const previousSettings = { ...preferenceBase, theme: "dark" };
    a.resolve(previousSettings);
    await tick();
    b.reject(new Error("B failed"));
    await tick();
    const settleRead = async () => {
      if (timing.startsWith("read-failed")) read.reject(new Error("read failed"));
      else read.resolve(previousSettings);
      await tick();
    };
    const readFirst = timing === "read-first" || timing === "read-failed";
    if (readFirst) await settleRead();
    c.resolve({ settings: { ...preferenceBase, theme: "system" }, previousSettings, proxyRevision: 3 });
    const result = await save;
    if (!readFirst) await settleRead();
    assert.equal(result.ok, true, timing);
    assert.equal(result.hasPendingDraft, false, timing);
    assert.deepEqual(result.undo.before, { theme: "dark" }, timing);
    assert.equal(h.getBaseline().theme, "system", timing);
    assert.equal(h.getForm().theme, "system", timing);
    assert.equal(h.confirmation.getConfirmedField("theme"), "system", timing);
    assert.equal(h.errors.length, 1);
  }
});

test("F-1 主题和语言分别写入：先失败的慢回读不污染另一键双败回退或无关设置", async () => {
  for (const [first, second] of [["theme", "language"], ["language", "theme"]]) {
    const read = deferred();
    const next = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: (patch) => first in patch ? Promise.reject(new Error(first)) : next.promise,
      readSettings: ({ reads }) => reads === 1 ? read.promise : Promise.reject(new Error(second)),
    });
    const changes = { theme: "dark", language: "en-US" };
    h.intents.mark(first);
    h.persistence.persist({ [first]: changes[first] });
    await tick();
    assert.equal(h.state.reads, 1);
    h.intents.mark(second);
    h.persistence.persist({ [second]: changes[second] });
    const fresh = { ...preferenceBase, [second]: "system", monitorIntervalSec: 90 };
    h.confirmation.applyRead(fresh, h.confirmation.beginRead());
    read.resolve(preferenceBase);
    await tick();
    assert.equal(h.confirmation.getConfirmedField(second), "system");
    assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 90);
    next.reject(new Error(second));
    await tick();
    assert.deepEqual(h.state.authoritative, [
      { patch: { [first]: preferenceBase[first] }, info: { fallback: false } },
      { patch: { [second]: "system" }, info: { fallback: true } },
    ]);
    assert.equal(h.confirmation.getConfirmedOrder(second), 0);
    assert.equal(h.state.errors.length, 2);
  }
});

test("F-1 单键和联合失败回读都不能抢先初始化启动读取中的其他键", async () => {
  for (const patch of [{ language: "en-US" }, { language: "en-US", theme: "dark" }]) {
    const h = makePersistenceHarness(null, { readSettings: async () => preferenceBase });
    const startup = h.confirmation.beginRead();
    h.persistence.persist(patch);
    await tick();
    assert.equal(h.confirmation.getConfirmedOrder("monitorIntervalSec"), -1);
    assert.equal(h.confirmation.getConfirmedOrder("theme"), "theme" in patch ? 1 : -1);
    const loaded = h.confirmation.applyRead(
      { ...preferenceBase, theme: "system", monitorIntervalSec: 90 }, startup,
    );
    assert.equal(loaded.monitorIntervalSec, 90);
    assert.equal(loaded.theme, "theme" in patch ? "light" : "system");
    assert.equal(h.state.errors.length, 1);
  }
});

test("F-2 回读返回空值、缺字段、类型错误或抛错时恢复已确认值，不虚增确认顺序", async () => {
  for (const raw of [undefined, null, 0, [], {}, { theme: false }, { theme: "invalid" },
    { get theme() { throw new Error("unreadable"); } }]) {
    const h = makePersistenceHarness(preferenceBase, { readSettings: async () => raw });
    h.persistence.persist({ theme: "dark" });
    await tick();
    assert.equal(h.state.errors.length, 1);
    assert.deepEqual(h.state.authoritative, [
      { patch: { theme: "light" }, info: { fallback: true } },
    ]);
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
  }
});

test("F-3 即时设置和播放器回读仅更新各自字段，读取时不会触碰无关注入值", async () => {
  const player = makeRuntimeRegressionHarness(runtimeBase, {
    autoPlayWrite: async () => { throw new Error("player"); },
    autoPlayRead: async () => ({ ...runtimeBase, theme: "dark", autoPlaySameGroup: true }),
  });
  await player.controller.change(true);
  assert.equal(player.playerState.ui, true);
  assert.equal(player.confirmation.getConfirmedField("theme"), "light");
  const synced = [];
  const save = createImmediatePreferenceWriter({
    confirmation: player.confirmation,
    write: async () => { throw new Error("immediate"); },
    readSettings: async () => ({ ...runtimeBase, theme: "dark", preventSleep: true }),
    sync: (patch) => synced.push(patch),
    reconcile: () => {},
    onError: () => {},
  });
  await save("closeAction", "quit", "tray");
  assert.deepEqual(synced, [{ closeAction: "tray" }]);
  assert.equal(player.confirmation.getConfirmedField("preventSleep"), false);
  assert.equal(player.confirmation.getConfirmedField("theme"), "light");
  assert.equal(player.confirmation.getConfirmedField("autoPlaySameGroup"), true);
});

test("F-3 播放器写读双败使用等待期间更新的确认值，保留草稿和写入顺序", async () => {
  const read = deferred();
  const h = makeRuntimeRegressionHarness(runtimeBase, {
    autoPlayWrite: async () => { throw new Error("write failed"); },
    autoPlayRead: () => read.promise,
  });
  const pending = h.controller.change(true);
  await tick();
  assert.equal(h.readCalls.length, 1);
  h.flow.patchForm({ monitorIntervalSec: 65 });
  h.confirmation.applyRead({ ...runtimeBase, autoPlaySameGroup: true }, h.confirmation.beginRead());
  read.reject(new Error("read failed"));
  await pending;
  assert.equal(h.playerState.ui, true);
  assert.equal(h.getBaseline().autoPlaySameGroup, true);
  assert.equal(h.getForm().monitorIntervalSec, 65);
  assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 0);
  assert.equal(h.errors.length, 1);
});

test("F-3 设置加载在卸载或重载后停止，包括迟到成功、失败及尚未发起的读", async () => {
  const c = createSettingsConfirmationTracker();
  const old = deferred(), failed = deferred();
  let current = true;
  const slow = c.readIfCurrent(() => old.promise, () => current);
  const rejected = c.readIfCurrent(() => failed.promise, () => current);
  current = false;
  assert.equal(await c.readIfCurrent(assert.fail, () => current), null);
  old.resolve(preferenceBase);
  failed.reject(new Error("stale"));
  assert.equal(await slow, null);
  assert.equal(await rejected, null);
  assert.equal(c.getConfirmedOrder("theme"), -1);
  const fresh = { ...preferenceBase, theme: "dark" };
  assert.deepEqual(await c.readIfCurrent(async () => fresh, () => true), fresh);
  assert.equal(c.getConfirmedField("theme"), "dark");
  await assert.rejects(c.readIfCurrent(async () => { throw new Error("live"); }, () => true), /live/);
});

test("F-4 已确认的新保存先于旧写失败或旧回读返回，缓存和界面均不得回退", async () => {
  for (const confirmFirst of [true, false]) {
    const write = deferred(), read = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => write.promise, readSettings: () => read.promise,
    });
    h.persistence.persist({ theme: "dark" });
    const confirm = () => h.confirmation.rememberConfirmedField(
      "theme", "system", h.confirmation.nextWriteOrder(),
    );
    if (confirmFirst) confirm();
    write.reject(new Error("failed"));
    await tick();
    if (!confirmFirst) confirm();
    read.resolve(preferenceBase);
    await tick();
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.state.authoritative, []);
    assert.equal(h.state.errors.length, 1);
  }
});

test("F-4 纯读取逐键按发起先后合并，空缓存和已加载缓存两种返回顺序均一致", () => {
  for (const initial of [null, preferenceBase]) {
    for (const reversed of [true, false]) {
      const { confirmation: c } = makePersistenceHarness(initial);
      const old = c.beginRead(), recent = c.beginRead();
      const fresh = { ...preferenceBase, theme: "system", monitorIntervalSec: 90 };
      if (!reversed) c.applyRead(preferenceBase, old);
      assert.deepEqual(c.applyRead(fresh, recent), fresh);
      if (reversed) assert.deepEqual(c.applyRead(preferenceBase, old), fresh);
      assert.equal(c.getConfirmedField("theme"), "system");
      assert.equal(c.getConfirmedOrder("theme"), 0);
    }
  }
});

test("L-1 新读先于失败回读完成，迟到的旧写不能覆盖新读，其他键及后续写仍生效", () => {
  const c = createSettingsConfirmationTracker();
  c.applyRead(preferenceBase, c.beginRead());
  const first = c.nextWriteOrder(), second = c.nextWriteOrder();
  const recovery = c.beginRead();
  c.applyRead({ ...preferenceBase, theme: "system" }, c.beginRead());
  assert.deepEqual(c.applyRead(preferenceBase, recovery, ["theme"], second), { theme: "system" });
  assert.equal(c.getConfirmedOrder("theme"), 0, "纯读没有确认写入");
  c.rememberConfirmedFields({ ...preferenceBase, theme: "dark", language: "en-US" },
    ["theme", "language"], first);
  assert.equal(c.getConfirmedField("theme"), "system");
  assert.equal(c.getConfirmedField("language"), "en-US");
  assert.equal(c.getConfirmedOrder("theme"), 0);
  const late = c.applyRead(preferenceBase, c.beginRead(), ["theme"], first);
  assert.equal(late.theme, "system", "更早的失败回读同样过期");
  c.rememberConfirmedField("theme", "light", c.nextWriteOrder());
  assert.equal(c.getConfirmedField("theme"), "light");
  assert.equal(c.getConfirmedOrder("theme"), 3);
});

test("L-1 非串行旧成功不能让顶栏、表单或通知快照恢复先前的主题", async () => {
  const old = deferred(), recovery = deferred();
  const h = makePersistenceHarness(preferenceBase, {
    writePreferences: ({ theme }) => theme === "dark" ? old.promise : Promise.reject(new Error("new")),
    readSettings: () => recovery.promise,
  });
  h.persistence.persist({ theme: "dark" });
  h.persistence.persist({ theme: "light" });
  await tick();
  assert.equal(h.state.reads, 1);
  h.confirmation.applyRead({ ...preferenceBase, theme: "system" }, h.confirmation.beginRead());
  recovery.resolve(preferenceBase);
  await tick();
  old.resolve({ ...preferenceBase, theme: "dark" });
  await tick();
  assert.equal(h.state.known.theme, "system");
  assert.equal(h.confirmation.getConfirmedField("theme"), "system");
  assert.deepEqual(h.state.themeSuccess, []);
  assert.deepEqual(h.state.confirmed, [{ theme: "dark" }]);
  assert.deepEqual(h.state.confirmedInfos, [{ supersededFields: ["theme"] }]);
  assert.deepEqual(h.state.accepted, []);
  assert.deepEqual(h.state.errors.map((e) => e.message), ["new"]);
  assert.equal(h.persistence.isFieldPending("theme"), false);
});

test("L-1 联合写入只有主题过期时，仍确认语言并将完整写入事实交给撤销日志", async () => {
  const old = deferred(), recovery = deferred();
  const h = makePersistenceHarness(preferenceBase, {
    writePreferences: ({ language }) => language ? old.promise : Promise.reject(new Error("new")),
    readSettings: () => recovery.promise,
  });
  const patch = { theme: "dark", language: "en-US" };
  h.persistence.persist(patch);
  h.persistence.persist({ theme: "light" });
  await tick();
  assert.equal(h.state.reads, 1);
  h.confirmation.applyRead({ ...preferenceBase, theme: "system" }, h.confirmation.beginRead());
  recovery.resolve(preferenceBase);
  await tick();
  old.resolve({ ...preferenceBase, ...patch });
  await tick();
  assert.deepEqual(h.state.confirmed, [patch]);
  assert.deepEqual(h.state.confirmedInfos, [{ supersededFields: ["theme"] }]);
  assert.deepEqual(h.state.accepted, [{ ...preferenceBase, theme: "system", language: "en-US" }]);
  assert.deepEqual(h.state.themeSuccess, []);
  assert.deepEqual(h.state.languageSuccess, [
    { language: "en-US", intentAtRequest: 0, intentUnchanged: true },
  ]);
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
  assert.equal(h.confirmation.getConfirmedOrder("language"), 1);
});

test("F-L1-1 顶栏单键和联合写入晚到，未改的通知、主题按并发读取和确认合并", async () => {
  for (const combined of [false, true]) {
    const old = deferred(), recovery = deferred();
    const base = { ...preferenceBase, notifyError: true };
    const h = makePersistenceHarness(base, {
      writePreferences: ({ language }) => language ? old.promise :
        combined ? Promise.reject(new Error("theme")) : Promise.resolve({ ...base, theme: "dark" }),
      readSettings: () => recovery.promise,
    });
    h.persistence.persist(combined ? { theme: "dark", language: "en-US" } : { language: "en-US" });
    h.persistence.persist({ theme: combined ? "light" : "dark" });
    await tick();
    if (combined) {
      assert.equal(h.state.reads, 1);
      h.state.known = h.confirmation.applyRead(
        { ...base, theme: "system", notifyEnabled: false, notifyError: false },
        h.confirmation.beginRead(),
      );
      recovery.resolve(base);
      await tick();
    }
    const latest = { ...h.state.known, language: "en-US" };
    const late = { ...base, language: "en-US", theme: combined ? "dark" : "light" };
    old.resolve(Object.freeze(late));
    await tick();
    assert.deepEqual(h.state.accepted.at(-1), latest);
    assert.deepEqual(h.state.known, latest);
    assert.deepEqual(h.confirmation.snapshotConfirmed(Object.keys(base)), latest);
    assert.equal(h.confirmation.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(h.state.languageSuccess.length, 1);
  }
});

test("F-L1-1 新写回包可带来未改字段的新值，旧缓存不得反向覆盖它", async () => {
  const saved = { ...preferenceBase, language: "en-US", notifyEnabled: false };
  const h = makePersistenceHarness(preferenceBase, { writePreferences: async () => saved });
  h.persistence.persist({ language: "en-US" });
  await tick();
  assert.deepEqual(h.state.accepted, [saved]);
  assert.equal(h.confirmation.getConfirmedOrder("notifyEnabled"), 0);
});

function recoverAfterNewRead(c, field, value) {
  const order = c.nextWriteOrder();
  const token = c.beginRead();
  const fresh = { ...runtimeBase, [field]: value };
  c.applyRead(fresh, c.beginRead());
  c.applyRead(runtimeBase, token, [field], order);
  assert.equal(c.getConfirmedOrder(field), 0);
  assert.equal(c.getConfirmedField(field), value);
}

test("F-L1-2 即时设置迟到成功不再回填，当前写入的失败恢复仍同步新读值", async () => {
  for (const failure of [false, true]) {
    const c = createSettingsConfirmationTracker(), old = deferred(), read = deferred();
    c.applyRead(runtimeBase, c.beginRead());
    const synced = [], reconciled = [], errors = [];
    const writer = createImmediatePreferenceWriter({
      confirmation: c, write: () => old.promise, readSettings: () => read.promise,
      sync: (patch) => synced.push(patch),
      reconcile: (patch) => reconciled.push(patch),
      onError: (e) => errors.push(e),
    });
    const first = writer("closeAction", "quit", "tray");
    if (failure) {
      old.reject(new Error("failed"));
      await tick();
      c.applyRead(runtimeBase, c.beginRead());
      read.resolve({ ...runtimeBase, closeAction: "quit" });
    } else {
      recoverAfterNewRead(c, "closeAction", "tray");
      old.resolve({ ...runtimeBase, closeAction: "quit" });
    }
    await first;
    assert.deepEqual(synced, failure ? [{ closeAction: "tray" }] : []);
    assert.deepEqual(reconciled, failure ? [] : [{ closeAction: "tray" }]);
    assert.equal(errors.length, failure ? 1 : 0);
    assert.equal(c.getConfirmedOrder("closeAction"), 0);
  }
});

test("F-L1-2 播放器过期成功只记写入事实，纠正旧预览，保护后续草稿和更新点击", async () => {
  for (const mode of ["restore", "draft", "click"]) {
    const first = deferred(), second = deferred();
    let count = 0;
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => ++count === 1 ? first.promise : second.promise,
    });
    const run = h.controller.change(true);
    await tick();
    recoverAfterNewRead(h.confirmation, "autoPlaySameGroup", false);
    if (mode === "draft") h.flow.patchForm({ autoPlaySameGroup: true });
    const newer = mode === "click" ? h.controller.change(true) : null;
    first.resolve({ settings: { ...runtimeBase, autoPlaySameGroup: true } });
    await run;
    assert.equal(h.playerState.ui, mode === "click");
    assert.equal(h.getForm().autoPlaySameGroup, mode !== "restore");
    assert.equal(h.getBaseline().autoPlaySameGroup, mode === "click");
    assert.deepEqual(h.confirmedExternal, [{ patch: { autoPlaySameGroup: true }, order: 1 }]);
    assert.deepEqual(h.discarded, [{ keys: ["autoPlaySameGroup"], order: 1 }]);
    h.controller.applyCommitted(true, 1);
    assert.equal(h.playerState.ui, mode === "click");
    if (newer) {
      second.resolve({ settings: { ...runtimeBase, autoPlaySameGroup: true } });
      await newer;
      assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 3);
    }
  }
});

test("F-L2-1 失败回读必须明确给出字段数组，在访问对象前拒绝非法范围", () => {
  for (const fields of [undefined, null, false, "", new Set(["theme"])]) {
    const c = createSettingsConfirmationTracker();
    let accessed = false;
    const raw = { get theme() { accessed = true; return "dark"; }, monitorIntervalSec: 999 };
    assert.throws(() => c.applyRead(raw, c.beginRead(), fields, 1), TypeError);
    assert.equal(accessed, false);
    assert.equal(c.getConfirmedOrder("theme"), -1);
    assert.equal(c.getConfirmedOrder("monitorIntervalSec"), -1);
    assert.deepEqual(c.applyRead(raw, c.beginRead(), [], 1), {});
    assert.equal(accessed, false);
    assert.deepEqual(c.applyRead(preferenceBase, c.beginRead()), preferenceBase);
  }
});

test("L-2 局部读取跳过缺键和继承键，失败回读要求全部目标键合法且自有", () => {
  const c = createSettingsConfirmationTracker();
  const inherited = Object.create({ get theme() { throw new Error("inherited"); } });
  inherited.language = "en-US";
  assert.deepEqual(c.applyRead({}, c.beginRead(), ["monitorIntervalSec"]), {});
  assert.equal(c.getConfirmedOrder("monitorIntervalSec"), -1);
  assert.deepEqual(c.applyRead(inherited, c.beginRead(), ["theme", "language"]), { language: "en-US" });
  assert.equal(c.getConfirmedOrder("theme"), -1);
  const partial = Object.assign(Object.create({ theme: "dark" }), { language: "system" });
  assert.throws(() => c.applyRead(partial, c.beginRead(), ["language", "theme"], 1), TypeError);
  assert.equal(c.getConfirmedField("language"), "en-US");
  assert.equal(c.getConfirmedOrder("language"), 0);
  assert.equal(c.getConfirmedOrder("theme"), -1);
  assert.throws(() => c.applyRead(preferenceBase, c.beginRead(), ["monitorIntervalSec"], 1), TypeError);
  assert.deepEqual(c.applyRead(preferenceBase, c.beginRead(), ["monitorIntervalSec"]), { monitorIntervalSec: 30 });
});

test("F-4 局部读取仅返回指定键，更晚的纯读与提交各自保护，空范围不改写任何键", () => {
  const c = createSettingsConfirmationTracker();
  const full = c.beginRead(), scoped = c.beginRead();
  c.rememberConfirmedField("language", "en-US", c.nextWriteOrder());
  assert.deepEqual(c.applyRead(preferenceBase, c.beginRead(), []), {});
  const fresh = { ...preferenceBase, theme: "system" };
  assert.deepEqual(c.applyRead(fresh, scoped, ["theme", "language"]), {
    theme: "system", language: "en-US",
  });
  assert.equal(c.getConfirmedOrder("monitorIntervalSec"), -1);
  assert.deepEqual(c.applyRead(preferenceBase, full), { ...fresh, language: "en-US" });
  const unused = c.beginRead();
  c.beginRead(); // 被取消或失败的新读不能阻止有效旧读。
  assert.equal(c.applyRead(preferenceBase, unused).theme, "light");
});

test("N-04 顶栏过期回读不污染并发读取，也不改变下一次写读双败的回退值", async () => {
  for (const [field, value] of [["theme", "dark"], ["language", "en-US"]]) {
    const oldRead = deferred();
    const nextWrite = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: (patch) => patch[field] === value
        ? Promise.reject(new Error("old write failed"))
        : nextWrite.promise,
      readSettings: ({ reads }) => reads === 1
        ? oldRead.promise
        : Promise.reject(new Error("new read failed")),
    });
    h.intents.mark(field);
    h.persistence.persist({ [field]: value });
    await tick();
    assert.equal(h.state.reads, 1);
    h.intents.mark(field);
    h.persistence.persist({ [field]: preferenceBase[field] });
    // 新读取已刷新确认值，但后一次写入仍在途，不能靠写入顺序挡住旧回读。
    h.confirmation.applyRead(
      { ...preferenceBase, [field]: "system", monitorIntervalSec: 90 },
      h.confirmation.beginRead(),
    );
    oldRead.resolve(preferenceBase);
    await tick();
    assert.equal(h.persistence.isFieldPending(field), true);
    assert.equal(h.confirmation.getConfirmedField(field), "system");
    assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 90);
    assert.deepEqual(h.state.errors, []);
    assert.deepEqual(h.state.authoritative, []);
    assert.deepEqual(h.state[field + "Failure"], []);

    const failure = new Error("new write failed");
    nextWrite.reject(failure);
    await tick();
    assert.deepEqual(h.state.errors, [failure]);
    assert.deepEqual(h.state.authoritative, [
      { patch: { [field]: "system" }, info: { fallback: true } },
    ]);
    assert.equal(h.confirmation.getConfirmedOrder(field), 0);
  }
});

test("F-4 失败回读和较新的整表读同时涉及同一字段，迟到回读沿用较新确认值", async () => {
  const read = deferred();
  const h = makePersistenceHarness(preferenceBase, { readSettings: () => read.promise });
  h.persistence.persist({ language: "en-US" });
  await tick();
  assert.equal(h.state.reads, 1);
  h.confirmation.applyRead({ ...preferenceBase, language: "system" }, h.confirmation.beginRead());
  read.resolve(preferenceBase);
  await tick();
  assert.equal(h.confirmation.getConfirmedOrder("language"), 0);
  assert.equal(h.confirmation.getConfirmedField("language"), "system");
  assert.deepEqual(h.state.authoritative, [
    { patch: { language: "system" }, info: { fallback: false } },
  ]);
});

test("N-04 顶栏联合写入部分过期时，回读只修正仍有效的字段", async () => {
  const read = deferred();
  const nextWrite = deferred();
  const failure = new Error("combined write failed");
  const h = makePersistenceHarness(preferenceBase, {
    writePreferences: (patch) => patch.language ? Promise.reject(failure) : nextWrite.promise,
    readSettings: () => read.promise,
  });
  h.persistence.persist({ theme: "dark", language: "en-US" });
  await tick();
  assert.equal(h.state.reads, 1);
  h.intents.mark("theme");
  h.persistence.persist({ theme: "light" });
  const fresh = { ...preferenceBase, theme: "system", monitorIntervalSec: 90 };
  // 此处并发读不含语言，语言仍由联合回读确认。较新整表读的优先级由上一用例覆盖。
  h.confirmation.applyRead(fresh, h.confirmation.beginRead(), ["theme", "monitorIntervalSec"]);
  read.resolve({ ...preferenceBase, language: "system" });
  await tick();
  assert.equal(h.confirmation.getConfirmedField("theme"), "system");
  assert.equal(h.confirmation.getConfirmedField("monitorIntervalSec"), 90);
  assert.equal(h.confirmation.getConfirmedField("language"), "system");
  assert.equal(h.confirmation.getConfirmedOrder("language"), 1);
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
  assert.deepEqual(h.state.errors, [failure]);
  assert.deepEqual(h.state.themeFailure, []);
  assert.deepEqual(h.state.authoritative, [
    { patch: { language: "system" }, info: { fallback: false } },
  ]);
  nextWrite.resolve({ ...fresh, theme: "light", language: "system" });
  await tick();
  assert.equal(h.confirmation.getConfirmedField("theme"), "light");
});

test("N-04 顶栏写读双败保留原确认顺序，不挡住并发的有效读取", async () => {
  for (const [field, value, fresh] of [["theme", "dark", "system"], ["language", "en-US", "system"]]) {
    const h = makePersistenceHarness(preferenceBase);
    const token = h.confirmation.beginRead();
    const before = h.confirmation.getConfirmedOrder(field);
    h.persistence.persist({ [field]: value });
    await tick();
    assert.equal(h.state.errors.length, 1);
    assert.equal(h.state.authoritative[0].info.fallback, true);
    assert.equal(h.confirmation.getConfirmedOrder(field), before);
    const merged = h.confirmation.applyRead({ ...preferenceBase, [field]: fresh }, token);
    assert.equal(merged[field], fresh);
    assert.equal(h.confirmation.getConfirmedField(field), fresh);
  }
});

test("R-03 外部偏好撤销保护：预览不提前剔除，确认成功按顺序剔除，撤销执行保护在途播放器写入", async () => {
  const undo = {
    before: { theme: "light", autoPlaySameGroup: false },
    count: 2,
    writeOrder: 5,
  };
  const afterPendingAutoPlay = removePendingPreferenceUndoKeys(undo, {
    theme: null,
    language: null,
    autoPlaySameGroup: 6,
  });
  assert.deepEqual(afterPendingAutoPlay?.before, { theme: "light" });
  assert.equal(afterPendingAutoPlay?.count, 1);
  // 比撤销更早/同序的在途写入不属于“后改”，不剔除。
  assert.deepEqual(
    removePendingPreferenceUndoKeys(undo, {
      theme: null,
      language: null,
      autoPlaySameGroup: 5,
    }),
    undo,
  );
  assert.deepEqual(
    removePendingPreferenceUndoKeys(undo, {
      theme: null,
      language: null,
      autoPlaySameGroup: 4,
    }),
    undo,
  );

  // 播放器点击后写链尚未分配顺序的窗口也视为在途后改，撤销执行时剔除同键。
  {
    const writePending = deferred();
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      mounted: false,
      autoPlayWrite: () => writePending.promise,
    });
    assert.equal(h.controller.getLatestPendingOrder(), null);
    const run = h.controller.change(true);
    assert.equal(h.controller.getLatestPendingOrder(), Number.POSITIVE_INFINITY);
    const effective = removePendingPreferenceUndoKeys(undo, {
      autoPlaySameGroup: h.controller.getLatestPendingOrder(),
    });
    assert.deepEqual(effective?.before, { theme: "light" });
    await tick();
    assert.equal(h.controller.getLatestPendingOrder(), 1);
    writePending.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await run;
    await tick();
    assert.equal(h.controller.getLatestPendingOrder(), null);
  }
});

test("App 顶栏偏好/撤销接线使用协调器与撤销剔除，不禁用顶栏且不增加全量写入", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /applyUndoSettingsResult\(/);
  assert.match(app, /themeCoordinator\.changeTheme\(next, origin\)/);
  assert.match(app, /preferenceIntents\.mark\("language"\)/);
  assert.match(app, /syncExternalSettings\(\{ theme: next \}\)/);
  assert.match(app, /syncExternalSettings\(\{ language: code \}\)/);
  const syncStart = app.indexOf("const syncExternalSettings = useCallback");
  const syncEnd = app.indexOf("// 主动关闭录制文件子页", syncStart);
  assert.ok(syncStart > 0 && syncEnd > syncStart);
  const syncBody = app.slice(syncStart, syncEnd);
  assert.match(syncBody, /settingsSyncRef\.current\?\.syncExternal\(patch\)/);
  assert.doesNotMatch(syncBody, /discardUndoKeys/, "preview must not discard undo before confirmation");
  assert.match(app, /removeSettingsUndoKeys\(current, keys, order\)/);
  assert.match(app, /tabNavigatorRef\.current\?\.discardUndoKeys\(keys, order\)/);
  assert.match(app, /createPreferencePersistence\(/);
  assert.match(app, /createSettingsConfirmationTracker\(/);
  assert.match(app, /removePendingPreferenceUndoKeys\(pending, \{/);
  assert.match(app, /autoPlaySameGroup: autoPlayController\.getLatestPendingOrder\(\)/);
  assert.match(app, /preferencePersistence\.persist\(patch, seq\)/);
  assert.match(app, /settingsSyncRef\.current\?\.syncExternal\(patch\)/);
  assert.match(app, /settingsSyncRef\.current\?\.confirmExternal\(patch, order, options\)/);
  assert.match(app, /settingsSyncRef\.current\?\.confirmExternal\(patch, order, \{/);
  assert.match(app, /supersededKeys: info\?\.supersededFields/);
  assert.match(app, /settingsSyncRef\.current\?\.reconcileExternal\(patch\)/);
  assert.match(app, /applyConfirmedSettingsPreferences\(/);
  assert.match(app, /preferencePersistence\.getLatestPendingOrder\("theme"\)/);
  assert.match(app, /preferencePersistence\.getLatestPendingOrder\("language"\)/);
  assert.match(app, /settingsConfirmation\.rememberConfirmedFields\(saved, Object\.keys\(request\.patch\), writeOrder\);\s*const result = settingsConfirmation\.mergeWriteSnapshot\(saved, writeOrder, snapshotStart\);/);
  assert.match(app, /autoPlayController\.applyCommitted\(result\.autoPlaySameGroup === true, writeOrder\);\s*acceptNoticePreferences\(result\);/);
  // 启动读取在合并共享快照之前检查加载器的有效性。
  assert.match(app, /load: \(current\) => settingsConfirmation\.readIfCurrent\(settingsGet, current\),/);
  assert.match(app, /createAutoPlayPreferenceController\(/);
  assert.match(app, /syncOptimistic: \(patch\) => syncExternalSettings\(patch\)/);
  assert.match(app, /confirmExternal: \(patch, order, options\) => \{[\s\S]*?settingsSyncRef\.current\?\.confirmExternal\(patch, order, options\);/);
  assert.match(app, /reconcileExternal: \(patch\) => \{[\s\S]*?settingsSyncRef\.current\?\.reconcileExternal\(patch\);/);
  assert.match(app, /write: settingsUpdate,/);
  assert.match(app, /read: settingsGet,/);
  assert.match(app, /confirmation: settingsConfirmation,/);
  assert.match(app, /autoPlayController\.applyCommitted\(settings\.autoPlaySameGroup === true, writeOrder\)/);
  assert.match(app, /if \(!autoPlayController\.hasUserAction\(\)\) \{/);
  assert.doesNotMatch(app, /settingsGet\(\)/);
  assert.doesNotMatch(app, /rememberRead\b|mergeConfirmedIntoRead|rememberProxyRead|getMaxConfirmedOrder/);
  assert.doesNotMatch(app, /autoPlaySaveSeqRef|autoPlayWriteRef/);
  assert.match(app, /onSaveCommitted=\{\(\) => tabNavigatorRef\.current\?\.invalidatePendingUndo\?\.\(\)\}/);
  assert.match(app, /settingsConfirmation=\{settingsConfirmation\}/);
  assert.match(app, /themeCoordinator\.reconcileSavedTheme\(/);
  assert.match(app, /watchSystemTheme\(\(\) => themeCoordinator\.syncSystemTheme\(\)\)/);
  assert.doesNotMatch(app, /resolveLanguagePreferencePreference/);
  assert.doesNotMatch(app, /isLatestGlobalRequest/);
  // 顶栏仍走增量偏好写通道，不禁用按钮，也不引入整份 Settings 的全量写入。
  assert.match(app, /writePreferences: settingsPreferences,/);
  assert.match(app, /readSettings: settingsGet,/);
  assert.doesNotMatch(app, /settingsUpdate\(\{ \.\.\.[^}]*theme/);
  assert.match(app, /onClick=\{\(\) => pickLanguage\(/);
  assert.match(app, /onThemeChange=\{changeTheme\}/);

  // SettingsView 通过生产同步桥把乐观同步、成功确认与失败权威回填接到保存流程。
  const view = readFileSync(
    new URL("../src/features/settings/SettingsView.tsx", import.meta.url),
    "utf8",
  );
  assert.match(view, /onRegisterSync\?: \(sync: SettingsSyncBridge \| null\) => void;/);
  assert.match(view, /syncExternal,\s*confirmExternal: saveFlow\.confirmExternal,\s*reconcileExternal: saveFlow\.reconcileExternal,/);
  assert.match(view, /onRegisterSync\?\.\(syncBridge\)/);
  assert.match(view, /saveFlow\.discardFormDrafts\(\)/);
  assert.match(view, /const pendingExternal = journal\.snapshot\(\)\.externalWrites;/);
  assert.match(view, /const merged =\s*Object\.keys\(pendingExternal\)\.length > 0\s*\? \(\{ \.\.\.loaded, \.\.\.pendingExternal \} as Settings\)\s*: loaded;/);
  assert.match(view, /settingsConfirmation\.readIfCurrent\(settingsGet, current\)/);
  assert.match(view, /const current = \(\) => mountedRef\.current && isLatestRequestSeq\(saveSeq, seq\)/);
  assert.match(view, /const loaded = await readSettingsConfirmed\(current\);\s*if \(!loaded \|\| !current\(\)\) return;/);
  assert.match(app, /createImmediatePreferenceWriter\(\{[\s\S]*?readSettings: settingsGet,\s*sync: syncExternalSettings,/);
  assert.match(view, /return writeImmediate\(key, value, before\);/);
  assert.match(view, /load: \(\) => readSettingsConfirmed\(current\),/);
  assert.match(
    view,
    /const reloadSavedBaseline = useCallback\(async \(\) => \{[\s\S]*?const fresh = await readSettingsConfirmed\(current\);/,
  );
  assert.match(view, /onSaveCommitted: \(\) => onSaveCommittedRef\.current\?\.\(\)/);
  assert.equal(
    [...view.matchAll(/readIfCurrent\(settingsGet,/g)].length,
    1,
    "SettingsView should route real settings reads through readSettingsConfirmed",
  );
  assert.doesNotMatch(view, /settingsGet\(\)/);
  assert.doesNotMatch(view, /rememberRead\b|mergeConfirmedIntoRead|rememberProxyRead|getMaxConfirmedOrder/);
  assert.doesNotMatch(view, /rememberConfirmedField\("proxy(?:Enabled|Url|Platforms)"/);
});

test("确认快照模块无重复/失效的整表覆盖接口", () => {
  const confirmation = readFileSync(
    new URL("../src/features/settings/settingsConfirmation.ts", import.meta.url),
    "utf8",
  );
  assert.match(confirmation, /function applyRead\(settings: Settings, token: SettingsReadToken\): Settings;/);
  assert.match(confirmation, /fields: readonly K\[\],[\s\S]*?\): Partial<Pick<Settings, K>>;/);
  assert.doesNotMatch(
    confirmation,
    /rememberRead\b|mergeConfirmedIntoRead|rememberConfirmed\b|getMaxConfirmedOrder/,
  );
});

test("顶栏后来的写入会从撤销快照剔除同名字段，其余字段仍保留精确代理版本", () => {
  const previous = {
    theme: "light",
    language: "zh-CN",
    proxyEnabled: false,
    proxyUrl: "http://127.0.0.1:7890",
    proxyPlatforms: ["bilibili"],
  };
  const edited = {
    ...previous,
    theme: "dark",
    language: "en-US",
    proxyUrl: "http://127.0.0.1:8080",
  };
  const undo = buildSettingsUndo(previous, settingsChanges(previous, edited), 7);
  assert.equal(undo.count, 3);
  const afterTheme = removeSettingsUndoKeys(undo, ["theme"]);
  assert.deepEqual(afterTheme?.before, {
    language: "zh-CN",
    proxyUrl: "http://127.0.0.1:7890",
  });
  assert.equal(afterTheme?.count, 2);
  assert.equal(afterTheme?.proxyRevision, 7);
  const afterPrefs = removeSettingsUndoKeys(afterTheme, ["language"]);
  assert.deepEqual(afterPrefs, {
    before: { proxyUrl: "http://127.0.0.1:7890" },
    count: 1,
    proxyRevision: 7,
  });
  const request = buildUndoSettingsUpdate(afterPrefs);
  assert.ok(request);
  assert.deepEqual(request.patch, { proxyUrl: "http://127.0.0.1:7890" });
  assert.equal(request.options.proxyRevision, 7);
  assert.equal("theme" in request.patch, false);
  assert.equal("language" in request.patch, false);
});

function supersedeFieldWithFailureReadback(confirmation, base, field, freshValue, staleValue) {
  const failedOrder = confirmation.nextWriteOrder();
  const token = confirmation.beginRead();
  confirmation.applyRead({ ...base, [field]: freshValue }, confirmation.beginRead(), [field]);
  confirmation.applyRead({ ...base, [field]: staleValue }, token, [field], failedOrder);
  return failedOrder;
}

test("R-01 顺序双写与前序失败回读：前序写完成不覆盖后序回包未改字段新值，旧读仍被新写阻断", async () => {
  // (1) FIFO 顺序双写：Write A(order1, language) 先完成，Write B(order2, theme) 后带回 language 新值。
  {
    const wA = deferred();
    const wB = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: (patch) => (patch.language ? wA.promise : wB.promise),
    });
    h.persistence.persist({ language: "en-US" });
    h.persistence.persist({ theme: "dark" });
    wA.resolve({ ...preferenceBase, language: "en-US" });
    await tick();
    wB.resolve({ ...preferenceBase, theme: "dark", language: "system" });
    await tick();
    assert.deepEqual(h.state.accepted.at(-1), {
      ...preferenceBase,
      theme: "dark",
      language: "system",
    });
    assert.equal(h.confirmation.getConfirmedField("language"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("language"), 1);
    assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
  }

  // (2) Write A(order1, theme) 失败并完成回读后，Write B(order2, language) 带回 theme 新值。
  {
    const wA = deferred();
    const wB = deferred();
    const readA = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: (patch) => (patch.theme ? wA.promise : wB.promise),
      readSettings: () => readA.promise,
    });
    h.persistence.persist({ theme: "dark" });
    h.persistence.persist({ language: "en-US" });
    wA.reject(new Error("fail A"));
    await tick();
    assert.equal(h.state.reads, 1);
    readA.resolve({ ...preferenceBase, theme: "light" });
    await tick();
    wB.resolve({ ...preferenceBase, theme: "system", language: "en-US" });
    await tick();
    assert.equal(h.state.accepted.at(-1).theme, "system");
    assert.equal(h.state.accepted.at(-1).language, "en-US");
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
    assert.equal(h.confirmation.getConfirmedField("language"), "en-US");
    assert.equal(h.confirmation.getConfirmedOrder("language"), 2);
  }

  // (3) 更早的纯读仍不能覆盖已确认的新写。
  {
    const c = createSettingsConfirmationTracker();
    c.applyRead(preferenceBase, c.beginRead());
    const oldReadToken = c.beginRead();
    const order = c.nextWriteOrder();
    c.rememberConfirmedFields({ ...preferenceBase, theme: "dark" }, ["theme"], order);
    assert.equal(
      c.applyRead({ ...preferenceBase, theme: "light" }, oldReadToken).theme,
      "dark",
    );
    assert.equal(c.getConfirmedField("theme"), "dark");
    assert.equal(c.getConfirmedOrder("theme"), order);
  }
});

test("R-02 preferencePersistence 过期成功保留写入事实并用权威值纠正预览，后续点击/草稿优先", async () => {
  // 全部字段过期：乐观预览由确认快照权威值纠正，写入事实仍交给撤销日志。
  {
    const h = makeR03Harness(preferenceBase);
    const old = deferred();
    h.setWriteImpl(() => old.promise);
    h.intents.mark("theme");
    h.intents.mark("language");
    h.flow.syncExternal({ theme: "dark", language: "en-US" });
    h.persist({ theme: "dark", language: "en-US" });
    await tick();
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "theme", "system", "light");
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "language", "zh-CN", "en-US");
    old.resolve({ ...preferenceBase, theme: "dark", language: "en-US" });
    await tick();
    assert.deepEqual(h.confirmed, [{ theme: "dark", language: "en-US" }]);
    assert.deepEqual(h.authoritative, [{ theme: "system", language: "zh-CN" }]);
    assert.deepEqual(h.accepted, []);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getForm().language, "zh-CN");
    assert.equal(h.getBaseline().theme, "system");
    assert.equal(h.getBaseline().language, "zh-CN");
    assert.equal(h.journal.snapshot().externalWrites.theme, "system");
    assert.equal(h.journal.snapshot().externalWrites.language, "zh-CN");
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedField("language"), "zh-CN");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
    assert.equal(h.confirmation.getConfirmedOrder("language"), 0);
    assert.deepEqual(h.journal.confirmedExternalKeysAfter(0).sort(), ["language", "theme"]);
  }

  // 表单来源的用户草稿优先：只更新持久基线，不改草稿表单。
  {
    const h = makeR03Harness(preferenceBase);
    const old = deferred();
    h.setWriteImpl(() => old.promise);
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "dark" });
    h.flow.patchForm({ theme: "system" });
    h.persist({ theme: "dark" });
    await tick();
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "theme", "light", "dark");
    old.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    assert.deepEqual(h.confirmed, [{ theme: "dark" }]);
    assert.deepEqual(h.authoritative, [{ theme: "light" }]);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getBaseline().theme, "light");
    assert.equal(h.confirmation.getConfirmedField("theme"), "light");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 0);
  }

  // 后续同字段点击产生更新写入：较早成功不回写预览，不抢新确认。
  {
    const h = makeR03Harness(preferenceBase);
    const first = deferred();
    const second = deferred();
    let count = 0;
    h.setWriteImpl(() => (++count === 1 ? first.promise : second.promise));
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "dark" });
    h.persist({ theme: "dark" });
    h.intents.mark("theme");
    h.flow.syncExternal({ theme: "system" });
    h.persist({ theme: "system" });
    await tick();
    second.resolve({ ...preferenceBase, theme: "system" });
    await tick();
    first.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    assert.deepEqual(h.authoritative, []);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getBaseline().theme, "system");
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(h.confirmed, [{ theme: "system" }, { theme: "dark" }]);
  }
});

test("R-02 immediate writer 过期成功纠正 saveImmediate 乐观预览，后续点击仍优先", async () => {
  // SettingsView.saveImmediate 先 patchForm 乐观预览，再调用 immediate writer；过期成功同步权威值。
  {
    const h = makeR03Harness(preferenceBase);
    const old = deferred();
    const errors = [];
    const writer = createImmediatePreferenceWriter({
      confirmation: h.confirmation,
      write: () => old.promise,
      readSettings: async () => preferenceBase,
      sync: (patch) => h.flow.syncExternal(patch),
      reconcile: (patch) => h.flow.reconcileExternal(patch),
      onError: (error) => errors.push(error),
    });
    h.flow.patchForm({ closeAction: "quit" });
    const run = writer("closeAction", "quit", "tray");
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "closeAction", "tray", "quit");
    old.resolve({ ...preferenceBase, closeAction: "quit" });
    await run;
    assert.deepEqual(errors, []);
    assert.equal(h.getForm().closeAction, "tray");
    assert.equal(h.getBaseline().closeAction, "tray");
    assert.equal(h.confirmation.getConfirmedField("closeAction"), "tray");
    assert.equal(h.confirmation.getConfirmedOrder("closeAction"), 0);
  }

  // 后续点击已发新写：旧成功静默让位，不调用 reconcile 覆盖新预览。
  {
    const h = makeR03Harness(preferenceBase);
    const first = deferred();
    const second = deferred();
    let count = 0;
    const reconciled = [];
    const writer = createImmediatePreferenceWriter({
      confirmation: h.confirmation,
      write: () => (++count === 1 ? first.promise : second.promise),
      readSettings: async () => preferenceBase,
      sync: (patch) => h.flow.syncExternal(patch),
      reconcile: (patch) => {
        reconciled.push(patch);
        h.flow.reconcileExternal(patch);
      },
      onError: () => {},
    });
    h.flow.patchForm({ closeAction: "quit" });
    const firstRun = writer("closeAction", "quit", "tray");
    h.flow.patchForm({ closeAction: "tray" });
    const secondRun = writer("closeAction", "tray", "quit");
    second.resolve({ ...preferenceBase, closeAction: "tray" });
    await secondRun;
    first.resolve({ ...preferenceBase, closeAction: "quit" });
    await firstRun;
    assert.deepEqual(reconciled, []);
    assert.equal(h.getForm().closeAction, "tray");
    assert.equal(h.getBaseline().closeAction, "tray");
    assert.equal(h.confirmation.getConfirmedField("closeAction"), "tray");
    assert.equal(h.confirmation.getConfirmedOrder("closeAction"), 2);
  }

  // 失败回读期间被外部 F-L1-2 取代：仍报告一次失败，但校正 preview 而不是回填旧回读值。
  {
    const h = makeR03Harness(preferenceBase);
    const readWait = deferred();
    const errors = [];
    const synced = [];
    const reconciled = [];
    const writer = createImmediatePreferenceWriter({
      confirmation: h.confirmation,
      write: () => Promise.reject(new Error("imm fail")),
      readSettings: () => readWait.promise,
      sync: (patch) => synced.push(patch),
      reconcile: (patch) => {
        reconciled.push(patch);
        h.flow.reconcileExternal(patch);
      },
      onError: (error) => errors.push(error),
    });
    h.flow.patchForm({ closeAction: "quit" });
    const run = writer("closeAction", "quit", "tray");
    await tick();
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "closeAction", "tray", "quit");
    readWait.resolve({ ...preferenceBase, closeAction: "quit" });
    await run;
    assert.equal(errors.length, 1);
    assert.deepEqual(synced, []);
    assert.deepEqual(reconciled, [{ closeAction: "tray" }]);
    assert.equal(h.getForm().closeAction, "tray");
    assert.equal(h.getBaseline().closeAction, "tray");
    assert.equal(h.confirmation.getConfirmedField("closeAction"), "tray");
    assert.equal(h.confirmation.getConfirmedOrder("closeAction"), 0);
  }
});

test("R-03 mergeWriteSnapshot 独立写回未改字段缓存/写序并隔离乱序快照与真实提交", () => {
  // 未改字段带回新值：确认缓存与接受快照一致，首次接受即初始化写序 0，无需外部补缺。
  {
    const c = createSettingsConfirmationTracker();
    c.applyRead(preferenceBase, c.beginRead());
    const order = c.nextWriteOrder();
    const start = c.beginRead();
    const saved = { ...preferenceBase, theme: "dark", notifyEnabled: false };
    c.rememberConfirmedFields(saved, ["theme"], order);
    const merged = c.mergeWriteSnapshot(saved, order, start);
    assert.equal(merged.notifyEnabled, false);
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedField("theme"), "dark");
    assert.equal(c.getConfirmedOrder("theme"), 1);
  }

  // F-2a 独立调用（不跟 rememberMissingFields）：首次接受的未改字段写序即初始化为 0。
  {
    const c = createSettingsConfirmationTracker();
    const order = c.nextWriteOrder();
    const start = c.beginRead();
    const saved = { ...preferenceBase, theme: "dark", notifyEnabled: false };
    c.rememberConfirmedFields(saved, ["theme"], order);
    const merged = c.mergeWriteSnapshot(saved, order, start);
    assert.equal(merged.notifyEnabled, false);
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedOrder("theme"), 1);
  }

  // 写期间落地的纯读优先：不写回旧回包，确认缓存保持较新读值。
  {
    const c = createSettingsConfirmationTracker();
    c.applyRead(preferenceBase, c.beginRead());
    const order = c.nextWriteOrder();
    const start = c.beginRead();
    const saved = { ...preferenceBase, theme: "dark", notifyEnabled: false };
    c.rememberConfirmedFields(saved, ["theme"], order);
    c.applyRead({ ...preferenceBase, theme: "system", notifyEnabled: true }, c.beginRead());
    const merged = c.mergeWriteSnapshot(saved, order, start);
    assert.equal(merged.theme, "system");
    assert.equal(merged.notifyEnabled, true);
    assert.equal(c.getConfirmedField("theme"), "system");
    assert.equal(c.getConfirmedField("notifyEnabled"), true);
  }

  // 更新写入已确认的 stale 字段：不被旧写回包覆盖，也不写回旧值。
  {
    const c = createSettingsConfirmationTracker();
    c.applyRead(preferenceBase, c.beginRead());
    const order = c.nextWriteOrder();
    const start = c.beginRead();
    const saved = { ...preferenceBase, theme: "dark", language: "zh-CN" };
    c.rememberConfirmedFields(saved, ["theme"], order);
    c.rememberConfirmedField("language", "en-US", c.nextWriteOrder());
    const merged = c.mergeWriteSnapshot(saved, order, start);
    assert.equal(merged.language, "en-US");
    assert.equal(c.getConfirmedField("language"), "en-US");
    assert.equal(c.getConfirmedOrder("language"), 2);
  }

  // 首次写入先于启动读完成：未改字段不阻挡启动纯读填充，已提交字段保持新值。
  {
    const c = createSettingsConfirmationTracker();
    const startupToken = c.beginRead();
    const order = c.nextWriteOrder();
    const start = c.beginRead();
    const saved = { ...preferenceBase, theme: "dark", notifyEnabled: false };
    c.rememberConfirmedFields(saved, ["theme"], order);
    const merged = c.mergeWriteSnapshot(saved, order, start);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    const after = c.applyRead(
      { ...preferenceBase, theme: "light", notifyEnabled: true },
      startupToken,
    );
    assert.equal(after.theme, "dark");
    assert.equal(after.notifyEnabled, true);
    assert.equal(c.getConfirmedField("notifyEnabled"), true);
  }

  // F-2b 乱序旧快照：B(order2) 先完成带回未改字段新值，旧写 A(order1) 后完成不得回退；
  // A 的真实提交键 theme 与 B 的 language 确认仍保留，启动读与非串行边界不混入写序。
  {
    const base = { ...preferenceBase, notifyEnabled: true };
    const c = createSettingsConfirmationTracker();
    c.applyRead(base, c.beginRead());
    const orderA = c.nextWriteOrder(); // 1
    const startA = c.beginRead();
    const orderB = c.nextWriteOrder(); // 2
    const startB = c.beginRead();
    const savedB = { ...base, language: "en-US", notifyEnabled: false };
    c.rememberConfirmedFields(savedB, ["language"], orderB);
    const mergedB = c.mergeWriteSnapshot(savedB, orderB, startB);
    assert.equal(mergedB.notifyEnabled, false);
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedField("language"), "en-US");
    assert.equal(c.getConfirmedOrder("language"), 2);
    const savedA = { ...base, theme: "dark", notifyEnabled: true };
    c.rememberConfirmedFields(savedA, ["theme"], orderA);
    const mergedA = c.mergeWriteSnapshot(savedA, orderA, startA);
    assert.equal(mergedA.notifyEnabled, false, "newer snapshot unmodified field must not revert");
    assert.equal(mergedA.language, "en-US", "newer committed language must not revert");
    assert.equal(mergedA.theme, "dark", "earlier real commit for its own key is preserved");
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedField("language"), "en-US");
    assert.equal(c.getConfirmedOrder("language"), 2);
    assert.equal(c.getConfirmedField("theme"), "dark");
    assert.equal(c.getConfirmedOrder("theme"), 1);
    // 后续真实提交仍可推进该字段，不被快照水位吞掉。
    c.rememberConfirmedField("notifyEnabled", true, c.nextWriteOrder());
    assert.equal(c.getConfirmedField("notifyEnabled"), true);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 3);
  }

  // 正常 FIFO 顺序：后写未改字段新值保留，A 的提交顺序不被 B 快照提升。
  {
    const base = { ...preferenceBase, notifyEnabled: true };
    const c = createSettingsConfirmationTracker();
    c.applyRead(base, c.beginRead());
    const orderA = c.nextWriteOrder();
    const startA = c.beginRead();
    const savedA = { ...base, language: "en-US" };
    c.rememberConfirmedFields(savedA, ["language"], orderA);
    c.mergeWriteSnapshot(savedA, orderA, startA);
    const orderB = c.nextWriteOrder();
    const startB = c.beginRead();
    const savedB = { ...base, theme: "dark", language: "system", notifyEnabled: false };
    c.rememberConfirmedFields(savedB, ["theme"], orderB);
    const mergedB = c.mergeWriteSnapshot(savedB, orderB, startB);
    assert.equal(mergedB.language, "system");
    assert.equal(mergedB.notifyEnabled, false);
    assert.equal(c.getConfirmedField("language"), "system");
    assert.equal(c.getConfirmedOrder("language"), 1);
    assert.equal(c.getConfirmedField("notifyEnabled"), false);
    assert.equal(c.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(c.getConfirmedField("theme"), "dark");
    assert.equal(c.getConfirmedOrder("theme"), 2);
  }
});

test("R-04 失败回读 failedWriteOrder 必须是非负安全整数且零污染", () => {
  const invalidOrders = [
    Number.NaN,
    Number.POSITIVE_INFINITY,
    Number.NEGATIVE_INFINITY,
    0.5,
    -1,
    1.5,
    Number.MAX_SAFE_INTEGER + 1,
    "1",
    null,
    {},
    [],
    true,
  ];
  for (const badOrder of invalidOrders) {
    const c = createSettingsConfirmationTracker();
    let accessed = false;
    const raw = {
      get theme() {
        accessed = true;
        return "dark";
      },
      monitorIntervalSec: 999,
    };
    assert.throws(
      () => c.applyRead(raw, c.beginRead(), ["theme"], badOrder),
      TypeError,
      `failedWriteOrder=${String(badOrder)}`,
    );
    assert.equal(accessed, false);
    assert.equal(c.getConfirmedField("theme"), undefined);
    assert.equal(c.getConfirmedOrder("theme"), -1);
    assert.equal(c.getConfirmedField("monitorIntervalSec"), undefined);
    assert.equal(c.getConfirmedOrder("monitorIntervalSec"), -1);
    assert.throws(() => c.applyRead(raw, c.beginRead(), undefined, badOrder), TypeError);
    assert.equal(accessed, false);
  }

  // 合法边界 0 与最大安全整数仍可正常回读。
  {
    const c = createSettingsConfirmationTracker();
    assert.deepEqual(
      c.applyRead({ ...preferenceBase, theme: "dark" }, c.beginRead(), ["theme"], 0),
      { theme: "dark" },
    );
    assert.equal(c.getConfirmedField("theme"), "dark");
    assert.equal(c.getConfirmedOrder("theme"), 0);
    assert.equal(c.getConfirmedField("monitorIntervalSec"), undefined);
    const maxOrder = Number.MAX_SAFE_INTEGER;
    assert.deepEqual(
      c.applyRead(
        { ...preferenceBase, language: "en-US" },
        c.beginRead(),
        ["language"],
        maxOrder,
      ),
      { language: "en-US" },
    );
    assert.equal(c.getConfirmedField("language"), "en-US");
    assert.equal(c.getConfirmedOrder("language"), maxOrder);
    // F-3：-0 统一按 0 存储与返回，不保留负零位模式。
    const minusZero = createSettingsConfirmationTracker();
    assert.deepEqual(
      minusZero.applyRead({ ...preferenceBase, theme: "system" }, minusZero.beginRead(), ["theme"], -0),
      { theme: "system" },
    );
    assert.equal(minusZero.getConfirmedField("theme"), "system");
    assert.equal(minusZero.getConfirmedOrder("theme"), 0);
    assert.equal(Object.is(minusZero.getConfirmedOrder("theme"), -0), false);
    assert.equal(Object.is(minusZero.getConfirmedOrder("theme"), 0), true);
  }
});

test("T-02 非零历史写序（旧确认 1 / 旧写 2 / 失败回读 3）各入口阻断旧成功并过滤失败回读范围", async () => {
  // (1) 即时偏好写入器
  {
    const c = createSettingsConfirmationTracker();
    c.applyRead(preferenceBase, c.beginRead());
    const previousOrder = c.nextWriteOrder();
    c.rememberConfirmedFields(
      { ...preferenceBase, closeAction: "tray" },
      ["closeAction"],
      previousOrder,
    );
    assert.equal(c.getConfirmedOrder("closeAction"), 1);
    const old = deferred();
    const synced = [];
    const reconciled = [];
    const writer = createImmediatePreferenceWriter({
      confirmation: c,
      write: () => old.promise,
      readSettings: async () => preferenceBase,
      sync: (patch) => synced.push(patch),
      reconcile: (patch) => reconciled.push(patch),
      onError: () => {},
    });
    const run = writer("closeAction", "quit", "tray"); // order=2
    supersedeFieldWithFailureReadback(c, preferenceBase, "closeAction", "tray", "quit"); // order=3
    assert.equal(c.getConfirmedOrder("closeAction"), 1);
    old.resolve({ ...preferenceBase, closeAction: "quit" });
    await run;
    assert.deepEqual(synced, []);
    assert.deepEqual(reconciled, [{ closeAction: "tray" }]);
    assert.equal(c.getConfirmedField("closeAction"), "tray");
    assert.equal(c.getConfirmedOrder("closeAction"), 1);
  }

  // (2) 顶栏持久化写入器：过期成功仅记写入事实并权威回填
  {
    const old = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => old.promise,
    });
    const previousOrder = h.confirmation.nextWriteOrder();
    h.confirmation.rememberConfirmedFields(
      { ...preferenceBase, theme: "light" },
      ["theme"],
      previousOrder,
    );
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
    h.intents.mark("theme");
    h.persistence.persist({ theme: "dark" }); // order=2
    await tick();
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "theme", "system", "light"); // order=3
    old.resolve({ ...preferenceBase, theme: "dark" });
    await tick();
    assert.deepEqual(h.state.confirmed, [{ theme: "dark" }]);
    assert.deepEqual(h.state.confirmedOrders, [2]);
    assert.deepEqual(h.state.confirmedInfos, [{ supersededFields: ["theme"] }]);
    assert.deepEqual(h.state.accepted, []);
    assert.deepEqual(h.state.themeSuccess, []);
    assert.deepEqual(h.state.authoritative, [
      { patch: { theme: "system" }, info: { fallback: true } },
    ]);
    assert.equal(h.state.known.theme, "system");
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
  }

  // (3) autoPlayPreference 控制器：旧写过期纠正播放器与设置页预览
  {
    const h = makeRuntimeRegressionHarness(runtimeBase, {
      autoPlayWrite: () => oldWrite.promise,
    });
    const previousOrder = h.confirmation.nextWriteOrder();
    h.confirmation.rememberConfirmedFields(
      { ...runtimeBase, autoPlaySameGroup: false },
      ["autoPlaySameGroup"],
      previousOrder,
    );
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
    const oldWrite = deferred();
    const run = h.controller.change(true); // order=2
    await tick();
    supersedeFieldWithFailureReadback(
      h.confirmation,
      runtimeBase,
      "autoPlaySameGroup",
      false,
      true,
    ); // order=3
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
    oldWrite.resolve({
      settings: { ...runtimeBase, autoPlaySameGroup: true },
      proxyRevision: 3,
    });
    await run;
    assert.equal(h.playerState.ui, false);
    assert.equal(h.getForm().autoPlaySameGroup, false);
    assert.equal(h.getBaseline().autoPlaySameGroup, false);
    assert.equal(h.confirmation.getConfirmedOrder("autoPlaySameGroup"), 1);
    h.controller.applyCommitted(true, 2);
    assert.equal(h.playerState.ui, false);
  }

  // (4) settingsSaveFlow.confirmExternal 未显式传 supersededKeys 时按写序阻断
  {
    const initial = { ...preferenceBase, theme: "system" };
    const h = makeR03Harness(initial);
    const previousOrder = h.confirmation.nextWriteOrder();
    h.confirmation.rememberConfirmedFields(
      { ...initial, theme: "system" },
      ["theme"],
      previousOrder,
    );
    const orderA = h.confirmation.nextWriteOrder(); // 2
    supersedeFieldWithFailureReadback(h.confirmation, initial, "theme", "system", "light"); // order=3
    h.flow.confirmExternal({ theme: "dark", language: "en-US" }, orderA);
    assert.equal(h.getForm().theme, "system");
    assert.equal(h.getForm().language, "en-US");
    assert.equal(h.getBaseline().theme, "system");
    assert.equal(h.getBaseline().language, "en-US");
    assert.deepEqual(h.journal.confirmedExternalKeysAfter(0).sort(), ["language", "theme"]);
  }

  // (5) preferencePersistence 失败回读 scope 跳过已过期字段，只回填仍有效字段
  {
    const write = deferred();
    const read = deferred();
    const h = makePersistenceHarness(preferenceBase, {
      writePreferences: () => write.promise,
      readSettings: () => read.promise,
    });
    const previousOrder = h.confirmation.nextWriteOrder();
    h.confirmation.rememberConfirmedFields(
      { ...preferenceBase, theme: "light" },
      ["theme"],
      previousOrder,
    );
    h.intents.mark("theme");
    h.intents.mark("language");
    h.persistence.persist({ theme: "dark", language: "en-US" }); // order=2
    write.reject(new Error("combined failed"));
    await tick();
    assert.equal(h.state.reads, 1);
    supersedeFieldWithFailureReadback(h.confirmation, preferenceBase, "theme", "system", "light"); // order=3
    read.resolve({ ...preferenceBase, theme: "light", language: "zh-CN" });
    await tick();
    assert.deepEqual(h.state.themeFailure, []);
    assert.deepEqual(h.state.languageFailure, [
      { language: "zh-CN", fallback: false, intentUnchanged: true },
    ]);
    assert.deepEqual(h.state.authoritative, [
      { patch: { language: "zh-CN" }, info: { fallback: false } },
    ]);
    assert.equal(h.confirmation.getConfirmedField("theme"), "system");
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
    assert.equal(h.confirmation.getConfirmedField("language"), "zh-CN");
    assert.equal(h.confirmation.getConfirmedOrder("language"), 2);
  }
});

test("T-03 App undoSettingsSave 真实撤销管道：接线、顺序双写、在途纯读与顶栏后改", async () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const start = app.indexOf("const undoSettingsSave = useCallback");
  const end = app.indexOf("\n  }, [", start);
  assert.ok(start > 0 && end > start, "undoSettingsSave block should exist");
  const undoBlock = app.slice(start, end);
  const awaitPos = undoBlock.indexOf("await settingsUpdate(request.patch, request.options)");
  const rememberPos = undoBlock.indexOf(
    "settingsConfirmation.rememberConfirmedFields(saved, Object.keys(request.patch), writeOrder);",
  );
  const mergePos = undoBlock.indexOf(
    "const result = settingsConfirmation.mergeWriteSnapshot(saved, writeOrder, snapshotStart);",
  );
  const applyCommitPos = undoBlock.indexOf(
    "autoPlayController.applyCommitted(result.autoPlaySameGroup === true, writeOrder);",
  );
  const acceptNoticePos = undoBlock.indexOf("acceptNoticePreferences(result);");
  const applyUndoPos = undoBlock.indexOf("applyUndoSettingsResult({");
  assert.ok(awaitPos > 0 && awaitPos < rememberPos);
  assert.ok(rememberPos < mergePos);
  assert.ok(mergePos < applyCommitPos && applyCommitPos < acceptNoticePos);
  assert.ok(acceptNoticePos < applyUndoPos, "merged result must feed topbar/notices before undo UI");
  assert.match(undoBlock, /writeOrder = settingsConfirmation\.nextWriteOrder\(\)/);
  assert.match(undoBlock, /snapshotStart = settingsConfirmation\.beginRead\(\)/);
  assert.doesNotMatch(undoBlock, /rememberMissingFields/, "undo merge must not duplicate missing-field backfill");
  const saveFlowSource = readFileSync(
    new URL("../src/features/settings/settingsSaveFlow.ts", import.meta.url),
    "utf8",
  );
  const preferenceSource = readFileSync(
    new URL("../src/features/settings/preferenceSync.ts", import.meta.url),
    "utf8",
  );
  const autoPlaySource = readFileSync(
    new URL("../src/features/settings/autoPlayPreference.ts", import.meta.url),
    "utf8",
  );
  assert.doesNotMatch(saveFlowSource, /rememberMissingFields/);
  assert.doesNotMatch(preferenceSource, /rememberMissingFields/);
  assert.match(autoPlaySource, /options\.confirmation\.rememberMissingFields\(result\.settings, 0\);/);

  // 场景 A：顺序双写 + 撤销在途新纯读，真实撤销链路同步快照、播放器、通知与顶栏协调器。
  {
    const base = { ...preferenceBase, monitorIntervalSec: 90, autoPlaySameGroup: false };
    const confirmation = createSettingsConfirmationTracker();
    confirmation.applyRead(base, confirmation.beginRead());
    const theme = makeThemeHarness({ systemDark: true });
    const { intents } = theme;
    const intentsAtStart = intents.snapshot();
    const undo = buildSettingsUndo(
      { ...base, monitorIntervalSec: 30 },
      { monitorIntervalSec: 90 },
      3,
      { writeOrder: 0 },
    );
    const request = buildUndoSettingsUpdate(undo);
    assert.ok(request);
    assert.deepEqual(request.patch, { monitorIntervalSec: 30 });

    const orderA = confirmation.nextWriteOrder();
    const startA = confirmation.beginRead();
    const orderB = confirmation.nextWriteOrder();
    const startB = confirmation.beginRead();

    // Write A 先完成（language=en-US）；B（撤销）后完成，期间落地更晚纯读 theme/notify。
    const savedA = { ...base, language: "en-US" };
    confirmation.rememberConfirmedFields(savedA, ["language"], orderA);
    confirmation.mergeWriteSnapshot(savedA, orderA, startA);
    confirmation.applyRead(
      { ...base, theme: "dark", notifyEnabled: false },
      confirmation.beginRead(),
      ["theme", "notifyEnabled"],
    );
    const savedB = {
      ...base,
      monitorIntervalSec: 30,
      language: "system",
      theme: "light",
      notifyEnabled: true,
      autoPlaySameGroup: true,
    };
    confirmation.rememberConfirmedFields(savedB, Object.keys(request.patch), orderB);
    const result = confirmation.mergeWriteSnapshot(savedB, orderB, startB);
    let playerUi = false;
    const autoPlay = createAutoPlayPreferenceController({
      isTauri: () => true,
      getCurrent: () => playerUi,
      setUi: (value) => {
        playerUi = value;
      },
      syncOptimistic: () => {},
      confirmExternal: () => {},
      reconcileExternal: () => {},
      discardUndoKeys: () => {},
      write: async () => ({ settings: base, proxyRevision: 3 }),
      read: async () => base,
      confirmation,
      reportError: () => {},
    });
    autoPlay.applyCommitted(result.autoPlaySameGroup === true, orderB);
    const notices = [];
    const acceptNoticePreferences = (settings) => notices.push({ ...settings });
    acceptNoticePreferences(result);
    const languageApplications = [];
    const { toastLanguage } = applyUndoSettingsResult({
      intents,
      intentsAtStart,
      resultTheme: result.theme,
      resultLanguage: result.language,
      theme: theme.coordinator,
      resolveLanguagePreference: resolveLanguagePreferenceForTest,
      applyLanguagePreference: (preference) => languageApplications.push(preference),
      currentLanguage: () => "zh-CN",
    });

    assert.equal(result.monitorIntervalSec, 30);
    assert.equal(result.language, "system");
    assert.equal(result.notifyEnabled, false);
    assert.equal(result.theme, "dark");
    assert.equal(confirmation.getConfirmedField("language"), "system");
    assert.equal(confirmation.getConfirmedOrder("language"), 1);
    assert.equal(confirmation.getConfirmedField("theme"), "dark");
    assert.equal(confirmation.getConfirmedOrder("theme"), 0);
    assert.equal(confirmation.getConfirmedField("notifyEnabled"), false);
    assert.equal(confirmation.getConfirmedOrder("notifyEnabled"), 0);
    assert.equal(confirmation.getConfirmedOrder("monitorIntervalSec"), 2);
    assert.equal(confirmation.getConfirmedField("autoPlaySameGroup"), true);
    assert.equal(confirmation.getConfirmedOrder("autoPlaySameGroup"), 0);
    assert.equal(playerUi, true);
    assert.equal(notices.length, 1);
    assert.deepEqual(notices[0], result);
    assert.deepEqual(languageApplications, ["system"]);
    assert.equal(toastLanguage, "en-US");
    assert.deepEqual(theme.getState(), { theme: "dark", appearance: "dark" });
    assert.equal(theme.dom.theme, "dark");
    assert.equal(theme.applyCalls.at(-1).mode, "dark");
    assert.equal(theme.applyCalls.at(-1).resolved, "dark");
    assert.equal(theme.getCanceledCount(), 0);
  }

  // 场景 B：撤销在途用户后改顶栏主题/语言，旧撤销不得覆盖新 UI 或取消其 320ms 定时器。
  {
    const base = { ...preferenceBase, monitorIntervalSec: 90, theme: "light", language: "zh-CN" };
    const confirmation = createSettingsConfirmationTracker();
    confirmation.applyRead(base, confirmation.beginRead());
    const theme = makeThemeHarness({ systemDark: true });
    const { intents } = theme;
    const intentsAtStart = intents.snapshot();
    const undo = buildSettingsUndo(
      { ...base, monitorIntervalSec: 30 },
      { monitorIntervalSec: 90 },
      5,
      { writeOrder: 0 },
    );
    const request = buildUndoSettingsUpdate(undo);
    assert.ok(request);
    const order = confirmation.nextWriteOrder();
    const snapshotStart = confirmation.beginRead();
    const themeIntent = theme.coordinator.changeTheme("dark");
    assert.equal(theme.timers.size, 1);
    const languageIntent = intents.mark("language");
    const saved = {
      ...base,
      monitorIntervalSec: 30,
      theme: "light",
      language: "zh-CN",
    };
    confirmation.rememberConfirmedFields(saved, Object.keys(request.patch), order);
    const result = confirmation.mergeWriteSnapshot(saved, order, snapshotStart);
    assert.equal(result.theme, "light");
    assert.equal(result.language, "zh-CN");
    assert.equal(result.monitorIntervalSec, 30);
    const languageApplications = [];
    const undoUi = applyUndoSettingsResult({
      intents,
      intentsAtStart,
      resultTheme: result.theme,
      resultLanguage: result.language,
      theme: theme.coordinator,
      resolveLanguagePreference: resolveLanguagePreferenceForTest,
      applyLanguagePreference: (preference) => languageApplications.push(preference),
      currentLanguage: () => "en-US",
    });
    assert.equal(undoUi.themeApplied, false);
    assert.equal(undoUi.languageApplied, false);
    assert.equal(undoUi.toastLanguage, "en-US");
    assert.deepEqual(languageApplications, []);
    assert.deepEqual(theme.getState(), { theme: "dark", appearance: "dark" });
    assert.equal(theme.timers.size, 1, "newer topbar timer must survive stale undo");
    assert.equal(theme.getCanceledCount(), 0);
    assert.equal(theme.applyCalls.length, 0, "undo must not apply DOM over newer topbar change");
    assert.equal(intents.version("theme"), themeIntent);
    assert.equal(intents.version("language"), languageIntent);
    theme.runTimers();
    assert.equal(theme.dom.theme, "dark");
    assert.equal(theme.applyCalls.length, 1);
    assert.equal(theme.applyCalls[0].mode, "dark");
    assert.equal(theme.applyCalls[0].resolved, "dark");

    // App 接线：immediate writer 过期成功接 reconcileExternal；不再从 authoritative 二次更新顶栏。
    assert.match(
      app,
      /createImmediatePreferenceWriter\(\{[\s\S]*?sync: syncExternalSettings,\s*reconcile: \(patch\) => \{\s*settingsSyncRef\.current\?\.reconcileExternal\(patch\);\s*\},\s*onError:/,
    );
  }
});

test("G-2 跨键部分过期：整表/局部读保护未改字段，有效字段回调不受影响", async () => {
  for (const [label, partialRead, expectedNotify] of [
    ["full-table-read-during-write", false, true],
    ["partial-theme-read-during-write", true, false],
  ]) {
    const base = { ...preferenceBase, notifyEnabled: true };
    const h = makeR03Harness(base);
    const oldWrite = deferred();
    h.setWriteImpl(() => oldWrite.promise);
    h.intents.mark("theme");
    h.intents.mark("language");
    h.flow.syncExternal({ theme: "dark", language: "en-US" });
    h.persist({ theme: "dark", language: "en-US" }); // write order 1
    const failedOrder = h.confirmation.nextWriteOrder(); // 2
    const token = h.confirmation.beginRead();
    if (partialRead) {
      h.confirmation.applyRead({ ...base, theme: "system" }, h.confirmation.beginRead(), ["theme"]);
    } else {
      h.confirmation.applyRead({ ...base, theme: "system" }, h.confirmation.beginRead());
    }
    h.confirmation.applyRead({ ...base, theme: "light" }, token, ["theme"], failedOrder);
    oldWrite.resolve({ ...base, theme: "dark", language: "en-US", notifyEnabled: false });
    await tick();
    assert.deepEqual(h.confirmed, [{ theme: "dark", language: "en-US" }], label);
    assert.deepEqual(h.authoritative, [{ theme: "system" }], label);
    assert.equal(h.getForm().theme, "system", label);
    assert.equal(h.getForm().language, "en-US", label);
    assert.equal(h.getBaseline().theme, "system", label);
    assert.equal(h.getBaseline().language, "en-US", label);
    assert.equal(h.confirmation.getConfirmedField("theme"), "system", label);
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 0, label);
    assert.equal(h.confirmation.getConfirmedField("language"), "en-US", label);
    assert.equal(h.confirmation.getConfirmedOrder("language"), 1, label);
    assert.equal(h.confirmation.getConfirmedField("notifyEnabled"), expectedNotify, label);
    assert.equal(h.confirmation.getConfirmedOrder("notifyEnabled"), 0, label);
    assert.equal(h.accepted.length, 1, label);
    assert.equal(h.accepted[0].theme, "system", label);
    assert.equal(h.accepted[0].language, "en-US", label);
    assert.equal(h.accepted[0].notifyEnabled, expectedNotify, label);
    assert.deepEqual(h.appliedLanguages, ["en-US"], label);
    assert.equal(h.themeFailures.length, 1, label);
    assert.deepEqual(h.themeFailures[0], {
      theme: "system",
      fallback: true,
      intentUnchanged: true,
    }, label);
  }
});

function makeTopbarHarness(initial = preferenceBase) {
  const theme = makeThemeHarness({ systemDark: true });
  const { intents } = theme;
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(initial, confirmation.beginRead());
  let writeImpl = () => Promise.reject(new Error("write not configured"));
  let readImpl = () => Promise.reject(new Error("read failed"));
  const languageApplications = [];
  const reconcileCalls = { theme: [], language: [] };
  const notices = [];
  const authoritative = [];
  const confirmed = [];
  const errors = [];
  const resolveTheme = (raw) =>
    raw === "dark" || raw === "system" || raw === "light" ? raw : "light";
  const applyLanguage = (raw) => {
    languageApplications.push(resolveLanguagePreferenceForTest(raw).preference);
  };
  const persistence = createPreferencePersistence({
    writePreferences: (patch) => writeImpl(patch),
    readSettings: () => readImpl(),
    getIntentVersion: (field) => intents.version(field),
    confirmation,
    getKnownSettings: () => ({ ...initial }),
    acceptSettings: () => {},
    onExternalConfirmed: (patch, order, info) => {
      confirmed.push({ patch, order, info });
    },
    onSettingsAuthoritative: (patch, info) => {
      authoritative.push({ patch, info });
      notices.push({ ...patch });
    },
    onError: (error) => errors.push(error),
    onThemeSuccess: (savedTheme, info) => {
      theme.coordinator.reconcileSavedTheme(resolveTheme(savedTheme), info.intentAtRequest);
    },
    onLanguageSuccess: (savedLanguage, info) => {
      if (!info.intentUnchanged) return;
      applyLanguage(savedLanguage);
    },
    onThemeReconcile: (storedTheme, info) => {
      reconcileCalls.theme.push({ value: storedTheme, ...info });
      if (!info.intentUnchanged) return;
      theme.coordinator.commitTheme(resolveTheme(storedTheme));
    },
    onLanguageReconcile: (storedLanguage, info) => {
      reconcileCalls.language.push({ value: storedLanguage, ...info });
      if (!info.intentUnchanged) return;
      applyLanguage(storedLanguage);
    },
  });
  return {
    intents,
    confirmation,
    persistence,
    themeCoordinator: theme.coordinator,
    timers: theme.timers,
    themeApplications: theme.applyCalls,
    languageApplications,
    reconcileCalls,
    notices,
    authoritative,
    confirmed,
    errors,
    getThemeState: () => theme.getState(),
    getDomTheme: () => theme.dom.theme,
    getCanceledCount: () => theme.getCanceledCount(),
    setWriteImpl: (impl) => {
      writeImpl = impl;
    },
    setReadImpl: (impl) => {
      readImpl = impl;
    },
  };
}

test("F-1 顶栏权威回填统一回调：普通失败/双败/过期成功各键恰一次，用户新意图不动 UI", async () => {
  const initial = { ...preferenceBase, theme: "light", language: "zh-CN" };

  // 普通失败与回读失败（双败）：每字段一次权威回填、一次 UI 应用，主题取消 320ms 定时器。
  for (const field of ["theme", "language"]) {
    for (const readFails of [false, true]) {
      const h = makeTopbarHarness(initial);
      h.setWriteImpl(() => Promise.reject(new Error(`${field} write failed`)));
      h.setReadImpl(
        readFails ? () => Promise.reject(new Error("read failed")) : async () => ({ ...initial }),
      );
      if (field === "theme") h.themeCoordinator.changeTheme("dark");
      else h.intents.mark("language");
      if (field === "theme") assert.equal(h.timers.size, 1);
      h.persistence.persist(field === "theme" ? { theme: "dark" } : { language: "en-US" });
      await tick();
      assert.equal(h.errors.length, 1);
      assert.equal(h.reconcileCalls.theme.length + h.reconcileCalls.language.length, 1);
      assert.equal(h.notices.length, 1);
      if (field === "theme") {
        assert.equal(h.reconcileCalls.theme.length, 1);
        assert.equal(h.reconcileCalls.theme[0].value, "light");
        assert.equal(h.reconcileCalls.theme[0].fallback, readFails);
        assert.equal(h.reconcileCalls.theme[0].intentUnchanged, true);
        assert.deepEqual(h.getThemeState(), { theme: "light", appearance: "light" });
        assert.equal(h.themeApplications.length, 1);
        assert.equal(h.timers.size, 0);
        assert.equal(h.getCanceledCount(), 1);
        assert.deepEqual(h.authoritative, [
          { patch: { theme: "light" }, info: { fallback: readFails } },
        ]);
      } else {
        assert.equal(h.reconcileCalls.language.length, 1);
        assert.equal(h.reconcileCalls.language[0].value, "zh-CN");
        assert.equal(h.reconcileCalls.language[0].fallback, readFails);
        assert.equal(h.reconcileCalls.language[0].intentUnchanged, true);
        assert.deepEqual(h.languageApplications, ["zh-CN"]);
        assert.equal(h.themeApplications.length, 0);
        assert.deepEqual(h.authoritative, [
          { patch: { language: "zh-CN" }, info: { fallback: readFails } },
        ]);
      }
      assert.equal(h.confirmed.length, 0);
    }
  }

  // 主题与语言同时双败：各键恰好一次，不重复触发，也不相互吞掉。
  {
    const h = makeTopbarHarness(initial);
    h.setWriteImpl(() => Promise.reject(new Error("both failed")));
    h.setReadImpl(() => Promise.reject(new Error("read failed")));
    h.themeCoordinator.changeTheme("dark");
    h.intents.mark("language");
    h.persistence.persist({ theme: "dark", language: "en-US" });
    await tick();
    assert.equal(h.errors.length, 1);
    assert.equal(h.reconcileCalls.theme.length, 1);
    assert.equal(h.reconcileCalls.language.length, 1);
    assert.equal(h.themeApplications.length, 1);
    assert.deepEqual(h.languageApplications, ["zh-CN"]);
    assert.equal(h.timers.size, 0);
    assert.equal(h.getCanceledCount(), 1);
    assert.deepEqual(h.authoritative, [
      { patch: { theme: "light", language: "zh-CN" }, info: { fallback: true } },
    ]);
    assert.equal(h.notices.length, 1);
    assert.equal(h.confirmed.length, 0);
  }

  // 仍有效的过期成功：主题/语言各一次权威回填，不伪装成错误，主题取消 320ms 定时器。
  for (const field of ["theme", "language"]) {
    const h = makeTopbarHarness(initial);
    const old = deferred();
    h.setWriteImpl(() => old.promise);
    h.setReadImpl(async () => initial);
    if (field === "theme") {
      h.themeCoordinator.changeTheme("dark");
      assert.equal(h.timers.size, 1);
    } else {
      h.intents.mark("language");
    }
    h.persistence.persist(field === "theme" ? { theme: "dark" } : { language: "en-US" });
    supersedeFieldWithFailureReadback(
      h.confirmation,
      initial,
      field,
      "system",
      field === "theme" ? "light" : "en-US",
    );
    old.resolve(
      field === "theme" ? { ...initial, theme: "dark" } : { ...initial, language: "en-US" },
    );
    await tick();
    assert.equal(h.errors.length, 0, "stale success must not masquerade as error");
    assert.equal(h.reconcileCalls[field].length, 1);
    assert.equal(h.reconcileCalls[field][0].value, "system");
    assert.equal(h.reconcileCalls[field][0].fallback, true);
    assert.equal(h.reconcileCalls[field][0].intentUnchanged, true);
    assert.deepEqual(h.confirmed, [
      {
        patch: field === "theme" ? { theme: "dark" } : { language: "en-US" },
        order: 1,
        info: { supersededFields: [field] },
      },
    ]);
    assert.deepEqual(h.authoritative, [
      { patch: { [field]: "system" }, info: { fallback: true } },
    ]);
    assert.equal(h.notices.length, 1);
    if (field === "theme") {
      assert.deepEqual(h.getThemeState(), { theme: "system", appearance: "dark" });
      assert.equal(h.themeApplications.length, 1);
      assert.equal(h.themeApplications[0].mode, "system");
      assert.equal(h.themeApplications[0].resolved, "dark");
      assert.equal(h.timers.size, 0);
      assert.equal(h.getCanceledCount(), 1);
      assert.equal(h.getDomTheme(), "dark");
    } else {
      assert.deepEqual(h.languageApplications, ["system"]);
      assert.equal(h.themeApplications.length, 0);
    }
  }

  // 用户更新意图后：普通失败与过期成功都不动新 UI/新定时器。
  {
    const h = makeTopbarHarness(initial);
    const read = deferred();
    h.setWriteImpl(() => Promise.reject(new Error("old fail")));
    h.setReadImpl(() => read.promise);
    h.themeCoordinator.changeTheme("dark");
    h.persistence.persist({ theme: "dark" });
    await tick();
    h.themeCoordinator.changeTheme("light");
    const timerBefore = h.timers.size;
    const canceledBefore = h.getCanceledCount();
    read.resolve({ ...initial, theme: "light" });
    await tick();
    assert.equal(h.reconcileCalls.theme.length, 1);
    assert.equal(h.reconcileCalls.theme[0].intentUnchanged, false);
    assert.equal(h.themeApplications.length, 0, "newer intent must not be overwritten");
    assert.equal(h.timers.size, timerBefore);
    assert.equal(h.getCanceledCount(), canceledBefore);
    assert.equal(h.authoritative.length, 0);
    assert.equal(h.notices.length, 0);
  }
  {
    const h = makeTopbarHarness(initial);
    const old = deferred();
    h.setWriteImpl(() => old.promise);
    h.setReadImpl(async () => initial);
    h.themeCoordinator.changeTheme("dark");
    h.persistence.persist({ theme: "dark" });
    h.themeCoordinator.changeTheme("light");
    const timerBefore = h.timers.size;
    const canceledBefore = h.getCanceledCount();
    supersedeFieldWithFailureReadback(h.confirmation, initial, "theme", "system", "light");
    old.resolve({ ...initial, theme: "dark" });
    await tick();
    assert.equal(h.errors.length, 0);
    assert.equal(h.reconcileCalls.theme.length, 0);
    assert.equal(h.themeApplications.length, 0);
    assert.equal(h.timers.size, timerBefore);
    assert.equal(h.getCanceledCount(), canceledBefore);
    assert.equal(h.authoritative.length, 0);
    assert.equal(h.notices.length, 0);
    assert.equal(h.confirmed.length, 1, "stale success still records real write fact");
  }

  // 生产 App 接线只通过 reconcile 回调回填顶栏，authoritative 不再重复触发同一 UI 效果。
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(app, /\bonThemeFailure\b|\bonLanguageFailure\b/);
  assert.equal((app.match(/onThemeReconcile:/g) ?? []).length, 1);
  assert.equal((app.match(/onLanguageReconcile:/g) ?? []).length, 1);
  const themeStart = app.indexOf("onThemeReconcile:");
  const languageStart = app.indexOf("onLanguageReconcile:", themeStart);
  const languageEnd = app.indexOf("}),", languageStart);
  const authoritativeStart = app.indexOf("onSettingsAuthoritative: (patch) => {");
  const authoritativeEnd = app.indexOf("onError:", authoritativeStart);
  assert.ok(themeStart > 0 && languageStart > themeStart && languageEnd > languageStart);
  assert.ok(authoritativeStart > 0 && authoritativeEnd > authoritativeStart);
  const themeBlock = app.slice(themeStart, languageStart);
  const languageBlock = app.slice(languageStart, languageEnd);
  const authoritativeBlock = app.slice(authoritativeStart, authoritativeEnd);
  assert.match(themeBlock, /if \(!info\.intentUnchanged\) return;/);
  assert.match(themeBlock, /themeCoordinator\.commitTheme\(resolveThemeModePreference\(storedTheme\)\)/);
  assert.match(languageBlock, /if \(!info\.intentUnchanged\) return;/);
  assert.match(
    languageBlock,
    /setLanguagePreference\(resolveLanguagePreference\(storedLanguage\)\.preference\)/,
  );
  assert.match(authoritativeBlock, /settingsSyncRef\.current\?\.reconcileExternal\(patch\)/);
  assert.match(authoritativeBlock, /acceptNoticePreferences\(\{ \.\.\.notifyRef\.current, \.\.\.patch \}\)/);
  assert.doesNotMatch(authoritativeBlock, /commitTheme|setLanguagePreference/);
});
