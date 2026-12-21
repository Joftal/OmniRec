import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import {
  formatMediaDimensions,
  formatMediaSpec,
  stripQualityMediaSuffix,
} from "../src/features/recording/mediaSpecCore.ts";

const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

async function loadLocale(lang) {
  const translation = JSON.parse(
    readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"),
  );
  const i18n = createInstance();
  await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
  const t = (key, params) => (params ? i18n.t(key, params) : i18n.t(key));
  return { translation, t };
}

function qualityLocalizer(lang) {
  if (lang !== "en-US") return (value) => value;
  const map = [
    ["杜比全景声", "Dolby Atmos"],
    ["原画真彩", "Original · True color"],
    ["原画", "Original"],
    ["蓝光", "Blu-ray"],
    ["超清", "Ultra HD"],
    ["高清", "HD"],
    ["流畅", "Smooth"],
    ["杜比", "Dolby"],
  ];
  return (value) => {
    let out = value;
    for (const [zh, en] of map) {
      out = out.replaceAll(zh, en);
    }
    return out.replace(/(Blu-ray|Original|Ultra HD|HD|Smooth)(?=[0-9A-Za-z])/g, "$1 ");
  };
}

test("mediaSpec i18n keys match across locales and preserve pending semantics", async () => {
  const zh = await loadLocale("zh-CN");
  const en = await loadLocale("en-US");
  const zhKeys = Object.keys(zh.translation.mediaSpec).sort();
  const enKeys = Object.keys(en.translation.mediaSpec).sort();
  assert.deepEqual(zhKeys, enKeys);
  assert.deepEqual(zhKeys, [
    "mergeMixed",
    "mergeOutput",
    "mergePending",
    "mixed",
    "pair",
    "qualityPending",
    "resolutionPending",
  ]);
  for (const key of enKeys) {
    assert.doesNotMatch(en.translation.mediaSpec[key], CJK, `English leak in mediaSpec.${key}`);
  }
  assert.match(en.translation.mediaSpec.qualityPending, /pending/i);
  assert.match(en.translation.mediaSpec.resolutionPending, /pending/i);
  assert.match(en.translation.mediaSpec.mergePending, /pending/i);
});

test("stripQualityMediaSuffix strips trailing format and codec suffixes across all four platforms", () => {
  assert.equal(stripQualityMediaSuffix("2K · FLV · H.264"), "2K");
  assert.equal(stripQualityMediaSuffix("原画 · HLS/fMP4 · HEVC"), "原画");
  assert.equal(stripQualityMediaSuffix("原画 · HLS/TS · H.264"), "原画");
  assert.equal(stripQualityMediaSuffix("原画 · FLV · 未知编码"), "原画");
  assert.equal(stripQualityMediaSuffix("原画 · fMP4 · AV1"), "原画");
  assert.equal(stripQualityMediaSuffix("原画 · HTTP-FLV · H.265"), "原画");
  assert.equal(stripQualityMediaSuffix("蓝光8M · FLV"), "蓝光8M");
  assert.equal(stripQualityMediaSuffix("超清 · HLS"), "超清");
  assert.equal(stripQualityMediaSuffix("原画 2K60 · FLV · HEVC"), "原画 2K60");
  assert.equal(stripQualityMediaSuffix("4K HDR · FLV · AVC"), "4K HDR");
  assert.equal(stripQualityMediaSuffix("1080P · MPEG-TS · H264"), "1080P");
  assert.equal(stripQualityMediaSuffix("超清 · TS · Unknown codec"), "超清");
  assert.equal(stripQualityMediaSuffix("原画 · H.264 · FLV"), "原画");
  assert.equal(stripQualityMediaSuffix("原画 · 60fps · FLV · H.264"), "原画 · 60fps");
  assert.equal(stripQualityMediaSuffix(" · 原画 · FLV · "), "原画");
  assert.equal(stripQualityMediaSuffix("未知"), "未知");
  assert.equal(stripQualityMediaSuffix("FLV · H.264"), null);
  assert.equal(stripQualityMediaSuffix("FLV"), null);
  assert.equal(stripQualityMediaSuffix("H.264"), null);
  assert.equal(stripQualityMediaSuffix("   "), null);
  assert.equal(stripQualityMediaSuffix(null), null);
  assert.equal(stripQualityMediaSuffix(undefined), null);
});

test("formatMediaDimensions validates positive integer pairs and uses multiplication sign", () => {
  assert.equal(formatMediaDimensions(1920, 1080), "1920 × 1080");
  assert.equal(formatMediaDimensions(1280, 720), "1280 × 720");
  assert.equal(formatMediaDimensions(1920, null), null);
  assert.equal(formatMediaDimensions(null, 1080), null);
  assert.equal(formatMediaDimensions(0, 1080), null);
  assert.equal(formatMediaDimensions(1920, -1), null);
  assert.equal(formatMediaDimensions(Number.NaN, 1080), null);
  assert.equal(formatMediaDimensions(1920.5, 1080), null);
  assert.equal(formatMediaDimensions(Number.POSITIVE_INFINITY, 1080), null);
});

