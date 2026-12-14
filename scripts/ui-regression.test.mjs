import assert from "node:assert/strict";
import test from "node:test";
import { listenForDrag } from "../src/features/watch/pointerDrag.ts";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import { unsignedSetting } from "../src/features/settings/numberInput.ts";
import { layerHandlesKey } from "../src/lib/keyboard.ts";
import { describeError } from "../src/lib/describeError.ts";
import {
  computeInitialStartPosition,
  isManifestStageError,
  manifestRetryDelayMs,
} from "../src/features/watch/hlsRecovery.ts";
import { shouldIgnorePlayerHotkey } from "../src/features/watch/playerHotkeys.ts";
import {
  pruneStaleLiveEntries,
  pruneStaleLiveScrollQueue,
} from "../src/features/watch/danmakuLiveGuard.ts";
import { drawDanmakuText } from "../src/features/watch/danmakuStyle.ts";
import { ReplayEmotes } from "../src/features/watch/replayEmote.ts";
import { DEFAULT_PREFS, resolveLoadedGlobalPrefs } from "../src/lib/danmakuPrefsCore.ts";
import { videoCodecSupported } from "../src/lib/codecSupport.ts";
import { shouldHandleUndoHotkey } from "../src/components/arc/undo-toast/undoToastGuard.ts";
import { countDeferredSettingChanges } from "../src/features/settings/settingsDiff.ts";
import { formatAppNotice, isAppNoticeAllowed } from "../src/lib/appNoticeFormat.ts";
import { shouldAllowNativeContextMenu } from "../src/lib/contextMenuGuard.ts";
import { parseTags } from "../src/features/monitor/roomRuleInput.ts";
import { activateFocusTrap, resolveFocusTrapTarget } from "../src/lib/focusTrap.ts";
import { runDesignCheck, scanCssText, scanTsxText, toPosixPath } from "./check-design-system.mjs";
import { translationKeys } from "./translation-keys.mjs";

test("conditional translation calls check both alternatives", () => {
  const keys = translationKeys("test.tsx", 't(ready ? "a" : other ? "b" : "c"); i18n.t("d"); unrelated("x");');
  assert.deepEqual([...keys], ["a", "b", "c", "d"]);
});

test("watch placeholders and structured burn errors render in each locale", async () => {
  for (const [lang, offline, separator] of [["en-US", "Offline", ": "], ["zh-CN", "未开播", "："]]) {
    const translation = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url)));
    const i18n = createInstance();
    await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
    assert.equal(i18n.t("settings.aboutTagLatest"), lang === "en-US" ? "Latest" : "最新版");
    assert.equal(i18n.t("settings.aboutTagPrerelease"), lang === "en-US" ? "Pre-release" : "预发布");
    assert.equal(i18n.t("watch.stage.offline"), offline);
    assert.ok(!i18n.t("watch.stage.starting").includes("watch."));
    const message = i18n.t("burn.preflightFailed");
    const detail = describeError({ code: "io", message: "example" });
    assert.equal(i18n.t("burn.withDetail", { message, detail }), message + separator + "example");
  }
});

test("numeric inputs serialize bounded integers", () => {
  for (const [input, max, min, expected] of [["-3", 9, 0, 0], ["7.9", 9, 0, 7], ["999", 10, 0, 10],
    ["1e99", 10, 0, 10], ["", 70, 60, 60], ["invalid", 70, 60, 60]]) {
    assert.equal(unsignedSetting(input, max, min), expected);
  }
});

test("consumed Escape and nested layers take priority over the owner", (t) => {
  const owner = { contains: () => false };
  let layers = [owner];
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", { configurable: true, value: { querySelectorAll: () => layers } });
  t.after(() => { if (original) Object.defineProperty(globalThis, "document", original); else delete globalThis.document; });
  assert.equal(layerHandlesKey({defaultPrevented: false}, owner), false);
  assert.equal(layerHandlesKey({defaultPrevented: true}, owner), true);
  layers = [owner, {contains: () => false}];
  assert.equal(layerHandlesKey({defaultPrevented: false}, owner), true);
});

