import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { listenForDrag } from "../src/features/watch/pointerDrag.ts";
import { createInstance } from "i18next";
import { unsignedSetting } from "../src/features/settings/numberInput.ts";
import { layerHandlesKey } from "../src/lib/keyboard.ts";
import { describeError } from "../src/lib/describeError.ts";
import {
  computeInitialStartPosition,
  isManifestStageError,
  manifestRetryDelayMs,
  stepPlaybackWatchdog,
} from "../src/features/watch/hlsRecovery.ts";
import { shouldIgnorePlayerHotkey } from "../src/features/watch/playerHotkeys.ts";
import {
  pruneStaleLiveEntries,
  pruneStaleLiveScrollQueue,
} from "../src/features/watch/danmakuLiveGuard.ts";
import {
  clearDanmakuSpriteCache,
  danmakuSpriteCacheSize,
  drawDanmakuText,
  MAX_DANMAKU_SPRITE_CACHE,
} from "../src/features/watch/danmakuStyle.ts";
import { ReplayEmotes } from "../src/features/watch/replayEmote.ts";
import { DEFAULT_PREFS, resolveLoadedGlobalPrefs } from "../src/lib/danmakuPrefsCore.ts";
import { videoCodecSupported, viewCodecSupport } from "../src/lib/codecSupport.ts";
import { shouldHandleUndoHotkey } from "../src/components/arc/undo-toast/undoToastGuard.ts";
import { countDeferredSettingChanges } from "../src/features/settings/settingsDiff.ts";
import { formatAppNotice, isAppNoticeAllowed } from "../src/lib/appNoticeFormat.ts";
import { shouldAllowNativeContextMenu } from "../src/lib/contextMenuGuard.ts";
import {
  createRoomRulesQueue,
  diffRoomRules,
  isExcludeOnlyTitleRules,
  parseTags,
  parseTitleKeywords,
  resolveInlineTagsEscape,
  toRulesInput,
} from "../src/features/monitor/roomRuleInput.ts";
import { parseRoomTitleState } from "../src/features/monitor/roomTitleState.ts";
import { mergeRoomViews, patchRoomView } from "../src/features/monitor/roomViewPatch.ts";
import { planDouyinImport } from "../src/features/monitor/importFollowPlan.ts";
import {
  findLineChoice,
  lineChoiceValue,
  lineStateKey,
  resolveLineChoiceValue,
  resolveLineState,
  resolveQualityLabel,
} from "../src/features/monitor/streamChoiceText.ts";
import { addBusyKey, removeBusyKey } from "../src/lib/busySet.ts";
import { invalidateRequestSeq, isLatestRequestSeq, nextRequestSeq } from "../src/lib/requestSequence.ts";
import { createEmoteFailureCache, EMOTE_FAILURE_TTL_MS, MAX_FAILED_EMOTES } from "../src/features/watch/emoteFailureCache.ts";
import {
  DOM_FULLSCREEN_EXIT_GRACE_MS,
  documentFullscreenElement,
  exitDocumentFullscreen,
  readVideoPlaybackQuality,
  requestDocumentFullscreen,
  resolveFullscreenEscapeAction,
} from "../src/lib/fullscreenCompat.ts";
import {
  buildSuperChatCard,
  resolveRelayoutTop,
  splitScrollItemsForCard,
} from "../src/features/watch/danmakuRelayout.ts";
import { cycleMenuFocusIndex } from "../src/components/arc/dropdown-menu/dropdownKeyboard.ts";
import {
  canTriggerFollowImport,
  mergeDouyinFollow,
} from "../src/features/monitor/douyinFollowMerge.ts";
import { activateFocusTrap, resolveFocusTrapTarget } from "../src/lib/focusTrap.ts";
import { createTaskFocusController } from "../src/features/tasks/taskFocus.ts";
import {
  connectNoticeBridge,
  DEFAULT_NOTICE_PREFS,
  resolveNoticePreferences,
} from "../src/lib/appNotices.ts";
import { planReplayFrame } from "../src/features/watch/replayCursor.ts";
import {
  resolveStageClickAction,
  shouldCloseDanmakuPanelOnEscape,
} from "../src/features/watch/danmakuPanel.ts";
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

test("danmaku heavy falls back to outline+fill without document and shadow45 scales with DPR", () => {
  const shadows = [];
  let strokes = 0;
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
    strokeText() {
      strokes += 1;
    },
  };
  drawDanmakuText(ctx, "hi", 0, 0, "heavy", 2);
  assert.equal(strokes, 1);
  assert.deepEqual(shadows, [{ blur: 0, x: 0, y: 0 }]);
  shadows.length = 0;
  strokes = 0;
  drawDanmakuText(ctx, "hi", 0, 0, "shadow45", 2);
  assert.deepEqual(shadows, [{ blur: 0, x: 3, y: 3 }]);
  assert.equal(strokes, 1);
});

