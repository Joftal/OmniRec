import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { translationKeys } from "./translation-keys.mjs";
import { retryableFailedTask, retryableFailedTasks } from "../src/features/tasks/taskDetail.ts";
import {
  DEFAULT_FILTERS,
  accountMetricDisplay,
  actionLockKey,
  allLocationRuns,
  attentionRunsOf,
  createDefaultSorts,
  fallbackPlatformLabel,
  filterAutoMergeTodos,
  filterIncidents,
  filterRuns,
  findIncidentRun,
  findRunForHit,
  findRunInCenter,
  createHistoryRevealGate,
  historyRevealScrollTop,
  historyRecordCount,
  historyWithAttention,
  incidentDetailText,
  incidentDisplayHeading,
  incidentRoomFromViews,
  incidentRoomMatches,
  incidentTitleText,
  incidentTypeKey,
  incompletePendingLabel,
  isActualRecordingRun,
  isAttentionOnlyRun,
  knownPlatformIds,
  monitorBackoffDetailKey,
  nextSort,
  normalizePlatformFilter,
  pickSeedTab,
  platformMetricSummary,
  prepareIncidentDisplays,
  queuedAtOf,
  queuedWaitSeconds,
  recentFailureCount,
  recordingIdentity,
  resetTaskListScroll,
  resolveIncidentRoom,
  retryRevealState,
  revealRouteForRun,
  roomFilterLabel,
  selectionAutoCloseReason,
  selectionAutoCloseReturnsPlatformFocus,
  runKinds,
  runMatchesKind,
  runResult,
  showRecordingsFilters,
  sortAutoMergeTodos,
  sortIncidents,
  sortRuns,
  summaryCounts,
  tabCounts,
  tabForRun,
  validateActionRequest,
  validQueuedAt,
} from "../src/features/tasks/taskListLogic.ts";

function makeRoom(overrides = {}) {
  return {
    id: "room-1",
    platform: "bilibili",
    roomKey: "21452505",
    hostName: "主播甲",
    title: "今晚一起看直播",
    avatarUrl: null,
    isLive: true,
    ...overrides,
  };
}

function makeTask(overrides = {}) {
  return {
    id: "task-1",
    kind: "post",
    title: "后处理",
    detail: null,
    state: "running",
    stage: "running",
    percent: 30,
    message: null,
    sessionId: "sess-1",
    roomId: "room-1",
    startedAt: 1000,
    finishedAt: null,
    clipIndex: null,
    clipCount: 0,
    queue: "auto",
    queuedAt: null,
    ...overrides,
  };
}

function makeRun(overrides = {}) {
  return {
    id: "session:sess-1",
    room: makeRoom(),
    mediaKind: "recording",
    state: "recording",
    stage: "recording",
    startedAt: 1000,
    endedAt: null,
    failedRecently: false,
    durationMs: 60_000,
    bytes: 1024,
    quality: "原画",
    videoWidth: 1920,
    videoHeight: 1080,
    specsMixed: false,
    outputMixedDimensions: null,
    clips: [],
    tasks: [makeTask({ kind: "record", state: "running", sessionId: "sess-1" })],
    stages: [],
    finalizeRetryReady: false,
    ...overrides,
  };
}

test("split retries bind the confirmation to the current session, group index and count", () => {
  const clip = (sessionId, clipIndex) => ({ sessionId, clipIndex, status: "finished", active: false });
  const task = (id, sessionId, clipIndex) => makeTask({
    id, sessionId, clipIndex, clipCount: 5, state: "failed", postRetryEligible: true,
  });
  const third = task("auto:b:0", "b", 3);
  const fifth = task("auto:b:2", "b2", 5);
  // 中间缺片且顺序与组内编号不同，不能按数组位置选择。
  const run = makeRun({
    id: "session:a",
    state: "partial",
    clips: [clip("a", 1), clip("b", 3), clip("b2", 5)],
    tasks: [third, fifth],
  });
  const request = {
    kind: "retry", runId: run.id, taskId: fifth.id, taskKind: "post",
    sessionId: "b2", clipIndex: 5, clipCount: 5,
  };
  assert.deepEqual(retryableFailedTasks(run), [third, fifth]);
  assert.equal(validateActionRequest(request, run, null), true);
  const wrongTarget = { ...fifth, sessionId: "b" };
  const mixed = { ...run, tasks: [wrongTarget, third] };
  assert.equal(retryableFailedTask(mixed), third);
  assert.deepEqual(retryableFailedTasks(mixed), [third]);
  assert.equal(validateActionRequest({ ...request, sessionId: "b" }, mixed, null), false);
  for (const clips of [
    [clip("b", 3)],
    [clip("b", 3), clip("b2", 5), clip("other", 5)],
    [clip("b", 3), clip("b2", 5), clip("b2", 4)],
    [clip("b", 3), { ...clip("b2", 5), active: true }],
    [],
  ]) {
    assert.equal(validateActionRequest(request, { ...run, clips }, null), false);
  }
  const shifted = {
    ...run, tasks: [{ ...fifth, clipCount: 6, clipIndex: 6 }],
    clips: [clip("a", 1), clip("b", 4), clip("b2", 6)],
  };
  assert.equal(validateActionRequest(request, shifted, null), false);
  assert.equal(validateActionRequest({ ...request, clipIndex: 6 }, shifted, null), false);
  assert.equal(validateActionRequest({ ...request, clipCount: 6 }, shifted, null), false);
  assert.equal(validateActionRequest({ ...request, clipIndex: 6, clipCount: 6 }, shifted, null), true);
  const active = { ...fifth, sessionId: "b", state: "queued" };
  const queued = { ...run, state: "queued", tasks: [active] };
  const cancel = { ...request, kind: "cancel", mode: "queue", sessionId: "b" };
  assert.equal(validateActionRequest(cancel, queued, null), true);
  assert.equal(validateActionRequest(cancel, {
    ...queued, tasks: [{ ...active, id: "auto:b:3" }],
  }, null), false);
});

function makeCenter(overrides = {}) {
  return {
    generatedAt: 2000,
    summary: {
      rooms: 4,
      live: 2,
      recording: 1,
      queued: 1,
      running: 2,
      failed: 1,
      incidents: 2,
    },
    platforms: [
      {
        platform: "bilibili",
        auth: "ok",
        rooms: 2,
        live: 1,
        recording: 1,
        paused: 0,
        batchRooms: 0,
        checking: false,
        backoff: false,
        lastCheckedAt: null,
        nextCheckInSecs: null,
        level: "ok",
        message: null,
        monitorEnabled: true,
        checkCount24h: 10,
        checkOk24h: 9,
        checkLatencyMs: 120,
        checkAlerts24h: 1,
        metricsSince: 1000,
        monitorOutcome: "ok",
        unconfirmedRoomIds: [],
        checkThrottled24h: 0,
        checkFailed24h: 0,
        checkRetry24h: 0,
        checkUnknown24h: 0,
      },
      {
        platform: "douyu",
        auth: "expired",
        rooms: 2,
        live: 1,
        recording: 0,
        paused: 0,
        batchRooms: 0,
        checking: false,
        backoff: false,
        lastCheckedAt: null,
        nextCheckInSecs: null,
        level: "warn",
        message: null,
        monitorEnabled: true,
        checkCount24h: 0,
        checkOk24h: 0,
        checkLatencyMs: null,
        checkAlerts24h: 0,
        metricsSince: null,
        monitorOutcome: "failed",
        unconfirmedRoomIds: ["room-2"],
        checkThrottled24h: 0,
        checkFailed24h: 1,
        checkRetry24h: 0,
        checkUnknown24h: 0,
      },
    ],
    system: { ffmpegOk: true, diskFreeBytes: 100, diskLow: false, mediaRoot: "/tmp/media" },
    running: [],
    queued: [],
    history: [],
    attentionRuns: [],
    historyHasMore: false,
    incidents: [],
    ...overrides,
  };
}

function makeIncident(overrides = {}) {
  return {
    id: "incident-1",
    code: "task_failed",
    severity: "error",
    scope: "task",
    platform: "bilibili",
    roomId: "room-1",
    taskId: "task-1",
    title: "后处理失败",
    detail: "转封装失败",
    at: 1900,
    action: "retry_post",
    ...overrides,
  };
}

function makeTodo(overrides = {}) {
  return {
    roomId: "room-1",
    platform: "bilibili",
    groupId: "group-1",
    title: "分片待合并",
    sessionIds: ["s1", "s2"],
    state: "confirm",
    message: null,
    outputWidth: 1920,
    outputHeight: 1080,
    mixedDimensions: false,
    ...overrides,
  };
}

test("global five-item summary keeps pending separate from recent 24h failures", () => {
  const center = makeCenter({
    running: [makeRun({ id: "session:a", state: "recording" })],
    history: [
      makeRun({ id: "session:old", state: "failed", failedRecently: true }),
      makeRun({ id: "session:done", state: "done", failedRecently: false }),
    ],
    incidents: [makeIncident({ id: "i1" }), makeIncident({ id: "i2", code: "login_expired" })],
  });
  const summary = summaryCounts(center, 3);
  assert.deepEqual(summary, {
    authOk: 1,
    connected: 2,
    rooms: 4,
    live: 2,
    recording: 1,
    pending: 5,
  });
  assert.equal(summary.pending, center.incidents.length + 3);
  assert.equal(summary.pending, 5, "history failures must not be added to pending");
  assert.equal(center.summary.failed, 1);
});

test("tab counts use run groups and exclude history failures from pending", () => {
  const center = makeCenter({
    running: [
      makeRun({ id: "session:a", state: "recording" }),
      makeRun({ id: "session:b", state: "running" }),
      makeRun({ id: "session:q", state: "queued" }),
    ],
    history: [
      makeRun({ id: "session:h1", state: "failed", failedRecently: true }),
      makeRun({ id: "session:h2", state: "done" }),
    ],
    incidents: [makeIncident()],
  });
  assert.deepEqual(tabCounts(center, 2), { running: 2, queued: 1, pending: 3, history: 2 });
});

test("platform filters only accept center platforms while unknown history stays searchable", () => {
  const center = makeCenter({
    running: [makeRun({ room: makeRoom({ platform: "huya", id: "r2" }) })],
    incidents: [makeIncident({ platform: "douyin" })],
  });
  assert.deepEqual(knownPlatformIds(center), ["bilibili", "douyu"]);
  assert.equal(normalizePlatformFilter("kuaishou", center), null);
  assert.equal(normalizePlatformFilter("huya", center), null);
  assert.equal(normalizePlatformFilter("douyin", center), null);
  assert.equal(normalizePlatformFilter("bilibili", center), "bilibili");
  assert.equal(normalizePlatformFilter(null, center), null);

  const legacyRun = makeRun({
    id: "session:legacy",
    room: makeRoom({ platform: "legacy_platform", id: "room-legacy", roomKey: "7788", hostName: "旧主播" }),
  });
  const platformLabel = (platform) => fallbackPlatformLabel(platform, undefined);
  assert.deepEqual(
    filterRuns([legacyRun], "history", DEFAULT_FILTERS, platformLabel).map((run) => run.id),
    ["session:legacy"],
  );
  assert.deepEqual(
    filterRuns(
      [legacyRun],
      "history",
      { ...DEFAULT_FILTERS, query: "legacy_platform" },
      platformLabel,
    ).map((run) => run.id),
    ["session:legacy"],
  );
  assert.equal(fallbackPlatformLabel("legacy_platform", "platformName.legacy_platform"), "legacy_platform");
  assert.equal(fallbackPlatformLabel("bilibili", "哔哩哔哩"), "哔哩哔哩");
  assert.equal(fallbackPlatformLabel(null, "—"), "—");
});

test("run filters combine platform, room, query and kind for active and queued lists", () => {
  const base = { ...DEFAULT_FILTERS, query: "主播甲" };
  const runA = makeRun({
    id: "session:a",
    room: makeRoom({ id: "room-a", platform: "bilibili", hostName: "主播甲", title: "A 标题" }),
    tasks: [makeTask({ kind: "record", state: "running" })],
  });
  const runB = makeRun({
    id: "session:b",
    room: makeRoom({ id: "room-b", platform: "douyu", hostName: "主播乙", title: "B 标题" }),
    tasks: [makeTask({ kind: "post", state: "queued", sessionId: "b" })],
  });
  const platformLabel = (id) => (id === "douyu" ? "斗鱼" : id === "bilibili" ? "哔哩哔哩" : id);
  assert.deepEqual(filterRuns([runA, runB], "running", base, platformLabel).map((r) => r.id), ["session:a"]);
  assert.deepEqual(
    filterRuns([runA, runB], "running", { ...DEFAULT_FILTERS, platform: "douyu", query: "斗鱼" }, platformLabel).map(
      (r) => r.id,
    ),
    ["session:b"],
  );
  assert.deepEqual(
    filterRuns([runA, runB], "queued", { ...DEFAULT_FILTERS, roomId: "room-b", kind: "post" }, platformLabel).map(
      (r) => r.id,
    ),
    ["session:b"],
  );
  assert.deepEqual(
    filterRuns([runA, runB], "queued", { ...DEFAULT_FILTERS, kind: "record" }, platformLabel).map((r) => r.id),
    [],
    "queued type filter uses the queued task kind",
  );
  assert.deepEqual(
    filterRuns([runA], "running", { ...DEFAULT_FILTERS, query: "21452505" }, platformLabel).map((r) => r.id),
    ["session:a"],
  );
});

test("history result filters distinguish success, partial, failed, cancelled and interrupted", () => {
  const history = [
    makeRun({ id: "done", state: "done" }),
    makeRun({ id: "partial", state: "partial", failedRecently: true }),
    makeRun({ id: "failed", state: "failed", failedRecently: true }),
    makeRun({ id: "cancelled", state: "cancelled" }),
    makeRun({ id: "interrupted", state: "interrupted" }),
    makeRun({ id: "old-failed", state: "failed", failedRecently: false }),
  ];
  const ids = (result) =>
    filterRuns(history, "history", { ...DEFAULT_FILTERS, result }, (id) => id).map((run) => run.id);
  assert.deepEqual(ids("all"), ["done", "partial", "failed", "cancelled", "interrupted", "old-failed"]);
  assert.deepEqual(ids("done"), ["done"]);
  assert.deepEqual(ids("partial"), ["partial"]);
  assert.deepEqual(ids("failed"), ["failed", "old-failed"]);
  assert.deepEqual(ids("cancelled"), ["cancelled"]);
  assert.deepEqual(ids("interrupted"), ["interrupted"]);
  assert.deepEqual(ids("recentFailed"), ["partial", "failed"]);
  assert.equal(runResult(makeRun({ state: "aborted" })), "interrupted");
  assert.equal(recentFailureCount(history, { platform: null, roomId: null }), 2);
});

test("sorting toggles direction, uses expected defaults and stable tie breakers", () => {
  let sort = createDefaultSorts().running;
  assert.deepEqual(sort, { key: "startedAt", dir: "desc" });
  sort = nextSort(sort, "host");
  assert.deepEqual(sort, { key: "host", dir: "asc" });
  sort = nextSort(sort, "host");
  assert.deepEqual(sort, { key: "host", dir: "desc" });
  sort = nextSort(sort, "bytes");
  assert.deepEqual(sort, { key: "bytes", dir: "desc" });

  const runs = [
    makeRun({ id: "a", startedAt: 100, bytes: 10, room: makeRoom({ hostName: "乙" }) }),
    makeRun({ id: "b", startedAt: 200, bytes: 30, room: makeRoom({ hostName: "甲" }) }),
    makeRun({ id: "c", startedAt: 200, bytes: 20, room: makeRoom({ hostName: "丙" }) }),
  ];
  assert.deepEqual(
    sortRuns(runs, "running", { key: "startedAt", dir: "desc" }, (id) => id).map((run) => run.id),
    ["c", "b", "a"],
  );
  assert.deepEqual(
    sortRuns(runs, "running", { key: "bytes", dir: "desc" }, (id) => id).map((run) => run.id),
    ["b", "c", "a"],
  );
  assert.deepEqual(
    sortRuns(runs, "running", { key: "host", dir: "asc" }, (id) => id).map((run) => run.id),
    ["c", "b", "a"],
  );

  const queued = [
    makeRun({ id: "new", state: "queued", tasks: [makeTask({ state: "queued", queuedAt: 1900 })] }),
    makeRun({ id: "old", state: "queued", tasks: [makeTask({ state: "queued", queuedAt: 1200 })] }),
  ];
  assert.deepEqual(
    sortRuns(queued, "queued", { key: "wait", dir: "desc" }, (id) => id, 2000).map((run) => run.id),
    ["old", "new"],
  );

  const historyRuns = [
    makeRun({ id: "ok", state: "done", endedAt: 1500 }),
    makeRun({ id: "bad", state: "failed", endedAt: 1300 }),
    makeRun({ id: "part", state: "partial", endedAt: 1400 }),
  ];
  assert.deepEqual(
    sortRuns(historyRuns, "history", { key: "outcome", dir: "asc" }, (id) => id).map((run) => run.id),
    ["bad", "part", "ok"],
  );
  assert.deepEqual(
    sortRuns(historyRuns, "history", { key: "endedAt", dir: "desc" }, (id) => id).map((run) => run.id),
    ["ok", "part", "bad"],
  );
});