test("unmounting during drag releases every pointer listener", () => {
  const target = new EventTarget();
  let calls = 0;
  const remove = listenForDrag(target, () => calls++, () => calls++);
  target.dispatchEvent(new Event("pointermove"));
  remove();
  for (const name of ["pointermove", "pointerup", "pointercancel"]) target.dispatchEvent(new Event(name));
  assert.equal(calls, 1);
});

test("hidden windows suspend polling and showing them fetches once", async (t) => {
  const { pollWhileVisible } = await import("../src/lib/windowPolling.ts");
  const doc = new EventTarget();
  doc.hidden = false;
  let next = 0;
  const timers = new Set();
  const globals = { document: doc, window: { setInterval: () => { timers.add(++next); return next; }, clearInterval: (id) => timers.delete(id) } };
  for (const [key, value] of Object.entries(globals)) {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => { if (old) Object.defineProperty(globalThis, key, old); else delete globalThis[key]; });
  }
  let visible, calls = 0, stopped = false;
  const stop = pollWhileVisible(() => calls++, 2000, async (cb) => { visible = cb; return () => { stopped = true; }; });
  assert.equal(timers.size, 1);
  visible(false);
  assert.equal(timers.size, 0);
  doc.hidden = true;
  visible(true);
  assert.equal(timers.size, 0);
  doc.hidden = false;
  doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(calls, 1);
  assert.equal(timers.size, 1);
  stop();
  await Promise.resolve();
  assert.ok(stopped);
  assert.equal(timers.size, 0);
});

test("installer browse is serial and completion follows the current language", async () => {
  const { runInNewContext } = await import("node:vm");
  const html = readFileSync(new URL("../src-tauri/installer-win/src/ui.html", import.meta.url), "utf8");
  const script = html.match(/<script>([\s\S]*?)<\/script>/)[1];
  const elements = new Map();
  function el(id) {
    if (!elements.has(id)) elements.set(id, { style: {}, value: "", classList: { toggle() {}, add() {}, remove() {} },
      addEventListener(event, cb) { this[event] = cb; }, setAttribute() {}, appendChild() {} });
    return elements.get(id);
  }
  const messages = [];
  const win = { ipc: { postMessage: (message) => messages.push(JSON.parse(message).cmd) }, addEventListener() {} };
  runInNewContext(script, { document: { documentElement: el("html"), getElementById: el, createElement: el, querySelectorAll: () => [] },
    window: win, __BOOT_JSON__: { lang: "en", mode: "install", installDir: "test", version: "1" } });
  el("browseBtn").click();
  el("browseBtn").click();
  el("installBtn").click();
  assert.deepEqual(messages, ["browse"]);
  win.__installerEvent({ type: "browseCancelled" });
  el("browseBtn").click();
  assert.deepEqual(messages, ["browse","browse"]);
  win.__installerEvent({ type: "dirSelected", dir: "chosen" });
  win.__installerEvent({ type: "installDone", installDir: "chosen" });
  const en = el("doneTitle").textContent;
  el("langBtn").click();
  assert.ok(en && el("doneTitle").textContent !== en);
  assert.equal(el("doneDesc").textContent, "chosen");
});

test("HLS manifest errors use bounded backoff retries and VOD never falls back to -1", () => {
  assert.equal(isManifestStageError(false, "manifestLoadError"), true);
  assert.equal(isManifestStageError(false, "levelLoadError"), true);
  assert.equal(isManifestStageError(true, "manifestLoadTimeOut"), true);
  assert.equal(isManifestStageError(true, "fragLoadError"), false);
  assert.equal(manifestRetryDelayMs(1), 500);
  assert.equal(manifestRetryDelayMs(2), 1000);
  assert.equal(manifestRetryDelayMs(3), 1500);
  assert.equal(manifestRetryDelayMs(4), null);
  assert.equal(computeInitialStartPosition(true, 0, null), 0);
  assert.equal(computeInitialStartPosition(true, 15, null), 15);
  assert.equal(computeInitialStartPosition(true, 15, 84.5), 84.5);
  assert.equal(computeInitialStartPosition(false, 0, 84.5), -1);
});