test("formatMediaSpec handles all four known/unknown combinations identically in zh-CN and en-US", async () => {
  const { t: zh } = await loadLocale("zh-CN");
  const { t: en } = await loadLocale("en-US");
  const enQuality = { localizeQuality: qualityLocalizer("en-US") };

  assert.equal(
    formatMediaSpec({ quality: "超清 · FLV · H.264", videoWidth: 1920, videoHeight: 1080 }, zh),
    "超清 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      { quality: "超清 · FLV · H.264", videoWidth: 1920, videoHeight: 1080 },
      en,
      enQuality,
    ),
    "Ultra HD · 1920 × 1080",
  );

  assert.equal(
    formatMediaSpec({ quality: "蓝光8M · FLV", videoWidth: null, videoHeight: null }, zh),
    "蓝光8M · 分辨率待确认",
  );
  assert.equal(
    formatMediaSpec(
      { quality: "蓝光8M · FLV", videoWidth: null, videoHeight: null },
      en,
      enQuality,
    ),
    "Blu-ray 8M · Resolution pending",
  );

  // 仅已知分辨率时绝不推断画质。
  assert.equal(
    formatMediaSpec({ quality: null, videoWidth: 1920, videoHeight: 1080 }, zh),
    "画质待确认 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec({ quality: "FLV · H.264", videoWidth: 1920, videoHeight: 1080 }, en, enQuality),
    "Quality pending · 1920 × 1080",
  );

  assert.equal(formatMediaSpec({}, zh), "画质待确认 · 分辨率待确认");
  assert.equal(formatMediaSpec(null, en, enQuality), "Quality pending · Resolution pending");
  assert.equal(formatMediaSpec(undefined, zh), "画质待确认 · 分辨率待确认");
});

test("specsMixed only triggers when strictly true; MediaItem single vs aggregate mapping stays distinct", async () => {
  const { t: zh } = await loadLocale("zh-CN");
  const { t: en } = await loadLocale("en-US");
  const enQuality = { localizeQuality: qualityLocalizer("en-US") };

  assert.equal(
    formatMediaSpec({ quality: "超清", videoWidth: 1920, videoHeight: 1080, specsMixed: true }, zh),
    "多段规格不一致",
  );
  assert.equal(
    formatMediaSpec(
      { quality: null, videoWidth: null, videoHeight: null, specsMixed: true },
      en,
      enQuality,
    ),
    "Mixed clip specs",
  );

  for (const specsMixed of [false, null, undefined]) {
    assert.equal(
      formatMediaSpec(
        { quality: "原画 · HLS/TS · H.264", videoWidth: 1280, videoHeight: 720, specsMixed },
        zh,
      ),
      "原画 · 1280 × 720",
    );
  }

  // MediaItem 直接传入（无 specsMixed 字段）用于单段；聚合时才显式映射 specsMixed: item.groupSpecMixed。
  const mediaItem = {
    mediaKind: "recording",
    quality: "超清 · FLV · H.264",
    videoWidth: 1920,
    videoHeight: 1080,
    outputMixedDimensions: null,
    groupSpecMixed: true,
  };
  assert.equal(formatMediaSpec(mediaItem, zh), "超清 · 1920 × 1080");
  assert.equal(
    formatMediaSpec({ ...mediaItem, specsMixed: mediaItem.groupSpecMixed }, zh),
    "多段规格不一致",
  );
});

test("merge outputs use output spec labels and never masquerade as recording quality", async () => {
  const { t: zh } = await loadLocale("zh-CN");
  const { t: en } = await loadLocale("en-US");
  const enQuality = { localizeQuality: qualityLocalizer("en-US") };

  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        quality: "原画",
        videoWidth: 1920,
        videoHeight: 1080,
        outputMixedDimensions: false,
        specsMixed: true,
      },
      zh,
    ),
    "输出规格 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        quality: "原画",
        videoWidth: 1920,
        videoHeight: 1080,
        outputMixedDimensions: false,
      },
      en,
      enQuality,
    ),
    "Output spec · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        quality: "超清",
        videoWidth: 1920,
        videoHeight: 1080,
        outputMixedDimensions: true,
      },
      zh,
    ),
    "按较高输入规格输出 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        quality: "超清",
        videoWidth: 1920,
        videoHeight: 1080,
        outputMixedDimensions: true,
      },
      en,
      enQuality,
    ),
    "Output at higher input spec · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        videoWidth: 1920,
        videoHeight: 1080,
        outputMixedDimensions: null,
      },
      zh,
    ),
    "输出规格 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        quality: "蓝光",
        videoWidth: null,
        videoHeight: null,
        outputMixedDimensions: true,
      },
      zh,
    ),
    "输出规格待确认",
  );
  assert.equal(
    formatMediaSpec(
      {
        mediaKind: "merge",
        videoWidth: 0,
        videoHeight: 0,
        outputMixedDimensions: false,
      },
      en,
      enQuality,
    ),
    "Output spec pending",
  );
});

test("mediaSpec entry exports mediaSpecLabel delegating to i18n and qualityText", () => {
  const entrySource = readFileSync(
    new URL("../src/features/recording/mediaSpec.ts", import.meta.url),
    "utf8",
  );
  assert.match(entrySource, /export function mediaSpecLabel\(/);
  assert.match(entrySource, /qualityText/);
  assert.match(entrySource, /from "\.\.\/\.\.\/i18n"/);
  assert.match(entrySource, /from "\.\/mediaSpecCore"/);
});
