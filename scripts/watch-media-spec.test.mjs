// 304/306 E 侧回归：直播与回放规格展示、画面内无角标、回放播放信息与换源防残留契约。
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  replayPlaybackInfoRows,
  replayPlaybackSourceKey,
  replayPlaybackSourceMatches,
} from "../src/features/media/replayPlaybackInfo.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const watchSource = read("../src/features/watch/WatchPage.tsx");
const playerSource = read("../src/features/watch/Player.tsx");
const watchQualitySource = read("../src/features/watch/watchQuality.ts");
const playerCss = read("../src/features/watch/player-controls.css");
const recordingsSource = read("../src/features/media/RoomRecordingsPage.tsx");
const replayInfoSource = read("../src/features/media/replayPlaybackInfo.ts");
const burnSource = read("../src/features/media/BurnDialog.tsx");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;
const placeholders = (text) =>
  [...text.matchAll(/\{\{\s*([^}]+?)\s*\}\}/g)].map((match) => match[1]).sort();

test("306 WatchPage and Player remove in-video spec/stat corners and share confirmed quality state", () => {
  assert.doesNotMatch(watchSource, /stats\.width \+ "x" \+ stats\.height/);
  assert.doesNotMatch(playerSource, /stats\.width \+ "x" \+ stats\.height/);
  // 旧的视频内规格/降档/丢帧角标与已移除的 Player 参数一起消失。
  assert.doesNotMatch(playerSource, /statsCorner|showStats|mediaSpec|mediaSpecLabel|statsSpecLabel/);
  assert.doesNotMatch(
    playerSource,
    /pointer-events-none absolute z-10 max-w-\[calc\(100%-1\.25rem\)\]/,
  );
  assert.doesNotMatch(watchSource, /statsCorner=|showStats=|mediaSpec=/);
  assert.doesNotMatch(watchSource, /liveSpec(?:Text|Label)|watch\.stats\.dropped/);

  // 底栏只显示首帧确认后的实播档名；确认降档时箭头独立占位，菜单勾选只看用户选择。
  assert.match(playerSource, /onPlaybackFeedback\?: \(decoded: boolean, reason\?: string\) => void;/);
  assert.match(playerSource, /actualShort\?: string;/);
  assert.match(playerSource, /target\?: string;/);
  assert.match(playerSource, /relation\?: string \| null;/);
  assert.match(playerSource, /reasonText\?: string;/);
  assert.match(playerSource, /options: \{ value: string \| null; label: string; hint\?: string; disabled\?: boolean \}\[\];/);
  assert.match(playerSource, /actual\?: string;/);
  assert.match(playerSource, /fallbackText\?: string;/);
  assert.match(playerSource, /hasPresentableFirstFrame\(video\)/);
  assert.match(playerSource, /shouldShowLowerQuality\(/);
  assert.match(playerSource, /player-controls__quality-arrow/);
  assert.match(playerSource, /icon: row\.selected \? <Check/);
  assert.match(playerSource, /watch\.playback\.lowerAria/);
  assert.match(playerSource, /watch\.playback\.qualityAria/);
  assert.match(playerSource, /watch\.playback\.qualityPending/);
  assert.match(playerCss, /\.player-controls__quality-arrow\s*\{[^}]*flex:\s*none/);

  // 观看页在本机能力范围内选流，并把首帧/解码失败反馈绑定到当前源代次。
  assert.match(watchQualitySource, /qualityCodecSupported\(quality, false\)/);
  assert.match(watchQualitySource, /viewCodecSupport\(\)/);
  assert.match(watchSource, /buildWatchQualityOptions\(/);
  assert.match(watchSource, /buildWatchActualLabels\(/);
  assert.match(watchSource, /buildWatchLineDisplay\(/);
  assert.match(watchSource, /playbackFeedbackTarget\(/);
  assert.match(watchSource, /viewPlaybackFeedback\(/);
  assert.match(watchSource, /sourceGeneration/);
  assert.match(watchSource, /onPlaybackFeedback=/);
  assert.match(watchSource, /actualShort\s*:/);
  assert.match(watchSource, /fallbackText\s*:/);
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

  // 画面外标题与概览继续显示当前段实测规格；烧录版明确标成原片规格，成片只显示输出规格。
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
    /const playingSpecLabel = playing \? mediaSpecLabel\(clipSpecInput\(playing\.item\)\) : "";/,
  );
  assert.doesNotMatch(recordingsSource, /mediaSpec=|playingPlayerSpec/);
  assert.doesNotMatch(recordingsSource, /statsCorner=|showStats=/);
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

test("306 replay overview expands playback info on demand and never fetches when toggled", () => {
  // 播放信息默认收起，展开按钮只用本地状态，不触发任何取流、停流或播放器重挂。
  assert.match(recordingsSource, /const \[playbackInfoOpen, setPlaybackInfoOpen\] = useState\(false\);/);
  assert.match(recordingsSource, /aria-expanded=\{playbackInfoOpen\}/);
  assert.match(recordingsSource, /onClick=\{\(\) => setPlaybackInfoOpen\(\(value\) => !value\)\}/);
  assert.match(recordingsSource, /t\("watch\.playback\.info"\)/);
  assert.match(recordingsSource, /watch\.playback\.resolution/);
  assert.match(recordingsSource, /watch\.playback\.bitrate/);
  assert.match(recordingsSource, /watch\.playback\.dropped/);
  assert.match(recordingsSource, /replayPlaybackInfoRows\(displayedPlaybackStats\)/);

  const toggleIndex = recordingsSource.indexOf("aria-expanded={playbackInfoOpen}");
  assert.ok(toggleIndex > 0, "playback info toggle must be rendered in overview");
  const toggleBlock = recordingsSource.slice(toggleIndex, toggleIndex + 1400);
  assert.doesNotMatch(toggleBlock, /requestPlayback|mediaPlay\(|mediaStop|setPlaying|mediaGroupClips/);

  // 详情关闭或播放信息收起时不向 Player 订阅每秒统计，避免整页跟随统计重绘。
  assert.match(
    recordingsSource,
    /onStatsChange=\{\s*infoOpen && playbackInfoOpen && playingSourceKey\s*\?\s*\(next\) => handlePlaybackStats\(playingSourceKey, next\)\s*:\s*undefined\s*\}/,
  );
  assert.match(recordingsSource, /if \(!infoOpen\) setPlaybackInfoOpen\(false\);/);
  assert.match(recordingsSource, /if \(infoOpen && playbackInfoOpen\) return;\s*setPlaybackStats/);
  // Player 仍按 playbackId 挂载、按 url 取流，展开/收起不改变这两项。
  assert.match(recordingsSource, /key=\{playing\.playbackId\}/);
  assert.match(recordingsSource, /url=\{playing\.playback\.url\}/);
});

test("306 replay playback info clears stale stats on segment, variant, and stream switches", () => {
  // 换段/换版本修订 playbackId，跨窗换流修订 url；两者变化都清空旧统计。
  assert.match(
    recordingsSource,
    /useEffect\(\(\) => \{\s*setPlaybackStats\(null\);\s*\}, \[playing\?\.playbackId, playing\?\.playback\.url\]\);/,
  );
  // 旧 Player 迟到回调按捕获的源标识校验，不覆盖新源统计。
  assert.match(recordingsSource, /const handlePlaybackStats = useCallback\(\(sourceKey: string, next: PlayerStats \| null\) => \{/);
  assert.match(recordingsSource, /replayPlaybackSourceMatches\(currentSource, sourceKey\)/);
  assert.match(recordingsSource, /setPlaybackStats\(next \? \{ sourceKey, stats: next \} : null\)/);
  assert.match(recordingsSource, /playbackStats\.sourceKey === playingSourceKey/);

  const handlerStart = recordingsSource.indexOf("const handlePlaybackStats");
  const handlerEnd = recordingsSource.indexOf("}, []);", handlerStart);
  assert.ok(handlerStart > 0 && handlerEnd > handlerStart);
  const handlerBlock = recordingsSource.slice(handlerStart, handlerEnd);
  assert.doesNotMatch(handlerBlock, /requestPlayback|mediaPlay\(|mediaStop|setPlaying/);

  // 当前段规格来自录制条目，不被每秒播放统计覆盖；播放信息只读解码统计。
  const specLine = recordingsSource.match(/const playingSpecLabel = [^\n]+/)?.[0] ?? "";
  assert.match(specLine, /mediaSpecLabel\(clipSpecInput\(playing\.item\)\)/);
  assert.doesNotMatch(specLine, /stats/);
  assert.match(replayInfoSource, /stats\.width/);
  assert.match(replayInfoSource, /stats\.height/);
  assert.match(replayInfoSource, /stats\.kbps/);
  assert.doesNotMatch(replayInfoSource, /item\.quality|playingSpecLabel|mediaSpecLabel/);
});

test("306 replay playback info rows omit unknown fields and reject stale source callbacks", () => {
  assert.equal(replayPlaybackSourceKey(null), "");
  const source = { playbackId: "clip-playback-1", url: "http://127.0.0.1/window-1" };
  const key = replayPlaybackSourceKey(source);
  assert.notEqual(key, replayPlaybackSourceKey({ ...source, playbackId: "clip-playback-2" }));
  assert.notEqual(key, replayPlaybackSourceKey({ ...source, url: "http://127.0.0.1/window-2" }));
  assert.equal(replayPlaybackSourceMatches(source, key), true);
  assert.equal(
    replayPlaybackSourceMatches({ ...source, url: "http://127.0.0.1/window-2" }, key),
    false,
  );
  assert.equal(replayPlaybackSourceMatches({ ...source, playbackId: "clip-playback-2" }, key), false);
  assert.equal(replayPlaybackSourceMatches(null, key), false);

  assert.deepEqual(replayPlaybackInfoRows(null), []);
  assert.deepEqual(
    replayPlaybackInfoRows({
      width: 0,
      height: 0,
      kbps: 0,
      dropped: 0,
      dropRate: 0,
      dropRatio: 0,
    }),
    [],
  );
  assert.deepEqual(
    replayPlaybackInfoRows({
      width: 1920,
      height: 1080,
      kbps: 4500,
      dropped: 6,
      dropRate: 2,
      dropRatio: 1,
    }),
    [
      { key: "resolution", value: "1920 × 1080" },
      { key: "bitrate", value: "4500 kbps" },
      { key: "dropped", value: "2/s · 1%" },
    ],
  );
  // 未知标称码率/未丢帧时省略对应行，不把档名或尺寸换算成码率。
  assert.deepEqual(
    replayPlaybackInfoRows({
      width: 1280,
      height: 720,
      kbps: 0,
      dropped: 0,
      dropRate: 0,
      dropRatio: 0,
    }),
    [{ key: "resolution", value: "1280 × 720" }],
  );
  assert.deepEqual(
    replayPlaybackInfoRows({
      width: 0,
      height: 0,
      kbps: 3200,
      dropped: 0,
      dropRate: 0,
      dropRatio: 0,
    }),
    [{ key: "bitrate", value: "3200 kbps" }],
  );

  for (const key of Object.keys(zh.watch.playback)) {
    assert.equal(typeof zh.watch.playback[key], "string", `zh missing watch.playback.${key}`);
    assert.equal(typeof en.watch.playback[key], "string", `en missing watch.playback.${key}`);
    assert.deepEqual(
      placeholders(zh.watch.playback[key]),
      placeholders(en.watch.playback[key]),
      `placeholder mismatch for watch.playback.${key}`,
    );
    assert.doesNotMatch(en.watch.playback[key], CJK, `English copy leaks CJK: watch.playback.${key}`);
  }
});
