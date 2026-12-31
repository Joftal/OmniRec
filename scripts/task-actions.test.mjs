import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  acquireSessionRetry,
  activeRetryBusyKeys,
  cancelFeedbackKey,
  hasSessionRetry,
  isRetryCancellation,
  isTaskCancelBusy,
  isTaskRetryBusy,
  releaseSessionRetry,
  retryDoneNoticeKey,
  retryRevealDecision,
  retryStartedNoticeKey,
  runDetailBusy,
  startRetryAction,
  subscribeRetryGuards,
} from "../src/features/tasks/taskActionFlow.ts";
import { autoMergeDialogPresentation } from "../src/features/tasks/autoMergePlan.ts";
import {
  retryConfirmTarget,
  taskActionCopy,
} from "../src/features/tasks/taskListLogic.ts";
import {
  createTaskLoadScheduler,
  historyLimitAfterLoadFailure,
} from "../src/features/tasks/taskLoadScheduler.ts";
import { latestTimelineScrollTop } from "../src/features/tasks/taskDetail.ts";
import {
  appendTimelineEvents,
  appendTimelineWindow,
  emptyTimelineWindow,
  initialDetailFetchDecision,
  initialTimelineWindow,
  prependTimelineEvents,
  prependTimelineWindow,
  shouldPollTimelineWindow,
  TIMELINE_CATCHUP_PAGE_LIMIT,
  TIMELINE_MAX_EVENTS,
} from "../src/features/tasks/taskTimeline.ts";
import {
  recallTasksView,
  rememberTasksView,
  rememberTasksViewIfActive,
} from "../src/features/tasks/tasksViewMemory.ts";
import { isOriginRequestCurrent } from "../src/lib/requestSequence.ts";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function fakeTimeoutTimers() {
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

async function settle() {
  await Promise.resolve();
  await Promise.resolve();
}

test("retry actions notify immediately, reveal promptly, and notify terminal state exactly once", async () => {
  const timers = fakeTimeoutTimers();
  const calls = [];
  const pending = deferred();
  const keys = [];
  const releases = [];
  let mounted = true;
  startRetryAction({
    kind: "post",
    run: () => pending.promise,
    notifyStarted: (kind) => keys.push(["started", kind]),
    notifySucceeded: (kind) => keys.push(["succeeded", kind]),
    notifyFailed: (kind, error) => keys.push(["failed", kind, error]),
    reveal: () => calls.push("reveal"),
    refresh: () => calls.push("refresh"),
    release: () => releases.push("release"),
    isMounted: () => mounted,
    timers: timers.timers,
  });
  assert.deepEqual(keys, [["started", "post"]]);
  assert.deepEqual(timers.delays(), [250]);
  assert.deepEqual(calls, []);

  timers.flush();
  assert.deepEqual(calls, ["reveal"]);

  pending.resolve({ path: "/tmp/out.mp4" });
  await settle();
  assert.deepEqual(keys, [
    ["started", "post"],
    ["succeeded", "post"],
  ]);
  assert.deepEqual(calls, ["reveal", "refresh"], "completion must not navigate again");
  assert.deepEqual(releases, ["release"]);
  timers.flush();
  assert.deepEqual(calls, ["reveal", "refresh"]);
});

test("retry completion before reveal cancels the delayed navigation; failure is reported once", async () => {
  const timers = fakeTimeoutTimers();
  const pending = deferred();
  const events = [];
  let releases = 0;
  startRetryAction({
    kind: "finalize",
    run: () => pending.promise,
    notifyStarted: (kind) => events.push(["started", kind]),
    notifySucceeded: (kind) => events.push(["succeeded", kind]),
    notifyFailed: (kind, error) => events.push(["failed", kind, error.message]),
    reveal: () => events.push(["reveal"]),
    refresh: () => events.push(["refresh"]),
    release: () => {
      releases += 1;
    },
    isMounted: () => true,
    timers: timers.timers,
  });
  const error = new Error("ffmpeg failed");
  pending.reject(error);
  await settle();
  timers.flush();
  assert.deepEqual(events, [
    ["started", "finalize"],
    ["failed", "finalize", "ffmpeg failed"],
    ["refresh"],
  ]);
  assert.equal(releases, 1);

  const second = fakeTimeoutTimers();
  const secondPending = deferred();
  const secondEvents = [];
  let secondReleases = 0;
  startRetryAction({
    kind: "burn",
    run: () => secondPending.promise,
    notifyStarted: (kind) => secondEvents.push(["started", kind]),
    notifySucceeded: (kind) => secondEvents.push(["succeeded", kind]),
    notifyFailed: (kind) => secondEvents.push(["failed", kind]),
    reveal: () => secondEvents.push(["reveal"]),
    refresh: () => secondEvents.push(["refresh"]),
    release: () => {
      secondReleases += 1;
    },
    isMounted: () => true,
    timers: second.timers,
  });
  secondPending.resolve({});
  await settle();
  second.flush();
  assert.deepEqual(secondEvents, [
    ["started", "burn"],
    ["succeeded", "burn"],
    ["refresh"],
  ]);
  assert.equal(secondReleases, 1);
});

test("retry terminal notifications survive unmount while local reveal and refresh are skipped", async () => {
  const timers = fakeTimeoutTimers();
  const pending = deferred();
  const events = [];
  let releases = 0;
  startRetryAction({
    kind: "post",
    run: () => pending.promise,
    notifyStarted: (kind) => events.push(["started", kind]),
    notifySucceeded: (kind) => events.push(["succeeded", kind]),
    notifyFailed: (kind) => events.push(["failed", kind]),
    reveal: () => events.push(["reveal"]),
    refresh: () => events.push(["refresh"]),
    release: () => {
      releases += 1;
    },
    isMounted: () => false,
    timers: timers.timers,
  });
  timers.flush();
  assert.deepEqual(events, [["started", "post"]]);
  pending.reject(new Error("cancelled"));
  await settle();
  timers.flush();
  assert.deepEqual(events, [
    ["started", "post"],
    ["failed", "post"],
  ]);
  assert.equal(releases, 1);
});

test("retry cancellation is distinguished from real failure using structured state or exact messages", async () => {
  assert.equal(isRetryCancellation({ code: "user", message: "后处理已取消" }), true);
  assert.equal(isRetryCancellation({ code: "user", message: "Post-processing was cancelled." }), true);
  assert.equal(isRetryCancellation("后处理已取消"), true);
  assert.equal(isRetryCancellation({ code: "cancelled", message: "anything" }), true);
  assert.equal(isRetryCancellation({ code: "canceled" }), true);
  assert.equal(isRetryCancellation({ state: "cancelled" }), true);
  assert.equal(isRetryCancellation({ cancelled: true }), true);
  assert.equal(isRetryCancellation({ code: "ffmpeg_failed", message: "后处理已取消" }), false);
  assert.equal(
    isRetryCancellation({ code: "user", message: "只有失败或已取消的后处理才能重试" }),
    false,
  );
  assert.equal(isRetryCancellation({ code: "user", message: "上次烧录已取消" }), false);
  assert.equal(isRetryCancellation({ code: "user", message: "后处理已取消，但残留输出" }), false);
  assert.equal(isRetryCancellation(new Error("ffmpeg failed")), false);
  assert.equal(isRetryCancellation(null), false);

  for (const [kind, error] of [
    ["post", { code: "user", message: "后处理已取消" }],
    ["burn", { code: "user", message: "Post-processing was cancelled." }],
  ]) {
    const timers = fakeTimeoutTimers();
    const pending = deferred();
    const calls = [];
    let releases = 0;
    startRetryAction({
      kind,
      run: () => pending.promise,
      notifyStarted: (value) => calls.push(["started", value]),
      notifySucceeded: (value) => calls.push(["succeeded", value]),
      notifyFailed: (value) => calls.push(["failed", value]),
      notifyCancelled: (value) => calls.push(["cancelled", value]),
      reveal: () => calls.push(["reveal"]),
      refresh: () => calls.push(["refresh"]),
      release: () => {
        releases += 1;
      },
      isMounted: () => true,
      timers: timers.timers,
    });
    timers.flush();
    pending.reject(error);
    await settle();
    assert.deepEqual(calls, [
      ["started", kind],
      ["reveal"],
      ["cancelled", kind],
      ["refresh"],
    ]);
    assert.equal(releases, 1);
  }
});

test("same-session retry guard blocks duplicate entry across page leave and return", () => {
  const taskId = "guard-task-1";
  const sessionId = "guard-session-1";
  let changes = 0;
  const off = subscribeRetryGuards(() => {
    changes += 1;
  });
  assert.equal(hasSessionRetry(taskId, sessionId), false);
  assert.equal(acquireSessionRetry(taskId, sessionId), true);
  assert.equal(hasSessionRetry(taskId, sessionId), true);
  assert.equal(hasSessionRetry("other-task", sessionId), true);
  assert.equal(hasSessionRetry(taskId, "other-session"), true);
  assert.deepEqual([...activeRetryBusyKeys()], [
    `retry:${taskId}`,
    `retry-session:${sessionId}`,
  ]);
  assert.equal(acquireSessionRetry(taskId, sessionId), false);
  assert.equal(acquireSessionRetry(taskId, "other-session"), false);
  assert.equal(acquireSessionRetry("other-task", sessionId), false);

  releaseSessionRetry(taskId, "other-session");
  assert.equal(hasSessionRetry(taskId, sessionId), true);
  releaseSessionRetry(taskId, sessionId);
  assert.equal(hasSessionRetry(taskId, sessionId), false);
  assert.deepEqual([...activeRetryBusyKeys()], []);
  assert.equal(acquireSessionRetry(taskId, sessionId), true);
  releaseSessionRetry(taskId, sessionId);
  off();
  assert.equal(changes, 4);
});

test("delayed retry reveal is skipped after navigating to another page or task", async () => {
  const timers = fakeTimeoutTimers();
  const pending = deferred();
  const events = [];
  let navigation = 3;
  startRetryAction({
    kind: "post",
    run: () => pending.promise,
    notifyStarted: (kind) => events.push(["started", kind]),
    notifySucceeded: (kind) => events.push(["succeeded", kind]),
    notifyFailed: (kind) => events.push(["failed", kind]),
    reveal: () => events.push(["reveal"]),
    refresh: () => events.push(["refresh"]),
    release: () => events.push(["release"]),
    isMounted: () => true,
    navigationToken: () => navigation,
    timers: timers.timers,
  });
  navigation += 1; // 用户打开其它任务或切去其它页面
  timers.flush();
  assert.deepEqual(events, [["started", "post"]]);
  pending.resolve({});
  await settle();
  timers.flush();
  assert.deepEqual(events, [
    ["started", "post"],
    ["succeeded", "post"],
    ["refresh"],
    ["release"],
  ]);
});

test("delayed retry reveal still runs when the user stayed on the same task", async () => {
  const timers = fakeTimeoutTimers();
  const pending = deferred();
  const events = [];
  let navigation = 7;
  startRetryAction({
    kind: "finalize",
    run: () => pending.promise,
    notifyStarted: (kind) => events.push(["started", kind]),
    notifySucceeded: (kind) => events.push(["succeeded", kind]),
    notifyFailed: (kind) => events.push(["failed", kind]),
    reveal: () => events.push(["reveal"]),
    refresh: () => events.push(["refresh"]),
    release: () => events.push(["release"]),
    isMounted: () => true,
    navigationToken: () => navigation,
    timers: timers.timers,
  });
  timers.flush();
  assert.deepEqual(events, [
    ["started", "finalize"],
    ["reveal"],
  ]);
  pending.resolve({});
  await settle();
  assert.deepEqual(events, [
    ["started", "finalize"],
    ["reveal"],
    ["succeeded", "finalize"],
    ["refresh"],
    ["release"],
  ]);
});

test("retry notice keys, cancel zero-hit feedback and per-run detail busy keys stay scoped", () => {
  assert.equal(retryStartedNoticeKey("finalize"), "tasks.retryFinalizeRequested");
  assert.equal(retryStartedNoticeKey("post"), "tasks.retryRequested");
  assert.equal(retryStartedNoticeKey("burn"), "tasks.retryRequested");
  assert.equal(retryDoneNoticeKey("post"), "tasks.retryDone");
  assert.equal(retryDoneNoticeKey("burn"), "tasks.retryBurnDone");
  assert.equal(retryDoneNoticeKey("finalize"), "tasks.retryFinalizeDone");
  assert.notEqual(retryStartedNoticeKey("post"), retryDoneNoticeKey("post"));
  assert.notEqual(retryStartedNoticeKey("finalize"), retryDoneNoticeKey("finalize"));
  assert.notEqual(retryStartedNoticeKey("burn"), retryDoneNoticeKey("burn"));
  assert.equal(cancelFeedbackKey(0), "tasks.cancelNothing");
  assert.equal(cancelFeedbackKey(1), "tasks.cancelRequested");
  assert.equal(cancelFeedbackKey(3), "tasks.cancelRequested");

  const runningPost = {
    id: "task-a1",
    state: "running",
    kind: "post",
    sessionId: "sess-1",
  };
  const failedPost = {
    id: "task-a2",
    state: "failed",
    kind: "post",
    sessionId: "sess-1",
  };
  const runA = { id: "run-a", tasks: [failedPost, runningPost] };
  const failedOnlyRun = { id: "run-failed", tasks: [failedPost] };
  const runB = {
    id: "run-b",
    tasks: [{ id: "task-b1", state: "running", kind: "post", sessionId: "sess-2" }],
  };
  assert.equal(runDetailBusy(runA, new Set(["stop:run-b"]), false), false);
  assert.equal(runDetailBusy(runA, new Set(["retry:task-b1"]), false), false);
  assert.equal(runDetailBusy(runA, new Set(["stop:run-a"]), false), true);
  // 重试进行中旧失败任务可能还在 run.tasks 且带着 retry 锁，不能因此挡住当前新任务的取消。
  assert.equal(runDetailBusy(runA, new Set(["retry:task-a2"]), false), false);
  assert.equal(runDetailBusy(runA, new Set(["cancel:task-a1"]), false), true);
  assert.equal(runDetailBusy(failedOnlyRun, new Set(["retry:task-a2"]), false), true);
  assert.equal(runDetailBusy(runB, new Set(["retry:task-a2"]), false), false);
  assert.equal(runDetailBusy(runA, new Set(), true), true, "stale snapshot still blocks all actions");
  assert.equal(runDetailBusy(null, new Set(["stop:run-a"]), false), false);
});

test("timeline merges stay bounded, keep order, and support loading earlier history", () => {
  const makeEvent = (id) => ({ id, at: id * 10 });
  assert.equal(TIMELINE_CATCHUP_PAGE_LIMIT, 5);
  assert.equal(TIMELINE_MAX_EVENTS, 2000);

  let events = [];
  let dropped = false;
  for (let start = 1; start <= 2500; start += 200) {
    const page = [];
    for (let id = start; id < start + 200 && id <= 2500; id += 1) page.push(makeEvent(id));
    const merged = appendTimelineEvents(events, page, TIMELINE_MAX_EVENTS);
    events = merged.events;
    dropped = dropped || merged.droppedOlder;
  }
  assert.equal(events.length, TIMELINE_MAX_EVENTS);
  assert.equal(events[0].id, 501);
  assert.equal(events.at(-1).id, 2500);
  assert.equal(dropped, true);
  assert.deepEqual(
    events.map((event) => event.id),
    events.map((event) => event.id).slice().sort((a, b) => a - b),
  );

  // 重复事件按 id 去重，后传入覆盖旧状态。
  const deduped = appendTimelineEvents(
    [{ id: 2, at: 20, message: "old" }, { id: 1, at: 10 }],
    [{ id: 2, at: 20, message: "new" }, { id: 3, at: 30 }],
    10,
  );
  assert.deepEqual(deduped.events.map((event) => event.id), [1, 2, 3]);
  assert.equal(deduped.events[1].message, "new");
  assert.equal(deduped.droppedOlder, false);

  // 继续查看更早历史：保留最旧窗口，丢弃最新一侧，游标之外不产生重复。
  const earlier = prependTimelineEvents(
    [makeEvent(4), makeEvent(5), makeEvent(6)],
    [makeEvent(1), makeEvent(2), makeEvent(3)],
    5,
  );
  assert.deepEqual(earlier.events.map((event) => event.id), [1, 2, 3, 4, 5]);
  assert.equal(earlier.droppedNewer, true);
  const earlierDedup = prependTimelineEvents(
    [makeEvent(2), makeEvent(3)],
    [makeEvent(1), makeEvent(2)],
    10,
  );
  assert.deepEqual(earlierDedup.events.map((event) => event.id), [1, 2, 3]);
  assert.equal(earlierDedup.droppedNewer, false);
  // 交错顺序：加载更早页尚未返回时新事件先到，不得让 2000 条窗口出现内部缺口。
  const makeEvents = (start, count) =>
    Array.from({ length: count }, (_, index) => makeEvent(start + index));
  const startWindow = initialTimelineWindow(
    { events: makeEvents(201, 2000), hasMore: true },
    2000,
  );
  const newEvents = makeEvents(2201, 10);
  const olderPage = { events: makeEvents(1, 200), hasMore: false };
  // 先旧页再新事件（正常顺序）
  let ordered = prependTimelineWindow(startWindow, olderPage, 2000).window;
  ordered = appendTimelineWindow(ordered, newEvents, 2210, 2000).window;
  // 先新事件再旧页：append 淘汰的 201..210 必须参与接合，不能形成中间缺口。
  let interleaved = appendTimelineWindow(startWindow, newEvents, 2210, 2000).window;
  interleaved = prependTimelineWindow(interleaved, olderPage, 2000).window;
  for (const [name, result] of [
    ["ordered", ordered],
    ["interleaved", interleaved],
  ]) {
    assert.equal(result.events.length, 2000, name);
    assert.equal(result.events[0].id, 1, name);
    assert.equal(result.events.at(-1).id, 2000, name);
    for (let index = 1; index < result.events.length; index += 1) {
      assert.equal(
        result.events[index].id,
        result.events[index - 1].id + 1,
        `${name}: 窗口内部不能出现缺口`,
      );
    }
    assert.equal(result.before.id, 1, name);
    assert.equal(result.after, 2000, `${name}: 游标必须连续`);
    assert.equal(result.pinnedOlder, true, name);
  }
  assert.deepEqual(
    interleaved.events.map((event) => event.id),
    ordered.events.map((event) => event.id),
  );
});

test("timeline window keeps cursors contiguous and protects loaded older history from polling", () => {
  const makeEvents = (start, count) =>
    Array.from({ length: count }, (_, index) => makeEvent(start + index));
  const makeEvent = (id) => ({ id, at: id * 10 });

  // 初始最新 200 条；随后追赶大量新事件，内存有界保留最新 2000 条并显示可加载更早。
  let window = initialTimelineWindow({ events: makeEvents(801, 200), hasMore: true }, 2000);
  assert.deepEqual([window.before.id, window.after], [801, 1000]);
  assert.equal(window.hasOlder, true);
  assert.equal(window.pinnedOlder, false);
  const appended = appendTimelineWindow(window, makeEvents(1001, 2000), 3000, 2000);
  window = appended.window;
  assert.equal(appended.droppedOlder, true);
  assert.equal(window.events.length, 2000);
  assert.deepEqual(
    [window.events[0].id, window.events.at(-1).id, window.before.id, window.after],
    [1001, 3000, 1001, 3000],
  );
  assert.equal(window.hasOlder, true);
  assert.equal(shouldPollTimelineWindow(window.pinnedOlder, true, false), true);

  // 向前加载超过 2000 条：保留最早窗口并淘汰最新一侧，游标退到最后一条仍在窗口内的事件，
  // 不再停留在被淘汰的 3000 上，后续从 2800 继续不会出现 2801..3000 的中间缺口。
  const prepended = prependTimelineWindow(
    window,
    { events: makeEvents(801, 200), hasMore: true },
    2000,
  );
  window = prepended.window;
  assert.equal(prepended.droppedNewer, true);
  assert.equal(prepended.added, true);
  assert.equal(window.events.length, 2000);
  assert.deepEqual([window.events[0].id, window.events.at(-1).id], [801, 2800]);
  assert.deepEqual([window.before.id, window.after], [801, 2800]);
  assert.equal(window.pinnedOlder, true);
  assert.equal(shouldPollTimelineWindow(window.pinnedOlder, true, true), false);

  // 定时轮询/追赶到达时不能顶走用户刚查看的旧事件，也不推进游标制造缺口。
  const polledWhilePinned = appendTimelineWindow(window, makeEvents(2801, 400), 3200, 2000);
  assert.equal(polledWhilePinned.droppedOlder, false);
  assert.equal(polledWhilePinned.window.events.length, 2000);
  assert.deepEqual(
    [polledWhilePinned.window.events[0].id, polledWhilePinned.window.events.at(-1).id],
    [801, 2800],
  );
  assert.deepEqual(
    [polledWhilePinned.window.after, polledWhilePinned.window.before.id],
    [2800, 801],
  );

  // 继续向前加载仍可浏览更早历史，窗口保持有界。
  let older = window;
  for (let page = 0; page < 3; page += 1) {
    const start = 601 - page * 200;
    const result = prependTimelineWindow(
      older,
      { events: makeEvents(start, 200), hasMore: page < 2 },
      2000,
    );
    older = result.window;
    assert.equal(older.events.length, 2000);
    assert.equal(older.before.id, start);
  }
  assert.equal(older.events.at(-1).id, older.before.id + 1999);
  assert.equal(older.hasOlder, false);
  assert.deepEqual(emptyTimelineWindow(), {
    events: [],
    before: undefined,
    after: null,
    hasOlder: false,
    pinnedOlder: false,
  });

  // 回到最新：重取最新一页重置为非暂停窗口并恢复轮询，定位到最底部最新事件。
  const latest = initialTimelineWindow(
    { events: makeEvents(3401, 200), hasMore: true },
    2000,
  );
  assert.equal(latest.pinnedOlder, false);
  assert.deepEqual([latest.before.id, latest.after], [3401, 3600]);
  assert.equal(latest.hasOlder, true);
  assert.equal(shouldPollTimelineWindow(latest.pinnedOlder, true, false), true);
  assert.equal(latestTimelineScrollTop(2400, 400), 2000);
  assert.equal(latestTimelineScrollTop(300, 400), 0);
  assert.equal(latestTimelineScrollTop(0, 0), 0);
});

test("task view memory restores context in memory only and clones snapshots", () => {
  assert.equal(recallTasksView(), null);
  const filters = {
    query: "room",
    platform: "bilibili",
    roomId: "room-1",
    kind: "all",
    result: "failed",
    recordingsOnly: false,
  };
  const sorts = {
    running: { key: "startedAt", dir: "desc" },
    queued: { key: "wait", dir: "desc" },
    pending: { key: "at", dir: "desc" },
    history: { key: "endedAt", dir: "desc" },
  };
  rememberTasksView({ tab: "history", filters, sorts, historyLimit: 300 });
  filters.platform = "douyu";
  sorts.history.key = "bytes";
  const recalled = recallTasksView();
  assert.deepEqual(recalled, {
    tab: "history",
    filters: {
      query: "room",
      platform: "bilibili",
      roomId: "room-1",
      kind: "all",
      result: "failed",
      recordingsOnly: false,
    },
    sorts: {
      running: { key: "startedAt", dir: "desc" },
      queued: { key: "wait", dir: "desc" },
      pending: { key: "at", dir: "desc" },
      history: { key: "endedAt", dir: "desc" },
    },
    historyLimit: 300,
  });
  assert.deepEqual(Object.keys(recalled).sort(), ["filters", "historyLimit", "sorts", "tab"]);
  recalled.filters.query = "changed";
  assert.equal(recallTasksView().filters.query, "room");

  // “仅看实际录制”的返回上下文与临时视图一起跨页保存并按值克隆。
  const returnFilters = {
    ...filters,
    platform: "bilibili",
    query: "before",
    result: "failed",
  };
  rememberTasksView({
    tab: "running",
    filters: { ...filters, platform: "bilibili", recordingsOnly: true },
    sorts,
    historyLimit: 200,
    recordingsReturn: { tab: "history", filters: returnFilters },
  });
  returnFilters.query = "mutated";
  const withReturn = recallTasksView();
  assert.deepEqual(withReturn.recordingsReturn, {
    tab: "history",
    filters: {
      query: "before",
      platform: "bilibili",
      roomId: "room-1",
      kind: "all",
      result: "failed",
      recordingsOnly: false,
    },
  });
  withReturn.recordingsReturn.filters.query = "changed";
  assert.equal(recallTasksView().recordingsReturn.filters.query, "before");
  // 清除返回目标后不残留旧对象。
  rememberTasksView({ tab: "history", filters, sorts, historyLimit: 200 });
  assert.equal("recordingsReturn" in recallTasksView(), false);
});

test("pollWhileVisible never overlaps async loads and resumes once when visible", async (t) => {
  const { pollWhileVisible } = await import("../src/lib/windowPolling.ts");
  const doc = new EventTarget();
  doc.hidden = false;
  let next = 0;
  const intervals = new Map();
  const globals = {
    document: doc,
    window: {
      setInterval: (handler) => {
        const id = ++next;
        intervals.set(id, handler);
        return id;
      },
      clearInterval: (id) => {
        intervals.delete(id);
      },
    },
  };
  for (const [key, value] of Object.entries(globals)) {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => {
      if (old) Object.defineProperty(globalThis, key, old);
      else delete globalThis[key];
    });
  }
  let visible;
  let calls = 0;
  let pending = null;
  const stop = pollWhileVisible(
    () => {
      calls += 1;
      if (pending) return pending.promise;
      return undefined;
    },
    2000,
    async (cb) => {
      visible = cb;
      return () => undefined;
    },
  );
  assert.equal(intervals.size, 1);
  const tick = () => {
    const handler = [...intervals.values()][0];
    if (handler) handler();
  };

  // 上一拍未结束时重复触发不会堆积并发加载。
  pending = deferred();
  tick();
  tick();
  tick();
  assert.equal(calls, 1);
  pending.resolve();
  await settle();
  pending = null;
  tick();
  assert.equal(calls, 2);

  // 隐藏停止轮询；恢复立即刷新一次且不重复。
  doc.hidden = true;
  doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(intervals.size, 0);
  tick();
  assert.equal(calls, 2);
  doc.hidden = false;
  doc.dispatchEvent(new Event("visibilitychange"));
  await settle();
  assert.equal(calls, 3);
  assert.equal(intervals.size, 1);
  await settle();

  visible(false);
  assert.equal(intervals.size, 0);
  visible(true);
  assert.equal(calls, 4);
  stop();
  assert.equal(intervals.size, 0);
  await settle();
  doc.dispatchEvent(new Event("visibilitychange"));
  visible(true);
  assert.equal(calls, 4);

  // 即时首轮也必须遵循同一个并发上限。反复恢复只补一次，首轮失败不会卡死轮询。
  const first = deferred();
  const resumed = deferred();
  let immediateCalls = 0;
  const dispose = pollWhileVisible(
    () => ++immediateCalls === 1 ? first.promise : resumed.promise,
    1000,
    async cb => { visible = cb; return () => {}; },
    true,
  );
  assert.equal(immediateCalls, 1);
  for (let i = 0; i < 5; i++) {
    tick();
    visible(false);
    visible(true);
  }
  assert.equal(immediateCalls, 1);
  first.reject(new Error("initial IPC failed"));
  await settle();
  assert.equal(immediateCalls, 2);
  tick();
  assert.equal(immediateCalls, 2);
  resumed.resolve();
  await settle();
  tick();
  assert.equal(immediateCalls, 3);
  dispose();
  await settle();
  assert.equal(intervals.size, 0);
});

