import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { playbackInfoRows } from "../src/features/watch/playerPlayback.ts";
import {
  isRoomNotLiveError,
  lineStateKey,
  resolveLineState,
} from "../src/features/monitor/streamChoiceText.ts";
import { zeroOrBoundedSetting } from "../src/features/settings/numberInput.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));

test("playbackInfoRows distinguishes live throughput from nominal bitrate", () => {
  assert.deepEqual(
    playbackInfoRows({ confirmed: true, width: 1920, height: 1080, kbps: 4500, kbpsKind: "throughput" }),
    [
      { key: "resolution", value: "1920 × 1080" },
      { key: "throughput", value: "4500 kbps" },
    ],
  );
  assert.deepEqual(
    playbackInfoRows({ confirmed: true, width: 0, height: 0, kbps: 3200, kbpsKind: "bitrate" }),
    [{ key: "bitrate", value: "3200 kbps" }],
  );
  assert.deepEqual(
    playbackInfoRows({ confirmed: true, width: 0, height: 0, kbps: 3200 }),
    [{ key: "bitrate", value: "3200 kbps" }],
  );
  assert.deepEqual(
    playbackInfoRows({ confirmed: true, width: 0, height: 0, kbps: 0, kbpsKind: "throughput" }),
    [],
  );
});

test("zeroOrBoundedSetting preserves zero and clamps invalid and out-of-range values", () => {
  for (const [raw, min, max, expected] of [
    ["0", 60, 86400, 0],
    ["", 60, 86400, 0],
    ["abc", 60, 86400, 0],
    ["-5", 60, 86400, 0],
    ["0.9", 60, 86400, 0],
    ["1", 60, 86400, 60],
    ["59", 60, 86400, 60],
    ["60", 60, 86400, 60],
    ["120.7", 60, 86400, 120],
    ["999999", 60, 86400, 86400],
    ["1e99", 64, 1048576, 1048576],
    ["1", 64, 1048576, 64],
    ["63", 64, 1048576, 64],
    ["64", 64, 1048576, 64],
    ["1", 5, 86400, 5],
    ["4", 5, 86400, 5],
    ["5", 5, 86400, 5],
  ]) {
    assert.equal(zeroOrBoundedSetting(raw, min, max), expected, `raw=${raw} min=${min} max=${max}`);
  }
});

test("room_not_live classification requires structured code and maps saved/auto line states", () => {
  assert.equal(isRoomNotLiveError({ code: "room_not_live", message: "房间未开播" }), true);
  assert.equal(isRoomNotLiveError({ code: "platform_upstream", message: "房间未开播" }), false);
  assert.equal(isRoomNotLiveError({ message: "The room is not live." }), false);
  assert.equal(isRoomNotLiveError(new Error("房间未开播")), false);
  assert.equal(isRoomNotLiveError(null), false);

  const saved = resolveLineState({ savedLine: "cdn:B", loadState: "not-live", lines: null });
  assert.equal(saved.selection, "not-live");
  assert.equal(saved.kind, "not-live");
  assert.equal(lineStateKey(saved.selection), "monitor.lineStateNotLive");

  const auto = resolveLineState({ savedLine: null, loadState: "not-live", lines: null });
  assert.equal(auto.selection, "auto");
  assert.equal(auto.kind, "auto");

  assert.equal(zh.monitor.lineStateNotLive, "未开播");
  assert.equal(en.monitor.lineStateNotLive, "Offline");
  assert.ok(zh.monitor.lineStatusNotLive.includes("未开播"));
  assert.match(en.monitor.lineStatusNotLive, /offline/i);
  assert.doesNotMatch(zh.monitor.lineStatusLoadFailed, /未开播/);
});

test("updated zh-CN and en-US copy reflects actual behavior without misleading qualifiers", () => {
  assert.doesNotMatch(zh.settings.danmakuSuperChatHint, /仅\s*B\s*站/);
  assert.doesNotMatch(en.settings.danmakuSuperChatHint, /Bilibili only/i);
  assert.match(zh.settings.danmakuSuperChatHint, /斗鱼/);
  assert.match(en.settings.danmakuSuperChatHint, /Douyu/i);
  assert.match(zh.media.hotkeysHint, /M\s*静音/);
  assert.match(en.media.hotkeysHint, /M\s+mute/i);
  assert.doesNotMatch(zh.monitor.addMonitorHint, /自动另开/);
  assert.match(zh.settings.retentionHint, /永久删除/);
  assert.match(en.settings.retentionHint, /permanently/i);
  assert.match(zh.settings.viewQualityHint, /新添加/);
  assert.match(en.settings.viewQualityHint, /newly added/i);
  assert.match(zh.settings.recordQualityHint, /最高可用/);
  assert.match(en.settings.recordQualityHint, /Highest available/i);
  assert.match(zh.settings.monitorIntervalHint, /1[–-]4/);
  assert.match(en.settings.monitorIntervalHint, /1[–-]4/);
});
