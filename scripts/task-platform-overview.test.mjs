import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  LOGIN_TEXT,
  MONITOR_TEXT,
  OVERVIEW_HEADLINE_LIMIT,
  PARTIAL_MONITOR_KEYS,
  RELATED_LIST_PAGE,
  ROOM_LIST_PAGE,
  ROOM_PENDING_REASONS,
  ROOM_REASON_KEYS,
  ROOM_ROUTES,
  ROOM_ROUTE_KEYS,
  ROOM_UNKNOWN_REASONS,
  buildOverviewModel,
  checkDisplay,
  checkMetrics,
  formatDuration,
  formatLatency,
  formatPercent,
  legacyUnknownReason,
  liveInfo,
  liveUnknownReason,
  liveUnknownReasonText,
  monitorDisplayText,
  monitorOutcomeOf,
  monitorOutcomePartial,
  monitorOutcomeText,
  monitorHasActiveChecks,
  monitorState,
  nextVisibleCount,
  normalizeRoomStates,
  overviewAuthRatio,
  overviewHeadlineItems,
  overviewHeadlineSummary,
  overviewMonitorPresentation,
  overviewMonitorState,
  pendingReasonDigest,
  platformDisplayName,
  platformIssueInfo,
  recordingHint,
  recordingParts,
  recordingShortText,
  relatedRunsFor,
  roomCounts,
  roomSnapshot,
  roomReasonEntries,
  roomReasonLabel,
  roomReasonSummary,
  roomReasonSummaryText,
  roomStateItemText,
  roomStateItems,
  roomStateKind,
  routeLabel,
  routeMix,
  summarizeRows,
  taskPlatformsKey,
  unconfirmedRoomIds,
  unconfirmedRoomItems,
} from "../src/features/tasks/platformOverviewModel.ts";
import {
  TREND_GAP_MS,
  TREND_MAX_SAMPLES,
  TREND_WINDOW_MS,
  appendTrendSample,
  buildSparkline,
  buildTrendView,
  createTrendStore,
  mergeTrendSnapshots,
  trendShape,
} from "../src/features/tasks/platformOverviewSampler.ts";
import {
  platformMetricSummary,
  platformRoomMetricSummary,
  summaryCounts,
} from "../src/features/tasks/taskListLogic.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const lookup = (bundle, key) =>
  key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), bundle);
const interpolate = (template, params) =>
  String(template).replace(/\{\{\s*(\w+)\s*\}\}/g, (_, key) =>
    params[key] == null ? "" : String(params[key]),
  );
const formatHeadline = (item, bundle, full = true) => {
  const key = full && item.fullKey ? item.fullKey : item.key;
  const params = {};
  if (item.platform) params.name = platformDisplayName(item.platform, (nameKey) => lookup(bundle, nameKey));
  if (item.count != null) params.count = item.count;
  return interpolate(lookup(bundle, key), params);
};

function makeState(overrides = {}) {
  return {
    roomId: "room-1",
    liveState: "live",
    reason: null,
    route: "batch",
    recording: false,
    checking: false,
    backoff: false,
    ...overrides,
  };
}

function makeHealth(overrides = {}) {
  return {
    platform: "bilibili",
    auth: "ok",
    rooms: 4,
    live: 1,
    recording: 0,
    paused: 0,
    batchRooms: 2,
    checking: false,
    backoff: false,
    lastCheckedAt: 1_000_000,
    nextCheckInSecs: 30,
    level: "ok",
    message: null,
    monitorEnabled: true,
    checkCount24h: 0,
    checkOk24h: 0,
    checkLatencyMs: null,
    checkAlerts24h: 0,
    metricsSince: 999_900,
    monitorOutcome: "ok",
    unconfirmedRoomIds: [],
    checkThrottled24h: 0,
    checkFailed24h: 0,
    checkRetry24h: 0,
    checkUnknown24h: 0,
    ...overrides,
  };
}

function makeRun({
  id = "session:s1",
  platform = "bilibili",
  roomId = "room-1",
  state = "recording",
  stage = "recording",
  bytes = 1000,
  durationMs = 1000,
  tasks = [],
  clips = [],
  ...rest
} = {}) {
  return {
    id,
    room: {
      id: roomId,
      platform,
      roomKey: "100",
      hostName: "主播",
      title: "直播标题",
      avatarUrl: null,
      isLive: true,
    },
    mediaKind: "recording",
    state,
    stage,
    startedAt: 10,
    endedAt: null,
    failedRecently: false,
    durationMs,
    bytes,
    quality: null,
    videoWidth: null,
    videoHeight: null,
    specsMixed: false,
    outputMixedDimensions: null,
    clips,
    tasks,
    stages: [],
    finalizeRetryReady: false,
    ...rest,
  };
}

function makeRecording(overrides = {}) {
  return {
    roomId: "room-1",
    sessionId: "s1",
    filePath: "/tmp/file.flv",
    startedAt: 10,
    quality: "原画",
    line: "默认",
    codec: null,
    sourceFormat: null,
    videoWidth: null,
    videoHeight: null,
    targetQn: 10000,
    targetQuality: "原画",
    savedLine: null,
    savedCodec: null,
    savedSourceFormat: null,
    qualityState: null,
    phase: "recording",
    waitingReason: null,
    waitingSinceMs: null,
    deadlineMs: null,
    mediaDurationMs: null,
    restoreStage: null,
    restoreReason: null,
    restoreAttempts: 0,
    taskElapsedBaseMs: 0,
    taskId: null,
    ...overrides,
  };
}

function viewsWith(roomId, recording, extraRoom = {}) {
  return {
    [roomId]: {
      room: {
        id: roomId,
        platform: extraRoom.platform ?? "bilibili",
        roomKey: extraRoom.roomKey ?? "100",
        canonicalUrl: "https://example.com/100",
        title: extraRoom.title ?? "直播间标题",
        hostName: extraRoom.hostName ?? "主播",
        avatarUrl: null,
        coverUrl: null,
        areaName: null,
        isLive: extraRoom.isLive ?? true,
        startedAt: null,
        online: null,
        autoRecord: true,
        monitorPaused: extraRoom.monitorPaused ?? false,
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
        lastSessionVideoWidth: null,
        lastSessionVideoHeight: null,
        lastSessionSpecsMixed: false,
        note: "",
        tags: "",
        titleInclude: null,
        titleExclude: null,
        splitMaxDurationSec: null,
        splitMaxSizeMb: null,
        notifyLive: null,
        notifyError: null,
        createdAt: 1,
        updatedAt: 1,
        platformUid: null,
        batchFollow: false,
        internalRoomId: null,
        removedAt: null,
        ...extraRoom,
      },
      recording,
      error: null,
      titleState: null,
      titleMissing: false,
    },
  };
}

function makeCenter({ platforms = [], running = [], history = [], attentionRuns = [] } = {}) {
  return {
    generatedAt: 1_000_000,
    summary: {
      rooms: 0,
      live: 0,
      recording: 0,
      queued: 0,
      running: 0,
      failed: 0,
      incidents: 0,
    },
    platforms,
    system: { ffmpegOk: true, diskFreeBytes: null, diskLow: false, mediaRoot: "" },
    running,
    queued: [],
    history,
    historyHasMore: false,
    incidents: [],
    attentionRuns,
  };
}

function recordingWith({
  platform = "bilibili",
  roomId = "room-1",
  recordingCount = 0,
  sessionId = "s1",
  phase = "recording",
  waitingReason = null,
  deadlineMs = null,
  qualityState = null,
  runId = "session:s1",
  runState = "recording",
  runStage = "recording",
  includeView = true,
  roomStates,
  stale = false,
  viewsUnavailable = false,
  extraHealth = {},
} = {}) {
  const run = makeRun({
    id: runId,
    platform,
    roomId,
    state: runState,
    stage: runStage,
  });
  const rec = makeRecording({
    roomId,
    sessionId,
    phase,
    waitingReason,
    deadlineMs,
    qualityState,
  });
  const views = includeView ? viewsWith(roomId, rec, { platform }) : {};
  const health = makeHealth({ platform, recording: recordingCount, ...(roomStates ? { roomStates } : {}), ...extraHealth });
  return recordingHint(platform, health, [run], views, { stale, viewsUnavailable });
}

function makeStateSet(entries) {
  return entries.map((entry) => makeState(entry));
}

test("login, monitor outcome and stale flags keep independent priority without false normal", () => {
  assert.equal(LOGIN_TEXT.unknown.key, "taskPlatforms.loginUnknown");
  assert.equal(monitorOutcomeOf(makeHealth({ monitorOutcome: "throttled" })), "throttled");
  assert.equal(monitorOutcomeOf(makeHealth({ monitorOutcome: null })), null);
  assert.equal(monitorOutcomeOf(makeHealth({ monitorOutcome: "weird" })), "unknown");
  const missingOutcome = makeHealth();
  delete missingOutcome.monitorOutcome;
  assert.equal(monitorOutcomeOf(missingOutcome), null, "missing field is no result, never ok");

  assert.equal(monitorState(makeHealth({ checking: true }), { stale: true }), "outcome-stale");
  assert.equal(monitorState(makeHealth({ monitorEnabled: false })), "disabled");
  assert.equal(monitorState(makeHealth({ rooms: 0, live: 0 })), "no-rooms");
  assert.equal(monitorState(makeHealth({ rooms: 2, live: 0, paused: 2 })), "all-paused");

  for (const [outcome, state] of [
    ["throttled", "outcome-throttled"],
    ["failed", "outcome-failed"],
    ["retry", "outcome-retry"],
    ["paused", "outcome-paused"],
    ["unknown", "outcome-unknown"],
    ["stale", "outcome-stale"],
  ]) {
    assert.equal(
      monitorState(makeHealth({ monitorOutcome: outcome, paused: 1, checking: true })),
      state,
      `${outcome} must beat checking`,
    );
  }
  assert.equal(monitorState(makeHealth({ monitorOutcome: "paused", paused: 4 })), "all-paused");
  assert.equal(monitorState(makeHealth({ monitorOutcome: "ok", checking: true })), "checking");
  assert.equal(monitorState(makeHealth({ monitorOutcome: "ok" })), "polling");

  assert.equal(
    monitorState(makeHealth({ monitorOutcome: null, lastCheckedAt: 123, nextCheckInSecs: null })),
    "not-checked",
  );
  assert.equal(
    monitorState(makeHealth({ monitorOutcome: null, lastCheckedAt: 123, nextCheckInSecs: 20 })),
    "first-pending",
  );
  assert.equal(
    monitorState(makeHealth({ monitorOutcome: null, lastCheckedAt: 123, checking: true })),
    "checking",
  );
  assert.equal(monitorState(missingOutcome), "first-pending");
  missingOutcome.nextCheckInSecs = null;
  assert.equal(monitorState(missingOutcome), "not-checked");

  assert.equal(monitorState(makeHealth({ auth: "unknown" })), "polling");
  assert.equal(monitorState(makeHealth({ auth: "none" })), "polling");

  const staleChecks = checkDisplay(makeHealth({ checking: true, stale: true }), "checking", true);
  assert.equal(staleChecks.nextMode, "none");
  const outcomeChecks = checkDisplay(makeHealth({ checking: true }), "outcome-failed", false);
  assert.equal(outcomeChecks.nextMode, "countdown");
  assert.equal(checkDisplay(makeHealth({ checking: true, nextCheckInSecs: null }), "checking", false).nextMode, "checking");
  assert.equal(checkDisplay(makeHealth({ nextCheckInSecs: 20 }), "all-paused", false).nextMode, "none");
  assert.equal(checkDisplay(makeHealth({ lastCheckedAt: 0 }), "polling", false).lastAt, null);
});

test("unavailable or disabled monitoring hides old check time and room routes", () => {
  const oldStates = [
    {
      roomId: "r1",
      liveState: "unknown",
      reason: "unavailable",
      route: "batch",
      recording: false,
      checking: true,
      backoff: true,
    },
  ];
  for (const monitorEnabled of [null, false]) {
    const health = makeHealth({
      monitorEnabled,
      lastCheckedAt: 1_700_000_000,
      roomStates: oldStates,
    });
    assert.equal(checkDisplay(health, "unknown", false).lastAt, null);
    const states = normalizeRoomStates(health);
    assert.equal(states[0].route, "unknown");
    assert.equal(states[0].checking, false);
    assert.equal(states[0].backoff, false);
  }
  const enabled = makeHealth({
    monitorEnabled: true,
    lastCheckedAt: 1_700_000_000,
    roomStates: oldStates,
  });
  assert.equal(checkDisplay(enabled, "polling", false).lastAt, 1_700_000_000);
  assert.equal(normalizeRoomStates(enabled)[0].route, "batch");
});

test("issue summary keeps unknown accounts, adverse outcomes and recording alerts distinct", () => {
  const normalRec = recordingHint("bilibili", makeHealth({ recording: 0 }), [], {});
  assert.equal(platformIssueInfo("unknown", "polling", normalRec).key, "taskPlatforms.shortAuthUnknown");
  assert.equal(platformIssueInfo("unknown", "polling", normalRec).tone, "warn");
  for (const [state, key, tone] of [
    ["outcome-throttled", "taskPlatforms.shortOutcomeThrottled", "warn"],
    ["outcome-failed", "taskPlatforms.shortOutcomeFailed", "bad"],
    ["outcome-retry", "taskPlatforms.shortOutcomeRetry", "warn"],
    ["outcome-paused", "taskPlatforms.shortOutcomePaused", "warn"],
    ["outcome-unknown", "taskPlatforms.shortOutcomeUnknown", "warn"],
    ["outcome-stale", "taskPlatforms.shortOutcomeStale", "warn"],
  ]) {
    const issue = platformIssueInfo("ok", state, normalRec);
    assert.equal(issue.key, key);
    assert.equal(issue.tone, tone);
    assert.equal(MONITOR_TEXT[state].key.startsWith("taskPlatforms.outcome"), true);
  }
  const downgraded = recordingWith({ recordingCount: 1, qualityState: "lower" });
  const recordingIssue = platformIssueInfo("ok", "polling", downgraded);
  assert.equal(recordingIssue.key, "taskPlatforms.recDowngraded");
  assert.equal(recordingIssue.tone, "warn");
  assert.equal(recordingIssue.count, 1);

  const roomUnknown = recordingHint(
    "bilibili",
    makeHealth({
      recording: 1,
      roomStates: [makeState({ roomId: "room-1", liveState: "unknown", reason: "pending", recording: true })],
    }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording()),
  );
  const roomIssue = platformIssueInfo("ok", "polling", roomUnknown);
  assert.equal(roomIssue.key, "taskPlatforms.recRoomUnconfirmed");
  assert.equal(roomIssue.tone, "warn");
  assert.equal(roomIssue.count, 1);

  assert.equal(platformIssueInfo("ok", "polling", normalRec).key, "taskPlatforms.statusNoIssue");
  assert.equal(platformIssueInfo("none", "polling", normalRec).key, "taskPlatforms.shortAuthNonePolling");
  assert.equal(monitorOutcomeText(null).key, "taskPlatforms.outcomeNone");
  assert.equal(monitorOutcomeText("ok").key, "taskPlatforms.outcomeOk");
});

test("check metrics aggregate totals and classification breakdown; no samples show dashes", () => {
  const empty = checkMetrics(
    makeHealth({
      checkCount24h: 0,
      checkOk24h: 0,
      checkLatencyMs: 420,
      checkAlerts24h: 0,
    }),
  );
  assert.equal(empty.count, 0);
  assert.equal(empty.rate, null);
  assert.equal(empty.latencyMs, null, "latency is hidden without samples");
  assert.equal(formatPercent(empty.rate), "—");
  assert.equal(formatLatency(empty.latencyMs), "—");

  const samples = checkMetrics(
    makeHealth({
      checkCount24h: 10,
      checkOk24h: 6,
      checkAlerts24h: 4,
      checkLatencyMs: 420,
      checkThrottled24h: 1,
      checkFailed24h: 1,
      checkRetry24h: 1,
      checkUnknown24h: 1,
    }),
  );
  assert.equal(samples.rate, 60);
  assert.equal(samples.latencyMs, 420);
  assert.deepEqual([samples.throttled, samples.failed, samples.retry, samples.unknown], [1, 1, 1, 1]);
  assert.equal(formatLatency(420), "420 ms");
  assert.equal(formatLatency(1240), "1.24 s");
  assert.equal(formatLatency(null), "—");

  const center = makeCenter({
    platforms: [
      makeHealth({ platform: "bilibili", checkCount24h: 1, checkOk24h: 1, checkLatencyMs: 100 }),
      makeHealth({
        platform: "douyu",
        checkCount24h: 3,
        checkOk24h: 1,
        checkAlerts24h: 2,
        checkLatencyMs: null,
        checkThrottled24h: 1,
        checkFailed24h: 1,
      }),
      makeHealth({ platform: "huya", checkCount24h: 0, checkOk24h: 0 }),
    ],
  });
  const model = buildOverviewModel(center, {});
  assert.equal(model.summary.totalChecks, 4);
  assert.equal(model.summary.totalOk, 2);
  assert.equal(model.summary.totalAlerts, 2);
  assert.equal(model.summary.totalThrottled, 1);
  assert.equal(model.summary.totalFailed, 1);
  assert.equal(model.summary.totalRetry, 0);
  assert.equal(model.summary.totalUnknown, 0);
  assert.equal(model.summary.successRate, 50);
  assert.equal(model.rows.find((row) => row.id === "douyu").quality.latencyMs, null);
  assert.equal(model.rows.find((row) => row.id === "huya").quality.rate, null);
});

test("room counts stay mutually exclusive and add up from roomStates or legacy fields", () => {
  const biliLegacy = roomCounts(
    makeHealth({ rooms: 3, live: 0, paused: 1, unconfirmedRoomIds: ["r1", "r2", "r3"] }),
  );
  assert.deepEqual(biliLegacy, {
    total: 3,
    live: 0,
    offline: 0,
    unknown: 2,
    paused: 1,
    source: "legacy",
  });
  assert.equal(biliLegacy.live + biliLegacy.offline + biliLegacy.unknown + biliLegacy.paused, 3);
  const legacyNoIds = makeHealth({ rooms: 5, live: 2, paused: 1 });
  delete legacyNoIds.unconfirmedRoomIds;
  const noIds = roomCounts(legacyNoIds);
  assert.deepEqual(noIds, {
    total: 5,
    live: 2,
    offline: 0,
    unknown: 2,
    paused: 1,
    source: "legacy",
  });
  assert.equal(noIds.unknown, 2, "missing legacy unconfirmed list must not fabricate offline rooms");

  const health = makeHealth({
    rooms: 6,
    live: 1,
    paused: 1,
    unconfirmedRoomIds: ["r3", "r4", "r5", "r6"],
    roomStates: makeStateSet([
      { roomId: "r1", liveState: "live", route: "batch" },
      { roomId: "r2", liveState: "offline", route: "single" },
      { roomId: "r3", liveState: "unknown", reason: "paused", route: "snapshot" },
      { roomId: "r4", liveState: "unknown", reason: "pending", route: "fallback" },
      { roomId: "r5", liveState: "unknown", reason: "failed", route: "batch" },
      { roomId: "r6", liveState: "unknown", reason: "throttled", route: "single" },
    ]),
  });
  const counts = roomCounts(health);
  assert.deepEqual(counts, {
    total: 6,
    live: 1,
    offline: 1,
    unknown: 3,
    paused: 1,
    source: "states",
  });
  assert.equal(counts.live + counts.offline + counts.unknown + counts.paused, counts.total);

  const partial = roomCounts(
    makeHealth({
      rooms: 5,
      live: 1,
      paused: 1,
      roomStates: makeStateSet([
        { roomId: "a", liveState: "live" },
        { roomId: "b", liveState: "offline" },
        { roomId: "c", liveState: "unknown", reason: "paused" },
      ]),
    }),
  );
  assert.equal(partial.total, 5);
  assert.equal(partial.unknown, 2, "unlisted rooms stay pending, never live/offline");
  assert.equal(partial.live + partial.offline + partial.unknown + partial.paused, 5);

  const summary = roomReasonSummary(health);
  assert.equal(summary.available, true);
  assert.equal(summary.counts.paused, 1);
  assert.equal(summary.counts.pending, 1);
  assert.equal(summary.counts.failed, 1);
  assert.equal(summary.counts.throttled, 1);
  assert.deepEqual(
    roomReasonEntries(summary).map((entry) => [entry.reason, entry.count]),
    [
      ["failed", 1],
      ["throttled", 1],
      ["pending", 1],
    ],
    "pending reasons exclude paused and are ordered by actionability",
  );
  assert.deepEqual(
    roomReasonEntries(summary, { includePaused: true }).map((entry) => entry.reason),
    ["failed", "throttled", "pending", "paused"],
  );
  const legacyReasons = roomReasonSummary(
    makeHealth({ rooms: 3, live: 0, paused: 1, unconfirmedRoomIds: ["a", "b", "c"] }),
  );
  assert.equal(legacyReasons.available, false);
  assert.equal(legacyReasons.counts.paused, 1);
  assert.equal(legacyReasons.counts.unknown, 2);
  assert.equal(
    roomReasonSummaryText(legacyReasons, (key) => lookup(zh, key)),
    "状态待确认 2",
  );
});

