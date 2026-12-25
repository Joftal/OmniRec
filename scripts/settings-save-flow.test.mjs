// 设置保存流程行为回归：直接驱动生产使用的 createSettingsSaveFlow，
// 用挂起的模拟 IPC 验证 settingsUpdate / proxyRuntime 两阶段竞态、外部同步、同键改回、
// 真实失败提示、卸载/重载保护、撤销剔除与 pending 草稿判定。所有数据均为本地合成。
import assert from "node:assert/strict";
import test from "node:test";

import {
  applySettingsSaveResult,
  parseSettingsBaseline,
  planProxyRuntimeSync,
  hasPendingSettingsDraft,
} from "../src/features/settings/settingsDraft.ts";
import {
  buildSettingsUndo,
  buildUndoSettingsUpdate,
  removeSettingsUndoKeys,
} from "../src/features/settings/settingsUndo.ts";
import {
  createSettingsEditJournal,
  createSettingsSaveFlow,
} from "../src/features/settings/settingsSaveFlow.ts";
import { createSettingsConfirmationTracker } from "../src/features/settings/settingsConfirmation.ts";
import { createPreferencePersistence } from "../src/features/settings/preferenceSync.ts";
import { createTabNavigator } from "../src/lib/tabNavigation.ts";
import { createSettingsLeaveGuard } from "../src/lib/settingsLeaveGuard.ts";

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

function baseSettings(overrides = {}) {
  return {
    theme: "light",
    language: "zh-CN",
    proxyEnabled: false,
    proxyUrl: "",
    proxyPlatforms: ["bilibili", "douyu"],
    monitorIntervalSec: 30,
    notifyEnabled: true,
    closeAction: "tray",
    preventSleep: false,
    autoPlaySameGroup: false,
    ...overrides,
  };
}

function makeFlow(initial, overrides = {}) {
  const env = {
    form: { ...initial },
    baselineJson: JSON.stringify(initial),
    loadingFailed: false,
    proxyConflict: false,
    proxyRevision: overrides.proxyRevision ?? 3,
    mounted: true,
    saveSeq: { current: 0 },
    saving: false,
    rememberedRevisions: [],
    errors: [],
    successes: [],
    proxyPageOpened: 0,
    savedCallbacks: [],
    afterSavedRefresh: 0,
    languagesApplied: [],
    lastSavedLanguage: "zh-CN",
    updateCalls: [],
    runtimeCalls: 0,
    runtimeImpl: overrides.proxyRuntime ?? (async () => ({ configRevision: 4 })),
    urlCheck: overrides.checkProxyUrl ?? (() => null),
    updateImpl:
      overrides.settingsUpdate ??
      (async () => ({ settings: { ...env.form }, proxyRevision: env.proxyRevision + 1 })),
  };
  const journal = createSettingsEditJournal();
  const savingRef = { current: null };
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(initial, confirmation.beginRead());
  const flow = createSettingsSaveFlow({
    nextSaveSeq: () => {
      env.saveSeq.current += 1;
      return env.saveSeq.current;
    },
    isLatestSave: (seq) => seq === env.saveSeq.current,
    isMounted: () => env.mounted,
    getLoadFailed: () => env.loadingFailed,
    getProxyConflict: () => env.proxyConflict,
    getForm: () => env.form,
    getBaselineJson: () => env.baselineJson,
    getProxyRevision: () => env.proxyRevision,
    applyForm: (next) => {
      env.form = next;
    },
    applyBaseline: (json) => {
      env.baselineJson = json;
    },
    setSaving: (value) => {
      env.saving = value;
    },
    rememberProxyRevision: (revision) => {
      env.proxyRevision = revision;
      env.rememberedRevisions.push(revision);
    },
    setProxyConflict: (value) => {
      env.proxyConflict = value;
    },
    openProxyPage: () => {
      env.proxyPageOpened += 1;
    },
    notifyError: (err) => env.errors.push(err),
    notifySuccess: (message) => env.successes.push(message),
    translate: (key, params) =>
      params && typeof params.lng === "string" ? `${key}:${params.lng}` : key,
    settingsUpdate: (patch, options) => {
      env.updateCalls.push({ patch, options });
      return env.updateImpl(patch, options);
    },
    proxyRuntime: () => {
      env.runtimeCalls += 1;
      return env.runtimeImpl();
    },
    checkProxyUrl: (enabled, raw) => env.urlCheck(enabled, raw),
    onSaved: (settings) => {
      env.savedCallbacks.push(settings);
    },
    onAfterSavedRefresh: () => {
      env.afterSavedRefresh += 1;
    },
    resolveSavedLanguage: (settings) => {
      const preference = settings.language === "system" ? "system" : settings.language;
      env.languagesApplied.push(preference);
      const resolved = preference === "system" ? "en-US" : preference;
      env.lastSavedLanguage = resolved;
      return resolved;
    },
    confirmation,
    journal,
    savingRef,
    ...overrides.callbacks,
  });
  return { env, journal, savingRef, flow, confirmation };
}

test("慢 settingsUpdate 期间顶栏改语言：保存回包不被作废，保留外部偏好与精确代理版本", async () => {
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
    proxyRuntime: async () => ({ configRevision: 4 }),
  });
  flow.patchForm({ proxyEnabled: true, proxyUrl: "http://127.0.0.1:8080" });
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");

  const saveRun = flow.save();
  assert.equal(env.saving, true);
  assert.deepEqual(
    env.updateCalls[0].options,
    { changedKeys: ["proxyEnabled", "proxyUrl"], proxyRevision: 3 },
  );
  // 写入回包到达前，顶栏切换语言：syncExternal 只合并表单/基线并记入日志，不作废保存序号。
  flow.syncExternal({ language: "en-US" });
  assert.equal(env.form.language, "en-US");
  assert.equal(parseSettingsBaseline(env.baselineJson).language, "en-US");
  assert.equal(env.saveSeq.current, 1);

  // 后端原子回包是本次 settings_update 的结果（不含排在后面的偏好写入）。
  pendingUpdate.resolve({
    settings: {
      ...initial,
      proxyEnabled: true,
      proxyUrl: "http://127.0.0.1:8080",
      language: "zh-CN",
    },
    proxyRevision: 4,
  });
  const result = await saveRun;

  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.deepEqual(env.rememberedRevisions, [4]);
  assert.equal(env.proxyRevision, 4);
  assert.equal(env.runtimeCalls, 1);
  assert.equal(env.errors.length, 0);
  assert.equal(env.proxyConflict, false);
  // 顶栏语言写入尚未确认：onSaved 与提示使用后端确认的 zh-CN，不把预览当已落库。
  assert.deepEqual(env.successes, ["settings.savedAll:zh-CN"]);
  assert.equal(env.savedCallbacks.length, 1);
  assert.equal(env.savedCallbacks[0].language, "zh-CN");
  assert.equal(env.savedCallbacks[0].proxyUrl, "http://127.0.0.1:8080");
  assert.equal(env.afterSavedRefresh, 1);

  // 表单与持久基线同时保留顶栏最新语言和本次代理保存字段，无假脏。
  const baseline = parseSettingsBaseline(env.baselineJson);
  assert.equal(env.form.language, "en-US");
  assert.equal(baseline.language, "en-US");
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(baseline.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(
    hasPendingSettingsDraft({ loadFailed: false, form: env.form, baseline }),
    false,
  );

  // 撤销只回滚本次提交且未被顶栏覆盖的代理字段，携带精确版本。
  assert.equal(result.undo?.proxyRevision, 4);
  assert.deepEqual(result.undo?.before, {
    proxyEnabled: false,
    proxyUrl: "",
  });
  assert.equal(result.undo?.count, 2);
});

