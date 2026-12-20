// 298 设置开关、房间规则提示与监控短期退档提示的前端/契约回归。
// 仅读取仓库源码与文案，使用纯函数验证，不访问数据库、网络或真实应用。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";

import {
  countDeferredSettingChanges,
  settingsChanges,
} from "../src/features/settings/settingsDiff.ts";
import {
  buildSettingsUndo,
  buildUndoSettingsUpdate,
} from "../src/features/settings/settingsUndo.ts";
import { resolveEffectiveRoomSplit } from "../src/features/monitor/roomRuleInput.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

function flatten(value, prefix = "", out = new Map()) {
  for (const [key, child] of Object.entries(value)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) flatten(child, next, out);
    else out.set(next, child);
  }
  return out;
}

test("298 settings switches exist in the shared IPC contract, persistence and generated binding", () => {
  const rust = read("../src-tauri/ipc-types/src/lib.rs");
  const binding = read("../src/lib/bindings/Settings.ts");
  const recordingBinding = read("../src/lib/bindings/RecordingInfo.ts");
  assert.match(rust, /#\[serde\(default\)\]\s+pub auto_play_same_group: bool,/);
  assert.match(rust, /#\[serde\(default\)\]\s+pub auto_merge_quality: bool,/);
  assert.match(binding, /autoPlaySameGroup: boolean,/);
  assert.match(binding, /autoMergeQuality: boolean,/);
  assert.match(rust, /unavailable \| lag \| temporary \| unsafe \| limit \| unstable \| credential \| quick_fallback/);
  assert.match(recordingBinding, /quick_fallback/);

  const settings = read("../src-tauri/src/settings.rs");
  assert.match(settings, /const KEY_AUTO_PLAY_SAME_GROUP: &str = "playback\.auto_play_same_group";/);
  assert.match(settings, /const KEY_AUTO_MERGE_QUALITY: &str = "record\.auto_merge_quality";/);
  assert.match(settings, /auto_play_same_group: false,\s+auto_merge_quality: false,/);
  assert.match(
    settings,
    /read\(KEY_AUTO_PLAY_SAME_GROUP\)\.and_then\(\|v\| parse_bool\(&v\)\)\s*\{\s*settings\.auto_play_same_group = value;/,
  );
  assert.match(
    settings,
    /read\(KEY_AUTO_MERGE_QUALITY\)\.and_then\(\|v\| parse_bool\(&v\)\)\s*\{\s*settings\.auto_merge_quality = value;/,
  );
  assert.match(
    settings,
    /\(\s*KEY_AUTO_PLAY_SAME_GROUP,\s*settings\.auto_play_same_group\.to_string\(\),?\s*\)/,
  );
  assert.match(
    settings,
    /\(\s*KEY_AUTO_MERGE_QUALITY,\s*settings\.auto_merge_quality\.to_string\(\),?\s*\)/,
  );
  // 旧库缺值/坏值回落关闭、保存关闭值、changedKeys 局部合并都有专门单测。
  assert.match(settings, /same_group_playback_and_auto_merge_default_off_and_roundtrip/);
});

test("298 switches participate in deferred dirty tracking, changed keys and undo", () => {
  const previous = {
    theme: "light",
    autoPlaySameGroup: false,
    autoMergeQuality: false,
  };
  assert.equal(countDeferredSettingChanges(previous, { ...previous }), 0);
  const edited = {
    ...previous,
    autoPlaySameGroup: true,
    autoMergeQuality: true,
  };
  assert.equal(countDeferredSettingChanges(previous, edited), 2);
  const changed = settingsChanges(previous, edited);
  assert.deepEqual(changed, { autoPlaySameGroup: true, autoMergeQuality: true });

  const undo = buildSettingsUndo(previous, changed, null);
  assert.deepEqual(undo.before, { autoPlaySameGroup: false, autoMergeQuality: false });
  assert.equal(undo.count, 2);
  assert.equal(undo.proxyRevision, undefined);
  assert.deepEqual(buildUndoSettingsUpdate(undo), {
    patch: { autoPlaySameGroup: false, autoMergeQuality: false },
    options: { changedKeys: ["autoPlaySameGroup", "autoMergeQuality"] },
  });

  // 关闭同样是待保存修改，不会因为默认值恰好为 false 被吞掉。
  const closed = settingsChanges(edited, previous);
  assert.deepEqual(closed, { autoPlaySameGroup: false, autoMergeQuality: false });
});

test("298 room split hints resolve effective room overrides exactly like recording settings", () => {
  assert.deepEqual(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: null, splitMaxSizeMb: null },
      { splitMaxDurationSec: 1800, splitMaxSizeMb: 0 },
    ),
    {
      durationSec: 1800,
      sizeMb: 0,
      durationOverridden: false,
      sizeOverridden: false,
      blocksAutoMerge: true,
    },
  );
  // 全局 30 分钟、房间明确关时长、大小也跟随全局关闭：可以进入自动预检。
  assert.deepEqual(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: 0, splitMaxSizeMb: null },
      { splitMaxDurationSec: 1800, splitMaxSizeMb: 0 },
    ),
    {
      durationSec: 0,
      sizeMb: 0,
      durationOverridden: true,
      sizeOverridden: false,
      blocksAutoMerge: false,
    },
  );
  // 全局全关、房间单独开 2 GB：本房间只支持手动合并。
  assert.deepEqual(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: null, splitMaxSizeMb: 2048 },
      { splitMaxDurationSec: 0, splitMaxSizeMb: 0 },
    ),
    {
      durationSec: 0,
      sizeMb: 2048,
      durationOverridden: false,
      sizeOverridden: true,
      blocksAutoMerge: true,
    },
  );
  assert.equal(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: null, splitMaxSizeMb: null },
      { splitMaxDurationSec: 0, splitMaxSizeMb: 0 },
    ).blocksAutoMerge,
    false,
  );
  assert.equal(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: 60, splitMaxSizeMb: 64 },
      { splitMaxDurationSec: 0, splitMaxSizeMb: 0 },
    ).blocksAutoMerge,
    true,
  );
  assert.deepEqual(
    resolveEffectiveRoomSplit(
      { splitMaxDurationSec: null, splitMaxSizeMb: null },
      null,
    ),
    {
      durationSec: 0,
      sizeMb: 0,
      durationOverridden: false,
      sizeOverridden: false,
      blocksAutoMerge: false,
    },
  );
});