test("roomStates parsing rejects unknown enums, duplicates and malformed shapes without inventing states", () => {
  const health = makeHealth({
    rooms: 2,
    roomStates: [
      { roomId: " r1 ", liveState: "live", reason: "failed", route: "batch", recording: true, checking: 1, backoff: false },
      { roomId: "r1", liveState: "offline", reason: null, route: "single" },
      { roomId: "r2", liveState: "weird", reason: "boom", route: "future", recording: "yes", checking: true, backoff: true },
      { roomId: "", liveState: "live" },
      null,
    ],
  });
  const states = normalizeRoomStates(health);
  assert.equal(states.length, 2);
  assert.deepEqual(states[0], {
    roomId: "r1",
    liveState: "live",
    reason: null,
    route: "batch",
    recording: true,
    checking: false,
    backoff: false,
  });
  assert.deepEqual(states[1], {
    roomId: "r2",
    liveState: "unknown",
    reason: "unknown",
    route: "unknown",
    recording: false,
    checking: true,
    backoff: true,
  });
  for (const missing of [undefined, null, "bad", {}]) {
    const legacy = makeHealth();
    if (missing === undefined) delete legacy.roomStates;
    else legacy.roomStates = missing;
    assert.equal(normalizeRoomStates(legacy), null);
    assert.equal(roomCounts(legacy).source, "legacy");
  }
  assert.deepEqual(normalizeRoomStates(makeHealth({ rooms: 0, roomStates: [] })), []);
  assert.equal(normalizeRoomStates(makeHealth({ rooms: 2, roomStates: [] })), null, "empty list with rooms falls back safely");

  const route = routeMix(null, 4);
  assert.equal(route.available, false);
  assert.deepEqual(route.counts, { batch: 0, single: 0, fallback: 0, snapshot: 0, unknown: 0 });
  assert.equal(route.total, 0);
  const slack = routeMix(
    makeStateSet([
      { roomId: "a", route: "batch" },
      { roomId: "b", route: "future" },
    ]),
    4,
  );
  assert.equal(slack.total, 4);
  assert.equal(slack.counts.batch, 1);
  assert.equal(slack.counts.unknown, 3, "unknown route enum and unlisted rooms are not guessed");
});

test("room reasons and check routes have clear localized labels and no jargon drift", () => {
  assert.deepEqual(ROOM_UNKNOWN_REASONS, ROOM_PENDING_REASONS.concat(["paused"]));
  for (const reason of ROOM_UNKNOWN_REASONS) {
    assert.equal(typeof lookup(zh, ROOM_REASON_KEYS[reason]), "string", `zh missing ${reason}`);
    assert.equal(typeof lookup(en, ROOM_REASON_KEYS[reason]), "string", `en missing ${reason}`);
    assert.notEqual(
      lookup(zh, ROOM_REASON_KEYS[reason]),
      lookup(en, ROOM_REASON_KEYS[reason]),
      `localized reason ${reason}`,
    );
    assert.doesNotMatch(lookup(en, ROOM_REASON_KEYS[reason]), /[\u3400-\u9fff]/);
  }
  for (const route of ROOM_ROUTES) {
    assert.equal(typeof lookup(zh, ROOM_ROUTE_KEYS[route]), "string");
    assert.equal(typeof lookup(en, ROOM_ROUTE_KEYS[route]), "string");
    assert.notEqual(lookup(zh, ROOM_ROUTE_KEYS[route]), lookup(en, ROOM_ROUTE_KEYS[route]));
  }
  assert.match(lookup(zh, ROOM_REASON_KEYS.disabled), /检测关闭/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.unavailable), /设置未知/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.pending), /暂无.*结果/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.stale), /过期/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.throttled), /限流/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.failed), /失败/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.retry), /重试/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.network), /网络/);
  assert.match(lookup(zh, ROOM_REASON_KEYS.unknown), /待确认/);
  assert.match(lookup(zh.taskPlatforms, "routeUnknown"), /暂无.*路径记录/);
  assert.match(lookup(en.taskPlatforms, "routeUnknown"), /no route record/i);
  assert.doesNotMatch(lookup(zh.taskPlatforms, "routeUnknown"), /未检查|从未|下次|未来|排期/);
  assert.doesNotMatch(
    lookup(en.taskPlatforms, "routeUnknown"),
    /never checked|not checked|next|future|schedule/i,
  );
  assert.match(lookup(zh.taskPlatforms, "statusBatchNote"), /不是实际批量检查次数/);
  assert.match(lookup(en.taskPlatforms, "statusBatchNote"), /not actual batch checks/i);
  assert.match(lookup(zh.taskPlatforms, "roomRecordingUnconfirmed"), /录制中.*房态待确认/);
  assert.match(lookup(en.taskPlatforms, "roomRecordingUnconfirmed"), /Recording.*unconfirmed/i);
  assert.match(lookup(zh.taskPlatforms, "roomRecordingOffline"), /录制中.*未播/);
  assert.doesNotMatch(lookup(zh.taskPlatforms, "roomRecordingOffline"), /待确认/);
  assert.match(lookup(en.taskPlatforms, "roomRecordingOffline"), /Recording.*offline/i);
  assert.match(lookup(zh.taskPlatforms, "roomRecordingPaused"), /录制中.*暂停/);
  assert.doesNotMatch(lookup(zh.taskPlatforms, "roomRecordingPaused"), /待确认/);
  assert.match(lookup(en.taskPlatforms, "roomRecordingPaused"), /Recording.*paused/i);
  assert.match(lookup(zh.taskPlatforms, "recRoomOffline"), /未播/);
  assert.doesNotMatch(lookup(zh.taskPlatforms, "recRoomOffline"), /待确认/);
  assert.match(lookup(zh.taskPlatforms, "recRoomPaused"), /暂停/);
  assert.doesNotMatch(lookup(zh.taskPlatforms, "recRoomPaused"), /待确认/);
  assert.match(lookup(zh.taskPlatforms, "headlineRecRoomOffline"), /未播/);
  assert.match(lookup(zh.taskPlatforms, "headlineRecRoomPaused"), /暂停/);
  assert.match(zh.taskPlatforms.noticeRecIssueBody, /未判定为正常/);
  assert.match(en.taskPlatforms.noticeRecIssueBody, /not marked normal/i);
  assert.equal(zh.taskPlatforms.noticeRecRoomReasons, "房态原因：{{reasons}}");
  assert.equal(en.taskPlatforms.noticeRecRoomReasons, "Room state reasons: {{reasons}}");
  assert.equal(en.taskPlatforms.noticeOutcomeTitle, "Check results need attention");
  assert.doesNotMatch(zh.taskPlatforms.noticeOutcomeBody, /一项|一个/);
  assert.doesNotMatch(en.taskPlatforms.noticeOutcomeBody, /\bone\b/i);
  assert.match(zh.taskPlatforms.noticeOutcomePartialBody, /不代表全部房间/);
  assert.match(en.taskPlatforms.noticeOutcomePartialBody, /not every room/i);
  // Long measurements/research jargon is replaced by natural copy (kept in tooltips).
  const zhTaskPlatformsText = Object.values(zh.taskPlatforms).join("\n");
  assert.doesNotMatch(zhTaskPlatformsText, /批量拍|有效派发|最需关注|派发起点|派发至|派发到/);
  assert.doesNotMatch(zhTaskPlatformsText, /延迟/);
  const enTaskPlatformsText = Object.values(en.taskPlatforms)
    .join("\n")
    .replace(/\{\{\s*\w+\s*\}\}/g, "");
  assert.doesNotMatch(enTaskPlatformsText, /latency|most notable|valid dispatch/i);
  assert.equal(
    routeLabel("fallback", (key) => lookup(zh, key)),
    "批量回退单查",
  );

  // Route copy describes the latest started check method without claiming it
  // succeeded, reached the network, or set the next schedule; missing records
  // can come from paused/disabled/unknown settings or identity resets and must
  // not be read as "never checked". Keep assertions semantic, not sentence-bound.
  const zhRouteTip = lookup(zh.taskPlatforms, "routeMixTip");
  const zhRouteNote = lookup(zh.taskPlatforms, "routeMixNote");
  const enRouteTip = lookup(en.taskPlatforms, "routeMixTip");
  const enRouteNote = lookup(en.taskPlatforms, "routeMixNote");
  assert.match(lookup(zh.taskPlatforms, "routeMixTitle"), /检查方式/);
  assert.match(lookup(zh.taskPlatforms, "roomRouteLabel"), /检查方式/);
  assert.match(lookup(en.taskPlatforms, "routeMixTitle"), /check method/i);
  assert.match(lookup(en.taskPlatforms, "roomRouteLabel"), /check method/i);
  assert.match(zhRouteTip, /最近一次.*检查方式/);
  assert.match(zhRouteTip, /仍在进行|取代/);
  assert.match(zhRouteTip, /不代表.*(联网|结果|计划)/);
  assert.match(zhRouteNote, /暂停|关闭|设置|身份|重置/);
  assert.match(zhRouteNote, /不能据此|并不代表|不能证明|不推断/);
  assert.match(enRouteTip, /most recent|recently started/i);
  assert.match(enRouteTip, /running|superseded/i);
  assert.match(enRouteTip, /does not mean/i);
  assert.match(enRouteTip, /network|result|scheduled/i);
  assert.match(enRouteNote, /paused|off|settings|reset/i);
  assert.match(enRouteNote, /does not mean|not prove|cannot infer/i);
  assert.doesNotMatch(enRouteNote, /[\u3400-\u9fff]/);
  assert.ok(
    `${enRouteTip} ${enRouteNote}`.length < 600,
    "merged English route tooltip should stay concise",
  );

  const summary = roomReasonSummary(
    makeHealth({
      rooms: 3,
      roomStates: makeStateSet([
        { roomId: "a", liveState: "unknown", reason: "failed" },
        { roomId: "b", liveState: "unknown", reason: "throttled" },
        { roomId: "c", liveState: "unknown", reason: "pending" },
      ]),
    }),
  );
  assert.equal(
    roomReasonSummaryText(summary, (key) => lookup(zh, key)),
    "检查失败 1 · 检查限流 1 · 暂无检查结果 1",
  );
  assert.equal(
    roomReasonSummaryText(summary, (key) => lookup(en, key)),
    "Check failed 1 · Rate-limited 1 · No result yet 1",
  );
});

test("live info and per-room drawer items locate state, reason, route and recording intersection", () => {
  const health = makeHealth({
    platform: "bilibili",
    rooms: 4,
    live: 1,
    paused: 1,
    unconfirmedRoomIds: ["r-paused", "r-failed"],
    roomStates: makeStateSet([
      { roomId: "r-live", liveState: "live", route: "batch", recording: true },
      { roomId: "r-paused", liveState: "unknown", reason: "paused", route: "unknown" },
      { roomId: "r-failed", liveState: "unknown", reason: "failed", route: "fallback", recording: true, backoff: true },
      { roomId: "r-offline", liveState: "offline", route: "single", checking: true },
    ]),
  });
  const live = liveInfo(health);
  assert.equal(live.confirmedLive, 1);
  assert.equal(live.unconfirmed, 1, "paused rooms are not counted as pending");
  assert.equal(live.totalRooms, 4);
  assert.deepEqual(live.unconfirmedIds, ["r-failed"]);
  assert.deepEqual(unconfirmedRoomIds(health), ["r-paused", "r-failed"]);
  assert.deepEqual(
    unconfirmedRoomItems(live, []).map((item) => [item.id, item.known]),
    [["r-failed", false]],
  );

  const center = makeCenter({ platforms: [health] });
  const model = buildOverviewModel(center, {});
  const row = model.rows[0];
  assert.equal(row.rooms.total, 4);
  assert.equal(row.rooms.paused, 1);
  const views = {
    ...viewsWith("r-live", makeRecording({ roomId: "r-live" }), { hostName: "主播A" }),
    ...viewsWith("r-paused", null, { hostName: "主播B", monitorPaused: true }),
    ...viewsWith("r-failed", makeRecording({ roomId: "r-failed" }), { hostName: "主播C" }),
    ...viewsWith("r-offline", null, { hostName: "主播D", isLive: false }),
  };
  const list = roomStateItems(row, views);
  assert.equal(list.unavailable, false);
  assert.deepEqual(
    list.items.map((item) => [item.id, item.liveState, item.reason, item.route]),
    [
      ["r-failed", "unknown", "failed", "fallback"],
      ["r-paused", "unknown", "paused", "unknown"],
      ["r-live", "live", null, "batch"],
      ["r-offline", "offline", null, "single"],
    ],
    "actionable unknowns come first, then paused, live and offline",
  );
  const failed = list.items[0];
  assert.equal(failed.label, "主播C");
  assert.equal(failed.known, true);
  assert.equal(failed.recording, true);
  assert.equal(failed.backoff, true);
  assert.equal(failed.fromStates, true);
  assert.equal(
    roomStateItemText(failed, (key) => lookup(zh, key)),
    "待确认 · 检查失败",
  );
  assert.match(lookup(zh.taskPlatforms, "roomRecordingUnconfirmed"), /房态待确认/);
  const offline = list.items[3];
  assert.equal(offline.checking, true);
  assert.equal(offline.recording, false);
  assert.equal(roomStateItemText(offline, (key) => lookup(zh, key)), "确认未播");
  assert.equal(roomStateItemText(list.items[1], (key) => lookup(zh, key)), "暂停监控");

  // States still work when room views snapshot is unavailable; legacy needs views.
  const withoutViews = roomStateItems(row, {}, { viewsUnavailable: true });
  assert.equal(withoutViews.unavailable, false);
  assert.equal(withoutViews.items.length, 4);
  assert.equal(withoutViews.items[0].label, "r-failed");
  assert.equal(withoutViews.items[0].known, false);

  const legacyHealth = makeHealth({
    rooms: 4,
    live: 1,
    paused: 1,
    unconfirmedRoomIds: ["r-paused", "r-failed"],
  });
  const legacyRow = buildOverviewModel(makeCenter({ platforms: [legacyHealth] }), {}).rows[0];
  const legacyViews = {
    ...viewsWith("r-live", null, { hostName: "A" }),
    ...viewsWith("r-paused", null, { hostName: "B", monitorPaused: true }),
    ...viewsWith("r-failed", makeRecording({ roomId: "r-failed" }), { hostName: "C" }),
    ...viewsWith("r-offline", null, { hostName: "D", isLive: false }),
  };
  const legacyList = roomStateItems(legacyRow, legacyViews);
  assert.equal(legacyList.unavailable, false);
  assert.deepEqual(
    legacyList.items.map((item) => [item.id, item.liveState, item.reason, item.route]),
    [
      ["r-failed", "unknown", "unknown", "unknown"],
      ["r-paused", "unknown", "paused", "unknown"],
      ["r-live", "live", null, "unknown"],
      ["r-offline", "offline", null, "unknown"],
    ],
  );
  assert.equal(legacyList.items[0].recording, true);
  assert.equal(legacyList.items.every((item) => item.fromStates === false), true);
  assert.equal(roomStateItems(legacyRow, {}, { viewsUnavailable: true }).unavailable, true);
  assert.equal(roomStateItems(legacyRow, {}, {}).unavailable, true);

  assert.equal(roomStateKind({ id: "x", monitorPaused: true, isLive: true }, ["x"]), "paused");
  assert.equal(roomStateKind({ id: "x", monitorPaused: false, isLive: true }, ["x"]), "unconfirmed");
  assert.equal(roomStateKind({ id: "x", monitorPaused: false, isLive: true }, []), "live");
});

test("routeMix separates actual batch/single/fallback/snapshot checks from batch config", () => {
  const health = makeHealth({
    batchRooms: 4,
    roomStates: makeStateSet([
      { roomId: "a", route: "batch" },
      { roomId: "b", route: "batch" },
      { roomId: "c", route: "single" },
      { roomId: "d", route: "fallback" },
      { roomId: "e", route: "snapshot" },
      { roomId: "f", route: "unknown" },
    ]),
  });
  const mix = routeMix(normalizeRoomStates(health), 6);
  assert.equal(mix.available, true);
  assert.equal(mix.total, 6);
  assert.deepEqual(mix.counts, { batch: 2, single: 1, fallback: 1, snapshot: 1, unknown: 1 });
  assert.notEqual(mix.counts.batch, health.batchRooms, "batchRooms is configuration, not actual batch checks");
  assert.equal(
    mix.counts.batch + mix.counts.single + mix.counts.fallback + mix.counts.snapshot + mix.counts.unknown,
    6,
  );

  const drawer = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  assert.match(drawer, /routeMix\(row\.roomStates, counts\.total\)/);
  assert.match(drawer, /tr\("routeMixTitle"\)/);
  assert.match(drawer, /tr\("statusBatchNote"\)/);
  assert.doesNotMatch(drawer, /batchRooms[^\n]*route/i);
});