test("保存期间外部把同一键改回原值：基线取顶栏最新值、无假脏且撤销不覆盖顶栏后来的设置", async () => {
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
  });
  flow.patchForm({
    theme: "dark",
    proxyEnabled: true,
    proxyUrl: "http://127.0.0.1:8080",
  });
  const saveRun = flow.save();
  assert.deepEqual(env.updateCalls[0].options.changedKeys.sort(), [
    "proxyEnabled",
    "proxyUrl",
    "theme",
  ]);

  // 顶栏先切到 dark，再切回 light：最终值等于保存前旧值，但仍是比保存更晚的外部写入。
  flow.syncExternal({ theme: "dark" });
  flow.syncExternal({ theme: "light" });
  pendingUpdate.resolve({
    settings: {
      ...initial,
      theme: "dark",
      proxyEnabled: true,
      proxyUrl: "http://127.0.0.1:8080",
    },
    proxyRevision: 4,
  });
  const result = await saveRun;

  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.equal(env.form.theme, "light");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "light");
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");
  // 顶栏写入尚未确认成功：撤销仍保留 theme（前值取真正已确认的 light），
  // 若顶栏随后成功 App 会按确认结果剔除该字段；若失败则撤销可回到 light。
  assert.deepEqual(result.undo?.before, {
    theme: "light",
    proxyEnabled: false,
    proxyUrl: "",
  });
  assert.equal(result.undo?.count, 3);
  assert.equal(result.undo?.proxyRevision, 4);

  // 已确认成功的顶栏覆盖才从撤销中剔除；只改主题且被确认覆盖时不产生可撤销项。
  const initial2 = baseSettings();
  const pending2 = deferred();
  const second = makeFlow(initial2, { settingsUpdate: () => pending2.promise });
  second.flow.patchForm({ theme: "dark" });
  const run2 = second.flow.save();
  second.flow.syncExternal({ theme: "dark" });
  second.flow.confirmExternal({ theme: "dark" });
  pending2.resolve({ settings: { ...initial2, theme: "dark" }, proxyRevision: 10 });
  const result2 = await run2;
  assert.equal(result2.ok, true);
  assert.deepEqual(result2.undo, { before: {}, count: 0 });
  assert.equal(second.env.form.theme, "dark");
  assert.equal(parseSettingsBaseline(second.env.baselineJson).theme, "dark");
  assert.equal(buildUndoSettingsUpdate(result2.undo), null);
});

test("同键外部改回原值后用户再次编辑同一键：真实二次草稿保留，基线取顶栏最新值", async () => {
  const initial = baseSettings();
  const pending = deferred();
  const { env, flow } = makeFlow(initial, { settingsUpdate: () => pending.promise });
  flow.patchForm({ theme: "dark", proxyUrl: "http://127.0.0.1:8080" });
  const saveRun = flow.save();
  flow.syncExternal({ theme: "dark" });
  flow.syncExternal({ theme: "light" });
  // 用户看到顶栏切回后，又在设置页明确改成 system：这是必须保留并继续保存的二次草稿。
  flow.patchForm({ theme: "system" });
  pending.resolve({
    settings: { ...initial, theme: "dark", proxyUrl: "http://127.0.0.1:8080" },
    proxyRevision: 4,
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, true);
  assert.equal(env.form.theme, "system");
  const baseline = parseSettingsBaseline(env.baselineJson);
  assert.equal(baseline.theme, "light");
  assert.equal(baseline.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");
  // 顶栏写入尚未确认成功：撤销保留 theme 的真实已确认前值 light 与代理字段。
  assert.deepEqual(result.undo?.before, { theme: "light", proxyUrl: "" });
  assert.equal(result.undo?.count, 2);
  assert.equal(result.undo?.proxyRevision, 4);
});

test("await proxyRuntime 第二阶段：外部同步与二次草稿并存，精确版本不回退、撤销剔除外部键", async () => {
  const initial = baseSettings();
  const runtimePending = deferred();
  const { env, flow } = makeFlow(initial, {
    settingsUpdate: async () => ({
      settings: {
        ...initial,
        theme: "dark",
        proxyEnabled: true,
        proxyUrl: "http://127.0.0.1:8080",
      },
      proxyRevision: 4,
    }),
    proxyRuntime: () => runtimePending.promise,
  });
  flow.patchForm({
    theme: "dark",
    proxyEnabled: true,
    proxyUrl: "http://127.0.0.1:8080",
  });
  const saveRun = flow.save();
  await tick();
  // settingsUpdate 已返回并先合并基线、绑定精确版本，随后等待运行快照。
  assert.deepEqual(env.rememberedRevisions, [4]);
  assert.equal(env.runtimeCalls, 1);
  assert.equal(env.form.theme, "dark");
  assert.equal(env.saving, true);

  // 等待运行快照期间：顶栏把同一个 theme 改回 light，并同步 language；用户另外编辑监控间隔。
  flow.syncExternal({ theme: "light", language: "en-US" });
  flow.patchForm({ monitorIntervalSec: 60 });
  runtimePending.resolve({ configRevision: 4 });
  const result = await saveRun;

  assert.equal(result.ok, true);
  // 二次草稿是真实未保存差异，必须保留并阻止离页。
  assert.equal(result.hasPendingDraft, true);
  const baseline = parseSettingsBaseline(env.baselineJson);
  assert.equal(env.form.theme, "light");
  assert.equal(baseline.theme, "light");
  assert.equal(env.form.language, "en-US");
  assert.equal(baseline.language, "en-US");
  assert.equal(env.form.monitorIntervalSec, 60);
  assert.equal(baseline.monitorIntervalSec, 30);
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(baseline.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(env.proxyRevision, 4);
  assert.deepEqual(env.rememberedRevisions, [4]);
  assert.equal(env.errors.length, 0);
  // 顶栏写入尚未确认：撤销保留 theme 的已确认前值 light 与代理字段。
  assert.deepEqual(result.undo?.before, {
    theme: "light",
    proxyEnabled: false,
    proxyUrl: "",
  });
  assert.equal(result.undo?.count, 3);
  assert.equal(result.undo?.proxyRevision, 4);
  // onSaved 只接收后端确认值，不把等待期间的乐观预览当作已落库。
  assert.equal(env.savedCallbacks.at(-1).theme, "dark");
  assert.equal(env.savedCallbacks.at(-1).language, "zh-CN");

  // 之后重新保存二次草稿：沿用已绑定的精确代理版本 4，并只提交新的真实差异。
  env.updateImpl = async () => ({
    settings: { ...env.form },
    proxyRevision: 4,
  });
  const second = await flow.save();
  assert.equal(second.ok, true);
  assert.equal(env.updateCalls.length, 2);
  assert.deepEqual(env.updateCalls[1].options, {
    changedKeys: ["monitorIntervalSec"],
  });
  // 二次草稿保存完成后没有外部改动时的代理基线已绑定 4，下一步改代理时仍用精确版本 4。
  flow.patchForm({ proxyUrl: "http://127.0.0.1:9090" });
  env.updateImpl = async () => ({
    settings: { ...env.form },
    proxyRevision: 4,
  });
  const third = await flow.save();
  assert.equal(third.ok, true);
  assert.deepEqual(env.updateCalls[2].options, {
    changedKeys: ["proxyUrl"],
    proxyRevision: 4,
  });
});

test("N-05 手动保存代理后等待运行快照时切页，提交结果已同步给 App 且只同步一次", async () => {
  const runtime = deferred();
  const initial = baseSettings();
  const patch = { proxyUrl: "http://127.0.0.1:8080", notifyEnabled: false, theme: "dark", autoPlaySameGroup: true };
  const { env, flow } = makeFlow(initial, { proxyRuntime: () => runtime.promise });
  flow.patchForm(patch);
  const saving = flow.save();
  await tick();
  assert.equal(env.runtimeCalls, 1);
  assert.equal(env.saving, true);
  assert.deepEqual(env.savedCallbacks, [{ ...initial, ...patch }]);
  assert.equal(env.proxyRevision, 4);
  env.mounted = false;
  env.saveSeq.current++;
  runtime.resolve({ configRevision: 4 });
  assert.deepEqual(await saving, { ok: true, undo: null, hasPendingDraft: false });
  assert.equal(env.savedCallbacks.length, 1);
  assert.equal(env.afterSavedRefresh, 0);
});

test("N-05 运行快照尚未返回时重载并修改，不让旧保存继续离页或清除新草稿", async () => {
  const runtime = deferred();
  const { flow, env } = makeFlow(baseSettings(), { proxyRuntime: () => runtime.promise });
  flow.patchForm({ proxyPlatforms: ["douyu"], theme: "dark" });
  const saving = flow.save({ quiet: true });
  await tick();
  assert.equal(env.savedCallbacks.length, 1);
  env.saveSeq.current++;
  flow.patchForm({ theme: "light" });
  runtime.resolve({ configRevision: 4 });
  assert.equal((await saving).ok, false);
  assert.equal(env.form.theme, "light");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
  assert.equal(env.savedCallbacks.length, 1);
  assert.equal(env.afterSavedRefresh, 0);
});

test("N-02 撤销延迟草稿不能把正在即时保存的开关恢复到旧值", () => {
  const initial = baseSettings();
  const { flow, env } = makeFlow(initial);
  flow.patchForm({ notifyEnabled: false });
  flow.patchForm({ closeAction: "quit", preventSleep: true });
  flow.discardFormDrafts();
  assert.deepEqual(env.form, { ...initial, closeAction: "quit", preventSleep: true });
  assert.deepEqual(parseSettingsBaseline(env.baselineJson), initial);
});

test("await proxyRuntime 失败不把已落库保存报成失败，旧运行快照不覆盖后续二次草稿", async () => {
  const initial = baseSettings();
  const { env, flow } = makeFlow(initial, {
    settingsUpdate: async () => ({
      settings: { ...initial, proxyEnabled: true, proxyUrl: "http://127.0.0.1:8080" },
      proxyRevision: 4,
    }),
    proxyRuntime: async () => {
      throw new Error("runtime snapshot unavailable");
    },
  });
  flow.patchForm({ proxyEnabled: true, proxyUrl: "http://127.0.0.1:8080" });
  const result = await flow.save();
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.deepEqual(env.errors, []);
  assert.equal(env.proxyRevision, 4);
  assert.equal(env.proxyConflict, false);
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");

  // F-05：本地已绑定 4，运行快照仍停 3 且有二次代理草稿：不是外部并发，不得报冲突。
  flow.patchForm({ proxyUrl: "http://127.0.0.1:9090" });
  assert.equal(
    planProxyRuntimeSync({
      runtimeRevision: 3,
      localRevision: env.proxyRevision,
      saving: false,
      proxyDirty: true,
    }),
    "ignore",
  );
  // 运行快照真正变新且有草稿：冲突；无草稿：自动跟随；本地版本缺失：有草稿仍冲突。
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 5, localRevision: 4, saving: false, proxyDirty: true }),
    "conflict",
  );
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 5, localRevision: 4, saving: false, proxyDirty: false }),
    "follow",
  );
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 5, localRevision: null, saving: false, proxyDirty: true }),
    "conflict",
  );
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 5, localRevision: null, saving: false, proxyDirty: false }),
    "follow",
  );
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 4, localRevision: 4, saving: false, proxyDirty: true }),
    "ignore",
  );
  assert.equal(
    planProxyRuntimeSync({ runtimeRevision: 6, localRevision: 4, saving: true, proxyDirty: true }),
    "ignore",
  );
});

