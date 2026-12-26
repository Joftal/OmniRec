import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runStatus, recordingForRun, taskStatus } from "../src/features/tasks/runStatus.ts";
import { clockMs, recordedClock, datetime, dateTimeParts } from "../src/features/recording/recordingTime.ts";
import test from "node:test";
import { createInstance } from "i18next";
import { liveStatus, recordingGapStatus, recordingStatus } from "../src/features/monitor/roomStatus.ts";
import { roomTimeLabel, resolveRoomMediaSpec, monitorReportIdForView } from "../src/features/monitor/roomMediaSpec.ts";
import { recordingSpecLines, formatMediaSpec } from "../src/features/recording/mediaSpecCore.ts";
import { recordingWaitKind } from "../src/features/recording/recordingWaitKind.ts";

const read = path => readFileSync(new URL(path, import.meta.url), "utf8");
const snapshot = (phase = null, room = {}, fields = {}) => ({
  room: { isLive: true, monitorPaused: false, ...room },
  recording: phase ? { phase, ...fields } : null,
});

for (const lang of ["zh-CN", "en-US"]) {
  const i18n = createInstance();
  const translation = JSON.parse(read("../src/i18n/" + lang + ".json"));
  await i18n.init({ lng: lang, resources: { [lang]: { translation } }, fallbackLng: false });
  const t = i18n.t.bind(i18n);
  const m = translation.monitor;

  test(lang + " · monitor rows only flag gaps, preferring confirmed duration over possible loss", () => {
    const quiet = [
      undefined, null, {},
      { changes: [{ reason: "line" }, { reason: "quality" }] },
      { interruptions: 1, recovered: 1, possibleGap: false },
      { pendingDelivery: true, retainedJoins: 1 },
    ];
    for (const report of quiet) assert.equal(recordingGapStatus(t, report), null);
    for (const confirmedGapMs of [null, 0, -1, NaN, Infinity, "4000"]) {
      assert.equal(recordingGapStatus(t, { confirmedGapMs }), null);
      assert.deepEqual(recordingGapStatus(t, { possibleGap: true, confirmedGapMs }), {
        label: m.possibleGap,
        detail: translation.recordingReport.possibleGapDetail,
      });
    }
    for (const possibleGap of [true, false]) {
      assert.deepEqual(recordingGapStatus(t, { possibleGap, confirmedGapMs: 4300 }), {
        label: m.confirmedGap,
        detail: t("recordingReport.confirmedGap", { seconds: "4.3" }),
      });
    }
  });

  test(lang + " · paused monitoring and an ongoing recording remain independent", () => {
    assert.deepEqual(liveStatus(t, snapshot()), { label: m.statusLive, tone: "live" });
    assert.deepEqual(liveStatus(t, snapshot(null, { isLive: false })), { label: m.statusOffline, tone: "neutral" });
    for (const isLive of [true, false]) {
      const paused = snapshot("recording", { monitorPaused: true, isLive });
      assert.deepEqual(liveStatus(t, paused), {
        label: m.statusPaused,
        tone: "neutral",
        detail: m.pausedRecordingHint,
      });
      assert.deepEqual(recordingStatus(t, paused), { label: m.statusRecording, tone: "recording" });
    }
    assert.equal(liveStatus(t, snapshot(null, { monitorPaused: true })).detail, undefined);
  });

  test(lang + " · current phases override previous failures, waits use one complete explanation", () => {
    const history = { lastSessionStatus: "failed", lastSessionReason: "disk_full" };
    for (const phase of ["starting", "recording", "reconnecting", "finalizing"]) {
      const status = recordingStatus(t, snapshot(phase, history));
      assert.equal(status.label, m.phase[phase]);
      const run = { state: phase === "finalizing" ? phase : "recording", stage: phase };
      assert.deepEqual(runStatus(t, run, snapshot(phase).recording), status);
      if (phase === "starting" || phase === "finalizing") {
        assert.deepEqual(recordingStatus(t, { ...snapshot(null, history), recordingTransition: phase }), status);
        assert.deepEqual(runStatus(t, run, null), status);
        assert.equal(recordingStatus(t, { ...snapshot("recording"), recordingTransition: phase }).tone, "recording");
      }
      assert.equal(status.previous, undefined);
      assert.equal(status.tone, phase === "reconnecting" ? "warning" : phase === "recording" ? "recording" : "processing");
    }
    for (const [phase, fields, repair] of [
      ["waiting_network", {}, false],
      ["waiting_repair", {}, true],
      ["waiting_repair", { deadlineMs: 1234 }, true],
      ["waiting", { waitingReason: "proxy_config" }, true],
      ["waiting", { waitingReason: "proxy_unavailable" }, false],
      ["reconnecting", { waitingReason: "proxy_restricted", deadlineMs: 1234 }, true],
      ["reconnecting", { deadlineMs: 0 }, false],
    ]) {
      const view = snapshot(phase, history, fields);
      const active = runStatus(t, { state: "recording", stage: "recording" }, view.recording);
      assert.deepEqual(active, recordingStatus(t, view));
      assert.equal(active.detail.includes(active.label), false);
      assert.equal(recordingWaitKind(view.recording), repair ? "repair" : "network");
      assert.deepEqual(recordingStatus(t, view), {
        label: repair ? m.waitingRepair : m.waitingNetwork,
        detail: repair ? m.waitingReasonRepair : m.waitingReasonNetwork,
        tone: "warning",
      });
    }
  });

  test(lang + " · history and clips use the same terminal states", () => {
    for (const [state, tone] of Object.entries({
      failed: "recording", cancelled: "neutral", queued: "warning", partial: "warning",
      running: "processing", finished: "live", done: "live", interrupted: "warning", aborted: "warning",
    })) {
      const status = taskStatus(t, state);
      assert.equal(status.tone, tone);
      assert.deepEqual(runStatus(t, { state }, null), status);
    }
  });

  test(lang + " · an idle room keeps the last result and title rule independent", () => {
    for (const lastSessionStatus of ["failed", "aborted", "interrupted"]) {
      for (const lastSessionReason of ["disk_full", "disk_lost", "error", null, "unknown_reason"]) {
        const view = snapshot(null, { lastSessionStatus, lastSessionReason });
        view.titleState = "excluded";
        const status = recordingStatus(t, view);
        const disk = lastSessionReason?.startsWith("disk_");
        const result = m.status[lastSessionStatus];
        assert.equal(status.label, m.statusIdle);
        assert.equal(status.tone, "warning");
        assert.equal(status.previous, m.previousStatus.replace("{{status}}", disk ? m.reason[lastSessionReason] : result));
        assert.equal(status.detail, [m.lastResult, result, m.reason[lastSessionReason]].filter(Boolean).join(" · "));
      }
    }
    for (const lastSessionStatus of ["finished", null]) {
      assert.deepEqual(recordingStatus(t, snapshot(null, { lastSessionStatus })), { label: m.statusIdle, tone: "neutral" });
    }
  });
}