test("recording hints follow active sessions and never claim normal when snapshots are unavailable", () => {
  const normal = recordingWith({
    recordingCount: 1,
    roomStates: makeStateSet([{ roomId: "room-1", liveState: "live", recording: true }]),
  });
  assert.equal(normal.total, 1);
  assert.equal(normal.normal, 1);
  assert.equal(normal.roomUnconfirmed, 0);
  assert.equal(normal.tone, "ok");
  assert.equal(normal.unavailable, false);
  assert.deepEqual(recordingShortText(normal), { key: "taskPlatforms.recNormal", count: 1 });

  // Legacy binding path still verifies with old fields when available.
  const legacyNormal = recordingWith({ recordingCount: 1 });
  assert.equal(legacyNormal.normal, 1);
  assert.equal(legacyNormal.tone, "ok");

  for (const qualityState of ["lower", "deferred"]) {
    const downgraded = recordingWith({
      recordingCount: 1,
      qualityState,
      roomStates: makeStateSet([
        { roomId: "room-1", liveState: "unknown", reason: "pending", recording: true },
      ]),
    });
    assert.equal(downgraded.downgraded, 1);
    assert.equal(downgraded.roomUnconfirmed, 0, "downgrade classification is preserved");
    assert.equal(downgraded.normal, 0);
    assert.equal(downgraded.tone, "warn");
  }
  const reconnecting = recordingWith({
    recordingCount: 1,
    qualityState: "lower",
    phase: "waiting_network",
    roomStates: makeStateSet([
      { roomId: "room-1", liveState: "unknown", reason: "stale", recording: true },
    ]),
  });
  assert.equal(reconnecting.reconnecting, 1);
  assert.equal(reconnecting.downgraded, 0);
  assert.equal(reconnecting.roomUnconfirmed, 0);
  const repair = recordingWith({
    recordingCount: 1,
    qualityState: "lower",
    phase: "waiting_network",
    waitingReason: "repair",
    roomStates: makeStateSet([
      { roomId: "room-1", liveState: "unknown", reason: "stale", recording: true },
    ]),
  });
  assert.equal(repair.repair, 1);
  assert.equal(repair.reconnecting, 0);
  assert.equal(repair.roomUnconfirmed, 0);

  const duplicate = recordingHint(
    "bilibili",
    makeHealth({ recording: 1 }),
    [
      makeRun({ id: "session:s1", roomId: "room-1" }),
      makeRun({ id: "session:s1-copy", roomId: "room-1" }),
    ],
    viewsWith("room-1", makeRecording()),
  );
  assert.equal(duplicate.normal, 1);
  assert.equal(duplicate.total, 1);

  const missingView = recordingWith({ recordingCount: 1, includeView: false });
  assert.equal(missingView.normal, 0);
  assert.equal(missingView.unknown, 1);
  assert.equal(missingView.tone, "warn");
  assert.equal(recordingShortText(missingView).key, "taskPlatforms.recUnknown");

  const wrongSession = recordingHint(
    "bilibili",
    makeHealth({ recording: 1 }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording({ sessionId: "other" })),
  );
  assert.equal(wrongSession.normal, 0);
  assert.equal(wrongSession.unknown, 1);

  const inactive = recordingHint(
    "bilibili",
    makeHealth({ recording: 0 }),
    [
      makeRun({ id: "session:s1", stage: "starting", roomId: "room-1" }),
      makeRun({ id: "session:s2", stage: "finalizing", roomId: "room-2" }),
      makeRun({ id: "session:s3", state: "running", stage: "postprocessing", roomId: "room-3" }),
    ],
    {
      ...viewsWith("room-1", makeRecording({ roomId: "room-1", sessionId: "s1" })),
      ...viewsWith("room-2", makeRecording({ roomId: "room-2", sessionId: "s2" })),
      ...viewsWith("room-3", makeRecording({ roomId: "room-3", sessionId: "s3" })),
    },
  );
  assert.equal(inactive.total, 0);
  assert.equal(inactive.tone, "none");

  const activeViews = viewsWith("room-1", makeRecording());
  const unavailable = recordingHint(
    "bilibili",
    makeHealth({ recording: 2, roomStates: makeStateSet([{ roomId: "room-1", liveState: "live" }]) }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    activeViews,
    { viewsUnavailable: true },
  );
  assert.equal(unavailable.total, 2);
  assert.equal(unavailable.normal, 0);
  assert.equal(unavailable.unknown, 2);
  assert.equal(unavailable.unavailable, true);
  assert.deepEqual(recordingShortText(unavailable), {
    key: "taskPlatforms.recUnavailable",
    count: 2,
  });
  assert.deepEqual(recordingParts(unavailable).map((part) => part.key), ["taskPlatforms.recUnavailable"]);
});

test("recordings in unknown, paused, offline, stale or legacy-unconfirmed rooms are never normal", () => {
  const cases = [
    {
      state: makeState({ roomId: "room-1", liveState: "unknown", reason: "pending", recording: true }),
      category: "roomUnconfirmed",
      key: "taskPlatforms.recRoomUnconfirmed",
      text: /录制中，房态待确认/,
      short: /房态待确认/,
    },
    {
      state: makeState({ roomId: "room-1", liveState: "unknown", reason: "paused", recording: true }),
      category: "roomPaused",
      key: "taskPlatforms.recRoomPaused",
      text: /录制中，房间已暂停监控/,
      short: /暂停监控/,
    },
    {
      state: makeState({ roomId: "room-1", liveState: "offline", recording: true }),
      category: "roomOffline",
      key: "taskPlatforms.recRoomOffline",
      text: /录制中，房态为未播/,
      short: /未播/,
    },
  ];
  for (const item of cases) {
    const hint = recordingWith({ recordingCount: 1, roomStates: [item.state] });
    assert.equal(hint.normal, 0, `${item.state.liveState}/${item.state.reason} must not be normal`);
    assert.equal(hint[item.category], 1);
    for (const other of ["roomOffline", "roomPaused", "roomUnconfirmed", "unknown"]) {
      if (other !== item.category) assert.equal(hint[other], 0, `${item.category} must not include ${other}`);
    }
    assert.equal(hint.tone, "warn");
    assert.deepEqual(recordingShortText(hint), { key: item.key, count: 1 });
    assert.match(interpolate(lookup(zh, item.key), { count: 1 }), item.text);
    assert.match(interpolate(lookup(en, item.key), { count: 1 }), /room/i);
    assert.doesNotMatch(interpolate(lookup(en, item.key), { count: 1 }), /\(s\)|recording\(s\)/);
    if (item.category !== "roomUnconfirmed") {
      assert.doesNotMatch(interpolate(lookup(zh, item.key), { count: 1 }), /待确认/);
    }
    assert.deepEqual(recordingParts(hint).map((part) => part.key), [item.key]);
  }

  // Stale snapshot overrides a previously live room state, but keeps stronger downgrade/retry classes.
  const staleLive = recordingWith({
    recordingCount: 1,
    stale: true,
    roomStates: makeStateSet([
      { roomId: "room-1", liveState: "live", recording: true },
      { roomId: "room-2", liveState: "offline" },
    ]),
  });
  assert.equal(staleLive.normal, 0);
  assert.equal(staleLive.roomUnconfirmed, 1);
  assert.equal(staleLive.tone, "warn");
  const staleDowngraded = recordingWith({
    recordingCount: 1,
    stale: true,
    qualityState: "lower",
    roomStates: makeStateSet([{ roomId: "room-1", liveState: "live", recording: true }]),
  });
  assert.equal(staleDowngraded.downgraded, 1);
  assert.equal(staleDowngraded.normal, 0);

  // Legacy fields: without unconfirmedRoomIds we cannot confirm normal; paused/unconfirmed are not normal.
  const legacyNoList = makeHealth({ recording: 1 });
  delete legacyNoList.unconfirmedRoomIds;
  const cannotConfirm = recordingHint(
    "bilibili",
    legacyNoList,
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording()),
  );
  assert.equal(cannotConfirm.normal, 0);
  assert.equal(cannotConfirm.roomUnconfirmed, 1);
  const legacyUnconfirmed = recordingHint(
    "bilibili",
    makeHealth({ recording: 1, unconfirmedRoomIds: ["room-1"] }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording()),
  );
  assert.equal(legacyUnconfirmed.normal, 0);
  assert.equal(legacyUnconfirmed.roomUnconfirmed, 1);
  const legacyPaused = recordingHint(
    "bilibili",
    makeHealth({ recording: 1 }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording(), { monitorPaused: true }),
  );
  assert.equal(legacyPaused.normal, 0);
  assert.equal(legacyPaused.roomPaused, 1);
  const legacyOffline = recordingHint(
    "bilibili",
    makeHealth({ recording: 1 }),
    [makeRun({ id: "session:s1", roomId: "room-1" })],
    viewsWith("room-1", makeRecording(), { isLive: false }),
  );
  assert.equal(legacyOffline.normal, 0);
  assert.equal(legacyOffline.roomOffline, 1);
  assert.equal(legacyOffline.roomUnconfirmed, 0);

  // A live room whose recording flag is false in the same snapshot is inconsistent, not normal.
  const mismatchedRecordingFlag = recordingWith({
    recordingCount: 1,
    roomStates: makeStateSet([{ roomId: "room-1", liveState: "live", recording: false }]),
  });
  assert.equal(mismatchedRecordingFlag.normal, 0);
  assert.equal(mismatchedRecordingFlag.unknown, 1, "unrecorded run must not occupy the recording quota");
  assert.equal(mismatchedRecordingFlag.roomUnconfirmed, 0);

  // Snapshot mismatch: room A looks live in stale views but state says it is not recording;
  // room B is the actual recording and is offline. A must not consume B's slot or be called normal.
  const mismatchHealth = makeHealth({
    platform: "bilibili",
    rooms: 2,
    live: 1,
    recording: 1,
    roomStates: [
      makeState({ roomId: "room-a", liveState: "live", recording: false }),
      makeState({ roomId: "room-b", liveState: "offline", recording: true }),
    ],
  });
  const mismatchViews = {
    ...viewsWith("room-a", makeRecording({ roomId: "room-a", sessionId: "sa" })),
    ...viewsWith("room-b", makeRecording({ roomId: "room-b", sessionId: "sb" })),
  };
  const mismatch = recordingHint(
    "bilibili",
    mismatchHealth,
    [
      makeRun({ id: "session:sa", roomId: "room-a" }),
      makeRun({ id: "session:sb", roomId: "room-b" }),
    ],
    mismatchViews,
  );
  assert.equal(mismatch.normal, 0);
  assert.equal(mismatch.roomOffline, 1, "only room B matches state.recording===true");
  assert.equal(mismatch.unknown, 0);
  const reversedViews = {
    ...viewsWith("room-a", makeRecording({ roomId: "room-a", sessionId: "sa" })),
  };
  const missingB = recordingHint(
    "bilibili",
    mismatchHealth,
    [makeRun({ id: "session:sa", roomId: "room-a" })],
    reversedViews,
  );
  assert.equal(missingB.normal, 0);
  assert.equal(missingB.unknown, 1, "A cannot fill B's recording quota");
  assert.equal(missingB.roomOffline, 0);

  // Multiple categories stay distinct and recAttention reports the issue total.
  const mixed = recordingHint(
    "bilibili",
    makeHealth({ recording: 2, roomStates: makeStateSet([
      { roomId: "room-1", liveState: "live", recording: true },
      { roomId: "room-2", liveState: "live", recording: true },
    ]) }),
    [
      makeRun({ id: "session:s1", roomId: "room-1" }),
      makeRun({ id: "session:s2", roomId: "room-2" }),
    ],
    {
      ...viewsWith("room-1", makeRecording({ roomId: "room-1", sessionId: "s1", qualityState: "lower" })),
      ...viewsWith("room-2", makeRecording({ roomId: "room-2", sessionId: "s2", phase: "waiting_network" })),
    },
  );
  assert.equal(mixed.downgraded, 1);
  assert.equal(mixed.reconnecting, 1);
  assert.equal(mixed.issueCount, 2);
  assert.deepEqual(recordingShortText(mixed), { key: "taskPlatforms.recAttention", count: 2 });
  assert.deepEqual(recordingParts(mixed).map((part) => part.key), [
    "taskPlatforms.recDowngraded",
    "taskPlatforms.recReconnecting",
  ]);
});

test("overview summary separates stale, unknown accounts, paused/empty mixes, unchecked and anonymous", () => {
  const modelFor = (health, options = {}) =>
    buildOverviewModel(makeCenter({ platforms: Array.isArray(health) ? health : [health] }), {}, options);

  assert.equal(overviewMonitorState(modelFor(makeHealth({ monitorOutcome: "ok" })).summary), "ok");
  assert.equal(overviewMonitorState(modelFor(makeHealth({ monitorEnabled: false })).summary), "off");
  assert.equal(overviewMonitorState(modelFor(makeHealth({ monitorEnabled: null })).summary), "unknown");

  const emptyRooms = modelFor(
    makeHealth({
      auth: "none",
      rooms: 0,
      live: 0,
      paused: 0,
      monitorOutcome: null,
      lastCheckedAt: null,
      nextCheckInSecs: null,
    }),
  );
  assert.equal(emptyRooms.summary.authNone, 1);
  assert.equal(emptyRooms.summary.monitorAbnormal, 0);
  assert.equal(overviewMonitorState(emptyRooms.summary), "no-rooms");
  assert.equal(
    overviewMonitorPresentation(emptyRooms.summary).headerKey,
    "taskPlatforms.headerMonitorNoRooms",
  );

  const mixedPaused = modelFor([
    makeHealth({
      platform: "bilibili",
      auth: "none",
      rooms: 1,
      live: 0,
      paused: 1,
      unconfirmedRoomIds: ["r1"],
      roomStates: makeStateSet([{ roomId: "r1", liveState: "unknown", reason: "paused" }]),
    }),
    makeHealth({
      platform: "douyu",
      auth: "none",
      rooms: 1,
      live: 0,
      paused: 1,
      unconfirmedRoomIds: ["r2"],
      roomStates: makeStateSet([{ roomId: "r2", liveState: "unknown", reason: "paused" }]),
    }),
    makeHealth({ platform: "douyin", auth: "none", rooms: 0, live: 0, paused: 0, monitorOutcome: null, lastCheckedAt: null, nextCheckInSecs: null }),
    makeHealth({ platform: "huya", auth: "none", rooms: 0, live: 0, paused: 0, monitorOutcome: null, lastCheckedAt: null, nextCheckInSecs: null }),
  ]);
  assert.equal(mixedPaused.summary.authNone, 4);
  assert.equal(mixedPaused.summary.rooms, 2);
  assert.equal(mixedPaused.summary.paused, 2);
  assert.equal(mixedPaused.summary.unconfirmed, 0);
  assert.equal(mixedPaused.summary.monitorAbnormal, 0);
  assert.equal(overviewMonitorState(mixedPaused.summary), "all-paused");
  assert.equal(
    overviewMonitorPresentation(mixedPaused.summary).headerKey,
    "taskPlatforms.headerMonitorAllPaused",
  );

  const notChecked = modelFor(
    makeHealth({ auth: "none", monitorOutcome: null, lastCheckedAt: null, nextCheckInSecs: null }),
  );
  assert.equal(overviewMonitorState(notChecked.summary), "not-checked");
  assert.equal(notChecked.rows[0].monitor, "not-checked");

  const pending = modelFor(
    makeHealth({ auth: "none", monitorOutcome: null, lastCheckedAt: null, nextCheckInSecs: 30 }),
  );
  assert.equal(overviewMonitorState(pending.summary), "pending");
  assert.equal(pending.rows[0].monitor, "first-pending");

  const anonymous = modelFor(makeHealth({ auth: "none", monitorOutcome: "ok" }));
  assert.equal(overviewMonitorState(anonymous.summary), "anonymous");
  assert.equal(anonymous.rows[0].login, "none");
  assert.equal(
    overviewMonitorPresentation(anonymous.summary).headerKey,
    "taskPlatforms.headerMonitorAnonymous",
  );

  const unknownAccount = modelFor(makeHealth({ auth: "unknown", monitorOutcome: "ok" }));
  assert.equal(unknownAccount.summary.authUnknown, 1);
  assert.equal(unknownAccount.summary.monitorAbnormal, 0);
  assert.equal(overviewMonitorState(unknownAccount.summary), "ok");
  assert.equal(unknownAccount.rows[0].login, "unknown");

  const suspended = modelFor(makeHealth({ auth: "suspended", level: "warn", monitorOutcome: "ok" }));
  assert.equal(suspended.rows[0].login, "suspended");
  assert.equal(suspended.summary.authSuspended, 1);
  assert.equal(suspended.summary.authOk + suspended.summary.authExpired + suspended.summary.authUnknown, 0);
  assert.deepEqual(overviewAuthRatio(suspended.summary), { ok: 0, known: 1 });
  assert.equal(overviewMonitorState(suspended.summary), "ok");

  const expiredHealthyMonitor = modelFor(makeHealth({ auth: "expired", level: "error", monitorOutcome: "ok" }));
  assert.equal(expiredHealthyMonitor.summary.authExpired, 1);
  assert.equal(expiredHealthyMonitor.summary.monitorAbnormal, 0);
  assert.equal(overviewMonitorState(expiredHealthyMonitor.summary), "ok");

  for (const outcome of ["throttled", "failed", "retry", "paused", "unknown", "stale"]) {
    const model = modelFor(
      makeHealth({ monitorOutcome: outcome, paused: outcome === "paused" ? 1 : 0, live: 0 }),
    );
    assert.equal(model.summary.monitorAbnormal, 1, `${outcome} should be abnormal`);
    assert.equal(overviewMonitorState(model.summary), "abnormal");
    assert.equal(model.rows[0].outcome, outcome);
  }

  const checking = modelFor(makeHealth({ checking: true, monitorOutcome: "ok" }));
  assert.equal(overviewMonitorState(checking.summary), "checking");
  assert.equal(
    overviewMonitorPresentation(checking.summary).headerKey,
    "taskPlatforms.headerMonitorChecking",
  );

  const staleModel = modelFor(makeHealth({ monitorOutcome: "ok" }), { stale: true });
  assert.equal(overviewMonitorState(staleModel.summary), "stale");
  assert.equal(overviewMonitorPresentation(staleModel.summary).headerKey, "taskPlatforms.headerStale");

  const mixedStale = modelFor([
    makeHealth({ platform: "bilibili", monitorOutcome: "stale" }),
    makeHealth({ platform: "douyu", monitorOutcome: "ok" }),
  ]);
  assert.equal(mixedStale.summary.monitorStale, 1);
  assert.equal(overviewMonitorState(mixedStale.summary), "abnormal");
  assert.equal(overviewMonitorPresentation(modelFor([]).summary).state, "empty");
  const abnormalCopy = overviewMonitorPresentation(modelFor(makeHealth({ monitorOutcome: "failed" })).summary);
  assert.equal(abnormalCopy.state, "abnormal");
  assert.equal(abnormalCopy.count, 1);
});