test("running kind filter matches active subtasks without stale media source labels", () => {
  const activeRun = (kind, extra = {}) =>
    makeRun({
      id: `session:${kind}`,
      state: "running",
      mediaKind: "recording",
      tasks: [makeTask({ id: `task-${kind}`, kind, state: "running", sessionId: `s-${kind}` })],
      ...extra,
    });
  for (const kind of ["post", "remux", "burn", "finalize"]) {
    const run = activeRun(kind);
    assert.deepEqual(runKinds(run, "running"), [kind], kind);
    assert.equal(runMatchesKind(run, "record", "running"), false, `${kind} must not match record`);
    assert.equal(runMatchesKind(run, "merge", "running"), false, `${kind} must not match merge`);
  }
  const mergingBurn = makeRun({
    id: "session:merge-burn",
    state: "running",
    mediaKind: "merge",
    tasks: [makeTask({ id: "burn-merge", kind: "burn", state: "running", sessionId: "sm" })],
  });
  assert.deepEqual(runKinds(mergingBurn, "running"), ["burn"]);
  assert.equal(runMatchesKind(mergingBurn, "merge", "running"), false);
  assert.equal(runMatchesKind(mergingBurn, "record", "running"), false);

  const recording = makeRun({
    id: "session:rec",
    state: "recording",
    mediaKind: "recording",
    tasks: [makeTask({ kind: "post", state: "running", sessionId: "sr" })],
  });
  assert.deepEqual(runKinds(recording, "running").sort(), ["post", "record"]);
  assert.equal(runMatchesKind(recording, "record", "running"), true);

  // 无活动子任务的兼容遗留行仍可被“录制”筛选命中；历史/无页签保留来源标签。
  const legacy = makeRun({ id: "session:legacy", state: "running", tasks: [] });
  assert.deepEqual(runKinds(legacy, "running"), ["record"]);
  const historyMerge = makeRun({ id: "session:hm", state: "failed", mediaKind: "merge", tasks: [] });
  assert.ok(runKinds(historyMerge, "history").includes("merge"));
  const noTab = makeRun({ id: "session:no-tab", state: "failed", mediaKind: "recording", tasks: [] });
  assert.ok(runKinds(noTab).includes("record"));
});

test("pending incident sorting uses the same displayed heading as rows across locales and fallbacks", () => {
  const translate = (key, params = {}) => {
    const map = {
      "tasks.incidentLoginExpiredPlatform": `Login expired ${params.platform}`,
      "tasks.incidentRecordFailedHost": `Recording failed ${params.host}`,
      "tasks.incidentMonitorBackoffHost": `Monitor backoff ${params.host}`,
      "tasks.incidentTaskFailed": "Task failed",
      "tasks.incidentMergeFailed": "Merge failed",
      "tasks.incidentRecordFailed": "Record failed",
      "tasks.incidentMonitorBackoff": "Monitor backoff",
      "tasks.incidentUnknown": "Unknown incident",
    };
    return map[key] ?? key;
  };
  const platformLabel = (platform) => (platform === "bilibili" ? "Bilibili" : platform);
  const rooms = {
    "room-z": { room: makeRoom({ id: "room-z", hostName: "Zed", title: "Z title", roomKey: "999" }) },
    "room-a": { room: makeRoom({ id: "room-a", hostName: "Alpha", title: "A title", roomKey: "111" }) },
    "room-t": { room: makeRoom({ id: "room-t", hostName: "", title: "Title fallback", roomKey: "222" }) },
    "room-k": { room: makeRoom({ id: "room-k", hostName: "", title: "", roomKey: "333" }) },
  };
  const mergeRun = makeRun({
    id: "session:merge-incident",
    state: "failed",
    room: rooms["room-a"].room,
    tasks: [makeTask({ id: "merge-task", kind: "merge", state: "failed", sessionId: "s-m" })],
  });
  const incidents = [
    makeIncident({
      id: "backoff:room-z",
      code: "monitor_backoff",
      scope: "monitor",
      roomId: "room-z",
      taskId: null,
      title: "",
      action: "open_room",
    }),
    makeIncident({
      id: "record:room-a",
      code: "record_failed",
      scope: "record",
      roomId: "room-a",
      taskId: null,
      title: "原画",
      action: "open_room",
    }),
    makeIncident({
      id: "task:merge-task",
      code: "task_failed",
      scope: "task",
      roomId: "room-a",
      taskId: "merge-task",
      title: "合并任务",
      action: "retry_post",
    }),
    makeIncident({
      id: "backoff:room-t",
      code: "monitor_backoff",
      scope: "monitor",
      roomId: "room-t",
      taskId: null,
      title: "",
      action: "open_room",
    }),
    makeIncident({
      id: "backoff:room-k",
      code: "monitor_backoff",
      scope: "monitor",
      roomId: "room-k",
      taskId: null,
      title: "",
      action: "open_room",
    }),
  ];
  const context = {
    views: rooms,
    runs: [mergeRun],
    translate,
    platformLabel,
  };
  const expectedHeadings = {
    "backoff:room-z": "Zed",
    "record:room-a": "Alpha",
    "task:merge-task": "Alpha",
    "backoff:room-t": "Title fallback",
    "backoff:room-k": "333",
  };
  for (const incident of incidents) {
    const run = incident.taskId ? mergeRun : undefined;
    const room = rooms[incident.roomId]?.room;
    const base = incidentTitleText(incident, run, room, translate, platformLabel);
    assert.equal(incidentDisplayHeading(room, base), expectedHeadings[incident.id]);
  }
  assert.equal(incidentDisplayHeading(null, "Monitor backoff"), "Monitor backoff");
  assert.equal(
    incidentTitleText(incidents[1], undefined, rooms["room-a"].room, translate, platformLabel),
    "Recording failed Alpha",
  );
  assert.equal(
    incidentTitleText(incidents[2], mergeRun, rooms["room-a"].room, translate, platformLabel),
    "Merge failed",
  );
  const sorted = sortIncidents(incidents, { key: "title", dir: "asc" }, context);
  const headings = sorted.map((incident) => expectedHeadings[incident.id]);
  assert.deepEqual(
    headings,
    [...headings].sort((a, b) => a.localeCompare(b, "zh-Hans-CN", { sensitivity: "base", numeric: true })),
    "sort order must follow rendered headings exactly",
  );
  assert.notEqual(sorted[0].id, "backoff:room-z", "empty backend title must not sort by internal id");
  assert.equal(
    incidentTitleText(
      makeIncident({ id: "auth:bilibili", code: "login_expired", platform: "bilibili", roomId: null, taskId: null, title: "bilibili" }),
      undefined,
      null,
      translate,
      platformLabel,
    ),
    "Login expired Bilibili",
  );
});

test("room filter labels prefer readable room snapshots and never leak UUIDs", () => {
  const uuid = "550e8400-e29b-41d4-a716-446655440000";
  const viewRoom = makeRoom({ id: uuid, hostName: "主播甲", title: "晚间直播", roomKey: "12345" });
  assert.equal(roomFilterLabel(uuid, { [uuid]: { room: viewRoom } }, []), "主播甲");
  assert.equal(
    roomFilterLabel(uuid, { [uuid]: { room: { ...viewRoom, hostName: "" } } }, []),
    "晚间直播",
  );
  assert.equal(
    roomFilterLabel(uuid, { [uuid]: { room: { ...viewRoom, hostName: "", title: "" } } }, []),
    "12345",
  );
  assert.equal(
    roomFilterLabel(
      uuid,
      {},
      [makeRun({ room: makeRoom({ id: uuid, hostName: "任务行主播", title: "", roomKey: "99" }) })],
    ),
    "任务行主播",
  );
  assert.equal(roomFilterLabel(uuid, {}, []), null);
  assert.equal(roomFilterLabel(null, {}, []), null);
});

test("history record base count distinguishes empty library from filtered recent failures", () => {
  const history = [makeRun({ id: "session:ok", state: "done", failedRecently: false })];
  const withHistory = makeCenter({ history, summary: { ...makeCenter().summary, failed: 0 } });
  assert.equal(historyRecordCount(withHistory, "all"), 1);
  assert.equal(historyRecordCount(withHistory, "recentFailed"), 1, "history exists even when recent failures are zero");
  assert.equal(recentFailureCount(historyWithAttention(withHistory), { platform: null, roomId: null }), 0);
  assert.equal(
    historyRecordCount(makeCenter({ history: [], attentionRuns: [] }), "recentFailed"),
    0,
    "truly empty library may show empty-history",
  );
  const onlyAttention = makeCenter({
    history: [],
    attentionRuns: [makeRun({ id: "session:out", state: "failed", failedRecently: true })],
    summary: { ...makeCenter().summary, failed: 1 },
  });
  assert.equal(historyRecordCount(onlyAttention, "recentFailed"), 1);
  assert.equal(historyRecordCount(onlyAttention, "all"), 0);
});

test("pending filters separate failures, incidents and merge suggestions", () => {
  const incidents = [
    makeIncident({ id: "fail-task", code: "task_failed", title: "后处理失败", at: 100 }),
    makeIncident({ id: "fail-record", code: "record_failed", title: "录制失败", at: 300 }),
    makeIncident({ id: "login", code: "login_expired", title: "登录失效", at: 200 }),
  ];
  const todos = [
    makeTodo({ groupId: "g1", title: "分段合并 B" }),
    makeTodo({ groupId: "g2", title: "分段合并 A", platform: "douyu", roomId: "room-2" }),
  ];
  const platformLabel = (id) => (id === "douyu" ? "斗鱼" : id === "bilibili" ? "哔哩哔哩" : id);
  assert.deepEqual(
    filterIncidents(incidents, { ...DEFAULT_FILTERS, kind: "failure" }, platformLabel).map((i) => i.id),
    ["fail-task", "fail-record"],
  );
  assert.deepEqual(
    filterIncidents(incidents, { ...DEFAULT_FILTERS, kind: "incident" }, platformLabel).map((i) => i.id),
    ["login"],
  );
  assert.deepEqual(
    filterIncidents(incidents, { ...DEFAULT_FILTERS, platform: "douyu" }, platformLabel).map((i) => i.id),
    [],
  );
  assert.deepEqual(
    filterIncidents(incidents, { ...DEFAULT_FILTERS, query: "录制" }, platformLabel).map((i) => i.id),
    ["fail-record"],
  );
  const incidentRuns = {
    "fail-task": makeRun({
      id: "session:a",
      room: makeRoom({ hostName: "晚间主播", title: "周五杂谈", roomKey: "998877" }),
    }),
  };
  assert.deepEqual(
    filterIncidents(
      incidents,
      { ...DEFAULT_FILTERS, query: "周五杂谈" },
      platformLabel,
      (incident) => incidentRuns[incident.id],
    ).map((i) => i.id),
    ["fail-task"],
  );
  assert.deepEqual(
    filterIncidents(
      incidents,
      { ...DEFAULT_FILTERS, query: "998877" },
      platformLabel,
      (incident) => incidentRuns[incident.id],
    ).map((i) => i.id),
    ["fail-task"],
  );
  assert.deepEqual(
    filterIncidents(incidents, { ...DEFAULT_FILTERS, kind: "suggestion" }, platformLabel),
    [],
  );
  assert.deepEqual(
    filterAutoMergeTodos(todos, { ...DEFAULT_FILTERS, kind: "suggestion" }, platformLabel).map((t) => t.groupId),
    ["g1", "g2"],
  );
  assert.deepEqual(
    filterAutoMergeTodos(todos, { ...DEFAULT_FILTERS, platform: "douyu", query: "斗鱼" }, platformLabel).map(
      (t) => t.groupId,
    ),
    ["g2"],
  );
  assert.deepEqual(
    filterAutoMergeTodos(todos, { ...DEFAULT_FILTERS, kind: "failure" }, platformLabel),
    [],
  );
  assert.deepEqual(
    sortIncidents(incidents, { key: "at", dir: "desc" }).map((i) => i.id),
    ["fail-record", "login", "fail-task"],
  );
  assert.deepEqual(
    sortIncidents(incidents, { key: "title", dir: "asc" }).map((i) => i.id),
    ["login", "fail-task", "fail-record"],
  );
  assert.deepEqual(
    sortAutoMergeTodos(todos, { key: "title", dir: "asc" }).map((t) => t.groupId),
    ["g2", "g1"],
  );
  assert.deepEqual(
    sortAutoMergeTodos(todos, { key: "at", dir: "desc" }).map((t) => t.groupId),
    ["g1", "g2"],
    "merge todos have no timestamp, so time sorting preserves backend order",
  );
});

test("pending incidents resolve view rooms by roomId and platform without cross-matching", () => {
  const huyaRoom = makeRoom({
    id: "sim-stress-huya-073",
    platform: "huya",
    roomKey: "1000073",
    hostName: "虎牙压力主播 073 号（虚构）",
    title: "多主播压力验收直播间 · 虎牙 073 号",
    avatarUrl: "https://example.invalid/avatar-073.png",
    isLive: true,
  });
  const douyuRoom = makeRoom({
    id: "sim-stress-douyu-097",
    platform: "douyu",
    roomKey: "800097",
    hostName: "斗鱼压力主播 097 号（虚构）",
    title: "多主播压力验收直播间 · 斗鱼 097 号",
  });
  const views = {
    [huyaRoom.id]: { room: huyaRoom },
    [douyuRoom.id]: { room: douyuRoom },
  };
  const backoff = makeIncident({
    id: "backoff:sim-stress-huya-073",
    code: "monitor_backoff",
    scope: "monitor",
    platform: "huya",
    roomId: huyaRoom.id,
    taskId: null,
    title: "",
    detail: "retry",
    action: "open_room",
  });

  assert.deepEqual(incidentRoomFromViews(backoff, views), {
    id: huyaRoom.id,
    platform: "huya",
    roomKey: huyaRoom.roomKey,
    hostName: huyaRoom.hostName,
    title: huyaRoom.title,
    avatarUrl: huyaRoom.avatarUrl,
    isLive: true,
  });
  assert.equal(incidentRoomMatches(backoff, huyaRoom), true);
  assert.equal(incidentRoomMatches(backoff, { id: huyaRoom.id, platform: "douyu" }), false);
  assert.equal(incidentRoomMatches(backoff, { id: douyuRoom.id, platform: "huya" }), false);
  assert.equal(incidentRoomFromViews(backoff, { ...views, [huyaRoom.id]: { room: { ...huyaRoom, platform: "douyu" } } }), null, "same roomId on another platform is not trusted");
  assert.equal(incidentRoomFromViews({ ...backoff, platform: "douyu" }, views), null);
  assert.equal(incidentRoomFromViews({ ...backoff, roomId: null }, views), null);
  assert.equal(incidentRoomFromViews({ ...backoff, roomId: "  " }, views), null);
  assert.equal(incidentRoomFromViews(backoff, { [huyaRoom.id]: { room: { ...huyaRoom, id: douyuRoom.id } } }), null);
  assert.equal(incidentRoomFromViews(backoff, null), null);

  // 当前快照缺失时才回退到同房同平台的 Run，绝不借用其它平台房间。
  const matchingRun = makeRun({
    id: "session:match",
    room: makeRoom({ id: huyaRoom.id, platform: "huya", roomKey: "1000073", hostName: "旧快照主播", title: "旧快照标题" }),
  });
  const wrongPlatformRun = makeRun({
    id: "session:wrong",
    room: makeRoom({ id: huyaRoom.id, platform: "douyu", hostName: "错误平台主播" }),
  });
  assert.equal(resolveIncidentRoom(backoff, views, wrongPlatformRun)?.hostName, huyaRoom.hostName, "matching view wins over mismatched run");
  assert.equal(resolveIncidentRoom(backoff, {}, matchingRun)?.hostName, "旧快照主播");
  assert.equal(resolveIncidentRoom(backoff, {}, wrongPlatformRun), null);
  assert.equal(resolveIncidentRoom(backoff, {}, undefined), null);
});

test("pending incident run resolution rejects monitor backoff and mismatched sessions", () => {
  const runHuya = makeRun({
    id: "session:sess-huya",
    room: makeRoom({ id: "room-huya", platform: "huya" }),
    tasks: [makeTask({ id: "task-huya", kind: "post", state: "failed", sessionId: "sess-huya" })],
    clips: [],
  });
  const runDouyu = makeRun({
    id: "session:sess-douyu",
    room: makeRoom({ id: "room-douyu", platform: "douyu" }),
    tasks: [makeTask({ id: "task-douyu", kind: "post", state: "failed", sessionId: "sess-douyu" })],
    clips: [{ sessionId: "sess-douyu" }],
  });
  const runs = [runDouyu, runHuya];
  const taskIncident = makeIncident({
    id: "task:task-huya",
    code: "task_failed",
    platform: "huya",
    roomId: "room-huya",
    taskId: "task-huya",
  });
  assert.equal(findIncidentRun(taskIncident, runs), runHuya);
  assert.equal(findIncidentRun({ ...taskIncident, platform: "douyu" }, runs), undefined);
  assert.equal(findIncidentRun({ ...taskIncident, roomId: "room-douyu" }, runs), undefined);

  // monitor_backoff 只读房间快照，不能挂到同房间任意历史 Run。
  const backoff = makeIncident({
    id: "backoff:room-huya",
    code: "monitor_backoff",
    scope: "monitor",
    platform: "huya",
    roomId: "room-huya",
    taskId: null,
    action: "open_room",
  });
  assert.equal(findIncidentRun(backoff, runs), undefined);

  const record = makeIncident({
    id: "record:sess-douyu",
    code: "record_failed",
    scope: "record",
    platform: "douyu",
    roomId: "room-douyu",
    taskId: null,
    action: "open_room",
  });
  assert.equal(findIncidentRun(record, runs), runDouyu);
  assert.equal(findIncidentRun({ ...record, id: "record:sess-other" }, runs), undefined);
  assert.equal(findIncidentRun({ ...record, platform: "huya" }, runs), undefined);
  assert.equal(findIncidentRun({ ...record, roomId: "room-huya" }, runs), undefined);
});