test("theater hotkeys respect nested dialogs and keep non-Space shortcuts active on focused buttons", (t) => {
  const theater = { contains: () => false };
  const burnDialog = { contains: () => false };
  let layers = [theater];
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: { querySelectorAll: () => layers },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });

  const buttonTarget = { tagName: "BUTTON", isContentEditable: false, getAttribute: () => null };
  const inputTarget = { tagName: "INPUT", isContentEditable: false, getAttribute: () => null };
  const sliderTarget = { tagName: "DIV", isContentEditable: false, getAttribute: (k) => (k === "role" ? "slider" : null) };
  const videoTarget = { tagName: "VIDEO", isContentEditable: false, getAttribute: () => null };

  assert.equal(shouldIgnorePlayerHotkey({ key: " ", defaultPrevented: false, target: videoTarget }, theater), false);
  assert.equal(shouldIgnorePlayerHotkey({ key: " ", defaultPrevented: false, target: buttonTarget }, theater), true);
  assert.equal(shouldIgnorePlayerHotkey({ key: "ArrowRight", defaultPrevented: false, target: buttonTarget }, theater), false);
  assert.equal(shouldIgnorePlayerHotkey({ key: "f", defaultPrevented: false, target: buttonTarget }, theater), false);
  assert.equal(shouldIgnorePlayerHotkey({ key: "m", defaultPrevented: false, target: buttonTarget }, theater), false);
  assert.equal(shouldIgnorePlayerHotkey({ key: "d", defaultPrevented: false, target: buttonTarget }, theater), false);
  assert.equal(shouldIgnorePlayerHotkey({ key: "f", defaultPrevented: false, target: inputTarget }, theater), true);
  assert.equal(shouldIgnorePlayerHotkey({ key: "ArrowLeft", defaultPrevented: false, target: sliderTarget }, theater), true);

  layers = [theater, burnDialog];
  assert.equal(shouldIgnorePlayerHotkey({ key: " ", defaultPrevented: false, target: videoTarget }, theater), true);
  assert.equal(shouldIgnorePlayerHotkey({ key: "f", defaultPrevented: false, target: videoTarget }, theater), true);
});

test("background live danmaku burst drops stale backlog and rebases fresh entries", () => {
  const scroll = [
    { at: 1000, wallAt: 1000 },
    { at: 1000, wallAt: 8500 },
    { at: 1000, wallAt: 9500 },
  ];
  pruneStaleLiveScrollQueue(scroll, 10000, 1100, 2000);
  assert.equal(scroll.length, 2);
  assert.deepEqual(scroll.map((entry) => entry.wallAt), [8500, 9500]);
  assert.deepEqual(scroll.map((entry) => entry.at), [1100, 1100]);

  const fixed = [{ wallAt: 500 }, { wallAt: 9000 }];
  pruneStaleLiveEntries(fixed, 10000, 2000);
  assert.deepEqual(fixed.map((entry) => entry.wallAt), [9000]);
});

test("danmaku text shadows scale with DPR", () => {
  const shadows = [];
  const ctx = {
    shadowColor: "",
    shadowBlur: 0,
    shadowOffsetX: 0,
    shadowOffsetY: 0,
    lineJoin: "",
    strokeStyle: "",
    lineWidth: 0,
    save() {},
    restore() {},
    fillText() {
      shadows.push({ blur: this.shadowBlur, x: this.shadowOffsetX, y: this.shadowOffsetY });
    },
    strokeText() {},
  };
  drawDanmakuText(ctx, "hi", 0, 0, "heavy", 2);
  assert.deepEqual(shadows.slice(0, 4), [
    { blur: 2, x: 2, y: 0 },
    { blur: 2, x: 0, y: 2 },
    { blur: 2, x: 0, y: -2 },
    { blur: 2, x: -2, y: 0 },
  ]);
  shadows.length = 0;
  drawDanmakuText(ctx, "hi", 0, 0, "shadow45", 2);
  assert.deepEqual(shadows, [{ blur: 0, x: 3, y: 3 }]);
});