test("真实保存失败在外部同步后仍提示错误并保持当前草稿；冲突与校验失败保留乐观锁", async () => {
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
    proxyRuntime: async () => ({ configRevision: 4 }),
  });
  flow.patchForm({ proxyEnabled: true, proxyUrl: "http://127.0.0.1:8080" });
  const saveRun = flow.save();
  // 顶栏在写入在途期间同步语言；旧逻辑会因此吞掉失败提示或丢弃结果。
  flow.syncExternal({ language: "en-US" });
  const failure = new Error("disk full");
  pendingUpdate.reject(failure);
  const result = await saveRun;

  assert.equal(result.ok, false);
  assert.equal(result.hasPendingDraft, true);
  assert.deepEqual(env.errors, [failure], "real failure must be surfaced once");
  assert.equal(env.successes.length, 0);
  assert.equal(env.rememberedRevisions.length, 0);
  // 当前草稿与顶栏新语言都要保留，代理基线仍是旧值，允许继续重试或离页拦截。
  assert.equal(env.form.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(env.form.language, "en-US");
  const baseline = parseSettingsBaseline(env.baselineJson);
  assert.equal(baseline.language, "en-US");
  assert.equal(baseline.proxyUrl, "");
  assert.equal(
    hasPendingSettingsDraft({ loadFailed: false, form: env.form, baseline }),
    true,
  );
  assert.equal(env.runtimeCalls, 1, "proxy failure refreshes runtime snapshot without guessing revision");

  // 后端真实代理版本冲突：标记冲突并跳回代理页，不覆盖草稿、不绑定保存版本。
  const conflict = makeFlow(baseSettings(), {
    settingsUpdate: async () => {
      throw { code: "proxy_conflict" };
    },
    proxyRuntime: async () => ({ configRevision: 5 }),
  });
  conflict.flow.patchForm({ proxyUrl: "http://127.0.0.1:8080" });
  const conflictResult = await conflict.flow.save();
  assert.equal(conflictResult.ok, false);
  assert.equal(conflict.env.proxyConflict, true);
  assert.equal(conflict.env.proxyPageOpened, 1);
  assert.deepEqual(conflict.env.errors, ["proxy.conflict.toast"]);
  assert.equal(conflict.env.form.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(conflict.env.rememberedRevisions.length, 0);
  assert.equal(conflict.env.runtimeCalls, 1);

  // 冲突未核对前不发送 IPC，草稿与提示保留。
  const blocked = makeFlow(baseSettings(), { proxyRevision: 4 });
  blocked.env.proxyConflict = true;
  blocked.flow.patchForm({ proxyUrl: "http://127.0.0.1:8080" });
  const blockedResult = await blocked.flow.save();
  assert.equal(blockedResult.ok, false);
  assert.equal(blocked.env.updateCalls.length, 0);
  assert.deepEqual(blocked.env.errors, ["proxy.conflict.toast"]);
  assert.equal(blocked.env.proxyPageOpened, 1);
  assert.equal(blocked.env.form.proxyUrl, "http://127.0.0.1:8080");

  // 地址格式校验失败不送 IPC，并跳回代理页。
  const invalid = makeFlow(baseSettings(), {
    checkProxyUrl: () => ({ issue: "credentials", blocking: true }),
  });
  invalid.flow.patchForm({ proxyUrl: "http://user:pass@127.0.0.1:8080" });
  const invalidResult = await invalid.flow.save();
  assert.equal(invalidResult.ok, false);
  assert.equal(invalid.env.updateCalls.length, 0);
  assert.deepEqual(invalid.env.errors, ["proxy.issues.credentials"]);
  assert.equal(invalid.env.proxyPageOpened, 1);
  assert.equal(invalid.env.form.proxyUrl, "http://user:pass@127.0.0.1:8080");
});

test("F-I2-1 本地检查异常以失败结果返回，保留核对、草稿和重试能力", async () => {
  for (const key of ["checkProxyUrl", "translate", "openProxyPage", "notifyError", "getProxyRevision"]) {
    const problem = new Error(key);
    let fail = true, calls = 0;
    const h = makeFlow(baseSettings(), {
      callbacks: { [key]: () => {
        if (fail) { calls++; throw problem; }
        if (key === "getProxyRevision") return 3;
        return null;
      } },
    });
    const { env, flow, journal, savingRef } = h;
    flow.patchForm({ proxyUrl: "http://127.0.0.1:8070" });
    env.proxyConflict = ["translate", "openProxyPage", "notifyError"].includes(key);
    const before = journal.snapshot();
    for (const quiet of [false, true]) {
      const result = flow.save({ quiet });
      assert.ok(result instanceof Promise);
      assert.deepEqual(await result, { ok: false, undo: null, hasPendingDraft: true });
      assert.equal(env.saveSeq.current, 0);
      assert.equal(env.updateCalls.length, 0);
      assert.equal(env.runtimeCalls, 0);
      assert.equal(savingRef.current, null);
      assert.equal(env.saving, false);
      assert.deepEqual(journal.snapshot(), before);
    }
    assert.equal(calls, 2);
    if (key !== "notifyError") assert.deepEqual(env.errors, [problem, problem]);
    fail = false;
    env.proxyConflict = false;
    assert.equal((await flow.save()).ok, true);
    assert.equal(env.updateCalls.length, 1);
  }
});

test("F-L1-2 迟到保存同时保护表单、基线、全局快照与撤销，仍保留后改草稿", async () => {
  for (const edit of [false, true]) {
    const pending = deferred();
    const initial = baseSettings();
    const { flow, confirmation: c, env } = makeFlow(initial, { settingsUpdate: () => pending.promise });
    flow.patchForm({ theme: "dark", monitorIntervalSec: 90 });
    const saving = flow.save();
    const order = c.nextWriteOrder(), token = c.beginRead();
    const newer = { ...initial, theme: "system", notifyEnabled: false };
    c.applyRead(newer, c.beginRead());
    c.applyRead(initial, token, ["theme"], order);
    if (edit) flow.patchForm({ theme: "light" });
    pending.resolve({
      settings: { ...initial, theme: "dark", monitorIntervalSec: 90 },
      previousSettings: initial, proxyRevision: 3,
    });
    const saved = await saving;
    const expected = { ...newer, monitorIntervalSec: 90 };
    assert.deepEqual(env.savedCallbacks, [expected]);
    assert.deepEqual(parseSettingsBaseline(env.baselineJson), expected);
    assert.deepEqual(env.form, { ...expected, theme: edit ? "light" : "system" });
    assert.equal(saved.hasPendingDraft, edit);
    assert.deepEqual(saved.undo.before, { monitorIntervalSec: 30 });
    assert.equal(c.getConfirmedOrder("theme"), 0);
    assert.equal(c.getConfirmedOrder("monitorIntervalSec"), 1);
  }
});

