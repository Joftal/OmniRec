import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import {
  appendMonitorDiagnostics,
  expandMonitorReportChangedIds,
  formatActualLineLabel,
  monitorReportIdForView,
  resolveRoomMediaSpec,
} from "../src/features/monitor/roomMediaSpec.ts";
import { safeLineName } from "../src/features/recording/recordingReport.ts";
import {
  mergeRoomViews,
  patchRoomView,
  RoomViewSync,
  sameRoomView,
} from "../src/features/monitor/roomViewPatch.ts";
import {
  expandTaskReportChangedIds,
  formatRunDiagnostics,
  formatTaskDetailText,
  resolveClipDisplayState,
  resolveClipMediaSpec,
  resolveRunMediaSpec,
} from "../src/features/tasks/mergePresentation.ts";
import { formatMediaSpec } from "../src/features/recording/mediaSpecCore.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zhJson = JSON.parse(read("../src/i18n/zh-CN.json"));
const enJson = JSON.parse(read("../src/i18n/en-US.json"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

async function translator(lang, resources) {
  const instance = createInstance();
  await instance.init({ lng: lang, resources: { [lang]: { translation: resources } } });
  return (key, params) => (params ? instance.t(key, params) : instance.t(key));
}

function makeRoom(overrides = {}) {
  return {
    id: "room-1",
    platform: "bilibili",
    roomKey: "1001",
    canonicalUrl: "https://live.bilibili.com/1001",
    title: "测试直播间",
    hostName: "主播A",
    avatarUrl: null,
    coverUrl: null,
    areaName: null,
    isLive: true,
    startedAt: 1000,
    online: 100,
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
    createdAt: 0,
    updatedAt: 0,
    platformUid: null,
    batchFollow: false,
    internalRoomId: null,
    removedAt: null,
    ...overrides,
  };
}

function makeRecording(overrides = {}) {
  return {
    roomId: "room-1",
    sessionId: "sess-live-2",
    filePath: "/tmp/live.flv",
    startedAt: 2000,
    quality: "超清",
    line: "腾讯云",
    codec: "h264",
    sourceFormat: "flv",
    videoWidth: 1920,
    videoHeight: 1080,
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
    mediaDurationMs: 12000,
    restoreStage: null,
    restoreReason: null,
    restoreAttempts: 0,
    taskElapsedBaseMs: 0,
    taskId: "task-live-1",
    ...overrides,
  };
}

function makeRun(overrides = {}) {
  return {
    id: "session:group-1",
    room: {
      id: "room-1",
      platform: "douyin",
      roomKey: "2002",
      hostName: "主播B",
      title: "场次标题",
      avatarUrl: null,
      isLive: true,
    },
    mediaKind: "recording",
    state: "recording",
    stage: "recording",
    startedAt: 2000,
    endedAt: null,
    failedRecently: false,
    durationMs: 10000,
    bytes: 2048,
    quality: "超清",
    videoWidth: 1920,
    videoHeight: 1080,
    specsMixed: false,
    outputMixedDimensions: null,
    clips: [],
    tasks: [],
    stages: [{ key: "record", state: "active", detail: null, percent: null }],
    finalizeRetryReady: false,
    ...overrides,
  };
}

test("304 monitor spec strictly separates active recording, last session, and unrecorded rooms", async () => {
  const tZh = await translator("zh-CN", zhJson);
  const tEn = await translator("en-US", enJson);

  // Never recorded: never claims recorded or pending recorded file.
  const empty = resolveRoomMediaSpec({ room: makeRoom(), recording: null });
  assert.deepEqual(empty, { source: "none", spec: null });

  // Active recording with empty quality/null dims must NOT leak previous session fields.
  const activePending = resolveRoomMediaSpec({
    room: makeRoom({
      lastSessionId: "sess-prev",
      lastSessionStartedAt: 500,
      lastSessionQuality: "蓝光 · FLV · H.264",
      lastSessionVideoWidth: 2560,
      lastSessionVideoHeight: 1440,
      lastSessionSpecsMixed: true,
    }),
    recording: makeRecording({ quality: "", videoWidth: null, videoHeight: null }),
  });
  assert.equal(activePending.source, "recording");
  assert.equal(activePending.spec?.specsMixed, false);
  assert.equal(activePending.spec?.quality, null);
  assert.equal(activePending.spec?.videoWidth, null);
  assert.equal(activePending.spec?.videoHeight, null);
  assert.equal(formatMediaSpec(activePending.spec, tZh), "画质待确认 · 分辨率待确认");
  assert.equal(formatMediaSpec(activePending.spec, tEn), "Quality pending · Resolution pending");

  // Active recording with confirmed values ignores lastSessionSpecsMixed.
  const activeConfirmed = resolveRoomMediaSpec({
    room: makeRoom({ lastSessionId: "sess-prev", lastSessionSpecsMixed: true }),
    recording: makeRecording({ quality: "2K · FLV · H.264", videoWidth: 2560, videoHeight: 1440 }),
  });
  assert.equal(activeConfirmed.source, "recording");
  assert.equal(activeConfirmed.spec?.specsMixed, false);
  assert.equal(formatMediaSpec(activeConfirmed.spec, tZh), "2K · 2560 × 1440");

  // Stopped with mixed last session: hides dimensions and shows mixed label.
  const lastMixed = resolveRoomMediaSpec({
    room: makeRoom({
      lastSessionId: "sess-prev",
      lastSessionStartedAt: 500,
      lastSessionQuality: "超清",
      lastSessionVideoWidth: 1920,
      lastSessionVideoHeight: 1080,
      lastSessionSpecsMixed: true,
    }),
    recording: null,
  });
  assert.equal(lastMixed.source, "last");
  assert.equal(lastMixed.spec?.specsMixed, true);
  assert.equal(lastMixed.spec?.videoWidth, null);
  assert.equal(lastMixed.spec?.videoHeight, null);
  assert.equal(formatMediaSpec(lastMixed.spec, tZh), "多段规格不一致");
  assert.equal(formatMediaSpec(lastMixed.spec, tEn), "Mixed clip specs");

  // Stopped with uniform last session strips format/codec suffix cleanly.
  const lastUniform = resolveRoomMediaSpec({
    room: makeRoom({
      lastSessionId: "sess-prev",
      lastSessionStartedAt: 500,
      lastSessionQuality: "2K · FLV · H.264",
      lastSessionVideoWidth: 2560,
      lastSessionVideoHeight: 1440,
      lastSessionSpecsMixed: false,
    }),
    recording: null,
  });
  assert.equal(lastUniform.source, "last");
  assert.equal(formatMediaSpec(lastUniform.spec, tZh), "2K · 2560 × 1440");
  assert.equal(formatMediaSpec(lastUniform.spec, tEn), "2K · 2560 × 1440");
});

test("304 monitor report ID expansion ignores previous session while actively recording", () => {
  const recordingView = {
    room: makeRoom({ id: "room-a", lastSessionId: "old-session" }),
    recording: makeRecording({ roomId: "room-a", taskId: "group-live", sessionId: "clip-live" }),
  };
  const stoppedView = {
    room: makeRoom({ id: "room-b", lastSessionId: "stopped-session" }),
    recording: null,
  };
  const views = [recordingView, stoppedView];

  assert.equal(monitorReportIdForView(recordingView), "group-live");
  assert.equal(monitorReportIdForView(stoppedView), "stopped-session");

  // Old session event while room-a is recording must NOT map to group-live.
  assert.deepEqual(expandMonitorReportChangedIds("old-session", views), ["old-session"]);
  // Current clip event maps to room-a's group-live without touching room-b.
  assert.deepEqual(expandMonitorReportChangedIds("clip-live", views), ["clip-live", "group-live"]);
  // Stopped room matches only its lastSessionId.
  assert.deepEqual(expandMonitorReportChangedIds("stopped-session", views), ["stopped-session"]);
  // Empty event payload produces empty list.
  assert.deepEqual(expandMonitorReportChangedIds("   ", views), []);

  const diag = appendMonitorDiagnostics(["Host · Title", "Last error: —"], {
    specEntry: { label: "实际规格", value: "超清 · 1920 × 1080" },
    targetQualityEntry: { label: "目标画质", value: "原画" },
    reportLabel: "录制情况",
    reportLines: ["因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。", "  "],
  });
  assert.equal(
    diag,
    [
      "Host · Title",
      "Last error: —",
      "实际规格: 超清 · 1920 × 1080",
      "目标画质: 原画",
      "录制情况: 因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。",
    ].join("\n"),
  );
});

test("304 roomViewPatch never swallows first resolution confirmation or mixed flips", async () => {
  const initial = {
    room: makeRoom({
      lastSessionId: "s0",
      lastSessionVideoWidth: null,
      lastSessionVideoHeight: null,
      lastSessionSpecsMixed: false,
    }),
    recording: makeRecording({ videoWidth: null, videoHeight: null }),
    error: null,
    titleState: null,
    titleMissing: false,
  };
  const firstDims = {
    ...initial,
    recording: { ...initial.recording, videoWidth: 1920, videoHeight: 1080 },
  };
  assert.equal(sameRoomView(initial, firstDims), false);
  const patched1 = patchRoomView([initial], firstDims);
  assert.ok(patched1 && patched1[0].recording.videoWidth === 1920 && patched1[0].recording.videoHeight === 1080);

  const changedDims = {
    ...firstDims,
    recording: { ...firstDims.recording, videoWidth: 1280, videoHeight: 720 },
  };
  const patched2 = patchRoomView(patched1, changedDims);
  assert.ok(patched2 && patched2[0].recording.videoWidth === 1280 && patched2[0].recording.videoHeight === 720);

  const stoppedMixed = {
    ...changedDims,
    recording: null,
    room: {
      ...changedDims.room,
      lastSessionId: "s1",
      lastSessionVideoWidth: null,
      lastSessionVideoHeight: null,
      lastSessionSpecsMixed: true,
    },
  };
  const merged = mergeRoomViews(patched2, [stoppedMixed]);
  assert.notEqual(merged[0], patched2[0]);
  assert.equal(merged[0].room.lastSessionSpecsMixed, true);

  // Late snapshot without confirmed dimensions must not overwrite an in-flight room://changed event.
  const sync = new RoomViewSync();
  sync.current = [initial];
  let resolveSnapshot;
  const refreshPromise = sync.refresh(
    () =>
      new Promise((resolve) => {
        resolveSnapshot = resolve;
      }),
  );
  sync.enqueue(firstDims, () => {});
  resolveSnapshot([initial]);
  const finalList = await refreshPromise;
  assert.equal(finalList[0].recording.videoWidth, 1920);
  assert.equal(finalList[0].recording.videoHeight, 1080);
});

test("304 tasks RunView/clip spec helpers cover single, mixed, merge output, and standalone runs", async () => {
  const tZh = await translator("zh-CN", zhJson);
  const tEn = await translator("en-US", enJson);

  // Merge output never impersonates recording quality tier.
  const mergeUniform = resolveRunMediaSpec(
    makeRun({
      id: "session:out-1",
      mediaKind: "merge",
      quality: "蓝光",
      videoWidth: 1920,
      videoHeight: 1080,
      specsMixed: true,
      outputMixedDimensions: false,
      stages: [{ key: "merging", state: "done", detail: null, percent: null }],
    }),
  );
  assert.equal(formatMediaSpec(mergeUniform, tZh), "输出规格 · 1920 × 1080");
  assert.equal(formatMediaSpec(mergeUniform, tEn), "Output spec · 1920 × 1080");

  const mergeMixed = resolveRunMediaSpec(
    makeRun({
      id: "session:out-2",
      mediaKind: "merge",
      quality: null,
      videoWidth: 2560,
      videoHeight: 1440,
      outputMixedDimensions: true,
    }),
  );
  assert.equal(formatMediaSpec(mergeMixed, tZh), "按较高输入规格输出 · 2560 × 1440");
  assert.equal(formatMediaSpec(mergeMixed, tEn), "Output at higher input spec · 2560 × 1440");

  const mergePending = resolveRunMediaSpec(
    makeRun({
      id: "session:out-3",
      mediaKind: "merge",
      quality: null,
      videoWidth: null,
      videoHeight: null,
      outputMixedDimensions: null,
    }),
  );
  assert.equal(formatMediaSpec(mergePending, tZh), "输出规格待确认");
  assert.equal(formatMediaSpec(mergePending, tEn), "Output spec pending");

  // Group card with specsMixed=true never picks the active clip to represent the group.
  const mixedGroup = resolveRunMediaSpec(
    makeRun({
      quality: null,
      videoWidth: null,
      videoHeight: null,
      specsMixed: true,
      clips: [
        { sessionId: "c1", clipIndex: 1, quality: "高清", videoWidth: 1280, videoHeight: 720, status: "finished", active: false },
        { sessionId: "c2", clipIndex: 2, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "recording", active: true },
      ],
    }),
    makeRecording({ sessionId: "c2", quality: "超清", videoWidth: 1920, videoHeight: 1080 }),
  );
  assert.equal(formatMediaSpec(mixedGroup, tZh), "多段规格不一致");
  assert.equal(formatMediaSpec(mixedGroup, tEn), "Mixed clip specs");

  // Live recording confirms different resolution than earlier clip before taskCenter refreshes.
  const liveTurnedMixed = resolveRunMediaSpec(
    makeRun({
      specsMixed: false,
      clips: [
        { sessionId: "c1", clipIndex: 1, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "finished", active: false },
        { sessionId: "c2", clipIndex: 2, quality: "超清", videoWidth: null, videoHeight: null, status: "recording", active: true },
      ],
    }),
    makeRecording({ sessionId: "c2", quality: "超清", videoWidth: 1280, videoHeight: 720 }),
  );
  assert.equal(liveTurnedMixed?.specsMixed, true);

  // Stale recording with null dims must not erase confirmed clip dims.
  const liveStale = resolveRunMediaSpec(
    makeRun({
      specsMixed: false,
      clips: [
        { sessionId: "c1", clipIndex: 1, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "finished", active: false },
        { sessionId: "c2", clipIndex: 2, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "recording", active: true },
      ],
    }),
    makeRecording({ sessionId: "c2", quality: "超清", videoWidth: null, videoHeight: null }),
  );
  assert.equal(liveStale?.specsMixed, false);
  assert.equal(liveStale?.videoWidth, 1920);
  assert.equal(liveStale?.videoHeight, 1080);

  // Single clip overlay respects exact sessionId and never leaks across segments.
  const wrongSession = resolveClipMediaSpec(
    { sessionId: "c1", quality: "高清", videoWidth: 1280, videoHeight: 720 },
    makeRecording({ sessionId: "c2", quality: "超清", videoWidth: 1920, videoHeight: 1080 }),
  );
  assert.equal(wrongSession.specsMixed, false);
  assert.equal(formatMediaSpec(wrongSession, tZh), "高清 · 1280 × 720");

  const matchedSession = resolveClipMediaSpec(
    { sessionId: "c2", quality: "超清", videoWidth: null, videoHeight: null },
    makeRecording({ sessionId: "c2", quality: "超清", videoWidth: 1920, videoHeight: 1080 }),
  );
  assert.equal(matchedSession.specsMixed, false);
  assert.equal(formatMediaSpec(matchedSession, tZh), "超清 · 1920 × 1080");

  // Standalone non-media task returns null.
  assert.equal(
    resolveRunMediaSpec(
      makeRun({
        id: "task:standalone",
        mediaKind: null,
        quality: null,
        videoWidth: null,
        videoHeight: null,
        specsMixed: false,
        clips: [],
        tasks: [{ id: "m1", kind: "merge", state: "queued", stage: "queued" }],
      }),
    ),
    null,
  );
});

test("304 task report expansion and diagnostics copy cover clips, target/line/codec, and reports", async () => {
  const tZh = await translator("zh-CN", zhJson);
  const runA = makeRun({
    id: "session:g1",
    specsMixed: true,
    quality: null,
    videoWidth: null,
    videoHeight: null,
    clips: [
      { sessionId: "c1", clipIndex: 1, quality: "高清", videoWidth: 1280, videoHeight: 720, status: "finished", active: false },
      { sessionId: "c2", clipIndex: 2, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "recording", active: true },
    ],
    tasks: [{ id: "t1", kind: "record", state: "running", stage: "recording", sessionId: "c2" }],
  });
  const runB = makeRun({
    id: "session:g2",
    clips: [{ sessionId: "other", clipIndex: 1, quality: "超清", videoWidth: 1920, videoHeight: 1080, status: "finished", active: false }],
    tasks: [{ id: "t2", kind: "post", state: "done", stage: "done", sessionId: "other" }],
  });
  const recA = makeRecording({
    sessionId: "c2",
    taskId: "g1",
    quality: "超清",
    videoWidth: 1920,
    videoHeight: 1080,
    targetQuality: "原画",
    line: "腾讯云",
    codec: "h265",
    sourceFormat: "flv",
  });

  assert.deepEqual(
    expandTaskReportChangedIds("c1", [runA, runB], { "session:g1": recA }),
    ["c1", "g1"],
  );
  assert.deepEqual(
    expandTaskReportChangedIds("other", [runA, runB], { "session:g1": recA }),
    ["other", "g2"],
  );
  assert.deepEqual(
    expandTaskReportChangedIds("unrelated", [runA, runB], { "session:g1": recA }),
    ["unrelated"],
  );

  const diagnostics = formatRunDiagnostics(runA, {
    formatTime: (s) => (s ? `T${s}` : "—"),
    formatDuration: (ms) => `${ms}ms`,
    formatSpec: (spec) => formatMediaSpec(spec, tZh),
    localizeCodec: (c) => (c === "h265" ? "H.265" : ""),
    localizeFormat: (f) => (f ? f.toUpperCase() : ""),
    recording: recA,
    reportLines: ["线路由 阿里云 切换为 腾讯云，画质未变，已接回并保存为同一份录像。"],
  });
  assert.match(diagnostics, /^quality: -$/m);
  assert.match(diagnostics, /^spec: 多段规格不一致$/m);
  assert.match(diagnostics, /^specsMixed: true$/m);
  assert.match(diagnostics, /^targetQuality: 原画$/m);
  assert.match(diagnostics, /^line: 腾讯云$/m);
  assert.match(diagnostics, /^codec: H\.265$/m);
  assert.match(diagnostics, /^sourceFormat: FLV$/m);
  assert.match(diagnostics, /^clips: #1=高清 · 1280 × 720 \(c1, finished\); #2=超清 · 1920 × 1080 \(c2, recording, active\)$/m);
  assert.match(diagnostics, /^report: 线路由 阿里云 切换为 腾讯云，画质未变，已接回并保存为同一份录像。$/m);
});

test("304 MonitorPage and TasksPage reuse shared report/spec components and keep locale copy clean", () => {
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  const tasks = read("../src/features/tasks/TasksPage.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const presentation = read("../src/features/tasks/TaskPresentation.tsx");
  const detail = read("../src/features/tasks/TaskDetailDrawer.tsx");
  const mergeTodos = read("../src/features/tasks/AutoMergeTodos.tsx");

  assert.match(monitor, /useRecordingReports\(/);
  assert.match(monitor, /<RecordingReportNotice/);
  assert.doesNotMatch(monitor, /SingleRecordingReport/);
  assert.match(monitor, /mediaSpecLabel\(/);
  assert.match(monitor, /resolveRoomMediaSpec\(view\)/);
  const rowsInMonitor = monitor.slice(monitor.indexOf("const renderRowCached"), monitor.indexOf("const renderPanel"));
  assert.match(rowsInMonitor, /recordingGapStatus\(t, reportsById\[rowReportId\]\)/);
  assert.match(rowsInMonitor, /hit\?\.view === view && hit\.sig === sig/);
  assert.match(rowsInMonitor, /JSON\.stringify\(\{\s*gap,/);
  assert.doesNotMatch(rowsInMonitor, /RecordingReportNotice|formatRecordingReport/);
  assert.match(monitor, /<RecordingReportNotice report=\{panelReport\} variant="light" detail/);
  assert.match(monitor, /reportLines=\{panelReportLines\}/);
  assert.doesNotMatch(monitor, /view\.recording\?\.quality \|\| room\.lastSessionQuality/);
  assert.doesNotMatch(monitor, /recording\?\.quality \|\| room\.lastSessionQuality/);
  assert.doesNotMatch(monitor, /activeTargetQuality !== actualQuality/);

  // 页面继续复用录制报告与规格组件；报告在详情、待办与规格展示中各有真实入口。
  assert.match(tasks, /useRecordingReports\(/);
  assert.doesNotMatch([tasks, rows, presentation, detail].join("\n"), /SingleRecordingReport/);
  assert.match(mergeTodos, /<RecordingReportNotice/);
  assert.match(detail, /function TaskReportNotice\(/);
  assert.match(detail, /<TaskReportNotice report=\{report\}/);
  assert.match(detail, /formatRecordingReport\(/);
  assert.match(tasks, /mediaSpecLabel\(/);
  assert.match(tasks, /resolveRunMediaSpec\(/);
  assert.match(detail, /resolveRunMediaSpec\(/);
  assert.match(rows, /resolveRunMediaSpec\(/);
  assert.match(detail, /resolveClipMediaSpec\(/);
  assert.match(tasks, /formatRunDiagnostics\(/);
  assert.match(detail, /tasks\.detailClips/);

  for (const key of ["actualSpec", "lastSessionSpec", "notRecordedYet"]) {
    assert.equal(typeof zhJson.monitor[key], "string", `zh missing monitor.${key}`);
    assert.equal(typeof enJson.monitor[key], "string", `en missing monitor.${key}`);
    assert.doesNotMatch(enJson.monitor[key], CJK, `en leaks CJK in monitor.${key}`);
  }
  for (const key of [
    "detailSpec",
    "detailOutputSpec",
    "detailClips",
    "detailClipItem",
    "detailTargetQuality",
    "detailLine",
    "detailCodec",
    "detailSourceFormat",
    "postModeSource",
    "postModeConvert",
    "postModeCustom",
    "unknownCodec",
  ]) {
    assert.equal(typeof zhJson.tasks[key], "string", `zh missing tasks.${key}`);
    assert.equal(typeof enJson.tasks[key], "string", `en missing tasks.${key}`);
    assert.doesNotMatch(enJson.tasks[key], CJK, `en leaks CJK in tasks.${key}`);
  }

  assert.match(presentation, /localizedTaskDetail\(/);
  assert.match(rows, /localizedTaskText\(t, language, task\?\.message\)/);
  assert.match(rows, /localizedTaskText\(t, language, task\?\.detail\)/);
  assert.match(detail, /resolveClipDisplayState\(run, clip, recording\)/);
  const states = read("../src/features/tasks/runStatus.ts");
  assert.match(states, /finished:\s*"tasks\.stateDone"/);
  assert.match(states, /aborted:\s*"tasks\.stateInterrupted"/);
  assert.match(states, /tasks\.stateFinalizing/);
});

test("304 task detail localization covers record quality/codec, post modes, and preserves faults", async () => {
  const tZh = await translator("zh-CN", zhJson);
  const tEn = await translator("en-US", enJson);

  // Mirror platformText.qualityText behavior without importing the i18n singleton.
  const enQuality = (value) =>
    value
      .replaceAll("原画真彩", "Original · True color")
      .replace(/蓝光(?=[0-9A-Za-z])/g, "Blu-ray ")
      .replaceAll("蓝光", "Blu-ray")
      .replace(/原画(?=[0-9A-Za-z])/g, "Original ")
      .replaceAll("原画", "Original")
      .replaceAll("超清", "Ultra HD")
      .replaceAll("高清", "HD");
  const zhQuality = (value) => value;

  // Record quality + container/codec descriptors localize quality and preserve useful format/codec.
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "recording", detail: "蓝光20M · FLV · H.264" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Blu-ray 20M · FLV · H.264",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "recording", detail: "蓝光20M · FLV · H.264" },
      tZh,
      { lang: "zh-CN", localizeQuality: zhQuality },
    ),
    "蓝光20M · FLV · H.264",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "蓝光60帧 · hls · h265" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Blu-ray 60fps · HLS · H.265",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "蓝光20M · FLV · 未知编码" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Blu-ray 20M · FLV · Unknown codec",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "原画真彩 · FLV · H.264" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Original · True color · FLV · H.264",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "蓝光20M" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Blu-ray 20M",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "FLV · H.264" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "FLV · H.264",
  );
  assert.equal(
    formatTaskDetailText(
      { kind: "record", stage: "record", detail: "Blu-ray 20M · FLV · H.264" },
      tEn,
      { lang: "en-US", localizeQuality: enQuality },
    ),
    "Blu-ray 20M · FLV · H.264",
  );

  // Post modes localize in both locales; unknown legacy mode or error message passes through untouched.
  for (const [raw, zhExpected, enExpected] of [
    ["source", "源封装", "Source container"],
    ["convert", "转封装", "Remux"],
    ["custom", "自定义后处理", "Custom post-process"],
  ]) {
    assert.equal(
      formatTaskDetailText({ kind: "post", stage: "post", detail: raw }, tZh, { lang: "zh-CN" }),
      zhExpected,
    );
    assert.equal(
      formatTaskDetailText({ kind: "post", stage: "post", detail: raw }, tEn, { lang: "en-US" }),
      enExpected,
    );
  }
  assert.equal(
    formatTaskDetailText({ kind: "post", stage: "post", detail: "legacy_mode" }, tEn, { lang: "en-US" }),
    "legacy_mode",
  );
  assert.equal(
    formatTaskDetailText({ kind: "post", stage: "post", detail: "ffmpeg exited with code 1" }, tEn, { lang: "en-US" }),
    "ffmpeg exited with code 1",
  );

  // Fault/other messages must never be overwritten.
  for (const fault of [
    "蓝光20M 连接失败",
    "蓝光20M · 失败",
    "网络超时",
    "Failed to open stream",
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。",
  ]) {
    assert.equal(
      formatTaskDetailText(
        { kind: "record", stage: "record", state: "failed", detail: fault },
        tEn,
        { lang: "en-US", localizeQuality: enQuality },
      ),
      fault,
    );
  }
  assert.equal(
    formatTaskDetailText({ kind: "commit", stage: "commit", detail: "/tmp/source.mp4" }, tEn, { lang: "en-US" }),
    "/tmp/source.mp4",
  );
  assert.equal(formatTaskDetailText({ kind: "record", detail: null }, tEn), null);
});

test("304 clip display states keep recording, finalizing, finished, and legacy rows consistent", async () => {
  const tZh = await translator("zh-CN", zhJson);

  // Active live clip.
  const liveRun = makeRun({ state: "recording", stage: "recording" });
  assert.deepEqual(
    resolveClipDisplayState(
      liveRun,
      { sessionId: "c2", status: "recording", active: true },
      makeRecording({ sessionId: "c2" }),
    ),
    { state: "recording", active: true },
  );
  // roomsList slightly lagged behind taskCenter when recording started.
  assert.deepEqual(
    resolveClipDisplayState(liveRun, { sessionId: "c2", status: "recording", active: true }, null),
    { state: "recording", active: true },
  );
  // Just stopped: run is finalizing while DB status is still "recording" (even if active flag is stale).
  const finalizingRun = makeRun({ state: "finalizing", stage: "finalizing" });
  assert.deepEqual(
    resolveClipDisplayState(finalizingRun, { sessionId: "c2", status: "recording", active: false }, null),
    { state: "finalizing", active: false },
  );
  assert.deepEqual(
    resolveClipDisplayState(finalizingRun, { sessionId: "c2", status: "recording", active: true }, null),
    { state: "finalizing", active: false },
  );
  // Just stopped: recorder dropped live snapshot (active=false, recording=null) before run.state flipped.
  assert.deepEqual(
    resolveClipDisplayState(liveRun, { sessionId: "c2", status: "recording", active: false }, null),
    { state: "finalizing", active: false },
  );
  // Multi-clip rotation: previous segment with stale status="recording" shows finalizing, finished shows done.
  assert.deepEqual(
    resolveClipDisplayState(
      liveRun,
      { sessionId: "c1", status: "recording", active: false },
      makeRecording({ sessionId: "c2" }),
    ),
    { state: "finalizing", active: false },
  );
  assert.deepEqual(
    resolveClipDisplayState(
      finalizingRun,
      { sessionId: "c0", status: "finished", active: false },
      null,
    ),
    { state: "done", active: false },
  );
  assert.deepEqual(
    resolveClipDisplayState(
      makeRun({ state: "failed", stage: "failed" }),
      { sessionId: "c0", status: "aborted", active: false },
      null,
    ),
    { state: "interrupted", active: false },
  );
  // Failed finalize task tied to clip marks that stale recording clip as failed.
  assert.deepEqual(
    resolveClipDisplayState(
      makeRun({
        state: "failed",
        stage: "failed",
        tasks: [{ id: "fin-c2", kind: "finalize", state: "failed", stage: "failed", sessionId: "c2" }],
      }),
      { sessionId: "c2", status: "recording", active: false },
      null,
    ),
    { state: "failed", active: false },
  );
  // Historical/inconsistent statuses stay neutral instead of claiming recording or unknown.
  assert.deepEqual(
    resolveClipDisplayState(
      makeRun({ state: "done", stage: "done" }),
      { sessionId: "legacy-1", status: "recording", active: false },
      null,
    ),
    { state: null, active: false },
  );
  assert.deepEqual(
    resolveClipDisplayState(
      makeRun({ state: "done", stage: "done" }),
      { sessionId: "legacy-2", status: "legacy_unknown", active: false },
      null,
    ),
    { state: null, active: false },
  );

  // Diagnostics copy reflects finalizing when DB status is still recording during finalize.
  const finalizingDiag = formatRunDiagnostics(
    makeRun({
      state: "finalizing",
      stage: "finalizing",
      clips: [
        { sessionId: "c1", clipIndex: 1, quality: "高清", videoWidth: 1280, videoHeight: 720, status: "finished", active: false },
        { sessionId: "c2", clipIndex: 2, quality: "蓝光20M", videoWidth: 1920, videoHeight: 1080, status: "recording", active: false },
      ],
    }),
    {
      formatTime: () => "—",
      formatDuration: (ms) => `${ms}ms`,
      formatSpec: (spec) => formatMediaSpec(spec, tZh),
    },
  );
  assert.match(finalizingDiag, /^clips: #1=高清 · 1280 × 720 \(c1, finished\); #2=蓝光20M · 1920 × 1080 \(c2, recording, finalizing\)$/m);
});

test("304 actual line labels redact internal codes, strip format suffixes, and never fake auto", async () => {
  const tZh = await translator("zh-CN", zhJson);
  const tEn = await translator("en-US", enJson);
  const enLine = (value) =>
    value
      .replaceAll("默认线路", "Default line")
      .replaceAll("腾讯云", "Tencent Cloud")
      .replaceAll("阿里云", "Aliyun");
  const zhLine = (value) => value;

  assert.equal(zhJson.monitor.lineNameUnavailable, "线路名称未知");
  assert.equal(enJson.monitor.lineNameUnavailable, "Line name unavailable");
  assert.equal(safeLineName("t11 FLV"), null);
  assert.equal(safeLineName("腾讯云 FLV"), "腾讯云");

  for (const hidden of ["t11 FLV", "t11", "AL1", "cdn-node-1", "auto", "default", "", null, undefined, "https://example.com/live.flv"]) {
    assert.equal(formatActualLineLabel(hidden, tZh, zhLine), "线路名称未知");
    assert.equal(formatActualLineLabel(hidden, tEn, enLine), "Line name unavailable");
  }
  assert.equal(formatActualLineLabel("腾讯云 FLV", tZh, zhLine), "腾讯云");
  assert.equal(formatActualLineLabel("腾讯云 FLV", tEn, enLine), "Tencent Cloud");
  assert.equal(formatActualLineLabel("默认线路 HLS", tZh, zhLine), "默认线路");
  assert.equal(formatActualLineLabel("默认线路 HLS", tEn, enLine), "Default line");

  const redactedDiag = formatRunDiagnostics(
    makeRun({
      quality: "原画 · FLV · H.264",
      videoWidth: 1920,
      videoHeight: 1080,
      clips: [],
    }),
    {
      formatTime: () => "—",
      formatDuration: (ms) => `${ms}ms`,
      formatSpec: (spec) => formatMediaSpec(spec, tEn),
      localizeQuality: (value) => (value === "原画" ? "Original" : value),
      localizeLine: enLine,
      missingLineLabel: "Line name unavailable",
      recording: makeRecording({
        quality: "原画 · FLV · H.264",
        targetQuality: "原画 · FLV · H.264",
        line: "t11 FLV",
        codec: "h264",
        sourceFormat: "flv",
      }),
    },
  );
  assert.match(redactedDiag, /^quality: Original$/m);
  assert.match(redactedDiag, /^targetQuality: Original$/m);
  assert.match(redactedDiag, /^line: Line name unavailable$/m);
  assert.doesNotMatch(redactedDiag, /t11/);

  const dedupLineDiag = formatRunDiagnostics(
    makeRun({ quality: "原画 · FLV · H.264", clips: [] }),
    {
      formatTime: () => "—",
      formatDuration: (ms) => `${ms}ms`,
      formatSpec: (spec) => formatMediaSpec(spec, tEn),
      localizeLine: enLine,
      missingLineLabel: "Line name unavailable",
      recording: makeRecording({
        quality: "原画 · FLV · H.264",
        line: "腾讯云 FLV",
      }),
    },
  );
  assert.match(dedupLineDiag, /^line: Tencent Cloud$/m);

  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  const tasks = read("../src/features/tasks/TasksPage.tsx");
  const presentation = read("../src/features/tasks/TaskPresentation.tsx");
  const report = read("../src/features/recording/recordingReport.ts");

  assert.match(report, /export function safeLineName\(/);
  assert.match(monitor, /formatActualLineLabel\(view\.recording\?\.line, t, lineText\)/);
  assert.match(monitor, /formatActualLineLabel\(recording\?\.line, t, lineText\)/);
  assert.doesNotMatch(monitor, /lineText\((?:view\.)?recording\?\.line\) \|\| t\("monitor\.lineAuto"\)/);
  assert.match(monitor, /recordingSpecLines\(resolvedSpec\.spec,.*localizeQuality: qualityText/);
  assert.match(read("../src/features/recording/mediaSpecCore.ts"), /stripQualityMediaSuffix\(spec\?\.quality\)/);
  assert.match(monitor, /stripQualityMediaSuffix\(recording\?\.quality\)/);
  assert.doesNotMatch(monitor, /activeTargetQuality !== actualQuality/);

  assert.match(presentation, /formatActualLineLabel\(recording\.line, t, lineText\)/);
  assert.doesNotMatch(presentation, /lineText\(recording\.line\) \|\| t\("monitor\.lineAuto"\)/);
  assert.match(presentation, /stripQualityMediaSuffix\(raw\)/);
  assert.match(tasks, /missingLineLabel: t\("monitor\.lineNameUnavailable"\)/);
});
