import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createInstance } from "i18next";
import { liveStatus, recordingStatus } from "../src/features/monitor/roomStatus.ts";
import { roomTimeLabel } from "../src/features/monitor/roomMediaSpec.ts";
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
      assert.equal(status.previous, undefined);
      assert.equal(status.tone, phase === "reconnecting" ? "warning" : "recording");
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
      assert.equal(recordingWaitKind(view.recording), repair ? "repair" : "network");
      assert.deepEqual(recordingStatus(t, view), {
        label: repair ? m.waitingRepair : m.waitingNetwork,
        detail: repair ? m.waitingReasonRepair : m.waitingReasonNetwork,
        tone: "warning",
      });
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
  const label = page.slice(page.indexOf("function StatusLabel("), page.indexOf("function SortHead("));
  const cells = page.slice(page.indexOf('<div className="col-span-2 grid'), page.indexOf('<span className="truncate text-body text-ink-soft">{t("platformName." + room.platform)}'));
  assert.doesNotMatch(label + cells, /STATUS_DOT|rounded-full|pl-3/);
  assert.match(label, /STATUS_TEXT\[status\.tone\]/);
  assert.match(label, /status\.label/);
  assert.match(cells, /liveStatus\(t, view\)/);
  assert.match(cells, /recordStatus\.previous/);
  assert.match(cells, /titleState\.short/);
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
  const wait = page.slice(page.indexOf("function WaitingRemaining("), page.indexOf("function RecordingUsageRows("));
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