test("F-L1-2 未显式标注过期的旧外部确认也不能覆盖新基线，写入事实仍用于撤销", () => {
  const initial = baseSettings({ theme: "system" });
  const { flow, confirmation: c, env, journal } = makeFlow(initial);
  const first = c.nextWriteOrder(), second = c.nextWriteOrder(), start = c.beginRead();
  c.applyRead(initial, c.beginRead());
  c.applyRead(baseSettings(), start, ["theme"], second);
  flow.confirmExternal({ theme: "dark", language: "en-US" }, first);
  assert.deepEqual(env.form, { ...initial, language: "en-US" });
  assert.deepEqual(parseSettingsBaseline(env.baselineJson), env.form);
  assert.deepEqual(journal.confirmedExternalKeysAfter(0), ["theme", "language"]);
  assert.deepEqual(journal.snapshot().externalWrites, { language: "en-US" });
});

test("I-2 代理重新核对不被冲突拦下的手动和离页保存取消，重试仍使用新版本", async () => {
  const h = makeFlow(baseSettings(), { proxyRevision: 3 });
  const { env, flow, confirmation, journal } = h;
  env.proxyConflict = true;
  const draft = { proxyUrl: "http://127.0.0.1:8080", monitorIntervalSec: 75 };
  flow.patchForm(draft);
  const seq = env.saveSeq.current;
  const pending = deferred();
  const current = () => env.mounted && env.saveSeq.current === seq && env.proxyRevision === 3;
  const read = confirmation.readIfCurrent(() => pending.promise, current);
  const edits = journal.snapshot();
  for (const quiet of [false, true]) {
    assert.equal((await flow.save({ quiet })).ok, false);
    assert.equal(env.updateCalls.length, 0);
    assert.equal(env.saveSeq.current, seq);
    assert.deepEqual(journal.snapshot(), edits);
    assert.equal(env.proxyConflict, true);
  }
  const fresh = baseSettings({ proxyUrl: "http://127.0.0.1:9000" });
  pending.resolve(fresh);
  assert.deepEqual(await read, fresh);
  assert.equal(current(), true);
  env.baselineJson = JSON.stringify(fresh);
  env.proxyRevision = 4;
  env.proxyConflict = false;
  assert.equal((await flow.save()).ok, true);
  assert.equal(env.updateCalls.length, 1);
  assert.deepEqual(env.updateCalls[0].patch, draft);
  assert.equal(env.updateCalls[0].options.proxyRevision, 4);
  assert.equal(env.saveSeq.current, seq + 1);
});

test("卸载与重载作废迟到回包，不覆盖新加载设置、不提示；同一次保存在途共享结果", async () => {
  // 卸载保护
  const initial = baseSettings();
  const pendingUnmount = deferred();
  const unmounted = makeFlow(initial, { settingsUpdate: () => pendingUnmount.promise });
  unmounted.flow.patchForm({ theme: "dark" });
  const unmountRun = unmounted.flow.save();
  const oldRead = unmounted.confirmation.beginRead();
  unmounted.env.mounted = false;
  pendingUnmount.resolve({
    settings: { ...initial, theme: "dark" },
    proxyRevision: 4,
  });
  const unmountResult = await unmountRun;
  assert.equal(unmountResult.ok, false);
  assert.equal(unmounted.env.form.theme, "dark", "已卸载后不再改写状态");
  assert.equal(parseSettingsBaseline(unmounted.env.baselineJson).theme, "light");
  assert.equal(unmounted.env.successes.length, 0);
  assert.equal(unmounted.env.savedCallbacks.length, 0);
  assert.equal(unmounted.env.errors.length, 0);
  assert.equal(unmounted.confirmation.getConfirmedOrder("theme"), 1);
  assert.equal(unmounted.confirmation.applyRead(initial, oldRead).theme, "dark");
  assert.equal(unmounted.confirmation.getConfirmedOrder("language"), 0);

  // 重载保护：load() 推进 saveSeq 并替换表单/基线后，旧回包必须丢弃。
  const pendingReload = deferred();
  const reloaded = makeFlow(initial, { settingsUpdate: () => pendingReload.promise });
  reloaded.flow.patchForm({ theme: "dark" });
  const reloadRun = reloaded.flow.save();
  reloaded.env.saveSeq.current += 1;
  const reloadedSettings = baseSettings({ theme: "system", language: "en-US" });
  reloaded.env.form = { ...reloadedSettings };
  reloaded.env.baselineJson = JSON.stringify(reloadedSettings);
  pendingReload.resolve({
    settings: { ...initial, theme: "dark" },
    proxyRevision: 9,
  });
  const reloadResult = await reloadRun;
  assert.equal(reloadResult.ok, false);
  assert.equal(reloaded.confirmation.getConfirmedField("theme"), "dark");
  assert.equal(reloaded.confirmation.getConfirmedOrder("theme"), 1);
  assert.equal(reloaded.env.form.theme, "system");
  assert.equal(reloaded.env.form.language, "en-US");
  assert.equal(parseSettingsBaseline(reloaded.env.baselineJson).theme, "system");
  assert.equal(reloaded.env.rememberedRevisions.length, 0);
  assert.equal(reloaded.env.successes.length, 0);

  // 同一次保存在途复用同一个 Promise，不重复发 IPC。
  const pendingShare = deferred();
  const shared = makeFlow(initial, { settingsUpdate: () => pendingShare.promise });
  shared.flow.patchForm({ theme: "dark" });
  const first = shared.flow.save();
  const second = shared.flow.save();
  assert.equal(first, second);
  assert.equal(shared.env.updateCalls.length, 1);
  pendingShare.resolve({ settings: { ...initial, theme: "dark" }, proxyRevision: 4 });
  await Promise.all([first, second]);
  assert.equal(shared.env.successes.length, 1);

  // 无差异或未加载不发送 IPC。
  const clean = makeFlow(initial);
  const cleanResult = await clean.flow.save();
  assert.deepEqual(cleanResult, { ok: true, undo: null, hasPendingDraft: false });
  assert.equal(clean.env.updateCalls.length, 0);
  clean.env.loadingFailed = true;
  clean.flow.patchForm({ theme: "dark" });
  const failedPlan = await clean.flow.save();
  assert.equal(failedPlan.ok, false);
  assert.equal(clean.env.updateCalls.length, 0);
});