test("top KPI room summary adds all registered platforms and matches room buckets", () => {
  const platforms = [
    makeHealth({
      platform: "bilibili",
      rooms: 3,
      live: 0,
      paused: 1,
      recording: 1,
      unconfirmedRoomIds: ["b1", "b2", "b3"],
      roomStates: makeStateSet([
        { roomId: "b1", liveState: "unknown", reason: "paused", recording: true },
        { roomId: "b2", liveState: "unknown", reason: "pending" },
        { roomId: "b3", liveState: "unknown", reason: "pending" },
      ]),
    }),
    makeHealth({
      platform: "douyu",
      rooms: 2,
      live: 1,
      recording: 2,
      roomStates: makeStateSet([
        { roomId: "d1", liveState: "live", recording: true },
        { roomId: "d2", liveState: "offline", recording: true },
      ]),
    }),
    makeHealth({
      platform: "douyin",
      auth: "unknown",
      rooms: 1,
      live: 0,
      roomStates: makeStateSet([
        { roomId: "y1", liveState: "unknown", reason: "disabled" },
      ]),
    }),
    makeHealth({ platform: "huya", auth: "expired", rooms: 0, live: 0, recording: 0, roomStates: [] }),
  ];
  const center = makeCenter({ platforms });
  center.incidents = [{ id: "i1" }];
  center.summary = { rooms: 999, live: 999, recording: 99, queued: 0, running: 0, failed: 0, incidents: 1 };
  const model = buildOverviewModel(center, {});
  assert.deepEqual(
    {
      rooms: model.summary.rooms,
      live: model.summary.live,
      offline: model.summary.offline,
      unconfirmed: model.summary.unconfirmed,
      paused: model.summary.paused,
      recording: model.summary.recording,
    },
    { rooms: 6, live: 1, offline: 1, unconfirmed: 3, paused: 1, recording: 3 },
  );
  assert.equal(
    model.summary.live + model.summary.offline + model.summary.unconfirmed + model.summary.paused,
    model.summary.rooms,
  );
  assert.deepEqual(platformRoomMetricSummary(center), {
    rooms: 6,
    live: 1,
    offline: 1,
    unknown: 3,
    paused: 1,
    recording: 3,
  });
  assert.deepEqual(summaryCounts(center, 2), {
    authOk: 2,
    connected: 4,
    rooms: 6,
    live: 1,
    recording: 3,
    pending: 3,
  });
  assert.equal(platformMetricSummary(center).unconfirmedRooms, 3, "paused is excluded from pending KPI");
  assert.equal(overviewAuthRatio(model.summary).known, 3, "unknown account stays out of the KPI denominator");

  // Legacy snapshot without roomStates keeps old global summary fallback.
  const legacyCenter = makeCenter({
    platforms: [
      makeHealth({ platform: "bilibili", rooms: 2, live: 1, recording: 1, paused: 0 }),
      makeHealth({ platform: "douyu", rooms: 2, live: 1, recording: 0, paused: 0 }),
    ],
  });
  legacyCenter.summary = { rooms: 4, live: 2, recording: 1, queued: 0, running: 0, failed: 0, incidents: 0 };
  assert.deepEqual(platformRoomMetricSummary(legacyCenter), {
    rooms: 4,
    live: 2,
    offline: 2,
    unknown: 0,
    paused: 0,
    recording: 1,
  });

  // Bilibili screenshot case: 3 rooms, 1 paused, 2 waiting, 1 recording in a paused room.
  const screenshot = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          platform: "bilibili",
          rooms: 3,
          live: 0,
          paused: 1,
          recording: 1,
          unconfirmedRoomIds: ["b1", "b2", "b3"],
          roomStates: makeStateSet([
            { roomId: "b1", liveState: "unknown", reason: "paused", recording: true },
            { roomId: "b2", liveState: "unknown", reason: "pending" },
            { roomId: "b3", liveState: "unknown", reason: "pending" },
          ]),
        }),
      ],
      running: [makeRun({ id: "session:s1", platform: "bilibili", roomId: "b1" })],
    }),
    viewsWith("b1", makeRecording({ roomId: "b1" })),
  );
  const bili = screenshot.rows[0];
  assert.deepEqual(
    [bili.rooms.total, bili.rooms.live, bili.rooms.offline, bili.rooms.unknown, bili.rooms.paused],
    [3, 0, 0, 2, 1],
  );
  assert.equal(bili.recording.normal, 0);
  assert.equal(bili.recording.roomPaused, 1, "paused room recording is not generic unconfirmed");
  assert.equal(bili.recording.roomUnconfirmed, 0);
  assert.equal(recordingShortText(bili.recording).key, "taskPlatforms.recRoomPaused");
  assert.equal(
    overviewHeadlineItems(screenshot.rows, screenshot.summary).some(
      (item) => item.key === "taskPlatforms.headlineRecRoomPaused" && item.count === 1,
    ),
    true,
  );
  assert.equal(
    overviewHeadlineItems(screenshot.rows, screenshot.summary).some(
      (item) => item.key === "taskPlatforms.headlineHealthy",
    ),
    false,
  );
});

test("legacy snapshot live KPI hint excludes paused rooms without double counting", () => {
  const legacyHealth = makeHealth({
    platform: "bilibili",
    rooms: 3,
    live: 0,
    paused: 1,
    unconfirmedRoomIds: ["b1", "b2", "b3"],
  });
  delete legacyHealth.roomStates;
  const center = makeCenter({ platforms: [legacyHealth] });
  center.summary = { rooms: 3, live: 0, recording: 0, queued: 0, running: 0, failed: 0, incidents: 0 };
  const rooms = platformRoomMetricSummary(center);
  assert.deepEqual(
    { rooms: rooms.rooms, live: rooms.live, offline: rooms.offline, unknown: rooms.unknown, paused: rooms.paused },
    { rooms: 3, live: 0, offline: 0, unknown: 2, paused: 1 },
  );
  assert.equal(
    platformMetricSummary(center).unconfirmedRooms,
    2,
    "legacy unconfirmedRoomIds include paused; pending must not double-count paused",
  );
  assert.equal(platformMetricSummary(center).unconfirmedRooms, rooms.unknown);

  const live = liveInfo(legacyHealth);
  assert.equal(live.unconfirmed, 2);
  assert.equal(rooms.unknown + rooms.paused, legacyHealth.rooms);

  // Top KPI hint uses roomMetrics.unknown (unique pending) and appends paused separately.
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  const liveHintBlock = tasksPage.slice(
    tasksPage.indexOf("const pendingRooms = roomMetrics.unknown;"),
    tasksPage.indexOf("const partialNotices"),
  );
  assert.match(liveHintBlock, /const pendingRooms = roomMetrics\.unknown;/);
  assert.match(liveHintBlock, /pendingRooms > 0/);
  assert.match(liveHintBlock, /t\("tasks\.kpiUnconfirmedUnit", \{\s*n: pendingRooms/);
  assert.match(liveHintBlock, /roomMetrics\.paused > 0/);
  assert.doesNotMatch(liveHintBlock, /metrics\.unconfirmedRooms/);
  assert.equal(
    interpolate(zh.tasks.kpiUnconfirmedUnit, { n: rooms.unknown }),
    "另有 2 个房间待确认是否在播。",
  );
  assert.equal(
    interpolate(zh.tasks.kpiPausedUnit, { n: rooms.paused }),
    "1 个房间已暂停监控。",
  );

  const mixedHealth = makeHealth({
    rooms: 3,
    live: 0,
    paused: 1,
    unconfirmedRoomIds: ["r1", "r2", "r3"],
    roomStates: makeStateSet([
      { roomId: "r1", liveState: "unknown", reason: "paused" },
      { roomId: "r2", liveState: "unknown", reason: "pending" },
      { roomId: "r3", liveState: "unknown", reason: "pending" },
    ]),
  });
  const mixedCenter = makeCenter({ platforms: [mixedHealth] });
  assert.equal(platformRoomMetricSummary(mixedCenter).unknown, 2);
  assert.equal(platformRoomMetricSummary(mixedCenter).paused, 1);
  assert.equal(platformMetricSummary(mixedCenter).unconfirmedRooms, 2);
});

test("related tasks merge history with attentionRuns by id and ignore duplicate/foreign runs", () => {
  const center = makeCenter({
    running: [
      makeRun({ id: "session:q", platform: "bilibili", state: "queued", stage: "queued", startedAt: 20 }),
      makeRun({ id: "session:a", platform: "bilibili", state: "recording", startedAt: 30 }),
      makeRun({ id: "session:other", platform: "douyu", state: "recording" }),
    ],
    history: [
      makeRun({ id: "session:h1", platform: "bilibili", state: "failed", endedAt: 100, startedAt: 90 }),
      makeRun({ id: "session:h2", platform: "bilibili", state: "done", endedAt: 200, startedAt: 190 }),
    ],
    attentionRuns: [
      makeRun({ id: "session:h2", platform: "bilibili", state: "done", endedAt: 200, startedAt: 190 }),
      makeRun({ id: "session:extra", platform: "bilibili", state: "failed", endedAt: 150, startedAt: 120 }),
      makeRun({ id: "session:foreign", platform: "douyu", state: "failed", endedAt: 999, startedAt: 990 }),
    ],
  });
  const related = relatedRunsFor(center, "bilibili");
  assert.deepEqual(
    related.items.map((item) => item.run.id),
    ["session:a", "session:q", "session:h2", "session:extra", "session:h1"],
  );
  assert.deepEqual([related.active, related.queued, related.history], [1, 1, 3]);
  const legacyCenter = { ...center };
  delete legacyCenter.attentionRuns;
  assert.equal(relatedRunsFor(legacyCenter, "bilibili").history, 2);
});

test("trend sampler stays bounded to one hour, splits gaps, and draws no line for single samples", () => {
  const empty = buildTrendView([]);
  assert.deepEqual(empty.points, []);
  assert.deepEqual(empty.segments, []);
  assert.equal(empty.latest, null);
  assert.equal(empty.peak, null);
  assert.equal(empty.spanMs, 0);
  assert.equal(trendShape(empty), "empty");
  const emptyGeometry = buildSparkline(empty, 46, 22, 2);
  assert.deepEqual(emptyGeometry.segments, []);
  assert.equal(emptyGeometry.latest, null);

  let samples = appendTrendSample([], { at: 10_000, value: 2 });
  assert.equal(samples.length, 1);
  assert.equal(appendTrendSample(samples, { at: 10_000, value: 5 }), samples);
  assert.equal(appendTrendSample(samples, { at: 9_000, value: 1 }), samples);
  samples = appendTrendSample(samples, { at: 12_000, value: 1 });
  assert.deepEqual(samples, [
    { at: 10_000, value: 2 },
    { at: 12_000, value: 1 },
  ]);

  const windowed = appendTrendSample(
    [
      { at: 0, value: 9 },
      { at: 5_000, value: 1 },
    ],
    { at: TREND_WINDOW_MS + 5_000, value: 3 },
  );
  assert.deepEqual(windowed, [
    { at: 5_000, value: 1 },
    { at: TREND_WINDOW_MS + 5_000, value: 3 },
  ]);

  let bounded = [];
  for (let index = 0; index < TREND_MAX_SAMPLES + 50; index += 1) {
    bounded = appendTrendSample(bounded, { at: 1_000 + index * 1_000, value: index % 3 });
  }
  assert.equal(bounded.length, TREND_MAX_SAMPLES);
  assert.equal(bounded[bounded.length - 1].at, 1_000 + (TREND_MAX_SAMPLES + 49) * 1_000);

  const at = 10 * TREND_WINDOW_MS;
  const view = buildTrendView([
    { at: at - 61 * 60_000, value: 9 },
    { at: at - 60 * 60_000 - 1, value: 8 },
    { at: at - 50 * 60_000, value: 1 },
    { at: at - 10 * 60_000, value: 3 },
    { at: at - 10 * 60_000 + 2_000, value: 2 },
    { at: at, value: 4 },
  ]);
  assert.equal(view.windowEnd, at);
  assert.equal(view.windowStart, at - TREND_WINDOW_MS);
  assert.equal(view.rangeStart, at - 50 * 60_000);
  assert.equal(view.rangeEnd, at);
  assert.equal(view.spanMs, 50 * 60_000);
  assert.deepEqual(view.points.map((point) => point.value), [1, 3, 2, 4]);
  assert.equal(view.latest, 4);
  assert.equal(view.peak, 4);
  assert.equal(view.sampleCount, 4);
  assert.deepEqual(
    view.segments.map((segment) => segment.map((point) => point.value)),
    [[1], [3, 2], [4]],
  );
  assert.equal(trendShape(view), "trend");
  const geometry = buildSparkline(view, 100, 24, 2);
  assert.equal(geometry.segments.length, 3);
  assert.equal(geometry.latest.value, 4);
  assert.equal(geometry.segments[0][0].x, 2, "adaptive range starts at left padding");
  assert.equal(geometry.latest.x, 98, "adaptive range ends at right padding");

  const shortView = buildTrendView([
    { at: 1_000_000, value: 1 },
    { at: 1_002_000, value: 2 },
  ]);
  assert.equal(shortView.windowStart, 1_002_000 - TREND_WINDOW_MS);
  assert.equal(shortView.rangeStart, 1_000_000);
  assert.equal(shortView.rangeEnd, 1_002_000);
  assert.equal(shortView.spanMs, 2_000);
  const shortGeometry = buildSparkline(shortView, 46, 22, 2);
  const [shortStart, shortEnd] = shortGeometry.segments[0];
  assert.ok(shortEnd.x - shortStart.x >= 40, "short observations spread across full sparkline width");
  assert.equal(shortStart.x, 2);
  assert.equal(shortEnd.x, 44);

  const single = buildTrendView([{ at: 10_000, value: 2 }]);
  assert.equal(single.latest, 2, "single observation keeps its real value");
  assert.equal(single.sampleCount, 1);
  assert.equal(single.rangeStart, 10_000);
  assert.equal(single.rangeEnd, 10_000);
  assert.equal(single.spanMs, 0);
  assert.equal(trendShape(single), "flat");
  assert.equal(
    trendShape(buildTrendView([
      { at: 10_000, value: 2 },
      { at: 12_000 + TREND_GAP_MS, value: 1 },
    ])),
    "flat",
    "isolated single samples do not become standalone dots",
  );
  assert.equal(
    trendShape(buildTrendView([
      { at: 10_000, value: 2 },
      { at: 12_000, value: 3 },
    ])),
    "trend",
  );

  const merged = mergeTrendSnapshots({}, 10_000, [
    { platform: "bilibili", recording: 2 },
    { platform: "douyu", recording: 0 },
    { platform: "bad", recording: Number.NaN },
  ]);
  assert.deepEqual(merged.bilibili, [{ at: 10_000, value: 2 }]);
  assert.deepEqual(merged.douyu, [{ at: 10_000, value: 0 }]);
  assert.equal("bad" in merged, false);
  const same = mergeTrendSnapshots(merged, 10_000, [
    { platform: "bilibili", recording: 2 },
    { platform: "douyu", recording: 0 },
  ]);
  assert.equal(same, merged);
});

test("trend session store survives remount-like reads, dedupes timestamps, and prunes after one hour", () => {
  const store = createTrendStore();
  assert.deepEqual(store.getTrends(), {});
  const first = store.record(1_000_000, [
    { platform: "bilibili", recording: 1 },
    { platform: "douyu", recording: 0 },
  ]);
  assert.equal(store.getTrends(), first, "a later mount reads the same session cache");
  assert.equal(first.bilibili.length, 1);
  assert.equal(first.douyu.length, 1);

  const duplicate = store.record(1_000_000, [
    { platform: "bilibili", recording: 1 },
    { platform: "douyu", recording: 0 },
  ]);
  assert.equal(duplicate, first, "same snapshot keeps identity and avoids storing duplicate samples");

  const next = store.record(1_002_000, [{ platform: "bilibili", recording: 2 }]);
  assert.equal(next.bilibili.length, 2);
  assert.equal(next.douyu.length, 1, "recent samples stay for platforms absent from one snapshot");

  const expiredAt = 1_002_000 + TREND_WINDOW_MS + 10_000;
  const pruned = store.record(expiredAt, [{ platform: "bilibili", recording: 0 }]);
  assert.equal(pruned.bilibili.length, 1, "samples older than one hour are dropped");
  assert.equal(pruned.bilibili[0].at, expiredAt);
  assert.equal("douyu" in pruned, false, "expired absent platforms are pruned");

  store.clear();
  assert.deepEqual(store.getTrends(), {});
});

test("trend segments break on page leave or hidden resume without breaking StrictMode replays", () => {
  const store = createTrendStore();
  const firstView = Symbol("overview-a");
  store.attach(firstView);
  store.record(10_000, [{ platform: "bilibili", recording: 1 }]);
  store.record(12_000, [{ platform: "bilibili", recording: 1 }]);
  assert.equal(
    buildTrendView(store.getTrends().bilibili).segments.length,
    1,
    "continuous visible samples stay connected",
  );

  store.detach(firstView);
  const secondView = Symbol("overview-b");
  store.attach(secondView);
  store.record(14_000, [{ platform: "bilibili", recording: 2 }]);
  const afterLeave = buildTrendView(store.getTrends().bilibili);
  assert.equal(afterLeave.points.length, 3);
  assert.equal(afterLeave.segments.length, 2, "leave and return breaks even under the 15s gap");
  assert.deepEqual(
    afterLeave.segments.map((segment) => segment.map((point) => point.value)),
    [[1, 1], [2]],
  );

  // Same-instance StrictMode cleanup/re-setup is not a real leave.
  store.detach(secondView);
  store.attach(secondView);
  store.record(16_000, [{ platform: "bilibili", recording: 3 }]);
  const afterStrictReplay = buildTrendView(store.getTrends().bilibili);
  assert.deepEqual(
    afterStrictReplay.segments.map((segment) => segment.map((point) => point.value)),
    [[1, 1], [2, 3]],
  );

  // Hidden resume marks a break; duplicate same-timestamp snapshots do not consume it.
  store.noteSuspension();
  store.record(16_000, [{ platform: "bilibili", recording: 3 }]);
  store.record(18_000, [{ platform: "bilibili", recording: 4 }]);
  const afterHidden = buildTrendView(store.getTrends().bilibili);
  assert.deepEqual(
    afterHidden.segments.map((segment) => segment.map((point) => point.value)),
    [[1, 1], [2, 3], [4]],
  );

  // Real leave + same-timestamp duplicate + StrictMode replay keeps the pending break.
  const strict = createTrendStore();
  const oldToken = Symbol("strict-old");
  strict.attach(oldToken);
  strict.record(10_000, [{ platform: "bilibili", recording: 1 }]);
  strict.detach(oldToken);
  const newToken = Symbol("strict-new");
  strict.attach(newToken);
  strict.record(10_000, [{ platform: "bilibili", recording: 1 }]);
  strict.detach(newToken);
  strict.attach(newToken);
  strict.record(12_000, [{ platform: "bilibili", recording: 2 }]);
  const strictView = buildTrendView(strict.getTrends().bilibili);
  assert.equal(strictView.points.length, 2);
  assert.equal(strictView.segments.length, 2);
  assert.deepEqual(
    strictView.segments.map((segment) => segment.map((point) => point.value)),
    [[1], [2]],
  );
  strict.clear();
});

test("switching platforms or losing snapshots keeps rows, trends and recording flags scoped", () => {
  const firstCenter = makeCenter({
    generatedAt: 10_000,
    platforms: [
      makeHealth({
        platform: "bilibili",
        recording: 1,
        roomStates: makeStateSet([
          { roomId: "b1", liveState: "live", recording: true, route: "batch" },
          { roomId: "b2", liveState: "unknown", reason: "pending", route: "single" },
        ]),
        rooms: 2,
        live: 1,
      }),
      makeHealth({
        platform: "douyu",
        recording: 0,
        rooms: 2,
        live: 1,
        roomStates: makeStateSet([
          { roomId: "d1", liveState: "live", route: "snapshot" },
          { roomId: "d2", liveState: "offline", route: "snapshot" },
        ]),
      }),
    ],
    running: [makeRun({ id: "session:s1", platform: "bilibili", roomId: "b1" })],
  });
  const first = buildOverviewModel(firstCenter, viewsWith("b1", makeRecording({ roomId: "b1" })));
  assert.deepEqual(first.rows.map((row) => row.id), ["bilibili", "douyu"]);
  assert.equal(first.rows[0].recording.normal, 1);
  let trends = mergeTrendSnapshots({}, 10_000_000, firstCenter.platforms);
  assert.equal(trends.bilibili.length, 1);
  assert.equal(trends.douyu.length, 1);

  // Platform switching / snapshot loss: next snapshot only carries bilibili; douyu must not leak into rows.
  const secondCenter = makeCenter({
    generatedAt: 10_002,
    platforms: [
      makeHealth({
        platform: "bilibili",
        recording: 1,
        rooms: 2,
        live: 1,
        roomStates: makeStateSet([
          { roomId: "b1", liveState: "live", recording: true, route: "batch" },
          { roomId: "b2", liveState: "live", route: "single" },
        ]),
      }),
    ],
    running: [makeRun({ id: "session:s1", platform: "bilibili", roomId: "b1" })],
  });
  const second = buildOverviewModel(secondCenter, viewsWith("b1", makeRecording({ roomId: "b1" })));
  assert.deepEqual(second.rows.map((row) => row.id), ["bilibili"]);
  assert.equal(second.summary.rooms, 2);
  assert.equal(second.summary.paused, 0);
  trends = mergeTrendSnapshots(trends, 10_002_000, secondCenter.platforms);
  assert.equal(trends.bilibili.length, 2);
  assert.equal(trends.douyu.length, 1, "old platform samples stay bounded but are not shown as a current row");

  // Snapshot loss (stale): live recording must not be reported normal.
  const staleCenter = buildOverviewModel(
    secondCenter,
    viewsWith("b1", makeRecording({ roomId: "b1" })),
    { stale: true },
  );
  const staleRow = staleCenter.rows[0];
  assert.equal(staleRow.monitor, "outcome-stale");
  assert.equal(staleRow.outcome, "stale");
  assert.equal(staleRow.stale, true);
  assert.equal(staleRow.recording.normal, 0);
  assert.equal(staleRow.recording.roomUnconfirmed, 1);
  assert.equal(staleRow.recording.tone, "warn");

  // Views missing: centre snapshot still holds roomStates, so per-room states remain available.
  const viewsMissing = buildOverviewModel(secondCenter, {}, { viewsUnavailable: true });
  assert.equal(viewsMissing.rows[0].viewsUnavailable, true);
  assert.equal(viewsMissing.rows[0].recording.unavailable, true);
  assert.equal(viewsMissing.rows[0].recording.unknown, 1);
  assert.equal(viewsMissing.rows[0].rooms.unknown, 0);
  const items = roomStateItems(viewsMissing.rows[0], {}, { viewsUnavailable: true });
  assert.equal(items.unavailable, false);
  assert.equal(items.items.length, 2);
});

test("overview headline names specific platforms, counts affected rooms and prioritizes issues", () => {
  const running = [
    makeRun({ id: "session:s1", platform: "bilibili", roomId: "bili-1" }),
    makeRun({ id: "session:s1", platform: "douyu", roomId: "douyu-1" }),
    makeRun({ id: "session:s1", platform: "douyin", roomId: "douyin-1" }),
  ];
  const views = {
    ...viewsWith("bili-1", makeRecording({ roomId: "bili-1", sessionId: "s1" }), { platform: "bilibili" }),
    ...viewsWith(
      "douyu-1",
      makeRecording({ roomId: "douyu-1", sessionId: "s1", qualityState: "lower" }),
      { platform: "douyu" },
    ),
    ...viewsWith(
      "douyin-1",
      makeRecording({ roomId: "douyin-1", sessionId: "s1", phase: "waiting_network" }),
      { platform: "douyin" },
    ),
  };
  const platforms = [
    makeHealth({
      platform: "bilibili",
      rooms: 3,
      live: 1,
      paused: 1,
      recording: 1,
      monitorOutcome: "failed",
      unconfirmedRoomIds: ["b2", "b3"],
      roomStates: makeStateSet([
        { roomId: "bili-1", liveState: "live", route: "batch", recording: true },
        { roomId: "b2", liveState: "unknown", reason: "failed", route: "single" },
        { roomId: "b3", liveState: "unknown", reason: "paused", route: "unknown" },
      ]),
    }),
    makeHealth({
      platform: "douyu",
      auth: "none",
      rooms: 3,
      live: 1,
      paused: 1,
      recording: 1,
      unconfirmedRoomIds: ["d2", "d3"],
      roomStates: makeStateSet([
        { roomId: "douyu-1", liveState: "live", route: "fallback", recording: true },
        { roomId: "d2", liveState: "unknown", reason: "pending", route: "fallback" },
        { roomId: "d3", liveState: "unknown", reason: "paused", route: "unknown" },
      ]),
    }),
    makeHealth({
      platform: "douyin",
      rooms: 3,
      live: 1,
      paused: 1,
      recording: 1,
      monitorOutcome: "retry",
      backoff: true,
      nextCheckInSecs: 132,
      unconfirmedRoomIds: ["y2", "y3"],
      roomStates: makeStateSet([
        { roomId: "douyin-1", liveState: "live", route: "snapshot", recording: true },
        { roomId: "y2", liveState: "unknown", reason: "retry", route: "batch" },
        { roomId: "y3", liveState: "unknown", reason: "paused", route: "unknown" },
      ]),
    }),
    makeHealth({
      platform: "huya",
      auth: "expired",
      rooms: 3,
      live: 1,
      paused: 1,
      monitorOutcome: null,
      nextCheckInSecs: 9,
      unconfirmedRoomIds: ["h2", "h3"],
      roomStates: makeStateSet([
        { roomId: "h1", liveState: "live", route: "batch" },
        { roomId: "h2", liveState: "unknown", reason: "pending", route: "single" },
        { roomId: "h3", liveState: "unknown", reason: "paused", route: "unknown" },
      ]),
    }),
  ];
  const model = buildOverviewModel(makeCenter({ platforms, running }), views);
  const rowsByPlatform = Object.fromEntries(model.rows.map((row) => [row.id, row]));
  assert.equal(rowsByPlatform.bilibili.recording.normal, 1);
  assert.equal(rowsByPlatform.douyu.recording.downgraded, 1);
  assert.equal(rowsByPlatform.douyin.recording.reconnecting, 1);
  assert.equal(rowsByPlatform.bilibili.outcomePartial, true, "1 of 3 rooms failed is partial");
  assert.equal(rowsByPlatform.douyin.monitor, "outcome-retry");
  assert.equal(rowsByPlatform.huya.monitor, "first-pending");
  assert.equal(monitorOutcomePartial(rowsByPlatform.bilibili), true);

  const items = overviewHeadlineItems(model.rows, model.summary);
  assert.deepEqual(
    items.map((item) => [item.key, item.platform, item.count ?? null, item.tone]),
    [
      ["taskPlatforms.headlineLoginExpired", "huya", null, "bad"],
      ["taskPlatforms.headlineMonitorFailedCount", "bilibili", 1, "bad"],
      ["taskPlatforms.headlineMonitorRetryCount", "douyin", 1, "warn"],
      ["taskPlatforms.headlineRecDowngraded", "douyu", 1, "warn"],
      ["taskPlatforms.headlineRecReconnecting", "douyin", 1, "warn"],
    ],
    "normal recording, pauses and unknown live states must not crowd out actionable issues",
  );
  assert.equal(
    items.map((item) => formatHeadline(item, zh)).join(" · "),
    "虎牙登录已过期 · 哔哩哔哩 1 个房间检查失败 · 抖音 1 个房间等待重试 · 斗鱼 1 路录制降档 · 抖音 1 路正在重连",
  );
  for (const item of items) {
    assert.equal(typeof lookup(en, item.key), "string", `en missing ${item.key}`);
    assert.equal(typeof lookup(zh, item.key), "string", `zh missing ${item.key}`);
  }

  // A room-level failure stays visible even when backend monitorOutcome has a lower-priority value.
  const hiddenFailure = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          rooms: 2,
          live: 1,
          roomStates: makeStateSet([
            { roomId: "a", liveState: "live" },
            { roomId: "b", liveState: "unknown", reason: "failed" },
          ]),
          monitorOutcome: "ok",
        }),
      ],
    }),
    {},
  );
  // Platform outcome itself is ok (not an adverse outcome), yet room-level failure still surfaces.
  assert.equal(hiddenFailure.rows[0].outcomePartial, false);
  const hiddenItems = overviewHeadlineItems(hiddenFailure.rows, hiddenFailure.summary);
  assert.deepEqual(
    hiddenItems.map((item) => [item.key, item.count, item.tone]),
    [["taskPlatforms.headlineMonitorFailedCount", 1, "warn"]],
  );

  // All rooms failed is not partial, but headline still says how many rooms were affected.
  const allFailed = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          rooms: 2,
          live: 0,
          monitorOutcome: "failed",
          roomStates: makeStateSet([
            { roomId: "a", liveState: "unknown", reason: "failed" },
            { roomId: "b", liveState: "unknown", reason: "failed" },
          ]),
        }),
      ],
    }),
    {},
  );
  assert.equal(allFailed.rows[0].outcomePartial, false);
  const allFailedItems = overviewHeadlineItems(allFailed.rows, allFailed.summary);
  assert.equal(allFailedItems[0].key, "taskPlatforms.headlineMonitorFailedCount");
  assert.equal(allFailedItems[0].count, 2);
});

