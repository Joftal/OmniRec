// 分平台代理设置页前端回归：
// 1) settingsDiff 数组规范化比较；2) 地址校验与凭据粘贴拦截；3) 代理运行快照订阅/乱序/合并刷新；
// 4) 代理页面源码约束与中英文 proxy.* 文案完整性。所有依赖均为本地合成数据，不访问网络或真实应用。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";

import {
  PROXY_SETTING_KEYS,
  countDeferredSettingChanges,
  normalizeSettingValue,
  settingValuesEqual,
  settingsChanges,
} from "../src/features/settings/settingsDiff.ts";
import {
  buildSettingsUndo,
  buildUndoSettingsUpdate,
  isProxyConflictError,
  normalizeSettingsUpdateResult,
} from "../src/features/settings/settingsUndo.ts";

// Node 直接加载 src/lib/proxy.ts 时，把它的 "./ipc" 依赖映射到测试桩；每个用例用 query 取独立模块实例。
const IPC_STUB_SOURCE = `
export const onProxyChanged = (handler) => globalThis.__proxyIpcStub.onProxyChanged(handler);
export const proxyRuntime = () => globalThis.__proxyIpcStub.proxyRuntime();
export const proxyRecheck = (platform, targetId) => globalThis.__proxyIpcStub.proxyRecheck(platform, targetId);
`;
const IPC_STUB_URL = "data:text/javascript;base64," + Buffer.from(IPC_STUB_SOURCE).toString("base64");
// 直接加载 src/lib/ipc.ts 测 settingsUpdate 的合并与原子回包解析时，替换它的运行时依赖。
const SETTINGS_INVOKE_STUB_URL =
  "data:text/javascript;base64," +
  Buffer.from("export const invoke = (command, args) => globalThis.__settingsIpcStub.invoke(command, args);").toString("base64");
const SETTINGS_EVENT_STUB_URL =
  "data:text/javascript;base64," + Buffer.from("export const listen = () => Promise.resolve(() => {});").toString("base64");
const SETTINGS_DESCRIBE_STUB_URL =
  "data:text/javascript;base64," + Buffer.from("export function describeError(error) { return String(error); }").toString("base64");
const SETTINGS_DIFF_URL = new URL("../src/features/settings/settingsDiff.ts", import.meta.url).href;
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./ipc" && context.parentURL?.includes("/src/lib/proxy.ts")) {
      return { url: IPC_STUB_URL, shortCircuit: true };
    }
    if (context.parentURL?.includes("/src/lib/ipc.ts")) {
      if (specifier === "./invoke") return { url: SETTINGS_INVOKE_STUB_URL, shortCircuit: true };
      if (specifier === "@tauri-apps/api/event") {
        return { url: SETTINGS_EVENT_STUB_URL, shortCircuit: true };
      }
      if (specifier === "./describeError") {
        return { url: SETTINGS_DESCRIBE_STUB_URL, shortCircuit: true };
      }
      if (specifier === "../features/settings/settingsDiff") {
        return { url: SETTINGS_DIFF_URL, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
});

let proxyModuleCase = 0;
async function loadProxyModule() {
  proxyModuleCase += 1;
  return import(`../src/lib/proxy.ts?proxy-test=${proxyModuleCase}`);
}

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

function snapshot(revision, configRevision, extra = {}) {
  return {
    revision,
    configRevision,
    enabled: false,
    platforms: [],
    error: null,
    entries: [],
    ...extra,
  };
}

const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));

function flatten(value, prefix = "", out = new Map()) {
  for (const [key, child] of Object.entries(value)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) flatten(child, next, out);
    else out.set(next, child);
  }
  return out;
}

const zhFlat = flatten(zh);
const enFlat = flatten(en);

// ---- settingsDiff ----

test("settingsChanges 与脏计数共用规范化比较：平台集合忽略顺序重复，其他数组按内容比较", () => {
  const base = {
    proxyEnabled: false,
    proxyUrl: "",
    proxyPlatforms: ["douyu", "bilibili"],
    theme: "light",
    closeAction: "tray",
    preventSleep: false,
  };
  // 平台数组：顺序、重复都不算修改。
  assert.equal(
    countDeferredSettingChanges(base, { ...base, proxyPlatforms: ["bilibili", "douyu"] }),
    0,
  );
  assert.equal(
    countDeferredSettingChanges(base, { ...base, proxyPlatforms: ["douyu", "bilibili", "douyu"] }),
    0,
  );
  assert.deepEqual(settingsChanges(base, { ...base, proxyPlatforms: ["bilibili", "douyu"] }), {});
  // 真正增删平台、开关、地址都要计入。
  assert.equal(
    countDeferredSettingChanges(base, { ...base, proxyPlatforms: ["bilibili", "douyu", "huya"] }),
    1,
  );
  assert.deepEqual(
    settingsChanges(base, { ...base, proxyEnabled: true, proxyUrl: "http://127.0.0.1:7890" }),
    { proxyEnabled: true, proxyUrl: "http://127.0.0.1:7890" },
  );
  assert.deepEqual(PROXY_SETTING_KEYS, ["proxyEnabled", "proxyUrl", "proxyPlatforms"]);

  // 普通数组按元素内容顺序比较；对象按键排序比较；undefined 与缺省字段视为不同。
  assert.equal(settingValuesEqual("other", ["a", "b"], ["a", "b"]), true);
  assert.equal(settingValuesEqual("other", ["a", "b"], ["b", "a"]), false);
  assert.equal(settingValuesEqual("other", { a: 1, b: [2, 3] }, { b: [2, 3], a: 1 }), true);
  assert.equal(settingValuesEqual("other", undefined, null), false);
  assert.deepEqual(normalizeSettingValue("proxyPlatforms", ["b", "a", "b"]), ["a", "b"]);

  // 即时偏好不计入脏状态（保持原有 UI 回归语义）。
  assert.equal(
    countDeferredSettingChanges(base, { ...base, closeAction: "quit", preventSleep: true }),
    0,
  );
});

