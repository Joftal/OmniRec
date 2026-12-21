// 298 §6 前端待确认转码/未执行自动合并专项：
// IPC 契约、任务中心待办展示、重新预览后明确确认、忽略与后台刷新合并。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import {
  autoMergeArchiveText,
  autoMergeSpaceText,
  createAutoMergeRefresh,
  estimateAutoMergeTranscodeBytes,
  formatAutoMergeDuration,
  formatAutoMergeSeconds,
  formatAutoMergeSize,
} from "../src/features/tasks/autoMergePlan.ts";

const invokeStub =
  "data:text/javascript;base64," +
  Buffer.from("export const invoke = (command, args) => globalThis.__autoMergeIpcStub.invoke(command, args);").toString("base64");
const eventStub =
  "data:text/javascript;base64," +
  Buffer.from(
    "export const listen = (name, handler) => globalThis.__autoMergeIpcStub.listen(name, handler);",
  ).toString("base64");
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

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const tasksSource = read("../src/features/tasks/TasksPage.tsx");
const todoSource = read("../src/features/tasks/AutoMergeTodos.tsx");
const planSource = read("../src/features/tasks/autoMergePlan.ts");
const ipcSource = read("../src/lib/ipc.ts");

const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

function lookup(dict, key) {
  return key.split(".").reduce((value, part) => value?.[part], dict);
}

function translator(dict) {
  return (key, params = {}) => {
    const template = lookup(dict, key);
    assert.equal(typeof template, "string", `missing translation key ${key}`);
    return template.replace(/\{\{(\w+)\}\}/g, (_, name) => {
      assert.ok(name in params, `missing interpolation parameter ${name} for ${key}`);
      return String(params[name]);
    });
  };
}

const tZh = translator(zh);
const tEn = translator(en);

function fakeTimers() {
  let next = 0;
  const pending = new Map();
  return {
    timers: {
      setTimeout(handler, delayMs) {
        const id = ++next;
        pending.set(id, { handler, delayMs });
        return id;
      },
      clearTimeout(id) {
        pending.delete(id);
      },
    },
    get size() {
      return pending.size;
    },
    delays() {
      return [...pending.values()].map((item) => item.delayMs);
    },
    flush() {
      const items = [...pending.values()];
      pending.clear();
      for (const item of items) item.handler();
    },
  };
}

test("298 auto-merge IPC matches the backend contract and listens for changed events", async () => {
  const calls = [];
  let listenName = null;
  let listener = null;
  const previous = globalThis.__autoMergeIpcStub;
  globalThis.__autoMergeIpcStub = {
    invoke(command, args) {
      calls.push({ command, args });
      if (command === "auto_merge_items") return Promise.resolve([]);
      return Promise.resolve(undefined);
    },
    listen(name, handler) {
      listenName = name;
      listener = handler;
      return Promise.resolve(() => { listener = null; });
    },
  };
  try {
    const ipc = await import("../src/lib/ipc.ts?auto-merge-ipc-test=1");
    assert.equal(ipc.EVENT_AUTO_MERGE_CHANGED, "auto-merge://changed");
    await ipc.autoMergeItems();
    await ipc.autoMergeDismiss("group-1");
    assert.deepEqual(calls, [
      { command: "auto_merge_items", args: undefined },
      { command: "auto_merge_dismiss", args: { groupId: "group-1" } },
    ]);
    let changed = 0;
    await ipc.onAutoMergeChanged(() => { changed += 1; });
    assert.equal(listenName, "auto-merge://changed");
    assert.equal(typeof listener, "function");
    listener({ payload: null });
    assert.equal(changed, 1);
  } finally {
    if (previous === undefined) delete globalThis.__autoMergeIpcStub;
    else globalThis.__autoMergeIpcStub = previous;
  }
});