test("task load scheduler keeps one read in flight and preserves refreshes and pagination", async () => {
  const calls = [];
  const pending = [];
  const scheduler = createTaskLoadScheduler({
    run: (limit) => {
      calls.push(limit);
      const request = deferred();
      pending.push(request);
      return request.promise;
    },
  });
  const initial = scheduler.load(100, "initial");
  const strictModeInitial = scheduler.load(100, "initial");
  const poll = scheduler.load(100, "poll");
  assert.equal(strictModeInitial, initial, "StrictMode duplicate initial load shares the same request");
  assert.equal(poll, initial);
  assert.deepEqual(calls, [100]);
  assert.equal(scheduler.isIdle(), false);

  // 在途时手动刷新与加载更多合并且只排队一个后续请求，分页上限取最大且不丢。
  const refresh = scheduler.load(100, "refresh");
  const more = scheduler.load(200, "more");
  const moreAgain = scheduler.load(300, "more");
  const event = scheduler.load(100, "event");
  assert.deepEqual(calls, [100]);
  pending[0].resolve(100);
  await settle();
  assert.deepEqual(calls, [100, 300]);
  assert.equal(pending.length, 2);

  // 后续请求在途时再来一个刷新事件，仍只排队一个后续请求。
  const nextRefresh = scheduler.load(300, "refresh");
  assert.deepEqual(calls, [100, 300]);
  pending[1].resolve(300);
  await settle();
  assert.deepEqual(calls, [100, 300, 300]);
  pending[2].resolve(300);
  await settle();

  assert.equal(await initial, 100);
  assert.equal(await refresh, 300);
  assert.equal(await more, 300);
  assert.equal(await moreAgain, 300);
  assert.equal(await event, 300);
  assert.equal(await nextRefresh, 300);
  assert.equal(scheduler.isIdle(), true);
});

