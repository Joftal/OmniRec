import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  ROOM_VIEWS_REFRESH_MS,
  canSettleRoomViewsRestore,
  centerNeedsFreshRoomViews,
  fetchIdleTaskPageData,
  shouldFetchRoomViews,
} from "../src/features/tasks/taskPolling.ts";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const baseCenter = (overrides = {}) => ({
  summary: { rooms: 4, live: 1, recording: 0, queued: 0, running: 0, failed: 0, incidents: 0 },
  platforms: [{ platform: "bilibili", recording: 0 }],
  running: [],
  ...overrides,
});

test("room view refresh decision keeps recording, visibility restore and manual refresh fresh while skipping idle duplicate polls", () => {
  const idleCenter = baseCenter();
  const recent = 10_000;
  const base = {
    kind: "poll",
    viewsLoaded: true,
    center: idleCenter,
    lastRoomsFetchAt: recent,
    now: recent + 2_000,
    visibilityRestored: false,
  };
  assert.equal(shouldFetchRoomViews(base), false, "idle poll within cadence skips duplicate roomsList");
  assert.equal(shouldFetchRoomViews({ ...base, now: recent + ROOM_VIEWS_REFRESH_MS }), true);
  assert.equal(shouldFetchRoomViews({ ...base, visibilityRestored: true }), true);
  assert.equal(shouldFetchRoomViews({ ...base, viewsLoaded: false }), true);
  assert.equal(shouldFetchRoomViews({ ...base, lastRoomsFetchAt: null }), true);
  for (const kind of ["initial", "refresh", "event", "more"]) {
    assert.equal(shouldFetchRoomViews({ ...base, kind }), true, `${kind} always refreshes room views`);
  }

  // 有任何录制活动（运行快照/录制任务、平台计数、汇总计数）都必须随轮询刷新房间录制快照。
  assert.equal(centerNeedsFreshRoomViews(idleCenter), false);
  assert.equal(centerNeedsFreshRoomViews(null), true);
  const recordingRun = baseCenter({
    running: [{ state: "recording", tasks: [] }],
  });
  assert.equal(centerNeedsFreshRoomViews(recordingRun), true);
  assert.equal(shouldFetchRoomViews({ ...base, center: recordingRun }), true);
  const startingRun = baseCenter({
    running: [{ state: "running", tasks: [{ kind: "record", state: "running" }] }],
  });
  assert.equal(shouldFetchRoomViews({ ...base, center: startingRun }), true);
  const platformRecording = baseCenter({ platforms: [{ platform: "douyu", recording: 2 }] });
  assert.equal(shouldFetchRoomViews({ ...base, center: platformRecording }), true);
  const summaryRecording = baseCenter({
    summary: { rooms: 4, live: 1, recording: 1, queued: 0, running: 0, failed: 0, incidents: 0 },
  });
  assert.equal(shouldFetchRoomViews({ ...base, center: summaryRecording }), true);
});

test("visibility restore marker is only settled by a snapshot started and finished in the current visible period", () => {
  const base = {
    startedVisible: true,
    startEpoch: 2,
    currentEpoch: 2,
    hiddenNow: false,
  };
  assert.equal(canSettleRoomViewsRestore(base), true);
  assert.equal(
    canSettleRoomViewsRestore({ ...base, startEpoch: 1, currentEpoch: 2 }),
    false,
    "request started before a hide must not clear the restore marker",
  );
  assert.equal(
    canSettleRoomViewsRestore({ ...base, startedVisible: false }),
    false,
    "request started while hidden cannot satisfy restore freshness",
  );
  assert.equal(
    canSettleRoomViewsRestore({ ...base, hiddenNow: true }),
    false,
    "completion while still hidden must keep the restore marker",
  );
});