test("F-66 heavy danmaku reuses a bounded offscreen sprite cache per frame", (t) => {
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, "document");
  const spriteCalls = [];
  const spriteCtx = {
    font: "",
    fillStyle: "",
    textAlign: "",
    textBaseline: "",
    shadowColor: "",
    shadowBlur: 0,
    shadowOffsetX: 0,
    shadowOffsetY: 0,
    setTransform() {},
    measureText(text) {
      return {
        width: text.length * 14,
        fontBoundingBoxAscent: 20,
        fontBoundingBoxDescent: 5,
        actualBoundingBoxLeft: 1,
        actualBoundingBoxRight: text.length * 14,
      };
    },
    fillText(text, x, y) {
      spriteCalls.push({
        text,
        x,
        y,
        blur: this.shadowBlur,
        offsetX: this.shadowOffsetX,
        offsetY: this.shadowOffsetY,
        color: this.fillStyle,
      });
    },
  };
  const canvases = [];
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {
      createElement(tag) {
        assert.equal(tag, "canvas");
        const canvas = {
          width: 0,
          height: 0,
          getContext(kind) {
            assert.equal(kind, "2d");
            return spriteCtx;
          },
        };
        canvases.push(canvas);
        return canvas;
      },
    },
  });
  t.after(() => {
    clearDanmakuSpriteCache();
    if (originalDocument) Object.defineProperty(globalThis, "document", originalDocument);
    else delete globalThis.document;
  });
  clearDanmakuSpriteCache();
  const draws = [];
  let mainFills = 0;
  const mainCtx = {
    font: "700 25px Arial",
    fillStyle: "#ffffff",
    textAlign: "left",
    textBaseline: "alphabetic",
    shadowColor: "",
    shadowBlur: 0,
    shadowOffsetX: 0,
    shadowOffsetY: 0,
    measureText(text) {
      return {
        width: text.length * 14,
        fontBoundingBoxAscent: 20,
        fontBoundingBoxDescent: 5,
        actualBoundingBoxLeft: 1,
        actualBoundingBoxRight: text.length * 14,
      };
    },
    drawImage(canvas, x, y, width, height) {
      draws.push({ canvas, x, y, width, height });
    },
    save() {},
    restore() {},
    fillText() {
      mainFills += 1;
    },
    strokeText() {},
  };

  drawDanmakuText(mainCtx, "hi", 100, 50, "heavy", 2);
  assert.equal(mainFills, 0);
  assert.equal(draws.length, 1);
  assert.equal(canvases.length, 1);
  assert.ok(canvases[0].width > 0 && canvases[0].height > 0);
  // 首次离屏绘制保留四向 1px 模糊阴影，再补一次正常填充。
  assert.deepEqual(
    spriteCalls.slice(0, 4).map((call) => ({ blur: call.blur, x: call.offsetX, y: call.offsetY })),
    [
      { blur: 2, x: 2, y: 0 },
      { blur: 2, x: 0, y: 2 },
      { blur: 2, x: 0, y: -2 },
      { blur: 2, x: -2, y: 0 },
    ],
  );
  assert.equal(spriteCalls.length, 5);
  assert.equal(spriteCalls[4].blur, 0);
  assert.equal(spriteCalls[4].offsetX, 0);
  assert.equal(spriteCalls[4].offsetY, 0);

  drawDanmakuText(mainCtx, "hi", 160, 80, "heavy", 2);
  assert.equal(draws.length, 2);
  assert.equal(canvases.length, 1);
  assert.equal(spriteCalls.length, 5, "repeated frame must reuse the cached bitmap without repainting");
  assert.equal(danmakuSpriteCacheSize(), 1);

  // 颜色变化使用新的缓存键，不复用旧颜色精灵。
  mainCtx.fillStyle = "#ff0000";
  drawDanmakuText(mainCtx, "hi", 0, 0, "heavy", 2);
  assert.equal(draws.length, 3);
  assert.equal(spriteCalls.length, 10);
  assert.equal(danmakuSpriteCacheSize(), 2);

  // 缓存有界：超过上限时淘汰最久未用条目。
  mainCtx.fillStyle = "#00ff00";
  for (let index = 0; index < MAX_DANMAKU_SPRITE_CACHE + 3; index += 1) {
    drawDanmakuText(mainCtx, `t${index}`, 0, 0, "heavy", 2);
  }
  assert.equal(danmakuSpriteCacheSize(), MAX_DANMAKU_SPRITE_CACHE);
  assert.equal(MAX_DANMAKU_SPRITE_CACHE, 256);

  // 尺寸超限时回落为单次描边 + 填充。
  clearDanmakuSpriteCache();
  const hugeCtx = { ...mainCtx, measureText: () => ({ width: 10000, fontBoundingBoxAscent: 20, fontBoundingBoxDescent: 5 }) };
  let hugeStrokes = 0;
  let hugeFills = 0;
  hugeCtx.strokeText = () => { hugeStrokes += 1; };
  hugeCtx.fillText = () => { hugeFills += 1; };
  hugeCtx.drawImage = () => { assert.fail("oversized sprite must not be drawn"); };
  drawDanmakuText(hugeCtx, "wide", 0, 0, "heavy", 2);
  assert.equal(hugeStrokes, 1);
  assert.equal(hugeFills, 1);
  assert.equal(danmakuSpriteCacheSize(), 0);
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
    const above = formatAppNotice(
      { kind: "quality_above", hostName: "主播A", detail: "蓝光" },
      tr,
      (q) => (lang === "en-US" && q === "蓝光" ? "Blu-ray" : q),
    );
    assert.ok(above.body.includes(lang === "en-US" ? "Blu-ray" : "蓝光"), above.body);
    assert.equal(above.toastType, "info");
    assert.ok(!above.title.includes("notice."), above.title);
    assert.ok(!above.body.includes("notice."), above.body);
  }

  assert.equal(
    isAppNoticeAllowed("quality_fallback", { notifyEnabled: false, notifyError: true, notifyAuth: true }),
    false,
  );
  assert.equal(
    isAppNoticeAllowed("quality_above", { notifyEnabled: false, notifyError: true, notifyAuth: true }),
    false,
  );
  assert.equal(
    isAppNoticeAllowed("quality_above", { notifyEnabled: true, notifyError: false, notifyAuth: false }),
    true,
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
    "未找到 FFmpeg，录制、转封装、烧录及不兼容流的观看回退都会受影响。请先在系统安装 FFmpeg，或在设置 → 存储中指定路径。",
  );
  assert.equal(
    describeError(
      { code: "ffmpeg_failed", message: "ffmpeg failed: 启动 ffmpeg 失败：program not found" },
      { lng: "zh-CN" },
    ),
    "未找到 FFmpeg，录制、转封装、烧录及不兼容流的观看回退都会受影响。请先在系统安装 FFmpeg，或在设置 → 存储中指定路径。",
  );
  assert.equal(
    describeError({ code: "ffmpeg_failed", message: "ffmpeg failed: exit 1" }, { lng: "zh-CN" }),
    "FFmpeg 执行失败：exit 1",
  );
  assert.equal(
    describeError({ code: "ffmpeg_missing", message: "ffmpeg not found in PATH" }, { lng: "en-US" }),
    "FFmpeg was not found; recording, remuxing, burn-in, and watch fallback for incompatible streams are affected. Install FFmpeg on your system, or set its path in Settings → Storage.",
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

test("mergeDouyinFollow keeps live-feed metadata when following pages are offline or sparse", () => {
  const live = {
    uid: "u-1",
    secUid: "",
    uname: "",
    avatarUrl: null,
    isLive: true,
    webRid: "938611933111",
    internalRoomId: "7708331906513767187",
    title: "正在直播的标题",
    coverUrl: "https://example.com/cover.jpg",
    areaName: "游戏",
    online: 1234,
    startedAt: 1_700_000_000,
    inPool: false,
    monitor: true,
    autoRecord: false,
    promotedRoomId: null,
  };
  const offline = {
    uid: "u-1",
    secUid: "MS4wLjAB-sec",
    uname: "抖音主播昵称",
    avatarUrl: "https://example.com/avatar.jpg",
    isLive: false,
    webRid: null,
    internalRoomId: null,
    title: "",
    coverUrl: null,
    areaName: null,
    online: null,
    startedAt: null,
    inPool: true,
    monitor: true,
    autoRecord: false,
    promotedRoomId: "room-promoted",
  };

  const merged = mergeDouyinFollow(live, offline);
  assert.equal(merged.isLive, true);
  assert.equal(merged.webRid, "938611933111");
  assert.equal(merged.internalRoomId, "7708331906513767187");
  assert.equal(merged.title, "正在直播的标题");
  assert.equal(merged.coverUrl, "https://example.com/cover.jpg");
  assert.equal(merged.areaName, "游戏");
  assert.equal(merged.online, 1234);
  assert.equal(merged.startedAt, 1_700_000_000);
  assert.equal(merged.secUid, "MS4wLjAB-sec");
  assert.equal(merged.uname, "抖音主播昵称");
  assert.equal(merged.avatarUrl, "https://example.com/avatar.jpg");
  assert.equal(merged.inPool, true);
  assert.equal(merged.promotedRoomId, "room-promoted");

  // 翻页项本身带完整在播信息时以它为主，同时保留首屏缺失的补充字段。
  const liveFromPage = {
    ...live,
    uname: "翻页在播主播",
    webRid: "111222333444",
    title: "翻页标题",
    online: 5678,
  };
  const promoted = mergeDouyinFollow(offline, liveFromPage);
  assert.equal(promoted.isLive, true);
  assert.equal(promoted.webRid, "111222333444");
  assert.equal(promoted.uname, "翻页在播主播");
  assert.equal(promoted.title, "翻页标题");
  assert.equal(promoted.online, 5678);
  assert.equal(promoted.avatarUrl, "https://example.com/avatar.jpg");
});

test("Douyin import keeps start time and source together, without carrying an old title into a new live", () => {
  const feed = {
    uid: "live-1", uname: "主播", isLive: true, webRid: "101", internalRoomId: "1011",
    startedAt: 1700000060, startedAtSource: "start_time", title: "决赛", coverUrl: "old.jpg",
  };
  const list = { ...feed, startedAt: 1700000000, startedAtSource: "create_time", title: "", coverUrl: null };
  const merged = mergeDouyinFollow(feed, list);
  assert.equal(merged.startedAt, feed.startedAt);
  assert.equal(merged.startedAtSource, "start_time");
  assert.equal(merged.title, "决赛");
  assert.equal(merged.coverUrl, "old.jpg");
  const later = mergeDouyinFollow(feed, { ...feed, startedAt: 1700000360, title: "", coverUrl: null });
  assert.equal(later.coverUrl, null);
  assert.equal(later.title, "");
  const changed = mergeDouyinFollow(feed, { ...list, internalRoomId: "1012" });
  assert.equal(changed.title, "");
  assert.equal(changed.coverUrl, null);
  assert.equal(mergeDouyinFollow({ ...feed, isLive: false }, list).coverUrl, null);
  assert.equal(changed.startedAtSource, "create_time");
  for (const meta of [merged, changed]) {
    const { roomInputs } = planDouyinImport([], [{ user: { uid: "live-1", uname: "主播" }, meta }]);
    assert.equal(roomInputs[0].startedAt, meta.startedAt);
    assert.equal(roomInputs[0].startedAtSource, meta.startedAtSource);
  }
});

test("Douyin import indexes a mixed room list once and ignores matching IDs on other platforms", () => {
  let reads = 0;
  const rooms = Array.from({length: 5000}, (_, i) => ({
    platform: i % 5 ? "soop" : "douyin", id: String(i),
    get roomKey() { reads++; return "web-" + i; },
    platformUid: "uid-" + i, internalRoomId: String(10000 + i),
  }));
  const chosen = Array.from({length: 1000}, (_, i) => ({
    user: { uid: "uid-" + i, uname: "test" }, meta: { uid: "uid-" + i, isLive: false },
  }));
  const plan = planDouyinImport(rooms, chosen);
  assert.equal(plan.pending.length, 800);
  assert.equal(plan.roomInputs.length, 200);
  assert.equal(plan.roomInputs.at(-1).roomId, "web-995");
  assert.ok(reads <= rooms.length + chosen.length);
});

test("SOOP accepts a partial preview but blocks empty, failed, refreshing and duplicate submissions", () => {
  const partial = { phase: "partial", source: "soop", userCount: 4, importing: false };
  assert.equal(canTriggerFollowImport(partial), true);
  assert.equal(canTriggerFollowImport({ ...partial, userCount: 0 }), false);
  assert.equal(canTriggerFollowImport({ ...partial, importing: true }), false);
  for (const phase of ["follows", "followError", "statusError"]) {
    assert.equal(canTriggerFollowImport({ ...partial, phase }), false);
  }
  for (const source of ["bilibili", "douyu", "huya", "douyin"]) {
    assert.equal(canTriggerFollowImport({ ...partial, source }), false);
  }
});

test("canTriggerFollowImport allows Douyin live-first import but keeps other platforms on ready while loading", () => {
  assert.equal(
    canTriggerFollowImport({ phase: "follows", source: "douyin", userCount: 3, importing: false }),
    true,
  );
  assert.equal(
    canTriggerFollowImport({ phase: "ready", source: "douyin", userCount: 0, importing: false }),
    true,
  );
  assert.equal(
    canTriggerFollowImport({ phase: "follows", source: "douyin", userCount: 0, importing: false }),
    false,
  );
  for (const source of ["bilibili", "douyu", "huya"]) {
    assert.equal(
      canTriggerFollowImport({ phase: "follows", source, userCount: 10, importing: false }),
      false,
      `${source} 仍需等 ready`,
    );
    assert.equal(
      canTriggerFollowImport({ phase: "ready", source, userCount: 10, importing: false }),
      true,
    );
  }
  assert.equal(
    canTriggerFollowImport({ phase: "ready", source: "huya", userCount: 10, importing: true }),
    false,
  );
  assert.equal(
    canTriggerFollowImport({ phase: "follows", source: "douyin", userCount: 10, importing: true }),
    false,
  );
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
  const selectors = [];
  const doc = {
    activeElement: last,
    getElementById: () => root,
    querySelectorAll: (selector) => {
      selectors.push(selector);
      return layers;
    },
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

  // Nested dialog/alertdialog on top (e.g. BurnDialog, task confirm): trap yields to Radix focus management.
  layers = [container, { contains: () => false }];
  prevented = false;
  focused = null;
  listeners.get("keydown")({ key: "Tab", shiftKey: false, defaultPrevented: false, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false);
  assert.equal(focused, null);
  assert.ok(
    selectors.some((selector) => selector.includes('[role="alertdialog"]')),
    "layer detection must include top-level alertdialogs",
  );

  deactivate();
  assert.equal(root.inert, false);
  assert.equal(listeners.size, 0);
});

test("media theater inert boundary keeps toast, undo toast and resize handles interactive", (t) => {
  const listeners = new Map();
  const win = {
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    removeEventListener(type) {
      listeners.delete(type);
    },
  };
  const toast = { inert: false, contains: () => false };
  const undo = { inert: false, contains: () => false };
  const resize = { inert: false, contains: () => false };
  const shell = { inert: false, contains: () => false };
  const root = {
    inert: false,
    querySelector: (selector) => (selector === "[data-app-shell]" ? shell : null),
    contains: (node) => node === shell || node === toast || node === undo || node === resize,
  };
  const container = { focus() {}, contains: () => false, querySelectorAll: () => [] };
  const doc = {
    activeElement: null,
    getElementById: () => root,
    querySelectorAll: () => [container],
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

  const deactivate = activateFocusTrap(container);
  assert.equal(root.inert, false);
  assert.equal(shell.inert, true);
  assert.equal(shell.contains(toast), false);
  assert.equal(shell.contains(undo), false);
  assert.equal(shell.contains(resize), false);
  assert.equal(toast.inert, false);
  assert.equal(undo.inert, false);
  assert.equal(resize.inert, false);
  deactivate();
  assert.equal(root.inert, false);
  assert.equal(shell.inert, false);

  // App 结构：三个高层级浮层必须渲染在 inert 应用主壳之外。
  const appSource = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(appSource, /data-app-shell/);
  const mainEnd = appSource.indexOf("</motion.main>");
  assert.ok(mainEnd > 0);
  const tail = appSource.slice(mainEnd);
  assert.ok(tail.includes("</div>"));
  for (const component of ["<ToastStack", "<UndoToast", "<ResizeHandles"]) {
    const index = appSource.indexOf(component);
    assert.ok(index > mainEnd, `${component} must render outside the inert app shell`);
  }
});

test("nested focus traps restore shell inert after parent-first out-of-order cleanup", (t) => {
  const listeners = new Map();
  const win = {
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    removeEventListener(type) {
      listeners.delete(type);
    },
  };
  const shell = { inert: false, contains: () => false };
  const parentContainer = { contains: () => false, querySelectorAll: () => [] };
  const childContainer = { contains: () => false, querySelectorAll: () => [] };
  const oldWin = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: win });
  t.after(() => {
    if (oldWin) Object.defineProperty(globalThis, "window", oldWin);
    else delete globalThis.window;
  });

  const releaseParent = activateFocusTrap(parentContainer, shell);
  assert.equal(shell.inert, true);
  const releaseChild = activateFocusTrap(childContainer, shell);
  assert.equal(shell.inert, true);

  // 父级（剧院）先卸载、子级（弹幕设置面板）后卸载也不能把 shell 永久留在 inert。
  releaseParent();
  assert.equal(shell.inert, true);
  releaseChild();
  assert.equal(shell.inert, false);
  // 重复 cleanup 不能把引用计数减成负数或破坏状态。
  releaseChild();
  assert.equal(shell.inert, false);
});

test("app notice subscription runs before and survives system notification permission failures", async () => {
  const order = [];
  const errors = [];
  let deliver = null;
  const received = [];
  const bridge = connectNoticeBridge({
    subscribe: (handler) => {
      order.push("subscribe");
      deliver = handler;
      return Promise.resolve(() => order.push("unlisten"));
    },
    onNotice: (notice, sendSystem) => {
      received.push(notice);
      sendSystem("title", "body");
    },
    requestSystemNotifier: () => {
      order.push("permission");
      return Promise.reject(new Error("denied"));
    },
    onError: (stage, err) => errors.push([stage, err.message]),
  });
  assert.deepEqual(order, ["subscribe", "permission"]);
  deliver({ kind: "disk_full", hostName: "host", suppress: false });
  assert.equal(received.length, 1);
  assert.deepEqual(resolveNoticePreferences(null), DEFAULT_NOTICE_PREFS);
  assert.equal(resolveNoticePreferences(null).notifyEnabled, true);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(errors, [["permission", "denied"]]);
  bridge.dispose();

  // 权限接口同步抛错同样不能阻止应用内通知监听。
  let deliverSyncError = null;
  const bridgeWithThrow = connectNoticeBridge({
    subscribe: (handler) => {
      deliverSyncError = handler;
      return Promise.resolve(() => undefined);
    },
    onNotice: (notice) => received.push(notice),
    requestSystemNotifier: () => {
      throw new Error("plugin import failed");
    },
    onError: (stage, err) => errors.push([stage, err.message]),
  });
  deliverSyncError({ kind: "started", hostName: "host2", suppress: false });
  assert.equal(received.length, 2);
  assert.ok(errors.some(([stage, message]) => stage === "permission" && message === "plugin import failed"));
  bridgeWithThrow.dispose();

  const appSource = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(appSource, /connectNoticeBridge<AppNotice>/);
  assert.match(appSource, /resolveNoticePreferences\(notifyRef\.current\)/);
});

test("paused cross-window replay seek resets cursor, clears fixed items, and resumes from zero", () => {
  const messages = [0, 30_000, 90_000, 120_000, 150_000].map((offsetMs) => ({ offsetMs }));
  let state = {
    cursor: 4,
    lastPos: 120_000,
    lastMessages: messages,
    lastSeekRevision: 0,
    waitingForWindow: false,
  };

  // 暂停态小幅 currentTime 漂移不清屏，也不覆写 lastPos。
  const drift = planReplayFrame({
    messages,
    pos: 120_001,
    oldest: 110_001,
    paused: true,
    seekRevision: 0,
    state,
  });
  assert.equal(drift.rebuild, false);
  assert.equal(drift.updateLastPos, false);

  // 暂停态从 120000ms 跨窗 seek 回 0ms：seekRevision 递增立即触发重建与游标归零。
  const seek = planReplayFrame({
    messages,
    pos: 0,
    oldest: 0,
    paused: true,
    seekRevision: 1,
    state,
  });
  assert.equal(seek.jumped, true);
  assert.equal(seek.rebuild, true);
  assert.equal(seek.outside, false);
  assert.equal(seek.cursor, 0);
  assert.equal(seek.updateLastPos, true);

  // 即使调用方漏递增 seekRevision，暂停态大跨度回退也能防御性重建。
  const defensive = planReplayFrame({
    messages,
    pos: 0,
    oldest: 0,
    paused: true,
    seekRevision: 0,
    state,
  });
  assert.equal(defensive.rebuild, true);
  assert.equal(defensive.cursor, 0);

  // 重置游标后从 0 续播，00:00–02:00 的消息按序渲染。
  let cursor = seek.cursor;
  state = {
    cursor,
    lastPos: 0,
    lastMessages: messages,
    lastSeekRevision: 1,
    waitingForWindow: seek.waitingForWindow,
  };
  const rendered = [];
  for (let pos = 0; pos <= 120_000; pos += 1000) {
    const plan = planReplayFrame({
      messages,
      pos,
      oldest: Math.max(0, pos - 10_000),
      paused: false,
      seekRevision: 1,
      state,
    });
    assert.equal(plan.rebuild, false);
    while (cursor < messages.length && messages[cursor].offsetMs <= pos) {
      rendered.push(messages[cursor++].offsetMs);
    }
    state = {
      cursor,
      lastPos: plan.updateLastPos ? pos : state.lastPos,
      lastMessages: messages,
      lastSeekRevision: 1,
      waitingForWindow: plan.waitingForWindow,
    };
  }
  assert.deepEqual(rendered, [0, 30_000, 90_000, 120_000]);
});

test("danmaku settings panel consumes Escape and backdrop click dismisses overlays without playback", (t) => {
  const panel = { contains: () => false };
  let layers = [panel];
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: { querySelectorAll: () => layers },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });

  assert.equal(shouldCloseDanmakuPanelOnEscape({ key: "Escape", defaultPrevented: false }, panel), true);
  assert.equal(shouldCloseDanmakuPanelOnEscape({ key: "Escape", defaultPrevented: true }, panel), false);
  assert.equal(shouldCloseDanmakuPanelOnEscape({ key: "Enter", defaultPrevented: false }, panel), false);

  // 嵌套菜单优先处理 Escape，不直接关闭设置面板。
  layers = [panel, { contains: () => false }];
  assert.equal(shouldCloseDanmakuPanelOnEscape({ key: "Escape", defaultPrevented: false }, panel), false);

  assert.equal(resolveStageClickAction({ prefsOpen: true, qualityOpen: false }), "dismiss-overlays");
  assert.equal(resolveStageClickAction({ prefsOpen: false, qualityOpen: true }), "dismiss-overlays");
  assert.equal(resolveStageClickAction({ prefsOpen: false, qualityOpen: false }), "toggle-play");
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


function sampleRoomRecord(overrides = {}) {
  return {
    id: "room-1",
    platform: "bilibili",
    roomKey: "7734200",
    canonicalUrl: "https://live.bilibili.com/7734200",
    title: "测试直播间",
    hostName: "测试主播",
    avatarUrl: null,
    coverUrl: null,
    areaName: null,
    isLive: false,
    startedAt: null,
    online: null,
    autoRecord: true,
    monitorPaused: false,
    recordQn: 10000,
    viewQn: 0,
    recordLine: null,
    lastCheckedAt: null,
    lastSessionId: null,
    lastSessionStartedAt: null,
    lastSessionDurationMs: 0,
    lastSessionStatus: null,
    lastSessionReason: null,
    lastSessionFileSize: 0,
    lastSessionQuality: null,
    note: "old-note",
    tags: "old-tag",
    titleInclude: null,
    titleExclude: null,
    splitMaxDurationSec: null,
    splitMaxSizeMb: null,
    notifyLive: null,
    notifyError: null,
    createdAt: 0,
    updatedAt: 0,
    platformUid: null,
    batchFollow: false,
    internalRoomId: null,
    removedAt: null,
    ...overrides,
  };
}

test("F-48 modal detail drawers have dialog semantics and focus traps, and UndoToast ignores modal hotkeys", (t) => {
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  const tasks = readFileSync(new URL("../src/features/tasks/TaskDetailDrawer.tsx", import.meta.url), "utf8");
  for (const source of [monitor]) {
    assert.match(source, /role="dialog"/);
    assert.match(source, /aria-modal="true"/);
    assert.match(source, /activateFocusTrap\(/);
    assert.match(source, /tabIndex=\{-1\}/);
    assert.match(source, /previous\.focus/);
    assert.match(source, /layerHandlesKey\(event, (drawerRef|panelRef)\.current\)/);
  }
  for (const source of [tasks]) {
    assert.match(source, /role="dialog"/);
    assert.match(source, /aria-modal="true"/);
    assert.match(source, /activateFocusTrap\(/);
    assert.match(source, /tabIndex=\{-1\}/);
    assert.match(source, /layerHandlesKey\(event, panelRef\.current\)/);
  }
  const tasksPage = readFileSync(new URL("../src/features/tasks/TasksPage.tsx", import.meta.url), "utf8");
  assert.match(tasksPage, /from "\.\/taskFocus(?:\.ts)?"/);

  // 共享 Dialog 默认保留回焦；仅列表直开的任务确认框由任务控制器独占，其他共用弹窗不受影响。
  const dialog = readFileSync(new URL("../src/components/arc/dialog/dialog.tsx", import.meta.url), "utf8");
  assert.match(dialog, /restoreFocus = true/);
  assert.match(dialog, /createDialogFocusRestore\(\)/);
  const taskActions = readFileSync(new URL("../src/features/tasks/TaskActions.tsx", import.meta.url), "utf8");
  assert.match(taskActions, /restoreFocus=\{restoreFocus\}/);
  assert.match(tasksPage, /restoreFocus=\{!confirmFocusOwnedRef\.current\}/);
  const closeDialog = readFileSync(new URL("../src/features/close/CloseDialog.tsx", import.meta.url), "utf8");
  assert.match(closeDialog, /<Dialog open=\{open\} onOpenChange=/);
  assert.doesNotMatch(closeDialog, /restoreFocus=\{false\}/);

  // 任务抽屉焦点归还不依赖抽屉内的旧 previous.focus 缓存，由父级控制器解析来源并真实归还。
  const row = {
    tagName: "DIV",
    tabIndex: 0,
    isConnected: true,
    hidden: false,
    disabled: false,
    getAttribute(name) {
      return name === "data-run-id" ? "session:1" : null;
    },
    closest(selector) {
      return selector === "[data-run-id]" ? this : null;
    },
    getClientRects() {
      return [{ width: 1, height: 1 }];
    },
    focusCalls: [],
    focus(options) {
      this.focusCalls.push(options);
      doc.activeElement = this;
    },
  };
  const doc = {
    activeElement: null,
    body: { tagName: "BODY" },
    documentElement: { tagName: "HTML" },
    defaultView: null,
    querySelectorAll() {
      return [];
    },
    getElementById() {
      return null;
    },
    querySelector() {
      return null;
    },
  };
  doc.activeElement = doc.body;
  const frames = [];
  const win = {
    requestAnimationFrame(callback) {
      frames.push(callback);
      return frames.length;
    },
    cancelAnimationFrame() {},
  };
  const focusController = createTaskFocusController({ window: win, document: doc });
  focusController.begin({
    entry: "list",
    platform: null,
    initialRunId: "session:1",
    runId: "session:1",
    source: row,
  });
  focusController.close(true, { tab: "running" });
  assert.equal(frames.length, 1);
  frames.shift()(0);
  assert.equal(doc.activeElement, row);
  assert.deepEqual(row.focusCalls, [{ preventScroll: true }]);

  const undoToast = readFileSync(new URL("../src/components/arc/undo-toast/undo-toast.tsx", import.meta.url), "utf8");
  assert.match(undoToast, /data-undo-toast=""/);

  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: { querySelectorAll: (selector) => selector.includes("aria-modal") ? [{}] : [{ contains: () => false }] },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });
  const bodyTarget = { tagName: "DIV", isContentEditable: false };
  const undoButtonTarget = {
    tagName: "BUTTON",
    isContentEditable: false,
    closest: (selector) => (selector === "[data-undo-toast]" ? {} : null),
  };
  assert.equal(shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: bodyTarget }), false);
  assert.equal(shouldHandleUndoHotkey({ key: "z", metaKey: true, defaultPrevented: false, target: undoButtonTarget }), true);
});