test("hundreds of pending room incidents search by resolved host, room key, title and room id", () => {
  const platforms = ["bilibili", "douyu", "douyin", "huya"];
  const platformNames = { bilibili: "哔哩哔哩", douyu: "斗鱼", douyin: "抖音", huya: "虎牙" };
  const platformLabel = (platform) => platformNames[platform] ?? platform;
  const views = {};
  const roomsByKey = new Map();
  const incidents = [];
  for (const platform of platforms) {
    const platformIndex = platforms.indexOf(platform);
    for (let index = 1; index <= 110; index += 1) {
      const label = String(index).padStart(3, "0");
      const id = `sim-stress-${platform}-${label}`;
      const roomKey = `${7 + platformIndex}${String(index).padStart(5, "0")}`;
      const room = makeRoom({
        id,
        platform,
        roomKey,
        hostName: `${platformNames[platform]}压力主播 ${label} 号（虚构）`,
        title: `多主播压力验收直播间 · ${platformNames[platform]} ${label} 号 · 日常桌游与杂谈（虚构）`,
      });
      views[id] = { room };
      roomsByKey.set(`${platform}-${label}`, room);
      incidents.push(
        makeIncident({
          id: `backoff:${id}`,
          code: "monitor_backoff",
          scope: "monitor",
          platform,
          roomId: id,
          taskId: null,
          title: "",
          detail: ["failed", "throttled", "retry", "paused", "unknown"][index % 5],
          action: "open_room",
        }),
      );
    }
  }
  const lookup = (incident) => {
    const run = findIncidentRun(incident, []);
    return { id: run?.id ?? "", room: incidentRoomFromViews(incident, views) };
  };
  const query = (text, extra = {}, callback = lookup) =>
    filterIncidents(
      incidents,
      { ...DEFAULT_FILTERS, query: text, ...extra },
      platformLabel,
      callback,
    ).map((incident) => incident.id);
  const huya73 = roomsByKey.get("huya-073");
  const douyu97 = roomsByKey.get("douyu-097");
  const douyin81 = roomsByKey.get("douyin-081");

  assert.deepEqual(query(huya73.roomKey), ["backoff:sim-stress-huya-073"]);
  assert.deepEqual(query("虎牙压力主播 073 号"), ["backoff:sim-stress-huya-073"]);
  assert.deepEqual(query(douyu97.roomKey), ["backoff:sim-stress-douyu-097"]);
  assert.deepEqual(query(douyin81.roomKey), ["backoff:sim-stress-douyin-081"]);
  assert.deepEqual(query("sim-stress-douyin-081"), ["backoff:sim-stress-douyin-081"]);
  assert.deepEqual(query("日常桌游", { platform: "huya" }).length, 110);
  assert.deepEqual(query("抖音", { platform: "douyin" }).length, 110);
  assert.deepEqual(query(huya73.roomKey, { platform: "douyu" }), []);
  assert.deepEqual(query("虎牙压力主播 073", { platform: "douyu" }), []);

  // 快照缺失：仍可按房间 ID / 平台检索，不会因缺失而变成平台级，也不会臆造主播标题。
  const missing = makeIncident({
    id: "backoff:sim-stress-huya-999",
    code: "monitor_backoff",
    scope: "monitor",
    platform: "huya",
    roomId: "sim-stress-huya-999",
    taskId: null,
    title: "",
    detail: "paused",
    action: "open_room",
  });
  assert.deepEqual(
    filterIncidents([missing], { ...DEFAULT_FILTERS, query: "sim-stress-huya-999" }, platformLabel, lookup).map((i) => i.id),
    ["backoff:sim-stress-huya-999"],
  );
  assert.deepEqual(
    filterIncidents([missing], { ...DEFAULT_FILTERS, query: "压力主播" }, platformLabel, lookup),
    [],
  );
  assert.deepEqual(
    filterIncidents([missing], { ...DEFAULT_FILTERS, platform: "huya" }, platformLabel, lookup).map((i) => i.id),
    ["backoff:sim-stress-huya-999"],
  );
  assert.deepEqual(
    filterIncidents([missing], { ...DEFAULT_FILTERS, platform: "douyu" }, platformLabel, lookup),
    [],
  );

  // 错误平台/错误房间的快照字段不能进入检索结果。
  const huya73Incident = incidents.find((i) => i.id === "backoff:sim-stress-huya-073");
  const mismatched = () => ({
    id: "session:wrong",
    room: makeRoom({
      id: "sim-stress-huya-073",
      platform: "douyu",
      roomKey: "999999",
      hostName: "错误平台主播",
      title: "错误平台标题",
    }),
  });
  assert.deepEqual(query("错误平台主播", {}, mismatched), []);
  assert.deepEqual(
    filterIncidents(
      [huya73Incident],
      { ...DEFAULT_FILTERS, query: huya73.roomKey },
      platformLabel,
      mismatched,
    ),
    [],
    "房间字段与实际房间不匹配时连原房间字段也不采用，只保留事件自身 roomId",
  );
  assert.deepEqual(
    filterIncidents(
      [huya73Incident],
      { ...DEFAULT_FILTERS, query: "sim-stress-huya-073" },
      platformLabel,
      mismatched,
    ).map((i) => i.id),
    ["backoff:sim-stress-huya-073"],
    "事件自身 roomId 仍可检索",
  );

  // 无 roomId 的账号与系统事项继续按平台/系统上下文检索。
  const account = makeIncident({
    id: "auth:huya",
    code: "login_expired",
    scope: "platform",
    platform: "huya",
    roomId: null,
    taskId: null,
    title: "huya",
    detail: null,
    action: "open_account",
  });
  const system = makeIncident({
    id: "system:ffmpeg",
    code: "ffmpeg_missing",
    scope: "system",
    platform: null,
    roomId: null,
    taskId: null,
    title: "ffmpeg",
    detail: null,
    action: "open_storage",
  });
  assert.deepEqual(
    filterIncidents([account, system], { ...DEFAULT_FILTERS, query: "虎牙" }, platformLabel, lookup).map((i) => i.id),
    ["auth:huya"],
  );
  assert.deepEqual(
    filterIncidents([account, system], { ...DEFAULT_FILTERS, query: "system:ffmpeg" }, platformLabel, lookup).map((i) => i.id),
    ["system:ffmpeg"],
  );
});