test("失败的外部偏好写入回填权威值：清理在途覆盖、保留后续草稿与用户保存的撤销", async () => {
  // 1) 在途保存期间顶栏偏好写入失败：基线/表单/写入日志都按已落库权威值合并
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow, journal } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
  });
  flow.patchForm({ monitorIntervalSec: 60 });
  const saveRun = flow.save();
  flow.syncExternal({ theme: "dark", language: "en-US" });
  assert.equal(env.form.theme, "dark");
  assert.equal(env.form.language, "en-US");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
  // 顶栏两项写入均失败，权威持久值回到保存前
  flow.reconcileExternal({ theme: "light", language: "zh-CN" });
  assert.equal(env.form.theme, "light");
  assert.equal(env.form.language, "zh-CN");
  const afterReconcile = parseSettingsBaseline(env.baselineJson);
  assert.equal(afterReconcile.theme, "light");
  assert.equal(afterReconcile.language, "zh-CN");
  assert.equal(env.form.monitorIntervalSec, 60);
  assert.deepEqual(journal.snapshot().externalWrites, {});
  pendingUpdate.resolve({
    settings: { ...initial, monitorIntervalSec: 60 },
    proxyRevision: 3,
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  const finalBaseline = parseSettingsBaseline(env.baselineJson);
  assert.equal(env.form.theme, "light");
  assert.equal(finalBaseline.theme, "light");
  assert.equal(env.form.language, "zh-CN");
  assert.equal(finalBaseline.language, "zh-CN");
  assert.equal(env.form.monitorIntervalSec, 60);
  assert.equal(finalBaseline.monitorIntervalSec, 60);
  assert.deepEqual(result.undo?.before, { monitorIntervalSec: 30 });

  // 2) 回填时用户已另改同键或其它字段的新草稿：只更新基线，不清空草稿
  const draft = makeFlow(initial);
  draft.flow.syncExternal({ theme: "dark", language: "en-US" });
  draft.flow.patchForm({ theme: "system", monitorIntervalSec: 60 });
  draft.flow.reconcileExternal({ theme: "light", language: "zh-CN" });
  assert.equal(draft.env.form.theme, "system");
  assert.equal(draft.env.form.language, "zh-CN");
  assert.equal(draft.env.form.monitorIntervalSec, 60);
  const draftBaseline = parseSettingsBaseline(draft.env.baselineJson);
  assert.equal(draftBaseline.theme, "light");
  assert.equal(draftBaseline.language, "zh-CN");
  assert.deepEqual(draft.journal.snapshot().externalWrites, {});
  assert.equal(
    hasPendingSettingsDraft({
      loadFailed: false,
      form: draft.env.form,
      baseline: draftBaseline,
    }),
    true,
  );
  const draftResult = await draft.flow.save();
  assert.equal(draftResult.ok, true);
  assert.deepEqual(draft.env.updateCalls[0].options.changedKeys.sort(), [
    "monitorIntervalSec",
    "theme",
  ]);

  // 3) 已确认成功的顶栏写入保留为外部覆盖并继续排除撤销；权威回填不能覆盖其后新草稿
  const confirmed = makeFlow(initial);
  confirmed.flow.syncExternal({ theme: "dark" });
  confirmed.flow.confirmExternal({ theme: "dark" });
  confirmed.flow.syncExternal({ theme: "light" });
  confirmed.flow.reconcileExternal({ theme: "dark" });
  assert.equal(confirmed.env.form.theme, "dark");
  assert.equal(parseSettingsBaseline(confirmed.env.baselineJson).theme, "dark");
  assert.deepEqual(confirmed.journal.snapshot().externalWrites, { theme: "dark" });
  confirmed.flow.patchForm({ theme: "system" });
  confirmed.flow.reconcileExternal({ theme: "dark" });
  assert.equal(confirmed.env.form.theme, "system");
  assert.equal(parseSettingsBaseline(confirmed.env.baselineJson).theme, "dark");
  assert.deepEqual(confirmed.journal.snapshot().externalWrites, { theme: "dark" });
  assert.equal(
    hasPendingSettingsDraft({
      loadFailed: false,
      form: confirmed.env.form,
      baseline: parseSettingsBaseline(confirmed.env.baselineJson),
    }),
    true,
  );

  // 4) 顶栏同键写入失败不能把用户自己在设置页保存的同键改动从撤销中剔除
  const sameKey = makeFlow(initial);
  const pendingSame = deferred();
  sameKey.env.updateImpl = () => pendingSame.promise;
  sameKey.flow.patchForm({ theme: "dark" });
  const sameRun = sameKey.flow.save();
  sameKey.flow.syncExternal({ theme: "dark" });
  // 设置保存先成功落库 dark；顶栏随后失败但权威持久值仍是 dark
  sameKey.flow.reconcileExternal({ theme: "dark" });
  pendingSame.resolve({
    settings: { ...initial, theme: "dark" },
    proxyRevision: 3,
  });
  const sameResult = await sameRun;
  assert.equal(sameResult.ok, true);
  assert.deepEqual(sameResult.undo?.before, { theme: "light" });
  assert.equal(sameResult.undo?.count, 1);
  assert.equal(sameKey.env.form.theme, "dark");
  assert.equal(parseSettingsBaseline(sameKey.env.baselineJson).theme, "dark");
});

test("R-02 浮层撤销丢弃草稿保留外部偏好来源：失败回填不产生假脏，后续离页无多余写入", async () => {
  const initial = baseSettings();
  const { env, flow, journal } = makeFlow(initial);
  flow.patchForm({ notifyEnabled: false });
  flow.syncExternal({ theme: "dark" });
  assert.equal(env.form.notifyEnabled, false);
  assert.equal(env.form.theme, "dark");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");

  // 点击浮层「撤销更改」：只丢弃用户草稿，顶栏未确认主题来源仍为 external。
  flow.discardFormDrafts();
  assert.equal(env.form.notifyEnabled, true);
  assert.equal(env.form.theme, "dark");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
  assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });

  // 顶栏主题写入随后失败并回填权威 light：表单/基线一起回滚，不出现假脏。
  flow.reconcileExternal({ theme: "light" });
  assert.equal(env.form.theme, "light");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "light");
  assert.equal(env.form.notifyEnabled, true);
  assert.deepEqual(journal.snapshot().externalWrites, {});
  assert.equal(
    hasPendingSettingsDraft({
      loadFailed: false,
      form: env.form,
      baseline: parseSettingsBaseline(env.baselineJson),
    }),
    false,
  );
  const clean = await flow.save();
  assert.deepEqual(clean, { ok: true, undo: null, hasPendingDraft: false });
  assert.equal(env.updateCalls.length, 0, "discard + failed preference must not write on leave");

  // 撤销后又真实编辑同一字段：新草稿必须保留，失败回填只更新基线。
  flow.syncExternal({ theme: "dark" });
  flow.patchForm({ notifyEnabled: false });
  flow.discardFormDrafts();
  flow.patchForm({ theme: "system" });
  flow.reconcileExternal({ theme: "light" });
  assert.equal(env.form.theme, "system");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "light");
  assert.equal(env.form.notifyEnabled, true);
  assert.equal(
    hasPendingSettingsDraft({
      loadFailed: false,
      form: env.form,
      baseline: parseSettingsBaseline(env.baselineJson),
    }),
    true,
  );
  const next = await flow.save();
  assert.equal(next.ok, true);
  assert.deepEqual(env.updateCalls[0].options.changedKeys, ["theme"]);
});

test("R-03 保存期间即时设置基线写入不被后端旧回包覆盖，也不制造延迟草稿", async () => {
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow, journal } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
  });
  flow.patchForm({ monitorIntervalSec: 60 });
  const saveRun = flow.save();
  // 保存期间即时设置 closeAction 成功落库并更新基线（不经过延迟草稿）。
  const immediate = { closeAction: "quit" };
  env.form = { ...env.form, ...immediate };
  env.baselineJson = JSON.stringify({
    ...parseSettingsBaseline(env.baselineJson),
    ...immediate,
  });
  journal.recordForm(immediate);
  journal.recordBaseline(immediate);
  pendingUpdate.resolve({
    settings: { ...initial, monitorIntervalSec: 60, closeAction: "tray" },
    proxyRevision: 3,
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.equal(env.form.closeAction, "quit");
  assert.equal(parseSettingsBaseline(env.baselineJson).closeAction, "quit");
  assert.equal(env.form.monitorIntervalSec, 60);
  assert.equal(parseSettingsBaseline(env.baselineJson).monitorIntervalSec, 60);
  assert.deepEqual(result.undo?.before, { monitorIntervalSec: 30 });
});

test("R-03 确认快照按字段提交顺序：后续确认偏好覆盖旧保存结果，未确认预览不污染 onSaved", async () => {
  const initial = baseSettings();
  const runtimePending = deferred();
  const { env, flow, confirmation } = makeFlow(initial, {
    settingsUpdate: async () => ({
      settings: {
        ...initial,
        theme: "dark",
        proxyEnabled: true,
        proxyUrl: "http://127.0.0.1:8080",
      },
      proxyRevision: 4,
    }),
    proxyRuntime: () => runtimePending.promise,
  });
  flow.patchForm({
    theme: "dark",
    proxyEnabled: true,
    proxyUrl: "http://127.0.0.1:8080",
  });
  const saveRun = flow.save();
  await tick();
  // 等待运行快照期间：顶栏主题写入确认成功（顺序晚于本次保存），语言仍只是未确认预览。
  flow.syncExternal({ theme: "light", language: "en-US" });
  flow.confirmExternal({ theme: "light" });
  confirmation.rememberConfirmedField("theme", "light", 2);
  runtimePending.resolve({ configRevision: 4 });
  const result = await saveRun;

  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  // 提交时同步 dark，之后顶栏独立确认 light。等待结束时不再重放旧设置。
  assert.equal(env.savedCallbacks.length, 1);
  assert.equal(env.savedCallbacks.at(-1).theme, "dark");
  assert.equal(confirmation.getConfirmedField("theme"), "light");
  assert.equal(env.savedCallbacks.at(-1).language, "zh-CN");
  assert.equal(env.savedCallbacks.at(-1).proxyUrl, "http://127.0.0.1:8080");
  // UI 表单/基线保留乐观预览（语言 en-US），但确认快照仍为 zh-CN。
  assert.equal(env.form.theme, "light");
  assert.equal(env.form.language, "en-US");
  assert.equal(parseSettingsBaseline(env.baselineJson).language, "en-US");
  assert.equal(confirmation.getConfirmedField("language"), "zh-CN");
  // 已确认成功的顶栏主题覆盖从撤销中剔除，只撤销代理字段。
  assert.deepEqual(result.undo?.before, { proxyEnabled: false, proxyUrl: "" });
  assert.equal(result.undo?.count, 2);
  assert.equal(result.undo?.proxyRevision, 4);
});

