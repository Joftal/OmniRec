import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { createInstance } from "i18next";
import {
  formatActualLineLabel,
  formatLineOptionLabels,
  resolveRoomMediaSpec,
} from "../src/features/monitor/roomMediaSpec.ts";
import {
  HIGHEST_QUALITY_QN,
  lineChoiceValue,
  lineEstimateHasDetails,
  resolveQualityLabel,
  usableQualityName,
  withSingleHighestQualityOption,
} from "../src/features/monitor/streamChoiceText.ts";
import {
  formatRunDiagnostics,
  formatTaskDetailText,
  resolveRunMediaSpec,
} from "../src/features/tasks/mergePresentation.ts";
import {
  formatMediaSpec,
  qualityIdentityKey,
  stripQualityMediaSuffix,
} from "../src/features/recording/mediaSpecCore.ts";
import {
  formatRecordingReport,
  safeLineName,
} from "../src/features/recording/recordingReport.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zhJson = JSON.parse(read("../src/i18n/zh-CN.json"));
const enJson = JSON.parse(read("../src/i18n/en-US.json"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

function lookup(bundle, key) {
  return key
    .split(".")
    .reduce((value, part) => (value == null ? undefined : value[part]), bundle);
}

async function translator(lang) {
  const translation = lang === "en-US" ? enJson : zhJson;
  const instance = createInstance();
  await instance.init({ lng: lang, resources: { [lang]: { translation } } });
  return (key, params) => (params ? instance.t(key, params) : instance.t(key));
}

// platformText.ts 引用 i18n 单例；与 platform-text.test.mjs 一样使用可切换语言的内存桩，
// 这样任务/报告用例直接验证真实的中英文档名译文。
const i18nStub =
  "data:text/javascript;base64," +
  Buffer.from(
    `
export default {
  get resolvedLanguage() { return globalThis.__monitorTasks306I18n.lang; },
  get language() { return globalThis.__monitorTasks306I18n.lang; },
  t(key) { return globalThis.__monitorTasks306I18n.translate(key); },
};
`,
  ).toString("base64");

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "../i18n" && context.parentURL?.includes("/src/lib/platformText.ts")) {
      return { url: i18nStub, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});

globalThis.__monitorTasks306I18n = {
  lang: "zh-CN",
  translate: (key) => lookup(zhJson, key) ?? key,
};

let platformText;
async function loadPlatformText() {
  if (!platformText) {
    platformText = await import("../src/lib/platformText.ts?monitor-tasks-306-test=1");
  }
  return platformText;
}

async function withLang(lang, fn) {
  const mod = await loadPlatformText();
  const savedLang = globalThis.__monitorTasks306I18n.lang;
  const savedTranslate = globalThis.__monitorTasks306I18n.translate;
  const bundle = lang === "en-US" ? enJson : zhJson;
  globalThis.__monitorTasks306I18n.lang = lang;
  globalThis.__monitorTasks306I18n.translate = (key) => lookup(bundle, key) ?? key;
  try {
    return await fn(mod);
  } finally {
    globalThis.__monitorTasks306I18n.lang = savedLang;
    globalThis.__monitorTasks306I18n.translate = savedTranslate;
  }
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
    ...overrides,
  };
}