test("task load scheduler starts queued refresh after a failed request and keeps results isolated", async () => {
  const calls = [];
  const pending = [];
  const scheduler = createTaskLoadScheduler({
    run: (limit) => {
      calls.push(limit);
      const request = deferred();
      pending.push(request);
      return request.promise;
    },
  });
  const failed = scheduler.load(100, "refresh");
  const queued = scheduler.load(200, "more");
  assert.deepEqual(calls, [100]);
  const failure = new Error("boom");
  pending[0].reject(failure);
  await assert.rejects(failed, (error) => error === failure);
  await settle();
  assert.deepEqual(calls, [100, 200]);
  pending[1].resolve(200);
  assert.equal(await queued, 200);
  assert.equal(scheduler.isIdle(), true);
});

test("task load failure timing never rolls historyLimit back past a queued successful cap", async () => {
  assert.equal(
    historyLimitAfterLoadFailure({ previous: 100, requested: 200, current: 200, confirmed: 100 }),
    100,
  );
  assert.equal(
    historyLimitAfterLoadFailure({ previous: 100, requested: 200, current: 200, confirmed: 200 }),
    200,
    "already confirmed higher cap must win over stale more failure",
  );
  assert.equal(
    historyLimitAfterLoadFailure({ previous: 100, requested: 200, current: 300, confirmed: 300 }),
    300,
    "newer page limit must not shrink",
  );

  const calls = [];
  const pending = [];
  const scheduler = createTaskLoadScheduler({
    run: (limit) => {
      calls.push(limit);
      const request = deferred();
      pending.push(request);
      return request.promise;
    },
  });
  // 加载更多 200 在途；刷新请求也按 200 排队；首发失败后排队请求成功仍使用 200。
  const more = scheduler.load(200, "more");
  const refresh = scheduler.load(200, "refresh");
  assert.deepEqual(calls, [200]);
  const failure = new Error("boom");
  pending[0].reject(failure);
  await assert.rejects(more, (error) => error === failure);
  await settle();
  assert.deepEqual(calls, [200, 200], "queued refresh must run once after failed more");
  pending[1].resolve(200);
  assert.equal(await refresh, 200);
  assert.equal(scheduler.isIdle(), true);
});

