import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import { mergeNotice, mergePreviewLines, mergeRetainedNotice } from "../src/features/media/mergeNotice.ts";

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
