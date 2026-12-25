import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import {
  CANCELLATION_LOG_COMMANDS,
  RETRY_CANCEL_COMMANDS,
  isCancellationInfoLog,
  isRetryCancelCommand,
  isRetryCancellation,
  isRetryCommandCancellation,
} from "../src/lib/retryCancellation.ts";

const coreStub =
  "data:text/javascript;base64," +
  Buffer.from(
    "export const invoke = (command, args) => globalThis.__retryLogIpc.invoke(command, args);",
  ).toString("base64");

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./uiLog" && context.parentURL?.includes("/src/lib/invoke.ts")) {
      return { url: new URL("../src/lib/uiLog.ts", import.meta.url).href, shortCircuit: true };
    }
    if (
      specifier === "@tauri-apps/api/core" &&
      (context.parentURL?.includes("/src/lib/invoke.ts") ||
        context.parentURL?.includes("/src/lib/uiLog.ts"))
    ) {
      return { url: coreStub, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");

test("shared retry cancellation classifier has no business imports and gates retry commands", () => {
  assert.deepEqual([...RETRY_CANCEL_COMMANDS], [
    "post_retry",
    "session_burn_retry",
    "finalize_retry",
  ]);
  for (const command of RETRY_CANCEL_COMMANDS) {
    assert.equal(isRetryCancelCommand(command), true);
  }
  for (const command of ["task_center", "rooms_list", "session_remux", "view_retry", "ui_log"]) {
    assert.equal(isRetryCancelCommand(command), false, command);
  }

  const cancelledZh = { code: "user", message: "后处理已取消" };
  const cancelledEn = { code: "user", message: "Post-processing was cancelled." };
  for (const command of RETRY_CANCEL_COMMANDS) {
    assert.equal(isRetryCommandCancellation(command, cancelledZh), true, command);
    assert.equal(isRetryCommandCancellation(command, cancelledEn), true, command);
  }
  assert.equal(isRetryCommandCancellation("post_retry", { code: "cancelled" }), true);
  assert.equal(isRetryCommandCancellation("post_retry", "后处理已取消"), true);

  // 非重试命令即使文案完全相同也不能降级。
  assert.equal(isRetryCommandCancellation("task_center", cancelledZh), false);
  assert.equal(isRetryCommandCancellation("session_remux", cancelledEn), false);
  // 重试命令的真实失败与仅包含“已取消”字样的拒绝原因必须保持失败。
  assert.equal(
    isRetryCommandCancellation("post_retry", {
      code: "user",
      message: "只有失败或已取消的后处理才能重试",
    }),
    false,
  );
  assert.equal(
    isRetryCommandCancellation("session_burn_retry", {
      code: "ffmpeg_failed",
      message: "后处理已取消",
    }),
    false,
  );
  assert.equal(
    isRetryCommandCancellation("post_retry", { code: "user", message: "上次烧录已取消" }),
    false,
  );
  assert.equal(isRetryCancellation(new Error("ffmpeg failed")), false);
  assert.equal(isRetryCancellation(null), false);

  const sharedSource = read("../src/lib/retryCancellation.ts");
  assert.doesNotMatch(sharedSource, /^import\s/m, "shared cancellation module must stay dependency-free");
  assert.ok(CANCELLATION_LOG_COMMANDS.includes("sessions_merge"));
  assert.equal(isCancellationInfoLog("sessions_merge", cancelledZh), true);
  assert.equal(isCancellationInfoLog("sessions_merge", cancelledEn), true);
  assert.equal(
    isCancellationInfoLog("sessions_merge", { code: "ffmpeg_failed", message: "合并失败" }),
    false,
  );
  assert.equal(isCancellationInfoLog("task_center", cancelledZh), false);
  assert.equal(isRetryCommandCancellation("sessions_merge", cancelledZh), false);
  const invokeSource = read("../src/lib/invoke.ts");
  assert.match(invokeSource, /return await tauriInvoke<T>\(command, args\);/);
  assert.match(invokeSource, /import \{ isCancellationInfoLog \} from "\.\/retryCancellation\.ts";/);
  assert.doesNotMatch(invokeSource, /CANCEL_OUTCOME_MESSAGES/);
  assert.match(read("../src/features/tasks/taskActionFlow.ts"), /from "\.\.\/\.\.\/lib\/retryCancellation\.ts"/);
});

test("invoke logs only explicit retry cancellations at info and rethrows original errors", async (t) => {
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
  const previousIpc = globalThis.__retryLogIpc;
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { __TAURI_INTERNALS__: {} },
  });
  const state = { calls: [], error: undefined, uiLogError: undefined };
  globalThis.__retryLogIpc = {
    invoke(command, args) {
      state.calls.push({ command, args });
      if (command === "ui_log") {
        if (state.uiLogError !== undefined) return Promise.reject(state.uiLogError);
        return Promise.resolve();
      }
      if (state.error !== undefined) return Promise.reject(state.error);
      return Promise.resolve("ok");
    },
  };
  t.after(() => {
    if (previousWindow) Object.defineProperty(globalThis, "window", previousWindow);
    else delete globalThis.window;
    if (previousIpc === undefined) delete globalThis.__retryLogIpc;
    else globalThis.__retryLogIpc = previousIpc;
  });

  const ipc = await import("../src/lib/invoke.ts?retry-logging-test=1");
  const call = async (command, args, error) => {
    state.calls = [];
    state.error = error;
    state.uiLogError = undefined;
    let thrown;
    try {
      await ipc.invoke(command, args);
    } catch (caught) {
      thrown = caught;
    }
    return {
      thrown,
      target: state.calls.filter((entry) => entry.command !== "ui_log"),
      logs: state.calls.filter((entry) => entry.command === "ui_log").map((entry) => entry.args),
    };
  };

  const ok = await call("post_retry", { sessionId: "s-ok" }, undefined);
  assert.equal(ok.thrown, undefined);
  assert.deepEqual(ok.target, [{ command: "post_retry", args: { sessionId: "s-ok" } }]);
  assert.deepEqual(ok.logs, []);

  const cancelZh = { code: "user", message: "后处理已取消" };
  const postRetry = await call("post_retry", { sessionId: "s-1" }, cancelZh);
  assert.equal(postRetry.thrown, cancelZh, "original error object must be rethrown");
  assert.deepEqual(postRetry.target[0].args, { sessionId: "s-1" });
  assert.equal(postRetry.logs.length, 1);
  assert.equal(postRetry.logs[0].level, "info");
  assert.equal(postRetry.logs[0].context, "ipc:post_retry");
  assert.equal(postRetry.logs[0].message, "后处理已取消");

  const cancelEn = { code: "user", message: "Post-processing was cancelled." };
  const burnRetry = await call("session_burn_retry", { sessionId: "s-2" }, cancelEn);
  assert.equal(burnRetry.thrown, cancelEn);
  assert.equal(burnRetry.logs.length, 1);
  assert.equal(burnRetry.logs[0].level, "info");
  assert.equal(burnRetry.logs[0].context, "ipc:session_burn_retry");
  assert.equal(burnRetry.logs[0].message, "Post-processing was cancelled.");

  const cancelledStructured = { code: "cancelled", message: "cancel requested" };
  const finalizeRetry = await call("finalize_retry", { sessionId: "s-3" }, cancelledStructured);
  assert.equal(finalizeRetry.thrown, cancelledStructured);
  assert.equal(finalizeRetry.logs.length, 1);
  assert.equal(finalizeRetry.logs[0].level, "info");
  assert.equal(finalizeRetry.logs[0].context, "ipc:finalize_retry");

  const realFailure = { code: "user", message: "只有失败或已取消的后处理才能重试" };
  const failedRetry = await call("post_retry", { sessionId: "s-4" }, realFailure);
  assert.equal(failedRetry.thrown, realFailure);
  assert.equal(failedRetry.logs.length, 1);
  assert.equal(failedRetry.logs[0].level, "error");
  assert.equal(failedRetry.logs[0].context, "ipc:post_retry");

  const ffmpegFailure = { code: "ffmpeg_failed", message: "ffmpeg failed: exit 1" };
  const failedFfmpeg = await call("post_retry", { sessionId: "s-5" }, ffmpegFailure);
  assert.equal(failedFfmpeg.thrown, ffmpegFailure);
  assert.equal(failedFfmpeg.logs.length, 1);
  assert.equal(failedFfmpeg.logs[0].level, "error");
  assert.equal(failedFfmpeg.logs[0].message, "ffmpeg failed: exit 1");

  // 其他命令即使返回同样文案也不降级。
  const otherCommand = await call("task_center", { history: 100 }, cancelZh);
  assert.equal(otherCommand.thrown, cancelZh);
  assert.equal(otherCommand.logs.length, 1);
  assert.equal(otherCommand.logs[0].level, "error");
  assert.equal(otherCommand.logs[0].context, "ipc:task_center");

  // 合并明确取消只记 info；真实合并失败保持 error。
  const mergeCancel = await call("sessions_merge", { sessionIds: ["s1", "s2"] }, cancelZh);
  assert.equal(mergeCancel.thrown, cancelZh);
  assert.equal(mergeCancel.logs.length, 1);
  assert.equal(mergeCancel.logs[0].level, "info");
  assert.equal(mergeCancel.logs[0].context, "ipc:sessions_merge");
  const mergeFailed = await call("sessions_merge", { sessionIds: ["s1", "s2"] }, {
    code: "ffmpeg_failed",
    message: "合并失败",
  });
  assert.equal(mergeFailed.logs.length, 1);
  assert.equal(mergeFailed.logs[0].level, "error");
  assert.equal(mergeFailed.logs[0].context, "ipc:sessions_merge");

  // ui_log 自身失败不得递归再记录 ui_log。
  const uiLogFailure = new Error("ui log unavailable");
  state.calls = [];
  state.error = undefined;
  state.uiLogError = uiLogFailure;
  await assert.rejects(ipc.invoke("ui_log", { level: "error", message: "x" }), (error) => error === uiLogFailure);
  assert.equal(state.calls.length, 1);
  assert.equal(state.calls[0].command, "ui_log");
});
