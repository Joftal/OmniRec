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
  const once = { ...EMPTY_REPORT, interruptions: 1 };
  assert.deepEqual(texts(formatRecordingReport(once, en)), ["Interrupted once"]);
  assert.deepEqual(texts(formatRecordingReport({ ...once, recovered: 1 }, en, { detail: true })), [
    "Recording resumed after one interruption.",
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

test("classified retained counts render on separate lines and retainedJoins shows only unclassified remainder", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");

  // 完整分类：总计 4 = 弹幕 1 + 重合 2 + 切点 1，不再输出泛化 retainedJoins。
  const full = formatRecordingReport(
    {
      ...EMPTY_REPORT,
      retainedJoins: 4,
      retainedChat: 1,
      retainedOverlap: 2,
      retainedCut: 1,
    },
    zh,
  );
  assert.deepEqual(
    full.map((line) => ({ kind: line.kind, tone: line.tone, text: line.text })),
    [
      {
        kind: "retained",
        tone: "info",
        text: "因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。",
      },
      {
        kind: "retained",
        tone: "warn",
        text: "2 处交界无法确认是否重复，已保留全部内容。",
      },
      {
        kind: "retained",
        tone: "warn",
        text: "1 处无法确认安全切点，已保留全部内容。",
      },
    ],
  );

  // 英文单复数与语义一致。
  const fullEn = texts(
    formatRecordingReport(
      {
        ...EMPTY_REPORT,
        retainedJoins: 6,
        retainedChat: 2,
        retainedOverlap: 1,
        retainedCut: 3,
      },
      en,
    ),
  );
  assert.deepEqual(fullEn, [
    "Kept 2 duplicate sections to preserve unique danmaku; playback may repeat.",
    "1 transition could not be confirmed as duplicate; all content was kept.",
    "3 transitions had no confirmed safe cut point; all content was kept.",
  ]);

  // 新旧混合：总计 5，已分类只有弹幕 1，余数 4 走未分类通用提示，不归因弹幕。
  const mixed = formatRecordingReport(
    {
      ...EMPTY_REPORT,
      retainedJoins: 5,
      retainedChat: 1,
      retainedOverlap: 0,
      retainedCut: 0,
    },
    zh,
  );
  assert.deepEqual(
    mixed.map((line) => [line.tone, line.text]),
    [
      ["info", "因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。"],
      ["warn", "有 4 处交界无法安全去重，已保留全部内容，回放时可能重复。"],
    ],
  );

  // 单条未分类余数英文单数；纯旧记录绝不夸大弹幕原因。
  const legacyOneEn = texts(formatRecordingReport({ ...EMPTY_REPORT, retainedJoins: 1 }, en));
  assert.deepEqual(legacyOneEn, [
    "Kept 1 transition in full because trimming was unsafe. Some content may repeat during playback.",
  ]);
  assert.ok(!/danmaku|chat/i.test(legacyOneEn[0]));

  // 全 0 分类但总数 > 0 时仍作为未分类处理。
  const zeroBreakdown = texts(
    formatRecordingReport(
      {
        ...EMPTY_REPORT,
        retainedJoins: 2,
        retainedChat: 0,
        retainedOverlap: 0,
        retainedCut: 0,
      },
      zh,
    ),
  );
  assert.deepEqual(zeroBreakdown, ["有 2 处交界无法安全去重，已保留全部内容，回放时可能重复。"]);
  assert.ok(!zeroBreakdown[0].includes("弹幕"));

  // 分类之和大于总计时不出现负数。
  const overflow = texts(
    formatRecordingReport({ ...EMPTY_REPORT, retainedJoins: 1, retainedChat: 2 }, zh),
  );
  assert.deepEqual(overflow, ["因保留独有弹幕，2 处重复内容未裁剪，回放时可能重复。"]);
});

test("same-session line changes cover delivery states, missing names, simultaneous quality/format changes, and redaction", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const sameChange = (patch) => ({
    ...EMPTY_REPORT,
    changes: [{ ...CHANGE_DEFAULTS, oldId: "s1", newId: "s1", reason: "line", ...patch }],
  });
  const linesOf = (report, t = zh, options) => texts(formatRecordingReport(report, t, options));

  // 同画质 + 换线 + continuing / pending / joined / separate / missing
  const baseLine = {
    fromQuality: "超清 · FLV · H.264",
    toQuality: "超清 · FLV · H.264",
    fromLine: "阿里云",
    toLine: "华为云",
  };
  const continuingZh = linesOf(sameChange({ ...baseLine, delivery: "continuing" }))[0];
  assert.equal(continuingZh, "线路由 阿里云 切换为 华为云，画质未变，已继续录制。");
  assert.ok(!/已保存|保存为|分别/.test(continuingZh));

  const pendingSameZh = linesOf(sameChange({ ...baseLine, delivery: "pending" }))[0];
  assert.equal(
    pendingSameZh,
    "线路由 阿里云 切换为 华为云，画质未变，正在收尾，等待确认保存为同一份录像。",
  );
  assert.ok(!/已保存|待一起保存/.test(pendingSameZh));

  const pendingCrossZh = linesOf({
    ...EMPTY_REPORT,
    changes: [{ ...CHANGE_DEFAULTS, reason: "line", ...baseLine, delivery: "pending" }],
  })[0];
  assert.equal(pendingCrossZh, "线路由 阿里云 切换为 华为云，画质未变，待一起保存。");

  assert.equal(
    linesOf(sameChange({ ...baseLine, delivery: "joined" }))[0],
    "线路由 阿里云 切换为 华为云，画质未变，已接回并保存为同一份录像。",
  );
  assert.equal(
    linesOf(sameChange({ ...baseLine, delivery: "separate" }))[0],
    "线路由 阿里云 切换为 华为云，画质未变，两段已分别保存。",
  );
  for (const delivery of [undefined, null, "", "unexpected"]) {
    const unknownZh = linesOf(sameChange({ ...baseLine, delivery }))[0];
    assert.equal(unknownZh, "线路由 阿里云 切换为 华为云，画质未变。");
    assert.ok(!/已保存|保存|分别/.test(unknownZh));
  }

  // 英文同会话 pending 与跨文件 pending 明确区分，未证明保存时绝不写 saved。
  const pendingSameEn = linesOf(sameChange({ ...baseLine, delivery: "pending" }), en)[0];
  assert.match(pendingSameEn, /Finalizing; waiting to confirm it is saved as one recording\./);
  assert.ok(!/Waiting to be saved together/i.test(pendingSameEn));
  const continuingEn = linesOf(sameChange({ ...baseLine, delivery: "continuing" }), en)[0];
  assert.match(continuingEn, /Recording continued\.$/);
  assert.ok(!/saved/i.test(continuingEn));

  // 跨文件若误传 continuing，不宣称继续录制或已保存。
  const crossContinuing = linesOf(
    {
      ...EMPTY_REPORT,
      changes: [{ ...CHANGE_DEFAULTS, reason: "line", ...baseLine, delivery: "continuing" }],
    },
    zh,
  )[0];
  assert.equal(crossContinuing, "线路由 阿里云 切换为 华为云，画质未变。");

  // 线路名称缺失或被脱敏过滤：不泄露 URL、域名（含混中文/全角点号）、IP、抖音 CDN 短标识、节点 ID、签名或虎牙原始代号。
  const unsafePairs = [
    ["https://cdn.example.com/live?wsSecret=abc", "http://node.test/s?auth_key=xyz"],
    ["pull-flv-l11.douyincdn.com", "gotcha05.bilivideo.com"],
    ["主线 d1--cn-gotcha09.bilivideo.com", "备线 d1--cn-gotcha10.bilivideo.com"],
    ["主线(example.com)", "主线（foo.cn）"],
    ["中文.com", "中文.net"],
    ["主线．cn", "备线．tv"],
    ["腾讯云 118.24.1.2", "主线（10.0.0.1）"],
    ["118.24.1.2", "10.0.0.1"],
    ["AL", "TX15"],
    ["cdn-node-01", "line_2"],
    ["主线（cdn-node-01）", "线路 tct-h5"],
    ["备用 scdncth5", "主线bilivideo"],
    ["a1b2c3d4e5f60708", "550e8400-e29b-41d4-a716-446655440000"],
    ["t26", "t96"],
    ["c13", "t6"],
    ["t26 FLV", "t96 FLV"],
    ["c13 HLS", "t5 FLV"],
    ["l11", "f5a"],
    ["c13v2", "t1"],
    ["主线 t26", "主线（c13）"],
    ["t26 FLV", "t26 HLS"],
    [null, null],
  ];
  for (const [fromLine, toLine] of unsafePairs) {
    const joinedMissing = linesOf(sameChange({ fromLine, toLine, delivery: "joined" }))[0];
    assert.equal(joinedMissing, "录制线路发生变化，录像已继续保存。", `${fromLine} -> ${toLine}`);
    assert.ok(!/https?:|douyincdn|bilivideo|example\.com|foo\.cn|中文\.|．cn|wsSecret|auth_key|pull-|cdn-|tct-h5|scdn|AL|TX15|118\.24|10\.0\.0|t26|t96|c13|l11|f5a|550e8400|a1b2c3d4/i.test(joinedMissing));

    const continuingMissing = linesOf(sameChange({ fromLine, toLine, delivery: "continuing" }))[0];
    assert.equal(continuingMissing, "录制线路发生变化，已继续录制。");
    assert.ok(!/保存/.test(continuingMissing));

    const unknownMissing = linesOf(sameChange({ fromLine, toLine, delivery: undefined }))[0];
    assert.equal(unknownMissing, "录制线路发生变化。");
    assert.ok(!/保存|分别/.test(unknownMissing));
  }

  // 平台确认的可读名称仍正常保留（含“腾讯云 15”、“线路 7”、“线路A1”、“Line A”）。
  assert.equal(
    linesOf(
      sameChange({
        fromQuality: "超清",
        toQuality: "超清",
        fromLine: "腾讯云 15",
        toLine: "线路 7",
        delivery: "joined",
      }),
    )[0],
    "线路由 腾讯云 15 切换为 线路 7，画质未变，已接回并保存为同一份录像。",
  );

  // 跨会话同时换画质/格式且名称被隐藏：依靠 lineChanged 布尔字段或原始差异仍提示线路变化。
  const crossQualityLineChanged = {
    ...EMPTY_REPORT,
    changes: [
      {
        ...CHANGE_DEFAULTS,
        reason: "quality",
        fromQuality: "蓝光",
        toQuality: "超清",
        fromLine: null,
        toLine: null,
        lineChanged: true,
      },
    ],
  };
  assert.deepEqual(linesOf(crossQualityLineChanged, zh, { detail: true }), [
    "蓝光 已切换为超清，两段已分别保存。",
    "同时：录制线路发生变化。",
  ]);
  assert.deepEqual(linesOf(crossQualityLineChanged, en, { detail: true }), [
    "Switched from 蓝光 to 超清; both segments were saved separately.",
    "Also: the recording line changed.",
  ]);
  const crossFormatUnchanged = {
    ...EMPTY_REPORT,
    changes: [
      {
        ...CHANGE_DEFAULTS,
        reason: "format",
        fromFormat: "flv",
        toFormat: "hls",
        fromLine: "t26 FLV",
        toLine: "t26 HLS",
        lineChanged: false,
      },
    ],
  };
  assert.deepEqual(linesOf(crossFormatUnchanged, zh, { detail: true }), [
    "来源由 FLV 切换为 HLS，两段已分别保存。",
  ]);
  const crossQualityRawDouyin = {
    ...EMPTY_REPORT,
    changes: [
      {
        ...CHANGE_DEFAULTS,
        reason: "quality",
        fromQuality: "蓝光",
        toQuality: "超清",
        fromLine: "t26 FLV",
        toLine: "t96 FLV",
      },
    ],
  };
  assert.deepEqual(linesOf(crossQualityRawDouyin, zh, { detail: true }), [
    "蓝光 已切换为超清，两段已分别保存。",
    "同时：录制线路发生变化。",
  ]);
  assert.ok(!linesOf(crossQualityRawDouyin, zh, { detail: true }).join(" ").match(/t26|t96/i));

  // 同时换线和升降档：摘要和详情都以画质为主，线路作补充（304 §5.3）。
  const lineAndQuality = sameChange({
    fromQuality: "蓝光 · FLV · H.264",
    toQuality: "超清 · HLS · H.264",
    fromFormat: "flv",
    toFormat: "hls",
    fromLine: "阿里云",
    toLine: "华为云",
    delivery: "separate",
  });
  assert.deepEqual(linesOf(lineAndQuality, zh), [
    "蓝光 已切换为超清，两段已分别保存。",
    "同时：线路由 阿里云 切换为 华为云。",
  ]);
  assert.deepEqual(linesOf(lineAndQuality, zh, { detail: true }), [
    "蓝光 已切换为超清，两段已分别保存。",
    "同时：线路由 阿里云 切换为 华为云；来源由 FLV 切换为 HLS。",
  ]);

  // 同时换线与升降档但线路名称缺失/被脱敏，且同会话仍在继续录制。
  const lineAndQualityMissing = sameChange({
    fromQuality: "蓝光",
    toQuality: "超清",
    fromLine: "https://cdn.example.com/a?token=secret",
    toLine: "华为云",
    delivery: "continuing",
  });
  assert.deepEqual(linesOf(lineAndQualityMissing, zh), [
    "蓝光 已切换为超清，已继续录制。",
    "同时：录制线路发生变化。",
  ]);
  assert.ok(!linesOf(lineAndQualityMissing, zh).join(" ").match(/保存|https?:|token|secret/));

  // 单侧线路名称缺失不输出“null → 华为云”。
  assert.equal(
    linesOf(sameChange({ fromLine: null, toLine: "华为云", delivery: "joined" }), zh)[0],
    "录制线路发生变化，录像已继续保存。",
  );

  // 同会话 pending 与顶层跨文件 pendingDelivery 同时存在时文案各自清晰区分。
  const bothPending = linesOf({
    ...EMPTY_REPORT,
    pendingDelivery: true,
    changes: [{ ...CHANGE_DEFAULTS, oldId: "s1", newId: "s1", reason: "line", ...baseLine, delivery: "pending" }],
  });
  assert.deepEqual(bothPending, [
    "前段已安全落盘，将在停录或下次分段时一起保存",
    "线路由 阿里云 切换为 华为云，画质未变，正在收尾，等待确认保存为同一份录像。",
  ]);

  // 同画质、同会话换线且来源格式变化：详情中补充格式变化，摘要保持紧凑。
  const lineAndFormat = sameChange({
    fromQuality: "超清 · FLV · H.264",
    toQuality: "超清 · HLS · H.264",
    fromFormat: "flv",
    toFormat: "hls",
    fromLine: "腾讯云",
    toLine: "华为云",
    delivery: "joined",
  });
  assert.deepEqual(linesOf(lineAndFormat, zh), [
    "线路由 腾讯云 切换为 华为云，画质未变，已接回并保存为同一份录像。",
  ]);
  assert.deepEqual(linesOf(lineAndFormat, zh, { detail: true }), [
    "线路由 腾讯云 切换为 华为云，画质未变，已接回并保存为同一份录像。",
    "同时：来源由 FLV 切换为 HLS。",
  ]);

  // 无障碍与深浅色规范静态核对。
  const noticeSource = readFileSync(
    new URL("../src/features/recording/RecordingReportNotice.tsx", import.meta.url),
    "utf8",
  );
  assert.match(noticeSource, /role="status"/);
  assert.match(noticeSource, /text-player-warning/);
  assert.match(noticeSource, /text-warn/);
  assert.match(noticeSource, /text-accent-text/);
  assert.match(noticeSource, /showDots\?: boolean;/);
  assert.match(noticeSource, /showDots = true/);
  assert.match(noticeSource, /showDots \? lineDotClassName\(line, dark\) : null/);
  assert.doesNotMatch(noticeSource, /text-rec|text-player-danger|role="alert"/);
});