test("overview headline keeps special states, avoids false failure labels, and covers many issues", () => {
  const headlineFor = (platforms, options = {}) => {
    const model = buildOverviewModel(makeCenter({ platforms }), {}, options);
    return { model, items: overviewHeadlineItems(model.rows, model.summary, options) };
  };

  assert.deepEqual(headlineFor([]).items, [{ key: "taskPlatforms.headerNoPlatforms", tone: "muted" }]);
  const idle = headlineFor([makeHealth({ platform: "bilibili" })]);
  assert.deepEqual(idle.items, [{ key: "taskPlatforms.headlineHealthyIdle", tone: "ok" }]);
  assert.equal(formatHeadline(idle.items[0], zh), "账号与监控正常，暂无录制");

  const healthyModel = buildOverviewModel(
    makeCenter({
      platforms: [makeHealth({ platform: "bilibili", recording: 1 })],
      running: [makeRun({ id: "session:s1", platform: "bilibili", roomId: "room-1" })],
    }),
    viewsWith("room-1", makeRecording()),
  );
  assert.deepEqual(overviewHeadlineItems(healthyModel.rows, healthyModel.summary), [
    { key: "taskPlatforms.headlineHealthy", tone: "ok" },
  ]);

  const allPaused = headlineFor([makeHealth({ rooms: 2, live: 0, paused: 2 })]);
  assert.deepEqual(
    allPaused.items.map((item) => [item.key, item.tone]),
    [["taskPlatforms.headerMonitorAllPaused", "muted"]],
  );
  assert.equal(allPaused.model.summary.monitorAbnormal, 0);

  const partialPaused = headlineFor([
    makeHealth({ rooms: 3, live: 0, paused: 1, unconfirmedRoomIds: ["r1"] }),
  ]);
  assert.deepEqual(
    partialPaused.items.map((item) => [item.key, item.platform, item.tone]),
    [["taskPlatforms.headlineMonitorPaused", "bilibili", "muted"]],
  );
  assert.equal(formatHeadline(partialPaused.items[0], zh), "哔哩哔哩有房间已暂停监控");

  const guest = headlineFor([makeHealth({ auth: "none", rooms: 2, live: 1 })]);
  assert.deepEqual(guest.items, [
    {
      key: "taskPlatforms.headerMonitorAnonymous",
      fullKey: "taskPlatforms.headerMonitorAnonymousFull",
      tone: "muted",
    },
  ]);
  assert.equal(formatHeadline(guest.items[0], zh, false), "访客模式");
  assert.equal(formatHeadline(guest.items[0], zh), "未登录，匿名监控中");

  const mixedGuest = headlineFor([
    makeHealth({ platform: "bilibili", auth: "ok", rooms: 2, live: 1 }),
    makeHealth({ platform: "douyu", auth: "none", rooms: 2, live: 1 }),
  ]);
  assert.deepEqual(
    mixedGuest.items.map((item) => [item.key, item.platform, item.tone]),
    [["taskPlatforms.headlinePlatformGuest", "douyu", "muted"]],
  );
  assert.equal(formatHeadline(mixedGuest.items[0], zh), "斗鱼未登录");

  assert.equal(headlineFor([makeHealth({ rooms: 0, live: 0 })]).items[0].key, "taskPlatforms.headerMonitorNoRooms");
  const off = headlineFor([makeHealth({ monitorEnabled: false })]);
  assert.deepEqual(off.items.map((item) => [item.key, item.tone]), [["taskPlatforms.headerMonitorOff", "muted"]]);
  const pending = headlineFor([makeHealth({ platform: "douyin", monitorOutcome: null, nextCheckInSecs: 30 })]);
  assert.deepEqual(
    pending.items.map((item) => [item.key, item.platform, item.tone]),
    [["taskPlatforms.headlineMonitorPending", "douyin", "muted"]],
  );
  assert.equal(
    headlineFor([makeHealth({ checking: true })]).items[0].key,
    "taskPlatforms.headlineMonitorChecking",
  );
  assert.deepEqual(
    headlineFor([makeHealth({ auth: "unknown" })]).items.map((item) => [item.key, item.tone]),
    [["taskPlatforms.headlineLoginUnknown", "muted"]],
  );
  assert.deepEqual(
    headlineFor([makeHealth({ monitorOutcome: "unknown" })]).items.map((item) => [item.key, item.tone]),
    [["taskPlatforms.headlineMonitorUnknown", "muted"]],
  );
  assert.deepEqual(
    headlineFor([makeHealth()], { stale: true }).items.map((item) => [item.key, item.tone]),
    [["taskPlatforms.headerStale", "warn"]],
  );
  const mixedStale = headlineFor([
    makeHealth({ platform: "bilibili", monitorOutcome: "stale" }),
    makeHealth({ platform: "douyu", monitorOutcome: "ok" }),
  ]);
  assert.deepEqual(
    mixedStale.items.map((item) => [item.key, item.platform, item.tone]),
    [["taskPlatforms.headlineMonitorStale", "bilibili", "warn"]],
  );
  const unavailable = headlineFor(
    [makeHealth({ recording: 2, rooms: 3, live: 1 })],
    { viewsUnavailable: true },
  );
  assert.deepEqual(
    unavailable.items.map((item) => [item.key, item.tone]),
    [["taskPlatforms.headerViewsUnavailable", "warn"]],
  );
  const many = headlineFor(
    ["bilibili", "douyu", "douyin", "huya", "kuaishou"].map((platform) =>
      makeHealth({ platform, auth: "expired" }),
    ),
  );
  assert.equal(many.items.length, 5);
  assert.equal(many.items.every((item) => item.key === "taskPlatforms.headlineLoginExpired"), true);

  // Unknown outcome with per-room unknown reasons shows the affected count.
  const unknownCount = headlineFor([
    makeHealth({
      rooms: 2,
      live: 1,
      monitorOutcome: "unknown",
      roomStates: makeStateSet([
        { roomId: "a", liveState: "live" },
        { roomId: "b", liveState: "unknown", reason: "unknown" },
      ]),
    }),
  ]);
  assert.deepEqual(
    unknownCount.items.map((item) => [item.key, item.count]),
    [["taskPlatforms.headlineMonitorUnknownCount", 1]],
  );
});

test("footer account ratio uses the known-account denominator like the top KPI", () => {
  assert.deepEqual(overviewAuthRatio({ platformCount: 4, authOk: 2, authUnknown: 0 }), { ok: 2, known: 4 });
  assert.deepEqual(overviewAuthRatio({ platformCount: 4, authOk: 2, authUnknown: 1 }), { ok: 2, known: 3 });
  assert.equal(overviewAuthRatio({ platformCount: 0, authOk: 0, authUnknown: 0 }), null);
  assert.equal(overviewAuthRatio({ platformCount: 2, authOk: 0, authUnknown: 2 }), null);

  const model = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({ platform: "bilibili", auth: "ok" }),
        makeHealth({ platform: "douyu", auth: "unknown" }),
      ],
    }),
    {},
  );
  assert.deepEqual(overviewAuthRatio(model.summary), { ok: 1, known: 1 });
  const ratio = overviewAuthRatio(model.summary);
  assert.equal(
    interpolate(zh.taskPlatforms.footerAuth, { ok: ratio.ok, total: ratio.known }),
    "1/1",
  );
  assert.equal(
    interpolate(en.taskPlatforms.footerAuth, { ok: ratio.ok, total: ratio.known }),
    "1/1",
  );
  assert.equal(
    interpolate(zh.taskPlatforms.footerAuthTitle, { ok: 1, suspended: 2, expired: 0, none: 0, unknown: 1 }),
    "账号状态：已登录 1 · 等待续期 2 · 过期 0 · 未登录 0 · 未知 1",
  );
});

test("pending renewals identify each platform in the overview headline", () => {
  const model = buildOverviewModel(
    makeCenter({
      platforms: ["douyu", "huya"].map((platform) =>
        makeHealth({ platform, auth: "suspended", level: "warn", monitorOutcome: "ok" }),
      ),
    }),
    {},
  );
  const items = overviewHeadlineItems(model.rows, model.summary);
  assert.deepEqual(items.map((item) => formatHeadline(item, zh)), ["斗鱼等待续期", "虎牙等待续期"]);
  assert.deepEqual(items.map((item) => formatHeadline(item, en)), [
    "Douyu renewal pending",
    "Huya renewal pending",
  ]);
});

