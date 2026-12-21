import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import {
  burnInputSpecInput,
  clipSpecInput,
  groupSpecInput,
  mergeNotice,
  mergeOutputSpecInput,
  mergePreviewEntries,
  mergePreviewLines,
  mergeRetainedNotice,
  postResultSpecInput,
} from "../src/features/media/mergeNotice.ts";
import { formatMediaSpec } from "../src/features/recording/mediaSpecCore.ts";

async function loadTranslator(lang) {
  const translation = JSON.parse(
    readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"),
  );
  const i18n = createInstance();
  await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
  return (key, params) => (params ? i18n.t(key, params) : i18n.t(key));
}

test("merge preview distinguishes removed, unconfirmed overlap, unique chat and unsafe cut in both locales", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const preview = {
    removedMs: 4000,
    retained: 3,
    removedJoins: 1,
    retainedOverlap: 1,
    retainedChat: 1,
    retainedCut: 1,
  };
  assert.deepEqual(mergePreviewLines(preview, zh), [
    "将去掉 1 处重复。",
    "1 处交界无法核实是否重合，将完整保留。",
    "1 处交界有独有弹幕，无法安全跳过，将完整保留。",
    "1 处交界无法确认安全切点，将完整保留。",
  ]);
  assert.deepEqual(mergePreviewLines(preview, en), [
    "Will remove 1 duplicated join.",
    "1 join could not be verified as overlapping and will be kept in full.",
    "1 join has unique chat messages that cannot be safely skipped, so it will be kept in full.",
    "1 join has no safe video cut point and will be kept in full.",
  ]);

  assert.deepEqual(
    mergePreviewLines(
      {
        removedJoins: 2,
        retainedOverlap: 2,
        retainedChat: 2,
        retainedCut: 2,
        retained: 6,
      },
      zh,
    ),
    [
      "将去掉 2 处重复。",
      "2 处交界无法核实是否重合，将完整保留。",
      "2 处交界有独有弹幕，无法安全跳过，将完整保留。",
      "2 处交界无法确认安全切点，将完整保留。",
    ],
  );
  assert.deepEqual(
    mergePreviewLines(
      {
        removedJoins: 0,
        retainedOverlap: 0,
        retainedChat: 0,
        retainedCut: 0,
        retained: 0,
      },
      en,
    ),
    [],
  );
});

test("merge preview falls back to retained notice when backend has no breakdown fields", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  assert.deepEqual(mergePreviewLines({ removedMs: 0, retained: 1 }, zh), [
    "另有 1 处交界无法核实，将完整保留。",
  ]);
  assert.deepEqual(mergePreviewLines({ removedMs: 0, retained: 2 }, en), [
    "2 more joins could not be verified and will be kept in full.",
  ]);
  assert.deepEqual(mergePreviewLines({ removedMs: 0, retained: 0 }, zh), []);
  assert.deepEqual(mergePreviewLines(null, zh), []);
  assert.equal(mergeRetainedNotice(0, zh), null);
});

test("merge completion notice keeps localized overlap and chat notes separate from warnings", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const baseZh = zh("media.mergeDone", { size: "10.0 MB" });
  const overlapZh =
    "已去掉 1 处重复，约 4.00 秒。1 处交界无法核实是否重合，已完整保留，可能有重复。1 处交界因独有弹幕已完整保留。";
  const messageZh = "成片已独立保存原始弹幕";
  assert.deepEqual(
    mergeNotice(baseZh, {
      overlapMessage: overlapZh,
      message: messageZh,
      warning: null,
    }),
    { text: [baseZh, overlapZh, messageZh].join(" "), warning: null },
  );
  assert.deepEqual(
    mergeNotice(baseZh, {
      overlapMessage: overlapZh,
      message: null,
      warning: "字幕写入失败",
    }),
    { text: [baseZh, overlapZh].join(" "), warning: "字幕写入失败" },
  );

  const baseEn = en("media.mergeDone", { size: "10.0 MB" });
  const overlapEn =
    "Removed 1 duplicated join (about 4.00s). 1 join could not be verified as overlapping and was kept in full. 1 join with unique chat messages was kept in full.";
  assert.deepEqual(
    mergeNotice(baseEn, {
      overlapMessage: ` ${overlapEn} `,
      message: " Original chat saved with the merged recording ",
      warning: null,
    }),
    {
      text: [baseEn, overlapEn, "Original chat saved with the merged recording"].join(" "),
      warning: null,
    },
  );

  // 旧版本保存/返回的通知文案仍原样展示，不被当成警告或被丢弃。
  const legacyOverlap = "已跳过重复内容约 1.00 秒";
  assert.deepEqual(
    mergeNotice("已合并：10 MB", { overlapMessage: legacyOverlap, message: null, warning: null }),
    { text: "已合并：10 MB " + legacyOverlap, warning: null },
  );
});