test("retry reveal decision waits for slow-start registration and stops when action settles", () => {
  assert.equal(retryRevealDecision({ state: "recording" }, true), "reveal");
  assert.equal(retryRevealDecision({ state: "running" }, true), "reveal");
  assert.equal(retryRevealDecision({ state: "finalizing" }, true), "reveal");
  assert.equal(retryRevealDecision({ state: "queued" }, true), "reveal");
  assert.equal(retryRevealDecision({ state: "failed" }, true), "wait");
  assert.equal(retryRevealDecision(null, true), "wait");
  assert.equal(retryRevealDecision({ state: "failed" }, false), "stop");
  assert.equal(retryRevealDecision({ state: "done" }, false), "stop");
  assert.equal(retryRevealDecision(null, false), "stop");
});

test("task page and app wire the new task action flows without breaking scope", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  const app = read("../src/App.tsx");
  const reportsHook = read("../src/features/recording/useRecordingReports.ts");
  assert.match(tasksPage, /const count = await postCancel\(task\.sessionId, task\.kind === "merge" \? undefined : task\.id\);\s*notify\.info\(t\(cancelFeedbackKey\(count\)\)\)/);
  assert.match(tasksPage, /createTaskLoadScheduler</);
  assert.match(tasksPage, /void load\(undefined, "initial"\)/);
  assert.match(tasksPage, /await load\(next, "more"\)/);
  assert.match(tasksPage, /await load\(undefined, "refresh"\)/);
  assert.match(tasksPage, /const reportTargetRuns = useMemo\(\(\) => \(selected \? \[selected\] : \[\]\), \[selected\]\)/);
  assert.match(tasksPage, /const detailBusy = runDetailBusy\(selected, busyKeys, stale\);/);
  assert.match(tasksPage, /busy=\{detailBusy\}/);
  assert.match(tasksPage, /startRetryAction\(\{/);
  assert.match(tasksPage, /acquireSessionRetry\(task\.id, retrySessionId\)/);
  assert.match(tasksPage, /releaseSessionRetry\(task\.id, retrySessionId\)/);
  assert.match(tasksPage, /notifyCancelled: \(\) => notify\.info\(t\("tasks\.retryCancelled"\)\)/);
  assert.match(tasksPage, /hasSessionRetry\(task\.id, task\.sessionId\)/);
  assert.match(tasksPage, /navigationToken: \(\) => userNavSeqRef\.current/);
  assert.match(tasksPage, /appendTimelineWindow\(/);
  assert.match(tasksPage, /prependTimelineWindow\(/);
  assert.match(tasksPage, /shouldPollTimelineWindow\(/);
  assert.match(tasksPage, /await finalizeRetry\(task\.sessionId\)/);
  assert.match(tasksPage, /await postRetry\(task\.sessionId, \{\s*runId: request\.runId,\s*taskId: task\.id,\s*taskKind: task\.kind,\s*clipIndex: task\.clipIndex,\s*clipCount: task\.clipCount,\s*\}\)/);
  assert.match(tasksPage, /clipLabel,\s*clipIndex: task\.clipIndex,\s*clipCount: task\.clipCount,/);
  assert.match(tasksPage, /sessionBurnRetry\(task\.sessionId\)/);
  const tabNavigation = read("../src/lib/tabNavigation.ts");
  assert.match(tabNavigation, /const removed = await options\.listRemovedRooms\(\);/);
  assert.match(tabNavigation, /isOriginRequestCurrent\(options\.navSeq, seq, originTab, options\.getTab\(\)\)/);
  assert.match(tabNavigation, /createSettingsLeaveGuard<Tab, Undo>/);
  assert.match(app, /createTabNavigator<TabKey, RoomRecord, SettingsUndo>/);
  assert.match(app, /const requestTab = tabNavigatorRef\.current\.requestTab;/);
  assert.match(app, /const openTaskRoomFiles = tabNavigatorRef\.current\.openTaskRoomFiles;/);
  assert.match(app, /openTaskRoom = useCallback\(async \(roomId: string, from: TabKey = "tasks"\)/);
  assert.match(app, /isLatestRequestSeq\(taskNavigationSeq, seq\) && tabRef\.current === from/);
  assert.match(app, /await requestTab\("monitor", \(\) => setMonitorSeed/);
  assert.match(app, /openTaskRoom\(id, tabRef.current\)/);
  assert.match(app, /const \[tab, setTab\] = useState<TabKey>\("monitor"\);/);
  const navEnd = app.indexOf("</nav>");
  const anchor = '<div className="ml-auto flex items-center gap-1">';
  assert.ok(navEnd > 0);
  assert.ok(app.indexOf(anchor) > navEnd, "task-lab toolbar anchor must stay after nav");
  assert.doesNotMatch(reportsHook, /normalizedKeyRef/);
  assert.match(reportsHook, /load\(targets\)/);
  assert.match(reportsHook, /idTokensRef\.current\.get\(id\) === tokens\.get\(id\)/);
  const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
  const en = JSON.parse(read("../src/i18n/en-US.json"));
  assert.equal(zh.tasks.retryCancelled, "重试已取消");
  assert.equal(en.tasks.retryCancelled, "Retry cancelled");

  const drawer = read("../src/features/tasks/TaskDetailDrawer.tsx");
  assert.match(drawer, /const firstEventId = events\[0\]\?\.id \?\? null;/);
  assert.match(drawer, /\}, \[firstEventId\]\);/);
  assert.doesNotMatch(drawer, /\}, \[events\.length\]\);/);
  assert.match(drawer, /const latestTimelineRevisionRef = useRef\(eventsLatestRevision\);/);
  assert.match(drawer, /if \(tab !== "timeline"\) return;/);
  assert.match(drawer, /if \(eventsLatestRevision === latestTimelineRevisionRef\.current\) return;/);
  assert.match(drawer, /latestTimelineScrollTop\(element\.scrollHeight, element\.clientHeight\)/);
  // 回到最新只在当前时间线页签消费 revision；切去概览/诊断不滚共享容器。
  const latestEffectStart = drawer.indexOf("const latestTimelineRevisionRef");
  const latestEffectEnd = drawer.indexOf("}, [eventsLatestRevision, tab, run.id]);", latestEffectStart);
  assert.ok(latestEffectStart > 0 && latestEffectEnd > latestEffectStart);
  assert.match(
    drawer.slice(latestEffectStart, latestEffectEnd),
    /if \(tab !== "timeline"\) return;[\s\S]*if \(eventsLatestRevision === latestTimelineRevisionRef\.current\) return;/,
  );
  // 加载更早/回到最新与轮询共享操作序号，旧回包不能落到新窗口。
  assert.match(tasksPage, /detailOlderLoadingRef/);
  assert.match(tasksPage, /detailTimelineOpRef\.current === op/);
  assert.match(tasksPage, /detailSkipInitialFetchRef/);
  assert.match(tasksPage, /currentBefore\.id !== oldest\.id/);
  // 烧录慢启动的延迟定位轮询尊重导航/任务/页签，动作结束未出现活动任务不抢回用户。
  assert.match(tasksPage, /const tabAtStart = tabRef\.current;/);
  assert.match(tasksPage, /retryRevealDecision\(fresh, isPending\(\)\)/);
  assert.match(tasksPage, /selectedIdRef\.current === selectedAtStart/);
  assert.match(tasksPage, /tabRef\.current === tabAtStart/);
  // 重试/取消共用门禁与同会话反馈。
  assert.match(tasksPage, /retryableTaskAllowed\(owner, task\)/);
  assert.match(tasksPage, /hasSessionRetry\(task\.id, task\.sessionId\)/);
  assert.match(tasksPage, /notify\.warning\(t\("tasks\.retryBusy"\)\)/);
  assert.match(tasksPage, /cancelModeOf\(task\)/);
  assert.match(read("../src/features/tasks/TaskListRows.tsx"), /retryableTaskAllowed\(run, retryableAction\.task\)/);
  assert.match(read("../src/features/tasks/taskDetail.ts"), /export function retryableTaskAllowed/);
  assert.match(read("../src/features/tasks/taskDetail.ts"), /export function isCancelableTask/);
  // 已移除房间吐司动作按发起时页签防抢页，切页后点击仍可生效。
  const originHolder = { current: 1 };
  assert.equal(isOriginRequestCurrent(originHolder, 1, "monitor", "monitor"), true);
  assert.equal(isOriginRequestCurrent(originHolder, 1, "tasks", "monitor"), false);
  originHolder.current = 2;
  assert.equal(isOriginRequestCurrent(originHolder, 1, "monitor", "monitor"), false);
  assert.match(tabNavigation, /const originTab = options\.getTab\(\);/);
  assert.match(tabNavigation, /isCurrent = \(\) =>\s*alive\(\) && isOriginRequestCurrent\(options\.navSeq, seq, originTab, options\.getTab\(\)\)/);
  assert.match(drawer, /t\("tasks\.timelinePinnedHint"\)/);
  assert.match(drawer, /t\("tasks\.timelineBackToLatest"\)/);
  assert.match(drawer, /t\("tasks\.timelineLatestFailed"\)/);
  assert.match(tasksPage, /const loadLatestDetailEvents = async/);
  assert.match(tasksPage, /setDetailLatestRevision\(\(value\) => value \+ 1\)/);
  assert.match(tasksPage, /if \(isCurrent\(\)\) setDetailLatestError\(true\)/);
  assert.match(tasksPage, /eventsOlderPinned=\{detailHistoryPinned\}/);
  assert.match(tasksPage, /eventsLoadingLatest=\{detailLatestLoading\}/);
  assert.match(tasksPage, /eventsLatestError=\{detailLatestError\}/);
  assert.match(tasksPage, /eventsLatestRevision=\{detailLatestRevision\}/);
  assert.match(tasksPage, /onLoadLatest=\{loadLatestDetailEvents\}/);
  assert.match(tasksPage, /if \(isCurrentRun\(\) && detailTimelineOpRef\.current === op\)/);
  for (const key of [
    "timelinePinnedHint",
    "timelineBackToLatest",
    "timelineLoadingLatest",
    "timelineLatestFailed",
  ]) {
    assert.equal(typeof zh.tasks[key], "string", `zh missing tasks.${key}`);
    assert.equal(typeof en.tasks[key], "string", `en missing tasks.${key}`);
    assert.doesNotMatch(en.tasks[key], /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/, key);
  }
});

test("task action flow reuses one cancelable-task rule and scopes per-task busy keys", () => {
  const flow = readFileSync(new URL("../src/features/tasks/taskActionFlow.ts", import.meta.url), "utf8");
  const detail = readFileSync(new URL("../src/features/tasks/taskDetail.ts", import.meta.url), "utf8");
  assert.match(flow, /import \{ ACTIVE_RUN_STATES, isCancelableTask \} from "\.\/taskDetail\.ts";/);
  assert.doesNotMatch(flow, /const CANCELABLE_KINDS/);
  assert.doesNotMatch(flow, /function isCancelableTask/);
  assert.match(detail, /export function isCancelableTask/);

  const task = { id: "task-a2", kind: "post", state: "failed", sessionId: "sess-1" };
  assert.equal(isTaskRetryBusy(task, new Set()), false);
  assert.equal(isTaskRetryBusy(task, new Set(["retry:task-a2"])), true);
  assert.equal(isTaskRetryBusy(task, new Set(["retry-session:sess-1"])), true);
  assert.equal(isTaskRetryBusy(task, new Set(["retry:other"])), false);
  assert.equal(isTaskCancelBusy(task, new Set(["cancel:task-a2"])), true);
  assert.equal(isTaskCancelBusy(task, new Set(["retry:task-a2"])), false);
  // 取消按钮只看自己的取消锁；旧失败任务的 retry 锁不能禁用当前可取消任务。
  const active = { id: "task-a1", kind: "post", state: "running", sessionId: "sess-1" };
  const run = { id: "run-a", tasks: [task, active] };
  const retryOnly = new Set(["retry:task-a2", "retry-session:sess-1"]);
  assert.equal(runDetailBusy(run, retryOnly, false), false);
  assert.equal(isTaskCancelBusy(active, retryOnly), false);
  assert.equal(isTaskRetryBusy(task, retryOnly), true);
});

test("StrictMode microtask cancels before consuming the back-to-latest skip marker", () => {
  const skipRef = { current: true };
  // 第一次 setup 已取消：不能清掉标记。
  assert.equal(initialDetailFetchDecision(true, skipRef), false);
  assert.equal(skipRef.current, true);
  // 第二次有效挂载消费标记并跳过重复首载追赶。
  assert.equal(initialDetailFetchDecision(false, skipRef), false);
  assert.equal(skipRef.current, false);
  // 标记已消费，后续真正需要读取时继续正常发起。
  assert.equal(initialDetailFetchDecision(false, skipRef), true);
  const source = readFileSync(new URL("../src/features/tasks/TasksPage.tsx", import.meta.url), "utf8");
  assert.match(source, /queueMicrotask\(\(\) => \{\s*if \(initialDetailFetchDecision\(cancelled, detailSkipInitialFetchRef\)\) \{\s*void fetchLatest\(\);/);
  assert.match(source, /if \(revealTimerRef\.current !== null\) window\.clearTimeout\(revealTimerRef\.current\);/);
  assert.match(source, /focusController\.dispose\(\);/);
  const focus = readFileSync(new URL("../src/features/tasks/taskFocus.ts", import.meta.url), "utf8");
  assert.match(focus, /if \(frame !== null\) \{\s*win\?\.cancelAnimationFrame\?\.\(frame\);\s*frame = null;/);
});

test("timeline append repairs empty-window cursor and out-of-order earlier event prefix", () => {
  const empty = emptyTimelineWindow();
  const filled = appendTimelineWindow(empty, [{ id: 5, at: 50 }], 5, 2000);
  assert.equal(filled.window.before.id, 5);
  assert.equal(filled.window.events.length, 1);
  assert.equal(filled.window.after, 5);

  const rolledBack = appendTimelineWindow(
    initialTimelineWindow({ events: [{ id: 10, at: 100 }, { id: 11, at: 110 }], hasMore: false }),
    [{ id: 9, at: 5 }],
    11,
    2000,
  );
  assert.equal(rolledBack.window.events[0].id, 9);
  assert.equal(rolledBack.window.before.id, 9);
  assert.equal(rolledBack.droppedOlder, false);
});

test("task load scheduler passes and merges queued load kinds for polling decisions", async () => {
  const calls = [];
  const pending = [];
  const scheduler = createTaskLoadScheduler({
    run: (limit, kind) => {
      calls.push([limit, kind]);
      return new Promise((resolve) => pending.push(resolve));
    },
  });
  const first = scheduler.load(100, "poll");
  assert.deepEqual(calls, [[100, "poll"]]);
  const refresh = scheduler.load(200, "refresh");
  const more = scheduler.load(300, "more");
  assert.equal(calls.length, 1);
  pending.shift()(100);
  await first;
  assert.deepEqual(calls[0], [100, "poll"]);
  assert.deepEqual(calls[1], [300, "more"], "queued load takes largest limit and strongest kind");
  pending.shift()(300);
  assert.equal(await refresh, 300);
  assert.equal(await more, 300);
  assert.equal(scheduler.isIdle(), true);
});

test("temporary single-room seed views do not overwrite remembered task view", () => {
  const sorts = {
    running: { key: "startedAt", dir: "desc" },
    queued: { key: "wait", dir: "desc" },
    pending: { key: "at", dir: "desc" },
    history: { key: "endedAt", dir: "desc" },
  };
  const baseFilters = {
    query: "",
    platform: "bilibili",
    roomId: null,
    kind: "all",
    result: "failed",
    recordingsOnly: false,
  };
  rememberTasksView({ tab: "history", filters: baseFilters, sorts, historyLimit: 300 });
  // 单房入口的临时筛选不落记忆。
  rememberTasksViewIfActive(false, {
    tab: "running",
    filters: { ...baseFilters, roomId: "room-temp" },
    sorts,
    historyLimit: 100,
  });
  assert.equal(recallTasksView().tab, "history");
  assert.equal(recallTasksView().filters.platform, "bilibili");
  assert.equal(recallTasksView().filters.roomId, null);
  assert.equal(recallTasksView().historyLimit, 300);
  // 用户随后主动改变视图，则正常更新记忆。
  rememberTasksViewIfActive(true, {
    tab: "pending",
    filters: { ...baseFilters, query: "disk" },
    sorts,
    historyLimit: 200,
  });
  assert.equal(recallTasksView().tab, "pending");
  assert.equal(recallTasksView().filters.query, "disk");
  assert.equal(recallTasksView().historyLimit, 200);
});

test("auto-merge dialog copy stays neutral until preview settles and supports both languages", () => {
  const loading = autoMergeDialogPresentation({ hasPreview: false, transcode: false });
  assert.deepEqual(loading, { titleKey: "tasks.autoMergePlanTitle", descriptionKey: null });
  assert.deepEqual(autoMergeDialogPresentation({ hasPreview: false, transcode: true }), loading);
  assert.deepEqual(autoMergeDialogPresentation({ hasPreview: true, transcode: true }), {
    titleKey: "media.mergeTranscodeTitle",
    descriptionKey: "media.mergeTranscodeDesc",
  });
  assert.deepEqual(autoMergeDialogPresentation({ hasPreview: true, transcode: false }), {
    titleKey: "tasks.autoMergeLosslessTitle",
    descriptionKey: null,
  });
  const read = (path) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
  const zh = read("../src/i18n/zh-CN.json");
  const en = read("../src/i18n/en-US.json");
  assert.equal(zh.tasks.autoMergePlanTitle, "合并方案");
  assert.equal(en.tasks.autoMergePlanTitle, "Merge plan");
  const todos = readFileSync(new URL("../src/features/tasks/AutoMergeTodos.tsx", import.meta.url), "utf8");
  assert.match(todos, /autoMergeDialogPresentation\(\{/);
  assert.doesNotMatch(todos, /title=\{t\(losslessPlan \?/);
});

test("retry confirmation targets the clip/type visibly and in accessible description without changing single-task path", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
  const en = JSON.parse(read("../src/i18n/en-US.json"));
  const lookup = (dict, key) =>
    key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), dict);
  const translator = (dict) => (key, params = {}) => {
    const raw = lookup(dict, key);
    let text = typeof raw === "string" ? raw : key;
    for (const [name, value] of Object.entries(params)) {
      text = text.replaceAll(`{{${name}}}`, String(value));
    }
    return text;
  };
  const zhT = translator(zh);
  const enT = translator(en);
  const request = {
    kind: "retry",
    runId: "session:clip-group",
    taskId: "post-clip-2",
    sessionId: "s-clip-2",
    taskKind: "post",
    host: "主播甲",
    title: "三片段直播",
    platform: "bilibili",
    platformLabel: "哔哩哔哩",
    roomKey: "1001",
    kindLabel: "后处理",
    actionLabel: "重试后处理",
    clipLabel: "片段 2 / 3",
    lines: ["后处理失败：磁盘不足"],
  };

  const zhCopy = taskActionCopy(zhT, request);
  assert.equal(zhCopy.title, "重试后处理？");
  assert.equal(zhCopy.confirmLabel, "开始重试");
  assert.equal(zhCopy.cancelLabel, "暂不重试");
  assert.match(zhCopy.description, /^片段 2 \/ 3 · /, "description exposes clip visibly and to screen readers");
  assert.ok(zhCopy.description.includes("后处理"));
  assert.ok(zhCopy.description.includes("主播甲"));
  assert.deepEqual(retryConfirmTarget(request), { clipLabel: "片段 2 / 3", kindLabel: "后处理" });

  const enRequest = {
    ...request,
    taskKind: "remux",
    kindLabel: "Remuxing",
    actionLabel: "Retry post-processing",
    clipLabel: "Clip 3 / 3",
    lines: ["Remux failed"],
  };
  const enCopy = taskActionCopy(enT, enRequest);
  assert.match(enCopy.description, /^Clip 3 \/ 3 · /);
  assert.ok(enCopy.description.includes("Remuxing"));
  assert.deepEqual(retryConfirmTarget(enRequest), { clipLabel: "Clip 3 / 3", kindLabel: "Remuxing" });
  // 复用 clipText 的既有中英文片段文案，不拼内部片段字段或自造英文。
  assert.equal(zh.tasks.clipOf, "片段 {{index}} / {{count}}");
  assert.equal(en.tasks.clipOf, "Clip {{index}} / {{count}}");
  assert.match(
    read("../src/features/tasks/TaskPresentation.tsx"),
    /export function clipText\(t: TFunction, task: TaskView\): string \| null \{\s*if \(!task\.clipIndex \|\| task\.clipCount <= 1\) return null;\s*return t\("tasks\.clipOf", \{ index: task\.clipIndex, count: task\.clipCount \}\);/,
  );

  // 单片段/单任务路径保持原样：不插入片段标识，说明仍为原有通用重试说明。
  const single = { ...request, clipLabel: null };
  const singleCopy = taskActionCopy(zhT, single);
  assert.deepEqual(retryConfirmTarget(single), null);
  assert.equal(
    singleCopy.description,
    "将重新执行主播甲的后处理。重试期间任务会回到进行中，完成后请查看状态和媒体库。",
  );
  assert.doesNotMatch(singleCopy.description, /片段/);
  assert.equal(singleCopy.title, zhCopy.title);
  assert.equal(singleCopy.confirmLabel, zhCopy.confirmLabel);
  // 取消/停录确认不受新字段影响。
  assert.equal(retryConfirmTarget({ ...request, kind: "cancel" }), null);
  assert.equal(retryConfirmTarget({ ...request, kind: "stop" }), null);
  assert.equal(taskActionCopy(zhT, { ...request, kind: "cancel", mode: "post" }).title, "取消后处理？");
  // 错误行保留在同一请求中，不参与目标缩写；由确认框照旧渲染。
  assert.deepEqual(request.lines, ["后处理失败：磁盘不足"]);

  // 接线回归：TasksPage.requestRetry 通过共享 clipText 生成目标片段信息并传入确认请求。
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  assert.match(tasksPage, /import \{[\s\S]*?clipText[\s\S]*?\} from "\.\/TaskPresentation";/);
  const retryStart = tasksPage.indexOf(
    "const requestRetry = (task: TaskView, run?: RunView, source?: TaskListFocusSource) => {",
  );
  const retryEnd = tasksPage.indexOf("const revealAfterRetry", retryStart);
  assert.ok(retryStart > 0 && retryEnd > retryStart);
  const retryBody = tasksPage.slice(retryStart, retryEnd);
  assert.match(retryBody, /const clipLabel = clipText\(t, task\);/);
  assert.match(retryBody, /setConfirmRequest\(\{[\s\S]*?clipLabel,[\s\S]*?lines: confirmLines,/);
  assert.doesNotMatch(retryBody, /`片段 \$\{|`Clip \$\{|task\.clipIndex\}/);

  // 接线回归：TaskActions 使用共享文案/目标判定，把片段号与类型渲染在 alertdialog 可见摘要中，错误行仍显示。
  const actions = read("../src/features/tasks/TaskActions.tsx");
  assert.match(actions, /retryConfirmTarget,\s*taskActionCopy,/);
  assert.match(actions, /const copy = request \? taskActionCopy\(t, request\) : null;/);
  assert.match(actions, /const target = request \? retryConfirmTarget\(request\) : null;/);
  assert.match(
    actions,
    /<div className="tasks-confirm-summary">[\s\S]*?\{target \? \([\s\S]*?target\.clipLabel[\s\S]*?target\.kindLabel[\s\S]*?\{request\.lines\.length > 0 \? \([\s\S]*?request\.lines\.map/,
  );
  assert.match(actions, /title=\{copy\.title\}[\s\S]*?description=\{copy\.description\}[\s\S]*?role="alertdialog"/);
  assert.doesNotMatch(actions, /function actionCopy/);
});
