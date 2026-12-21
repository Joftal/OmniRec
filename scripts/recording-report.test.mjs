import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import {
  applyReportResults,
  createRecordingReportBatcher,
  formatGapSeconds,
  formatRecordingReport,
  mergeReportResults,
  normalizeReportIds,
  reportIdForRun,
} from "../src/features/recording/recordingReport.ts";
import { mergeRetainedNotice } from "../src/features/media/mergeNotice.ts";
import { formatAppNotice, isAppNoticeAllowed } from "../src/lib/appNoticeFormat.ts";

const EMPTY_REPORT = {
  interruptions: 0,
  recovered: 0,
  possibleGap: false,
  confirmedGapMs: null,
  pendingDelivery: false,
  changes: [],
};

const CHANGE_DEFAULTS = {
  oldId: "old",
  newId: "new",
  delivery: "separate",
  reason: "format",
  fromQuality: null,
  toQuality: null,
  fromFormat: null,
  toFormat: null,
  fromCodec: null,
  toCodec: null,
  fromLine: null,
  toLine: null,
};

async function loadTranslator(lang) {
  const translation = JSON.parse(
    readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"),
  );
  const i18n = createInstance();
  await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
  return (key, params) => (params ? i18n.t(key, params) : i18n.t(key));
}

function texts(lines) {
  return lines.map((line) => line.text);
}

test("recording report never invents completeness without history", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  for (const t of [zh, en]) {
    assert.deepEqual(formatRecordingReport(null, t), []);
    assert.deepEqual(formatRecordingReport(undefined, t), []);
    assert.deepEqual(formatRecordingReport(EMPTY_REPORT, t), []);
    const text = texts(formatRecordingReport(EMPTY_REPORT, t)).join(" ");
    assert.ok(!/完整|complete|0 秒|0 seconds/i.test(text));
  }
});

test("recording report distinguishes interruption recovery, confirmed gap and suspects", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const recovered = {
    ...EMPTY_REPORT,
    interruptions: 2,
    recovered: 2,
  };
  assert.deepEqual(texts(formatRecordingReport(recovered, zh)), ["已中断 2 次，已恢复录制"]);
  assert.deepEqual(texts(formatRecordingReport(recovered, en)), [
    "Interrupted 2 times, recording resumed",
  ]);

  const partial = texts(
    formatRecordingReport({ ...EMPTY_REPORT, interruptions: 2, recovered: 1 }, zh),
  );
  assert.deepEqual(partial, ["已中断 2 次，已恢复 1 次"]);
  assert.deepEqual(
    texts(formatRecordingReport({ ...EMPTY_REPORT, interruptions: 1, recovered: 0 }, zh)),
    ["已中断 1 次"],
  );

  const gaps = formatRecordingReport(
    {
      ...EMPTY_REPORT,
      interruptions: 2,
      recovered: 2,
      possibleGap: true,
      confirmedGapMs: 4300,
      pendingDelivery: true,
    },
    zh,
    { detail: true },
  );
  assert.deepEqual(texts(gaps), [
    "录制期间中断 2 次，已恢复录制。",
    "部分内容可能缺失。",
    "已确认约 4.3 秒没有声音和画面。",
    "前段已安全落盘，将在停录或下次分段时一起保存",
  ]);
  assert.deepEqual(formatGapSeconds(4000), "4");
  assert.deepEqual(formatGapSeconds(4300), "4.3");
  assert.deepEqual(formatGapSeconds(50), "0.1");

  const enGaps = texts(formatRecordingReport({ ...EMPTY_REPORT, possibleGap: true }, en));
  assert.deepEqual(enGaps, ["Some content may be missing"]);
  const livePending = texts(
    formatRecordingReport({ ...EMPTY_REPORT, pendingDelivery: true }, en),
  );
  assert.match(livePending[0], /previous segment is safely saved/i);
  const noGap = texts(formatRecordingReport({ ...EMPTY_REPORT, interruptions: 1, recovered: 1 }, zh));
  assert.ok(!noGap.join(" ").includes("缺失"));
});