test("status columns share a label with the drawer, wrap secondary text and have no badges", () => {
  const page = read("../src/features/monitor/MonitorPage.tsx");
  const shared = read("../src/features/recording/RecordingStatus.tsx");
  const label = shared.slice(shared.indexOf("function StatusLabel("), shared.indexOf("function WaitingRemaining("));
  const cells = page.slice(page.indexOf('<div className="col-span-2 grid'), page.indexOf('<span className="truncate text-body text-ink-soft">{t("platformName." + room.platform)}'));
  assert.doesNotMatch(label + cells, /STATUS_DOT|rounded-full|pl-3/);
  assert.match(label, /STATUS_TEXT\[status\.tone\]/);
  assert.match(label, /status\.label/);
  assert.match(cells, /liveStatus\(t, view\)/);
  assert.match(cells, /recordStatus\.previous/);
  assert.match(cells, /title=\{gap\.detail\}/);
  assert.match(cells, /isRecording \|\| recordStatus\.previous \? gap\.label : t\("monitor\.previousStatus"/);
  assert.match(cells, /titleState\.short/);
  assert.match(cells, /className="col-span-2 grid items-center"/);
  assert.equal((cells.match(/<StatusLabel /g) ?? []).length, 2);
  assert.match(page, /<StatusLabel status=\{panelStatus\}/);
  assert.doesNotMatch(label + cells, /StatusBadge|truncate|line-clamp|whitespace-nowrap|overflow-hidden/);
});

test("monitor distinguishes live start, recording start, last recording and missing times", () => {
  const room = { isLive: true, monitorPaused: false, startedAt: 500 };
  const recording = { startedAt: 620 };
  const last = { startedAt: 100 };
  const current = { key: "monitor.timeLiveStart", seconds: 500 };
  const fallback = { key: "monitor.timeRecordingStart", seconds: 620 };
  const previous = { key: "monitor.timeLastStart", seconds: 100 };
  assert.deepEqual(roomTimeLabel(room, recording, last), current);
  assert.deepEqual(roomTimeLabel(room, null, undefined), current);
  assert.deepEqual(roomTimeLabel(room, null, last), previous);
  for (const patch of [{ startedAt: 0 }, { startedAt: null }, { isLive: false }, { monitorPaused: true }]) {
    const unavailable = { ...room, ...patch };
    assert.deepEqual(roomTimeLabel(unavailable, recording, last), fallback);
    assert.deepEqual(roomTimeLabel(unavailable, null, last), previous);
    assert.equal(roomTimeLabel(unavailable, null, undefined), null);
  }
  assert.equal(roomTimeLabel({ ...room, startedAt: null }, { startedAt: 0 }, last), null);
});

test("monitor shows a separate wait label and an unprefixed countdown only in the time column", () => {
  const page = read("../src/features/monitor/MonitorPage.tsx");
  const wait = read("../src/features/recording/RecordingStatus.tsx");
  assert.match(page, /<WaitingRemaining deadlineMs=\{view\.recording\.deadlineMs\} layout="row"/);
  assert.match(page, /<WaitingRemaining deadlineMs=\{recording\.deadlineMs\} layout="inline"/);
  assert.match(wait, /<span>\{t\("monitor\.timeWaitRemaining"\)\}<\/span>\s*<span className="text-warn">\{time\}<\/span>/);
  for (const [lang, label] of [["zh-CN", "剩余等待时间"], ["en-US", "Wait time left"]]) {
    const { monitor } = JSON.parse(read("../src/i18n/" + lang + ".json"));
    assert.equal(monitor.timeWaitRemaining, label);
    assert.match(monitor.waitingRemaining, /\{\{time\}\}/);
  }
});

test("quality and resolution stay independent, including labels with separators and unknown sizes", () => {
  for (const lang of ["zh-CN", "en-US"]) {
    const bundle = JSON.parse(read("../src/i18n/" + lang + ".json"));
    const t = (key, fields) => key === "mediaSpec.pair"
      ? fields.quality + " · " + fields.resolution
      : bundle.mediaSpec[key.split(".")[1]];
    const spec = { quality: "1080P 蓝光 · FLV · H.264", videoWidth: 1920, videoHeight: 1080 };
    const localizeQuality = name => lang === "zh-CN" ? name : "1080P HD";
    const lines = recordingSpecLines(spec, t, { localizeQuality });
    assert.deepEqual(lines, { quality: localizeQuality("1080P 蓝光"), resolution: "1920 × 1080" });
    assert.equal(formatMediaSpec(spec, t, { localizeQuality }), lines.quality + " · " + lines.resolution);
    assert.equal(recordingSpecLines({ quality: "蓝光 · 60帧 · FLV" }, t).quality, "蓝光 · 60帧");
    assert.deepEqual(recordingSpecLines({ videoWidth: 1920 }, t), {
      quality: bundle.mediaSpec.qualityPending,
      resolution: bundle.mediaSpec.resolutionPending,
    });
    assert.equal(formatMediaSpec({ ...spec, specsMixed: true }, t), bundle.mediaSpec.mixed);
  }
  const page = read("../src/features/monitor/MonitorPage.tsx");
  assert.match(page, /rowSpec\?\.quality \?\? rowSpecLabel \?\? rowTargetQuality/);
  assert.match(page, /whitespace-nowrap[^>]*>\{rowSpec\.resolution\}/);
  assert.match(page, /monitor\.timeRecorded.*monitor\.timeLastDuration/);
});

test("only the active recording session may decorate a task or expose its stop control", () => {
  const recording = { roomId: "r", taskId: "first", sessionId: "second" };
  const views = { r: { recording } };
  const run = { id: "session:first", room: { id: "r" }, state: "recording", stage: "recording", tasks: [] };
  assert.equal(recordingForRun(run, views), recording);
  assert.equal(recordingForRun({ ...run, stage: "starting" }, views), null);
  assert.equal(recordingForRun({ ...run, state: "finalizing" }, views), null);
  assert.equal(recordingForRun({ ...run, id: "session:other" }, views), null);
  for (const sessionId of ["first", "second", "other"]) {
    const expected = sessionId === "second" ? recording : null;
    assert.equal(recordingForRun({ ...run, clips: [{ sessionId, active: true }] }, views), expected);
    assert.equal(recordingForRun({ ...run, tasks: [{ kind: "record", state: "running", sessionId }] }, views), expected);
  }
});

test("live seconds, completed durations and timestamps use a common format", () => {
  assert.equal(clockMs(2429700), "40:29");
  assert.equal(recordedClock(2429700), "40:30");
  assert.equal(clockMs(187200), "03:07");
  assert.equal(clockMs(0), "00:00");
  assert.equal(clockMs(3601100), "1:00:01");
  assert.equal(datetime(new Date(2026, 10, 6, 0, 2, 28).getTime() / 1000), "2026-11-06 00:02:28");
  assert.equal(datetime(null), "—");
});

test("monitor separates the local date and start time without losing seconds or showing a spurious date", () => {
  for (const [seconds, date, time] of [
    [new Date(2026, 11, 31, 23, 59, 59).getTime() / 1000, "2026-12-31", "23:59:59"],
    [new Date(2027, 0, 1, 0, 0, 0).getTime() / 1000, "2027-01-01", "00:00:00"],
  ]) {
    assert.deepEqual(dateTimeParts(seconds), { date, time });
    assert.equal(datetime(seconds), date + " " + time);
  }
  for (const missing of [undefined, null, 0, NaN, Infinity]) {
    assert.equal(dateTimeParts(missing), null);
    assert.equal(datetime(missing), "—");
  }
});

test("task list, drawer, clips and history share status text and keep the stage rail", () => {
  const tasks = read("../src/features/tasks/TasksPage.tsx");
  const taskList = read("../src/features/tasks/TaskList.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const presentation = read("../src/features/tasks/TaskPresentation.tsx");
  const detail = read("../src/features/tasks/TaskDetailDrawer.tsx");
  const combined = [tasks, taskList, rows, presentation, detail].join("\n");
  assert.doesNotMatch(combined, /<Chip[^>]*dot|stateTone\(|recordingPhaseLabel/);
  assert.match(detail, /clipDisplay\.active \? status : taskStatus/);
  assert.match(detail, /<StageRail /);
  assert.match(presentation, /recordingSpecLines\(/);
  assert.match(rows, /recording \? clockMs\(durationMs\) : formatDuration\(durationMs\)/);
  assert.match(rows, /roomTimeLabel\(view\.room, recording, undefined\)/);
  // 历史列表改为原生网格 + 虚拟滚动：保留上下占位行（按行高与总行数计算），不再使用旧表格 colSpan。
  assert.match(taskList, /style=\{\{ height: historyStart \* historyRowHeight \}\}/);
  assert.match(taskList, /style=\{\{ height: \(historyTotal - historyEnd\) \* historyRowHeight \}\}/);
});

test("a new start never inherits the previous recording's dimensions or report", () => {
  const view = { ...snapshot(null, {
    lastSessionId: "old", lastSessionQuality: "2K", lastSessionVideoWidth: 2560, lastSessionVideoHeight: 1440,
  }), recordingTransition: "starting" };
  assert.deepEqual(resolveRoomMediaSpec(view).spec, { mediaKind: "recording" });
  assert.equal(monitorReportIdForView(view), null);
  view.recordingTransition = "finalizing";
  assert.equal(resolveRoomMediaSpec(view).spec.videoWidth, 2560);
  assert.equal(monitorReportIdForView(view), "old");
});
