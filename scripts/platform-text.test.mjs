import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";

const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

function lookup(bundle, key) {
  return key
    .split(".")
    .reduce((value, part) => (value == null ? undefined : value[part]), bundle);
}

function runtime(lang) {
  const bundle = lang.startsWith("en") ? en : zh;
  return {
    english: lang.startsWith("en"),
    translate: (key) => lookup(bundle, key) ?? key,
  };
}

// platformText.ts 引用 i18n 单例；单测用可切换语言的内存桩替代，纯函数本体另行直接测试。
const i18nStub =
  "data:text/javascript;base64," +
  Buffer.from(
    `
export default {
  get resolvedLanguage() { return globalThis.__platformTextI18n.lang; },
  get language() { return globalThis.__platformTextI18n.lang; },
  t(key) { return globalThis.__platformTextI18n.translate(key); },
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

globalThis.__platformTextI18n = {
  lang: "zh-CN",
  translate: (key) => lookup(zh, key) ?? key,
};

let platformText;
async function loadPlatformText() {
  if (!platformText) {
    platformText = await import("../src/lib/platformText.ts?platform-text-test=1");
  }
  return platformText;
}

async function withLang(lang, fn) {
  const mod = await loadPlatformText();
  const savedLang = globalThis.__platformTextI18n.lang;
  const savedTranslate = globalThis.__platformTextI18n.translate;
  const bundle = lang.startsWith("en") ? en : zh;
  globalThis.__platformTextI18n.lang = lang;
  globalThis.__platformTextI18n.translate = (key) => lookup(bundle, key) ?? key;
  try {
    return await fn(mod);
  } finally {
    globalThis.__platformTextI18n.lang = savedLang;
    globalThis.__platformTextI18n.translate = savedTranslate;
  }
}

const PLACEHOLDER_RE = /\{\{\s*([A-Za-z0-9_]+)\s*\}\}/g;
const placeholders = (value) => [...value.matchAll(PLACEHOLDER_RE)].map((match) => match[1]).sort();

test("306 playback and qualityText i18n keys are complete and aligned across locales", () => {
  const playbackKeys = [
    "bitrate",
    "checking",
    "codec",
    "decodeFailed",
    "different",
    "dropped",
    "format",
    "higher",
    "info",
    "lineActual",
    "lineFallback",
    "lineNumber",
    "linePreferred",
    "lineUnavailable",
    "lower",
    "lowerAria",
    "nowPlaying",
    "permission",
    "preview",
    "quality",
    "qualityAria",
    "qualityPending",
    "resolution",
    "selected",
    "throughput",
    "unavailable",
    "unsupportedCodec",
  ].sort();

  assert.deepEqual(Object.keys(zh.watch.playback).sort(), playbackKeys);
  assert.deepEqual(Object.keys(en.watch.playback).sort(), playbackKeys);
  for (const key of playbackKeys) {
    assert.equal(typeof zh.watch.playback[key], "string", `zh missing watch.playback.${key}`);
    assert.equal(typeof en.watch.playback[key], "string", `en missing watch.playback.${key}`);
    assert.ok(zh.watch.playback[key].trim(), `zh empty watch.playback.${key}`);
    assert.ok(en.watch.playback[key].trim(), `en empty watch.playback.${key}`);
    assert.deepEqual(
      placeholders(zh.watch.playback[key]),
      placeholders(en.watch.playback[key]),
      `placeholder mismatch watch.playback.${key}`,
    );
    assert.doesNotMatch(en.watch.playback[key], CJK, `English copy leaks CJK: watch.playback.${key}`);
  }

  const zhCopy = zh.watch.playback;
  const enCopy = en.watch.playback;
  assert.equal(zhCopy.nowPlaying, "当前播放");
  assert.equal(zhCopy.selected, "所选画质");
  assert.equal(zhCopy.checking, "正在确认");
  assert.equal(zhCopy.quality, "画质");
  assert.equal(zhCopy.info, "播放信息");
  assert.equal(zhCopy.resolution, "分辨率");
  assert.equal(zhCopy.codec, "编码");
  assert.equal(zhCopy.format, "封装");
  assert.equal(zhCopy.bitrate, "标称码率");
  assert.equal(zhCopy.throughput, "实时吞吐");
  assert.equal(zhCopy.dropped, "近期丢帧");
  assert.equal(zhCopy.lower, "已降档");
  assert.equal(zhCopy.higher, "当前画质高于所选档位，可能使用更多流量。");
  assert.equal(zhCopy.different, "当前播放与所选画质不同。");
  assert.equal(zhCopy.unsupportedCodec, "此设备无法播放该档位的 {{codec}} 视频。");
  assert.equal(zhCopy.unavailable, "当前未获取到所选画质。");
  assert.equal(zhCopy.permission, "当前账号无法使用该画质。");
  assert.equal(zhCopy.decodeFailed, "所选画质的视频无法解码，已尝试其他可用视频。");
  assert.equal(zhCopy.lineFallback, "偏好线路暂时无法提供所选画质，当前使用 {{line}}。");
  assert.equal(zhCopy.linePreferred, "偏好线路");
  assert.equal(zhCopy.lineActual, "当前线路");
  assert.equal(zhCopy.preview, "可用画质");
  assert.equal(zhCopy.qualityAria, "画质，当前 {{actual}}");
  assert.equal(zhCopy.lowerAria, "画质，当前 {{actual}}，已从 {{target}} 降档");
  assert.equal(zhCopy.lineNumber, "线路 {{number}}");
  assert.equal(zhCopy.lineUnavailable, "当前线路不可用");
  assert.equal(zhCopy.qualityPending, "画质待确认");

  assert.equal(enCopy.nowPlaying, "Now playing");
  assert.equal(enCopy.selected, "Selected quality");
  assert.equal(enCopy.checking, "Checking quality");
  assert.equal(enCopy.info, "Playback info");
  assert.equal(enCopy.lower, "Lower quality");
  assert.equal(enCopy.qualityPending, "Quality pending");
  assert.match(enCopy.higher, /higher/i);
  assert.match(enCopy.unsupportedCodec, /\{\{codec\}\}/);
  assert.match(enCopy.lineFallback, /\{\{line\}\}/);
  assert.match(enCopy.qualityAria, /\{\{actual\}\}/);
  assert.match(enCopy.lowerAria, /\{\{target\}\}/);
  assert.match(enCopy.lineNumber, /\{\{number\}\}/);

  const existingQualityKeys = ["sd", "sourceBitrate", "dolbyAtmos", "originalTrueColor"];
  const addedQualityKeys = ["highBitrate", "highFrameRate", "highFrameCount"];
  const qualityKeys = [...existingQualityKeys, ...addedQualityKeys].sort();
  for (const locale of [zh, en]) {
    assert.deepEqual(Object.keys(locale.watch.qualityText).sort(), qualityKeys);
  }
  assert.equal(zh.watch.qualityText.highBitrate, "高码率");
  assert.equal(en.watch.qualityText.highBitrate, "High bitrate");
  assert.equal(zh.watch.qualityText.highFrameRate, "高帧率");
  assert.equal(en.watch.qualityText.highFrameRate, "High frame rate");
  assert.equal(zh.watch.qualityText.highFrameCount, "高帧数");
  assert.equal(en.watch.qualityText.highFrameCount, "High frame rate");
  for (const key of addedQualityKeys) {
    assert.doesNotMatch(en.watch.qualityText[key], CJK, `English copy leaks CJK: watch.qualityText.${key}`);
  }
  // 常规键沿用既有文案，不改动其余结构。
  assert.equal(en.watch.qn["40000"], "Best available");
  assert.equal(en.watch.qn.auto, "Auto");
  assert.equal(zh.watch.qn["40000"], "最高可用");
  assert.equal(zh.watch.qn.auto, "自动");
});

test("qualityText localizes full 306 platform names in English without CJK leftovers", async () => {
  const mod = await loadPlatformText();
  const cases = [
    ["高码率", "High bitrate"],
    ["高帧率", "High frame rate"],
    ["高帧数", "High frame rate"],
    ["2K 原画（高帧率）", "2K Original (High frame rate)"],
    ["1080P 高码率（高帧率）", "1080P High bitrate (High frame rate)"],
    ["蓝光30M", "Blu-ray 30M"],
    ["原画2K60", "Original 2K60"],
    ["蓝光30M（高帧率）", "Blu-ray 30M (High frame rate)"],
    ["蓝光4M", "Blu-ray 4M"],
    ["蓝光8M", "Blu-ray 8M"],
    ["蓝光60帧", "Blu-ray 60fps"],
    ["原画1080P60", "Original 1080P60"],
    ["2K 原画（高帧率 · HEVC）", "2K Original (High frame rate · HEVC)"],
    ["1080P 蓝光", "1080P Blu-ray"],
    ["720P 超清", "720P Ultra HD"],
    ["2K HDR", "2K HDR"],
    ["杜比全景声", "Dolby Atmos"],
    ["原画真彩", "Original · True color"],
    ["最高可用", "Best available"],
    ["自动", "Auto"],
  ];
  for (const [source, expected] of cases) {
    assert.equal(mod.localizeQualityText(source, runtime("en-US")), expected, `pure en: ${source}`);
    assert.doesNotMatch(expected, CJK, `English expected leaks CJK: ${source}`);
    await withLang("en-US", (api) => {
      assert.equal(api.qualityText(source), expected, `hook en: ${source}`);
    });
  }
});

test("qualityText preserves Chinese platform names and old names", async () => {
  const cases = [
    "高码率",
    "高帧率",
    "高帧数",
    "2K 原画（高帧率）",
    "1080P 高码率（高帧率）",
    "蓝光30M",
    "原画2K60",
    "蓝光30M（高帧率）",
    "蓝光4M",
    "原画真彩",
    "原画真彩 · FLV · H.264",
    "最高可用",
    "自动",
    "自定义画质",
  ];
  for (const source of cases) {
    await withLang("zh-CN", (api) => {
      assert.equal(api.qualityText(source), source, `zh: ${source}`);
    });
  }
});

test("neutral or missing platform names never expose internal sdk_key", async () => {
  const cases = [
    ["画质", "画质待确认", "Quality pending"],
    ["画质 hd", "画质待确认", "Quality pending"],
    ["画质 FULL_HD1", "画质待确认", "Quality pending"],
    ["画质 new_key", "画质待确认", "Quality pending"],
    ["画质待确认", "画质待确认", "Quality pending"],
    ["未知", "画质待确认", "Quality pending"],
    ["未知档", "画质待确认", "Quality pending"],
    ["未知画质", "画质待确认", "Quality pending"],
    ["画质 hd · FLV · H.264", "画质待确认 · FLV · H.264", "Quality pending · FLV · H.264"],
    ["画质待确认 · FLV · HEVC", "画质待确认 · FLV · HEVC", "Quality pending · FLV · HEVC"],
    ["画质 hd（高帧率）", "画质待确认（高帧率）", "Quality pending (High frame rate)"],
  ];
  const mod = await loadPlatformText();
  for (const [source, zhExpected, enExpected] of cases) {
    await withLang("zh-CN", (api) => {
      const out = api.qualityText(source);
      assert.equal(out, zhExpected, `zh neutral: ${source}`);
      assert.doesNotMatch(out, /\bhd\b|FULL_HD1|new_key/i, `internal key leaked in zh: ${source}`);
    });
    await withLang("en-US", (api) => {
      const out = api.qualityText(source);
      assert.equal(out, enExpected, `en neutral: ${source}`);
      assert.doesNotMatch(out, /\bhd\b|FULL_HD1|new_key/i, `internal key leaked in en: ${source}`);
      assert.doesNotMatch(out, CJK, `en neutral leaks CJK: ${source}`);
    });
    assert.equal(mod.localizeQualityText(source, runtime("en-US")), enExpected);
  }
  await withLang("zh-CN", (api) => {
    assert.equal(api.qualityPendingText(), "画质待确认");
  });
  await withLang("en-US", (api) => {
    assert.equal(api.qualityPendingText(), "Quality pending");
  });
});

test("qualityShortText drops parenthetical tags but keeps unknown placeholders neutral", async () => {
  const cases = [
    ["2K 原画（高帧率）", "2K 原画", "2K Original"],
    ["1080P 高码率（高帧率）", "1080P 高码率", "1080P High bitrate"],
    ["蓝光30M（高帧率）", "蓝光30M", "Blu-ray 30M"],
    ["原画2K60", "原画2K60", "Original 2K60"],
    ["画质 hd", "画质待确认", "Quality pending"],
    ["画质待确认", "画质待确认", "Quality pending"],
  ];
  const mod = await loadPlatformText();
  for (const [source, zhExpected, enExpected] of cases) {
    await withLang("zh-CN", (api) => {
      assert.equal(api.qualityShortText(source), zhExpected, `zh short: ${source}`);
    });
    await withLang("en-US", (api) => {
      const out = api.qualityShortText(source);
      assert.equal(out, enExpected, `en short: ${source}`);
      assert.doesNotMatch(out, CJK, `en short leaks CJK: ${source}`);
    });
    assert.equal(mod.localizeQualityShortText(source, runtime("en-US")), enExpected);
  }
  await withLang("en-US", (api) => {
    assert.equal(api.qualityShortText(null), "");
    assert.equal(api.qualityShortText("   "), "");
  });
});

test("unavailableQualityHint appends localized status once and strips duplicate labels", async () => {
  await withLang("en-US", (api) => {
    assert.equal(
      api.unavailableQualityHint("2K 原画（高帧率）", "2K 原画（高帧率）", "Unavailable"),
      "Unavailable",
    );
    assert.equal(
      api.unavailableQualityHint("2K 原画（高帧率）", "HEVC · 14000 kbps", "Unavailable"),
      "HEVC · 14000 kbps · Unavailable",
    );
    assert.equal(
      api.unavailableQualityHint("2K 原画（高帧率）", "2K 原画（高帧率） · H.264", "Unavailable"),
      "H.264 · Unavailable",
    );
    assert.equal(
      api.unavailableQualityHint("蓝光", "当前不可用", "Unavailable"),
      "Unavailable",
    );
    assert.equal(
      api.unavailableQualityHint("画质 hd", "画质 hd", "Unavailable"),
      "Unavailable",
    );
  });
  await withLang("zh-CN", (api) => {
    assert.equal(
      api.unavailableQualityHint("2K 原画（高帧率）", "2K 原画（高帧率）", "当前不可用"),
      "当前不可用",
    );
    assert.equal(
      api.unavailableQualityHint("蓝光", "蓝光 · 4000 kbps", "当前不可用"),
      "4000 kbps · 当前不可用",
    );
    assert.equal(
      api.unavailableQualityHint("蓝光", "蓝光 · 4000 kbps · 当前不可用", "当前不可用"),
      "蓝光 · 4000 kbps · 当前不可用",
    );
  });
  const mod = await loadPlatformText();
  assert.equal(
    mod.localizeUnavailableQualityHint("满帧画质", "HEVC · 14000 kbps", "Unavailable", runtime("zh-CN")),
    "HEVC · 14000 kbps · Unavailable",
  );
  assert.equal(
    mod.localizeUnavailableQualityHint("满帧画质", "满帧画质 · H.264", "Unavailable", runtime("zh-CN")),
    "H.264 · Unavailable",
  );
});

test("lineText keeps raw line values for matching and localizes known labels", async () => {
  await withLang("en-US", (api) => {
    const cases = [
      ["默认线路", "Default line"],
      ["阿里云", "Alibaba Cloud"],
      ["腾讯云", "Tencent Cloud"],
      ["华为云", "Huawei Cloud"],
      ["网宿", "Wangsu"],
      ["线路", "Line"],
      ["线路1", "Line 1"],
      ["线路A", "Line A"],
    ];
    for (const [source, expected] of cases) {
      const out = api.lineText(source);
      assert.equal(out, expected, `en line: ${source}`);
      assert.doesNotMatch(out, CJK, `en line leaks CJK: ${source}`);
    }
  });
  await withLang("zh-CN", (api) => {
    assert.equal(api.lineText("默认线路"), "默认线路");
    assert.equal(api.lineText("线路1"), "线路1");
  });
});

test("quality dictionary stays label-driven and does not hardcode platform qn tier names", async () => {
  const source = readFileSync(new URL("../src/lib/platformText.ts", import.meta.url), "utf8");
  assert.doesNotMatch(source, /25000|25_000/);
  assert.doesNotMatch(source, /"250"\s*:/);
  assert.match(source, /source: "极速", key: "watch\.qn\.79"/);
  // 同一平台名在任何位置得到同一译文，不依赖 B 站 25000 或抖音 250 等编号映射。
  await withLang("en-US", (api) => {
    assert.equal(api.qualityText("蓝光30M"), api.qualityText("蓝光30M"));
    assert.equal(api.qualityText("2K 原画（高帧率）"), "2K Original (High frame rate)");
  });
});