test("F-49 room rule queue serializes note/tags patches, rolls back failed writes, and InlineTags Escape never saves", async () => {
  const room = sampleRoomRecord();
  const calls = [];
  const queue = createRoomRulesQueue((id, rules) => new Promise((resolve, reject) => {
    calls.push({ id, rules, resolve, reject });
  }));
  const first = queue.patch(room, { note: "new-note" });
  const second = queue.patch(room, { tags: "new-tag" });
  await Promise.resolve();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].id, room.id);
  assert.equal(calls[0].rules.note, "new-note");
  assert.equal(calls[0].rules.tags, "old-tag");
  calls[0].resolve();
  await first;
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.length, 2);
  assert.equal(calls[1].rules.note, "new-note");
  assert.equal(calls[1].rules.tags, "new-tag");
  calls[1].resolve();
  await second;

  const failedCalls = [];
  const failingQueue = createRoomRulesQueue((id, rules) => new Promise((resolve, reject) => {
    failedCalls.push({ id, rules, resolve, reject });
  }));
  const bad = failingQueue.patch(room, { note: "broken" });
  const follow = failingQueue.patch(room, { tags: "kept" });
  await Promise.resolve();
  failedCalls[0].reject(new Error("boom"));
  await assert.rejects(bad, /boom/);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(failedCalls.length, 2);
  assert.equal(failedCalls[1].rules.note, "old-note");
  assert.equal(failedCalls[1].rules.tags, "kept");
  failedCalls[1].resolve();
  await follow;
  failingQueue.observe({ ...room, note: "old-note", tags: "kept" });
  assert.equal(failingQueue.pendingRooms(), 0);

  const before = toRulesInput(room);
  const patch = diffRoomRules(before, { ...before, note: "diff-note" });
  assert.deepEqual(patch, { note: "diff-note" });

  assert.equal(resolveInlineTagsEscape("Escape", true), "ignore");
  assert.equal(resolveInlineTagsEscape("Escape", false), "cancel-edit");
  assert.equal(resolveInlineTagsEscape("Enter", false), "ignore");
  const tagsSource = readFileSync(new URL("../src/features/monitor/InlineTags.tsx", import.meta.url), "utf8");
  assert.match(tagsSource, /onBlur=\{onBlur\} onKeyDown=\{onKeyDown\}/);
  assert.doesNotMatch(tagsSource, /onKeyDownCapture/);
  assert.match(tagsSource, /cancellingRef/);
  const handlerStart = tagsSource.indexOf("const onKeyDown");
  const handlerEnd = tagsSource.indexOf("if (editing)");
  const handlerBody = tagsSource.slice(handlerStart, handlerEnd);
  assert.match(handlerBody, /resolveInlineTagsEscape\(event\.key, event\.defaultPrevented\)/);
  assert.ok(!handlerBody.includes("save()"));
});