test("legacy overlap and merge copy remains available while chat protection explains possible duplication", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  for (const t of [zh, en]) {
    const unsafe = t("media.overlapUnsafe", { prev: "1", next: "2" });
    assert.match(unsafe, /花屏|corruption/i);
    assert.ok(!/弹幕|danmaku|chat/i.test(unsafe));
    const protectedCopy = t("media.overlapProtected", { prev: "1", next: "2" });
    assert.match(protectedCopy, /独有弹幕|unique chat/i);
    assert.match(protectedCopy, /完整保留|kept in full/i);
    assert.match(protectedCopy, /可能重复|may repeat/i);
    assert.match(t("media.mergeRetained", { n: "1" }), /花屏|corruption/i);
  }
});

test("merge preview entries distinguish removed joins from retained warning categories", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const entries = mergePreviewEntries(
    {
      removedJoins: 1,
      retainedOverlap: 1,
      retainedChat: 2,
      retainedCut: 1,
      retained: 4,
    },
    zh,
  );
  assert.deepEqual(
    entries.map((entry) => entry.kind),
    ["removed", "overlap", "chat", "cut"],
  );
  assert.deepEqual(
    mergePreviewEntries({ retained: 2 }, zh).map((entry) => entry.kind),
    ["retained"],
  );
  assert.deepEqual(mergePreviewEntries({ retained: 0 }, zh), []);

  // 混合场景：未分类余数只扣除三类保留，不得扣除 removedJoins，且不得误称弹幕。
  const mixedZh = mergePreviewEntries(
    {
      removedJoins: 2,
      retainedOverlap: 1,
      retainedChat: 1,
      retainedCut: 1,
      retained: 5,
    },
    zh,
  );
  assert.deepEqual(
    mixedZh.map((entry) => entry.kind),
    ["removed", "overlap", "chat", "cut", "retained"],
  );
  assert.equal(mixedZh[4].text, "另有 2 处交界无法核实，将完整保留。");
  assert.doesNotMatch(mixedZh[4].text, /弹幕/);

  const mixedEn = mergePreviewEntries(
    {
      removedJoins: 3,
      retainedOverlap: 0,
      retainedChat: 0,
      retainedCut: 0,
      retained: 1,
    },
    en,
  );
  assert.deepEqual(
    mixedEn.map((entry) => entry.kind),
    ["removed", "retained"],
  );
  assert.equal(mixedEn[1].text, "Another join could not be verified and will be kept in full.");
  assert.doesNotMatch(mixedEn[1].text, /danmaku|chat/i);

  // 分类之和超过 retained 时余数钳制为 0，不出现负数或重复项。
  const clamped = mergePreviewEntries(
    {
      removedJoins: 1,
      retainedOverlap: 2,
      retainedChat: 1,
      retainedCut: 0,
      retained: 2,
    },
    zh,
  );
  assert.deepEqual(
    clamped.map((entry) => entry.kind),
    ["removed", "overlap", "chat"],
  );
});

test("merge completion notice appends output spec without duplicating notes or masking warnings", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");
  const specZh = formatMediaSpec(
    mergeOutputSpecInput({ videoWidth: 1920, videoHeight: 1080, mixedDimensions: true }),
    zh,
  );
  assert.equal(specZh, "按较高输入规格输出 · 1920 × 1080");
  assert.deepEqual(
    mergeNotice(
      zh("media.mergeDone", { size: "12.0 MB" }),
      { overlapMessage: "已去掉 1 处重复。", message: null, warning: "字幕失败" },
      specZh,
    ),
    {
      text: "已合并：12.0 MB · 按较高输入规格输出 · 1920 × 1080 已去掉 1 处重复。",
      warning: "字幕失败",
    },
  );
  const specEn = formatMediaSpec(
    mergeOutputSpecInput({ videoWidth: 1280, videoHeight: 720, mixedDimensions: false }),
    en,
  );
  assert.equal(
    mergeNotice(
      en("media.mergeDone", { size: "8.0 MB" }),
      { overlapMessage: null, message: specEn, warning: null },
      specEn,
    ).text,
    `Merged: 8.0 MB · ${specEn}`,
  );
});