function makeRecording(overrides = {}) {
  return {
    roomId: "room-1",
    sessionId: "sess-live-1",
    filePath: "/tmp/live.flv",
    startedAt: 2000,
    quality: "1080P 高码率（高帧率）",
    line: "腾讯云",
    codec: "h264",
    sourceFormat: "flv",
    videoWidth: 1920,
    videoHeight: 1080,
    targetQn: 25000,
    targetQuality: "2K 原画（高帧率）",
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
      platform: "bilibili",
      roomKey: "1001",
      hostName: "主播A",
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
    quality: "1080P 高码率（高帧率）",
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

test("306 monitor quality names use room-scoped catalogs and neutral pending instead of fixed platform tables", () => {
  const source = read("../src/features/monitor/streamChoiceText.ts");
  assert.doesNotMatch(source, /PLATFORM_QUALITY_NAMES|platformQualityName/);
  assert.doesNotMatch(source, /25000|25_000|100000|100_000/);
  assert.doesNotMatch(source, /\b250:\s*"/);

  assert.equal(usableQualityName("#250"), null);
  assert.equal(usableQualityName(""), null);
  assert.equal(usableQualityName("画质待确认"), null);
  assert.equal(usableQualityName("画质 hd"), null);
  assert.equal(usableQualityName("画质 FULL_HD1"), null);
  assert.equal(usableQualityName("2K 原画（高帧率）"), "2K 原画（高帧率）");

  // 当前场次清单优先于旧目标名；同房间/同平台/同 qn 才可信。
  assert.deepEqual(
    resolveQualityLabel({
      roomId: "bili-room",
      platform: "bilibili",
      qn: 25000,
      mode: "record",
      loaded: { roomId: "bili-room", platform: "bilibili", qn: 25000, label: "2K 原画（高帧率）" },
      target: { roomId: "bili-room", platform: "bilibili", qn: 25000, label: "原画真彩" },
    }),
    { kind: "label", label: "2K 原画（高帧率）", source: "loaded" },
  );
  assert.deepEqual(
    resolveQualityLabel({
      roomId: "douyin-room",
      platform: "douyin",
      qn: 250,
      mode: "record",
      target: { roomId: "douyin-room", platform: "douyin", qn: 250, label: "蓝光" },
    }),
    { kind: "label", label: "蓝光", source: "target" },
  );
  assert.deepEqual(
    resolveQualityLabel({
      roomId: "douyin-room",
      platform: "douyin",
      qn: 250,
      mode: "record",
      loaded: { roomId: "other-room", platform: "douyin", qn: 250, label: "蓝光" },
    }),
    { kind: "pending", source: "pending" },
  );
  assert.deepEqual(
    resolveQualityLabel({
      roomId: "douyin-room",
      platform: "douyin",
      qn: 250,
      mode: "record",
      loaded: { roomId: "douyin-room", platform: "huya", qn: 250, label: "蓝光" },
    }),
    { kind: "pending", source: "pending" },
  );
  for (const [platform, qn] of [
    ["bilibili", 25_000],
    ["bilibili", 15_000],
    ["douyin", 250],
    ["douyin", 400],
    ["huya", 100_000],
    ["huya", 104_000],
    ["douyu", 400],
    ["douyu", 401],
  ]) {
    assert.deepEqual(
      resolveQualityLabel({ roomId: "r", platform, qn, mode: "record" }),
      { kind: "pending", source: "pending" },
      `${platform}:${qn}`,
    );
  }

  // 自动/跟随全局/最高可用哨兵语义保持不变，不能被 catalogs 或通用档名覆盖。
  assert.deepEqual(
    resolveQualityLabel({ roomId: "r", platform: "bilibili", qn: 0, mode: "record" }),
    { kind: "auto", key: "monitor.qn.0", source: "auto" },
  );
  assert.deepEqual(
    resolveQualityLabel({ roomId: "r", platform: "bilibili", qn: 0, mode: "view" }),
    { kind: "auto", key: "watch.qn.auto", source: "auto" },
  );
  assert.deepEqual(
    resolveQualityLabel({
      roomId: "r",
      platform: "bilibili",
      qn: 40000,
      mode: "record",
      loaded: { roomId: "r", platform: "bilibili", qn: 40000, label: "原画" },
    }),
    { kind: "highest", key: "monitor.qn.40000", source: "highest" },
  );
  assert.deepEqual(
    resolveQualityLabel({ roomId: "r", platform: "bilibili", qn: 40000, mode: "view" }),
    { kind: "highest", key: "watch.qn.40000", source: "highest" },
  );
});

test("306 monitor uses shared codec support, neutral pending, disabled stale tiers, and redacted numbered lines", async () => {
  const tZh = await translator("zh-CN");
  const tEn = await translator("en-US");
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  const streamChoice = read("../src/features/monitor/streamChoiceText.ts");

  // 监控与观看共用同一能力规则，不按单一 codec 或静态档名判定。
  assert.match(monitor, /qualityCodecSupported\(quality, mode === "record"\)/);
  assert.match(monitor, /disabled: !quality\.available \|\| !supported/);
  assert.doesNotMatch(monitor, /videoCodecSupported|recordingCodecSupported/);
  assert.match(monitor, /quality\.unavailableReason === "permission"/);
  assert.match(monitor, /watch\.playback\.permission/);
  assert.match(monitor, /qualityPendingText\(\)/);
  assert.doesNotMatch(monitor, /platformQualityName|PLATFORM_QUALITY_NAMES|monitor\.customQuality/);
  assert.doesNotMatch(streamChoice, /250:\s*"超清"|100000/);

  // 自动/跟随全局/最高可用保留；内部 qn 值不变，已缺失的普通档位保留为禁用项。
  assert.match(monitor, /label: recording \? t\("monitor\.qn\.0"\) : t\("watch\.qn\.auto"\)/);
  assert.match(monitor, /value: String\(quality\.qn\)/);
  assert.doesNotMatch(monitor, /disabled: qn !== RECORD_FOLLOW_GLOBAL_QN/);
  assert.doesNotMatch(monitor, /if \(qn === 0\) return \[auto\];/);
  assert.match(monitor, /quality\.qn !== 0 && quality\.qn !== HIGHEST_QUALITY_QN/);
  assert.match(monitor, /withSingleHighestQualityOption\(pendingOptions, highest\)/);
  assert.match(monitor, /withSingleHighestQualityOption\(\[auto, \.\.\.options\], highest\)/);
  assert.match(
    monitor,
    /qualityLabelForQn\(platform, roomId, HIGHEST_QUALITY_QN, mode\)/,
  );
  assert.match(monitor, /disabled: true,/);
  assert.match(monitor, /lineEstimateHasDetails\(\{ labelQuality, codec, format \}\)/);
  assert.doesNotMatch(monitor, /if \(!labelQuality \|\| codec \|\| format\)/);
  assert.match(monitor, /roomSetQuality\(room\.id, \{ recordQn: Number\(next\) \}\)/);
  assert.match(monitor, /roomSetQuality\(room\.id, \{ viewQn: Number\(next\) \}\)/);

  // 最高可用始终只出现一次（加载中/失败/清单已载入/旧手选值均不冲突）。
  const highest = { value: String(HIGHEST_QUALITY_QN), label: "最高可用" };
  assert.deepEqual(
    withSingleHighestQualityOption(
      [
        { value: "0", label: "自动" },
        { value: String(HIGHEST_QUALITY_QN), label: "重复" },
        { value: "25000", label: "旧手选" },
      ],
      highest,
    ),
    [
      { value: "0", label: "自动" },
      { value: "25000", label: "旧手选" },
      highest,
    ],
  );
  assert.deepEqual(
    withSingleHighestQualityOption([{ value: "0", label: "跟随全局" }], highest),
    [{ value: "0", label: "跟随全局" }, highest],
  );

  // 线路估计只要档名/编码/格式任一存在就展示；全部缺失才回退能力待确认。
  assert.equal(lineEstimateHasDetails({ labelQuality: "高清" }), true);
  assert.equal(lineEstimateHasDetails({ labelQuality: null, codec: "h265" }), true);
  assert.equal(lineEstimateHasDetails({ labelQuality: null, format: "flv" }), true);
  assert.equal(lineEstimateHasDetails({ labelQuality: null, codec: "", format: "" }), false);
  assert.equal(lineEstimateHasDetails({}), false);

  // 线路显示走脱敏+编号助手，内部选择值仍为 lineId 优先/name 回落。
  assert.match(monitor, /formatLineOptionLabels\(/);
  assert.match(monitor, /lineChoiceValue as lineOptionValue/);
  assert.match(monitor, /value = lineOptionValue\(line\)/);
  assert.match(monitor, /value: savedRaw/);
  assert.equal(lineChoiceValue({ lineId: "cdn:abc", name: "腾讯云" }), "cdn:abc");
  assert.equal(lineChoiceValue({ lineId: null, name: "腾讯云" }), "腾讯云");

  const items = [
    { lineId: "cdn:1", name: "腾讯云" },
    { lineId: "cdn:2", name: "腾讯云" },
    { lineId: "cdn:3", name: "https://cdn.example.com/live.flv?token=secret" },
    { lineId: "cdn:4", name: "t11 FLV" },
    { lineId: "cdn:5", name: "line1" },
    { lineId: "cdn:6", name: "v26-web" },
    { lineId: "cdn:7", name: "线路A1" },
  ];
  const labels = formatLineOptionLabels(items, tZh, (value) => value);
  assert.deepEqual([...labels.keys()], items.map((item) => item.lineId));
  assert.equal(labels.get("cdn:1"), "腾讯云（第 1 条）");
  assert.equal(labels.get("cdn:2"), "腾讯云（第 2 条）");
  assert.equal(labels.get("cdn:3"), "线路 3");
  assert.equal(labels.get("cdn:4"), "线路 4");
  assert.equal(labels.get("cdn:5"), "线路 5");
  assert.equal(labels.get("cdn:6"), "线路 6");
  assert.equal(labels.get("cdn:7"), "线路A1");
  for (const label of labels.values()) {
    assert.doesNotMatch(label, /https?:|example\.com|token|t11|line1|v26-web|secret/i);
  }
  assert.equal(formatActualLineLabel("v26-web", tZh, (value) => value), "线路名称未知");
  assert.equal(formatActualLineLabel("line1", tEn, (value) => value), "Line name unavailable");
  assert.equal(formatActualLineLabel("腾讯云 FLV", tZh, (value) => value), "腾讯云");
  assert.equal(safeLineName("Line A"), "Line A");
  assert.equal(safeLineName("腾讯云 15"), "腾讯云 15");
  assert.equal(safeLineName("v26-web"), null);
  assert.equal(safeLineName("line1"), null);

  // 监控不靠名称差异推断降档/变化：只展示后端确认的 qualityState。
  assert.match(monitor, /qualityState === "lower"/);
  assert.doesNotMatch(monitor, /activeTargetQuality !== actualQuality/);
});

test("306 task detail and media specs localize full parenthesized quality labels in both locales", async () => {
  const tZh = await translator("zh-CN");
  const tEn = await translator("en-US");
  const zhQuality = (value) => value;
  const enDetails = [
    ["2K 原画（高帧率） · FLV · HEVC", "2K Original (High frame rate) · FLV · HEVC"],
    [
      "1080P 高码率（高帧率） · HLS/fMP4 · AV1",
      "1080P High bitrate (High frame rate) · HLS/fMP4 · AV1",
    ],
    ["蓝光30M（高帧率） · FLV · H.264", "Blu-ray 30M (High frame rate) · FLV · H.264"],
    [
      "2K 原画（高帧率 · HEVC） · FLV · HEVC",
      "2K Original (High frame rate · HEVC) · FLV · HEVC",
    ],
    ["原画真彩 · FLV · H.264", "Original · True color · FLV · H.264"],
  ];
  await withLang("zh-CN", async ({ qualityText }) => {
    for (const [detail] of enDetails) {
      assert.equal(
        formatTaskDetailText(
          { kind: "record", stage: "record", detail },
          tZh,
          { lang: "zh-CN", localizeQuality: (value) => qualityText(value) },
        ),
        detail,
      );
    }
    for (const repaired of [
      { quality: "2K 原画（高帧率） · FLV · HEVC", width: 2560, height: 1440, expected: "2K 原画（高帧率） · 2560 × 1440" },
      { quality: "1080P 高码率（高帧率） · FLV · H.264", width: 1920, height: 1080, expected: "1080P 高码率（高帧率） · 1920 × 1080" },
      { quality: "蓝光30M（高帧率） · FLV · H.264", width: 2560, height: 1440, expected: "蓝光30M（高帧率） · 2560 × 1440" },
    ]) {
      assert.equal(
        formatMediaSpec(
          { quality: repaired.quality, videoWidth: repaired.width, videoHeight: repaired.height },
          tZh,
          { localizeQuality: (value) => qualityText(value) },
        ),
        repaired.expected,
      );
    }
  });
  await withLang("en-US", async ({ qualityText }) => {
    for (const [detail, expected] of enDetails) {
      assert.equal(
        formatTaskDetailText(
          { kind: "record", stage: "record", detail },
          tEn,
          { lang: "en-US", localizeQuality: (value) => qualityText(value) },
        ),
        expected,
      );
      assert.doesNotMatch(expected, CJK);
    }
    assert.equal(
      formatTaskDetailText(
        { kind: "record", stage: "record", detail: "画质 hd · FLV · HEVC" },
        tEn,
        { lang: "en-US", localizeQuality: (value) => qualityText(value) },
      ),
      "Quality pending · FLV · HEVC",
    );
    for (const fault of ["蓝光20M 连接失败", "2K 原画（高帧率） 连接失败", "蓝光（失败）", "网络超时"]) {
      assert.equal(
        formatTaskDetailText(
          { kind: "record", stage: "record", state: "failed", detail: fault },
          tEn,
          { lang: "en-US", localizeQuality: (value) => qualityText(value) },
        ),
        fault,
      );
    }
    for (const spec of [
      { quality: "2K 原画（高帧率） · FLV · HEVC", width: 2560, height: 1440, expected: "2K Original (High frame rate) · 2560 × 1440" },
      { quality: "1080P 高码率（高帧率） · FLV · H.264", width: 1920, height: 1080, expected: "1080P High bitrate (High frame rate) · 1920 × 1080" },
      { quality: "蓝光30M（高帧率） · FLV · H.264", width: 2560, height: 1440, expected: "Blu-ray 30M (High frame rate) · 2560 × 1440" },
    ]) {
      const out = formatMediaSpec(
        { quality: spec.quality, videoWidth: spec.width, videoHeight: spec.height },
        tEn,
        { localizeQuality: (value) => qualityText(value) },
      );
      assert.equal(out, spec.expected);
      assert.doesNotMatch(out, CJK);
    }
  });
  assert.equal(zhQuality("原画"), "原画");
  assert.equal(stripQualityMediaSuffix("蓝光30M（高帧率） · FLV · H.264"), "蓝光30M（高帧率）");
});

test("306 task diagnostics keep actual spec and target quality separate outside the picture", async () => {
  const tEn = await translator("en-US");
  const run = makeRun({
    quality: "1080P 高码率（高帧率） · FLV · H.264",
    videoWidth: 1920,
    videoHeight: 1080,
  });
  const recording = makeRecording({
    quality: "1080P 高码率（高帧率）",
    videoWidth: 1920,
    videoHeight: 1080,
    targetQuality: "2K 原画（高帧率）",
    targetQn: 25000,
    line: "腾讯云 FLV",
    codec: "h265",
    sourceFormat: "flv",
  });
  await withLang("en-US", async ({ qualityText }) => {
    const diagnostics = formatRunDiagnostics(run, {
      formatTime: () => "—",
      formatDuration: (ms) => `${ms}ms`,
      formatSpec: (spec) =>
        formatMediaSpec(spec, tEn, { localizeQuality: (value) => qualityText(value) }),
      localizeQuality: (value) => qualityText(value),
      localizeLine: (value) => value,
      localizeCodec: (codec) => (codec === "h265" ? "H.265" : codec ?? ""),
      localizeFormat: (format) => (format ?? "").toUpperCase(),
      recording,
    });
    assert.match(diagnostics, /^quality: 1080P High bitrate \(High frame rate\)$/m);
    assert.match(diagnostics, /^spec: 1080P High bitrate \(High frame rate\) · 1920 × 1080$/m);
    assert.match(diagnostics, /^targetQuality: 2K Original \(High frame rate\)$/m);
    assert.match(diagnostics, /^line: 腾讯云$/m);
    assert.match(diagnostics, /^codec: H\.265$/m);
    assert.match(diagnostics, /^sourceFormat: FLV$/m);
  });
});

test("306 recording reports preserve quality delivery, use generic copy for indistinguishable names, and localize changes", async () => {
  const tZh = await translator("zh-CN");
  const tEn = await translator("en-US");
  const empty = {
    interruptions: 0,
    recovered: 0,
    possibleGap: false,
    confirmedGapMs: null,
    pendingDelivery: false,
    changes: [],
  };
  const change = (patch) => ({
    ...empty,
    changes: [
      {
        oldId: "old",
        newId: "new",
        delivery: "separate",
        reason: "quality",
        fromQuality: null,
        toQuality: null,
        fromFormat: null,
        toFormat: null,
        fromCodec: null,
        toCodec: null,
        fromLine: null,
        toLine: null,
        ...patch,
      },
    ],
  });
  const lines = (report, translate, options = {}) =>
    formatRecordingReport(report, translate, options).map((line) => line.text);

  await withLang("zh-CN", async ({ qualityText }) => {
    assert.deepEqual(
      lines(
        change({ fromQuality: "蓝光30M（高帧率）", toQuality: "2K 原画（高帧率）" }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["蓝光30M（高帧率） 已切换为2K 原画（高帧率），两段已分别保存。"],
    );
    // 后端以 reason=quality 表示真实档位变化；同档帧率标签更名即使展示名相近，
    // 同档比较无法区分时仍保留交付文案并使用通用说明。
    assert.deepEqual(
      lines(
        change({ fromQuality: "1080P 高码率", toQuality: "1080P 高码率（高帧率）" }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["录制画质已变化，两段已分别保存。"],
    );
    // 不同 qn 可能同名同尺寸：不能抹掉真实变化，也不能写同名 → 同名。
    assert.deepEqual(
      lines(
        change({ fromQuality: "超清", toQuality: "超清" }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["录制画质已变化，两段已分别保存。"],
    );
    assert.deepEqual(
      lines(
        change({
          fromQuality: "超清",
          toQuality: null,
          delivery: "joined",
        }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["录制画质已变化，已接回并保存为同一份录像。"],
    );
    assert.deepEqual(
      lines(
        change({
          oldId: "same-session",
          newId: "same-session",
          delivery: "continuing",
          fromQuality: "超清",
          toQuality: "超清",
        }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["录制画质已变化，已继续录制。"],
    );
    assert.deepEqual(
      lines(
        change({
          delivery: "pending",
          fromQuality: "超清",
          toQuality: "超清",
        }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["录制画质已变化，待一起保存。"],
    );
    assert.deepEqual(
      lines(
        change({
          reason: "format",
          fromQuality: "超清",
          toQuality: "高清",
          fromFormat: "flv",
          toFormat: "ts",
        }),
        tZh,
        { detail: true, localizeQuality: () => "同一译文" },
      ),
      [
        "来源由 FLV 切换为 TS，两段已分别保存。",
        "同时：画质已变化。",
      ],
    );
    assert.deepEqual(
      lines(
        change({
          reason: "line",
          fromQuality: "1080P 高码率（高帧率）",
          toQuality: "1080P 高码率",
          fromLine: "腾讯云",
          toLine: "华为云",
        }),
        tZh,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["线路由 腾讯云 切换为 华为云，画质未变，两段已分别保存。"],
    );
  });

  await withLang("en-US", async ({ qualityText }) => {
    const localized = lines(
      change({ fromQuality: "蓝光30M（高帧率）", toQuality: "2K 原画（高帧率）" }),
      tEn,
      { localizeQuality: (value) => qualityText(value) },
    );
    assert.deepEqual(localized, [
      "Switched from Blu-ray 30M (High frame rate) to 2K Original (High frame rate); both segments were saved separately.",
    ]);
    assert.doesNotMatch(localized.join(" "), CJK);

    assert.deepEqual(
      lines(
        change({ fromQuality: "1080P 高码率", toQuality: "1080P 高码率（高帧率）" }),
        tEn,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["Recording quality changed; both segments were saved separately."],
    );
    assert.deepEqual(
      lines(
        change({
          delivery: "joined",
          fromQuality: "超清",
          toQuality: "超清",
        }),
        tEn,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["Recording quality changed. Rejoined and saved as one recording."],
    );
    assert.deepEqual(
      lines(
        change({
          delivery: "separate",
          fromQuality: "超清",
          toQuality: "超清",
        }),
        tEn,
        { localizeQuality: (value) => qualityText(value) },
      ),
      ["Recording quality changed; both segments were saved separately."],
    );
    assert.deepEqual(
      lines(
        change({
          reason: "format",
          fromQuality: "超清",
          toQuality: "高清",
          fromFormat: "flv",
          toFormat: "ts",
        }),
        tEn,
        { detail: true, localizeQuality: () => "Same label" },
      ),
      [
        "Source changed from FLV to TS; both segments were saved separately.",
        "Also: quality changed.",
      ],
    );
    const lineOnly = lines(
      change({
        reason: "line",
        fromQuality: "1080P 高码率（高帧率）",
        toQuality: "1080P 高码率",
        fromLine: "腾讯云",
        toLine: "华为云",
      }),
      tEn,
      { localizeQuality: (value) => qualityText(value), localizeLine: (value) => value },
    );
    assert.deepEqual(lineOnly, [
      "Line changed from 腾讯云 to 华为云; quality unchanged. Both segments were saved separately.",
    ]);
    assert.doesNotMatch(lineOnly[0], /quality changed/i);
  });

  // 真实档次词变化仍然报告，且中英文不混用。
  await withLang("en-US", async ({ qualityText }) => {
    assert.match(
      lines(
        change({ fromQuality: "1080P 高码率（高帧率）", toQuality: "2K 原画（高帧率）" }),
        tEn,
        { localizeQuality: (value) => qualityText(value) },
      )[0],
      /Switched from 1080P High bitrate \(High frame rate\) to 2K Original \(High frame rate\)/,
    );
  });
});

test("306 same-tier label/tag updates do not mark live task specs mixed", () => {
  const clips = [
    {
      sessionId: "c1",
      clipIndex: 1,
      quality: "1080P 高码率 · FLV · H.264",
      videoWidth: 1920,
      videoHeight: 1080,
      status: "finished",
      active: false,
    },
    {
      sessionId: "c2",
      clipIndex: 2,
      quality: "1080P 高码率（高帧率）",
      videoWidth: 1920,
      videoHeight: 1080,
      status: "recording",
      active: true,
    },
  ];
  const same = resolveRunMediaSpec(
    makeRun({ clips }),
    makeRecording({ sessionId: "c2", quality: "1080P 高码率（高帧率）" }),
  );
  assert.equal(same?.specsMixed, false);
  assert.equal(same?.quality, "1080P 高码率（高帧率）");
  assert.equal(qualityIdentityKey("1080P 高码率"), qualityIdentityKey("1080P 高码率（高帧率）"));
  assert.notEqual(qualityIdentityKey("1080P 高码率"), qualityIdentityKey("1080P 蓝光"));
  assert.equal(qualityIdentityKey("蓝光30M"), qualityIdentityKey("蓝光30M（高帧率） · FLV"));
  assert.notEqual(qualityIdentityKey("蓝光30M"), qualityIdentityKey("蓝光20M"));
  // 仅帧率标签纳入同档去重；HDR/杜比/码率/编码等仍须区分。
  assert.equal(
    qualityIdentityKey("2K 原画（高帧率 · HEVC）"),
    qualityIdentityKey("2K 原画（HEVC）"),
  );
  assert.notEqual(qualityIdentityKey("4K（HDR）"), qualityIdentityKey("4K"));
  assert.notEqual(qualityIdentityKey("4K（HDR）"), qualityIdentityKey("4K（SDR）"));
  assert.notEqual(qualityIdentityKey("4K（HDR）"), qualityIdentityKey("4K（杜比）"));
  assert.notEqual(qualityIdentityKey("原画（杜比）"), qualityIdentityKey("原画"));
  assert.notEqual(qualityIdentityKey("蓝光（8M）"), qualityIdentityKey("蓝光（4M）"));
  assert.notEqual(qualityIdentityKey("蓝光（8M）"), qualityIdentityKey("蓝光"));
});

test("306 backend specsMixed=false is trusted over same-tier display renames when live values match active clip", () => {
  const oldClip = {
    sessionId: "c1",
    clipIndex: 1,
    quality: "原画 · FLV · H.264",
    videoWidth: 1920,
    videoHeight: 1080,
    status: "finished",
    active: false,
  };
  const liveClip = {
    sessionId: "c2",
    clipIndex: 2,
    quality: "1080P 高码率（高帧率）",
    videoWidth: 1920,
    videoHeight: 1080,
    status: "recording",
    active: true,
  };
  const run = makeRun({
    specsMixed: false,
    quality: "1080P 高码率（高帧率）",
    videoWidth: 1920,
    videoHeight: 1080,
    clips: [oldClip, liveClip],
  });
  const liveRecording = makeRecording({
    sessionId: "c2",
    quality: "1080P 高码率（高帧率）",
    videoWidth: 1920,
    videoHeight: 1080,
    targetQuality: "2K 原画（高帧率）",
    targetQn: 25000,
  });
  // 同档完全改名：旧段为“原画”，当前段为“1080P 高码率（高帧率）”，后端按真实 qn 判 false。
  const spec = resolveRunMediaSpec(run, liveRecording);
  assert.equal(spec?.specsMixed, false);
  assert.equal(spec?.quality, "1080P 高码率（高帧率）");
  assert.equal(spec?.videoWidth, 1920);
  assert.equal(spec?.videoHeight, 1080);
  assert.notEqual(spec?.quality, liveRecording.targetQuality);

  // 旧数据没有 specsMixed 字段时仍保持保守重算，不靠名称相同来抹平。
  const legacyUnknown = resolveRunMediaSpec({ ...run, specsMixed: undefined }, liveRecording);
  assert.equal(legacyUnknown?.specsMixed, true);
  const legacyNull = resolveRunMediaSpec({ ...run, specsMixed: null }, liveRecording);
  assert.equal(legacyNull?.specsMixed, true);

  // 录制实时值与对应 activeClip 不一致时不能借用 false，按保守规则重算。
  const mismatchedLiveClipRun = makeRun({
    specsMixed: false,
    clips: [oldClip, { ...liveClip, quality: "原画" }],
  });
  const mismatchedLive = resolveRunMediaSpec(
    mismatchedLiveClipRun,
    makeRecording({
      sessionId: "c2",
      quality: "1080P 高码率（高帧率）",
      videoWidth: 1920,
      videoHeight: 1080,
    }),
  );
  assert.equal(mismatchedLive?.specsMixed, true);

  // 已确认的实测尺寸差异仍保留：即使实时值与 activeClip 一致且后端字段为 false。
  const confirmedDimRun = makeRun({
    specsMixed: false,
    clips: [
      { ...oldClip, videoWidth: 1920, videoHeight: 1080 },
      { ...liveClip, quality: "超清", videoWidth: 1280, videoHeight: 720 },
    ],
  });
  const confirmedDim = resolveRunMediaSpec(
    confirmedDimRun,
    makeRecording({
      sessionId: "c2",
      quality: "超清",
      videoWidth: 1280,
      videoHeight: 720,
    }),
  );
  assert.equal(confirmedDim?.specsMixed, true);
  assert.equal(confirmedDim?.videoWidth, null);
  assert.equal(confirmedDim?.videoHeight, null);

  // 录制实时确认了与旧 activeClip 不同的尺寸时也继续判混合。
  const newerDimRun = makeRun({
    specsMixed: false,
    clips: [
      { ...oldClip, quality: "超清", videoWidth: 1920, videoHeight: 1080 },
      { ...liveClip, quality: "超清", videoWidth: 1920, videoHeight: 1080 },
    ],
  });
  const newerDim = resolveRunMediaSpec(
    newerDimRun,
    makeRecording({
      sessionId: "c2",
      quality: "超清",
      videoWidth: 1280,
      videoHeight: 720,
    }),
  );
  assert.equal(newerDim?.specsMixed, true);
});

test("306 old sessions and recordings keep their stored names without current-catalog rewrites", async () => {
  const tZh = await translator("zh-CN");
  const room = makeRoom({
    lastSessionId: "old-session",
    lastSessionStartedAt: 500,
    lastSessionQuality: "原画 2K60 · FLV · H.264",
    lastSessionVideoWidth: 2560,
    lastSessionVideoHeight: 1440,
    lastSessionSpecsMixed: false,
  });
  const resolved = resolveRoomMediaSpec({ room, recording: null });
  assert.equal(resolved.source, "last");
  assert.equal(resolved.spec?.quality, "原画 2K60 · FLV · H.264");
  assert.equal(
    formatMediaSpec(resolved.spec, tZh, { localizeQuality: (value) => value }),
    "原画 2K60 · 2560 × 1440",
  );

  const historicalRun = makeRun({
    id: "session:historical",
    state: "done",
    stage: "done",
    mediaKind: "recording",
    quality: "2K 原画（高帧率） · FLV · HEVC",
    videoWidth: 2560,
    videoHeight: 1440,
    clips: [],
  });
  const historicalSpec = resolveRunMediaSpec(historicalRun, null);
  assert.equal(historicalSpec?.quality, "2K 原画（高帧率） · FLV · HEVC");
  assert.equal(
    formatMediaSpec(historicalSpec, tZh, { localizeQuality: (value) => value }),
    "2K 原画（高帧率） · 2560 × 1440",
  );

  const tasksSource = [
    read("../src/features/tasks/TasksPage.tsx"),
    read("../src/features/tasks/TaskList.tsx"),
    read("../src/features/tasks/TaskListRows.tsx"),
    read("../src/features/tasks/TaskPresentation.tsx"),
  ].join("\n");
  assert.match(tasksSource, /stripQualityMediaSuffix\(raw\)/);
  assert.match(tasksSource, /resolveRunMediaSpec\(/);
  assert.match(tasksSource, /qualityPendingText\(\)/);
  assert.doesNotMatch(tasksSource, /platformQualityName/);
});