// ---- 保存后撤销：精确版本绑定、只撤销已变字段 ----

test("settings_update 原子回包解析兼容旧版裸 Settings，缺失或非法版本不猜测", () => {
  const settings = { theme: "light", proxyUrl: "http://127.0.0.1:7890" };
  assert.deepEqual(normalizeSettingsUpdateResult(settings), { settings, proxyRevision: null });
  assert.deepEqual(normalizeSettingsUpdateResult({ settings, proxyRevision: 7 }), {
    settings,
    proxyRevision: 7,
  });
  assert.deepEqual(normalizeSettingsUpdateResult({ settings, proxyRevision: 0 }), {
    settings,
    proxyRevision: 0,
  });
  assert.deepEqual(normalizeSettingsUpdateResult({ settings, configRevision: 6 }), {
    settings,
    proxyRevision: 6,
  });
  for (const bad of [undefined, null, -1, 1.5, Number.NaN, "3"]) {
    assert.deepEqual(normalizeSettingsUpdateResult({ settings, proxyRevision: bad }), {
      settings,
      proxyRevision: null,
    });
  }
  assert.throws(() => normalizeSettingsUpdateResult(null));
  assert.throws(() => normalizeSettingsUpdateResult([]));
  assert.throws(() => normalizeSettingsUpdateResult("settings"));
});

test("buildSettingsUndo/buildUndoSettingsUpdate 只保留已变字段并仅在涉及代理字段时附带精确版本", () => {
  const previous = {
    theme: "light",
    language: "zh-CN",
    notifyEnabled: true,
    proxyEnabled: false,
    proxyUrl: "http://127.0.0.1:7890",
    proxyPlatforms: ["bilibili"],
    closeAction: "tray",
    preventSleep: false,
  };
  const edited = {
    ...previous,
    theme: "dark",
    proxyUrl: "http://127.0.0.1:8080",
    proxyPlatforms: ["douyu", "bilibili", "douyu"],
    closeAction: "quit",
    preventSleep: true,
  };
  const changed = settingsChanges(previous, edited);
  const undo = buildSettingsUndo(previous, changed, 12);
  assert.deepEqual(undo.before, {
    theme: "light",
    proxyUrl: "http://127.0.0.1:7890",
    proxyPlatforms: ["bilibili"],
  });
  assert.equal(undo.count, 3);
  assert.equal(undo.proxyRevision, 12);

  const request = buildUndoSettingsUpdate(undo);
  assert.ok(request);
  assert.deepEqual(request.patch, undo.before);
  assert.deepEqual([...request.options.changedKeys].sort(), [
    "proxyPlatforms",
    "proxyUrl",
    "theme",
  ]);
  assert.equal(request.options.proxyRevision, 12);
  // 无关设置绝不进入撤销请求。
  for (const key of ["language", "notifyEnabled", "proxyEnabled", "closeAction", "preventSleep"]) {
    assert.equal(key in request.patch, false, `${key} 不应被撤销`);
    assert.equal(request.options.changedKeys.includes(key), false, `${key} 不应进入 changedKeys`);
  }

  // 只改非代理字段：撤销不携带 proxyRevision，不触发代理版本冲突，也不触碰代理设置。
  const themeChanged = settingsChanges(previous, { ...previous, theme: "dark" });
  const themeUndo = buildSettingsUndo(previous, themeChanged, 12);
  assert.deepEqual(themeUndo, { before: { theme: "light" }, count: 1 });
  assert.equal("proxyRevision" in themeUndo, false);
  const themeRequest = buildUndoSettingsUpdate(themeUndo);
  assert.deepEqual(themeRequest, {
    patch: { theme: "light" },
    options: { changedKeys: ["theme"] },
  });
  assert.equal("proxyRevision" in themeRequest.options, false);

  // 平台仅顺序/重复变化不算用户修改；即时落库字段与未变值都不进入撤销。
  assert.deepEqual(
    settingsChanges(previous, { ...previous, proxyPlatforms: ["bilibili", "bilibili"] }),
    {},
  );
  assert.deepEqual(buildSettingsUndo(previous, { theme: "light" }, 12), { before: {}, count: 0 });
  assert.deepEqual(buildSettingsUndo(previous, { closeAction: "quit", preventSleep: true }, 12), {
    before: {},
    count: 0,
  });

  // 旧版后端没有精确版本：代理字段绝不猜测版本撤销；混改时只安全撤销非代理字段。
  const proxyOnlyChanged = settingsChanges(previous, {
    ...previous,
    proxyUrl: "http://127.0.0.1:8080",
  });
  const legacyProxyOnly = buildSettingsUndo(previous, proxyOnlyChanged, null);
  assert.deepEqual(legacyProxyOnly, { before: {}, count: 0 });
  assert.equal(buildUndoSettingsUpdate(legacyProxyOnly), null);
  const legacyMixed = buildSettingsUndo(
    previous,
    { proxyUrl: "http://127.0.0.1:8080", theme: "dark" },
    null,
  );
  assert.deepEqual(legacyMixed, { before: { theme: "light" }, count: 1 });
  assert.equal("proxyRevision" in legacyMixed, false);

  // 防御：被篡改或旧快照含代理字段但无有效版本时拒绝发送，不退化回无版本覆盖。
  assert.equal(
    buildUndoSettingsUpdate({
      before: { proxyUrl: "http://127.0.0.1:7890" },
      count: 1,
    }),
    null,
  );
  for (const bad of [-1, 1.5, Number.NaN]) {
    assert.equal(
      buildUndoSettingsUpdate({
        before: { proxyUrl: "http://127.0.0.1:7890", theme: "light" },
        count: 2,
        proxyRevision: bad,
      }),
      null,
    );
  }
  // 版本 0 合法。
  assert.equal(
    buildUndoSettingsUpdate({ before: { proxyUrl: "http://127.0.0.1:7890" }, count: 1, proxyRevision: 0 })
      ?.options.proxyRevision,
    0,
  );

  assert.equal(isProxyConflictError({ code: "proxy_conflict" }), true);
  assert.equal(isProxyConflictError({ code: "proxy_unavailable" }), false);
  assert.equal(isProxyConflictError(new Error("proxy_conflict")), false);
  assert.equal(isProxyConflictError(null), false);
});