test("R-03 顶栏确认失败且回读失败时撤销仍保留真实前值，不把未确认预览当已确认", async () => {
  const initial = baseSettings();
  const pendingUpdate = deferred();
  const { env, flow, confirmation } = makeFlow(initial, {
    settingsUpdate: () => pendingUpdate.promise,
  });
  flow.patchForm({ theme: "dark", monitorIntervalSec: 60 });
  const saveRun = flow.save();
  flow.syncExternal({ theme: "light" });
  // 顶栏写入尚未确认：撤销保留 theme 的真实已确认前值 light 与 monitor。
  pendingUpdate.resolve({
    settings: { ...initial, theme: "dark", monitorIntervalSec: 60 },
    proxyRevision: 3,
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(result.hasPendingDraft, false);
  assert.deepEqual(result.undo?.before, { theme: "light", monitorIntervalSec: 30 });
  assert.equal(result.undo?.count, 2);
  // 顶栏随后失败并回填权威 light：基线/表单回滚，确认快照更新为权威 light。
  confirmation.rememberConfirmedField("theme", "light", 2);
  flow.reconcileExternal({ theme: "light" });
  assert.equal(env.form.theme, "light");
  assert.equal(parseSettingsBaseline(env.baselineJson).theme, "light");
  assert.equal(confirmation.getConfirmedField("theme"), "light");
  assert.equal(confirmation.getConfirmedField("monitorIntervalSec"), 60);
});

test("R-03 外部写入成功安全补齐新挂载设置页：保护用户草稿、更晚预览、更新确认与失效预览", () => {
  const initial = baseSettings();

  // A) 挂载读到旧值（未收到同步预览），成功确认后补齐表单与持久基线。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    confirmation.rememberConfirmedField("theme", "dark", 1);
    flow.confirmExternal({ theme: "dark" }, 1);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
    assert.deepEqual(journal.snapshot().formWrites, { theme: "dark" });
  }

  // B) 用户挂载后改了同键草稿：成功确认只更新基线/外部覆盖，不清空草稿。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    flow.patchForm({ theme: "system" });
    confirmation.rememberConfirmedField("theme", "dark", 1);
    flow.confirmExternal({ theme: "dark" }, 1);
    assert.equal(env.form.theme, "system");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.snapshot().formWrites, { theme: "system" });
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
    assert.equal(
      hasPendingSettingsDraft({
        loadFailed: false,
        form: env.form,
        baseline: parseSettingsBaseline(env.baselineJson),
      }),
      true,
    );
  }

  // C) 表单里已有更晚外部预览：较早确认不覆盖预览/基线，待更晚确认生效。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    flow.syncExternal({ theme: "dark" });
    confirmation.rememberConfirmedField("theme", "system", 1);
    flow.confirmExternal({ theme: "system" }, 1);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });

    confirmation.rememberConfirmedField("theme", "dark", 2);
    flow.confirmExternal({ theme: "dark" }, 2);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
    assert.equal(confirmation.getConfirmedOrder("theme"), 2);
  }

  // D) 被更晚用户操作取代的旧成功（supersededKeys）：只记确认日志，不覆盖表单/基线。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    confirmation.rememberConfirmedField("theme", "dark", 1);
    flow.confirmExternal({ theme: "dark" }, 1, { supersededKeys: ["theme"] });
    assert.equal(env.form.theme, "light");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "light");
    assert.deepEqual(journal.snapshot().externalWrites, {});
    assert.deepEqual(journal.confirmedExternalKeysAfter(0), ["theme"]);

    confirmation.rememberConfirmedField("theme", "dark", 2);
    flow.confirmExternal({ theme: "dark" }, 2);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
  }

  // E) 更晚确认已落定：更早的迟到成功不能覆盖新确认值或回退确认顺序。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    confirmation.rememberConfirmedField("theme", "dark", 2);
    flow.confirmExternal({ theme: "dark" }, 2);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    flow.confirmExternal({ theme: "light" }, 1);
    assert.equal(env.form.theme, "dark");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "dark");
    assert.deepEqual(journal.confirmedExternalKeysAfter(2), []);
    assert.deepEqual(journal.confirmedExternalKeysAfter(1), ["theme"]);
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
  }

  // F) 挂载加载中（表单尚未建立）已有更晚外部预览：较早确认不能覆盖 journal 预览。
  {
    const { env, flow, journal, confirmation } = makeFlow(initial);
    env.form = null;
    env.baselineJson = "";
    flow.syncExternal({ theme: "dark" });
    confirmation.rememberConfirmedField("theme", "system", 1);
    flow.confirmExternal({ theme: "system" }, 1);
    assert.equal(env.form, null);
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });

    confirmation.rememberConfirmedField("theme", "dark", 2);
    flow.confirmExternal({ theme: "dark" }, 2);
    assert.equal(env.form, null);
    assert.deepEqual(journal.snapshot().externalWrites, { theme: "dark" });
  }
});

test("R-03 同键外部写入早于保存确认：旧外部值不覆盖本次保存基线，撤销保留真实前值", async () => {
  for (const previewSynced of [false, true]) {
    const initial = baseSettings();
    const pendingUpdate = deferred();
    const { env, flow, journal, confirmation } = makeFlow(initial, {
      settingsUpdate: () => pendingUpdate.promise,
    });
    // 外部写入 1 已排队未完成（如顶栏深色慢写），写入顺序 1。
    const externalOrder = confirmation.nextWriteOrder();
    assert.equal(externalOrder, 1);
    if (previewSynced) flow.syncExternal({ theme: "dark" });
    // 用户在表单把同键改为跟随系统并发起保存 2（写入顺序 2，beginSave 清空日志）。
    flow.patchForm({ theme: "system" });
    const saveRun = flow.save();
    assert.deepEqual(env.updateCalls[0].patch, { theme: "system" });
    assert.deepEqual(env.updateCalls[0].options, { changedKeys: ["theme"] });

    // 保存 2 仍在途，写入 1 先成功回调：旧外部值不能重新写入本次保存的 externalWrites。
    confirmation.rememberConfirmedFields({ ...initial, theme: "dark" }, ["theme"], externalOrder);
    flow.confirmExternal({ theme: "dark" }, externalOrder);
    assert.equal(env.form.theme, "system", `previewSynced=${previewSynced}`);
    assert.deepEqual(
      journal.snapshot().externalWrites,
      {},
      `older confirmation must not pollute active save journal (previewSynced=${previewSynced})`,
    );

    // 保存 2 最后成功落库 system：表单/基线一致，无假脏，撤销前值为已确认的 dark。
    pendingUpdate.resolve({
      settings: { ...initial, theme: "system" },
      proxyRevision: 4,
      previousSettings: { ...initial, theme: "dark" },
    });
    const result = await saveRun;
    assert.equal(result.ok, true, `previewSynced=${previewSynced}`);
    assert.equal(result.hasPendingDraft, false, `previewSynced=${previewSynced}`);
    assert.equal(env.form.theme, "system");
    assert.equal(parseSettingsBaseline(env.baselineJson).theme, "system");
    assert.equal(
      hasPendingSettingsDraft({
        loadFailed: false,
        form: env.form,
        baseline: parseSettingsBaseline(env.baselineJson),
      }),
      false,
    );
    assert.equal(confirmation.getConfirmedField("theme"), "system");
    assert.equal(confirmation.getConfirmedOrder("theme"), 2);
    assert.deepEqual(result.undo?.before, { theme: "dark" });
    assert.equal(result.undo?.count, 1);
    assert.deepEqual(env.successes, ["settings.savedAll:zh-CN"]);
  }
});

