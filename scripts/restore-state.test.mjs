import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  RESTORE_MAX_ATTEMPTS,
  RESTORE_REASONS,
  RESTORE_STAGES,
  formatRestore,
  parseRestoreInfo,
  restoreView,
} from "../src/features/monitor/restoreState.ts";
import {
  createLiveDurationHub,
  recordingTaskId,
  taskDisplayDurationMs,
} from "../src/features/monitor/liveDuration.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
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

test("295 restore fields exist in the shared IPC contract and generated binding", () => {
  const rust = read("../src-tauri/ipc-types/src/lib.rs");
  const binding = read("../src/lib/bindings/RecordingInfo.ts");
  for (const field of [
    "restore_stage",
    "restore_reason",
    "restore_attempts",
    "task_elapsed_base_ms",
    "task_id",
  ]) {
    assert.match(rust, new RegExp(`pub ${field}:`), `missing Rust field ${field}`);
  }
  assert.match(rust, /#\[serde\(default\)\]\s+pub restore_stage:/);
  assert.match(rust, /#\[serde\(default\)\]\s+pub restore_reason:/);
  assert.match(rust, /#\[serde\(default\)\]\s+pub restore_attempts:/);
  assert.match(rust, /#\[serde\(default\)\]\s+(?:#\[[^\]]+\]\s*)*pub task_elapsed_base_ms:/);
  assert.match(rust, /#\[serde\(default\)\]\s+pub task_id:/);
  for (const field of [
    "restoreStage: string | null",
    "restoreReason: string | null",
    "restoreAttempts: number",
    "taskElapsedBaseMs: number",
    "taskId: string | null",
  ]) {
    assert.ok(binding.includes(field), `missing binding field ${field}`);
  }
});

test("restore status parsing ignores old/unknown fields and sanitizes attempt counts", () => {
  assert.equal(parseRestoreInfo(null), null);
  assert.equal(parseRestoreInfo({}), null);
  assert.equal(parseRestoreInfo({ restoreStage: "" }), null);
  assert.equal(parseRestoreInfo({ restoreStage: "unknown" }), null);
  assert.deepEqual(parseRestoreInfo({ restoreStage: "checking" }), {
    stage: "checking",
    reason: null,
    attempts: 0,
  });
  assert.deepEqual(
    parseRestoreInfo({
      restoreStage: "paused",
      restoreReason: "unstable",
      restoreAttempts: 99,
    }),
    { stage: "paused", reason: "unstable", attempts: RESTORE_MAX_ATTEMPTS },
  );
  assert.deepEqual(
    parseRestoreInfo({
      restoreStage: "retrying",
      restoreReason: "not-a-reason",
      restoreAttempts: -2,
    }),
    { stage: "retrying", reason: null, attempts: 0 },
  );
  assert.equal(
    parseRestoreInfo({ restoreStage: "retrying", restoreAttempts: Number.NaN }).attempts,
    0,
  );
  assert.equal(
    parseRestoreInfo({ restoreStage: "retrying", restoreAttempts: 1.9 }).attempts,
    1,
  );
  for (const stage of RESTORE_STAGES) {
    assert.equal(parseRestoreInfo({ restoreStage: stage })?.stage, stage);
  }
  for (const reason of RESTORE_REASONS) {
    assert.equal(parseRestoreInfo({ restoreStage: "paused", restoreReason: reason })?.reason, reason);
  }
});

test("each restore stage and reason maps to structured copy without parsing messages", () => {
  const view = (stage, reason = null, attempts = 0) =>
    restoreView(parseRestoreInfo({ restoreStage: stage, restoreReason: reason, restoreAttempts: attempts }));
  assert.equal(view("checking").detailKey, "monitor.restoreState.detailChecking");
  assert.equal(view("checking").tone, "info");
  assert.equal(view("restored").detailKey, "monitor.restoreState.detailRestored");
  assert.equal(view("restored").tone, "success");
  assert.equal(view("restored").showNextCheck, false);

  const temp = view("retrying", "temporary", 1);
  assert.equal(temp.detailKey, "monitor.restoreState.detailTemporary");
  assert.equal(temp.showAttempts, true);
  assert.equal(temp.showNextCheck, true);
  assert.equal(view("deferred", "lag", 0).detailKey, "monitor.restoreState.detailLag");
  assert.equal(view("deferred", "lag", 0).showAttempts, false);
  assert.equal(view("deferred", "lag", 0).showNextCheck, true);
  assert.equal(view("deferred", null).detailKey, "monitor.restoreState.detailDeferred");
  assert.equal(view("retrying", "temporary", 3).detailKey, "monitor.restoreState.detailLimit");
  assert.equal(view("retrying", "temporary", 3).showNextCheck, false);
  assert.equal(view("retrying", "unsafe", 1).detailKey, "monitor.restoreState.detailUnsafe");
  assert.ok(RESTORE_REASONS.includes("quick_fallback"));
  assert.equal(view("paused", "limit", 3).detailKey, "monitor.restoreState.detailLimit");
  assert.equal(view("paused", "unstable", 0).detailKey, "monitor.restoreState.detailUnstable");
  assert.equal(view("paused", "quick_fallback", 0).detailKey, "monitor.restoreState.detailQuickFallback");
  assert.equal(view("paused", "quick_fallback", 0).tone, "warn");
  assert.equal(view("paused", "quick_fallback", 0).showAttempts, false);
  assert.equal(view("paused", "quick_fallback", 0).showNextCheck, false);
  assert.notEqual(
    view("paused", "quick_fallback", 0).detailKey,
    view("paused", "unstable", 0).detailKey,
  );
  assert.equal(view("retrying", "quick_fallback", 0).detailKey, "monitor.restoreState.detailQuickFallback");
  assert.equal(view("deferred", "quick_fallback", 0).detailKey, "monitor.restoreState.detailQuickFallback");
  assert.equal(view("checked_once", "quick_fallback", 0).detailKey, "monitor.restoreState.detailQuickFallback");
  assert.equal(view("paused", "credential", 0).detailKey, "monitor.restoreState.detailCredential");
  assert.equal(view("paused", null).detailKey, "monitor.restoreState.detailPaused");
  assert.equal(view("retrying", "unstable", 0).detailKey, "monitor.restoreState.detailUnstable");
  assert.equal(view("deferred", "unsafe", 0).detailKey, "monitor.restoreState.detailUnsafe");

  const checked = view("checked_once", "temporary", 2);
  assert.equal(checked.detailKey, "monitor.restoreState.detailCheckedOnce");
  assert.equal(checked.showAttempts, false);
  assert.equal(checked.showNextCheck, false);
  assert.equal(view("checked_once", "credential", 1).detailKey, "monitor.restoreState.detailCheckedOnceCredential");
  assert.equal(view("checked_once", "unsafe", 1).detailKey, "monitor.restoreState.detailCheckedOnceUnsafe");
});

test("restore copy matches the zh-CN / en-US product wording with meta only when eligible", () => {
  const names = { target: "原画", actual: "高清", line: "线路 B" };
  const enNames = { target: "Original", actual: "HD", line: "Line B" };
  const render = (stage, reason, attempts, lang = "zh") => {
    const info = parseRestoreInfo({
      restoreStage: stage,
      restoreReason: reason,
      restoreAttempts: attempts,
    });
    return formatRestore(info, lang === "zh" ? names : enNames, lang === "zh" ? tZh : tEn);
  };

  const checking = render("checking", null, 0);
  assert.match(checking.detail, /正在确认原画，高清继续录制/);
  assert.deepEqual(checking.meta, []);
  assert.match(render("restored", null, 0).detail, /已恢复原画 · 线路 B。上一段录像正在保存/);
  assert.match(render("restored", null, 0, "en").detail, /Restored Original · Line B/);

  const retry = render("retrying", "temporary", 1);
  assert.match(retry.detail, /原画暂时没录通，高清继续录制/);
  assert.deepEqual(retry.meta, ["已试 1 次，共可试 3 次", "约 10～15 分钟后再查"]);
  assert.match(retry.short, /原画待重试/);
  const retryEn = render("retrying", "temporary", 1, "en");
  assert.match(retryEn.detail, /Original did not connect for now/);
  assert.match(retryEn.meta.join(" "), /Attempt 1 of 3/);
  assert.doesNotMatch(retryEn.detail + retryEn.meta.join(" "), CJK);

  const unavailable = render("retrying", "unavailable", 0);
  assert.match(unavailable.detail, /暂未获得可用的原画，高清继续录制/);
  assert.deepEqual(unavailable.meta, ["约 10～15 分钟后再查"]);
  assert.match(render("retrying", "unavailable", 1, "en").detail, /No usable Original stream yet/);
  const lag = render("deferred", "lag", 0);
  assert.match(lag.detail, /原画进度还没赶上高清，本次未切换/);
  assert.deepEqual(lag.meta, ["约 10～15 分钟后再查"]);

  const limit = render("paused", "limit", 3);
  assert.match(limit.detail, /原画已试 3 次，暂未录通/);
  assert.deepEqual(limit.meta, []);
  assert.match(render("retrying", "temporary", 3).detail, /原画已试 3 次，暂未录通/);
  assert.match(render("paused", "unstable", 0).detail, /两次升到原画后都很快中断/);
  const quickFallback = render("paused", "quick_fallback", 0);
  assert.equal(
    quickFallback.detail,
    "原画两次恢复后很快断开，已继续录制高清。本场暂停主动升档，断流重连时仍会尝试原画。",
  );
  assert.notEqual(quickFallback.detail, render("paused", "unstable", 0).detail);
  assert.deepEqual(quickFallback.meta, []);
  const quickFallbackEn = render("paused", "quick_fallback", 0, "en");
  assert.match(quickFallbackEn.detail, /restored twice/);
  assert.match(quickFallbackEn.detail, /paused/i);
  assert.match(quickFallbackEn.detail, /reconnect/i);
  assert.doesNotMatch(quickFallbackEn.detail + quickFallbackEn.meta.join(" "), CJK);
  assert.match(render("paused", "unsafe", 0).detail, /无法确认画面能接上/);
  assert.match(render("paused", "credential", 0).detail, /原画需要登录或会员权限/);
  assert.match(render("paused", null, 0).detail, /主动检查已暂停/);

  const checked = render("checked_once", "temporary", 2);
  assert.match(checked.detail, /登录后已检查画质，原画暂时没能接上，继续录高清/);
  assert.deepEqual(checked.meta, []);
  assert.doesNotMatch(checked.detail, /10～15|共可试|已试/);
  const checkedEn = render("checked_once", "credential", 2, "en");
  assert.doesNotMatch(checkedEn.detail + checkedEn.meta.join(" "), CJK);
  assert.match(checkedEn.detail, /requires sign-in or membership/);
  assert.match(render("checked_once", "unsafe", 1, "en").detail, /no automatic retries/);

  // 所有阶段/原因组合都能在中英文文案里找到，英文不泄露中文。
  for (const stage of RESTORE_STAGES) {
    for (const reason of [null, ...RESTORE_REASONS]) {
      for (const attempts of [0, 1, 3]) {
        const info = parseRestoreInfo({
          restoreStage: stage,
          restoreReason: reason,
          restoreAttempts: attempts,
        });
        const zhCopy = formatRestore(info, names, tZh);
        const enCopy = formatRestore(info, enNames, tEn);
        assert.ok(zhCopy.detail.length > 0 && zhCopy.short.length > 0);
        assert.ok(enCopy.detail.length > 0 && enCopy.short.length > 0);
        assert.doesNotMatch(
          [enCopy.short, enCopy.detail, ...enCopy.meta].join(" "),
          CJK,
          `English restore copy leaks CJK: ${stage}/${reason}/${attempts}`,
        );
      }
    }
  }
});

test("task display duration uses max(0, base + session) and keeps task identity stable", () => {
  assert.equal(taskDisplayDurationMs(0, 42_000), 42_000);
  assert.equal(taskDisplayDurationMs(2_516_000, 6_000), 2_522_000);
  assert.equal(taskDisplayDurationMs(2_520_000, 2_000), 2_522_000);
  assert.equal(taskDisplayDurationMs(-5_000, 1_000), 0);
  assert.equal(taskDisplayDurationMs(Number.NaN, 1_000), 1_000);
  assert.equal(taskDisplayDurationMs(1_000, -500), 1_000);
  assert.equal(taskDisplayDurationMs(undefined, Number.NaN), 0);
  assert.equal(taskDisplayDurationMs(100, Number.POSITIVE_INFINITY), 100);

  assert.equal(recordingTaskId({ taskId: "first-session", sessionId: "second-session" }), "first-session");
  assert.equal(recordingTaskId({ taskId: "  ", sessionId: "second-session" }), "second-session");
  assert.equal(recordingTaskId({ taskId: null, sessionId: null }), "");
  assert.equal(recordingTaskId(null), "");
});

test("live duration hub keeps old snapshots/sessions isolated and ignores stale or invalid events", () => {
  const hub = createLiveDurationHub();
  const callbacks = [];
  const listen = (handler) => {
    callbacks.push(handler);
    return Promise.resolve(() => undefined);
  };
  const values = {};
  const unsub = hub.subscribe("room-1", "session-new", listen, (ms) => {
    values.last = ms;
  });
  callbacks[0]?.({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: 6_000 });
  assert.equal(values.last, 6_000);
  callbacks[0]({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: 5_000 });
  callbacks[0]({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: Number.NaN });
  callbacks[0]({ roomId: "room-1", sessionId: "session-new", mediaDurationMs: -100 });
  assert.equal(values.last, 6_000);
  assert.equal(hub.current("room-1", "session-new"), 6_000);
  assert.equal(hub.current("room-1", "session-old"), undefined);
  unsub();
});

test("monitor, task center, and recordings reuse structured restore/overlap status without text parsing", () => {
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  assert.match(monitor, /parseRestoreInfo\(view\.recording\)/);
  assert.match(monitor, /formatRestore\(/);
  assert.match(monitor, /parseRestoreInfo\(recording\)/);
  assert.match(monitor, /rowRestore/);
  assert.match(monitor, /restoreNotice/);
  assert.match(monitor, /taskDisplayDurationMs\(taskElapsedBaseMs, sessionMs\)/);
  assert.match(monitor, /taskElapsedBaseMs=\{view\.recording\.taskElapsedBaseMs\}/);
  assert.match(monitor, /taskElapsedBaseMs=\{recording\.taskElapsedBaseMs\}/);
  assert.match(monitor, /taskId \?\? view\.recording\.sessionId/);
  assert.match(monitor, /taskId \?\? recording\.sessionId/);
  // 保留旧画质状态与等待逻辑，恢复状态作为独立结构化提示补充。
  assert.match(monitor, /monitor\.qualityState\.lower/);
  assert.match(monitor, /recordingStatus\(t, view\)/);
  assert.match(read("../src/features/monitor/roomStatus.ts"), /recordingWaitKind\(recording\)/);

  const tasks = read("../src/features/tasks/TasksPage.tsx");
  const taskList = read("../src/features/tasks/TaskList.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const presentation = read("../src/features/tasks/TaskPresentation.tsx");
  assert.match(rows, /useTaskDurationMs\(recording, run\.durationMs\)/);
  assert.match(rows, /taskRestoreCopy\(t, recording\)/);
  assert.match(presentation, /parseRestoreInfo\(recording\)/);
  assert.match(presentation, /formatRestore\(/);
  assert.match(rows, /restore\.detail/);
  assert.match(rows, /recordingTaskId\(recording\)/);
  assert.match(rows, /data-task-id=/);
  // 历史表格仍使用已保存的 run.durationMs，不用进行中的任务基数改写文件时长。
  assert.match(rows, /formatDuration\(run\.durationMs\)/);
  assert.doesNotMatch([tasks, taskList, rows, presentation].join("\n"), /recording\.mediaDurationMs != null \? recording\.mediaDurationMs/);

  const recordings = read("../src/features/media/RoomRecordingsPage.tsx");
  assert.match(recordings, /resolveRetainNotice/);
  assert.match(recordings, /mediaChatProtected/);
  assert.match(recordings, /media\.overlapProtected/);
  assert.match(recordings, /media\.overlapUnsafe/);
  assert.doesNotMatch(recordings, /overlapNotSkipped/);
  assert.match(recordings, /resolveSafeOverlapMs\(candidate, watched, item\.durationMs\)/);
  assert.match(recordings, /mergeNotice\(base, result(?:, outputSpec)?\)/);

  for (const lang of [zh, en]) {
    assert.match(lang.media.overlapProtected, /独有弹幕|unique chat/i);
    assert.match(lang.media.overlapProtected, /完整保留|kept in full/i);
    assert.match(lang.media.overlapUnsafe, /花屏|corruption/i);
    assert.match(lang.media.mergeRetained, /花屏|corruption/i);
    assert.doesNotMatch(lang.media.overlapProtected, /\d+\s*秒/);
    assert.doesNotMatch(lang.media.overlapUnsafe, /\d+\s*秒|\{\{seconds\}\}/);
  }
});