test("298 settings page exposes both searchable switches and RoomRules explains the effective split rule", () => {
  const settingsView = read("../src/features/settings/SettingsView.tsx");
  const indexStart = settingsView.indexOf("const SEARCH_INDEX");
  const indexEnd = settingsView.indexOf("const FIELD", indexStart);
  const searchIndex = settingsView.slice(indexStart, indexEnd);
  assert.match(
    searchIndex,
    /id: "set-auto-play-same-group"[\s\S]*?titleKey: "settings\.autoPlaySameGroup"[\s\S]*?descKey: "settings\.autoPlaySameGroupHint"[\s\S]*?同场连播[\s\S]*?playback[\s\S]*?autoplay/,
  );
  assert.match(
    searchIndex,
    /id: "set-auto-merge-quality"[\s\S]*?titleKey: "settings\.autoMergeQuality"[\s\S]*?descKey: "settings\.autoMergeQualityHint"[\s\S]*?自动合并[\s\S]*?merge[\s\S]*?lossless/,
  );
  assert.match(settingsView, /sectionPlayback/);
  assert.match(settingsView, /id="set-auto-play-same-group"[\s\S]*?checked=\{settings\.autoPlaySameGroup\}[\s\S]*?patch\(\{ autoPlaySameGroup: next \}\)/);
  assert.match(settingsView, /id="set-auto-merge-quality"[\s\S]*?checked=\{settings\.autoMergeQuality\}[\s\S]*?patch\(\{ autoMergeQuality: next \}\)/);
  assert.match(settingsView, /settings\.autoPlaySameGroupHint/);
  assert.match(settingsView, /settings\.autoMergeQualityHint/);

  const roomRules = read("../src/features/monitor/RoomRules.tsx");
  assert.match(roomRules, /resolveEffectiveRoomSplit\(/);
  assert.match(roomRules, /globalSplit/);
  assert.match(roomRules, /monitor\.splitEffectiveSummary/);
  assert.match(roomRules, /monitor\.splitAutoMergeManual/);
  assert.match(roomRules, /monitor\.splitAutoMergeEligible/);
  assert.match(roomRules, /monitor\.tip\.splitDuration/);
  assert.match(roomRules, /monitor\.tip\.splitSize/);

  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  assert.match(monitor, /splitMaxDurationSec: settings\.splitMaxDurationSec/);
  assert.match(monitor, /splitMaxSizeMb: settings\.splitMaxSizeMb/);
  assert.match(monitor, /globalSplit=\{recordSettings\}/);

  for (const dict of [zh, en]) {
    assert.equal(typeof dict.monitor.splitEffectiveSummary, "string");
    assert.equal(typeof dict.monitor.splitAutoMergeManual, "string");
    assert.equal(typeof dict.monitor.splitAutoMergeEligible, "string");
    assert.equal(typeof dict.monitor.tip.splitDuration, "string");
    assert.equal(typeof dict.monitor.tip.splitSize, "string");
  }
  assert.match(zh.monitor.splitAutoMergeManual, /只支持手动合并/);
  assert.match(en.monitor.splitAutoMergeManual, /manual merging/i);
  assert.match(zh.monitor.tip.splitDuration, /只支持手动合并/);
  assert.match(en.monitor.tip.splitSize, /merged manually/i);
});

test("298 required wording and quick_fallback copy are complete in both locales", () => {
  assert.equal(zh.settings.autoPlaySameGroup, "同场连播");
  assert.equal(
    zh.settings.autoPlaySameGroupHint,
    "看完当前段后，自动播放同一场的下一段。不会修改录像文件。",
  );
  assert.equal(zh.settings.autoMergeQuality, "自动无损合并跨画质录像");
  assert.equal(
    zh.settings.autoMergeQualityHint,
    "开启后从下次开录生效。整场结束后，兼容的跨画质分段会另存一份成片，原段保留。需要转码时由你确认。启用时长或大小分割的录像只支持手动合并。",
  );
  assert.equal(zh.media.autoNextMissing, "下一段缺失或尚未就绪，可手动选择其他分段");
  assert.equal(zh.media.autoNextFailed, "无法自动播放下一段，请手动选择");

  for (const path of [
    "settings.autoPlaySameGroup",
    "settings.autoPlaySameGroupHint",
    "settings.autoMergeQuality",
    "settings.autoMergeQualityHint",
    "settings.sectionPlayback",
    "media.autoNextMissing",
    "media.autoNextFailed",
    "monitor.restoreState.detailQuickFallback",
    "monitor.splitEffectiveSummary",
    "monitor.splitAutoMergeManual",
    "monitor.splitAutoMergeEligible",
  ]) {
    const value = path.split(".").reduce((node, part) => node?.[part], en);
    assert.equal(typeof value, "string", `missing English key ${path}`);
    assert.ok(value.length > 0, `empty English key ${path}`);
    assert.doesNotMatch(value, CJK, `English ${path} must not contain Chinese`);
  }

  assert.match(en.settings.autoPlaySameGroupHint, /same session/i);
  assert.match(en.settings.autoPlaySameGroupHint, /never modified/i);
  assert.match(en.settings.autoMergeQualityHint, /merged copy/i);
  assert.match(en.settings.autoMergeQualityHint, /manually/i);
  assert.match(en.media.autoNextMissing, /missing or not ready/i);
  assert.match(en.media.autoNextMissing, /manually/i);
  assert.match(en.media.autoNextFailed, /manually/i);

  assert.equal(
    zh.monitor.restoreState.detailQuickFallback,
    "{{target}}两次恢复后很快断开，已继续录制{{actual}}。本场暂停主动升档，断流重连时仍会尝试{{target}}。",
  );
  assert.notEqual(
    zh.monitor.restoreState.detailQuickFallback,
    zh.monitor.restoreState.detailUnstable,
  );
  assert.notEqual(
    en.monitor.restoreState.detailQuickFallback,
    en.monitor.restoreState.detailUnstable,
  );
  assert.match(en.monitor.restoreState.detailQuickFallback, /\{\{target\}\}/);
  assert.match(en.monitor.restoreState.detailQuickFallback, /\{\{actual\}\}/);
  assert.match(en.monitor.restoreState.detailQuickFallback, /restored twice/i);
  assert.match(en.monitor.restoreState.detailQuickFallback, /paused/i);
  assert.match(en.monitor.restoreState.detailQuickFallback, /reconnect/i);

  // 中英文键集合一致，避免只补一侧文案。
  const zhKeys = [...flatten(zh).keys()].sort();
  const enKeys = [...flatten(en).keys()].sort();
  assert.deepEqual(zhKeys, enKeys);
});