test("纯合并函数与撤销过滤：同键改回和代理版本绑定保持精确", () => {
  const previous = baseSettings();
  const formAtStart = {
    ...previous,
    theme: "dark",
    proxyUrl: "http://127.0.0.1:8080",
  };
  const saved = { ...formAtStart };
  const applied = applySettingsSaveResult({
    previous,
    formAtStart,
    formNow: { ...formAtStart, theme: "light", monitorIntervalSec: 60 },
    baselineNow: { ...previous, theme: "light" },
    saved,
    journal: {
      formWrites: { theme: "light", monitorIntervalSec: 60 },
      externalWrites: { theme: "light" },
    },
  });
  assert.equal(applied.nextForm.theme, "light");
  assert.equal(applied.nextBaseline.theme, "light");
  assert.equal(applied.nextForm.monitorIntervalSec, 60);
  assert.equal(applied.nextBaseline.monitorIntervalSec, 30);

  const undo = buildSettingsUndo(
    previous,
    { theme: "dark", proxyUrl: "http://127.0.0.1:8080" },
    7,
    { excludedKeys: new Set(["theme"]) },
  );
  assert.deepEqual(undo, {
    before: { proxyUrl: "" },
    count: 1,
    proxyRevision: 7,
  });

  const fullUndo = {
    before: { theme: "light", proxyUrl: "", language: "zh-CN" },
    count: 3,
    proxyRevision: 7,
  };
  assert.equal(removeSettingsUndoKeys(fullUndo, ["unrelated"]), fullUndo);
  assert.deepEqual(removeSettingsUndoKeys(fullUndo, ["theme"]), {
    before: { proxyUrl: "", language: "zh-CN" },
    count: 2,
    proxyRevision: 7,
  });
  // 代理字段被外部覆盖后不再携带 proxyRevision，避免无代理撤销却带版本。
  assert.deepEqual(removeSettingsUndoKeys(fullUndo, ["proxyUrl"]), {
    before: { theme: "light", language: "zh-CN" },
    count: 2,
  });
  assert.equal(removeSettingsUndoKeys(fullUndo, ["theme", "proxyUrl", "language"]), null);
  assert.equal(removeSettingsUndoKeys(null, ["theme"]), null);
});

test("F-I2-1 本地校验全依赖异常与双重故障：手动保存与真实离页保存零冒泡、零额外 IPC、保留草稿/核对并可重试", async () => {
  const cases = [
    { name: "getProxyConflict", key: "getProxyConflict" },
    { name: "getProxyRevision", key: "getProxyRevision" },
    { name: "setProxyConflict(conflict)", key: "setProxyConflict", env: { proxyConflict: true } },
    { name: "setProxyConflict(rev=null)", key: "setProxyConflict", env: { proxyRevision: null } },
    { name: "checkProxyUrl", key: "checkProxyUrl" },
    { name: "openProxyPage(conflict)", key: "openProxyPage", env: { proxyConflict: true } },
    { name: "openProxyPage(invalidUrl)", key: "openProxyPage", blockingUrl: true },
    { name: "translate(conflict)", key: "translate", env: { proxyConflict: true } },
    { name: "translate(invalidUrl)", key: "translate", blockingUrl: true },
    { name: "notifyError(conflict)", key: "notifyError", env: { proxyConflict: true } },
    { name: "notifyError(invalidUrl)", key: "notifyError", blockingUrl: true },
  ];
  const warnings = [];
  const origWarn = console.warn;
  console.warn = (...args) => warnings.push(args.join(" "));
  try {
    for (const tc of cases) {
      let shouldThrow = true;
      let urlBlocking = Boolean(tc.blockingUrl);
      const error = new Error(`throw:${tc.name}`);
      let h;
      h = makeFlow(baseSettings(), {
        callbacks: {
          [tc.key]: (...args) => {
            if (shouldThrow) throw error;
            if (tc.key === "getProxyConflict") return h.env.proxyConflict;
            if (tc.key === "getProxyRevision") return h.env.proxyRevision;
            if (tc.key === "setProxyConflict") {
              h.env.proxyConflict = args[0];
              return;
            }
            if (tc.key === "checkProxyUrl") return null;
            if (tc.key === "openProxyPage") {
              h.env.proxyPageOpened += 1;
              return;
            }
            if (tc.key === "translate") return String(args[0]);
            if (tc.key === "notifyError") {
              h.env.errors.push(args[0]);
              return;
            }
            return null;
          },
        },
      });
      h.env.urlCheck = () =>
        urlBlocking ? { issue: "credentials", blocking: true } : null;
      Object.assign(h.env, tc.env ?? {});
      h.flow.patchForm({ proxyUrl: "http://user:secret-pass@127.0.0.1:7890" });

      const recheckPending = deferred();
      const seqBefore = h.env.saveSeq.current;
      const revBefore = h.env.proxyRevision;
      const isRecheckCurrent = () =>
        h.env.mounted && h.env.saveSeq.current === seqBefore && h.env.proxyRevision === revBefore;
      const recheckRead = h.confirmation.readIfCurrent(() => recheckPending.promise, isRecheckCurrent);

      // (A) 手动保存：同步抛错被捕获为失败结果，保留草稿与核对。
      const manualPromise = h.flow.save();
      assert.ok(manualPromise instanceof Promise, `${tc.name}: manual save returns a Promise`);
      const manualResult = await manualPromise;
      assert.deepEqual(
        manualResult,
        { ok: false, undo: null, hasPendingDraft: true },
        `${tc.name}: manual save result`,
      );
      assert.equal(h.env.saveSeq.current, seqBefore, `${tc.name}: saveSeq must not advance`);
      assert.equal(h.env.updateCalls.length, 0, `${tc.name}: zero settingsUpdate IPC`);
      assert.equal(h.env.runtimeCalls, 0, `${tc.name}: zero proxyRuntime IPC`);
      assert.equal(h.env.saving, false, `${tc.name}: saving flag cleared`);
      assert.equal(h.savingRef.current, null, `${tc.name}: savingRef cleared`);
      assert.equal(h.env.form.proxyUrl, "http://user:secret-pass@127.0.0.1:7890");
      if (tc.key === "notifyError") {
        assert.deepEqual(h.env.errors, [], `${tc.name}: crashing notifier records no toast`);
      } else {
        assert.deepEqual(h.env.errors, [error], `${tc.name}: error reported once`);
      }

      // (B) 真实 createTabNavigator 经 createSettingsLeaveGuard 的离页保存。
      let tab = "settings";
      let dirty = true;
      const navErrors = [];
      const navSaved = [];
      const nav = createTabNavigator({
        navSeq: { current: 0 },
        isMounted: () => true,
        getTab: () => tab,
        getRoomFiles: () => null,
        getSettingsDirty: () => dirty,
        saveSettings: () => h.flow.save({ quiet: true }),
        onSettingsSaved: (undo, pendingDraft) => {
          navSaved.push({ undo, pendingDraft });
          if (!pendingDraft) dirty = false;
        },
        onSettingsClean: () => {
          dirty = false;
        },
        clearSettingsUndo: () => {},
        setTab: (next) => {
          tab = next;
        },
        setRoomFiles: () => {},
        preloadFilesPage: () => {},
        listRooms: async () => [],
        listRemovedRooms: async () => [],
        onMissingRoomFiles: () => {},
        onError: (e) => navErrors.push(e),
      });
      await nav.requestTab("monitor");
      assert.equal(tab, "settings", `${tc.name}: navigator stays on settings`);
      assert.equal(dirty, true, `${tc.name}: draft stays dirty`);
      assert.deepEqual(navErrors, [], `${tc.name}: guard must not report a duplicate error`);
      assert.deepEqual(navSaved, [], `${tc.name}: no undo published on failure`);
      assert.equal(h.env.saveSeq.current, seqBefore);
      assert.equal(h.env.updateCalls.length, 0);
      assert.equal(h.env.runtimeCalls, 0);
      assert.equal(h.env.saving, false);
      assert.equal(h.savingRef.current, null);
      assert.equal(
        h.env.form.proxyUrl,
        "http://user:secret-pass@127.0.0.1:7890",
        `${tc.name}: draft stays intact after leave failure`,
      );

      // (B2) 直接经 createSettingsLeaveGuard 离页保存同样失败且不冒泡。
      let guardSaved = 0;
      const guardErrors = [];
      const guard = createSettingsLeaveGuard({
        getTab: () => tab,
        isDirty: () => dirty,
        save: () => h.flow.save({ quiet: true }),
        onSaved: () => {
          guardSaved += 1;
        },
        onError: (e) => guardErrors.push(e),
      });
      const outcome = await guard.prepareLeave();
      assert.deepEqual(outcome, { kind: "failed" }, `${tc.name}: direct leave guard outcome`);
      assert.equal(guardSaved, 0);
      assert.deepEqual(guardErrors, []);
      assert.equal(h.env.updateCalls.length, 0);
      assert.equal(h.env.runtimeCalls, 0);

      // 在途「重新核对」读取不被预检异常作废。
      assert.equal(isRecheckCurrent(), true, `${tc.name}: in-flight recheck stays current`);
      recheckPending.resolve(baseSettings({ proxyUrl: "http://127.0.0.1:9000" }));
      const rechecked = await recheckRead;
      assert.equal(rechecked.proxyUrl, "http://127.0.0.1:9000");
      assert.equal(h.env.saveSeq.current, seqBefore);

      // 故障恢复后重试保存成功并精确绑定新代理版本。
      shouldThrow = false;
      urlBlocking = false;
      h.env.proxyConflict = false;
      h.env.proxyRevision = 5;
      h.flow.patchForm({ proxyUrl: "http://127.0.0.1:7891" });
      const retry = await h.flow.save();
      assert.equal(retry.ok, true, `${tc.name}: retry succeeds`);
      assert.equal(h.env.updateCalls.length, 1);
      assert.equal(h.env.updateCalls[0].options.proxyRevision, 5);
      assert.deepEqual(h.env.rememberedRevisions, [6]);
    }

    // checkProxyUrl 返回对象的 blocking getter 抛错。
    {
      const getterError = new Error("getter blocking boom");
      const h = makeFlow(baseSettings(), {
        callbacks: {
          checkProxyUrl: () => ({
            get blocking() {
              throw getterError;
            },
            issue: "invalid",
          }),
        },
      });
      h.flow.patchForm({ proxyUrl: "http://127.0.0.1:7890" });
      const result = await h.flow.save();
      assert.deepEqual(result, { ok: false, undo: null, hasPendingDraft: true });
      assert.deepEqual(h.env.errors, [getterError]);
      assert.equal(h.env.updateCalls.length, 0);
      assert.equal(h.env.runtimeCalls, 0);
      assert.equal(h.savingRef.current, null);
    }

    // 双重故障：checkProxyUrl 抛错且 notifyError 自身也抛错，手动与离页均不得冒泡或重复通知。
    {
      const h = makeFlow(baseSettings(), {
        callbacks: {
          checkProxyUrl: () => {
            throw new Error("check fail");
          },
          notifyError: () => {
            throw new Error("toast crash");
          },
        },
      });
      h.flow.patchForm({ proxyUrl: "http://user:supersecret@127.0.0.1:7890" });
      const result = await h.flow.save();
      assert.deepEqual(result, { ok: false, undo: null, hasPendingDraft: true });
      assert.equal(h.env.updateCalls.length, 0);
      assert.equal(h.env.runtimeCalls, 0);
      assert.equal(h.savingRef.current, null);
      assert.equal(h.env.form.proxyUrl, "http://user:supersecret@127.0.0.1:7890");
      let tab = "settings";
      let dirty = true;
      const navErrors = [];
      const nav = createTabNavigator({
        navSeq: { current: 0 },
        isMounted: () => true,
        getTab: () => tab,
        getRoomFiles: () => null,
        getSettingsDirty: () => dirty,
        saveSettings: () => h.flow.save({ quiet: true }),
        onSettingsSaved: () => {},
        clearSettingsUndo: () => {},
        setTab: (next) => {
          tab = next;
        },
        setRoomFiles: () => {},
        preloadFilesPage: () => {},
        listRooms: async () => [],
        listRemovedRooms: async () => [],
        onMissingRoomFiles: () => {},
        onError: (e) => navErrors.push(e),
      });
      await nav.requestTab("monitor");
      assert.equal(tab, "settings");
      assert.equal(dirty, true);
      assert.deepEqual(navErrors, []);
      assert.equal(h.env.updateCalls.length, 0);
    }

    for (const warning of warnings) {
      assert.equal(warning.includes("secret"), false, `warning leaked credential: ${warning}`);
      assert.equal(warning.includes("supersecret"), false, `warning leaked credential: ${warning}`);
      assert.equal(warning.includes("127.0.0.1"), false, `warning leaked URL: ${warning}`);
    }
  } finally {
    console.warn = origWarn;
  }
});