test("F-50 import switching locks during import, existing offline Douyin rooms upgrade via roomsImport, busy sets are independent", () => {
  const dialog = readFileSync(new URL("../src/features/monitor/ImportFollowsDialog.tsx", import.meta.url), "utf8");
  assert.match(dialog, /disabled: importing/);
  assert.match(dialog, /if \(importing\) return;/);
  assert.match(dialog, /planDouyinImport\(/);

  const rooms = [
    { id: "room-1", roomKey: "938611933111", platformUid: null, internalRoomId: "7000000000000000001", batchFollow: false },
  ];
  const metaBase = {
    uid: "uid-1",
    secUid: "",
    uname: "主播A",
    avatarUrl: null,
    isLive: false,
    webRid: null,
    internalRoomId: "7000000000000000001",
    title: "",
    coverUrl: null,
    areaName: null,
    online: null,
    startedAt: null,
    inPool: false,
    monitor: true,
    autoRecord: false,
    promotedRoomId: null,
  };
  const existingOffline = {
    user: { uid: "uid-1", uname: "主播A", avatarUrl: null },
    status: { uid: "uid-1", roomId: null, shortId: "7000000000000000001" },
    meta: metaBase,
  };
  const newOffline = {
    user: { uid: "uid-2", uname: "主播B", avatarUrl: null },
    status: { uid: "uid-2", roomId: null, shortId: null },
    meta: { ...metaBase, uid: "uid-2", internalRoomId: null, uname: "主播B" },
  };
  const plan = planDouyinImport(rooms, [existingOffline, newOffline]);
  assert.equal(plan.roomInputs.length, 1);
  assert.equal(plan.roomInputs[0].platform, "douyin");
  assert.equal(plan.roomInputs[0].roomId, "938611933111");
  assert.equal(plan.roomInputs[0].internalRoomId, "7000000000000000001");
  assert.equal(plan.pending.length, 1);
  assert.equal(plan.pending[0].uid, "uid-2");

  const webRidPlan = planDouyinImport(rooms, [{
    user: { uid: "uid-1", uname: "主播A" },
    status: { uid: "uid-1", roomId: "938611933111" },
    meta: { ...metaBase, webRid: "938611933111", internalRoomId: null, isLive: false },
  }]);
  assert.equal(webRidPlan.roomInputs.length, 1);
  assert.equal(webRidPlan.pending.length, 0);

  let busy = new Set();
  busy = addBusyKey(busy, "a");
  busy = addBusyKey(busy, "b");
  assert.equal(busy.has("a"), true);
  assert.equal(busy.has("b"), true);
  busy = removeBusyKey(busy, "a");
  assert.equal(busy.has("a"), false);
  assert.equal(busy.has("b"), true);
  assert.equal(addBusyKey(busy, "b"), busy);
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  const account = readFileSync(new URL("../src/features/settings/AccountSection.tsx", import.meta.url), "utf8");
  assert.match(monitor, /useState<Set<string>>/);
  assert.match(monitor, /removedBusy\.has\(item\.room\.id\)/);
  assert.match(monitor, /addBusyKey\(prev, roomId\)/);
  assert.match(monitor, /removeBusyKey\(prev, roomId\)/);
  assert.match(account, /useState<Set<Platform>>/);
  assert.match(account, /loggingOut\.has\(spec\.id\)/);
  assert.match(account, /addBusyKey\(prev, platform\)/);
  assert.match(account, /removeBusyKey\(prev, platform\)/);
});

test("F-51 stale settings/language responses are ignored, dropdown footer is keyboard reachable, stale mediaPlay errors are muted", () => {
  const holder = { current: 0 };
  const first = nextRequestSeq(holder);
  const second = nextRequestSeq(holder);
  assert.equal(isLatestRequestSeq(holder, first), false);
  assert.equal(isLatestRequestSeq(holder, second), true);
  invalidateRequestSeq(holder);
  assert.equal(isLatestRequestSeq(holder, second), false);

  const settingsView = readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  assert.match(settingsView, /const saveSeq = useRef\(0\)/);
  assert.match(settingsView, /isLatestRequestSeq\(saveSeq, seq\)/);
  assert.match(settingsView, /invalidateRequestSeq\(saveSeq\)/);
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /const persistSeq = useRef\(0\)/);
  assert.match(app, /preferencePersistence\.persist\(patch, seq\)/);
  const preferenceSync = readFileSync(
    new URL("../src/features/settings/preferenceSync.ts", import.meta.url),
    "utf8",
  );
  assert.match(preferenceSync, /latestByField\[field\] = id;/);
  assert.match(preferenceSync, /if \(latestByField\[field\] !== id\) continue;/);

  assert.equal(cycleMenuFocusIndex(-1, 4, false), 0);
  assert.equal(cycleMenuFocusIndex(3, 4, false), 0);
  assert.equal(cycleMenuFocusIndex(0, 4, true), 3);
  assert.equal(cycleMenuFocusIndex(-1, 0, false), -1);

  const dropdown = readFileSync(new URL("../src/components/arc/dropdown-menu/dropdown-menu.tsx", import.meta.url), "utf8");
  assert.match(dropdown, /onContentKeyDown/);
  assert.match(dropdown, /footerFocusables/);
  assert.match(dropdown, /onKeyDown=\{onContentKeyDown\}/);
  const hold = readFileSync(new URL("../src/components/arc/hold-to-confirm/hold-to-confirm.tsx", import.meta.url), "utf8");
  assert.match(hold, /event\.key !== " " && event\.key !== "Enter"/);
  assert.match(hold, /onKeyDown=\{onKeyDown\} onKeyUp=\{onKeyUp\}/);

  const media = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  const playErrors = [...media.matchAll(/notify\.error\(err, t\("media\.playFailed"\)\)/g)];
  assert.ok(playErrors.length >= 4);
  for (const match of playErrors) {
    const before = media.slice(Math.max(0, match.index - 320), match.index);
    assert.ok(
      /seq === playSeqRef\.current|playSeqRef\.current === seq/.test(before),
      `mediaPlay error must be guarded by play seq near offset ${match.index}`,
    );
  }
  assert.match(media, /mediaRevealFile\(playing\.item\.id, playing\.item\.danmakuPath!\)\.catch\(\(err\) =>/);
  assert.doesNotMatch(media, /mediaRevealFile\(playing\.item\.id, playing\.item\.danmakuPath!\)\.catch\(\(\) => undefined\)/);
});

test("F-52 WatchPage keeps persistence disabled after mount failure and consumes Escape in overlays first", () => {
  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  assert.match(watch, /const persistOk = useRef\(false\)/);
  assert.match(watch, /catch\(\(err\) => \{[\s\S]{0,320}persistOk\.current = false;/);
  assert.match(watch, /role="menu"[\s\S]{0,160}aria-label=\{t\("watch\.layout\.title"\)\}/);
  assert.match(watch, /role="dialog"[\s\S]{0,160}aria-modal="true"[\s\S]{0,160}aria-label=\{t\("watch\.panel\.title"\)\}/);
  const escapeStart = watch.indexOf('if (event.key === "Escape") {');
  assert.ok(escapeStart > 0);
  const escapeEnd = watch.indexOf('if (event.key === "F11"', escapeStart);
  assert.ok(escapeEnd > escapeStart);
  const escapeBlock = watch.slice(escapeStart, escapeEnd);
  assert.ok(escapeBlock.indexOf("layoutOpenRef.current") > -1);
  assert.ok(escapeBlock.indexOf("panelOpenRef.current") > -1);
  assert.ok(escapeBlock.indexOf("layerHandlesKey(event)") > escapeBlock.indexOf("panelOpenRef.current"));
  assert.match(escapeBlock, /stopPropagation\(\)/);
  assert.match(escapeBlock, /resolveFullscreenEscapeAction/);
});

test("F-53 playback watchdog covers first-frame stalls and Player guards pointer/play/stopLoad", () => {
  let state = { lastTime: -1, stalls: 0, stableTicks: 0 };
  const actions = [];
  for (let tick = 0; tick < 6; tick += 1) {
    const step = stepPlaybackWatchdog(state, {
      manifestReady: true,
      readyState: 1,
      paused: false,
      seeking: false,
      currentTime: 0,
      starting: true,
      startPaused: false,
    });
    state = step.state;
    actions.push(step.action);
    if (tick === 0) assert.equal(step.awaitingFirstFrame, true);
  }
  assert.deepEqual(actions, ["idle", "nudge", "idle", "nudge", "idle", "reload"]);

  const pausedStep = stepPlaybackWatchdog({ lastTime: -1, stalls: 0, stableTicks: 0 }, {
    manifestReady: true,
    readyState: 1,
    paused: true,
    seeking: false,
    currentTime: 0,
    starting: false,
    startPaused: false,
  });
  assert.equal(pausedStep.action, "idle");
  assert.equal(pausedStep.state.stalls, 0);

  let playingState = { lastTime: 10, stalls: 0, stableTicks: 0 };
  for (let tick = 0; tick < 6; tick += 1) {
    playingState = stepPlaybackWatchdog(playingState, {
      manifestReady: true,
      readyState: 2,
      paused: false,
      seeking: false,
      currentTime: 10,
      starting: false,
      startPaused: false,
    }).state;
  }
  assert.equal(playingState.stalls, 6);

  let healthyState = { lastTime: -1, stalls: 0, stableTicks: 0 };
  let healthy = false;
  for (let tick = 1; tick <= 5; tick += 1) {
    const step = stepPlaybackWatchdog(healthyState, {
      manifestReady: true,
      readyState: 2,
      paused: false,
      seeking: false,
      currentTime: tick,
      starting: false,
      startPaused: false,
    });
    healthyState = step.state;
    healthy = step.healthy;
  }
  assert.equal(healthy, true);

  const player = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
  assert.match(player, /event\.currentTarget\.setPointerCapture\?\.\(event\.pointerId\)/);
  assert.match(player, /event\.currentTarget\.releasePointerCapture\?\.\(event\.pointerId\)/);
  assert.match(player, /const gen = \+\+playGenRef\.current/);
  assert.match(player, /if \(gen !== playGenRef\.current \|\| video !== videoRef\.current\) return;/);
  assert.match(player, /stepPlaybackWatchdog\(watchdog/);
  assert.match(player, /hls\.stopLoad\(\)/);
});

test("F-54 nested fullscreen exits step by step, macOS minimum aligns, playback quality and native HLS HEVC are guarded", async (t) => {
  assert.equal(resolveFullscreenEscapeAction(true, true), "exit-dom");
  assert.equal(resolveFullscreenEscapeAction(false, true), "exit-window");
  assert.equal(resolveFullscreenEscapeAction(false, false), "none");

  let requested = 0;
  let exited = 0;
  const shell = { webkitRequestFullscreen() { requested += 1; } };
  const doc = {
    webkitFullscreenElement: shell,
    webkitExitFullscreen() { exited += 1; },
  };
  assert.equal(documentFullscreenElement(doc), shell);
  await exitDocumentFullscreen(doc);
  await requestDocumentFullscreen(shell);
  assert.equal(exited, 1);
  assert.equal(requested, 1);

  assert.deepEqual(readVideoPlaybackQuality(null), { droppedVideoFrames: 0, totalVideoFrames: 0 });
  assert.deepEqual(readVideoPlaybackQuality({}), { droppedVideoFrames: 0, totalVideoFrames: 0 });
  assert.deepEqual(
    readVideoPlaybackQuality({ getVideoPlaybackQuality: () => ({ droppedVideoFrames: 3, totalVideoFrames: 9 }) }),
    { droppedVideoFrames: 3, totalVideoFrames: 9 },
  );
  assert.deepEqual(
    readVideoPlaybackQuality({ getVideoPlaybackQuality: () => { throw new Error("unsupported"); } }),
    { droppedVideoFrames: 0, totalVideoFrames: 0 },
  );

  const conf = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
  assert.equal(conf.bundle.macOS.minimumSystemVersion, "13.3");
  const player = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
  assert.match(player, /readVideoPlaybackQuality\(video\)/);
  assert.doesNotMatch(player, /video\.getVideoPlaybackQuality\(\)/);
  assert.match(player, /webkitfullscreenchange/);
  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  assert.match(watch, /resolveFullscreenEscapeAction/);
  assert.match(watch, /exitDocumentFullscreen/);

  const originalMediaSource = Object.getOwnPropertyDescriptor(globalThis, "MediaSource");
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, "document");
  t.after(() => {
    if (originalMediaSource) Object.defineProperty(globalThis, "MediaSource", originalMediaSource);
    else delete globalThis.MediaSource;
    if (originalDocument) Object.defineProperty(globalThis, "document", originalDocument);
    else delete globalThis.document;
  });
  delete globalThis.MediaSource;
  const fakeVideo = { canPlayType: (type) => (type === "application/vnd.apple.mpegurl" ? "maybe" : type.includes("hvc1") ? "probably" : "") };
  Object.defineProperty(globalThis, "document", { configurable: true, value: { createElement: () => fakeVideo } });
  assert.equal(videoCodecSupported("h265"), true);
  assert.equal(videoCodecSupported("av1"), false);
  Object.defineProperty(globalThis, "document", { configurable: true, value: undefined });
  assert.equal(videoCodecSupported("h265"), false);
  Object.defineProperty(globalThis, "MediaSource", { configurable: true, value: {} });
  Object.defineProperty(globalThis, "document", { configurable: true, value: { createElement: () => fakeVideo } });
  assert.equal(videoCodecSupported("h265"), true);
});

test("F-55 emote failures use bounded TTL cache and DanmakuCanvas relayouts/redraws while paused", () => {
  assert.equal(EMOTE_FAILURE_TTL_MS, 30_000);
  assert.equal(MAX_FAILED_EMOTES, 512);
  let now = 1000;
  const cache = createEmoteFailureCache({ ttlMs: 1000, maxEntries: 2, now: () => now });
  cache.markFailed("a");
  cache.markFailed("b");
  assert.equal(cache.isCoolingDown("a"), true);
  assert.equal(cache.isCoolingDown("missing"), false);
  now = 2000;
  assert.equal(cache.isCoolingDown("a"), false);
  now = 3000;
  cache.markFailed("a");
  cache.markFailed("b");
  cache.markFailed("c");
  assert.equal(cache.size, 2);
  assert.equal(cache.isCoolingDown("a"), false);
  assert.equal(cache.isCoolingDown("b"), true);
  assert.equal(cache.isCoolingDown("c"), true);

  const canvas = readFileSync(new URL("../src/features/watch/DanmakuCanvas.tsx", import.meta.url), "utf8");
  assert.match(canvas, /createEmoteFailureCache\(\)/);
  assert.match(canvas, /const scSession = roomId \?\? ""/);
  const prefsStart = canvas.indexOf("onPrefsChangeRef.current = () =>");
  const prefsEnd = canvas.indexOf("const scBodyOf", prefsStart);
  const prefsBlock = canvas.slice(prefsStart, prefsEnd);
  assert.match(prefsBlock, /relayoutActive\(\)/);
  assert.match(prefsBlock, /redrawRef\.current\?\.\(\)/);
  assert.doesNotMatch(prefsBlock, /scItems\.length = 0/);
  assert.match(canvas, /const relayoutActive = \(\) => \{/);
  assert.match(canvas, /message: entry\.message/);
  assert.match(canvas, /message,\n\s+segments: laid\.segments/);
  assert.match(canvas, /if \(pausedRef\.current\) redrawRef\.current\?\.\(\);/);
});


test("F-54 fullscreenchange before Escape consumes the first key so window fullscreen survives", () => {
  assert.equal(DOM_FULLSCREEN_EXIT_GRACE_MS, 250);
  assert.equal(resolveFullscreenEscapeAction(true, true, false), "exit-dom");
  assert.equal(resolveFullscreenEscapeAction(false, true, true), "consume");
  assert.equal(resolveFullscreenEscapeAction(false, false, true), "consume");
  assert.equal(resolveFullscreenEscapeAction(false, true, false), "exit-window");
  assert.equal(resolveFullscreenEscapeAction(false, false, false), "none");

  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  assert.match(watch, /const domFullscreenExitedAtRef = useRef<number \| null>\(null\)/);
  assert.match(watch, /if \(was && !next\) \{[\s\S]{0,260}domFullscreenExitedAtRef\.current = performance\.now\(\)/);
  assert.match(watch, /performance\.now\(\) - exitedAt <= DOM_FULLSCREEN_EXIT_GRACE_MS/);
  assert.match(watch, /action === "consume"[\s\S]{0,260}domFullscreenExitedAtRef\.current = null/);
});

test("F-55 narrow 3-column cells keep player controls (including fit and fullscreen) fully visible", () => {
  const player = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
  const css = readFileSync(new URL("../src/features/watch/player-controls.css", import.meta.url), "utf8");

  assert.match(player, /"player-controls absolute inset-x-0 bottom-0/);
  assert.match(player, /<span className="player-controls__time" data-vod=\{vod \? "" : undefined\}>/);
  assert.match(player, /className="player-controls__quality"/);
  assert.doesNotMatch(player, /w-\[108px\]/);

  const containerRule = css.match(/\.player-controls\s*\{[^}]*\}/);
  assert.ok(containerRule, ".player-controls rule must exist");
  assert.match(containerRule[0], /container-type:\s*inline-size/);
  assert.doesNotMatch(containerRule[0], /overflow:\s*hidden/);

  const baseQuality = css.match(/\.player-controls \.player-controls__quality\s*\{[^}]*\}/);
  assert.ok(baseQuality, "base quality trigger rule must exist");
  assert.match(baseQuality[0], /width:\s*108px/);

  const block440 = css.match(/@container \(max-width: 440px\) \{([\s\S]*?)\n\}/)?.[1];
  assert.ok(block440, "@container (max-width: 440px) block must exist");
  assert.match(block440, /\.player-controls__area\s*\{[^}]*padding:\s*0 6px/);
  assert.match(block440, /\.player-controls__button\s*\{[^}]*width:\s*26px[^}]*height:\s*26px[^}]*margin:\s*0 1px/);
  assert.match(block440, /\.player-controls__button svg\s*\{[^}]*width:\s*20px[^}]*height:\s*20px/);
  assert.match(block440, /\.player-controls__time:not\(\[data-vod\]\)\s*\{[^}]*display:\s*none/);
  assert.match(block440, /\.player-controls__quality\s*\{[^}]*width:\s*auto[^}]*max-width:\s*82px/);

  const block325 = css.match(/@container \(max-width: 325px\) \{([\s\S]*?)\n\}/)?.[1];
  assert.ok(block325, "@container (max-width: 325px) block must exist");
  assert.match(block325, /\.player-controls__area\s*\{[^}]*padding:\s*0 4px/);
  assert.match(block325, /\.player-controls__button\s*\{[^}]*width:\s*24px[^}]*height:\s*24px[^}]*margin:\s*0;/);
  assert.match(block325, /\.player-controls__button svg\s*\{[^}]*width:\s*18px[^}]*height:\s*18px/);
  assert.match(block325, /\.player-controls__quality\s*\{[^}]*max-width:\s*66px/);

  const numberIn = (source, pattern, label) => {
    const match = source.match(pattern);
    assert.ok(match, `missing ${label}`);
    return Number(match[1] ?? 0);
  };
  const CONTROL_COUNT = 8; // 播放、刷新、音量、画中画、弹幕开关、弹幕设置、铺满格子、全屏
  const qualityMargins = numberIn(baseQuality[0], /margin:\s*0 (\d+)px/, "quality horizontal margin") * 2;

  // 440px 档（362px 槽位）：直播隐藏累计时长，总宽必须 <= 330px 且 <= 362px。
  const areaPadding440 = numberIn(block440, /\.player-controls__area\s*\{[^}]*padding:\s*0 (\d+)px/, "440 area padding");
  const buttonWidth440 = numberIn(block440, /\.player-controls__button\s*\{[^}]*width:\s*(\d+)px/, "440 button width");
  const buttonMargin440 = numberIn(block440, /\.player-controls__button\s*\{[^}]*margin:\s*0 (\d+)px/, "440 button margin");
  const qualityMax440 = numberIn(block440, /\.player-controls__quality\s*\{[^}]*max-width:\s*(\d+)px/, "440 quality max width");
  const budget440 = areaPadding440 * 2
    + CONTROL_COUNT * (buttonWidth440 + buttonMargin440 * 2)
    + qualityMax440 + qualityMargins;
  assert.ok(budget440 <= 330, `440px container budget ${budget440}px exceeds 330px`);
  assert.ok(budget440 <= 362, `440px container budget ${budget440}px exceeds 362px slot`);

  // 325px 档（最低 280px 槽位）：全部控制项总宽必须 <= 272px 且 <= 280px。
  const areaPadding325 = numberIn(block325, /\.player-controls__area\s*\{[^}]*padding:\s*0 (\d+)px/, "325 area padding");
  const buttonWidth325 = numberIn(block325, /\.player-controls__button\s*\{[^}]*width:\s*(\d+)px/, "325 button width");
  const buttonMargin325 = numberIn(block325, /\.player-controls__button\s*\{[^}]*margin:\s*0(?: (\d+)px)?;/, "325 button margin");
  const qualityMax325 = numberIn(block325, /\.player-controls__quality\s*\{[^}]*max-width:\s*(\d+)px/, "325 quality max width");
  const budget325 = areaPadding325 * 2
    + CONTROL_COUNT * (buttonWidth325 + buttonMargin325 * 2)
    + qualityMax325 + qualityMargins;
  assert.ok(budget325 <= 272, `325px container budget ${budget325}px exceeds 272px`);
  assert.ok(budget325 <= 280, `325px container budget ${budget325}px exceeds 280px minimum cell`);
});