test("304 spec mappers isolate single clips, mixed groups, merge outputs, burn and post inputs", async () => {
  const zh = await loadTranslator("zh-CN");
  const en = await loadTranslator("en-US");

  const recordingClip = {
    mediaKind: "recording",
    quality: "超清 · FLV · H.264",
    videoWidth: 1920,
    videoHeight: 1080,
    outputMixedDimensions: true,
    groupSpecMixed: true,
  };
  // 单段绝不映射 specsMixed，也忽略误带上的 outputMixedDimensions。
  const singleMapped = clipSpecInput(recordingClip);
  assert.deepEqual(singleMapped, {
    mediaKind: "recording",
    quality: "超清 · FLV · H.264",
    videoWidth: 1920,
    videoHeight: 1080,
  });
  assert.equal(Object.prototype.hasOwnProperty.call(singleMapped, "specsMixed"), false);
  assert.equal(formatMediaSpec(singleMapped, zh), "超清 · 1920 × 1080");

  // 单段录像聚合绝不映射 specsMixed。
  const singleGroupMapped = groupSpecInput({
    primary: recordingClip,
    clips: [recordingClip],
    clipCount: 1,
    specsMixed: true,
  });
  assert.equal(Object.prototype.hasOwnProperty.call(singleGroupMapped, "specsMixed"), false);
  assert.equal(formatMediaSpec(singleGroupMapped, zh), "超清 · 1920 × 1080");

  // 合并成片不冒充录制档位，且绝不映射 specsMixed。
  const mergeItem = {
    mediaKind: "merge",
    quality: "原画",
    videoWidth: 1920,
    videoHeight: 1080,
    outputMixedDimensions: true,
    groupSpecMixed: true,
  };
  assert.deepEqual(clipSpecInput(mergeItem), {
    mediaKind: "merge",
    quality: null,
    videoWidth: 1920,
    videoHeight: 1080,
    outputMixedDimensions: true,
  });
  assert.equal(formatMediaSpec(clipSpecInput(mergeItem), en), "Output at higher input spec · 1920 × 1080");
  assert.equal(
    formatMediaSpec(
      groupSpecInput({ primary: mergeItem, clips: [mergeItem], clipCount: 2, specsMixed: true }),
      zh,
    ),
    "按较高输入规格输出 · 1920 × 1080",
  );

  // 多段混合组不冒充第一段；规格一致组展示统一规格。
  const mixedGroup = groupSpecInput({
    primary: recordingClip,
    clips: [recordingClip],
    clipCount: 2,
    specsMixed: true,
  });
  assert.deepEqual(mixedGroup, {
    mediaKind: "recording",
    quality: null,
    videoWidth: null,
    videoHeight: null,
    specsMixed: true,
  });
  assert.equal(formatMediaSpec(mixedGroup, zh), "多段规格不一致");
  assert.equal(formatMediaSpec(mixedGroup, en), "Mixed clip specs");

  const uniformGroup = groupSpecInput({
    primary: recordingClip,
    clips: [{ groupSpecMixed: false }, { groupSpecMixed: false }],
    clipCount: 2,
    specsMixed: false,
  });
  assert.equal(formatMediaSpec(uniformGroup, zh), "超清 · 1920 × 1080");

  // 合并预览 / 完成 / 自动合并待办输出规格映射。
  assert.equal(
    formatMediaSpec(mergeOutputSpecInput({ width: 0, height: 1080, mixedDimensions: false }), zh),
    "输出规格待确认",
  );
  assert.equal(
    formatMediaSpec(
      mergeOutputSpecInput({ outputWidth: 1920, outputHeight: 1080, mixedDimensions: true }),
      zh,
    ),
    "按较高输入规格输出 · 1920 × 1080",
  );
  assert.equal(
    formatMediaSpec(
      mergeOutputSpecInput({ outputWidth: 1920, outputHeight: 1080, mixedDimensions: null }),
      zh,
    ),
    "输出规格 · 1920 × 1080",
  );

  // 烧录输入：loading 时用 item 持久化尺寸，probe_failed (width=null) 不回退到旧尺寸。
  assert.equal(formatMediaSpec(burnInputSpecInput(recordingClip, null), zh), "超清 · 1920 × 1080");
  assert.equal(
    formatMediaSpec(burnInputSpecInput(recordingClip, { width: 1280, height: 720 }), zh),
    "超清 · 1280 × 720",
  );
  assert.equal(
    formatMediaSpec(burnInputSpecInput(recordingClip, { width: null, height: null }), zh),
    "超清 · 分辨率待确认",
  );
  assert.equal(
    formatMediaSpec(burnInputSpecInput(mergeItem, { width: 1280, height: 720 }), zh),
    "按较高输入规格输出 · 1280 × 720",
  );

  // 转封装/重试结果：不掩盖后端未确认尺寸。
  assert.equal(
    formatMediaSpec(
      postResultSpecInput(recordingClip, { videoWidth: null, videoHeight: null, mixedDimensions: null }),
      zh,
    ),
    "超清 · 分辨率待确认",
  );
  assert.equal(
    formatMediaSpec(
      postResultSpecInput(mergeItem, { videoWidth: 1920, videoHeight: 1080, mixedDimensions: false }),
      zh,
    ),
    "输出规格 · 1920 × 1080",
  );
});