test("F-L1-1 新写回包未改字段的新值同步确认缓存且不提升写序", async () => {
  const initial = baseSettings();
  const pending = deferred();
  const h = makeFlow(initial, {
    settingsUpdate: () => pending.promise,
  });
  h.flow.patchForm({ theme: "dark" });
  const saveRun = h.flow.save();
  pending.resolve({
    settings: { ...initial, theme: "dark", notifyEnabled: false },
    proxyRevision: 4,
  });
  const result = await saveRun;
  assert.equal(result.ok, true);
  assert.equal(h.env.savedCallbacks[0].notifyEnabled, false);
  assert.equal(h.confirmation.getConfirmedField("notifyEnabled"), false);
  assert.equal(h.confirmation.getConfirmedOrder("notifyEnabled"), 0);
  assert.equal(h.confirmation.getConfirmedField("theme"), "dark");
  assert.equal(h.confirmation.getConfirmedOrder("theme"), 1);
});

test("F-L1-2 真实串行队列：等待 proxyRuntime 期间顶栏失败回读晚到，撤销剔除被覆盖键并保留同值撤销", async () => {
  for (const [label, freshTheme, expectedBefore] of [
    [
      "superseded",
      "system",
      { proxyUrl: "" },
    ],
    [
      "same-committed-value",
      "dark",
      { proxyUrl: "", theme: "light" },
    ],
  ]) {
    let queue = Promise.resolve();
    const enqueue = (fn) => {
      const result = queue.then(fn);
      queue = result.then(
        () => undefined,
        () => undefined,
      );
      return result;
    };
    const initial = baseSettings();
    const runtimeWait = deferred();
    const readbackWait = deferred();
    const h = makeFlow(initial, {
      settingsUpdate: (patch) =>
        enqueue(async () => ({
          settings: { ...initial, ...patch },
          proxyRevision: 4,
          previousSettings: { ...initial },
        })),
      proxyRuntime: () => runtimeWait.promise,
    });
    h.flow.patchForm({ proxyUrl: "http://127.0.0.1:7890", theme: "dark" });
    const savePromise = h.flow.save({ quiet: true });
    await tick();
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1, label);

    // 等待运行快照期间顶栏再次写 theme，经同一串行队列立即失败并开始回读。
    let reads = 0;
    const persistence = createPreferencePersistence({
      writePreferences: () => enqueue(() => Promise.reject(new Error("pref fail"))),
      readSettings: () => {
        reads += 1;
        return readbackWait.promise;
      },
      getIntentVersion: () => 0,
      confirmation: h.confirmation,
      getKnownSettings: () => ({ ...h.env.form }),
      acceptSettings: () => {},
      onExternalConfirmed: (patch, order, info) => {
        h.flow.confirmExternal(patch, order, { supersededKeys: info?.supersededFields });
      },
      onSettingsAuthoritative: (patch) => h.flow.reconcileExternal(patch),
      onError: () => {},
      onThemeSuccess: () => {},
      onLanguageSuccess: () => {},
      onThemeReconcile: () => {},
      onLanguageReconcile: () => {},
    });
    h.flow.syncExternal({ theme: "light" });
    persistence.persist({ theme: "light" });
    await tick();
    assert.equal(reads, 1, label);
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1, label);

    // 更晚纯读先落地；顶栏失败回读晚到只更新 recoveredThrough，不推进 orders。
    h.confirmation.applyRead(
      { ...initial, proxyUrl: "http://127.0.0.1:7890", theme: freshTheme },
      h.confirmation.beginRead(),
    );
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1, label);
    readbackWait.resolve({
      ...initial,
      proxyUrl: "http://127.0.0.1:7890",
      theme: "dark",
    });
    await tick();
    h.flow.reconcileExternal({ theme: freshTheme });
    assert.equal(h.confirmation.getConfirmedOrder("theme"), 1, label);

    runtimeWait.resolve({ configRevision: 4 });
    const result = await savePromise;
    assert.equal(result.ok, true, label);
    assert.deepEqual(result.undo?.before, expectedBefore, label);
  }
});