test("segment explanations use precise reason copy and neutral legacy fallback", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const change = (patch) => ({ ...EMPTY_REPORT, changes: [{ ...CHANGE_DEFAULTS, ...patch }] });
  const line = (report, t = zh, options) => texts(formatRecordingReport(report, t, options));

  assert.deepEqual(
    line(
      change({
        reason: "format",
        fromQuality: "超清",
        toQuality: "超清",
        fromFormat: "flv",
        toFormat: "ts",
      }),
    ),
    ["超清画质未变，来源由 FLV 切换为 TS，两段已分别保存。"],
  );
  assert.deepEqual(
    line(change({ reason: "quality", fromQuality: "原画 2K60", toQuality: "高清" })),
    ["原画 2K60 已切换为高清，两段已分别保存。"],
  );
  assert.deepEqual(
    line(change({ reason: "codec", fromCodec: "h264", toCodec: "h265" })),
    ["编码由 H.264 切换为 H.265，两段已分别保存。"],
  );
  assert.deepEqual(
    line(change({ reason: "line", fromLine: "腾讯云", toLine: "华为云" })),
    ["线路由 腾讯云 切换为 华为云，两段已分别保存。"],
  );
  assert.deepEqual(
    line(change({ reason: "unknown", fromFormat: "flv", toFormat: "ts" })),
    ["无法确认两段能安全拼接，已分别保存。"],
  );
  assert.deepEqual(
    line(change({ reason: "quality_upgrade", fromFormat: "flv", toFormat: "ts" })),
    ["录制参数变化或兼容性未确认，已分段。"],
  );

  const unknownEn = line(change({ reason: "unknown" }), en)[0];
  assert.match(unknownEn, /Cannot confirm that both segments can be joined safely/);
  assert.ok(!/danmaku|chat/i.test(unknownEn));

  const localized = line(
    change({ reason: "format", fromQuality: "超清", toQuality: "超清", fromFormat: "flv", toFormat: "ts" }),
    en,
    { localizeQuality: (value) => (value === "超清" ? "Ultra HD" : value) },
  )[0];
  assert.match(localized, /Quality unchanged \(Ultra HD\)/);

  const changedExtra = change({
    reason: "format",
    fromQuality: "超清",
    toQuality: "高清",
    fromFormat: "flv",
    toFormat: "ts",
  });
  assert.deepEqual(line(changedExtra), ["来源由 FLV 切换为 TS，两段已分别保存。"]);
  assert.deepEqual(line(changedExtra, zh, { detail: true }), [
    "来源由 FLV 切换为 TS，两段已分别保存。",
    "同时：画质由 超清 切换为 高清。",
  ]);
});

test("delivery pending, joined and unknown never claim separate or premature saving", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const change = (patch) => ({ ...EMPTY_REPORT, changes: [{ ...CHANGE_DEFAULTS, ...patch }] });
  const line = (report, t = zh) => texts(formatRecordingReport(report, t))[0];
  const formatPatch = {
    reason: "format",
    fromQuality: "超清",
    toQuality: "超清",
    fromFormat: "flv",
    toFormat: "ts",
  };

  const pending = line(change({ ...formatPatch, delivery: "pending" }));
  assert.equal(pending, "超清画质未变，来源由 FLV 切换为 TS，待一起保存。");
  assert.ok(!/已?分别保存|已保存/.test(pending));
  const pendingEn = line(change({ ...formatPatch, delivery: "pending" }), en);
  assert.equal(
    pendingEn,
    "Quality unchanged (超清); source changed from FLV to TS. Waiting to be saved together.",
  );
  assert.ok(!/saved separately|were saved/i.test(pendingEn));

  const joined = line(change({ ...formatPatch, delivery: "joined" }));
  assert.equal(joined, "超清画质未变，来源由 FLV 切换为 TS，已接回并保存为同一份录像。");
  assert.ok(!/分别|已分段/.test(joined));
  const joinedEn = line(change({ ...formatPatch, delivery: "joined" }), en);
  assert.equal(
    joinedEn,
    "Quality unchanged (超清); source changed from FLV to TS. Rejoined and saved as one recording.",
  );
  assert.ok(!/separately/i.test(joinedEn));

  for (const delivery of [undefined, null, "", "unknown-value"]) {
    const unknown = line(change({ ...formatPatch, delivery }));
    assert.equal(unknown, "超清画质未变，来源由 FLV 切换为 TS。");
    assert.ok(!/保存|分别|已分段/.test(unknown), unknown);
    const unknownEn = line(change({ ...formatPatch, delivery }), en);
    assert.equal(unknownEn, "Quality unchanged (超清); source changed from FLV to TS.");
    assert.ok(!/saved|separately|segments were/i.test(unknownEn), unknownEn);
  }

  // 原因文案本身保持准确，只改变交付状态说明。
  assert.equal(
    line(change({ reason: "quality", delivery: "pending", fromQuality: "原画 2K60", toQuality: "高清" })),
    "原画 2K60 已切换为高清，待一起保存。",
  );
  assert.equal(
    line(change({ reason: "codec", delivery: "joined", fromCodec: "h264", toCodec: "h265" })),
    "编码由 H.264 切换为 H.265，已接回并保存为同一份录像。",
  );
  assert.equal(
    line(change({ reason: "unknown", delivery: "pending" })),
    "无法确认两段能安全拼接，待一起保存。",
  );
  assert.equal(
    line(change({ reason: "unknown", delivery: undefined })),
    "无法确认两段能安全拼接。",
  );
  assert.equal(
    line(change({ reason: "quality_upgrade", delivery: "pending" })),
    "录制参数变化或兼容性未确认，待一起保存。",
  );
  assert.equal(
    line(change({ reason: "quality_upgrade", delivery: undefined })),
    "录制参数变化或兼容性未确认。",
  );
});