test("limited long room and related lists render in accessible batches", () => {
  assert.ok(ROOM_LIST_PAGE > 0 && RELATED_LIST_PAGE > 0);
  assert.equal(nextVisibleCount(ROOM_LIST_PAGE, 100, ROOM_LIST_PAGE), ROOM_LIST_PAGE * 2);
  assert.equal(nextVisibleCount(95, 100, ROOM_LIST_PAGE), 100);
  assert.equal(nextVisibleCount(100, 100, ROOM_LIST_PAGE), 100);
  assert.equal(nextVisibleCount(0, 0, ROOM_LIST_PAGE), 0);

  const states = Array.from({ length: 37 }, (_, index) =>
    makeState({
      roomId: `room-${String(index).padStart(2, "0")}`,
      liveState: index % 3 === 0 ? "live" : "unknown",
      reason: index % 3 === 0 ? null : index % 2 === 0 ? "failed" : "pending",
      route: ROOM_ROUTES[index % ROOM_ROUTES.length],
    }),
  );
  const model = buildOverviewModel(
    makeCenter({
      platforms: [makeHealth({ rooms: 37, live: 13, roomStates: states })],
    }),
    {},
  );
  const list = roomStateItems(model.rows[0], {});
  assert.equal(list.items.length, 37);
  const firstBatch = list.items.slice(0, ROOM_LIST_PAGE);
  assert.equal(firstBatch.length, ROOM_LIST_PAGE);
  assert.equal(firstBatch.every((item) => item.liveState === "unknown" && item.reason === "failed"), true);
  const secondLimit = nextVisibleCount(ROOM_LIST_PAGE, list.items.length, ROOM_LIST_PAGE);
  const secondBatch = list.items.slice(0, secondLimit);
  assert.equal(secondBatch.length, ROOM_LIST_PAGE * 2);
  assert.equal(new Set(secondBatch.map((item) => item.id)).size, secondBatch.length, "no duplicate rows");

  const drawer = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  assert.match(drawer, /roomStateItems\(row, views/);
  assert.match(drawer, /nextVisibleCount\(current, roomList\.items\.length, ROOM_LIST_PAGE\)/);
  assert.match(drawer, /nextVisibleCount\(current, related\.items\.length, RELATED_LIST_PAGE\)/);
  assert.match(drawer, /tr\("roomsShowMore"/);
  assert.match(drawer, /tr\("relatedShowMore"/);
  assert.match(drawer, /slice\(0, roomLimit\)/);
  assert.match(drawer, /slice\(0, relatedLimit\)/);
  assert.doesNotMatch(drawer, /rooms\.slice\(0,\s*[0-9]+\)/);
  assert.match(drawer, /tr\("routeMixTitle"\)/);
  assert.match(drawer, /tr\("monitorScopeNote"\)/);
  assert.match(overview, /title=\{headlineFullText\}/);
  assert.match(overview, /<span className="sr-only">\{headlineFullText\}<\/span>/);
  assert.match(overview, /tr\("scopeOffline"\)/);
  assert.match(overview, /tr\("scopePaused"\)/);
  assert.match(overview, /tr\("scopeRooms"\)/);
  assert.match(overview, /tr\("scopeRecording"\)/);
  assert.match(overview, /tr\("scopeMonitor"\)/);
  assert.equal((overview.match(/<InfoTip\b/g) ?? []).length >= 4, true);
});

test("task center top and overview copy stay aligned on room buckets and recording wording", () => {
  for (const bundle of [zh, en]) {
    for (const key of ["kpiLiveHint", "kpiUnconfirmedUnit", "kpiPausedUnit", "kpiRoomsHint", "kpiRecordingHint", "summaryLive", "summaryRooms", "summaryRecording"]) {
      assert.equal(typeof bundle.tasks[key], "string", `missing tasks.${key}`);
    }
  }
  assert.equal(zh.tasks.kpiUnconfirmedUnit, "另有 {{n}} 个房间待确认是否在播。");
  assert.equal(en.tasks.kpiUnconfirmedUnit, "Also, {{n}} rooms are pending live-state confirmation.");
  assert.equal(zh.tasks.kpiPausedUnit, "{{n}} 个房间已暂停监控。");
  assert.equal(en.tasks.kpiPausedUnit, "{{n}} rooms have monitoring paused.");
  assert.match(zh.tasks.kpiLiveHint, /确认未播|待确认|暂停/);
  assert.match(zh.tasks.kpiRoomsHint, /确认在播.*确认未播.*待确认.*暂停/);
  assert.match(zh.tasks.kpiRecordingHint, /房态待确认/);
  assert.match(en.tasks.kpiRecordingHint, /unconfirmed live state/i);
  assert.equal(zh.tasks.summaryLive, "确认在播");
  assert.equal(en.tasks.summaryLive, "Confirmed live");
  assert.equal(zh.taskPlatforms.colLiveUnknown, "待确认");
  assert.equal(en.taskPlatforms.colLiveUnknown, "Pending");
  assert.equal(zh.taskPlatforms.colOffline, "未播");
  assert.equal(en.taskPlatforms.colOffline, "Offline");
  assert.equal(zh.taskPlatforms.roomUnconfirmed, "待确认");
  assert.equal(en.taskPlatforms.roomUnconfirmed, "Pending");
  assert.equal(zh.taskPlatforms.metricLive, "在播");
  assert.equal(en.taskPlatforms.metricLive, "Live");
  assert.equal(zh.taskPlatforms.metricOffline, "未播");
  assert.equal(en.taskPlatforms.metricOffline, "Offline");
  assert.equal(zh.taskPlatforms.footerAuth, "{{ok}}/{{total}}");
  assert.equal(en.taskPlatforms.footerAuth, "{{ok}}/{{total}}");
  assert.match(zh.taskPlatforms.scopeUnknown, /待确认.*不含暂停/);
  assert.match(en.taskPlatforms.scopeUnknown, /Pending.*paused excluded/i);
  assert.match(zh.taskPlatforms.scopePaused, /不计入在播、未播或待确认/);
  assert.match(en.taskPlatforms.scopePaused, /excluded from checks, live, offline and pending/i);
  assert.equal(zh.taskPlatforms.liveSummary, "确认在播 {{live}} · 确认未播 {{offline}} · 待确认 {{unconfirmed}} · 暂停 {{paused}}");
  assert.equal(en.taskPlatforms.liveSummary, "{{live}} confirmed live · {{offline}} confirmed offline · {{unconfirmed}} pending · {{paused}} paused");
  assert.equal(zh.taskPlatforms.roomsBreakdownEquation, "房间 {{rooms}} = 在播 {{live}} + 未播 {{offline}} + 待确认 {{pending}} + 暂停 {{paused}}");
  assert.match(zh.taskPlatforms.recRoomUnconfirmed, /录制中，房态待确认/);
  assert.match(en.taskPlatforms.recRoomUnconfirmed, /room state unconfirmed/i);
  assert.match(zh.taskPlatforms.noticeRecIssueBody, /未判定为正常/);
  assert.match(en.taskPlatforms.noticeRecIssueBody, /not marked normal/i);
  assert.doesNotMatch(zh.taskPlatforms.headlineHealthyIdle, /录制正常/);
});

test("taskPlatforms copy stays complete in both locales without removed or jargon keys", () => {
  const flatten = (value, prefix = "", out = new Map()) => {
    for (const [key, child] of Object.entries(value)) {
      const next = prefix ? `${prefix}.${key}` : key;
      if (child && typeof child === "object") flatten(child, next, out);
      else out.set(next, child);
    }
    return out;
  };
  const zhKeys = flatten(zh.taskPlatforms);
  const enKeys = flatten(en.taskPlatforms);
  assert.deepEqual([...zhKeys.keys()].sort(), [...enKeys.keys()].sort());
  const placeholders = (value) =>
    [...String(value).matchAll(/\{\{\s*(\w+)\s*\}\}/g)].map((match) => match[1]).sort();
  for (const [key, value] of zhKeys) {
    assert.equal(typeof value, "string", `zh missing ${key}`);
    assert.ok(value.length > 0);
    assert.equal(typeof enKeys.get(key), "string", `en missing ${key}`);
    assert.ok(enKeys.get(key).length > 0);
    assert.deepEqual(placeholders(value), placeholders(enKeys.get(key)), `placeholder mismatch ${key}`);
    assert.doesNotMatch(String(enKeys.get(key)), /[\u3400-\u9fff]/, `en leaks CJK for ${key}`);
  }
  for (const removed of [
    "footNote",
    "touchHint",
    "shortNeedsAttention",
    "shortPlatformIssue",
    "entryOk",
    "entryAction",
    "shortMonitorOk",
    "footerTotalRate",
    "footerMonitorOk",
    "footerMonitorAnonymous",
    "liveUnknownReason",
    "liveUnknownReasonContext",
    "unknownMonitorContext",
    "liveUnconfirmed",
    "unconfirmedRange",
    "unconfirmedRangeMore",
    "liveUnknownNote",
    "unknownCauseAllPaused",
    "unknownCauseMixedPaused",
    "roomsMore",
    "relatedMore",
    "detailMeta",
    "detailConnected",
    "noticeOkTitle",
    "noticeOkBody",
    "noticeOkNoRec",
    "noticeOkRec",
    "noticeOkAnonymousTitle",
    "noticeOkAnonymousBody",
    "sectionRelatedRooms",
    "trendEmptyNote",
    "trendFlatZeroNote",
    "trendAccumulatingNote",
    "trendNote",
    "noticeRecUnknownTitle",
    "noticeRecUnknownBody",
    "noticeRecRoomOfflineTitle",
    "noticeRecRoomOfflineBody",
    "noticeRecRoomPausedTitle",
    "noticeRecRoomPausedBody",
    "noticeRecRoomUnconfirmedTitle",
    "noticeRecRoomUnconfirmedBody",
  ]) {
    assert.equal(zhKeys.has(removed), false, `removed key ${removed} should not remain`);
    assert.equal(enKeys.has(removed), false, `removed key ${removed} should not remain`);
  }
  for (const [key, value] of zhKeys) {
    assert.doesNotMatch(String(value).replace(/\{\{\w+\}\}/g, ""), /延迟/, `zh latency wording ${key}`);
  }
  for (const [key, value] of enKeys) {
    assert.doesNotMatch(
      String(value).replace(/\{\{\w+\}\}/g, ""),
      /\blatency\b/i,
      `en latency wording ${key}`,
    );
  }
  assert.equal(zh.taskPlatforms.latencyShort, "耗时");
  assert.equal(en.taskPlatforms.latencyShort, "Duration");
  assert.doesNotMatch(
    JSON.stringify(zh.taskPlatforms) + JSON.stringify(en.taskPlatforms),
    /拟接入|plannedName|plannedTag|showPlanned|PLANNED_PLATFORMS|ConceptBadge|概念|写入速率|writeRate|sampleWriteRates|WRITE_RATE/,
  );
  assert.doesNotMatch(zh.taskPlatforms.title, /平台列表搜索/);

  // Every static key referenced from the overview model or UI resolves in both locales.
  const files = [
    "../src/features/tasks/PlatformOverview.tsx",
    "../src/features/tasks/PlatformOverviewDrawer.tsx",
    "../src/features/tasks/PlatformOverviewParts.tsx",
    "../src/features/tasks/platformOverviewModel.ts",
  ];
  const allSource = files.map(read).join("\n");
  const refs = new Set();
  for (const match of allSource.matchAll(/taskPlatforms\.[A-Za-z0-9_]+/g)) refs.add(match[0]);
  for (const match of allSource.matchAll(/\btr\("([^"]+)"/g)) {
    refs.add(taskPlatformsKey(match[1]));
  }
  for (const match of allSource.matchAll(/\bt\("(taskPlatforms\.[^"]+)"/g)) refs.add(match[1]);
  for (const key of [...refs, ...Object.values(ROOM_REASON_KEYS), ...Object.values(ROOM_ROUTE_KEYS)]) {
    assert.equal(typeof lookup(zh, key), "string", `zh missing ${key}`);
    assert.equal(typeof lookup(en, key), "string", `en missing ${key}`);
  }

  // UI structure: single-line truncated headline retains full hover text; no raw images;
  // table exposes all five room buckets with header tips; drawer shows five overview metrics.
  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  const drawer = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  const parts = read("../src/features/tasks/PlatformOverviewParts.tsx");
  const css = read("../src/features/tasks/PlatformOverview.css");
  assert.match(parts, /import \{ PlatformBadge \} from "\.\.\/\.\.\/components\/ui\/PlatformBadge"/);
  assert.match(parts, /<PlatformBadge\b/);
  assert.doesNotMatch(overview + drawer + parts, /<img\b/);
  assert.match(drawer, /grid grid-cols-5 gap-1\.5/);
  assert.match(drawer, /key: "metricOffline"/);
  assert.match(drawer, /key: "metricUnconfirmed"/);
  assert.match(drawer, /key: "metricPaused"/);
  assert.match(drawer, /tr\("roomRecordingUnconfirmed"\)/);
  assert.match(drawer, /tr\("roomRecordingOffline"\)/);
  assert.match(drawer, /tr\("roomRecordingPaused"\)/);
  assert.match(drawer, /tr\("routeUnavailable"\)/);
  assert.match(drawer, /tr\("metricsInactiveNote"\)/);
  assert.match(drawer, /monitorHasActiveChecks\(row\.monitor, stale\)/);
  assert.match(drawer, /event\.key !== "Escape"/);
  assert.doesNotMatch(drawer, /detailMeta|detailConnected|noticeOkTitle|noticeOkAnonymous|sectionRelatedRooms/);
  assert.doesNotMatch(drawer, /tr\("close"\)/, "footer Close is removed; top-right X and Escape remain");
  assert.doesNotMatch(drawer, /<p[^>]*>\{tr\("(?:metricsNote|trendNote|routeMixNote|monitorScopeNote|statusBatchNote)"\)/);
  // Room list is placed before account/quality/trend for faster location of issues.
  assert.ok(drawer.indexOf('tr("sectionRooms")') < drawer.indexOf('tr("sectionAccount")'));
  assert.ok(drawer.indexOf('tr("sectionAccount")') < drawer.indexOf('tr("sectionQuality")'));
  assert.ok(drawer.indexOf('tr("sectionQuality")') < drawer.indexOf('tr("trendTitle")'));
  assert.match(overview, /tr\("colOffline"\)/);
  assert.match(overview, /tr\("colLiveUnknown"\)/);
  assert.match(overview, /tr\("colPaused"\)/);
  assert.match(overview, /title=\{tr\("scopeRoomBuckets"\)\}/);
  assert.match(overview, /onShowRecordings\(row\.id\)/);
  assert.match(overview, /if \(stale\) return;/);
  assert.match(overview, /viewsUnavailable/);
  // Table fits narrow windows without horizontal scrolling: no fixed min-width larger than the container.
  assert.doesNotMatch(css, /min-width:\s*1[0-9]{3}px/);
  assert.match(css, /\.po-table\s*\{[^}]*table-layout:\s*fixed/s);
  const modelSource = read("../src/features/tasks/platformOverviewModel.ts");
  assert.doesNotMatch(modelSource, /as unknown as/);
  for (const monitor of ["polling", "checking", "backoff", "outcome-failed", "outcome-stale"]) {
    assert.equal(monitorHasActiveChecks(monitor), true, `${monitor} has active checks`);
  }
  for (const monitor of [
    "disabled",
    "no-rooms",
    "all-paused",
    "unknown",
    "not-checked",
    "first-pending",
  ]) {
    assert.equal(monitorHasActiveChecks(monitor), false, `${monitor} is history-only`);
  }
  assert.equal(monitorHasActiveChecks("outcome-stale", true), false, "global stale is history-only");
  assert.equal(monitorHasActiveChecks("polling", true), false, "global stale blocks active checks");
});

test("guest-only states never claim anonymous monitoring when off, empty or all paused", () => {
  const render = (platforms) => {
    const model = buildOverviewModel(makeCenter({ platforms }), {});
    const items = overviewHeadlineItems(model.rows, model.summary);
    return {
      model,
      items,
      full: items.map((item) => formatHeadline(item, zh, true)).join(" · "),
    };
  };

  const off = makeHealth({
    auth: "none",
    monitorEnabled: false,
    checking: true,
    backoff: true,
    monitorOutcome: "retry",
    nextCheckInSecs: 30,
    rooms: 5,
    live: 0,
    paused: 1,
    unconfirmedRoomIds: ["a"],
    roomStates: makeStateSet([
      { roomId: "a", liveState: "unknown", reason: "paused" },
      { roomId: "b", liveState: "unknown", reason: "disabled" },
    ]),
  });
  assert.equal(monitorState(off), "disabled");
  assert.equal(checkDisplay(off, "disabled", false).nextMode, "none");
  const offView = render([off]);
  assert.deepEqual(offView.items.map((item) => [item.key, item.tone]), [
    ["taskPlatforms.headerMonitorOff", "muted"],
  ]);
  assert.doesNotMatch(offView.full, /访客模式|匿名监控中|监控中|待重试|重试/);

  const empty = makeHealth({
    auth: "none",
    rooms: 0,
    live: 0,
    paused: 0,
    checking: true,
    backoff: true,
    monitorOutcome: "retry",
    nextCheckInSecs: 30,
    unconfirmedRoomIds: [],
    roomStates: [],
    lastCheckedAt: null,
  });
  assert.equal(monitorState(empty), "no-rooms");
  assert.equal(checkDisplay(empty, "no-rooms", false).nextMode, "none");
  const emptyView = render([empty]);
  assert.deepEqual(emptyView.items.map((item) => [item.key, item.tone]), [
    ["taskPlatforms.headerMonitorNoRooms", "muted"],
  ]);
  assert.doesNotMatch(emptyView.full, /访客模式|匿名监控中|监控中|待重试|重试/);

  const paused = makeHealth({
    auth: "none",
    rooms: 2,
    live: 0,
    paused: 2,
    checking: true,
    backoff: true,
    monitorOutcome: "retry",
    nextCheckInSecs: 30,
    unconfirmedRoomIds: ["a", "b"],
    roomStates: makeStateSet([
      { roomId: "a", liveState: "unknown", reason: "paused" },
      { roomId: "b", liveState: "unknown", reason: "paused" },
    ]),
  });
  assert.equal(monitorState(paused), "all-paused");
  assert.equal(checkDisplay(paused, "all-paused", false).nextMode, "none");
  const pausedView = render([paused]);
  assert.deepEqual(pausedView.items.map((item) => [item.key, item.tone]), [
    ["taskPlatforms.headerMonitorAllPaused", "muted"],
  ]);
  assert.doesNotMatch(pausedView.full, /访客模式|匿名监控中|监控中|待重试|重试/);

  const anonymous = makeHealth({
    auth: "none",
    rooms: 2,
    live: 1,
    paused: 0,
    checking: false,
    backoff: false,
    monitorOutcome: "ok",
    unconfirmedRoomIds: [],
    roomStates: makeStateSet([
      { roomId: "a", liveState: "live", recording: true },
      { roomId: "b", liveState: "offline" },
    ]),
  });
  assert.equal(monitorState(anonymous), "polling");
  const anonymousView = render([anonymous]);
  assert.deepEqual(anonymousView.items, [
    {
      key: "taskPlatforms.headerMonitorAnonymous",
      fullKey: "taskPlatforms.headerMonitorAnonymousFull",
      tone: "muted",
    },
  ]);
  assert.equal(formatHeadline(anonymousView.items[0], zh, false), "访客模式");
  assert.equal(formatHeadline(anonymousView.items[0], zh, true), "未登录，匿名监控中");

  // Anonymous polling with a partially paused snapshot still names guest mode and the paused rooms.
  const partial = makeHealth({
    auth: "none",
    rooms: 2,
    live: 1,
    paused: 1,
    monitorOutcome: "ok",
    unconfirmedRoomIds: ["b"],
    roomStates: makeStateSet([
      { roomId: "a", liveState: "live", recording: true },
      { roomId: "b", liveState: "unknown", reason: "paused" },
    ]),
  });
  const partialView = render([partial]);
  assert.deepEqual(
    partialView.items.map((item) => item.key),
    ["taskPlatforms.headerMonitorAnonymous", "taskPlatforms.headlineMonitorPaused"],
  );
  assert.match(partialView.full, /未登录，匿名监控中/);
  assert.match(partialView.full, /有房间已暂停监控/);
});

test("historical check metrics are labeled as this run's last 24 hours and separate from current state", () => {
  for (const bundle of [zh, en]) {
    const t = bundle.taskPlatforms;
    for (const key of [
      "scopeRate",
      "scopeLatency",
      "scopeAlerts",
      "metricsNote",
      "metricsInactiveNote",
      "metricsRange",
      "footerRateTip",
      "rateTip",
    ]) {
      assert.equal(typeof t[key], "string", `missing ${key}`);
    }
  }
  assert.match(zh.taskPlatforms.scopeRate, /本次运行/);
  assert.match(zh.taskPlatforms.scopeRate, /近 24 小时/);
  assert.match(zh.taskPlatforms.scopeRate, /历史统计/);
  assert.match(zh.taskPlatforms.scopeRate, /当前/);
  assert.match(zh.taskPlatforms.scopeAlerts, /本次运行/);
  assert.match(zh.taskPlatforms.scopeAlerts, /历史统计/);
  assert.match(zh.taskPlatforms.scopeAlerts, /不代表当前状态/);
  assert.match(zh.taskPlatforms.scopeLatency, /调度器/);
  assert.match(zh.taskPlatforms.scopeLatency, /1 秒/);
  assert.match(zh.taskPlatforms.scopeLatency, /网络往返/);
  assert.match(zh.taskPlatforms.scopeLatency, /并非/);
  assert.doesNotMatch(zh.taskPlatforms.scopeLatency, /延迟/);
  assert.match(zh.taskPlatforms.metricsNote, /本次运行/);
  assert.match(zh.taskPlatforms.metricsNote, /历史统计不代表当前状态/);
  assert.match(zh.taskPlatforms.metricsInactiveNote, /当前没有活跃检查/);
  assert.match(zh.taskPlatforms.metricsInactiveNote, /本次运行近 24 小时的历史统计/);
  assert.match(zh.taskPlatforms.metricsInactiveNote, /不代表当前检查状态或排期/);
  assert.match(zh.taskPlatforms.metricsRange, /本次运行近 24 小时/);
  assert.equal(zh.taskPlatforms.metricRate, "本次运行成功率");
  assert.match(zh.taskPlatforms.metricLatencySub, /调度器/);
  assert.match(zh.taskPlatforms.metricLatencySub, /约 1 秒一次/);
  assert.match(zh.taskPlatforms.footerRateTip, /本次运行近 24 小时/);
  assert.match(zh.taskPlatforms.footerRateTip, /历史统计不代表当前状态/);
  assert.match(zh.taskPlatforms.rateTip, /本次运行近 24 小时/);
  assert.match(zh.taskPlatforms.rateTip, /历史统计不代表当前状态/);
  assert.match(en.taskPlatforms.scopeRate, /this run's last 24 hours/i);
  assert.match(en.taskPlatforms.scopeRate, /historical/i);
  assert.match(en.taskPlatforms.scopeLatency, /scheduler/i);
  assert.match(en.taskPlatforms.scopeLatency, /once per second/i);
  assert.match(en.taskPlatforms.scopeLatency, /not network round-trip time/i);
  assert.doesNotMatch(en.taskPlatforms.scopeLatency, /latency/i);
  assert.match(en.taskPlatforms.metricsInactiveNote, /No active checks/i);
  assert.match(en.taskPlatforms.metricsInactiveNote, /historical stats/i);
  assert.match(en.taskPlatforms.metricsInactiveNote, /not current check state or scheduling/i);
  assert.equal(en.taskPlatforms.metricRate, "Run success rate");
});

test("room snapshot parsing is cached per read-only snapshot and reused", () => {
  const health = makeHealth({
    rooms: 4,
    live: 1,
    paused: 1,
    unconfirmedRoomIds: ["a", "b", "c"],
    roomStates: makeStateSet([
      { roomId: "a", liveState: "live", route: "batch", recording: true },
      { roomId: "b", liveState: "offline", route: "single" },
      { roomId: "c", liveState: "unknown", reason: "paused", route: "unknown" },
      { roomId: "d", liveState: "unknown", reason: "pending", route: "fallback" },
    ]),
  });
  const snapshot = roomSnapshot(health);
  assert.equal(roomSnapshot(health), snapshot);
  assert.equal(normalizeRoomStates(health), snapshot.states);
  assert.equal(roomCounts(health), snapshot.counts);
  assert.equal(roomReasonSummary(health), snapshot.reasons);
  assert.equal(liveInfo(health).unconfirmed, snapshot.counts.unknown);
  assert.equal(liveInfo(health).confirmedLive, snapshot.counts.live);
  assert.deepEqual(routeMix(snapshot.states, snapshot.counts.total).counts, {
    batch: 1,
    single: 1,
    fallback: 1,
    snapshot: 0,
    unknown: 1,
  });

  const legacy = makeHealth({ rooms: 3, live: 0, paused: 1, unconfirmedRoomIds: ["x", "y"] });
  const legacySnapshot = roomSnapshot(legacy);
  assert.equal(legacySnapshot.states, null);
  assert.equal(roomSnapshot(legacy), legacySnapshot);
  assert.equal(roomCounts(legacy).unknown, 1);
  assert.equal(roomCounts(legacy).paused, 1);
});

test("overview rate alignment, short pending reasons and partial monitor labels stay readable", () => {
  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  const widthsStart = overview.indexOf("const COLUMN_WIDTHS = [");
  const widthsEnd = overview.indexOf("];", widthsStart);
  assert.ok(widthsStart >= 0 && widthsEnd > widthsStart);
  const widths = [...overview.slice(widthsStart, widthsEnd).matchAll(/"([\d.]+)%"/g)].map(
    (match) => Number(match[1]),
  );
  assert.equal(widths.length, 13);
  assert.equal(widths.reduce((sum, value) => sum + value, 0), 100, "table columns fit without horizontal scroll");
  assert.ok(widths[10] >= 8.5, "rate column is widened for percentages and durations");

  const rateBlock = overview.slice(overview.indexOf("title={rateTip}"), overview.indexOf("</td>", overview.indexOf("title={rateTip}")));
  assert.match(rateBlock, /flex w-full min-w-0 flex-col items-end text-right/);
  assert.match(rateBlock, /formatPercent\(row\.quality\.rate\)/);
  assert.match(rateBlock, /formatLatency\(row\.quality\.latencyMs\)/);
  assert.doesNotMatch(rateBlock, /latencyShort/, "duration shows value and unit without a prefix");

  // Multi-reason pending cell: first short reason + "+N", while title keeps the full breakdown.
  const reasonSummary = roomReasonSummary(
    makeHealth({
      rooms: 9,
      roomStates: makeStateSet([
        ...Array.from({ length: 6 }, (_, index) => ({
          roomId: `f${index}`,
          liveState: "unknown",
          reason: "failed",
        })),
        ...Array.from({ length: 2 }, (_, index) => ({
          roomId: `t${index}`,
          liveState: "unknown",
          reason: "throttled",
        })),
        { roomId: "s0", liveState: "unknown", reason: "stale" },
      ]),
    }),
  );
  const entries = roomReasonEntries(reasonSummary);
  assert.deepEqual(entries.map((entry) => [entry.reason, entry.count]), [
    ["failed", 6],
    ["throttled", 2],
    ["stale", 1],
  ]);
  const shortZh = `${roomReasonLabel(entries[0].reason, (key) => lookup(zh, key))} +${entries.length - 1}`;
  const shortEn = `${roomReasonLabel(entries[0].reason, (key) => lookup(en, key))} +${entries.length - 1}`;
  assert.equal(shortZh, "检查失败 +2");
  assert.equal(shortEn, "Check failed +2");
  assert.equal(
    roomReasonSummaryText(reasonSummary, (key) => lookup(zh, key)),
    "检查失败 6 · 检查限流 2 · 检查结果过期 1",
  );
  assert.match(overview, /function shortReasonText\(/);
  assert.match(overview, /roomReasonEntries\(row\.roomReasons\)/);
  assert.match(overview, /\+\$\{entries\.length - 1\}/);
  assert.match(overview, /const reasonFullText =/);
  assert.match(overview, /const reasonShortText = shortReasonText\(row/);
  assert.match(overview, /\{reasonShortText\}/);
  assert.match(overview, /title=\{unknownTitle\}/);

  // Mixed anomalies use short partial-monitor labels instead of claiming the whole platform failed.
  for (const [key, zhText, enText] of [
    ["monitorPartialFailed", "部分失败", "Some failed"],
    ["monitorPartialThrottled", "部分限流", "Some throttled"],
    ["monitorPartialStale", "部分过期", "Some stale"],
    ["monitorPartialRetry", "部分重试", "Some retrying"],
    ["monitorPartialUnknown", "部分未知", "Some unknown"],
    ["monitorPartialPaused", "部分网络暂停", "Some net paused"],
  ]) {
    assert.equal(zh.taskPlatforms[key], zhText);
    assert.equal(en.taskPlatforms[key], enText);
  }
  assert.equal(PARTIAL_MONITOR_KEYS["outcome-failed"], "taskPlatforms.monitorPartialFailed");
  assert.equal(PARTIAL_MONITOR_KEYS["outcome-throttled"], "taskPlatforms.monitorPartialThrottled");
  assert.equal(PARTIAL_MONITOR_KEYS["outcome-stale"], "taskPlatforms.monitorPartialStale");
  assert.equal(monitorDisplayText({ monitor: "outcome-stale", outcomePartial: true }, (key) => lookup(zh, key)), "部分过期");
  assert.equal(monitorDisplayText({ monitor: "outcome-stale", outcomePartial: true }, (key) => lookup(en, key)), "Some stale");
  assert.equal(monitorDisplayText({ monitor: "outcome-failed", outcomePartial: true }, (key) => lookup(en, key)), "Some failed");
  assert.equal(monitorDisplayText({ monitor: "outcome-stale", outcomePartial: false }, (key) => lookup(en, key)), "Stale");
  assert.equal(monitorDisplayText({ monitor: "outcome-failed", outcomePartial: false }, (key) => lookup(zh, key)), "检查失败");
  assert.match(overview, /monitorTextFor\(row/);
  assert.match(overview, /\{monitorShownText\}/);
  const drawerSource = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  assert.match(drawerSource, /monitorDisplayText\(row/);
  assert.match(drawerSource, /\{monitorText\}/);

  // English headline uses natural singular/plural instead of "room(s)".
  assert.doesNotMatch(JSON.stringify(en.taskPlatforms), /room\(s\)/);
  assert.equal(en.taskPlatforms.headlineMonitorFailedCount, "{{name}}: {{count}} rooms failed checks");
  assert.equal(en.taskPlatforms.headlineMonitorFailedCountOne, "{{name}}: {{count}} room failed checks");
  assert.equal(en.taskPlatforms.headlineMonitorThrottledCount, "{{name}}: {{count}} rooms rate-limited");
  assert.equal(en.taskPlatforms.headlineMonitorThrottledCountOne, "{{name}}: {{count}} room rate-limited");
  assert.equal(en.taskPlatforms.headlineRecRoomUnconfirmed, "{{name}}: {{count}} recordings with unconfirmed room state");
  assert.equal(en.taskPlatforms.headlineRecRoomUnconfirmedOne, "{{name}}: {{count}} recording with unconfirmed room state");
  assert.match(overview, /if \(item\.count === 1 && HEADLINE_SINGULAR_KEYS\[key\]\)/);
  assert.match(overview, /key = HEADLINE_SINGULAR_KEYS\[key\]/);
  for (const key of Object.values(zh.taskPlatforms)) {
    if (typeof key === "string" && key.includes("{{name}}")) {
      // sanity: headline count copy resolves; placeholder parity is checked separately.
      assert.match(key, /\{\{name\}\}/);
    }
  }
});

test("drawer merges recording issues into one concise notice with real room reasons", () => {
  const drawer = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  assert.doesNotMatch(JSON.stringify(en.taskPlatforms), /\(s\)/, "no recording(s)/room(s) wording");
  assert.doesNotMatch(JSON.stringify(zh.taskPlatforms), /recording\(s\)/i);
  assert.equal((drawer.match(/title: tr\("noticeRecIssueTitle"\)/g) ?? []).length, 1);
  assert.doesNotMatch(
    drawer,
    /noticeRecRoomOfflineTitle|noticeRecRoomPausedTitle|noticeRecRoomUnconfirmedTitle|noticeRecUnknownTitle|noticeRecRoomOfflineBody|noticeRecRoomPausedBody|noticeRecRoomUnconfirmedBody|noticeRecUnknownBody/,
  );
  assert.match(drawer, /const recIssueParts = recParts\.filter\(\(part\) => part\.key !== "taskPlatforms\.recNormal"\)/);
  assert.match(drawer, /for \(const state of row\.roomStates \?\? \[\]\)/);
  assert.match(drawer, /if \(!state\.recording \|\| state\.liveState !== "unknown" \|\| state\.reason === "paused"\) continue;/);
  assert.match(drawer, /ROOM_PENDING_REASONS\.filter\(/);
  assert.match(drawer, /tr\("noticeRecRoomReasons", \{ reasons: recReasonText \}\)/);
  assert.match(drawer, /row\.outcomePartial \? "noticeOutcomePartialBody" : "noticeOutcomeBody"/);

  const roomStates = [
    { roomId: "a", liveState: "live", reason: null, route: "batch", recording: true, checking: false, backoff: false },
    { roomId: "b", liveState: "unknown", reason: "stale", route: "batch", recording: true, checking: false, backoff: false },
    { roomId: "c", liveState: "live", reason: null, route: "batch", recording: true, checking: false, backoff: false },
  ];
  const model = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          platform: "bilibili",
          rooms: 3,
          live: 2,
          paused: 0,
          recording: 3,
          unconfirmedRoomIds: ["b"],
          roomStates,
          monitorOutcome: "stale",
        }),
      ],
      running: [
        makeRun({ id: "session:sa", roomId: "a" }),
        makeRun({ id: "session:sb", roomId: "b" }),
        makeRun({ id: "session:sc", roomId: "c" }),
      ],
    }),
    {
      ...viewsWith("a", makeRecording({ roomId: "a", sessionId: "sa", qualityState: "lower" })),
      ...viewsWith("b", makeRecording({ roomId: "b", sessionId: "sb" })),
      ...viewsWith("c", makeRecording({ roomId: "c", sessionId: "sc" })),
    },
  );
  const row = model.rows[0];
  assert.equal(row.recording.total, 3);
  assert.equal(row.recording.downgraded, 1);
  assert.equal(row.recording.roomUnconfirmed, 1);
  assert.equal(row.recording.normal, 1);
  assert.equal(row.recording.issueCount, 2);
  assert.equal(row.outcomePartial, true, "1 stale room out of 3 is partial");

  const issueParts = recordingParts(row.recording).filter(
    (part) => part.key !== "taskPlatforms.recNormal",
  );
  assert.deepEqual(
    issueParts.map((part) => [part.key, part.count]),
    [
      ["taskPlatforms.recDowngraded", 1],
      ["taskPlatforms.recRoomUnconfirmed", 1],
    ],
  );
  const partText = (bundle, filter) =>
    filter
      .map((part) => interpolate(lookup(bundle, part.key), { count: part.count }))
      .join(" · ");
  const baseZh = partText(zh, issueParts);
  const baseEn = partText(en, issueParts);
  assert.equal(baseZh, "1 路降档 · 1 路录制中，房态待确认");
  assert.equal(baseEn, "1 downgraded · 1 active (room state unconfirmed)");
  assert.doesNotMatch(baseZh, /正常/);
  assert.doesNotMatch(baseEn, /normal/);
  for (const key of ["recRoomUnconfirmed", "recRoomOffline", "recRoomPaused"]) {
    assert.doesNotMatch(en.taskPlatforms[key], /·/, `${key} must not collide with list separator`);
    assert.match(en.taskPlatforms[key], /\(/);
  }
  assert.doesNotMatch(en.taskPlatforms.noticeRecUnavailableBody, /·/);
  const digest = pendingReasonDigest(row.roomReasons, row.rooms.unknown);
  assert.equal(digest.singleReason, "stale", "all pending rooms share one reason");
  assert.match(drawer, /pendingReasonDigest\(row\.roomReasons, counts\.unknown\)/);
  assert.match(drawer, /const recReasonDuplicate =/);
  assert.equal(
    roomStateItemText(row.roomStates[1], (key) => lookup(zh, key), { includeReason: false }),
    "待确认",
  );
  assert.equal(
    roomStateItemText(row.roomStates[1], (key) => lookup(en, key), { includeReason: false }),
    "Pending",
  );
  const mixedDigest = pendingReasonDigest(
    roomReasonSummary(
      makeHealth({
        rooms: 2,
        roomStates: makeStateSet([
          { roomId: "x", liveState: "unknown", reason: "stale" },
          { roomId: "y", liveState: "unknown", reason: "failed" },
        ]),
      }),
    ),
    2,
  );
  assert.equal(mixedDigest.singleReason, null, "mixed reasons are not collapsed");
  assert.equal(
    pendingReasonDigest(
      roomReasonSummary(makeHealth({ rooms: 2, unconfirmedRoomIds: ["x", "y"] })),
      2,
    ).singleReason,
    null,
  );

  const recordingReasonStates = row.roomStates.filter(
    (state) => state.recording && state.liveState === "unknown" && state.reason !== "paused",
  );
  assert.deepEqual([...new Set(recordingReasonStates.map((state) => state.reason))], ["stale"]);
  const reasonZh = lookup(zh, "taskPlatforms.roomReasonStale");
  const reasonEn = lookup(en, "taskPlatforms.roomReasonStale");
  assert.equal(interpolate(zh.taskPlatforms.noticeRecRoomReasons, { reasons: reasonZh }), "房态原因：检查结果过期");
  assert.equal(interpolate(en.taskPlatforms.noticeRecRoomReasons, { reasons: reasonEn }), "Room state reasons: Result stale");

  const bodyZh = interpolate(zh.taskPlatforms.noticeRecIssueBody, {
    text: baseZh,
  });
  const bodyEn = interpolate(en.taskPlatforms.noticeRecIssueBody, {
    text: baseEn,
  });
  assert.equal(
    bodyZh,
    "1 路降档 · 1 路录制中，房态待确认。未判定为正常，请稍后查看或核对房间列表。",
  );
  assert.match(bodyEn, /^1 downgraded · 1 active \(room state unconfirmed\)\. Not marked normal/);
  assert.doesNotMatch(bodyEn, /Room state reasons/i, "single pending reason is not repeated in recording notice");
  assert.doesNotMatch(bodyEn, /\(s\)|\bOne\b|normal recording/i);
  assert.doesNotMatch(bodyZh, /1 路正常/);
  assert.match(drawer, /row\.recording\.roomUnconfirmed > 0/);
  assert.match(drawer, /ROOM_PENDING_REASONS\.filter\(\(reason\) => recReasonSet\.has\(reason\)\)/);
  assert.match(drawer, /recReasonText && !recReasonDuplicate/);
  // With mixed reasons the recording notice still names the real room reasons.
  const mixedNoticeZh = interpolate(zh.taskPlatforms.noticeRecIssueBody, {
    text: `${baseZh} · ${interpolate(zh.taskPlatforms.noticeRecRoomReasons, { reasons: reasonZh })}`,
  });
  assert.match(mixedNoticeZh, /房态原因：检查结果过期/);
  const mixedNoticeEn = interpolate(en.taskPlatforms.noticeRecIssueBody, {
    text: `${baseEn} · ${interpolate(en.taskPlatforms.noticeRecRoomReasons, { reasons: reasonEn })}`,
  });
  assert.match(mixedNoticeEn, /Room state reasons: Result stale/);

  // Partial outcome summary never implies one check or whole-platform failure.
  const partialOutcomeBody = interpolate(en.taskPlatforms.noticeOutcomePartialBody, {
    outcome: "Stale (some rooms)",
  });
  assert.doesNotMatch(partialOutcomeBody, /\bOne\b/i);
  assert.match(partialOutcomeBody, /not every room/i);
  const partialOutcomeZh = interpolate(zh.taskPlatforms.noticeOutcomePartialBody, {
    outcome: "检查结果过期（部分房间）",
  });
  assert.doesNotMatch(partialOutcomeZh, /一项|有一个|只有一个/);
  assert.match(partialOutcomeZh, /不代表全部房间/);
  const fullOutcomeBody = interpolate(en.taskPlatforms.noticeOutcomeBody, {
    outcome: "Failed",
  });
  assert.doesNotMatch(fullOutcomeBody, /\bOne\b/i);
  assert.doesNotMatch(fullOutcomeBody, /not every room/i);

  const allFailed = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          rooms: 2,
          live: 0,
          monitorOutcome: "failed",
          roomStates: [
            { roomId: "x", liveState: "unknown", reason: "failed", route: "batch", recording: false, checking: false, backoff: false },
            { roomId: "y", liveState: "unknown", reason: "failed", route: "batch", recording: false, checking: false, backoff: false },
          ],
        }),
      ],
    }),
    {},
  );
  assert.equal(allFailed.rows[0].outcomePartial, false);
  assert.match(en.taskPlatforms.noticeRecIssueBody, /inspect the room list/);
});