test("F-55 SC mode transitions convert live items and font relayout avoids vertical overlap", () => {
  const chat = {
    offsetMs: 0,
    kind: "chat",
    position: "scroll",
    user: null,
    content: "普通弹幕",
    color: 0xffffff,
    emotes: [],
    superChat: null,
  };
  const superChat = {
    offsetMs: 10,
    kind: "super_chat",
    position: "scroll",
    user: "老板",
    content: "[50元] 醒目留言",
    color: 0xffffff,
    emotes: [],
    superChat: { price: 50, message: "醒目留言" },
  };
  const card = buildSuperChatCard(superChat, 1234);
  assert.ok(card);
  assert.equal(card.bornAt, 1234);
  assert.equal(card.message, superChat);
  assert.equal(card.user, "老板");
  assert.equal(card.content, superChat.content);
  assert.equal(buildSuperChatCard(chat, 1), null);

  const split = splitScrollItemsForCard([
    { message: chat, bornAt: 10 },
    { message: superChat, bornAt: 20 },
  ]);
  assert.equal(split.scroll.length, 1);
  assert.equal(split.cards.length, 1);
  assert.equal(split.cards[0].bornAt, 20);
  assert.equal(split.scroll[0].message, chat);

  const placed = [{ left: 100, width: 200, top: 4, height: 30 }];
  assert.equal(
    resolveRelayoutTop(
      { left: 120, width: 150, height: 24, preferredTop: 4 },
      placed,
      { areaTop: 4, areaBottom: 400, itemGap: 1, overlap: true },
    ),
    35,
  );
  assert.equal(
    resolveRelayoutTop(
      { left: 400, width: 100, height: 24, preferredTop: 4 },
      placed,
      { areaTop: 4, areaBottom: 400, itemGap: 1, overlap: true },
    ),
    4,
  );
  assert.equal(
    resolveRelayoutTop(
      { left: 120, width: 150, height: 24, preferredTop: 4 },
      placed,
      { areaTop: 4, areaBottom: 50, itemGap: 1, overlap: true },
    ),
    4,
  );
  assert.equal(
    resolveRelayoutTop(
      { left: 120, width: 150, height: 24, preferredTop: 4 },
      placed,
      { areaTop: 4, areaBottom: 50, itemGap: 1, overlap: false },
    ),
    26,
  );

  const canvas = readFileSync(new URL("../src/features/watch/DanmakuCanvas.tsx", import.meta.url), "utf8");
  assert.match(canvas, /replayState\.lastPos = -1/);
  assert.match(canvas, /convertScCardsToScroll\(/);
  assert.match(canvas, /convertScrollSuperChatsToCards\(/);
  assert.match(canvas, /splitScrollItemsForCard\(items\)/);
  assert.match(canvas, /if \(prefsRef\.current\.scMode === "card"\) \{/);
  assert.match(canvas, /resolveRelayoutTop\(/);
  assert.match(canvas, /placedRects\.push\(/);
  assert.match(canvas, /scItems\.push\(card\)/);
});

test("F-66 CloseDialog stays mounted for exit animation and App polling depends on boolean open state", () => {
  const close = readFileSync(new URL("../src/features/close/CloseDialog.tsx", import.meta.url), "utf8");
  assert.match(close, /type Props = \{\s*open: boolean;/);
  assert.match(close, /<Dialog open=\{open\} onOpenChange=/);
  assert.doesNotMatch(close, /<Dialog open onOpenChange=/);
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /const closeDialogOpen = closeTasks !== null;/);
  assert.match(app, /if \(!isTauri\(\) \|\| !closeDialogOpen\) return;/);
  assert.match(app, /void activeTasks\(\)[\s\S]{0,400}\}, \[closeDialogOpen\]\);/);
  assert.doesNotMatch(app, /\}, \[closeTasks\]\);/);
  assert.match(app, /<CloseDialog\s+open=\{closeDialogOpen\}\s+tasks=\{closeTasks \?\? closeSnapshotRef\.current\}/);
  assert.doesNotMatch(app, /\{closeTasks \? \(\s*<CloseDialog/);
});

test("F-66 failed previews use a local fallback and MonitorPage clears stale selectedId after load", () => {
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  const preview = readFileSync(new URL("../src/components/ui/PlatformPreview.tsx", import.meta.url), "utf8");
  assert.match(preview, /onError=\{\(\) => setFailed\(src\)\}/);
  assert.match(preview, /if \(!src\) return <>\{fallback\}/);
  assert.match(preview, /if \(failed === src\) return <>\{fallback\}/);
  assert.match(preview, /observer\?\.unobserve\(element\)/);
  assert.doesNotMatch(monitor, /new Image\(/);

  assert.match(monitor, /const hasSelectedRoom = selectedId !== null && views\.some\(\(view\) => view\.room\.id === selectedId\);/);
  assert.match(
    monitor,
    /if \(!loaded \|\| loadFailed \|\| !selectedId \|\| hasSelectedRoom\) return;[\s\S]{0,180}pendingSettingsScroll\.current = null;[\s\S]{0,100}setSelectedId\(null\);[\s\S]{0,80}setDrawerSummary\(null\);/,
  );
  assert.match(
    monitor,
    /if \(!selectedId \|\| !hasSelectedRoom \|\| !isTauri\(\)\) return;\s*void loadDrawerSummary\(selectedId\);/,
  );
  const guardedShortcuts = monitor.match(/if \(!selectedId \|\| !hasSelectedRoom\) return;/g) ?? [];
  assert.ok(guardedShortcuts.length >= 2, "Escape and W/R/F shortcut listeners must ignore stale selectedId");
  assert.match(monitor, /\}, \[selectedId, hasSelectedRoom\]\);/);
  assert.match(monitor, /\}, \[selectedId, hasSelectedRoom, views, openWatch, refreshRoom\]\);/);
});

test("F-66 ErrorBoundary uses accent-ink contrast with selectable stack and SettingsView has one main landmark", () => {
  const boundary = readFileSync(new URL("../src/components/ErrorBoundary.tsx", import.meta.url), "utf8");
  assert.match(boundary, /<pre className="[^"]*\bselect-text\b[^"]*">/);
  assert.match(boundary, /bg-accent px-3 py-1\.5 text-body font-medium text-accent-ink/);
  assert.doesNotMatch(boundary, /text-white/);

  const settings = readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(settings, /<main\b/);
  assert.match(settings, /<section className="flex min-w-0 flex-1 flex-col bg-surface">/);
  const indexStart = settings.indexOf("const SEARCH_INDEX");
  const indexEnd = settings.indexOf("const FIELD", indexStart);
  const searchIndex = settings.slice(indexStart, indexEnd);
  assert.match(searchIndex, /id: "set-monitor-backoff-cap"[\s\S]*?退避上限[\s\S]*?backoff cap/);
  assert.match(searchIndex, /id: "set-trash"[\s\S]*?回收站[\s\S]*?recycle bin[\s\S]*?trash/);
});

test("F-66 RoomRecordingsPage rounds shortfall, keeps blockedDetail and gates delete on global busy", () => {
  const media = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.match(media, /seconds: Math\.max\(1, Math\.round\(result\.shortfallMs \/ 1000\)\)/);
  assert.doesNotMatch(media, /seconds: result\.shortfallMs \/ 1000/);
  assert.match(media, /const base = t\(key\);/);
  assert.match(
    media,
    /preflight\.blockedDetail\s*\?\s*t\("burn\.withDetail", \{ message: base, detail: sanitizeDisplayText\(preflight\.blockedDetail\) \}\)/,
  );
  assert.doesNotMatch(media, /disabled=\{busy === playing\.item\.id\}/);
  assert.match(media, /disabled=\{busy !== null \|\| playBusy !== null \|\| !playGroup \|\| playGroup.clips.length !== theaterClipCount\}/);
  assert.match(media, /removalRef.current !== request \|\| busy \|\| playBusy \|\| theaterWriteRef.current/);
});

test("F-66 Player syncs dimensions on first frame, re-seeks on seekRevision, and SplitStage ignores non-primary drags", () => {
  const player = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
  assert.match(player, /seekRevision\?: number;/);
  assert.match(player, /const syncVideoDimensions = useCallback\(\(\) => \{/);
  assert.match(player, /if \(current\.width === width && current\.height === height\) return;/);
  assert.match(player, /const events = \["loadedmetadata", "loadeddata", "playing", "resize"\] as const;/);
  assert.match(player, /for \(const name of events\) video\.addEventListener\(name, onEvent\);/);
  assert.match(player, /\}, \[url, reloadKey, syncVideoDimensions\]\);/);
  assert.match(player, /\}, \[startAtSec, seekRevision, vod, url\]\);/);
  assert.match(player, /syncVideoDimensions\(\);/);
  // 窗内 seek 触发的 onSeeked 不能反过来把视频拉回窗口起点。
  assert.match(player, /skipRevisionSeekRef/);
  assert.match(player, /if \(skipRevisionOnly\) return;/);

  const media = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.match(media, /startAtSec=\{playing\.playback\.offsetMs \/ 1000\}\s*seekRevision=\{seekRevision\}/);

  const split = readFileSync(new URL("../src/features/watch/SplitStage.tsx", import.meta.url), "utf8");
  const start = split.indexOf("const startDragDivider");
  const end = split.indexOf("const moveDivider", start);
  const block = split.slice(start, end);
  assert.match(block, /if \(event\.button !== 0\) return;/);
  assert.ok(block.indexOf("event.button !== 0") < block.indexOf("event.preventDefault()"));
});