test("settingsUpdate 仅合并提交变更字段、转发 proxyRevision，并返回原子版本供撤销绑定", async () => {
  const stored = {
    theme: "dark",
    language: "en-US",
    notifyEnabled: true,
    proxyEnabled: false,
    proxyUrl: "http://127.0.0.1:7890",
    proxyPlatforms: ["bilibili"],
  };
  const calls = [];
  let mode = "atomic";
  globalThis.__settingsIpcStub = {
    invoke: async (command, args) => {
      if (command === "settings_get") return { ...stored };
      if (command === "settings_update") {
        calls.push({ command, args: structuredClone(args) });
        if (mode === "conflict") throw { code: "proxy_conflict" };
        const base = { ...stored };
        for (const key of args.changedKeys) base[key] = args.settings[key];
        if (mode === "atomic") return { settings: base, proxyRevision: 5 };
        return base;
      }
      throw new Error(`unexpected command: ${command}`);
    },
  };
  const ipc = await import("../src/lib/ipc.ts");

  const saved = await ipc.settingsUpdate(
    { proxyUrl: "http://127.0.0.1:8080", theme: "light" },
    { changedKeys: ["proxyUrl", "theme", "theme", "notInPatch"], proxyRevision: 4 },
  );
  assert.equal(calls.length, 1);
  assert.equal(calls[0].command, "settings_update");
  assert.deepEqual(calls[0].args.changedKeys, ["proxyUrl", "theme"]);
  assert.equal(calls[0].args.proxyRevision, 4);
  // 未提交的字段沿用 settings_get 读到的最新值，不被旧草稿覆盖。
  assert.equal(calls[0].args.settings.language, "en-US");
  assert.equal(calls[0].args.settings.notifyEnabled, true);
  assert.equal(calls[0].args.settings.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(calls[0].args.settings.theme, "light");
  assert.equal(saved.proxyRevision, 5);
  assert.equal(saved.settings.proxyUrl, "http://127.0.0.1:8080");
  assert.equal(saved.settings.language, "en-US");

  // 旧版回包（裸 Settings）：可继续保存，但 proxyRevision 标记为未知，不能用来绑定代理撤销。
  mode = "legacy";
  const legacy = await ipc.settingsUpdate(
    { language: "zh-CN" },
    { changedKeys: ["language"] },
  );
  assert.equal(legacy.proxyRevision, null);
  assert.equal(legacy.settings.language, "zh-CN");
  assert.equal("proxyRevision" in calls[1].args, false);
  assert.deepEqual(calls[1].args.changedKeys, ["language"]);

  // 后端拒绝旧撤销时错误原样抛给调用方，前端据此提示冲突并保持新配置。
  mode = "conflict";
  await assert.rejects(
    ipc.settingsUpdate(
      { proxyUrl: "http://127.0.0.1:7890" },
      { changedKeys: ["proxyUrl"], proxyRevision: 4 },
    ),
    (err) => isProxyConflictError(err),
  );
});

// ---- 地址校验与凭据粘贴拦截 ----

test("代理地址校验：合法样例、显式端口、前导零、严格主机名与错误码", async () => {
  const mod = await loadProxyModule();
  const { proxyUrlIssue, checkProxyUrl, isCredentialProxyPaste } = mod;

  for (const valid of [
    "http://127.0.0.1:7890",
    "https://proxy.example.com:443",
    "http://[::1]:8080",
    "http://[::ffff:127.0.0.1]:8443",
    "HTTP://Proxy.Example.COM:80/",
    "http://localhost:7890",
    "http://127.0.0.1:080",
    "http://127.0.0.1:00080/",
    "http://例子.测试:8080",
  ]) {
    assert.equal(proxyUrlIssue(valid), null, valid);
  }

  const invalidCases = [
    ["", "empty"],
    ["127.0.0.1:7890", "scheme"],
    ["https://proxy.example.com", "port_missing"],
    ["https://proxy.example.com/", "port_missing"],
    ["http://[::1]", "port_missing"],
    ["http://proxy.example.com:", "port_missing"],
    ["http://proxy.example.com:abc", "port_invalid"],
    ["http://proxy.example.com:0", "port_invalid"],
    ["http://proxy.example.com:00000", "port_invalid"],
    ["http://proxy.example.com:65536", "port_invalid"],
    ["http://proxy.example.com:+80", "port_invalid"],
    ["socks5://127.0.0.1:1080", "unsupported_scheme"],
    ["SOCKS://127.0.0.1:1080", "unsupported_scheme"],
    ["pac+http://proxy.example.com:80", "unsupported_scheme"],
    ["ftp://proxy.example.com:21", "unsupported_scheme"],
    ["http://user:pass@127.0.0.1:7890", "credentials"],
    ["http://user@127.0.0.1:7890", "credentials"],
    ["http://127.0.0.1:7890/extra", "path"],
    ["http://127.0.0.1:7890/?x=1", "path"],
    ["http://127.0.0.1:7890?x=1", "path"],
    ["http://127.0.0.1:7890#frag", "path"],
    ["http://127.0.0.1:7890//", "path"],
    ["http://proxy_host.example.com:7890", "host_invalid"],
    ["http://-bad.example.com:7890", "host_invalid"],
    ["http://bad-.example.com:7890", "host_invalid"],
    ["http://a..b.example.com:7890", "host_invalid"],
    ["http://.example.com:7890", "host_invalid"],
    ["http://example.com.:7890", "host_invalid"],
    ["http://host\\evil.example.com:7890", "host_invalid"],
    ["http:\\\\host:7890", "host_invalid"],
    ["http://127.0.0.1:7890\\", "host_invalid"],
    [`http://a.example.com:80/${"a".repeat(2100)}`, "invalid"],
    ["http://::1:8080", "host_invalid"],
    ["http://[bad]:8080", "host_invalid"],
    ["http://[fe80::1%25eth0]:8080", "host_invalid"],
    [" http://127.0.0.1:7890", "whitespace"],
    ["http://127.0.0.1:7890 ", "whitespace"],
    ["http://127.0.0.1:7890\n", "whitespace"],
    ["http://127.0.0.1:7890\u0000", "whitespace"],
  ];
  for (const [raw, expected] of invalidCases) {
    const issue = proxyUrlIssue(raw);
    assert.equal(issue, expected, `${JSON.stringify(raw)} -> ${issue}`);
    // 校验只返回原因码，绝不回显原文。
    assert.equal(typeof issue, "string");
    if (raw.includes("pass")) assert.ok(!issue.includes("pass"));
  }

  // 关闭状态：可清空；但非空非法（尤其含凭据）仍然阻断，禁止送 IPC/保存。
  assert.equal(checkProxyUrl(false, ""), null);
  assert.equal(checkProxyUrl(false, "http://127.0.0.1:080"), null);
  assert.deepEqual(checkProxyUrl(true, ""), { issue: "empty", blocking: true });
  assert.equal(checkProxyUrl(false, "http://127.0.0.1:7890"), null);
  assert.deepEqual(checkProxyUrl(false, "http://user:pass@127.0.0.1:7890"), {
    issue: "credentials",
    blocking: true,
  });
  assert.deepEqual(checkProxyUrl(false, "http://127.0.0.1:7890/extra"), {
    issue: "path",
    blocking: true,
  });
  assert.deepEqual(checkProxyUrl(false, "http://bad_host.example.com:7890"), {
    issue: "host_invalid",
    blocking: true,
  });
  assert.deepEqual(checkProxyUrl(false, "http://host\\evil.example.com:7890"), {
    issue: "host_invalid",
    blocking: true,
  });
  assert.deepEqual(checkProxyUrl(true, "socks5://127.0.0.1:1080"), {
    issue: "unsupported_scheme",
    blocking: true,
  });

  // 粘贴时就地识别凭据；普通邮箱不拦截。
  for (const raw of [
    "http://user:pass@127.0.0.1:7890",
    "https://user:pass@proxy.example.com:443/",
    "  http://user:pass@127.0.0.1:7890  ",
    "user:pass@127.0.0.1:7890",
    "socks5://user:pass@127.0.0.1:1080",
    "prefix http://user:pass@127.0.0.1:7890 suffix",
    "http://user:pass@host:7890\nnext",
  ]) {
    assert.equal(isCredentialProxyPaste(raw), true, raw);
  }
  for (const raw of [
    "http://127.0.0.1:7890",
    "user@example.com",
    "proxy.example.com:7890",
    "",
    "http://proxy.example.com/path@not-credential",
  ]) {
    assert.equal(isCredentialProxyPaste(raw), false, raw);
  }
});

test("代理文案不插入地址原文，并包含必需要素（风险、状态、用途、新旧标记）", () => {
  for (const [lang, flat] of [
    ["zh-CN", zhFlat],
    ["en-US", enFlat],
  ]) {
    for (const key of [
      "credentials",
      "empty",
      "whitespace",
      "scheme",
      "unsupported_scheme",
      "path",
      "port_missing",
      "port_invalid",
      "host_invalid",
      "invalid",
      "disabledNote",
    ]) {
      const text = flat.get(`proxy.issues.${key}`);
      assert.ok(text, `${lang} missing proxy.issues.${key}`);
      assert.ok(!text.includes("{{"), `${lang} proxy.issues.${key} must not interpolate raw input`);
    }
  }
  assert.equal(zhFlat.get("proxy.test.badge"), "未保存");
  assert.ok(zhFlat.get("proxy.runtime.title").includes("当前生效"));
  assert.equal(enFlat.get("proxy.test.badge"), "Unsaved");
  assert.ok(enFlat.get("proxy.runtime.title").includes("Active runtime state"));

  const zhRiskKeys = [
    "directFallback",
    "localIp",
    "missedRecording",
    "plainHttp",
    "vpn",
    "existingConnections",
    "scopeBoundary",
    "noCredential",
  ];
  const zhRiskText = zhRiskKeys.map((key) => zhFlat.get(`proxy.risks.${key}`)).join("\n");
  for (const phrase of [
    "端口被拒",
    "自动直连",
    "本机出口 IP",
    "登录",
    "续期",
    "漏录",
    "没有额外加密",
    "VPN",
    "TUN",
    "透明转发",
    "外部浏览器",
    "应用更新",
    "本地回放",
    "合并",
    "字幕导出",
  ]) {
    assert.ok(zhRiskText.includes(phrase), `zh risk copy missing: ${phrase}`);
  }
  const enRiskText = zhRiskKeys.map((key) => enFlat.get(`proxy.risks.${key}`)).join("\n");
  for (const phrase of [
    "direct connection",
    "egress IP",
    "missed",
    "no encryption",
    "VPN",
    "TUN",
    "External browsers",
    "app updates",
    "local playback",
    "merging",
    "subtitle export",
  ]) {
    assert.ok(enRiskText.includes(phrase), `en risk copy missing: ${phrase}`);
  }

  for (const state of [
    "direct",
    "unknown",
    "proxy",
    "trying_direct",
    "temporary_direct",
    "unavailable",
    "config_error",
    "restricted",
  ]) {
    assert.ok(zhFlat.has(`proxy.states.${state}`), `zh missing state ${state}`);
    assert.ok(enFlat.has(`proxy.states.${state}`), `en missing state ${state}`);
  }
  for (const purpose of ["account", "follow", "room", "stream", "media", "danmaku", "image"]) {
    assert.ok(zhFlat.has(`proxy.purposes.${purpose}`), `zh missing purpose ${purpose}`);
    assert.ok(enFlat.has(`proxy.purposes.${purpose}`), `en missing purpose ${purpose}`);
  }
  for (const code of ["storage", "unreadable", "invalid_scope", "invalid_address", "unknown"]) {
    assert.ok(zhFlat.has(`proxy.runtime.errors.${code}`), `zh missing runtime error ${code}`);
    assert.ok(enFlat.has(`proxy.runtime.errors.${code}`), `en missing runtime error ${code}`);
  }
  for (const hint of [
    "hintDirect",
    "hintUnknown",
    "hintProxy",
    "hintTrying",
    "hintTemporary",
    "hintUnavailable",
    "hintConfig",
    "hintRestricted",
  ]) {
    assert.ok(zhFlat.has(`proxy.entries.${hint}`), `zh missing proxy.entries.${hint}`);
    assert.ok(enFlat.has(`proxy.entries.${hint}`), `en missing proxy.entries.${hint}`);
  }
  for (const stage of [
    "address",
    "tcp",
    "proxy_tcp",
    "proxy_tls",
    "outer_tls",
    "connect",
    "target_tls",
    "tls",
    "http",
    "response",
    "body",
    "done",
  ]) {
    assert.ok(zhFlat.has(`proxy.stages.${stage}`), `zh missing proxy.stages.${stage}`);
    assert.ok(enFlat.has(`proxy.stages.${stage}`), `en missing proxy.stages.${stage}`);
  }
  for (const code of [
    "ok",
    "proxy_unavailable",
    "proxy_config",
    "proxy_restricted",
    "proxy_stale",
    "proxy_unknown",
    "proxy_auth",
    "auth_required",
    "proxy_cert",
    "certificate",
    "connect_denied",
    "connect_forbidden",
    "timeout",
    "refused",
    "dns",
    "tls",
    "tcp",
    "http",
  ]) {
    assert.ok(zhFlat.has(`proxy.codes.${code}`), `zh missing proxy.codes.${code}`);
    assert.ok(enFlat.has(`proxy.codes.${code}`), `en missing proxy.codes.${code}`);
  }
  for (const platform of ["bilibili", "douyu", "huya", "douyin"]) {
    assert.ok(zhFlat.has(`proxy.platforms.platformHints.${platform}`));
    assert.ok(enFlat.has(`proxy.platforms.platformHints.${platform}`));
  }
});

// ---- 平台、倒计时与分组 ----

test("代理展示辅助：平台规范化、IPv6 主机端口、倒计时与按注册表分组", async () => {
  const mod = await loadProxyModule();
  const {
    PROXY_PLATFORMS,
    normalizeProxyPlatforms,
    toggleProxyPlatform,
    knownProxyPlatforms,
    formatTargetHostPort,
    remainingSeconds,
    formatClockTime,
    groupProxyEntries,
  } = mod;

  assert.deepEqual([...PROXY_PLATFORMS], ["bilibili", "douyu", "huya", "douyin"]);
  assert.deepEqual(normalizeProxyPlatforms(["huya", "bilibili", "huya"]), ["bilibili", "huya"]);
  assert.deepEqual(toggleProxyPlatform(["douyu"], "bilibili", true), ["bilibili", "douyu"]);
  assert.deepEqual(toggleProxyPlatform(["bilibili", "douyu"], "bilibili", false), ["douyu"]);
  assert.deepEqual(knownProxyPlatforms(["evil", "huya", "unknown", "bilibili"]), ["bilibili", "huya"]);

  assert.equal(formatTargetHostPort("127.0.0.1", 7890), "127.0.0.1:7890");
  assert.equal(formatTargetHostPort("::1", 7890), "[::1]:7890");
  assert.equal(formatTargetHostPort("[::1]", 80), "[::1]:80");
  assert.equal(formatTargetHostPort("::1", null), "[::1]");
  assert.equal(formatTargetHostPort("proxy.example.com", null), "proxy.example.com");

  assert.equal(remainingSeconds(2500, 1000), 2);
  assert.equal(remainingSeconds(2000, 1000), 1);
  assert.equal(remainingSeconds(500, 1000), 0);
  assert.equal(remainingSeconds(null, 1000), null);
  assert.equal(formatClockTime(new Date(2026, 0, 2, 3, 4, 5).getTime()), "03:04:05");

  const runtime = snapshot(3, 2, {
    enabled: true,
    platforms: ["douyin", "bilibili", "huya"],
    entries: [
      { platform: "douyin", purpose: "room", state: "proxy" },
      { platform: "bilibili", purpose: "account", state: "proxy" },
      { platform: "bilibili", purpose: "media", state: "temporary_direct" },
      { platform: "custom", purpose: "room", state: "direct" },
    ],
  });
  const groups = groupProxyEntries(runtime);
  assert.deepEqual(
    groups.map((group) => [group.platform, group.entries.map((entry) => entry.purpose)]),
    [
      ["bilibili", ["account", "media"]],
      ["huya", []],
      ["douyin", ["room"]],
      ["custom", ["room"]],
    ],
  );
  assert.deepEqual(groupProxyEntries(null), []);
});

// ---- 运行快照订阅 ----

test("subscribeProxy 先监听后取快照，多接收方共享、事件合并刷新、退订丢弃迟到结果", async () => {
  globalThis.__proxyIpcStub = { onProxyChanged: null, proxyRuntime: null, proxyRecheck: null };
  const mod = await loadProxyModule();
  const listenCalls = [];
  let listener = null;
  let offCount = 0;
  const log = [];
  const reads = [];
  globalThis.__proxyIpcStub.onProxyChanged = (handler) => {
    listenCalls.push(handler);
    log.push("listen");
    listener = handler;
    return Promise.resolve(() => {
      offCount += 1;
      if (listener === handler) listener = null;
    });
  };
  globalThis.__proxyIpcStub.proxyRuntime = () => {
    log.push("snapshot");
    const pending = deferred();
    reads.push(pending);
    return pending.promise;
  };

  const seen1 = [];
  const seen2 = [];
  const off1 = mod.subscribeProxy((s) => seen1.push(s.revision));
  const off2 = mod.subscribeProxy((s) => seen2.push(s.revision));
  assert.equal(typeof off1, "function");
  assert.equal(typeof off2, "function");
  await tick();
  // 事件监听必须先于快照读取完成；两个同时挂载的接收方共用一次订阅与一次读取。
  assert.deepEqual(log, ["listen", "snapshot"]);
  assert.equal(listenCalls.length, 1);
  assert.equal(reads.length, 1);

  reads[0].resolve(snapshot(1, 1));
  await tick();
  assert.deepEqual(seen1, [1]);
  assert.deepEqual(seen2, [1]);
  assert.ok(listener, "proxy://changed listener must stay registered while subscribed");

  // 后挂载的接收方立即收到缓存快照，并触发一次刷新。
  const seen3 = [];
  const off3 = mod.subscribeProxy((s) => seen3.push(s.revision));
  assert.deepEqual(seen3, [1]);
  await tick();
  assert.equal(reads.length, 2);

  // 读取期间连续多次失效：只追加一次刷新。
  listener();
  listener();
  listener();
  assert.equal(reads.length, 2);
  reads[1].resolve(snapshot(2, 1));
  await tick();
  assert.equal(reads.length, 3);
  reads[2].resolve(snapshot(3, 1));
  await tick();
  assert.equal(reads.length, 3);
  assert.deepEqual(seen1, [1, 2, 3]);
  assert.deepEqual(seen2, [1, 2, 3]);
  assert.deepEqual(seen3, [1, 2, 3]);

  // 全部退订：释放事件监听，在途读取的迟到结果不能再通知接收方。
  listener();
  await tick();
  assert.equal(reads.length, 4);
  off1();
  off2();
  off3();
  assert.equal(offCount, 1);
  assert.equal(listener, null);
  reads[3].resolve(snapshot(4, 1));
  await tick();
  assert.deepEqual(seen1, [1, 2, 3]);
  assert.equal(mod.getProxySnapshot().revision, 3);

  // 重新订阅：重新注册监听并补取最新快照（先订阅后交付缓存与刷新）。
  const seen4 = [];
  const off4 = mod.subscribeProxy((s) => seen4.push(s.revision));
  assert.deepEqual(seen4, []);
  await tick();
  assert.equal(listenCalls.length, 2);
  assert.equal(reads.length, 5);
  assert.deepEqual(seen4, [3]);
  reads[4].resolve(snapshot(5, 1));
  await tick();
  assert.deepEqual(seen4, [3, 5]);
  off4();
  assert.equal(offCount, 2);
});

test("事件订阅不可用时仍能读取快照；单个接收方异常不影响其他接收方", async () => {
  let reads = 0;
  globalThis.__proxyIpcStub = {
    onProxyChanged: () => Promise.reject(new Error("no tauri runtime")),
    proxyRuntime: () => {
      reads += 1;
      return Promise.resolve(snapshot(7, 3));
    },
    proxyRecheck: () => Promise.resolve(snapshot(8, 3)),
  };
  const mod = await loadProxyModule();
  const seenGood = [];
  const offBad = mod.subscribeProxy(() => {
    throw new Error("receiver failed");
  });
  const offGood = mod.subscribeProxy((s) => seenGood.push(s.revision));
  await tick();
  await tick();
  assert.equal(reads, 1);
  assert.deepEqual(seenGood, [7]);
  offBad();
  offGood();
});

test("proxyRecheck 发布返回快照，旧读取与旧版本回包不能覆盖新状态", async () => {
  const reads = [];
  const rechecks = [];
  const recheckReplies = [];
  let listener = null;
  globalThis.__proxyIpcStub = {
    onProxyChanged: (handler) => {
      listener = handler;
      return Promise.resolve(() => {
        if (listener === handler) listener = null;
      });
    },
    proxyRuntime: () => {
      const pending = deferred();
      reads.push(pending);
      return pending.promise;
    },
    proxyRecheck: (platform, targetId) => {
      rechecks.push([platform, targetId]);
      return Promise.resolve(recheckReplies.shift());
    },
  };
  const mod = await loadProxyModule();
  const seen = [];
  const off = mod.subscribeProxy((s) => seen.push(s.revision));
  await tick();
  reads[0].resolve(snapshot(1, 1));
  await tick();
  assert.deepEqual(seen, [1]);

  // 在途读取 rev2 尚未返回时发起重检：重检结果 rev3 立即发布；
  // 随后的旧读取 rev2 作废，并补读一次拿到 rev4。
  listener();
  await tick();
  assert.equal(reads.length, 2);
  recheckReplies.push(snapshot(3, 2, { enabled: true, platforms: ["douyu"] }));
  const result = await mod.proxyRecheck("douyu", "target-1");
  assert.equal(result.revision, 3);
  assert.deepEqual(rechecks, [["douyu", "target-1"]]);
  assert.deepEqual(seen, [1, 3]);
  assert.equal(mod.getProxySnapshot().configRevision, 2);
  assert.equal(mod.getProxySnapshot().enabled, true);

  reads[1].resolve(snapshot(2, 1));
  await tick();
  assert.deepEqual(seen, [1, 3]);
  assert.equal(reads.length, 3);
  reads[2].resolve(snapshot(4, 2));
  await tick();
  assert.deepEqual(seen, [1, 3, 4]);

  // 无参数重检用于全局复验已保存配置。
  recheckReplies.push(snapshot(5, 2));
  const second = await mod.proxyRecheck();
  assert.equal(second.revision, 5);
  assert.deepEqual(rechecks[1], [undefined, undefined]);
  assert.deepEqual(seen, [1, 3, 4, 5]);

  // 显式 proxyRuntime 读取到比已发布状态更旧的快照时，不把界面拉回去。
  globalThis.__proxyIpcStub.proxyRuntime = () => Promise.resolve(snapshot(2, 1));
  const stale = await mod.proxyRuntime();
  assert.equal(stale.revision, 2);
  assert.equal(mod.getProxySnapshot().revision, 5);
  assert.deepEqual(seen, [1, 3, 4, 5]);

  off();
});

// ---- 源码约束与界面接入 ----

test("SettingsView 接入代理页、导航搜索、通知跳转与现有回归不变量", () => {
  const view = readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  const proxy = readFileSync(new URL("../src/features/settings/ProxySection.tsx", import.meta.url), "utf8");
  const ipc = readFileSync(new URL("../src/lib/ipc.ts", import.meta.url), "utf8");
  const lib = readFileSync(new URL("../src/lib/proxy.ts", import.meta.url), "utf8");
  const diff = readFileSync(new URL("../src/features/settings/settingsDiff.ts", import.meta.url), "utf8");

  // 现有 UI 回归源码断言保持有效。
  assert.doesNotMatch(view, /<main\b/);
  assert.match(view, /<section className="flex min-w-0 flex-1 flex-col bg-surface">/);
  assert.match(view, /const saveSeq = useRef\(0\)/);
  assert.match(view, /isLatestRequestSeq\(saveSeq, seq\)/);
  assert.match(view, /invalidateRequestSeq\(saveSeq\)/);
  const searchStart = view.indexOf("const SEARCH_INDEX");
  const searchEnd = view.indexOf("const FIELD", searchStart);
  const searchIndex = view.slice(searchStart, searchEnd);
  assert.match(searchIndex, /id: "set-monitor-backoff-cap"[\s\S]*?退避上限[\s\S]*?backoff cap/);
  assert.match(searchIndex, /id: "set-trash"[\s\S]*?回收站[\s\S]*?recycle bin[\s\S]*?trash/);

  // 代理页接入：PageKey、应用分组、图标、导航、搜索与页面渲染。
  assert.match(view, /export type PageKey =[^;]*"proxy"/);
  assert.match(view, /key: "proxy", labelKey: "proxy\.nav", titleKey: "proxy\.title", descKey: "proxy\.desc"/);
  assert.match(view, /group: "app"/);
  assert.match(view, /ICON\.proxy/);
  for (const id of [
    "set-proxy-enabled",
    "set-proxy-url",
    "set-proxy-platforms",
    "set-proxy-runtime",
    "set-proxy-test",
    "set-proxy-risks",
  ]) {
    assert.match(searchIndex, new RegExp(`page: "proxy", id: "${id}"`));
    assert.ok(proxy.includes(`id="${id}"`), `ProxySection must own anchor ${id}`);
  }
  assert.match(view, /if \(page === "proxy"\)[\s\S]{0,900}<ProxySection/);
  assert.match(view, /useProxyRuntime\(\)/);
  assert.match(view, /checkProxyUrl\(/);
  assert.match(view, /settingsUpdate\(changed, \{[\s\S]{0,200}changedKeys: Object\.keys\(changed\)/);
  const saveStart = view.indexOf("const save = useCallback");
  const validationPos = view.indexOf("checkProxyUrl(settings.proxyEnabled", saveStart);
  const updatePos = view.indexOf("await settingsUpdate(changed", saveStart);
  assert.ok(saveStart > 0 && validationPos > saveStart, "save must validate proxy URL before IPC");
  assert.ok(updatePos > validationPos, "proxy validation must run before settingsUpdate IPC");
  const conflictPos = view.indexOf("if (proxyConflict || proxyRevision === null)", saveStart);
  assert.ok(conflictPos > saveStart && conflictPos < updatePos, "conflict must block save before IPC");
  assert.match(view, /proxyRevision/);
  assert.match(view, /proxyConflict/);
  assert.match(view, /IMMEDIATE_SETTING_KEYS/);
  assert.match(view, /code === "proxy_conflict"/);

  // P2N 跳转约定：监听 window CustomEvent 并消费 sessionStorage 一次性标记。
  assert.match(view, /window\.addEventListener\("omnirec:open-proxy", openProxy\)/);
  assert.match(view, /window\.removeEventListener\("omnirec:open-proxy", openProxy\)/);
  assert.match(view, /sessionStorage\.getItem\("omnirec:open-proxy"\) === "1"/);
  assert.match(view, /sessionStorage\.removeItem\("omnirec:open-proxy"\)/);
  // 同时兼容 P2N App 侧写入的共享入口（openPage=proxy）。
  assert.match(view, /PROXY_SETTINGS_ENTRY_KEY/);
  assert.match(view, /PROXY_SETTINGS_PAGE/);

  // 代理组件：草稿测试/重检隔离、粘贴拦截、使用设计系统组件且不直接调用 IPC。
  assert.match(proxy, /onPaste=\{onUrlPaste\}/);
  assert.match(proxy, /isCredentialProxyPaste\(pasted\) \|\| isCredentialProxyPaste\(candidate\)/);
  assert.match(proxy, /setPasteBlocked\("credentials"\)/);
  assert.match(proxy, /event\.preventDefault\(\)/);
  assert.match(proxy, /invalidateRequestSeq\(testSeq\)/);
  assert.match(proxy, /draftKeyRef\.current !== key/);
  assert.match(proxy, /proxyTest\(payload\)/);
  assert.match(proxy, /proxyRecheck\(platform, targetId\)/);
  assert.match(proxy, /proxyRecheck\(\)/);
  assert.doesNotMatch(proxy, /dangerouslySetInnerHTML/);
  assert.doesNotMatch(proxy, /\binvoke\(/);
  assert.doesNotMatch(proxy, /settingsUpdate|settingsPreferences/);
  assert.doesNotMatch(proxy, /<URL|new URL\(/);
  for (const component of ["StatusBadge", "Switch", "Checkbox", "InlineAlert", "InfoTip", "Button"]) {
    assert.ok(proxy.includes(component), `ProxySection should use ${component}`);
  }

  // settings 写通道：只带 changedKeys/proxyRevision；即时偏好不携带代理字段。
  assert.match(ipc, /export async function proxyTest\(draft: ProxyDraft\)/);
  assert.match(ipc, /export async function proxyRuntime\(\): Promise<ProxyRuntime>/);
  assert.match(ipc, /export async function proxyRecheck\(/);
  assert.match(ipc, /export async function proxyClaimNotice\(\): Promise<AppNotice \| null>/);
  assert.match(ipc, /EVENT_PROXY_CHANGED = "proxy:\/\/changed"/);
  assert.match(ipc, /const args: Record<string, unknown> = \{ settings: merged, changedKeys \}/);
  assert.match(ipc, /args\.proxyRevision = options\.proxyRevision/);
  assert.match(ipc, /invoke<SettingsUpdateResult>\("settings_update", args\)/);
  const preferencesStart = ipc.indexOf("export function settingsPreferences");
  const preferencesEnd = ipc.indexOf("export { settingsChanges }", preferencesStart);
  const preferencesBody = ipc.slice(preferencesStart, preferencesEnd);
  assert.match(preferencesBody, /invoke<Settings>\("settings_preferences", \{ patch \}\)/);
  assert.doesNotMatch(preferencesBody, /proxy/i);
  assert.match(diff, /export function settingsChanges/);
  assert.match(ipc, /export \{ settingsChanges \} from "\.\.\/features\/settings\/settingsDiff"/);

  // P6A 指定导出。
  assert.match(lib, /export function proxyRuntime\(\): Promise<ProxyRuntime>/);
  assert.match(lib, /export function subscribeProxy\(callback: \(snapshot: ProxyRuntime\) => void\): \(\) => void/);
  assert.match(lib, /export async function proxyRecheck\(/);
  assert.match(lib, /export function useProxyRuntime\(\): ProxyRuntime \| null/);
  assert.match(lib, /await ensureListening\(\);[\s\S]{0,420}requestRefresh\(\)/);
});

test("自动保存撤销接线：绑定保存后的原子版本，只撤销已变字段且不事后读取最新版本", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const view = readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  const ipc = readFileSync(new URL("../src/lib/ipc.ts", import.meta.url), "utf8");

  assert.match(app, /const \[settingsUndo, setSettingsUndo\] = useState<SettingsUndo \| null>\(null\)/);
  assert.match(app, /buildUndoSettingsUpdate\(pending\)/);
  assert.match(app, /await settingsUpdate\(request\.patch, request\.options\)/);
  assert.doesNotMatch(app, /settingsUpdate\(pending\.before\)/);
  assert.match(app, /if \(undo\.count > 0\) setSettingsUndo\(undo\)/);
  assert.match(app, /isProxyConflictError\(err\)/);

  // 撤销快照必须使用保存回包里的精确版本，而不是保存后读到的运行快照版本。
  assert.match(view, /const savedProxyRevision = savedResult\.proxyRevision/);
  assert.match(view, /buildSettingsUndo\(previous, changed, savedProxyRevision\)/);
  assert.match(view, /rememberProxyRevision\(savedProxyRevision\)/);
  const saveStart = view.indexOf("const save = useCallback");
  const saveEnd = view.indexOf("const undoChanges = useCallback", saveStart);
  const saveBody = view.slice(saveStart, saveEnd);
  assert.ok(saveEnd > saveStart);
  assert.match(saveBody, /proxyConflict \|\| proxyRevision === null/);
  assert.doesNotMatch(saveBody, /rememberProxyRevision\(snapshot\.configRevision\)/);
  assert.match(ipc, /normalizeSettingsUpdateResult\(raw\)/);
});

test("代理界面引用的 proxy.* 文案键在中英文都存在", () => {
  const files = [
    readFileSync(new URL("../src/features/settings/ProxySection.tsx", import.meta.url), "utf8"),
    readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8"),
  ];
  const referenced = new Set();
  for (const source of files) {
    for (const match of source.matchAll(/"(proxy\.[A-Za-z0-9_.]+)"/g)) referenced.add(match[1]);
  }
  assert.ok(referenced.size > 50, "expected proxy i18n references");
  for (const key of referenced) {
    assert.ok(zhFlat.has(key), `zh-CN missing ${key}`);
    assert.ok(enFlat.has(key), `en-US missing ${key}`);
  }
  const zhProxy = new Set([...zhFlat.keys()].filter((key) => key.startsWith("proxy.")));
  const enProxy = new Set([...enFlat.keys()].filter((key) => key.startsWith("proxy.")));
  assert.deepEqual([...zhProxy].sort(), [...enProxy].sort());
  // 中英文整包 key 集合一致（与 check-i18n 同口径）。
  assert.deepEqual([...zhFlat.keys()].sort(), [...enFlat.keys()].sort());
});
