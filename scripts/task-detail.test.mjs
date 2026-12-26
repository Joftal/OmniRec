import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { translationKeys } from "./translation-keys.mjs";
import {
  TASK_DETAIL_TABS,
  acceptedPlatform,
  centeredTimelineScrollTop,
  clipRegistrationPending,
  createRequestGuard,
  currentAutoPost,
  detailClipDenominator,
  detailContextStart,
  detailFilePath,
  detailPrimaryTime,
  detailRunRef,
  detailTimelineSource,
  eventSearchPhase,
  initialEventHint,
  isRecordingSnapshotMissing,
  isRetryableFailureState,
  knownProgressPercent,
  mergePlatformOptions,
  qualityStateNoticeKey,
  recordingFieldsMissingKey,
  restoredTimelineScrollTop,
  retryActionKindOf,
  retryActionLabelKey,
  retryableFailedFinalizeTask,
  retryableFailedTask,
  retryableFailedTasks,
  retryableTaskAllowed,
  resultTimeline,
  runBlocksTaskRetry,
  runEventSearchExport,
  validQueuedAt,
} from "../src/features/tasks/taskDetail.ts";
import { displayRunEnd, formatRunDiagnostics } from "../src/features/tasks/mergePresentation.ts";
import { createDefaultSorts, sortRuns } from "../src/features/tasks/taskListLogic.ts";
import { recordingQualityState, recordingWaiting } from "../src/features/tasks/runStatus.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const presentation = read("../src/features/tasks/TaskPresentation.tsx");
const drawer = read("../src/features/tasks/TaskDetailDrawer.tsx");
const rows = read("../src/features/tasks/TaskListRows.tsx");
const searchDialog = read("../src/features/tasks/TaskEventSearchDialog.tsx");
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

test("stopped split recording uses the live post job, never the finalizer or a completed clip", () => {
  const finalize = {
    id: "job:finalize", sessionId: "head", kind: "finalize", state: "running",
    stage: "splitting", percent: 30, message: "已完成 2/2 段",
  };
  const first = {
    id: "auto:head:0", kind: "post", queue: "auto", sessionId: "head",
    clipIndex: 1, clipCount: 2, state: "done", percent: 100, stage: "done",
  };
  const tail = {
    ...first, id: "auto:head:1", clipIndex: 2, state: "running", stage: "converting",
    detail: "custom", message: null, percent: 14,
  };
  const run = {
    state: "running", stage: "finalizing", mediaKind: "recording", tasks: [finalize, first, tail],
    clips: [{ sessionId: "head", clipIndex: 1, status: "recording", active: false }],
  };
  for (const [value, expected] of [[14, 14], [45, 45], [0, null], [NaN, null]]) {
    const job = { ...tail, percent: value };
    for (const tasks of [[finalize, first, job], [job, first, finalize]]) {
      const active = { ...run, tasks };
      const post = currentAutoPost(active);
      assert.equal(post.task, job);
      assert.equal(post.task.sessionId, "head");
      assert.equal(post.task.clipIndex, 2);
      assert.equal(post.stage, "converting");
      assert.equal(post.percent, expected);
      assert.equal(clipRegistrationPending(active), true);
    }
  }
  // 只登记首段时没有可信总数。局部 ID 保持原状，升档后的绝对片号由后端提供。
  const shifted = { ...tail, kind: "remux", clipIndex: 4, clipCount: 4, stage: null };
  const queued = { ...shifted, id: "auto:head:2", state: "queued", clipIndex: 5, percent: 0 };
  const mixed = { ...run, tasks: [finalize, first, queued, shifted] };
  assert.deepEqual(currentAutoPost(mixed), { task: shifted, stage: "postprocessing", percent: 14 });
  assert.equal(currentAutoPost({ ...mixed, state: "finalizing" }).task, shifted);
  const waiting = { ...run, state: "queued", tasks: [finalize, first, queued] };
  assert.deepEqual(currentAutoPost(waiting), { task: queued, stage: "queued", percent: null });
  assert.equal(clipRegistrationPending(waiting), true);
  const opening = { ...first, state: "running", stage: "preparing", clipCount: 1, percent: 2 };
  assert.equal(clipRegistrationPending({ ...run, tasks: [finalize, opening] }), true);
  const closing = { ...run, state: "finalizing", tasks: [finalize, first] };
  assert.equal(currentAutoPost(closing), null);
  assert.equal(clipRegistrationPending(closing), true);
  for (const other of [
    { ...run, state: "recording" }, { ...run, mediaKind: "merge" }, { ...run, mediaKind: null },
    { ...run, tasks: [finalize, first, { ...tail, queue: "manual" }] },
    { ...run, tasks: [finalize, first, { ...tail, kind: "burn" }] },
    { ...run, tasks: [finalize, first, { ...tail, kind: "danmaku" }] },
  ]) {
    assert.equal(currentAutoPost(other), null);
    assert.equal(clipRegistrationPending(other), false);
  }
  const history = {
    ...run, state: "cancelled", clips: [{ clipIndex: 1 }, { clipIndex: 4 }],
    tasks: [first, { ...shifted, state: "cancelled" }],
  };
  assert.equal(currentAutoPost(history), null);
  assert.equal(clipRegistrationPending(history), false);
  assert.equal(history.clips.length, 2);
  assert.equal(detailClipDenominator(history), 4);
});