test("F-66 WatchPage clears displaced room preferences only when no remaining slot owns the room", () => {
  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  const seedStart = watch.indexOf("async function applySeed");
  const seedEnd = watch.indexOf("async function restore", seedStart);
  const seed = watch.slice(seedStart, seedEnd);
  assert.match(seed, /const previousRooms = orderRef\.current\.filter/);
  assert.match(seed, /for \(const oldRoomId of previousRooms\) \{[\s\S]{0,140}!orderRef\.current\.includes\(oldRoomId\)[\s\S]{0,80}clearRoomPrefs\(oldRoomId\)/);

  const watchRoomStart = watch.indexOf("async function watchRoom");
  const watchRoomEnd = watch.indexOf("async function handleRoomAdded", watchRoomStart);
  const watchRoom = watch.slice(watchRoomStart, watchRoomEnd);
  assert.match(watchRoom, /setOrder\(\(latest\) => applyRoomOpen\(latest, roomId, previous, target\)\);/);
  assert.match(watchRoom, /if \(previous && previous !== roomId && !orderRef\.current\.includes\(previous\)\) \{\s*clearRoomPrefs\(previous\);\s*\}/);

  const effectStart = watch.indexOf("房间被移除后");
  const effectEnd = watch.indexOf("切 Tab 会卸载本页", effectStart);
  const effect = watch.slice(effectStart, effectEnd);
  assert.match(effect, /const removedIds = orderRef\.current\.filter/);
  assert.match(effect, /for \(const roomId of removedIds\) \{[\s\S]{0,120}!orderRef\.current\.includes\(roomId\)[\s\S]{0,80}clearRoomPrefs\(roomId\)/);
});

test("F-57 F-66 new copy is localized in both locales and business callers pass localized a11y text", () => {
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const at = (obj, path) => path.split(".").reduce((value, key) => value?.[key], obj);
  assert.equal(at(en, "tasks.runState"), "Session · {{state}}");
  assert.equal(at(zh, "tasks.runState"), "本次运行 · {{state}}");
  for (const [path, enValue, zhValue] of [
    ["settings.aboutPlatformDesktop", "Desktop", "桌面端"],
    ["settings.aboutCopyFfmpegDetected", "FFmpeg detected", "已检测到 FFmpeg"],
    ["settings.aboutCopyFfmpegMissing", "FFmpeg missing", "未找到 FFmpeg"],
    ["settings.aboutStudioTitle", "LIVE STUDIO", "直播工作室"],
    ["settings.aboutStudioDanmakuSync", "FLV / TS · Danmaku Sync", "FLV / TS · 弹幕同步"],
    ["settings.aboutStudioMp4RemuxLocal", "MP4 Remux · Local Only", "MP4 转封装 · 仅本地"],
    ["settings.aboutFfmpegVersionFallback", "OK", "正常"],
    ["settings.aboutCopyright", "© 2026 OmniRec", "© 2026 OmniRec"],
    ["settings.aboutFolders", "Folders", "常用目录"],
    ["settings.aboutRuntime", "Runtime", "运行环境"],
    ["settings.aboutCopyInfo", "Copy Info", "复制信息"],
    ["monitor.tagRemove", "Remove {{tag}}", "移除 {{tag}}"],
    ["monitor.tagSelectedHint", "{{tag}} selected. Press Backspace to remove it.", "已选中 {{tag}}，按退格键移除。"],
    ["monitor.tagDuplicateHint", "{{tag}} is already added", "{{tag}} 已存在"],
    ["monitor.tagAddedHint", "Added {{tag}}", "已添加 {{tag}}"],
    ["monitor.tagRemovedHint", "Removed {{tag}}", "已移除 {{tag}}"],
  ]) {
    assert.equal(at(en, path), enValue, `en-US ${path}`);
    assert.equal(at(zh, path), zhValue, `zh-CN ${path}`);
  }
  assert.match(at(en, "monitor.holdRemoveHint"), /\{\{seconds\}\}/);
  assert.match(at(zh, "monitor.holdRemoveHint"), /\{\{seconds\}\}/);

  const tasks = readFileSync(new URL("../src/features/tasks/TaskDetailDrawer.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(tasks, /run · \{stateLabel/);
  assert.match(tasks, /t\("tasks\.runState", \{ state: status\.label \}\)/);

  const about = readFileSync(new URL("../src/features/settings/AboutSection.tsx", import.meta.url), "utf8");
  for (const literal of [
    '"Desktop"',
    '"FFmpeg detected"',
    '"FFmpeg missing"',
    '"OK"',
    "LIVE STUDIO",
    "Danmaku Sync",
    "MP4 Remux",
    "Capture Every Live Moment",
    "© 2026 OmniRec",
  ]) {
    assert.ok(!about.includes(literal), `AboutSection still hardcodes ${literal}`);
  }
  for (const key of [
    "settings.aboutPlatformDesktop",
    "settings.aboutCopyFfmpegDetected",
    "settings.aboutCopyFfmpegMissing",
    "settings.aboutStudioTitle",
    "settings.aboutFfmpegVersionFallback",
    "settings.aboutCopyright",
    "settings.aboutFolders",
    "settings.aboutRuntime",
    "settings.aboutCopyInfo",
  ]) {
    assert.ok(about.includes(`t("${key}"`), `AboutSection must use ${key}`);
  }

  const hold = readFileSync(new URL("../src/components/arc/hold-to-confirm/hold-to-confirm.tsx", import.meta.url), "utf8");
  assert.match(hold, /holdHint\?: string;/);
  assert.match(hold, /locale\?: string;/);
  assert.match(hold, /toLocaleString\(locale, \{ maximumFractionDigits: 1 \}\)/);
  assert.match(hold, /const hint = holdHint \?\?/);
  assert.match(hold, /<span id=\{hintId\} className=\{styles\.srOnly\}>\{hint\}<\/span>/);
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  assert.match(monitor, /holdHint=\{t\("monitor\.holdRemoveHint", \{ seconds:/);
  assert.match(monitor, /locale=\{i18n\.language\}/);

  const tag = readFileSync(new URL("../src/components/arc/tag-input/tag-input.tsx", import.meta.url), "utf8");
  for (const prop of [
    "formatRemoveLabel",
    "formatSelectedHint",
    "formatDuplicateHint",
    "formatAddedHint",
    "formatRemovedHint",
  ]) {
    assert.ok(tag.includes(`${prop}?: (tag: string) => string;`), `TagInput missing ${prop} prop`);
  }
  assert.match(tag, /say\(selectedHint\(tag\)\)/);
  assert.match(tag, /say\(duplicateHint\(existing\)\)/);
  assert.match(tag, /say\(addedHint\(tag\)\)/);
  assert.match(tag, /say\(removedHint\(tag\)\)/);
  assert.match(tag, /aria-label=\{removeLabel\(tag\)\}/);
  const inline = readFileSync(new URL("../src/features/monitor/InlineTags.tsx", import.meta.url), "utf8");
  for (const key of [
    "monitor.tagRemove",
    "monitor.tagSelectedHint",
    "monitor.tagDuplicateHint",
    "monitor.tagAddedHint",
    "monitor.tagRemovedHint",
  ]) {
    assert.ok(inline.includes(`t("${key}"`), `InlineTags must pass ${key}`);
  }
});

test("remote images use platformImage routing and never fall back to original URLs", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  const preview = read("../src/components/ui/PlatformPreview.tsx");
  assert.match(preview, /usePlatformImage\(platform, url, kind\)/);
  assert.match(preview, /src=\{src\}/);
  assert.doesNotMatch(preview, /src=\{url\}/);
  assert.match(monitor, /url=\{room\.coverUrl\}/);
  assert.match(monitor, /if \(mode === "offline"\)[\s\S]*offline-thumb/);
  assert.match(monitor, /if \(mode !== "cover"\) return placeholder/);
  assert.doesNotMatch(monitor.slice(monitor.indexOf("function Thumb("), monitor.indexOf("function SortHead(")), /avatarUrl/);
  const follows = read("../src/features/monitor/ImportFollowsDialog.tsx");
  assert.match(follows, /<FollowAvatar platform=\{source\} user=\{user\} \/>/);
  for (const path of ["monitor/ImportFollowsDialog", "monitor/DouyinPoolDialog", "tasks/TaskPresentation", "media/RoomRecordingsPage", "watch/WatchPage"]) {
    const source = read("../src/features/" + path + ".tsx");
    assert.match(source, /<PlatformPreview[^>]*kind="avatar"/);
    assert.doesNotMatch(source, /src=\{[^}]*avatarUrl/);
  }
  assert.match(read("../src/features/media/RoomRecordingsPage.tsx"), /src=\{cover\}/);

  const canvas = read("../src/features/watch/DanmakuCanvas.tsx");
  assert.match(canvas, /platformImage\("bilibili", emote\.url\)/);
  assert.match(canvas, /platformImage\("bilibili", emoteUrl\)/);
  assert.doesNotMatch(canvas, /image\.src = emote\.url/);
  assert.doesNotMatch(canvas, /node\.src = segment\.emote\.url/);
  assert.match(canvas, /epoch !== proxyKeyRef\.current/);
  assert.match(canvas, /animatedPending\.get\(segment\) !== token/);
});

test("replay image decoder fails closed for remote sources and uses the resolver when present", async () => {
  const { createReplayImageDecoder } = await import("../src/features/watch/replayEmote.ts");
  const failClosed = createReplayImageDecoder();
  await assert.rejects(() => failClosed("https://i0.hdslb.com/emote.gif"));
  let resolvedUrl = "";
  const withResolver = createReplayImageDecoder(async (url) => {
    resolvedUrl = url;
    return "";
  });
  await assert.rejects(() => withResolver("//i0.hdslb.com/emote.gif"));
  assert.equal(resolvedUrl, "//i0.hdslb.com/emote.gif");
});

test("monitor and task center show frozen media duration, waiting countdown and stop", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  const liveStart = monitor.indexOf("function LiveDuration(");
  const liveEnd = monitor.indexOf("function RecordingUsageRows(", liveStart);
  assert.ok(liveStart >= 0 && liveEnd > liveStart);
  const live = monitor.slice(liveStart, liveEnd);
  assert.match(live, /\{[\s\S]*roomId,[\s\S]*sessionId,[\s\S]*mediaDurationMs,/);
  assert.match(live, /liveDurationHub\.subscribe\(roomId, sessionId, onRecordingProgress/);
  assert.match(live, /const sessionMs = Math\.max\(0, mediaDurationMs \?\? 0, liveMs\);/);
  assert.match(live, /clockMs\(taskDisplayDurationMs\(taskElapsedBaseMs, sessionMs\)\)/);
  assert.doesNotMatch(live, /Date\.now|performance\.now|setInterval|setTimeout|startedAt/);
  assert.doesNotMatch(monitor, /now \/ 1000 - startedAt/);
  const liveDurations = monitor.match(/<LiveDuration\b[^>]*\/>/g) ?? [];
  assert.equal(liveDurations.length, 2);
  for (const usage of liveDurations) {
    assert.match(usage, /roomId=\{room\.id\}/);
    assert.match(usage, /sessionId=\{/);
    assert.match(usage, /mediaDurationMs=\{/);
    assert.match(usage, /taskElapsedBaseMs=\{/);
    assert.match(usage, /key=\{/);
  }
  assert.match(monitor, /sessionId=\{view\.recording\.sessionId\} mediaDurationMs=\{view\.recording\.mediaDurationMs\}/);
  assert.match(monitor, /sessionId=\{recording\.sessionId\} mediaDurationMs=\{recording\.mediaDurationMs\}/);
  const sharedStatus = read("../src/features/recording/RecordingStatus.tsx");
  assert.match(monitor, /<WaitingRemaining /);
  assert.match(sharedStatus, /function WaitingRemaining\(/);
  assert.match(sharedStatus, /useSecondsLeft\(deadlineMs\)/);
  assert.match(sharedStatus, /monitor\.timeWaitRemaining/);
  assert.match(monitor, /recordingStatus\(t, view\)/);
  assert.match(read("../src/features/monitor/roomStatus.ts"), /recordingWaitKind\(recording\)/);
  assert.match(monitor, /toggleRecording\(view\)/);

  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  const taskList = read("../src/features/tasks/TaskList.tsx");
  const taskRows = read("../src/features/tasks/TaskListRows.tsx");
  const taskActions = read("../src/features/tasks/TaskActions.tsx");
  assert.match(tasksPage, /roomsList\(\)/);
  assert.match(taskRows, /useTaskDurationMs\(recording, run\.durationMs\)/);
  assert.match(taskList, /<ActiveRunRow/);
  assert.match(taskRows, /<WaitingRemaining /);
  assert.match(taskRows, /monitor\.timeRecorded/);
  assert.match(tasksPage, /await recordStop\(roomId, request\.recordingSessionId\)/);
  assert.match(tasksPage, /!expectedSessionId \|\|\s*!expectedSessionId\.trim\(\)/);
  assert.match(tasksPage, /recording\.sessionId !== expectedSessionId/);
  assert.doesNotMatch(tasksPage, /await recordStop\(roomId\)/);
  assert.match(taskRows, /tasks\.stopRecording/);
  assert.match(read("../src/features/tasks/taskListLogic.ts"), /tasks\.stopRecording/);
  assert.match(taskActions, /TaskActionConfirmDialog|taskActionCopy\(t, request\)/);
});

test("live duration events reuse one watcher and one frontend IPC listener per app", async () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const ipc = read("../src/lib/ipc.ts");
  assert.match(ipc, /export const EVENT_RECORDING_PROGRESS = "recording:\/\/progress";/);
  assert.match(ipc, /export type RecordingDurationUpdate = \{/);
  assert.match(ipc, /export function onRecordingProgress\(/);
  assert.match(ipc, /listen<RecordingDurationUpdate>\(EVENT_RECORDING_PROGRESS/);

  const recorder = read("../src-tauri/src/recorder.rs");
  const watcherStart = recorder.indexOf("fn spawn_watcher(");
  const watcherEnd = recorder.indexOf("fn stderr_tail(", watcherStart);
  assert.ok(watcherStart >= 0 && watcherEnd > watcherStart);
  const watcher = recorder.slice(watcherStart, watcherEnd);
  // Real watcher cadence stays ~1s; progress is emitted only when the recorded media advances.
  assert.match(watcher, /\.unwrap_or\(Duration::from_millis\(1000\)\)/);
  assert.match(watcher, /active\.recording\.session_id == current_session/);
  assert.match(watcher, /duration != last_media_duration_ms/);
  assert.match(watcher, /app\.emit\(\s*"recording:\/\/progress"/);
  assert.match(watcher, /"roomId": &room_id/);
  assert.match(watcher, /"sessionId": &current_session/);
  assert.match(watcher, /"mediaDurationMs": media_duration_ms/);
  assert.doesNotMatch(watcher, /broadcast_room\(|room_view\(|db\.get_room/);

  const { createLiveDurationHub } = await import("../src/features/monitor/liveDuration.ts");
  const hub = createLiveDurationHub();
  const callbacks = [];
  let listenCount = 0;
  let stopCount = 0;
  const listen = (handler) => {
    listenCount += 1;
    callbacks.push(handler);
    return Promise.resolve(() => {
      stopCount += 1;
    });
  };

  const oldA = [];
  const oldB = [];
  const unsubOldA = hub.subscribe("room-1", "session-old", listen, (ms) => oldA.push(ms));
  const unsubOldB = hub.subscribe("room-1", "session-old", listen, (ms) => oldB.push(ms));
  assert.equal(listenCount, 1, "list row and detail share a single IPC listener");
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(stopCount, 0);

  callbacks[0]({ roomId: "room-1", sessionId: "session-old", mediaDurationMs: 1000 });
  assert.deepEqual(oldA, [1000]);
  assert.deepEqual(oldB, [1000]);
  callbacks[0]({ roomId: "room-1", sessionId: "session-old", mediaDurationMs: 600 });
  // Repeated values, another room, and a new session in the same room do not disturb old components.
  callbacks[0]({ roomId: "room-1", sessionId: "session-old", mediaDurationMs: 1000 });
  callbacks[0]({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: 200 });
  callbacks[0]({ roomId: "room-2", sessionId: "session-old", mediaDurationMs: 9000 });
  assert.deepEqual(oldA, [1000]);
  assert.deepEqual(oldB, [1000]);
  // No event while disconnected/waiting: cached value stays frozen with no wall-clock synthesis.
  assert.equal(hub.current("room-1", "session-old"), 1000);
  assert.equal(hub.current("room-1", "session-new"), 200);

  const nextSession = [];
  const unsubNext = hub.subscribe("room-1", "session-new", listen, (ms) => nextSession.push(ms));
  assert.equal(listenCount, 1);
  assert.deepEqual(nextSession, [200], "new session starts from its own cached duration");
  callbacks[0]({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: 500 });
  assert.deepEqual(nextSession, [200, 500]);
  assert.deepEqual(oldA, [1000]);
  assert.deepEqual(oldB, [1000]);

  unsubOldA();
  unsubOldB();
  assert.equal(stopCount, 0, "remaining new-session subscriber keeps the shared listener");
  unsubNext();
  assert.equal(stopCount, 1);
  assert.equal(hub.current("room-1", "session-old"), undefined);

  // Unmounting before listen() resolves still cleans up the late listener.
  const delayedHub = createLiveDurationHub();
  let resolveListen;
  let lateStops = 0;
  const unsubEarly = delayedHub.subscribe(
    "room-3",
    "session-1",
    () =>
      new Promise((resolve) => {
        resolveListen = resolve;
      }),
    () => {},
  );
  unsubEarly();
  await new Promise((resolve) => setImmediate(resolve));
  resolveListen(() => {
    lateStops += 1;
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(lateStops, 1);
});

test("watch page shows inline proxy wait/repair and danmaku connection faults without extra toasts", () => {
  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  assert.match(watch, /invoke<string>\("danmaku_connection_status", \{ roomId \}\)/);
  assert.match(watch, /listen\("danmaku:\/\/connection"/);
  const hookStart = watch.indexOf("function useDanmakuConnection(");
  const hookEnd = watch.indexOf("export default function WatchPage", hookStart);
  const hook = watch.slice(hookStart, hookEnd);
  // 先注册失效监听，成功后再调用读取快照。
  const listenAt = hook.indexOf('listen("danmaku://connection"');
  assert.ok(listenAt >= 0);
  assert.ok(hook.indexOf("read();", listenAt) > listenAt);
  assert.match(watch, /useDanmakuConnection\(session\.roomId, danmaku\)/);
  assert.match(watch, /DANMAKU_FAULT_KEYS/);
  assert.match(watch, /proxy_config: "watch\.danmakuStatus\.proxyConfig"/);
  assert.match(watch, /proxy_unavailable: "watch\.danmakuStatus\.proxyUnavailable"/);
  assert.match(watch, /waitingReason === "proxy_repair"/);
  assert.match(watch, /t\("watch\.status\.waitingRepair"\)/);
  assert.match(watch, /t\("watch\.status\.waitingNetwork"\)/);
  assert.match(watch, /session\.errorCode\.startsWith\("proxy_"\)/);
  const guardCount = watch.match(/!isProxyError\(err\)/g)?.length ?? 0;
  assert.ok(guardCount >= 8, "proxy network errors must not trigger extra toasts");
});

test("recording quality IPC sends only the changed field and recording menu options carry recording=true", async () => {
  const invokeStub =
    "data:text/javascript;base64," +
    Buffer.from("export const invoke = (command, args) => globalThis.__monitorIpcStub.invoke(command, args);").toString("base64");
  const eventStub =
    "data:text/javascript;base64," +
    Buffer.from("export const listen = () => Promise.resolve(() => {});").toString("base64");
  const describeStub =
    "data:text/javascript;base64," +
    Buffer.from("export function describeError(error) { return String(error); }").toString("base64");
  const undoStub =
    "data:text/javascript;base64," +
    Buffer.from("export const normalizeSettingsUpdateResult = (value) => value;").toString("base64");
  const diffStub =
    "data:text/javascript;base64," +
    Buffer.from("export const settingsChanges = () => ({});").toString("base64");
  registerHooks({
    resolve(specifier, context, nextResolve) {
      if (context.parentURL?.includes("/src/lib/ipc.ts")) {
        if (specifier === "./invoke") return { url: invokeStub, shortCircuit: true };
        if (specifier === "@tauri-apps/api/event") return { url: eventStub, shortCircuit: true };
        if (specifier === "./describeError") return { url: describeStub, shortCircuit: true };
        if (specifier === "../features/settings/settingsUndo.ts") return { url: undoStub, shortCircuit: true };
        if (specifier === "../features/settings/settingsDiff") return { url: diffStub, shortCircuit: true };
      }
      return nextResolve(specifier, context);
    },
  });
  const calls = [];
  const previous = globalThis.__monitorIpcStub;
  globalThis.__monitorIpcStub = {
    invoke(command, args) {
      calls.push({ command, args });
      return Promise.resolve(undefined);
    },
  };
  try {
    const ipc = await import("../src/lib/ipc.ts?monitor-quality-ipc-test=1");
    await ipc.roomSetQuality("room-1", { recordQn: 10000 });
    await ipc.roomSetQuality("room-1", { viewQn: 250 });
    assert.deepEqual(calls[0], {
      command: "room_set_quality",
      args: { id: "room-1", recordQn: 10000 },
    });
    assert.equal("viewQn" in calls[0].args, false);
    assert.deepEqual(calls[1], {
      command: "room_set_quality",
      args: { id: "room-1", viewQn: 250 },
    });
    assert.equal("recordQn" in calls[1].args, false);

    // 录制跟随全局：qn 省略（null），并明确 recording=true。
    await ipc.roomStreamOptions("room-1", undefined, true);
    assert.deepEqual(calls[2], {
      command: "room_stream_options",
      args: { id: "room-1", qn: null, recording: true },
    });
    // 观看默认保持旧调用形状：不附带 recording，qn=0 仍是显式自动档，内部附带设备能力。
    const support = viewCodecSupport();
    await ipc.roomStreamOptions("room-1", 0);
    assert.deepEqual(calls[3], {
      command: "room_stream_options",
      args: { id: "room-1", qn: 0, support },
    });
    await ipc.roomStreamOptions("room-1", 250);
    assert.deepEqual(calls[4], {
      command: "room_stream_options",
      args: { id: "room-1", qn: 250, support },
    });
  } finally {
    if (previous === undefined) delete globalThis.__monitorIpcStub;
    else globalThis.__monitorIpcStub = previous;
  }
});

test("doc 286 title states map checking counts and keep normal waiting/skip states separate from errors", () => {
  for (const [raw, checked] of [["checking0", 0], ["checking1", 1], ["checking2", 2]]) {
    const state = parseRoomTitleState(raw);
    assert.equal(state.kind, "checking");
    assert.equal(state.checked, checked);
    assert.equal(state.shortKey, "monitor.titleState.checkingShort");
    assert.equal(state.detailKey, "monitor.titleState.checking");
    assert.equal(state.tone, "neutral");
  }
  for (const raw of ["waiting", "excluded", "notIncluded", "moving", "trashed"]) {
    const state = parseRoomTitleState(raw);
    assert.equal(state.kind, raw);
    assert.equal(state.checked, null);
    assert.equal(state.tone, "neutral");
  }
  const incomplete = parseRoomTitleState("incomplete");
  assert.equal(incomplete.kind, "incomplete");
  assert.equal(incomplete.tone, "warn");
  assert.equal(parseRoomTitleState("checking3"), null);
  assert.equal(parseRoomTitleState("unknown"), null);
  assert.equal(parseRoomTitleState(null), null);

  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  assert.equal(zh.monitor.titleMissing, "本场标题暂缺");
  assert.ok(en.monitor.titleMissing.length > 0);
  assert.match(zh.monitor.titleState.checking, /\{\{checked\}\}\/3 次/);
  assert.match(en.monitor.titleState.checking, /\{\{checked\}\}\/3/);
  for (const phrase of ["等待确认本场标题", "命中排除词", "未命中包含词", "废纸篓"]) {
    assert.ok(Object.values(zh.monitor.titleState).some((text) => text.includes(phrase)), `zh missing ${phrase}`);
  }
  assert.match(zh.monitor.titleExcludeOnlyWarning, /前 3 次有效监控/);
  assert.match(zh.monitor.titleExcludeOnlyWarning, /废纸篓/);
  assert.match(zh.monitor.titleExcludeOnlyWarning, /不限已录时长/);
  assert.match(en.monitor.titleExcludeOnlyWarning, /first 3 effective checks/i);
  assert.match(en.monitor.titleExcludeOnlyWarning, /Trash/);
  assert.match(zh.monitor.tip.titleInclude, /暂时没有标题就等监控确认/);
  assert.match(zh.monitor.tip.titleExclude, /只设排除词且始终查不到标题时会先录制/);
  assert.match(en.monitor.tip.titleInclude, /waits to confirm/i);
  assert.match(en.monitor.tip.titleExclude, /exclusions take priority/i);
});

test("doc 286 exclude-only title rules show the cleanup warning and title split hints", () => {
  assert.deepEqual(parseTitleKeywords(" LPL，决赛, lpl,  "), ["LPL", "决赛"]);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: "", titleExclude: "重播" }), true);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: " , ， ", titleExclude: "重播, replay" }), true);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: "决赛", titleExclude: "重播" }), false);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: "决赛", titleExclude: " , " }), false);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: " , ", titleExclude: " , " }), false);
  assert.equal(isExcludeOnlyTitleRules({ titleInclude: null, titleExclude: null }), false);

  const rules = readFileSync(new URL("../src/features/monitor/RoomRules.tsx", import.meta.url), "utf8");
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  assert.match(rules, /isExcludeOnlyTitleRules\(\{ titleInclude, titleExclude \}\)/);
  assert.match(rules, /\{excludeOnly \? \(/);
  assert.match(rules, /monitor\.titleExcludeOnlyWarning/);
  assert.match(rules, /monitor\.titleRulesHint/);
  assert.match(rules, /monitor\.splitTitleHint/);
  assert.match(rules, /monitor\.tip\.titleInclude/);
  assert.match(rules, /monitor\.tip\.titleExclude/);

  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  assert.match(zh.settings.splitOnTitleHint, /首次取得标题不分割/);
  assert.match(zh.monitor.splitTitleHint, /首次取得标题不分割/);
  assert.match(en.settings.splitOnTitleHint, /first title does not split/i);
  assert.match(en.monitor.titleRulesHint, /Manual recording is unaffected/i);
  assert.match(zh.monitor.titleRulesHint, /手动录制不受影响/);

  assert.match(monitor, /const titleStateText = \(value: string \| null \| undefined\)/);
  assert.equal((monitor.match(/titleStateText\(view\.titleState\)/g) ?? []).length, 2);
  assert.ok((monitor.match(/t\("monitor\.titleMissing"\)/g) ?? []).length >= 2);
  assert.match(monitor, /error=\{view\.error\}/);
  const status = readFileSync(new URL("../src/features/monitor/roomStatus.ts", import.meta.url), "utf8");
  assert.match(status, /t\("monitor\.statusRecording"\)/);
  assert.match(status, /t\("monitor\.statusIdle"\)/);
  assert.match(monitor, /title=\{titleState\.detail\}/);
  assert.match(monitor, /\{titleState\.detail\}/);
  assert.match(monitor, /titleState\.tone === "warn"/);
});

test("doc 286 roomViewPatch refreshes titleState/titleMissing incrementally and merges unchanged rows", () => {
  const base = {
    room: sampleRoomRecord({ id: "room-title", isLive: true, title: "昨日重播" }),
    recording: null,
    error: null,
    titleState: null,
    titleMissing: true,
  };
  const initial = [base];
  const waiting = { ...base, titleState: "waiting" };
  const patched = patchRoomView(initial, waiting);
  assert.ok(patched && patched !== initial);
  assert.equal(patched.length, 1);
  assert.equal(patched[0].titleState, "waiting");
  assert.equal(patched[0].titleMissing, true);
  assert.equal(patchRoomView(patched, { ...waiting }), patched);

  const confirmed = {
    ...waiting,
    titleState: "checking1",
    titleMissing: false,
    room: { ...waiting.room, title: "今晚决赛" },
  };
  const checked = patchRoomView(patched, confirmed);
  assert.ok(checked && checked !== patched);
  assert.equal(checked[0].titleState, "checking1");
  assert.equal(checked[0].titleMissing, false);
  assert.equal(checked[0].room.title, "今晚决赛");

  const failedCleanup = {
    ...confirmed,
    recording: { sessionId: "s-1", startedAt: 1, filePath: "/tmp/test.mp4" },
    titleState: "incomplete",
    error: "network failed",
  };
  const merged = mergeRoomViews(checked, [failedCleanup]);
  assert.notEqual(merged[0], checked[0]);
  assert.equal(merged[0].titleState, "incomplete");
  assert.equal(merged[0].error, "network failed");
  assert.ok(merged[0].recording);
  const stable = mergeRoomViews(merged, [{ ...failedCleanup, room: { ...failedCleanup.room } }]);
  assert.equal(stable, merged);
  assert.equal(stable[0], merged[0]);
});

test("docs 275 §8 monitor separates pending target from live actual and handles lines and paused monitoring", () => {
  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  const roomMediaSpec = readFileSync(
    new URL("../src/features/monitor/roomMediaSpec.ts", import.meta.url),
    "utf8",
  );
  const settings = readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");

  // 录制/观看能力清单分开缓存，避免切换菜单时用旧 qn/画质覆盖对方结果。
  assert.match(monitor, /const \[recordOptions, setRecordOptions\]/);
  assert.match(monitor, /const \[viewOptions, setViewOptions\]/);
  assert.match(monitor, /recordOptionsRequest/);
  assert.match(monitor, /viewOptionsRequest/);
  assert.match(monitor, /loadOptions\(room\.id, room\.recordQn, true, true\)/);
  assert.match(monitor, /loadOptions\(room\.id, room\.viewQn, false, true\)/);
  assert.match(monitor, /recording && qn === 0 \? undefined : qn/);

  // 只提交实际修改的画质字段；菜单文案不再回退到内部 qn 数字。
  assert.match(monitor, /roomSetQuality\(room\.id,\s*\{\s*recordQn: Number\(next\)\s*\}\)/);
  assert.match(monitor, /roomSetQuality\(room\.id,\s*\{\s*viewQn: Number\(next\)\s*\}\)/);
  assert.doesNotMatch(monitor, /roomSetQuality\(room\.id,\s*Number\(next\),/);
  assert.doesNotMatch(monitor, /roomSetQuality\(room\.id,\s*room\.recordQn,/);
  assert.doesNotMatch(monitor, /defaultValue: String\(room\.recordQn\)/);
  assert.match(monitor, /qualityLabelForQn/);
  assert.match(monitor, /qualityPendingText\(\)/);
  assert.match(monitor, /qualityCodecSupported\(quality, mode === "record"\)/);
  assert.doesNotMatch(monitor, /monitor\.customQuality/);

  // 线路使用平台标识保存；未知旧值/同名线路安全显示，不泄露原始 ID。
  assert.match(monitor, /lineId/);
  assert.match(monitor, /recordLine/);
  assert.match(monitor, /monitor\.lineSavedState/);
  assert.match(monitor, /formatLineOptionLabels\(/);
  assert.match(roomMediaSpec, /formatLineOptionLabels/);
  assert.match(roomMediaSpec, /monitor\.lineDuplicateLabel/);
  assert.match(roomMediaSpec, /watch\.playback\.lineNumber/);
  assert.match(monitor, /monitor\.lineQualityPending/);

  // 实时实际与待生效设置区分：pending 由 active targetQn/savedLine 与房间设置比较得出。
  assert.match(monitor, /qualityState/);
  assert.match(monitor, /monitor\.qualityState\.lower/);
  assert.match(monitor, /monitor\.qualityState\.higher/);
  assert.match(monitor, /monitor\.qualityState\.deferred/);
  assert.match(monitor, /monitor\.qualityState\.alternate/);
  assert.match(monitor, /pendingSummary/);
  assert.match(monitor, /savedNextReconnect/);
  assert.match(monitor, /effectiveRoomTargetQn/);
  assert.match(monitor, /room\.recordQn === 0 \? \(settings\?\.defaultRecordQn \?\? RECORD_FOLLOW_GLOBAL_QN\) : room\.recordQn/);
  for (const field of ["effectiveQn", "sceneKey", "codec", "sourceFormat"]) {
    assert.ok(monitor.includes(`latest.${field} !== key.${field}`));
  }
  assert.match(monitor, /recordSettings\.recordCodec !== recording\.savedCodec/);
  assert.match(monitor, /recordSettings\.recordSourceFormat !== recording\.savedSourceFormat/);
  assert.match(monitor, /settingsRequest\.current !== serial/);
  assert.doesNotMatch(monitor, /recording\.targetQn < 40000/);
  // 同档更名/标签更新不靠展示名差异告警，仅消费后端确认的 qualityState。
  assert.match(monitor, /qualityState === "lower"/);
  assert.doesNotMatch(monitor, /activeTargetQuality !== actualQuality/);

  // 暂停监控保留当前录像的说明和提示。
  assert.match(read("../src/features/monitor/roomStatus.ts"), /monitor\.pausedRecordingHint/);
  assert.match(monitor, /monitor\.monitorPausedRecording/);
  assert.match(monitor, /toggleMonitor\(view, !room\.monitorPaused\)/);

  // §8 说明文案与设置页可见说明。
  assert.match(monitor, /monitor\.qualityPolicy/);
  assert.match(monitor, /monitor\.linePolicy/);
  assert.match(settings, /settings\.recordQualityPolicy/);
  assert.match(read("../src/lib/appNoticeFormat.ts"), /quality_above/);
  assert.match(read("../src/lib/appNoticeFormat.ts"), /qualityAbove/);
});

test("docs 288 quality labels trust scoped room names, use neutral pending without a catalog, and keep highest semantics", () => {
  // Real case: Douyin qn=250 loaded menu says 蓝光 even though the generic qn copy is 超清.
  const loaded = resolveQualityLabel({
    roomId: "douyin-room-a",
    platform: "douyin",
    qn: 250,
    mode: "record",
    loaded: { roomId: "douyin-room-a", platform: "douyin", qn: 250, label: "蓝光" },
  });
  assert.deepEqual(loaded, { kind: "label", label: "蓝光", source: "loaded" });

  // The recording target is trusted only when it belongs to the same room and qn.
  const target = resolveQualityLabel({
    roomId: "douyin-room-a",
    platform: "douyin",
    qn: 250,
    mode: "record",
    target: { roomId: "douyin-room-a", platform: "douyin", qn: 250, label: "蓝光" },
  });
  assert.equal(target.kind, "label");
  assert.equal(target.label, "蓝光");
  assert.equal(target.source, "target");
  const wrongQnTarget = resolveQualityLabel({
    roomId: "douyin-room-a",
    platform: "douyin",
    qn: 150,
    mode: "record",
    target: { roomId: "douyin-room-a", platform: "douyin", qn: 250, label: "蓝光" },
  });
  assert.deepEqual(wrongQnTarget, { kind: "pending", source: "pending" });

  // Loaded catalogs from another room or platform must never leak across rooms.
  const otherRoom = resolveQualityLabel({
    roomId: "douyin-room-b",
    platform: "douyin",
    qn: 250,
    mode: "record",
    loaded: { roomId: "douyin-room-a", platform: "douyin", qn: 250, label: "蓝光" },
  });
  assert.deepEqual(otherRoom, { kind: "pending", source: "pending" });
  const otherPlatform = resolveQualityLabel({
    roomId: "douyin-room-b",
    platform: "douyin",
    qn: 250,
    mode: "record",
    loaded: { roomId: "douyin-room-b", platform: "bilibili", qn: 250, label: "蓝光" },
  });
  assert.deepEqual(otherPlatform, { kind: "pending", source: "pending" });

  // No catalog/trusted target: platform qn is never hardcoded to a tier name (including qn 25000/250/100000).
  for (const [platform, qn] of [
    ["bilibili", 25_000],
    ["douyin", 250],
    ["douyin", 80],
    ["douyin", 79],
    ["douyin", 400],
    ["bilibili", 80],
    ["douyu", 400],
    ["douyu", 401],
    ["huya", 104_000],
    ["huya", 100_000],
  ]) {
    assert.deepEqual(
      resolveQualityLabel({ roomId: "r", platform, qn, mode: "record" }),
      { kind: "pending", source: "pending" },
    );
  }
  assert.equal(
    resolveQualityLabel({
      roomId: "r",
      platform: "douyin",
      qn: 250,
      mode: "record",
      loaded: { roomId: "r", platform: "douyin", qn: 250, label: "画质 a-new-key" },
    }).kind,
    "pending",
  );

  // Highest-available and auto semantics stay intact even when a catalog has another label.
  const highest = resolveQualityLabel({
    roomId: "r",
    platform: "douyin",
    qn: 40000,
    mode: "record",
    loaded: { roomId: "r", platform: "douyin", qn: 40000, label: "蓝光" },
  });
  assert.deepEqual(highest, { kind: "highest", key: "monitor.qn.40000", source: "highest" });
  assert.deepEqual(
    resolveQualityLabel({ roomId: "r", platform: "douyin", qn: 0, mode: "view" }),
    { kind: "auto", key: "watch.qn.auto", source: "auto" },
  );
  // Backend placeholder targets such as "#250" are not trusted display names.
  const placeholder = resolveQualityLabel({
    roomId: "r",
    platform: "douyin",
    qn: 250,
    mode: "record",
    target: { roomId: "r", platform: "douyin", qn: 250, label: "#250" },
  });
  assert.deepEqual(placeholder, { kind: "pending", source: "pending" });
  const loadedBeatsTarget = resolveQualityLabel({
    roomId: "r",
    platform: "bilibili",
    qn: 25_000,
    mode: "record",
    loaded: { roomId: "r", platform: "bilibili", qn: 25_000, label: "2K 原画（高帧率）" },
    target: { roomId: "r", platform: "bilibili", qn: 25_000, label: "原画真彩" },
  });
  assert.deepEqual(loadedBeatsTarget, {
    kind: "label",
    label: "2K 原画（高帧率）",
    source: "loaded",
  });

  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  assert.equal(en.monitor.qn[250], en.watch.qn[250]);
  assert.equal(en.monitor.qn[250], "Ultra HD");
  assert.equal(en.monitor.qn[150], "HD");
  assert.equal(en.monitor.qn[80], "Smooth");
  assert.equal(en.monitor.qn[10000], "Original");
  assert.equal(zh.monitor.qn[79], "极速");
  assert.equal(en.monitor.qn[79], "Fastest");
  assert.equal(zh.watch.qn[79], "极速");
  assert.equal(en.watch.qn[79], "Fastest");
  assert.match(zh.settings.qnHighest, /最高可用/);
  assert.match(en.settings.qnHighest, /Highest available/);
  assert.match(readFileSync(new URL("../src/lib/platformText.ts", import.meta.url), "utf8"), /source: "极速", key: "watch\.qn\.79"/);

  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  assert.match(monitor, /resolveQualityLabel/);
  assert.match(monitor, /qualityLabelForQn\(\s*room\.platform,\s*room\.id,/);
  assert.match(monitor, /loaded: quality, target/);
  assert.match(monitor, /target:\s*\{ qn: recording\.targetQn, label: recording\.targetQuality \}/);
  assert.match(monitor, /recordControls\?\.qualities\.find\(\(quality\) => quality\.qn === room\.recordQn\)/);
  assert.match(monitor, /qualityCodecSupported\(quality, mode === "record"\)/);
  assert.doesNotMatch(monitor, /platformQualityName|PLATFORM_QUALITY_NAMES/);
});

test("docs 288 line labels distinguish unloaded, loading, failed, unconfirmed, and alternate states", () => {
  const lines = [
    { lineId: "cdn:A", name: "线路A" },
    { lineId: "cdn:B", name: "线路B" },
  ];
  assert.equal(lineChoiceValue(lines[0]), "cdn:A");
  assert.equal(resolveLineChoiceValue("线路A", lines), "cdn:A");
  assert.equal(resolveLineChoiceValue("cdn:A", null), "cdn:A");
  assert.equal(findLineChoice("cdn:B", lines)?.name, "线路B");

  // Saving a manual line clears the preview: that is unloaded, never "previous line unavailable".
  const unloaded = resolveLineState({ savedLine: "cdn:B", loadState: "idle", lines: null });
  assert.equal(unloaded.selection, "not-loaded");
  assert.equal(unloaded.kind, "not-loaded");
  assert.equal(lineStateKey(unloaded.selection), "monitor.lineStateNotLoaded");
  const loading = resolveLineState({ savedLine: "cdn:B", loadState: "loading", lines: null });
  assert.equal(loading.selection, "loading");
  assert.equal(lineStateKey(loading.selection), "monitor.lineStateLoading");
  const failed = resolveLineState({ savedLine: "cdn:B", loadState: "error", lines: null });
  assert.equal(failed.selection, "load-failed");
  assert.equal(lineStateKey(failed.selection), "monitor.lineStateLoadFailed");

  // Reloading succeeds and still shows the saved line: confirmed.
  const confirmed = resolveLineState({ savedLine: "cdn:B", loadState: "success", lines });
  assert.equal(confirmed.selection, "confirmed");
  assert.equal(confirmed.matched?.name, "线路B");
  assert.equal(lineStateKey(confirmed.selection), "monitor.lineStateConfirmed");
  // Success without the saved line in the list is a separate, non-misleading state.
  const unconfirmed = resolveLineState({ savedLine: "cdn:C", loadState: "success", lines });
  assert.equal(unconfirmed.selection, "unconfirmed");
  assert.equal(unconfirmed.matched, null);
  assert.equal(lineStateKey(unconfirmed.selection), "monitor.lineStateUnconfirmed");
  assert.equal(resolveLineState({ savedLine: null, loadState: "success", lines }).selection, "auto");
  assert.equal(
    resolveLineState({ savedLine: "cdn:B", loadState: "idle", lines: null, alternate: true }).kind,
    "alternate",
  );

  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  for (const key of [
    "lineStateNotLoaded",
    "lineStateLoading",
    "lineStateLoadFailed",
    "lineStateUnconfirmed",
    "lineStateAlternate",
    "lineStateConfirmed",
    "lineSavedState",
    "lineStatusNotLoaded",
    "lineStatusLoading",
    "lineStatusLoadFailed",
    "lineStatusUnconfirmed",
    "lineStatusAlternate",
    "lineAlternateActual",
  ]) {
    assert.equal(typeof zh.monitor[key], "string", `zh-CN missing monitor.${key}`);
    assert.equal(typeof en.monitor[key], "string", `en-US missing monitor.${key}`);
  }
  assert.match(zh.monitor.lineStatusNotLoaded, /未加载/);
  assert.match(zh.monitor.lineStatusLoading, /加载/);
  assert.match(zh.monitor.lineStatusLoadFailed, /失败/);
  assert.match(zh.monitor.lineStatusUnconfirmed, /未在列表中确认/);
  assert.match(zh.monitor.lineStatusAlternate, /替代线路/);
  assert.doesNotMatch(zh.monitor.lineStatusNotLoaded, /之前.*不可用/);
  assert.match(en.monitor.lineStatusNotLoaded, /not loaded/i);
  assert.match(en.monitor.lineStatusLoading, /Loading/i);
  assert.match(en.monitor.lineStatusLoadFailed, /Failed/i);
  assert.match(en.monitor.lineStatusUnconfirmed, /not confirmed/i);
  assert.match(en.monitor.lineStatusAlternate, /alternate line/i);
  assert.match(zh.monitor.qualityState.alternate, /替代线路/);
  assert.match(en.monitor.qualityState.alternate, /alternate line/i);
  assert.doesNotMatch(en.monitor.qualityState.alternate, /temporarily unavailable/i);

  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  assert.match(monitor, /resolveLineState/);
  assert.match(monitor, /recordOptionsLoad/);
  assert.match(monitor, /setRecordOptionsLoad\("loading"\)/);
  assert.match(monitor, /setRecordOptionsLoad\("error"\)/);
  assert.match(monitor, /setRecordOptionsLoad\("idle"\)/);
  assert.match(monitor, /lineSavedState/);
  assert.match(monitor, /lineStatusNotLoaded/);
  assert.match(monitor, /lineStatusLoading/);
  assert.match(monitor, /lineStatusLoadFailed/);
  assert.match(monitor, /lineStatusUnconfirmed/);
  assert.match(monitor, /lineStatusAlternate/);
  assert.match(monitor, /lineAlternateActual/);
  assert.match(monitor, /lineOptionsFor\(room\.recordLine, availableLines, recordLinesLoadState, autoHint\)/);
  assert.doesNotMatch(monitor, /opts\.push\(\{ value: savedLine, label: t\("monitor\.lineUnavailable"\) \}\)/);
});

test("SOOP access, storage and login notices distinguish blocked operations from login failures", async () => {
  for (const lang of ["zh-CN", "en-US"]) {
    const translation = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url)));
    const i18n = createInstance();
    await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
    const t = (key, params) => i18n.t(key, params);
    for (const [code, name] of [
      ["soop_login", "loginError"], ["soop_room_password", "roomError"],
      ["soop_room_password_invalid", "roomWrongPassword"],
      ["soop_record_denied", "recordDenied"], ["soop_watch_denied", "watchDenied"],
      ["soop_age", "age"], ["soop_region", "region"], ["soop_restricted", "restricted"],
      ["soop_service", "service"], ["soop_subscription", "subscription"],
    ]) {
      const notice = formatAppNotice({ kind: "soop_access", code, hostName: "channel" }, t);
      assert.equal(notice.body, translation.soop[name]);
      assert.equal(describeError({ code }, { t, lng: lang }), translation.soop[name]);
    }
    const refused = describeError({ code: "soop_follow_denied" }, { t, lng: lang });
    assert.equal(refused, translation.soop.followFailed);
    assert.doesNotMatch(refused, /登录|sign in|sign-in/i);
    const pending = formatAppNotice({ kind: "soop_storage_pending", hostName: "SOOP" }, t);
    assert.equal(pending.body, translation.soop.storagePending);
    for (const [code, name] of [
      ["soop_remember_failed", "keepBinding"], ["soop_storage_capacity", "storageCapacity"],
      ["soop_credentials", "invalidCredentials"], ["soop_challenge", "verificationRequired"],
      ["soop_identity_conflict", "identityConflict"],
      ["soop_unavailable", "unavailable"], ["soop_verification", "verifyError"],
    ]) {
      assert.equal(describeError({ code }, { t, lng: lang }), translation.soop[name]);
    }
    assert.equal(typeof translation.account.summaryAttention, "string");
    assert.equal(typeof translation.media.hotkeysHintNoChat, "string");
    assert.equal(typeof translation.media.deleteAllBodyNoChat, "string");
    assert.doesNotMatch(translation.media.hotkeysHintNoChat, /弹幕|danmaku/i);
    assert.doesNotMatch(translation.media.deleteAllBodyNoChat, /弹幕|字幕|烧录|chat|subtitle|burned/i);
  }
  const accountSection = readFileSync(
    new URL("../src/features/settings/AccountSection.tsx", import.meta.url),
    "utf8",
  );
  assert.match(accountSection, /strictlyExpired/);
  assert.match(accountSection, /account\.summaryAttention/);
  assert.match(accountSection, /stats\.checkable/);
  const roomRecordings = readFileSync(
    new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url),
    "utf8",
  );
  assert.match(roomRecordings, /media\.hotkeysHintNoChat/);
  assert.match(roomRecordings, /media\.deleteAllBodyNoChat/);
  assert.match(roomRecordings, /supportsChat \? "grid-cols-3" : "grid-cols-2"/);
});

test("监控页、录制文件与观看页边角胶囊统一复用共享样式常量，精简冗余角标且覆层复选框按需显示", () => {
  const mediaBadge = readFileSync(new URL("../src/components/ui/mediaBadge.ts", import.meta.url), "utf8");
  assert.match(mediaBadge, /MEDIA_CORNER_BADGE_SURFACE\s*=\s*"rounded-badge bg-black\/60 backdrop-blur-\[2px\]"/);
  assert.match(mediaBadge, /MEDIA_CORNER_BADGE\s*=\s*`\$\{MEDIA_CORNER_BADGE_SURFACE\} px-1\.5 py-\[3px\] leading-none`/);
  assert.match(mediaBadge, /MEDIA_CORNER_BADGE_BUTTON\s*=\s*`focus-ring pointer-events-auto \$\{MEDIA_CORNER_BADGE\} hover:bg-black\/80`/);

  const monitor = readFileSync(new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url), "utf8");
  const thumbStart = monitor.indexOf("function Thumb(");
  const thumbEnd = monitor.indexOf("/** 可排序表头", thumbStart);
  assert.ok(thumbStart > 0 && thumbEnd > thumbStart, "应能定位 MonitorPage.tsx 中的 Thumb 组件");
  const thumbBlock = monitor.slice(thumbStart, thumbEnd);

  assert.doesNotMatch(thumbBlock, /bg-gradient-to-[bt]|media-caption|lastAt|recent\(|compactNumber|"REC"|"LIVE"|MEDIA_CORNER_BADGE/);
  assert.equal((monitor.match(/<Thumb\b/g) ?? []).length, 2);
  assert.match(monitor, /<Thumb view=\{view\} cacheOnly=\{!!preview\} \/>/);
  assert.match(monitor, /<Avatar room=\{room\} size=\{26\} cacheOnly=\{!!preview\} \/>/);
  assert.match(monitor, /<Thumb view=\{view\} detail \/>/);
  const preview = readFileSync(new URL("../src/components/ui/PlatformPreview.tsx", import.meta.url), "utf8");
  assert.match(preview, /!props.cacheOnly && visible && props.url \? <VisiblePreview/);
  assert.match(monitor, /picked:\s*picked\.has\(room\.id\),\s*picking:\s*picked\.size > 0,/);
  assert.match(monitor, /monitor-row group\/row/);
  assert.match(
    monitor,
    /absolute -right-px -top-px transition-opacity duration-150[\s\S]{0,180}isPicked \|\| picked\.size > 0[\s\S]{0,180}group-hover\/row:opacity-100[\s\S]{0,400}tone="overlay"/,
  );

  const checkboxCss = readFileSync(new URL("../src/components/arc/checkbox/checkbox.module.css", import.meta.url), "utf8");
  assert.match(checkboxCss, /\.overlay \.visual \{[^}]*border-radius: var\(--radius-badge, 4px\)[^}]*background: rgba\(0, 0, 0, \.6\)[^}]*backdrop-filter: blur\(2px\)/);
  assert.match(checkboxCss, /\.overlay\[data-state="unchecked"\]:hover:not\(:disabled\) \.visual \{[^}]*background: rgba\(0, 0, 0, \.8\)/);

  const roomRecordings = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  const cardStart = roomRecordings.indexOf("missingState ? (");
  const cardEnd = roomRecordings.indexOf("<div className=\"flex min-h-0 flex-1 flex-col gap-1 px-3 py-2.5\">", cardStart);
  assert.ok(cardStart > 0 && cardEnd > cardStart, "应能定位 RoomRecordingsPage.tsx 卡片封面区块");
  const cardBlock = roomRecordings.slice(cardStart, cardEnd);

  assert.doesNotMatch(cardBlock, /bg-gradient-to-[bt]|media-caption|top-\[26px\]|top-\[46px\]|platformName\./);
  assert.match(cardBlock, /pointer-events-none absolute left-2 top-2 z-10 flex max-w-\[calc\(100%-1rem\)\] flex-col items-start gap-1/);
  assert.equal((cardBlock.match(/\bMEDIA_CORNER_BADGE\b/g) ?? []).length, 3);
  assert.equal((cardBlock.match(/\bMEDIA_CORNER_BADGE_BUTTON\b/g) ?? []).length, 3);
  assert.match(cardBlock, /pointer-events-none absolute inset-x-2 bottom-2 flex items-center justify-between gap-2/);
  assert.match(cardBlock, /formatDuration\(group\.durationMs\)/);
  assert.match(cardBlock, /media\.danmakuCount/);

  const noticeIdx = roomRecordings.indexOf("playing.skipNotice || playing.retainNotice || autoNextNoticeForPlaying");
  assert.ok(noticeIdx > 0, "应能定位回放影院左上角提示条");
  const noticeBlock = roomRecordings.slice(noticeIdx, noticeIdx + 360);
  assert.match(noticeBlock, /role="status"[\s\S]{0,60}data-theme="dark"/);

  const watch = readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  const faultIdx = watch.indexOf("{danmakuFaultKey && !chatNoticeVisible");
  assert.ok(faultIdx > 0, "应能定位 WatchPage.tsx 弹幕异常边角提示");
  const faultBlock = watch.slice(faultIdx, faultIdx + 500);
  assert.match(faultBlock, /MEDIA_CORNER_BADGE_SURFACE/);
  assert.match(faultBlock, /pointer-events-auto absolute bottom-2 left-2/);
  assert.match(faultBlock, /<span className="line-clamp-2 break-words wrap-anywhere">/);
  assert.doesNotMatch(faultBlock, /text-shadow|media-caption/);
});