test("danmaku global load preserves migrated legacy localStorage prefs when DB is empty", () => {
  const migrated = { ...DEFAULT_PREFS, opacity: 0.65, fontScale: 1.25 };
  const fromLegacy = resolveLoadedGlobalPrefs(null, migrated, true);
  assert.equal(fromLegacy.shouldPersist, true);
  assert.equal(fromLegacy.global.opacity, 0.65);
  assert.equal(fromLegacy.global.fontScale, 1.25);

  const freshDefault = resolveLoadedGlobalPrefs(null, DEFAULT_PREFS, false);
  assert.equal(freshDefault.shouldPersist, false);
  assert.deepEqual(freshDefault.global, DEFAULT_PREFS);

  const fromDb = resolveLoadedGlobalPrefs({ opacity: 0.8 }, migrated, true);
  assert.equal(fromDb.shouldPersist, false);
  assert.equal(fromDb.global.opacity, 0.8);
});

test("ReplayEmotes evicts transient failures and retries after cooldown", async () => {
  let clock = 1_000;
  let calls = 0;
  let readyCount = 0;
  const cache = new ReplayEmotes(
    () => { readyCount += 1; },
    async () => {
      calls += 1;
      if (calls === 1) throw new Error("transient");
      return { image: "data:image/png;base64,AA==", width: 20, height: 20, columns: 1, durations: [100], loops: null };
    },
    async () => ({ naturalWidth: 20, naturalHeight: 20 }),
    () => clock,
  );

  const first = cache.get("https://emote.test/1.gif");
  assert.ok(first);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(calls, 1);
  assert.equal(first.sheet, undefined);
  // 冷却期内不重复轰炸请求
  assert.equal(cache.get("https://emote.test/1.gif"), undefined);
  assert.equal(calls, 1);

  // 冷却结束后可重新拉取并成功缓存
  clock += 10_001;
  const second = cache.get("https://emote.test/1.gif");
  assert.ok(second);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(calls, 2);
  assert.equal(readyCount, 1);
  assert.ok(second.sheet);
  assert.equal(cache.get("https://emote.test/1.gif"), second);
});

test("videoCodecSupported treats unknown codecs as compatible and probes known codecs", (t) => {
  const original = Object.getOwnPropertyDescriptor(globalThis, "MediaSource");
  Object.defineProperty(globalThis, "MediaSource", {
    configurable: true,
    value: { isTypeSupported: (mime) => mime.includes("hvc1") },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "MediaSource", original);
    else delete globalThis.MediaSource;
  });

  assert.equal(videoCodecSupported(undefined), true);
  assert.equal(videoCodecSupported("unknown"), true);
  assert.equal(videoCodecSupported("vp9"), true);
  assert.equal(videoCodecSupported("h264"), true);
  assert.equal(videoCodecSupported("h265"), true);
  assert.equal(videoCodecSupported("av1"), false);
});

test("UndoToast hotkey ignores Shift/Alt modifiers, editable inputs, and active modal layers", (t) => {
  let layers = [];
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: { querySelectorAll: () => layers },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });

  const bodyTarget = { tagName: "DIV", isContentEditable: false };
  const inputTarget = { tagName: "INPUT", isContentEditable: false };
  const editableTarget = { tagName: "DIV", isContentEditable: true };

  assert.equal(
    shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: bodyTarget }),
    true,
  );
  assert.equal(
    shouldHandleUndoHotkey({ key: "Z", ctrlKey: true, defaultPrevented: false, target: bodyTarget }),
    true,
  );
  assert.equal(
    shouldHandleUndoHotkey({ key: "z", metaKey: true, shiftKey: true, defaultPrevented: false, target: bodyTarget }),
    false,
  );
  assert.equal(
    shouldHandleUndoHotkey({ key: "z", ctrlKey: true, altKey: true, defaultPrevented: false, target: bodyTarget }),
    false,
  );
  assert.equal(
    shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: inputTarget }),
    false,
  );
  assert.equal(
    shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: editableTarget }),
    false,
  );

  layers = [{ contains: () => false }];
  assert.equal(
    shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: bodyTarget }),
    false,
  );
});

test("immediate system preferences never count as deferred settings changes", () => {
  const base = {
    language: "zh-CN",
    theme: "system",
    closeAction: "ask",
    preventSleep: false,
    monitorIntervalSec: 30,
  };
  assert.equal(
    countDeferredSettingChanges(base, { ...base, closeAction: "tray", preventSleep: true }),
    0,
  );
  assert.equal(
    countDeferredSettingChanges(base, { ...base, closeAction: "quit", language: "en-US" }),
    1,
  );
  assert.equal(
    countDeferredSettingChanges(base, { ...base, theme: "dark", monitorIntervalSec: 15 }),
    2,
  );
});