test("list, drawer and cancellation show only the live job ordinal and its own progress", () => {
  assert.equal(zh.tasks.detailClipItem, "第 {{index}} 段");
  assert.equal(en.tasks.detailClipItem, "Clip {{index}}");
  assert.match(presentation, /function clipOrdinal[\s\S]*?task\.clipIndex[\s\S]*?t\("tasks\.detailClipItem", \{ index \}\)/);
  assert.match(presentation, /function canCancel[\s\S]*?currentAutoPost\(run\)\?\.task;\s*if \(task\) return isCancelableTask\(task\) \? task : undefined;/);
  assert.match(rows, /const task = autoPost\?\.task \?\? activeTask\(run\)/);
  assert.match(rows, /stageLabel\(t, autoPost\?\.stage \?\? run\.stage\)/);
  assert.match(rows, /if \(clipRegistrationPending\(run\)\) return null;\s*const count = run\.clips\.length/);
  assert.match(rows, /clipOrdinal\(t, autoPost\.task\)/);
  assert.doesNotMatch(rows, /run\.tasks\.map\(.*clipText.*\.find\(Boolean\)/);
  assert.match(drawer, /postClip, stageLabel\(t, autoPost\.stage\)/);
  assert.match(drawer, /key === "segments" && !pendingClips/);
  assert.match(drawer, /!pendingClips && clipDenominator > 1/);
  const page = read("../src/features/tasks/TasksPage.tsx");
  const cancel = page.slice(page.indexOf("const requestCancel ="), page.indexOf("const requestRetry ="));
  assert.match(cancel, /current\?\.task\.id === task\.id/);
  assert.match(cancel, /clipOrdinal\(t, task\);\s*if \(clip\) lines\.push\(clip\)/);
  assert.match(cancel, /taskId: task\.id,\s*sessionId: task\.sessionId/);
  for (const source of [rows, drawer, cancel]) {
    assert.match(source, /autoPost \? autoPost\.percent : progressOf\(run\)/,
      "unknown post progress must not fall back to the finalizer percentage");
  }
});

test("segment labels keep the highest group number even with deleted or unregistered clips", () => {
  const clips = [{ clipIndex: 2 }, { clipIndex: 3 }];
  assert.equal(detailClipDenominator({ clips, tasks: [] }), 3);
  assert.equal(detailClipDenominator({ clips: clips.slice(1), tasks: [{ clipCount: 3 }] }), 3);
  assert.equal(detailClipDenominator({ clips, tasks: [{ clipCount: 0 }, { clipCount: 4 }] }), 4);
  assert.equal(detailClipDenominator({ clips: [{ clipIndex: 1 }], tasks: [] }), 1);
  assert.match(drawer, /const clipDenominator = detailClipDenominator\(run\)/);
  assert.match(drawer, /clipDenominator > 1\s*\? t\("tasks\.clipOf", \{ index: clip\.clipIndex, count: clipDenominator \}\)/);
  assert.match(rows, /retryTask \? clipText\(t, retryTask\)/);
});

test("next-day subtitle export changes history order but not the recording range or diagnostics", () => {
  const run = {
    id: "session:r", mediaKind: "recording", state: "done", stage: "done",
    startedAt: 100, captureEndedAt: 180, endedAt: 86580, durationMs: 80000, bytes: 100,
    stages: [], clips: [], tasks: [{ id: "job:ass", kind: "danmaku", state: "done", finishedAt: 86580 }],
  };
  const newer = { ...run, id: "session:new", startedAt: 200, captureEndedAt: 300, endedAt: 300 };
  const sorted = sortRuns([newer, run], "history", createDefaultSorts().history);
  assert.deepEqual(sorted.map((item) => item.id), ["session:r", "session:new"]);
  assert.deepEqual(sorted.map(displayRunEnd), [180, 300]);
  const diagnostics = (item) => formatRunDiagnostics(item, {
    formatTime: (time) => String(time ?? "—"),
    formatDuration: String,
    formatSpec: () => "—",
  });
  assert.match(diagnostics(run), /^ended: 180$/m);
  assert.equal(detailPrimaryTime({
    runStage: run.stage, runStartedAt: run.startedAt, runEndedAt: displayRunEnd(run),
  }).value, 180);
  for (const captureEndedAt of [null, undefined, 0, -1, NaN]) {
    assert.match(diagnostics({ ...run, captureEndedAt }), /^ended: —$/m);
  }
  assert.equal(displayRunEnd({ ...run, mediaKind: undefined, captureEndedAt: undefined }), null);
  assert.equal(displayRunEnd({ ...run, state: "recording" }), null);
  assert.equal(displayRunEnd({ ...run, state: "finalizing" }), 180);
  assert.equal(displayRunEnd({ ...run, mediaKind: "merge" }), 86580);
  assert.equal(displayRunEnd({ ...run, id: "task:job:ass", mediaKind: null }), 86580);
  assert.match(drawer, /runEndedAt: displayRunEnd\(run\)/);
  assert.match(rows, /const endAt = displayRunEnd\(run\)/);
  assert.match(rows, /formatClock\(endAt\)/);
  assert.match(rows, /formatTime\(endAt\)/);
  assert.match(read("../src/features/tasks/TaskList.tsx"), /column\.sortKey === "endedAt"\s*\? t\("tasks\.sortByLastActivity"/);
  assert.match(zh.tasks.sortByLastActivity, /最近活动/);
  assert.match(en.tasks.sortByLastActivity, /last activity/);
});

function flattenKeys(value, prefix = "", out = new Set()) {
  for (const [key, child] of Object.entries(value)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) flattenKeys(child, next, out);
    else out.add(next);
  }
  return out;
}

test("result timeline falls back to real task results in chronological order", () => {
  const baseTask = {
    kind: "record",
    state: "failed",
    percent: 30,
    title: "",
    detail: null,
    sessionId: null,
    roomId: null,
    clipIndex: null,
    clipCount: 0,
    queue: "auto",
    queuedAt: null,
  };
  const run = {
    id: "session:s-42",
    tasks: [
      { ...baseTask, id: "t2", kind: "post", stage: "done", state: "done", percent: 100, message: "", detail: "second", startedAt: 100, finishedAt: 200 },
      { ...baseTask, id: "t1", stage: "recording", message: "first", startedAt: 100, finishedAt: null },
      { ...baseTask, id: "t3", stage: "", state: "queued", detail: "third", percent: 0, startedAt: 150, finishedAt: 200 },
    ],
  };
  const events = resultTimeline(run);
  assert.deepEqual(
    events.map((event) => [event.id, event.taskId, event.at, event.stage, event.state, event.message]),
    [
      [-2, "t1", 100, "recording", "failed", "first"],
      [-3, "t3", 200, "", "queued", "third"],
      [-1, "t2", 200, "done", "done", "second"],
    ],
  );
  assert.equal(events[0].runId, "session:s-42");
  assert.deepEqual(resultTimeline({ ...run, tasks: [] }), []);
});

test("run refs, platform options, tabs and timeline anchor keep their behavior", () => {
  const t = (key) => key.split(".").at(-1);
  assert.deepEqual(detailRunRef({ id: "session:s-42" }, t), { label: "detailSession", value: "s-42" });
  assert.deepEqual(detailRunRef({ id: "task:t-7" }, t), { label: "detailTask", value: "t-7" });
  assert.deepEqual(detailRunRef({ id: "starting:abc" }, t), { label: "detailStarting", value: "abc" });
  assert.deepEqual(detailRunRef({ id: "other:id" }, t), { label: "detailStarting", value: "other:id" });

  assert.deepEqual([...TASK_DETAIL_TABS], ["overview", "timeline", "segments", "diagnostics"]);
  assert.deepEqual(mergePlatformOptions(["bilibili", "douyu", "bilibili", " "]), [null, "bilibili", "douyu"]);
  assert.deepEqual(mergePlatformOptions(["douyu"]), [null, "douyu"]);
  assert.deepEqual(mergePlatformOptions([]), [null]);
  assert.equal(acceptedPlatform("bilibili", ["bilibili", "douyu"]), "bilibili");
  assert.equal(acceptedPlatform(" douyu ", ["douyu"]), "douyu");
  assert.equal(acceptedPlatform("bilibili", ["douyu"]), null);
  assert.equal(acceptedPlatform("retired-platform", ["bilibili", "douyu"]), null);
  assert.equal(acceptedPlatform(null, ["bilibili"]), null);

  // 更早事件插到顶部后，锚点行整体下移 64px：滚动也补 64px，视口位置保持不变。
  const anchor = { top: 120, offset: 400 };
  const nextTop = restoredTimelineScrollTop(anchor, 464);
  assert.equal(nextTop, 184);
  assert.equal(nextTop + 400, anchor.top + 464);
  assert.match(drawer, /data-event-id=\{usingResultEvents \? undefined : event\.id\}/);
  assert.match(drawer, /onLoadEarlier\(\)/);
});

test("initial event scrolling centers the hit row and missing targets only hint without fetching", () => {
  assert.equal(centeredTimelineScrollTop({ viewportHeight: 400, rowTop: 800, rowHeight: 50, scrollHeight: 2000 }), 625);
  assert.equal(centeredTimelineScrollTop({ viewportHeight: 400, rowTop: 20, rowHeight: 50, scrollHeight: 2000 }), 0);
  assert.equal(centeredTimelineScrollTop({ viewportHeight: 400, rowTop: 1980, rowHeight: 50, scrollHeight: 2000 }), 1600);
  assert.equal(centeredTimelineScrollTop({ viewportHeight: 400, rowTop: 100, rowHeight: 50, scrollHeight: 300 }), 0);

  const base = {
    initialEventId: 129,
    eventIds: [127, 128, 130],
    loading: false,
    error: false,
    loadingMore: false,
    hasMore: true,
    fallbackEvents: false,
  };
  assert.equal(initialEventHint({ ...base, eventIds: [127, 129, 130] }), null);
  assert.equal(initialEventHint({ ...base, initialEventId: null }), null);
  assert.equal(initialEventHint({ ...base, loading: true }), null);
  assert.equal(initialEventHint({ ...base, error: true }), null);
  assert.equal(initialEventHint({ ...base, loadingMore: true }), null);
  assert.equal(initialEventHint({ ...base, fallbackEvents: true }), null);
  assert.equal(initialEventHint(base), "loadEarlier");
  assert.equal(initialEventHint({ ...base, hasMore: false }), "notFound");
  // 已成功定位过的同一事件后来被 2000 条窗口换出：不再误报加载更早/未找到。
  assert.equal(initialEventHint({ ...base, alreadyLocated: true }), null);
  assert.equal(initialEventHint({ ...base, hasMore: false, alreadyLocated: true }), null);
  assert.equal(initialEventHint({ ...base, error: true, alreadyLocated: true }), null);
  assert.equal(initialEventHint({ ...base, fallbackEvents: true, alreadyLocated: true }), null);

  assert.match(drawer, /const locatedEventRef = useRef<\{ runId: string; eventId: number \} \| null>\(null\);/);
  assert.match(drawer, /const \[locatedEvent, setLocatedEvent\] = useState/);
  assert.match(drawer, /const eventAlreadyLocated =/);
  assert.match(drawer, /locatedEvent\?\.runId === run\.id/);
  assert.match(drawer, /locatedEvent\.eventId === initialEventId/);
  assert.match(drawer, /alreadyLocated: eventAlreadyLocated/);
  assert.match(drawer, /setLocatedEvent\(\{ runId: run\.id, eventId: initialEventId \}\);/);
  assert.match(drawer, /initialEventId\?: number \| null;/);
  assert.match(drawer, /centeredTimelineScrollTop\(/);
  assert.match(drawer, /locatedEventRef\.current/);
  assert.match(drawer, /data-event-highlight=\{highlighted \? "true" : undefined\}/);
  assert.match(drawer, /aria-current=\{highlighted \? "true" : undefined\}/);
  assert.match(drawer, /highlighted && "bg-accent-soft"/);
  assert.match(drawer, /highlighted \? "text-accent-text" : "text-faint"/);
  assert.match(drawer, /t\("taskDetail\.eventLoadEarlierHint"\)/);
  assert.match(drawer, /t\("taskDetail\.eventNotFoundHint"\)/);
  // 仅在 loadOlder 回调里加载更早记录，缺失命中时绝不自动循环拉取。
  assert.equal((drawer.match(/onLoadEarlier\(\)/g) ?? []).length, 1);
});

test("active runs hide stale retry entries while keeping active cancel and inactive retries", () => {
  const task = (patch = {}) => ({
    id: "old-failed",
    kind: "post",
    state: "failed",
    sessionId: "sess-1",
    startedAt: 100,
    ...patch,
  });
  const run = (patch = {}) => ({
    id: "run-1",
    state: "running",
    bytes: 1024,
    finalizeRetryReady: false,
    tasks: [],
    ...patch,
  });

  for (const state of ["recording", "queued", "finalizing", "running"]) {
    assert.equal(runBlocksTaskRetry({ state }), true, state);
    const activeRunning = run({
      state,
      tasks: [task(), task({ id: "retry-live", state: "running", kind: "post", startedAt: 200 })],
    });
    assert.equal(retryableFailedTask(activeRunning), undefined, `old failed hidden in ${state}`);
    const activeFinalize = run({
      state,
      finalizeRetryReady: true,
      tasks: [task(), task({ id: "fin-old", kind: "finalize", state: "failed", startedAt: 100 })],
    });
    assert.equal(
      retryableFailedFinalizeTask(activeFinalize),
      undefined,
      `finalize retry hidden in ${state}`,
    );
  }

  assert.equal(runBlocksTaskRetry({ state: "failed" }), false);
  assert.equal(runBlocksTaskRetry({ state: "partial" }), false);
  for (const state of ["failed", "partial"]) {
    assert.equal(retryableFailedTask(run({ state, tasks: [task()] }))?.id, "old-failed");
    const finalize = task({ id: "fin-latest", kind: "finalize", state: "failed", startedAt: 300 });
    assert.equal(
      retryableFailedFinalizeTask(
        run({
          state,
          finalizeRetryReady: true,
          tasks: [
            task({ id: "fin-older", kind: "finalize", state: "failed", startedAt: 100 }),
            finalize,
          ],
        }),
      )?.id,
      "fin-latest",
    );
    assert.equal(
      retryableFailedFinalizeTask(run({ state, finalizeRetryReady: false, tasks: [finalize] })),
      undefined,
    );
  }

  // 原有可重试规则保持不变：post/remux 需要保留原片字节，burn 独立，仅最新收尾失败可重试。
  assert.equal(retryableFailedTask(run({ state: "failed", bytes: 0, tasks: [task()] })), undefined);
  assert.equal(
    retryableFailedTask(run({ state: "failed", bytes: 0, tasks: [task({ kind: "burn" })] }))?.kind,
    "burn",
  );
  assert.equal(
    retryableFailedFinalizeTask(
      run({
        state: "failed",
        finalizeRetryReady: true,
        tasks: [
          task({ id: "f1", kind: "finalize", state: "failed", startedAt: 100 }),
          task({ id: "f2", kind: "finalize", state: "done", startedAt: 200 }),
        ],
      }),
    ),
    undefined,
  );

  // 展示层委托纯函数，抽屉仍用同一入口且保留活动取消按钮。
  assert.match(presentation, /return retryableFailedTask\(run\);/);
  assert.match(presentation, /return retryableFailedFinalizeTask\(run\);/);
  assert.match(presentation, /ACTIVE_RUN_STATES as SHARED_ACTIVE_RUN_STATES/);
  assert.match(presentation, /export const ACTIVE_RUN_STATES = SHARED_ACTIVE_RUN_STATES;/);
  assert.doesNotMatch(presentation, /export const ACTIVE_RUN_STATES = new Set/);
  assert.match(read("../src/features/tasks/taskDetail.ts"), /export const ACTIVE_RUN_STATES = new Set\(\["recording", "running", "finalizing", "queued"\]\);/);
  assert.match(drawer, /const retryTask = failedTask\(run\);/);
  assert.match(drawer, /const retryFinalizeTask = failedFinalizeTask\(run\);/);
  assert.match(drawer, /\{cancelTask \? \(/);
});

test("located target evicted by the bounded timeline window stops reporting missing hints", () => {
  const base = {
    initialEventId: 2400,
    eventIds: [1, 2, 3],
    loading: false,
    error: false,
    loadingMore: false,
    hasMore: false,
    fallbackEvents: false,
  };
  // 尚未定位成功：仍有必要提示，不能提前压制。
  assert.equal(initialEventHint({ ...base, hasMore: true }), "loadEarlier");
  assert.equal(initialEventHint(base), "notFound");
  // 同抽屉同 runId + initialEventId 已成功定位后，窗口换出事件也不误报。
  assert.equal(initialEventHint({ ...base, alreadyLocated: true }), null);
  assert.equal(initialEventHint({ ...base, hasMore: true, alreadyLocated: true }), null);
  // 切到未定位的新目标时调用方会重新计算 matching，提示仍按新目标给出。
  const located = { runId: "run-a", eventId: 2400 };
  const alreadyLocatedFor = (runId, eventId) =>
    located.runId === runId && located.eventId === eventId;
  assert.equal(
    initialEventHint({ ...base, initialEventId: 99, alreadyLocated: alreadyLocatedFor("run-b", 99) }),
    "notFound",
  );
  assert.equal(
    initialEventHint({ ...base, hasMore: true, alreadyLocated: alreadyLocatedFor("run-a", 2400) }),
    null,
  );
});

test("request guard rejects stale search responses after a newer request or cancel", () => {
  const guard = createRequestGuard();
  const first = guard.next();
  assert.equal(guard.current(), first);
  assert.equal(guard.isCurrent(first), true);

  const second = guard.next();
  assert.equal(guard.isCurrent(first), false, "a newer query makes the previous response stale");
  assert.equal(guard.isCurrent(second), true);

  guard.cancel();
  assert.equal(guard.isCurrent(second), false, "closing or leaving invalidates in-flight responses");
  assert.ok(guard.next() > second);
  assert.match(searchDialog, /useRef\(createRequestGuard\(\)\)/);
  assert.match(searchDialog, /seq\.current\.isCurrent\(id\)/);
  assert.match(searchDialog, /seq\.current\.cancel\(\)/);
});

test("event search collapses loading and failure into one announced status with retry", () => {
  assert.equal(eventSearchPhase({ loading: true, failed: true, result: null }), "loading");
  assert.equal(eventSearchPhase({ loading: false, failed: false, result: null }), "loading");
  assert.equal(eventSearchPhase({ loading: false, failed: true, result: null }), "error");
  assert.equal(eventSearchPhase({ loading: false, failed: false, result: { hits: [] } }), "empty");
  assert.equal(eventSearchPhase({ loading: false, failed: false, result: { hits: [{}] } }), "results");

  // 单一 aria-live 状态只输出一份错误/加载文案；结果区只提供重试或占位，不重复播报。
  assert.equal((searchDialog.match(/aria-live=/g) ?? []).length, 1);
  assert.match(searchDialog, /role="status"[\s\S]{0,100}aria-live="polite"/);
  assert.equal((searchDialog.match(/t\("tasks\.eventSearchError"\)/g) ?? []).length, 1);
  assert.equal((searchDialog.match(/t\("tasks\.eventSearchLoading"\)/g) ?? []).length, 1);
  assert.match(searchDialog, /t\("common\.retry"\)/);
  assert.match(searchDialog, /onClick=\{\(\) => \{[\s\S]{0,140}runSearch\(\)/);
  assert.match(searchDialog, /className="[^"]*h-\[42vh\][^"]*min-h-\[200px\][^"]*"/);
});

test("event export skips cancelled or stale saves, reports real outcomes and releases its lock", async () => {
  const makeRun = (overrides = {}) => {
    const calls = { save: 0, paths: [], exported: [], errors: [], exporting: [] };
    const run = {
      lock: { current: false },
      isCurrent: () => true,
      save: async () => {
        calls.save += 1;
        return "/tmp/omnirec-events.csv";
      },
      exportEvents: async (path) => {
        calls.paths.push(path);
        return { total: 3, written: 3 };
      },
      setExporting: (value) => calls.exporting.push(value),
      onExported: (result) => calls.exported.push(result),
      onError: (error) => calls.errors.push(error),
      ...overrides,
    };
    return { run, calls };
  };

  const normal = makeRun();
  await runEventSearchExport(normal.run);
  assert.deepEqual(normal.calls.paths, ["/tmp/omnirec-events.csv"]);
  assert.deepEqual(normal.calls.exported, [{ total: 3, written: 3 }]);
  assert.deepEqual(normal.calls.exporting, [true, false]);
  assert.equal(normal.run.lock.current, false);

  const cancelled = makeRun({ save: async () => null });
  await runEventSearchExport(cancelled.run);
  assert.equal(cancelled.calls.paths.length, 0, "cancelled save dialog must not export");
  assert.equal(cancelled.calls.exported.length, 0, "cancelled save dialog must not report success");
  assert.equal(cancelled.calls.errors.length, 0);
  assert.equal(cancelled.run.lock.current, false);
  assert.deepEqual(cancelled.calls.exporting, [true, false]);

  let current = true;
  const stale = makeRun({
    isCurrent: () => current,
    save: async () => {
      current = false;
      return "/tmp/omnirec-events.csv";
    },
  });
  await runEventSearchExport(stale.run);
  assert.equal(stale.calls.paths.length, 0, "conditions changed while saving must not export");
  assert.equal(stale.calls.exported.length, 0);
  assert.equal(stale.run.lock.current, false);

  const failure = new Error("disk full");
  const failed = makeRun({ exportEvents: async () => { throw failure; } });
  await runEventSearchExport(failed.run);
  assert.deepEqual(failed.calls.errors, [failure]);
  assert.equal(failed.calls.exported.length, 0);
  assert.equal(failed.run.lock.current, false);
  assert.deepEqual(failed.calls.exporting, [true, false]);

  const locked = makeRun({ lock: { current: true } });
  await runEventSearchExport(locked.run);
  assert.equal(locked.calls.save, 0);

  let finishSave;
  const pending = makeRun({
    save: () => new Promise((resolve) => { finishSave = () => resolve("/tmp/omnirec-events.csv"); }),
  });
  const firstExport = runEventSearchExport(pending.run);
  await runEventSearchExport(pending.run);
  assert.equal(pending.calls.exporting[0], true);
  finishSave();
  await firstExport;
  assert.equal(pending.calls.paths.length, 1, "double click exports once");
  assert.deepEqual(pending.calls.exporting, [true, false]);

  assert.match(searchDialog, /runEventSearchExport\(/);
  assert.match(
    searchDialog,
    /taskEventsExport\(\s*path,\s*query,\s*onlyFailed,\s*activePlatform,\s*i18n\.resolvedLanguage \?\? i18n\.language,?\s*\)/,
  );
  assert.doesNotMatch(
    searchDialog,
    /taskEventsExport\(path, query, onlyFailed, activePlatform, i18n\.language\)/,
  );
  assert.match(searchDialog, /taskEventSearch\(query, onlyFailed, activePlatform\)/);
  assert.match(searchDialog, /exported\.total > exported\.written/);
});

test("detail header clamps long live title and status detail while keeping full values usable", () => {
  assert.equal((drawer.match(/\bline-clamp-2\b/g) ?? []).length, 8);
  assert.equal((drawer.match(/title=\{[a-zA-Z]+\.diagnostic\}/g) ?? []).length, 6);
  for (const fullValue of ["title={run.room.title}", "title={status.detail}", "title={hostLabel}"]) {
    assert.ok(drawer.includes(fullValue), `header keeps full accessible value ${fullValue}`);
  }
  // 复制诊断位于标题上方首行，标题区独占整行宽度，避免挤占长主播名/标题。
  const headerStart = drawer.indexOf('role="dialog"');
  const headerEnd = drawer.indexOf("{hasStatusStrip ?", headerStart);
  assert.ok(headerStart > 0 && headerEnd > headerStart);
  const header = drawer.slice(headerStart, headerEnd);
  const copyAt = header.indexOf("onClick={onCopy}");
  const titleAt = header.indexOf("<h2");
  assert.ok(copyAt > 0 && titleAt > copyAt, "copy diagnostics sits above the title block");
  assert.match(header, /\{runStateLabel\}/);
  // 固定头尾不参与压缩，正文独立滚动，小高度下仍能到达全部内容。
  assert.ok(drawer.includes("h-full max-h-full min-h-0"));
  assert.match(drawer, /className="flex shrink-0 items-start justify-between/);
  assert.match(drawer, /className="flex shrink-0 flex-wrap items-center gap-x-2/);
  assert.match(drawer, /className="flex shrink-0 flex-wrap items-center gap-2 border-t/);
  assert.match(drawer, /className="min-h-0 flex-1 overflow-auto/);
});

test("shared presentation and detail surfaces stay dot-free and keep dynamic locate/file paths", () => {
  for (const source of [presentation, drawer, searchDialog]) {
    assert.doesNotMatch(source, /•|::before|::after/);
  }
  const rail = presentation.slice(presentation.indexOf("export function StageRail"));
  assert.doesNotMatch(rail, /rounded-full|STAGE_DOT|stageDotTone/);
  assert.equal((presentation.match(/function StageRail\b/g) ?? []).length, 1);

  const roundedInDrawer = drawer.split("\n").filter((line) => line.includes("rounded-full"));
  assert.ok(roundedInDrawer.length > 0);
  for (const line of roundedInDrawer) {
    assert.match(line, /h-1|h-full/, `rounded-full only for progress bars: ${line.trim()}`);
  }
  assert.doesNotMatch(searchDialog, /rounded-full/);

  for (const name of ["ACTIVE_RUN_STATES", "STAGE_KEYS", "KIND_KEYS", "formatDuration", "formatClock", "formatBytes", "platformName", "TaskMessage", "TaskSpec", "Avatar", "StageRail"]) {
    assert.match(presentation, new RegExp(`export (?:const|function) ${name}\\b`));
  }
  assert.doesNotMatch(searchDialog, /"bilibili"|"douyu"|"douyin"|"huya"/);
  assert.match(searchDialog, /mergePlatformOptions\(platformIds\)/);
  assert.match(searchDialog, /acceptedPlatform\(initialPlatform, platformIds\)/);
  assert.match(searchDialog, /acceptedPlatform\(platform, platformIds\)/);
  assert.match(searchDialog, /platformName\(t, hit\.platform\)/);
  assert.doesNotMatch(searchDialog, /result\.hits\.filter/);
  // 定位只交给主页面：主页面找到关联场次后才收起弹窗，失败时保留搜索词与结果。
  const locateStart = searchDialog.indexOf("const locateHit");
  const locateEnd = searchDialog.indexOf("const phase", locateStart);
  assert.ok(locateStart > 0 && locateEnd > locateStart);
  const locateBlock = searchDialog.slice(locateStart, locateEnd);
  assert.match(locateBlock, /onLocate\(hit\);/);
  assert.doesNotMatch(locateBlock, /onOpenChange/);
  assert.match(searchDialog, /onOpenChange\(false\);\s*onOpenFiles\(hit\.roomId!\);/);
  // 选中具体平台时提示仍会包含未关联平台的事件（检索与导出同样适用）。
  assert.match(
    searchDialog,
    /activePlatform \? \([\s\S]{0,120}t\("taskDetail\.eventSearchUnplatformedHint"\)/,
  );
  assert.match(zh.taskDetail.eventSearchUnplatformedHint, /未关联平台/);
  assert.match(en.taskDetail.eventSearchUnplatformedHint, /no linked platform/i);
  assert.doesNotMatch(en.taskDetail.eventSearchUnplatformedHint, CJK);
});

test("task page closes event search only after locating a loaded session", () => {
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  const start = tasksPage.indexOf("const locateHit = useCallback");
  const end = tasksPage.indexOf("const acquireActionLock", start);
  assert.ok(start > 0 && end > start);
  const body = tasksPage.slice(start, end);
  const missing = body.indexOf("if (!run)");
  assert.ok(missing > 0);
  assert.match(body.slice(missing, body.indexOf("return;", missing)), /setSearchOpen\(true\)/);
  const selectedAt = body.indexOf("setSelectedId(run.id)");
  const closedAt = body.indexOf("setSearchOpen(false)");
  assert.ok(selectedAt > 0 && closedAt > selectedAt, "search closes only after the run is located");
});

test("detail truthfulness keeps stale/missing states, queue time, progress and result-summary provenance", () => {
  assert.equal(isRecordingSnapshotMissing({ runState: "recording", runStage: "recording", hasRecording: false }), true);
  assert.equal(isRecordingSnapshotMissing({ runState: "recording", runStage: "starting", hasRecording: false }), false);
  assert.equal(isRecordingSnapshotMissing({ runState: "recording", runStage: "recording", hasRecording: true }), false);
  assert.equal(isRecordingSnapshotMissing({ runState: "finalizing", runStage: "finalizing", hasRecording: false }), false);

  assert.equal(knownProgressPercent(0), null);
  assert.equal(knownProgressPercent(0.4), null);
  assert.equal(knownProgressPercent(-5), null);
  assert.equal(knownProgressPercent(Number.NaN), null);
  assert.equal(knownProgressPercent(42.6), 43);
  assert.equal(knownProgressPercent(180), 100);
  assert.equal(validQueuedAt(0), null);
  assert.equal(validQueuedAt(Number.NaN), null);
  assert.equal(validQueuedAt(1700000000), 1700000000);

  assert.equal(detailTimelineSource({ activeRun: false, eventsCount: 0, loading: false, error: false, summaryCount: 2 }), "resultSummary");
  assert.equal(detailTimelineSource({ activeRun: true, eventsCount: 0, loading: false, error: false, summaryCount: 2 }), "empty");
  assert.equal(detailTimelineSource({ activeRun: false, eventsCount: 3, loading: false, error: false, summaryCount: 2 }), "events");
  assert.equal(detailTimelineSource({ activeRun: false, eventsCount: 0, loading: true, error: false, summaryCount: 2 }), "empty");
  assert.equal(detailTimelineSource({ activeRun: false, eventsCount: 2, loading: false, error: true, summaryCount: 2 }), "events");

  assert.match(drawer, /data-result-summary=\{usingResultEvents \? "true" : undefined\}/);
  assert.match(drawer, /!usingResultEvents && initialEventId != null/);
  assert.match(drawer, /t\("taskDetail\.resultSummarySource"\)/);
  assert.match(drawer, /t\("taskDetail\.timelinePartialError"\)/);
  assert.match(drawer, /t\("taskDetail\.recordingSnapshotMissing"\)/);
  assert.match(drawer, /t\("taskDetail\.queuedTimeUnknown"\)/);
  assert.match(drawer, /t\("taskDetail\.progressUnknown"\)/);
  assert.match(drawer, /knownProgressPercent\(task\.percent\)/);
  assert.match(drawer, /knownProgressPercent\(stage\.percent\)/);
  assert.match(drawer, /validQueuedAt\(task\.queuedAt\)/);
  assert.match(drawer, /validQueuedAt\(queuedRunTask\?\.queuedAt\)/);
  assert.match(drawer, /isRecordingSnapshotMissing\(\{/);
  assert.doesNotMatch(drawer, /queuedAt\s*\?\?\s*task\.startedAt/);
  assert.doesNotMatch(drawer, /task\.percent\s*\|\|\s*0/);
  assert.doesNotMatch(drawer, /events\.length.*timelineFromResult|resultTimeline.*timelineLoaded/);
  assert.doesNotMatch(searchDialog, /resultTimeline|data-result-summary|timelineFromResult/);
});

test("overview file path uses the matching recording snapshot or a confirmed historical commit path only", () => {
  const stages = (commit) => [
    { key: "record", state: "failed", detail: "/tmp/wrong-stage.mp4" },
    { key: "post", state: "done", detail: "source" },
    commit,
    { key: "burn", state: "done", detail: "/tmp/burn-output.mp4" },
  ];
  const live = "/var/folders/omnirec/[2026 12-23][主播][标题].flv";
  const committed = "/var/folders/omnirec/recording.mp4";

  // 录制中只认对应实时快照，即使 commit 阶段残留了其它路径。
  assert.deepEqual(
    detailFilePath({
      recording: { filePath: live },
      stages: stages({ key: "commit", state: "done", detail: committed }),
      clipCount: 1,
    }),
    { path: live, source: "recording", representative: false },
  );
  assert.equal(
    detailFilePath({
      recording: { filePath: "失败说明：未写入" },
      stages: stages({ key: "commit", state: "done", detail: committed }),
      clipCount: 1,
    }),
    null,
    "snapshot exists but is not a path: do not fall through to another stage",
  );

  // 真实录制停止后快照为空，已入库历史从 confirmed commit 阶段恢复文件路径。
  assert.deepEqual(
    detailFilePath({
      recording: null,
      stages: stages({ key: "commit", state: "done", detail: committed }),
      clipCount: 1,
    }),
    { path: committed, source: "commit", representative: false },
  );
  assert.deepEqual(
    detailFilePath({
      recording: undefined,
      stages: stages({ key: "commit", state: "partial", detail: "C:\\OmniRec\\clip.mp4" }),
      clipCount: 1,
    }),
    { path: "C:\\OmniRec\\clip.mp4", source: "commit", representative: false },
  );
  assert.deepEqual(
    detailFilePath({
      recording: null,
      stages: stages({ key: "commit", state: "done", detail: "\\\\nas\\share\\OmniRec\\clip.mp4" }),
      clipCount: 1,
    }),
    { path: "\\\\nas\\share\\OmniRec\\clip.mp4", source: "commit", representative: false },
  );
  assert.deepEqual(
    detailFilePath({
      recording: null,
      stages: stages({ key: "commit", state: "done", detail: "D:/OmniRec/clip.flv" }),
      clipCount: 1,
    }),
    { path: "D:/OmniRec/clip.flv", source: "commit", representative: false },
  );

  // 多段录制的 commit detail 只是代表片段，不能当作全部片段路径。
  assert.deepEqual(
    detailFilePath({
      recording: null,
      stages: stages({ key: "commit", state: "done", detail: committed }),
      clipCount: 3,
    }),
    { path: committed, source: "commit", representative: true },
  );

  // 只接受确定的 commit 阶段与文件路径；错误、说明、URL、相对路径、非 commit 阶段一律不用。
  for (const state of ["pending", "active", "failed", "skipped"]) {
    assert.equal(
      detailFilePath({
        recording: null,
        stages: stages({ key: "commit", state, detail: committed }),
        clipCount: 1,
      }),
      null,
      `commit state ${state} is not confirmed`,
    );
  }
  for (const detail of [
    null,
    "",
    "写入失败：磁盘已满",
    "failed to open /tmp/a.flv",
    "/tmp/a.flv: Permission denied",
    "/tmp/a.flv\nstack trace",
    "failed.mp4",
    "recordings/a.flv",
    "https://cdn.example.test/live.flv",
    "/tmp/",
    "/tmp/folder",
  ]) {
    assert.equal(
      detailFilePath({
        recording: null,
        stages: stages({ key: "commit", state: "done", detail }),
        clipCount: 1,
      }),
      null,
      `reject non-path commit detail ${JSON.stringify(detail)}`,
    );
  }
  assert.equal(
    detailFilePath({
      recording: null,
      stages: [{ key: "burn", state: "done", detail: committed }],
      clipCount: 1,
    }),
    null,
    "other stages keep their own error/output semantics and cannot populate the recording file path",
  );
  assert.equal(detailFilePath({ recording: null, stages: [], clipCount: 1 }), null);

  // 概览仅通过该解析结果渲染路径，保持文件入口与数据保护文案不变。
  assert.match(drawer, /detailFilePath\(\{\s*recording,\s*stages: run\.stages,\s*clipCount: detailClips\.length,\s*\}\)/);
  assert.match(drawer, /detailFile\.source === "recording"/);
  assert.match(drawer, /detailFile\.representative/);
  assert.match(drawer, /t\("taskDetail\.currentFile"\)/);
  assert.match(drawer, /t\("taskDetail\.committedFile"\)/);
  assert.match(drawer, /t\("taskDetail\.representativeFile"\)/);
  assert.match(drawer, /t\("taskDetail\.representativeFileHint"\)/);
  assert.match(drawer, /t\("taskDetail\.filePathUnavailable"\)/);
  assert.doesNotMatch(drawer, /\{recording\?\.filePath \?/);
  assert.match(drawer, /select-text break-all font-mono/);
  assert.match(drawer, /\{canOpenFiles \?[\s\S]{0,180}onClick=\{onOpenFiles\}/);
  assert.match(drawer, /t\("taskDetail\.diagnosticsPrivacy"\)/);
  assert.match(zh.taskDetail.representativeFile, /代表文件/);
  assert.doesNotMatch(en.taskDetail.representativeFile, CJK);
});

test("detail primary time and context start suppress duplicate start rows without inventing values", () => {
  const sameStart = detailPrimaryTime({
    runStage: "recording",
    runStartedAt: 1000,
    runEndedAt: null,
    recordingStartedAt: 1000,
  });
  assert.deepEqual(sameStart, {
    kind: "recordingStart",
    labelKey: "monitor.timeRecordingStart",
    value: 1000,
  });
  assert.equal(
    detailContextStart({
      runStage: "recording",
      primaryKind: sameStart.kind,
      primaryValue: sameStart.value,
      runStartedAt: 1000,
    }),
    null,
    "开录时间与任务开始相同就不再重复一行开始",
  );

  // 任务创建/排队早于实际开录时，上下文仍能补充真实的任务开始时间。
  assert.deepEqual(
    detailContextStart({
      runStage: "recording",
      primaryKind: "recordingStart",
      primaryValue: 1200,
      runStartedAt: 900,
    }),
    { labelKey: "taskDetail.taskStarted", value: 900 },
  );

  const ended = detailPrimaryTime({
    runStage: "done",
    runStartedAt: 1000,
    runEndedAt: 2000,
    recordingStartedAt: null,
  });
  assert.deepEqual(ended, { kind: "ended", labelKey: "tasks.detailEnded", value: 2000 });
  assert.deepEqual(
    detailContextStart({
      runStage: "done",
      primaryKind: ended.kind,
      primaryValue: ended.value,
      runStartedAt: 1000,
    }),
    { labelKey: "tasks.detailStarted", value: 1000 },
  );

  const running = detailPrimaryTime({
    runStage: "converting",
    runStartedAt: 1000,
    runEndedAt: null,
    active: true,
  });
  assert.deepEqual(running, { kind: "started", labelKey: "tasks.detailStarted", value: 1000 });
  assert.equal(
    detailContextStart({
      runStage: "converting",
      primaryKind: running.kind,
      primaryValue: running.value,
      runStartedAt: 1000,
    }),
    null,
    "顶部已经显示开始时间",
  );

  // 活动场次（后处理/收尾/排队）带着旧 endedAt（最近完成子任务或片段时间）时，
  // 顶部仍显示开始时间，不能把旧结束时间当成整场结束。
  for (const [runStage, runState] of [
    ["converting", "running"],
    ["finalizing", "finalizing"],
    ["queued", "queued"],
  ]) {
    const active = detailPrimaryTime({
      runStage,
      runState,
      runStartedAt: 1000,
      runEndedAt: 2000,
      recordingStartedAt: null,
      active: true,
    });
    assert.deepEqual(
      active,
      { kind: "started", labelKey: "tasks.detailStarted", value: 1000 },
      `${runState} stays active despite stale endedAt`,
    );
    assert.equal(
      detailContextStart({
        runStage,
        primaryKind: active.kind,
        primaryValue: active.value,
        runStartedAt: 1000,
      }),
      null,
      "活动场次顶部已显示开始时间，不再重复",
    );
  }
  // 活动录制仍有实时快照时优先开录时间，旧 endedAt 不参与。
  assert.deepEqual(
    detailPrimaryTime({
      runStage: "recording",
      runStartedAt: 900,
      runEndedAt: 2000,
      recordingStartedAt: 1200,
      active: true,
    }),
    { kind: "recordingStart", labelKey: "monitor.timeRecordingStart", value: 1200 },
  );
  // 活动场次缺少开始时间时也不回退到旧 endedAt。
  assert.deepEqual(
    detailPrimaryTime({
      runStage: "finalizing",
      runStartedAt: null,
      runEndedAt: 2000,
      active: true,
    }),
    { kind: "none", labelKey: "tasks.detailStarted", value: null },
  );

  const starting = detailPrimaryTime({
    runStage: "starting",
    runStartedAt: 1000,
    runEndedAt: 2000,
    recordingStartedAt: 1000,
    active: true,
  });
  assert.deepEqual(starting, { kind: "none", labelKey: "tasks.detailStarted", value: null });
  assert.equal(
    detailContextStart({
      runStage: "starting",
      primaryKind: starting.kind,
      primaryValue: starting.value,
      runStartedAt: 1000,
    }),
    null,
  );

  for (const invalid of [0, -1, Number.NaN, Number.POSITIVE_INFINITY, null, undefined]) {
    assert.equal(
      detailPrimaryTime({ runStage: "done", runStartedAt: invalid, runEndedAt: invalid }).value,
      null,
    );
    assert.equal(
      detailContextStart({
        runStage: "done",
        primaryKind: "ended",
        primaryValue: 2000,
        runStartedAt: invalid,
      }),
      null,
    );
  }
  assert.equal(
    recordingFieldsMissingKey({ runState: "recording", runStage: "recording" }),
    "taskDetail.recordingFieldsPending",
  );
  assert.equal(
    recordingFieldsMissingKey({ runState: "recording", runStage: "starting" }),
    "taskDetail.recordingFieldsPending",
  );
  for (const input of [
    { runState: "queued", runStage: "queued" },
    { runState: "running", runStage: "converting" },
    { runState: "finalizing", runStage: "finalizing" },
    { runState: "done", runStage: "done" },
    { runState: "failed", runStage: "failed" },
  ]) {
    assert.equal(recordingFieldsMissingKey(input), "taskDetail.recordingFieldsMissing");
  }

  // 等待网络/修复或重连时等待优先：压掉带“正在录制”的 lower/higher/deferred 提示，
  // 但保留不声称正在写入的替代线路信息；非等待时四类状态都保留。
  for (const state of ["lower", "higher", "deferred"]) {
    assert.equal(qualityStateNoticeKey(state, true), null);
    assert.equal(qualityStateNoticeKey(state, false), `monitor.qualityState.${state}`);
  }
  assert.equal(qualityStateNoticeKey("alternate", true), "monitor.qualityState.alternate");
  assert.equal(qualityStateNoticeKey("alternate", false), "monitor.qualityState.alternate");
  assert.equal(qualityStateNoticeKey("lower", false), "monitor.qualityState.lower");
  assert.equal(qualityStateNoticeKey(null, false), null);
  assert.equal(qualityStateNoticeKey("unknown", false), null);

  assert.equal(recordingWaiting(null), false);
  assert.equal(recordingWaiting({ phase: "recording", waitingReason: null, deadlineMs: null }), false);
  assert.equal(
    recordingWaiting({ phase: "waiting_network", waitingReason: "network", deadlineMs: null }),
    true,
  );
  assert.equal(
    recordingWaiting({ phase: "waiting_repair", waitingReason: "repair", deadlineMs: null }),
    true,
  );
  assert.equal(recordingWaiting({ phase: "reconnecting", waitingReason: null, deadlineMs: null }), true);
  assert.equal(
    recordingWaiting({ phase: "recording", waitingReason: null, deadlineMs: 1800 }),
    true,
  );
});

test("recording quality state trusts only confirmed backend values", () => {
  assert.equal(recordingQualityState({ qualityState: "lower" }), "lower");
  assert.equal(recordingQualityState({ qualityState: " higher " }), "higher");
  assert.equal(recordingQualityState({ qualityState: "deferred" }), "deferred");
  assert.equal(recordingQualityState({ qualityState: "alternate" }), "alternate");
  for (const value of [null, undefined, "", "ok", "unknown", "reconnecting"]) {
    assert.equal(recordingQualityState({ qualityState: value }), null);
  }
  assert.equal(recordingQualityState(null), null);

  // 右侧详情与列表都只按真实 qualityState 展示降档/替代线路/升档受限，不按名称差异猜测。
  assert.match(drawer, /recordingQualityState\(recording\)/);
  assert.match(rows, /recordingQualityState\(recording\)/);
  for (const key of ["lower", "higher", "deferred", "alternate"]) {
    assert.ok(drawer.includes(`t("monitor.qualityState.${key}"`), `drawer explains ${key}`);
  }
  assert.match(drawer, /qualityStateNoticeKey\(qualityState, waiting\)/);
  assert.match(drawer, /if \(recording && qualityState && qualityNoticeKey\)/);
  assert.match(drawer, /recording && !waiting && qualityState === "lower"/);
  assert.match(drawer, /t\("tasks\.tagDowngraded"\)/);
  assert.match(rows, /recordingWaiting\(recording\)/);
  assert.match(rows, /recordingQualityState\(recording\)/);
});

test("historical and post-processing details compress missing recording fields into one clear note", () => {
  assert.match(drawer, /detailPrimaryTime\(\{[\s\S]{0,160}active: ACTIVE_RUN_STATES\.has\(run\.state\),/);
  assert.match(drawer, /detailContextStart\(\{/);
  assert.match(drawer, /t\(primaryTime\.labelKey\)/);
  assert.match(drawer, /const showRecordingFields = hasRecordingContext && recording != null;/);
  assert.match(drawer, /const showRecordingFieldsNote = hasRecordingContext && recording == null;/);
  assert.match(drawer, /recordingFieldsMissingKey\(\{ runState: run\.state, runStage: run\.stage \}\)/);
  assert.match(drawer, /const hasSpecCard = Boolean\(runSpec\);/);
  assert.match(drawer, /t\("taskDetail\.lineLabel"\)/);
  assert.match(drawer, /t\("taskDetail\.codecLabel"\)/);
  assert.match(drawer, /t\("taskDetail\.sourceFormatLabel"\)/);
  assert.match(drawer, /label=\{t\("tasks\.detailTargetQuality"\)\}/);
  assert.match(drawer, /recording \? t\("taskDetail\.filePathPending"\) : t\("taskDetail\.filePathUnavailable"\)/);
  assert.match(drawer, /title=\{detailFile\.path\}/);
  assert.match(drawer, /value=\{targetQualityLabel\}/);
  assert.match(drawer, /value=\{actualLineLabel\}/);
  assert.match(drawer, /value=\{actualCodecLabel\}/);
  assert.match(drawer, /value=\{actualFormatLabel\}/);
  // 无实时快照时只显示实际规格和一句缺失说明，不再为四个缺失字段各占一行。
  assert.match(
    drawer,
    /showRecordingFieldsNote \? \(\s*<p className="border-t border-line px-3 py-2 wrap-anywhere text-caption leading-4 text-faint">\s*\{recordingFieldsNote\}/,
  );
  assert.doesNotMatch(drawer, /detailMissingFieldKey|detailMissingRecordingFieldKey/);
  // 合并成片不展示录制专属的目标画质/线路/编码行。
  assert.match(drawer, /!isMergeOutput &&/);
  // 排队任务在详情内保留与列表一致的等待类型与原因。
  assert.match(drawer, /t\("tasks\.waitingKind", \{ kind: queuedKind \}\)/);
  assert.match(drawer, /localizedTaskText\(t, language, queuedRunTask\.message\)/);
  assert.match(drawer, /taskDetailLabel\(t, language, queuedRunTask\)/);
  for (const key of [
    "lineLabel",
    "codecLabel",
    "sourceFormatLabel",
    "taskStarted",
    "recordingFieldsPending",
    "recordingFieldsMissing",
    "filePathPending",
  ]) {
    assert.equal(typeof zh.taskDetail[key], "string", `zh taskDetail.${key}`);
    assert.equal(typeof en.taskDetail[key], "string", `en taskDetail.${key}`);
    assert.doesNotMatch(en.taskDetail[key], CJK, `en taskDetail.${key} leaks CJK`);
  }
  assert.equal("notRecorded" in zh.taskDetail, false);
  assert.match(zh.taskDetail.recordingFieldsMissing, /未记录/);
  assert.match(en.taskDetail.recordingFieldsMissing, /not recorded/i);
  assert.match(zh.taskDetail.recordingFieldsPending, /待确认/);
  assert.match(en.taskDetail.recordingFieldsPending, /pending/i);
  assert.equal(zh.taskDetail.filePathPending.includes("录制文件"), true);
});

test("detail tabs, rail, timeline and long values stay aligned without clipping or spurious scrollbars", () => {
  const css = read("../src/features/tasks/tasksPage.css");
  assert.match(drawer, /className="tasks-detail-tabs"/);
  assert.doesNotMatch(drawer, /aria-label=\{t\("taskDetail\.tabsLabel"\)\}[\s\S]{0,120}overflow-x-auto/);
  assert.match(css, /\.tasks-detail-tabs \{[\s\S]*?overflow-x: auto;[\s\S]*?overflow-y: hidden;[\s\S]*?scrollbar-width: none;/);
  assert.match(css, /\.tasks-detail-tabs::-webkit-scrollbar \{\s*display: none;/);
  assert.match(drawer, /overflow-auto overflow-x-hidden overscroll-contain/);
  // 长英文/无空格字符串在阶段轨道、时间线、事件消息和诊断文本内换行。
  assert.match(presentation, /flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1\.5/);
  assert.match(presentation, /const stateText = activeRecord \? status\.label : stateLabel\(t, stage\.state\)/);
  assert.match(presentation, /pending \? <span className="sr-only">\{stateText\}<\/span> : null/);
  assert.doesNotMatch(presentation.slice(presentation.indexOf("export function StageRail")), /whitespace-nowrap/);
  assert.match(drawer, /wrap-anywhere text-right text-meta tabular-nums text-faint/);
  assert.match(drawer, /min-w-0 wrap-anywhere text-caption font-medium/);
  assert.match(drawer, /whitespace-pre-wrap break-words wrap-anywhere rounded-panel/);
  assert.match(presentation, /export function TaskMessage[\s\S]*?wrap-anywhere/);
  assert.match(searchDialog, /whitespace-pre-line break-words wrap-anywhere text-caption leading-5/);
  assert.match(searchDialog, /title=\{hit\.runId \?\? hit\.taskId \?\? undefined\}/);
  // 截断的头部状态、平台/房间、标签页与诊断任务标题都有完整 title（不包含敏感信息）。
  assert.match(drawer, /title=\{runStateLabel\}/);
  assert.match(drawer, /title=\{platformLine\}/);
  assert.match(drawer, /title=\{tabLabel\}/);
  assert.match(drawer, /title=\{hostLabel\}/);
  assert.match(drawer, /title=\{status\.detail\}/);
  assert.match(drawer, /title=\{task\.title\}/);
  assert.match(drawer, /title=\{qualityStateNotice\}/);
  // 不可滚动的抽屉顶部提示限制为两行，完整文案仍可通过 title 与读屏获取。
  assert.match(css, /\.tasks-detail-status-note \{\s*display: -webkit-box;\s*overflow: hidden;\s*overflow-wrap: anywhere;\s*-webkit-box-orient: vertical;\s*-webkit-line-clamp: 2;/);
  assert.match(drawer, /tasks-detail-status-note/);
  assert.match(drawer, /tasks-detail-status-note[\s\S]{0,260}title=\{qualityStateNotice\}/);
});

test("taskDetail copy exists in both locales and all referenced keys resolve", () => {
  assert.ok(zh.taskDetail && en.taskDetail);
  assert.deepEqual(
    Object.keys(zh.taskDetail).sort(),
    Object.keys(en.taskDetail).sort(),
    "taskDetail key parity",
  );
  for (const [key, value] of Object.entries(zh.taskDetail)) {
    assert.equal(typeof value, "string", `taskDetail.${key}`);
    assert.ok(value.trim().length > 0, `zh taskDetail.${key} is empty`);
    assert.equal(typeof en.taskDetail[key], "string", `en taskDetail.${key}`);
    assert.ok(en.taskDetail[key].trim().length > 0, `en taskDetail.${key} is empty`);
    assert.doesNotMatch(en.taskDetail[key], CJK, `en taskDetail.${key} leaks Chinese`);
  }
  const zhKeys = flattenKeys(zh);
  const enKeys = flattenKeys(en);
  for (const [file, source] of [
    ["src/features/tasks/TaskPresentation.tsx", presentation],
    ["src/features/tasks/TaskDetailDrawer.tsx", drawer],
    ["src/features/tasks/TaskEventSearchDialog.tsx", searchDialog],
  ]) {
    for (const key of translationKeys(file, source)) {
      if (!key.startsWith("taskDetail.")) continue;
      assert.ok(zhKeys.has(key), `zh missing ${key}`);
      assert.ok(enKeys.has(key), `en missing ${key}`);
    }
  }
});

test("retry eligibility honors per-session postRetryEligible, active gates, merge exclusion and real failures only", () => {
  const task = (overrides = {}) => ({
    id: "task-1",
    kind: "post",
    title: "后处理",
    detail: null,
    state: "failed",
    stage: "failed",
    percent: 100,
    message: null,
    sessionId: "sess-1",
    roomId: "room-1",
    startedAt: 100,
    finishedAt: 200,
    clipIndex: 1,
    clipCount: 2,
    queue: "auto",
    queuedAt: null,
    ...overrides,
  });
  const run = (overrides = {}) => ({
    id: "session:sess-1",
    state: "failed",
    bytes: 1024,
    finalizeRetryReady: false,
    tasks: [task()],
    ...overrides,
  });

  // 旧数据缺少 postRetryEligible 时沿用 run.bytes > 0 兼容规则。
  assert.equal(retryableTaskAllowed(run({ bytes: 1024 }), task()), true);
  assert.equal(retryableTaskAllowed(run({ bytes: 0 }), task()), false);
  assert.equal(retryableTaskAllowed(run({ bytes: 1024 }), task({ kind: "remux" })), true);

  // 后端明确 false 时严格拒绝，即使全组仍有其他片段的字节；明确 true 时按精确 session 放行。
  const zeroClipRun = run({
    bytes: 100 * 1024 * 1024,
    tasks: [
      task({ id: "clip-empty", kind: "post", postRetryEligible: false }),
      task({
        id: "clip-valid",
        kind: "post",
        sessionId: "sess-2",
        clipIndex: 2,
        postRetryEligible: true,
      }),
    ],
  });
  assert.equal(retryableTaskAllowed(zeroClipRun, zeroClipRun.tasks[0]), false);
  assert.equal(retryableTaskAllowed(zeroClipRun, zeroClipRun.tasks[1]), true);
  assert.equal(
    retryableFailedTask(zeroClipRun)?.id,
    "clip-valid",
    "non-representative empty clip must not shadow the valid retryable clip",
  );
  assert.deepEqual(
    retryableFailedTasks(zeroClipRun).map((item) => item.id),
    ["clip-valid"],
  );
  assert.equal(
    retryableTaskAllowed(run({ bytes: 0 }), task({ postRetryEligible: true })),
    true,
    "backend-confirmed eligible clip is trusted even if legacy group bytes are missing",
  );
  assert.equal(
    retryableTaskAllowed(run({ bytes: 1024 }), task({ kind: "remux", postRetryEligible: false })),
    false,
  );

  // merge 没有 postRetry 路径：即使有 sessionId 与全组字节也拒绝；活动取消仍独立保留。
  const mergeRun = run({
    bytes: 2048,
    tasks: [task({ id: "merge-1", kind: "merge", sessionId: "merge:sess-1" })],
  });
  assert.equal(retryableTaskAllowed(mergeRun, mergeRun.tasks[0]), false);
  assert.equal(retryableFailedTask(mergeRun), undefined);
  assert.equal(retryableFailedTasks(mergeRun).length, 0);

  // burn 与 finalize 保持各自规则。
  assert.equal(
    retryableTaskAllowed(run({ bytes: 0 }), task({ kind: "burn", sessionId: "sess-1" })),
    true,
  );
  const finalizeRun = run({
    finalizeRetryReady: true,
    tasks: [
      task({ id: "fin-old", kind: "finalize", startedAt: 100 }),
      task({ id: "fin-new", kind: "finalize", startedAt: 200 }),
    ],
  });
  assert.equal(retryableTaskAllowed(finalizeRun, finalizeRun.tasks[0]), false);
  assert.equal(retryableTaskAllowed(finalizeRun, finalizeRun.tasks[1]), true);
  assert.equal(retryableFailedFinalizeTask(finalizeRun)?.id, "fin-new");
  assert.equal(
    retryableTaskAllowed({ ...finalizeRun, finalizeRetryReady: false }, finalizeRun.tasks[1]),
    false,
  );

  // 活动场次不重试；用户取消不是失败；上次退出打断的后处理仍可重试。
  for (const state of ["recording", "running", "finalizing", "queued"]) {
    assert.equal(retryableTaskAllowed(run({ state, bytes: 1024 }), task()), false, state);
    assert.equal(retryableFailedTasks(run({ state })).length, 0, state);
  }
  assert.equal(isRetryableFailureState("failed"), true);
  assert.equal(isRetryableFailureState("interrupted"), true);
  assert.equal(isRetryableFailureState("cancelled"), false);
  assert.equal(isRetryableFailureState("done"), false);
  assert.equal(retryableTaskAllowed(run({ bytes: 1024 }), task({ state: "cancelled" })), false);
  assert.equal(retryableTaskAllowed(run({ bytes: 1024 }), task({ state: "done" })), false);
  assert.equal(retryableTaskAllowed(run({ bytes: 1024 }), task({ state: "interrupted" })), true);

  // 同场多失败可分别按各自任务/片段列出，不被第一条不可恢复失败遮挡。
  const multiRun = run({
    bytes: 2048,
    tasks: [
      task({ id: "empty-post", kind: "post", postRetryEligible: false }),
      task({ id: "post-2", kind: "post", sessionId: "sess-2", clipIndex: 2, postRetryEligible: true }),
      task({ id: "burn-1", kind: "burn", sessionId: "sess-1" }),
      task({ id: "merge-x", kind: "merge", sessionId: "merge:x" }),
      task({ id: "record-x", kind: "record", sessionId: "sess-1" }),
    ],
  });
  assert.deepEqual(
    retryableFailedTasks(multiRun).map((item) => item.id),
    ["post-2", "burn-1"],
  );
  assert.equal(retryableFailedTask(multiRun)?.id, "post-2");

  // 命令分类与文案键一致；merge 不归入任何 postRetry 命令。
  assert.equal(retryActionKindOf({ kind: "post" }), "post");
  assert.equal(retryActionKindOf({ kind: "remux" }), "post");
  assert.equal(retryActionKindOf({ kind: "burn" }), "burn");
  assert.equal(retryActionKindOf({ kind: "finalize" }), "finalize");
  assert.equal(retryActionKindOf({ kind: "merge" }), null);
  assert.equal(retryActionKindOf({ kind: "danmaku" }), null);
  assert.equal(retryActionKindOf({ kind: "record" }), null);
  assert.equal(retryActionLabelKey({ kind: "post" }), "tasks.retry");
  assert.equal(retryActionLabelKey({ kind: "remux" }), "tasks.retry");
  assert.equal(retryActionLabelKey({ kind: "burn" }), "tasks.retryBurn");
  assert.equal(retryActionLabelKey({ kind: "finalize" }), "tasks.retryFinalize");
});

test("drawer exposes per-task retry for multiple failures, keeps single footer path and scopes busy/focus props", () => {
  assert.match(drawer, /const retryableTasks = retryableFailedTasks\(run\);/);
  assert.match(drawer, /const showRetrySection = retryableTasks\.length > 1 \|\| failedTaskCount > 1;/);
  assert.match(drawer, /showRetrySection && \(retryableTasks\.length > 0 \|\| nonRetryableFailedTasks\.length > 0\)/);
  assert.match(drawer, /retryableTasks\.map\(\(task\) =>/);
  assert.match(drawer, /aria-label=\{actionTitle\}/);
  assert.match(drawer, /const actionTitle = \[actionLabel, kindLabel, clip\]/);
  assert.match(drawer, /retryableTasks\.length > 0 && nonRetryableFailedTasks\.length === 0\s*\? t\("tasks\.detailRetryHeading"\)\s*: t\("taskDetail\.failureSummaryHeading"\)/);
  assert.match(drawer, /const taskRetryable = retryableTaskAllowed\(run, task\);/);
  assert.match(drawer, /const retryFooterLabel = \(task: TaskView\) => \{/);
  assert.match(drawer, /!showRetrySection && tab !== "diagnostics" && retryableTasks\.length === 1 && retryFinalizeTask/);
  assert.match(drawer, /!showRetrySection && tab !== "diagnostics" && retryableTasks\.length === 1 && retryTask/);
  assert.match(drawer, /const stopBusy = stale \|\| \(busyKeys \? busyKeys\.has\(`stop:\$\{run\.id\}`\) : busy\);/);
  assert.match(drawer, /isTaskCancelBusy\(cancelTask, busyKeys\)/);
  assert.match(drawer, /isTaskRetryBusy\(task, busyKeys\)/);
  assert.doesNotMatch(drawer, /restoreFocus|previousFocusRef|restoreFrame|previous\.focus/);
  assert.match(read("../src/features/tasks/TasksPage.tsx"), /createTaskFocusController\(/);
  assert.match(read("../src/features/tasks/TasksPage.tsx"), /busyKeys=\{busyKeys\}/);
  assert.match(read("../src/features/tasks/TasksPage.tsx"), /stale=\{stale\}/);
});

test("event search result count avoids English plural mismatch while keeping zh copy and parameter keys", () => {
  const format = (template, params) => {
    let text = template;
    for (const [key, value] of Object.entries(params)) {
      text = text.replaceAll(`{{${key}}}`, String(value));
    }
    return text;
  };
  assert.equal(zh.tasks.eventSearchCount, "共 {{total}} 条，显示最近 {{shown}} 条");
  assert.equal(en.tasks.eventSearchCount, "Events found {{total}} · Showing {{shown}}");
  assert.equal(format(zh.tasks.eventSearchCount, { total: 1, shown: 1 }), "共 1 条，显示最近 1 条");
  assert.equal(format(en.tasks.eventSearchCount, { total: 1, shown: 1 }), "Events found 1 · Showing 1");
  assert.equal(format(en.tasks.eventSearchCount, { total: 12, shown: 4 }), "Events found 12 · Showing 4");
  assert.doesNotMatch(en.tasks.eventSearchCount, /1 events|\{\{total\}\} events/i);
  assert.match(searchDialog, /t\("tasks\.eventSearchCount", \{ total: result\.total, shown: result\.hits\.length \}\)/);
});