test("task page wires conditional room reads, stale-request checks and visibility refresh", () => {
  const source = readFileSync(new URL("../src/features/tasks/TasksPage.tsx", import.meta.url), "utf8");
  assert.match(source, /from "\.\/taskPolling";/);
  assert.match(source, /if \(!mountedRef\.current\) return \{ ok: false, stale: true \};/);
  assert.match(source, /const roomsPrefetch = shouldFetchRoomViews\(\{/);
  assert.match(source, /roomsResult === "skipped"/);
  assert.match(source, /lastRoomsFetchAtRef\.current = Date\.now\(\);/);
  assert.match(
    source,
    /if \(document\.hidden\) \{\s*visibilityEpochRef\.current \+= 1;\s*roomsRestorePendingRef\.current = true;\s*\}/,
  );
  assert.match(
    source,
    /if \(!visible\) \{\s*visibilityEpochRef\.current \+= 1;\s*roomsRestorePendingRef\.current = true;\s*\}/,
  );
  const prefetchStart = source.indexOf("const roomsPrefetch = shouldFetchRoomViews");
  const prefetchEnd = source.indexOf("appliedLoadSeq.current = seq;", prefetchStart);
  const loadBody = source.slice(prefetchStart, prefetchEnd);
  assert.match(
    loadBody,
    /Promise\.allSettled\(\[\s*taskCenter\(limit\),\s*roomsList\(\),\s*autoMergeItems\(\),\s*\]\)/,
  );
  const idleStart = loadBody.indexOf("const idle = await fetchIdleTaskPageData({");
  assert.ok(idleStart > 0, "idle branch uses shared two-stage fetch helper");
  const idleBody = loadBody.slice(idleStart, loadBody.indexOf("if (!mountedRef.current || seq <= appliedLoadSeq.current)", idleStart));
  assert.match(idleBody, /fetchCenter: \(\) => taskCenter\(limit\),/);
  assert.match(idleBody, /fetchMerge: \(\) => autoMergeItems\(\),/);
  assert.match(idleBody, /fetchRooms: roomsList,/);
  assert.match(idleBody, /isMounted: \(\) => mountedRef\.current,/);
  assert.match(idleBody, /isStale: \(\) => seq <= appliedLoadSeq\.current,/);
  assert.match(idleBody, /isHidden: isWindowHidden,/);
  assert.match(idleBody, /shouldFetchRooms: \(freshCenter\) =>\s*shouldFetchRoomViews\(\{/);
  assert.match(loadBody, /if \(idle\.stale\) return \{ ok: false, stale: true \};/);
  // 隐藏前请求返回且当前已可见时保留恢复标记并排队单飞刷新；否则只清除对应周期标记。
  assert.match(
    source,
    /if \(\s*canSettleRoomViewsRestore\(\{\s*startedVisible,\s*startEpoch: visibilityEpochAtStart,\s*currentEpoch: visibilityEpochRef\.current,\s*hiddenNow: isWindowHidden\(\),\s*\}\)\s*\) \{\s*roomsRestorePendingRef\.current = false;/,
  );
  assert.match(
    source,
    /\} else if \(roomsRestorePendingRef\.current && !isWindowHidden\(\)\) \{\s*\/\/[^\n]*\n\s*\/\/[^\n]*\n\s*reloadForRestoredViewsRef\.current\?\.\(\);/,
  );
  assert.match(source, /reloadForRestoredViewsRef\.current = \(\) => \{\s*if \(!mountedRef\.current\) return;\s*void load\(undefined, "refresh"\);\s*\};/);
  // 录制活动期间或用户操作后的刷新仍会更新 viewsRef/views，不牺牲停录确认与房态。
  assert.match(source, /viewsRef\.current = nextViews;/);
  assert.match(source, /viewsUnavailableRef\.current = false;/);
});

test("idle two-stage fetch never appends roomsList after unmount/stale/hidden and preserves first-load helper", async () => {
  for (const scenario of ["unmounted", "stale"]) {
    const center = deferred();
    const merge = deferred();
    let roomCalls = 0;
    let mounted = scenario !== "unmounted";
    const stale = scenario === "stale";
    const pending = fetchIdleTaskPageData({
      fetchCenter: () => center.promise,
      fetchMerge: () => merge.promise,
      fetchRooms: async () => {
        roomCalls += 1;
        return [];
      },
      isMounted: () => mounted,
      isStale: () => stale,
      isHidden: () => false,
      shouldFetchRooms: () => true,
    });
    mounted = scenario !== "unmounted";
    center.resolve({ id: "center" });
    merge.resolve([]);
    const outcome = await pending;
    assert.deepEqual(outcome, { stale: true }, scenario);
    assert.equal(roomCalls, 0, `${scenario}: no secondary roomsList request after invalid load`);
  }

  // 等待期间变为隐藏：响应仍返回 stale=false/skipped，但不追加房间请求。
  const hiddenCenter = deferred();
  const hiddenMerge = deferred();
  let hiddenRoomCalls = 0;
  let hidden = false;
  const hiddenPending = fetchIdleTaskPageData({
    fetchCenter: () => hiddenCenter.promise,
    fetchMerge: () => hiddenMerge.promise,
    fetchRooms: async () => {
      hiddenRoomCalls += 1;
      return [];
    },
    isMounted: () => true,
    isStale: () => false,
    isHidden: () => hidden,
    shouldFetchRooms: () => true,
  });
  hidden = true;
  hiddenCenter.resolve({ id: "center" });
  hiddenMerge.resolve([]);
  const hiddenOutcome = await hiddenPending;
  assert.equal(hiddenOutcome.stale, false);
  assert.equal(hiddenOutcome.centerResult.status, "fulfilled");
  assert.equal(hiddenOutcome.roomsResult, "skipped");
  assert.equal(hiddenRoomCalls, 0);

  // 可见且需要时只发一次 roomsList，并保持 center/merge 的 settled 结果（含拒绝）。
  let visibleRoomCalls = 0;
  const visibleOutcome = await fetchIdleTaskPageData({
    fetchCenter: async () => {
      throw new Error("center down");
    },
    fetchMerge: async () => ["todo"],
    fetchRooms: async () => {
      visibleRoomCalls += 1;
      return [{ room: { id: "room-1" } }];
    },
    isMounted: () => true,
    isStale: () => false,
    isHidden: () => false,
    shouldFetchRooms: (freshCenter) => freshCenter === null,
  });
  assert.equal(visibleOutcome.stale, false);
  assert.equal(visibleOutcome.centerResult.status, "rejected");
  assert.equal(visibleOutcome.mergeResult.status, "fulfilled");
  assert.equal(visibleOutcome.mergeResult.value[0], "todo");
  assert.equal(visibleOutcome.roomsResult.status, "fulfilled");
  assert.equal(visibleRoomCalls, 1);

  // 首载（kind != poll）在 TaskPage 仍先并行读取 roomList，不受空闲分支优化影响。
  const source = readFileSync(new URL("../src/features/tasks/TasksPage.tsx", import.meta.url), "utf8");
  const prefetchBranch = source.slice(
    source.indexOf("if (roomsPrefetch) {"),
    source.indexOf("} else {", source.indexOf("if (roomsPrefetch) {")),
  );
  assert.match(
    prefetchBranch,
    /Promise\.allSettled\(\[\s*taskCenter\(limit\),\s*roomsList\(\),\s*autoMergeItems\(\),\s*\]\)/,
  );
});