test("app notices localize credential expiry per platform and route quality events to notifyEnabled", async () => {
  for (const [lang, expectedDouyin, expectedBili] of [
    ["zh-CN", "抖音", "B 站"],
    ["en-US", "Douyin", "Bilibili"],
  ]) {
    const translation = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url)));
    const i18n = createInstance();
    await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
    const tr = (key, params) => i18n.t(key, params);

    const douyin = formatAppNotice(
      { kind: "credential_expired", hostName: "测试账号", detail: "douyin" },
      tr,
    );
    assert.ok(douyin.body.includes(expectedDouyin), douyin.body);
    assert.ok(!douyin.body.includes(expectedBili), douyin.body);
    assert.ok(!douyin.body.includes("扫码") && !douyin.body.includes("QR"), douyin.body);
    assert.equal(douyin.toastType, "warning");

    const huya = formatAppNotice(
      { kind: "credential_expired", hostName: "虎牙号", detail: "huya" },
      tr,
    );
    assert.ok(huya.body.includes(lang === "zh-CN" ? "虎牙" : "Huya"), huya.body);

    const fallback = formatAppNotice(
      { kind: "quality_fallback", hostName: "主播A", detail: "原画" },
      tr,
      (q) => (lang === "en-US" && q === "原画" ? "Original" : q),
    );
    assert.ok(fallback.body.includes(lang === "en-US" ? "Original" : "原画"), fallback.body);
    assert.equal(fallback.toastType, "info");
  }

  assert.equal(
    isAppNoticeAllowed("quality_fallback", { notifyEnabled: false, notifyError: true, notifyAuth: true }),
    false,
  );
  assert.equal(
    isAppNoticeAllowed("quality_upgraded", { notifyEnabled: true, notifyError: false, notifyAuth: false }),
    true,
  );
  assert.equal(
    isAppNoticeAllowed("credential_expired", { notifyEnabled: false, notifyError: false, notifyAuth: true }),
    true,
  );
});

test("describeError localizes structured ffmpeg and system error codes cleanly", () => {
  assert.equal(
    describeError({ code: "ffmpeg_missing", message: "ffmpeg not found in PATH" }, { lng: "zh-CN" }),
    "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。",
  );
  assert.equal(
    describeError(
      { code: "ffmpeg_failed", message: "ffmpeg failed: 启动 ffmpeg 失败：program not found" },
      { lng: "zh-CN" },
    ),
    "未找到 ffmpeg，请检查安装或稍后在设置中指定路径。",
  );
  assert.equal(
    describeError({ code: "ffmpeg_failed", message: "ffmpeg failed: exit 1" }, { lng: "zh-CN" }),
    "FFmpeg 执行失败：exit 1",
  );
  assert.equal(
    describeError({ code: "ffmpeg_missing", message: "ffmpeg not found in PATH" }, { lng: "en-US" }),
    "ffmpeg was not found. Install it or set its path in Settings later.",
  );
  assert.equal(
    describeError({ code: "io", message: "io error: denied" }, { lng: "zh-CN" }),
    "文件读写失败：denied",
  );
  assert.equal(describeError({ code: "io", message: "example" }, { lng: "zh-CN" }), "example");
});

test("desktop context menu allows editable inputs and non-empty text selection", () => {
  assert.equal(shouldAllowNativeContextMenu({ tagName: "INPUT", type: "text" }, ""), true);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "INPUT", type: "url" }, ""), true);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "TEXTAREA" }, ""), true);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "DIV", isContentEditable: true }, ""), true);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "DIV" }, "selected text"), true);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "INPUT", type: "checkbox" }, ""), false);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "BUTTON" }, ""), false);
  assert.equal(shouldAllowNativeContextMenu({ tagName: "DIV" }, "   "), false);
});