test("global stale stays whole-page stale while fresh partial stale keeps next-check countdown", () => {
  const states = [
    ...Array.from({ length: 8 }, (_, index) =>
      makeState({ roomId: `live-${index}`, liveState: "live" }),
    ),
    ...Array.from({ length: 2 }, (_, index) =>
      makeState({ roomId: `stale-${index}`, liveState: "unknown", reason: "stale" }),
    ),
  ];
  const health = makeHealth({
    rooms: 10,
    live: 8,
    paused: 0,
    unconfirmedRoomIds: ["stale-0", "stale-1"],
    roomStates: states,
    monitorOutcome: "stale",
    nextCheckInSecs: 17,
    lastCheckedAt: 1_700_000_000,
  });
  const fresh = buildOverviewModel(makeCenter({ platforms: [health] }), {});
  const freshRow = fresh.rows[0];
  assert.equal(freshRow.stale, false);
  assert.equal(freshRow.monitor, "outcome-stale");
  assert.equal(freshRow.outcomePartial, true, "2 of 10 rooms stale in a fresh snapshot is partial");
  assert.equal(fresh.summary.globalStale, 0);
  assert.equal(fresh.summary.monitorStale, 1);
  assert.equal(overviewMonitorState(fresh.summary), "abnormal");
  assert.equal(checkDisplay(health, freshRow.monitor, false).nextMode, "countdown");
  assert.equal(checkDisplay(health, freshRow.monitor, false).nextSeconds, 17);
  assert.equal(freshRow.checks.nextMode, "countdown");
  assert.equal(freshRow.checks.nextSeconds, 17);
  assert.equal(monitorHasActiveChecks("outcome-stale", false), true);
  assert.equal(monitorHasActiveChecks("outcome-stale", true), false);

  const freshHeadline = overviewHeadlineItems(fresh.rows, fresh.summary);
  assert.equal(freshHeadline.some((item) => item.key === "taskPlatforms.headerStale"), false);
  assert.equal(
    freshHeadline.some(
      (item) => item.key === "taskPlatforms.headlineMonitorStaleCount" && item.count === 2,
    ),
    true,
  );

  const staleModel = buildOverviewModel(makeCenter({ platforms: [health] }), {}, { stale: true });
  const staleRow = staleModel.rows[0];
  assert.equal(staleRow.stale, true);
  assert.equal(staleRow.monitor, "outcome-stale");
  assert.equal(staleRow.outcome, "stale");
  assert.equal(staleRow.outcomePartial, false, "global stale must not be derived from room stale reasons");
  assert.equal(staleModel.summary.globalStale, 1);
  assert.equal(staleModel.summary.monitorStale, 1);
  assert.equal(overviewMonitorState(staleModel.summary), "stale");
  assert.equal(staleRow.checks.nextMode, "none");
  assert.equal(staleRow.checks.lastAt, 1_700_000_000);
  assert.equal(monitorHasActiveChecks(staleRow.monitor, staleRow.stale), false);
  assert.equal(
    monitorOutcomePartial({
      outcome: "stale",
      rooms: staleRow.rooms,
      roomStates: staleRow.roomStates,
      roomReasons: staleRow.roomReasons,
      stale: true,
    }),
    false,
    "direct helper rejects partial derivation when the snapshot is globally stale",
  );

  const staleHeadline = overviewHeadlineItems(staleModel.rows, staleModel.summary, { stale: true });
  assert.equal(staleHeadline.some((item) => item.key === "taskPlatforms.headerStale"), true);
  assert.equal(
    staleHeadline.some((item) => item.key === "taskPlatforms.headlineMonitorStaleCount"),
    false,
  );

  // Copy distinguishes global stale from partial stale and never labels global stale as partial.
  assert.equal(zh.taskPlatforms.outcomeStale, "数据过期");
  assert.equal(en.taskPlatforms.outcomeStale, "Stale");
  assert.equal(zh.taskPlatforms.monitorPartialStale, "部分过期");
  assert.equal(en.taskPlatforms.monitorPartialStale, "Some stale");
  assert.doesNotMatch(zh.taskPlatforms.outcomeStale, /部分/);

  // Even when every platform has some per-room stale results on a fresh snapshot, it is abnormal, not global stale.
  const second = {
    ...makeHealth({
      platform: "douyu",
      rooms: 10,
      live: 8,
      paused: 0,
      unconfirmedRoomIds: ["stale-0", "stale-1"],
      roomStates: states,
      monitorOutcome: "stale",
      nextCheckInSecs: 17,
    }),
  };
  const allPartial = buildOverviewModel(makeCenter({ platforms: [health, second] }), {});
  assert.equal(allPartial.summary.globalStale, 0);
  assert.equal(allPartial.summary.monitorStale, 2);
  assert.equal(overviewMonitorState(allPartial.summary), "abnormal");
  assert.equal(allPartial.rows[1].checks.nextMode, "countdown");
});

