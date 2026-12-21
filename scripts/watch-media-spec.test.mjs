// 304 E 侧回归：直播 WatchPage、Player、录像库/剧院、烧录弹窗的规格展示与切换防残留契约。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const watchSource = read("../src/features/watch/WatchPage.tsx");
const playerSource = read("../src/features/watch/Player.tsx");
const recordingsSource = read("../src/features/media/RoomRecordingsPage.tsx");
const burnSource = read("../src/features/media/BurnDialog.tsx");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

test("304 WatchPage and Player replace bare dimensions with mediaSpecLabel and avoid stale/target leaks", () => {
  assert.doesNotMatch(watchSource, /stats\.width \+ "x" \+ stats\.height/);
  assert.doesNotMatch(playerSource, /stats\.width \+ "x" \+ stats\.height/);
  assert.match(watchSource, /mediaSpecLabel\(/);
  assert.match(playerSource, /mediaSpecLabel\(/);
  // 切换直播间或流地址时清空上一段尺寸，避免旧分辨率残留。
  assert.match(watchSource, /useEffect\(\(\) => \{\s*setStats\(null\);\s*\}, \[session\.roomId, session\.url\]\);/);
  // WatchPage 仅传实际画质，不传目标档位。
  assert.match(watchSource, /mediaSpec=\{\{ quality: actualQuality \|\| null \}\}/);
  // Player 始终用 decoded videoWidth/videoHeight（stats），且对 merge 清空 quality。
  assert.match(playerSource, /quality: mediaSpec\?\.mediaKind === "merge" \? null : \(mediaSpec\?\.quality \?\? null\)/);
  assert.match(playerSource, /videoWidth: stats\.width/);
  assert.match(playerSource, /videoHeight: stats\.height/);
  // 窄屏截断防遮挡操作按钮。
  assert.match(watchSource, /max-w-\[55%\][\s\S]{0,80}truncate/);
  assert.match(playerSource, /max-w-\[calc\(100%-1\.25rem\)\] truncate/);
});

test("304 RoomRecordingsPage and BurnDialog wire unified spec labels, input clips, and protected status tones", () => {
  // 仅在多段原片聚合时映射 groupSpecMixed。
  assert.match(
    recordingsSource,
    /primary\.mediaKind !== "merge" && \(clipCount > 1 \|\| ordered\.length > 1\)\s*\?\s*ordered\.some\(\(clip\) => clip\.groupSpecMixed === true\)\s*:\s*undefined/,
  );
  assert.match(recordingsSource, /groupSpecInput\(group\)/);
  assert.match(recordingsSource, /clipSpecInput\(playing\.item\)/);
  assert.match(recordingsSource, /clipSpecInput\(clip\)/);
  assert.match(recordingsSource, /mergeOutputSpecInput\(preview\)/);
  assert.match(recordingsSource, /mergeOutputSpecInput\(result\)/);
  assert.match(recordingsSource, /media\.mergeInputClips/);
  assert.match(recordingsSource, /media\.specLabel/);
  assert.match(recordingsSource, /media\.clipSpecs/);
  assert.match(recordingsSource, /media\.processingInput/);
  assert.doesNotMatch(recordingsSource, /preview\.width \+ " × " \+ preview\.height/);
  assert.match(recordingsSource, /entry\.kind === "removed" \? "text-muted" : "text-warn"/);
  assert.match(recordingsSource, /if \(!active\) void switchClip\(clip\);/);
  // 烧录版播放不冒充源录制档位或混分辨率标记，且顶栏/概览/处理区均明确标注原片规格。
  assert.match(
    recordingsSource,
    /const playingHeaderSpecLabel = burnedVariant\s*\?\s*t\("media\.originalSpecInline", \{ spec: playingSpecLabel \}\)\s*:\s*playingSpecLabel;/,
  );
  assert.match(
    recordingsSource,
    /label=\{t\(burnedVariant \? "media\.originalSpecLabel" : "media\.specLabel"\)\}/,
  );
  assert.match(
    recordingsSource,
    /t\(burnedVariant \? "media\.processingOriginalInput" : "media\.processingInput",/,
  );
  assert.match(
    recordingsSource,
    /burnedVariant\s*\?\s*\/\/[^\n]*\n\s*\{ mediaKind: "merge" as const, outputMixedDimensions: null \}/,
  );
  assert.match(burnSource, /mediaSpecLabel\(burnInputSpecInput\(item, preflight\)\)/);
  assert.doesNotMatch(burnSource, /function resolutionText/);

  for (const key of [
    "specLabel",
    "originalSpecLabel",
    "originalSpecInline",
    "clipSpecs",
    "mergeInputClips",
    "processingInput",
    "processingOriginalInput",
    "mergeSpecResolution",
  ]) {
    assert.equal(typeof zh.media[key], "string", `zh missing media.${key}`);
    assert.equal(typeof en.media[key], "string", `en missing media.${key}`);
    assert.doesNotMatch(en.media[key], CJK, `English copy leaks CJK: media.${key}`);
  }
});