test("parseTags trims and deduplicates tags case-insensitively while keeping order", () => {
  assert.deepEqual(parseTags("测试, 测试， foo, Foo, bar,  "), ["测试", "foo", "bar"]);
});

test("monitor session failure reasons are localized in zh-CN and en-US", () => {
  const expectedReasons = [
    "stream_ended",
    "stopped",
    "error",
    "app_exit",
    "disk_full",
    "disk_lost",
    "stalled",
    "quality_upgrade",
    "finalize_failed",
    "empty",
  ];
  for (const lang of ["zh-CN", "en-US"]) {
    const data = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"));
    for (const key of expectedReasons) {
      assert.equal(typeof data.monitor.reason[key], "string", `${lang} missing monitor.reason.${key}`);
      assert.ok(data.monitor.reason[key].trim().length > 0);
    }
  }
});

test("focus trap cycles Tab within container, marks background inert, and yields to nested dialogs", (t) => {
  let focused = null;
  const makeEl = (id) => ({
    id,
    tabIndex: 0,
    focus() {
      focused = this;
    },
    getAttribute: () => null,
    closest: () => null,
    getClientRects: () => ({ length: 1 }),
  });
  const first = makeEl("first");
  const middle = makeEl("middle");
  const last = makeEl("last");
  const fallback = makeEl("container");

  assert.equal(resolveFocusTrapTarget([first, middle, last], last, false, fallback), first);
  assert.equal(resolveFocusTrapTarget([first, middle, last], first, true, fallback), last);
  assert.equal(resolveFocusTrapTarget([first, middle, last], middle, false, fallback), null);
  assert.equal(resolveFocusTrapTarget([first, middle, last], null, false, fallback), first);
  assert.equal(resolveFocusTrapTarget([], null, false, fallback), fallback);

  const listeners = new Map();
  const win = {
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    removeEventListener(type) {
      listeners.delete(type);
    },
  };
  const root = { inert: false, contains: () => false };
  const container = {
    focus() {
      focused = this;
    },
    contains: () => false,
    querySelectorAll: () => [first, last],
  };
  let layers = [container];
  const doc = {
    activeElement: last,
    getElementById: () => root,
    querySelectorAll: () => layers,
  };
  const oldWin = Object.getOwnPropertyDescriptor(globalThis, "window");
  const oldDoc = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "window", { configurable: true, value: win });
  Object.defineProperty(globalThis, "document", { configurable: true, value: doc });
  t.after(() => {
    if (oldWin) Object.defineProperty(globalThis, "window", oldWin);
    else delete globalThis.window;
    if (oldDoc) Object.defineProperty(globalThis, "document", oldDoc);
    else delete globalThis.document;
  });

  const deactivate = activateFocusTrap(container, root);
  assert.equal(root.inert, true);

  let prevented = false;
  listeners.get("keydown")({ key: "Tab", shiftKey: false, defaultPrevented: false, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(focused, first);

  // Nested dialog on top (e.g. BurnDialog): trap yields to Radix focus management.
  layers = [container, { contains: () => false }];
  prevented = false;
  focused = null;
  listeners.get("keydown")({ key: "Tab", shiftKey: false, defaultPrevented: false, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false);
  assert.equal(focused, null);

  deactivate();
  assert.equal(root.inert, false);
  assert.equal(listeners.size, 0);
});

test("design system check catches arbitrary typography, radius, color, and shadow classes", () => {
  const probe = '<div className="rounded-[7px] shadow-2xl shadow-resting bg-[#fff] text-[11px]" />';
  const tsxFindings = scanTsxText("src/features/probe.tsx", probe);
  assert.equal(tsxFindings.length, 5);
  assert.equal(toPosixPath("src\\features\\design\\Demo.tsx"), "src/features/design/Demo.tsx");

  const cssFindings = scanCssText("src/features/probe.css", ".x { font-size: 13px; border-radius: 7px; box-shadow: 0 2px 4px #000; }");
  assert.equal(cssFindings.length, 3);

  const ignored = scanCssText("src/styles/index.css", ".app-wordmark { font-size: 17px; /* design-ignore */ }", { checkBoxShadow: false });
  assert.equal(ignored.length, 0);

  const repoResult = runDesignCheck();
  assert.deepEqual(repoResult.findings, []);
});