test("report batching, ID cleanup and stale key removal are safe", async () => {
  const reportA = { ...EMPTY_REPORT, interruptions: 1, recovered: 1 };
  const reportB = { ...EMPTY_REPORT, possibleGap: true };
  assert.deepEqual(normalizeReportIds([" a ", "", null, "a", "b"]), ["a", "b"]);

  const calls = [];
  const batcher = createRecordingReportBatcher(async (ids) => {
    calls.push(ids);
    return { a: reportA, b: reportB, ignored: reportA };
  });
  const [first, second] = await Promise.all([
    batcher.load(["a", "a"]),
    batcher.load(["b", "a"]),
  ]);
  assert.deepEqual(calls, [["a", "b"]]);
  assert.deepEqual(first, { a: reportA });
  assert.deepEqual(second, { a: reportA, b: reportB });

  assert.deepEqual(applyReportResults(["a", "b"], { a: reportA }), { a: reportA });
  assert.deepEqual(applyReportResults(["a"], { ignored: reportA }), {});

  // 局部刷新只替换受影响项；缺失 key 清除该项旧结果，不覆盖其他可见项。
  const refreshedB = { ...EMPTY_REPORT, interruptions: 2, recovered: 2 };
  assert.deepEqual(
    mergeReportResults({ a: reportA, b: reportB }, ["a", "b"], ["b"], { b: refreshedB }),
    { a: reportA, b: refreshedB },
  );
  assert.deepEqual(
    mergeReportResults({ a: reportA, b: reportB }, ["a", "b"], ["b"], {}),
    { a: reportA },
  );
  assert.deepEqual(
    mergeReportResults({ a: reportA, b: reportB }, ["a"], ["a"], { a: reportA }),
    { a: reportA },
  );
});

test("run report IDs prefer the active recording task and otherwise the session", () => {
  assert.equal(
    reportIdForRun(
      { id: "session:first", tasks: [{ kind: "record", sessionId: "older" }] },
      { taskId: "task-session", sessionId: "current" },
    ),
    "task-session",
  );
  assert.equal(
    reportIdForRun(
      { id: "session:first", tasks: [{ kind: "record", sessionId: "older" }] },
      { taskId: null, sessionId: "current" },
    ),
    "current",
  );
  assert.equal(
    reportIdForRun({
      id: "task:abc",
      tasks: [{ kind: "post", sessionId: "post-session" }, { kind: "record", sessionId: "rec-session" }],
    }),
    "rec-session",
  );
  assert.equal(reportIdForRun({ id: "task:abc", tasks: [] }), null);
});

test("merge preview and unknown overlap copy are precise in both locales", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  assert.equal(mergeRetainedNotice(0, zh), null);
  assert.equal(mergeRetainedNotice(1, zh), "另有 1 处交界无法核实，将完整保留。");
  assert.equal(mergeRetainedNotice(2, zh), "另有 2 处交界无法核实，将完整保留。");
  assert.equal(
    mergeRetainedNotice(1, en),
    "Another join could not be verified and will be kept in full.",
  );
  assert.equal(
    mergeRetainedNotice(2, en),
    "2 more joins could not be verified and will be kept in full.",
  );
  for (const t of [zh, en]) {
    const unsafe = t("media.overlapUnsafe", { prev: "1", next: "2" });
    assert.ok(!/弹幕|danmaku|chat/i.test(unsafe), unsafe);
  }
});

test("legacy quality_upgrade reason and notice stay neutral", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  for (const [lang, t] of [["zh-CN", zh], ["en-US", en]]) {
    const data = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"));
    assert.ok(!/画质|quality/i.test(data.monitor.reason.quality_upgrade));
    const notice = formatAppNotice({ kind: "quality_upgrade", hostName: "主播A" }, t);
    assert.equal(notice.toastType, "info");
    assert.ok(!/升级|upgrade/i.test(notice.title + notice.body), notice.title + notice.body);
    assert.ok(!notice.title.includes("notice."));
    assert.ok(!notice.body.includes("notice."));
  }
  assert.equal(
    isAppNoticeAllowed("quality_upgrade", { notifyEnabled: false, notifyError: true, notifyAuth: true }),
    false,
  );
  assert.equal(
    isAppNoticeAllowed("quality_upgrade", { notifyEnabled: true, notifyError: false, notifyAuth: false }),
    true,
  );
});

test("a retained join in a single recording warns about possible repetition", async () => {
  for (const [lang, pattern] of [["zh-CN", /2 处.*可能重复/], ["en-US", /2 transitions.*repeat/]]) {
    const t = await loadTranslator(lang);
    const lines = formatRecordingReport({ ...EMPTY_REPORT, retainedJoins: 2 }, t);
    assert.equal(lines.length, 1);
    assert.match(lines[0].text, pattern);
    assert.equal(lines[0].tone, "warn");
  }
});