test("outcome paused means network pause and never user-paused monitoring", () => {
  const mixedStates = [
    ...Array.from({ length: 5 }, (_, index) =>
      makeState({ roomId: `live-${index}`, liveState: "live" }),
    ),
    ...Array.from({ length: 3 }, (_, index) =>
      makeState({ roomId: `user-${index}`, liveState: "unknown", reason: "paused" }),
    ),
    ...Array.from({ length: 2 }, (_, index) =>
      makeState({ roomId: `net-${index}`, liveState: "unknown", reason: "network" }),
    ),
  ];
  const health = makeHealth({
    rooms: 10,
    live: 5,
    paused: 3,
    unconfirmedRoomIds: ["user-0", "user-1", "user-2", "net-0", "net-1"],
    roomStates: mixedStates,
    monitorOutcome: "paused",
    nextCheckInSecs: 23,
  });
  const model = buildOverviewModel(makeCenter({ platforms: [health] }), {});
  const row = model.rows[0];
  assert.equal(row.rooms.paused, 3, "user-paused rooms remain in their own column");
  assert.equal(row.rooms.unknown, 2, "network-paused rooms are pending, not user paused");
  assert.equal(row.roomReasons.counts.network, 2);
  assert.equal(row.roomReasons.counts.paused, 3);
  assert.equal(row.monitor, "outcome-paused");
  assert.equal(row.outcome, "paused");
  assert.equal(row.outcomePartial, true, "2 network-paused of 10 is partial; 3 user-paused is irrelevant");
  assert.equal(row.checks.nextMode, "countdown");
  assert.equal(row.checks.nextSeconds, 23);
  assert.equal(overviewMonitorState(model.summary), "abnormal");
  assert.equal(model.summary.monitorAbnormal, 1);

  // outcomePartial follows network count, not the paused column.
  const base = {
    roomStates: row.roomStates,
    roomReasons: row.roomReasons,
    stale: false,
  };
  assert.equal(
    monitorOutcomePartial({
      ...base,
      outcome: "paused",
      rooms: { ...row.rooms, total: 2, paused: 0, unknown: 2 },
      roomReasons: {
        available: true,
        counts: { ...row.roomReasons.counts, paused: 0, network: 2 },
      },
    }),
    false,
    "all rooms network-paused is not partial even though user-paused count is 0",
  );
  assert.equal(
    monitorOutcomePartial({
      ...base,
      outcome: "paused",
      rooms: { ...row.rooms, total: 10, paused: 9, unknown: 0 },
      roomReasons: {
        available: true,
        counts: { ...row.roomReasons.counts, paused: 9, network: 0 },
      },
    }),
    false,
    "no known network-paused rooms must not claim partial network pause",
  );

  const title = monitorOutcomeText("paused");
  assert.equal(title.key, "taskPlatforms.outcomePaused");
  assert.equal(zh.taskPlatforms.outcomePaused, "网络暂停");
  assert.equal(en.taskPlatforms.outcomePaused, "Network paused");
  assert.equal(platformIssueInfo("ok", "outcome-paused", recordingHint("bilibili", makeHealth({ recording: 0 }), [], {})).key, "taskPlatforms.shortOutcomePaused");
  assert.equal(zh.taskPlatforms.shortOutcomePaused, "网络暂停");
  assert.equal(en.taskPlatforms.shortOutcomePaused, "Network paused");
  assert.equal(zh.taskPlatforms.monitorPartialPaused, "部分网络暂停");
  assert.equal(en.taskPlatforms.monitorPartialPaused, "Some net paused");
  assert.equal(zh.taskPlatforms.headlineMonitorNetworkPaused, "{{name}}有房间网络暂停");
  assert.equal(en.taskPlatforms.headlineMonitorNetworkPaused, "{{name}}: rooms paused by network");
  assert.doesNotMatch(zh.taskPlatforms.outcomePaused, /有暂停房间|暂停监控/);
  assert.doesNotMatch(en.taskPlatforms.outcomePaused, /Rooms paused/);
  assert.doesNotMatch(en.taskPlatforms.monitorPartialPaused, /\(s\)|Some paused/);

  // Mixed user pause + network pause: headline names network pause, never the user pause column copy.
  const headline = overviewHeadlineItems(model.rows, model.summary);
  assert.equal(
    headline.some((item) => item.key === "taskPlatforms.headlineMonitorNetworkPaused"),
    true,
  );
  assert.equal(headline.some((item) => item.key === "taskPlatforms.headlineMonitorPaused"), false);
  assert.equal(zh.taskPlatforms.headlineMonitorPaused, "{{name}}有房间已暂停监控");
  assert.notEqual(zh.taskPlatforms.headlineMonitorPaused, zh.taskPlatforms.headlineMonitorNetworkPaused);

  // User-paused-only neutral branch keeps its own copy.
  const userPaused = buildOverviewModel(
    makeCenter({
      platforms: [
        makeHealth({
          rooms: 3,
          live: 0,
          paused: 1,
          unconfirmedRoomIds: ["r1"],
          monitorOutcome: "ok",
        }),
      ],
    }),
    {},
  );
  assert.equal(
    overviewHeadlineItems(userPaused.rows, userPaused.summary)[0].key,
    "taskPlatforms.headlineMonitorPaused",
  );

  // All rooms network-paused is full "network paused", not partial, and still not normal.
  const allNetHealth = makeHealth({
    rooms: 3,
    live: 0,
    paused: 0,
    unconfirmedRoomIds: ["a", "b", "c"],
    roomStates: ["a", "b", "c"].map((roomId) =>
      makeState({ roomId, liveState: "unknown", reason: "network" }),
    ),
    monitorOutcome: "paused",
    nextCheckInSecs: 15,
  });
  const allNet = buildOverviewModel(makeCenter({ platforms: [allNetHealth] }), {});
  assert.equal(allNet.rows[0].outcomePartial, false);
  assert.equal(allNet.rows[0].monitor, "outcome-paused");
  assert.equal(allNet.rows[0].checks.nextMode, "countdown");
  assert.equal(overviewMonitorState(allNet.summary), "abnormal");
});

test("headline summary shows top three items by importance with overflow and full accessible text", () => {
  const items = [
    { key: "taskPlatforms.headlineMonitorUnknown", tone: "muted" },
    { key: "taskPlatforms.headlineMonitorRetry", tone: "warn" },
    { key: "taskPlatforms.headlineLoginExpired", tone: "bad" },
    { key: "taskPlatforms.headlineRecDowngraded", tone: "warn" },
    { key: "taskPlatforms.headlineMonitorFailed", tone: "bad" },
  ];
  assert.equal(OVERVIEW_HEADLINE_LIMIT, 3);
  const summary = overviewHeadlineSummary(items);
  assert.deepEqual(
    summary.visible.map((item) => item.key),
    [
      "taskPlatforms.headlineLoginExpired",
      "taskPlatforms.headlineMonitorFailed",
      "taskPlatforms.headlineMonitorRetry",
    ],
    "errors rank above warnings and muted items",
  );
  assert.deepEqual(
    summary.hidden.map((item) => item.key),
    ["taskPlatforms.headlineRecDowngraded", "taskPlatforms.headlineMonitorUnknown"],
  );
  assert.equal(summary.overflowCount, 2);
  assert.equal(summary.total, 5);
  const exact = overviewHeadlineSummary(items.slice(0, 3));
  assert.equal(exact.overflowCount, 0);
  assert.equal(exact.visible.length, 3);

  const model = buildOverviewModel(
    makeCenter({
      platforms: ["bilibili", "douyu", "douyin", "huya", "kuaishou"].map((platform) =>
        makeHealth({ platform, auth: "expired" }),
      ),
    }),
    {},
  );
  const many = overviewHeadlineItems(model.rows, model.summary);
  assert.equal(many.length, 5);
  const manySummary = overviewHeadlineSummary(many);
  assert.equal(manySummary.visible.length, 3);
  assert.equal(manySummary.overflowCount, 2);

  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  assert.match(overview, /overviewHeadlineSummary\(headlineItems\)/);
  assert.match(overview, /tr\("headlineMore", \{ count: headlineSummary\.overflowCount \}\)/);
  assert.match(overview, /title=\{headlineFullText\}/);
  assert.match(overview, /<span className="sr-only">\{headlineFullText\}<\/span>/);
  assert.equal(zh.taskPlatforms.headlineMore, "另 {{count}} 项");
  assert.equal(en.taskPlatforms.headlineMore, "+{{count}} more");
});

test("overview trend persists in session store, pauses when hidden, remembers collapse in memory, and locates row IDs safely", () => {
  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  const modelSource = read("../src/features/tasks/platformOverviewModel.ts");
  const drawer = read("../src/features/tasks/PlatformOverviewDrawer.tsx");
  const css = read("../src/features/tasks/PlatformOverview.css");

  assert.match(overview, /sessionTrendStore\.getTrends\(\)/);
  assert.match(overview, /sessionTrendStore\.record\(/);
  assert.match(overview, /sessionTrendStore\.attach\(viewToken\)/);
  assert.match(overview, /sessionTrendStore\.detach\(viewToken\)/);
  assert.match(overview, /sessionTrendStore\.noteSuspension\(\)/);
  assert.match(overview, /document\.hidden/);
  assert.match(overview, /onWindowVisibility/);
  assert.match(overview, /!documentVisibleRef\.current \|\| !windowVisibleRef\.current/);
  assert.doesNotMatch(overview, /setInterval|setTimeout/, "no background sampling timer");
  assert.match(overview, /dataset\.platformRow === openedId/);
  assert.doesNotMatch(overview, /\[data-platform-row="\$\{openedId\}"\]/);

  // Collapse preference lives only in this frontend session, never WebKit persistent storage.
  assert.match(overview, /let overviewCollapsedSession = false;/);
  assert.match(overview, /useState<boolean>\(\(\) => overviewCollapsedSession\)/);
  assert.match(overview, /overviewCollapsedSession = next;/);
  assert.doesNotMatch(
    overview + modelSource,
    /localStorage|sessionStorage|readOverviewCollapsed|writeOverviewCollapsed|OVERVIEW_COLLAPSED_STORAGE_KEY/,
  );
  assert.match(css, /@media \(max-height: 700px\)[\s\S]*?\.po-scroll\s*\{[^}]*max-height:\s*220px/);
  // Five platform rows fit above the sticky total. In a short window the focus
  // scroll area must still exclude both the header and the summary.
  assert.match(css, /\.po-scroll\s*\{[^}]*max-height:\s*287px/);
  assert.match(css, /@media \(max-height: 760px\)[\s\S]*?\.po-scroll\s*\{[^}]*max-height:\s*275px/);
  for (const padding of ["30px 32px", "29px 31px", "27px 29px"]) {
    assert.ok(css.includes(`scroll-padding-block: ${padding}`));
  }
  assert.doesNotMatch(css, /max-height:\s*198px/);

  assert.doesNotMatch(drawer, /TREND_WINDOW_MS/, "drawer uses adaptive range, not fixed one-hour axis");
  assert.match(drawer, /trend\.rangeStart/);
  assert.match(drawer, /tr\("trendRange"/);
  assert.match(drawer, /tr\("trendRangeSingle"/);
  assert.match(drawer, /tr\("trendSingleSample"/);
  assert.match(css, /@media \(max-width: 1240px\)/);
  assert.match(css, /@media \(max-height: 700px\)/);

  assert.match(zh.taskPlatforms.scopeTrend, /任务页可见/);
  assert.match(en.taskPlatforms.scopeTrend, /visible/i);
  assert.match(zh.taskPlatforms.trendTip, /实际采样范围/);
  assert.match(en.taskPlatforms.trendTip, /sampled range/i);
  assert.match(zh.taskPlatforms.trendRange, /实际采样范围/);
  assert.match(en.taskPlatforms.trendRange, /Sampled range/);
  assert.match(zh.taskPlatforms.trendRangeSingle, /1 次观测/);
  assert.match(en.taskPlatforms.trendRangeSingle, /1 observation/);
});

test("pure formatting and platform naming helpers stay deterministic", () => {
  assert.equal(platformDisplayName("bilibili", () => "PLACEHOLDER"), "PLACEHOLDER");
  assert.equal(platformDisplayName("acme_live", (key) => key), "Acme Live");
  const translateFrom = (bundle) => (key) =>
    key.split(".").reduce((value, part) => (value == null ? undefined : value[part]), bundle);
  assert.equal(platformDisplayName("douyu", translateFrom(zh)), "斗鱼");
  assert.equal(platformDisplayName("douyu", translateFrom(en)), "Douyu");
  assert.equal(platformDisplayName("myspace_live", translateFrom(zh)), "Myspace Live");
  assert.equal(taskPlatformsKey("title"), "taskPlatforms.title");
  assert.equal(taskPlatformsKey("taskPlatforms.title"), "taskPlatforms.title");
  assert.equal(taskPlatformsKey(""), "taskPlatforms.");
  assert.equal(formatDuration(3_725_000), "1:02:05");
  assert.equal(formatDuration(65_000), "01:05");
  assert.equal(formatDuration(null), "—");
});

test("SOOP room detail keeps per-action permissions separate and binds its schedule to the room", () => {
  const soopMonitor = {
    roomId: "room-1", lastCheckedAt: 999_998, lastOutcome: "ok",
    plannedIntervalSecs: 67, nextCheckInSecs: 28, soopBaseSecs: 30,
  };
  const health = makeHealth({
    platform: "soop", rooms: 1, roomStates: [makeState({ soopMonitor })],
  });
  const row = buildOverviewModel(makeCenter({ platforms: [health] }), {}).rows[0];
  const views = viewsWith("room-1", null, { platform: "soop" });
  views["room-1"].soopAccess = ["available", "denied"];
  const [detail] = roomStateItems(row, views).items;
  assert.deepEqual(detail.soopAccess, ["available", "denied"]);
  assert.deepEqual(detail.soopMonitor, soopMonitor);
  assert.equal(normalizeRoomStates({ ...health, monitorEnabled: false })[0].soopMonitor, undefined);
  const mismatch = makeState({ soopMonitor: { ...soopMonitor, roomId: "room-2" } });
  assert.equal(normalizeRoomStates({ ...health, roomStates: [mismatch] })[0].soopMonitor, undefined);
});