test("pending incident surfaces resolve view rooms, room-level fallback and localized backoff outcomes", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const list = read("../src/features/tasks/TaskList.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const page = read("../src/features/tasks/TasksPage.tsx");
  const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
  const en = JSON.parse(read("../src/i18n/en-US.json"));
  const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

  // 列表仅在待处理页签按稳定输入预计算每条事项的场次/房间/可见本地化文本，过滤、排序与渲染共用结果。
  assert.match(list, /import[\s\S]*prepareIncidentDisplays[\s\S]*from "\.\/taskListLogic"/);
  assert.match(list, /const EMPTY_INCIDENT_DISPLAYS: ReadonlyMap<string, IncidentDisplayInfo> = new Map\(\);/);
  assert.match(list, /tab === "pending"\s*\?\s*prepareIncidentDisplays\(center\.incidents, \{/);
  assert.match(list, /: EMPTY_INCIDENT_DISPLAYS,/);
  assert.match(list, /filterIncidents\(\s*center\.incidents,\s*filters,\s*platformLabel,\s*undefined,\s*incidentDisplays,/);
  assert.match(list, /return sortIncidents\(filtered, sort, \{ displays: incidentDisplays \}\);/);
  assert.match(list, /const display = incidentDisplays\.get\(incident\.id\);/);
  assert.match(list, /const room = display\?\.room \?\? null;/);
  assert.match(list, /const incidentPlatform =\s*display\?\.platform/);
  assert.match(list, /room=\{room\}/);

  // 行组件与预计算共用同一份可见副标题/房间元信息判定，保留错配快照拒绝。
  assert.match(rows, /incidentRoomMatches\(incident, matchedRoom\)/);
  assert.match(rows, /incidentDisplayHeading\(room, incidentHeading\)/);
  assert.match(rows, /const heading = incidentDisplayHeading\(room, incidentHeading\);/);
  assert.match(rows, /const subline = incidentSublineText\(\s*incident,\s*\{ heading, incidentHeading, room \},\s*translate,?\s*\);/);
  assert.match(rows, /const incidentRoomMeta = incidentRoomMetaText\(\s*incident,\s*\{ room, platform \},\s*translate,?\s*\);/);
  assert.doesNotMatch(rows, /incident\.scope !== "platform" && incident\.scope !== "system"/);
  const logicSource = read("../src/features/tasks/taskListLogic.ts");
  assert.match(logicSource, /export function incidentRoomScoped\(/);
  assert.match(logicSource, /export function incidentSublineText\(/);
  assert.match(logicSource, /export function incidentRoomMetaText\(/);
  assert.match(logicSource, /const subline = context\.translate\s*\?\s*incidentSublineText\(/);
  assert.match(logicSource, /const roomMeta = context\.translate\s*\?\s*incidentRoomMetaText\(/);
  assert.doesNotMatch(logicSource, /parts\.push\(\s*context\.translate\("tasks\.incidentRoomMissing"\),\s*context\.translate\("tasks\.platformLevel"\),\s*context\.translate\("tasks\.systemLevel"\)/);
  assert.match(rows, /t\(incidentTypeKey\(incident, task\)\)/);
  assert.match(logicSource, /incident\.code === "monitor_backoff"[\s\S]{0,80}"tasks\.incidentMonitorBackoffType"/);
  assert.match(rows, /title=\{heading\}/);
  assert.match(rows, /title=\{subline\}/);
  assert.match(rows, /title=\{incidentRoomMeta\}/);
  assert.doesNotMatch(rows, /run\?\.room\s*\?[\s\S]{0,80}roomHost/);
  assert.match(rows, /incident\.action === "open_account" && accountAllowed[\s\S]*onOpenSettings\("account", platform \?\? undefined\)/);

  // TasksPage 标题与详情使用匹配房间/共享标题函数；monitor_backoff 按真实 detail 区分失败/限流/重试/网络暂停/未知。
  assert.match(page, /\(incident: Incident, run: RunView \| undefined, room\?: RunRoom \| null\)/);
  assert.match(page, /incidentTitleText\(/);
  assert.match(list, /prepareIncidentDisplays\(center\.incidents, \{[\s\S]{0,180}incidentTitle,[\s\S]{0,120}incidentDetail,/);
  const logic = read("../src/features/tasks/taskListLogic.ts");
  assert.match(logic, /export function monitorBackoffDetailKey\(detail: string \| null \| undefined\): string \| null/);
  for (const [token, key] of [
    ["failed", "incidentMonitorBackoffFailed"],
    ["throttled", "incidentMonitorBackoffThrottled"],
    ["retry", "incidentMonitorBackoffRetry"],
    ["paused", "incidentMonitorBackoffPaused"],
    ["unknown", "incidentMonitorBackoffUnknown"],
  ]) {
    assert.match(logic, new RegExp(`case "${token}":[\\s\\S]*?return "tasks\\.${key}";`));
  }
  assert.doesNotMatch(logic, /\["failed", "retry", "throttled"\]\.includes/);
  assert.match(logic, /t\("tasks\.incidentMonitorBackoffDetail"\)|translate\("tasks\.incidentMonitorBackoffDetail"\)/);
  assert.match(page, /incidentDetailText\(/);
  assert.match(page, /const language = i18n\.resolvedLanguage \?\? i18n\.language;/);
  assert.match(page, /localizedTaskText\(t, language, detail\)/);

  const keys = [
    "incidentMonitorBackoffType",
    "incidentMonitorBackoffDetail",
    "incidentMonitorBackoffFailed",
    "incidentMonitorBackoffThrottled",
    "incidentMonitorBackoffRetry",
    "incidentMonitorBackoffPaused",
    "incidentMonitorBackoffUnknown",
    "incidentRoomMissing",
    "incidentRoomId",
  ];
  for (const key of keys) {
    const zhText = zh.tasks[key];
    const enText = en.tasks[key];
    assert.equal(typeof zhText, "string", `zh missing tasks.${key}`);
    assert.equal(typeof enText, "string", `en missing tasks.${key}`);
    assert.ok(zhText.trim().length > 0, `empty zh tasks.${key}`);
    assert.ok(enText.trim().length > 0, `empty en tasks.${key}`);
    assert.doesNotMatch(enText, CJK, `en tasks.${key} leaks CJK`);
  }
  assert.doesNotMatch(zh.tasks.incidentMonitorBackoffDetail, /连续检查失败/);
  assert.doesNotMatch(en.tasks.incidentMonitorBackoffDetail, /Repeated check failures/i);
  assert.doesNotMatch(zh.tasks.incidentMonitorBackoffFailed, /连续|重复/);
  assert.doesNotMatch(en.tasks.incidentMonitorBackoffFailed, /repeated|continuous/i);
  assert.doesNotMatch(zh.tasks.incidentMonitorBackoffRetry, /平台|不可用/);
  assert.doesNotMatch(en.tasks.incidentMonitorBackoffRetry, /platform|unavailable/i);
  assert.match(zh.tasks.incidentMonitorBackoffPaused, /网络暂停/);
  assert.match(en.tasks.incidentMonitorBackoffPaused, /network pause/i);
  assert.match(zh.tasks.incidentMonitorBackoffRetry, /稍后自动重试/);
  assert.match(zh.tasks.incidentRoomId, /\{\{room\}\}/);
  const uniqueZh = new Set(keys.slice(1, 7).map((key) => zh.tasks[key]));
  assert.equal(uniqueZh.size, 6, "monitor backoff outcomes use distinct copy");
  const uniqueEn = new Set(keys.slice(1, 7).map((key) => en.tasks[key]));
  assert.equal(uniqueEn.size, 6, "monitor backoff outcomes use distinct English copy");
});

test("seed entry chooses the first tab with data for the room", () => {
  const roomA = makeRoom({ id: "room-a" });
  const activeCenter = makeCenter({
    running: [makeRun({ id: "session:a", room: roomA, state: "recording" })],
    history: [makeRun({ id: "session:h", room: roomA, state: "done" })],
  });
  assert.equal(pickSeedTab(activeCenter, "room-a"), "running");
  const queuedCenter = makeCenter({
    running: [makeRun({ id: "session:q", room: roomA, state: "queued" })],
    history: [makeRun({ id: "session:h", room: roomA, state: "done" })],
  });
  assert.equal(pickSeedTab(queuedCenter, "room-a"), "queued");
  const pendingCenter = makeCenter({
    incidents: [makeIncident({ roomId: "room-a" })],
    history: [makeRun({ id: "session:h", room: roomA, state: "done" })],
  });
  assert.equal(pickSeedTab(pendingCenter, "room-a"), "pending");
  assert.equal(pickSeedTab(pendingCenter, "room-a", [makeTodo({ roomId: "room-a" })]), "pending");
  const historyCenter = makeCenter({
    history: [makeRun({ id: "session:h", room: roomA, state: "done" })],
  });
  assert.equal(pickSeedTab(historyCenter, "room-a"), "history");
  assert.equal(pickSeedTab(historyCenter, "room-missing"), "running");
});

test("tab lookup and findRunInCenter follow running, queued and history membership", () => {
  const activeRun = makeRun({ id: "session:a", state: "recording" });
  const queuedRun = makeRun({ id: "session:q", state: "queued" });
  const historyRun = makeRun({ id: "session:h", state: "done" });
  const center = makeCenter({ running: [activeRun, queuedRun], history: [historyRun] });
  assert.equal(tabForRun(activeRun, center), "running");
  assert.equal(tabForRun(queuedRun, center), "queued");
  assert.equal(tabForRun(historyRun, center), "history");
  assert.equal(findRunInCenter(center, "session:h"), historyRun);
  assert.equal(findRunInCenter(center, "missing"), undefined);
});

test("event hits map by session/clip/task identity and never by room alone", () => {
  const groupRun = makeRun({
    id: "session:g1",
    room: makeRoom({ id: "room-1" }),
    clips: [
      { sessionId: "clip-1", clipIndex: 1, quality: "原画", videoWidth: 1920, videoHeight: 1080, status: "finished", active: false },
      { sessionId: "clip-2", clipIndex: 2, quality: "原画", videoWidth: 1920, videoHeight: 1080, status: "finished", active: true },
    ],
    tasks: [],
  });
  const otherRunSameRoom = makeRun({
    id: "session:other",
    room: makeRoom({ id: "room-1" }),
    clips: [{ sessionId: "clip-other", clipIndex: 1, quality: "原画", videoWidth: 1920, videoHeight: 1080, status: "finished", active: false }],
    tasks: [makeTask({ id: "task-other", sessionId: "clip-other" })],
  });
  const standaloneTask = makeRun({
    id: "task:merge-1",
    room: makeRoom({ id: "room-2" }),
    tasks: [makeTask({ id: "merge-1", kind: "merge", sessionId: "merge-session" })],
  });
  const runs = [groupRun, otherRunSameRoom, standaloneTask];

  assert.equal(
    findRunForHit(
      { runId: "session:clip-2", taskId: "phase:1", sessionId: "clip-2", groupId: "g1", roomId: "room-1", platform: "bilibili", roomKey: "21452505" },
      runs,
    ),
    groupRun,
  );
  assert.equal(
    findRunForHit(
      { runId: "session:clip-other", taskId: "phase:2", sessionId: "clip-other", groupId: "other", roomId: "room-1", platform: "bilibili", roomKey: "21452505" },
      runs,
    ),
    otherRunSameRoom,
  );
  assert.equal(
    findRunForHit(
      { runId: "task:merge-1", taskId: "x", sessionId: null, groupId: null, roomId: "room-2", platform: "bilibili", roomKey: null },
      runs,
    ),
    standaloneTask,
  );
  assert.equal(
    findRunForHit(
      { runId: null, taskId: "task-other", sessionId: null, groupId: null, roomId: "room-1", platform: "bilibili", roomKey: "21452505" },
      runs,
    ),
    otherRunSameRoom,
  );
  assert.equal(
    findRunForHit(
      { runId: "session:unknown-old", taskId: "unknown", sessionId: "unknown-old", groupId: null, roomId: "room-1", platform: "bilibili", roomKey: "21452505" },
      runs,
    ),
    null,
    "an old event in the same room must not jump to another session",
  );
  assert.equal(
    findRunForHit(
      { runId: null, taskId: "", sessionId: null, groupId: null, roomId: "room-1", platform: "bilibili", roomKey: "21452505" },
      runs,
    ),
    null,
    "room alone is not enough to identify a run",
  );
});

test("action validation re-checks current session, task state and capability", () => {
  const recording = {
    roomId: "room-1",
    sessionId: "sess-1",
    taskId: "task-rec-1",
    filePath: "/tmp/a.flv",
    startedAt: 1000,
    quality: "原画",
    line: "默认线路",
    codec: "h264",
    sourceFormat: "flv",
    videoWidth: 1920,
    videoHeight: 1080,
    targetQn: 10000,
    targetQuality: "原画",
    savedLine: null,
    savedCodec: null,
    savedSourceFormat: null,
    qualityState: "ok",
    phase: "recording",
    waitingReason: null,
    waitingSinceMs: null,
    deadlineMs: null,
    mediaDurationMs: 1000,
    restoreStage: null,
    restoreReason: null,
    restoreAttempts: 0,
    taskElapsedBaseMs: 0,
  };
  const run = makeRun({ id: "session:sess-1", state: "recording" });
  const stopRequest = {
    kind: "stop",
    runId: run.id,
    roomId: "room-1",
    recordingSessionId: "sess-1",
    recordingTaskId: recordingIdentity(recording),
    host: "主播甲",
    title: "标题",
    platform: "bilibili",
    platformLabel: "哔哩哔哩",
    roomKey: "21452505",
    kindLabel: "",
    lines: [],
  };
  assert.equal(validateActionRequest(stopRequest, run, recording), true);
  assert.equal(
    validateActionRequest(stopRequest, run, { ...recording, sessionId: "new-session", taskId: "new-task" }),
    false,
    "old stop dialog must not stop a new recording session",
  );
  assert.equal(
    validateActionRequest(stopRequest, makeRun({ ...run, state: "finalizing" }), recording),
    false,
  );
  assert.equal(actionLockKey(stopRequest), "stop:session:sess-1");

  const postRun = makeRun({
    id: "session:sess-2",
    state: "running",
    bytes: 2048,
    tasks: [makeTask({ id: "post-1", kind: "post", state: "running", sessionId: "sess-2", startedAt: 1000 })],
  });
  const cancelRequest = {
    kind: "cancel",
    runId: postRun.id,
    taskId: "post-1",
    sessionId: "sess-2",
    taskKind: "post",
    mode: "post",
    host: "主播甲",
    title: "标题",
    platform: "bilibili",
    platformLabel: "哔哩哔哩",
    roomKey: "21452505",
    kindLabel: "后处理",
    lines: [],
  };
  assert.equal(validateActionRequest(cancelRequest, postRun, null), true);
  assert.equal(
    validateActionRequest(
      cancelRequest,
      { ...postRun, tasks: [{ ...postRun.tasks[0], state: "done" }] },
      null,
    ),
    false,
  );
  assert.equal(
    validateActionRequest(
      { ...cancelRequest, taskId: "other-task", sessionId: "other-session" },
      postRun,
      null,
    ),
    false,
  );

  const failedRun = makeRun({
    id: "session:sess-3",
    state: "failed",
    bytes: 4096,
    tasks: [makeTask({ id: "post-failed", kind: "post", state: "failed", sessionId: "sess-3" })],
  });
  const retryRequest = {
    kind: "retry",
    runId: failedRun.id,
    taskId: "post-failed",
    sessionId: "sess-3",
    taskKind: "post",
    host: "主播甲",
    title: "标题",
    platform: "bilibili",
    platformLabel: "哔哩哔哩",
    roomKey: "21452505",
    kindLabel: "后处理",
    actionLabel: "重试后处理",
    lines: [],
  };
  assert.equal(validateActionRequest(retryRequest, failedRun, null), true);
  assert.equal(
    validateActionRequest(retryRequest, { ...failedRun, bytes: 0 }, null),
    false,
    "post retry needs preserved bytes",
  );

  const finalizeRun = makeRun({
    id: "session:sess-4",
    state: "failed",
    finalizeRetryReady: true,
    tasks: [
      makeTask({ id: "fin-old", kind: "finalize", state: "failed", sessionId: "sess-4", startedAt: 100 }),
      makeTask({ id: "fin-new", kind: "finalize", state: "failed", sessionId: "sess-4", startedAt: 200 }),
    ],
  });
  const finalizeRequest = {
    ...retryRequest,
    runId: finalizeRun.id,
    taskId: "fin-old",
    sessionId: "sess-4",
    taskKind: "finalize",
  };
  assert.equal(validateActionRequest(finalizeRequest, finalizeRun, null), false, "only latest finalize may retry");
  assert.equal(
    validateActionRequest({ ...finalizeRequest, taskId: "fin-new" }, finalizeRun, null),
    true,
  );
  assert.equal(
    validateActionRequest(
      { ...finalizeRequest, taskId: "fin-new" },
      { ...finalizeRun, finalizeRetryReady: false },
      null,
    ),
    false,
  );

  const burnRun = makeRun({
    id: "session:sess-5",
    state: "failed",
    bytes: 0,
    tasks: [makeTask({ id: "burn-1", kind: "burn", state: "failed", sessionId: "sess-5" })],
  });
  assert.equal(
    validateActionRequest(
      { ...retryRequest, runId: burnRun.id, taskId: "burn-1", sessionId: "sess-5", taskKind: "burn" },
      burnRun,
      null,
    ),
    true,
  );
  assert.equal(
    validateActionRequest(
      { ...retryRequest, taskId: "post-failed", sessionId: "sess-3", taskKind: "merge" },
      failedRun,
      null,
    ),
    false,
  );
  const mergeFailedRun = makeRun({
    id: "session:sess-merge",
    state: "failed",
    bytes: 2048,
    tasks: [makeTask({ id: "merge-1", kind: "merge", state: "failed", sessionId: "sess-merge" })],
  });
  assert.equal(
    validateActionRequest(
      { ...retryRequest, runId: mergeFailedRun.id, taskId: "merge-1", sessionId: "sess-merge", taskKind: "merge" },
      mergeFailedRun,
      null,
    ),
    false,
    "merge failures never route through postRetry; active merge cancellation and the independent merge entry stay separate",
  );

  // 排队/运行取消共用同一可取消类型集合；未支持类型与活动 Run 旧失败重试均拒绝。
  const queuedRun = makeRun({
    id: "session:sess-q",
    state: "queued",
    tasks: [makeTask({ id: "q-1", kind: "danmaku", state: "queued", sessionId: "sess-q", startedAt: 1900 })],
  });
  const queueRequest = {
    ...cancelRequest,
    runId: queuedRun.id,
    taskId: "q-1",
    sessionId: "sess-q",
    taskKind: "danmaku",
    mode: "queue",
    kindLabel: "弹幕导出",
  };
  assert.equal(
    validateActionRequest(queueRequest, queuedRun, null),
    false,
    "不支持取消的排队类型与列表/详情规则一致拒绝",
  );
  const queuedPostRun = makeRun({
    id: "session:sess-q-post",
    state: "queued",
    tasks: [makeTask({ id: "q-post", kind: "post", state: "queued", sessionId: "sess-q-post", startedAt: 1900 })],
  });
  assert.equal(
    validateActionRequest(
      { ...queueRequest, runId: queuedPostRun.id, taskId: "q-post", sessionId: "sess-q-post", taskKind: "post" },
      queuedPostRun,
      null,
    ),
    true,
  );
  assert.equal(
    validateActionRequest(
      { ...cancelRequest, mode: "queue" },
      postRun,
      null,
    ),
    false,
    "mode mismatch between captured queue/post request and current task state is rejected",
  );
  // 确认前同场进入活动态：即使旧失败任务仍在快照里，也不能放行旧失败重试。
  for (const activeState of ["recording", "queued", "finalizing", "running"]) {
    assert.equal(
      validateActionRequest(
        retryRequest,
        {
          ...failedRun,
          state: activeState,
          tasks: [
            ...failedRun.tasks,
            makeTask({ id: "active-other", kind: "post", state: "running", sessionId: "sess-other" }),
          ],
        },
        null,
      ),
      false,
      `active run state ${activeState} must reject old failed retry`,
    );
  }
});

test("retry clears blocking list filters but keeps matching platform and room scope", () => {
  const base = {
    query: "失败",
    platform: "bilibili",
    roomId: "room-1",
    kind: "post",
    result: "failed",
    recordingsOnly: true,
  };
  const matching = retryRevealState(base, { room: makeRoom({ platform: "bilibili", id: "room-1" }) });
  assert.equal(matching.tab, "running");
  assert.deepEqual(matching.filters, {
    query: "",
    platform: "bilibili",
    roomId: "room-1",
    kind: "all",
    result: "all",
    recordingsOnly: false,
  });
  const mismatched = retryRevealState(base, {
    room: makeRoom({ platform: "douyu", id: "room-2" }),
  });
  assert.deepEqual(mismatched.filters, {
    query: "",
    platform: null,
    roomId: null,
    kind: "all",
    result: "all",
    recordingsOnly: false,
  });
  const unknown = retryRevealState(base, null);
  assert.deepEqual(unknown.filters, {
    query: "",
    platform: null,
    roomId: null,
    kind: "all",
    result: "all",
    recordingsOnly: false,
  });
});

test("recent failure entry respects platform and room scope", () => {
  const history = [
    makeRun({ id: "a", room: makeRoom({ platform: "bilibili", id: "room-1" }), state: "failed", failedRecently: true }),
    makeRun({ id: "b", room: makeRoom({ platform: "douyu", id: "room-2" }), state: "failed", failedRecently: true }),
  ];
  assert.equal(recentFailureCount(history, { platform: "bilibili", roomId: null }), 1);
  assert.equal(recentFailureCount(history, { platform: null, roomId: "room-2" }), 1);
  assert.equal(recentFailureCount(history, { platform: "douyu", roomId: "room-1" }), 0);
});

test("platform metric summary uses signed-in and confirmed-live rules without treating signed-out or unknown as errors", () => {
  const center = makeCenter({
    platforms: [
      { ...makeCenter().platforms[0], auth: "ok", unconfirmedRoomIds: ["r1", "r2"] },
      { ...makeCenter().platforms[1], auth: "none", unconfirmedRoomIds: ["r2", "r3"] },
      { ...makeCenter().platforms[0], platform: "douyin", auth: "unknown", unconfirmedRoomIds: [] },
      { ...makeCenter().platforms[0], platform: "huya", auth: "expired", unconfirmedRoomIds: ["r4"] },
    ],
  });
  const metrics = platformMetricSummary(center);
  assert.deepEqual(metrics, {
    connected: 4,
    authOk: 1,
    authExpired: 1,
    authSuspended: 0,
    authNone: 1,
    authUnknown: 1,
    authKnown: 3,
    unconfirmedRooms: 4,
  });
  // 未知账号不进入已登录 KPI 的分母，也不显示为 0 已登录。
  assert.deepEqual(accountMetricDisplay(metrics), { value: "1 / 3", tone: "warn" });
  const allUnknown = makeCenter({
    platforms: [
      { ...makeCenter().platforms[0], auth: "unknown" },
      { ...makeCenter().platforms[1], auth: "unknown" },
    ],
  });
  const unknownMetrics = platformMetricSummary(allUnknown);
  assert.equal(unknownMetrics.authUnknown, 2);
  assert.equal(unknownMetrics.authKnown, 0);
  assert.deepEqual(accountMetricDisplay(unknownMetrics), { value: "—", tone: "neutral" });
  const pending = platformMetricSummary(makeCenter({
    platforms: [{ ...makeCenter().platforms[0], auth: "suspended" }],
  }));
  assert.equal(pending.authSuspended, 1);
  assert.equal(pending.authExpired, 0);
  assert.deepEqual(accountMetricDisplay(pending), { value: "0 / 1", tone: "warn" });
  const signedInOnly = makeCenter({
    platforms: [{ ...makeCenter().platforms[0], auth: "ok" }],
  });
  assert.deepEqual(accountMetricDisplay(platformMetricSummary(signedInOnly)), {
    value: "1 / 1",
    tone: "ok",
  });
  assert.deepEqual(summaryCounts(center, 2), {
    authOk: 1,
    connected: 4,
    rooms: 4,
    live: 2,
    recording: 1,
    pending: 2,
  });
  assert.equal(incompletePendingLabel(0), "—");
  assert.equal(incompletePendingLabel(2), "2+");
});

test("platform recordings action switches to active recordings only and can be restored", () => {
  const center = makeCenter({
    running: [
      makeRun({ id: "session:rec", room: makeRoom({ platform: "bilibili" }), state: "recording", stage: "recording" }),
      makeRun({ id: "session:starting", room: makeRoom({ platform: "bilibili", id: "room-2" }), state: "recording", stage: "starting" }),
      makeRun({ id: "session:post", room: makeRoom({ platform: "bilibili", id: "room-3" }), state: "running", stage: "postprocessing" }),
      makeRun({ id: "session:other", room: makeRoom({ platform: "douyu", id: "room-4" }), state: "recording", stage: "recording" }),
    ],
  });
  const filters = showRecordingsFilters("bilibili");
  assert.deepEqual(filters, {
    query: "",
    platform: "bilibili",
    roomId: null,
    kind: "all",
    result: "all",
    recordingsOnly: true,
  });
  assert.equal(isActualRecordingRun(center.running[0]), true);
  assert.equal(isActualRecordingRun(center.running[1]), false);
  assert.equal(isActualRecordingRun(center.running[2]), false);
  const filtered = filterRuns(center.running, "running", filters, (p) => p);
  assert.deepEqual(filtered.map((run) => run.id), ["session:rec"]);
  assert.equal(normalizePlatformFilter("bilibili", center), "bilibili");
  assert.equal(normalizePlatformFilter("legacy_platform", center), null);
});

test("attentionRuns complete global recent failures and locations without mixing into ordinary history", () => {
  const historyFailed = makeRun({
    id: "session:hist-fail",
    state: "failed",
    endedAt: 1900,
    failedRecently: true,
    room: makeRoom({ platform: "bilibili", id: "room-1" }),
  });
  const historyOk = makeRun({ id: "session:hist-ok", state: "done", endedAt: 1800 });
  const attentionFailed = makeRun({
    id: "session:page-out",
    state: "failed",
    endedAt: 1850,
    failedRecently: true,
    room: makeRoom({ platform: "douyu", id: "room-2", hostName: "场外主播" }),
    tasks: [makeTask({ id: "task-out", kind: "post", state: "failed", sessionId: "sess-out" })],
  });
  const duplicate = { ...historyFailed, id: "session:hist-fail" };
  const center = makeCenter({
    summary: { ...makeCenter().summary, failed: 2 },
    history: [historyFailed, historyOk],
    attentionRuns: [attentionFailed, duplicate],
  });
  assert.deepEqual(attentionRunsOf(center).map((run) => run.id), ["session:page-out", "session:hist-fail"]);
  assert.deepEqual(historyWithAttention(center).map((run) => run.id), [
    "session:hist-fail",
    "session:hist-ok",
    "session:page-out",
  ]);
  assert.deepEqual(allLocationRuns(center).map((run) => run.id), [
    "session:hist-fail",
    "session:hist-ok",
    "session:page-out",
  ]);
  assert.equal(findRunInCenter(center, "session:page-out"), attentionFailed);
  assert.equal(findRunForHit({ runId: "session:page-out", taskId: "task-out", sessionId: "sess-out", groupId: null, roomId: "room-2", platform: "douyu", roomKey: null }, allLocationRuns(center)), attentionFailed);

  const recentFilters = { ...DEFAULT_FILTERS, result: "recentFailed" };
  assert.deepEqual(
    filterRuns(historyWithAttention(center), "history", recentFilters, (p) => p).map((run) => run.id),
    ["session:hist-fail", "session:page-out"],
  );
  assert.deepEqual(
    filterRuns(historyWithAttention(center), "history", { ...recentFilters, platform: "douyu" }, (p) => p).map((run) => run.id),
    ["session:page-out"],
  );
  assert.deepEqual(
    filterRuns(historyWithAttention(center), "history", { ...recentFilters, roomId: "room-1" }, (p) => p).map((run) => run.id),
    ["session:hist-fail"],
  );
  // 普通历史页与计数不被 attentionRuns 混入。
  assert.deepEqual(
    filterRuns(center.history, "history", { ...DEFAULT_FILTERS, result: "recentFailed" }, (p) => p).map((run) => run.id),
    ["session:hist-fail"],
  );
  assert.equal(tabCounts(center, 0).history, 2);
  assert.equal(recentFailureCount(historyWithAttention(center), { platform: null, roomId: null }), 2);
  assert.equal(recentFailureCount(historyWithAttention(center), { platform: "douyu", roomId: null }), 1);
  assert.deepEqual(revealRouteForRun(attentionFailed, center), { tab: "history", result: "recentFailed" });
  assert.deepEqual(revealRouteForRun(historyFailed, center), { tab: "history", result: "all" });
  assert.deepEqual(revealRouteForRun(historyOk, center), { tab: "history", result: "all" });
  assert.equal(tabForRun(attentionFailed, center), "history");
});

test("out-of-page pending attention runs locate in pending while recent failures stay in recentFailed", () => {
  const historyFailed = makeRun({
    id: "session:hist",
    state: "failed",
    failedRecently: true,
    room: makeRoom({ platform: "bilibili", id: "room-1" }),
  });
  const historyOld = makeRun({
    id: "session:old",
    state: "failed",
    failedRecently: false,
    room: makeRoom({ platform: "bilibili", id: "room-3" }),
  });
  const interrupted = makeRun({
    id: "session:attention-interrupted",
    state: "interrupted",
    failedRecently: false,
    room: makeRoom({ platform: "douyu", id: "room-2" }),
  });
  const attentionFailed = makeRun({
    id: "session:attention-failed",
    state: "failed",
    failedRecently: true,
    room: makeRoom({ platform: "douyu", id: "room-4" }),
  });
  const center = makeCenter({
    history: [historyFailed, historyOld],
    attentionRuns: [interrupted, attentionFailed, { ...historyFailed }],
  });
  assert.equal(isAttentionOnlyRun(interrupted, center), true);
  assert.equal(isAttentionOnlyRun(attentionFailed, center), true);
  assert.equal(isAttentionOnlyRun(historyFailed, center), false);
  // recentFailed 仅收近 24h 失败；页外待处理关联不混入普通历史视图。
  const recentFilters = { ...DEFAULT_FILTERS, result: "recentFailed" };
  assert.deepEqual(
    filterRuns(historyWithAttention(center), "history", recentFilters, (p) => p).map((run) => run.id),
    ["session:hist", "session:attention-failed"],
  );
  assert.equal(
    filterRuns(historyWithAttention(center), "history", { ...recentFilters, platform: "douyu" }, (p) => p)[0]?.id,
    "session:attention-failed",
  );
  assert.equal(recentFailureCount(historyWithAttention(center), { platform: null, roomId: null }), 2);
  assert.equal(recentFailureCount(historyWithAttention(center), { platform: "douyu", roomId: null }), 1);
  // 非近 24h 失败的页外待处理关联直接回待处理定位，而不是 recentFailed。
  assert.deepEqual(revealRouteForRun(attentionFailed, center), {
    tab: "history",
    result: "recentFailed",
  });
  assert.equal(tabForRun(attentionFailed, center), "history");
  assert.deepEqual(revealRouteForRun(interrupted, center), { tab: "pending", result: "all" });
  assert.equal(tabForRun(interrupted, center), "pending");
  assert.equal(findRunInCenter(center, interrupted.id), interrupted);
  assert.equal(findRunInCenter(center, attentionFailed.id), attentionFailed);
  // 普通历史计数与分页数据不混入 attention 场次。
  assert.equal(tabCounts(center, 0).history, 2);
  assert.equal(center.history.some((run) => run.id === interrupted.id), false);
});

test("queued waits do not invent entry time from startedAt and reject non-positive queuedAt", () => {
  const withTime = makeRun({
    id: "session:q-time",
    state: "queued",
    tasks: [makeTask({ state: "queued", queuedAt: 1200, startedAt: 100 })],
  });
  const noTime = makeRun({
    id: "session:q-unknown",
    state: "queued",
    tasks: [makeTask({ state: "queued", queuedAt: null, startedAt: 100 })],
  });
  const zeroTime = makeRun({
    id: "session:q-zero",
    state: "queued",
    tasks: [makeTask({ state: "queued", queuedAt: 0, startedAt: 100 })],
  });
  const negativeTime = makeRun({
    id: "session:q-negative",
    state: "queued",
    tasks: [makeTask({ state: "queued", queuedAt: -50, startedAt: 100 })],
  });
  assert.equal(validQueuedAt(0), null);
  assert.equal(validQueuedAt(-1), null);
  assert.equal(validQueuedAt(Number.NaN), null);
  assert.equal(validQueuedAt(Number.POSITIVE_INFINITY), null);
  assert.equal(validQueuedAt(1200), 1200);
  assert.equal(queuedAtOf(noTime), null);
  assert.equal(queuedAtOf(zeroTime), null);
  assert.equal(queuedAtOf(negativeTime), null);
  assert.equal(queuedWaitSeconds(noTime, 2000), null);
  assert.equal(queuedWaitSeconds(zeroTime, 2000), null);
  assert.equal(queuedWaitSeconds(withTime, 2000), 800);
  assert.deepEqual(
    sortRuns([zeroTime, noTime, negativeTime, withTime], "queued", { key: "wait", dir: "desc" }, (p) => p, 2000).map((run) => run.id),
    ["session:q-time", "session:q-zero", "session:q-unknown", "session:q-negative"],
  );
});

test("task center assembly keeps real IPC, polling, confirmation and native page pieces", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const tasksPage = read("src/features/tasks/TasksPage.tsx");
  const taskList = read("src/features/tasks/TaskList.tsx");
  const rows = read("src/features/tasks/TaskListRows.tsx");
  const actions = read("src/features/tasks/TaskActions.tsx");
  const css = read("src/features/tasks/tasksPage.css");

  // 主页面负责标题、五项全局汇总、平台组件、列表与底部系统状态。
  assert.match(tasksPage, /import PlatformOverview from "\.\/PlatformOverview"/);
  assert.match(tasksPage, /import TaskDetailDrawer from "\.\/TaskDetailDrawer"/);
  assert.match(tasksPage, /import TaskEventSearchDialog from "\.\/TaskEventSearchDialog"/);
  assert.match(tasksPage, /summaryCounts\(center, autoMergeUnavailable \? 0 : allAutoMergeTodos\.length\)/);
  assert.match(tasksPage, /platformMetricSummary\(center\)/);
  assert.match(tasksPage, /<h1 className="sr-only">\{t\("tasks\.title"\)\}<\/h1>/);
  assert.match(tasksPage, /tasks-kpi/);
  assert.match(tasksPage, /tasks-topline/);
  assert.match(tasksPage, /tasks-top-actions/);
  assert.match(tasksPage, /tasks-statusbar/);
  assert.match(tasksPage, /pollWhileVisible\(load, 2000, onWindowVisibility\)/);
  assert.match(tasksPage, /taskRunEvents\(/);
  assert.match(tasksPage, /createAutoMergeRefresh\(/);
  assert.match(tasksPage, /onAutoMergeChanged\(/);
  assert.match(tasksPage, /HISTORY_PAGE = 100/);
  assert.match(tasksPage, /HISTORY_MAX = 1_000/);
  assert.match(tasksPage, /EVENT_PAGE = 200/);
  assert.match(tasksPage, /key=\{selected\.id\}/);
  assert.match(tasksPage, /initialTab=\{detailTab\}/);
  assert.match(tasksPage, /const \[locatedEventId, setLocatedEventId\] = useState<number \| undefined>\(undefined\)/);
  assert.match(tasksPage, /setLocatedEventId\(hit\.id\)/);
  assert.match(tasksPage, /initialEventId=\{locatedEventId\}/);
  assert.ok((tasksPage.match(/setLocatedEventId\(undefined\)/g) ?? []).length >= 3);
  assert.match(tasksPage, /const clearRunSelection = useCallback\([\s\S]*?setLocatedEventId\(undefined\)/);
  assert.match(tasksPage, /const openRun = useCallback\([\s\S]*?setLocatedEventId\(undefined\)/);
  assert.match(tasksPage, /const openRunFromPlatform = useCallback\([\s\S]*?setLocatedEventId\(undefined\)/);
  assert.match(tasksPage, /const clearRunSelection = useCallback/);
  assert.match(tasksPage, /selectionAutoCloseReason\(/);
  assert.match(tasksPage, /selectionAutoCloseReturnsPlatformFocus\(reason\)/);
  assert.match(tasksPage, /platformIds=\{platformIds\}/);
  assert.match(tasksPage, /knownPlatformIds\(center\)/);
  assert.match(tasksPage, /validateActionRequest\(request, run, recording\)/);
  assert.match(tasksPage, /retryRevealState\(filtersRef\.current, beforeRun\)/);
  assert.match(tasksPage, /onOpenRun=\{openRunFromPlatform\}/);
  assert.match(tasksPage, /const openRunFromPlatform = useCallback/);
  assert.match(tasksPage, /await recordStop\(roomId, request\.recordingSessionId\)/);
  assert.match(tasksPage, /!expectedSessionId \|\|\s*!expectedSessionId\.trim\(\)/);
  assert.match(tasksPage, /recording\.sessionId !== expectedSessionId/);
  assert.doesNotMatch(tasksPage, /await recordStop\(roomId\)/);
  assert.match(tasksPage, /await postCancel\(task\.sessionId, task\.kind === "merge" \? undefined : task\.id\)/);
  assert.match(tasksPage, /await finalizeRetry\(task\.sessionId\)/);
  assert.match(tasksPage, /await postRetry\(task\.sessionId, \{/);
  assert.match(tasksPage, /sessionBurnRetry\(task\.sessionId\)/);
  assert.match(tasksPage, /eventLocateMissing/);
  assert.match(tasksPage, /setSearchOpen\(true\)/);
  assert.match(tasksPage, /allLocationRuns\(centerNow\)/);
  assert.match(tasksPage, /allLocationRuns\(latestCenter\)/);
  assert.match(tasksPage, /revealRouteForRun\(run, centerNow\)/);
  assert.doesNotMatch(tasksPage, /function PlatformCard|function RunCard|function DetailDrawer|function EventSearchDialog|function IncidentRow/);

  // 主面板清理规划/概念措辞，接入新平台信号与全局 attentionRuns。
  assert.doesNotMatch(tasksPage, /拟接入|规划|概念|planned|concept/i);
  assert.match(tasksPage, /viewsUnavailable=\{viewsUnavailable\}/);
  assert.match(tasksPage, /stale=\{stale\}/);
  assert.match(tasksPage, /onShowRecordings=\{showPlatformRecordings\}/);
  assert.match(tasksPage, /showRecordingsFilters\(valid\)/);
  assert.match(tasksPage, /revealRouteForRun\(run, centerNow\)/);
  assert.match(tasksPage, /setStale\(true\)/);
  assert.match(tasksPage, /setViewsUnavailable\(true\)/);
  assert.match(tasksPage, /setAutoMergeUnavailable\(true\)/);
  assert.match(tasksPage, /Promise\.allSettled\(\[/);
  assert.match(tasksPage, /const currentViews = viewsUnavailable \? EMPTY_VIEWS : views;/);
  assert.match(tasksPage, /const isBusy = useCallback\(\s*\(key: string\) => stale \|\| busyKeys\.has\(key\)/);
  assert.match(tasksPage, /partialNotices\.length > 0/);
  assert.match(tasksPage, /if \(!isTauri\(\)\) \{[\s\S]*?setUnsupported\(true\);[\s\S]*?return \{ ok: false, stale: false \};/);
  assert.match(tasksPage, /t\("tasks\.desktopOnlyTitle"\)/);
  assert.match(tasksPage, /confirmCancelLineNoProgress/);
  assert.match(tasksPage, /confirmQueueNoTimeLine/);
  assert.match(rows, /queuedAtUnknown/);
  assert.match(rows, /waitingSlotUnknown/);
  assert.match(rows, /detectedTime/);
  assert.match(rows, /validQueuedAt\(task\?\.queuedAt\)/);
  assert.doesNotMatch(rows, /task\?\.queuedAt \?\? task\?\.startedAt/);
  assert.doesNotMatch(rows, /queuedAt \?\? .*startedAt/);
  assert.match(taskList, /historyWithAttention\(center\)/);
  assert.match(taskList, /filters\.result === "recentFailed" \? historyAttentionBase : historyBase/);
  assert.match(taskList, /matchesHistoryResult\(run, filters\.result\)/);
  assert.match(taskList, /const allRuns = useMemo\(\(\) => allLocationRuns\(center\), \[center\]\)/);
  assert.match(taskList, /autoMergeUnavailable/);
  assert.match(taskList, /onExitRecordingsOnly/);
  assert.match(taskList, /tasks-inline-unavailable/);
  assert.match(taskList, /accountAllowed=/);
  assert.match(taskList, /recentFailedGlobalTotal/);
  assert.match(
    taskList,
    /const pendingCountLabel = autoMergeUnavailable\s*\? incompletePendingLabel\(counts\.pending\)\s*: String\(counts\.pending\)/,
  );
  assert.match(
    taskList,
    /const pendingUnavailableTotal =\s*tab === "pending" && autoMergeUnavailable \? pendingCountLabel : null/,
  );
  assert.match(taskList, /totalDisplay/);
  assert.match(
    taskList,
    /tab === "history" && filters\.result !== "recentFailed" && center\.historyHasMore/,
  );
  assert.match(tasksPage, /accountMetricDisplay\(metrics\)/);
  assert.match(tasksPage, /incompletePendingLabel\(summary\.pending\)/);
  assert.match(tasksPage, /validQueuedAt\(task\.queuedAt\)/);
  assert.match(tasksPage, /revealRouteForRun\(fresh, freshCenter\)/);
  assert.match(
    tasksPage,
    /transitionSelection\(\s*previousSelection,\s*nextRuns,\s*previousRuns,\s*startingHandoffRef\.current,\s*\)/,
  );
  assert.match(tasksPage, /startingHandoffRef\.current = transition\.memory;/);
  assert.match(tasksPage, /selectedIdRef\.current = transition\.selectedId;/);
  assert.doesNotMatch(tasksPage, /setSelectedId\(\(current\)/);
  const openRunStart = tasksPage.indexOf("const openRun = useCallback");
  const openRunEnd = tasksPage.indexOf("const openRunFromPlatform", openRunStart);
  assert.ok(openRunStart > 0 && openRunEnd > openRunStart);
  assert.doesNotMatch(tasksPage.slice(openRunStart, openRunEnd), /recordingsReturnRef/);

  // 列表保留四页签、筛选排序、历史虚拟滚动、加载更多、待办与确认框。
  assert.match(taskList, /role="tablist"/);
  assert.match(taskList, /role="tab"/);
  assert.match(taskList, /aria-controls="tasks-table-body"/);
  assert.match(taskList, /role="columnheader"/);
  assert.match(taskList, /aria-sort=/);
  assert.equal((taskList.match(/label: "actions", align: "right"/g) ?? []).length, 4);
  assert.match(css, /\.tasks-th:last-child\s*\{\s*padding-right:\s*0;/);
  assert.match(taskList, /historyStart \* historyRowHeight/);
  assert.match(taskList, /historyTotal - historyEnd/);
  assert.match(taskList, /onLoadMore/);
  // 历史加载更多/上限提示并入同一底栏，保留计数与范围提示，不再单独占一行。
  const footStart = taskList.indexOf('className="tasks-panel-foot"');
  const footEnd = taskList.indexOf("</section>", footStart);
  assert.ok(footStart > 0 && footEnd > footStart);
  const foot = taskList.slice(footStart, footEnd);
  assert.match(foot, /tasks-foot-summary/);
  assert.match(foot, /tasks-foot-scope" title=\{scopeText\}/);
  assert.match(foot, /tasks-foot-action/);
  assert.match(foot, /onClick=\{onLoadMore\}/);
  assert.match(foot, /tasks\.historyMax/);
  assert.doesNotMatch(taskList, /className="tasks-load-more"/);
  assert.match(taskList, /pendingRecentFailures/);
  assert.match(taskList, /label=\{t\("tasks\.searchAriaLabel"\)\}/);
  assert.match(taskList, /aria-label=\{t\("tasks\.searchAriaLabel"\)\}/);
  assert.match(taskList, /placeholder=\{t\("tasks\.searchPlaceholder"\)\}/);
  assert.match(taskList, /AutoMergeTodos/);
  assert.match(taskList, /tasks-foot-scope|scopeText/);
  assert.match(actions, /role="alertdialog"/);
  assert.match(rows, /data-task-id=/);
  assert.match(rows, /onClick=\{onOpen\}/);

  // 用户最后修订：任务中心状态文字前没有装饰圆点、圆形占位、• 或 CSS 伪元素圆点。
  for (const [name, source] of [
    ["TasksPage.tsx", tasksPage],
    ["TaskList.tsx", taskList],
    ["TaskListRows.tsx", rows],
    ["TaskActions.tsx", actions],
  ]) {
    assert.doesNotMatch(source, /[•●◦∙]/, `${name} decorative bullet`);
    assert.doesNotMatch(source, /aria-hidden[^>]*rounded-full|rounded-full[^>]*aria-hidden/, `${name} decorative dot span`);
  }
  assert.doesNotMatch(css, /::before|::after|content:\s*["']/);
  assert.doesNotMatch(css, /(?:background|color):\s*#[0-9a-fA-F]{3,8}/);
  // 语义色状态需覆盖行内基础色，且紧凑模式不丢失。
  for (const [tone, token] of [
    ["text-live", "--c-live"],
    ["text-rec", "--c-rec"],
    ["text-warn", "--c-warn"],
    ["text-ok", "--c-ok"],
  ]) {
    assert.match(
      css,
      new RegExp(
        `\\.tasks-line-main\\.${tone},\\s*\\.tasks-line-sub\\.${tone},\\s*\\.tasks-stage-detail\\.${tone} \\{\\s*color: var\\(${token}\\);`,
      ),
      `${tone} should keep its semantic color`,
    );
  }
  // 矮窗口下空态横向紧凑、隐藏插图，并保持 56px 行高；历史分页动作并入底栏。
  assert.match(css, /\.tasks-row \{[^}]*height: 56px;/);
  assert.match(css, /\.tasks-foot-action button \{\s*min-height: 22px;\s*height: 22px;/);
  assert.match(
    css,
    /\.tasks-foot-scope \{\s*flex: 1 1 auto;\s*overflow: hidden;\s*min-width: 0;/,
  );
  assert.doesNotMatch(css, /\.tasks-load-more/);
  assert.match(css, /@media \(max-height: 760px\) \{\s*\/\* 矮窗口空态[\s\S]*?\.tasks-body-empty \{\s*height: 100%;\s*min-height: 0;/);
  assert.match(css, /\.tasks-body-empty > div \{\s*flex-direction: row;/);
  assert.match(css, /\.tasks-body-empty > div > span \{\s*display: none;/);
  // 761–895px 普通桌面高度复用紧凑留白，省出至少 24px 给列表。
  assert.match(
    css,
    /@media \(min-width: 901px\) and \(min-height: 761px\) and \(max-height: 895px\) \{\s*\.tasks-main \{\s*gap: 5px;\s*padding: 8px 20px 3px;\s*\}\s*\.tasks-tabs \{\s*height: 34px;\s*\}[\s\S]*?\.tasks-toolbar \{\s*padding: 3px 12px;\s*min-height: 34px;\s*\}[\s\S]*?\.tasks-table-head \{\s*min-height: 26px;/,
  );
});

test("pending merge area and empty state keep valid table ARIA and lifecycle", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const list = read("src/features/tasks/TaskList.tsx");
  const css = read("src/features/tasks/tasksPage.css");
  // 合并待办区移到 role="table" 外部，不再在 6 列表格里放单格行；空态用完整 row/cell 跨列。
  const tableStart = list.indexOf('className="tasks-table" role="table"');
  const mergeStart = list.indexOf('className={cx("tasks-merge-wrap"');
  const mergeTagStart = list.lastIndexOf("<div", mergeStart);
  assert.ok(tableStart > 0 && mergeStart > tableStart);
  const pendingBlockStart = list.indexOf('{tab === "pending" ? (', tableStart);
  assert.ok(pendingBlockStart > tableStart && pendingBlockStart <= mergeTagStart);
  const tableToMerge = list.slice(tableStart, pendingBlockStart);
  assert.match(tableToMerge, /<\/div>\s*<\/div>\s*<\/div>\s*$/);
  const mergeBlock = list.slice(mergeTagStart, list.indexOf('className="tasks-panel-foot"', mergeStart));
  assert.doesNotMatch(mergeBlock, /role="row"/);
  assert.doesNotMatch(mergeBlock, /role="cell"/);
  assert.match(mergeBlock, /<AutoMergeTodos/);
  assert.match(list, /<div role="row">\s*<div\s*role="cell"\s*aria-colspan=\{columns\.length\}\s*className="tasks-body-empty"/);
  // pending 页签常驻挂载 AutoMergeTodos（即使空/不可用/被筛选隐藏），保住预检与合并弹窗生命周期。
  assert.match(
    list,
    /tab === "pending" \? \(\s*<div className=\{cx\("tasks-merge-wrap", mergeBoxEmpty && "is-empty"\)\}>[\s\S]*?<AutoMergeTodos\s+items=\{showAutoMerge && !autoMergeUnavailable \? autoMergeTodos : \[\]\}/,
  );
  assert.match(css, /\.tasks-merge-wrap\.is-empty \{\s*display: none;\s*border-top: 0;/);
  assert.match(list, /const mergeBoxEmpty =\s*!autoMergeUnavailable &&\s*!\(showAutoMerge && !autoMergeUnavailable && autoMergeTodos\.length > 0\);/);
});

test("narrow English layout keeps platform columns and task top bar from clipping", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const overview = read("src/features/tasks/PlatformOverview.tsx");
  const overviewCss = read("src/features/tasks/PlatformOverview.css");
  const tasksCss = read("src/features/tasks/tasksPage.css");
  const widthsStart = overview.indexOf("const COLUMN_WIDTHS = [");
  const widthsEnd = overview.indexOf("];", widthsStart);
  const widths = [...overview.slice(widthsStart, widthsEnd).matchAll(/"([\d.]+)%"/g)].map(
    (match) => Number(match[1]),
  );
  assert.equal(widths.length, 13);
  assert.equal(widths.reduce((sum, value) => sum + value, 0), 100);
  assert.ok(widths[1] >= 8, "login/sign-in column widened for English Signed out/Expired labels");
  assert.ok(widths[5] >= 5 && widths[6] >= 5.5 && widths[8] >= 5.5, "narrow status columns keep room for English headers");
  assert.ok(widths[10] >= 8.5, "rate column still fits percentages and latency");
  assert.match(overviewCss, /\.po-table thead th \{[\s\S]*?overflow: hidden;[\s\S]*?text-overflow: ellipsis;/);
  assert.match(tasksCss, /@media \(max-width: 1180px\) \{\s*\.tasks-kpi \{\s*flex-basis: 100%;/);
  assert.match(tasksCss, /@media \(max-width: 1180px\) \{[\s\S]*?\.tasks-top-actions \{\s*flex: 1 1 100%;/);
});

test("task page top bar removes title row and keeps five inline KPIs with actions", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const tasksPage = read("src/features/tasks/TasksPage.tsx");
  const css = read("src/features/tasks/tasksPage.css");

  // 可见标题行已取消，仅保留读屏标题；快照时间只出现在底部状态栏。
  assert.match(tasksPage, /<h1 className="sr-only">\{t\("tasks\.title"\)\}<\/h1>/);
  assert.doesNotMatch(tasksPage, /tasks-title|tasks-head\b|tasks-head-actions|tasks-snapshot/);
  const topbar = tasksPage.slice(
    tasksPage.indexOf('<div className="tasks-topline">'),
    tasksPage.indexOf('<div className="tasks-platform">'),
  );
  assert.ok(topbar.length > 0, "top bar should sit above platform overview");
  assert.doesNotMatch(topbar, /snapshotText|snapshotUpdated/);
  assert.equal((tasksPage.match(/\{snapshotText\}/g) ?? []).length, 1);
  assert.match(tasksPage, /<span className="tasks-status-snapshot">\{snapshotText\}<\/span>/);

  // 五项统计与检索事件/刷新同栏；按钮保留原有处理，未把未就绪分支的禁用态带回。
  assert.match(topbar, /kpiItems\.map/);
  assert.match(topbar, /<div className="tasks-top-actions">[\s\S]*t\("tasks\.eventSearch"\)[\s\S]*t\("tasks\.refresh"\)/);
  assert.match(
    topbar,
    /onClick=\{\(\) => \{\s*cancelTaskFocusReturn\(\);\s*setSearchOpen\(true\);\s*\}\}/,
  );
  assert.match(topbar, /onClick=\{\(\) => void refresh\(\)\}/);
  assert.doesNotMatch(tasksPage, /disabled=\{!ready\}/);
  assert.match(tasksPage, /const kpiItems = \[[\s\S]*?key: "accounts"[\s\S]*?key: "rooms"[\s\S]*?key: "live"[\s\S]*?key: "recording"[\s\S]*?key: "pending"/);

  // 每项图标、文案、数值与单位横向同排且不截断、不缩小字号。
  const itemCss = css.slice(css.indexOf(".tasks-kpi-item {"), css.indexOf(".tasks-kpi-item:focus-visible")).replace(/\s+/g, " ");
  assert.match(itemCss, /display: inline-flex/);
  assert.match(itemCss, /white-space: nowrap/);
  assert.doesNotMatch(itemCss, /text-overflow|overflow: hidden|min-width: 0/);
  assert.doesNotMatch(css, /\.tasks-kpi-value \{[^}]*font-size: var\(--text-heading\)/);
  assert.doesNotMatch(css, /\.tasks-head\b|\.tasks-title\b|\.tasks-kpi-cell\b/);

  // 登录未知与确认在播的未确认房间保留在提示中，不再显示“已接入”或内联未确认计数。
  assert.doesNotMatch(tasksPage, /tasks\.kpiConnected/);
  assert.match(tasksPage, /metrics\.authUnknown > 0[\s\S]*?t\("tasks\.kpiUnknownUnit", \{ n: metrics\.authUnknown \}\)/);
  const live = tasksPage.slice(tasksPage.indexOf('key: "live"'), tasksPage.indexOf('key: "recording"'));
  assert.match(live, /unit: null/);
  assert.doesNotMatch(live, /kpiUnconfirmedUnit/);
  assert.match(tasksPage, /pendingRooms > 0[\s\S]*?t\("tasks\.kpiLiveHint"\)[\s\S]*?t\("tasks\.kpiUnconfirmedUnit", \{[\s\S]*?n: pendingRooms/);
});

test("task list rows, headers and dialogs keep full hover text and wrap long content", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const list = read("../src/features/tasks/TaskList.tsx");
  const actions = read("../src/features/tasks/TaskActions.tsx");
  const mergeTodos = read("../src/features/tasks/AutoMergeTodos.tsx");
  const searchDialog = read("../src/features/tasks/TaskEventSearchDialog.tsx");
  const css = read("../src/features/tasks/tasksPage.css");

  // 表头、筛选筹码截断时都有完整 title，列头不再挤出相邻列。
  assert.match(list, /<span className="tasks-th-label" title=\{label\}>\{label\}<\/span>/);
  assert.match(list, /title=\{t\("tasks\.roomFilterChip", \{ room: roomLabel \?\? t\("watch\.unknownRoom"\) \}\)\}/);
  assert.match(list, /roomFilterLabel\(filters\.roomId, views, allRuns\)/);
  assert.match(css, /\.tasks-th-label \{\s*min-width: 0;\s*overflow: hidden;\s*text-overflow: ellipsis;\s*white-space: nowrap;/);
  assert.match(css, /\.tasks-sort-btn \{[^}]*min-width: 0;[^}]*max-width: 100%;/);
  assert.match(css, /\.tasks-filter-chip > span \{\s*min-width: 0;\s*overflow: hidden;\s*text-overflow: ellipsis;/);
  assert.match(css, /\.tasks-detail-clamp \{[^}]*overflow-wrap: anywhere;/);
  assert.match(css, /\.tasks-toolbar-right \{[^}]*flex-wrap: wrap;/);

  // 行内截断信息全部保留悬停文本；排队的等待类型/原因与详情一致。
  assert.match(rows, /title=\{stageTitle\}/);
  assert.match(rows, /title=\{startTitle\}/);
  assert.match(rows, /title=\{roomKeyText\}/);
  assert.match(rows, /title=\{queuedKindText\}/);
  assert.match(rows, /title=\{queuedDetail\}/);
  assert.match(rows, /title=\{sizeSub\}/);
  assert.match(rows, /title=\{incidentRoomMeta\}/);
  assert.match(rows, /title=\{tag\.label\}/);
  // 录制中列表与详情都显示开录时间；只有没有录制快照时才回退到开播时间。
  assert.match(rows, /roomTimeLabel\(view\.room, recording, undefined\)/);
  assert.match(rows, /recordingStart != null/);
  assert.match(rows, /key: "monitor\.timeRecordingStart", seconds: recordingStart/);
  // 单独收尾与详情共用 runStatus，收尾同时处理分段时优先展示当前作业。
  assert.match(rows, /const isFinalizingState = run\.state === "finalizing" && !autoPost;/);
  assert.match(rows, /const showStatusLabel = isRecordingState \|\| isFinalizingState;/);
  assert.match(rows, /showStatusLabel \? status\.label : stageTitle/);
  // 起点渲染：starting 阶段缺失真实开播时间不能把每拍刷新的占位 startedAt 当开始时间。
  assert.match(rows, /run\.stage === "starting" \? null : run\.startedAt/);
  // 规格待确认文案由 TaskSpec 显示，不再叠加重复的“待确认”标签。
  assert.match(rows, /tags\.length === 0 && !hasKnownSpec && runSpec == null/);
  assert.match(rows, /recordingQualityState\(recording\)/);

  // 确认框、自动合并待办与事件检索的长标题/错误/标识不溢出，截断项可悬停查看全文。
  assert.match(actions, /className="tasks-confirm-host" title=\{request\.host\}/);
  assert.match(actions, /className="tasks-confirm-title" title=\{request\.title \|\| "—"\}/);
  assert.match(mergeTodos, /flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0\.5/);
  assert.match(mergeTodos, /wrap-anywhere text-right text-meta text-faint/);
  assert.match(mergeTodos, /min-w-0 wrap-anywhere text-meta leading-4 text-muted/);
  assert.match(searchDialog, /min-w-0 truncate"\s*title=\{hit\.runId \?\? hit\.taskId \?\? undefined\}/);
  assert.match(searchDialog, /whitespace-pre-line break-words wrap-anywhere text-caption leading-5/);
});

test("history virtual list reveals off-screen selected rows without seizing user scroll", () => {
  const base = { rowHeight: 56, scrollTop: 0, viewportHeight: 420, totalRows: 30 };
  // 已在视口内的行保持原位，点击当前可见行不跳动。
  assert.equal(historyRevealScrollTop({ ...base, index: 2 }), null);
  // 下方未渲染的行滚动到视口内，目标行完整可见。
  const below = historyRevealScrollTop({ ...base, index: 15 });
  assert.ok(below != null && below > 0);
  assert.ok(below <= 15 * base.rowHeight);
  assert.ok(below + base.viewportHeight >= 15 * base.rowHeight + base.rowHeight);
  // 向上定位时从当前位置滚回上方行。
  const above = historyRevealScrollTop({ ...base, index: 1, scrollTop: 600 });
  assert.ok(above != null && above >= 0 && above < 600);
  assert.ok(above + base.viewportHeight >= 2 * base.rowHeight);
  // 列表末尾限制在最大滚动范围内。
  assert.equal(
    historyRevealScrollTop({ ...base, index: 29 }),
    Math.max(0, base.totalRows * base.rowHeight - base.viewportHeight),
  );
  // 已经完整可见时返回 null；无效参数不滚动。
  assert.equal(historyRevealScrollTop({ ...base, index: 10, scrollTop: 10 * 56 - 100 }), null);
  assert.equal(historyRevealScrollTop({ ...base, index: -1 }), null);
  assert.equal(historyRevealScrollTop({ ...base, index: base.totalRows }), null);
  assert.equal(historyRevealScrollTop({ ...base, index: 4, rowHeight: 0 }), null);
  assert.equal(historyRevealScrollTop({ ...base, index: 4, viewportHeight: 0 }), null);
  assert.equal(historyRevealScrollTop({ ...base, index: 4, totalRows: 0 }), null);

  // 同一次选中重复渲染（轮询、用户滚动）不再触发定位；清空后可重新定位同一行。
  const gate = createHistoryRevealGate();
  assert.equal(gate.consume(null), false);
  assert.equal(gate.consume("run-a"), true);
  assert.equal(gate.consume("run-a"), false);
  assert.equal(gate.consume("run-b"), true);
  assert.equal(gate.consume("run-a"), true);
  assert.equal(gate.consume(null), false);
  assert.equal(gate.consume("run-a"), true);

  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const list = read("../src/features/tasks/TaskList.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const css = read("../src/features/tasks/tasksPage.css");
  // 组件实际接入定位门槛与关闭后的可见标记。
  assert.match(list, /historyRevealScrollTop\(/);
  assert.match(list, /createHistoryRevealGate\(\)/);
  assert.match(rows, /data-revealed=/);
  assert.match(css, /data-revealed/);
});

test("history result scope separates loaded outcomes from recent 24h failures", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const list = read("../src/features/tasks/TaskList.tsx");
  const css = read("../src/features/tasks/tasksPage.css");
  const orderStart = list.indexOf("const RESULT_ORDER");
  const orderEnd = list.indexOf("];", orderStart);
  assert.ok(orderStart > 0 && orderEnd > orderStart);
  assert.doesNotMatch(list.slice(orderStart, orderEnd), /recentFailed/);
  // 近 24h 失败走独立入口并带覆盖分页外的范围说明，不在已加载结果分段中。
  assert.match(list, /onFiltersChange\(\{ result: "recentFailed" \}\)/);
  assert.match(list, /t\("tasks\.scopeRecentFailed"\)/);
  assert.match(css, /\.tasks-result-scope\b/);
  assert.match(css, /\.tasks-result-scope-btn\b/);
});

test("task layout keeps search placeholder, status path and English narrow rows readable", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const css = read("../src/features/tasks/tasksPage.css");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");

  // 搜索框比旧 230px 更宽，容纳完整占位符。
  const searchFlex = css.match(/\.tasks-search\s*\{[^}]*flex:\s*0\s+1\s+(\d+)px/);
  assert.ok(searchFlex && Number(searchFlex[1]) >= 260);
  // 底栏路径可标准省略且不再受 300px 死上限限制，完整值保留在 title 中。
  const pathCss = css.match(/\.tasks-status-path\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(pathCss, /display:\s*block;/);
  assert.match(pathCss, /text-overflow:\s*ellipsis;/);
  assert.match(pathCss, /max-width:\s*none;/);
  assert.match(tasksPage, /tasks-status-path/);
  assert.match(tasksPage, /title=\{center\.system\.mediaRoot \|\| undefined\}/);

  // 英文窄窗口：非虚拟化列表行允许换行增高，操作按钮可换行。
  const pendingRowCss =
    css.match(/\.tasks-table\[data-tab="pending"\] \.tasks-row\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(pendingRowCss, /height:\s*auto;/);
  assert.match(pendingRowCss, /min-height:\s*56px;/);
  const actionsCss = css.match(/\.tasks-cell-actions\.is-text\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(actionsCss, /flex-wrap:\s*wrap;/);
  // 长标题/详情截断项保留悬停完整文本。
  for (const titleAttr of [
    "title={roomName}",
    "title={run.room?.title}",
    "title={stageTitle}",
    "title={detail}",
    "title={queuedDetail}",
    "title={resultTitle}",
    "title={type.label}",
  ]) {
    assert.ok(rows.includes(titleAttr), `row keeps hover text ${titleAttr}`);
  }
  assert.match(rows, /const resultTitle = latestIssueTask\s*\?\s*`\$\{result\.label\} · /);
});

test("task page preserves recordings return context across pagination and waits for successful platform snapshot", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const tasksPage = read("src/features/tasks/TasksPage.tsx");
  const memory = read("src/features/tasks/tasksViewMemory.ts");
  assert.match(
    tasksPage,
    /const recordingsReturnRef = useRef<\{ tab: TaskTab; filters: ListFilters \} \| null>\(\s*rememberedView\?\.recordingsReturn \?\? null,\s*\);/,
  );
  assert.match(
    tasksPage,
    /rememberTasksViewIfActive\(!seededView, \{[\s\S]{0,200}recordingsReturn: recordingsReturnRef\.current/,
  );
  assert.match(tasksPage, /const rememberedViewRef = useRef<ReturnType<typeof recallTasksView> \| undefined>\(undefined\);/);
  assert.match(tasksPage, /rememberedViewRef\.current = recallTasksView\(\);/);
  assert.match(tasksPage, /const \[seededView, setSeededView\] = useState\(\(\) => Boolean\(seed\)\)/);
  assert.match(memory, /recordingsReturn\?: \{ tab: TaskTab; filters: ListFilters \} \| null/);
  // 首个快照请求失败时不得用空平台集合清掉恢复的筛选；成功读到平台列表后再校验。
  assert.match(tasksPage, /const \[centerLoaded, setCenterLoaded\] = useState\(false\)/);
  assert.match(tasksPage, /if \(!centerLoaded\) return;/);
  assert.match(tasksPage, /setCenterLoaded\(true\)/);
});

test("new task list copy exists in both locales without leaked CJK in English", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const zh = JSON.parse(read("src/i18n/zh-CN.json"));
  const en = JSON.parse(read("src/i18n/en-US.json"));
  const sources = [
    "src/features/tasks/TasksPage.tsx",
    "src/features/tasks/TaskList.tsx",
    "src/features/tasks/TaskListRows.tsx",
    "src/features/tasks/TaskActions.tsx",
  ];
  const used = new Set();
  for (const file of sources) {
    for (const key of translationKeys(file, read(file))) {
      if (key.startsWith("tasks.")) used.add(key);
    }
  }
  const lookup = (dict, key) => key.split(".").reduce((value, part) => value?.[part], dict);
  const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;
  for (const key of used) {
    const zhValue = lookup(zh, key);
    const enValue = lookup(en, key);
    assert.equal(typeof zhValue, "string", `zh missing ${key}`);
    assert.equal(typeof enValue, "string", `en missing ${key}`);
    assert.doesNotMatch(String(enValue), CJK, `English copy leaks CJK: ${key}`);
    assert.ok(String(enValue).length > 0, `empty English copy: ${key}`);
  }
  for (const key of [
    "tasks.tabRunning",
    "tasks.tabQueued",
    "tasks.tabPending",
    "tasks.tabHistory",
    "tasks.kpiAccounts",
    "tasks.kpiRoomsHint",
    "tasks.colHost",
    "tasks.colStage",
    "tasks.resultInterrupted",
    "tasks.resultRecentFailed",
    "tasks.pendingRecentFailures",
    "tasks.confirmStopTitle",
    "tasks.confirmCancelTitle",
    "tasks.confirmRetryTitle",
    "tasks.eventLocateMissing",
  ]) {
    assert.equal(typeof lookup(zh, key), "string", `zh missing ${key}`);
    assert.equal(typeof lookup(en, key), "string", `en missing ${key}`);
  }
  // 面向普通用户的“场次”措辞中英对应，不再在界面文案里暴露 Run。
  assert.equal(zh.tasks.eventSearchTitle, "跨场次检索事件");
  assert.equal(en.tasks.eventSearchTitle, "Search events across sessions");
  assert.equal(zh.tasks.detailSession, "场次");
  assert.equal(en.tasks.detailSession, "Session");
  assert.match(zh.tasks.eventLocateMissing, /关联的场次/);
  assert.match(en.tasks.eventLocateMissing, /session/);
  assert.doesNotMatch(en.tasks.eventLocateMissing, /\brun\b/i);
  assert.match(zh.tasks.pendingRecentFailuresHint, /场次分组/);
  assert.match(en.tasks.pendingRecentFailuresHint, /session groups/);
  // 近 24h 失败包含有失败记录的部分成功场次、分页外关联场次并按场次去重；英文避免分号。
  for (const [label, value] of [
    ["zh scopeRecentFailed", zh.tasks.scopeRecentFailed],
    ["zh pendingRecentFailuresHint", zh.tasks.pendingRecentFailuresHint],
    ["en scopeRecentFailed", en.tasks.scopeRecentFailed],
    ["en pendingRecentFailuresHint", en.tasks.pendingRecentFailuresHint],
  ]) {
    assert.match(value, /部分成功|partially successful/i, `${label} explains partial successes`);
    assert.match(value, /失败记录|failed records|failure records/i, `${label} explains failed records`);
    assert.match(value, /分页外|beyond the history page/i, `${label} explains off-page scope`);
    assert.match(value, /去重|deduplicated by session/i, `${label} explains session deduplication`);
  }
  assert.match(zh.tasks.scopeRecentFailed, /平台与房间筛选同样生效/);
  assert.match(en.tasks.scopeRecentFailed, /platform and room filters apply/i);
  assert.doesNotMatch(
    `${en.tasks.scopeRecentFailed} ${en.tasks.pendingRecentFailuresHint}`,
    /;/,
    "English 24h failure copy avoids semicolons",
  );
  // 短标签保持紧凑，不因范围说明增加宽度。
  assert.equal(zh.tasks.resultRecentFailed, "近 24h 失败");
  assert.equal(en.tasks.resultRecentFailed, "Failed in 24h");
  assert.equal(zh.tasks.pendingRecentFailures, "近 24 小时失败 {{n}}（按场次）");
  assert.equal(en.tasks.pendingRecentFailures, "Failed in last 24h: {{n}} (by session)");
  // 搜索框英文占位在 1180×680 不截断，同时保留 aria-label。
  assert.equal(en.tasks.searchPlaceholder, "Host, room ID or title");
  assert.equal(en.tasks.searchAriaLabel, "Search host, room ID, or stream title");
  assert.equal(zh.tasks.searchPlaceholder, "搜索主播、房间号或直播标题");
  assert.equal(zh.tasks.searchAriaLabel, "搜索主播、房间号或直播标题");
  // 待处理口径覆盖任务失败、平台/系统告警与待办；近 24h 失败独立统计且允许与待处理重叠。
  assert.match(zh.tasks.kpiPendingHint, /失败的具体任务/);
  assert.match(zh.tasks.kpiPendingHint, /系统告警/);
  assert.match(zh.tasks.kpiPendingHint, /独立统计/);
  assert.match(zh.tasks.kpiPendingHint, /重叠/);
  assert.doesNotMatch(zh.tasks.kpiPendingHint, /平台异常|不混入/);
  assert.match(en.tasks.kpiPendingHint, /failed tasks/i);
  assert.match(en.tasks.kpiPendingHint, /system alerts/i);
  assert.match(en.tasks.kpiPendingHint, /independent count/i);
  assert.match(en.tasks.kpiPendingHint, /overlap/i);
  assert.doesNotMatch(en.tasks.kpiPendingHint, /platform incidents|not added/i);
  assert.match(zh.tasks.pendingRecentFailuresHint, /独立统计/);
  assert.match(zh.tasks.pendingRecentFailuresHint, /重叠/);
  assert.doesNotMatch(zh.tasks.pendingRecentFailuresHint, /不计入待处理/);
  assert.match(en.tasks.pendingRecentFailuresHint, /independent count/i);
  assert.match(en.tasks.pendingRecentFailuresHint, /overlap/i);
  assert.doesNotMatch(en.tasks.pendingRecentFailuresHint, /not added/i);
  assert.equal(zh.tasks.pendingTypeIncident, "平台/系统告警");
  assert.equal(en.tasks.pendingTypeIncident, "Platform/system alert");
  assert.equal(zh.tasks.pendingTypeSystem, "系统告警");
  assert.equal(en.tasks.pendingTypeSystem, "System alert");
  assert.match(zh.tasks.emptyPendingHint, /具体任务失败/);
  assert.match(en.tasks.emptyPendingHint, /Failed tasks/);
  assert.doesNotMatch(zh.tasks.kpiPendingHint + zh.tasks.pendingRecentFailuresHint + zh.tasks.emptyPendingHint, /平台异常/);
  // 主面板指标与新文案不含规划/概念措辞，已登录、确认在播和 ffmpeg 可用。
  for (const [dict, label] of [[zh.tasks, "zh"], [en.tasks, "en"]]) {
    const text = Object.values(dict).map((value) => JSON.stringify(value)).join("\n");
    assert.doesNotMatch(text, /拟接入|规划|概念|planned|concept/i, `${label} tasks copy leaks planning/concept wording`);
  }
  assert.equal(zh.tasks.kpiAccounts, "已登录");
  assert.equal(en.tasks.kpiAccounts, "Signed in");
  assert.equal(zh.tasks.summaryLive, "确认在播");
  assert.equal(en.tasks.summaryLive, "Confirmed live");
  assert.equal(zh.tasks.systemFfmpegOk, "ffmpeg 可用");
  assert.equal(en.tasks.systemFfmpegOk, "ffmpeg available");
  for (const key of [
    "tasks.searchAriaLabel",
    "tasks.kpiUnconfirmedUnit",
    "tasks.kpiUnknownUnit",
    "tasks.kpiAccountsUnknownHint",
    "tasks.kpiPendingUnavailableHint",
    "tasks.partialSnapshotStale",
    "tasks.partialViewsUnavailable",
    "tasks.partialAutoMergeUnavailable",
    "tasks.desktopOnlyTitle",
    "tasks.scopeRecordings",
    "tasks.scopeRecentFailed",
    "tasks.queuedAtUnknown",
    "tasks.waitingSlotUnknown",
    "tasks.detectedTime",
    "tasks.confirmCancelLineNoProgress",
    "tasks.confirmQueueNoTimeLine",
  ]) {
    assert.equal(typeof lookup(zh, key), "string", `zh missing ${key}`);
    assert.equal(typeof lookup(en, key), "string", `en missing ${key}`);
  }
});

test("pending search matches localized visible incident title, type, detail and backoff reason while keeping raw fields", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
  const en = JSON.parse(read("../src/i18n/en-US.json"));
  const lookup = (dict, key) =>
    key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), dict);
  const translateFrom = (dict) => (key, params) => {
    const raw = lookup(dict, key);
    let text = typeof raw === "string" ? raw : key;
    if (params) {
      for (const [name, value] of Object.entries(params)) {
        text = text.replaceAll(`{{${name}}}`, String(value));
      }
    }
    return text;
  };
  const zhT = translateFrom(zh);
  const enT = translateFrom(en);
  const room = makeRoom({
    id: "room-huya",
    platform: "huya",
    roomKey: "1000073",
    hostName: "虎牙主播",
    title: "周五杂谈",
  });
  const mergeRun = makeRun({
    id: "session:s-merge",
    state: "failed",
    bytes: 2048,
    room: makeRoom({ id: "room-merge", platform: "douyu", roomKey: "m-1", hostName: "斗鱼主播" }),
    tasks: [makeTask({ id: "merge-1", kind: "merge", state: "failed", sessionId: "s-merge" })],
  });
  const incidents = [
    makeIncident({
      id: "auth:bilibili",
      code: "login_expired",
      scope: "platform",
      platform: "bilibili",
      roomId: null,
      taskId: null,
      title: "bilibili",
      detail: null,
      action: "open_account",
    }),
    makeIncident({
      id: "system:disk",
      code: "disk_low",
      scope: "system",
      platform: null,
      roomId: null,
      taskId: null,
      title: "/media",
      detail: "123456",
      action: "open_storage",
    }),
    makeIncident({
      id: "system:ffmpeg",
      code: "ffmpeg_missing",
      scope: "system",
      platform: null,
      roomId: null,
      taskId: null,
      title: "ffmpeg",
      detail: null,
      action: "open_storage",
    }),
    makeIncident({
      id: "backoff:room-huya",
      code: "monitor_backoff",
      scope: "monitor",
      platform: "huya",
      roomId: "room-huya",
      taskId: null,
      title: "",
      detail: "throttled",
      action: "open_room",
    }),
    makeIncident({
      id: "task:merge-1",
      code: "task_failed",
      scope: "task",
      platform: "douyu",
      roomId: "room-merge",
      taskId: "merge-1",
      title: "合并",
      detail: null,
      action: "retry_post",
    }),
  ];
  const views = { "room-huya": { room } };
  const runs = [mergeRun];
  const prepared = (translate, platformLabel) =>
    prepareIncidentDisplays(incidents, {
      views,
      runs,
      translate,
      platformLabel,
      incidentDetail: (incident) =>
        incidentDetailText(incident, translate, (detail) =>
          typeof detail === "string" ? detail : null,
        ),
    });
  const zhLabel = (platform) => (platform === "huya" ? "虎牙" : platform === "bilibili" ? "哔哩哔哩" : platform === "douyu" ? "斗鱼" : platform);
  const enLabel = (platform) => (platform === "huya" ? "Huya" : platform === "bilibili" ? "Bilibili" : platform === "douyu" ? "Douyu" : platform);
  const zhDisplays = prepared(zhT, zhLabel);
  const enDisplays = prepared(enT, enLabel);
  const ids = (query, locale = "zh", extra = {}) =>
    filterIncidents(
      incidents,
      { ...DEFAULT_FILTERS, query, ...extra },
      locale === "zh" ? zhLabel : enLabel,
      undefined,
      locale === "zh" ? zhDisplays : enDisplays,
    ).map((incident) => incident.id);

  // 中英文界面可见文案（含类型和退避原因）都能命中，且不依赖原始英文枚举。
  for (const query of ["登录", "登录已过期", "平台/系统告警", "重新扫码"]) {
    assert.ok(ids(query).includes("auth:bilibili"), `zh login query ${query}`);
  }
  for (const query of ["expired", "login expired", "platform/system alert", "cookie"]) {
    assert.ok(ids(query, "en").includes("auth:bilibili"), `en login query ${query}`);
  }
  for (const query of ["磁盘", "磁盘空间不足", "媒体库目录", "1 GB"]) {
    assert.ok(ids(query).includes("system:disk"), `zh disk query ${query}`);
  }
  for (const query of ["low disk", "disk space", "media folder", "1 GB"]) {
    assert.ok(ids(query, "en").includes("system:disk"), `en disk query ${query}`);
  }
  for (const query of ["未找到", "未找到 ffmpeg", "系统告警", "ffmpeg"]) {
    assert.ok(ids(query).includes("system:ffmpeg"), `zh ffmpeg query ${query}`);
  }
  for (const query of ["not found", "ffmpeg not found", "system alert", "ffmpeg"]) {
    assert.ok(ids(query, "en").includes("system:ffmpeg"), `en ffmpeg query ${query}`);
  }
  for (const query of ["限流", "平台检查限流", "监控告警", "监控退避", "退避", "虎牙主播", "1000073", "虎牙", "throttled"]) {
    assert.ok(ids(query).includes("backoff:room-huya"), `zh backoff query ${query}`);
  }
  for (const query of ["rate limits", "monitor alert", "backoff", "虎牙主播", "1000073", "Huya", "throttled"]) {
    assert.ok(ids(query, "en").includes("backoff:room-huya"), `en backoff query ${query}`);
  }
  for (const query of ["合并失败", "斗鱼主播", "合并"]) {
    assert.ok(ids(query).includes("task:merge-1"), `zh merge query ${query}`);
  }
  for (const query of ["merge failed", "Merge failed", "斗鱼主播"]) {
    assert.ok(ids(query, "en").includes("task:merge-1"), `en merge query ${query}`);
  }

  // 范围词只命中可见副标题/元信息实际使用该范围的条目，不能因为预计算无条件拼接而命中全表。
  assert.deepEqual(ids("平台级", "zh"), ["auth:bilibili"]);
  assert.deepEqual(ids("Platform level", "en"), ["auth:bilibili"]);
  assert.deepEqual(ids("系统级", "zh").sort(), ["system:disk", "system:ffmpeg"]);
  assert.deepEqual(ids("System level", "en").sort(), ["system:disk", "system:ffmpeg"]);
  assert.deepEqual(ids("房间快照缺失", "zh"), []);
  assert.deepEqual(ids("Room snapshot missing", "en"), []);
  assert.deepEqual(ids("房间", "zh").sort(), ["backoff:room-huya", "task:merge-1"]);
  assert.equal(ids("房间", "zh").includes("auth:bilibili"), false);
  assert.equal(ids("房间", "zh").includes("system:ffmpeg"), false);
  assert.equal(ids("Room", "en").includes("system:disk"), false);
  assert.equal(ids("平台", "zh").includes("system:ffmpeg"), false);

  // 平台筛选使用同一预计算结果：事件自身平台优先，错配的场次不会把其他平台带进来。
  assert.deepEqual(ids("", "zh", { platform: "huya" }), ["backoff:room-huya"]);
  assert.equal(ids("监控", "zh", { platform: "douyu" }).length, 0);

  // 错配房间/平台的场次字段不进入预计算检索文本（保留事件自身 roomId）。
  const wrongRun = makeRun({
    id: "session:wrong",
    state: "failed",
    room: makeRoom({
      id: "room-other",
      platform: "douyu",
      roomKey: "wrong-key",
      hostName: "错误平台主播",
      title: "错误平台标题",
    }),
  });
  const wrongDisplays = prepareIncidentDisplays(
    [incidents[3]],
    {
      views: {
        "room-huya": {
          room: makeRoom({
            id: "room-huya",
            platform: "douyu",
            roomKey: "wrong-view-key",
            hostName: "错误快照主播",
          }),
        },
      },
      runs: [wrongRun],
      translate: zhT,
      platformLabel: zhLabel,
    },
  );
  const wrongInfo = wrongDisplays.get("backoff:room-huya");
  assert.equal(wrongInfo.room, null);
  assert.equal(wrongInfo.searchText.includes("错误平台主播"), false);
  assert.equal(wrongInfo.searchText.includes("错误快照主播"), false);
  assert.equal(wrongInfo.searchText.includes("wrong-view-key"), false);
  assert.deepEqual(
    filterIncidents(
      [incidents[3]],
      { ...DEFAULT_FILTERS, query: "错误平台主播" },
      zhLabel,
      undefined,
      wrongDisplays,
    ),
    [],
  );
  assert.deepEqual(
    filterIncidents(
      [incidents[3]],
      { ...DEFAULT_FILTERS, query: "room-huya" },
      zhLabel,
      undefined,
      wrongDisplays,
    ).map((item) => item.id),
    ["backoff:room-huya"],
  );
  // 英文类型/标题标签与中文不同，但都来自同一 incidentTypeKey 与标题函数。
  assert.equal(
    zhDisplays.get("backoff:room-huya").typeLabel,
    "监控告警",
  );
  assert.equal(
    enDisplays.get("backoff:room-huya").typeLabel,
    "Monitor alert",
  );
  assert.equal(incidentTypeKey(incidents[4], { kind: "merge" }), "tasks.incidentMergeFailed");
  assert.equal(monitorBackoffDetailKey("throttled"), "tasks.incidentMonitorBackoffThrottled");
  for (const key of [
    "tasks.autoMergePlanTitle",
    "tasks.detailRetryHeading",
    "tasks.incidentMonitorBackoffType",
    "tasks.incidentMonitorBackoffThrottled",
    "tasks.pendingTypeIncident",
  ]) {
    assert.equal(typeof lookup(zh, key), "string", `zh missing ${key}`);
    assert.equal(typeof lookup(en, key), "string", `en missing ${key}`);
  }
});

test("pending incident sorting precomputes headings once instead of rescanning runs in every comparison", () => {
  const baseRun = makeRun({
    id: "session:sort",
    state: "failed",
    room: makeRoom({ hostName: "Host", title: "Title" }),
    tasks: [makeTask({ id: "task-sort", kind: "post", state: "failed", sessionId: "s-sort" })],
  });
  const incidents = Array.from({ length: 25 }, (_, index) =>
    makeIncident({
      id: `task:sort-${index}`,
      code: "task_failed",
      taskId: "task-sort",
      title: `Task ${index}`,
      at: 100 - index,
    }),
  );
  let titleCalls = 0;
  const context = {
    runs: [baseRun],
    incidentTitle: (incident) => {
      titleCalls += 1;
      return `Heading ${incident.id}`;
    },
    platformLabel: (platform) => platform,
  };
  const sorted = sortIncidents(incidents, { key: "title", dir: "asc" }, context);
  assert.equal(sorted.length, incidents.length);
  assert.equal(titleCalls, incidents.length, "heading computed once per incident, not per comparison");
  assert.equal(sorted[0].id, "task:sort-0");

  const displays = prepareIncidentDisplays(incidents, {
    ...context,
    translate: (key) => key,
  });
  // prepareIncidentDisplays calls incidentTitle once per incident; sorting with prepared displays adds none.
  let preparedSortCalls = 0;
  const sortedPrepared = sortIncidents(
    incidents,
    { key: "title", dir: "desc" },
    {
      displays,
      incidentTitle: () => {
        preparedSortCalls += 1;
        return "unused";
      },
    },
  );
  assert.equal(preparedSortCalls, 0);
  assert.equal(sortedPrepared.length, incidents.length);
});

test("pending incident range words match only visible subline and room metadata for known, missing and scoped rows", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
  const en = JSON.parse(read("../src/i18n/en-US.json"));
  const lookup = (dict, key) =>
    key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), dict);
  const translator = (dict) => (key, params) => {
    const raw = lookup(dict, key);
    let text = typeof raw === "string" ? raw : key;
    if (params) {
      for (const [name, value] of Object.entries(params)) {
        text = text.replaceAll(`{{${name}}}`, String(value));
      }
    }
    return text;
  };
  const zhT = translator(zh);
  const enT = translator(en);
  const zhLabel = (platform) => (platform === "bilibili" ? "哔哩哔哩" : platform === "huya" ? "虎牙" : platform);
  const enLabel = (platform) => (platform === "bilibili" ? "Bilibili" : platform === "huya" ? "Huya" : platform);
  const knownRoom = makeRoom({
    id: "room-known",
    platform: "bilibili",
    roomKey: "KEY-100",
    hostName: "KnownHost",
    title: "KnownTitle",
  });
  const knownRun = makeRun({
    id: "session:known",
    state: "failed",
    room: knownRoom,
    tasks: [makeTask({ id: "task-known", kind: "post", state: "failed", sessionId: "s-known" })],
  });
  const incidents = [
    makeIncident({
      id: "task:task-known",
      code: "task_failed",
      scope: "task",
      platform: "bilibili",
      roomId: "room-known",
      taskId: "task-known",
      title: "KnownTask",
      detail: "KnownFailure",
      action: "retry_post",
    }),
    makeIncident({
      id: "task:task-missing-room",
      code: "task_failed",
      scope: "task",
      platform: "bilibili",
      roomId: "room-missing",
      taskId: "task-missing-room",
      title: "MissingRoomTask",
      detail: null,
      action: "open_task",
    }),
    makeIncident({
      id: "record:missing-session",
      code: "record_failed",
      scope: "record",
      platform: "huya",
      roomId: "room-gone",
      taskId: null,
      title: "MissingRecord",
      detail: "gone",
      action: "open_task",
    }),
    makeIncident({
      id: "auth:bilibili",
      code: "login_expired",
      scope: "platform",
      platform: "bilibili",
      roomId: null,
      taskId: null,
      title: "bilibili",
      detail: null,
      action: "open_account",
    }),
    makeIncident({
      id: "system:ffmpeg",
      code: "ffmpeg_missing",
      scope: "system",
      platform: null,
      roomId: null,
      taskId: null,
      title: "ffmpeg",
      detail: null,
      action: "open_storage",
    }),
  ];
  const prepare = (translate, label) =>
    prepareIncidentDisplays(incidents, {
      views: { "room-known": { room: knownRoom } },
      runs: [knownRun],
      translate,
      platformLabel: label,
    });
  const zhDisplays = prepare(zhT, zhLabel);
  const enDisplays = prepare(enT, enLabel);
  const ids = (query, locale = "zh") =>
    filterIncidents(
      incidents,
      { ...DEFAULT_FILTERS, query },
      locale === "zh" ? zhLabel : enLabel,
      undefined,
      locale === "zh" ? zhDisplays : enDisplays,
    )
      .map((incident) => incident.id)
      .sort();

  // 已知房间行：可见副标题/房间标签命中主播、标题和房号，不误带范围词。
  const knownInfo = zhDisplays.get("task:task-known");
  assert.equal(knownInfo.room.id, "room-known");
  assert.ok(knownInfo.searchText.includes("knownhost"));
  assert.ok(knownInfo.searchText.includes("knowntitle"));
  assert.ok(knownInfo.searchText.includes("房间 key-100"));
  assert.equal(knownInfo.searchText.includes("房间快照缺失"), false);
  assert.equal(knownInfo.searchText.includes("平台级"), false);
  assert.equal(knownInfo.searchText.includes("系统级"), false);

  // 缺失房间行：只有 roomId 的房间级/录制告警显示“房间快照缺失”，不会命中范围以外的行。
  const missingTaskInfo = zhDisplays.get("task:task-missing-room");
  const missingRecordInfo = zhDisplays.get("record:missing-session");
  assert.equal(missingTaskInfo.room, null);
  assert.equal(missingTaskInfo.searchText.includes("房间快照缺失"), true);
  assert.equal(missingTaskInfo.searchText.includes("平台级"), false);
  assert.equal(missingRecordInfo.searchText.includes("房间快照缺失"), true);
  assert.equal(missingTaskInfo.searchText.includes("房间 room-missing"), true);
  assert.equal(missingRecordInfo.searchText.includes("房间 room-gone"), true);

  // 平台级行与系统级行互不串词；英文同规则。
  const loginInfo = zhDisplays.get("auth:bilibili");
  assert.equal(loginInfo.searchText.includes("平台级"), true);
  assert.equal(loginInfo.searchText.includes("系统级"), false);
  assert.equal(loginInfo.searchText.includes("房间快照缺失"), false);
  const ffmpegInfo = zhDisplays.get("system:ffmpeg");
  assert.equal(ffmpegInfo.searchText.includes("系统级"), true);
  assert.equal(ffmpegInfo.searchText.includes("平台级"), false);
  assert.equal(ffmpegInfo.searchText.includes("房间快照缺失"), false);

  assert.deepEqual(ids("房间快照缺失"), [
    "record:missing-session",
    "task:task-missing-room",
  ]);
  assert.deepEqual(ids("Room snapshot missing", "en"), [
    "record:missing-session",
    "task:task-missing-room",
  ]);
  assert.deepEqual(ids("平台级"), ["auth:bilibili"]);
  assert.deepEqual(ids("Platform level", "en"), ["auth:bilibili"]);
  assert.deepEqual(ids("系统级"), ["system:ffmpeg"]);
  assert.deepEqual(ids("System level", "en"), ["system:ffmpeg"]);
  assert.deepEqual(ids("房间 KEY-100"), ["task:task-known"]);
  assert.deepEqual(ids("房间"), [
    "record:missing-session",
    "task:task-known",
    "task:task-missing-room",
  ]);
  assert.deepEqual(ids("Room", "en"), ["record:missing-session", "task:task-known", "task:task-missing-room"]);
  assert.deepEqual(ids("KnownHost"), ["task:task-known"]);
  assert.deepEqual(ids("平台级 系统级"), [], "two opposite scope words do not combine across rows");
  assert.deepEqual(ids("任务失败", "zh"), ["task:task-known", "task:task-missing-room"]);
  assert.deepEqual(ids("Task failed", "en"), ["task:task-known", "task:task-missing-room"]);
  // 原始字段/房间/平台检索仍保留。
  assert.deepEqual(ids("room-missing"), ["task:task-missing-room"]);
  assert.deepEqual(ids("huya"), ["record:missing-session"]);
  assert.deepEqual(ids("哔哩哔哩"), ["auth:bilibili", "task:task-known", "task:task-missing-room"]);
});

test("pending panel keeps table and many merge todos in one reachable scroll area above the footer", () => {
  const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
  const list = read("src/features/tasks/TaskList.tsx");
  const css = read("src/features/tasks/tasksPage.css");
  assert.match(list, /<section className="tasks-panel" data-tab=\{tab\} aria-label=\{panelLabel\}>/);
  const bodyStart = list.indexOf('<div ref={panelBodyRef} className="tasks-panel-body">');
  const tableStart = list.indexOf('<div className="tasks-table" role="table"');
  const mergeStart = list.indexOf('className={cx("tasks-merge-wrap"');
  const footStart = list.indexOf('<div className="tasks-panel-foot">');
  assert.ok(bodyStart > 0 && bodyStart < tableStart && tableStart < mergeStart && mergeStart < footStart);
  const bodyBlock = list.slice(bodyStart, footStart);
  assert.match(bodyBlock, /<\/div>\s*\{tab === "pending" \? \(/);
  assert.equal((bodyBlock.match(/className="tasks-panel-body"/g) ?? []).length, 1);
  // 合并待办仍在 role="table" / rowgroup 之外，且页签内常驻挂载不改变。
  const betweenTableAndMerge = list.slice(tableStart, list.lastIndexOf("<div", mergeStart));
  assert.ok((betweenTableAndMerge.match(/<\/div>/g) ?? []).length >= 3);
  assert.doesNotMatch(list.slice(list.lastIndexOf("<div", mergeStart), footStart), /role="(?:table|rowgroup|row|cell)"/);
  assert.match(list, /<\/div>\s*\) : null\}\s*<\/div>\s*\n\s*<div className="tasks-panel-foot">/);

  // 常规页签保留独立表格滚动；待处理页表格与合并待办同区滚动，不被 max-height:220 压扁表格或遮住底栏。
  assert.match(css, /\.tasks-panel \{[^}]*display: flex;[^}]*flex-direction: column;[^}]*min-height: 190px;[^}]*overflow: hidden;/s);
  assert.match(css, /\.tasks-panel-body \{[\s\S]*?flex: 1 1 0;[\s\S]*?min-height: 0;[\s\S]*?overflow: hidden;/);
  assert.match(css, /\.tasks-merge-wrap \{\s*flex: none;\s*border-top: 1px solid var\(--c-line\);[\s\S]*?\}/);
  assert.doesNotMatch(css, /\.tasks-merge-wrap \{[^}]*max-height:\s*220px/);
  assert.match(
    css,
    /\.tasks-panel\[data-tab="pending"\] \.tasks-panel-body \{\s*overflow-x: auto;\s*overflow-y: auto;\s*overscroll-behavior: contain;\s*\}/,
  );
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-table-shell \{\s*flex: none;\s*overflow: visible;\s*\}/);
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-table \{\s*flex: none;\s*width: 100%;\s*min-height: 0;\s*\}/);
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-table-head \{\s*position: sticky;\s*top: 0;\s*z-index: 3;\s*\}/);
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-table-body \{\s*flex: none;\s*overflow: visible;\s*\}/);
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-merge-wrap \{\s*flex: none;\s*max-height: none;\s*overflow: visible;\s*\}/);
  assert.match(css, /\.tasks-merge-wrap\.is-empty \{\s*display: none;\s*border-top: 0;/);
});

test("task list scroll reset reaches the pending outer scroll area as well as the virtual history body", () => {
  const makeScroller = (initial) => ({
    scrollTop: initial,
    calls: [],
    scrollTo(options) {
      this.calls.push(options.top);
      this.scrollTop = options.top;
    },
  });
  const inner = makeScroller(480);
  const outer = makeScroller(760);
  resetTaskListScroll(inner, outer);
  assert.equal(outer.scrollTop, 0, "pending panel-body scroll offset is cleared");
  assert.deepEqual(outer.calls, [0]);
  assert.equal(inner.scrollTop, 0, "virtual history / table body scroll offset is cleared");
  assert.deepEqual(inner.calls, [0]);
  // 空引用（未挂载/非对应页签）不抛错。
  resetTaskListScroll(null, undefined);
  resetTaskListScroll(undefined, null);

  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const list = read("../src/features/tasks/TaskList.tsx");
  assert.match(list, /import \{[\s\S]*?resetTaskListScroll,[\s\S]*?\} from "\.\/taskListLogic";/);
  assert.match(list, /const bodyRef = useRef<HTMLDivElement \| null>\(null\);\s*const panelBodyRef = useRef<HTMLDivElement \| null>\(null\);/);
  assert.match(list, /<div ref=\{panelBodyRef\} className="tasks-panel-body">/);
  const resetStart = list.indexOf("resetTaskListScroll(bodyRef.current, panelBodyRef.current);");
  assert.ok(resetStart > 0);
  const effectStart = list.lastIndexOf("useLayoutEffect(() => {", resetStart);
  const effectEnd = list.indexOf("]);", resetStart);
  const effect = list.slice(effectStart, effectEnd);
  assert.match(effect, /resetTaskListScroll\(bodyRef\.current, panelBodyRef\.current\);\s*setScrollTop\(0\);/);
  assert.match(effect, /tab,\s*filters\.platform,\s*filters\.roomId,\s*filters\.kind,\s*filters\.result,\s*filters\.query,\s*sort\.key,\s*sort\.dir,/);
  assert.doesNotMatch(effect, /center|generatedAt|selectedId/, "polling/selection updates must not reset user scroll");
  // 待处理外层滚动不驱动虚拟历史游标；虚拟历史仍只由内层表体滚动更新分页窗口。
  assert.match(list, /const onBodyScroll = \(event: ReactUIEvent<HTMLDivElement>\) => \{\s*if \(tab === "history"\) setScrollTop\(event\.currentTarget\.scrollTop\);/);
  // 待处理页实际滚动容器仍是外层 panel-body，且表格+合并区同区滚动。
  const css = read("../src/features/tasks/tasksPage.css");
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-panel-body \{\s*overflow-x: auto;\s*overflow-y: auto;/);
  assert.match(css, /\.tasks-panel\[data-tab="pending"\] \.tasks-table-body \{\s*flex: none;\s*overflow: visible;\s*\}/);
});

test("selection auto-close distinguishes missing tasks from user filter changes", () => {
  const filters = { ...DEFAULT_FILTERS, platform: "bilibili", roomId: "room-1" };
  const room = { id: "room-1", platform: "bilibili" };
  assert.equal(selectionAutoCloseReason(null, false, filters, room), null);
  assert.equal(selectionAutoCloseReason("session:s", false, filters, room), "missing");
  assert.equal(selectionAutoCloseReason("session:s", true, filters, room), null);
  assert.equal(
    selectionAutoCloseReason("session:s", true, { ...filters, platform: "douyu" }, room),
    "filtered",
  );
  assert.equal(
    selectionAutoCloseReason("session:s", true, { ...filters, roomId: "room-2" }, room),
    "filtered",
  );
  assert.equal(
    selectionAutoCloseReason("session:s", true, DEFAULT_FILTERS, room),
    null,
  );
  assert.equal(selectionAutoCloseReturnsPlatformFocus("missing"), true);
  assert.equal(selectionAutoCloseReturnsPlatformFocus("filtered"), false);
});