test("298 auto-merge plan mirrors the recording page spec formatting in both locales", () => {
  assert.equal(formatAutoMergeSize(0), "—");
  assert.equal(formatAutoMergeSize(1024), "1.0 KB");
  assert.equal(formatAutoMergeSize(6 * 1024 ** 3), "6.0 GB");
  assert.equal(formatAutoMergeDuration(65_430), "1:05.43");
  assert.equal(formatAutoMergeDuration(3_600_000), "1:00:00.00");
  assert.equal(formatAutoMergeSeconds(4000), "4");
  assert.equal(formatAutoMergeSeconds(1234), "1.23");
  // 与录像页相同：1920×1080 60 秒 H.264/AAC 的粗略估算。
  assert.equal(estimateAutoMergeTranscodeBytes(1920, 1080, 60_000), 38_764_800);
  assert.equal(estimateAutoMergeTranscodeBytes(0, 1080, 60_000), 0);

  const preview = {
    transcode: true,
    width: 1920,
    height: 1080,
    removedMs: 4500,
    retained: 1,
    durationMs: 60_000,
    inputBytes: 6 * 1024 ** 3,
    archiveBytes: 2 * 1024 ** 2,
    legacyClips: 1,
  };
  for (const [lang, t] of [["zh-CN", tZh], ["en-US", tEn]]) {
    const space = autoMergeSpaceText(preview, t);
    assert.match(space, /6\.0 GB/, lang);
    assert.match(space, /MP4|Originals|原片/);
    assert.doesNotMatch(space, /\{\{/, lang);
    assert.equal(
      autoMergeArchiveText(preview, t),
      lang === "zh-CN"
        ? "成片将独立保存一份原始弹幕，另占约 2.0 MB（原片与成片各占一份）；删除原片后仍可导出。"
        : "The output keeps an independent raw danmaku copy, using about 2.0 MB extra (originals and output each keep one); it stays exportable after the originals are deleted.",
    );
    assert.equal(
      autoMergeArchiveText({ ...preview, archiveBytes: 0, legacyClips: 1 }, t),
      lang === "zh-CN"
        ? "只有旧版回放弹幕，不另存原始记录。"
        : "Only legacy replay messages exist; no raw record will be copied.",
    );
    assert.equal(
      autoMergeArchiveText({ ...preview, archiveBytes: 0, legacyClips: 0 }, t),
      lang === "zh-CN"
        ? "没有可另存的原始弹幕。"
        : "There is no raw danmaku record to copy.",
    );
    assert.equal(
      autoMergeSpaceText({ ...preview, width: 0 }, t),
      lang === "zh-CN"
        ? "原片合计 6.0 GB；转码期间另需临时空间。"
        : "Originals total 6.0 GB; transcoding also needs temporary working space.",
    );
  }
});

test("298 changed events coalesce in foreground and never accumulate refreshes in background", () => {
  const clock = fakeTimers();
  let background = false;
  let refreshes = 0;
  const controller = createAutoMergeRefresh(() => { refreshes += 1; }, {
    delayMs: 250,
    isBackground: () => background,
    timers: clock.timers,
  });

  controller.trigger();
  controller.trigger();
  controller.trigger();
  assert.equal(clock.size, 1);
  assert.deepEqual(clock.delays(), [250]);
  clock.flush();
  assert.equal(refreshes, 1);

  // 后台事件不排队，也不触发刷新。
  background = true;
  controller.trigger();
  assert.equal(clock.size, 0);
  clock.flush();
  assert.equal(refreshes, 1);

  // 已排入的前台刷新在转入后台后取消，回到前台不追补。
  background = false;
  controller.trigger();
  assert.equal(clock.size, 1);
  controller.setBackground(true);
  assert.equal(clock.size, 0);
  clock.flush();
  controller.setBackground(false);
  clock.flush();
  assert.equal(refreshes, 1);

  // 用户主动操作立即刷新，并取消同一拍排队的事件刷新。
  controller.trigger();
  assert.equal(clock.size, 1);
  controller.triggerNow();
  assert.equal(refreshes, 2);
  assert.equal(clock.size, 0);
  clock.flush();
  assert.equal(refreshes, 2);

  controller.trigger();
  controller.dispose();
  assert.equal(clock.size, 0);
  controller.trigger();
  controller.triggerNow();
  assert.equal(clock.size, 0);
  assert.equal(refreshes, 2);
});

test("298 task page shows pending auto-merge todos only when present and isolates failures from recording", () => {
  const keys = [
    "autoMergeTitle",
    "autoMergeHint",
    "autoMergeConfirmState",
    "autoMergeFailedState",
    "autoMergeConfirmHint",
    "autoMergeFailedHint",
    "autoMergeUntitled",
    "autoMergeViewPlan",
    "autoMergeChecking",
    "autoMergeDismiss",
    "autoMergeDismissing",
    "autoMergeDismissed",
    "autoMergeLoadingPlan",
    "autoMergePreviewFailed",
    "autoMergeLosslessTitle",
    "autoMergeLosslessChanged",
    "autoMergeConfirmLossless",
    "incidentMergeFailed",
  ];
  for (const key of keys) {
    assert.equal(typeof zh.tasks[key], "string", `zh missing tasks.${key}`);
    assert.equal(typeof en.tasks[key], "string", `en missing tasks.${key}`);
    assert.ok(zh.tasks[key].length > 0, key);
    assert.ok(en.tasks[key].length > 0, key);
    assert.doesNotMatch(en.tasks[key], CJK, `English copy leaks Chinese: ${key}`);
  }
  // 录制已保存与合并失败必须明确区分，且不能把失败写成录制失败。
  assert.match(zh.tasks.autoMergeFailedState, /合并失败/);
  assert.match(en.tasks.autoMergeFailedState, /Merge failed/);
  assert.match(zh.tasks.autoMergeFailedHint, /录像已保存/);
  assert.match(en.tasks.autoMergeFailedHint, /Recording saved/);
  assert.doesNotMatch(zh.tasks.autoMergeFailedHint, /录制失败|录像失败/);
  assert.doesNotMatch(en.tasks.autoMergeFailedHint, /recording failed/i);
  assert.match(zh.tasks.autoMergeConfirmHint, /确认/);
  assert.match(en.tasks.autoMergeConfirmHint, /confirm/i);
  // 录像页已有合并预览/成功/弹幕文案复用，不重复造 UI 文案。
  for (const key of [
    "mergeTranscodeTitle",
    "mergeTranscodeDesc",
    "mergeSpecOutput",
    "mergeSpecResolution",
    "mergeSpecFps",
    "mergeSpecDuration",
    "mergeSpecRemoved",
    "mergeSpecSpace",
    "mergeSpecArchive",
    "mergeLegacyClips",
    "mergeSpecNote",
    "mergeRetained",
    "mergeKeepOriginals",
    "mergeBackground",
    "mergeRetry",
    "mergeUnchanged",
    "mergeTranscodeConfirm",
    "mergeDone",
    "mergeDoneShort",
    "mergeChatWarning",
    "merging",
    "mergeFailed",
    "cancel",
  ]) {
    assert.equal(typeof zh.media[key], "string", `zh missing media.${key}`);
    assert.equal(typeof en.media[key], "string", `en missing media.${key}`);
  }

  assert.match(tasksSource, /autoMergeItems\(\)\.catch\(\(\) => null\)/);
  assert.match(tasksSource, /onAutoMergeChanged\(/);
  assert.match(tasksSource, /createAutoMergeRefresh\(/);
  assert.match(tasksSource, /document\.hidden \|\| !windowVisibleRef\.current/);
  assert.match(tasksSource, /showAutoMerge && autoMergeTodos\.length > 0 \? \(\s*<AutoMergeTodos/);
  assert.match(tasksSource, /items=\{autoMergeTodos\} onRefresh=\{refreshAutoMerge\}/);
  assert.match(tasksSource, /center\.incidents\.length === 0 &&\s*autoMergeTodos\.length === 0/);
  assert.match(tasksSource, /incident\.code === "task_failed" && task\?\.kind === "merge"/);
  assert.match(tasksSource, /t\("tasks\.incidentMergeFailed"\)/);

  assert.match(ipcSource, /invoke<AutoMergeItem\[\]>\("auto_merge_items"\)/);
  assert.match(ipcSource, /invoke<void>\("auto_merge_dismiss", \{ groupId \}\)/);
  assert.match(ipcSource, /EVENT_AUTO_MERGE_CHANGED = "auto-merge:\/\/changed"/);
  assert.match(ipcSource, /listen\(EVENT_AUTO_MERGE_CHANGED, \(\) => handler\(\)\)/);
});

test("298 plan dialog refreshes preview on demand and only merges after explicit confirmation", () => {
  assert.match(todoSource, /const preview = await mergePreview\(sessionIds\);/);
  assert.match(todoSource, /const result = await sessionsMerge\(sessionIds, token\);/);
  assert.match(todoSource, /await autoMergeDismiss\(item\.groupId\)/);
  assert.equal(todoSource.match(/sessionsMerge\(/g)?.length, 1, "merge must only happen in explicit confirm handler");
  assert.equal(todoSource.match(/mergePreview\(/g)?.length, 1, "preview must only be refreshed on demand");
  assert.equal(todoSource.match(/autoMergeDismiss\(/g)?.length, 1);
  assert.match(todoSource, /const token = current\.preview\.token;/);
  assert.match(todoSource, /seq !== previewSeqRef\.current/);
  assert.match(todoSource, /if \(!acquireAction\(item\.groupId, "dismiss"\)\) return;/);
  assert.match(todoSource, /if \(!acquireAction\(current\.groupId, "merge"\)\) return;/);
  assert.match(todoSource, /if \(!acquireAction\(item\.groupId, "preview"\)\) return;/);
  assert.match(todoSource, /releaseAction\(current\.groupId, "preview"\)/);
  assert.match(todoSource, /phase: "merge-error"/);
  assert.match(todoSource, /mergeNotice\(base, result, outputSpec\)/);
  assert.match(todoSource, /media\.mergeDoneShort/);
  assert.match(todoSource, /media\.mergeDone/);
  assert.match(todoSource, /media\.mergeChatWarning/);
  assert.match(todoSource, /media\.mergeFailed/);
  assert.match(todoSource, /media\.mergeUnchanged/);
  assert.match(todoSource, /media\.mergeSpecOutput/);
  assert.match(todoSource, /media\.mergeSpecResolution/);
  assert.match(todoSource, /media\.mergeSpecFps/);
  assert.match(todoSource, /media\.mergeSpecDuration/);
  assert.match(todoSource, /media\.mergeSpecRemoved/);
  assert.match(todoSource, /media\.mergeSpecSpace/);
  assert.match(todoSource, /media\.mergeSpecArchive/);
  assert.match(todoSource, /media\.mergeLegacyClips/);
  assert.match(todoSource, /media\.mergeSpecNote/);
  assert.match(todoSource, /media\.mergeRetained/);
  assert.match(todoSource, /media\.mergeKeepOriginals/);
  assert.match(todoSource, /media\.mergeBackground/);
  assert.match(todoSource, /tasks\.autoMergeConfirmState/);
  assert.match(todoSource, /tasks\.autoMergeFailedState/);
  assert.match(todoSource, /tasks\.autoMergeViewPlan/);
  assert.match(todoSource, /tasks\.autoMergeDismiss/);
  assert.match(todoSource, /tasks\.autoMergeLosslessChanged/);
  assert.match(todoSource, /tasks\.autoMergeLosslessOutput/);
  assert.match(todoSource, /tasks\.autoMergeConfirmLossless/);
  assert.match(todoSource, /mediaSpecLabel\(mergeOutputSpecInput\(item\)\)/);
  assert.match(todoSource, /mediaSpecLabel\(mergeOutputSpecInput\(preview\)\)/);
  assert.match(todoSource, /useRecordingReports\(/);
  assert.match(todoSource, /<RecordingReportNotice/);
  assert.match(todoSource, /mergePreviewEntries\(preview, translate\)/);
  assert.match(todoSource, /role="status"/);
  assert.doesNotMatch(todoSource, /preview\.width \+ " × " \+ preview\.height/);
  assert.equal(typeof zh.tasks.autoMergeLosslessOutput, "string");
  assert.equal(typeof en.tasks.autoMergeLosslessOutput, "string");
  assert.doesNotMatch(en.tasks.autoMergeLosslessOutput, CJK);
  assert.match(planSource, /media\.mergeSpecSpaceValue/);
  assert.match(planSource, /media\.mergeSpecArchiveValue/);

  // 组件唯一 effect 只负责卸载清理，不自动预检、不自动转码/合并。
  assert.equal(todoSource.match(/useEffect\(/g)?.length, 1);
  const mountEffect = todoSource.match(/useEffect\(\(\) => \{[\s\S]*?\}, \[\]\);/)?.[0];
  assert.ok(mountEffect, "mount cleanup effect must stay explicit");
  for (const call of ["mergePreview(", "sessionsMerge(", "autoMergeDismiss(", "fetchPreview("]) {
    assert.ok(!mountEffect.includes(call), `mount effect must not call ${call}`);
  }
});
